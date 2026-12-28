use std::time::Duration;

use smithay::{
    backend::{
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmError, DrmEventMetadata, DrmEventTime,
            compositor::{DrmCompositor, FrameError, FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
        },
        renderer::{
            Bind,
            element::{Element, RenderElementStates},
            gles::GlesRenderer,
        },
    },
    desktop::utils::OutputPresentationFeedback,
    input::pointer::CursorImageStatus,
    output::{Mode, Output, PhysicalProperties},
    reexports::{
        drm::control::{self, Device, ModeFlags, ModeTypeFlags, connector, crtc},
        rustix::io::Errno,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
        wayland_server::backend::GlobalId,
    },
    utils::{Clock, Monotonic, Transform},
    wayland::presentation::Refresh,
};

use super::{Active, cursor::Cursor};
use crate::{
    Result, backend::FrameOutcome, config::CursorMode, protocol::presentation::collect_feedback,
    render, state::Nagi,
};

#[derive(PartialEq, Eq)]
pub(super) struct Target {
    connector: connector::Handle,
    crtc: crtc::Handle,
    mode: control::Mode,
    name: String,
    size: (u32, u32),
    subpixel: connector::SubPixel,
}

pub(super) fn select(device: &DrmDevice, current: Option<&Monitor>) -> Result<Option<Target>> {
    let mut resources = device.resource_handles()?;
    // Probe the active connector first without changing the fallback order.
    if let Some(current) = current
        && let Some(i) = resources
            .connectors
            .iter()
            .position(|&c| c == current.target.connector)
    {
        resources.connectors[..=i].rotate_right(1);
    }
    for &handle in resources.connectors() {
        let info = device.get_connector(handle, true)?;
        if info.state() != connector::State::Connected {
            continue;
        }
        let Some(&mode) = info
            .modes()
            .iter()
            .filter(|mode| !mode.flags().contains(ModeFlags::INTERLACE))
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| {
                info.modes()
                    .iter()
                    .filter(|mode| !mode.flags().contains(ModeFlags::INTERLACE))
                    .max_by_key(|mode| {
                        let (width, height) = mode.size();
                        (u32::from(width) * u32::from(height), mode.vrefresh())
                    })
            })
        else {
            continue;
        };
        for &encoder in info.encoders() {
            let mask = device.get_encoder(encoder)?.possible_crtcs();
            for crtc in resources.filter_crtcs(mask) {
                if device.planes(&crtc)?.primary.is_empty() {
                    continue;
                }
                return Ok(Some(Target {
                    connector: handle,
                    crtc,
                    mode,
                    name: info.to_string(),
                    size: info.size().unwrap_or_default(),
                    subpixel: info.subpixel(),
                }));
            }
        }
    }
    Ok(None)
}

pub(super) struct Monitor {
    pub target: Target,
    pub output: Output,
    pub global: GlobalId,
}

impl Monitor {
    pub fn new(target: Target, state: &mut Nagi) -> Self {
        let mode = Mode::from(target.mode);
        let output = Output::new(
            target.name.clone(),
            PhysicalProperties {
                size: (target.size.0 as i32, target.size.1 as i32).into(),
                subpixel: target.subpixel.into(),
                make: "Unknown".into(),
                model: target.name.clone(),
            },
        );
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            None,
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let global = output.create_global::<Nagi>(&state.display_handle);
        state.set_output(&output);
        eprintln!(
            "nagi: DRM {} {}x{} @ {:.3} Hz",
            target.name,
            mode.size.w,
            mode.size.h,
            mode.refresh as f64 / 1000.0
        );
        Self {
            target,
            output,
            global,
        }
    }
}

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
}

fn configuration_rejected(error: &std::io::Error) -> bool {
    matches!(
        Errno::from_io_error(error),
        Some(Errno::INVAL | Errno::RANGE | Errno::NOSPC | Errno::NOTSUP)
    )
}

fn rejected_submission(error: DrmError, auto_cursor: bool) -> Result<Submission> {
    // Smithay 0.7 discards the ioctl errno in TestFailed, including ENODEV.
    let rejected = match &error {
        DrmError::UnsupportedPlaneConfiguration(_) => true,
        DrmError::Access(error) => configuration_rejected(&error.source),
        _ => false,
    };
    if rejected && auto_cursor {
        Ok(Submission::RetrySoftwareCursor(error))
    } else {
        Err(error.into())
    }
}

impl Scanout {
    pub fn new(
        monitor: &Monitor,
        device: &mut DrmDevice,
        gbm: GbmDevice<DrmDeviceFd>,
        renderer: &GlesRenderer,
        cursor_mode: CursorMode,
    ) -> Result<Self> {
        let target = &monitor.target;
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
        let compositor = match DrmCompositor::new(
            &monitor.output,
            surface,
            None,
            allocator,
            GbmFramebufferExporter::new(gbm.clone(), None),
            [Fourcc::Argb8888, Fourcc::Abgr8888],
            formats.iter().copied(),
            device.cursor_size(),
            cursor_gbm(),
        ) {
            Ok(compositor) => compositor,
            Err(_) => {
                // Some drivers advertise render modifiers that cannot be
                // scanned out on the selected primary plane. Retry with the
                // linear/invalid modifier path before rejecting the output.
                let mut retry = |format| -> Result<_> {
                    let surface =
                        device.create_surface(target.crtc, target.mode, &[target.connector])?;
                    Ok(DrmCompositor::with_format(
                        &monitor.output,
                        surface,
                        None,
                        GbmAllocator::new(
                            gbm.clone(),
                            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
                        ),
                        GbmFramebufferExporter::new(gbm.clone(), None),
                        format,
                        [Modifier::Invalid],
                        device.cursor_size(),
                        cursor_gbm(),
                    )?)
                };
                retry(Fourcc::Argb8888).or_else(|_| retry(Fourcc::Abgr8888))?
            }
        };
        // Smithay tests cursor planes without ALLOW_MODESET. Only a new
        // scanout can need a modeset; try the cursor after its first flip.
        let defer_cursor =
            cursor_mode != CursorMode::Software && compositor.surface().commit_pending();
        let rate = Mode::from(target.mode).refresh;
        let refresh = if rate > 0 {
            Refresh::fixed(Duration::from_secs_f64(1000.0 / rate as f64))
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
            cursor.prepare(&mut self.renderer, position, &mut self.elements)?;
        }
        let cursor_count = self.elements.len();
        render::append_scene(output, scene, &mut self.renderer, &mut self.elements);
        let (states, submitted) = loop {
            match scanout.submit(&mut self.renderer, &self.elements, cursor_count)? {
                Submission::Frame(states, submitted) => break (states, submitted),
                Submission::RetrySoftwareCursor(err) => {
                    eprintln!(
                        "nagi: hardware cursor submission failed: {err}; retrying with software cursor"
                    );
                    scanout.cursor_mode = CursorMode::Software;
                    scanout.compositor.reset_buffer_ages();
                }
            }
        };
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
    fn only_configuration_errors_allow_software_cursor_fallback() {
        for errno in [Errno::NODEV, Errno::ACCESS, Errno::BUSY, Errno::IO] {
            assert!(!configuration_rejected(&errno.into()));
        }
        for errno in [Errno::INVAL, Errno::RANGE, Errno::NOSPC, Errno::NOTSUP] {
            assert!(configuration_rejected(&errno.into()));
        }
    }
}
