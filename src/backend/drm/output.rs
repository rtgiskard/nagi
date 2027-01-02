use std::time::Duration;
use wayland_server::backend::ObjectId;

use smithay::{
    backend::{
        allocator::{
            Allocator, Buffer, Format, Fourcc, Modifier,
            dmabuf::Dmabuf,
            format::{FormatSet, get_opaque},
            gbm::{GbmAllocator, GbmBuffer, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEventMetadata, DrmEventTime, VrrSupport,
            compositor::{
                DrmCompositor, FrameError, FrameFlags, PrimaryPlaneElement, RenderFrameError,
            },
            exporter::gbm::{GbmFramebufferExporter, NodeFilter},
        },
        renderer::{
            Bind, Renderer,
            element::{Element, RenderElementStates},
            gles::GlesRenderer,
        },
    },
    desktop::utils::OutputPresentationFeedback,
    input::pointer::CursorImageStatus,
    output::{Mode, Output},
    reexports::{
        drm::control::{Device, crtc, plane},
        rustix::io::Errno,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
    },
    utils::{Clock, Monotonic},
    wayland::presentation::Refresh,
};

use super::{
    OutputSlot,
    cursor::Cursor,
    monitor::Target,
    stats::{CursorPath, Planes, Stats, now},
};
use crate::{
    Result,
    backend::FrameOutcome,
    config::CursorMode,
    protocol::{
        nagi_shell::nagi_diagnostics_v1::{NagiDiagnosticsV1, PlaneSet, Support},
        presentation::collect_feedback,
    },
    render,
};

struct ScanoutAllocator {
    gbm: GbmAllocator<DrmDeviceFd>,
    formats: FormatSet,
}

impl Allocator for ScanoutAllocator {
    type Buffer = GbmBuffer;
    type Error = std::io::Error;

    fn create_buffer(
        &mut self,
        width: u32,
        height: u32,
        code: Fourcc,
        modifiers: &[Modifier],
    ) -> std::io::Result<GbmBuffer> {
        let buffer = self.gbm.create_buffer(width, height, code, modifiers)?;
        // GBM can fall back from explicit LINEAR to an implicit allocation.
        // GLES treats a non-renderable dma-buf as an external texture.
        if !self.formats.contains(&buffer.format()) {
            return Err(Errno::NOTSUP.into());
        }
        Ok(buffer)
    }
}

pub(super) struct Scanout {
    compositor:
        DrmCompositor<ScanoutAllocator, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>,
    refresh: Refresh,
    cursor_mode: CursorMode,
    defer_cursor: bool,
    retire_blank: bool,
    pending: Option<(OutputPresentationFeedback, Planes, Option<ObjectId>)>,
    last: Option<(Planes, Option<u32>)>,
    last_vblank: Option<Duration>,
    sequence: u64,
    vrr_support: Option<VrrSupport>,
    vrr_failure: Option<&'static str>,
    cursor_failure: Option<&'static str>,
    dirty: bool,
}

enum Submission {
    Frame(RenderElementStates, Option<Planes>),
    RetryComposited(DrmError),
    RetrySoftwareCursor(DrmError),
    RetryFixedRefresh(DrmError),
}

// KMS events carry the low word of the CRTC's media stream counter. Missing
// metadata says nothing about the next event, including across a wrap.
fn presentation_sequence(previous: &mut u64, sequence: Option<u32>) -> u64 {
    let Some(sequence) = sequence else { return 0 };
    *previous += u64::from(sequence.wrapping_sub(*previous as u32));
    *previous
}

fn configuration_rejected(error: &DrmError) -> bool {
    matches!(error, DrmError::Access(error) if configuration_errno(&error.source))
}

pub(super) fn configuration_errno(error: &std::io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::INVAL | Errno::RANGE | Errno::NOSPC | Errno::NOTSUP)
    )
}

// Work in CLOCK_MONOTONIC until only a relative delay remains. A dispatch
// timestamp would include event-loop latency in the estimated refresh phase.
fn phase_delay(last: Duration, now: Duration, period: Duration, vrr: bool) -> Duration {
    let Some(age) = now.checked_sub(last) else {
        return period;
    };
    if vrr {
        return period.saturating_sub(age);
    }
    period - Duration::from_nanos((age.as_nanos() % period.as_nanos()) as u64)
}

// Smithay discards the ioctl errno in TestFailed. Only probe a fixed-rate
// alternative during initial VRR setup, never downgrade a running cursor.
fn vrr_rejected(error: &DrmError) -> bool {
    matches!(error, DrmError::TestFailed(_)) || configuration_rejected(error)
}

