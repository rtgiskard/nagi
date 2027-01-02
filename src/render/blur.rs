use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, BlitFrame, Frame, FrameContext, Offscreen, Renderer, Texture, TextureFilter,
            element::{
                Element, Id, RenderElement, RenderElementStates,
                surface::WaylandSurfaceRenderElement,
            },
            gles::{
                GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform,
                UniformName, UniformType,
            },
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
    wayland::{background_effect::BackgroundEffectSurfaceCachedState, compositor::SurfaceData},
};
use std::cell::RefCell;

use super::{FrameElement, PrivateElement, round::Shape};
use crate::config::layers::BackgroundEffect;
use backdrop::Backdrop;
use region::Mask;

mod backdrop;
mod region;
#[cfg(test)]
mod tests;
mod xray;

pub(super) use xray::{Key as XrayKey, refresh};

type Area = Rectangle<i32, Physical>;
type Source = Rectangle<f64, Buffer>;

struct Shader(GlesTexProgram, Id);

fn pixels(size: Size<i32, Physical>) -> i64 {
    i64::from(size.w) * i64::from(size.h)
}

// Group nearby animation samples, limiting slack to 25% per axis. Shrink
// only beyond that bound, so a small panel cannot pin a large texture.
fn capacity(active: i32, previous: i32) -> i32 {
    let limit = active + active / 4;
    if previous > limit {
        // Leave room for further contraction instead of tracking the upper limit.
        active + (active / 8).min(32)
    } else if previous >= active {
        previous
    } else {
        ((active + 63) & !63).min(limit)
    }
}

#[test]
fn animated_capacity_is_bounded_and_reused_in_both_directions() {
    let mut size = capacity(900, 0);
    let initial = size;
    for extent in [890, 915, 899, 950] {
        size = capacity(extent, size);
        assert_eq!(size, initial);
    }
    assert!((18..=22).contains(&capacity(18, size)));
    let small = capacity(96, 0);
    let shrunk = capacity(95, small);
    for extent in (90..95).rev() {
        assert_eq!(capacity(extent, shrunk), shrunk);
    }
}

pub(crate) fn init_blur_shader(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let shader = renderer.compile_custom_texture_shader(
        include_str!("blur.frag"),
        &[
            UniformName::new("kernel", UniformType::_4f),
            UniformName::new("sample_max", UniformType::_2f),
            UniformName::new("finish_color", UniformType::_2f),
            UniformName::new("clip_shape", UniformType::_4f),
            UniformName::new("clip_radius", UniformType::_1f),
        ],
    )?;
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| Shader(shader, Id::new()));
    Ok(())
}

// One budget per output scene, in stacking order. Do not query the mode,
// allocate a region or touch the GPU unless a mapped layer requested blur.
pub(super) struct Layers {
    output: Area,
    scale: f64,
    count: usize,
    pixels: i64,
    xray_pixels: i64,
}

impl Layers {
    pub(super) fn new(output: Area, scale: f64) -> Self {
        Self {
            output,
            scale,
            count: 0,
            pixels: 0,
            xray_pixels: 0,
        }
    }

    pub(super) fn append_tree(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &mut Vec<FrameElement>,
        root: &WlSurface,
        origin: Point<i32, Physical>,
        opacity: f32,
        (policy, private, card): (&BackgroundEffect, bool, Option<super::WorkspaceCard>),
    ) -> Option<Area> {
        // Client requests are only advertised on renderers supporting blits.
        // A rule can force blur even without that protocol, so check it here.
        let enabled = match policy.blur {
            Some(true) => renderer.egl_context().user_data().get::<Shader>().is_some(),
            Some(false) => false,
            None => true,
        };
        super::import_tree(
            renderer,
            root,
            origin,
            card.map_or(self.scale, |c| self.scale * c.zoom),
            opacity,
            |area| card.is_none_or(|c| c.covers(area)),
            |element, states, area| {
                let effect = if enabled {
                    self.effect(states, &element, area, policy, card)
                } else {
                    None
                };
                // Front to back: capture before this surface, after all
                // lower siblings, even for synchronized subsurfaces.
                let surface = if let Some(c) = card {
                    let rounded = super::round::RoundedSurface::new(
                        element,
                        area,
                        c.rect,
                        c.radius,
                        self.scale * c.zoom,
                        Some(c.rect),
                        Some(c.id),
                    );
                    if private {
                        FrameElement::Private(PrivateElement::Rounded(rounded))
                    } else {
                        FrameElement::Rounded(rounded)
                    }
                } else if private {
                    FrameElement::Private(PrivateElement::Surface(element.into()))
                } else {
                    element.into()
                };
                elements.push(surface);
                if let Some(effect) = effect {
                    elements.push(if private {
                        FrameElement::Private(PrivateElement::Blur(effect))
                    } else {
                        FrameElement::Blur(effect)
                    });
                }
            },
        )
    }

