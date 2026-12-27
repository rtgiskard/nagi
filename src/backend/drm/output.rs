use std::time::Duration;

use smithay::{
    backend::{
        allocator::{
            Fourcc,
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{DrmDevice, DrmDeviceFd, DrmEventMetadata, DrmEventTime, GbmBufferedSurface},
        renderer::{Bind, damage::OutputDamageTracker, gles::GlesRenderer},
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode, Output, PhysicalProperties},
    reexports::{
        drm::control::{self, Device, ModeTypeFlags, connector, crtc},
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
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| info.modes().first())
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
    surface: GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, OutputPresentationFeedback>,
    damage: OutputDamageTracker,
    elements: Vec<render::FrameElement>,
    damage_clips: bool,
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
        // GBM builds a property blob for every supplied damage list, even if
        // the plane cannot use it. Probe once per scanout, not once per frame.
        let damage_clips = device.is_atomic()
            && device.get_properties(surface.plane()).is_ok_and(|props| {
                props.iter().any(|(&id, _)| {
                    device
                        .get_property(id)
                        .is_ok_and(|p| p.name() == c"FB_DAMAGE_CLIPS")
                })
            });
        let allocator = GbmAllocator::new(gbm, GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
        let formats = <GlesRenderer as Bind<Dmabuf>>::supported_formats(renderer)
            .ok_or("GLES cannot render to dma-buf")?;
        let surface = GbmBufferedSurface::new(
            surface,
            allocator,
            &[Fourcc::Argb8888, Fourcc::Abgr8888],
            formats.iter().copied(),
        )?;
        let rate = Mode::from(target.mode).refresh;
        let refresh = if rate > 0 {
            Refresh::fixed(Duration::from_secs_f64(1000.0 / rate as f64))
        } else {
            Refresh::Unknown
        };
        Ok(Self {
            surface,
            damage: OutputDamageTracker::from_output(&monitor.output),
            elements: Vec::new(),
            damage_clips,
            refresh,
            flip_pending: false,
            dirty: true,
        })
    }

    pub fn crtc(&self) -> crtc::Handle {
        self.surface.crtc()
    }

    pub fn ready(&self) -> bool {
        self.dirty && !self.flip_pending
    }

    pub fn draw(
        &mut self,
        renderer: &mut GlesRenderer,
        scene: &crate::scene::Scene,
        output: &Output,
        cursor: &Cursor,
        position: smithay::utils::Point<f64, smithay::utils::Logical>,
    ) -> Result<crate::backend::FrameOutcome> {
        self.dirty = false;
        cursor.prepare(renderer, position, &mut self.elements)?;
        let (mut buffer, age) = self.surface.next_buffer()?;
        let mut framebuffer = renderer.bind(&mut buffer)?;
        let frame = render::compose(
            output,
            scene,
            renderer,
            &mut framebuffer,
            age.into(),
            &mut self.damage,
            &mut self.elements,
        )?;
        let (mut feedback, pending) = collect_feedback(scene, output, &frame.states, &cursor.image);
        cursor.finish_frame(output, &frame.states, &mut feedback);
        // Smithay discards unpresented callbacks on drop, including on pause.
        if let Some(damage) = frame.damage.filter(|d| !d.is_empty()) {
            let clips = self.damage_clips.then(|| damage.clone());
            self.surface
                .queue_buffer(Some(frame.sync), clips, feedback)?;
            self.flip_pending = true;
        }
        Ok(crate::backend::FrameOutcome {
            submitted: self.flip_pending,
            callbacks_pending: pending,
        })
    }

    pub fn complete(&mut self, metadata: Option<DrmEventMetadata>) -> Result<()> {
        let Some(mut feedback) = self.surface.frame_submitted()? else {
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
