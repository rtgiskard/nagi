use crate::state::Nagi;
use smithay::{
    input::{Seat, dnd::Source as _},
    reexports::{
        wayland_protocols::wp::primary_selection::zv1::server::{
            zwp_primary_selection_device_manager_v1::{
                self as manager, ZwpPrimarySelectionDeviceManagerV1 as Manager,
            },
            zwp_primary_selection_device_v1::{
                self as device, ZwpPrimarySelectionDeviceV1 as Device,
            },
            zwp_primary_selection_offer_v1::{self as offer, ZwpPrimarySelectionOfferV1 as Offer},
            zwp_primary_selection_source_v1::{
                self as source, ZwpPrimarySelectionSourceV1 as Source,
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, ObjectId},
            protocol::wl_data_source::WlDataSource,
        },
    },
    wayland::selection::{
        SelectionHandler,
        SelectionTarget::{self, Clipboard, Primary},
        data_device::{
            clear_data_device_selection, set_data_device_focus, set_data_device_selection,
        },
    },
};
use std::{
    os::fd::{AsFd, OwnedFd},
    sync::Mutex,
};

// One owner per seat selection. Offers identify the current owner indirectly:
// retaining an old offer must not keep a source readable or reach its successor.
#[derive(Default)]
pub(crate) struct Selections {
    focus: Option<ClientId>,
    clipboard: Option<Selection>,
    clipboard_epoch: u64,
    primary: Option<Selection>,
    devices: Vec<Binding>,
}

struct Selection {
    source: Owner,
    formats: Vec<String>,
}

enum Owner {
    Clipboard(WlDataSource),
    Primary(Source),
    Ext(ext::Source),
    Wlr(wlr::Source),
}

impl Owner {
    fn id(&self) -> ObjectId {
        match self {
            Self::Clipboard(s) => s.id(),
            Self::Primary(s) => s.id(),
            Self::Ext(s) => s.id(),
            Self::Wlr(s) => s.id(),
        }
    }

    fn cancel(self) {
        match self {
            Self::Clipboard(s) => s.cancelled(),
            Self::Primary(s) => s.cancelled(),
            Self::Ext(s) => s.cancelled(),
            Self::Wlr(s) => s.cancelled(),
        }
    }

    fn send(&self, mime: String, fd: OwnedFd) {
        match self {
            Self::Clipboard(s) => s.send(mime, fd.as_fd()),
            Self::Primary(s) => s.send(mime, fd.as_fd()),
            Self::Ext(s) => s.send(mime, fd.as_fd()),
            Self::Wlr(s) => s.send(mime, fd.as_fd()),
        }
    }
}

// A source's MIME list moves to the seat on first use, even when empty.
struct MimeTypes(Mutex<Option<Vec<String>>>);

impl MimeTypes {
    fn new() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }

    fn offer(&self, mime: String) -> bool {
        let mut types = self.0.lock().unwrap();
        let Some(types) = types.as_mut() else {
            return false;
        };
        types.push(mime);
        true
    }

    fn take(source: &impl Resource) -> Option<Vec<String>> {
        source.data::<Self>().unwrap().0.lock().unwrap().take()
    }
}

enum Recipient {
    Primary(Device, ClientId),
    Ext(ext::Device),
    Wlr(wlr::Device),
}

struct Binding {
    recipient: Recipient,
    clipboard: Option<ObjectId>,
    primary: Option<ObjectId>,
}

