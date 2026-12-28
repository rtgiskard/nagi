use std::time::Duration;

use smithay::{
    backend::{
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmEventMetadata, DrmEventTime,
            compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
        },
        renderer::{Bind, element::AsRenderElements, gles::GlesRenderer},
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode, Output, PhysicalProperties},
    reexports::{
        drm::control::{self, Device, ModeFlags, ModeTypeFlags, connector, crtc},
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
        wayland_server::backend::GlobalId,
    },
    utils::{Clock, Monotonic, Transform},
    wayland::presentation::Refresh,
};

use super::cursor::Cursor;
use crate::{Result, protocol::presentation::collect_feedback, render, state::Nagi};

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
        OutputPresentationFeedback,
        DrmDeviceFd,
    >,
    elements: Vec<render::FrameElement>,
    refresh: Refresh,
    flip_pending: bool,
    pub dirty: bool,
}

impl Scanout {
    pub fn new(
        monitor: &Monitor,
        device: &mut DrmDevice,
        gbm: GbmDevice<DrmDeviceFd>,
        renderer: &GlesRenderer,
    ) -> Result<Self> {
        let target = &monitor.target;
        let surface = device.create_surface(target.crtc, target.mode, &[target.connector])?;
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
            Some(gbm.clone()),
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
                        Some(gbm.clone()),
                    )?)
                };
                retry(Fourcc::Argb8888).or_else(|_| retry(Fourcc::Abgr8888))?
            }
        };
        let rate = Mode::from(target.mode).refresh;
        let refresh = if rate > 0 {
            Refresh::fixed(Duration::from_secs_f64(1000.0 / rate as f64))
        } else {
            Refresh::Unknown
        };
        Ok(Self {
            compositor,
            elements: Vec::new(),
            refresh,
            flip_pending: false,
            dirty: true,
        })
    }

    pub fn crtc(&self) -> crtc::Handle {
        self.compositor.crtc()
    }

    pub fn ready(&self) -> bool {
        self.dirty && !self.flip_pending
    }

    pub fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        scene: &mut crate::scene::Scene,
        output: &Output,
        cursor: &Cursor,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Result<crate::backend::FrameOutcome> {
        self.dirty = false;
        self.elements.clear();
        cursor.prepare(renderer, position, &mut self.elements)?;
        let scale = output.current_scale().fractional_scale().into();
        for item in scene.render_candidates() {
            self.elements
                .extend(item.window.render_elements::<render::FrameElement>(
                    renderer,
                    item.origin,
                    scale,
                    1.0,
                ));
        }
        let frame = self.compositor.render_frame(
            renderer,
            &self.elements,
            [0.06, 0.07, 0.12, 1.0],
            FrameFlags::DEFAULT,
        )?;
        let (mut feedback, pending) = collect_feedback(scene, output, &frame.states, &cursor.image);
        cursor.finish_frame(output, &frame.states, &mut feedback);
        if !frame.is_empty {
            if frame.needs_sync()
                && let PrimaryPlaneElement::Swapchain(primary) = &frame.primary_element
            {
                primary.sync.wait()?;
            }
            self.compositor.queue_frame(feedback)?;
            self.flip_pending = true;
        }
        Ok(crate::backend::FrameOutcome {
            submitted: self.flip_pending,
            callbacks_pending: pending,
        })
    }

    pub fn complete(&mut self, metadata: Option<DrmEventMetadata>) -> Result<()> {
        let Some(mut feedback) = self.compositor.frame_submitted()? else {
            return Ok(());
        };
        self.flip_pending = false;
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