    pub(super) fn finish(
        self,
        elements: &mut [FrameElement],
        start: usize,
        color: [f32; 4],
    ) -> bool {
        if self.xray_pixels == 0 {
            return false;
        }
        let background = Backdrop::new(elements, start, self.scale, color);
        for (index, element) in elements.iter_mut().enumerate() {
            let (FrameElement::Blur(blur) | FrameElement::Private(PrivateElement::Blur(blur))) =
                element
            else {
                continue;
            };
            if !blur.policy.xray {
                continue;
            }
            let below = background.below(index, blur.bounds);
            blur.commit = below.commit(blur.commit, blur.bounds);
            blur.background = Some(below);
        }
        true
    }

    fn effect(
        &mut self,
        states: &SurfaceData,
        element: &WaylandSurfaceRenderElement<GlesRenderer>,
        area: Area,
        policy: &BackgroundEffect,
        card: Option<super::WorkspaceCard>,
    ) -> Option<Blur> {
        if self.count >= 32 {
            return None;
        }
        let mut state = states
            .cached_state
            .has::<BackgroundEffectSurfaceCachedState>()
            .then(|| {
                states
                    .cached_state
                    .get::<BackgroundEffectSurfaceCachedState>()
            });
        let region = state
            .as_mut()
            .and_then(|s| s.current().blur_region.as_ref());
        if region.is_none() && policy.blur != Some(true) {
            return None;
        }
        let output = self.output;
        let clip = card.map_or(output, |c| c.visible);
        let scale = card.map_or(self.scale, |c| self.scale * c.zoom);
        let mut mask = match region {
            Some(region) => Mask::new(region, element.view().dst, area, clip)?,
            None => Mask::Rect(area.intersection(clip)?),
        };
        if let Some(c) = card
            && c.radius > 0.
        {
            match &mut mask {
                Mask::Rect(r) if !c.covers(*r) => return None,
                Mask::Parts(parts) => {
                    parts.retain(|&r| c.covers(r));
                    if parts.is_empty() {
                        return None;
                    }
                }
                _ => {}
            }
        }
        let bounds = mask.bounds();
        let local = Area::new(bounds.loc - area.loc, bounds.size);
        if super::surface::surface_opaque(element, scale.into())
            .iter()
            .any(|r| r.contains_rect(local))
        {
            return None;
        }
        let capture = footprint(bounds, scale).intersection(output)?;
        let effect_pixels = pixels(capture.size);
        let total = self.pixels + effect_pixels;
        if total > 4 * pixels(output.size)
            || (policy.xray
                && !xray::budget_allows(self.xray_pixels, effect_pixels, pixels(output.size)))
        {
            return None;
        }
        self.pixels = total;
        if policy.xray {
            self.xray_pixels += effect_pixels;
        }
        self.count += 1;
        let clip = card.and_then(|c| Shape::corner_clip(c.rect, c.radius, bounds, capture));
        Some(Blur::new(
            element.id().namespaced(card.map_or(1, |c| c.namespace(1))),
            mask,
            capture,
            clip,
            scale,
            *policy,
        ))
    }
}