impl Binding {
    fn publish(
        &mut self,
        display: &DisplayHandle,
        target: SelectionTarget,
        selection: Option<&Selection>,
    ) {
        macro_rules! publish {
            ($device:ident, $offer:ty, $event:ident) => {{
                let Some(client) = $device.client() else {
                    return;
                };
                let offer = selection.and_then(|selection| {
                    let offer = client
                        .create_resource::<$offer, _, Nagi>(display, 1, ())
                        .ok()?;
                    $device.data_offer(&offer);
                    for mime in &selection.formats {
                        offer.offer(mime.clone());
                    }
                    Some(offer)
                });
                $device.$event(offer.as_ref());
                offer.map(|o| o.id())
            }};
        }
        match (&self.recipient, target) {
            (Recipient::Primary(device, _), Primary) => {
                self.primary = publish!(device, Offer, selection)
            }
            (Recipient::Primary(..), Clipboard) => (),
            (Recipient::Ext(device), Clipboard) => {
                self.clipboard = publish!(device, ext::Offer, selection)
            }
            (Recipient::Ext(device), Primary) => {
                self.primary = publish!(device, ext::Offer, primary_selection)
            }
            (Recipient::Wlr(device), Clipboard) => {
                self.clipboard = publish!(device, wlr::Offer, selection)
            }
            (Recipient::Wlr(device), Primary)
                if device.version() >= wlr::device::EVT_PRIMARY_SELECTION_SINCE =>
            {
                self.primary = publish!(device, wlr::Offer, primary_selection);
            }
            (Recipient::Wlr(_), Primary) => (),
        }
    }
}

impl Selections {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<Nagi, Manager, _>(1, ());
        display.create_global::<Nagi, ext::Manager, _>(1, ());
        display.create_global::<Nagi, wlr::Manager, _>(2, ());
        Self::default()
    }

    // nagi exposes one seat. Data-control devices receive both selections on
    // bind and on ownership changes, never just because focus moved.
    fn bind(&mut self, display: &DisplayHandle, recipient: Recipient) {
        let mut binding = Binding {
            recipient,
            clipboard: None,
            primary: None,
        };
        if let Recipient::Primary(_, client) = &binding.recipient {
            if self.focus.as_ref() == Some(client) {
                binding.publish(display, Primary, self.primary.as_ref());
            }
        } else {
            binding.publish(display, Clipboard, self.clipboard.as_ref());
            binding.publish(display, Primary, self.primary.as_ref());
        }
        self.devices.push(binding);
    }

    fn unbind(&mut self, id: ObjectId) {
        self.devices.retain(|binding| match &binding.recipient {
            Recipient::Primary(device, _) => device.id() != id,
            Recipient::Ext(device) => device.id() != id,
            Recipient::Wlr(device) => device.id() != id,
        });
    }

    pub(super) fn focus(
        &mut self,
        display: &DisplayHandle,
        seat: &Seat<Nagi>,
        client: Option<Client>,
    ) {
        let next = client.as_ref().map(Client::id);
        if next == self.focus {
            return;
        }
        self.focus = next;
        for binding in &mut self.devices {
            let Recipient::Primary(_, id) = &binding.recipient else {
                continue;
            };
            if self.focus.as_ref() == Some(id) {
                binding.publish(display, Primary, self.primary.as_ref());
            } else if binding.primary.is_some() {
                binding.publish(display, Primary, None);
            }
        }
        if self.clipboard.is_some() {
            // Rotate the token without offering it to the previous focus.
            set_data_device_focus(display, seat, None);
            self.publish_clipboard(display, seat);
        }
        set_data_device_focus(display, seat, client);
    }

    pub(super) fn set_clipboard(
        &mut self,
        display: &DisplayHandle,
        seat: &Seat<Nagi>,
        source: Option<&WlDataSource>,
    ) {
        // Like Smithay, tolerate applications reusing their current source.
        if let Some(source) = source
            && self
                .clipboard
                .as_ref()
                .is_some_and(|s| s.source.id() == source.id())
        {
            return;
        }
        let selection = source.map(|source| Selection {
            source: Owner::Clipboard(source.clone()),
            formats: source.metadata().unwrap().mime_types,
        });
        self.replace(display, seat, Clipboard, selection);
    }

    fn current(&mut self, target: SelectionTarget) -> &mut Option<Selection> {
        match target {
            Primary => &mut self.primary,
            Clipboard => &mut self.clipboard,
        }
    }

    fn replace(
        &mut self,
        display: &DisplayHandle,
        seat: &Seat<Nagi>,
        target: SelectionTarget,
        selection: Option<Selection>,
    ) {
        let current = self.current(target);
        if let Some(old) = std::mem::replace(current, selection) {
            old.source.cancel();
        } else if current.is_none() {
            return;
        }
        self.refresh(display, seat, target);
    }

    fn refresh(&mut self, display: &DisplayHandle, seat: &Seat<Nagi>, target: SelectionTarget) {
        let selection = match target {
            Primary => self.primary.as_ref(),
            Clipboard => {
                self.publish_clipboard(display, seat);
                self.clipboard.as_ref()
            }
        };
        for binding in &mut self.devices {
            if let Recipient::Primary(_, client) = &binding.recipient
                && self.focus.as_ref() != Some(client)
            {
                continue;
            }
            binding.publish(display, target, selection);
        }
    }

    // Smithay owns wl_data_device (also used by drags), but keeps a copy of
    // its offer data after focus or selection changes. Give it only a token
    // for the current focus and owner, never a source or clipboard contents.
    fn publish_clipboard(&mut self, display: &DisplayHandle, seat: &Seat<Nagi>) {
        self.clipboard_epoch = self.clipboard_epoch.wrapping_add(1);
        if let Some(selection) = &self.clipboard
            && self.focus.is_some()
        {
            set_data_device_selection(
                display,
                seat,
                selection.formats.clone(),
                self.clipboard_epoch,
            );
        } else {
            clear_data_device_selection(display, seat);
        }
    }

    fn receive(&self, offer: ObjectId, mime: String, fd: OwnedFd) {
        let selection = self.devices.iter().find_map(|binding| {
            if binding.primary.as_ref() == Some(&offer) {
                self.primary.as_ref()
            } else if binding.clipboard.as_ref() == Some(&offer) {
                self.clipboard.as_ref()
            } else {
                None
            }
        });
        if let Some(selection) = selection
            && selection.formats.contains(&mime)
        {
            selection.source.send(mime, fd);
        }
    }
}

