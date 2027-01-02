use std::{
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
};

use smithay::backend::renderer::element::{
    RenderElementPresentationState, RenderElementState, RenderElementStates,
    surface::WaylandSurfaceTexture,
};

use super::{
    Area, Bind, CommitCounter, Element, Frame, FrameContext, FrameElement, GlesError, GlesFrame,
    GlesRenderer, GlesTexture, Point, PrivateElement, Renderer, Source, Texture, Transform,
    Uniform,
};
use crate::render::surface::{CropShader, sample_bounds};

// Xray cannot sample the composited framebuffer: an opaque window could
// hide the entire wallpaper, including its damage. Retain only the imported
// background textures for this frame and redraw into the usual blur target.
struct Layer {
    index: usize,
    private: bool,
    key: u64,
    dst: Area,
    src: Source,
    transform: Transform,
    alpha: f32,
    texture: WaylandSurfaceTexture<GlesRenderer>,
}

fn projection(bounds: Area, canvas: Area) -> impl Fn(Area) -> Area {
    let ratio = canvas.size.to_f64() / bounds.size.to_f64();
    let project = move |p: Point<i32, _>| (p - bounds.loc).to_f64().upscale(ratio).to_i32_round();
    move |rect| Area::from_extremities(project(rect.loc), project(rect.loc + rect.size))
}

#[derive(Clone)]
pub(super) struct Backdrop {
    layers: Rc<[Layer]>,
    color: [f32; 4],
    count: usize,
    capture: bool,
}

impl Backdrop {
    pub(super) fn new(
        elements: &[FrameElement],
        start: usize,
        scale: f64,
        color: [f32; 4],
    ) -> Self {
        let snapshot = |(index, element): (usize, &FrameElement)| {
            let (surface, private) = match element {
                FrameElement::Surface(s) => (s, false),
                FrameElement::Private(PrivateElement::Surface(s)) => (s, true),
                _ => return None,
            };
            let dst = surface.geometry(scale.into());
            let src = surface.src();
            let transform = surface.transform();
            let alpha = surface.alpha();
            let mut key = DefaultHasher::new();
            surface.id().hash(&mut key);
            surface
                .current_commit()
                .distance(Some(0.into()))
                .hash(&mut key);
            private.hash(&mut key);
            [dst.loc.x, dst.loc.y, dst.size.w, dst.size.h].hash(&mut key);
            [src.loc.x, src.loc.y, src.size.w, src.size.h]
                .map(f64::to_bits)
                .hash(&mut key);
            transform.hash(&mut key);
            alpha.to_bits().hash(&mut key);
            let texture = match surface.0.texture() {
                WaylandSurfaceTexture::Texture(tex) => WaylandSurfaceTexture::Texture(tex.clone()),
                WaylandSurfaceTexture::SolidColor(c) => WaylandSurfaceTexture::SolidColor(*c),
            };
            Some(Layer {
                index,
                private,
                key: key.finish(),
                dst,
                src,
                transform,
                alpha,
                texture,
            })
        };
        let layers: Rc<[_]> = elements
            .iter()
            .enumerate()
            .skip(start)
            .rev()
            .filter_map(snapshot)
            .collect();
        Self {
            count: layers.len(),
            layers,
            color,
            capture: false,
        }
    }

    // A background layer may itself request xray; never sample it or its foreground.
    pub(super) fn below(&self, index: usize) -> Self {
        Self {
            count: self.layers.partition_point(|layer| layer.index > index),
            ..self.clone()
        }
    }

    fn visible(&self, bounds: Area) -> impl DoubleEndedIterator<Item = &Layer> {
        self.layers[..self.count].iter().filter(move |layer| {
            (layer.alpha > 0. || self.masked(layer)) && layer.dst.overlaps(bounds)
        })
    }

    fn masked(&self, layer: &Layer) -> bool {
        self.capture && layer.private
    }

