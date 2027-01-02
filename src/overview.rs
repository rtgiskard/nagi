use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use crate::{
    animation::Motion, config::layout::LayoutConfig, input::ButtonGrab, layout::WorkspaceId,
    scene::Target, state::Nagi,
};
use smithay::utils::SERIAL_COUNTER;

type Position = smithay::utils::Point<f64, smithay::utils::Logical>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Drag {
    pub id: crate::window::WindowId,
    // Offset and pointer are in output space; retain the pressed preview's scale.
    pub offset: Position,
    pub point: Position,
    pub scale: f64,
}

// Input ownership changes immediately. Presentation can still be returning to
// the desktop or be controlled continuously by a four-finger swipe.
#[derive(Default)]
pub(crate) struct Overview {
    pub options: crate::config::Overview,
    pub offset_y: f64,
    pub pan: HashMap<WorkspaceId, f64>,
    pub drag: Option<Drag>,
    pub launcher: Option<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    open: bool,
    progress: f64,
    zooming: Option<Motion>,
    switching: Option<Motion>,
    swipe_origin: Option<bool>,
    zoom_velocity: f64,
    switch_velocity: f64,
    swipe_last: Option<u64>,
}

impl Overview {
    pub fn open(&self) -> bool {
        self.open
    }
    pub fn visible(&self) -> bool {
        self.open || self.progress > 0.
    }
    pub(crate) fn reveal(&self) -> f32 {
        self.progress.clamp(0., 1.) as f32
    }
    pub fn scale(&self) -> f64 {
        self.options.zoom + (1. - self.progress) * (1. - self.options.zoom)
    }
    pub fn animating(&self) -> bool {
        self.zooming.is_some() || self.switching.is_some()
    }

    pub fn reset(&mut self) {
        *self = Self {
            options: self.options,
            ..Self::default()
        };
    }

    fn transition(&mut self, open: bool, options: &LayoutConfig) {
        self.swipe_origin = None;
        self.swipe_last = None;
        self.open = open;
        if !open {
            self.launcher = None;
        }
        let distance = (f64::from(open) - self.progress).abs();
        if distance == 0. || options.animation_duration_ms == 0 {
            if open {
                self.zooming = None;
                self.progress = 1.;
            } else {
                self.reset();
            }
        } else {
            let now = Instant::now();
            let velocity = self.zoom_velocity;
            self.zooming = Some(Motion::new(
                now,
                Duration::from_millis(options.animation_duration_ms.into()).mul_f64(distance),
                options.animation_curve,
                self.progress,
                f64::from(open),
                velocity,
            ));
        }
    }

    pub(crate) fn resume_switch(&mut self, motion: Motion, offset: f64, velocity: f64) {
        self.offset_y = offset;
        self.switch_velocity = velocity;
        self.switching = Some(motion);
    }

    pub fn switch(&mut self, distance: isize, options: &LayoutConfig) {
        if distance != 0 && self.drag.is_none() {
            self.settle(self.offset_y + distance as f64, options);
        }
    }

    pub(crate) fn update_drag(&mut self, drag: Drag) {
        if self.drag.is_none() {
            // The edge timer takes over at the last displayed position.
            self.switching = None;
            self.switch_velocity = 0.;
        }
        self.drag = Some(drag);
    }

    pub(crate) fn settle(&mut self, offset: f64, options: &LayoutConfig) {
        if offset == 0. || options.animation_duration_ms == 0 {
            self.offset_y = 0.;
            self.switch_velocity = 0.;
            self.switching = None;
        } else {
            self.offset_y = offset;
            self.switching = Some(Motion::workspace(options, offset, self.switch_velocity));
        }
    }

    pub fn advance(&mut self, at: Instant) {
        if let Some(anim) = &self.switching {
            if let Some((offset, speed)) = anim.sample(at) {
                self.switch_velocity = speed;
                self.offset_y = offset;
            } else {
                self.switch_velocity = 0.;
                self.offset_y = 0.;
                self.switching = None;
            }
        }
        if let Some(anim) = &self.zooming {
            if let Some((progress, speed)) = anim.sample(at) {
                self.zoom_velocity = speed;
                self.progress = progress;
            } else if self.open {
                self.zoom_velocity = 0.;
                self.progress = 1.;
                self.zooming = None;
            } else {
                self.reset();
            }
        }
    }
}