impl SelectionHandler for Nagi {
    type SelectionUserData = u64;

    fn send_selection(
        &mut self,
        target: SelectionTarget,
        mime: String,
        fd: OwnedFd,
        _: Seat<Self>,
        epoch: &u64,
    ) {
        if target == Clipboard
            && *epoch == self.selections.clipboard_epoch
            && let Some(selection) = &self.selections.clipboard
        {
            // Smithay has already checked the requested MIME against this offer.
            selection.source.send(mime, fd);
        }
    }
}

impl Nagi {
    pub(super) fn selection_source_destroyed(&mut self, id: ObjectId) {
        for target in [Primary, Clipboard] {
            if self
                .selections
                .current(target)
                .take_if(|s| s.source.id() == id)
                .is_some()
            {
                self.selections
                    .refresh(&self.display_handle, &self.seat, target);
                return;
            }
        }
    }
}

macro_rules! manager_and_offer {
    () => {
        impl GlobalDispatch<Manager, ()> for Nagi {
            fn bind(
                _: &mut Self,
                _: &DisplayHandle,
                _: &Client,
                id: New<Manager>,
                _: &(),
                init: &mut DataInit<'_, Self>,
            ) {
                init.init(id, ());
            }
        }

        impl Dispatch<Offer, ()> for Nagi {
            fn request(
                state: &mut Self,
                _: &Client,
                offer: &Offer,
                request: offer::Request,
                _: &(),
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
                if let offer::Request::Receive { mime_type, fd } = request {
                    state.selections.receive(offer.id(), mime_type, fd);
                }
            }
        }
    };
}

manager_and_offer!();

impl Dispatch<Manager, ()> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &Manager,
        request: manager::Request,
        _: &(),
        display: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateSource { id } => {
                init.init(id, MimeTypes::new());
            }
            manager::Request::GetDevice { id, .. } => {
                state
                    .selections
                    .bind(display, Recipient::Primary(init.init(id, ()), client.id()));
            }
            _ => (),
        }
    }
}

impl Dispatch<Device, ()> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        _: &Device,
        request: device::Request,
        _: &(),
        display: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let device::Request::SetSelection { source, .. } = request else {
            return;
        };
        if state.selections.focus.as_ref() != Some(&client.id()) {
            return;
        }
        let selection = if let Some(source) = source {
            let Some(formats) = MimeTypes::take(&source) else {
                return;
            };
            Some(Selection {
                source: Owner::Primary(source),
                formats,
            })
        } else {
            None
        };
        state
            .selections
            .replace(display, &state.seat, Primary, selection);
    }

    fn destroyed(state: &mut Self, _: ClientId, device: &Device, _: &()) {
        state.selections.unbind(device.id());
    }
}

