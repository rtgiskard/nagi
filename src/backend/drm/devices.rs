use smithay::{
    backend::{
        input::{Event, InputEvent},
        libinput::LibinputInputBackend as Libinput,
    },
    reexports::input::{Device, SendEventsMode},
};

use super::input;
use crate::{
    input::{ScrollScale, axis_frame},
    state::Nagi,
};

#[derive(Default)]
pub(super) struct Devices {
    scroll: Vec<(Device, ScrollScale)>,
}

impl Nagi {
    fn add_device(&mut self, mut device: Device) {
        let factor = input::configure(&mut device, &self.direct().config.input);
        if device
            .config_send_events_mode()
            .contains(SendEventsMode::DISABLED)
        {
            return;
        }
        if factor != 1.0 {
            self.direct().devices.scroll.push((
                device,
                ScrollScale {
                    factor,
                    remainder: [0.; 2],
                },
            ));
        }
    }

    fn remove_device(&mut self, device: Device) {
        let devices = &mut self.direct().devices;
        devices.scroll.retain(|(d, _)| *d != device);
    }

    pub(super) fn process_libinput(&mut self, event: InputEvent<Libinput>) {
        match event {
            // Suspend also generates device removals, even after seat deactivation.
            InputEvent::DeviceRemoved { device } => self.remove_device(device),
            _ if !self.direct().accept_input(&event) => (),
            InputEvent::DeviceAdded { device } => self.add_device(device),
            InputEvent::PointerAxis { event } => {
                let scroll = &mut self.direct().devices.scroll;
                let mut scale = None;
                if !scroll.is_empty() {
                    let device = event.device();
                    scale = scroll
                        .iter_mut()
                        .find(|(d, _)| *d == device)
                        .map(|(_, s)| s);
                }
                if scale.as_ref().is_some_and(|s| s.factor == 0.) {
                    return;
                }
                let frame = axis_frame::<Libinput>(&event, scale);
                self.send_axis(frame);
            }
            other => self.process_input_event(other),
        }
    }
}
