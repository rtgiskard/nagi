mod bindings;
mod focus;
mod interactive;
mod press;

pub(crate) use focus::ImeKeys;
pub(crate) use press::ButtonGrab;
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, keysyms},
        pointer::{
            AxisFrame, ButtonEvent, Focus, GrabStartData, MotionEvent, PointerHandle,
            RelativeMotionEvent,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
};

use crate::{
    backend::Backend,
    scene::{Hit, Target},
    state::Nagi,
};
use std::time::Instant;

// Popups and activation both need the actual recipient, not the server's
// most recent serial (which may be a motion or a configure).
pub(crate) enum InputTrigger {
    Client {
        serial: Serial,
        target: Target,
        received: Instant,
        activation_granted: bool,
    },
    Shortcut(smithay::wayland::xdg_activation::XdgActivationToken),
}

impl InputTrigger {
    pub(crate) fn new(serial: Serial, target: Target) -> Self {
        Self::Client {
            serial,
            target,
            received: Instant::now(),
            activation_granted: false,
        }
    }
}

#[derive(Default, PartialEq)]
enum Refresh {
    #[default]
    HitTest,
    Reroute,
    Current,
}

struct HeldButton {
    code: u32,
    serial: Serial,
    sequence: Serial,
    recipient: Option<WlSurface>,
}

#[derive(Default)]
pub struct PointerState {
    hit: Option<Hit>,
    refresh: Refresh,
    tablets_dirty: bool,
    buttons: Vec<HeldButton>,
    window_drag: Option<crate::layout::Drag>,
    // Only consulted inside the synchronous PointerHandle::button callback.
    suppress_release: bool,
}

impl PointerState {
    fn take_button(&mut self, code: u32) -> Option<HeldButton> {
        let index = self.buttons.iter().position(|b| b.code == code)?;
        Some(self.buttons.swap_remove(index))
    }

    // The initial press authorizes a drag. Other buttons in its chord can
    // keep the grab alive, but cannot renew that authorization.
    fn holds_press(&self, serial: Serial) -> bool {
        self.buttons.iter().any(|b| b.serial == serial)
    }

    fn holds_sequence(&self, sequence: Serial) -> bool {
        self.buttons.iter().any(|b| b.sequence == sequence)
    }
}

pub(crate) fn clamp_pointer(
    position: Point<f64, Logical>,
    extent: Size<i32, Physical>,
    scale: f64,
) -> Point<f64, Logical> {
    (
        position.x.clamp(0., f64::from(extent.w - 1) / scale),
        position.y.clamp(0., f64::from(extent.h - 1) / scale),
    )
        .into()
}

// Preserve fractional wheel ticks separately for each device and axis.
pub(crate) struct ScrollScale {
    pub factor: f64,
    pub remainder: [f64; 2],
}

impl ScrollScale {
    fn steps(&mut self, axis: usize, amount: f64) -> i32 {
        let scaled = amount * self.factor + self.remainder[axis];
        let ticks = scaled.round();
        self.remainder[axis] = scaled - ticks;
        ticks as i32
    }
}

impl Nagi {
    pub(crate) fn reroute_pointer(&mut self) {
        self.pointer_state.refresh = Refresh::Reroute;
    }

    pub fn invalidate_pointer(&mut self) {
        // A geometry change must not downgrade a pending grab transition.
        if self.pointer_state.refresh == Refresh::Current {
            self.pointer_state.refresh = Refresh::HitTest;
        }
        self.pointer_state.tablets_dirty = true;
        self.touch_drag_dirty = self.touch_drag().is_some();
    }

    pub(crate) fn refresh_input_targets(&mut self) {
        self.refresh_pointer();
        if std::mem::take(&mut self.pointer_state.tablets_dirty) {
            self.refresh_tablets();
        }
        self.refresh_touch_drag();
        self.sync_cursor_output();
    }

