mod cursor;
mod devices;
mod diagnostics;
mod input;
mod monitor;
mod output;
mod stats;
mod tablet;

use std::{io, time::Duration};

use smithay::{
    backend::{
        allocator::gbm::GbmDevice,
        drm::{DrmDevice, DrmDeviceFd, DrmError, DrmEvent},
        egl::{EGLContext, EGLDisplay},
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
        drm::control::{Device, connector},
        input::Libinput,
        rustix::{
            fs::{OFlags, fcntl_getfl, fcntl_setfl},
            io::Errno,
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::DeviceFd,
};

use super::Backend;
use crate::{Result, config::Config, state::Nagi};
use cursor::Cursor;
use monitor::{Candidate, Monitor};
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

#[derive(Clone, Copy, PartialEq)]
enum Probe {
    Startup,
    Hotplug,
    Resume,
    Retry,
}

#[derive(Default)]
struct Recovery {
    // A failed submission permits one rebuild, not a redraw/retry loop.
    recovering: bool,
    switch_from: Option<connector::Handle>,
    // Only routes in the current snapshot, while a fallback still exists.
    rejected: Vec<Candidate>,
}

impl Recovery {
    fn select(
        &mut self,
        candidates: &mut Vec<Candidate>,
        current: Option<&Monitor>,
    ) -> Option<connector::Handle> {
        let fallback = self
            .switch_from
            .or_else(|| current.map(|m| m.target.connector));
        let available = fallback.filter(|&c| {
            candidates
                .iter()
                .any(|v| v.target.connector == c && !self.rejected.contains(v))
        });
        if available.is_some() {
            self.rejected.retain(|v| candidates.contains(v));
            candidates.retain(|v| !self.rejected.contains(v));
        } else {
            self.rejected.clear();
        }
        available
    }
}

fn topology_error(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if let Some(io) = error.downcast_ref::<io::Error>() {
            return matches!(
                Errno::from_io_error(io),
                Some(Errno::NOENT | Errno::NODEV | Errno::STALE | Errno::AGAIN | Errno::BUSY)
            );
        }
        if matches!(
            error.downcast_ref::<DrmError>(),
            Some(
                DrmError::UnknownConnector(_)
                    | DrmError::UnknownCrtc(_)
                    | DrmError::UnknownPlane(_)
            )
        ) {
            return true;
        }
        let Some(source) = error.source() else {
            return false;
        };
        error = source;
    }
}

fn test_failed(error: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        error
            .downcast_ref::<DrmError>()
            .or_else(|| error.source()?.downcast_ref::<DrmError>()),
        Some(DrmError::TestFailed(_))
    )
}

// The published monitor survives a pause or a KMS rebuild. Its scanout and
// queued frame do not. Keep the slot across route changes and unplug/replug.
#[derive(Default)]
struct OutputSlot {
    monitor: Option<Monitor>,
    scanout: Option<Scanout>,
    recovery: Recovery,
    elements: Vec<crate::render::FrameElement>,
    stats: Option<Box<stats::Stats>>,
}

struct Active {
    gpu: diagnostics::Gpu,
    input: Libinput,
    input_source: RegistrationToken,
    udev_source: RegistrationToken,
    drm_source: RegistrationToken,
    // Probing, resetting KMS and draining stale events cover the whole card.
    retry: Option<RegistrationToken>,
    slot: OutputSlot,
    renderer: GlesRenderer,
    device: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
}

pub struct Direct {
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
            if let Some(token) = active.retry.take() {
                self.events.remove(token);
            }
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
                state.screencopy.cancel();
                state.cancel_frame_timer();
                let direct = state.direct();
                if let Some(active) = direct.active.as_mut() {
                    if let Some(token) = active.retry.take() {
                        direct.events.remove(token);
                    }
                    active.slot.recovery = Recovery::default();
                    active.input.suspend();
                    active.device.pause();
                    active.slot.retire_scanout();
                }
                state.suspend_input();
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
        events: handle,
        cursor: Cursor::new(&state.cursor_config),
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
    super::init_renderer(state, &mut renderer)?;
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
                    if let Err(error) = state.update_monitor(Probe::Hotplug) {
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
                && let Err(error) = active.slot.vblank(crtc, *metadata)
            {
                state.fail(error);
            }
        }
        DrmEvent::Error(DrmError::Access(err))
            if err.source.kind() == io::ErrorKind::WouldBlock => {}
        DrmEvent::Error(err) => state.fail(err.into()),
    })?;
    state.direct().active = Some(Active {
        gpu: diagnostics::Gpu::new(path, &mut renderer, &device),
        input,
        input_source,
        udev_source,
        drm_source,
        retry: None,
        slot: OutputSlot::default(),
        renderer,
        device,
        gbm,
    });
    state.update_monitor(Probe::Startup)?;
    if state
        .direct()
        .active
        .as_ref()
        .is_some_and(|a| a.slot.monitor.is_none())
    {
        return Err("no enabled, usable output on the primary DRM card".into());
    }
    state.draw_scanout()?;
    crate::ipc::listen(state)
}

