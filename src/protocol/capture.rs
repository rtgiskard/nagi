mod toplevel;

use crate::{render::capture, scene::Scene, state::Nagi, window::WindowId};
use smithay::{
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
            backend::{ClientId, ObjectId},
            protocol::{wl_buffer::WlBuffer, wl_shm::Format},
        },
    },
    utils::{Clock, Monotonic, Physical, Rectangle, Size, Transform},
    wayland::image_capture_source::{
        ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
        OutputCaptureSourceState,
    },
};
use std::collections::HashMap;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

// A frame can outlive its session, even before the capture request. Smithay's
// copy dispatcher looks up the parent in its live sessions at capture time.
// Keep the stream until both resources retire, or the source is stopped.
struct Stream {
    output: WeakOutput,
    window: Option<WindowId>,
    cursor: bool,
    size: Size<i32, Physical>,
    history: capture::History,
    startup: Startup,
}

// PipeWire may consume the first image while linking its reader. Prime the
// second target on a double-buffered stream even if the source is static.
// Never keep copying just because a client rotates or replaces buffers.
enum Startup {
    Empty,
    First(ObjectId),
    Ready,
}

pub(crate) struct Capture {
    sources: OutputCaptureSourceState,
    toplevels: toplevel::Toplevels,
    pub(crate) formats: capture::Formats,
    streams: HashMap<Session, Stream>,
    // Only captured frames participate in draw and buffer destruction. The
    // protocol permits one frame per session, even after its parent dies.
    pending: HashMap<Session, (Frame, WlBuffer)>,
}

fn constraints(session: &Session, size: Size<i32, Physical>, formats: &capture::Formats) {
    session.buffer_size(size.w as u32, size.h as u32);
    session.shm_format(Format::Xrgb8888);
    session.shm_format(Format::Argb8888);
    let code = smithay::backend::allocator::Fourcc::Xrgb8888;
    let modifiers: Vec<_> = formats.modifiers(code).flat_map(u64::to_ne_bytes).collect();
    if !modifiers.is_empty()
        && let Some(device) = formats.device()
    {
        session.dmabuf_device(device);
        session.dmabuf_format(code as u32, modifiers);
    }
    session.done();
}

impl Capture {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        let sources = OutputCaptureSourceState::new::<Nagi>(display);
        display.create_global::<Nagi, Manager, _>(1, ());
        Self {
            sources,
            toplevels: toplevel::Toplevels::new(display),
            formats: Default::default(),
            streams: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    pub(crate) fn cancel(&mut self) {
        self.stop_where(|_| true);
    }

    pub(crate) fn cancel_output(&mut self, output: &Output) {
        self.stop_where(|stream| stream.output == *output);
    }

    fn stop_where(&mut self, stop: impl Fn(&Stream) -> bool) {
        self.streams.retain(|session, stream| {
            if !stop(stream) {
                return true;
            }
            if let Some((frame, _)) = self.pending.remove(session) {
                frame.failed(FailureReason::Stopped);
            }
            if session.is_alive() {
                session.stopped();
            }
            false
        });
    }

    pub(super) fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        self.pending.retain(|session, (frame, attached)| {
            if attached != buffer {
                return true;
            }
            frame.failed(FailureReason::BufferConstraints);
            if !session.is_alive() {
                self.streams.remove(session);
            }
            false
        });
    }

    // A size change invalidates attached buffers even when the session was
    // already destroyed. Keep an outstanding frame only if it still fits.
    fn reconfigure(&mut self, mut update: impl FnMut(&mut Stream) -> Option<Size<i32, Physical>>) {
        self.streams.retain(|session, stream| {
            let Some(size) = update(stream) else {
                return true;
            };
            if size.w <= 0 || size.h <= 0 {
                if let Some((frame, _)) = self.pending.remove(session) {
                    frame.failed(FailureReason::BufferConstraints);
                }
                if session.is_alive() {
                    session.stopped();
                }
                return false;
            }
            stream.history = capture::History::default();
            if stream.size != size {
                stream.size = size;
                stream.startup = Startup::Empty;
                if session.is_alive() {
                    constraints(session, size, &self.formats);
                }
                if let Some((frame, _)) = self.pending.remove(session) {
                    frame.failed(FailureReason::BufferConstraints);
                    return session.is_alive();
                }
            }
            true
        });
    }

    pub(crate) fn output_changed(&mut self, output: &Output, scene: &Scene) {
        self.reconfigure(|stream| {
            if stream.output != *output {
                return None;
            }
            Some(match stream.window {
                Some(id) => toplevel::size(scene, id, output),
                None => output.current_mode().expect("configured output").size,
            })
        });
    }

