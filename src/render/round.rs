use smithay::{
    backend::renderer::{
        Color32F, Texture,
        element::{
            Element, Id, Kind, RenderElement,
            surface::{WaylandSurfaceRenderElement, WaylandSurfaceTexture},
        },
        gles::{
            GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, GlesTexProgram, Uniform,
            UniformName, UniformType,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

use super::surface::sample_bounds;

type Area = Rectangle<i32, Physical>;
type Source = Rectangle<f64, Buffer>;

struct RoundShaders {
    texture: GlesTexProgram,
    solid: GlesPixelProgram,
}

pub(crate) fn init_round_shaders(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let texture = renderer.compile_custom_texture_shader(
        concat!(
            "#version 100\n//_DEFINES_\n#define TEXTURED\n",
            include_str!("round.frag")
        ),
        &[
            UniformName::new("shape", UniformType::_4f),
            UniformName::new("radius", UniformType::_1f),
            UniformName::new("bounds", UniformType::_4f),
        ],
    )?;
    let solid = renderer.compile_custom_pixel_shader(
        include_str!("round.frag"),
        &[
            UniformName::new("shape", UniformType::_4f),
            UniformName::new("radius", UniformType::_1f),
            UniformName::new("fill", UniformType::_4f),
            UniformName::new("stroke", UniformType::_1f),
        ],
    )?;
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| RoundShaders { texture, solid });
    Ok(())
}

fn shaders<'a>(frame: &'a GlesFrame<'_, '_>) -> &'a RoundShaders {
    frame
        .egl_context()
        .user_data()
        .get::<RoundShaders>()
        .expect("round shaders initialized with renderer")
}

struct Shape {
    rect: Area,
    radius: f32,
}

impl Shape {
    fn new(rect: Area, radius: f32) -> Self {
        let limit = rect.size.w.min(rect.size.h).max(0) as f32 * 0.5;
        Self {
            rect,
            radius: radius.max(0.0).min(limit),
        }
    }

    fn bounds(&self) -> [f32; 4] {
        let w = self.rect.size.w as f32 * 0.5;
        let h = self.rect.size.h as f32 * 0.5;
        [self.rect.loc.x as f32 + w, self.rect.loc.y as f32 + h, w, h]
    }

    // Three non-overlapping strips exclude every potentially translucent corner.
    fn opaque_strips(&self) -> impl Iterator<Item = Area> {
        let Area { loc, size } = self.rect;
        let inset = self.radius.ceil() as i32;
        let edge = inset.min(size.h / 2);
        let strip = |x, y, w, h| Area::new((loc.x + x, loc.y + y).into(), (w, h).into());
        [
            strip(0, inset, size.w, size.h - 2 * inset),
            strip(inset, 0, size.w - 2 * inset, edge),
            strip(inset, size.h - edge, size.w - 2 * inset, edge),
        ]
        .into_iter()
        .filter(|strip| !strip.size.is_empty())
    }

    fn draw_solid(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        dst: Area,
        damage: &[Area],
        color: Color32F,
        stroke: f32,
    ) -> Result<(), GlesError> {
        let size = buffer_size(dst);
        let program = shaders(frame).solid.clone();
        frame.render_pixel_shader_to(
            &program,
            Source::from_size(size.to_f64()),
            dst,
            size,
            Some(damage),
            1.0,
            &[
                Uniform::new("shape", self.bounds()),
                Uniform::new("radius", self.radius),
                Uniform::new("fill", color.components()),
                Uniform::new("stroke", stroke),
            ],
        )
    }
}

fn buffer_size(dst: Area) -> Size<i32, Buffer> {
    (dst.size.w, dst.size.h).into()
}

pub(crate) struct RoundedSurface {
    surface: WaylandSurfaceRenderElement<GlesRenderer>,
    shape: Shape,
}

impl RoundedSurface {
    // All subsurfaces in a tree share the same output-relative physical clip.
    // Store it relative to each element so relocating the draw target is safe.
    pub(super) fn new(
        surface: WaylandSurfaceRenderElement<GlesRenderer>,
        mut clip: Area,
        radius: f32,
        scale: f64,
    ) -> Self {
        clip.loc -= surface.geometry(scale.into()).loc;
        Self {
            surface,
            shape: Shape::new(clip, radius),
        }
    }
}

