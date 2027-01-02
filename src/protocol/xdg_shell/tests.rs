use crate::{
    config::Config,
    protocol::test_support::{Events, Server, presented},
    state::Nagi,
};
use smithay::{backend::input::InputTime, output::Output};
use std::time::{Duration, Instant};
use wayland_client::{
    Proxy,
    protocol::{wl_compositor, wl_subcompositor},
};
use wayland_protocols::xdg::shell::client::{xdg_toplevel, xdg_wm_base::XdgWmBase};

#[test]
fn default_column_width_negotiates_before_map_and_resets_after_resize() {
    for (setting, requested, mapped) in
        [(r#""40%""#, 310, 310), ("960", 960, 960), ("auto", 0, 128)]
    {
        let mut server = Server::new();
        let mut app = server.connect();
        let config = Config::for_test(&format!(
            "desktop {{ layout {{ default-column-width {setting}; }} }}"
        ));
        server.nagi.scene.layout.reload_options(config.layout);
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        xdg.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        assert_eq!(app.events.configured_width, requested);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        let id = server.nagi.scene.layout.focused_window().unwrap();
        let width = |server: &Server| server.nagi.scene.layout.target_size(id).unwrap().w;
        assert_eq!(width(&server), mapped);
        action(&mut server, "set-column-width", "420");
        assert_eq!(width(&server), 420);
        action(&mut server, "set-column-width", "reset");
        assert_eq!(width(&server), mapped);
    }
}

#[test]
fn leaving_maximize_before_mapping_restores_the_opening_request() {
    for (rule, width) in [("floating; height 64;", 0), ("width 420;", 420)] {
        let mut server = Server::new();
        let mut app = server.connect();
        server.nagi.scene.windows.rules = Config::for_test(&format!(
            "rules {{ window {{ rule {{ open {{ {rule} }} }} }} }}"
        ))
        .windows;
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        assert_eq!(app.events.configured_width, width);
        top.set_maximized();
        app.sync(&mut server);
        assert!(app.events.configured_width > width);
        top.unset_maximized();
        app.sync(&mut server);
        assert_eq!(app.events.configured_width, width);
    }
}

#[test]
fn floating_is_decided_at_map_from_rules_parent_and_current_limits() {
    let mut server = Server::new();
    let mut app = server.connect();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let wm = app.bind::<XdgWmBase>();
    let parent = compositor.create_surface(&q, ());
    let role = wm.get_xdg_surface(&parent, &q, ());
    let owner = role.get_toplevel(&q, ());
    parent.commit();
    app.sync(&mut server);
    parent.attach(Some(&app.buffer()), 0, 0);
    parent.commit();
    app.sync(&mut server);

    let disabled = "desktop { windows { open-floating #false; } }";
    let tiled = "rules { window { rule { open { floating #false; } } } }";
    for (settings, child, width, height, expected) in [
        ("", false, 0, 64, true),
        ("", false, 128, 64, true),
        ("", false, 128, 0, false),
        (disabled, false, 0, 64, false),
        (disabled, true, 0, 0, false),
        (
            "desktop { windows { open-floating #true; } }",
            false,
            0,
            0,
            true,
        ),
        (
            "desktop { windows { open-floating auto; } }",
            false,
            0,
            64,
            true,
        ),
        (
            "desktop { windows { open-floating #false; } }; rules { window { rule { open { floating auto; } } } }",
            false,
            0,
            64,
            true,
        ),
        (
            "desktop { windows { open-floating #true; } }; rules { window { rule { open { height 64; } } } }",
            false,
            0,
            0,
            true,
        ),
        (
            "rules { window { rule { open { floating; } }; rule { open { floating auto; } } } }",
            false,
            0,
            0,
            false,
        ),
        (tiled, true, 0, 64, false),
        (tiled, false, 0, 64, false),
        (
            "rules { window { rule { open { height 64; } } } }",
            false,
            0,
            0,
            false,
        ),
        (
            "rules { window { rule { open { floating; } } } }",
            false,
            0,
            0,
            true,
        ),
    ] {
        server.nagi.scene.windows.rules = if settings.is_empty() {
            Default::default()
        } else {
            Config::for_test(settings).windows
        };
        let root = compositor.create_surface(&q, ());
        let xdg = wm.get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        if child {
            top.set_parent(Some(&owner));
        }
        root.commit();
        app.sync(&mut server);
        top.set_min_size(width, height);
        top.set_max_size(width, height);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        let layout = &server.nagi.scene.layout;
        let id = layout.focused_window().unwrap();
        assert_eq!(
            layout.is_floating(id),
            expected,
            "{settings} {child} {width}x{height}"
        );
        top.set_min_size(0, 0);
        top.set_max_size(0, 0);
        root.commit();
        app.sync(&mut server);
        assert_eq!(server.nagi.scene.layout.is_floating(id), expected);
        top.destroy();
        xdg.destroy();
        root.destroy();
        app.sync(&mut server);
    }
}

#[test]
fn opening_modes_follow_the_rule_at_map_even_after_initial_configure() {
    use xdg_toplevel::State::{Fullscreen, Maximized};
    let mut server = Server::new();
    let mut app = server.connect();
    server.nagi.scene.windows.rules = Config::for_test(
        r#"rules { window {
            rule { match app-id=wide; open { maximized #true; } }
            rule { match app-id=movie; open { fullscreen #true; } }
        } }"#,
    )
    .windows;
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let wm = app.bind::<XdgWmBase>();
    let modes = |events: &Events| {
        let has = |mode: xdg_toplevel::State| {
            events
                .toplevel_states
                .as_chunks::<4>()
                .0
                .contains(&(mode as u32).to_ne_bytes())
        };
        (has(Maximized), has(Fullscreen))
    };
    for (initial, mapped, before, after) in [
        ("plain", "wide", (false, false), (true, false)),
        ("wide", "movie", (true, false), (false, true)),
        ("movie", "plain", (false, true), (false, false)),
    ] {
        let root = compositor.create_surface(&q, ());
        let xdg = wm.get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        top.set_app_id(initial.into());
        root.commit();
        app.sync(&mut server);
        assert_eq!(modes(&app.events), before);
        top.set_app_id(mapped.into());
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        assert_eq!(modes(&app.events), after);
        let scene = &server.nagi.scene;
        let id = scene.layout.focused_window().unwrap();
        assert_eq!(scene.windows.fullscreen(id), after.1);
        assert_eq!(scene.windows.covers_output(id), after.0 || after.1);
        top.destroy();
        xdg.destroy();
        root.destroy();
        app.sync(&mut server);
    }
}

#[test]
fn swiping_overview_keeps_a_background_windows_frame_clock_running() {
    let mut server = Server::new();
    let mut app = server.connect();
    let root = app.editor(&mut server);
    let surface = server.nagi.keyboard_root_surface().unwrap();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    assert!(
        server
            .nagi
            .execute_operation(
                &crate::operation::Operation::parse("focus-output", Some("right"), None, None)
                    .unwrap()
            )
            .applied()
    );
    assert!(server.nagi.overview_swipe_begin());
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &presented(&surface), None);
    }
    server.nagi.overview_swipe_update(120., 0);
    assert!(!server.nagi.scanout_settled(&other));
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
}

#[test]
fn pending_overview_and_video_commit_leave_a_third_output_idle() {
    let mut server = Server::new();
    let mut app = server.connect();
    let video = app.editor(&mut server);
    let add = |name: &str, x| {
        let output = Output::new(name.into(), server.output.physical_properties());
        output.change_current_state(
            server.output.current_mode(),
            None,
            None,
            Some((x, 0).into()),
        );
        output
    };
    let active = add("active", 800);
    let idle = add("idle", 1600);
    server.nagi.attach_secondary_output(&active);
    server.nagi.attach_secondary_output(&idle);
    assert!(
        server
            .nagi
            .execute_operation(
                &crate::operation::Operation::parse("focus-output", Some("active"), None, None)
                    .unwrap()
            )
            .applied()
    );
    assert!(server.nagi.overview_swipe_begin());
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &active, &idle] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &Default::default(), None);
    }
    server.nagi.overview_swipe_update(120., 0);
    assert!(server.nagi.scanout_settled(&server.output));
    video.attach(Some(&app.buffer()), 0, 0);
    video.damage(0, 0, 128, 64);
    video.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(!server.nagi.scanout_settled(&active));
    assert!(server.nagi.scanout_settled(&idle));
}

