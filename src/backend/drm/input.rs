use smithay::reexports::input::{
    self, Device, DeviceCapability, DragLockState, ScrollButtonLockState, SendEventsMode,
};

use crate::config::input::{AccelProfile, ClickMethod, Input, ScrollMethod, TapButtonMap};

// Classify once on hotplug. The caller keeps the scroll factor for axis events.
pub(super) fn configure(device: &mut Device, config: &Input) -> f64 {
    macro_rules! set {
        ($name:literal, $setter:ident, $value:expr $(,)?) => {
            if let Some(value) = $value
                && let Err(error) = device.$setter(value)
            {
                eprintln!("nagi: {}: cannot set {}: {error:?}", device.name(), $name);
            }
        };
    }

    let is_tablet = device.has_capability(DeviceCapability::TabletTool);
    if is_tablet || device.has_capability(DeviceCapability::Touch) {
        let absolute = if is_tablet {
            let tablet = &config.tablet;
            set!("left-handed", config_left_handed_set, tablet.left_handed);
            &tablet.absolute
        } else {
            &config.touch
        };
        set!(
            "off",
            config_send_events_set_mode,
            send_events(absolute.off, None)
        );
        set!(
            "calibration-matrix",
            config_calibration_set_matrix,
            absolute.calibration_matrix
        );
        return 1.0;
    }
    if !device.has_capability(DeviceCapability::Pointer) {
        return 1.0;
    }

    // SAFETY: this device comes from the direct backend's udev-backed libinput
    // context. The handle uses that same context and stays on this thread.
    let udev = unsafe { device.udev_device() };
    let tagged = |key: &str| {
        udev.as_ref()
            .is_some_and(|dev| dev.property_value(key).is_some())
    };
    let is_touchpad = device.config_tap_finger_count() > 0 || tagged("ID_INPUT_TOUCHPAD");
    let (pointer, external_mouse) = if is_touchpad {
        let pad = &config.touchpad;
        set!("tap", config_tap_set_enabled, pad.tap);
        set!("drag", config_tap_set_drag_enabled, pad.drag);
        set!(
            "drag-lock",
            config_tap_set_drag_lock_enabled,
            pad.drag_lock.map(|lock| if lock {
                DragLockState::EnabledTimeout
            } else {
                DragLockState::Disabled
            }),
        );
        set!("dwt", config_dwt_set_enabled, pad.dwt);
        set!(
            "tap-button-map",
            config_tap_set_button_map,
            pad.tap_button_map.map(|map| match map {
                TapButtonMap::LeftRightMiddle => input::TapButtonMap::LeftRightMiddle,
                TapButtonMap::LeftMiddleRight => input::TapButtonMap::LeftMiddleRight,
            }),
        );
        set!(
            "click-method",
            config_click_set_method,
            pad.click_method.map(|method| match method {
                ClickMethod::Clickfinger => input::ClickMethod::Clickfinger,
                ClickMethod::ButtonAreas => input::ClickMethod::ButtonAreas,
            }),
        );
        (&pad.pointer, pad.disabled_on_external_mouse)
    } else if tagged("ID_INPUT_POINTINGSTICK") {
        (&config.trackpoint, None)
    } else if tagged("ID_INPUT_TRACKBALL") {
        (&config.trackball, None)
    } else {
        (&config.mouse, None)
    };

    set!(
        "send-events (off / disabled-on-external-mouse)",
        config_send_events_set_mode,
        send_events(pointer.off, external_mouse),
    );
    set!(
        "accel-profile",
        config_accel_set_profile,
        pointer.accel_profile.map(|profile| match profile {
            AccelProfile::Adaptive => input::AccelProfile::Adaptive,
            AccelProfile::Flat => input::AccelProfile::Flat,
        }),
    );
    set!("accel-speed", config_accel_set_speed, pointer.accel_speed);
    set!("left-handed", config_left_handed_set, pointer.left_handed);
    set!(
        "middle-emulation",
        config_middle_emulation_set_enabled,
        pointer.middle_emulation,
    );
    set!(
        "natural-scroll",
        config_scroll_set_natural_scroll_enabled,
        pointer.natural_scroll,
    );
    set!(
        "scroll-method",
        config_scroll_set_method,
        pointer.scroll_method.map(|method| match method {
            ScrollMethod::NoScroll => input::ScrollMethod::NoScroll,
            ScrollMethod::TwoFinger => input::ScrollMethod::TwoFinger,
            ScrollMethod::Edge => input::ScrollMethod::Edge,
            ScrollMethod::OnButtonDown => input::ScrollMethod::OnButtonDown,
        }),
    );
    if pointer.scroll_button.is_some() || pointer.scroll_button_lock.is_some() {
        if device.config_scroll_method() == Some(input::ScrollMethod::OnButtonDown) {
            set!(
                "scroll-button",
                config_scroll_set_button,
                pointer.scroll_button,
            );
            set!(
                "scroll-button-lock",
                config_scroll_set_button_lock,
                pointer.scroll_button_lock.map(|lock| if lock {
                    ScrollButtonLockState::Enabled
                } else {
                    ScrollButtonLockState::Disabled
                }),
            );
        } else {
            eprintln!(
                "nagi: {}: scroll-button and scroll-button-lock require on-button-down scrolling",
                device.name()
            );
        }
    }
    pointer.scroll_factor.unwrap_or(1.0)
}

fn send_events(off: Option<bool>, external_mouse: Option<bool>) -> Option<SendEventsMode> {
    match (off, external_mouse) {
        (Some(true), _) => Some(SendEventsMode::DISABLED),
        (_, Some(true)) => Some(SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE),
        (None, None) => None,
        _ => Some(SendEventsMode::ENABLED),
    }
}

#[cfg(test)]
mod tests {
    use super::{SendEventsMode, send_events};

    #[test]
    fn explicit_off_overrides_conditional_touchpad_disable() {
        assert_eq!(send_events(None, None), None);
        assert_eq!(
            send_events(Some(false), None),
            Some(SendEventsMode::ENABLED)
        );
        assert_eq!(
            send_events(Some(false), Some(true)),
            Some(SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE)
        );
        assert_eq!(
            send_events(Some(true), Some(true)),
            Some(SendEventsMode::DISABLED)
        );
    }
}
