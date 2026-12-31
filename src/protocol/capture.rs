use crate::{
    render::{FrameElement, capture},
    state::Nagi,
};
use smithay::{
    backend::renderer::{damage::OutputDamageTracker, gles::GlesRenderer},
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::image_copy_capture::v1::server::{
            ext_image_copy_capture_cursor_session_v1::{
                self as cursor, ExtImageCopyCaptureCursorSessionV1 as Cursor,
            },
            ext_image_copy_capture_frame_v1::{
                self as frame, ExtImageCopyCaptureFrameV1 as Frame, FailureReason,
            },
            ext_image_copy_capture_manager_v1::{
                self as manager, ExtImageCopyCaptureManagerV1 as Manager,
            },
            ext_image_copy_capture_session_v1::{
                self as session, ExtImageCopyCaptureSessionV1 as Session,
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_shm::Format},
        },
    },
    utils::{Clock, Monotonic, Physical, Rectangle, Size},
    wayland::image_capture_source::{
        ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
        OutputCaptureSourceState,
    },
};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

// A frame can outlive its session, even before the capture request. Smithay's
// copy dispatcher looks up the parent in its live sessions at capture time.
// Keep the stream until both resources retire, or the source is stopped.
struct Stream {
    session: Session,
    output: WeakOutput,
    cursor: bool,
    size: Size<i32, Physical>,
    pending: Option<(Frame, WlBuffer)>,
    damage: OutputDamageTracker,
    background: Option<[f32; 4]>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some((frame, _)) = &self.pending {
            frame.failed(FailureReason::Stopped);
        }
        if self.session.is_alive() {
            self.session.stopped();
        }
    }
}

pub(crate) struct Capture {
    sources: OutputCaptureSourceState,
    streams: Vec<Stream>,
}

fn constraints(session: &Session, size: Size<i32, Physical>) {
    session.buffer_size(size.w as u32, size.h as u32);
    session.shm_format(Format::Xrgb8888);
    session.shm_format(Format::Argb8888);
    session.done();
}

impl Capture {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        let sources = OutputCaptureSourceState::new::<Nagi>(display);
        display.create_global::<Nagi, Manager, _>(1, ());
        Self {
            sources,
            streams: Vec::new(),
        }
    }

    pub(crate) fn cancel(&mut self) {
        self.streams.clear();
    }
    pub(crate) fn cancel_output(&mut self, output: &Output) {
        self.streams
            .retain(|stream| stream.output.upgrade().is_some_and(|out| out != *output));
    }

    pub(super) fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        self.streams.retain_mut(|stream| {
            if let Some((frame, _)) = stream.pending.take_if(|(_, b)| b == buffer) {
                frame.failed(FailureReason::BufferConstraints);
                return stream.session.is_alive();
            }
            true
        });
    }

    pub(crate) fn output_changed(&mut self, output: &Output) {
        self.streams.retain_mut(|stream| {
            if stream.output.upgrade().as_ref() != Some(output) {
                return true;
            }
            let size = output.current_mode().unwrap().size;
            if stream.size != size {
                stream.size = size;
                if stream.session.is_alive() {
                    constraints(&stream.session, size);
                }
                if let Some((frame, _)) = stream.pending.take() {
                    frame.failed(FailureReason::BufferConstraints);
                    if !stream.session.is_alive() {
                        return false;
                    }
                }
            }
            stream.background = None;
            true
        });
    }

    pub(crate) fn draw(
        &mut self,
        output: &Output,
        renderer: &mut GlesRenderer,
        elements: &[FrameElement],
        cursor_count: usize,
        background: [f32; 4],
    ) -> usize {
        let mut textures = [None, None];
        let mut captures = 0;
        self.streams.retain_mut(|stream| {
            if stream.pending.is_none() || stream.output.upgrade().as_ref() != Some(output) {
                return true;
            }
            let start = if stream.cursor { 0 } else { cursor_count };
            let scene = &elements[start..];
            let age = usize::from(stream.background == Some(background));
            match stream.damage.damage_output(age, scene) {
                Ok((None, _)) if age != 0 => return true,
                Err(_) => {
                    stream
                        .pending
                        .take()
                        .unwrap()
                        .0
                        .failed(FailureReason::Unknown);
                    stream.background = None;
                    return stream.session.is_alive();
                }
                _ => {}
            }
            let (frame, buffer) = stream.pending.take().unwrap();
            let texture = &mut textures[usize::from(start != 0)];
            let rect = Rectangle::from_size(stream.size);
            if let Err(error) =
                capture::render(renderer, output, scene, background, texture, rect, &buffer)
            {
                eprintln!("nagi: image copy capture failed: {error}");
                frame.failed(FailureReason::Unknown);
                *texture = None;
                stream.background = None;
                return stream.session.is_alive();
            }
            stream.background = Some(background);
            captures += 1;
            let now: std::time::Duration = Clock::<Monotonic>::new().now().into();
            frame.transform(output.current_transform().into());
            frame.damage(0, 0, rect.size.w, rect.size.h);
            frame.presentation_time(
                (now.as_secs() >> 32) as u32,
                now.as_secs() as u32,
                now.subsec_nanos(),
            );
            frame.ready();
            stream.session.is_alive()
        });
        captures
    }
}

