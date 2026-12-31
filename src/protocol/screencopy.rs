use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use smithay::{
    backend::renderer::{damage::OutputDamageTracker, gles::GlesRenderer},
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::screencopy::v1::server::{
            zwlr_screencopy_frame_v1::{self as frame, ZwlrScreencopyFrameV1 as Frame},
            zwlr_screencopy_manager_v1::{self as manager, ZwlrScreencopyManagerV1 as Manager},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::ClientId,
            protocol::{wl_buffer::WlBuffer, wl_shm::Format},
        },
    },
    utils::{Clock, Logical, Monotonic, Physical, Rectangle, Size, Transform},
    wayland::shm,
};

use crate::{
    render::{FrameElement, capture},
    state::Nagi,
};

#[derive(Default)]
pub(crate) struct Screencopy(Vec<Pending>);

// Damage belongs to the binding, not the output swapchain or the client buffer.
#[derive(Default)]
pub(crate) struct History(Mutex<Option<Damage>>);

struct Damage {
    background: [f32; 4],
    output: WeakOutput,
    region: Rectangle<i32, Physical>,
    tracker: OutputDamageTracker,
}

pub(crate) struct FrameData {
    history: Arc<History>,
    used: AtomicBool,
    info: Option<Info>,
    overlay_cursor: bool,
}

struct Info {
    output: WeakOutput,
    size: Size<i32, Physical>,
    transform: Transform,
    scale: f64,
    region: Rectangle<i32, Physical>,
}

impl Info {
    fn belongs_to(&self, output: &Output) -> bool {
        self.output.upgrade().as_ref() == Some(output)
    }

    fn current(&self, output: &Output) -> bool {
        self.output.upgrade().as_ref() == Some(output)
            && output
                .current_mode()
                .is_some_and(|mode| mode.size == self.size)
            && output.current_transform() == self.transform
            && output.current_scale().fractional_scale() == self.scale
    }

    fn buffer_rect(&self) -> Rectangle<i32, Physical> {
        self.transform
            .invert()
            .transform_rect_in(self.region, &self.transform.transform_size(self.size))
    }
}

struct Pending {
    frame: Frame,
    buffer: WlBuffer,
    with_damage: bool,
}

impl Nagi {
    pub(super) fn capture_output_allowed(&self, output: &Output) -> bool {
        if self.session_lock_active()
            || matches!(&self.backend, Some(crate::backend::Backend::Drm(direct)) if !direct.has_scanout())
            || !self.scene.outputs().any(|candidate| candidate == output)
        {
            return false;
        }
        !self.output_dark(output)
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
        init.init(resource, Arc::new(History::default()));
    }
}

impl Dispatch<Manager, Arc<History>> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &Manager,
        request: manager::Request,
        history: &Arc<History>,
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let (id, cursor, resource, region) = match request {
            manager::Request::CaptureOutput {
                frame,
                overlay_cursor,
                output,
            } => (frame, overlay_cursor, output, None),
            manager::Request::CaptureOutputRegion {
                frame,
                overlay_cursor,
                output,
                x,
                y,
                width,
                height,
            } => (frame, overlay_cursor, output, Some((x, y, width, height))),
            _ => return,
        };
        let info = Output::from_resource(&resource).and_then(|output| {
            if !state.capture_output_allowed(&output) {
                return None;
            }
            let size = output.current_mode()?.size;
            let transform = output.current_transform();
            let scale = output.current_scale().fractional_scale();
            let bounds = Rectangle::from_size(transform.transform_size(size));
            let region = if let Some((x, y, w, h)) = region {
                if w <= 0 || h <= 0 {
                    return None;
                }
                // Clip before converting client coordinates to integer pixels.
                let rect = Rectangle::<f64, Logical>::new(
                    (x as f64, y as f64).into(),
                    (w as f64, h as f64).into(),
                );
                rect.to_physical(scale)
                    .intersection(bounds.to_f64())?
                    .to_i32_round()
            } else {
                bounds
            };
            if region.size.w <= 0 || region.size.h <= 0 {
                return None;
            }
            region.size.w.checked_mul(region.size.h)?.checked_mul(4)?;
            Some(Info {
                output: output.downgrade(),
                size,
                transform,
                scale,
                region,
            })
        });
        let dimensions = info.as_ref().map(|info| info.buffer_rect().size);
        let frame = init.init(
            id,
            FrameData {
                history: history.clone(),
                used: AtomicBool::new(false),
                info,
                overlay_cursor: cursor != 0,
            },
        );
        let Some(size) = dimensions else {
            frame.failed();
            return;
        };
        frame.buffer(
            Format::Xrgb8888,
            size.w as u32,
            size.h as u32,
            size.w as u32 * 4,
        );
        if frame.version() >= 3 {
            frame.buffer_done();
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
        let (buffer, with_damage) = match request {
            frame::Request::Copy { buffer } => (buffer, false),
            frame::Request::CopyWithDamage { buffer } => (buffer, true),
            _ => return,
        };
        let Some(info) = &data.info else {
            return;
        };
        if data.used.swap(true, Ordering::Relaxed) {
            frame.post_error(frame::Error::AlreadyUsed, "frame already used");
            return;
        }
        let size = info.buffer_rect().size;
        let valid = shm::with_buffer_contents(&buffer, |_, _, meta| {
            matches!(meta.format, Format::Xrgb8888 | Format::Argb8888)
                && meta.width == size.w
                && meta.height == size.h
                && meta.stride >= size.w * 4
        });
        if !matches!(valid, Ok(true)) {
            frame.post_error(
                frame::Error::InvalidBuffer,
                "expected matching 32-bit SHM buffer",
            );
            return;
        }
        let Some(output) = info.output.upgrade() else {
            frame.failed();
            return;
        };
        if !state.capture_output_allowed(&output) || !info.current(&output) {
            frame.failed();
            return;
        }
        state.screencopy.0.push(Pending {
            frame: frame.clone(),
            buffer,
            with_damage,
        });
        state.request_redraw();
    }

    fn destroyed(state: &mut Self, _: ClientId, frame: &Frame, _: &FrameData) {
        state.screencopy.0.retain(|pending| pending.frame != *frame);
    }
}

