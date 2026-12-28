use smithay::{
    backend::{
        input::{AbsolutePositionEvent, Event, InputEvent},
        libinput::LibinputInputBackend as Libinput,
    },
    reexports::input::{Device, SendEventsMode},
    utils::{Logical, Point, Size, Transform},
};

use super::{Direct, input};
use crate::{
    input::{ScrollScale, axis_frame},
    state::Nagi,
};

#[derive(Default)]
pub(super) struct Devices {
    scroll: Vec<(Device, ScrollScale)>,
}

impl Direct {
    fn project(
        &self,
        event: &impl AbsolutePositionEvent<Libinput>,
        mapping: Option<&str>,
    ) -> Option<Point<f64, Logical>> {
        let target = &self.active.as_ref()?.monitor.as_ref()?.target;
        if mapping.is_some_and(|name| !target.matches(name)) {
            return None;
        }
        let (w, h) = target.mode.size();
        let size = Size::from((i32::from(w), i32::from(h)));
        Some(project(
            event.position_transformed(size),
            size,
            target.transform,
            target.scale,
        ))
    }
}

// The scene is output-local: advertised desktop position does not move the
// framebuffer. Transform in native pixels before dividing by fractional scale.
fn project(
    position: Point<f64, Logical>,
    size: Size<i32, Logical>,
    transform: Transform,
    scale: f64,
) -> Point<f64, Logical> {
    let p = transform.transform_point_in(position, &size.to_f64());
    let extent = transform.transform_size(size);
    crate::input::clamp_pointer(p.downscale(scale), extent.to_physical(1), scale)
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
            InputEvent::PointerMotionAbsolute { event } => {
                if let Some(position) = self.direct().project(&event, None) {
                    self.pointer_absolute(event.time_msec(), position);
                }
            }
            other => self.process_input_event(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_coordinates_use_native_extent_before_fractional_scaling() {
        let size = (1920, 1080).into();
        assert_eq!(
            project((300., 180.).into(), size, Transform::_90, 1.5),
            (600., 200.).into()
        );
        assert_eq!(
            project((300., 180.).into(), size, Transform::Flipped, 1.5),
            (1080., 120.).into()
        );
        assert_eq!(
            project((0., 0.).into(), size, Transform::_180, 1.),
            (1919., 1079.).into()
        );
    }
}