    pub(crate) fn press_start(
        &self,
        pointer: &PointerHandle<Self>,
        serial: Serial,
    ) -> Option<GrabStartData<Self>> {
        pointer.with_grab(|active, grab| {
            let ButtonGrab::Press { start, .. } = grab.downcast_ref::<ButtonGrab>()? else {
                return None;
            };
            if active != serial || !self.pointer_state.holds_press(serial) {
                return None;
            }
            let (origin, _) = start.focus.as_ref()?;
            self.scene.surface_mapping(origin)?;
            Some(start.clone())
        })?
    }

    pub fn refresh_pointer(&mut self) {
        if self.pointer_state.refresh == Refresh::Current {
            return;
        }
        let pointer = self.seat.get_pointer().expect("pointer device");
        self.dispatch_pointer(&pointer, pointer.current_location(), None, None);
    }

    pub(crate) fn sync_pointer_output(&mut self) {
        self.pointer_motion(InputTime::now(), None, |current, _| current);
    }

    fn pointer_motion(
        &mut self,
        time: InputTime,
        relative: Option<RelativeMotionEvent>,
        position: impl FnOnce(Point<f64, Logical>, Rectangle<i32, Logical>) -> Point<f64, Logical>,
    ) {
        let pointer = self.seat.get_pointer().expect("pointer device");
        let current = pointer.current_location();
        let location = if let Some(bounds) = self.scene.bounds() {
            let p = position(current, bounds);
            if self.direct_session() {
                clamp_pointer(p, self.scene.physical_size().unwrap(), self.scene.scale())
            } else {
                p
            }
        } else {
            current
        };
        self.dispatch_pointer(&pointer, location, Some(time), relative);
        if location != current
            && let Some(Backend::Drm(direct)) = &mut self.backend
        {
            direct.cursor_moved();
        }
    }

    fn dispatch_pointer(
        &mut self,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
        time: Option<InputTime>,
        relative: Option<RelativeMotionEvent>,
    ) {
        self.move_pointer_icon(location);
        // Smithay discards dead grabs *inside* motion. Supply a fresh target
        // for the default grab that will receive that same event.
        let pressed = pointer.with_grab(|_, grab| match grab.downcast_ref::<ButtonGrab>() {
            Some(ButtonGrab::Window(_)) => true,
            Some(ButtonGrab::Press { start, .. }) => {
                start.focus.as_ref().is_none_or(|(s, _)| s.alive())
            }
            _ => false,
        }) == Some(true);
        let hit = if pressed {
            None
        } else {
            self.scene.hit(location)
        };
        let refresh = std::mem::replace(&mut self.pointer_state.refresh, Refresh::Current);
        if time.is_none()
            && !pressed
            && refresh != Refresh::Reroute
            && hit == self.pointer_state.hit
            && pointer.current_focus().as_ref() == hit.as_ref().map(|h| &h.surface)
        {
            return;
        }
        self.pointer_state.hit = hit;
        let target = self
            .pointer_state
            .hit
            .as_ref()
            .filter(|h| {
                !matches!(&self.drag, Some(crate::protocol::SeatDrag::Pointer(drag)) if !drag.allows(&h.surface))
            })
            .map(|h| (h.surface.clone(), h.event_offset));
        if let Some(crate::protocol::SeatDrag::Pointer(drag)) = &mut self.drag {
            drag.target_changed(target.as_ref().map(|(surface, _)| surface));
        }
        let motion = MotionEvent {
            location,
            serial: SERIAL_COUNTER.next_serial(),
            time: time.unwrap_or_else(InputTime::now),
        };
        if let Some(relative) = relative {
            pointer.motion(self, target.clone(), &motion);
            pointer.relative_motion(self, target, &relative);
        } else {
            pointer.motion(self, target, &motion);
        }
        pointer.frame(self);
    }

    pub(crate) fn pointer_absolute(&mut self, time: InputTime, position: Point<f64, Logical>) {
        self.pointer_motion(time, None, |_, _| position);
    }

