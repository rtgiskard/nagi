use std::{ffi::CStr, path::PathBuf};

use serde_json::{Value, json};
use smithay::{
    backend::{
        drm::DrmDevice,
        egl::{EGLDevice, ffi::egl},
        renderer::gles::{GlesRenderer, ffi},
    },
    reexports::drm::{Device as _, control::Device as _},
};

use super::{Active, Backend, Monitor, Nagi, OutputSlot, Scanout, Session, stats::Stats};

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
    fn output_info(&self) -> Option<Value> {
        let monitor = &self.primary_slot()?.monitor;
        let mut info = monitor.snapshot();
        info["link_status"] = json!(self.link_status(monitor));
        Some(info)
    }

    fn output_infos(&self) -> Vec<Value> {
        self.slots
            .values()
            .map(|slot| {
                let monitor = &slot.monitor;
                let mut info = monitor.snapshot();
                info["link_status"] = json!(self.link_status(monitor));
                info
            })
            .collect()
    }

    fn link_status(&self, monitor: &Monitor) -> Option<&'static str> {
        if !self.device.is_active() {
            return None;
        }
        let property = monitor.link_property?;
        let values = self.device.get_properties(monitor.target.connector).ok()?;
        match values.into_iter().find(|(p, _)| *p == property)?.1 {
            0 => Some("good"),
            1 => Some("bad"),
            _ => None,
        }
    }
}

impl Nagi {
    pub(crate) fn drm_query(&self, outputs: bool) -> Value {
        let Some(Backend::Drm(direct)) = &self.backend else {
            unreachable!()
        };
        let active = direct
            .active
            .as_ref()
            .expect("IPC starts after DRM initialization");
        let output = active.output_info();
        if outputs {
            return json!({"outputs": Value::Array(active.output_infos())});
        }
        let gpu = &active.gpu;
        let size = active.device.cursor_size();
        json!({
            "seat": direct.card.session.seat(), "active": active.device.is_active(),
            "gpu": {"card": gpu.card, "render_node": gpu.render_node,
                "driver": gpu.driver, "egl_vendor": gpu.vendor, "gles_renderer": gpu.renderer,
                "kms": if active.device.is_atomic() {"atomic"} else {"legacy"},
                "cursor_size": [size.w, size.h]},
            "output": output,
            "cursor_requested": format!("{:?}", direct.config.drm.cursor).to_ascii_lowercase(),
            "scanout": active.primary_slot().and_then(|slot| slot.scanout.as_ref()).map(Scanout::diagnostics),
        })
    }

    pub(crate) fn start_stats(&mut self) {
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
        if let Some(active) = self.direct().active.as_mut() {
            take_measurement(active.slots.values_mut());
        }
    }

    pub(crate) fn finish_stats(&mut self) -> Value {
        let Some((monitor, stats)) = self
            .direct()
            .active
            .as_mut()
            .and_then(|a| take_measurement(a.slots.values_mut()))
        else {
            return json!({"error": "measured DRM output is unavailable"});
        };
        let mut report = stats.report();
        report["output_at_end"] = monitor.snapshot();
        report
    }
}

// IPC permits one measurement. The slot owns it across primary changes;
// retirement ends it even if a new monitor reuses the same connector name.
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
