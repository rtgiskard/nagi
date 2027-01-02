use crate::{Nagi, Result, config};

/// Parse and apply the active configuration without touching session startup.
/// Parsing and XKB validation happen before any live object is changed; backend
/// output probing is also transactional and leaves its old config on failure.
pub(crate) fn apply(state: &mut Nagi) -> Result<()> {
    apply_config(state, config::Config::load()?)
}

fn apply_config(state: &mut Nagi, mut config: config::Config) -> Result<()> {
    let keymap = smithay::input::keyboard::KeymapFile::new(&config.compile_keymap()?);

    // Output probing can fail (for example while a connector disappears). The
    // backend hook commits its config only after a successful reprobe.
    let repeat_rate = i32::from(config.input.keyboard.repeat_rate);
    let repeat_delay = i32::from(config.input.keyboard.repeat_delay);

    let keyboard_handle = state
        .seat
        .get_keyboard()
        .ok_or("seat keyboard is unavailable")?;
    state.reload_backend_config(config.take_runtime().backend)?;
    // Replacing even an identical keymap resets the active group and locked
    // modifiers. Compare compiled contents so edits to XKB files still apply.
    if keyboard_handle.keymap_file().id() != keymap.id() {
        keyboard_handle.set_keymap_from_keymap_file(state, keymap)?;
    }
    if keyboard_handle.repeat_info() != (repeat_rate, repeat_delay) {
        keyboard_handle.change_repeat_info(repeat_rate, repeat_delay);
    }

    state.keybinds = std::mem::take(&mut config.keybinds).with_defaults();
    state.cancel_key_repeat();
    state.environment = config.environment.into();
    if state.direct_session() {
        state.reload_devices();
    }
    if state.cursor_config != config.cursor {
        state.cursor_config = config.cursor;
        if let Some(crate::backend::Backend::Drm(direct)) = &mut state.backend {
            direct.reload_cursor(&state.cursor_config);
        }
    }

    let layout = &mut state.scene.layout;
    let workspaces = layout.empty_above_first != config.workspaces.empty_above_first;
    let indicator = layout.options.tab_indicator != config.layout.tab_indicator;
    layout.empty_above_first = config.workspaces.empty_above_first;
    let overview = state.scene.overview.visible()
        && (state.scene.overview.options != config.overview
            || layout.options.insert_hint != config.layout.insert_hint);
    state.scene.overview.options = config.overview;
    let reflow = layout.reload_options(config.layout);
    if reflow {
        // Tiled resizing uses the total displacement from the old rectangle.
        // Floating drags use the work area, independent of tiling margins.
        if !layout.floating_active() {
            state.cancel_window_drag();
        }
        let output_ids: Vec<_> = state.scene.output_ids().cloned().collect();
        for output in output_ids {
            state.resize_output(&output);
        }
    }
    if indicator {
        state.scene.refresh_slide_tabs();
    }
    let mut style = false;
    if state.scene.windows.rules != config.windows {
        state.scene.windows.rules = config.windows;
        // Unmapped windows pick up the current rules when they enter layout.
        for (id, floating) in state.scene.layout.window_members() {
            style |= state.scene.windows.refresh_policy(id, floating);
        }
    }
    if state.scene.layer_rules != config.layers {
        state.scene.layer_rules = config.layers;
        let outputs: Vec<_> = state.scene.outputs().cloned().collect();
        for output in &outputs {
            let fullscreen = state.scene.fullscreen_for(output);
            let change =
                state
                    .scene
                    .layers
                    .reload_for(output, fullscreen, &state.scene.layer_rules);
            if change.keyboard && state.scene.is_active_output(output) {
                if change.pointer {
                    state.scene.invalidate_surface_input();
                    state.invalidate_pointer();
                }
                state.refresh_keyboard_root(smithay::utils::SERIAL_COUNTER.next_serial());
            }
            if change.redraw {
                state.request_output_redraw(output);
            }
        }
    }
    if reflow || workspaces {
        state.desktop_changed();
    } else if style {
        state.nagi_shell.catalog_changed();
    }
    if reflow || style {
        state.scene.invalidate_layout();
        state.invalidate_pointer();
        state.request_redraw();
    } else {
        if overview || (workspaces && state.scene.overview.visible()) {
            state.redraw_active_placement();
        }
        if indicator {
            state.request_redraw();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::test_support::Server;
    use smithay::backend::input::{InputTime, KeyState, Keycode};

    #[test]
    fn reloading_shortcut_defaults_preserves_explicit_bindings_and_unbinds() {
        use KeyState::{Pressed, Released};
        use wayland_client::protocol::wl_seat::WlSeat;

        let mut server = Server::new();
        let mut app = server.connect();
        app.bind::<WlSeat>().get_keyboard(&app.queue.handle(), ());
        app.editor(&mut server);
        for (settings, forwarded) in [
            ("Mod+Left focus-column next; defaults #false", Some(106)),
            ("defaults #true; Mod+Left unbind", Some(105)),
            ("defaults #false; Mod+Right focus-column prev", Some(105)),
            ("", None),
        ] {
            let config = config::Config::for_test(&format!("keybinds {{ {settings}\n}}"));
            apply_config(&mut server.nagi, config).unwrap();
            app.events.keys.clear();
            // Hold Super while tapping Left and Right. Only unbound keys reach the client.
            for (code, state) in [
                (125u32, Pressed),
                (105, Pressed),
                (105, Released),
                (106, Pressed),
                (106, Released),
                (125, Released),
            ] {
                server.nagi.process_keyboard_event(
                    Keycode::from(code + 8),
                    state,
                    InputTime::now(),
                );
            }
            app.sync(&mut server);
            if let Some(key) = forwarded {
                assert_eq!(app.events.keys, [125, key, key, 125], "{settings}");
            } else {
                assert_eq!(app.events.keys, [125, 125], "{settings}");
            }
        }
    }

    #[test]
    fn repeat_reload_reaches_only_the_current_input_method_grab() {
        use wayland_client::Proxy;
        let mut server = Server::new();
        let mut ime = server.connect();
        let (method, _) = ime.input_method();
        let first = method.grab_keyboard(&ime.queue.handle(), ());
        ime.sync(&mut server);
        ime.events.grab_repeats.clear();
        let mut config = config::Config::default();
        config.input.keyboard.repeat_rate = 23;
        config.input.keyboard.repeat_delay = 425;
        apply_config(&mut server.nagi, config).unwrap();
        let second = method.grab_keyboard(&ime.queue.handle(), ());
        ime.sync(&mut server);
        let mut config = config::Config::default();
        config.input.keyboard.repeat_rate = 0;
        config.input.keyboard.repeat_delay = 410;
        apply_config(&mut server.nagi, config).unwrap();
        ime.sync(&mut server);
        assert_eq!(
            ime.events.grab_repeats,
            [
                (first.id().protocol_id(), 23, 425),
                (second.id().protocol_id(), 23, 425),
                (second.id().protocol_id(), 0, 410)
            ]
        );
    }

    #[test]
    fn updating_repeat_settings_keeps_locked_modifiers() {
        let mut server = Server::new();
        let state = &mut server.nagi;
        let keyboard = state.seat.get_keyboard().unwrap();
        for event in [KeyState::Pressed, KeyState::Released] {
            state.process_keyboard_event(Keycode::from(66u32), event, InputTime::now());
        }
        assert!(keyboard.modifier_state().caps_lock);
        let mut config = config::Config::default();
        config.input.keyboard.repeat_delay = 425;
        apply_config(state, config).unwrap();
        assert_eq!(keyboard.repeat_info().1, 425);
        assert!(keyboard.modifier_state().caps_lock);
    }

    #[test]
    fn reloading_future_preferences_keeps_a_resize_but_new_margins_end_it() {
        use smithay::backend::input::ButtonState;
        let mut server = Server::new();
        let mut app = server.connect();
        app.editor(&mut server);
        let state = &mut server.nagi;
        let now = InputTime::now();
        let logo = Keycode::from(133u32);
        let root = state.keyboard_root_surface().unwrap();
        let point = state
            .scene
            .surface_mapping(&root)
            .unwrap()
            .global((90., 32.).into());
        state.pointer_absolute(now, point);
        state.process_keyboard_event(logo, KeyState::Pressed, now);
        state.pointer_button(0x111, ButtonState::Pressed, now);
        assert!(state.resizing());
        let preferences = || {
            config::Config::for_test(
                "desktop { layout { animation-duration-ms 0; preset-column-widths 300 500; } }",
            )
        };
        let initial = state.scene.layout.active_width().unwrap();
        state.finish_frame(
            std::time::Instant::now(),
            &server.output,
            &crate::protocol::test_support::presented(&root),
            None,
        );
        apply_config(state, preferences()).unwrap();
        assert!(state.scanout_settled(&server.output));
        state.pointer_absolute(now, (point.x + 20., point.y).into());
        assert_ne!(state.scene.layout.active_width().unwrap(), initial);
        let mut margins = preferences();
        margins.layout.gaps += 10;
        apply_config(state, margins).unwrap();
        assert!(!state.resizing());
        let reflowed = state.scene.layout.active_width();
        state.pointer_absolute(now, (point.x + 80., point.y).into());
        state.pointer_button(0x111, ButtonState::Released, now);
        state.process_keyboard_event(logo, KeyState::Released, now);
        assert_eq!(state.scene.layout.active_width(), reflowed);
    }

    #[test]
    fn a_new_higher_launcher_does_not_interrupt_an_existing_edit() {
        use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::Layer;
        let mut server = Server::new();
        let mut app = server.connect();
        let rules = |namespace: &str| {
            config::Config::for_test(&format!(
                r#"rules {{ layer {{ rule {{ match namespace="{namespace}"; focus-on-type-in-overview; }} }} }}"#
            ))
        };
        apply_config(&mut server.nagi, rules("^first$")).unwrap();
        let _first = app.on_demand(&mut server, Layer::Top, "first");
        let _other = app.on_demand(&mut server, Layer::Overlay, "second");
        assert!(server.nagi.set_overview(Some(true)));
        let type_key = |server: &mut Server| {
            for event in [KeyState::Pressed, KeyState::Released] {
                server
                    .nagi
                    .process_keyboard_event(Keycode::from(38u32), event, InputTime::now());
            }
        };
        type_key(&mut server);
        let first = server.nagi.keyboard_root_surface().unwrap();
        apply_config(&mut server.nagi, rules(".*")).unwrap();
        assert_eq!(server.nagi.keyboard_root_surface(), Some(first.clone()));
        apply_config(&mut server.nagi, rules("^second$")).unwrap();
        assert!(server.nagi.keyboard_root_surface().is_none());
        type_key(&mut server);
        assert_ne!(server.nagi.keyboard_root_surface().unwrap(), first);
    }

    #[test]
    fn reloading_rules_distinguishes_hidden_tiles_and_active_floats() {
        use crate::layout::Selection;

        let mut server = Server::new();
        let mut peer = server.connect();
        peer.editor(&mut server);
        let first = server.nagi.scene.layout.focused_window().unwrap();
        peer.editor(&mut server);
        let second = server.nagi.scene.layout.focused_window().unwrap();
        assert_ne!(first, second);
        server.nagi.scene.layout.toggle_floating();
        assert!(server.nagi.scene.layout.switch_workspace(
            crate::layout::WorkspaceTarget::Relative(crate::layout::Step::Next),
            Some(Selection::Window)
        ));

        let config = config::Config::for_test(
            "rules { window {\n            rule { opacity 0.5; }\n            rule { match floating=#true; opacity 0.75; }\n        } }",
        );
        apply_config(&mut server.nagi, config).unwrap();

        assert_eq!(
            server.nagi.scene.windows.render_window(first).1.opacity,
            0.5
        );
        assert_eq!(
            server.nagi.scene.windows.render_window(second).1.opacity,
            0.75
        );
    }
}
