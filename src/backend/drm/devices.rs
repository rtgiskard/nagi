use smithay::{
    backend::{
        input::{
            AbsolutePositionEvent, ButtonState, Event, GestureBeginEvent, GestureEndEvent,
            GestureSwipeUpdateEvent, InputEvent, KeyState, KeyboardKeyEvent, Keycode,
            PointerButtonEvent, ProximityState, TabletToolButtonEvent, TabletToolEvent,
            TabletToolProximityEvent, TabletToolTipEvent, TabletToolTipState,
        },
        libinput::LibinputInputBackend as Libinput,
        session::Session,
    },
    reexports::input::{
        AsRaw, Device, DeviceCapability, SendEventsMode,
        event::{tablet_tool::TabletToolEventTrait, touch::TouchEventSlot},
    },
    utils::{Logical, Point, SERIAL_COUNTER, Size, Transform},
};

use super::{
    Direct, input,
    tablet::{Change, Motion, Tablets},
};
use crate::{
    input::{ScrollScale, axis_frame},
    state::Nagi,
};

// Reconfigure connected devices on reload, never on the motion path.
#[derive(Default)]
pub(super) struct Devices {
    configured: Vec<Device>,
    disabled: Vec<Device>,
    suppressed: Vec<(Device, Press)>,
    scroll: Vec<(Device, ScrollScale)>,
    touch: Vec<Device>,
    pub tablets: Tablets,
}

#[derive(PartialEq)]
enum Press {
    Key(Keycode),
    Button(u32),
}

// libinput counts queued presses even after disabling a device, and sends
// releases for prior holds. Suppress the release only if we suppressed the
// matching press, independent of the device's mode when the release arrives.
fn seat_transition<D: PartialEq>(
    disabled: &[D],
    suppressed: &mut Vec<(D, Press)>,
    source: impl FnOnce() -> (D, Press),
    pressed: bool,
    count: u32,
) -> bool {
    if disabled.is_empty() && suppressed.is_empty() {
        return count == u32::from(pressed);
    }
    let (device, code) = source();
    if pressed && disabled.contains(&device) {
        suppressed.push((device, code));
        return false;
    }
    let mut expected = u32::from(pressed);
    for (i, (owner, held)) in suppressed.iter().enumerate() {
        if *held != code {
            continue;
        }
        if !pressed && *owner == device {
            suppressed.swap_remove(i);
            return false;
        }
        expected += 1;
    }
    count == expected
}

impl Direct {
    fn accept_input(&mut self, event: &InputEvent<Libinput>) -> bool {
        if !self.card.session.is_active() {
            return false;
        }
        let disabled = &self.devices.disabled;
        let suppressed = &mut self.devices.suppressed;
        match event {
            InputEvent::Keyboard { event } => seat_transition(
                disabled,
                suppressed,
                || (event.device(), Press::Key(event.key_code())),
                event.state() == KeyState::Pressed,
                event.count(),
            ),
            InputEvent::PointerButton { event } => {
                let pressed = event.state() == ButtonState::Pressed;
                seat_transition(
                    disabled,
                    suppressed,
                    || (event.device(), Press::Button(event.button_code())),
                    pressed,
                    event.seat_button_count(),
                ) && (!pressed || self.primary_monitor().is_some())
            }
            _ if disabled.is_empty() => true,
            _ => {
                // Smithay dispatches before delivering DeviceAdded; setting
                // send-events cannot revoke events already in libinput's queue.
                let device = match event {
                    InputEvent::PointerMotion { event } => event.device(),
                    InputEvent::PointerMotionAbsolute { event } => event.device(),
                    InputEvent::PointerAxis { event } => event.device(),
                    InputEvent::GestureSwipeBegin { event } => event.device(),
                    InputEvent::GestureSwipeUpdate { event } => event.device(),
                    InputEvent::GestureSwipeEnd { event } => event.device(),
                    InputEvent::TouchDown { event } => event.device(),
                    InputEvent::TouchMotion { event } => event.device(),
                    InputEvent::TouchUp { event } => event.device(),
                    InputEvent::TouchCancel { event } => event.device(),
                    InputEvent::TouchFrame { event } => event.device(),
                    InputEvent::TabletToolProximity { event } => event.device(),
                    InputEvent::TabletToolAxis { event } => event.device(),
                    InputEvent::TabletToolTip { event } => event.device(),
                    InputEvent::TabletToolButton { event } => event.device(),
                    _ => return true,
                };
                !disabled.contains(&device)
            }
        }
    }
}

enum AbsoluteDevice {
    Pointer,
    Touch,
    Tablet,
}

impl Nagi {
    fn absolute_target(&self, device: AbsoluteDevice) -> Option<&super::monitor::Target> {
        let Some(crate::backend::Backend::Drm(direct)) = &self.backend else {
            return None;
        };
        let output = self.scene.layout.active_output()?;
        let target = &direct.active.as_ref()?.slots.get(output)?.monitor.target;
        let mapping = match device {
            AbsoluteDevice::Pointer => None,
            AbsoluteDevice::Touch => direct.config.input.touch.map_to_output.as_deref(),
            AbsoluteDevice::Tablet => direct.config.input.tablet.absolute.map_to_output.as_deref(),
        };
        mapping
            .is_none_or(|name| target.matches(name))
            .then_some(target)
    }