    pub(crate) fn send_axis(&mut self, frame: AxisFrame) {
        self.refresh_pointer();
        let pointer = self.seat.get_pointer().expect("pointer device");
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event, .. } => self.process_keyboard_event::<I>(event),
            InputEvent::PointerMotion { event, .. } => {
                let delta = event.delta();
                let time = event.time();
                self.pointer_motion(
                    time,
                    Some(RelativeMotionEvent {
                        delta,
                        delta_unaccel: event.delta_unaccel(),
                        time,
                    }),
                    |current, _| current + delta,
                );
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                self.pointer_motion(event.time(), None, |_, bounds| {
                    event.position_transformed(bounds.size) + bounds.loc.to_f64()
                });
            }
            InputEvent::PointerButton { event, .. } => {
                self.refresh_pointer();
                let pointer = self.seat.get_pointer().expect("pointer device");
                let event = ButtonEvent {
                    button: event.button_code(),
                    state: event.state(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                };
                if event.state == ButtonState::Pressed {
                    let recipient = pointer.current_focus();
                    if self.dismiss_outside_popup(recipient.as_ref(), event.serial, event.time) {
                        return;
                    }
                    let active = pointer.with_grab(|serial, _| serial);
                    if active.is_none()
                        && self.pointer_state.buttons.is_empty()
                        && self.window_button(&pointer, &event)
                    {
                        self.pointer_state.buttons.push(HeldButton {
                            code: event.button,
                            serial: event.serial,
                            sequence: event.serial,
                            recipient: None,
                        });
                        pointer.button(self, &event);
                        pointer.frame(self);
                        return;
                    }
                    if active.is_none() {
                        let hit = self.pointer_state.hit.as_ref();
                        let grab = ButtonGrab::Press {
                            sequence: event.serial,
                            start: GrabStartData {
                                focus: hit.map(|h| (h.surface.clone(), h.event_offset)),
                                button: event.button,
                                location: pointer.current_location(),
                            },
                            mapping: hit.map(|h| h.mapping),
                            epoch: self.scene.geometry_epoch(),
                        };
                        pointer.set_grab(self, grab, event.serial, Focus::Keep);
                        if let Some(hit) = &self.pointer_state.hit {
                            self.focus_input_target(hit.target.clone(), event.serial);
                        }
                    }
                    self.input_trigger = recipient
                        .as_ref()
                        .and_then(|surface| self.scene.owner(surface))
                        .map(|target| InputTrigger::new(event.serial, target));
                    self.pointer_state.buttons.push(HeldButton {
                        code: event.button,
                        serial: event.serial,
                        sequence: active.unwrap_or(event.serial),
                        recipient,
                    });
                    pointer.button(self, &event);
                } else {
                    let Some(button) = self.pointer_state.take_button(event.button) else {
                        return; // Consumed dismiss or already released on suspend.
                    };
                    if self.pointer_state.buttons.is_empty() {
                        self.check_pointer_drop();
                    }
                    self.release_button(&pointer, button, &event);
                }
                self.sync_pointer_drag();
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event, .. } => self.send_axis(axis_frame::<I>(&event, None)),
            _ => {}
        }
    }

    fn release_button(
        &mut self,
        pointer: &PointerHandle<Self>,
        button: HeldButton,
        event: &ButtonEvent,
    ) {
        // An explicit popup grab can transfer the release from a live parent
        // to its menu (owner events). A dead owner never transfers a press.
        let deliver = button.recipient.as_ref().is_some_and(|owner| {
            owner.alive()
                && pointer.current_focus().is_some_and(|focus| {
                    *owner == focus
                        || self.popup_grab.as_ref().is_some_and(|grab| {
                            let root = grab.keyboard_grab_start_data().focus.as_ref().unwrap();
                            crate::window::tree_root(owner).as_ref() == root
                                && crate::window::tree_root(&focus).as_ref() == root
                        })
                })
        });
        // Smithay updates pressed_buttons *before* invoking the grab. If the
        // original grab disappeared, intercept this one release rather than
        // letting DefaultGrab send it to a newly entered client. A live DnD
        // grab must always see the release, including the one ending a drop.
        if !deliver
            && !pointer
                .with_grab(|_, grab| {
                    grab.start_data()
                        .focus
                        .as_ref()
                        .is_none_or(|(s, _)| s.alive())
                })
                .unwrap_or(false)
        {
            let discard = ButtonGrab::Discard(GrabStartData {
                focus: None,
                button: event.button,
                location: pointer.current_location(),
            });
            pointer.set_grab(self, discard, event.serial, Focus::Keep);
        }
        self.pointer_state.suppress_release = !deliver;
        pointer.button(self, event);
        self.pointer_state.suppress_release = false;
    }

    pub(crate) fn suspend_input(&mut self) {
        self.input_trigger = None;
        self.cancel_pointer_drag();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let time = InputTime::from_millis(0);
        for code in keyboard.pressed_keys() {
            let serial = SERIAL_COUNTER.next_serial();
            keyboard.input(
                self,
                code,
                KeyState::Released,
                serial,
                time,
                |state, _, _| {
                    if state.consumed_keys.contains(&code) {
                        FilterResult::Intercept(())
                    } else {
                        FilterResult::Forward
                    }
                },
            );
        }

        self.consumed_keys.clear();
        let pointer = self.seat.get_pointer().expect("pointer device");
        while let Some(button) = self.pointer_state.buttons.pop() {
            let event = ButtonEvent {
                button: button.code,
                state: ButtonState::Released,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            };
            self.release_button(&pointer, button, &event);
        }
        self.sync_pointer_drag();
        pointer.frame(self);
    }

    fn process_keyboard_event<I>(&mut self, event: I::KeyboardKeyEvent)
    where
        I: InputBackend,
    {
        let code = event.key_code();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();
        let pressed = event.state() == KeyState::Pressed;
        let direct = self.direct_session();
        let mut filtered_press = false;
        let action = keyboard.input(
            self,
            code,
            event.state(),
            serial,
            time,
            |state, mods, key| {
                if let Some(index) = state.consumed_keys.iter().position(|key| *key == code) {
                    if !pressed {
                        state.consumed_keys.swap_remove(index);
                    }
                    return FilterResult::Intercept(None);
                }
                if !pressed {
                    return FilterResult::Forward;
                }
                filtered_press = true;
                state.input_trigger = None;
                // XKB may translate Ctrl+Alt+Fn to XF86Switch_VT_n, and
                // Shift changes the symbols for punctuation shortcuts.
                let Some(sym) = key.raw_latin_sym_or_raw_current_sym() else {
                    return FilterResult::Forward;
                };
                let raw = sym.raw();
                if direct && mods.ctrl && mods.alt {
                    match raw {
                        keysyms::KEY_F1..=keysyms::KEY_F12 => {
                            state.switch_vt((raw - keysyms::KEY_F1 + 1) as i32)
                        }
                        keysyms::KEY_BackSpace => state.loop_signal.stop(),
                        _ => return FilterResult::Forward,
                    }
                    state.consumed_keys.push(code);
                    return FilterResult::Intercept(None);
                }
                if state.scene.exclusive_layer().is_some()
                    || state
                        .popup_grab
                        .as_ref()
                        .is_some_and(|grab| !grab.has_ended())
                {
                    return FilterResult::Forward;
                }
                if let Some(action) = bindings::resolve(&state.keybinds, mods, raw) {
                    state.consumed_keys.push(code);
                    FilterResult::Intercept(Some(action))
                } else {
                    FilterResult::Forward
                }
            },
        );
        // A popup keyboard grab can change focus while forwarding this key.
        // Absorbed repeats never ran our filter; don't mint a serial for them.
        if filtered_press && action.is_none() {
            if let Some(keys) = &mut self.ime_keys
                && keyboard.with_grab(|_, g| {
                    g.is::<smithay::wayland::input_method::InputMethodKeyboardGrab>()
                }) == Some(true)
            {
                keys.sent(code);
            } else {
                self.input_trigger = keyboard
                    .current_focus()
                    .and_then(|surface| self.scene.owner(&surface))
                    .map(|target| InputTrigger::new(serial, target));
            }
        }
        if let Some(action) = action.flatten() {
            self.execute_action(action);
        }
    }
}