impl OutputSlot {
    fn retire_scanout(&mut self) {
        self.scanout = None;
        self.elements.clear();
        if let Some(stats) = self.stats.as_deref_mut() {
            stats.reset_scanout();
        }
    }

    fn begin_recovery(&mut self, error: &(dyn std::error::Error + 'static)) -> bool {
        let rejected = output::incompatible(error) || test_failed(error);
        if self.recovery.recovering || !(rejected || topology_error(error)) {
            return false;
        }
        if rejected && self.recovery.switch_from.is_some() {
            self.recovery
                .rejected
                .push(self.monitor.as_ref().expect("active output").failed_route());
        }
        self.recovery.recovering = true;
        self.elements.clear();
        true
    }
}

impl Direct {
    pub(crate) fn has_scanout(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.slot.scanout.is_some())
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
            && let Some(scanout) = &mut active.slot.scanout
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
        active.slot.retire_scanout();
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
        self.update_monitor(Probe::Resume)
    }

    fn retry_monitor(&mut self) -> Result<()> {
        let direct = self.direct();
        let active = direct.active.as_mut().expect("active DRM session");
        if active.retry.is_none() {
            active.retry = Some(direct.events.insert_source(
                Timer::from_duration(Duration::from_millis(75)),
                |_, _, state| {
                    let active = state.direct().active.as_mut().expect("active DRM session");
                    active.retry = None;
                    if active.device.is_active()
                        && let Err(error) = state.update_monitor(Probe::Retry)
                    {
                        state.fail(error);
                    }
                    TimeoutAction::Drop
                },
            )?);
        }
        Ok(())
    }

