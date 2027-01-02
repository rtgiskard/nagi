mod bindings;
mod focus;
mod ime;
mod interactive;
mod keybinds;
mod lock;
mod overview;
mod press;
mod touch;

pub(crate) use ime::ImeKeys;
pub(crate) use keybinds::{Binding, BindingAction, Chord, Key, Keybinds};
pub(crate) use press::ButtonGrab;
use smithay::{
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event, InputBackend, InputEvent,
        InputTime, KeyState, KeyboardKeyEvent, Keycode, PointerAxisEvent, PointerButtonEvent,
        PointerMotionEvent,
    },
    input::{
        keyboard::{FilterResult, KeyboardSource, ModifiersState, keysyms},
        pointer::{
            AxisFrame, ButtonEvent, Focus, GrabStartData, MotionEvent, PointerHandle,
            RelativeMotionEvent,
        },
    },
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{IsAlive, Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Serial, Size},
};
pub(crate) use touch::Contacts;

use crate::{
    backend::Backend,
    operation::Operation,
    scene::{Hit, Target},
    state::Nagi,
};
use std::time::{Duration, Instant};

pub(crate) struct KeyRepeat {
    code: Keycode,
    mods: ModifiersState,
    token: RegistrationToken,
}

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
    overview: overview::Controls,
    hit: Option<Hit>,
    host_position: Option<Point<f64, Logical>>,
    pointer_initialized: bool,
    refresh: Refresh,
    absolute_dirty: bool,
    buttons: Vec<HeldButton>,
    scroll: ScrollScale,
    window_drag: Option<crate::layout::Drag>,
    // Only consulted inside the synchronous PointerHandle::button callback.
    suppress_release: bool,
}

impl PointerState {
    pub(crate) fn initialize_at_center(
        &mut self,
        pointer: &PointerHandle<Nagi>,
        size: Size<i32, Physical>,
        scale: f64,
    ) {
        if self.pointer_initialized {
            return;
        }
        let center = size.to_f64().to_logical(scale).to_point().downscale(2.);
        pointer.set_location(center);
        self.pointer_initialized = true;
    }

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
    remainder: [f64; 2],
    wheel: Option<(Chord, u32)>,
}

impl Default for ScrollScale {
    fn default() -> Self {
        Self::new(1.)
    }
}

impl ScrollScale {
    pub fn new(factor: f64) -> Self {
        Self {
            factor,
            remainder: [0.; 2],
            wheel: None,
        }
    }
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

    pub(crate) fn recheck_pointer(&mut self) {
        // A geometry change must not downgrade a pending grab transition.
        if self.pointer_state.refresh == Refresh::Current {
            self.pointer_state.refresh = Refresh::HitTest;
        }
    }

    pub fn invalidate_pointer(&mut self) {
        self.recheck_pointer();
        self.pointer_state.absolute_dirty = true;
        self.touch_drag_dirty = self.touch_drag().is_some();
    }

    pub(crate) fn refresh_input_targets(&mut self) {
        if !self.session_lock_active() {
            self.refresh_pointer();
            if std::mem::take(&mut self.pointer_state.absolute_dirty) {
                self.refresh_tablets();
                self.refresh_touch_contacts();
            }
            self.refresh_touch_drag();
        }
        // The lock client can install and animate its own cursor.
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
        if self.session_lock_active() {
            return;
        }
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
        if self.session_lock_active() {
            return;
        }
        let pointer = self.seat.get_pointer().expect("pointer device");
        if self.pointer_state.refresh != Refresh::Current
            && (self.client_input.constrained() || self.pending_constraint(&pointer))
        {
            self.refresh_pointer();
        }
        let current = pointer.current_location();
        if let Some(target) = self.client_input.locked_target(current) {
            if let Some(relative) = relative {
                pointer.relative_motion(self, Some(target), &relative);
                pointer.frame(self);
            }
            return;
        }
        let location = if let Some(bounds) = self.scene.bounds() {
            let p = position(current, bounds);
            if self.direct_session() {
                self.direct_pointer_position(&pointer, p, relative.is_some())
            } else {
                p
            }
        } else {
            current
        };
        let location = self.confine_pointer(&pointer, current, location);
        if self.scene.overview.open() {
            self.overview_motion(location);
        }
        self.dispatch_pointer(&pointer, location, Some(time), relative);
        if location != current
            && let Some(Backend::Drm(direct)) = &mut self.backend
        {
            direct.cursor_moved(self.scene.layout.active_output());
        }
    }