fn action(server: &mut Server, name: &str, arg: &str) {
    let action = crate::operation::Operation::parse(name, Some(arg), None, None).unwrap();
    assert!(
        server.nagi.execute_operation(&action).applied(),
        "{name} {arg}"
    );
}

#[test]
fn workspace_slide_keeps_departing_pixels_but_not_click_targets() {
    let mut server = Server::new();
    let mut app = server.connect();
    let root = app.editor(&mut server);
    let scene = &mut server.nagi.scene;
    scene.layout.options.animation_curve = crate::config::layout::AnimationCurve::Linear;
    scene.layout.options.animation_duration_ms = 1000;
    let first = scene
        .render_candidates_for(&server.output)
        .next()
        .unwrap()
        .bounds;
    let point = (first.loc + smithay::utils::Point::from((10, 10)))
        .to_f64()
        .to_logical(1.25);
    assert!(scene.hit(point).is_some());
    action(&mut server, "focus-workspace", "next");
    let scene = &mut server.nagi.scene;
    assert!(scene.hit(point).is_none());
    assert!(scene.render_candidates_for(&server.output).next().is_some());
    assert!(scene.hit(point).is_none());
    action(&mut server, "focus-workspace", "prev");
    assert!(server.nagi.scene.hit(point).is_some());
    action(&mut server, "focus-workspace", "next");
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    assert!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .next()
            .is_none()
    );
}

