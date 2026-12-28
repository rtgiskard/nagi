use std::time::Duration;

use smithay::{
    backend::{
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEventMetadata, DrmEventTime, VrrSupport,
            compositor::{DrmCompositor, FrameError, FrameFlags, PrimaryPlaneElement},
            exporter::gbm::{GbmFramebufferExporter, NodeFilter},
        },
        renderer::{
            Bind,
            element::{Element, RenderElementStates},
            gles::GlesRenderer,
        },
    },
    desktop::utils::OutputPresentationFeedback,
    input::pointer::CursorImageStatus,
    output::{Mode, Output},
    reexports::{
        drm::control::crtc, rustix::io::Errno,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
    },
    utils::{Clock, Monotonic},
    wayland::presentation::Refresh,
};

use super::{Active, cursor::Cursor, monitor::Target};
use crate::{
    Result, backend::FrameOutcome, config::CursorMode, protocol::presentation::collect_feedback,
    render,
};

pub(super) struct Scanout {
    compositor: DrmCompositor<
        GbmAllocator<DrmDeviceFd>,
        GbmFramebufferExporter<DrmDeviceFd>,
        (),
        DrmDeviceFd,
    >,
    refresh: Refresh,
    cursor_mode: CursorMode,
    defer_cursor: bool,
    pending: Option<OutputPresentationFeedback>,
    pub dirty: bool,
}

enum Submission {
    Frame(RenderElementStates, bool),
    RetrySoftwareCursor(DrmError),
    RetryFixedRefresh(DrmError),
}

fn configuration_rejected(error: &DrmError) -> bool {
    matches!(error, DrmError::Access(error) if configuration_errno(&error.source))
}

fn configuration_errno(error: &std::io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::INVAL | Errno::RANGE | Errno::NOSPC | Errno::NOTSUP)
    )
}

// Smithay discards the ioctl errno in TestFailed. Only probe a fixed-rate
// alternative during initial VRR setup, never downgrade a running cursor.
fn vrr_rejected(error: &DrmError) -> bool {
    matches!(error, DrmError::TestFailed(_)) || configuration_rejected(error)
}