    fn direct_pointer_position(
        &mut self,
        pointer: &PointerHandle<Self>,
        position: Point<f64, Logical>,
        relative: bool,
    ) -> Point<f64, Logical> {
        if relative
            && !self.client_input.constrained()
            && !pointer.is_grabbed()
            && self.drag.is_none()
            && !self.scene.overview.open()
            && !self.shortcuts_blocked()
        {
            let (output, destination) = self.scene.pointer_destination(position);
            if output.is_none_or(|id| self.switch_output(&id)) {
                return destination;
            }
        }
        clamp_pointer(
            position,
            self.scene.physical_size().unwrap(),
            self.scene.scale(),
        )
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
        let hit = if pressed && time.is_some() && !self.pending_constraint(pointer) {
            None
        } else {
            self.scene.hit(location)
        };
        let refresh = std::mem::replace(&mut self.pointer_state.refresh, Refresh::Current);
        if time.is_none() && self.retain_lock(pointer, hit.as_ref(), location) {
            self.pointer_state.hit = hit;
            return;
        }
        if time.is_none()
            && !pressed
            && refresh != Refresh::Reroute
            && hit == self.pointer_state.hit
            && pointer.current_focus().as_ref() == hit.as_ref().map(|h| &h.surface)
        {
            if let Some(hit) = &hit {
                self.activate_constraint(pointer, hit, location);
            }
            return;
        }
        let target = hit
            .as_ref()
            .filter(|_| !pressed)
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
        if let Some(hit) = &hit {
            self.activate_constraint(pointer, hit, location);
        }
        self.pointer_state.hit = if pressed { None } else { hit };
    }

    pub(crate) fn pointer_relative(&mut self, event: RelativeMotionEvent) {
        let delta = event.delta;
        self.pointer_motion(event.time, Some(event), |current, _| current + delta);
    }

    pub(crate) fn pointer_absolute(&mut self, time: InputTime, position: Point<f64, Logical>) {
        self.pointer_motion(time, None, |_, _| position);
    }

    fn shortcuts_blocked(&self) -> bool {
        self.scene.exclusive_layer().is_some()
            || self
                .popup_grab
                .as_ref()
                .is_some_and(|grab| !grab.has_ended())
    }

    pub(crate) fn cancel_key_repeat(&mut self) {
        if let Some(repeat) = self.key_repeat.take() {
            self.events.remove(repeat.token);
        }
    }

    fn start_key_repeat(&mut self, code: Keycode, mods: ModifiersState, binding: Binding) {
        let (rate, delay) = self.seat.get_keyboard().unwrap().repeat_info();
        if rate == 0 || self.shortcuts_blocked() || self.client_input.inhibited() {
            return;
        }
        let period = Duration::from_secs_f64(1. / f64::from(rate));
        let first = self.keybinds.repeat_at(
            &binding,
            Instant::now() + Duration::from_millis(delay as u64),
        );
        let timer = Timer::from_deadline(first);
        let result = self.events.insert_source(timer, move |_, _, state| {
            // Never replay missed ticks after the event loop has been busy.
            state.trigger(&binding);
            TimeoutAction::ToInstant(state.keybinds.repeat_at(&binding, Instant::now() + period))
        });
        match result {
            Ok(token) => self.key_repeat = Some(KeyRepeat { code, mods, token }),
            Err(err) => self.fail(err.into()),
        }
    }

    fn trigger(&mut self, binding: &Binding) {
        if self.keybinds.admit(binding, Instant::now) {
            match &binding.action {
                BindingAction::Operation(operation) => {
                    self.execute_operation(operation);
                }
                BindingAction::Spawn(program) => {
                    if self.stopping || self.session_lock_active() {
                        return;
                    }
                    let mut command = self.keybinds.command(*program);
                    if let Err(error) = self.launch_application(&mut command) {
                        eprintln!("nagi: launching {:?}: {error}", command.get_program());
                    }
                }
            }
        }
    }

