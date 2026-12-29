use crate::state::Nagi;
use smithay::reexports::{
    wayland_protocols::wp::primary_selection::zv1::server::{
        zwp_primary_selection_device_manager_v1::{
            self as manager, ZwpPrimarySelectionDeviceManagerV1 as Manager,
        },
        zwp_primary_selection_device_v1::{self as device, ZwpPrimarySelectionDeviceV1 as Device},
        zwp_primary_selection_offer_v1::{self as offer, ZwpPrimarySelectionOfferV1 as Offer},
        zwp_primary_selection_source_v1::{self as source, ZwpPrimarySelectionSourceV1 as Source},
    },
    wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::ClientId,
    },
};
use std::{os::fd::AsFd, sync::Mutex};

// Smithay's selection offers retain the source even after focus changes.
// Keep only the current offer per device so an old receive cannot reach it.
#[derive(Default)]
pub(crate) struct PrimarySelection {
    focus: Option<ClientId>,
    source: Option<Selection>,
    devices: Vec<Binding>,
}

struct Binding {
    client: ClientId,
    device: Device,
    offer: Option<Weak<Offer>>,
}

// Formats are mutable only before a source is selected. Move them to the
// seat rather than holding a resource lock while notifying clients.
struct MimeTypes(Mutex<Option<Vec<String>>>);

struct Selection {
    source: Source,
    formats: Vec<String>,
}

impl Binding {
    fn publish(&mut self, display: &DisplayHandle, source: Option<&Selection>) {
        let Some(client) = self.device.client() else {
            return;
        };
        self.offer = None;
        let Some(source) = source else {
            self.device.selection(None);
            return;
        };
        let Ok(offer) = client.create_resource::<Offer, _, Nagi>(display, 1, ()) else {
            return;
        };
        self.device.data_offer(&offer);
        for mime in &source.formats {
            offer.offer(mime.clone());
        }
        self.device.selection(Some(&offer));
        self.offer = Some(offer.downgrade());
    }
}

impl PrimarySelection {
    pub(crate) fn new(display: &DisplayHandle) -> Self {
        display.create_global::<Nagi, Manager, _>(1, ());
        Self::default()
    }

    pub(super) fn focus(&mut self, display: &DisplayHandle, client: Option<&Client>) {
        let next = client.map(Client::id);
        if next == self.focus {
            return;
        }
        self.focus = next;
        self.refresh(display);
    }

    fn select(&mut self, display: &DisplayHandle, client: &Client, source: Option<Source>) {
        if self.focus.as_ref() != Some(&client.id()) {
            return;
        }
        let next = if let Some(source) = source {
            let Some(formats) = source.data::<MimeTypes>().unwrap().0.lock().unwrap().take() else {
                return;
            };
            Some(Selection { source, formats })
        } else if self.source.is_some() {
            None
        } else {
            return;
        };
        if let Some(old) = std::mem::replace(&mut self.source, next) {
            old.source.cancelled();
        }
        self.refresh(display);
    }

    fn source_for(&self, offer: &Offer, mime: &str) -> Option<&Source> {
        let selection = self.source.as_ref()?;
        self.devices
            .iter()
            .any(|binding| {
                binding
                    .offer
                    .as_ref()
                    .is_some_and(|current| current == offer)
            })
            .then_some(selection)
            .filter(|s| s.formats.iter().any(|format| format == mime))
            .map(|s| &s.source)
    }

    fn refresh(&mut self, display: &DisplayHandle) {
        for binding in &mut self.devices {
            if self.focus.as_ref() == Some(&binding.client) {
                binding.publish(display, self.source.as_ref());
            } else if binding.offer.take().is_some() {
                binding.device.selection(None);
            }
        }
    }
}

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
                init.init(id, MimeTypes(Mutex::new(Some(Vec::new()))));
            }
            manager::Request::GetDevice { id, .. } => {
                // All wl_seat bindings in Nagi refer to the same seat.
                let primary = &mut state.primary;
                let mut binding = Binding {
                    client: client.id(),
                    device: init.init(id, ()),
                    offer: None,
                };
                if primary.focus.as_ref() == Some(&binding.client) {
                    binding.publish(display, primary.source.as_ref());
                }
                primary.devices.push(binding);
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
        state.primary.select(display, client, source);
    }

    fn destroyed(state: &mut Self, _: ClientId, device: &Device, _: &()) {
        state
            .primary
            .devices
            .retain(|binding| &binding.device != device);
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
        if let source::Request::Offer { mime_type } = request
            && let Some(formats) = types.0.lock().unwrap().as_mut()
        {
            formats.push(mime_type);
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, source: &Source, _: &MimeTypes) {
        if state
            .primary
            .source
            .as_ref()
            .is_some_and(|s| &s.source == source)
        {
            state.primary.source = None;
            state.primary.refresh(&state.display_handle);
        }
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
        let offer::Request::Receive { mime_type, fd } = request else {
            return;
        };
        if let Some(source) = state.primary.source_for(offer, &mime_type) {
            source.send(mime_type, fd.as_fd());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::wayland_server::Display;
    use std::{os::unix::net::UnixStream, sync::Arc};

    #[test]
    fn retained_offers_cannot_read_after_focus_or_selection_changes() {
        let display = Display::<Nagi>::new().unwrap();
        let mut dh = display.handle();
        let mut primary = PrimarySelection::new(&dh);
        let (a, _owner_socket) = UnixStream::pair().unwrap();
        let (b, _reader_socket) = UnixStream::pair().unwrap();
        let owner = dh.insert_client(a, Arc::new(())).unwrap();
        let reader = dh.insert_client(b, Arc::new(())).unwrap();
        let device = reader
            .create_resource::<Device, _, Nagi>(&dh, 1, ())
            .unwrap();
        primary.devices.push(Binding {
            client: reader.id(),
            device,
            offer: None,
        });
        let source = |client: &Client| {
            client
                .create_resource::<Source, _, Nagi>(
                    &dh,
                    1,
                    MimeTypes(Mutex::new(Some(vec!["text/plain".into()]))),
                )
                .unwrap()
        };
        let current =
            |p: &PrimarySelection| p.devices[0].offer.as_ref().unwrap().upgrade().unwrap();
        let original = source(&owner);
        primary.focus(&dh, Some(&owner));
        primary.select(&dh, &owner, Some(original.clone()));
        primary.focus(&dh, Some(&reader));
        let first = current(&primary);
        primary.select(&dh, &owner, None);
        assert_eq!(primary.source_for(&first, "text/plain"), Some(&original));
        assert_eq!(primary.source_for(&first, "image/png"), None);
        primary.focus(&dh, None);
        assert_eq!(primary.source_for(&first, "text/plain"), None);
        primary.focus(&dh, Some(&reader));
        let second = current(&primary);
        assert_eq!(primary.source_for(&first, "text/plain"), None);
        assert_eq!(primary.source_for(&second, "text/plain"), Some(&original));
        let replacement = source(&reader);
        primary.select(&dh, &reader, Some(replacement.clone()));
        let third = current(&primary);
        assert_eq!(primary.source_for(&second, "text/plain"), None);
        assert_eq!(primary.source_for(&third, "text/plain"), Some(&replacement));
        primary.select(&dh, &reader, None);
        assert_eq!(primary.source_for(&third, "text/plain"), None);
    }
}
