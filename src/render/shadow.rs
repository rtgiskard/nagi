use std::hash::{DefaultHasher, Hash, Hasher};

use smithay::{
    backend::renderer::{
        Color32F,
        element::{Element, Id, RenderElement},
        gles::{
            GlesError, GlesFrame, GlesPixelProgram, GlesRenderer, Uniform, UniformName, UniformType,
        },
        utils::CommitCounter,
    },
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, user_data::UserDataMap},
};

type Area = Rectangle<i32, Physical>;
type Source = Rectangle<f64, Buffer>;

struct ShadowShader(GlesPixelProgram);

pub(crate) fn init_shadow_shaders(renderer: &mut GlesRenderer) -> Result<(), GlesError> {
    let program = renderer.compile_custom_pixel_shader(
        include_str!("shadow.frag"),
        &[
            UniformName::new("shape", UniformType::_4f),
            UniformName::new("offset", UniformType::_2f),
            UniformName::new("radius", UniformType::_1f),
            UniformName::new("spread", UniformType::_1f),
            UniformName::new("softness", UniformType::_1f),
            UniformName::new("fill", UniformType::_4f),
        ],
    )?;
    renderer
        .egl_context()
        .user_data()
        .insert_if_missing(|| ShadowShader(program));
    Ok(())
}

// Physical pixels and premultiplied color, like Border.
pub(super) struct ShadowStyle {
    pub softness: f32,
    pub spread: f32,
    pub offset: Point<i32, Physical>,
    pub color: Color32F,
}

impl ShadowStyle {
    fn bounds(&self, outer: Area) -> Area {
        let mut bounds = outer;
        bounds.loc += self.offset;
        let short = outer.size.w.min(outer.size.h) as f32;
        if short + 2.0 * self.spread <= 0.0 {
            return Area::default();
        }
        // Round out only after combining the signed spread and falloff.
        let pad = (self.spread + self.softness).ceil() as i32;
        bounds.loc.x -= pad;
        bounds.loc.y -= pad;
        bounds.size.w += 2 * pad;
        bounds.size.h += 2 * pad;
        bounds
    }
}

pub(crate) struct Shadow {
    id: Id,
    commit: CommitCounter,
    bounds: Area,
    shape: [f32; 4],
    radius: f32,
    style: ShadowStyle,
}

impl Shadow {
    pub(super) fn new(
        id: Id,
        outer: Area,
        radius: f32,
        mut style: ShadowStyle,
        band: Option<Area>,
    ) -> Option<Self> {
        // Even a hard edge needs one pixel of antialiasing.
        style.softness = style.softness.max(0.5);
        let bounds = style.bounds(outer);
        let bounds = match band {
            Some(band) => bounds.intersection(band)?,
            None => bounds,
        };
        let w = outer.size.w as f32 * 0.5;
        let h = outer.size.h as f32 * 0.5;
        let x = (outer.loc.x - bounds.loc.x) as f32 + w;
        let y = (outer.loc.y - bounds.loc.y) as f32 + h;
        let shape = [x, y, w, h];
        let radius = radius.max(0.0).min(w.min(h));
        // A preview can move inside a fixed clip without changing `bounds`.
        // Track the shader's local inputs, not unrelated window policy edits.
        let mut key = DefaultHasher::new();
        shape.map(f32::to_bits).hash(&mut key);
        [radius, style.softness, style.spread]
            .map(f32::to_bits)
            .hash(&mut key);
        [style.offset.x, style.offset.y].hash(&mut key);
        style.color.components().map(f32::to_bits).hash(&mut key);
        Some(Self {
            id,
            commit: (key.finish() as usize).into(),
            bounds,
            shape,
            radius,
            style,
        })
    }
}

impl Element for Shadow {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn geometry(&self, _scale: Scale<f64>) -> Area {
        self.bounds
    }

    fn src(&self) -> Source {
        Source::from_size((self.bounds.size.w as f64, self.bounds.size.h as f64).into())
    }

    fn alpha(&self) -> f32 {
        self.style.color.a()
    }
}

impl RenderElement<GlesRenderer> for Shadow {
    fn draw(
        &self,
        frame: &mut GlesFrame<'_, '_>,
        _src: Source,
        dst: Area,
        damage: &[Area],
        _opaque_regions: &[Area],
        _cache: Option<&UserDataMap>,
    ) -> Result<(), GlesError> {
        let program = frame
            .egl_context()
            .user_data()
            .get::<ShadowShader>()
            .expect("shadow shader initialized with renderer")
            .0
            .clone();
        let size: Size<i32, Buffer> = (dst.size.w, dst.size.h).into();
        let offset = self.style.offset;
        frame.render_pixel_shader_to(
            &program,
            Source::from_size(size.to_f64()),
            dst,
            size,
            Some(damage),
            1.0,
            &[
                Uniform::new("shape", self.shape),
                Uniform::new("offset", [offset.x as f32, offset.y as f32]),
                Uniform::new("radius", self.radius),
                Uniform::new("spread", self.style.spread),
                Uniform::new("softness", self.style.softness),
                Uniform::new("fill", self.style.color.components()),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use smithay::utils::Transform;

    use super::*;

    #[test]
    fn clipped_shadow_damage_tracks_local_motion_and_paint() {
        use smithay::backend::renderer::damage::OutputDamageTracker;
        let id = Id::new();
        let clip = Area::new((0, 30).into(), (200, 40).into());
        let mut tracker = OutputDamageTracker::new((200, 120), 1., Transform::Normal);
        let mut damaged = |y, color| {
            let outer = Area::new((30, y).into(), (80, 40).into());
            let style = ShadowStyle {
                softness: 16.,
                spread: 0.,
                offset: Point::default(),
                color,
            };
            let shadow = Shadow::new(id.clone(), outer, 6., style, Some(clip)).unwrap();
            tracker.damage_output(1, &[shadow]).unwrap().0.is_some()
        };
        assert!(damaged(30, Color32F::BLACK));
        assert!(!damaged(30, Color32F::BLACK));
        assert!(damaged(34, Color32F::BLACK));
        assert!(!damaged(34, Color32F::BLACK));
        assert!(damaged(34, [1., 0., 0., 1.].into()));
    }

    #[test]
    fn shadow_bounds_follow_offset_and_round_fractional_falloff_outward() {
        let outer = Area::new((10, 20).into(), (31, 15).into());
        let mut style = ShadowStyle {
            softness: 4.5,
            spread: 1.75,
            offset: (-3, 5).into(),
            color: Color32F::BLACK,
        };
        assert_eq!(
            style.bounds(outer),
            Area::new((0, 18).into(), (45, 29).into())
        );
        style.spread = -6.0;
        assert_eq!(
            style.bounds(outer),
            Area::new((8, 26).into(), (29, 13).into())
        );
        style.spread = -7.5;
        assert!(style.bounds(outer).size.is_empty());
    }
}
