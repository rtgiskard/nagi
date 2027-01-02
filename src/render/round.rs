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

use std::hash::{DefaultHasher, Hash, Hasher};

use super::surface::sample_bounds;
use crate::config::paint::{Paint, RelativeTo};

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
            UniformName::new("end_color", UniformType::_4f),
            UniformName::new("gradient", UniformType::_3f),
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

#[derive(Clone, Copy)]
pub(super) struct Shape {
    rect: Area,
    radius: f32,
}

impl Shape {
    pub(super) fn new(rect: Area, radius: f32) -> Self {
        let limit = rect.size.w.min(rect.size.h).max(0) as f32 * 0.5;
        Self {
            rect,
            radius: radius.max(0.0).min(limit),
        }
    }

    pub(super) fn bounds(&self) -> [f32; 4] {
        let w = self.rect.size.w as f32 * 0.5;
        let h = self.rect.size.h as f32 * 0.5;
        [self.rect.loc.x as f32 + w, self.rect.loc.y as f32 + h, w, h]
    }

    pub(super) fn radius(&self) -> f32 {
        self.radius
    }

    // The rectangular clip has already been applied. Only elements reaching
    // a corner need a mask, expressed relative to their own draw destination.
    pub(super) fn corner_clip(rect: Area, radius: f32, visible: Area, dst: Area) -> Option<Self> {
        if radius <= 0. {
            return None;
        }
        let mut shape = Self::new(rect, radius);
        let inset = shape.radius.ceil() as i32;
        let near = visible.loc - rect.loc;
        let far = rect.size - visible.size;
        if (near.x >= inset && far.w - near.x >= inset)
            || (near.y >= inset && far.h - near.y >= inset)
        {
            return None;
        }
        shape.rect.loc -= dst.loc;
        Some(shape)
    }

    pub(super) fn hash(&self, key: &mut impl Hasher) {
        self.bounds().map(f32::to_bits).hash(key);
        self.radius.to_bits().hash(key);
    }

    // Three non-overlapping strips exclude every potentially translucent corner.
    pub(super) fn opaque_strips(&self) -> impl Iterator<Item = Area> {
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
        fill: &Fill,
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
                Uniform::new("fill", fill.from.components()),
                Uniform::new("end_color", fill.to.components()),
                Uniform::new("gradient", fill.gradient),
                Uniform::new("stroke", stroke),
            ],
        )
    }
}

fn buffer_size(dst: Area) -> Size<i32, Buffer> {
    (dst.size.w, dst.size.h).into()
}

pub(crate) struct RoundedSurface {
    id: Id,
    surface: WaylandSurfaceRenderElement<GlesRenderer>,
    shape: Shape,
    scale: Scale<f64>,
    band: Option<Area>,
}

impl RoundedSurface {
    fn clip(&self) -> Area {
        let mut rect = self.shape.rect;
        rect.loc += self.surface.geometry(self.scale).loc;
        rect
    }

    pub(super) fn background_sample(&self) -> (&WaylandSurfaceTexture<GlesRenderer>, Area, f32) {
        (self.surface.texture(), self.clip(), self.shape.radius)
    }

    pub(super) fn capture_mask(&self) -> (Id, Area) {
        // The same surface can have several copies. Namespacing replaces
        // the previous namespace, so include the projected identity here.
        let mut key = DefaultHasher::new();
        self.id.hash(&mut key);
        2u8.hash(&mut key);
        let area = self.geometry(self.scale).intersection(self.clip()).unwrap();
        (self.id.namespaced(key.finish() as usize), area)
    }

    // All subsurfaces in a tree share the same output-relative physical clip.
    // Store it relative to each element so relocating the draw target is safe.
    pub(super) fn new(
        surface: WaylandSurfaceRenderElement<GlesRenderer>,
        rect: Area,
        mut clip: Area,
        radius: f32,
        scale: f64,
        band: Option<Area>,
        workspace: Option<crate::layout::WorkspaceId>,
    ) -> Self {
        // Smithay otherwise sizes the surface at the output scale again when
        // querying geometry, damage and opaque regions after tree traversal.
        let scale = scale.into();
        clip.loc -= rect.loc;
        let band = band
            .filter(|band| !band.contains_rect(rect))
            .map(|mut band| {
                band.loc -= rect.loc;
                band
            });
        // Buffer damage cannot describe a compositor-only mask change. Key
        // the damage tracker by the local mask, not the window's position.
        let shape = Shape::new(clip, radius);
        let bounds = |r: Area| [r.loc.x, r.loc.y, r.size.w, r.size.h];
        let mut key = DefaultHasher::new();
        (
            workspace,
            bounds(clip),
            shape.radius.to_bits(),
            band.map(bounds),
        )
            .hash(&mut key);
        Self {
            id: surface.id().namespaced(key.finish() as usize),
            surface,
            shape,
            scale,
            band,
        }
    }
}

