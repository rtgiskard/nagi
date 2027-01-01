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
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
    wayland::{background_effect::BackgroundEffectSurfaceCachedState, compositor::SurfaceData},
};
use std::cell::RefCell;

use super::{FrameElement, PrivateElement};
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

pub(crate) fn init_blur_shader(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let shader = renderer.compile_custom_texture_shader(
        include_str!("blur.frag"),
        &[
            UniformName::new("kernel", UniformType::_4f),
            UniformName::new("finish_color", UniformType::_2f),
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
pub(super) struct Layers<'a> {
    output: &'a Output,
    scale: f64,
    count: usize,
    pixels: i64,
    xray_pixels: i64,
    xray_count: usize,
    xray: bool,
}

impl<'a> Layers<'a> {
    pub(super) fn new(output: &'a Output, scale: f64) -> Self {
        Self {
            output,
            scale,
            count: 0,
            pixels: 0,
            xray_pixels: 0,
            xray_count: 0,
            xray: false,
        }
    }

    pub(super) fn append_tree(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &mut Vec<FrameElement>,
        root: &WlSurface,
        origin: Point<i32, Physical>,
        opacity: f32,
        (policy, private): (&BackgroundEffect, bool),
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
            self.scale,
            opacity,
            |element, states, area| {
                let effect = if enabled {
                    self.effect(states, &element, area, policy)
                } else {
                    None
                };
                // Front to back: capture before this surface, after all
                // lower siblings, even for synchronized subsurfaces.
                if private {
                    elements.push(FrameElement::Private(PrivateElement::Surface(
                        element.into(),
                    )));
                    if let Some(effect) = effect {
                        elements.push(FrameElement::Private(PrivateElement::Blur(effect)));
                    }
                } else {
                    elements.push(element.into());
                    elements.extend(effect.map(FrameElement::Blur));
                }
            },
        )
    }

    pub(super) fn finish(self, elements: &mut [FrameElement], start: usize, color: [f32; 4]) {
        if !self.xray {
            return;
        }
        let background = Backdrop::new(elements, start, self.scale, color);
        let output_area = self
            .output
            .current_mode()
            .map(|mode| Area::from_size(self.output.current_transform().transform_size(mode.size)));
        let shared_xray = self.xray_count > 1;
        for (index, element) in elements.iter_mut().enumerate() {
            if let FrameElement::Blur(blur) | FrameElement::Private(PrivateElement::Blur(blur)) =
                element
                && blur.policy.xray
            {
                let below = background.below(index);
                blur.commit = below.commit(blur.commit, blur.bounds);
                blur.xray_commit = output_area.map(|area| below.commit(0.into(), area));
                blur.shared_xray = shared_xray;
                blur.background = Some(below);
            }
        }
    }

    fn effect(
        &mut self,
        states: &SurfaceData,
        element: &WaylandSurfaceRenderElement<GlesRenderer>,
        area: Area,
        policy: &BackgroundEffect,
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
        let mode = self.output.current_mode()?;
        let output = Area::from_size(self.output.current_transform().transform_size(mode.size));
        let mask = match region {
            Some(region) => Mask::new(region, element.view().dst, area, output)?,
            None => Mask::Rect(area.intersection(output)?),
        };
        let bounds = mask.bounds();
        let local = Area::new(bounds.loc - area.loc, bounds.size);
        if super::surface::surface_opaque(element, self.scale.into())
            .iter()
            .any(|r| r.contains_rect(local))
        {
            return None;
        }
        let pixels = |size: Size<i32, Physical>| i64::from(size.w) * i64::from(size.h);
        let effect_pixels = pixels(
            footprint(bounds, self.scale)
                .intersection(output)
                .unwrap()
                .size,
        );
        if policy.xray && !xray::budget_allows(self.xray_pixels, effect_pixels, pixels(output.size))
        {
            return None;
        }
        let effect = Blur::new(
            element.id(),
            mask,
            bounds,
            output,
            self.output,
            self.scale,
            *policy,
        );
        let total = self.pixels + pixels(effect.bounds.size);
        if total > 4 * pixels(output.size) {
            return None;
        }
        self.pixels = total;
        if policy.xray {
            self.xray_pixels += effect_pixels;
            self.xray_count += 1;
        }
        self.count += 1;
        self.xray |= policy.xray;
        Some(effect)
    }
}

// The tracker sees the padded capture rectangle, not the visible pixels of
// the filter. Only the latter can make a hidden wallpaper a frame consumer.
pub(super) fn mark_sampled(elements: &[FrameElement], states: &mut RenderElementStates) {
    let mut visible = Vec::new();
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
            visible = background.mark_sampled(blur, elements, index, states, visible);
        }
    }
}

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
    scale: f64,
    policy: BackgroundEffect,
    background: Option<Backdrop>,
    output: Output,
    xray_commit: Option<CommitCounter>,
    shared_xray: bool,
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
        let mask = self.mask.commit(self.scale, self.policy);
        let xray_commit = self.output.current_mode().map(|mode| {
            let area = Area::from_size(self.output.current_transform().transform_size(mode.size));
            background.commit(0.into(), area)
        });
        Some(Self {
            id: self.id.clone(),
            commit: background.commit(mask, self.bounds),
            bounds: self.bounds,
            mask: self.mask.clone(),
            scale: self.scale,
            policy: self.policy,
            background: Some(background),
            output: self.output.clone(),
            xray_commit,
            shared_xray: self.shared_xray,
        })
    }

    fn new(
        id: &Id,
        mask: Mask,
        bounds: Area,
        output: Area,
        output_handle: &Output,
        scale: f64,
        policy: BackgroundEffect,
    ) -> Self {
        // Damage immediately outside the mask also changes filtered pixels.
        // Include the filter footprint (four half-resolution texels plus
        // interpolation) in the capture, but never in the visible mask.
        let bounds = footprint(bounds, scale).intersection(output).unwrap();
        Self {
            id: id.namespaced(1),
            commit: mask.commit(scale, policy),
            policy,
            background: None,
            bounds,
            mask,
            scale,
            output: output_handle.clone(),
            xray_commit: None,
            shared_xray: false,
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
        self.mask
            .rects()
            .iter()
            .map(|rect| Area::new(rect.loc - self.bounds.loc, rect.size))
            .collect()
    }

    fn is_framebuffer_effect(&self) -> bool {
        true
    }
}