#[test]
fn destroying_the_focused_role_does_not_configure_its_surviving_xdg_surface() {
    for neighbor in [false, true] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut other;
        if neighbor {
            other = server.connect();
            other.editor(&mut server);
        }
        let previous = server.nagi.focused_window();
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        for remap in [false, true] {
            if remap {
                root.attach(None, 0, 0);
                root.commit();
                app.sync(&mut server);
                assert_eq!(server.nagi.focused_window(), previous);
            }
            root.commit();
            app.sync(&mut server);
            root.attach(Some(&app.buffer()), 0, 0);
            root.commit();
            app.sync(&mut server);
            assert_ne!(server.nagi.focused_window(), previous);
        }
        let before = app.events.surface_configures;
        top.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.focused_window(), previous);
        assert_eq!(app.events.surface_configures, before);
        xdg.destroy();
        app.sync(&mut server);
    }
}

#[test]
fn parked_unmap_retires_a_press_without_repainting() {
    use smithay::{backend::input::ButtonState, utils::Point};
    let mut server = Server::new();
    let mut app = server.connect();
    let root = app.editor(&mut server);
    let state = &mut server.nagi;
    let origin = state
        .scene
        .render_candidates_for(&server.output)
        .next()
        .unwrap()
        .origin;
    let point = origin.to_f64().to_logical(state.scene.scale()) + Point::from((16., 16.));
    let pointer = state.seat.get_pointer().unwrap();
    state.pointer_absolute(InputTime::now(), point);
    state.pointer_button(0x110, ButtonState::Pressed, InputTime::now());
    action(&mut server, "focus-workspace", "next");
    server.settle_motion();
    let state = &mut server.nagi;
    state.pointer_absolute(InputTime::now(), point + Point::from((1., 0.)));
    assert!(pointer.current_focus().is_some());
    state
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    state.finish_frame(Instant::now(), &server.output, &Default::default(), None);
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    let state = &mut server.nagi;
    state.pointer_absolute(InputTime::now(), point + Point::from((2., 0.)));
    assert!(pointer.current_focus().is_none());
    assert!(state.scanout_settled(&server.output));
    state.pointer_button(0x110, ButtonState::Released, InputTime::now());
}