impl Element for RoundedSurface {
    fn id(&self) -> &Id {
        self.surface.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.surface.current_commit()
    }

    fn geometry(&self, scale: Scale<f64>) -> Area {
        self.surface.geometry(scale)
    }

    fn src(&self) -> Source {
        self.surface.src()
    }

    fn transform(&self) -> Transform {
        self.surface.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.surface.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let opaque = self.surface.opaque_regions(scale);
        self.shape
            .opaque_strips()
            .flat_map(|strip| opaque.iter().filter_map(move |r| r.intersection(strip)))
            .take(16) // Smithay's inline OpaqueRegions capacity; omitting opacity is safe.
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.surface.alpha()
    }

    fn kind(&self) -> Kind {
        self.surface.kind()
    }
}

// Deliberately do not expose underlying_storage: a plane bypasses the mask.
impl RenderElement<GlesRenderer> for RoundedSurface {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        src: Source,
        dst: Area,
        damage: &[Area],
        opaque_regions: &[Area],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        match self.surface.texture() {
            WaylandSurfaceTexture::Texture(texture) => {
                let bounds = sample_bounds(src, texture.size(), texture.is_y_inverted());
                let program = shaders(frame).texture.clone();
                frame.render_texture_from_to(
                    texture,
                    src,
                    dst,
                    damage,
                    opaque_regions,
                    self.transform(),
                    self.alpha(),
                    Some(&program),
                    &[
                        Uniform::new("shape", self.shape.bounds()),
                        Uniform::new("radius", self.shape.radius),
                        Uniform::new("bounds", bounds),
                    ],
                )
            }
            WaylandSurfaceTexture::SolidColor(color) => {
                self.shape
                    .draw_solid(frame, dst, damage, *color * self.alpha(), 0.0)
            }
        }
    }
}

pub(crate) struct Border {
    id: Id,
    commit: CommitCounter,
    outer: Area,
    shape: Shape,
    width: f32,
    color: Color32F,
}

impl Border {
    // Keep the id for the lifetime of the window. Advance the decoration commit
    // when the stroke or clip changes independently of the surface commit.
    pub(super) fn new(
        id: Id,
        commit: CommitCounter,
        outer: Area,
        radius: f32,
        width: f32,
        color: Color32F,
    ) -> Self {
        Self {
            id,
            commit,
            outer,
            shape: Shape::new(Area::from_size(outer.size), radius),
            width,
            color,
        }
    }
}

impl Element for Border {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.outer
    }

    fn src(&self) -> Source {
        Source::from_size(buffer_size(self.outer).to_f64())
    }

    fn alpha(&self) -> f32 {
        self.color.a()
    }
}

impl RenderElement<GlesRenderer> for Border {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Source,
        dst: Area,
        damage: &[Area],
        _opaque_regions: &[Area],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        if self.width <= 0.0 {
            return Ok(());
        }
        self.shape
            .draw_solid(frame, dst, damage, self.color, self.width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_radius_preserves_half_pixel_centers_on_offset_clips() {
        let rect = Area::new((-7, 4).into(), (15, 9).into());
        let shape = Shape::new(rect, 100.0);
        assert_eq!(shape.radius, 4.5);
        assert_eq!(shape.bounds(), [0.5, 8.5, 7.5, 4.5]);
    }

    #[test]
    fn fractional_corners_are_never_advertised_as_opaque() {
        let rect = Area::new((-2, 5).into(), (20, 16).into());
        let shape = Shape::new(rect, 3.5);
        let opaque = |x, y| shape.opaque_strips().any(|r| r.contains((x, y)));
        assert!(opaque(8, 5));
        assert!(opaque(-2, 13));
        for x in [-2, 17] {
            for y in [5, 20] {
                assert!(!opaque(x, y));
            }
        }
        assert!(!opaque(-3, 13));
    }
}
