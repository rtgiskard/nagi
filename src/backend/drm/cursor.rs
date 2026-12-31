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
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    output::Output,
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Physical, Point, Transform},
    wayland::compositor::with_states,
};
use std::{
    cell::{RefCell, RefMut},
    rc::Rc,
};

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

impl super::Direct {
    pub(crate) fn reload_cursor(&mut self, config: &crate::config::CursorConfig) {
        let image = std::mem::replace(&mut self.cursor, Cursor::new(config)).image;
        self.cursor.image = image;
        self.devices.tablets.reload_cursor(&self.cursor);
        self.cursor_dirty = true;
    }
}

impl crate::state::Nagi {
    pub(crate) fn sync_cursor_output(&mut self) {
        // Resolve the seat output after all tool changes. A crossing already
        // requests a frame on both the old and the new output.
        if let Some(crate::backend::Backend::Drm(direct)) = &mut self.backend
            && std::mem::take(&mut direct.cursor_dirty)
            && let Some(id) = self.scene.layout.active_output()
        {
            direct.request_output_redraw(id);
        }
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
    PenShape(Point<f64, Logical>, CursorIcon),
    PenSurface(Point<f64, Logical>, ObjectId),
}

pub(super) struct Cursor {
    pub image: CursorImageStatus,
    shapes: Rc<Shapes>,
}

struct Shapes {
    theme: theme::Theme,
    size: u8,
    rasters: RefCell<Vec<Raster>>,
}

// Keep recent source/scale pairs warm without retaining every raster.
const MAX_RASTERS: usize = 8;

struct Raster {
    source: Rc<theme::Source>,
    scale: f64,
    hotspot: Point<i32, Physical>,
    buffer: MemoryRenderBuffer,
}

impl Shapes {
    fn rasterize(&self, source: &Rc<theme::Source>, scale: f64) -> Raster {
        let svg = &source.tree;
        let size = svg.size();
        let target = (f64::from(self.size) * scale).round().max(1.);
        // Limit each shared ARGB raster to 1 MiB, preserving its aspect ratio and hotspot.
        let factor =
            (target / source.nominal).min(512. / f64::from(size.width().max(size.height())));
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
        let (x, y) = source.hotspot;
        Raster {
            source: source.clone(),
            scale,
            hotspot: ((x * factor).round() as i32, (y * factor).round() as i32).into(),
            buffer: MemoryRenderBuffer::from_memory(memory, 1, Transform::Normal, None),
        }
    }

    fn raster(&self, icon: CursorIcon, scale: f64) -> RefMut<'_, Raster> {
        let source = self.theme.source(icon);
        RefMut::map(self.rasters.borrow_mut(), |cache| {
            if let Some(i) = cache
                .iter()
                .rposition(|r| r.scale == scale && Rc::ptr_eq(&r.source, source))
            {
                if i + 1 != cache.len() {
                    cache[i..].rotate_left(1);
                }
            } else {
                if cache.len() == MAX_RASTERS {
                    cache.remove(0);
                }
                cache.push(self.rasterize(source, scale));
            }
            cache.last_mut().unwrap()
        })
    }
}

impl Cursor {
    pub fn new(config: &crate::config::CursorConfig) -> Self {
        Self {
            image: CursorImageStatus::default_named(),
            shapes: Rc::new(Shapes {
                theme: theme::Theme::load(config.theme.as_deref()),
                size: config.size,
                rasters: RefCell::default(),
            }),
        }
    }

    pub fn presentation(&self, pen: Option<&super::tablet::Pen>) -> Presentation {
        match pen {
            Some(pen) => match &pen.cursor.image {
                CursorImageStatus::Hidden => Presentation::Hidden,
                CursorImageStatus::Named(icon) => Presentation::PenShape(pen.position, *icon),
                CursorImageStatus::Surface(s) => Presentation::PenSurface(pen.position, s.id()),
            },
            None if matches!(self.image, CursorImageStatus::Hidden) => Presentation::Hidden,
            None => Presentation::Pointer,
        }
    }

    pub fn for_tool(&self) -> Self {
        Self {
            image: CursorImageStatus::default_named(),
            shapes: self.shapes.clone(),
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
            CursorImageStatus::Named(icon) => {
                let raster = self.shapes.raster(*icon, scale);
                let origin = location.to_physical_precise_round::<_, i32>(scale) - raster.hotspot;
                elements.push(
                    PhysicalCursorElement::from_buffer(renderer, origin, &raster.buffer)?.into(),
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
        let text = parent.join("cursors_scalable/xterm");
        fs::create_dir(&text).unwrap();
        fs::copy(dir.join("metadata.json"), text.join("metadata.json")).unwrap();
        fs::copy(dir.join("arrow.svg"), text.join("arrow.svg")).unwrap();
        let cursor = Cursor::new(&config);
        fs::remove_dir_all(root).unwrap();
        assert_eq!(
            cursor.shapes.raster(CursorIcon::Text, 1.25).hotspot,
            (10, 8).into()
        );
        assert_eq!(
            cursor.shapes.raster(CursorIcon::Crosshair, 1.25).hotspot,
            (20, 20).into()
        );
        let mut raster = cursor.shapes.raster(CursorIcon::Default, 1.25);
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
        drop(raster);
        let fallback = Cursor::new(&config);
        assert_eq!(
            fallback.shapes.raster(CursorIcon::Default, 1.25).hotspot,
            (10, 5).into()
        );
        assert_eq!(
            cursor.shapes.raster(CursorIcon::Help, 1.25).hotspot,
            (10, 5).into()
        );
        assert_eq!(
            cursor.shapes.raster(CursorIcon::Default, 1.25).hotspot,
            (10, 8).into()
        );
    }

    #[test]
    fn named_fallbacks_have_distinct_shapes_and_fractional_hotspots() {
        let cursor = Cursor::new(&CursorConfig::default());
        let coverage = |icon| {
            let mut raster = cursor.shapes.raster(icon, 1.25);
            assert_eq!(raster.hotspot, (15, 15).into());
            let mut ink = [0; 2];
            raster
                .buffer
                .render()
                .draw(|pixels| {
                    for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                        if pixel[3] != 0 {
                            let x = index % 30;
                            let y = index / 30;
                            if x < 10 && y < 10 {
                                ink[0] += 1;
                            }
                            if x > 20 && y < 10 {
                                ink[1] += 1;
                            }
                        }
                    }
                    Ok::<_, std::convert::Infallible>(Vec::new())
                })
                .unwrap();
            ink
        };
        let [nw, ne] = coverage(CursorIcon::NwseResize);
        assert!(nw > 0 && ne == 0);
        let [nw, ne] = coverage(CursorIcon::NeswResize);
        assert!(ne > 0 && nw == 0);
        assert_eq!(
            cursor.shapes.raster(CursorIcon::Text, 1.).hotspot,
            (12, 12).into()
        );
        assert_eq!(
            cursor
                .for_tool()
                .shapes
                .raster(CursorIcon::Text, 1.25)
                .hotspot,
            (15, 15).into()
        );
    }
}