impl Element for RoundedSurface {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.surface.current_commit()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.surface.geometry(self.scale)
    }

    fn src(&self) -> Source {
        self.surface.src()
    }

    fn transform(&self) -> Transform {
        self.surface.transform()
    }

    fn damage_since(
        &self,
        _scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        let damage = super::surface::surface_damage(&self.surface, self.scale, commit);
        if damage.is_empty() {
            return damage;
        }
        let clip = match self.band {
            Some(band) => self.shape.rect.intersection(band),
            None => Some(self.shape.rect),
        };
        let Some(clip) = clip else {
            return DamageSet::default();
        };
        if clip.contains_rect(Area::from_size(self.geometry(self.scale).size)) {
            return damage;
        }
        damage
            .into_iter()
            .filter_map(|r| r.intersection(clip))
            .collect()
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let opaque = super::surface::surface_opaque(&self.surface, self.scale);
        self.shape
            .opaque_strips()
            .filter_map(|strip| match self.band {
                Some(band) => strip.intersection(band),
                None => Some(strip),
            })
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
        // Keep texture coordinates and the corner mask relative to the full
        // surface. Only restrict rasterization at workspace boundaries.
        let clipped: DamageSet<i32, Physical>;
        let damage = if let Some(band) = self.band {
            clipped = damage.iter().filter_map(|r| r.intersection(band)).collect();
            if clipped.is_empty() {
                return Ok(());
            }
            &clipped[..]
        } else {
            damage
        };
        // Interior copies still need their projected identity and scale, but
        // not a mask shader. Cropped textures require its sample clamp.
        let local = Area::from_size(dst.size);
        if self.shape.rect.contains_rect(local)
            && Shape::corner_clip(self.shape.rect, self.shape.radius, local, local).is_none()
            && let WaylandSurfaceTexture::Texture(texture) = self.surface.texture()
            && super::surface::full_source(src, texture.size())
        {
            return self
                .surface
                .draw(frame, src, dst, damage, opaque_regions, None);
        }
        self.shape.draw_surface(
            frame,
            self.surface.texture(),
            src,
            dst,
            damage,
            opaque_regions,
            self.transform(),
            self.alpha(),
        )
    }
}

impl Shape {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_surface(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        texture: &WaylandSurfaceTexture<GlesRenderer>,
        src: Source,
        dst: Area,
        damage: &[Area],
        opaque_regions: &[Area],
        transform: Transform,
        alpha: f32,
    ) -> Result<(), GlesError> {
        match texture {
            WaylandSurfaceTexture::Texture(texture) => {
                let bounds = sample_bounds(src, texture.size(), texture.is_y_inverted());
                let program = shaders(frame).texture.clone();
                frame.render_texture_from_to(
                    texture,
                    src,
                    dst,
                    damage,
                    opaque_regions,
                    transform,
                    alpha,
                    Some(&program),
                    &[
                        Uniform::new("shape", self.bounds()),
                        Uniform::new("radius", self.radius),
                        Uniform::new("bounds", bounds),
                    ],
                )
            }
            WaylandSurfaceTexture::SolidColor(color) => {
                self.draw_solid(frame, dst, damage, &Fill::solid(*color * alpha), 0.0)
            }
        }
    }
}

struct Fill {
    from: Color32F,
    to: Color32F,
    gradient: [f32; 3],
}

impl Fill {
    fn solid(color: Color32F) -> Self {
        Self {
            from: color,
            to: color,
            gradient: [0.; 3],
        }
    }

