mod theme;

use crate::{
    Result,
    render::{FrameElement, PhysicalCursorElement},
};
use resvg::tiny_skia;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Kind, RenderElementStates,
                memory::{MemoryBuffer, MemoryRenderBuffer},
                surface::render_elements_from_surface_tree,
            },
            gles::GlesRenderer,
        },
    },
    desktop::utils::{OutputPresentationFeedback, take_presentation_feedback_surface_tree},
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    output::Output,
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Physical, Point, Transform},
    wayland::compositor::with_states,
};
use std::{cell::RefCell, rc::Rc};

fn surface_origin(surface: &WlSurface, location: Point<f64, Logical>) -> Point<f64, Logical> {
    let hotspot = with_states(surface, |state| {
        state
            .data_map
            .get::<CursorImageSurfaceData>()
            .expect("cursor role")
            .lock()
            .unwrap()
            .hotspot
    });
    location - hotspot.to_f64()
}

impl crate::state::Nagi {
    pub(crate) fn sync_cursor_output(&mut self) {
        let cursor = match &self.backend {
            Some(crate::backend::Backend::Drm(direct)) => direct.cursor_surface().map(|surface| {
                let location = direct.devices.tablets.pen().map_or_else(
                    || {
                        self.seat
                            .get_pointer()
                            .expect("seat pointer")
                            .current_location()
                    },
                    |pen| pen.position,
                );
                (surface, surface_origin(surface, location))
            }),
            _ => None,
        };
        self.scene.set_cursor_tree(cursor);
    }
}

// During tablet input the pointer itself is stationary. A hidden pen still
// covers it, but has neither a visible position nor a visible tool identity.
#[derive(PartialEq)]
pub(super) enum Presentation {
    Hidden,
    Pointer,
    Pen(Point<f64, Logical>, Option<ObjectId>),
}

pub(super) struct Cursor {
    pub image: CursorImageStatus,
    arrow: Rc<Arrow>,
}

struct Arrow {
    source: theme::Source,
    size: u8,
    raster: RefCell<Option<Raster>>,
}

struct Raster {
    scale: f64,
    hotspot: Point<i32, Physical>,
    buffer: MemoryRenderBuffer,
}

impl Arrow {
    fn rasterize(&self, scale: f64) -> Raster {
        let svg = &self.source.tree;
        let size = svg.size();
        let target = (f64::from(self.size) * scale).round().max(1.);
        // Limit the shared ARGB raster to 1 MiB, preserving the aspect ratio and hotspot.
        let factor =
            (target / self.source.nominal).min(512. / f64::from(size.width().max(size.height())));
        let dimension = |v: f32| (f64::from(v) * factor).ceil().clamp(1., 512.) as i32;
        let (w, h) = (dimension(size.width()), dimension(size.height()));
        let mut memory = MemoryBuffer::new(Fourcc::Argb8888, (w, h));
        let mut pixels = tiny_skia::PixmapMut::from_bytes(&mut memory, w as u32, h as u32).unwrap();
        resvg::render(
            svg,
            tiny_skia::Transform::from_scale(factor as f32, factor as f32),
            &mut pixels,
        );
        // tiny-skia produces premultiplied RGBA, DRM ARGB8888 expects BGRA bytes.
        for pixel in memory.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let (x, y) = self.source.hotspot;
        Raster {
            scale,
            hotspot: ((x * factor).round() as i32, (y * factor).round() as i32).into(),
            buffer: MemoryRenderBuffer::from_memory(memory, 1, Transform::Normal, None),
        }
    }
}

impl Cursor {
    pub fn new(config: &crate::config::CursorConfig) -> Self {
        Self {
            image: CursorImageStatus::default_named(),
            arrow: Rc::new(Arrow {
                source: theme::Source::load(config.theme.as_deref()),
                size: config.size,
                raster: RefCell::default(),
            }),
        }
    }