#[test]
fn parked_dialog_only_redraws_the_overview_and_preserves_other_strips() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut other = server.connect();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let shell = app.bind::<XdgWmBase>();
    let parent = compositor.create_surface(&q, ());
    let role = shell.get_xdg_surface(&parent, &q, ());
    let top = role.get_toplevel(&q, ());
    parent.commit();
    app.sync(&mut server);
    parent.attach(Some(&app.buffer()), 0, 0);
    parent.commit();
    app.sync(&mut server);
    action(&mut server, "focus-workspace", "next");
    for _ in 0..4 {
        other.editor(&mut server);
    }
    let ws = server.nagi.scene.layout.active_workspace_id();
    let settle = |server: &mut Server| {
        server.settle_motion();
        server.nagi.scene.sync_outputs();
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), &server.output, &Default::default(), None);
    };
    for overview in [false, true] {
        if overview {
            server.nagi.scene.layout.options.animation_duration_ms = 0;
            action(&mut server, "set-overview", "on");
            assert!(server.nagi.scene.pan_overview(ws, -100.));
        }
        settle(&mut server);
        let pan = server.nagi.scene.overview.pan.get(&ws).copied();
        let dialog = compositor.create_surface(&q, ());
        let role = shell.get_xdg_surface(&dialog, &q, ());
        let child = role.get_toplevel(&q, ());
        child.set_parent(Some(&top));
        dialog.commit();
        app.sync(&mut server);
        dialog.attach(Some(&app.buffer()), 0, 0);
        dialog.commit();
        app.sync(&mut server);
        assert_eq!(server.nagi.scanout_settled(&server.output), !overview);
        settle(&mut server);
        child.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.scanout_settled(&server.output), !overview);
        assert_eq!(server.nagi.scene.overview.pan.get(&ws).copied(), pan);
    }
}

#[test]
fn destroying_a_background_role_only_redraws_a_displayed_workspace() {
    for hidden in [false, true] {
        let mut server = Server::new();
        let mut app = server.connect();
        let mut other = server.connect();
        let q = app.queue.handle();
        let root = app
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        root.commit();
        app.sync(&mut server);
        root.attach(Some(&app.buffer()), 0, 0);
        root.commit();
        app.sync(&mut server);
        if hidden {
            action(&mut server, "focus-workspace", "next");
        }
        let output = Output::new("other".into(), server.output.physical_properties());
        output.change_current_state(server.output.current_mode(), None, None, None);
        server.nagi.attach_secondary_output(&output);
        action(&mut server, "focus-output", "other");
        other.editor(&mut server);
        let focused = server.nagi.focused_window().unwrap();
        server.nagi.scene.sync_outputs();
        for o in [&server.output, &output] {
            server.nagi.scene.render_candidates_for(o).for_each(drop);
            server
                .nagi
                .finish_frame(Instant::now(), o, &Default::default(), None);
        }
        app.sync(&mut server);
        top.destroy();
        app.sync(&mut server);
        assert_eq!(server.nagi.focused_window(), Some(focused));
        assert!(server.nagi.scanout_settled(&output));
        assert_eq!(server.nagi.scanout_settled(&server.output), hidden);
    }
}

#[test]
fn floating_tree_reenters_after_fixed_geometry_outlives_a_child() {
    use smithay::reexports::wayland_server::Resource;
    let mut server = Server::new();
    let mut app = server.connect();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let root = compositor.create_surface(&q, ());
    let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
    let _top = xdg.get_toplevel(&q, ());
    root.commit();
    app.sync(&mut server);
    let child = compositor.create_surface(&q, ());
    let sub = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    sub.set_position(2000, 0);
    let buffer = app.buffer();
    child.attach(Some(&buffer), 0, 0);
    child.commit();
    xdg.set_window_geometry(2000, 0, 128, 64);
    root.attach(Some(&app.buffer()), 0, 0);
    root.commit();
    app.sync(&mut server);
    action(&mut server, "set-floating", "on");
    server.settle_motion();
    let output = server.output.clone();
    for background in [false, true] {
        if background {
            let other = Output::new("other".into(), output.physical_properties());
            other.change_current_state(output.current_mode(), None, None, None);
            server.nagi.attach_secondary_output(&other);
            action(&mut server, "focus-output", "other");
        }
        server.nagi.scene.sync_outputs();
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 1);
        child.attach(None, 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        server.nagi.scene.sync_outputs();
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 0);
        server
            .nagi
            .finish_frame(Instant::now(), &output, &Default::default(), None);
        app.sync(&mut server);
        app.events.membership.clear();
        child.attach(Some(&buffer), 0, 0);
        child.commit();
        root.commit();
        app.sync(&mut server);
        assert!(!server.nagi.scanout_settled(&output));
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert!(app.events.membership.contains(&(child.clone(), true)));
        assert_eq!(server.nagi.scene.render_candidates_for(&output).count(), 1);
        if !background {
            let id = server.nagi.focused_window().unwrap();
            let scene = &server.nagi.scene;
            let anchor = scene.layout.geometry(id).unwrap().loc;
            let hit = scene
                .hit(anchor + smithay::utils::Point::from((64., 32.)))
                .unwrap();
            assert_eq!(hit.surface.id().protocol_id(), child.id().protocol_id());
        }
    }
}

