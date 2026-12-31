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

    state.keybinds = std::mem::take(&mut config.keybinds).with_navigation();
    state.cancel_key_repeat();
    state.environment = config.environment;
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
    let reflow = layout.options != config.layout
        || layout.empty_above_first != config.workspaces.empty_above_first;
    if reflow {
        layout.reload_options(config.layout, config.workspaces.empty_above_first);
        let output_ids: Vec<_> = state
            .scene
            .outputs()
            .filter_map(|output| state.scene.output_id(output).cloned())
            .collect();
        for output in output_ids {
            state.resize_output(&output);
        }
    }
    let overview = state.scene.overview.options != config.overview;
    state.scene.overview.options = config.overview;
    let mut style = false;
    if state.scene.windows.rules != config.windows {
        state.scene.windows.rules = config.windows;
        // Unmapped windows pick up the current rules when they enter layout.
        for (id, floating) in state.scene.layout.window_members() {
            style |= state.scene.windows.refresh_policy(id, floating);
        }
    }
    if reflow || style || overview {
        state.invalidate_scene();
        state.request_redraw();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ime::tests::Server;
    use smithay::backend::input::{InputTime, KeyState, Keycode};

    #[test]
    fn updating_repeat_settings_keeps_locked_modifiers() {
        let (mut server, _, _) = Server::new();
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
    fn reloading_rules_distinguishes_hidden_tiles_and_active_floats() {
        use crate::layout::Transfer;

        let (mut server, mut peer, _) = Server::new();
        peer.editor(&mut server);
        let first = server.nagi.scene.layout.focused_window().unwrap();
        peer.editor(&mut server);
        let second = server.nagi.scene.layout.focused_window().unwrap();
        assert_ne!(first, second);
        server.nagi.scene.layout.toggle_floating();
        assert!(
            server
                .nagi
                .scene
                .layout
                .switch_workspace(crate::layout::WorkspaceTarget::Down, Transfer::Window)
        );

        let config = config::Config::for_test(
            "windows {\n            rule { opacity 0.5; }\n            rule { match floating=#true; opacity 0.75; }\n        }",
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