    pub(crate) fn draw(
        &mut self,
        batch: &mut capture::Batch<'_>,
        scene: &Scene,
        mut cursor: impl FnMut(
            WindowId,
            &mut smithay::backend::renderer::gles::GlesRenderer,
            &mut Vec<crate::render::FrameElement>,
        ) -> crate::Result<()>,
    ) -> usize {
        let output = batch.output;
        let mut captures = 0;
        let mut elements = Vec::new();
        self.pending.retain(|session, (frame, buffer)| {
            let stream = self
                .streams
                .get_mut(session)
                .expect("pending capture stream");
            if stream.output != *output {
                return true;
            }
            let rect = Rectangle::from_size(stream.size);
            let wait = !matches!(&stream.startup, Startup::First(id) if *id != buffer.id());
            let result = if let Some(id) = stream.window {
                elements.clear();
                let renderer = batch.renderer();
                let prepared = if stream.cursor {
                    cursor(id, renderer, &mut elements)
                } else {
                    Ok(())
                };
                prepared.and_then(|()| {
                    let count = elements.len();
                    crate::render::append_window_capture(
                        scene,
                        id,
                        renderer,
                        &mut elements,
                        output.current_scale().fractional_scale(),
                    );
                    capture::Batch::window(output, renderer, &elements, count, stream.size).copy(
                        stream.cursor,
                        rect,
                        buffer,
                        None,
                        Some(&mut stream.history),
                        wait,
                    )
                })
            } else {
                batch.copy(
                    stream.cursor,
                    rect,
                    buffer,
                    None,
                    Some(&mut stream.history),
                    wait,
                )
            };
            if matches!(result, Ok(false)) {
                return true;
            }
            if result.is_ok() {
                stream.startup = match stream.startup {
                    Startup::Empty => Startup::First(buffer.id()),
                    _ => Startup::Ready,
                };
            }
            let transform = if stream.window.is_some() {
                Transform::Normal
            } else {
                output.current_transform()
            };
            if !session.is_alive() {
                self.streams.remove(session);
            }
            if let Err(error) = result {
                eprintln!("nagi: image copy capture failed: {error}");
                frame.failed(FailureReason::Unknown);
                return false;
            }
            captures += 1;
            let now: std::time::Duration = Clock::<Monotonic>::new().now().into();
            frame.transform(transform.into());
            frame.damage(0, 0, rect.size.w, rect.size.h);
            frame.presentation_time(
                (now.as_secs() >> 32) as u32,
                now.as_secs() as u32,
                now.subsec_nanos(),
            );
            frame.ready();
            false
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
                let Some((output, window, size)) = ImageCaptureSource::from_resource(&source)
                    .and_then(|source| toplevel::resolve(&state.scene, &source))
                    .filter(|(output, _, _)| state.capture_output_allowed(output))
                else {
                    session.stopped();
                    return;
                };
                constraints(&session, size, &state.capture.formats);
                state.capture.streams.insert(
                    session,
                    Stream {
                        output: output.downgrade(),
                        window,
                        cursor: options.contains(manager::Options::PaintCursors),
                        size,
                        history: capture::History::default(),
                        startup: Startup::Empty,
                    },
                );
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
            state.capture.streams.remove(session);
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
        let Some(stream) = state.capture.streams.get(&data.session) else {
            frame.failed(FailureReason::Stopped);
            return;
        };
        let Some(output) = stream
            .output
            .upgrade()
            .filter(|out| state.capture_output_allowed(out))
        else {
            state.capture.streams.remove(&data.session);
            if data.session.is_alive() {
                data.session.stopped();
            }
            frame.failed(FailureReason::Stopped);
            return;
        };
        if !buffer.is_alive()
            || !state
                .capture
                .formats
                .valid_buffer(&buffer, stream.size, true)
        {
            frame.failed(FailureReason::BufferConstraints);
            return;
        }
        state
            .capture
            .pending
            .insert(data.session.clone(), (frame.clone(), buffer));
        state.request_output_frame(&output);
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &Frame, data: &FrameData) {
        data.session
            .data::<AtomicBool>()
            .unwrap()
            .store(false, Ordering::Relaxed);
        state.capture.pending.remove(&data.session);
        if !data.session.is_alive() {
            state.capture.streams.remove(&data.session);
        }
    }
}

#[cfg(test)]
mod tests;
