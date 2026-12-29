use smithay::{
    backend::renderer::{
        Texture,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
        },
        gles::{
            GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform, UniformName,
            UniformType,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

use super::FrameElement;

struct CropShader(GlesTexProgram);

pub(crate) fn init_crop_shader(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let program = renderer.compile_custom_texture_shader(
        include_str!("crop.frag"),
        &[UniformName::new("bounds", UniformType::_4f)],
    )?;
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| CropShader(program));
    Ok(())
}

type Source = Rectangle<f64, Buffer>;
type Area = Rectangle<i32, Physical>;

fn full_source(src: Source, size: Size<i32, Buffer>) -> bool {
    src == Rectangle::from_size(size.to_f64())
}

// Clamp to the centers of the first and last texels intersecting the source.
// Fractional edges may include part of a texel, even for a subpixel crop.
// Smithay has already applied buffer scale and transform to src, but flips
// inverted textures later, in the texture matrix.
pub(super) fn sample_bounds(src: Source, size: Size<i32, Buffer>, inverted: bool) -> [f32; 4] {
    let size = size.to_f64();
    let end = src.loc + src.size.to_point();
    let left = src.loc.x.floor() + 0.5;
    let right = end.x.ceil() - 0.5;
    let mut top = src.loc.y.floor() + 0.5;
    let mut bottom = end.y.ceil() - 0.5;
    if inverted {
        (top, bottom) = (size.h - bottom, size.h - top);
    }
    [
        (left / size.w) as f32,
        (top / size.h) as f32,
        (right / size.w) as f32,
        (bottom / size.h) as f32,
    ]
}

pub(crate) struct Surface(WaylandSurfaceRenderElement<GlesRenderer>);

impl From<WaylandSurfaceRenderElement<GlesRenderer>> for FrameElement {
    fn from(surface: WaylandSurfaceRenderElement<GlesRenderer>) -> Self {
        Self::Surface(Surface(surface))
    }
}

impl Surface {
    fn cropped_texture(&self, src: Source) -> Option<&GlesTexture> {
        match self.0.texture() {
            WaylandSurfaceTexture::Texture(tex) if !full_source(src, tex.size()) => Some(tex),
            _ => None,
        }
    }
}

impl FrameElement {
    pub(crate) fn is_cropped(&self) -> bool {
        matches!(self, Self::Surface(s) if s.cropped_texture(s.src()).is_some())
    }
}

impl RenderElement<GlesRenderer> for Surface {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Source,
        dst: Area,
        damage: &[Area],
        opaque_regions: &[Area],
        cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let Some(texture) = self.cropped_texture(src) else {
            return self.0.draw(frame, src, dst, damage, opaque_regions, cache);
        };
        let bounds = sample_bounds(src, texture.size(), texture.is_y_inverted());
        let program = frame
            .egl_context()
            .user_data()
            .get::<CropShader>()
            .expect("crop shader initialized with renderer")
            .0
            .clone();
        frame.render_texture_from_to(
            texture,
            src,
            dst,
            damage,
            opaque_regions,
            self.transform(),
            self.alpha(),
            Some(&program),
            &[Uniform::new("bounds", bounds)],
        )
    }

    fn underlying_storage(&self, renderer: &mut GlesRenderer) -> Option<UnderlyingStorage<'_>> {
        self.0.underlying_storage(renderer)
    }
}

// Keep Smithay's surface identity, damage history and plane metadata intact.
impl Element for Surface {
    fn id(&self) -> &Id {
        self.0.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.0.current_commit()
    }

    fn geometry(&self, scale: Scale<f64>) -> Area {
        self.0.geometry(scale)
    }

    fn src(&self) -> Source {
        self.0.src()
    }

    fn transform(&self) -> Transform {
        self.0.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.0.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.0.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.0.alpha()
    }

    fn kind(&self) -> Kind {
        self.0.kind()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::Logical;

    #[test]
    fn cursor_plane_copy_requires_the_whole_buffer_even_at_the_origin() {
        let source = Rectangle::from_size((16.0, 16.0).into());
        assert!(!full_source(source, (64, 64).into()));
        assert!(!full_source(source, (16, 32).into()));
        assert!(full_source(source, (16, 16).into()));
        let scaled = Rectangle::<f64, Logical>::from_size((16.0, 16.0).into()).to_buffer(
            2.0,
            Transform::Normal,
            &(16.0, 16.0).into(),
        );
        assert!(full_source(scaled, (32, 32).into()));
    }

    #[test]
    fn upscaled_viewport_excludes_neighboring_texels_on_all_sides() {
        let src = Source::new((4., 8.).into(), (32., 24.).into());
        let [left, top, right, bottom] = sample_bounds(src, (64, 64).into(), false);
        let sample = |pixel: i32, start: f32, min: f32, max: f32| {
            (start + (pixel as f32 + 0.5) / 1.25).clamp(min * 64., max * 64.)
        };
        assert_eq!(sample(0, 4., left, right), 4.5);
        assert_eq!(sample(39, 4., left, right), 35.5);
        assert_eq!(sample(0, 8., top, bottom), 8.5);
        assert_eq!(sample(29, 8., top, bottom), 31.5);
        assert_eq!(sample(1, 4., left, right), 5.2);
    }

    #[test]
    fn inverted_fractional_crop_preserves_partial_texels_and_a_subpixel_row() {
        let src = Source::new((1.75, 2.25).into(), (2.5, 0.25).into());
        assert_eq!(
            sample_bounds(src, (8, 16).into(), true),
            [1.5 / 8., 13.5 / 16., 4.5 / 8., 13.5 / 16.]
        );
    }
}