impl Dispatch<Source, MimeTypes> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &Source,
        request: source::Request,
        types: &MimeTypes,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let source::Request::Offer { mime_type } = request {
            types.offer(mime_type);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, source: &Source, _: &MimeTypes) {
        state.selection_source_destroyed(source.id());
    }
}

// The control protocols have the same requests and errors. Only the version
// gate for publishing primary selections differs (see Binding::publish).
macro_rules! data_control {
    ($kind:ident) => {
        manager_and_offer!();

        impl Dispatch<Manager, ()> for Nagi {
            fn request(
                state: &mut Self,
                _: &Client,
                _: &Manager,
                request: manager::Request,
                _: &(),
                display: &DisplayHandle,
                init: &mut DataInit<'_, Self>,
            ) {
                match request {
                    manager::Request::CreateDataSource { id } => {
                        init.init(id, MimeTypes::new());
                    }
                    manager::Request::GetDataDevice { id, .. } => {
                        state
                            .selections
                            .bind(display, Recipient::$kind(init.init(id, ())));
                    }
                    _ => (),
                }
            }
        }

        impl Dispatch<Device, ()> for Nagi {
            fn request(
                state: &mut Self,
                _: &Client,
                device: &Device,
                request: device::Request,
                _: &(),
                display: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
                let (target, source) = match request {
                    device::Request::SetSelection { source } => (Clipboard, source),
                    device::Request::SetPrimarySelection { source } => (Primary, source),
                    _ => return,
                };
                let selection = if let Some(source) = source {
                    let Some(formats) = MimeTypes::take(&source) else {
                        device
                            .post_error(device::Error::UsedSource, "selection source already used");
                        return;
                    };
                    Some(Selection {
                        source: Owner::$kind(source),
                        formats,
                    })
                } else {
                    None
                };
                state
                    .selections
                    .replace(display, &state.seat, target, selection);
            }

            fn destroyed(state: &mut Self, _: ClientId, device: &Device, _: &()) {
                state.selections.unbind(device.id());
            }
        }

        impl Dispatch<Source, MimeTypes> for Nagi {
            fn request(
                _: &mut Self,
                _: &Client,
                source: &Source,
                request: source::Request,
                types: &MimeTypes,
                _: &DisplayHandle,
                _: &mut DataInit<'_, Self>,
            ) {
                if let source::Request::Offer { mime_type } = request
                    && !types.offer(mime_type)
                {
                    source.post_error(
                        source::Error::InvalidOffer,
                        "cannot add formats after selection",
                    );
                }
            }

            fn destroyed(state: &mut Self, _: ClientId, source: &Source, _: &MimeTypes) {
                state.selection_source_destroyed(source.id());
            }
        }
    };
}

mod ext {
    use super::*;
    pub(super) use smithay::reexports::wayland_protocols::ext::data_control::v1::server::{
        ext_data_control_device_v1::{self as device, ExtDataControlDeviceV1 as Device},
        ext_data_control_manager_v1::{self as manager, ExtDataControlManagerV1 as Manager},
        ext_data_control_offer_v1::{self as offer, ExtDataControlOfferV1 as Offer},
        ext_data_control_source_v1::{self as source, ExtDataControlSourceV1 as Source},
    };
    data_control!(Ext);
}

mod wlr {
    use super::*;
    pub(super) use smithay::reexports::wayland_protocols_wlr::data_control::v1::server::{
        zwlr_data_control_device_v1::{self as device, ZwlrDataControlDeviceV1 as Device},
        zwlr_data_control_manager_v1::{self as manager, ZwlrDataControlManagerV1 as Manager},
        zwlr_data_control_offer_v1::{self as offer, ZwlrDataControlOfferV1 as Offer},
        zwlr_data_control_source_v1::{self as source, ZwlrDataControlSourceV1 as Source},
    };
    data_control!(Wlr);
}

#[cfg(test)]
mod tests;