    fn project_absolute(
        &self,
        event: &impl AbsolutePositionEvent<Libinput>,
        device: AbsoluteDevice,
    ) -> Option<Point<f64, Logical>> {
        let target = self.absolute_target(device)?;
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
    pub(crate) fn reload_devices(&mut self) {
        // Changing only map-to-output doesn't reconfigure the monitor or
        // remove the device. End contacts before their motion is filtered.
        if self.absolute_target(AbsoluteDevice::Tablet).is_none() {
            self.direct().update_tablets(|tablets, _| tablets.cancel());
        }
        if self.absolute_target(AbsoluteDevice::Touch).is_none() {
            self.cancel_touch();
        }
        let devices = std::mem::take(&mut self.direct().devices.configured);
        for device in &devices {
            let enabled = !self.direct().devices.disabled.contains(device);
            self.configure_device(device.clone(), enabled);
        }
        self.direct().devices.configured = devices;
    }

    fn add_device(&mut self, device: Device) {
        self.direct().devices.configured.push(device.clone());
        self.configure_device(device, false);
    }

    fn configure_device(&mut self, mut device: Device, was_enabled: bool) {
        let factor = input::configure(&mut device, &self.direct().config.input);
        if device
            .config_send_events_mode()
            .contains(SendEventsMode::DISABLED)
        {
            if was_enabled {
                self.remove_device(device.clone());
            }
            let disabled = &mut self.direct().devices.disabled;
            if !disabled.contains(&device) {
                disabled.push(device);
            }
            return;
        }
        let track = factor != 1.0
            || (self.keybinds.has_wheel() && device.has_capability(DeviceCapability::Pointer));
        let scroll = &mut self.direct().devices.scroll;
        if let Some(index) = scroll.iter().position(|(old, _)| *old == device) {
            if !track {
                scroll.swap_remove(index);
            } else if scroll[index].1.factor != factor {
                scroll[index].1 = ScrollScale::new(factor);
            }
        } else if track {
            scroll.push((device.clone(), ScrollScale::new(factor)));
        }
        if was_enabled {
            return;
        }
        self.direct().devices.disabled.retain(|old| *old != device);
        if device.has_capability(DeviceCapability::Touch) {
            if self.direct().devices.touch.is_empty() {
                self.seat.add_touch();
            }
            self.direct().devices.touch.push(device.clone());
        }
        if device.has_capability(DeviceCapability::TabletTool) {
            self.direct().devices.tablets.add(device);
        }
    }

    fn remove_device(&mut self, device: Device) {
        self.forget_overview_device(&device);
        let devices = &mut self.direct().devices;
        devices.configured.retain(|d| *d != device);
        devices.disabled.retain(|d| *d != device);
        devices.scroll.retain(|(d, _)| *d != device);
        if let Some(i) = devices.touch.iter().position(|d| *d == device) {
            devices.touch.swap_remove(i);
            let last = devices.touch.is_empty();
            if self.contacts.uses(device.as_raw().addr()) {
                self.cancel_touch();
            }
            if last {
                self.finish_touch_frame();
                self.seat.remove_touch();
            }
        }
        self.direct()
            .update_tablets(|tablets, _| tablets.remove(&device));
    }

    pub(crate) fn cancel_absolute_input(&mut self) {
        self.cancel_touch();
        self.direct().update_tablets(|tablets, _| tablets.cancel());
    }

    pub(super) fn process_libinput(&mut self, event: InputEvent<Libinput>) {
        // Suspend also generates device removals, even after seat deactivation.
        if let InputEvent::DeviceRemoved { device } = event {
            self.direct()
                .devices
                .suppressed
                .retain(|(d, _)| *d != device);
            self.remove_device(device);
            return;
        }
        if !self.direct().accept_input(&event) {
            return;
        }
        if let InputEvent::DeviceAdded { device } = event {
            self.add_device(device);
            return;
        }
        self.idle_activity();
        match event {
            InputEvent::TouchDown { event } => {
                if let Some(location) = self.project_absolute(&event, AbsoluteDevice::Touch) {
                    // Only compare identity while the device is registered. Removal
                    // cancels its contacts before libinput can reuse the address.
                    self.touch_down(
                        event.device().as_raw().addr(),
                        event.seat_slot(),
                        location,
                        event.time(),
                    );
                }
            }
            InputEvent::TouchMotion { event } => {
                if let Some(location) = self.project_absolute(&event, AbsoluteDevice::Touch) {
                    self.touch_motion(event.seat_slot(), location, event.time());
                }
            }
            InputEvent::TouchUp { event } => self.touch_up(event.seat_slot(), event.time()),
            InputEvent::TouchCancel { event } => {
                if self.contacts.contains(event.seat_slot()) {
                    self.cancel_touch();
                }
            }
            InputEvent::TouchFrame { .. } => self.finish_touch_frame(),
            event if self.session_lock_active() => match event {
                InputEvent::PointerMotionAbsolute { event } => {
                    if let Some(location) = self.project_absolute(&event, AbsoluteDevice::Pointer) {
                        self.lock_motion(location, event.time());
                    }
                }
                event => self.lock_input(event),
            },
            InputEvent::GestureSwipeBegin { event } => {
                if event.fingers() == 4 {
                    self.start_device_swipe(event.device());
                }
            }
            InputEvent::GestureSwipeUpdate { event } => {
                if self.owns_device_swipe(&event.device()) {
                    self.overview_swipe_update(-event.delta_y(), event.time().micros());
                }
            }
            InputEvent::GestureSwipeEnd { event } => {
                if self.owns_device_swipe(&event.device()) {
                    self.overview_swipe_end(event.cancelled(), event.time().micros());
                }
            }
            InputEvent::PointerAxis { event } => {
                let binding = self.wheel_binding::<Libinput>(&event);
                let overview = self.scene.overview.open();
                let scroll = &mut self.direct().devices.scroll;
                let device = (overview || !scroll.is_empty()).then(|| event.device());
                let scale = scroll
                    .iter_mut()
                    .find(|(d, _)| Some(d) == device.as_ref())
                    .map(|(_, s)| s);
                if scale.as_ref().is_some_and(|s| s.factor == 0.) {
                    return;
                }
                let frame = axis_frame::<Libinput>(
                    &event,
                    scale.unwrap_or(&mut ScrollScale::default()),
                    binding,
                );
                self.send_axis(frame, device);
            }
            InputEvent::PointerMotionAbsolute { event } => {
                if let Some(position) = self.project_absolute(&event, AbsoluteDevice::Pointer) {
                    self.pointer_absolute(event.time(), position);
                }
            }
            InputEvent::TabletToolProximity { event } => {
                if event.state() == ProximityState::In {
                    self.tablet_motion(&event, Change::Motion);
                } else {
                    self.direct()
                        .update_tablets(|tablets, _| tablets.leave(&event));
                }
            }
            InputEvent::TabletToolAxis { event } => self.tablet_motion(&event, Change::Motion),
            InputEvent::TabletToolTip { event } => {
                self.tablet_motion(&event, Change::Tip(TabletToolTipEvent::tip_state(&event)));
            }
            InputEvent::TabletToolButton { event } => self.tablet_motion(
                &event,
                Change::Button(event.button(), TabletToolButtonEvent::button_state(&event)),
            ),
            other => self.process_input_event(other),
        }
    }

    fn tablet_motion(
        &mut self,
        event: &(impl TabletToolEvent<Libinput> + TabletToolEventTrait),
        change: Change,
    ) {
        let Some(position) = self.project_absolute(event, AbsoluteDevice::Tablet) else {
            return;
        };
        let target = self.scene.hit(position).map(|hit| {
            if matches!(change, Change::Tip(TabletToolTipState::Down)) {
                self.focus_input_target(hit.target, SERIAL_COUNTER.next_serial());
            }
            (hit.surface, position - hit.event_offset)
        });
        let motion = Motion {
            position,
            target,
            change,
            time: Event::time(event).millis(),
        };
        self.direct()
            .update_tablets(|tablets, cursor| tablets.motion(event, cursor, motion));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_presses_do_not_mask_other_devices_on_the_seat() {
        let mut suppressed = Vec::new();
        let mut button = |device, pressed, count| {
            seat_transition(
                &[1],
                &mut suppressed,
                || (device, Press::Button(272)),
                pressed,
                count,
            )
        };
        assert!(!button(1, true, 1));
        assert!(button(2, true, 2));
        assert!(!button(3, true, 3));
        assert!(!button(2, false, 2));
        assert!(button(3, false, 1));
        assert!(!button(1, false, 0));
        assert!(button(2, true, 1));
        assert!(!button(1, true, 2));
        assert!(!button(1, false, 1));
        assert!(button(2, false, 0));
    }

    #[test]
    fn disabling_a_held_device_delivers_its_release_but_not_queued_pairs() {
        let mut suppressed = Vec::new();
        let mut key = |disabled: &[u8], device, down, count| {
            seat_transition(
                disabled,
                &mut suppressed,
                || (device, Press::Key(38u32.into())),
                down,
                count,
            )
        };
        assert!(key(&[], 1, true, 1));
        assert!(key(&[1], 1, false, 0));
        assert!(!key(&[1], 1, true, 1));
        assert!(key(&[], 2, true, 2));
        assert!(!key(&[], 1, false, 1));
        assert!(key(&[], 2, false, 0));
        assert!(key(&[], 1, true, 1));
        assert!(!key(&[], 2, true, 2));
        assert!(!key(&[1], 1, false, 1));
        assert!(key(&[1], 2, false, 0));
    }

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
