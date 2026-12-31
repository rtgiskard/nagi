use crate::{
    protocol::ime::tests::{Events, Server},
    scene::Target,
};
use smithay::output::{Mode, Output, PhysicalProperties, Scale, Subpixel};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_compositor, wl_output},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, Event, ZwlrLayerSurfaceV1},
};

delegate_noop!(Events: ignore ZwlrLayerShellV1);

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Events {
    fn event(
        _: &mut Self,
        panel: &ZwlrLayerSurfaceV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Event::Configure { serial, .. } = event {
            panel.ack_configure(serial);
        }
    }
}

#[test]
fn panel_reserves_and_receives_hits_only_on_its_output() {
    let (mut server, mut peer, _) = Server::new();
    let other = Output::new(
        "other".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
            serial_number: String::new(),
        },
    );
    other.change_current_state(
        Some(Mode {
            size: (900, 601).into(),
            refresh: 60_000,
        }),
        None,
        Some(Scale::Fractional(1.5)),
        None,
    );
    other.create_global::<crate::state::Nagi>(&server.display.handle());
    server.nagi.scene.attach_output(&other, false);
    peer.sync(&mut server);
    let q = peer.queue.handle();
    let shell = peer.bind::<ZwlrLayerShellV1>();
    let output = peer.bind::<wl_output::WlOutput>();
    let original = server.nagi.scene.layout.work_area();
    let surface = peer
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    peer.track_scale(&surface);
    let panel =
        shell.get_layer_surface(&surface, Some(&output), Layer::Top, "panel".into(), &q, ());
    panel.set_anchor(Anchor::Top | Anchor::Left | Anchor::Right);
    panel.set_size(0, 64);
    panel.set_exclusive_zone(64);
    surface.commit();
    peer.sync(&mut server);
    assert_eq!(peer.events.scales.last(), Some(&(surface.clone(), 180)));
    surface.attach(Some(&peer.buffer()), 0, 0);
    surface.commit();
    peer.sync(&mut server);
    let scene = &mut server.nagi.scene;
    let id = scene.output_id(&other).unwrap().clone();
    let area = scene.layout.stack_for_output(&id).unwrap().work_area();
    assert_eq!(area.loc.y, 64.);
    assert_eq!(area.size.h, 601. / 1.5 - 64.);
    assert_eq!(scene.layout.work_area(), original);
    assert!(scene.hit((300., 32.).into()).is_none());
    let root = scene
        .panels_for(&other, true)
        .next()
        .unwrap()
        .root()
        .clone();
    scene.sync_outputs();
    assert!(scene.surface_visible_on(&root, |output| output == &other));
    assert!(!scene.surface_visible_on(&root, |output| output == &server.output));
    scene.remove_output(&server.output);
    assert!(matches!(
        scene.hit((300., 32.).into()).and_then(|hit| hit.target),
        Some(Target::Layer(_))
    ));
    panel.destroy();
    peer.sync(&mut server);
    server.nagi.scene.sync_outputs();
    assert!(!server.nagi.scene.surface_visible_on(&root, |_| true));
    assert_eq!(server.nagi.scene.layout.work_area().loc.y, 0.);
    assert!(server.nagi.scene.hit((300., 32.).into()).is_none());
}