// The tracker sees the padded capture rectangle, not the visible pixels of
// the filter. Only the latter can make a hidden wallpaper a frame consumer.
pub(super) fn mark_sampled(
    elements: &[FrameElement],
    states: &mut RenderElementStates,
    visible: &mut Vec<Area>,
) {
    for (index, element) in elements.iter().enumerate() {
        let (FrameElement::Blur(blur) | FrameElement::Private(PrivateElement::Blur(blur))) =
            element
        else {
            continue;
        };
        if let Some(background) = &blur.background
            && states
                .states
                .get(&blur.id)
                .is_some_and(|s| s.visible_area > 0)
        {
            background.mark_sampled(blur, elements, index, states, visible);
        }
    }
}

// Include four half-resolution texels plus interpolation in the capture,
// but never in the visible mask.
fn footprint(mut bounds: Area, scale: f64) -> Area {
    let pad = (8. * scale).ceil() as i32 + 2;
    bounds.loc -= Point::from((pad, pad));
    bounds.size += Size::from((2 * pad, 2 * pad));
    bounds
}

pub(crate) struct Blur {
    id: Id,
    commit: CommitCounter,
    bounds: Area,
    mask: Mask,
    clip: Option<Shape>,
    scale: f64,
    policy: BackgroundEffect,
    background: Option<Backdrop>,
}

impl Blur {
    fn xray_key(&self, dst: Area, transform: Transform) -> Option<XrayKey> {
        self.background.as_ref().map(|_| XrayKey {
            commit: self.commit,
            dst,
            transform,
        })
    }

    pub(crate) fn for_capture(&self) -> Option<Self> {
        let background = self.background.as_ref()?.for_capture(self.bounds)?;
        let mask = self
            .mask
            .commit(self.scale, self.policy, self.clip.as_ref());
        Some(Self {
            id: self.id.clone(),
            commit: background.commit(mask, self.bounds),
            bounds: self.bounds,
            mask: self.mask.clone(),
            clip: self.clip,
            scale: self.scale,
            policy: self.policy,
            background: Some(background),
        })
    }

    fn new(
        id: Id,
        mask: Mask,
        bounds: Area,
        clip: Option<Shape>,
        scale: f64,
        policy: BackgroundEffect,
    ) -> Self {
        Self {
            id,
            clip,
            commit: mask.commit(scale, policy, clip.as_ref()),
            policy,
            background: None,
            bounds,
            mask,
            scale,
        }
    }
}

impl Element for Blur {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Source {
        Source::from_size((self.bounds.size.w as f64, self.bounds.size.h as f64).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.bounds
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // Only Xray can cover windows without needing their pixels first.
        if self.background.is_none() {
            return OpaqueRegions::default();
        }
        let local = |rect: &Area| Area::new(rect.loc - self.bounds.loc, rect.size);
        let rects = self.mask.rects().iter().map(local);
        if let Some(clip) = &self.clip {
            return clip
                .opaque_strips()
                .flat_map(|strip| rects.clone().filter_map(move |r| strip.intersection(r)))
                .take(16)
                .collect();
        }
        rects.collect()
    }