    fn interpolated(
        from: Paint,
        to: Paint,
        amount: f32,
        opacity: f32,
        rect: Area,
        viewport: Area,
        visible: Area,
    ) -> Option<Self> {
        let (from, to, gradient) = match (from, to) {
            (Paint::Solid(from), Paint::Solid(to)) => {
                let from = super::premultiplied(from, 1.);
                let to = super::premultiplied(to, 1.);
                ((from, from), (to, to), [0.; 3])
            }
            (
                Paint::Linear {
                    from: from_a,
                    to: from_b,
                    axis,
                    relative_to,
                },
                Paint::Linear {
                    from: to_a,
                    to: to_b,
                    axis: other_axis,
                    relative_to: other_relative,
                },
            ) if axis == other_axis && relative_to == other_relative => {
                let reference = match relative_to {
                    RelativeTo::Window => rect,
                    RelativeTo::WorkspaceView => viewport,
                };
                let w = reference.size.w as f32;
                let h = reference.size.h as f32;
                let span = (axis[0].abs() * w + axis[1].abs() * h).max(1.);
                let offset = visible.loc - reference.loc;
                let bias = 0.5
                    + (axis[0] * (offset.x as f32 - w * 0.5)
                        + axis[1] * (offset.y as f32 - h * 0.5))
                        / span;
                (
                    (
                        super::premultiplied(from_a, 1.),
                        super::premultiplied(from_b, 1.),
                    ),
                    (
                        super::premultiplied(to_a, 1.),
                        super::premultiplied(to_b, 1.),
                    ),
                    [axis[0] / span, axis[1] / span, bias],
                )
            }
            _ => return None,
        };
        let lerp = |a: Color32F, b: Color32F| {
            Color32F::new(
                (a.r() + (b.r() - a.r()) * amount) * opacity,
                (a.g() + (b.g() - a.g()) * amount) * opacity,
                (a.b() + (b.b() - a.b()) * amount) * opacity,
                (a.a() + (b.a() - a.a()) * amount) * opacity,
            )
        };
        Some(Self {
            from: lerp(from.0, to.0),
            to: lerp(from.1, to.1),
            gradient,
        })
    }

    fn new(paint: Paint, opacity: f32, rect: Area, viewport: Area, visible: Area) -> Option<Self> {
        use super::premultiplied;
        if opacity == 0. {
            return None;
        }
        Some(match paint {
            Paint::Solid(color) if color.0[3] == 0. => return None,
            Paint::Solid(color) => Self::solid(premultiplied(color, opacity)),
            Paint::Linear { from, to, .. } if from.0[3] == 0. && to.0[3] == 0. => return None,
            Paint::Linear {
                from,
                to,
                axis: [x, y],
                relative_to,
            } => {
                let reference = match relative_to {
                    RelativeTo::Window => rect,
                    RelativeTo::WorkspaceView => viewport,
                };
                // Project the reference rectangle onto the gradient axis. The
                // shader receives coordinates local to the visible element.
                let w = reference.size.w as f32;
                let h = reference.size.h as f32;
                let span = (x.abs() * w + y.abs() * h).max(1.);
                let offset = visible.loc - reference.loc;
                let bias = 0.5
                    + (x * (offset.x as f32 - w * 0.5) + y * (offset.y as f32 - h * 0.5)) / span;
                Self {
                    from: premultiplied(from, opacity),
                    to: premultiplied(to, opacity),
                    gradient: [x / span, y / span, bias],
                }
            }
        })
    }
}

pub(crate) struct Border {
    id: Id,
    outer: Area,
    shape: Shape,
    width: f32,
    fill: Fill,
}