// Smithay keeps a separate cache per output damage tracker and effect ID for
// the local crop and filter. The output-owned shared backdrop is content-keyed
// and privacy-keyed, so display and screencopy can reuse only identical pixels.
struct Textures {
    context: Id,
    xray: Option<XrayKey>,
    backdrop: GlesTexture,
    horizontal: GlesTexture,
}

type Cache = RefCell<Option<Textures>>;

fn filter(
    frame: &mut GlesFrame<'_, '_>,
    texture: &GlesTexture,
    dst: Area,
    damage: &[Area],
    axis: [f32; 2],
    finish_color: [f32; 2],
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
    let kernel = [axis[0] * x, axis[1] * y, 0.5 * x, 0.5 * y];
    frame.render_texture_from_to(
        texture,
        Source::from_size(texture.size().to_f64()),
        dst,
        damage,
        &[],
        frame.transformation().invert(),
        1.,
        Some(&shader),
        &[
            Uniform::new("kernel", kernel),
            Uniform::new("finish_color", finish_color),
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
        if cache
            .as_ref()
            .is_none_or(|pair| pair.context != *context || pair.backdrop.size() != size)
        {
            let context = context.clone();
            let mut renderer = frame.renderer();
            *cache = Some(Textures {
                context,
                xray: None,
                backdrop: renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?,
                horizontal: renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?,
            });
        }
        let textures = cache.as_mut().unwrap();
        let key = self.xray_key(dst, frame.transformation());
        refresh(&mut textures.xray, key, || {
            if self.shared_xray
                && let Some(background) = &self.background
            {
                xray::copy_shared(
                    frame,
                    &self.output,
                    background,
                    self.xray_commit,
                    src,
                    half,
                    &mut textures.backdrop,
                )?;
            } else if let Some(background) = &self.background {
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
        )
    }
}
