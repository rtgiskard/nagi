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

use super::{Active, Backend, Monitor, Nagi, Scanout, Session, stats::Stats};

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
        let monitor = self.monitor.as_ref()?;
        let mut info = monitor.snapshot();
        info["link_status"] = json!(self.link_status(monitor));
        Some(info)
    }

    fn link_status(&self, monitor: &Monitor) -> Option<&'static str> {
        if !self.device.is_active() {
            return None;
        }
        // Cache only the property identity for this monitor, never the link state.
        let cached = monitor.link_property.get().copied();
        if cached == Some(None) {
            return None;
        }
        for (prop, raw) in self.device.get_properties(monitor.target.connector).ok()? {
            let matches = match cached {
                Some(handle) => handle == Some(prop),
                None => self.device.get_property(prop).ok()?.name() == c"link-status",
            };
            if matches {
                monitor.link_property.get_or_init(|| Some(prop));
                return match raw {
                    0 => Some("good"),
                    1 => Some("bad"),
                    _ => None,
                };
            }
        }
        monitor.link_property.get_or_init(|| None);
        None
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
            return json!({"outputs": Value::Array(output.into_iter().collect())});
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
            "scanout": active.scanout.as_ref().map(Scanout::diagnostics),
        })
    }

    fn stats_slot(&mut self) -> &mut Option<Box<Stats>> {
        &mut self
            .direct()
            .active
            .as_mut()
            .expect("IPC starts after DRM initialization")
            .stats
    }

    pub(crate) fn start_stats(&mut self) {
        *self.stats_slot() = Some(Box::new(Stats::new()));
    }

    pub(crate) fn cancel_stats(&mut self) {
        *self.stats_slot() = None;
    }

    pub(crate) fn finish_stats(&mut self) -> Value {
        let mut report = self
            .stats_slot()
            .take()
            .expect("active measurement")
            .report();
        report["output_at_end"] = self
            .direct()
            .active
            .as_ref()
            .and_then(|a| a.monitor.as_ref())
            .map_or(Value::Null, Monitor::snapshot);
        report
    }
}
