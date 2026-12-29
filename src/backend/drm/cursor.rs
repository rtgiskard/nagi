use crate::{Result, render::FrameElement};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Texture,
            element::{
                Element, Kind, RenderElementStates,
                memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
                surface::{WaylandSurfaceTexture, render_elements_from_surface_tree},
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
    utils::{Buffer, Logical, Point, Rectangle, Size, Transform},
    wayland::compositor::with_states,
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

// Smithay copies the entire SHM buffer when the source starts at (0, 0)
// and is unscaled. Compare in buffer pixels, before output scaling.
fn full_source(src: Rectangle<f64, Buffer>, size: Size<i32, Buffer>) -> bool {
    src == Rectangle::from_size(size.to_f64())
}

pub(super) fn cropped(element: &FrameElement) -> bool {
    if let FrameElement::Surface(surface) = element
        && let WaylandSurfaceTexture::Texture(texture) = surface.texture()
    {
        return !full_source(surface.src(), texture.size());
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
