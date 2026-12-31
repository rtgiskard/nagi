//! Exercise the wire protocols together, including retained offers. No display socket or GPU.
use crate::{config::Config, protocol::ClientState, state::Nagi};
use smithay::{
    reexports::{
        calloop::EventLoop,
        rustix::net::{Shutdown, shutdown},
        wayland_server::{Client, Display, protocol::wl_surface::WlSurface},
    },
    utils::SERIAL_COUNTER,
};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::Arc,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop, event_created_child,
    protocol::{
        wl_callback, wl_compositor, wl_data_device, wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer, wl_data_source, wl_registry, wl_seat::WlSeat, wl_surface,
    },
};
use wayland_protocols::{
    ext::data_control::v1::client::{
        ext_data_control_device_v1 as ext_device,
        ext_data_control_manager_v1::ExtDataControlManagerV1 as ExtManager,
        ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
    },
    wp::primary_selection::zv1::client::{
        zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1 as PrimaryManager,
        zwp_primary_selection_device_v1 as primary_device,
        zwp_primary_selection_offer_v1 as primary_offer,
        zwp_primary_selection_source_v1 as primary_source,
    },
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device,
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 as WlrManager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

const TEXT: &str = "text/plain";

#[derive(Default)]
struct Events {
    globals: HashMap<String, u32>,
    clipboard: Option<wl_data_offer::WlDataOffer>,
    primary: Option<primary_offer::ZwpPrimarySelectionOfferV1>,
    ext_clipboard: Option<ext_offer::ExtDataControlOfferV1>,
    ext_primary: Option<ext_offer::ExtDataControlOfferV1>,
    wlr_clipboard: Option<wlr_offer::ZwlrDataControlOfferV1>,
    wlr_primary: Option<wlr_offer::ZwlrDataControlOfferV1>,
    cancelled: Vec<&'static str>,
    selections: Vec<(&'static str, bool)>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Events {
    fn event(
        s: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            s.globals.insert(interface, name);
        }
    }
}

delegate_noop!(Events: ignore wl_callback::WlCallback);
delegate_noop!(Events: ignore wl_compositor::WlCompositor);
delegate_noop!(Events: ignore wl_surface::WlSurface);
delegate_noop!(Events: ignore WlSeat);
delegate_noop!(Events: ignore WlDataDeviceManager);
delegate_noop!(Events: ignore PrimaryManager);
delegate_noop!(Events: ignore ExtManager);
delegate_noop!(Events: ignore WlrManager);

macro_rules! transfer {
    ($device:ident::$dev:ident, $offer:ty, $source:ident::$src:ident, $selection:ident $(, $primary:ident)?) => {
        impl Dispatch<$device::$dev, ()> for Events {
            fn event(s: &mut Self, _: &$device::$dev, event: $device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    $device::Event::Selection { id } => {
                        s.selections.push((stringify!($selection), id.is_some()));
                        s.$selection = id;
                    }
                    $( $device::Event::PrimarySelection { id } => {
                        s.selections.push((stringify!($primary), id.is_some()));
                        s.$primary = id;
                    } )?
                    _ => (),
                }
            }
            event_created_child!(Events, $device::$dev, [$device::EVT_DATA_OFFER_OPCODE => ($offer, ())]);
        }
        delegate_noop!(Events: ignore $offer);

        impl Dispatch<$source::$src, &'static str> for Events {
            fn event(s: &mut Self, _: &$source::$src, event: $source::Event, payload: &&'static str, _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    $source::Event::Send { mime_type, fd } => {
                        assert_eq!(mime_type, TEXT);
                        File::from(fd).write_all(payload.as_bytes()).unwrap();
                    }
                    $source::Event::Cancelled => s.cancelled.push(payload),
                    _ => (),
                }
            }
        }
    };
}

transfer!(
    wl_data_device::WlDataDevice,
    wl_data_offer::WlDataOffer,
    wl_data_source::WlDataSource,
    clipboard
);
transfer!(
    primary_device::ZwpPrimarySelectionDeviceV1,
    primary_offer::ZwpPrimarySelectionOfferV1,
    primary_source::ZwpPrimarySelectionSourceV1,
    primary
);
transfer!(
    ext_device::ExtDataControlDeviceV1,
    ext_offer::ExtDataControlOfferV1,
    ext_source::ExtDataControlSourceV1,
    ext_clipboard,
    ext_primary
);
transfer!(
    wlr_device::ZwlrDataControlDeviceV1,
    wlr_offer::ZwlrDataControlOfferV1,
    wlr_source::ZwlrDataControlSourceV1,
    wlr_clipboard,
    wlr_primary
);

struct Server {
    display: Display<Nagi>,
    nagi: Nagi,
    _events: EventLoop<'static, Nagi>,
}

impl Server {
    fn new() -> Self {
        let display = Display::new().unwrap();
        let events = EventLoop::try_new().unwrap();
        let nagi = Nagi::with_display(
            &events,
            display.handle(),
            Default::default(),
            &mut Config::default(),
        )
        .unwrap();
        Self {
            display,
            nagi,
            _events: events,
        }
    }
}

