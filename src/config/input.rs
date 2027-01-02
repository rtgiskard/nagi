use miette::Result;
use smithay::input::keyboard::XkbConfig;

use super::{
    decode::{Decoder, Group, Setting},
    outputs::output_name,
};

#[derive(Debug, PartialEq)]
pub(crate) struct Input {
    pub keyboard: Keyboard,
    pub mouse: Pointer,
    pub touchpad: Touchpad,
    pub trackpoint: Pointer,
    pub trackball: Pointer,
    pub touch: Absolute,
    pub tablet: Tablet,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            keyboard: Keyboard::default(),
            mouse: Pointer {
                scroll_factor: Some(1.4),
                ..Default::default()
            },
            touchpad: Touchpad {
                pointer: Pointer {
                    natural_scroll: Some(true),
                    ..Default::default()
                },
                tap: Some(true),
                ..Default::default()
            },
            trackpoint: Pointer::default(),
            trackball: Pointer::default(),
            touch: Absolute::default(),
            tablet: Tablet::default(),
        }
    }
}

impl Group for Input {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "keyboard" => decoder.group(setting, &mut self.keyboard),
            "mouse" => decoder.group(setting, &mut self.mouse),
            "touchpad" => decoder.group(setting, &mut self.touchpad),
            "trackpoint" => decoder.group(setting, &mut self.trackpoint),
            "trackball" => decoder.group(setting, &mut self.trackball),
            "touch" => decoder.group(setting, &mut self.touch),
            "tablet" => decoder.group(setting, &mut self.tablet),
            _ => Err(setting.unknown()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Keyboard {
    xkb: Xkb,
    pub repeat_delay: u16,
    pub repeat_rate: u8,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self {
            xkb: Xkb::default(),
            repeat_delay: 280,
            repeat_rate: 70,
        }
    }
}

impl Group for Keyboard {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "xkb" => return decoder.group(setting, &mut self.xkb),
            "repeat-delay" => self.repeat_delay = setting.integer(u16::MAX)?,
            "repeat-rate" => self.repeat_rate = setting.integer(u8::MAX)?,
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

impl Keyboard {
    pub fn xkb_config(&self) -> XkbConfig<'_> {
        XkbConfig {
            rules: &self.xkb.rules,
            model: &self.xkb.model,
            layout: &self.xkb.layout,
            variant: &self.xkb.variant,
            options: self.xkb.options.clone(),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
struct Xkb {
    rules: String,
    model: String,
    layout: String,
    variant: String,
    options: Option<String>,
}

impl Group for Xkb {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        let value = || {
            let value = setting.text()?;
            // xkbcommon converts these to C strings, panicking or truncating on interior NULs.
            if value.contains('\0') {
                return Err(setting.invalid("XKB values cannot contain NUL characters"));
            }
            Ok(value.to_owned())
        };
        match setting.name() {
            "rules" => self.rules = value()?,
            "model" => self.model = value()?,
            "layout" => self.layout = value()?,
            "variant" => self.variant = value()?,
            "options" => self.options = Some(value()?),
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Pointer {
    pub off: Option<bool>,
    pub accel_speed: Option<f64>,
    pub accel_profile: Option<AccelProfile>,
    pub left_handed: Option<bool>,
    pub middle_emulation: Option<bool>,
    pub natural_scroll: Option<bool>,
    pub scroll_method: Option<ScrollMethod>,
    pub scroll_button: Option<u32>,
    pub scroll_button_lock: Option<bool>,
    pub scroll_factor: Option<f64>,
}

impl Group for Pointer {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "off" => self.off = Some(setting.switch()?),
            "accel-speed" => self.accel_speed = Some(setting.number(-1.0..=1.0)?),
            "accel-profile" => self.accel_profile = Some(setting.choice(AccelProfile::VALUES)?),
            "left-handed" => self.left_handed = Some(setting.switch()?),
            "middle-emulation" => self.middle_emulation = Some(setting.switch()?),
            "natural-scroll" => self.natural_scroll = Some(setting.switch()?),
            "scroll-method" => self.scroll_method = Some(setting.choice(ScrollMethod::VALUES)?),
            "scroll-button" => self.scroll_button = Some(setting.integer(u32::MAX)?),
            "scroll-button-lock" => self.scroll_button_lock = Some(setting.switch()?),
            "scroll-factor" => self.scroll_factor = Some(setting.number(0.0..=100.0)?),
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Touchpad {
    pub pointer: Pointer,
    pub disabled_on_external_mouse: Option<bool>,
    pub tap: Option<bool>,
    pub tap_button_map: Option<TapButtonMap>,
    pub drag: Option<bool>,
    pub drag_lock: Option<bool>,
    pub dwt: Option<bool>,
    pub click_method: Option<ClickMethod>,
}

impl Group for Touchpad {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "disabled-on-external-mouse" => {
                self.disabled_on_external_mouse = Some(setting.switch()?)
            }
            "tap" => self.tap = Some(setting.switch()?),
            "tap-button-map" => self.tap_button_map = Some(setting.choice(TapButtonMap::VALUES)?),
            "drag" => self.drag = Some(setting.switch()?),
            "drag-lock" => self.drag_lock = Some(setting.switch()?),
            "dwt" => self.dwt = Some(setting.switch()?),
            "click-method" => self.click_method = Some(setting.choice(ClickMethod::VALUES)?),
            _ => return self.pointer.set(decoder, setting),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum AccelProfile {
    Adaptive,
    Flat,
}

impl AccelProfile {
    const VALUES: &'static [(&'static str, Self)] =
        &[("adaptive", Self::Adaptive), ("flat", Self::Flat)];
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ScrollMethod {
    NoScroll,
    TwoFinger,
    Edge,
    OnButtonDown,
}

impl ScrollMethod {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("no-scroll", Self::NoScroll),
        ("two-finger", Self::TwoFinger),
        ("edge", Self::Edge),
        ("on-button-down", Self::OnButtonDown),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TapButtonMap {
    LeftRightMiddle,
    LeftMiddleRight,
}

impl TapButtonMap {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("left-right-middle", Self::LeftRightMiddle),
        ("left-middle-right", Self::LeftMiddleRight),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ClickMethod {
    Clickfinger,
    ButtonAreas,
}

impl ClickMethod {
    const VALUES: &'static [(&'static str, Self)] = &[
        ("clickfinger", Self::Clickfinger),
        ("button-areas", Self::ButtonAreas),
    ];
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Absolute {
    pub off: Option<bool>,
    pub map_to_output: Option<String>,
    pub calibration_matrix: Option<[f32; 6]>,
}

impl Group for Absolute {
    fn set(&mut self, _: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        match setting.name() {
            "off" => self.off = Some(setting.switch()?),
            "map-to-output" => {
                self.map_to_output = Some(
                    output_name(setting.text()?)
                        .map_err(|msg| setting.invalid(msg))?
                        .to_owned(),
                )
            }
            "calibration-matrix" => {
                self.calibration_matrix = Some(
                    setting
                        .numbers(f64::from(i32::MIN)..=f64::from(i32::MAX))?
                        .map(|coefficient| coefficient as f32),
                );
            }
            _ => return Err(setting.unknown()),
        }
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Tablet {
    pub absolute: Absolute,
    pub left_handed: Option<bool>,
}

impl Group for Tablet {
    fn set(&mut self, decoder: &mut Decoder, setting: Setting<'_>) -> Result<()> {
        if setting.name() == "left-handed" {
            self.left_handed = Some(setting.switch()?);
            Ok(())
        } else {
            self.absolute.set(decoder, setting)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Input, ScrollMethod};
    use crate::config::Config;

    fn parse(source: &str) -> Result<Input, crate::config::decode::Diagnostics> {
        Config::parse(format!("hardware {{ input {{ {source} }} }}")).map(|config| config.input)
    }

    #[test]
    fn partial_keyboard_inherits_repeat_settings_and_preserves_xkb_options() {
        let input = parse(
            r#"keyboard {
                repeat-rate 0
                xkb { layout "us,de"; variant ",nodeadkeys"; options ""; }
            }"#,
        )
        .unwrap();
        assert_eq!(input.keyboard.repeat_rate, 0);
        let xkb = input.keyboard.xkb_config();
        assert_eq!(xkb.layout, "us,de");
        assert_eq!(xkb.variant, ",nodeadkeys");
        assert_eq!(xkb.options.as_deref(), Some(""));
        assert_eq!(Input::default().keyboard.xkb_config().options, None);
    }

    #[test]
    fn switches_preserve_absent_and_explicit_values_per_class() {
        let input = parse(
            r#"touchpad { tap; drag #false; natural-scroll #false; accel-speed -0.5; }
               mouse { natural-scroll; scroll-factor 2; }
               trackpoint { scroll-method "on-button-down"; scroll-button 274; }
               trackball { off; }"#,
        )
        .unwrap();
        assert_eq!(input.touchpad.tap, Some(true));
        assert_eq!(input.touchpad.drag, Some(false));
        assert_eq!(input.touchpad.pointer.natural_scroll, Some(false));
        assert_eq!(input.touchpad.pointer.accel_speed, Some(-0.5));
        assert_eq!(input.mouse.natural_scroll, Some(true));
        assert_eq!(input.mouse.scroll_factor, Some(2.0));
        assert_eq!(input.trackpoint.natural_scroll, None);
        assert_eq!(
            input.trackpoint.scroll_method,
            Some(ScrollMethod::OnButtonDown)
        );
        assert_eq!(input.trackball.off, Some(true));
    }

    #[test]
    fn calibration_preserves_coefficient_order_and_output_targets() {
        let input = parse(
            r#"touch { map-to-output "DP-1"; calibration-matrix 0 -1 1 0.5 0 0; }
               tablet { map-to-output "eDP-1"; left-handed; }"#,
        )
        .unwrap();
        assert_eq!(input.touch.map_to_output.as_deref(), Some("DP-1"));
        assert_eq!(
            input.tablet.absolute.map_to_output.as_deref(),
            Some("eDP-1")
        );
        assert_eq!(input.tablet.left_handed, Some(true));
        assert_eq!(
            input.touch.calibration_matrix.unwrap(),
            [0.0, -1.0, 1.0, 0.5, 0.0, 0.0]
        );
    }

    #[test]
    fn v2_device_settings_preserve_explicit_values_and_ignored_nodes() {
        let input = parse(
            r#"
            keyboard { repeat-rate 255; repeat-delay 65_535; }
            touchpad {
                // Keep libinput's default for drag.
                /-drag #false
                tap #true
                drag-lock #false
                tap-button-map left-middle-right
                click-method button-areas
                accel-profile flat
                accel-speed -1
                scroll-button 0x112
            }
        "#,
        )
        .unwrap();
        let pad = input.touchpad;
        assert_eq!(input.keyboard.repeat_rate, 255);
        assert_eq!(input.keyboard.repeat_delay, 65535);
        assert_eq!(pad.drag, None);
        assert_eq!(pad.tap, Some(true));
        assert_eq!(pad.drag_lock, Some(false));
        assert_eq!(
            pad.tap_button_map,
            Some(super::TapButtonMap::LeftMiddleRight)
        );
        assert_eq!(pad.click_method, Some(super::ClickMethod::ButtonAreas));
        assert_eq!(pad.pointer.accel_profile, Some(super::AccelProfile::Flat));
        assert_eq!(pad.pointer.accel_speed, Some(-1.0));
        assert_eq!(pad.pointer.scroll_button, Some(274));
    }

    #[test]
    fn rejects_invalid_values_and_wrong_device_classes() {
        for source in [
            "keyboard { repeat-rate -1; }",
            "keyboard { repeat-delay 65536; }",
            r#"keyboard { xkb { model "pc\u{0}105"; }; }"#,
            "mouse { tap; }",
            "mouse { accel-speed 1.01; }",
            "trackball { scroll-factor -1; }",
            r#"trackpoint { scroll-method "button"; }"#,
            "touchpad { left-handed; left-handed #false; }",
            "touchpad { tap #null; }",
            "touchpad { tap #true #false; }",
            "touchpad { tap property=1; }",
            "mouse { accel-speed #nan; }",
            "mouse { scroll-factor #inf; }",
            "keyboard { repeat-rate 256; }",
            "keyboard { repeat-delay 1.5; }",
            "keyboard { xkb { options us; options de; } }",
            "touch { left-handed; }",
            "touch { calibration-matrix 1 0 0 0 1; }",
            "tablet { calibration-matrix 1 0 0 0 1 0 0; }",
        ] {
            assert!(parse(source).is_err(), "{source}");
        }
    }
}
