use crate::{
    render::{FrameElement, capture},
    state::Nagi,
};
use smithay::{
    backend::renderer::{damage::OutputDamageTracker, gles::GlesRenderer},
    output::{Output, WeakOutput},
    reexports::wayland_server::{DisplayHandle, protocol::wl_shm::Format},
    utils::{Clock, Monotonic, Physical, Rectangle, Size},
    wayland::{
        image_capture_source::{
            ImageCaptureSource, ImageCaptureSourceHandler, OutputCaptureSourceHandler,
            OutputCaptureSourceState,
        },
        image_copy_capture::{
            BufferConstraints, CaptureFailureReason, Frame, FrameRef, ImageCopyCaptureHandler,
            ImageCopyCaptureState, Session, SessionRef,
        },
    },
};

// Smithay validates buffers and enforces one live frame per session. Keep
// damage history with that session, never with a reusable connector name.
struct Stream {
    session: Session,
    output: WeakOutput,
    cursor: bool,
    size: Size<i32, Physical>,
    pending: Option<Frame>,
    damage: OutputDamageTracker,
    background: Option<[f32; 4]>,
}

pub(crate) struct Capture {
    sources: OutputCaptureSourceState,
    copies: ImageCopyCaptureState,
    streams: Vec<Stream>,
}

fn constraints(size: Size<i32, Physical>) -> BufferConstraints {
    BufferConstraints {
        size: (size.w, size.h).into(),
        shm: vec![Format::Xrgb8888, Format::Argb8888],
        dma: None,
    }
}

impl Capture {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        Self {
            sources: OutputCaptureSourceState::new::<Nagi>(display),
            copies: ImageCopyCaptureState::new::<Nagi>(display),
            streams: Vec::new(),
        }
    }

    // Dropping the session stops it and fails its outstanding frame.
    pub(crate) fn cancel(&mut self) {
        self.streams.clear();
    }
    pub(crate) fn cancel_output(&mut self, output: &Output) {
        self.streams
            .retain(|stream| stream.output.upgrade().is_some_and(|out| out != *output));
    }

    pub(crate) fn output_changed(&mut self, output: &Output) {
        for stream in &mut self.streams {
            if stream.output.upgrade().as_ref() != Some(output) {
                continue;
            }
            let size = output.current_mode().unwrap().size;
            if stream.size != size {
                stream.size = size;
                stream.session.update_constraints(constraints(size));
                if let Some(frame) = stream.pending.take() {
                    frame.fail(CaptureFailureReason::BufferConstraints);
                }
            }
            stream.background = None;
        }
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
        for stream in &mut self.streams {
            if stream.pending.is_none() || stream.output.upgrade().as_ref() != Some(output) {
                continue;
            }
            let start = if stream.cursor { 0 } else { cursor_count };
            let scene = &elements[start..];
            let age = usize::from(stream.background == Some(background));
            match stream.damage.damage_output(age, scene) {
                Ok((None, _)) if age != 0 => continue,
                Err(_) => {
                    stream
                        .pending
                        .take()
                        .unwrap()
                        .fail(CaptureFailureReason::Unknown);
                    stream.background = None;
                    continue;
                }
                _ => {}
            }
            let frame = stream.pending.take().unwrap();
            let texture = &mut textures[usize::from(start != 0)];
            let rect = Rectangle::from_size(stream.size);
            if let Err(error) = capture::render(
                renderer,
                output,
                scene,
                background,
                texture,
                rect,
                &frame.buffer(),
            ) {
                eprintln!("nagi: image copy capture failed: {error}");
                frame.fail(CaptureFailureReason::Unknown);
                *texture = None;
                stream.background = None;
                continue;
            }
            stream.background = Some(background);
            captures += 1;
            let now: std::time::Duration = Clock::<Monotonic>::new().now().into();
            frame.success(
                output.current_transform(),
                vec![Rectangle::from_size((rect.size.w, rect.size.h).into())],
                now,
            );
        }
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
impl ImageCopyCaptureHandler for Nagi {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.capture.copies
    }
    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        let output = source.user_data().get::<WeakOutput>()?.upgrade()?;
        if !self.capture_output_allowed(&output) {
            return None;
        }
        Some(constraints(output.current_mode()?.size))
    }
    fn new_session(&mut self, session: Session) {
        let source = session.source();
        let output = source
            .user_data()
            .get::<WeakOutput>()
            .unwrap()
            .upgrade()
            .unwrap();
        self.capture.streams.push(Stream {
            output: output.downgrade(),
            cursor: session.draw_cursor(),
            size: output.current_mode().unwrap().size,
            session,
            pending: None,
            damage: OutputDamageTracker::from_output(&output),
            background: None,
        });
    }
    fn session_destroyed(&mut self, session: SessionRef) {
        self.capture
            .streams
            .retain(|stream| stream.session != session);
        self.capture.copies.cleanup();
    }
    fn frame_aborted(&mut self, frame: FrameRef) {
        for stream in &mut self.capture.streams {
            if stream.pending.as_deref() == Some(&frame) {
                stream.pending = None;
                break;
            }
        }
    }
    fn frame(&mut self, session: &SessionRef, frame: Frame) {
        let Some(i) = self
            .capture
            .streams
            .iter()
            .position(|s| s.session == *session)
        else {
            frame.fail(CaptureFailureReason::Stopped);
            return;
        };
        if !self.capture.streams[i]
            .output
            .upgrade()
            .is_some_and(|out| self.capture_output_allowed(&out))
        {
            self.capture.streams.swap_remove(i);
            return;
        }
        self.capture.streams[i].pending = Some(frame);
        self.request_redraw();
    }
}