struct Peer {
    client: Client,
    connection: Connection,
    queue: EventQueue<Events>,
    registry: wl_registry::WlRegistry,
    events: Events,
}

impl Peer {
    fn new(server: &mut Server) -> Self {
        let (a, b) = UnixStream::pair().unwrap();
        let client = server
            .display
            .handle()
            .insert_client(a, Arc::new(ClientState::default()))
            .unwrap();
        let connection = Connection::from_socket(b).unwrap();
        let queue = connection.new_event_queue();
        let registry = connection.display().get_registry(&queue.handle(), ());
        let mut peer = Self {
            client,
            connection,
            queue,
            registry,
            events: Events::default(),
        };
        peer.sync(server);
        peer
    }

    fn bind<P: Proxy + 'static>(&self, version: u32) -> P
    where
        Events: Dispatch<P, ()>,
    {
        self.registry.bind(
            self.events.globals[P::interface().name],
            version,
            &self.queue.handle(),
            (),
        )
    }

    fn sync(&mut self, server: &mut Server) {
        self.connection.display().sync(&self.queue.handle(), ());
        self.connection.flush().unwrap();
        server.display.dispatch_clients(&mut server.nagi).unwrap();
        server.display.flush_clients().unwrap();
        self.queue.prepare_read().unwrap().read().unwrap();
        self.queue.dispatch_pending(&mut self.events).unwrap();
    }

    fn focus(&mut self, server: &mut Server) {
        let surface = self
            .bind::<wl_compositor::WlCompositor>(1)
            .create_surface(&self.queue.handle(), ());
        self.sync(server);
        let surface: WlSurface = self
            .client
            .object_from_protocol_id(&server.display.handle(), surface.id().protocol_id())
            .unwrap();
        let keyboard = server.nagi.seat.get_keyboard().unwrap();
        keyboard.set_focus(
            &mut server.nagi,
            Some(surface),
            SERIAL_COUNTER.next_serial(),
        );
    }