    pub(super) fn mark_sampled(
        &self,
        blur: &super::Blur,
        elements: &[impl Element],
        index: usize,
        states: &mut RenderElementStates,
        visible: &mut Vec<Area>,
    ) {
        let scale = blur.scale.into();
        let opaque = |element: &_| {
            let origin = Element::geometry(element, scale).loc;
            Element::opaque_regions(element, scale)
                .into_iter()
                .map(move |rect| Area::new(origin + rect.loc, rect.size))
        };
        visible.clear();
        visible.extend_from_slice(blur.mask.rects());
        *visible = Area::subtract_rects_many_in_place(
            std::mem::take(visible),
            elements[..index].iter().flat_map(opaque),
        );
        // A thin surface can round away entirely in the half-size pass.
        // Project after subtracting foreground coverage at display resolution.
        let size = blur.bounds.size;
        let canvas = Area::from_size(((size.w + 1) / 2, (size.h + 1) / 2).into());
        let project = projection(blur.bounds, canvas);
        for rect in visible.iter_mut() {
            *rect = project(
                super::footprint(*rect, blur.scale)
                    .intersection(blur.bounds)
                    .unwrap(),
            );
        }
        // Sample front to back within the background stack only. Intermediate
        // application windows do not participate in the Xray composition.
        for layer in self.visible(blur.bounds).rev() {
            if visible.is_empty() {
                break;
            }
            let surface = &elements[layer.index];
            let dst = project(layer.dst);
            if dst.is_empty() {
                continue;
            }
            if states
                .states
                .get(surface.id())
                .is_none_or(|s| s.visible_area == 0)
                && let Some(area) = visible.iter().find_map(|r| r.intersection(dst))
            {
                states.states.insert(
                    surface.id().clone(),
                    RenderElementState {
                        visible_area: 4 * area.size.w as usize * area.size.h as usize,
                        presentation_state: RenderElementPresentationState::Rendering {
                            reason: None,
                        },
                        needs_capture: false,
                    },
                );
            }
            *visible = Area::subtract_rects_many_in_place(
                std::mem::take(visible),
                opaque(surface).map(&project),
            );
        }
    }

    pub(super) fn for_capture(&self, bounds: Area) -> Option<Self> {
        self.layers[..self.count]
            .iter()
            .any(|layer| layer.private && layer.dst.overlaps(bounds))
            .then(|| Self {
                capture: true,
                ..self.clone()
            })
    }

    pub(super) fn commit(&self, mask: CommitCounter, bounds: Area) -> CommitCounter {
        let mut key = DefaultHasher::new();
        mask.distance(Some(0.into())).hash(&mut key);
        self.color.map(f32::to_bits).hash(&mut key);
        for layer in self.visible(bounds) {
            self.masked(layer).hash(&mut key);
            if self.masked(layer) {
                let dst = layer.dst;
                [dst.loc.x, dst.loc.y, dst.size.w, dst.size.h].hash(&mut key);
            } else {
                layer.key.hash(&mut key);
            }
        }
        (key.finish() as usize).into()
    }