pub(crate) fn axis_frame<I: InputBackend>(
    event: &I::PointerAxisEvent,
    mut scale: Option<&mut ScrollScale>,
) -> AxisFrame {
    let source = event.source();
    let factor = scale.as_ref().map_or(1.0, |s| s.factor);
    let mut frame = AxisFrame::new(event.time()).source(source);
    for (index, axis) in [Axis::Horizontal, Axis::Vertical].into_iter().enumerate() {
        frame = frame.relative_direction(axis, event.relative_direction(axis));
        let steps = event.amount_v120(axis);
        if let Some(amount) = event.amount(axis).or_else(|| steps.map(|s| s / 8.0)) {
            frame = frame.value(axis, amount * factor);
            if source == AxisSource::Finger && amount == 0.0 {
                frame = frame.stop(axis);
            }
        }
        if let Some(amount) = steps {
            let ticks = scale
                .as_deref_mut()
                .map_or(amount as i32, |s| s.steps(index, amount));
            if ticks != 0 {
                frame = frame.v120(axis, ticks);
            }
        }
    }
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_orphan_does_not_hold_a_new_grab_or_renew_drag_authority() {
        let held = |code, serial: u32, sequence: u32| HeldButton {
            code,
            serial: serial.into(),
            sequence: sequence.into(),
            recipient: None,
        };
        let mut pointer = PointerState::default();
        pointer.buttons.push(held(1, 10, 10)); // Owner disappeared.
        pointer.buttons.push(held(2, 20, 20));
        pointer.buttons.push(held(3, 21, 20));
        assert!(pointer.holds_press(20.into()));
        pointer.take_button(2).unwrap();
        assert!(pointer.holds_sequence(20.into()));
        pointer.buttons.push(held(2, 22, 20));
        assert!(!pointer.holds_press(20.into()));
        pointer.take_button(3).unwrap();
        pointer.take_button(2).unwrap();
        assert!(!pointer.holds_sequence(20.into()));
        assert_eq!(pointer.take_button(1).unwrap().serial, 10.into());
        assert!(pointer.take_button(1).is_none());
    }

    #[test]
    fn fine_wheel_steps_accumulate_independently_across_axes() {
        let mut wheel = ScrollScale {
            factor: 0.25,
            remainder: [0.0; 2],
        };
        assert_eq!(wheel.steps(0, 1.0), 0);
        assert_eq!(wheel.steps(1, -1.0), 0);
        assert_eq!((0..3).map(|_| wheel.steps(0, 1.0)).sum::<i32>(), 1);
        assert_eq!(wheel.steps(1, -3.0), -1);
    }

    #[test]
    fn pointer_stays_on_screen_after_switching_to_a_smaller_output() {
        let bounds = (800, 600).into();
        assert_eq!(
            clamp_pointer((1919., 1079.).into(), bounds, 1.),
            (799., 599.).into()
        );
        assert_eq!(
            clamp_pointer((-3., 600.).into(), bounds, 1.),
            (0., 599.).into()
        );
        assert_eq!(
            clamp_pointer((23.5, 82.25).into(), bounds, 1.),
            (23.5, 82.25).into()
        );
        for scale in [0.5, 1.25, 2.] {
            let p = clamp_pointer((4000., 4000.).into(), (1920, 1080).into(), scale);
            assert_eq!(
                p.to_physical_precise_round::<_, i32>(scale),
                (1919, 1079).into()
            );
        }
    }
}
