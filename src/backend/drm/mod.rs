mod cursor;
mod devices;
mod diagnostics;
mod input;
mod monitor;
mod output;
mod stats;
mod tablet;

use std::{collections::HashMap, io, time::Duration};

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
        drm::control::Device,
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
use crate::{Result, config::Config, output::OutputId, state::Nagi};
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
    slots: HashMap<OutputId, OutputSlot>,
    primary: Option<OutputId>,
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
                    for slot in active.slots.values_mut() {
                        slot.recovery = Recovery::default();
                        slot.retire_scanout();
                    }
                    active.input.suspend();
                    active.device.pause();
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
            if let Some(active) = state.direct().active.as_mut() {
                for slot in active.slots.values_mut() {
                    if let Err(error) = slot.vblank(crtc, *metadata) {
                        state.fail(error);
                        break;
                    }
                }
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
        slots: HashMap::new(),
        primary: None,
        renderer,
        device,
        gbm,
    });
    state.update_monitor(Probe::Startup)?;
    if state
        .direct()
        .active
        .as_ref()
        .is_some_and(|a| a.slots.values().all(|slot| slot.monitor.is_none()))
    {
        return Err("no enabled, usable output on the primary DRM card".into());
    }
    state.draw_scanout().map_err(|(_, error)| error)?;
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
        self.recovery.recovering = true;
        self.elements.clear();
        true
    }
}

impl Active {
    fn primary_slot(&self) -> Option<&OutputSlot> {
        self.primary.as_ref().and_then(|id| self.slots.get(id))
    }

    fn primary_slot_mut(&mut self) -> Option<&mut OutputSlot> {
        let id = self.primary.clone()?;
        self.slots.get_mut(&id)
    }
}