    pub fn presentation(&self, pen: Option<&super::tablet::Pen>) -> Presentation {
        match pen {
            Some(pen) => match &pen.cursor.image {
                CursorImageStatus::Hidden => Presentation::Hidden,
                CursorImageStatus::Named(_) => Presentation::Pen(pen.position, None),
                CursorImageStatus::Surface(s) => Presentation::Pen(pen.position, Some(s.id())),
            },
            None if matches!(self.image, CursorImageStatus::Hidden) => Presentation::Hidden,
            None => Presentation::Pointer,
        }
    }

    pub fn for_tool(&self) -> Self {
        Self {
            image: CursorImageStatus::default_named(),
            arrow: self.arrow.clone(),
        }
    }

    pub fn prepare(
        &self,
        renderer: &mut GlesRenderer,
        location: Point<f64, Logical>,
        scale: f64,
        elements: &mut Vec<FrameElement>,
    ) -> Result<()> {
        match &self.image {
            CursorImageStatus::Hidden => (),
            CursorImageStatus::Named(_) => {
                let mut cache = self.arrow.raster.borrow_mut();
                let arrow = match &*cache {
                    Some(arrow) if arrow.scale == scale => arrow,
                    _ => cache.insert(self.arrow.rasterize(scale)),
                };
                let origin = location.to_physical_precise_round::<_, i32>(scale) - arrow.hotspot;
                elements.push(
                    PhysicalCursorElement::from_buffer(renderer, origin, &arrow.buffer)?.into(),
                );
            }
            CursorImageStatus::Surface(surface) => {
                let origin = surface_origin(surface, location).to_physical_precise_round(scale);
                elements.extend(render_elements_from_surface_tree::<_, FrameElement>(
                    renderer,
                    surface,
                    origin,
                    scale,
                    1.0,
                    Kind::Cursor,
                ));
            }
        }
        Ok(())
    }

    pub fn finish_frame(
        &self,
        output: &Output,
        states: &RenderElementStates,
        feedback: &mut OutputPresentationFeedback,
    ) -> bool {
        let mut visible = false;
        if let CursorImageStatus::Surface(surface) = &self.image {
            take_presentation_feedback_surface_tree(
                surface,
                feedback,
                |s, _| {
                    states.element_was_presented(s).then(|| {
                        visible = true;
                        output.clone()
                    })
                },
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }
        visible
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CursorConfig;
    use std::fs;

    #[test]
    fn cursor_theme_inherits_colored_arrow_and_scales_hotspot() {
        let root = std::env::temp_dir().join(format!("nagi-cursor-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let child = root.join("child");
        let parent = root.join("parent");
        let dir = parent.join("cursors_scalable/default");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir(&child).unwrap();
        fs::write(
            child.join("index.theme"),
            format!(
                "[Icon Theme]\nInherits={},{}",
                child.display(),
                parent.display()
            ),
        )
        .unwrap();
        fs::write(
            dir.join("metadata.json"),
            r#"[{"filename":"arrow.svg","nominal_size":16,"hotspot_x":4,"hotspot_y":3}]"#,
        )
        .unwrap();
        fs::write(
            dir.join("arrow.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="8">
                <rect width="16" height="8" fill="red"/>
            </svg>"#,
        )
        .unwrap();
        let config = CursorConfig {
            theme: Some(child.to_str().unwrap().into()),
            size: 32,
        };
        let cursor = Cursor::new(&config);
        fs::remove_dir_all(root).unwrap();
        let mut raster = cursor.arrow.rasterize(1.25);
        assert_eq!(raster.hotspot, (10, 8).into());
        raster
            .buffer
            .render()
            .draw(|pixels| {
                assert_eq!(pixels.len(), 40 * 20 * 4);
                assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
                Ok::<_, std::convert::Infallible>(Vec::new())
            })
            .unwrap();
        let fallback = Cursor::new(&config).arrow.rasterize(1.25);
        assert_eq!(fallback.hotspot, (10, 5).into());
    }
}
