mod clock;
pub(crate) use clock::{FrameClock, FrameOutcome};
mod drm;
mod frame;

use std::{env, io};

use smithay::{
    backend::{
        allocator::dmabuf::Dmabuf,
        egl::EGLDevice,
        renderer::{Bind, ImportDma, ImportEgl, gles::GlesRenderer},
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        rustix::fs::{fstat, major, minor},
    },
    utils::Transform,
};

use crate::{Result, state::Nagi};
use frame::WinitFrame;

pub enum Backend {
    Winit(Box<WinitGraphicsBackend<GlesRenderer>>),
    Drm(Box<drm::Direct>),
}

impl Backend {
    pub(crate) fn renderer(&mut self) -> Option<&mut GlesRenderer> {
        match self {
            Self::Winit(backend) => Some(backend.renderer()),
            Self::Drm(backend) => backend.active_renderer(),
        }
    }
}

impl Nagi {
    pub fn request_redraw(&mut self) {
        self.invalidate_scanout(None);
        match &mut self.backend {
            Some(Backend::Winit(backend)) => backend.window().request_redraw(),
            Some(Backend::Drm(backend)) => backend.request_redraw(),
            None => {}
        }
    }

    pub(crate) fn request_active_redraw(&mut self) {
        if matches!(self.backend, Some(Backend::Winit(_))) {
            self.request_redraw();
        } else if let Some(output) = self.scene.output().cloned() {
            self.request_output_redraw(&output);
        }
    }

    pub(crate) fn request_output_redraw(&mut self, output: &Output) {
        self.invalidate_scanout(Some(output));
        self.request_output_frame(output);
    }

    // Demand alone is not a scene change. In particular a copy request must
    // neither revoke settled visibility nor restore it after a real change.
    pub(crate) fn request_output_frame(&mut self, output: &Output) {
        match &mut self.backend {
            Some(Backend::Winit(backend)) => backend.window().request_redraw(),
            Some(Backend::Drm(backend)) => {
                if let Some(id) = self.scene.output_id(output) {
                    backend.request_output_redraw(id);
                }
            }
            None => {}
        }
    }

    pub(crate) fn direct_session(&self) -> bool {
        matches!(self.backend, Some(Backend::Drm(_)))
    }

    pub(crate) fn fail(&mut self, error: Box<dyn std::error::Error>) {
        self.failure.get_or_insert(error);
        self.loop_signal.stop();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Platform {
    Winit,
    Drm,
}

fn select(display: bool, benchmark: bool, tty: impl FnOnce() -> bool) -> Result<Platform> {
    if display {
        Ok(Platform::Winit)
    } else if benchmark {
        Err("benchmark requires a Wayland or X11 display".into())
    } else if tty() {
        Ok(Platform::Drm)
    } else {
        Err("no Wayland or X11 display; start Nagi from a local Linux virtual terminal".into())
    }
}

fn virtual_terminal() -> bool {
    use std::io::IsTerminal;
    let stdin = io::stdin();
    stdin.is_terminal()
        && fstat(&stdin)
            .is_ok_and(|stat| major(stat.st_rdev) == 4 && (1..=63).contains(&minor(stat.st_rdev)))
}

pub fn init(
    event_loop: &mut EventLoop<'static, Nagi>,
    state: &mut Nagi,
    benchmark: bool,
    config: crate::config::BackendConfig,
) -> Result<()> {
    let display = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()));
    let desktop = state.desktop_session == crate::session::DesktopSession::Starting;
    if desktop && display {
        return Err("--session requires a fresh login without a parent display".into());
    }
    // Display managers can detach stdin from the VT assigned by PAM.
    match select(display, benchmark, || {
        virtual_terminal()
            || (desktop
                && env::var("XDG_VTNR")
                    .ok()
                    .and_then(|n| n.parse::<u8>().ok())
                    .is_some_and(|n| (1..=63).contains(&n)))
    })? {
        Platform::Winit => init_nested(event_loop, state),
        Platform::Drm => drm::init(event_loop, state, config),
    }
}