impl Border {
    pub(super) fn new(
        id: &Id,
        rect: Area,
        viewport: Area,
        band: Option<Area>,
        radius: f32,
        stroke: super::Stroke,
        opacity: f32,
    ) -> Option<Self> {
        let outer = match band {
            Some(band) => rect.intersection(band)?,
            None => rect,
        };
        let shape = Shape::new(Area::new(rect.loc - outer.loc, rect.size), radius);
        let fill = Fill::new(stroke.paint, opacity, rect, viewport, outer)?;
        // Smithay tracks destination geometry. Identify the remaining local
        // shader inputs, not the scene epoch or the client's buffer commits.
        let mut key = DefaultHasher::new();
        // Smithay replaces rather than nests namespaces. Preserve the workspace.
        id.hash(&mut key);
        shape.bounds().map(f32::to_bits).hash(&mut key);
        [shape.radius, stroke.width]
            .map(f32::to_bits)
            .hash(&mut key);
        fill.gradient.map(f32::to_bits).hash(&mut key);
        fill.from.components().map(f32::to_bits).hash(&mut key);
        fill.to.components().map(f32::to_bits).hash(&mut key);
        Some(Self {
            id: id.namespaced(key.finish() as usize),
            outer,
            shape,
            width: stroke.width,
            fill,
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn interpolated(
        id: &Id,
        rect: Area,
        viewport: Area,
        band: Option<Area>,
        radius: f32,
        from: super::Stroke,
        to: super::Stroke,
        amount: f32,
        opacity: f32,
    ) -> Option<Self> {
        if from.width != to.width {
            return None;
        }
        let outer = match band {
            Some(band) => rect.intersection(band)?,
            None => rect,
        };
        let shape = Shape::new(Area::new(rect.loc - outer.loc, rect.size), radius);
        let fill =
            Fill::interpolated(from.paint, to.paint, amount, opacity, rect, viewport, outer)?;
        let mut key = DefaultHasher::new();
        shape.bounds().map(f32::to_bits).hash(&mut key);
        [shape.radius, from.width].map(f32::to_bits).hash(&mut key);
        fill.gradient.map(f32::to_bits).hash(&mut key);
        fill.from.components().map(f32::to_bits).hash(&mut key);
        fill.to.components().map(f32::to_bits).hash(&mut key);
        Some(Self {
            id: id.namespaced(key.finish() as usize),
            outer,
            shape,
            width: from.width,
            fill,
        })
    }
}

impl Element for Border {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.outer
    }

    fn src(&self) -> Source {
        Source::from_size(buffer_size(self.outer).to_f64())
    }

    fn alpha(&self) -> f32 {
        self.fill.from.a().max(self.fill.to.a())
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
        self.shape
            .draw_solid(frame, dst, damage, &self.fill, self.width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_gradients_keep_their_reference_and_endpoint_alpha() {
        use crate::config::windows::WindowColor;
        let rect = Area::new((50, 40).into(), (100, 80).into());
        let viewport = Area::from_size((200, 160).into());
        let clip = Area::new((75, 60).into(), (60, 40).into());
        for (relative, expected) in [
            (RelativeTo::Window, 0.25),
            (RelativeTo::WorkspaceView, 0.375),
        ] {
            let paint = Paint::linear(
                WindowColor([1., 0., 0., 0.]),
                WindowColor([0., 0., 1., 0.5]),
                90.,
                relative,
            );
            let border = Border::new(
                &Id::new(),
                rect,
                viewport,
                Some(clip),
                0.,
                crate::render::Stroke { width: 1., paint },
                0.5,
            )
            .unwrap();
            assert_eq!(border.fill.from.components(), [0.; 4]);
            assert_eq!(border.fill.to.components(), [0., 0., 0.25, 0.25]);
            assert!((border.fill.gradient[2] - expected).abs() < 1e-6);
            assert_eq!(border.alpha(), 0.25);
        }
    }

    #[test]
    fn damage_follows_visible_paint_not_unrelated_motion() {
        use crate::{config::windows::WindowColor, render::Stroke};
        use smithay::backend::renderer::damage::OutputDamageTracker;
        let id = Id::new();
        let rect = Area::new((40, 20).into(), (100, 80).into());
        let make = |x, alpha, width| {
            let paint = Paint::linear(
                WindowColor([1., 0., 0., 0.]),
                WindowColor([0., 1., 0., alpha]),
                90.,
                RelativeTo::WorkspaceView,
            );
            Border::new(
                &id,
                rect,
                Area::new((x, 0).into(), (200, 160).into()),
                None,
                4.,
                Stroke { width, paint },
                1.,
            )
        };
        assert!(make(0, 0., 1.).is_none());
        for width in [0., 2.] {
            let mut tracker = OutputDamageTracker::new((200, 160), 1., Transform::Normal);
            let mut damaged = |x| {
                tracker
                    .damage_output(1, &[make(x, 1., width).unwrap()])
                    .unwrap()
                    .0
                    .is_some()
            };
            assert!(damaged(0));
            assert!(!damaged(0));
            assert!(damaged(10));
            assert!(!damaged(10));
        }
    }

    #[test]
    fn interpolated_solid_colors_remain_premultiplied() {
        use crate::config::windows::WindowColor;
        let fill = Fill::interpolated(
            Paint::Solid(WindowColor([1., 0., 0., 0.5])),
            Paint::Solid(WindowColor([0., 0., 1., 1.])),
            0.5,
            0.5,
            Area::from_size((10, 10).into()),
            Area::from_size((10, 10).into()),
            Area::from_size((10, 10).into()),
        )
        .unwrap();
        assert_eq!(fill.from.components(), [0.125, 0., 0.25, 0.375]);
        assert_eq!(fill.to, fill.from);
    }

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
