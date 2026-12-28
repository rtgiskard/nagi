use crate::{Result, render::FrameElement};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                Kind, RenderElementStates,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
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
        wayland_server::{Resource, backend::ObjectId},
    },
    utils::{Logical, Point, Transform},
    wayland::compositor::with_states,
};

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
    arrow: MemoryRenderBuffer,
}

impl Cursor {
    pub fn new() -> Self {
        let mut pixels = [0u8; 16 * 24 * 4];
        for y in 0..20 {
            for x in 0..=y * 2 / 3 {
                if y > 14 && x > 19 - y && !(6..=9).contains(&x) {
                    continue;
                }
                let edge =
                    x == 0 || x == y * 2 / 3 || y == 19 || (y >= 14 && !(7..=8).contains(&x));
                let offset = (y * 16 + x) * 4;
                pixels[offset..offset + 4].copy_from_slice(if edge {
                    &[0, 0, 0, 255]
                } else {
                    &[255; 4]
                });
            }
        }
        Self {
            image: CursorImageStatus::default_named(),
            arrow: MemoryRenderBuffer::from_slice(
                &pixels,
                Fourcc::Argb8888,
                (16, 24),
                1,
                Transform::Normal,
                None,
            ),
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
            CursorImageStatus::Named(_) => elements.push(
                MemoryRenderBufferRenderElement::from_buffer(
                    renderer,
                    location.to_physical(scale),
                    &self.arrow,
                    None,
                    None,
                    None,
                    Kind::Cursor,
                )?
                .into(),
            ),
            CursorImageStatus::Surface(surface) => {
                let hotspot = with_states(surface, |state| {
                    state
                        .data_map
                        .get::<CursorImageSurfaceData>()
                        .expect("cursor role")
                        .lock()
                        .unwrap()
                        .hotspot
                });
                let origin = (location - hotspot.to_f64()).to_physical_precise_round(scale);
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
    ) {
        if let CursorImageStatus::Surface(surface) = &self.image {
            take_presentation_feedback_surface_tree(
                surface,
                feedback,
                |s, _| states.element_was_presented(s).then(|| output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }
    }
}
