mod cursor;
mod devices;
mod diagnostics;
mod handover;
mod input;
mod monitor;
mod output;
mod stats;
mod tablet;

use std::{
    collections::HashMap,
    io,
    time::{Duration, Instant},
};

use smithay::wayland::drm_syncobj::{DrmSyncobjState, supports_syncobj_eventfd};
use smithay::{
    backend::{
        allocator::{format::FormatSet, gbm::GbmDevice},
        drm::{DrmDevice, DrmDeviceFd, DrmError, DrmEvent},
        egl::{EGLContext, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::gles::GlesRenderer,
        session::{Event, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, primary_gpu},
    },
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::{
        calloop::{
            EventLoop, LoopHandle, RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::control::{Device, crtc},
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
use crate::protocol::output_management::{self, Head, Settings, StaleTopology};
use crate::protocol::output_power::OutputPower;
use crate::{Result, config::BackendConfig, output::OutputId, state::Nagi};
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
enum Probe<'a> {
    Startup,
    Hotplug,
    Resume,
    Retry,
    Test(&'a [Option<Settings>]),
    Apply(&'a [Option<Settings>]),
    Reload { outputs_changed: bool },
}

#[derive(Default)]
struct Recovery {
    // A failed submission permits one rebuild, not a redraw/retry loop.
    recovering: bool,
    rejected: bool,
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

fn route_error(error: &(dyn std::error::Error + 'static)) -> bool {
    output::incompatible(error) || test_failed(error)
}

// A published monitor survives pause and KMS reset. A staged scanout is
// never inserted here until its matching monitor has been published.
#[derive(Default)]
struct OutputSlot<M = Monitor> {
    monitor: M,
    power: OutputPower,
    priority: usize,
    scanout: Option<Scanout>,
    recovery: Recovery,
    elements: Vec<crate::render::FrameElement>,
    blur_scratch: Vec<smithay::utils::Rectangle<i32, smithay::utils::Physical>>,
    capture_scratch: crate::render::capture::Scratch,
    stats: Option<Box<stats::Stats>>,
}

type StagedScanout = (OutputId, Output, Scanout);

struct StagedOutput {
    id: OutputId,
    candidate: monitor::Candidate,
    output: Output,
    scanout: Scanout,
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
    cursor_dirty: bool,
    devices: devices::Devices,
    config: BackendConfig,
    // Drop scanout and restore KMS before returning the lease to libseat.
    active: Option<Active>,
    stats_pending: bool,
    card: Card,
    // Reuse frame bookkeeping storage instead of allocating once per draw.
    drawn_frames: Vec<(OutputId, Output, Instant, crate::backend::FrameOutcome)>,
    powered_down_outputs: Vec<Output>,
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
    config: BackendConfig,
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
                state.capture.cancel();
                state.cancel_frame_timer();
                state.cancel_pending_measurement();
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
            Event::ActivateSession => match state.activate_direct() {
                Ok(()) => state.resume_input(),
                Err(error) => state.fail(error),
            },
        }
    })?;
    tablet::register(&state.display_handle);
    output_management::register(&state.display_handle);
    crate::protocol::output_power::register(&state.display_handle);
    let card = Card {
        session,
        fd: None,
        master: None,
    };
    state.backend = Some(Backend::Drm(Box::new(Direct {
        events: handle,
        cursor: Cursor::new(&state.cursor_config),
        cursor_dirty: false,
        devices: devices::Devices::default(),
        config,
        active: None,
        stats_pending: false,
        card,
        drawn_frames: Vec::new(),
        powered_down_outputs: Vec::new(),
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
                    match slot.vblank(crtc, *metadata, &mut active.renderer) {
                        Ok(None) => continue,
                        Ok(Some(request)) => {
                            let output = slot.monitor.output.clone();
                            state.session_lock.presented(&output, request);
                        }
                        Err(error) => state.fail(error),
                    }
                    break;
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
    let import_device = state
        .direct()
        .active
        .as_ref()
        .expect("active DRM backend")
        .device
        .device_fd()
        .clone();
    if supports_syncobj_eventfd(&import_device) {
        if let Some(syncobj) = state.drm_syncobj_state.as_mut() {
            syncobj.close_device().update_device(import_device);
        } else {
            state.drm_syncobj_state = Some(DrmSyncobjState::new::<Nagi>(
                &state.display_handle,
                import_device,
            ));
        }
    }
    state.update_monitor(Probe::Startup)?;
    if state
        .direct()
        .active
        .as_ref()
        .is_some_and(|a| a.slots.is_empty())
    {
        return Err("no enabled, usable output on the primary DRM card".into());
    }
    state.draw_direct()?;
    Ok(())
}

impl<M> OutputSlot<M> {
    fn retire_scanout(&mut self) {
        self.scanout = None;
        self.elements.clear();
        if let Some(stats) = self.stats.as_deref_mut() {
            stats.reset_scanout();
        }
    }

    fn begin_recovery(&mut self, error: &(dyn std::error::Error + 'static)) -> bool {
        let rejected = route_error(error);
        if self.recovery.recovering || !(rejected || topology_error(error)) {
            return false;
        }
        self.recovery = Recovery {
            recovering: true,
            rejected,
        };
        self.elements.clear();
        true
    }
}

impl Active {
    fn primary_slot(&self) -> Option<&OutputSlot> {
        self.primary.as_ref().and_then(|id| self.slots.get(id))
    }

    fn primary_slot_mut(&mut self) -> Option<&mut OutputSlot> {
        self.slots.get_mut(self.primary.as_ref()?)
    }
}

impl Direct {
    pub(crate) fn output_powered_off(&self, output: &Output) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active
                .slots
                .values()
                .any(|slot| slot.monitor.output == *output && slot.power.off())
        })
    }

    pub(crate) fn output_power_mut(&mut self, output: &Output) -> Option<&mut OutputPower> {
        self.active
            .as_mut()?
            .slots
            .values_mut()
            .find(|slot| slot.monitor.output == *output)
            .map(|slot| &mut slot.power)
    }

    pub(crate) fn has_scanout(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.slots.values().any(|slot| slot.scanout.is_some()))
    }

    fn primary_monitor(&self) -> Option<&Monitor> {
        Some(&self.active.as_ref()?.primary_slot()?.monitor)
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
                slot.request_frame();
            }
        }
    }

    fn update_tablets(&mut self, update: impl FnOnce(&mut tablet::Tablets, &Cursor)) {
        let tablets = &mut self.devices.tablets;
        let before = self.cursor.presentation(tablets.pen());
        update(tablets, &self.cursor);
        self.cursor_dirty |= before != self.cursor.presentation(tablets.pen());
    }

    pub(crate) fn cursor_moved(&mut self, output: Option<&OutputId>) {
        // Crossing already invalidates both desktops. Ordinary pointer motion
        // only changes the cursor plane on the display containing the seat.
        if self.devices.tablets.pen().is_none()
            && !matches!(self.cursor.image, CursorImageStatus::Hidden)
            && let Some(id) = output
        {
            self.request_output_redraw(id);
        }
    }

    pub(super) fn request_output_redraw(&mut self, id: &OutputId) {
        if let Some(slot) = self
            .active
            .as_mut()
            .and_then(|active| active.slots.get_mut(id))
        {
            slot.request_frame();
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
        self.cursor_dirty |= changed && self.devices.tablets.pen().is_none();
    }

    fn setup_scanout(
        &mut self,
        candidate: &mut monitor::Candidate,
        crtc: crtc::Handle,
        formats: &FormatSet,
    ) -> Result<StagedScanout> {
        let active = self.active.as_mut().expect("active DRM session");
        candidate.target.crtc = crtc;
        let target = &candidate.target;
        let id = OutputId(target.name.as_str().into());
        let previous = active
            .slots
            .get(&id)
            .filter(|slot| slot.monitor.target.same_monitor(target));
        let output = previous.map_or_else(|| target.output(), |slot| slot.monitor.output.clone());
        candidate.link.repair(&active.device, target.connector)?;
        let scanout = Scanout::new(
            target,
            &output,
            &mut active.device,
            active.gbm.clone(),
            formats,
            self.config.drm.cursor,
        )?;
        Ok((id, output, scanout))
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

    pub(crate) fn reload_backend_config(&mut self, config: BackendConfig) -> Result<()> {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Ok(());
        };
        let outputs_changed = direct.config.outputs != config.outputs;
        let rebuild = outputs_changed || direct.config.drm != config.drm;
        let old = std::mem::replace(&mut direct.config, config);
        if rebuild && let Err(error) = self.update_monitor(Probe::Reload { outputs_changed }) {
            self.direct().config = old;
            self.restore_outputs();
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn configure_outputs(
        &mut self,
        plan: &[Option<Settings>],
        test: bool,
    ) -> Result<()> {
        let probe = if test {
            Probe::Test(plan)
        } else {
            Probe::Apply(plan)
        };
        let result = self.update_monitor(probe);
        if let Err(error) = &result {
            if !test {
                self.restore_outputs();
            }
            if error.is::<StaleTopology>() {
                self.update_monitor(Probe::Hotplug)?;
            }
        }
        result
    }

    fn restore_outputs(&mut self) {
        // Validation failures leave the old scanouts intact. After reset, the
        // published slots and live overrides still describe the previous state.
        if let Some(Backend::Drm(direct)) = &self.backend
            && direct.active.as_ref().is_some_and(|active| {
                active.device.is_active() && active.slots.values().any(|s| s.scanout.is_none())
            })
            && let Err(error) = self.update_monitor(Probe::Resume)
        {
            self.fail(error);
        }
    }

    fn publish_heads(&mut self, mut heads: Vec<Head>) {
        let active = self.direct().active.as_ref().expect("active DRM session");
        for head in &mut heads {
            head.current = active
                .slots
                .values()
                .find(|s| s.monitor.target.name == head.name)
                .map(|slot| {
                    slot.monitor
                        .target
                        .settings(slot.scanout.as_ref().is_some_and(Scanout::adaptive_sync))
                });
        }
        self.output_management.publish(&self.display_handle, heads);
    }

    fn update_monitor(&mut self, probe: Probe<'_>) -> Result<()> {
        let requested = match probe {
            Probe::Apply(plan) | Probe::Test(plan) => Some(plan),
            _ => None,
        };
        let strict = requested.is_some() || matches!(probe, Probe::Reload { .. });
        let startup = probe == Probe::Startup && !self.session_lock_active();
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return Err("no direct session".into());
        };
        let active = direct
            .active
            .as_ref()
            .ok_or("DRM session is not initialized")?;
        if strict && (active.retry.is_some() || !active.device.is_active()) {
            return Err("DRM session is not ready for reconfiguration".into());
        }
        if active.retry.is_some() {
            return Ok(());
        }
        let formats = output::renderer_formats(&active.renderer)?;
        let candidates = monitor::candidates(
            &active.device,
            &active.slots,
            &direct.config.outputs,
            &formats,
            probe == Probe::Retry,
            if matches!(
                probe,
                Probe::Reload {
                    outputs_changed: true
                }
            ) {
                &[]
            } else {
                &self.output_management.heads
            },
            requested,
        );
        let mut snapshot = match candidates {
            Ok(snapshot) => snapshot,
            Err(error) if !strict && probe != Probe::Startup && topology_error(error.as_ref()) => {
                eprintln!("nagi: incomplete DRM probe: {error}");
                if probe != Probe::Retry {
                    return self.retry_monitor();
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        if strict && !snapshot.routable() {
            return Err("requested outputs cannot use distinct CRTCs".into());
        }
        if matches!(probe, Probe::Test(_)) {
            return Ok(());
        }
        // A successful empty snapshot is a disconnect, not a failed probe.
        // Ignore unrelated udev notifications without dropping queued flips.
        if matches!(probe, Probe::Hotplug | Probe::Retry) && snapshot.unchanged(&active.slots) {
            self.publish_heads(snapshot.heads);
            return Ok(());
        }
        let monitor::Snapshot {
            mut candidates,
            routes,
            heads,
        } = snapshot;
        // Logical-only edits do not require taking down KMS or losing flips.
        if matches!(probe, Probe::Apply(_))
            && candidates.len() == active.slots.len()
            && candidates.iter().all(|c| {
                active.slots.values().any(|slot| {
                    slot.monitor.target.same_monitor(&c.target)
                        && !c.link.bad
                        && slot.monitor.target.mode == c.target.mode
                        && slot.monitor.target.crtc == c.target.crtc
                        && slot
                            .scanout
                            .as_ref()
                            .is_some_and(|s| s.adaptive_sync() == c.target.variable_refresh_rate)
                })
            })
        {
            let active = direct.active.as_mut().expect("active DRM session");
            let staged: Vec<_> = candidates
                .into_iter()
                .map(|candidate| {
                    let id = OutputId(candidate.target.name.as_str().into());
                    let slot = active.slots.get_mut(&id).unwrap();
                    StagedOutput {
                        id,
                        candidate,
                        output: slot.monitor.output.clone(),
                        scanout: slot.scanout.take().unwrap(),
                    }
                })
                .collect();
            self.commit_outputs(staged.into_iter());
            self.publish_heads(heads);
            self.request_redraw();
            return Ok(());
        }
        let mut incomplete = None;
        let handover = startup && active.device.is_atomic();
        let mut last_rejection = None;
        let staged = (|| {
            // Only a fresh DRM file has no nagi flips to retire. A rejected
            // handover drops all staged claims before the normal reset/rematch.
            if handover {
                match direct.handover(&mut candidates, &routes, &formats) {
                    Ok(Some(staged)) => return Ok(staged),
                    Ok(None) => (),
                    Err(error) if handover::can_reset(error.as_ref()) => {
                        eprintln!("nagi: DRM handover failed, resetting: {error}");
                    }
                    Err(error) => return Err(error),
                }
            }
            direct.reset()?;
            monitor::stage_routes(routes, strict, |index, crtc| {
                let candidate = &mut candidates[index];
                match direct.setup_scanout(candidate, crtc, &formats) {
                    Ok((id, output, mut scanout)) => {
                        // Legacy buffer tests perform a real modeset, even for
                        // a sleeping output. Failure to turn it off is fatal.
                        let active = direct.active.as_ref().expect("active DRM session");
                        if !active.device.is_atomic()
                            && active.slots.get(&id).is_some_and(|slot| {
                                slot.monitor.output == output && slot.power.off()
                            })
                        {
                            scanout.power_off(&active.device)?;
                        }
                        Ok(Some((id, output, scanout)))
                    }
                    Err(error) if route_error(error.as_ref()) => {
                        let target = &candidate.target;
                        eprintln!("nagi: skipping {} on {crtc:?}: {error}", target.name);
                        last_rejection = Some(error);
                        Ok(None)
                    }
                    Err(error) if topology_error(error.as_ref()) => {
                        let target = &candidate.target;
                        eprintln!("nagi: lost {} during setup: {error}", target.name);
                        incomplete = Some(error);
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            })
        })();
        let mut staged = match staged {
            Ok(staged) => staged,
            Err(error) if strict => return Err(error),
            Err(error) => {
                // A card failure after reset leaves no live scanout. Do not
                // restore the old map or publish a partially tested desktop.
                self.commit_outputs(std::iter::empty());
                self.publish_heads(heads);
                if matches!(probe, Probe::Hotplug | Probe::Resume) && topology_error(error.as_ref())
                {
                    eprintln!("nagi: incomplete DRM reset: {error}");
                    return self.retry_monitor();
                }
                return Err(error);
            }
        };
        if strict {
            let active = direct.active.as_mut().expect("active DRM session");
            for (candidate, slot) in candidates.iter().zip(&mut staged) {
                let (id, output, scanout) = slot.as_mut().expect("all requested routes staged");
                if requested.is_some()
                    && scanout.adaptive_sync() != candidate.target.variable_refresh_rate
                {
                    return Err("requested adaptive sync rejected by KMS".into());
                }
                if !active
                    .slots
                    .get(id)
                    .is_some_and(|old| old.monitor.output == *output && old.power.off())
                {
                    scanout.commit_modeset(&candidate.target, output, &mut active.renderer)?;
                }
            }
        } else if staged.iter().any(Option::is_none) {
            monitor::place(&mut candidates, |i| staged[i].is_some());
        }
        self.commit_outputs(
            candidates
                .into_iter()
                .zip(staged)
                .filter_map(|(candidate, slot)| {
                    let (id, output, scanout) = slot?;
                    Some(StagedOutput {
                        id,
                        candidate,
                        output,
                        scanout,
                    })
                }),
        );
        self.publish_heads(heads);
        if let Some(error) = incomplete {
            if matches!(probe, Probe::Hotplug | Probe::Resume) {
                return self.retry_monitor();
            }
            if !self.direct().has_scanout() {
                return Err(error);
            }
        }
        if probe == Probe::Startup
            && !self.direct().has_scanout()
            && let Some(error) = last_rejection
        {
            return Err(error);
        }
        Ok(())
    }

    fn retire_monitor(&mut self, monitor: Monitor) {
        self.remove_output(&monitor.output);
        self.display_handle
            .disable_global::<Self>(monitor.global.clone());
        let global = monitor.global.clone();
        if let Err(error) = self.direct().events.insert_source(
            Timer::from_duration(Duration::from_secs(5)),
            move |_, _, state| {
                state.display_handle.remove_global::<Self>(global.clone());
                TimeoutAction::Drop
            },
        ) {
            eprintln!("nagi: cannot defer DRM global removal: {error}");
            self.display_handle.remove_global::<Self>(monitor.global);
        }
    }

    fn commit_outputs(&mut self, staged: impl Iterator<Item = StagedOutput>) {
        let previous = self.scene.primary_output().cloned();
        let active = self.direct().active.as_mut().expect("active DRM session");
        let mut old = std::mem::take(&mut active.slots);
        let mut slots = HashMap::with_capacity(staged.size_hint().1.unwrap_or_default());
        let mut primary = None;
        let mut primary_changed = false;
        let mut secondary = Vec::new();
        for StagedOutput {
            id,
            candidate,
            output,
            scanout,
        } in staged
        {
            let priority = candidate.priority;
            let (slot, changed) = match old.remove(&id) {
                Some(mut slot) if slot.monitor.output == output => {
                    let changed = slot.monitor.update(candidate);
                    slot.scanout = Some(scanout);
                    slot.priority = priority;
                    (slot, changed)
                }
                replaced => {
                    if let Some(slot) = replaced {
                        self.retire_monitor(slot.monitor);
                    }
                    let slot = OutputSlot {
                        monitor: Monitor::publish(candidate, output, self),
                        power: OutputPower::default(),
                        priority,
                        scanout: Some(scanout),
                        recovery: Recovery::default(),
                        elements: Vec::new(),
                        blur_scratch: Vec::new(),
                        capture_scratch: Default::default(),
                        stats: None,
                    };
                    (slot, true)
                }
            };
            if primary.is_none() {
                primary_changed = changed || previous.as_ref() != Some(&slot.monitor.output);
                primary = Some(id.clone());
            } else if changed {
                // Reattaching the seat's output ends a drag and resets capture
                // history. A transaction on a different head must do neither.
                secondary.push(slot.monitor.output.clone());
            }
            if changed {
                self.configure_lock_output(&slot.monitor.output);
            }
            slots.insert(id, slot);
        }
        for slot in old.into_values() {
            self.retire_monitor(slot.monitor);
        }
        let active = self.direct().active.as_mut().expect("active DRM session");
        active.slots = slots;
        active.primary = primary;
        let output = active
            .primary_slot()
            .map(|slot| slot.monitor.output.clone());
        if primary_changed || output.is_none() && previous.is_some() {
            self.cancel_absolute_input();
            if let Some(output) = output {
                self.set_output(&output);
            }
        }
        for output in secondary {
            self.attach_secondary_output(&output);
        }
        self.sync_pointer_output();
    }

    fn retire_failed_output(&mut self, id: &OutputId) -> Result<()> {
        let active = self.direct().active.as_mut().expect("active DRM session");
        let mut slot = active.slots.remove(id).expect("failed DRM output slot");
        slot.retire_scanout();
        let primary = active.primary.as_ref() == Some(id);
        if primary {
            active.primary = active
                .slots
                .iter()
                .min_by(|(a, left), (b, right)| {
                    left.priority
                        .cmp(&right.priority)
                        .then_with(|| a.0.cmp(&b.0))
                })
                .map(|(id, _)| id.clone());
        }
        self.retire_monitor(slot.monitor);
        self.output_management.scanout_changed(&id.0, None);
        if primary {
            self.cancel_absolute_input();
            if let Some(output) = self.direct().primary_monitor().map(|m| m.output.clone()) {
                self.set_output(&output);
            }
        }
        self.sync_pointer_output();
        Ok(())
    }

    pub(crate) fn sample_direct_animation(&mut self) {
        if self.scene.animating()
            && let Some(Backend::Drm(direct)) = &self.backend
            && let Some(id) = self.scene.layout.active_output()
            && let Some(slot) = direct
                .active
                .as_ref()
                .and_then(|active| active.slots.get(id))
            && slot.ready()
        {
            let now = Instant::now();
            let period = self.scene.period();
            let at = now
                + slot
                    .scanout
                    .as_ref()
                    .map_or(period, |scanout| scanout.presentation_delay(period));
            self.advance_animations(at);
        }
    }

    pub(crate) fn draw_direct(&mut self) -> Result<()> {
        let Err((id, error)) = self.draw_scanout() else {
            return Ok(());
        };
        let multiple = self
            .direct()
            .active
            .as_ref()
            .is_some_and(|active| active.slots.len() > 1);
        let recovering = {
            let active = self.direct().active.as_mut().expect("active DRM session");
            let slot = active.slots.get_mut(&id).expect("failed DRM output slot");
            slot.begin_recovery(error.as_ref())
        };
        if !recovering {
            if multiple && route_error(error.as_ref()) {
                return self.retire_failed_output(&id);
            }
            return Err(error);
        }
        eprintln!("nagi: DRM submission failed on {id:?}, rechecking outputs: {error}");
        self.retry_monitor()
    }

    fn draw_scanout(&mut self) -> std::result::Result<(), (OutputId, Box<dyn std::error::Error>)> {
        let failed = self.failure.is_some();
        let lock_active = self.session_lock_active();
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
        let mut drawn = std::mem::take(&mut direct.drawn_frames);
        let mut powered_down = std::mem::take(&mut direct.powered_down_outputs);
        drawn.clear();
        powered_down.clear();
        let mut failed_slot = None;
        for (id, slot) in &mut active.slots {
            if failed || (slot.recovery.recovering && active.retry.is_some()) {
                continue;
            }
            if slot.power.wants_off() && !slot.power.off() {
                match slot.try_power_off(&active.device) {
                    Ok(true) => powered_down.push(slot.monitor.output.clone()),
                    Ok(false) => continue,
                    Err(error) => {
                        eprintln!("nagi: cannot power off {id:?}: {error}");
                        slot.power.rejected();
                    }
                }
            }
            if !slot.ready() {
                continue;
            }
            let started = std::time::Instant::now();
            let before = slot.scanout.as_ref().is_some_and(Scanout::vrr_failed);
            let lock_surface = self.session_lock.surface_for(&slot.monitor.output);
            match slot.draw(
                &mut active.renderer,
                &mut self.scene,
                &mut self.screencopy,
                &mut self.capture,
                cursor,
                position,
                lock_active,
                lock_surface,
                self.session_lock.frame_request(&slot.monitor.output),
            ) {
                Ok((output, frame)) => drawn.push((id.clone(), output, started, frame)),
                Err(error) if slot.power.off() && route_error(error.as_ref()) => {
                    // Reject an unsupported wake, not the monitor. A legacy
                    // modeset may have succeeded before the page flip failed.
                    slot.elements.clear();
                    if !active.device.is_atomic()
                        && let Err(error) = slot
                            .scanout
                            .as_mut()
                            .expect("waking scanout")
                            .power_off(&active.device)
                    {
                        failed_slot = Some((id.clone(), error));
                        break;
                    }
                    eprintln!("nagi: cannot power on {id:?}: {error}");
                    slot.power.rejected();
                }
                Err(error) => {
                    failed_slot = Some((id.clone(), error));
                    break;
                }
            }
            if !before && slot.scanout.as_ref().is_some_and(Scanout::vrr_failed) {
                self.output_management.scanout_changed(&id.0, Some(false));
            }
        }
        // A synchronous KMS clear produces no further vblank to wake dispatch.
        if lock_active && !powered_down.is_empty() {
            self.refresh_session_lock();
        }
        for output in powered_down.drain(..) {
            self.cancel_output_frame_timer(&output);
            self.screencopy.cancel_output(&output);
            self.capture.cancel_output(&output);
        }
        let mut finish_error = None;
        for (id, output, started, frame) in drawn.drain(..) {
            if let Err(error) = self.finish_tick(&output, started, frame) {
                finish_error = Some((id.clone(), error));
                break;
            }
        }
        if finish_error.is_some() {
            drawn.clear();
        }
        if let Some(Backend::Drm(direct)) = &mut self.backend {
            direct.drawn_frames = drawn;
            direct.powered_down_outputs = powered_down;
        }
        if let Some(error) = finish_error {
            return Err(error);
        }
        if let Some(failed) = failed_slot {
            return Err(failed);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilding_a_scanout_does_not_grant_another_submission_retry() {
        let mut slot = OutputSlot::<()>::default();
        let busy = io::Error::from(Errno::BUSY);
        assert!(!slot.begin_recovery(&DrmError::DeviceInactive));
        assert!(slot.begin_recovery(&busy));
        slot.retire_scanout();
        assert!(!slot.begin_recovery(&busy));
    }

    #[test]
    fn submission_recovery_only_demotes_rejected_routes() {
        let mut rejected = OutputSlot::<()>::default();
        let mut stale = OutputSlot::<()>::default();
        let crtc = std::num::NonZeroU32::MIN.into();
        let failure = DrmError::TestFailed(crtc);
        assert!(rejected.begin_recovery(&failure));
        assert!(stale.begin_recovery(&io::Error::from(Errno::STALE)));
        assert!(rejected.recovery.rejected);
        assert!(!stale.recovery.rejected);
        assert!(!rejected.begin_recovery(&failure));
        assert!(route_error(&failure));
        assert!(!route_error(&DrmError::DrmMasterFailed));
        assert!(!route_error(&io::Error::from(Errno::IO)));
    }

    #[test]
    fn retiring_a_scanout_abandons_only_its_own_pending_measurement() {
        let queued = || {
            let mut stats = Box::new(stats::Stats::new());
            stats.begin_draw();
            stats.queue_returned(stats::now(), true);
            OutputSlot {
                stats: Some(stats),
                ..OutputSlot::<()>::default()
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
    fn handover_resets_for_conflicts_but_not_for_lost_access() {
        let crtc = std::num::NonZeroU32::MIN.into();
        assert!(handover::can_reset(&DrmError::TestFailed(crtc)));
        for errno in [Errno::INVAL, Errno::NOSPC, Errno::BUSY] {
            assert!(handover::can_reset(&io::Error::from(errno)));
        }
        for errno in [Errno::IO, Errno::ACCESS, Errno::PERM] {
            assert!(!handover::can_reset(&io::Error::from(errno)));
        }
        assert!(!handover::can_reset(&DrmError::DrmMasterFailed));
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
