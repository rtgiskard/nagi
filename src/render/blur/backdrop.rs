use std::{
    hash::{DefaultHasher, Hash, Hasher},
    rc::Rc,
};

use smithay::backend::renderer::element::surface::WaylandSurfaceTexture;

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

    fn visible(&self, bounds: Area) -> impl Iterator<Item = &Layer> {
        self.layers[..self.count]
            .iter()
            .filter(move |layer| !(self.capture && layer.private) && layer.dst.overlaps(bounds))
    }

    pub(super) fn for_capture(&self, bounds: Area) -> Option<Self> {
        self.visible(bounds)
            .any(|layer| layer.private)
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
            layer.key.hash(&mut key);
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
        let ratio = canvas.size.to_f64() / bounds.size.to_f64();
        let project = |p: Point<i32, _>| (p - bounds.loc).to_f64().upscale(ratio).to_i32_round();
        for layer in self.visible(bounds) {
            let dst = Area::from_extremities(
                project(layer.dst.loc),
                project(layer.dst.loc + layer.dst.size),
            );
            let Some(mut damage) = dst.intersection(canvas).filter(|r| !r.is_empty()) else {
                continue;
            };
            damage.loc -= dst.loc;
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
        assert_eq!(commit(&capture), commit(&before.below(3)));
        assert_ne!(commit(&capture), commit(&before.below(5)));
    }
}