#[test]
fn hidden_geometry_and_parented_dialog_use_their_own_stack_during_overview() {
    let mut server = Server::new();
    let mut app = server.connect();
    let q = app.queue.handle();
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let shell = app.bind::<XdgWmBase>();
    let root = compositor.create_surface(&q, ());
    let xdg = shell.get_xdg_surface(&root, &q, ());
    let top = xdg.get_toplevel(&q, ());
    root.commit();
    app.sync(&mut server);
    root.attach(Some(&app.buffer()), 0, 0);
    root.commit();
    app.sync(&mut server);
    let parent = server.nagi.focused_window().unwrap();
    action(&mut server, "focus-workspace", "next");
    let other = Output::new("other".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    action(&mut server, "focus-output", "other");
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    server.nagi.scene.sync_outputs();
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &Default::default(), None);
    }
    action(&mut server, "set-overview", "on");
    let epoch = server.nagi.scene.geometry_epoch();
    xdg.set_window_geometry(4, 4, 120, 56);
    root.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    server
        .nagi
        .scene
        .render_candidates_for(&other)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &other, &Default::default(), None);
    let dialog = compositor.create_surface(&q, ());
    let role = shell.get_xdg_surface(&dialog, &q, ());
    let child = role.get_toplevel(&q, ());
    child.set_parent(Some(&top));
    dialog.commit();
    app.sync(&mut server);
    dialog.attach(Some(&app.buffer()), 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&other));
    assert!(server.nagi.scene.overview.open());
    assert_eq!(server.nagi.scene.output(), Some(&other));
    assert!(server.nagi.scanout_settled(&server.output));
    let epoch = server.nagi.scene.geometry_epoch();
    let sub = compositor.create_surface(&q, ());
    let _role = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&sub, &dialog, &q, ());
    sub.attach(Some(&app.buffer()), 0, 0);
    sub.commit();
    dialog.commit();
    app.sync(&mut server);
    assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
    dialog.attach(None, 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    child.set_parent(Some(&top));
    dialog.commit();
    app.sync(&mut server);
    dialog.attach(Some(&app.buffer()), 0, 0);
    dialog.commit();
    app.sync(&mut server);
    assert!(server.nagi.focus_window_by_id(parent));
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        2
    );
}

#[test]
fn reactivating_a_tab_supersedes_a_resize_acked_without_a_commit() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut other = server.connect();
    let root = app.editor(&mut server);
    let id = server.nagi.focused_window().unwrap();
    other.editor(&mut server);
    action(&mut server, "consume-or-expel", "prev");
    action(&mut server, "set-column-display", "tabbed");
    app.sync(&mut server);
    root.commit();
    app.sync(&mut server);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    action(&mut server, "set-column-width", "400");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 400);
    // Flush the ack, but like a frame-paced terminal, don't commit it yet.
    app.sync(&mut server);
    action(&mut server, "set-column-width", "660");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 400);
    assert!(server.nagi.focus_window_by_id(id));
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 660);
    assert_eq!(app.events.frames, 0);
    action(&mut server, "set-column-width", "520");
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 520);
}

#[test]
fn hidden_tab_ack_releases_the_latest_size_but_callbacks_wait_for_visibility() {
    let mut server = Server::new();
    let mut app = server.connect();
    let mut other = server.connect();
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    let root = app.editor(&mut server);
    let id = server.nagi.focused_window().unwrap();
    let surface = server.nagi.keyboard_root_surface().unwrap();
    other.editor(&mut server);
    action(&mut server, "consume-or-expel", "prev");
    action(&mut server, "set-column-display", "tabbed");
    action(&mut server, "set-column-width", "321");
    action(&mut server, "set-column-width", "456");
    server.nagi.scene.sync_outputs();
    let visible = server.nagi.keyboard_root_surface().unwrap();
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&visible), None);
    app.sync(&mut server);
    assert_ne!(app.events.configured_width, 456);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    assert_eq!(app.events.configured_width, 456);
    assert!(server.nagi.scanout_settled(&server.output));
    action(&mut server, "focus-workspace", "next");
    server.nagi.scene.sync_outputs();
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        0
    );
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &Default::default(), None);
    root.commit();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 0);
    assert!(server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.focus_window_by_id(id));
    server.nagi.scene.sync_outputs();
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&surface), None);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
}