impl Screencopy {
    pub(crate) fn register(display: &DisplayHandle) {
        display.create_global::<Nagi, Manager, _>(3, ());
    }

    pub(crate) fn cancel(&mut self) {
        for request in self.0.drain(..) {
            request.frame.failed();
        }
    }

    pub(crate) fn cancel_output(&mut self, output: &Output) {
        self.0.retain(|request| {
            let data = request.frame.data::<FrameData>().unwrap();
            let belongs = data
                .info
                .as_ref()
                .is_some_and(|info| info.belongs_to(output));
            if belongs {
                request.frame.failed();
                false
            } else {
                true
            }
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
        let mut captures = 0;
        let mut texture = None;
        let mut rendered_cursor = None;
        self.0.retain(|request| {
            let frame = &request.frame;
            let data = frame.data::<FrameData>().unwrap();
            let info = data.info.as_ref().unwrap();
            if !request.buffer.is_alive() {
                frame.failed();
                return false;
            }
            if !info.belongs_to(output) {
                return true;
            }
            if !info.current(output) {
                frame.failed();
                return false;
            }
            let draw_elements = if data.overlay_cursor {
                elements
            } else {
                &elements[cursor_count..]
            };
            if rendered_cursor != Some(data.overlay_cursor) {
                texture = None;
                rendered_cursor = Some(data.overlay_cursor);
            }
            let mut history = data.history.0.lock().unwrap();
            if request.with_damage {
                if !history
                    .as_ref()
                    .is_some_and(|last| last.output.upgrade().as_ref() == Some(output))
                {
                    *history = Some(Damage {
                        background,
                        output: output.downgrade(),
                        region: info.region,
                        tracker: OutputDamageTracker::from_output(output),
                    });
                }
                let damage = history.as_mut().unwrap();
                let age =
                    usize::from(damage.region == info.region && damage.background == background);
                damage.background = background;
                damage.region = info.region;
                match damage.tracker.damage_output(age, draw_elements) {
                    Ok((damage, _))
                        if !damage
                            .is_some_and(|rects| rects.iter().any(|r| r.overlaps(info.region))) =>
                    {
                        return true;
                    }
                    Err(_) => {
                        frame.failed();
                        return false;
                    }
                    _ => {}
                }
            }
            let rect = info.buffer_rect();
            captures += 1;
            if let Err(error) = capture::render(
                renderer,
                output,
                draw_elements,
                background,
                &mut texture,
                rect,
                &request.buffer,
            ) {
                texture = None;
                *history = None;
                eprintln!("nagi: screencopy failed: {error}");
                frame.failed();
                return false;
            }
            frame.flags(frame::Flags::empty());
            if request.with_damage {
                frame.damage(0, 0, rect.size.w as u32, rect.size.h as u32);
            }
            let now: std::time::Duration = Clock::<Monotonic>::new().now().into();
            frame.ready(
                (now.as_secs() >> 32) as u32,
                now.as_secs() as u32,
                now.subsec_nanos(),
            );
            false
        });
        captures
    }
}
