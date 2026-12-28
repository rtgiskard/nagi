#[cfg(test)]
mod tests;

use smithay::{
    backend::input::TabletToolDescriptor,
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    reexports::{
        wayland_protocols::wp::tablet::zv2::server::{
            zwp_tablet_manager_v2::{self, ZwpTabletManagerV2},
            zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
            zwp_tablet_tool_v2::{self, Capability, ZwpTabletToolV2},
            zwp_tablet_v2::{self, ZwpTabletV2},
        },
        wayland_server::{
            Client, DataInit, DisplayHandle, New, Resource,
            backend::{ClientId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Point, user_data::UserDataMap},
    wayland::{
        Dispatch2, GlobalDispatch2,
        compositor::{self, SurfaceAttributes, with_states},
    },
};

use super::{Caps, Instance, Tablet, Tablets, Tool};
use crate::state::Nagi;

struct TabletData;

pub(in crate::backend::drm) fn register(display: &DisplayHandle) {
    display.create_global::<Nagi, ZwpTabletManagerV2, _>(1, TabletData);
}

impl GlobalDispatch2<ZwpTabletManagerV2, Nagi> for TabletData {
    fn bind(
        &self,
        _: &mut Nagi,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwpTabletManagerV2>,
        init: &mut DataInit<'_, Nagi>,
    ) {
        init.init(resource, TabletData);
    }
}

impl Dispatch2<ZwpTabletManagerV2, Nagi> for TabletData {
    fn request(
        &self,
        state: &mut Nagi,
        client: &Client,
        _: &ZwpTabletManagerV2,
        request: zwp_tablet_manager_v2::Request,
        display: &DisplayHandle,
        init: &mut DataInit<'_, Nagi>,
    ) {
        if let zwp_tablet_manager_v2::Request::GetTabletSeat { tablet_seat, .. } = request {
            // Nagi has one wl_seat. Each binding has its own resource pairs.
            let binding = Subscription {
                seat: init.init(tablet_seat, TabletData),
                client: client.clone(),
                display: display.clone(),
            };
            let tablets = &mut state.direct().devices.tablets;
            for (_, tablet) in &mut tablets.devices {
                binding.add_tablet(tablet);
            }
            for tool in &mut tablets.tools {
                binding.add_tool(tool);
            }
            tablets.seats.push(binding);
        }
    }
}

pub(super) struct Subscription {
    seat: ZwpTabletSeatV2,
    client: Client,
    display: DisplayHandle,
}

impl Subscription {
    pub(super) fn add_tablet(&self, tablet: &mut Tablet) {
        let Ok(resource) = self.client.create_resource::<ZwpTabletV2, _, Nagi>(
            &self.display,
            self.seat.version(),
            TabletData,
        ) else {
            return;
        };
        self.seat.tablet_added(&resource);
        let desc = &tablet.descriptor;
        resource.name(desc.name.clone());
        // Smithay's Device::usb_id is (product, vendor), unlike tablet-v2.
        if let Some((product, vendor)) = desc.usb_id {
            resource.id(vendor, product);
        }
        if let Some(path) = desc.syspath.as_ref().and_then(|path| path.to_str()) {
            resource.path(path.to_owned());
        }
        resource.done();
        tablet.instances.push((self.seat.id(), resource));
    }

    pub(super) fn add_tool(&self, tool: &mut Tool) {
        if let Some(instance) = self.tool(&tool.descriptor) {
            tool.instances.push(instance);
        }
    }

    fn tool(&self, desc: &TabletToolDescriptor) -> Option<Instance> {
        let resource = self
            .client
            .create_resource::<ZwpTabletToolV2, _, Nagi>(
                &self.display,
                self.seat.version(),
                TabletData,
            )
            .ok()?;
        self.seat.tool_added(&resource);
        resource._type(desc.tool_type.into());
        if desc.hardware_serial != 0 {
            resource.hardware_serial(
                (desc.hardware_serial >> 32) as u32,
                desc.hardware_serial as u32,
            );
        }
        if desc.hardware_id_wacom != 0 {
            let id = desc.hardware_id_wacom;
            resource.hardware_id_wacom((id >> 32) as u32, id as u32);
        }
        for (flag, capability) in [
            (Caps::PRESSURE, Capability::Pressure),
            (Caps::DISTANCE, Capability::Distance),
            (Caps::TILT, Capability::Tilt),
            (Caps::ROTATION, Capability::Rotation),
            (Caps::SLIDER, Capability::Slider),
            (Caps::WHEEL, Capability::Wheel),
        ] {
            if desc.capabilities.contains(flag) {
                resource.capability(capability);
            }
        }
        resource.done();
        Some(Instance {
            seat: self.seat.id(),
            resource,
            entered: None,
        })
    }
}

impl Dispatch2<ZwpTabletSeatV2, Nagi> for TabletData {
    fn request(
        &self,
        _: &mut Nagi,
        _: &Client,
        _: &ZwpTabletSeatV2,
        _: zwp_tablet_seat_v2::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Nagi>,
    ) {
    }

    fn destroyed(&self, state: &mut Nagi, _: ClientId, seat: &ZwpTabletSeatV2) {
        // Child objects survive destruction of the seat that announced them.
        state
            .direct()
            .devices
            .tablets
            .seats
            .retain(|s| &s.seat != seat);
    }
}

impl Dispatch2<ZwpTabletV2, Nagi> for TabletData {
    fn request(
        &self,
        _: &mut Nagi,
        _: &Client,
        _: &ZwpTabletV2,
        _: zwp_tablet_v2::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Nagi>,
    ) {
    }

    fn destroyed(&self, state: &mut Nagi, _: ClientId, tablet: &ZwpTabletV2) {
        for (_, device) in &mut state.direct().devices.tablets.devices {
            device.instances.retain(|(_, resource)| resource != tablet);
        }
    }
}

impl Tablets {
    fn instance_mut(&mut self, resource: &ZwpTabletToolV2) -> Option<(&mut Tool, usize, bool)> {
        let mut covered = false;
        for tool in self.tools.iter_mut().rev() {
            if let Some(i) = tool.instances.iter().position(|i| &i.resource == resource) {
                let visible = !covered && tool.pen.is_some();
                return Some((tool, i, visible));
            }
            covered |= tool.pen.is_some();
        }
        None
    }
}

impl Dispatch2<ZwpTabletToolV2, Nagi> for TabletData {
    fn request(
        &self,
        state: &mut Nagi,
        client: &Client,
        resource: &ZwpTabletToolV2,
        request: zwp_tablet_tool_v2::Request,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Nagi>,
    ) {
        let zwp_tablet_tool_v2::Request::SetCursor {
            serial,
            surface,
            hotspot_x,
            hotspot_y,
        } = request
        else {
            return;
        };
        let direct = state.direct();
        let Some((tool, i, visible)) = direct.devices.tablets.instance_mut(resource) else {
            return;
        };
        let Some(pen) = &mut tool.pen else { return };
        if tool.instances[i].entered != Some(serial) {
            return;
        }
        let mut hotspot_changed = false;
        let image = if let Some(surface) = surface {
            if !cursor_role(&surface, resource) {
                resource.post_error(
                    zwp_tablet_tool_v2::Error::Role,
                    "surface already has another role or tool",
                );
                return;
            }
            let scale = crate::protocol::client_compositor_state(client).client_scale();
            let hotspot = Point::from((hotspot_x, hotspot_y))
                .to_f64()
                .downscale(scale)
                .to_i32_round();
            hotspot_changed = with_states(&surface, |states| {
                let mut image = states
                    .data_map
                    .get_or_insert_threadsafe(CursorImageSurfaceData::default)
                    .lock()
                    .unwrap();
                std::mem::replace(&mut image.hotspot, hotspot) != hotspot
            });
            CursorImageStatus::Surface(surface)
        } else {
            CursorImageStatus::Hidden
        };
        let changed = hotspot_changed || pen.cursor.image != image;
        pen.cursor.image = image;
        pen.cursor_owner = Some(resource.id());
        if visible && changed {
            direct.request_redraw();
        }
    }

    fn destroyed(&self, state: &mut Nagi, _: ClientId, resource: &ZwpTabletToolV2) {
        let direct = state.direct();
        let Some((tool, i, visible)) = direct.devices.tablets.instance_mut(resource) else {
            return;
        };
        tool.instances.swap_remove(i);
        if let Some(pen) = &mut tool.pen
            && pen.cursor_owner == Some(resource.id())
        {
            pen.reset_cursor();
            if visible {
                direct.request_redraw();
            }
        }
    }
}

struct CursorOwner(ObjectId);

#[derive(Debug, PartialEq)]
enum Claim {
    First,
    Repeat,
    Conflict,
}

fn claim_cursor(data: &UserDataMap, tool: ObjectId) -> Claim {
    if let Some(owner) = data.get::<CursorOwner>() {
        return if owner.0 == tool {
            Claim::Repeat
        } else {
            Claim::Conflict
        };
    }
    data.insert_if_missing_threadsafe(|| CursorOwner(tool));
    Claim::First
}

fn cursor_role(surface: &WlSurface, tool: &ZwpTabletToolV2) -> bool {
    // give_role also succeeds when the same role was assigned previously.
    if compositor::give_role(surface, "zwp_tablet_tool_v2_cursor").is_err() {
        return false;
    }
    match with_states(surface, |states| claim_cursor(&states.data_map, tool.id())) {
        Claim::Conflict => return false,
        Claim::Repeat => return true,
        Claim::First => (),
    }
    compositor::add_post_commit_hook::<Nagi, _>(surface, |_, _, surface| {
        with_states(surface, |states| {
            if let Some(delta) = states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_delta
                .take()
            {
                let mut image = states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                image.hotspot.x = image.hotspot.x.saturating_sub(delta.x);
                image.hotspot.y = image.hotspot.y.saturating_sub(delta.y);
            }
        });
    });
    true
}

#[test]
fn cursor_claim_is_permanent_and_only_first_claim_needs_a_hook() {
    use smithay::reexports::wayland_server::Display;
    use std::{os::unix::net::UnixStream, sync::Arc};

    let display = Display::<Nagi>::new().unwrap();
    let mut handle = display.handle();
    let (server, _socket) = UnixStream::pair().unwrap();
    let client = handle.insert_client(server, Arc::new(())).unwrap();
    let tool = || {
        client
            .create_resource::<ZwpTabletToolV2, _, Nagi>(&handle, 1, TabletData)
            .unwrap()
    };
    let first = tool();
    let second = tool();
    let data = UserDataMap::default();
    assert_eq!(claim_cursor(&data, first.id()), Claim::First);
    assert_eq!(claim_cursor(&data, first.id()), Claim::Repeat);
    assert_eq!(claim_cursor(&data, second.id()), Claim::Conflict);
    assert_eq!(claim_cursor(&data, first.id()), Claim::Repeat);
}