#[test]
fn redrawing_another_output_does_not_block_a_static_windows_callback() {
    let mut server = Server::new();
    let mut app = server.connect();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(server.output.current_mode(), None, None, None);
    server.nagi.attach_secondary_output(&other);
    let root = app.editor(&mut server);
    server.settle_motion();
    server.nagi.scene.sync_outputs();
    let surface = server
        .nagi
        .seat
        .get_keyboard()
        .unwrap()
        .current_focus()
        .unwrap();
    let states = presented(&surface);
    for output in [&server.output, &other] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &states, None);
    }
    server.nagi.request_output_redraw(&other);
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server.nagi.cancel_frame_timer();
    root.frame(&app.queue.handle(), true);
    root.commit();
    app.sync(&mut server);
    server
        .events
        .dispatch(Duration::from_millis(40), &mut server.nagi)
        .unwrap();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server
        .nagi
        .scene
        .render_candidates_for(&server.output)
        .for_each(drop);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &states, None);
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 2);
}

#[test]
fn buffer_updates_wake_only_the_owner_and_configure_without_mapping_stays_idle() {
    let mut server = Server::new();
    let mut app = server.connect();
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    let root = app.editor(&mut server);
    let first = server.nagi.keyboard_root_surface().unwrap();
    assert!(
        server
            .nagi
            .execute_operation(
                &crate::operation::Operation::parse("focus-output", Some("right"), None, None)
                    .unwrap()
            )
            .applied()
    );
    let second = app.editor(&mut server);
    let second_surface = server.nagi.keyboard_root_surface().unwrap();
    server.settle_motion();
    let q = app.queue.handle();
    let child = app
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let sub = app
        .bind::<wl_subcompositor::WlSubcompositor>()
        .get_subsurface(&child, &root, &q, ());
    sub.set_desync();
    child.attach(Some(&app.buffer()), 0, 0);
    child.commit();
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    for (output, surface) in [(&server.output, &first), (&other, &second_surface)] {
        server
            .nagi
            .scene
            .render_candidates_for(output)
            .for_each(drop);
        server
            .nagi
            .finish_frame(Instant::now(), output, &presented(surface), None);
    }
    let pending = app
        .bind::<wl_compositor::WlCompositor>()
        .create_surface(&q, ());
    let xdg = app.bind::<XdgWmBase>().get_xdg_surface(&pending, &q, ());
    xdg.get_toplevel(&q, ());
    pending.commit();
    app.sync(&mut server);
    assert!(server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    root.attach(Some(&app.buffer()), 0, 0);
    root.damage(0, 0, 128, 64);
    root.commit();
    second.frame(&q, true);
    second.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    server.dispatch_tick();
    app.sync(&mut server);
    assert_eq!(app.events.frames, 1);
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    assert!(server.nagi.scanout_settled(&server.output));
    child.attach(Some(&app.buffer()), 0, 0);
    child.damage(0, 0, 128, 64);
    child.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    sub.destroy();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
    assert!(server.nagi.scanout_settled(&other));
    server
        .nagi
        .finish_frame(Instant::now(), &server.output, &presented(&first), None);
    root.attach(None, 0, 0);
    root.commit();
    app.sync(&mut server);
    assert!(!server.nagi.scanout_settled(&server.output));
}

#[test]
fn reconfiguration_preserves_membership_and_last_draw_until_replaced() {
    let mut server = Server::new();
    let mut app = server.connect();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let root = app.editor(&mut server);
    let output = &server.output;
    let state = &mut server.nagi;
    state.scene.sync_outputs();
    assert_eq!(state.scene.render_candidates_for(output).count(), 1);
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root.clone(), true)]);
    app.events.membership.clear();

    let output = &server.output;
    let state = &mut server.nagi;
    output.change_current_state(None, None, Some(smithay::output::Scale::Integer(2)), None);
    state.set_output(output);
    assert!(
        state
            .execute_operation(
                &crate::operation::Operation::parse("focus-workspace", Some("next"), None, None)
                    .unwrap()
            )
            .applied()
    );
    state.scene.advance(Instant::now() + Duration::from_secs(1));
    state.scene.sync_outputs();
    assert_eq!(state.scene.callback_windows(output).count(), 1);
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root, false)]);

    let scene = &mut server.nagi.scene;
    assert_eq!(scene.render_candidates_for(&server.output).count(), 0);
    assert_eq!(scene.callback_windows(&server.output).count(), 0);
    assert_eq!(scene.take_feedback_windows(&server.output).count(), 1);
    assert_eq!(scene.take_feedback_windows(&server.output).count(), 0);
}

