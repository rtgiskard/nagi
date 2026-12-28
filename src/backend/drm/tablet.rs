mod protocol;

use smithay::{
    backend::{
        input::{
            ButtonState, Event, TabletToolCapabilities as Caps, TabletToolDescriptor,
            TabletToolEvent, TabletToolTipState,
        },
        libinput::LibinputInputBackend as Libinput,
    },
    input::{pointer::CursorImageStatus, tablet::TabletDescriptor},
    reexports::{
        input::{
            Device,
            event::tablet_tool::{self, TabletTool},
        },
        wayland_protocols::wp::tablet::zv2::server::{
            zwp_tablet_tool_v2::ZwpTabletToolV2, zwp_tablet_v2::ZwpTabletV2,
        },
        wayland_server::{Client, Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Point, SERIAL_COUNTER},
};

use super::cursor::Cursor;
use protocol::Subscription;
pub(super) use protocol::register;

#[derive(Default)]
pub(super) struct Tablets {
    seats: Vec<Subscription>,
    devices: Vec<(Device, Tablet)>,
    tools: Vec<Tool>,
}

struct Tablet {
    descriptor: TabletDescriptor,
    instances: Vec<(ObjectId, ZwpTabletV2)>,
}

struct Tool {
    // Retain the actual libinput tool: it tracks a unique pen across tablets,
    // but gives each tablet its own tools when serial numbers are unavailable.
    handle: TabletTool,
    device: Device,
    descriptor: TabletToolDescriptor,
    instances: Vec<Instance>,
    pen: Option<Pen>,
}

struct Instance {
    seat: ObjectId,
    resource: ZwpTabletToolV2,
    entered: Option<u32>,
}

pub(super) struct Pen {
    pub cursor: Cursor,
    pub position: Point<f64, Logical>,
    cursor_owner: Option<ObjectId>,
    focus: Option<(WlSurface, Client)>,
    contact: Contact,
}

#[derive(Default)]
struct Contact {
    down: bool,
    buttons: Vec<u32>,
}

#[derive(Clone, Copy)]
pub(super) enum Change {
    Motion,
    Tip(TabletToolTipState),
    Button(u32, ButtonState),
}

pub(super) struct Motion {
    pub position: Point<f64, Logical>,
    pub target: Option<(WlSurface, Point<f64, Logical>)>,
    pub change: Change,
    pub time: u32,
}

impl Tablets {
    pub fn add(&mut self, device: Device) {
        let mut tablet = Tablet {
            descriptor: TabletDescriptor::from(&device),
            instances: Vec::new(),
        };
        for seat in &self.seats {
            seat.add_tablet(&mut tablet);
        }
        self.devices.push((device, tablet));
    }

    pub fn remove(&mut self, device: &Device) {
        let Some(i) = self.devices.iter().position(|(d, _)| d == device) else {
            return;
        };
        let (_, tablet) = self.devices.swap_remove(i);
        self.tools.retain_mut(|tool| {
            if &tool.device != device {
                return true;
            }
            tool.leave(0);
            for instance in &tool.instances {
                instance.resource.removed();
            }
            false
        });
        tablet.removed();
    }

    pub fn cancel(&mut self) {
        for tool in &mut self.tools {
            tool.leave(0);
        }
    }

    pub fn leave(
        &mut self,
        event: &(impl TabletToolEvent<Libinput> + tablet_tool::TabletToolEventTrait),
    ) {
        let handle = tablet_tool::TabletToolEventTrait::tool(event);
        if let Some(tool) = self
            .tools
            .iter_mut()
            .find(|tool| tool.handle == handle && tool.device == event.device())
        {
            tool.leave(Event::time(event).millis());
        }
    }

    pub fn motion(
        &mut self,
        event: &(impl TabletToolEvent<Libinput> + tablet_tool::TabletToolEventTrait),
        cursor: &Cursor,
        motion: Motion,
    ) {
        let device = event.device();
        let Some((_, tablet)) = self.devices.iter().find(|(d, _)| *d == device) else {
            return;
        };
        let handle = tablet_tool::TabletToolEventTrait::tool(event);
        if let Some(i) = self.tools.iter().rposition(|tool| tool.handle == handle) {
            // Only cursor presentation follows the most recently used tool.
            self.tools[i..].rotate_left(1);
        } else {
            let mut tool = Tool {
                handle,
                device: device.clone(),
                descriptor: TabletToolEvent::tool(event),
                instances: Vec::new(),
                pen: None,
            };
            for seat in &self.seats {
                seat.add_tool(&mut tool);
            }
            self.tools.push(tool);
        }
        let tool = self.tools.last_mut().unwrap();
        if tool.device != device {
            tool.leave(motion.time);
            tool.device = device;
        }
        let pen = tool.pen.get_or_insert_with(|| Pen {
            cursor: cursor.for_tool(),
            position: motion.position,
            cursor_owner: None,
            focus: None,
            contact: Contact::default(),
        });
        pen.position = motion.position;
        if pen.focus.as_ref().map(|(s, _)| s) != motion.target.as_ref().map(|(s, _)| s) {
            pen.unfocus(&mut tool.instances, motion.time);
        }
        // Physical contact belongs to the pen, not to the surface. Replay it
        // on every new proximity_in, even after crossing empty desktop space.
        let change = pen.contact.update(motion.change);
        let Some((surface, location)) = motion.target else {
            return;
        };
        let (focus, client) = match &pen.focus {
            Some(focus) => focus,
            None => {
                let Some(client) = surface.client() else {
                    return;
                };
                pen.focus.insert((surface, client))
            }
        };
        let mut scaled = None;
        for instance in &mut tool.instances {
            let resource = &instance.resource;
            let entering = instance.entered.is_none();
            if entering {
                if !resource.id().same_client_as(&focus.id()) {
                    continue;
                }
                let Some((_, tablet)) = tablet
                    .instances
                    .iter()
                    .find(|(seat, _)| *seat == instance.seat)
                else {
                    continue;
                };
                let serial = SERIAL_COUNTER.next_serial().into();
                resource.proximity_in(serial, tablet, focus);
                instance.entered = Some(serial);
            }
            let location = scaled.get_or_insert_with(|| {
                location.upscale(crate::protocol::client_compositor_state(client).client_scale())
            });
            resource.motion(location.x, location.y);
            send_axes(resource, event, tool.descriptor.capabilities, entering);
            if entering {
                pen.contact.send(resource, true);
            } else {
                change.send(resource);
            }
            resource.frame(motion.time);
        }
    }

    pub fn pen(&self) -> Option<&Pen> {
        self.tools.iter().rev().find_map(|tool| tool.pen.as_ref())
    }

    pub fn surface_destroyed(&mut self, surface: &WlSurface) -> bool {
        let mut visible = true;
        let mut changed = false;
        for tool in self.tools.iter_mut().rev() {
            let Some(pen) = &mut tool.pen else { continue };
            if pen.focus.as_ref().is_some_and(|(s, _)| s == surface) {
                changed |= visible && pen.cursor_owner.is_some();
                pen.unfocus(&mut tool.instances, 0);
            } else if matches!(&pen.cursor.image, CursorImageStatus::Surface(s) if s == surface) {
                changed |= visible;
                pen.reset_cursor();
            }
            visible = false;
        }
        changed
    }
}

#[test]
fn hidden_pen_masks_pointer_and_movement_until_visibility_changes() {
    let mut pointer = Cursor::new();
    let mut pen = Pen {
        cursor: pointer.for_tool(),
        position: (1., 2.).into(),
        cursor_owner: None,
        focus: None,
        contact: Contact::default(),
    };
    let shown = pointer.presentation(Some(&pen));
    pen.position.x += 1.;
    assert!(shown != pointer.presentation(Some(&pen)));
    pen.cursor.image = CursorImageStatus::Hidden;
    let hidden = pointer.presentation(Some(&pen));
    assert!(hidden != shown);
    pen.position.y += 1.;
    assert!(hidden == pointer.presentation(Some(&pen)));
    assert!(hidden != pointer.presentation(None));
    pointer.image = CursorImageStatus::Hidden;
    assert!(hidden == pointer.presentation(None));
}

impl Tablet {
    fn removed(self) {
        for (_, instance) in self.instances {
            instance.removed();
        }
    }
}

impl Tool {
    fn leave(&mut self, time: u32) {
        if let Some(mut pen) = self.pen.take() {
            pen.unfocus(&mut self.instances, time);
        }
    }
}

impl Pen {
    fn reset_cursor(&mut self) {
        self.cursor.image = CursorImageStatus::default_named();
        self.cursor_owner = None;
    }

    fn unfocus(&mut self, instances: &mut [Instance], time: u32) {
        self.focus = None;
        self.reset_cursor();
        for instance in instances {
            if instance.entered.take().is_some() {
                self.contact.send(&instance.resource, false);
                instance.resource.proximity_out();
                instance.resource.frame(time);
            }
        }
    }
}

impl Contact {
    fn update(&mut self, change: Change) -> Change {
        match change {
            Change::Motion => (),
            Change::Tip(state) => {
                let down = state == TabletToolTipState::Down;
                if self.down == down {
                    return Change::Motion;
                }
                self.down = down;
            }
            Change::Button(button, ButtonState::Pressed) => self.buttons.push(button),
            Change::Button(button, ButtonState::Released) => {
                let Some(i) = self.buttons.iter().position(|&b| b == button) else {
                    return Change::Motion;
                };
                self.buttons.swap_remove(i);
            }
        }
        change
    }

    fn send(&self, resource: &ZwpTabletToolV2, entering: bool) {
        if self.down {
            Change::Tip(if entering {
                TabletToolTipState::Down
            } else {
                TabletToolTipState::Up
            })
            .send(resource);
        }
        for &button in &self.buttons {
            Change::Button(
                button,
                if entering {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
            )
            .send(resource);
        }
    }
}

impl Change {
    fn send(self, resource: &ZwpTabletToolV2) {
        match self {
            Self::Motion => (),
            Self::Tip(TabletToolTipState::Down) => {
                resource.down(SERIAL_COUNTER.next_serial().into())
            }
            Self::Tip(TabletToolTipState::Up) => resource.up(),
            Self::Button(button, state) => {
                resource.button(SERIAL_COUNTER.next_serial().into(), button, state.into())
            }
        }
    }
}

fn send_axes(
    resource: &ZwpTabletToolV2,
    event: &impl TabletToolEvent<Libinput>,
    caps: Caps,
    entering: bool,
) {
    if caps.contains(Caps::PRESSURE) && (entering || event.pressure_has_changed()) {
        resource.pressure((event.pressure() * 65535.).round() as u32);
    }
    if caps.contains(Caps::DISTANCE) && (entering || event.distance_has_changed()) {
        resource.distance((event.distance() * 65535.).round() as u32);
    }
    if caps.contains(Caps::TILT) && (entering || event.tilt_has_changed()) {
        let (x, y) = event.tilt();
        resource.tilt(x, y);
    }
    if caps.contains(Caps::ROTATION) && (entering || event.rotation_has_changed()) {
        resource.rotation(event.rotation());
    }
    if caps.contains(Caps::SLIDER) && (entering || event.slider_has_changed()) {
        resource.slider((event.slider_position() * 65535.).round() as i32);
    }
    if caps.contains(Caps::WHEEL) && event.wheel_has_changed() {
        resource.wheel(event.wheel_delta(), event.wheel_delta_discrete());
    }
}