    fn read(
        &mut self,
        server: &mut Server,
        receive: impl FnOnce(&Events, BorrowedFd<'_>),
    ) -> String {
        let (mut input, output) = UnixStream::pair().unwrap();
        receive(&self.events, output.as_fd());
        drop(output);
        self.sync(server);
        input.set_nonblocking(true).unwrap();
        let mut payload = String::new();
        input.read_to_string(&mut payload).unwrap();
        payload
    }
}

#[test]
fn retained_offers_cannot_read_after_focus_or_selection_changes() {
    let mut server = Server::new();
    let mut app = Peer::new(&mut server);
    let mut other = Peer::new(&mut server);
    let q = app.queue.handle();
    let seat: WlSeat = app.bind(1);
    let core: WlDataDeviceManager = app.bind(3);
    let primary: PrimaryManager = app.bind(1);
    let clipboard = core.get_data_device(&seat, &q, ());
    let middle = primary.get_device(&seat, &q, ());
    let control = app.bind::<ExtManager>(1).get_data_device(&seat, &q, ());
    app.sync(&mut server);
    assert!(app.events.selections.contains(&("ext_clipboard", false)));
    assert!(app.events.selections.contains(&("ext_primary", false)));
    app.focus(&mut server);
    let copy = core.create_data_source(&q, "copy");
    copy.offer(TEXT.into());
    clipboard.set_selection(Some(&copy), 1);
    let selected = primary.create_source(&q, "selected");
    selected.offer(TEXT.into());
    middle.set_selection(Some(&selected), 1);
    app.sync(&mut server);
    let old = app.events.primary.clone().unwrap();
    let old_clipboard = app.events.clipboard.clone().unwrap();
    let manager_offer = app.events.ext_primary.clone().unwrap();
    other.focus(&mut server);
    // Neither ordinary device can unset a selection while unfocused.
    clipboard.set_selection(None, 2);
    middle.set_selection(None, 2);
    assert_eq!(
        app.read(&mut server, |_, fd| old.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(
        app.read(&mut server, |_, fd| old_clipboard.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(
        app.read(&mut server, |_, fd| manager_offer.receive(TEXT.into(), fd)),
        "selected"
    );
    assert_eq!(
        app.read(&mut server, |s, fd| s
            .ext_clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "copy"
    );
    app.focus(&mut server);
    assert_eq!(
        app.read(&mut server, |_, fd| old.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(
        app.read(&mut server, |_, fd| old_clipboard.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(app.events.ext_primary.as_ref(), Some(&manager_offer));
    assert_eq!(
        app.read(&mut server, |s, fd| s
            .primary
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "selected"
    );
    assert_eq!(
        app.read(&mut server, |s, fd| s
            .clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "copy"
    );
    assert_eq!(
        app.read(&mut server, |_, fd| manager_offer
            .receive("image/png".into(), fd)),
        ""
    );
    let replacement = primary.create_source(&q, "new");
    replacement.offer(TEXT.into());
    let previous = app.events.primary.clone().unwrap();
    middle.set_selection(Some(&replacement), 3);
    assert_eq!(
        app.read(&mut server, |_, fd| previous.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(
        app.read(&mut server, |_, fd| manager_offer.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(app.events.cancelled, ["selected"]);
    selected.destroy();
    copy.destroy();
    app.sync(&mut server);
    assert!(app.events.ext_clipboard.is_none());
    assert!(app.events.clipboard.is_none());
    assert_eq!(
        app.read(&mut server, |s, fd| s
            .ext_primary
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "new"
    );
    control.set_primary_selection(None);
    app.sync(&mut server);
    assert!(app.events.primary.is_none());
    assert_eq!(app.events.cancelled, ["selected", "new"]);
}

#[test]
fn background_managers_share_both_selections_with_focused_clients() {
    let mut server = Server::new();
    let mut peer = Peer::new(&mut server);
    let q = peer.queue.handle();
    let seat: WlSeat = peer.bind(1);
    let ext: ExtManager = peer.bind(1);
    let wlr: WlrManager = peer.bind(2);
    let writer = ext.get_data_device(&seat, &q, ());
    let copy = ext.create_data_source(&q, "background copy");
    copy.offer(TEXT.into());
    writer.set_selection(Some(&copy));
    let selected = ext.create_data_source(&q, "background selection");
    selected.offer(TEXT.into());
    writer.set_primary_selection(Some(&selected));
    ext.destroy();
    let legacy = peer.bind::<WlrManager>(1).get_data_device(&seat, &q, ());
    peer.sync(&mut server);
    assert!(peer.events.wlr_primary.is_none());
    assert_eq!(
        peer.read(&mut server, |s, fd| s
            .wlr_clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "background copy"
    );
    legacy.destroy();
    let reader = wlr.get_data_device(&seat, &q, ());
    peer.bind::<PrimaryManager>(1).get_device(&seat, &q, ());
    peer.bind::<WlDataDeviceManager>(3)
        .get_data_device(&seat, &q, ());
    peer.focus(&mut server);
    peer.sync(&mut server);
    let old = peer.events.wlr_clipboard.clone().unwrap();
    assert_eq!(
        peer.read(&mut server, |s, fd| s
            .wlr_primary
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "background selection"
    );
    assert_eq!(
        peer.read(&mut server, |s, fd| s
            .primary
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "background selection"
    );
    assert_eq!(
        peer.read(&mut server, |s, fd| s
            .clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "background copy"
    );
    let new = wlr.create_data_source(&q, "replacement");
    new.offer(TEXT.into());
    reader.set_selection(Some(&new));
    assert_eq!(
        peer.read(&mut server, |_, fd| old.receive(TEXT.into(), fd)),
        ""
    );
    assert_eq!(peer.events.cancelled, ["background copy"]);
    copy.destroy();
    let offer = peer.events.ext_clipboard.clone().unwrap();
    assert_eq!(
        peer.read(&mut server, |_, fd| offer.receive(TEXT.into(), fd)),
        "replacement"
    );
    writer.destroy();
    assert_eq!(
        peer.read(&mut server, |_, fd| offer.receive(TEXT.into(), fd)),
        ""
    );
    selected.destroy();
    peer.sync(&mut server);
    assert!(peer.events.primary.is_none());
    assert!(peer.events.wlr_primary.is_none());
    assert_eq!(
        peer.read(&mut server, |s, fd| s
            .clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "replacement"
    );
    reader.set_selection(None);
    peer.sync(&mut server);
    assert!(peer.events.clipboard.is_none());
    assert_eq!(peer.events.cancelled, ["background copy", "replacement"]);
}

#[test]
fn disconnect_clears_only_selections_still_owned_by_that_client() {
    let mut server = Server::new();
    let mut observer = Peer::new(&mut server);
    let q = observer.queue.handle();
    let manager: ExtManager = observer.bind(1);
    let device = manager.get_data_device(&observer.bind(1), &q, ());
    let survivor = manager.create_data_source(&q, "survivor");
    survivor.offer(TEXT.into());
    observer.sync(&mut server);
    {
        let mut owner = Peer::new(&mut server);
        let queue = owner.queue.handle();
        let wlr: WlrManager = owner.bind(2);
        let writer = wlr.get_data_device(&owner.bind(1), &queue, ());
        let copy = wlr.create_data_source(&queue, "copy");
        copy.offer(TEXT.into());
        writer.set_selection(Some(&copy));
        let selected = wlr.create_data_source(&queue, "selected");
        selected.offer(TEXT.into());
        writer.set_primary_selection(Some(&selected));
        owner.sync(&mut server);
        observer.sync(&mut server);
        assert!(observer.events.ext_clipboard.is_some());
        assert!(observer.events.ext_primary.is_some());
        device.set_selection(Some(&survivor));
        observer.sync(&mut server);
        // Do not depend on all forked copies of this socket closing before dispatch.
        shutdown(&owner.connection, Shutdown::Both).unwrap();
    }
    observer.sync(&mut server);
    assert!(observer.events.ext_primary.is_none());
    assert_eq!(
        observer.read(&mut server, |s, fd| s
            .ext_clipboard
            .as_ref()
            .unwrap()
            .receive(TEXT.into(), fd)),
        "survivor"
    );
}
