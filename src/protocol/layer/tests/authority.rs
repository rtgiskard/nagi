use super::*;
use smithay::backend::input::ButtonState;
use wayland_client::protocol::wl_pointer;

impl Dispatch<wl_pointer::WlPointer, ()> for Events {
    fn event(
        events: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_pointer::Event::Button { serial, state, .. } = event {
            match state.into_result().unwrap() {
                wl_pointer::ButtonState::Pressed => events.press_serial = Some(serial),
                wl_pointer::ButtonState::Released => events.button_releases += 1,
                _ => unreachable!(),
            }
        }
    }
}

fn panel(
    server: &mut Server,
    app: &mut Peer,
    layer: Layer,
) -> (wl_surface::WlSurface, ZwlrLayerSurfaceV1) {
    app.bind::<wl_seat::WlSeat>()
        .get_pointer(&app.queue.handle(), ());
    let (surface, panel) = app.on_demand(server, layer, "bar");
    panel.set_keyboard_interactivity(KeyboardInteractivity::None);
    panel.set_anchor(Anchor::Top | Anchor::Left);
    surface.commit();
    app.sync(server);
    (surface, panel)
}

fn click(server: &mut Server, app: &mut Peer, point: (f64, f64)) {
    app.events.press_serial = None;
    let time = InputTime::now();
    server.nagi.pointer_absolute(time, point.into());
    for state in [ButtonState::Pressed, ButtonState::Released] {
        server.nagi.pointer_button(0x110, state, time);
    }
    app.sync(server);
    assert!(app.events.press_serial.is_some());
}

fn fullscreen(server: &mut Server, on: bool) {
    assert!(
        server
            .nagi
            .execute_operation(&crate::operation::Operation::SetWindowMode {
                mode: crate::operation::WindowMode::Cover(crate::window::Mode::Fullscreen),
                state: if on {
                    crate::operation::DesiredState::On
                } else {
                    crate::operation::DesiredState::Off
                }
            })
            .applied()
    );
}

#[test]
fn menu_opened_during_overview_exit_follows_panel_visibility() {
    for (layer, full) in [
        (Layer::Top, true),
        (Layer::Overlay, true),
        (Layer::Top, false),
    ] {
        let mut server = Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let keyboard = server.nagi.seat.get_keyboard().unwrap();
        let editor = keyboard.current_focus().unwrap();
        let (_, bar) = panel(&mut server, &mut app, layer);
        if full {
            fullscreen(&mut server, true);
        }
        server.nagi.scene.layout.options.animation_duration_ms = 200;
        assert!(server.nagi.set_overview(Some(true)));
        server.settle_motion();
        assert!(server.nagi.set_overview(Some(false)));
        assert!(server.nagi.scene.overview.visible());
        click(&mut server, &mut app, (16., 16.));
        grab_menu(&mut app, &mut server, &bar);
        let popup = keyboard.current_focus().unwrap();
        assert_ne!(popup, editor);
        assert!(server.nagi.popup_grab.is_some());
        assert!(!server.nagi.set_overview(Some(true)));
        assert_eq!(keyboard.current_focus().as_ref(), Some(&popup));
        server.settle_motion();
        app.sync(&mut server);
        assert!(!server.nagi.scene.overview.visible());
        assert_eq!(app.events.popup_done, full && layer == Layer::Top);
        if full && layer == Layer::Top {
            assert!(server.nagi.popup_grab.is_none());
            assert_eq!(keyboard.current_focus(), Some(editor.clone()));
            let mapping = server.nagi.scene.surface_mapping(&editor).unwrap();
            let point = mapping.global((30., 20.).into());
            click(&mut server, &mut app, (point.x, point.y));
            assert_eq!(
                server.nagi.seat.get_pointer().unwrap().current_focus(),
                Some(editor)
            );
        } else {
            assert_eq!(keyboard.current_focus(), Some(popup));
            assert!(server.nagi.popup_grab.is_some());
        }
    }
}

#[test]
fn fullscreen_pairs_pointer_releases_and_cancels_only_hidden_contacts() {
    use crate::protocol::test_support::TouchNotice::{Cancel, Down, Frame, Up};
    for (layer, expected) in [
        (Layer::Top, &[Down, Cancel][..]),
        (Layer::Overlay, &[Down, Up, Frame][..]),
    ] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut other = server.connect();
        server.nagi.seat.add_touch();
        app.bind::<wl_seat::WlSeat>()
            .get_touch(&app.queue.handle(), ());
        other.editor(&mut server);
        let _bar = panel(&mut server, &mut app, layer);
        let time = InputTime::now();
        let point = (16., 16.).into();
        server.nagi.pointer_absolute(time, point);
        server
            .nagi
            .pointer_button(0x110, ButtonState::Pressed, time);
        server.nagi.touch_down(1, 0, point, time);
        fullscreen(&mut server, true);
        server.nagi.refresh_input_targets();
        server
            .nagi
            .pointer_button(0x110, ButtonState::Released, time);
        server.nagi.touch_up(0, time);
        server.nagi.finish_touch_frame();
        app.sync(&mut server);
        assert!(app.events.press_serial.is_some());
        assert_eq!(app.events.button_releases, 1);
        assert_eq!(app.events.touch, expected);
    }
}

#[test]
fn fullscreen_revokes_only_the_hidden_panels_grant_and_press() {
    for source in [Some(Layer::Top), Some(Layer::Overlay), None] {
        let mut server = Server::new();
        let mut app = server.connect();
        let target = app.editor(&mut server);
        let destination = server.nagi.keyboard_root_surface();
        let editor = app.editor(&mut server);
        let original = server.nagi.keyboard_root_surface();
        assert_ne!(original, destination);
        let bar = source.map(|layer| panel(&mut server, &mut app, layer));
        let surface = if let Some((surface, _)) = &bar {
            click(&mut server, &mut app, (16., 16.));
            surface
        } else {
            app.bind::<wl_seat::WlSeat>()
                .get_keyboard(&app.queue.handle(), ());
            app.sync(&mut server);
            tap(&mut server, 30);
            app.sync(&mut server);
            &editor
        };
        let token = activation_token(&mut app, &mut server, surface);
        fullscreen(&mut server, true);
        assert_eq!(server.nagi.keyboard_root_surface(), original);
        app.bind::<XdgActivationV1>().activate(token, &target);
        app.sync(&mut server);
        if source == Some(Layer::Top) {
            assert_eq!(server.nagi.keyboard_root_surface(), original);
            fullscreen(&mut server, false);
            let (_, panel) = bar.unwrap();
            let stale = grab_menu(&mut app, &mut server, &panel);
            assert!(app.events.popup_done);
            assert!(server.nagi.popup_grab.is_none());
            stale.destroy();
            click(&mut server, &mut app, (16., 16.));
            grab_menu(&mut app, &mut server, &panel);
            assert!(server.nagi.popup_grab.is_some());
        } else {
            assert_eq!(server.nagi.keyboard_root_surface(), destination);
        }
    }
}
