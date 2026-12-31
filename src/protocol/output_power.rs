use smithay::{
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols_wlr::output_power_management::v1::server::{
            zwlr_output_power_manager_v1::{self as manager, ZwlrOutputPowerManagerV1 as Manager},
            zwlr_output_power_v1::{self as power, Mode, ZwlrOutputPowerV1 as Power},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
            backend::ClientId,
        },
    },
};

use crate::{backend::Backend, state::Nagi};

pub(crate) fn register(display: &DisplayHandle) {
    display.create_global::<Nagi, Manager, _>(1, ());
}

struct Control {
    resource: Power,
    pending: bool,
}

// Owned by the published monitor, not by a particular KMS route or client.
// Even a one-shot client that disconnects before the next flip sets a target.
#[derive(Default)]
pub(crate) struct OutputPower {
    off: bool,
    target_off: bool,
    controls: Vec<Control>,
}

impl OutputPower {
    fn mode(&self) -> Mode {
        if self.off { Mode::Off } else { Mode::On }
    }

    pub(crate) fn off(&self) -> bool {
        self.off
    }

    pub(crate) fn wants_off(&self) -> bool {
        self.target_off
    }

    pub(crate) fn needs_frame(&self, dirty: bool) -> bool {
        !self.target_off && (self.off || dirty)
    }

    fn set_target(&mut self, mode: Mode) {
        let off = mode == Mode::Off;
        if self.target_off != off {
            // The opposite request was superseded before it reached KMS.
            self.target_off = off;
            for control in &mut self.controls {
                control.pending = false;
            }
        }
    }

    fn request(&mut self, mode: Mode, resource: &Power) {
        let Some(index) = self.controls.iter().position(|c| c.resource == *resource) else {
            return;
        };
        self.set_target(mode);
        self.controls[index].pending = self.target_off != self.off;
    }

    pub(crate) fn applied(&mut self) {
        if self.off == self.target_off {
            return;
        }
        self.off = self.target_off;
        let mode = self.mode();
        for control in &mut self.controls {
            control.pending = false;
            control.resource.mode(mode);
        }
    }

    pub(crate) fn rejected(&mut self) {
        self.target_off = self.off;
        self.controls.retain(|control| {
            if control.pending {
                control.resource.failed();
            }
            !control.pending
        });
    }
}

impl Drop for OutputPower {
    fn drop(&mut self) {
        for control in &self.controls {
            control.resource.failed();
        }
    }
}

impl Nagi {
    pub(crate) fn output_dark(&self, output: &Output) -> bool {
        matches!(&self.backend, Some(Backend::Drm(direct)) if direct.output_powered_off(output))
    }

    fn output_power(&mut self, output: &Output) -> Option<&mut OutputPower> {
        let Some(Backend::Drm(direct)) = &mut self.backend else {
            return None;
        };
        direct.output_power_mut(output)
    }
}

impl GlobalDispatch<Manager, ()> for Nagi {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        init.init(resource, ());
    }
}

impl Dispatch<Manager, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        let manager::Request::GetOutputPower { id, output } = request else {
            return;
        };
        let output = Output::from_resource(&output);
        let resource = init.init(id, output.as_ref().map(Output::downgrade));
        let Some(power) = output
            .as_ref()
            .and_then(|output| state.output_power(output))
        else {
            resource.failed();
            return;
        };
        resource.mode(power.mode());
        power.controls.push(Control {
            resource,
            pending: false,
        });
    }
}

impl Dispatch<Power, Option<WeakOutput>> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &Power,
        request: power::Request,
        data: &Option<WeakOutput>,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let power::Request::SetMode { mode } = request else {
            return;
        };
        let WEnum::Value(mode) = mode else {
            resource.post_error(power::Error::InvalidMode, "unknown output power mode");
            return;
        };
        if let Some(output) = data.as_ref().and_then(WeakOutput::upgrade)
            && let Some(power) = state.output_power(&output)
        {
            power.request(mode, resource);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &Power, data: &Option<WeakOutput>) {
        if let Some(output) = data.as_ref().and_then(WeakOutput::upgrade)
            && let Some(power) = state.output_power(&output)
        {
            power
                .controls
                .retain(|control| control.resource != *resource);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_static_scene_wakes_only_after_a_new_submission() {
        let mut power = OutputPower::default();
        power.set_target(Mode::Off);
        // An in-flight flip delays the clear. Do not count it as dark yet.
        assert_eq!(power.mode(), Mode::On);
        assert!(!power.needs_frame(true));
        power.applied();
        assert_eq!(power.mode(), Mode::Off);
        assert!(!power.needs_frame(true));

        power.set_target(Mode::On);
        assert_eq!(power.mode(), Mode::Off);
        assert!(power.needs_frame(false));
        power.applied();
        assert_eq!(power.mode(), Mode::On);
        assert!(!power.needs_frame(false));
    }

    #[test]
    fn superseded_or_rejected_power_changes_preserve_the_last_kms_mode() {
        let mut power = OutputPower::default();
        power.set_target(Mode::Off);
        power.set_target(Mode::On);
        assert!(!power.wants_off());
        assert!(!power.needs_frame(false));
        power.set_target(Mode::Off);
        power.rejected();
        assert!(power.needs_frame(true));
        assert_eq!(power.mode(), Mode::On);

        power.set_target(Mode::Off);
        power.applied();
        power.set_target(Mode::On);
        power.rejected();
        assert_eq!(power.mode(), Mode::Off);
        assert!(!power.needs_frame(true));
        power.set_target(Mode::On);
        assert!(power.needs_frame(false));
    }
}
