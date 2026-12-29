use crate::{Result, render::FrameElement};
use resvg::{tiny_skia, usvg};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Kind, RenderElementStates,
                memory::{MemoryBuffer, MemoryRenderBuffer, MemoryRenderBufferRenderElement},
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
use std::{cell::RefCell, rc::Rc, sync::LazyLock};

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
    arrow: Rc<RefCell<Option<Arrow>>>,
}

struct Arrow {
    side: u32,
    hotspot: Point<i32, Physical>,
    buffer: MemoryRenderBuffer,
}

impl Arrow {
    fn new(side: u32) -> Self {
        static SVG: LazyLock<usvg::Tree> = LazyLock::new(|| {
            usvg::Tree::from_data(
                include_bytes!("../../../resources/cursor/default.svg"),
                &usvg::Options::default(),
            )
            .expect("invalid built-in cursor SVG")
        });
        // The monochrome SVG has identical red and blue channels in RGBA and BGRA.
        let mut memory = MemoryBuffer::new(Fourcc::Argb8888, (side as i32, side as i32));
        let mut pixels = tiny_skia::PixmapMut::from_bytes(&mut memory, side, side).unwrap();
        let factor = side as f32 / SVG.size().width();
        resvg::render(
            &SVG,
            tiny_skia::Transform::from_scale(factor, factor),
            &mut pixels,
        );
        Self {
            side,
            // The arrow tip is at (64, 32) in the 256-unit SVG viewBox.
            hotspot: (((side + 2) / 4) as i32, ((side + 4) / 8) as i32).into(),
            buffer: MemoryRenderBuffer::from_memory(memory, 1, Transform::Normal, None),
        }
    }
}

impl Cursor {
    pub fn new() -> Self {
        Self {
            image: CursorImageStatus::default_named(),
            arrow: Rc::default(),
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
                let size = (80.0 / scale).clamp(1.0, 40.0) as i32;
                let side = (size as f64 * scale).round().max(1.0) as u32;
                let mut cache = self.arrow.borrow_mut();
                let arrow = match &*cache {
                    Some(arrow) if arrow.side == side => arrow,
                    _ => cache.insert(Arrow::new(side)),
                };
                let origin = location.to_physical_precise_round::<_, i32>(scale) - arrow.hotspot;
                elements.push(
                    MemoryRenderBufferRenderElement::from_buffer(
                        renderer,
                        origin.to_f64(),
                        &arrow.buffer,
                        None,
                        None,
                        Some((size, size).into()),
                        Kind::Cursor,
                    )?
                    .into(),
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