    pub(crate) fn wheel_binding<I: InputBackend>(
        &self,
        event: &I::PointerAxisEvent,
    ) -> Option<(Chord, Binding)> {
        if !self.keybinds.has_wheel || event.source() != AxisSource::Wheel {
            return None;
        }
        let ticks = event.amount_v120(Axis::Vertical)?;
        if ticks == 0. {
            return None;
        }
        let mods = self.seat.get_keyboard().unwrap().modifier_state();
        self.keybinds
            .wheel(&mods, ticks > 0.)
            .filter(|(_, binding)| {
                !(self.shortcuts_blocked() || self.seat.get_pointer().unwrap().is_grabbed())
                    || self.opens_overview(binding)
            })
    }

    fn opens_overview(&self, binding: &Binding) -> bool {
        let BindingAction::Operation(Operation::SetOverview(state)) = binding.action else {
            return false;
        };
        state.enabled() != Some(false) && self.can_open_overview()
    }

    fn overview_pointer_free(&self, pointer: &PointerHandle<Self>) -> bool {
        self.pointer_state.buttons.is_empty()
            && self.drag.is_none()
            && self.popup_grab.is_none()
            && !pointer.is_grabbed()
    }

    pub(crate) fn send_axis(
        &mut self,
        scroll: Scroll,
        device: Option<smithay::reexports::input::Device>,
    ) {
        if self.session_lock_active() {
            return;
        }
        if let Some(frame) = scroll.frame {
            self.refresh_pointer();
            let pointer = self.seat.get_pointer().expect("pointer device");
            if self.scene.overview.open()
                && self.pointer_state.hit.is_none()
                && self.overview_pointer_free(&pointer)
            {
                self.overview_axis(frame, device);
            } else {
                self.pointer_state.overview.scroll = None;
                pointer.axis(self, frame);
                pointer.frame(self);
            }
        } else {
            self.pointer_state.overview.scroll = None;
        }
        // An intercepted vertical detent can share a frame with horizontal motion.
        if let Some(binding) = scroll.binding {
            self.input_trigger = None;
            self.trigger(&binding);
        }
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        if !self.direct_session() {
            self.idle_activity();
        }
        if self.session_lock_active() {
            self.lock_input(event);
            return;
        }
        match event {
            InputEvent::Keyboard { event, .. } => {
                self.process_keyboard_event(event.key_code(), event.state(), event.time());
            }
            InputEvent::PointerMotion { event, .. } => {
                self.pointer_relative(RelativeMotionEvent {
                    delta: event.delta(),
                    delta_unaccel: event.delta_unaccel(),
                    time: event.time(),
                });
            }
            InputEvent::PointerMotionAbsolute { event, .. } => {
                let Some(bounds) = self.scene.bounds() else {
                    return;
                };
                let position = event.position_transformed(bounds.size) + bounds.loc.to_f64();
                // Winit only reports host positions. Never derive deltas from
                // the virtual pointer, which may be clipped, locked or warped.
                let relative = if self.direct_session() {
                    None
                } else {
                    self.pointer_state
                        .host_position
                        .replace(position)
                        .map(|previous| {
                            let delta = position - previous;
                            RelativeMotionEvent {
                                delta,
                                delta_unaccel: delta,
                                time: event.time(),
                            }
                        })
                };
                self.pointer_motion(event.time(), relative, |_, _| position);
            }
            InputEvent::PointerButton { event, .. } => {
                self.pointer_button(event.button_code(), event.state(), event.time());
            }
            InputEvent::PointerAxis { event, .. } => {
                let binding = self.wheel_binding::<I>(&event);
                let scroll = axis_frame::<I>(&event, &mut self.pointer_state.scroll, binding);
                self.send_axis(scroll, None);
            }
            _ => {}
        }
    }

