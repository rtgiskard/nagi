use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, BlitFrame, Frame, FrameContext, Offscreen, Renderer, Texture, TextureFilter,
            element::{Element, Id, Kind, RenderElement, surface::WaylandSurfaceRenderElement},
            gles::{
                GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform,
                UniformName, UniformType,
            },
            utils::{CommitCounter, DamageSet},
        },
    },
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
    wayland::{background_effect::BackgroundEffectSurfaceCachedState, compositor::SurfaceData},
};
use std::cell::RefCell;

use super::FrameElement;
use region::Mask;

mod region;
#[cfg(test)]
mod tests;

type Area = Rectangle<i32, Physical>;
type Source = Rectangle<f64, Buffer>;

struct Shader(GlesTexProgram);

pub(crate) fn init_blur_shader(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let shader = renderer.compile_custom_texture_shader(
        include_str!("blur.frag"),
        &[UniformName::new("kernel", UniformType::_4f)],
    )?;
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| Shader(shader));
    Ok(())
}

// One budget per output scene, in stacking order. Do not query the mode,
// allocate a region or touch the GPU unless a mapped layer requested blur.
pub(super) struct Layers<'a> {
    output: &'a Output,
    scale: f64,
    count: usize,
    pixels: i64,
}

impl<'a> Layers<'a> {
    pub(super) fn new(output: &'a Output, scale: f64) -> Self {
        Self {
            output,
            scale,
            count: 0,
            pixels: 0,
        }
    }

    pub(super) fn append_tree(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &mut Vec<FrameElement>,
        root: &WlSurface,
        origin: Point<i32, Physical>,
    ) {
        crate::scene::visit_tree(root, origin, self.scale, |surface, states, area, rect| {
            match WaylandSurfaceRenderElement::from_surface(
                renderer,
                surface,
                states,
                rect.loc,
                1.,
                Kind::Unspecified,
            ) {
                Ok(Some(element)) => {
                    let effect = self.effect(states, &element, area);
                    // Front to back: capture before this surface, after all
                    // lower siblings, even for synchronized subsurfaces.
                    elements.push(element.into());
                    elements.extend(effect.map(FrameElement::Blur));
                }
                Ok(None) => {}
                Err(error) => eprintln!("nagi: failed to import layer surface: {error}"),
            }
            None::<()>
        });
    }

    fn effect(
        &mut self,
        states: &SurfaceData,
        element: &WaylandSurfaceRenderElement<GlesRenderer>,
        area: Area,
    ) -> Option<Blur> {
        if self.count >= 32
            || !states
                .cached_state
                .has::<BackgroundEffectSurfaceCachedState>()
        {
            return None;
        }
        let mut state = states
            .cached_state
            .get::<BackgroundEffectSurfaceCachedState>();
        let region = state.current().blur_region.as_ref()?;
        let mode = self.output.current_mode()?;
        let output = Area::from_size(self.output.current_transform().transform_size(mode.size));
        let mask = Mask::new(region, element.view().dst, area, output)?;
        let bounds = mask.bounds();
        let local = Area::new(bounds.loc - area.loc, bounds.size);
        if super::surface::surface_opaque(element, self.scale.into())
            .iter()
            .any(|r| r.contains_rect(local))
        {
            return None;
        }
        let effect = Blur::new(element.id(), mask, bounds, output, self.scale);
        let pixels = |size: Size<i32, Physical>| i64::from(size.w) * i64::from(size.h);
        let total = self.pixels + pixels(effect.bounds.size);
        if total > 4 * pixels(output.size) {
            return None;
        }
        self.pixels = total;
        self.count += 1;
        Some(effect)
    }
}

pub(crate) struct Blur {
    id: Id,
    commit: CommitCounter,
    bounds: Area,
    mask: Mask,
    scale: f32,
}

impl Blur {
    fn new(id: &Id, mask: Mask, mut bounds: Area, output: Area, scale: f64) -> Self {
        // Damage immediately outside the mask also changes filtered pixels.
        // Include the filter footprint (four half-resolution texels plus
        // interpolation) in the capture, but never in the visible mask.
        let pad = (8. * scale).ceil() as i32 + 2;
        bounds.loc -= Point::from((pad, pad));
        bounds.size += Size::from((2 * pad, 2 * pad));
        let bounds = bounds.intersection(output).unwrap();
        Self {
            id: id.namespaced(1),
            commit: mask.commit(scale),
            bounds,
            mask,
            scale: scale as f32,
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

    fn is_framebuffer_effect(&self) -> bool {
        true
    }
}

// Smithay keeps a separate cache per output damage tracker and effect ID.
// Removing the element (including on lock) retires both textures. Screencopy
// renders with its own tracker and can never seed the display's cache.
struct Textures {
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
        &[Uniform::new("kernel", kernel)],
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
        if cache
            .as_ref()
            .is_none_or(|pair| pair.backdrop.size() != size)
        {
            let mut renderer = frame.renderer();
            *cache = Some(Textures {
                backdrop: renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?,
                horizontal: renderer.as_mut().create_buffer(Fourcc::Abgr8888, size)?,
            });
        }
        let textures = cache.as_mut().unwrap();
        {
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
            [self.scale, 0.],
        )?;
        let _ = pass.finish()?;
        Ok(())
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
        filter(frame, &textures.horizontal, dst, &clipped, [0., self.scale])
    }
}
