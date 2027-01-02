use std::{cell::Cell, rc::Rc};

use smithay::{
    backend::allocator::Fourcc,
    backend::renderer::{
        Bind, Color32F, ContextId, Offscreen, Renderer, Texture,
        damage::OutputDamageTracker,
        element::{
            Element, Id, RenderElement, RenderElementStates,
            utils::{Relocate, RelocateRenderElement},
        },
        gles::{GlesError, GlesFrame, GlesRenderer, GlesTexture},
        utils::{CommitCounter, OpaqueRegions},
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

use super::FrameElement;
use crate::scene::Placement;

type Area = Rectangle<i32, Physical>;
type Source = Rectangle<f64, Buffer>;

// Owned by the reveal, so finishing or unmapping also releases the texture.
#[derive(Default)]
pub(crate) struct OpeningBuffer(Cell<Option<Rc<Target>>>);

struct Target {
    id: Id,
    context: ContextId<GlesTexture>,
    texture: GlesTexture,
    area: Area,
    scale: f64,
    tracker: OutputDamageTracker,
    commit: CommitCounter,
    inputs: Vec<Input>,
}

// Match the damage tracker's ordered, texture-local inputs, including
// visibility changes that don't advance a surface's buffer damage counter.
struct Input {
    id: Id,
    commit: CommitCounter,
    geometry: Area,
    src: Source,
    transform: Transform,
    alpha: f32,
    opaque: OpaqueRegions<i32, Physical>,
}

impl Input {
    fn new(element: &impl Element, scale: Scale<f64>) -> Self {
        Self {
            id: element.id().clone(),
            commit: element.current_commit(),
            geometry: element.geometry(scale),
            src: element.src(),
            transform: element.transform(),
            alpha: element.alpha(),
            opaque: element.opaque_regions(scale),
        }
    }

    fn matches(&self, element: &impl Element, scale: Scale<f64>) -> bool {
        &self.id == element.id()
            && self.commit == element.current_commit()
            && self.geometry == element.geometry(scale)
            && self.src == element.src()
            && self.transform == element.transform()
            && self.alpha == element.alpha()
            && self.opaque[..] == element.opaque_regions(scale)[..]
    }
}

fn unchanged(
    inputs: &[Input],
    local: impl ExactSizeIterator<Item = impl Element>,
    scale: Scale<f64>,
) -> bool {
    inputs.len() == local.len()
        && inputs
            .iter()
            .zip(local)
            .all(|(input, e)| input.matches(&e, scale))
}

pub(crate) struct OpeningElement {
    target: Rc<Target>,
    src: Source,
    dst: Area,
    alpha: f32,
}

// The texture may extend unevenly past the xdg geometry (popups, shadows).
// Transform both edges around the window center, not the texture center.
fn scaled(area: Area, visual: Area, factor: f64) -> Area {
    let center = visual.loc.to_f64() + visual.size.to_point().to_f64().downscale(2.);
    let edge = |p: Point<f64, Physical>| (center + (p - center).upscale(factor)).to_i32_round();
    Area::from_extremities(
        edge(area.loc.to_f64()),
        edge((area.loc + area.size.to_point()).to_f64()),
    )
}

impl OpeningBuffer {
    pub(super) fn compose(
        &self,
        renderer: &mut GlesRenderer,
        window: &[FrameElement],
        item: &Placement<'_>,
        progress: f32,
    ) -> crate::Result<Option<OpeningElement>> {
        let factor = 0.5 + f64::from(progress) * 0.5;
        // Bound the storage to the largest inverse-transformed viewport; distant
        // subsurfaces outside the opening animation never enter the target.
        let visible = scaled(item.viewport, item.bounds, factor.recip());
        let Some(area) = window
            .iter()
            .filter_map(|e| e.geometry(item.scale.into()).intersection(visible))
            .reduce(|a, b| a.merge(b))
        else {
            return Ok(None);
        };
        // Allocate for the largest opening viewport once. The animation then
        // changes only the sampled source rectangle and destination geometry.
        let storage = scaled(item.viewport, item.bounds, 2.);
        let storage = window
            .iter()
            .filter_map(|e| e.geometry(item.scale.into()).intersection(storage))
            .reduce(|a, b| a.merge(b))
            .unwrap_or(area);
        let target = self.render(renderer, window, storage, item.scale)?;
        self.0.set(Some(target.clone()));
        let source_offset: Point<f64, Buffer> = (
            f64::from(area.loc.x - storage.loc.x),
            f64::from(area.loc.y - storage.loc.y),
        )
            .into();
        let source_size: Size<f64, Buffer> =
            (f64::from(area.size.w), f64::from(area.size.h)).into();
        let source = Source::new(source_offset, source_size);
        Ok(Some(OpeningElement {
            target,
            src: source,
            dst: scaled(area, item.bounds, factor),
            alpha: progress,
        }))
    }

    fn render(
        &self,
        renderer: &mut GlesRenderer,
        window: &[FrameElement],
        area: Area,
        scale: f64,
    ) -> crate::Result<Rc<Target>> {
        let size = area.size.to_logical(1).to_buffer(1, Transform::Normal);
        let context = renderer.context_id();
        let local = window.iter().map(|e| {
            RelocateRenderElement::from_element(e, area.loc.upscale(-1), Relocate::Relative)
        });
        // Take the old target out until the update succeeds. A frame still
        // holding it can share the snapshot, but never see it overwritten.
        let cached = self.0.take().filter(|t| {
            t.context == context && t.scale == scale && t.area == area && t.texture.size() == size
        });
        let mut target = match cached {
            Some(t) if unchanged(&t.inputs, local.clone(), scale.into()) => return Ok(t),
            Some(t) if Rc::strong_count(&t) == 1 => t,
            _ => Rc::new(Target {
                id: Id::new(),
                context,
                texture: renderer.create_buffer(Fourcc::Abgr8888, size)?,
                area,
                scale,
                tracker: OutputDamageTracker::new(area.size, scale, Transform::Normal),
                commit: CommitCounter::default(),
                inputs: Vec::new(),
            }),
        };
        let writable = Rc::get_mut(&mut target).unwrap();
        let local: Vec<_> = local.collect();
        let mut framebuffer = renderer.bind(&mut writable.texture)?;
        let result = writable.tracker.render_output(
            renderer,
            &mut framebuffer,
            1,
            &local,
            Color32F::TRANSPARENT,
        )?;
        drop(framebuffer);
        if result.damage.is_some() {
            writable.commit.increment();
        }
        writable.inputs.clear();
        writable
            .inputs
            .extend(local.iter().map(|e| Input::new(e, scale.into())));
        Ok(target)
    }
}

impl OpeningElement {
    pub(super) fn finish(&self, states: &mut RenderElementStates) {
        // The offscreen pass cannot know which child surfaces are occluded by
        // other final-frame elements. Do not promote its child states: doing
        // so would report fully hidden surfaces as presented whenever any part
        // of the aggregate window is visible. The live surface tree resumes
        // after opening and supplies accurate per-surface presentation states.
        states.states.remove(&self.target.id);
    }
}

impl Element for OpeningElement {
    fn id(&self) -> &Id {
        &self.target.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.target.commit
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.dst
    }

    fn src(&self) -> Source {
        self.src
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }
}

impl RenderElement<GlesRenderer> for OpeningElement {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Source,
        dst: Area,
        damage: &[Area],
        opaque_regions: &[Area],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        frame.render_texture_from_to(
            &self.target.texture,
            src,
            dst,
            damage,
            opaque_regions,
            Transform::Normal,
            self.alpha,
            None,
            &[],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unchanged_local_stack_can_reuse_the_opening() {
        use crate::render::shadow::{Shadow, ShadowStyle};

        let ids = [Id::new(), Id::new()];
        let scale = 1.0.into();
        let stack = |origin: i32, offset: i32, color: Color32F| {
            [0, 1].map(|i| {
                let x = origin + if i == 0 { offset } else { 0 };
                let shadow = Shadow::new(
                    ids[i].clone(),
                    Area::new((x, 0).into(), (40, 40).into()),
                    0.,
                    ShadowStyle {
                        softness: 2.,
                        spread: 0.,
                        offset: Point::default(),
                        color,
                    },
                    None,
                )
                .unwrap();
                RelocateRenderElement::from_element(shadow, (-origin, 0), Relocate::Relative)
            })
        };
        let inputs = stack(0, 0, Color32F::BLACK).map(|e| Input::new(&e, scale));
        let moved = stack(12, 0, Color32F::BLACK);
        assert!(unchanged(&inputs, moved.iter(), scale));
        assert!(!unchanged(&inputs, moved.iter().rev(), scale));
        assert!(!unchanged(&inputs, moved[..1].iter(), scale));
        assert!(!unchanged(
            &inputs,
            stack(12, 1, Color32F::BLACK).iter(),
            scale
        ));
        assert!(!unchanged(
            &inputs,
            stack(12, 0, [1., 0., 0., 1.].into()).iter(),
            scale
        ));
    }

    #[test]
    fn asymmetric_extents_keep_the_window_center_fixed() {
        let visual = Area::new((10, 20).into(), (100, 80).into());
        let texture = Area::new((-20, 10).into(), (240, 120).into());
        assert_eq!(
            scaled(texture, visual, 0.5),
            Area::new((20, 35).into(), (120, 60).into())
        );
        assert_eq!(scaled(texture, visual, 1.), texture);
    }
}