#[test]
fn child_membership_tracks_local_commits_even_before_the_first_draw() {
    let mut server = Server::new();
    let mut app = server.connect();
    server
        .output
        .create_global::<Nagi>(&server.display.handle());
    app.sync(&mut server);
    let _output = app.bind::<wayland_client::protocol::wl_output::WlOutput>();
    let q = app.queue.handle();
    let root = app.editor(&mut server);
    let compositor = app.bind::<wl_compositor::WlCompositor>();
    let subs = app.bind::<wl_subcompositor::WlSubcompositor>();
    let child = |x| {
        let surface = compositor.create_surface(&q, ());
        let role = subs.get_subsurface(&surface, &root, &q, ());
        role.set_position(x, 0);
        surface.attach(Some(&app.buffer()), 0, 0);
        surface.commit();
        (surface, role)
    };
    // The distant sibling holds the tree bounds fixed throughout the moves.
    let _anchor = child(2000);
    let (moving, role) = child(1000);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(root.clone(), true)]);
    for (x, entered) in [(10, true), (1000, false), (20, true)] {
        app.events.membership.clear();
        role.set_position(x, 0);
        root.commit();
        root.commit();
        app.sync(&mut server);
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert_eq!(app.events.membership, [(moving.clone(), entered)]);
    }
    assert_eq!(
        server
            .nagi
            .scene
            .render_candidates_for(&server.output)
            .count(),
        1
    );
    // A tick on another output must not subsume local tree changes here.
    let other = Output::new("second".into(), server.output.physical_properties());
    other.change_current_state(
        server.output.current_mode(),
        None,
        None,
        Some((800, 0).into()),
    );
    server.nagi.attach_secondary_output(&other);
    let focus = |server: &mut Server, direction| {
        assert!(
            server
                .nagi
                .execute_operation(
                    &crate::operation::Operation::parse(
                        "focus-output",
                        Some(direction),
                        None,
                        None
                    )
                    .unwrap()
                )
                .applied()
        );
    };
    focus(&mut server, "right");
    server.nagi.scene.layout.options.animation_duration_ms = 200;
    assert!(server.nagi.set_overview(Some(true)));
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    app.events.membership.clear();
    let at = Instant::now() + server.nagi.scene.period();
    assert!(server.nagi.scene.advance(at));
    role.set_position(1000, 0);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership, [(moving.clone(), false)]);
    server.nagi.dismiss_overview();
    focus(&mut server, "left");
    role.set_position(20, 0);
    root.commit();
    app.sync(&mut server);
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert_eq!(app.events.membership.last(), Some(&(moving.clone(), true)));
    // A workspace switch supersedes pending tree work in the same batch.
    server.nagi.scene.layout.options.animation_duration_ms = 0;
    role.set_position(1000, 0);
    root.commit();
    app.sync(&mut server);
    assert!(
        server
            .nagi
            .execute_operation(
                &crate::operation::Operation::parse("focus-workspace", Some("next"), None, None)
                    .unwrap()
            )
            .applied()
    );
    app.events.membership.clear();
    server.nagi.scene.sync_outputs();
    app.sync(&mut server);
    assert!(app.events.membership.contains(&(root, false)));
    assert!(app.events.membership.contains(&(moving, false)));
}
