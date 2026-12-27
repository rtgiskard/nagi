mod cursor;
mod output;

use std::{io, time::Duration};

use smithay::{
    backend::{
        allocator::gbm::GbmDevice,
        drm::{DrmDevice, DrmDeviceFd, DrmError, DrmEvent},
        egl::{EGLContext, EGLDisplay},
        input::{ButtonState, InputEvent, KeyState, KeyboardKeyEvent, PointerButtonEvent},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::gles::GlesRenderer,
        session::{Event, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    input::pointer::CursorImageStatus,
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::control::Device,
        input::Libinput,
        rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::DeviceFd,
};

use super::Backend;
use crate::{Result, state::Nagi};
use cursor::Cursor;
use output::{Monitor, Scanout};

// The original descriptor identifies the libseat lease. KMS and GBM share
// a duplicate so the lease outlives all scanout resources, including on errors.
struct Card {
    session: LibSeatSession,
    fd: Option<std::os::fd::OwnedFd>,
}

impl Drop for Card {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take()
            && let Err(error) = self.session.close(fd)
        {
            eprintln!("nagi: closing DRM card: {error}");
        }
    }
}

pub struct Direct {
    input: Libinput,
    buttons: Vec<u32>,
    events: LoopHandle<'static, Nagi>,
    drm_source: RegistrationToken,
    monitor: Option<Monitor>,
    scanout: Option<Scanout>,
    cursor: Cursor,
    pub(super) renderer: GlesRenderer,
    // Drop order: restore KMS, return the lease to libseat, then release
    // GBM's last DrmDeviceFd. Otherwise Smithay drops master before seatd.
    device: DrmDevice,
    card: Card,
    gbm: GbmDevice<DrmDeviceFd>,
}

impl Drop for Direct {
    fn drop(&mut self) {
        // Release the notifier's device reference before libseat closes the seat.
        self.events.remove(self.drm_source);
        self.input.suspend();
    }
}

pub(super) fn init(events: &mut EventLoop<'static, Nagi>, state: &mut Nagi) -> Result<()> {
    let (mut session, notifier) = LibSeatSession::new()?;
    let handle = events.handle();
    handle.insert_source(notifier, |event, _, state| {
        if state.backend.is_none() {
            return;
        }
        match event {
            Event::PauseSession => {
                state.cancel_frame_timer();
                let direct = state.direct();
                direct.input.suspend();
                direct.device.pause();
                direct.scanout = None;
                let buttons = std::mem::take(&mut direct.buttons);
                state.suspend_input(&buttons);
            }
            Event::ActivateSession => {
                if let Err(error) = state.resume() {
                    state.fail(error);
                }
            }
        }
    })?;
    // seatd can deliver the initial enable asynchronously.
    if !session.is_active() {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !session.is_active() {
            let timeout = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or("timed out waiting for an active seat")?;
            events.dispatch(Some(timeout), state)?;
        }
    }
    let seat = session.seat();
    let udev = UdevBackend::new(&seat)?;
    let path = primary_gpu(&seat)?.ok_or("no DRM card on this seat")?;
    let fd = session.open(
        &path,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
    )?;
    let card = Card {
        session,
        fd: Some(fd),
    };
    // libseat chooses its own open flags. Draining old flips must never block.
    let fd = card.fd.as_ref().expect("open card").try_clone()?;
    fcntl_setfl(&fd, fcntl_getfl(&fd)? | OFlags::NONBLOCK)?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));
    let gbm = GbmDevice::new(fd.clone())?;
    // GBM owns the native display and the context is used only on this event loop.
    let display = unsafe { EGLDisplay::new(gbm.clone())? };
    let context = EGLContext::new(&display)?;
    let mut renderer = unsafe { GlesRenderer::new(context)? };
    super::init_renderer(state, &mut renderer);
    let mut input = Libinput::new_with_udev(LibinputSessionInterface::from(card.session.clone()));
    input
        .udev_assign_seat(&seat)
        .map_err(|()| "libinput could not assign seat")?;
    handle.insert_source(
        LibinputInputBackend::new(input.clone()),
        |event, _, state| {
            if state.direct().accept_input(&event) {
                state.process_input_event(event);
            }
        },
    )?;
    let (device, source) = DrmDevice::new(fd, false)?;
    let id = device.device_id();
    handle.insert_source(udev, move |event, _, state| match event {
        UdevEvent::Changed { device_id }
            if device_id == id && state.direct().device.is_active() =>
        {
            if let Err(error) = state.update_monitor() {
                state.fail(error);
            }
        }
        UdevEvent::Removed { device_id } if device_id == id => {
            state.direct().device.pause();
            state.fail("DRM card removed".into());
        }
        _ => {}
    })?;
    let drm_source = handle.insert_source(source, |event, metadata, state| match event {
        DrmEvent::VBlank(crtc) => {
            if let Some(scanout) = &mut state.direct().scanout
                && scanout.crtc() == crtc
                && let Err(error) = scanout.complete(*metadata)
            {
                state.fail(error);
            }
        }
        DrmEvent::Error(DrmError::Access(err))
            if err.source.kind() == io::ErrorKind::WouldBlock => {}
        DrmEvent::Error(err) => state.fail(err.into()),
    })?;
    state.backend = Some(Backend::Drm(Box::new(Direct {
        card,
        input,
        buttons: Vec::new(),
        events: handle,
        drm_source,
        monitor: None,
        scanout: None,
        cursor: Cursor::new(),
        renderer,
        gbm,
        device,
    })));
    state.update_monitor()?;
    if state.direct().monitor.is_none() {
        return Err("no connected output on the primary DRM card".into());
    }
    state.draw_direct()
}