impl Direct {
    pub(crate) fn has_scanout(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.slots.values().any(|slot| slot.scanout.is_some()))
    }

    fn primary_monitor(&self) -> Option<&Monitor> {
        self.active.as_ref()?.primary_slot()?.monitor.as_ref()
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
        if let Some(active) = &mut self.active {
            for slot in active.slots.values_mut() {
                if let Some(scanout) = &mut slot.scanout {
                    scanout.dirty = true;
                }
            }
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
        for slot in active.slots.values_mut() {
            slot.retire_scanout();
        }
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
        let active = direct.active.as_ref().expect("active DRM session");
        if active.retry.is_some() {
            return Ok(());
        }
        let formats = output::renderer_formats(&active.renderer)?;
        let candidates = monitor::candidates(
            &active.device,
            None,
            &direct.config.outputs,
            &formats,
            probe == Probe::Retry,
        );
        let candidates = match candidates {
            Ok(candidates) => candidates,
            Err(error) if probe != Probe::Startup && topology_error(error.as_ref()) => {
                eprintln!("nagi: incomplete DRM probe: {error}");
                if probe != Probe::Retry {
                    return self.retry_monitor();
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if candidates.is_empty() && probe == Probe::Hotplug && !active.slots.is_empty() {
            return Ok(());
        }
        self.direct().reset()?;
        let (mut old, slots, primary, pending) = {
            let direct = self.direct();
            let active = direct.active.as_mut().expect("active DRM session");
            let mut old = std::mem::take(&mut active.slots);
            let mut slots = HashMap::new();
            let mut primary = None;
            let mut pending = Vec::new();
            for candidate in candidates {
                let key = OutputId(candidate.target.name.clone().into());
                let mut slot = old.remove(&key).unwrap_or_default();
                let output = slot
                    .monitor
                    .as_ref()
                    .filter(|monitor| monitor.target.same_monitor(&candidate.target))
                    .map_or_else(
                        || candidate.target.output(),
                        |monitor| monitor.output.clone(),
                    );
                let existing = slot
                    .monitor
                    .as_mut()
                    .filter(|monitor| monitor.target.same_monitor(&candidate.target));
                let mut setup = || {
                    candidate
                        .link
                        .repair(&active.device, candidate.target.connector)?;
                    Scanout::new(
                        &candidate.target,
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
                        if let Some(monitor) = existing {
                            monitor.update(candidate);
                        } else {
                            pending.push((key.clone(), candidate, output));
                        }
                        if primary.is_none() {
                            primary = Some(key.clone());
                        }
                        slots.insert(key, slot);
                    }
                    Err(error) if output::incompatible(error.as_ref()) => {
                        eprintln!(
                            "nagi: skipping {} on {:?}: {error}",
                            candidate.target.name, candidate.target.crtc
                        );
                        old.insert(key, slot);
                    }
                    Err(error) if probe != Probe::Startup && topology_error(error.as_ref()) => {
                        eprintln!("nagi: lost {} during setup: {error}", candidate.target.name);
                        old.extend(slots);
                        active.slots = old;
                        if probe != Probe::Retry {
                            return self.retry_monitor();
                        }
                        return Err(error);
                    }
                    Err(error) => {
                        old.extend(slots);
                        active.slots = old;
                        return Err(error);
                    }
                }
            }
            (old, slots, primary, pending)
        };
        for slot in old.values_mut() {
            if let Some(monitor) = slot.monitor.take() {
                self.remove_output(&monitor.output);
                self.display_handle
                    .disable_global::<Self>(monitor.global.clone());
                let global = monitor.global.clone();
                self.direct().events.insert_source(
                    Timer::from_duration(Duration::from_secs(5)),
                    move |_, _, state| {
                        state.display_handle.remove_global::<Self>(global.clone());
                        TimeoutAction::Drop
                    },
                )?;
            }
        }
        let direct = self.direct();
        let active = direct.active.as_mut().expect("active DRM session");
        active.slots = slots;
        active.primary = primary.clone();
        for (id, candidate, output) in pending {
            let monitor = Monitor::publish(candidate, output, self);
            self.direct()
                .active
                .as_mut()
                .expect("active DRM session")
                .slots
                .get_mut(&id)
                .expect("published output slot")
                .monitor = Some(monitor);
        }
        let outputs = self
            .direct()
            .active
            .as_ref()
            .expect("active DRM session")
            .slots
            .iter()
            .filter_map(|(id, slot)| {
                slot.monitor
                    .as_ref()
                    .map(|monitor| (id.clone(), monitor.output.clone()))
            })
            .collect::<Vec<_>>();
        for (id, output) in outputs {
            self.scene
                .attach_output(&output, Some(&id) == primary.as_ref());
        }
        self.sync_pointer_output();
        Ok(())
    }

    pub(crate) fn sample_direct_animation(&mut self) {
        if self.scene.scrolling()
            && let Some(Backend::Drm(direct)) = &self.backend
            && direct.active.as_ref().is_some_and(|active| {
                active
                    .slots
                    .values()
                    .any(|slot| slot.scanout.as_ref().is_some_and(Scanout::ready))
            })
            && self.scene.advance()
        {
            self.invalidate_pointer();
        }
    }

    pub(crate) fn draw_direct(&mut self) -> Result<()> {
        let Err((id, error)) = self.draw_scanout() else {
            return Ok(());
        };
        let active = self.direct().active.as_mut().expect("active DRM session");
        let slot = active.slots.get_mut(&id).expect("failed DRM output slot");
        if !slot.begin_recovery(error.as_ref()) {
            return Err(error);
        }
        eprintln!("nagi: DRM submission failed on {id:?}, rechecking outputs: {error}");
        self.retry_monitor()
    }

    fn draw_scanout(&mut self) -> std::result::Result<(), (OutputId, Box<dyn std::error::Error>)> {
        let failed = self.failure.is_some();
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Ok(());
        };
        let Some(active) = direct.active.as_mut() else {
            return Ok(());
        };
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
        let mut drawn = Vec::new();
        for (id, slot) in &mut active.slots {
            if failed
                || (slot.recovery.recovering && active.retry.is_some())
                || !slot.scanout.as_ref().is_some_and(Scanout::ready)
            {
                continue;
            }
            let started = std::time::Instant::now();
            let (output, frame) = slot
                .draw(
                    &mut active.renderer,
                    &mut self.scene,
                    &mut self.screencopy,
                    cursor,
                    position,
                )
                .map_err(|error| (id.clone(), error))?;
            drawn.push((id.clone(), output, started, frame));
        }
        for (id, output, started, frame) in drawn {
            self.finish_tick(&output, started, frame)
                .map_err(|error| (id, error))?;
        }
        Ok(())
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