    pub(crate) fn pointer_button(&mut self, button: u32, state: ButtonState, time: InputTime) {
        self.refresh_pointer();
        let pointer = self.seat.get_pointer().expect("pointer device");
        let event = ButtonEvent {
            button,
            state,
            serial: SERIAL_COUNTER.next_serial(),
            time,
        };
        if event.state == ButtonState::Pressed {
            self.input_trigger = None;
            self.settle_overview_swipe();
        }
        if self.scene.overview.open()
            && self.overview_pointer_free(&pointer)
            && (self.pointer_state.hit.is_none() || self.pointer_state.overview.pressed())
        {
            self.overview_button(&event, pointer.current_location());
            return;
        }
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

    pub(crate) fn take_over_pointer_drag(&mut self, pointer: &PointerHandle<Self>, serial: Serial) {
        // Smithay ends a drop when the seat's pressed set is empty. Retire
        // earlier chords under the current implicit grab, before replacing it.
        for i in (0..self.pointer_state.buttons.len()).rev() {
            let held = &mut self.pointer_state.buttons[i];
            held.recipient = None;
            if held.sequence != serial {
                let button = self.pointer_state.buttons.swap_remove(i);
                let event = ButtonEvent {
                    button: button.code,
                    state: ButtonState::Released,
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::now(),
                };
                self.release_button(pointer, button, &event);
            }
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
                            let owner = crate::window::tree_root(owner);
                            owner == crate::window::tree_root(&focus)
                                && (owner.as_ref() == root
                                    || self.scene.input_popup_parent(&owner).is_some_and(
                                        |parent| Some(parent) == grab.current_grab().as_ref(),
                                    ))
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

    pub(crate) fn block_input(&mut self) {
        let serial = SERIAL_COUNTER.next_serial();
        self.refresh_keyboard_root(serial);
        // A panel menu can own a grab even when there was no keyboard root.
        self.release_popup(serial);
        self.restore_keyboard_root(serial);
        self.cancel_window_drag();
        if self.direct_session() {
            self.cancel_absolute_input();
        } else {
            self.cancel_touch();
        }
        self.clear_input();
        self.pointer_state.hit = None;
        let pointer = self.seat.get_pointer().expect("pointer device");
        let time = InputTime::now();
        if pointer.is_grabbed() {
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location: pointer.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    pub(crate) fn suspend_input(&mut self) {
        self.clear_input();
        if let Some(keys) = &mut self.ime_keys {
            keys.suspended = true;
            if !self.session_lock_active() {
                let serial = SERIAL_COUNTER.next_serial();
                // A live popup grab rejects focus changes away from the menu.
                // Dismissal restores the root, now None because we suspended.
                if self.popup_grab.is_some() {
                    self.release_popup(serial);
                } else {
                    self.restore_keyboard_root(serial);
                }
            }
        }
    }

    fn ime_suspended(&self) -> bool {
        self.ime_keys.as_ref().is_some_and(|keys| keys.suspended)
    }

    pub(crate) fn resume_input(&mut self) {
        if let Some(keys) = &mut self.ime_keys
            && std::mem::take(&mut keys.suspended)
            && !self.session_lock_active()
        {
            self.restore_keyboard_root(SERIAL_COUNTER.next_serial());
            self.sync_ime_modifiers();
        }
    }

    pub(crate) fn sync_ime_modifiers(&self) {
        if self.ime_keys.is_some() && !self.ime_suspended() && !self.session_lock_active() {
            self.seat
                .get_keyboard()
                .expect("keyboard device")
                .sync_input_method_modifiers();
        }
    }

    fn clear_input(&mut self) {
        self.cancel_window_drag();
        self.cancel_key_repeat();
        self.overview_swipe_end(true, 0);
        self.cancel_overview_input();
        self.input_trigger = None;
        self.pointer_state.scroll = ScrollScale::default();
        self.pointer_state.host_position = None;
        self.cancel_pointer_drag();
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let time = InputTime::from_millis(0);
        for code in keyboard.pressed_keys() {
            // On lock request, desktop focus can still be pending removal.
            // Its holds must follow the same filter and grab as their presses.
            if self.session_lock.confirmed() {
                self.lock_key(code, KeyState::Released, time);
                continue;
            }
            self.process_keyboard_event(code, KeyState::Released, time);
        }
        self.suspend_ime_keys();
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

    pub(crate) fn process_keyboard_event(
        &mut self,
        code: Keycode,
        key_state: KeyState,
        time: InputTime,
    ) {
        let keyboard = self.seat.get_keyboard().expect("keyboard device");
        let pressed = key_state == KeyState::Pressed;
        // Finish the previous editor press before Smithay adds the new one
        // to wl_keyboard.enter. A late IME release must not clear that set.
        if pressed
            && self
                .ime_keys
                .as_mut()
                .is_some_and(|keys| keys.take_pending_release(code))
        {
            keyboard.input_forward_bypassing_grab(
                self,
                code,
                KeyState::Released,
                SERIAL_COUNTER.next_serial(),
                time,
                false,
            );
        }
        let serial = SERIAL_COUNTER.next_serial();
        let direct = self.direct_session();
        let mut overview_key = None;
        let source = KeyboardSource::MAIN;
        let action = keyboard.input_intercept(source, self, code, key_state, |state, mods, key| {
            // Smithay calls the filter only for actual key transitions.
            if state
                .key_repeat
                .as_ref()
                .is_some_and(|held| pressed || held.code == code || held.mods != *mods)
            {
                state.cancel_key_repeat();
            }
            if let Some(index) = state.consumed_keys.iter().position(|key| *key == code) {
                if !pressed {
                    state.consumed_keys.swap_remove(index);
                }
                return FilterResult::Intercept(None);
            }
            if !pressed {
                return FilterResult::Forward;
            }
            state.input_trigger = None;
            // XKB may translate Ctrl+Alt+Fn to XF86Switch_VT_n, and
            // Shift changes the symbols for punctuation shortcuts.
            let Some(sym) = key.raw_latin_sym_or_raw_current_sym() else {
                return FilterResult::Forward;
            };
            let raw = sym.raw();
            if direct && mods.ctrl && mods.alt && reserved_key(raw) {
                state.switch_vt((raw - keysyms::KEY_F1 + 1) as i32);
                state.consumed_keys.push(code);
                return FilterResult::Intercept(None);
            }
            if raw == keysyms::KEY_Escape
                && state.popup_grab.is_none()
                && mods.logo
                && !(mods.ctrl
                    || mods.alt
                    || mods.shift
                    || mods.iso_level3_shift
                    || mods.iso_level5_shift)
                && state.release_client_input()
            {
                state.consumed_keys.push(code);
                return FilterResult::Intercept(None);
            }
            if state.client_input.inhibited() {
                return FilterResult::Forward;
            }
            let binding = bindings::resolve(&state.keybinds, mods, raw);
            if state.shortcuts_blocked()
                && !binding.as_ref().is_some_and(|b| state.opens_overview(b))
            {
                return FilterResult::Forward;
            }
            if let Some(binding) = binding {
                state.consumed_keys.push(code);
                FilterResult::Intercept(Some((binding, *mods)))
            } else if state.scene.overview.open() && state.keyboard_root.is_none() {
                let sym = key.modified_sym();
                if sym.is_modifier_key() {
                    // Include held modifiers in enter and forward their releases.
                    return FilterResult::Forward;
                }
                let launcher = || state.scene.overview_launchers().next();
                if !(mods.logo || mods.alt || mods.ctrl)
                    && sym.key_char().is_some_and(|ch| !ch.is_control())
                    && let Some(root) = launcher()
                {
                    // Smithay updates XKB before this filter, but only adds
                    // forwarded keys to enter afterwards. Focus now so the
                    // initial press arrives once, as a real key event.
                    state.scene.overview.launcher = Some(root.clone());
                    state.refresh_keyboard_root(serial);
                    return FilterResult::Forward;
                }
                if !(mods.logo
                    || mods.shift
                    || mods.alt
                    || mods.ctrl
                    || mods.iso_level3_shift
                    || mods.iso_level5_shift)
                {
                    overview_key = Some(raw);
                }
                state.consumed_keys.push(code);
                FilterResult::Intercept(None)
            } else {
                FilterResult::Forward
            }
        });
        if let Some(raw) = overview_key {
            self.overview_key(raw);
            return;
        }
        let Some((result, changed)) = action else {
            return;
        };
        if let FilterResult::Forward = result {
            self.forward_physical(&keyboard, code, key_state, serial, time, changed);
        } else if let FilterResult::Intercept(Some((binding, mods))) = result {
            self.trigger(&binding);
            if binding.repeat {
                self.start_key_repeat(code, mods, binding);
            }
        }
    }
}

pub(crate) struct Scroll {
    frame: Option<AxisFrame>,
    binding: Option<Binding>,
}

// Accumulate physical detents, not the scroll distance scaled for clients.
// A single backend frame can trigger at most one action.
fn detent(pending: &mut Option<(Chord, u32)>, chord: Chord, ticks: f64) -> bool {
    let previous = pending
        .filter(|(key, _)| *key == chord)
        .map_or(0, |(_, ticks)| ticks);
    // Winit represents integer v120 steps as fractional f32 lines.
    let total = previous.saturating_add(ticks.abs().round() as u32);
    *pending = Some((chord, total % 120));
    total >= 120
}

pub(crate) fn axis_frame<I: InputBackend>(
    event: &I::PointerAxisEvent,
    scale: &mut ScrollScale,
    mut shortcut: Option<(Chord, Binding)>,
) -> Scroll {
    let intercepted = shortcut.is_some();
    let source = event.source();
    let factor = scale.factor;
    let mut frame = AxisFrame::new(event.time()).source(source);
    let mut binding = None;
    for (index, axis) in [Axis::Horizontal, Axis::Vertical].into_iter().enumerate() {
        frame = frame.relative_direction(axis, event.relative_direction(axis));
        let steps = event.amount_v120(axis);
        if axis == Axis::Vertical && source == AxisSource::Wheel {
            if let Some((chord, action)) = shortcut.take() {
                if detent(&mut scale.wheel, chord, steps.unwrap()) {
                    binding = Some(action);
                }
                continue;
            }
            if steps.is_some_and(|ticks| ticks != 0.) {
                scale.wheel = None;
            }
        }
        if let Some(amount) = event.amount(axis).or_else(|| steps.map(|s| s / 8.0)) {
            frame = frame.value(axis, amount * factor);
            if source == AxisSource::Finger && amount == 0.0 {
                frame = frame.stop(axis);
            }
        }
        if let Some(amount) = steps {
            let ticks = scale.steps(index, amount);
            if ticks != 0 {
                frame = frame.v120(axis, ticks);
            }
        }
    }
    let forward = !intercepted || frame.axis.0 != 0. || frame.v120.is_some();
    Scroll {
        frame: forward.then_some(frame),
        binding,
    }
}

fn reserved_key(raw: u32) -> bool {
    matches!(raw, keysyms::KEY_F1..=keysyms::KEY_F12)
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
    fn direct_session_only_reserves_vts_with_ctrl_alt() {
        use smithay::input::keyboard::keysyms::*;
        for key in [KEY_F1, KEY_F12] {
            assert!(super::reserved_key(key));
        }
        for key in [KEY_BackSpace, KEY_Return, KEY_F13, KEY_t] {
            assert!(!super::reserved_key(key));
        }
    }

    #[test]
    fn horizontal_motion_does_not_swallow_a_vertical_overview_shortcut() {
        crate::overview::tests::with_output(|state| {
            assert!(state.set_overview(Some(true)));
            let frame = AxisFrame::new(InputTime::from_millis(0))
                .source(AxisSource::Wheel)
                .v120(Axis::Horizontal, 20);
            state.send_axis(
                Scroll {
                    frame: Some(frame),
                    binding: Some(Binding::once(crate::operation::Operation::SetOverview(
                        crate::operation::DesiredState::Off,
                    ))),
                },
                None,
            );
            assert!(!state.scene.overview.open());
        });
    }

    #[test]
    fn partial_notches_do_not_cross_devices_or_modifier_chords() {
        let mut mods = smithay::input::keyboard::ModifiersState {
            logo: true,
            ..Default::default()
        };
        let column = Chord::wheel(&mods, true);
        mods.ctrl = true;
        let workspace = Chord::wheel(&mods, true);
        let (mut a, mut b) = (None, None);
        assert!(!detent(&mut a, column, 80.));
        assert!(!detent(&mut b, column, 40.));
        assert!(!detent(&mut a, workspace, 80.));
        assert!(detent(&mut a, workspace, 50.));
        assert!(!detent(&mut a, workspace, 100.));
        assert!(detent(&mut a, workspace, 10.));
        assert!(detent(&mut b, column, 80.));
    }

    #[test]
    fn fine_wheel_steps_accumulate_independently_across_axes() {
        let mut wheel = ScrollScale::new(0.25);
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