impl Direct {
    fn accept_input(&mut self, event: &InputEvent<LibinputInputBackend>) -> bool {
        if !self.card.session.is_active() {
            return false;
        }
        // libinput counts each key and button across the entire seat. Forward
        // only the first press and last release, including across hotplug.
        match event {
            InputEvent::Keyboard { event, .. } => {
                event.count() == u32::from(event.state() == KeyState::Pressed)
            }
            InputEvent::PointerButton { event, .. } => {
                let pressed = event.state() == ButtonState::Pressed;
                if event.seat_button_count() != u32::from(pressed) {
                    return false;
                }
                let button = event.button_code();
                if pressed {
                    if self.monitor.is_none() {
                        return false;
                    }
                    self.buttons.push(button);
                } else {
                    let Some(index) = self.buttons.iter().position(|&b| b == button) else {
                        return false;
                    };
                    self.buttons.swap_remove(index);
                }
                true
            }
            _ => true,
        }
    }

    pub(crate) fn cursor_surface(&self) -> Option<&WlSurface> {
        match &self.cursor.image {
            CursorImageStatus::Surface(surface) => Some(surface),
            _ => None,
        }
    }

    pub(super) fn request_redraw(&mut self) {
        if let Some(scanout) = &mut self.scanout {
            scanout.dirty = true;
        }
    }

    pub(crate) fn cursor_moved(&mut self) {
        if !matches!(self.cursor.image, CursorImageStatus::Hidden) {
            self.request_redraw();
        }
    }

    pub(crate) fn cursor_destroyed(&mut self, surface: &WlSurface) {
        if matches!(&self.cursor.image, CursorImageStatus::Surface(cursor) if cursor == surface) {
            self.set_cursor(CursorImageStatus::default_named());
        }
    }

    pub(crate) fn set_cursor(&mut self, image: CursorImageStatus) {
        self.cursor.image = image;
        self.request_redraw();
    }

    fn reset(&mut self) -> Result<()> {
        self.scanout = None;
        // A blocking modeset detaches old buffers. Discard queued events before
        // reusing a CRTC: DRM events carry its id, not a session generation.
        self.device.reset_state()?;
        loop {
            match self.device.receive_events() {
                Ok(mut events) => {
                    if events.next().is_none() {
                        return Err("DRM device closed".into());
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Nagi {
    fn direct(&mut self) -> &mut Direct {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            unreachable!("DRM source without a direct session");
        };
        direct
    }

    pub(crate) fn switch_vt(&mut self, vt: i32) {
        if let Err(error) = self.direct().card.session.change_vt(vt) {
            eprintln!("nagi: cannot switch to VT {vt}: {error}");
        }
    }

    fn resume(&mut self) -> Result<()> {
        let direct = self.direct();
        direct.device.activate(false)?;
        direct
            .input
            .resume()
            .map_err(|()| "could not resume libinput")?;
        self.update_monitor()
    }

    fn update_monitor(&mut self) -> Result<()> {
        let direct = self.direct();
        let target = output::select(&direct.device, direct.monitor.as_ref())?;
        let same = direct.monitor.as_ref().map(|m| &m.target) == target.as_ref();
        if same && direct.scanout.is_some() {
            return Ok(());
        }
        if direct.monitor.is_some() || target.is_some() {
            direct.reset()?;
        }
        if !same {
            if let Some(monitor) = direct.monitor.take() {
                self.remove_output(&monitor.output);
                // Send wl_surface.leave before clients forget this wl_output.
                self.display_handle
                    .disable_global::<Self>(monitor.global.clone());
                // Let binds already in transit finish before freeing the global.
                self.direct().events.insert_source(
                    Timer::from_duration(Duration::from_secs(5)),
                    move |_, _, state| {
                        state
                            .display_handle
                            .remove_global::<Self>(monitor.global.clone());
                        TimeoutAction::Drop
                    },
                )?;
            }
            if let Some(target) = target {
                let monitor = Monitor::new(target, self);
                self.direct().monitor = Some(monitor);
            }
            self.sync_pointer_output();
        }
        let direct = self.direct();
        let Some(monitor) = &direct.monitor else {
            return Ok(());
        };
        direct.scanout = Some(Scanout::new(
            monitor,
            &mut direct.device,
            direct.gbm.clone(),
            &direct.renderer,
        )?);
        Ok(())
    }

    pub(crate) fn draw_direct(&mut self) -> Result<()> {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Ok(());
        };
        let Some(scanout) = &mut direct.scanout else {
            return Ok(());
        };
        if self.failure.is_some() || !scanout.ready() {
            return Ok(());
        }
        let position = self
            .seat
            .get_pointer()
            .expect("seat pointer")
            .current_location();
        let started = std::time::Instant::now();
        let advanced = self.scene.advance();
        let output = &direct.monitor.as_ref().expect("active output").output;
        let frame = scanout.draw(
            &mut direct.renderer,
            &self.scene,
            output,
            &direct.cursor,
            position,
        )?;
        let output = output.clone();
        if advanced {
            self.invalidate_pointer();
        }
        self.finish_tick(&output, started, frame)?;
        self.popups.cleanup();
        Ok(())
    }
}
