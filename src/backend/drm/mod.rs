mod cursor;
mod devices;
mod input;
mod monitor;
mod output;
mod tablet;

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
use crate::{Result, config::Config, state::Nagi};
use cursor::Cursor;
use monitor::Monitor;
use output::Scanout;

// The original descriptor identifies the libseat lease. Keep the shared
// master alive through session.close(), even if GBM initialization fails.
struct Card {
    session: LibSeatSession,
    fd: Option<std::os::fd::OwnedFd>,
    master: Option<DrmDeviceFd>,
}

impl Card {
    fn open(&mut self, path: &std::path::Path) -> Result<DrmDeviceFd> {
        let fd = self.session.open(
            path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY,
        )?;
        let fd = &*self.fd.insert(fd);
        fcntl_setfl(fd, fcntl_getfl(fd)? | OFlags::NONBLOCK)?;
        let master = DrmDeviceFd::new(DeviceFd::from(fd.try_clone()?));
        Ok(self.master.insert(master).clone())
    }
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

struct Active {
    input: Libinput,
    input_source: RegistrationToken,
    udev_source: RegistrationToken,
    drm_source: RegistrationToken,
    monitor: Option<Monitor>,
    scanout: Option<Scanout>,
    elements: Vec<crate::render::FrameElement>,
    renderer: GlesRenderer,
    device: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
}

pub struct Direct {
    buttons: Vec<u32>,
    events: LoopHandle<'static, Nagi>,
    cursor: Cursor,
    devices: devices::Devices,
    config: Config,
    // Drop scanout and restore KMS before returning the lease to libseat.
    active: Option<Active>,
    card: Card,
}

impl Drop for Direct {
    fn drop(&mut self) {
        if let Some(active) = self.active.as_mut() {
            self.events.remove(active.input_source);
            self.events.remove(active.udev_source);
            self.events.remove(active.drm_source);
            active.input.suspend();
        }
    }
}

pub(super) fn init(
    events: &mut EventLoop<'static, Nagi>,
    state: &mut Nagi,
    config: Config,
) -> Result<()> {
    let (session, notifier) = LibSeatSession::new()?;
    let handle = events.handle();
    handle.insert_source(notifier, |event, _, state| {
        if state.backend.is_none() || state.failure.is_some() {
            return;
        }
        match event {
            Event::PauseSession => {
                state.cancel_frame_timer();
                let direct = state.direct();
                if let Some(active) = direct.active.as_mut() {
                    active.input.suspend();
                    active.device.pause();
                    active.scanout = None;
                }
                let buttons = std::mem::take(&mut direct.buttons);
                state.suspend_input(&buttons);
                state.cancel_absolute_input();
            }
            Event::ActivateSession => {
                if let Err(error) = state.activate_direct() {
                    state.fail(error);
                }
            }
        }
    })?;
    tablet::register(&state.display_handle);
    let card = Card {
        session,
        fd: None,
        master: None,
    };
    state.backend = Some(Backend::Drm(Box::new(Direct {
        buttons: Vec::new(),
        events: handle,
        cursor: Cursor::new(),
        devices: devices::Devices::default(),
        config,
        active: None,
        card,
    })));
    initialize_direct(state)
}

fn initialize_direct(state: &mut Nagi) -> Result<()> {
    let direct = state.direct();
    if !direct.card.session.is_active() {
        return Ok(());
    }
    let seat = direct.card.session.seat();
    let path = primary_gpu(&seat)?.ok_or("no DRM card on this seat")?;
    let drm_fd = direct.card.open(&path)?;
    let session = direct.card.session.clone();
    let handle = direct.events.clone();
    let gbm = GbmDevice::new(drm_fd.clone())?;
    let display = unsafe { EGLDisplay::new(gbm.clone())? };
    let context = EGLContext::new(&display)?;
    let mut renderer = unsafe { GlesRenderer::new(context)? };
    super::init_renderer(state, &mut renderer);
    let mut input = Libinput::new_with_udev(LibinputSessionInterface::from(session));
    input
        .udev_assign_seat(&seat)
        .map_err(|()| "libinput could not assign seat")?;
    let input_source = handle.insert_source(
        LibinputInputBackend::new(input.clone()),
        |event, _, state| state.process_libinput(event),
    )?;
    let (device, drm_notifier) = DrmDevice::new(drm_fd, false)?;
    let id = device.device_id();
    let udev_source =
        handle.insert_source(
            UdevBackend::new(&seat)?,
            move |event, _, state| match event {
                UdevEvent::Changed { device_id }
                    if device_id == id
                        && state
                            .direct()
                            .active
                            .as_ref()
                            .is_some_and(|a| a.device.is_active()) =>
                {
                    if let Err(error) = state.update_monitor() {
                        state.fail(error);
                    }
                }
                UdevEvent::Removed { device_id } if device_id == id => {
                    if let Some(active) = state.direct().active.as_mut() {
                        active.device.pause();
                    }
                    state.fail("DRM card removed".into());
                }
                _ => {}
            },
        )?;
    let drm_source = handle.insert_source(drm_notifier, |event, metadata, state| match event {
        DrmEvent::VBlank(crtc) => {
            if let Some(active) = state.direct().active.as_mut()
                && let Some(scanout) = &mut active.scanout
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
    state.direct().active = Some(Active {
        input,
        input_source,
        udev_source,
        drm_source,
        monitor: None,
        scanout: None,
        elements: Vec::new(),
        renderer,
        device,
        gbm,
    });
    state.update_monitor()?;
    if state
        .direct()
        .active
        .as_ref()
        .is_some_and(|a| a.monitor.is_none())
    {
        return Err("no enabled, usable output on the primary DRM card".into());
    }
    state.draw_direct()
}

impl Direct {
    pub(crate) fn has_scanout(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.scanout.is_some())
    }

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
                    if self.active.as_ref().is_none_or(|a| a.monitor.is_none()) {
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
        let cursor = self
            .devices
            .tablets
            .pen()
            .map_or(&self.cursor, |pen| &pen.cursor);
        match &cursor.image {
            CursorImageStatus::Surface(surface) => Some(surface),
            _ => None,
        }
    }

    pub(crate) fn active_renderer(&mut self) -> Option<&mut GlesRenderer> {
        self.active.as_mut().map(|active| &mut active.renderer)
    }

    pub(super) fn request_redraw(&mut self) {
        if let Some(active) = &mut self.active
            && let Some(scanout) = &mut active.scanout
        {
            scanout.dirty = true;
        }
    }

    fn update_tablets(&mut self, update: impl FnOnce(&mut tablet::Tablets, &Cursor)) {
        let tablets = &mut self.devices.tablets;
        let before = self.cursor.presentation(tablets.pen());
        update(tablets, &self.cursor);
        if before != self.cursor.presentation(tablets.pen()) {
            self.request_redraw();
        }
    }

    pub(crate) fn cursor_moved(&mut self) {
        if self.devices.tablets.pen().is_none()
            && !matches!(self.cursor.image, CursorImageStatus::Hidden)
        {
            self.request_redraw();
        }
    }

    pub(crate) fn cursor_destroyed(&mut self, surface: &WlSurface) -> bool {
        let changed = self.devices.tablets.surface_destroyed(surface);
        if matches!(&self.cursor.image, CursorImageStatus::Surface(cursor) if cursor == surface) {
            self.cursor.image = CursorImageStatus::default_named();
            return changed || self.devices.tablets.pen().is_none();
        }
        changed
    }

    pub(crate) fn set_cursor(&mut self, image: CursorImageStatus) {
        // Smithay may have changed the hotspot of the same surface.
        let changed = image != self.cursor.image || matches!(image, CursorImageStatus::Surface(_));
        self.cursor.image = image;
        if changed && self.devices.tablets.pen().is_none() {
            self.request_redraw();
        }
    }

    fn reset(&mut self) -> Result<()> {
        let active = self
            .active
            .as_mut()
            .ok_or("DRM session is not initialized")?;
        active.scanout = None;
        // A blocking modeset detaches old buffers. Discard queued events before
        // reusing a CRTC: DRM events carry its id, not a session generation.
        active.device.reset_state()?;
        loop {
            match active.device.receive_events() {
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

    fn activate_direct(&mut self) -> Result<()> {
        if self.direct().active.is_none() {
            return initialize_direct(self);
        }
        let direct = self.direct();
        let active = direct.active.as_mut().expect("active DRM session");
        active.device.activate(false)?;
        active
            .input
            .resume()
            .map_err(|()| "could not resume libinput")?;
        self.update_monitor()
    }

    fn update_monitor(&mut self) -> Result<()> {
        let direct = self.direct();
        let Some(active) = direct.active.as_ref() else {
            return Ok(());
        };
        let mut candidates = monitor::candidates(
            &active.device,
            active.monitor.as_ref(),
            &direct.config.outputs,
        )?
        .peekable();
        let current = active.monitor.as_ref().map(|m| &m.target);
        if candidates.peek() == current && (current.is_none() || active.scanout.is_some()) {
            return Ok(());
        }
        direct.reset()?;
        let active = direct.active.as_mut().expect("active DRM session");
        let mut replacement = None;
        for target in candidates {
            let existing = active.monitor.as_ref().filter(|m| m.target == target);
            let output = existing.map_or_else(|| target.output(), |m| m.output.clone());
            match Scanout::new(
                &target,
                &output,
                &mut active.device,
                active.gbm.clone(),
                &active.renderer,
                direct.config.drm.cursor,
            ) {
                Ok(scanout) => {
                    active.scanout = Some(scanout);
                    if existing.is_some() {
                        return Ok(());
                    }
                    replacement = Some((target, output));
                    break;
                }
                Err(err) if output::incompatible(err.as_ref()) => {
                    eprintln!("nagi: skipping {}: {err}", target.name);
                }
                Err(err) => return Err(err),
            }
        }
        if let Some(monitor) = self.direct().active.as_mut().and_then(|a| a.monitor.take()) {
            self.cancel_absolute_input();
            self.remove_output(&monitor.output);
            self.display_handle
                .disable_global::<Self>(monitor.global.clone());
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
        if let Some((target, output)) = replacement {
            let monitor = Monitor::publish(target, output, self);
            self.direct()
                .active
                .as_mut()
                .expect("active DRM session")
                .monitor = Some(monitor);
        }
        self.sync_pointer_output();
        Ok(())
    }

    pub(crate) fn draw_direct(&mut self) -> Result<()> {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Ok(());
        };
        let Some(active) = direct.active.as_mut() else {
            return Ok(());
        };
        if self.failure.is_some() || !active.scanout.as_ref().is_some_and(Scanout::ready) {
            return Ok(());
        }
        let (cursor, position) = match direct.devices.tablets.pen() {
            Some(pen) => (&pen.cursor, pen.position),
            None => (
                &direct.cursor,
                self.seat
                    .get_pointer()
                    .expect("seat pointer")
                    .current_location(),
            ),
        };
        let started = std::time::Instant::now();
        let advanced = self.scene.advance();
        let (output, frame) = active.draw(&mut self.scene, cursor, position)?;
        if advanced {
            self.invalidate_pointer();
        }
        self.finish_tick(&output, started, frame)?;
        self.popups.cleanup();
        Ok(())
    }
}
