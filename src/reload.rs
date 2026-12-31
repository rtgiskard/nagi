use crate::{Nagi, Result, config};

/// Parse and apply the active configuration without touching session startup.
/// Parsing and XKB validation happen before any live object is changed; backend
/// output probing is also transactional and leaves its old config on failure.
pub(crate) fn apply(state: &mut Nagi) -> Result<()> {
    let mut config = config::Config::load()?;
    let keymap = config.compile_keymap()?;

    // Output probing can fail (for example while a connector disappears). The
    // backend hook commits its config only after a successful reprobe.
    let repeat_rate = i32::from(config.input.keyboard.repeat_rate);
    let repeat_delay = i32::from(config.input.keyboard.repeat_delay);

    let keyboard_handle = state
        .seat
        .get_keyboard()
        .ok_or("seat keyboard is unavailable")?;
    state.reload_backend_config(config.take_runtime().backend)?;
    // Do not reopen XKB files after the backend transaction has succeeded.
    keyboard_handle.set_keymap_from_string(
        state,
        keymap.get_as_string(smithay::input::keyboard::xkb::KEYMAP_FORMAT_TEXT_V1),
    )?;
    keyboard_handle.change_repeat_info(repeat_rate, repeat_delay);

    state.keybinds = std::mem::take(&mut config.keybinds).with_navigation();
    state.cancel_key_repeat();
    state.environment = config.environment;
    state.cursor_config = config.cursor;
    if state.direct_session() {
        state.reload_devices();
    }
    if let Some(crate::backend::Backend::Drm(direct)) = &mut state.backend {
        direct.reload_cursor(&state.cursor_config);
    }

    state
        .scene
        .layout
        .reload_options(config.layout, config.workspaces.empty_above_first);
    state.scene.overview.options = config.overview;
    let output_ids: Vec<_> = state
        .scene
        .outputs()
        .filter_map(|output| state.scene.output_id(output).cloned())
        .collect();
    for output in output_ids {
        state.resize_output(&output);
    }
    state.scene.windows.rules = config.windows;
    let windows: Vec<_> = state.scene.windows.ids().collect();
    for id in windows {
        let floating = state.scene.layout.is_floating(id);
        state.scene.windows.refresh_policy(id, floating);
    }
    state.scene.invalidate_layout();
    state.desktop_changed();
    state.request_redraw();
    Ok(())
}