    fn update_monitor(&mut self, probe: Probe) -> Result<()> {
        let direct = self.direct();
        let active = direct.active.as_mut().expect("active DRM session");
        if active.retry.is_some() {
            return Ok(());
        }
        let formats = output::renderer_formats(&active.renderer)?;
        let slot = &mut active.slot;
        let scan = monitor::candidates(
            &active.device,
            slot.monitor.as_ref(),
            &direct.config.outputs,
            &formats,
            probe == Probe::Retry,
        )
        .and_then(|mut candidates| {
            let fallback = slot.recovery.select(&mut candidates, slot.monitor.as_ref());
            if !slot.recovery.recovering {
                if let (Some(candidate), Some(monitor), Some(scanout)) =
                    (candidates.first(), &mut slot.monitor, &mut slot.scanout)
                    && monitor.reusable(candidate, scanout)?
                {
                    return Ok(None);
                }
                if candidates.is_empty() && slot.monitor.is_none() && probe == Probe::Hotplug {
                    return Ok(None);
                }
            }
            Ok(Some((candidates, fallback)))
        });
        let (candidates, fallback) = match scan {
            Ok(Some(selection)) => selection,
            Ok(None) => return Ok(()),
            Err(error) if probe != Probe::Startup && topology_error(error.as_ref()) => {
                eprintln!("nagi: incomplete DRM probe: {error}");
                if probe != Probe::Retry {
                    return self.retry_monitor();
                }
                if slot.scanout.is_some() && !slot.recovery.recovering {
                    return Ok(());
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        slot.recovery.switch_from = None;
        direct.reset()?;
        let active = direct.active.as_mut().expect("active DRM session");
        let slot = &mut active.slot;
        let mut replacement = None;
        for candidate in candidates {
            let target = &candidate.target;
            let existing = slot
                .monitor
                .as_mut()
                .filter(|m| m.target.same_monitor(target));
            let output = existing
                .as_ref()
                .map_or_else(|| target.output(), |m| m.output.clone());
            let switching = fallback.is_some_and(|c| c != target.connector);
            let mut setup = || {
                candidate.link.repair(&active.device, target.connector)?;
                Scanout::new(
                    target,
                    &output,
                    &mut active.device,
                    active.gbm.clone(),
                    &formats,
                    direct.config.drm.cursor,
                )
            };
            match setup() {
                Ok(scanout) => {
                    slot.scanout = Some(scanout);
                    if switching {
                        slot.recovery.switch_from = fallback;
                    }
                    if let Some(monitor) = existing {
                        if monitor.update(candidate) {
                            self.cancel_absolute_input();
                            self.screencopy.cancel();
                            self.cancel_frame_timer();
                            self.set_output(&output);
                            self.sync_pointer_output();
                        }
                        return Ok(());
                    }
                    replacement = Some((candidate, output));
                    break;
                }
                Err(err)
                    if output::incompatible(err.as_ref())
                        || (switching && test_failed(err.as_ref())) =>
                {
                    eprintln!("nagi: skipping {} on {:?}: {err}", target.name, target.crtc);
                    slot.recovery.rejected.push(candidate);
                }
                Err(err) if probe != Probe::Startup && topology_error(err.as_ref()) => {
                    eprintln!("nagi: lost {} during setup: {err}", target.name);
                    if probe != Probe::Retry {
                        return self.retry_monitor();
                    }
                    if !switching {
                        return Err(err);
                    }
                }
                Err(err) => return Err(err),
            }
        }
        if replacement.is_none() {
            slot.recovery = Recovery::default();
        }
        if let Some(monitor) = slot.monitor.take() {
            self.cancel_absolute_input();
            self.screencopy.cancel();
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
        if let Some((candidate, output)) = replacement {
            let monitor = Monitor::publish(candidate, output, self);
            self.direct()
                .active
                .as_mut()
                .expect("active DRM session")
                .slot
                .monitor = Some(monitor);
        }
        self.sync_pointer_output();
        Ok(())
    }

    pub(crate) fn sample_direct_animation(&mut self) {
        if self.scene.scrolling()
            && let Some(Backend::Drm(direct)) = &self.backend
            && direct
                .active
                .as_ref()
                .and_then(|active| active.slot.scanout.as_ref())
                .is_some_and(Scanout::ready)
            && self.scene.advance()
        {
            self.invalidate_pointer();
        }
    }

    pub(crate) fn draw_direct(&mut self) -> Result<()> {
        let Err(error) = self.draw_scanout() else {
            return Ok(());
        };
        let active = self.direct().active.as_mut().expect("active DRM session");
        if !active.slot.begin_recovery(error.as_ref()) {
            return Err(error);
        }
        eprintln!("nagi: DRM submission failed, rechecking outputs: {error}");
        self.retry_monitor()
    }

    fn draw_scanout(&mut self) -> Result<()> {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Ok(());
        };
        let Some(active) = direct.active.as_mut() else {
            return Ok(());
        };
        if self.failure.is_some()
            || (active.slot.recovery.recovering && active.retry.is_some())
            || !active.slot.scanout.as_ref().is_some_and(Scanout::ready)
        {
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
        let (output, frame) = active.slot.draw(
            &mut active.renderer,
            &mut self.scene,
            &mut self.screencopy,
            cursor,
            position,
        )?;
        self.finish_tick(&output, started, frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilding_a_scanout_does_not_grant_another_submission_retry() {
        let mut slot = OutputSlot::default();
        let busy = io::Error::from(Errno::BUSY);
        assert!(!slot.begin_recovery(&DrmError::DeviceInactive));
        assert!(slot.begin_recovery(&busy));
        slot.retire_scanout();
        assert!(!slot.begin_recovery(&busy));
    }

    #[test]
    fn retiring_a_scanout_abandons_only_its_own_pending_measurement() {
        let queued = || {
            let mut stats = Box::new(stats::Stats::new());
            stats.begin_draw();
            stats.queue_returned(stats::now(), true);
            OutputSlot {
                stats: Some(stats),
                ..OutputSlot::default()
            }
        };
        let mut retired = queued();
        let live = queued();
        retired.retire_scanout();
        let retired = retired.stats.unwrap().report();
        let live = live.stats.unwrap().report();
        assert_eq!(retired["abandoned"], 1);
        assert_eq!(retired["in_flight"], 0);
        assert_eq!(live["abandoned"], 0);
        assert_eq!(live["in_flight"], 1);
    }

    #[test]
    fn probe_retries_do_not_mask_device_or_master_failures() {
        for errno in [
            Errno::NOENT,
            Errno::NODEV,
            Errno::STALE,
            Errno::AGAIN,
            Errno::BUSY,
        ] {
            assert!(topology_error(&io::Error::from(errno)));
        }
        for errno in [Errno::IO, Errno::ACCESS, Errno::PERM, Errno::INVAL] {
            assert!(!topology_error(&io::Error::from(errno)));
        }
        assert!(!topology_error(&DrmError::DrmMasterFailed));
        assert!(!topology_error(&DrmError::DeviceInactive));
    }
}