impl Nagi {
    pub(crate) fn can_open_overview(&self) -> bool {
        if self.scene.overview.open()
            || self.stopping
            || self.scene.output().is_none()
            || self.session_lock_active()
            || self.scene.exclusive_layer().is_some()
            || self.drag.is_some()
            || self.seat.get_touch().is_some_and(|t| t.is_grabbed())
        {
            return false;
        }
        // A panel can own the popup while a window still owns the keyboard.
        let menu = self.popup_grab.as_ref().filter(|grab| !grab.has_ended());
        if let Some(grab) = menu {
            let root = grab.keyboard_grab_start_data().focus.as_ref();
            if !matches!(
                root.and_then(|s| self.scene.owner(s)),
                Some(Target::Window(_))
            ) {
                return false;
            }
        }
        // Changing keyboard root dismisses the menu. Its pointer grab can
        // remain installed until the end of this Wayland dispatch.
        self.seat.get_pointer().is_none_or(|pointer| {
            pointer
                .with_grab(|_, grab| {
                    menu.is_some()
                        && matches!(
                            grab.downcast_ref::<ButtonGrab>(),
                            Some(ButtonGrab::Popup(_))
                        )
                })
                .unwrap_or(true)
        })
    }

    pub(crate) fn set_overview(&mut self, enable: Option<bool>) -> bool {
        let open = enable.unwrap_or(!self.scene.overview.open());
        if open == self.scene.overview.open() || (open && !self.can_open_overview()) {
            return false;
        }
        self.cancel_key_repeat();
        self.input_trigger = None;
        if open {
            self.scene.handoff_slide();
        } else {
            self.cancel_overview_input();
        }
        self.scene
            .overview
            .transition(open, &self.scene.layout.options);
        if !self.scene.overview.visible() {
            self.scene.layout.clear_workspace_previews();
        }
        self.focus_selection(SERIAL_COUNTER.next_serial());
        self.active_layout_changed();
        true
    }

    // Used when a higher-priority owner is taking over the seat. Never
    // restore client focus between losing overview and entering that owner.
    pub(crate) fn dismiss_overview(&mut self) {
        if self.scene.overview.visible() {
            self.cancel_overview_input();
            self.scene.overview.reset();
            self.scene.layout.clear_workspace_previews();
            self.active_layout_changed();
        }
    }

    pub(crate) fn overview_swipe_begin(&mut self) -> bool {
        if self.scene.overview.swipe_origin.is_some() {
            return false;
        }
        let open = self.scene.overview.open();
        let progress = self.scene.overview.progress;
        if !open && !self.set_overview(Some(true)) {
            return false;
        }
        let overview = &mut self.scene.overview;
        overview.zooming = None;
        overview.progress = progress;
        overview.swipe_origin = Some(open);
        overview.zoom_velocity = 0.;
        overview.swipe_last = None;
        true
    }

    pub(crate) fn overview_swipe_update(&mut self, delta_up: f64, micros: u64) {
        let overview = &mut self.scene.overview;
        if overview.swipe_origin.is_none() {
            return;
        }
        let next = (overview.progress + delta_up / 300.).clamp(0., 1.);
        if let Some(last) = overview.swipe_last.replace(micros) {
            let dt = micros.saturating_sub(last);
            overview.zoom_velocity = if (1..=80_000).contains(&dt) {
                ((next - overview.progress) * 1e6 / dt as f64).clamp(-4., 4.)
            } else {
                0.
            };
        }
        if next != overview.progress {
            overview.progress = next;
            self.redraw_active_placement();
        }
    }