    fn is_framebuffer_effect(&self) -> bool {
        true
    }
}

// Display and capture trackers each own their local crop and filter textures per effect ID.
struct Textures {
    context: Id,
    xray: Option<XrayKey>,
    backdrop: GlesTexture,
    horizontal: GlesTexture,
    active: Size<i32, Buffer>,
}

type Cache = RefCell<Option<Textures>>;

#[allow(clippy::too_many_arguments)]
fn filter(
    frame: &mut GlesFrame<'_, '_>,
    texture: &GlesTexture,
    dst: Area,
    damage: &[Area],
    axis: [f32; 2],
    finish_color: [f32; 2],
    clip: Option<&Shape>,
    active: Size<i32, Buffer>,
) -> Result<(), GlesError> {
    let shader = frame
        .egl_context()
        .user_data()
        .get::<Shader>()
        .expect("blur shader initialized before advertising blur")
        .0
        .clone();
    let x = 1. / texture.width() as f32;
    let y = 1. / texture.height() as f32;
    let sample_max = [(active.w as f32 - 0.5) * x, (active.h as f32 - 0.5) * y];
    let kernel = [axis[0] * x, axis[1] * y, 0.5 * x, 0.5 * y];
    frame.render_texture_from_to(
        texture,
        Source::from_size(active.to_f64()),
        dst,
        damage,
        &[],
        frame.transformation().invert(),
        1.,
        Some(&shader),
        &[
            Uniform::new("kernel", kernel),
            Uniform::new("sample_max", sample_max),
            Uniform::new("finish_color", finish_color),
            Uniform::new("clip_shape", clip.map_or([0.; 4], Shape::bounds)),
            Uniform::new("clip_radius", clip.map_or(0., Shape::radius)),
        ],
    )
}

impl RenderElement<GlesRenderer> for Blur {
    fn capture_framebuffer(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Source,
        dst: Area,
        cache: &UserDataMap,
    ) -> Result<(), GlesError> {
        // Blits use native framebuffer coordinates, not the scene's axes.
        let src = frame
            .transformation()
            .transform_rect_in(dst, &frame.output_size());
        let half = Area::from_size(((src.size.w + 1) / 2, (src.size.h + 1) / 2).into());
        let size: Size<i32, Buffer> = (half.size.w, half.size.h).into();
        let mut cache = cache.get_or_insert(Cache::default).borrow_mut();
        let context = &frame.egl_context().user_data().get::<Shader>().unwrap().1;
        let old = cache
            .as_ref()
            .filter(|pair| pair.context == *context)
            .map(|pair| pair.backdrop.size())
            .unwrap_or_default();
        let storage = Size::from((capacity(size.w, old.w), capacity(size.h, old.h)));
        if storage != old {
            let context = context.clone();
            let mut renderer = frame.renderer();
            *cache = Some(Textures {
                context,
                xray: None,
                backdrop: renderer.as_mut().create_buffer(Fourcc::Abgr8888, storage)?,
                horizontal: renderer.as_mut().create_buffer(Fourcc::Abgr8888, storage)?,
                active: size,
            });
        }
        let textures = cache.as_mut().unwrap();
        textures.active = size;
        let key = self.xray_key(dst, frame.transformation());
        refresh(&mut textures.xray, key, || {
            if let Some(background) = &self.background {
                background.draw(frame, &mut textures.backdrop, half, dst)?;
            } else {
                let mut target = frame.renderer().as_mut().bind(&mut textures.backdrop)?;
                let _ = frame.blit_to(&mut target, src, half, TextureFilter::Linear)?;
            }
            // Finish explicitly to avoid a CPU wait in GlesFrame::drop. All
            // passes are ordered in the same context; the guard restores dst.
            let mut renderer = frame.renderer();
            let renderer = renderer.as_mut();
            let mut target = renderer.bind(&mut textures.horizontal)?;
            let mut pass = renderer.render(&mut target, half.size, Transform::Normal)?;
            filter(
                &mut pass,
                &textures.backdrop,
                half,
                &[half],
                [self.scale as f32, 0.],
                [1., 0.],
                None,
                size,
            )?;
            let _ = pass.finish()?;
            Ok(())
        })
    }

    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Source,
        dst: Area,
        damage: &[Area],
        _opaque_regions: &[Area],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let Some(cache) = cache.and_then(UserDataMap::get::<Cache>) else {
            return Ok(());
        };
        let clipped: DamageSet<_, _> = self.mask.clip(self.bounds.loc, damage).collect();
        if clipped.is_empty() {
            return Ok(());
        }
        let cache = cache.borrow();
        let textures = cache.as_ref().unwrap();
        filter(
            frame,
            &textures.horizontal,
            dst,
            &clipped,
            [0., self.scale as f32],
            [self.policy.saturation, self.policy.noise],
            self.clip.as_ref(),
            textures.active,
        )
    }
}