fn rejected_submission(error: DrmError, direct: bool, auto_cursor: bool) -> Result<Submission> {
    let rejected = matches!(error, DrmError::UnsupportedPlaneConfiguration(_))
        || configuration_rejected(&error);
    if rejected && direct {
        Ok(Submission::RetryComposited(error))
    } else if rejected && auto_cursor {
        Ok(Submission::RetrySoftwareCursor(error))
    } else {
        Err(error.into())
    }
}

type SetupError = FrameError<
    std::io::Error,
    smithay::backend::allocator::gbm::GbmConvertError,
    smithay::backend::drm::exporter::gbm::Error,
>;

#[derive(Debug)]
struct CursorUnavailable(String);

impl std::fmt::Display for CursorUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CursorUnavailable {}

pub(super) fn incompatible(error: &(dyn std::error::Error + 'static)) -> bool {
    if error.is::<CursorUnavailable>() {
        return true;
    }
    let drm = match error.downcast_ref::<SetupError>() {
        Some(
            FrameError::PrimaryPlaneClaimFailed
            | FrameError::NoSupportedPlaneFormat
            | FrameError::NoSupportedRendererFormat
            | FrameError::NoFramebuffer,
        ) => return true,
        Some(FrameError::Allocator(err)) => return configuration_errno(err),
        Some(FrameError::FramebufferExport(smithay::backend::drm::exporter::gbm::Error::Gbm(
            err,
        ))) => {
            return match err {
                smithay::backend::drm::gbm::Error::Drm(err) => configuration_errno(&err.source),
                smithay::backend::drm::gbm::Error::Import(err) => configuration_errno(err),
            };
        }
        Some(FrameError::DrmError(err)) => err,
        _ => match error.downcast_ref::<DrmError>() {
            Some(err) => err,
            None => return false,
        },
    };
    configuration_rejected(drm)
        || matches!(
            drm,
            DrmError::ModeNotSuitable(_)
                | DrmError::UnsupportedPlaneConfiguration(_)
                | DrmError::NoSuitableEncoder { .. }
                | DrmError::PlaneNotCompatible(..)
                | DrmError::NoPlane
        )
}

pub(super) fn renderer_formats(renderer: &GlesRenderer) -> Result<FormatSet> {
    <GlesRenderer as Bind<Dmabuf>>::supported_formats(renderer)
        .ok_or_else(|| "GLES cannot render to dma-buf".into())
}

const SCANOUT_CODES: [Fourcc; 2] = [Fourcc::Argb8888, Fourcc::Abgr8888];

fn supports(plane: &FormatSet, format: &Format) -> bool {
    plane.contains(format)
        || get_opaque(format.code).is_some_and(|code| {
            plane.contains(&Format {
                code,
                modifier: format.modifier,
            })
        })
}

pub(super) fn shared_format(plane: &FormatSet, renderer: &FormatSet) -> bool {
    renderer
        .iter()
        .any(|f| SCANOUT_CODES.contains(&f.code) && supports(plane, f))
}

// Smithay's multi-format constructor only reports the last error. Probe
// each supported combination separately so a device failure stops setup.
fn probe_formats<T>(
    plane: &FormatSet,
    renderer: &FormatSet,
    mut probe: impl FnMut(Fourcc, &mut dyn Iterator<Item = Modifier>) -> Result<T, SetupError>,
) -> Result<T, SetupError> {
    let mut last = SetupError::NoSupportedPlaneFormat;
    for implicit_only in [false, true] {
        for code in SCANOUT_CODES {
            let supported = |format: &Format| format.code == code && supports(plane, format);
            let mut modifiers = renderer.iter().filter(|f| supported(f)).map(|f| f.modifier);
            let result = if implicit_only {
                // Retry only if the first probe could also have selected an
                // explicit modifier, and both sides allow implicit buffers.
                let implicit = Format {
                    code,
                    modifier: Modifier::Invalid,
                };
                if !renderer.contains(&implicit)
                    || !supported(&implicit)
                    || !modifiers.any(|m| m != Modifier::Invalid)
                {
                    continue;
                }
                probe(code, &mut std::iter::once(Modifier::Invalid))
            } else {
                let mut modifiers = modifiers.peekable();
                if modifiers.peek().is_none() {
                    continue;
                }
                probe(code, &mut modifiers)
            };
            match result {
                Err(err) if incompatible(&err) => last = err,
                result => return result,
            }
        }
    }
    Err(last)
}

impl Scanout {
    pub fn new(
        target: &Target,
        output: &Output,
        device: &mut DrmDevice,
        gbm: GbmDevice<DrmDeviceFd>,
        formats: &FormatSet,
        cursor_mode: CursorMode,
    ) -> Result<Self> {
        let surface = device.create_surface(target.crtc, target.mode, &[target.connector])?;
        let requested_cursor = cursor_mode;
        let cursor_mode = match cursor_mode {
            CursorMode::Software => CursorMode::Software,
            mode if !surface.is_legacy() && !surface.planes().cursor.is_empty() => mode,
            CursorMode::Hardware => {
                return Err(CursorUnavailable(format!(
                    "{}: drm.cursor requires a hardware cursor plane, but none is available",
                    target.name
                ))
                .into());
            }
            CursorMode::Auto => CursorMode::Software,
        };
        let plane_formats = surface.plane_info().formats.clone();
        let mut first = Some(surface);
        let mut compositor = probe_formats(&plane_formats, formats, |code, modifiers| {
            let surface = match first.take() {
                Some(surface) => surface,
                None => device.create_surface(target.crtc, target.mode, &[target.connector])?,
            };
            DrmCompositor::with_format(
                output,
                surface,
                None,
                ScanoutAllocator {
                    gbm: GbmAllocator::new(
                        gbm.clone(),
                        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                    ),
                    formats: formats.clone(),
                },
                // Client DMA-BUFs need not carry a node hint. Import on our
                // single KMS device and let its atomic plane test decide.
                GbmFramebufferExporter::new(gbm.clone(), NodeFilter::All),
                code,
                modifiers,
                device.cursor_size(),
                (cursor_mode != CursorMode::Software).then(|| gbm.clone()),
            )
        })?;
        // Stage VRR before the first submission. Smithay tests whether the
        // change needs a modeset even when the CRTC is already active.
        let support = compositor.vrr_supported(target.connector);
        let vrr_support = support.as_ref().ok().copied();
        let mut vrr_failure = None;
        if target.variable_refresh_rate {
            let name = &target.name;
            match support {
                Ok(VrrSupport::NotSupported) => {
                    vrr_failure = Some("unsupported");
                    eprintln!("nagi: {name}: variable refresh rate is not supported");
                }
                // Legacy KMS also returns NotSupported; a query error is a device failure.
                Err(err) => return Err(err.into()),
                Ok(_) => match compositor.use_vrr(true) {
                    Ok(()) => {}
                    Err(FrameError::DrmError(err)) if vrr_rejected(&err) => {
                        vrr_failure = Some("rejected");
                        eprintln!("nagi: {name}: variable refresh rate rejected: {err}");
                    }
                    Err(err) => return Err(err.into()),
                },
            }
        }
        // Smithay tests cursor planes without ALLOW_MODESET. Only a new
        // scanout can need a modeset; try the cursor after its first flip.
        let defer_cursor =
            cursor_mode != CursorMode::Software && compositor.surface().commit_pending();
        let rate = Mode::from(target.mode).refresh;
        let refresh = if rate > 0 {
            let interval = Duration::from_secs_f64(1000.0 / rate as f64);
            if compositor.vrr_enabled() {
                Refresh::variable(interval)
            } else {
                Refresh::fixed(interval)
            }
        } else {
            Refresh::Unknown
        };
        Ok(Self {
            compositor,
            refresh,
            cursor_mode,
            defer_cursor,
            retire_blank: false,
            pending: None,
            last: None,
            last_vblank: None,
            sequence: 0,
            vrr_support,
            vrr_failure,
            cursor_failure: (cursor_mode != requested_cursor).then_some("no usable cursor plane"),
            dirty: true,
        })
    }

    pub(super) fn primary_plane(&self) -> plane::Handle {
        self.compositor.surface().plane()
    }

    pub(super) fn vrr_failed(&self) -> bool {
        self.vrr_failure.is_some()
    }

    pub(super) fn presentation_delay(&self, period: Duration) -> Duration {
        let Some(last) = self.last_vblank else {
            return period;
        };
        phase_delay(last, now(), period, self.adaptive_sync())
    }

    pub(super) fn adaptive_sync(&self) -> bool {
        self.compositor.vrr_enabled()
    }

    // Setup only tests buffers in isolation. Commit every staged CRTC before
    // publishing the desktop, without exposing windows or consuming feedback.
    pub(super) fn commit_modeset(
        &mut self,
        target: &Target,
        output: &Output,
        renderer: &mut GlesRenderer,
    ) -> Result<()> {
        self.compositor
            .set_output_mode_source(smithay::output::OutputModeSource::Static {
                size: Mode::from(target.mode).size,
                scale: target.scale.into(),
                transform: target.transform,
            });
        let frame = self
            .compositor
            .render_frame::<_, render::FrameElement>(
                renderer,
                &[],
                [0., 0., 0., 1.],
                FrameFlags::empty(),
            )
            .map_err(|error| -> Box<dyn std::error::Error> {
                match error {
                    RenderFrameError::PrepareFrame(error) => error.into(),
                    RenderFrameError::RenderFrame(error) => error.into(),
                }
            })?;
        if frame.needs_sync()
            && let PrimaryPlaneElement::Swapchain(primary) = &frame.primary_element
        {
            primary.sync.wait()?;
        }
        self.compositor.commit_frame()?;
        self.compositor.set_output_mode_source(output.into());
        self.defer_cursor = false;
        Ok(())
    }

    pub(super) fn power_off(&mut self, device: &DrmDevice) -> Result<()> {
        if device.is_atomic() {
            self.compositor.clear()?;
        } else {
            // Legacy clear only toggles the connector. A page flip would turn
            // it back on *before* replacing the old (possibly unlocked) image.
            device.set_crtc(self.compositor.crtc(), None, (0, 0), &[], None)?;
        }
        self.compositor.reset_buffer_ages();
        self.defer_cursor = self.cursor_mode != CursorMode::Software;
        self.retire_blank = false;
        self.last = None;
        self.last_vblank = None;
        self.dirty = false;
        Ok(())
    }

    pub(super) fn publish_info(&self, resource: &NagiDiagnosticsV1) {
        let sequence = self.last.and_then(|(_, s)| s);
        resource.scanout(
            self.pending.is_some().into(),
            self.dirty.into(),
            sequence.is_some().into(),
            sequence.unwrap_or(0),
            format!("{:?}", self.compositor.format()),
            self.cursor_mode.into(),
            self.cursor_failure.map(str::to_owned),
            match self.vrr_support {
                None => Support::Unknown,
                Some(VrrSupport::NotSupported) => Support::Unsupported,
                Some(_) => Support::Supported,
            },
            self.vrr_failure.map(str::to_owned),
            self.compositor.vrr_enabled().into(),
            self.defer_cursor.into(),
        );
        if let Some((_, planes, _)) = &self.pending {
            planes.publish(resource, PlaneSet::Queued);
        }
        if let Some((planes, _)) = self.last {
            planes.publish(resource, PlaneSet::Presented);
        }
    }

    fn submit(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &[render::FrameElement],
        cursor_count: usize,
        background: [f32; 4],
        mut primary: FrameFlags,
        mut stats: Option<&mut Stats>,
    ) -> Result<(RenderElementStates, Option<Planes>)> {
        loop {
            // Specialize the render/wait/queue path once per attempt.
            let submission = match stats.as_deref_mut() {
                Some(s) => self.try_submit(
                    renderer,
                    elements,
                    cursor_count,
                    background,
                    primary,
                    || Some(s),
                ),
                None => self.try_submit(
                    renderer,
                    elements,
                    cursor_count,
                    background,
                    primary,
                    || None,
                ),
            }?;
            match submission {
                Submission::Frame(states, submitted) => return Ok((states, submitted)),
                Submission::RetryComposited(err) => {
                    eprintln!("nagi: direct scanout rejected: {err}; retrying composited");
                    primary = FrameFlags::empty();
                }
                Submission::RetryFixedRefresh(err) => {
                    if let Some(stats) = stats.as_deref_mut() {
                        stats.retries_vrr += 1;
                    }
                    eprintln!("nagi: VRR modeset failed: {err}; retrying at fixed refresh");
                    self.vrr_failure = Some("modeset rejected");
                    self.compositor.use_vrr(false)?;
                    if let Refresh::Variable(interval) = self.refresh {
                        self.refresh = Refresh::fixed(interval);
                    }
                }
                Submission::RetrySoftwareCursor(err) => {
                    if let Some(stats) = stats.as_deref_mut() {
                        stats.retries_cursor += 1;
                    }
                    eprintln!(
                        "nagi: hardware cursor submission failed: {err}; retrying with software cursor"
                    );
                    self.cursor_failure = Some("submission rejected");
                    self.cursor_mode = CursorMode::Software;
                }
            }
            self.compositor.reset_buffer_ages();
        }
    }

    fn try_submit<'a>(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &[render::FrameElement],
        cursor_count: usize,
        background: [f32; 4],
        primary: FrameFlags,
        measurement: impl FnOnce() -> Option<&'a mut Stats>,
    ) -> Result<Submission> {
        let mut stats = measurement();
        // Keep a cursor tree together: Smithay can put only one element on
        // the cursor plane. Do not promote its other surfaces to overlays.
        let flags = if cursor_count == 0 {
            primary
        } else if self.cursor_mode == CursorMode::Software
            || cursor_count > 1
            // Smithay can copy the entire SHM buffer even for a top-left crop.
            || elements[0].is_cropped()
        {
            FrameFlags::empty()
        } else {
            primary | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        };
        let start = stats.as_ref().map(|_| now());
        let frame = self
            .compositor
            .render_frame(renderer, elements, background, flags)
            .map_err(|error| -> Box<dyn std::error::Error> {
                match error {
                    RenderFrameError::PrepareFrame(error) => error.into(),
                    RenderFrameError::RenderFrame(error) => error.into(),
                }
            })?;
        if let (Some(s), Some(start)) = (stats.as_deref_mut(), start) {
            s.attempts += 1;
            s.render.record(now() - start);
        }
        if frame.is_empty && self.cursor_mode != CursorMode::Hardware {
            return Ok(Submission::Frame(frame.states, None));
        }
        let visible = |element: &render::FrameElement| {
            frame.states.states.get(element.id()).is_some_and(|state| {
                state.presentation_state != smithay::backend::renderer::element::RenderElementPresentationState::Skipped
            })
        };
        let cursor = if frame.cursor_element.is_some() {
            CursorPath::Hardware
        } else if self.cursor_mode == CursorMode::Hardware {
            if elements[..cursor_count].iter().any(visible) {
                return Err(CursorUnavailable(
                    "drm.cursor requires hardware, but the visible cursor cannot use the cursor plane"
                        .into(),
                )
                .into());
            }
            CursorPath::Absent
        } else if cursor_count == 1
            && matches!(elements[0], render::FrameElement::Default(_))
            && visible(&elements[0])
        {
            CursorPath::Software
        } else {
            // Client cursor visibility is resolved during feedback collection.
            CursorPath::Absent
        };
        if frame.is_empty {
            return Ok(Submission::Frame(frame.states, None));
        }
        if frame.needs_sync()
            && let PrimaryPlaneElement::Swapchain(primary) = &frame.primary_element
        {
            let start = stats.as_ref().map(|_| now());
            primary.sync.wait()?;
            if let (Some(s), Some(start)) = (stats.as_deref_mut(), start) {
                s.wait.record(now() - start);
            }
        }
        let planes = Planes {
            swapchain: match &frame.primary_element {
                PrimaryPlaneElement::Swapchain(primary) => Some(primary.buffer().format()),
                PrimaryPlaneElement::Element(_) => None,
            },
            cursor,
            overlays: frame.overlay_elements.len(),
        };
        let start = stats.as_ref().map(|_| now());
        let result = self.compositor.queue_frame(());
        if let (Some(s), Some(start)) = (stats, start) {
            s.queue_returned(start, result.is_ok());
        }
        match result {
            Ok(()) => Ok(Submission::Frame(frame.states, Some(planes))),
            // use_vrr tested a temporary buffer, not our GBM framebuffer.
            Err(FrameError::DrmError(error))
                if self.compositor.surface().commit_pending()
                    && self.compositor.vrr_enabled()
                    && vrr_rejected(&error) =>
            {
                Ok(Submission::RetryFixedRefresh(error))
            }
            Err(FrameError::DrmError(error)) => rejected_submission(
                error,
                planes.swapchain.is_none(),
                self.cursor_mode == CursorMode::Auto && frame.cursor_element.is_some(),
            ),
            Err(error) => Err(error.into()),
        }
    }

    fn complete(
        &mut self,
        metadata: Option<DrmEventMetadata>,
        renderer: &mut GlesRenderer,
        stats: Option<&mut Stats>,
    ) -> Result<Option<ObjectId>> {
        let dispatched = stats.as_ref().map(|_| now());
        if self.compositor.frame_submitted()?.is_none() {
            return Ok(None);
        }
        let (mut feedback, planes, request) =
            self.pending.take().expect("feedback for queued DRM frame");
        if self.retire_blank && self.last.is_some() {
            // Only the replacement flip releases the modeset slot. Without
            // another draw GLES would retain its framebuffer indefinitely.
            self.retire_blank = false;
            if let Err(error) = renderer.cleanup_texture_cache() {
                eprintln!("nagi: cannot release idle framebuffer: {error}");
            }
        }
        self.last = Some((planes, metadata.map(|m| m.sequence)));
        let mut flags = Kind::Vsync | Kind::HwCompletion;
        let time = match metadata.map(|m| m.time) {
            Some(DrmEventTime::Monotonic(t)) if !t.is_zero() => {
                flags |= Kind::HwClock;
                t
            }
            _ => Clock::<Monotonic>::new().now().into(),
        };
        self.last_vblank = (flags.contains(Kind::HwClock)
            && self.last_vblank.is_none_or(|last| time > last))
        .then_some(time);
        let sequence = presentation_sequence(&mut self.sequence, metadata.map(|m| m.sequence));
        feedback.presented::<_, Monotonic>(time, self.refresh, sequence, flags);
        if let (Some(stats), Some(dispatched)) = (stats, dispatched) {
            stats.complete(
                planes,
                metadata.map(|m| m.sequence),
                flags.contains(Kind::HwClock).then_some(time),
                dispatched,
            );
        }
        Ok(request)
    }
}