fn init_renderer(state: &mut Nagi, renderer: &mut GlesRenderer) -> Result<()> {
    crate::render::init_crop_shader(renderer)?;
    crate::render::init_round_shaders(renderer)?;
    crate::render::init_shadow_shaders(renderer)?;
    if renderer
        .capabilities()
        .contains(&smithay::backend::renderer::gles::Capability::Blit)
    {
        crate::render::init_blur_shader(renderer)?;
        smithay::wayland::background_effect::BackgroundEffectState::new::<Nagi>(
            &state.display_handle,
        );
    }
    let _ = renderer.bind_wl_display(&state.display_handle);
    let formats = renderer.dmabuf_formats();
    let render_node = EGLDevice::device_for_display(renderer.egl_context().display())
        .ok()
        .and_then(|device| device.try_get_render_node().ok().flatten());
    let feedback = render_node.and_then(|node| {
        smithay::wayland::dmabuf::DmabufFeedbackBuilder::new(node.dev_id(), formats.iter().copied())
            .build()
            .ok()
    });
    if render_node.is_some()
        && renderer
            .capabilities()
            .contains(&smithay::backend::renderer::gles::Capability::Blit)
        && let Some(writable) = <GlesRenderer as Bind<Dmabuf>>::supported_formats(renderer)
    {
        use smithay::backend::allocator::Fourcc;
        let supported = writable
            .intersection(&formats)
            .copied()
            .filter(|f| f.code == Fourcc::Xrgb8888)
            .collect();
        state.capture.formats.set(render_node, supported);
    }
    if let Some(feedback) = feedback {
        state
            .dmabuf_state
            .create_global_with_default_feedback::<Nagi>(&state.display_handle, &feedback);
    } else {
        state
            .dmabuf_state
            .create_global::<Nagi>(&state.display_handle, formats.iter().copied());
    }
    Ok(())
}

fn init_nested(event_loop: &mut EventLoop<Nagi>, state: &mut Nagi) -> Result<()> {
    let (mut backend, winit) = winit::init::<GlesRenderer>()?;
    init_renderer(state, backend.renderer())?;
    let mode = Mode {
        size: backend.window_size(),
        refresh: 60_000,
    };
    let output = Output::new(
        "winit".to_owned(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "Nagi".into(),
            model: "Winit".into(),
            serial_number: String::new(),
        },
    );
    let _global = output.create_global::<Nagi>(&state.display_handle);
    output.change_current_state(
        Some(mode),
        Some(Transform::Flipped180),
        None,
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    state.set_output(&output);
    let mut frame = WinitFrame::new(&output);
    state.backend = Some(Backend::Winit(Box::new(backend)));
    state.request_redraw();

    event_loop
        .handle()
        .insert_source(winit, move |event, _, state| match event {
            WinitEvent::Resized { size, .. } => {
                let previous = output.current_mode().expect("configured nested output");
                if previous.size == size {
                    return;
                }
                frame.invalidate();
                // Host sizes are transient, not selectable monitor modes.
                let mode = Mode { size, ..previous };
                output.set_preferred(mode);
                output.change_current_state(Some(mode), None, None, None);
                output.delete_mode(previous);
                state.set_output(&output);
                state.configure_lock_output(&output);
                state.request_redraw();
            }
            WinitEvent::Input(event) => state.process_input_event(event),
            WinitEvent::Focus(false) => state.suspend_input(),
            WinitEvent::Focus(true) => state.resume_input(),
            WinitEvent::Redraw => {
                if let Err(error) = frame.draw(state, &output) {
                    state.fail(error);
                }
            }
            WinitEvent::CloseRequested => state.loop_signal.stop(),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_takes_precedence_over_console_and_no_fallback_is_needed() {
        for benchmark in [false, true] {
            assert_eq!(
                select(true, benchmark, || panic!("unexpected tty probe")).unwrap(),
                Platform::Winit
            );
        }
    }

    #[test]
    fn only_local_console_without_display_can_start_drm() {
        assert_eq!(select(false, false, || true).unwrap(), Platform::Drm);
        assert!(select(false, false, || false).is_err());
        assert!(select(false, true, || true).is_err());
    }
}