    pub(super) fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        texture: &mut GlesTexture,
        half: Area,
        bounds: Area,
    ) -> Result<(), GlesError> {
        let transform = frame.transformation();
        let mut renderer = frame.renderer();
        let renderer = renderer.as_mut();
        let mut target = renderer.bind(texture)?;
        let mut pass = renderer.render(&mut target, half.size, transform)?;
        let canvas = Area::from_size(pass.output_size());
        pass.clear(self.color.into(), &[canvas])?;
        let project = projection(bounds, canvas);
        for layer in self.visible(bounds) {
            let dst = project(layer.dst);
            let Some(mut damage) = dst.intersection(canvas).filter(|r| !r.is_empty()) else {
                continue;
            };
            damage.loc -= dst.loc;
            if self.masked(layer) {
                pass.draw_solid(dst, &[damage], [0., 0., 0., 1.].into())?;
                continue;
            }
            match &layer.texture {
                WaylandSurfaceTexture::SolidColor(c) => {
                    pass.draw_solid(dst, &[damage], *c * layer.alpha)?;
                }
                WaylandSurfaceTexture::Texture(tex) => {
                    let program = pass
                        .egl_context()
                        .user_data()
                        .get::<CropShader>()
                        .expect("crop shader initialized")
                        .0
                        .clone();
                    let crop = sample_bounds(layer.src, tex.size(), tex.is_y_inverted());
                    pass.render_texture_from_to(
                        tex,
                        layer.src,
                        dst,
                        &[damage],
                        &[],
                        layer.transform,
                        layer.alpha,
                        Some(&program),
                        &[Uniform::new("bounds", crop)],
                    )?;
                }
            }
        }
        let _ = pass.finish()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feedback_excludes_covered_masks_and_occluded_backgrounds() {
        use super::super::{BackgroundEffect, Blur, Id, Mask};
        use smithay::{
            backend::renderer::{
                damage::OutputDamageTracker,
                element::{Kind, solid::SolidColorRenderElement},
            },
            output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
        };

        let output = Area::from_size((200, 80).into());
        let output_handle = Output::new(
            "test".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: "test".into(),
            },
        );
        output_handle.change_current_state(
            Some(Mode {
                size: output.size,
                refresh: 60_000,
            }),
            None,
            Some(Scale::Integer(1)),
            None,
        );
        let mask = Area::new((20, 20).into(), (40, 30).into());
        let blur = Blur::new(
            &Id::new(),
            Mask::Rect(mask),
            mask,
            output,
            &output_handle,
            1.,
            BackgroundEffect::default(),
        );
        let block =
            |rect| SolidColorRenderElement::new(Id::new(), rect, 0, [1.; 4], Kind::Unspecified);
        let far = Area::new((150, 0).into(), (50, 80).into());
        let layer = |index, dst: Area| Layer {
            index,
            key: 0,
            private: false,
            dst,
            src: Source::from_size((200., 80.).into()),
            transform: Transform::Normal,
            alpha: 1.,
            texture: WaylandSurfaceTexture::SolidColor([1.; 4].into()),
        };
        let background = Backdrop {
            layers: Rc::from([layer(4, output), layer(3, output), layer(2, far)]),
            color: [0.; 4],
            count: 3,
            capture: false,
        };
        for (cover, sampled) in [(mask, false), (far, true)] {
            let elements = [
                block(cover),
                block(output),
                block(far),
                block(output),
                block(output),
            ];
            let mut tracker = OutputDamageTracker::new(output.size, 1., Transform::Normal);
            let (_, mut states) = tracker.damage_output(1, &elements).unwrap();
            let presented = |s: &RenderElementStates, i: usize| {
                s.element_was_presented(elements[i].id().clone())
            };
            assert!(!presented(&states, 3));
            let mut visible = Vec::new();
            background.mark_sampled(&blur, &elements, 1, &mut states, &mut visible);
            assert_eq!(presented(&states, 3), sampled);
            assert!(!presented(&states, 2));
            assert!(!presented(&states, 4));
        }
    }

    #[test]
    fn capture_ignores_private_wallpaper_damage_and_background_never_samples_itself() {
        let bounds = Area::from_size((80, 40).into());
        let layer = |index, key, private| Layer {
            index,
            key,
            private,
            dst: bounds,
            src: Source::from_size((80., 40.).into()),
            transform: Transform::Normal,
            alpha: 1.,
            texture: WaylandSurfaceTexture::SolidColor([1.; 4].into()),
        };
        let wallpaper = |key| Backdrop {
            layers: Rc::from([layer(5, 1, false), layer(3, key, true)]),
            color: [0.; 4],
            count: 2,
            capture: false,
        };
        let before = wallpaper(2);
        let after = wallpaper(3);
        let commit = |view: &Backdrop| view.commit(0.into(), bounds);
        assert_ne!(commit(&before), commit(&after));
        let capture = before.for_capture(bounds).unwrap();
        assert_eq!(
            commit(&capture),
            commit(&after.for_capture(bounds).unwrap())
        );
        assert_ne!(commit(&capture), commit(&before.below(3)));
        assert_eq!(commit(&before.below(3)), commit(&after.below(3)));
        assert_ne!(commit(&capture), commit(&before.below(5)));
    }
}
