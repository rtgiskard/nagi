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
    reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    utils::{Logical, Point, Transform},
    wayland::compositor::with_states,
};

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