fn rejected_submission(error: DrmError, auto_cursor: bool) -> Result<Submission> {
    let rejected = matches!(error, DrmError::UnsupportedPlaneConfiguration(_))
        || configuration_rejected(&error);
    if rejected && auto_cursor {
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

pub(super) fn incompatible(error: &(dyn std::error::Error + 'static)) -> bool {
    let drm = match error.downcast_ref::<SetupError>() {
        Some(
            FrameError::NoSupportedPlaneFormat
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

impl Scanout {
    pub fn new(
        target: &Target,
        output: &Output,
        device: &mut DrmDevice,
        gbm: GbmDevice<DrmDeviceFd>,
        renderer: &GlesRenderer,
        cursor_mode: CursorMode,
    ) -> Result<Self> {
        let surface = device.create_surface(target.crtc, target.mode, &[target.connector])?;
        let cursor_mode = match cursor_mode {
            CursorMode::Software => CursorMode::Software,
            mode if !surface.is_legacy() && !surface.planes().cursor.is_empty() => mode,
            CursorMode::Hardware => {
                return Err(format!(
                    "{}: drm.cursor requires a hardware cursor plane, but none is available",
                    target.name
                )
                .into());
            }
            CursorMode::Auto => CursorMode::Software,
        };
        let cursor_gbm = || (cursor_mode != CursorMode::Software).then(|| gbm.clone());
        let allocator = GbmAllocator::new(
            gbm.clone(),
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let formats = <GlesRenderer as Bind<Dmabuf>>::supported_formats(renderer)
            .ok_or("GLES cannot render to dma-buf")?;
        let mut compositor = match DrmCompositor::new(
            output,
            surface,
            None,
            allocator,
            GbmFramebufferExporter::new(gbm.clone(), NodeFilter::None),
            [Fourcc::Argb8888, Fourcc::Abgr8888],
            formats.iter().copied(),
            device.cursor_size(),
            cursor_gbm(),
        ) {
            Ok(compositor) => compositor,
            Err(err) if !incompatible(&err) => return Err(err.into()),
            Err(_) => {
                // Some drivers advertise render modifiers that cannot be
                // scanned out on the selected primary plane. Retry with the
                // linear/invalid modifier path before rejecting the output.
                let mut retry = |format| -> Result<_> {
                    let surface =
                        device.create_surface(target.crtc, target.mode, &[target.connector])?;
                    Ok(DrmCompositor::with_format(
                        output,
                        surface,
                        None,
                        GbmAllocator::new(
                            gbm.clone(),
                            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                        ),
                        GbmFramebufferExporter::new(gbm.clone(), NodeFilter::None),
                        format,
                        [Modifier::Invalid],
                        device.cursor_size(),
                        cursor_gbm(),
                    )?)
                };
                match retry(Fourcc::Argb8888) {
                    Err(err) if incompatible(err.as_ref()) => retry(Fourcc::Abgr8888)?,
                    result => result?,
                }
            }
        };
        // Direct::reset disables the CRTC. Stage VRR in the initial modeset
        // so even connectors requiring a modeset need no separate update.
        if target.variable_refresh_rate {
            let name = &target.name;
            match compositor.vrr_supported(target.connector) {
                Ok(VrrSupport::NotSupported) => {
                    eprintln!("nagi: {name}: variable refresh rate is not supported");
                }
                Err(err) => {
                    eprintln!("nagi: {name}: cannot query variable refresh rate: {err}");
                }
                Ok(_) => match compositor.use_vrr(true) {
                    Ok(()) => {}
                    Err(FrameError::DrmError(err)) if vrr_rejected(&err) => {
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
            pending: None,
            dirty: true,
        })
    }

    pub fn crtc(&self) -> crtc::Handle {
        self.compositor.crtc()
    }

    pub fn ready(&self) -> bool {
        self.dirty && self.pending.is_none()
    }

    fn submit(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &[render::FrameElement],
        cursor_count: usize,
    ) -> Result<(RenderElementStates, bool)> {
        loop {
            match self.try_submit(renderer, elements, cursor_count)? {
                Submission::Frame(states, submitted) => return Ok((states, submitted)),
                Submission::RetryFixedRefresh(err) => {
                    eprintln!("nagi: VRR modeset failed: {err}; retrying at fixed refresh");
                    self.compositor.use_vrr(false)?;
                    if let Refresh::Variable(interval) = self.refresh {
                        self.refresh = Refresh::fixed(interval);
                    }
                }
                Submission::RetrySoftwareCursor(err) => {
                    eprintln!(
                        "nagi: hardware cursor submission failed: {err}; retrying with software cursor"
                    );
                    self.cursor_mode = CursorMode::Software;
                }
            }
            self.compositor.reset_buffer_ages();
        }
    }

    fn try_submit(
        &mut self,
        renderer: &mut GlesRenderer,
        elements: &[render::FrameElement],
        cursor_count: usize,
    ) -> Result<Submission> {
        // Keep a cursor tree together: Smithay can put only one element on
        // the cursor plane. Do not promote its other surfaces to overlays.
        let flags = if cursor_count == 0 {
            FrameFlags::DEFAULT - FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        } else if self.cursor_mode == CursorMode::Software || cursor_count > 1 {
            FrameFlags::empty()
        } else {
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT
        };
        let frame = self
            .compositor
            .render_frame(renderer, elements, render::BACKGROUND, flags)?;
        if self.cursor_mode == CursorMode::Hardware
            && frame.cursor_element.is_none()
            && elements[..cursor_count]
                .iter()
                .any(|e| frame.states.element_was_presented(e.id().clone()))
        {
            return Err(
                "drm.cursor requires hardware, but the visible cursor cannot use the cursor plane"
                    .into(),
            );
        }
        if frame.is_empty {
            return Ok(Submission::Frame(frame.states, false));
        }
        if frame.needs_sync()
            && let PrimaryPlaneElement::Swapchain(primary) = &frame.primary_element
        {
            primary.sync.wait()?;
        }
        match self.compositor.queue_frame(()) {
            Ok(()) => Ok(Submission::Frame(frame.states, true)),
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
                self.cursor_mode == CursorMode::Auto && frame.cursor_element.is_some(),
            ),
            Err(error) => Err(error.into()),
        }
    }

    pub fn complete(&mut self, metadata: Option<DrmEventMetadata>) -> Result<()> {
        if self.compositor.frame_submitted()?.is_none() {
            return Ok(());
        }
        let mut feedback = self.pending.take().expect("feedback for queued DRM frame");
        let mut flags = Kind::Vsync | Kind::HwCompletion;
        let time = match metadata.map(|m| m.time) {
            Some(DrmEventTime::Monotonic(t)) if !t.is_zero() => {
                flags |= Kind::HwClock;
                t
            }
            _ => Clock::<Monotonic>::new().now().into(),
        };
        let sequence = metadata.map_or(0, |m| u64::from(m.sequence));
        feedback.presented::<_, Monotonic>(time, self.refresh, sequence, flags);
        Ok(())
    }
}

impl Active {
    pub(super) fn draw(
        &mut self,
        scene: &mut crate::scene::Scene,
        cursor: &Cursor,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Result<(Output, FrameOutcome)> {
        let monitor = self.monitor.as_ref().expect("active output");
        let output = &monitor.output;
        let scanout = self.scanout.as_mut().expect("active scanout");
        let defer = scanout.defer_cursor;
        if !defer {
            cursor.prepare(
                &mut self.renderer,
                position,
                scene.scale(),
                &mut self.elements,
            )?;
        }
        let cursor_count = self.elements.len();
        render::append_scene(output, scene, &mut self.renderer, &mut self.elements);
        let (states, submitted) =
            scanout.submit(&mut self.renderer, &self.elements, cursor_count)?;
        self.elements.clear();
        scanout.defer_cursor = false;
        scanout.dirty = defer && !matches!(cursor.image, CursorImageStatus::Hidden);

        // Consume one-shot feedback only for the final plane configuration.
        let image = if defer {
            &CursorImageStatus::Hidden
        } else {
            &cursor.image
        };
        let (mut feedback, callbacks_pending) = collect_feedback(scene, output, &states, image);
        if !defer {
            cursor.finish_frame(output, &states, &mut feedback);
        }
        scanout.pending = submitted.then_some(feedback);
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
    fn output_fallback_stops_on_device_and_permission_errors() {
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
        assert!(rejected_submission(DrmError::TestFailed(handle.into()), true).is_err());
        assert!(rejected_submission(DrmError::DeviceInactive, true).is_err());
        let rejected = || DrmError::UnsupportedPlaneConfiguration(handle.into());
        assert!(rejected_submission(rejected(), false).is_err());
        assert!(matches!(
            rejected_submission(rejected(), true),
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