    pub(crate) fn overview_swipe_end(&mut self, cancelled: bool, micros: u64) {
        let overview = &mut self.scene.overview;
        let Some(origin) = overview.swipe_origin else {
            return;
        };
        let idle = micros.saturating_sub(overview.swipe_last.unwrap_or(micros));
        overview.zoom_velocity *= (1. - idle as f64 / 80_000.).max(0.);
        let open = if cancelled {
            overview.zoom_velocity = 0.;
            origin
        } else {
            overview.progress + 0.1 * overview.zoom_velocity >= 0.5
        };
        if open {
            self.settle_overview_swipe();
        } else {
            self.set_overview(Some(false));
        }
    }

    // A press takes over the visible overview. A late swipe end must not
    // close it underneath the new grab.
    pub(crate) fn settle_overview_swipe(&mut self) {
        if self.scene.overview.swipe_origin.is_none() {
            return;
        }
        self.clear_swipe_device();
        self.scene
            .overview
            .transition(true, &self.scene.layout.options);
        self.redraw_active_placement();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::layout::AnimationCurve;

    pub(crate) fn with_output(test: impl FnOnce(&mut Nagi)) {
        use smithay::{
            output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
            reexports::{calloop::EventLoop, wayland_server::Display},
        };
        let events = EventLoop::try_new().unwrap();
        let display = Display::<Nagi>::new().unwrap();
        let mut state = Nagi::with_display(
            &events,
            display.handle(),
            Default::default(),
            &mut Default::default(),
        )
        .unwrap();
        let output = Output::new(
            "nested".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        output.change_current_state(
            Some(Mode {
                size: (1000, 750).into(),
                refresh: 60_000,
            }),
            None,
            Some(Scale::Fractional(1.25)),
            None,
        );
        state.scene.set_output(&output);
        state.scene.layout.options.animation_duration_ms = 0;
        test(&mut state);
    }

    #[test]
    fn cancelled_swipe_returns_to_its_origin_and_dismissal_revokes_it() {
        with_output(|state| {
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(240., 0);
            assert!(!state.overview_swipe_begin());
            assert!(
                (state.scene.overview.options.zoom..1.).contains(&state.scene.overview.scale())
            );
            state.overview_swipe_end(true, 0);
            assert!(!state.scene.overview.visible());
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(240., 0);
            state.overview_swipe_end(false, 0);
            assert!(state.scene.overview.open());
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(-210., 0);
            state.overview_swipe_end(true, 0);
            assert_eq!(
                state.scene.overview.scale(),
                state.scene.overview.options.zoom
            );
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(-240., 0);
            state.settle_overview_swipe();
            state.overview_swipe_end(false, 0);
            assert!(state.scene.overview.open());
            assert!(state.overview_swipe_begin());
            state.dismiss_overview();
            state.overview_swipe_update(300., 0);
            state.overview_swipe_end(false, 0);
            assert!(!state.scene.overview.visible());
        });
    }

    #[test]
    fn quick_release_can_cross_midpoint_but_a_pause_cancels_momentum() {
        for (end, expected) in [(21_000, true), (120_000, false)] {
            with_output(|state| {
                assert!(state.overview_swipe_begin());
                state.overview_swipe_update(90., 10_000);
                state.overview_swipe_update(15., 20_000);
                state.overview_swipe_end(false, end);
                assert_eq!(state.scene.overview.open(), expected);
            });
        }
    }

    #[test]
    fn reverse_from_current_projection_and_stop_after_exit() {
        let mut overview = Overview::default();
        let opts = LayoutConfig {
            animation_curve: AnimationCurve::Linear,
            ..LayoutConfig::default()
        };
        overview.transition(true, &opts);
        let start = overview.zooming.unwrap().start;
        overview.advance(start + Duration::from_millis(100));
        let progress = 100. / f64::from(opts.animation_duration_ms);
        assert!((overview.scale() - (1. - progress * (1. - overview.options.zoom))).abs() < 1e-12);
        overview.switch(1, &opts);
        overview.transition(false, &opts);
        assert!((overview.scale() - (1. - progress * (1. - overview.options.zoom))).abs() < 1e-12);
        assert!(!overview.open() && overview.visible());
        overview.advance(Instant::now() + Duration::from_secs(1));
        assert!(!overview.visible() && !overview.animating());
        assert_eq!(overview.scale(), 1.);
        assert_eq!(overview.offset_y, 0.);
    }
}