impl OutputSlot {
    pub(super) fn request_frame(&mut self) {
        // Coalesce demand even during a flip. Only completion retires pending.
        if let Some(scanout) = &mut self.scanout {
            scanout.dirty = true;
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.scanout.as_ref().is_some_and(|scanout| {
            scanout.pending.is_none() && self.power.needs_frame(scanout.dirty)
        })
    }

    pub(super) fn try_power_off(&mut self, device: &DrmDevice) -> Result<bool> {
        let Some(scanout) = &mut self.scanout else {
            return Ok(false);
        };
        // Retire the old flip first. A delayed vblank carries only the CRTC
        // id and must not be mistaken for the first frame after wake.
        if scanout.pending.is_some() {
            return Ok(false);
        }
        scanout.power_off(device)?;
        if let Some(stats) = self.stats.as_deref_mut() {
            stats.reset_scanout();
        }
        self.power.applied();
        Ok(true)
    }

    pub(super) fn vblank(
        &mut self,
        crtc: crtc::Handle,
        metadata: Option<DrmEventMetadata>,
        renderer: &mut GlesRenderer,
    ) -> Result<Option<ObjectId>> {
        if let Some(scanout) = &mut self.scanout
            && scanout.compositor.crtc() == crtc
        {
            return scanout.complete(metadata, renderer, self.stats.as_deref_mut());
        }
        Ok(None)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the lock surface and confirmation state belong to this output draw"
    )]
    pub(super) fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        scene: &mut crate::scene::Scene,
        screencopy: &mut crate::protocol::screencopy::Screencopy,
        capture: &mut crate::protocol::capture::Capture,
        cursor: &Cursor,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
        locked: bool,
        lock_surface: Option<&smithay::wayland::session_lock::LockSurface>,
        lock_request: Option<ObjectId>,
    ) -> Result<(Output, FrameOutcome)> {
        let output = &self.monitor.output;
        let active = scene.is_active_output(output);
        let mut stats = self.stats.as_deref_mut();
        if let Some(s) = stats.as_deref_mut() {
            s.begin_draw();
        }
        let scanout = self.scanout.as_mut().expect("active scanout");
        if self.power.off() && scanout.compositor.surface().is_legacy() {
            // Re-read the disabled CRTC so wake commits a fresh modeset.
            scanout.compositor.reset_state()?;
        }
        if lock_request.is_some() {
            // Even an already blank output needs a new, observable lock flip.
            scanout.compositor.reset_buffer_ages();
        }
        let defer = active && scanout.defer_cursor;
        if active && !defer {
            cursor.prepare(
                renderer,
                position,
                scene
                    .scale_for(output)
                    .unwrap_or_else(|| output.current_scale().fractional_scale()),
                &mut self.elements,
            )?;
        }
        let cursor_count = self.elements.len();
        let (background, has_xray) = render::append_scene(
            output,
            scene,
            renderer,
            &mut self.elements,
            locked,
            lock_surface,
        );
        let prepared = stats.as_deref_mut().map(Stats::prepared);
        let captures = {
            let mut batch = render::capture::Batch::new(
                output,
                renderer,
                &self.elements,
                cursor_count,
                background,
                std::mem::take(&mut self.capture_scratch),
            );
            let count = screencopy.draw(&mut batch)
                + capture.draw(&mut batch, scene, |id, renderer, elements| {
                    if active
                        && !defer
                        && let Some(location) = scene.capture_cursor(id, position)
                    {
                        cursor.prepare(renderer, location, scene.scale(), elements)?;
                    }
                    Ok(())
                });
            self.capture_scratch = batch.finish();
            count
        };
        if captures > 0
            && let (Some(s), Some(prepared)) = (stats.as_deref_mut(), prepared)
        {
            s.captures += captures;
            s.capture.record(now() - prepared);
        }
        // A fullscreen buffer can differ from our swapchain in both fourcc
        // and modifier. Let atomic KMS test the actual client layout.
        let primary = if !locked
            && let [surface @ render::FrameElement::Surface(_)] = &self.elements[cursor_count..]
            && !surface.is_cropped()
            && surface.alpha() == 1.
            && scene.fullscreen_for(output)
            && !scanout.compositor.surface().is_legacy()
        {
            // Smithay checks ALLOW_SCANOUT before testing the ANY modifier.
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        } else {
            FrameFlags::empty()
        };
        let (mut states, mut planes) = scanout.submit(
            renderer,
            &self.elements,
            cursor_count,
            background,
            primary,
            stats.as_deref_mut(),
        )?;
        let submitted = planes.is_some();
        if submitted {
            self.recovery = super::Recovery::default();
            self.power.applied();
        } else if let Some(s) = stats {
            s.no_damage += 1;
        }
        scanout.defer_cursor = false;
        scanout.dirty = defer && !matches!(cursor.image, CursorImageStatus::Hidden);
        if scanout.dirty && submitted && self.elements.is_empty() && !locked {
            // The deferred cursor needs another frame. Retire the blank
            // modeset slot instead of keeping a spare full-size buffer on
            // an idle desktop. KMS retains the slot until its replacement flips.
            scanout.compositor.reset_buffers();
            scanout.retire_blank = true;
        }
        render::finish_elements(
            &mut self.elements,
            &mut states,
            &mut self.blur_scratch,
            has_xray,
        );

        // Consume one-shot feedback only for the final plane configuration.
        let image = if !active || defer {
            &CursorImageStatus::Hidden
        } else {
            &cursor.image
        };
        let (mut feedback, callbacks_pending) =
            collect_feedback(scene, output, &states, image, locked, lock_surface);
        if active && !defer {
            let visible = cursor.finish_frame(output, &states, &mut feedback);
            if visible
                && let Some(planes) = &mut planes
                && matches!(planes.cursor, CursorPath::Absent)
            {
                planes.cursor = CursorPath::Software;
            }
        }
        scanout.pending = planes.map(|planes| (feedback, planes, lock_request));
        let frame = FrameOutcome {
            submitted,
            callbacks_pending,
        };
        Ok((output.clone(), frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prediction_tracks_refresh_phase_across_idle_and_vrr() {
        let ms = Duration::from_millis;
        assert_eq!(phase_delay(ms(100), ms(104), ms(16), false), ms(12));
        assert_eq!(phase_delay(ms(100), ms(136), ms(16), false), ms(12));
        assert_eq!(phase_delay(ms(100), ms(136), ms(16), true), ms(0));
        assert_eq!(phase_delay(ms(100), ms(104), ms(16), true), ms(12));
        assert_eq!(phase_delay(ms(100), ms(99), ms(16), false), ms(16));
    }

    #[test]
    fn presentation_tracks_vblank_gaps_and_wraps_across_missing_events() {
        let mut previous = 0;
        let mut next = |value| presentation_sequence(&mut previous, value);
        assert_eq!(next(Some(u32::MAX - 2)), 0xffff_fffd);
        assert_eq!(next(None), 0);
        assert_eq!(next(Some(0)), 1 << 32);
        assert_eq!(next(Some(7)), (1 << 32) + 7);
        assert_eq!(next(Some(7)), (1 << 32) + 7);
    }

    #[test]
    fn a_device_error_cannot_be_hidden_by_the_next_format() {
        let formats = [Fourcc::Argb8888, Fourcc::Abgr8888]
            .map(|code| Format {
                code,
                modifier: Modifier::Invalid,
            })
            .into_iter()
            .collect();
        let result = probe_formats(&formats, &formats, |code, _| {
            if code == Fourcc::Argb8888 {
                Err(SetupError::Allocator(Errno::IO.into()))
            } else {
                Ok(code)
            }
        });
        assert!(
            matches!(result, Err(SetupError::Allocator(e)) if Errno::from_io_error(&e) == Some(Errno::IO))
        );
    }

    #[test]
    fn implicit_retry_requires_a_shared_code_and_modifier() {
        let linear = Format {
            code: Fourcc::Argb8888,
            modifier: Modifier::Linear,
        };
        let implicit = Format {
            modifier: Modifier::Invalid,
            ..linear
        };
        let other = Format {
            code: Fourcc::Abgr8888,
            ..implicit
        };
        let plane = [linear, implicit, other]
            .map(|f| Format {
                code: get_opaque(f.code).unwrap(),
                ..f
            })
            .into_iter()
            .collect();
        let choose = |renderer: &FormatSet| {
            probe_formats(&plane, renderer, |code, modifiers| {
                for modifier in modifiers {
                    if modifier == Modifier::Linear {
                        return Err(SetupError::NoFramebuffer);
                    }
                }
                Ok(code)
            })
        };
        assert!(choose(&[linear].into_iter().collect()).is_err());
        assert_eq!(
            choose(&[linear, implicit].into_iter().collect()).unwrap(),
            linear.code
        );
        assert_eq!(
            choose(&[linear, other].into_iter().collect()).unwrap(),
            other.code
        );
    }

    #[test]
    fn preflight_accepts_an_opaque_plane_only_with_a_shared_modifier() {
        let argb = Format {
            code: Fourcc::Argb8888,
            modifier: Modifier::Linear,
        };
        let renderer = [argb].into_iter().collect();
        let xrgb = Format {
            code: Fourcc::Xrgb8888,
            ..argb
        };
        assert!(shared_format(&[xrgb].into_iter().collect(), &renderer));
        let implicit = Format {
            modifier: Modifier::Invalid,
            ..xrgb
        };
        assert!(!shared_format(&[implicit].into_iter().collect(), &renderer));
    }

    #[test]
    fn output_fallback_stops_on_device_and_permission_errors() {
        assert!(incompatible(&SetupError::PrimaryPlaneClaimFailed));
        assert!(incompatible(&SetupError::NoSupportedPlaneFormat));
        assert!(incompatible(&SetupError::NoSupportedRendererFormat));
        assert!(!incompatible(&SetupError::Allocator(Errno::ACCESS.into())));
        assert!(!incompatible(&DrmError::DeviceInactive));
        assert!(!incompatible(&DrmError::DrmMasterFailed));
        let crtc = std::num::NonZeroU32::MIN.into();
        assert!(!incompatible(&DrmError::TestFailed(crtc)));
        assert!(!incompatible(&SetupError::DrmError(DrmError::TestFailed(
            crtc
        ))));
    }

    #[test]
    fn ambiguous_modeset_failures_do_not_disable_hardware() {
        let handle = std::num::NonZeroU32::MIN;
        assert!(rejected_submission(DrmError::TestFailed(handle.into()), true, true).is_err());
        assert!(rejected_submission(DrmError::DeviceInactive, true, true).is_err());
        let rejected = || DrmError::UnsupportedPlaneConfiguration(handle.into());
        assert!(rejected_submission(rejected(), false, false).is_err());
        for cursor in [true, false] {
            assert!(matches!(
                rejected_submission(rejected(), true, cursor),
                Ok(Submission::RetryComposited(_))
            ));
        }
        assert!(matches!(
            rejected_submission(rejected(), false, true),
            Ok(Submission::RetrySoftwareCursor(_))
        ));
    }

    #[test]
    fn initial_vrr_rejection_is_distinct_from_a_plane_or_device_failure() {
        let handle = std::num::NonZeroU32::MIN;
        assert!(vrr_rejected(&DrmError::TestFailed(handle.into())));
        assert!(!vrr_rejected(&DrmError::UnsupportedPlaneConfiguration(
            handle.into()
        )));
        assert!(!vrr_rejected(&DrmError::DeviceInactive));
    }

    #[test]
    fn only_configuration_errors_allow_fixed_refresh_fallback() {
        for errno in [Errno::NODEV, Errno::ACCESS, Errno::BUSY, Errno::IO] {
            assert!(!configuration_errno(&errno.into()));
        }
        for errno in [Errno::INVAL, Errno::RANGE, Errno::NOSPC, Errno::NOTSUP] {
            assert!(configuration_errno(&errno.into()));
        }
    }
}
