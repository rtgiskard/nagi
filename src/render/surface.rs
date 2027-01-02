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

pub(super) struct CropShader(pub(super) GlesTexProgram);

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

pub(super) fn full_source(src: Source, size: Size<i32, Buffer>) -> bool {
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

pub(super) fn surface_damage(
    surface: &WaylandSurfaceRenderElement<GlesRenderer>,
    scale: Scale<f64>,
    commit: Option<CommitCounter>,
) -> DamageSet<i32, Physical> {
    let damage = surface.damage_since(scale, commit);
    if damage.is_empty() {
        return damage;
    }
    let dst = surface.geometry(scale).size;
    if damage[..] == [Area::from_size(dst)] {
        return damage;
    }
    filtered_damage(damage, surface.src(), surface.transform(), dst)
}

fn filtered_damage(
    damage: DamageSet<i32, Physical>,
    src: Source,
    transform: Transform,
    dst: Size<i32, Physical>,
) -> DamageSet<i32, Physical> {
    let src = transform.transform_size(src.size);
    if f64::from(dst.w) <= src.w && f64::from(dst.h) <= src.h {
        return damage;
    }
    // Smithay rounds projected damage outwards. Linear filtering reaches
    // another half source texel, but the next pixel center is already half
    // a destination pixel beyond that rounded edge.
    let pad = |d: i32, s: f64| ((f64::from(d) / s - 1.) * 0.5).ceil() as i32;
    let pad = smithay::utils::Point::from((pad(dst.w, src.w), pad(dst.h, src.h)));
    let bounds = Area::from_size(dst);
    damage
        .into_iter()
        .map(|r| {
            Area::from_extremities(
                (r.loc - pad).constrain(bounds),
                (r.loc + r.size + pad).constrain(bounds),
            )
        })
        .collect()
}

pub(super) fn surface_opaque(
    surface: &WaylandSurfaceRenderElement<GlesRenderer>,
    scale: Scale<f64>,
) -> OpaqueRegions<i32, Physical> {
    // At fractional scales Smithay rounds the origin and extent separately.
    // Use unit-scale regions and project both edges onto the actual pixels.
    let opaque = surface.opaque_regions(1.0.into());
    if opaque.is_empty() {
        return opaque;
    }
    let unit = surface.geometry(1.0.into()).size;
    let dst = surface.geometry(scale).size;
    if opaque[..] == [Area::from_size(unit)] {
        return OpaqueRegions::from_slice(&[Area::from_size(dst)]);
    }
    // Rounding a negative half-pixel origin and a positive end away from
    // zero can add a pixel even at unit scale. Don't trust partial extents.
    if unit != surface.view().dst.to_physical(1) {
        return OpaqueRegions::default();
    }
    project_opaque(opaque, unit, dst, surface.src(), surface.transform())
}

fn project_opaque(
    opaque: OpaqueRegions<i32, Physical>,
    unit: Size<i32, Physical>,
    dst: Size<i32, Physical>,
    src: Source,
    transform: Transform,
) -> OpaqueRegions<i32, Physical> {
    let aligned = src.loc.x.fract() == 0. && src.loc.y.fract() == 0.;
    let texels = transform.transform_size(src.size);
    let axis = |logical: i32, pixels: i32, texels: f64| {
        let scale = f64::from(pixels) / f64::from(logical);
        // Across an integral texel edge, the last transparent texel can
        // influence half a texel inside. For a fractional edge allow a full
        // texel. Outer edges are clamped by the sampler or crop shader.
        let reach = if aligned && texels % f64::from(logical) == 0. {
            0.5
        } else {
            1.
        };
        let inset = (reach * f64::from(pixels) / texels - 0.5).max(0.);
        move |start: i32, len: i32| {
            let end = start + len;
            let first = if start == 0 {
                0
            } else {
                (f64::from(start) * scale + inset).ceil() as i32
            };
            let last = if end == logical {
                pixels
            } else {
                (f64::from(end) * scale - inset).floor() as i32
            };
            (first, last)
        }
    };
    let x = axis(unit.w, dst.w, texels.w);
    let y = axis(unit.h, dst.h, texels.h);
    opaque
        .iter()
        .filter_map(|r| {
            let (left, right) = x(r.loc.x, r.size.w);
            let (top, bottom) = y(r.loc.y, r.size.h);
            (left < right && top < bottom)
                .then(|| Area::from_extremities((left, top), (right, bottom)))
        })
        .take(16)
        .collect()
}

pub(crate) struct Surface(pub(super) WaylandSurfaceRenderElement<GlesRenderer>);

impl From<WaylandSurfaceRenderElement<GlesRenderer>> for Surface {
    fn from(surface: WaylandSurfaceRenderElement<GlesRenderer>) -> Self {
        Self(surface)
    }
}

impl From<WaylandSurfaceRenderElement<GlesRenderer>> for FrameElement {
    fn from(surface: WaylandSurfaceRenderElement<GlesRenderer>) -> Self {
        Self::Surface(surface.into())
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
        // The scanout plane cannot guarantee the crop shader's sample clamp.
        if self.cropped_texture(self.src()).is_some() {
            return None;
        }
        self.0.underlying_storage(renderer)
    }
}

// Keep Smithay's surface identity, commit history and plane metadata intact.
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
        surface_damage(&self.0, scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        surface_opaque(&self.0, scale)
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
    fn partial_damage_covers_every_interpolated_column_without_repainting_the_surface() {
        // Only source columns 4..8 change. At 125%, projected columns 5..10
        // miss the two neighbors that still sample those texels.
        for width in [15, 96] {
            let src = Source::from_size((12., 12.).into());
            let patch = Area::new((width / 3, 0).into(), (width / 3, 12).into());
            let damage = filtered_damage(
                DamageSet::from_slice(&[patch]),
                src,
                Transform::Normal,
                (width, 12).into(),
            );
            for x in 0..width {
                let sample = (f64::from(x) + 0.5) * 12. / f64::from(width);
                let changed = sample > 3.5 && sample < 8.5;
                assert_eq!(damage.iter().any(|r| r.contains((x, 6))), changed);
            }
        }
    }

    #[test]
    fn damage_uses_the_rotated_crop_and_stays_inside_the_destination() {
        let src = Source::new((0.25, 0.5).into(), (8., 12.).into());
        let damage = |height| {
            let patch = Area::new((3, height - 4).into(), (4, 4).into());
            filtered_damage(
                DamageSet::from_slice(&[patch]),
                src,
                Transform::Flipped90,
                (12, height).into(),
            )
        };
        assert_eq!(&damage(8)[..], &[Area::new((3, 4).into(), (4, 4).into())]);
        assert_eq!(&damage(16)[..], &[Area::new((3, 11).into(), (4, 5).into())]);
    }

    #[test]
    fn partial_opacity_excludes_translucent_samples_but_keeps_clamped_edges() {
        let strip = Area::new((2, 0).into(), (2, 12).into());
        let regions = |width| {
            project_opaque(
                OpaqueRegions::from_slice(&[strip]),
                (12, 12).into(),
                (width, 15).into(),
                Source::from_size((12., 12.).into()),
                Transform::Normal,
            )
        };
        // At 125%, x=4 and x=5 both mix in the transparent texel at x=4.
        assert_eq!(
            &regions(15)[..],
            &[Area::new((3, 0).into(), (1, 15).into())]
        );
        assert_eq!(
            &regions(12)[..],
            &[Area::new((2, 0).into(), (2, 15).into())]
        );
    }

    #[test]
    fn rotated_viewport_does_not_hide_the_backdrop_under_filtered_edges() {
        let strip = Area::new((2, 2).into(), (8, 8).into());
        let opaque = project_opaque(
            OpaqueRegions::from_slice(&[strip]),
            (12, 12).into(),
            (12, 12).into(),
            Source::new((0.5, 0.).into(), (6., 24.).into()),
            Transform::_90,
        );
        assert_eq!(&opaque[..], &[Area::new((2, 4).into(), (8, 4).into())]);
    }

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
