use std::{ffi::CStr, path::PathBuf, time::Duration};

use smithay::{
    backend::{
        drm::DrmDevice,
        egl::{EGLDevice, ffi::egl},
        renderer::gles::{GlesRenderer, ffi},
        session::Session,
    },
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        drm::{Device as _, control::Device as _},
    },
};

use super::{Active, Backend, Monitor, Nagi, OutputSlot, stats::Stats};
use crate::{
    config,
    protocol::nagi_shell::nagi_diagnostics_v1::{
        CursorMode, Failure, Kms, LinkStatus, NagiDiagnosticsV1,
    },
};

impl From<config::CursorMode> for CursorMode {
    fn from(mode: config::CursorMode) -> Self {
        match mode {
            config::CursorMode::Auto => Self::Auto,
            config::CursorMode::Hardware => Self::Hardware,
            config::CursorMode::Software => Self::Software,
        }
    }
}

// Capture driver strings once, while the renderer is being initialized. A
// diagnostic request must not make a GL context current or probe connectors.
pub(super) struct Gpu {
    card: PathBuf,
    render_node: Option<PathBuf>,
    driver: Option<String>,
    vendor: Option<String>,
    renderer: Option<String>,
}

impl Gpu {
    pub(super) fn new(card: PathBuf, renderer: &mut GlesRenderer, device: &DrmDevice) -> Self {
        let display = renderer.egl_context().display();
        let render_node = EGLDevice::device_for_display(display)
            .ok()
            .and_then(|d| d.try_get_render_node().ok().flatten())
            .and_then(|node| node.dev_path());
        // SAFETY: both APIs return either null or a driver-owned C string.
        // Copy it while the display and (for GL) current context are live.
        let vendor = unsafe {
            let ptr = egl::QueryString(display.get_display_handle().handle, egl::VENDOR as _);
            (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned())
        };
        let renderer = renderer
            .with_context(|gl| unsafe {
                let ptr = gl.GetString(ffi::RENDERER);
                (!ptr.is_null()).then(|| CStr::from_ptr(ptr.cast()).to_string_lossy().into_owned())
            })
            .ok()
            .flatten();
        Self {
            card,
            render_node,
            driver: device
                .get_driver()
                .ok()
                .map(|d| d.name().to_string_lossy().into_owned()),
            vendor,
            renderer,
        }
    }
}

impl Active {
    fn link_status(&self, monitor: &Monitor) -> Option<LinkStatus> {
        if !self.device.is_active() {
            return None;
        }
        let property = monitor.link_property?;
        let values = self.device.get_properties(monitor.target.connector).ok()?;
        match values.into_iter().find(|(p, _)| *p == property)?.1 {
            0 => Some(LinkStatus::Good),
            1 => Some(LinkStatus::Bad),
            _ => None,
        }
    }
}

impl Nagi {
    pub(crate) fn stats_pending(&mut self) -> bool {
        self.direct().stats_pending
    }

    pub(crate) fn publish_drm(&self, resource: &NagiDiagnosticsV1, cookie: u32, outputs: bool) {
        let Some(Backend::Drm(direct)) = &self.backend else {
            unreachable!("diagnostics is advertised only on DRM")
        };
        let Some(active) = &direct.active else {
            return resource.failed(cookie, Failure::Unavailable);
        };
        let publish = |monitor: &Monitor| {
            let link = active.link_status(monitor).unwrap_or(LinkStatus::Unknown);
            monitor.publish_info(resource, link);
        };
        if outputs {
            for slot in active.slots.values() {
                publish(&slot.monitor);
            }
        } else {
            let gpu = &active.gpu;
            let size = active.device.cursor_size();
            resource.gpu(
                direct.card.session.seat(),
                active.device.is_active().into(),
                gpu.card.to_string_lossy().into_owned(),
                gpu.render_node
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
                gpu.driver.clone(),
                gpu.vendor.clone(),
                gpu.renderer.clone(),
                if active.device.is_atomic() {
                    Kms::Atomic
                } else {
                    Kms::Legacy
                },
                size.w,
                size.h,
                direct.config.drm.cursor.into(),
            );
            if let Some(slot) = active.primary_slot() {
                publish(&slot.monitor);
                if let Some(scanout) = &slot.scanout {
                    scanout.publish_info(resource);
                }
            }
        }
        resource.done(cookie);
    }

    // Reserve the one recorder across warmup, even before a monitor is chosen.
    // Each diagnostics object owns and unregisters its timer on cancellation.
    pub(crate) fn schedule_stats(
        &mut self,
        warmup: Duration,
        duration: Duration,
        mut finish: impl FnMut(&mut Self) + 'static,
    ) -> crate::Result<RegistrationToken> {
        let mut warming = !warmup.is_zero();
        let delay = if warming { warmup } else { duration };
        let timer =
            self.events
                .insert_source(Timer::from_duration(delay), move |_, _, state| {
                    if warming {
                        warming = false;
                        state.start_stats();
                        return TimeoutAction::ToDuration(duration);
                    }
                    state.direct().stats_pending = false;
                    finish(state);
                    TimeoutAction::Drop
                })?;
        self.direct().stats_pending = true;
        if warmup.is_zero() {
            self.start_stats();
        }
        Ok(timer)
    }

    fn start_stats(&mut self) {
        if let Some(slot) = self
            .direct()
            .active
            .as_mut()
            .and_then(Active::primary_slot_mut)
        {
            slot.stats = Some(Box::new(Stats::new()));
        }
    }

    pub(crate) fn cancel_stats(&mut self) {
        self.direct().stats_pending = false;
        if let Some(active) = self.direct().active.as_mut() {
            take_measurement(active.slots.values_mut());
        }
    }

    pub(crate) fn publish_stats(&mut self, resource: &NagiDiagnosticsV1, cookie: u32) {
        let Some((monitor, stats)) = self
            .direct()
            .active
            .as_mut()
            .and_then(|a| take_measurement(a.slots.values_mut()))
        else {
            return resource.failed(cookie, Failure::Unavailable);
        };
        stats.publish(resource);
        monitor.publish_info(resource, LinkStatus::Unknown);
        resource.done(cookie);
    }
}

// The diagnostics measurement owns its slot across primary changes; retirement
// ends it even if a new monitor reuses the same connector name.
fn take_measurement<'a, M: 'a>(
    mut slots: impl Iterator<Item = &'a mut OutputSlot<M>>,
) -> Option<(&'a M, Box<Stats>)> {
    slots.find_map(|slot| slot.stats.take().map(|stats| (&slot.monitor, stats)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_follow_the_measured_monitor_not_the_new_primary() {
        let mut slots = [
            OutputSlot {
                monitor: "new primary",
                ..Default::default()
            },
            OutputSlot {
                monitor: "original",
                stats: Some(Box::new(Stats::new())),
                ..Default::default()
            },
        ];
        let (monitor, _) = take_measurement(slots.iter_mut()).unwrap();
        assert_eq!(*monitor, "original");
        assert!(take_measurement(slots.iter_mut()).is_none());
        assert!(take_measurement(slots[..0].iter_mut()).is_none());
    }
}