impl ImageCaptureSourceHandler for Nagi {}
impl OutputCaptureSourceHandler for Nagi {
    fn output_capture_source_state(&mut self) -> &mut OutputCaptureSourceState {
        &mut self.capture.sources
    }
    fn output_source_created(&mut self, source: ImageCaptureSource, output: &Output) {
        source.user_data().insert_if_missing(|| output.downgrade());
    }
}

impl GlobalDispatch<Manager, ()> for Nagi {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<Manager, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateSession {
                session,
                source,
                options,
            } => {
                let session = init.init(session, AtomicBool::new(false));
                let Ok(options) = options.into_result() else {
                    manager.post_error(manager::Error::InvalidOption, "invalid capture options");
                    return;
                };
                let Some(output) = ImageCaptureSource::from_resource(&source)
                    .and_then(|source| source.user_data().get::<WeakOutput>()?.upgrade())
                    .filter(|output| state.capture_output_allowed(output))
                else {
                    session.stopped();
                    return;
                };
                let Some(mode) = output.current_mode() else {
                    session.stopped();
                    return;
                };
                constraints(&session, mode.size);
                state.capture.streams.push(Stream {
                    session,
                    output: output.downgrade(),
                    cursor: options.contains(manager::Options::PaintCursors),
                    size: mode.size,
                    pending: None,
                    damage: OutputDamageTracker::from_output(&output),
                    background: None,
                });
            }
            manager::Request::CreatePointerCursorSession { session, .. } => {
                init.init(session, AtomicBool::new(false));
            }
            _ => {}
        }
    }
}

// Only composited cursors are supported; a separate cursor stream is stopped.
impl Dispatch<Cursor, AtomicBool> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        cursor: &Cursor,
        request: cursor::Request,
        used: &AtomicBool,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let cursor::Request::GetCaptureSession { session } = request {
            let session = init.init(session, AtomicBool::new(false));
            if used.swap(true, Ordering::Relaxed) {
                cursor.post_error(
                    cursor::Error::DuplicateSession,
                    "cursor session already requested",
                );
            } else {
                session.stopped();
            }
        }
    }
}

struct FrameData {
    session: Session,
    state: Mutex<FrameState>,
}

enum FrameState {
    Empty,
    Attached(WlBuffer),
    Captured,
}

impl Dispatch<Session, AtomicBool> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        session: &Session,
        request: session::Request,
        has_frame: &AtomicBool,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        if let session::Request::CreateFrame { frame } = request {
            init.init(
                frame,
                FrameData {
                    session: session.clone(),
                    state: Mutex::new(FrameState::Empty),
                },
            );
            if has_frame.swap(true, Ordering::Relaxed) {
                session.post_error(
                    session::Error::DuplicateFrame,
                    "previous capture frame is still alive",
                );
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, session: &Session, has_frame: &AtomicBool) {
        if !has_frame.load(Ordering::Relaxed) {
            state
                .capture
                .streams
                .retain(|stream| stream.session != *session);
        }
    }
}

impl Dispatch<Frame, FrameData> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        frame: &Frame,
        request: frame::Request,
        data: &FrameData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, frame::Request::Destroy) {
            return;
        }
        let buffer = {
            let mut slot = data.state.lock().unwrap();
            if matches!(*slot, FrameState::Captured) {
                frame.post_error(frame::Error::AlreadyCaptured, "capture already requested");
                return;
            }
            match request {
                frame::Request::AttachBuffer { buffer } => {
                    *slot = FrameState::Attached(buffer);
                    return;
                }
                frame::Request::DamageBuffer {
                    x,
                    y,
                    width,
                    height,
                } => {
                    // We copy the full buffer; don't accumulate unbounded damage rectangles.
                    if x < 0 || y < 0 || width <= 0 || height <= 0 {
                        frame
                            .post_error(frame::Error::InvalidBufferDamage, "invalid buffer damage");
                    }
                    return;
                }
                frame::Request::Capture => {
                    let FrameState::Attached(buffer) =
                        std::mem::replace(&mut *slot, FrameState::Captured)
                    else {
                        frame.post_error(frame::Error::NoBuffer, "missing capture buffer");
                        return;
                    };
                    buffer
                }
                _ => return,
            }
        };
        let Some(i) = state
            .capture
            .streams
            .iter()
            .position(|s| s.session == data.session)
        else {
            frame.failed(FailureReason::Stopped);
            return;
        };
        if !state.capture.streams[i]
            .output
            .upgrade()
            .is_some_and(|out| state.capture_output_allowed(&out))
        {
            state.capture.streams.swap_remove(i);
            frame.failed(FailureReason::Stopped);
            return;
        }
        let stream = &mut state.capture.streams[i];
        if !buffer.is_alive() || !capture::valid_shm(&buffer, stream.size) {
            frame.failed(FailureReason::BufferConstraints);
            return;
        }
        stream.pending = Some((frame.clone(), buffer));
        state.request_redraw();
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &Frame, data: &FrameData) {
        data.session
            .data::<AtomicBool>()
            .unwrap()
            .store(false, Ordering::Relaxed);
        state.capture.streams.retain_mut(|stream| {
            if stream.session != data.session {
                return true;
            }
            stream.pending = None;
            stream.session.is_alive()
        });
    }
}

#[cfg(test)]
mod tests;
