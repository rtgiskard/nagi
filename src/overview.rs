use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use crate::{
    config::layout::{AnimationCurve, LayoutConfig},
    layout::WorkspaceId,
    state::Nagi,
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

struct Transition {
    start: Instant,
    duration: Duration,
    curve: AnimationCurve,
    from: f64,
}

impl Transition {
    fn sample(&self, now: Instant, to: f64) -> Option<f64> {
        let elapsed = now.saturating_duration_since(self.start);
        (elapsed < self.duration).then(|| {
            let t = self.curve.sample(elapsed.div_duration_f64(self.duration));
            self.from + (to - self.from) * t
        })
    }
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
    zooming: Option<Transition>,
    switching: Option<Transition>,
    swipe_origin: Option<bool>,
}

impl Overview {
    pub fn open(&self) -> bool {
        self.open
    }
    pub fn visible(&self) -> bool {
        self.open || self.progress > 0.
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
            self.zooming = Some(Transition {
                start: Instant::now(),
                duration: Duration::from_millis(options.animation_duration_ms.into())
                    .mul_f64(distance),
                from: self.progress,
                curve: options.animation_curve,
            });
        }
    }

    pub fn switch(&mut self, before: usize, after: usize, options: &LayoutConfig) {
        if before == after || options.animation_duration_ms == 0 {
            return;
        }
        self.offset_y += after as f64 - before as f64;
        let mut duration = Duration::from_millis(options.animation_duration_ms.into());
        if options.animation_curve == AnimationCurve::Spring {
            // Workspace motion uses stiffness 1000 instead of 800.
            duration = duration.mul_f64(0.8_f64.sqrt());
        }
        self.switching = Some(Transition {
            start: Instant::now(),
            duration,
            from: self.offset_y,
            curve: options.animation_curve,
        });
    }

    pub fn advance(&mut self, at: Instant) {
        if let Some(anim) = &self.switching {
            if let Some(offset) = anim.sample(at, 0.) {
                self.offset_y = offset;
            } else {
                self.offset_y = 0.;
                self.switching = None;
            }
        }
        if let Some(anim) = &self.zooming {
            if let Some(progress) = anim.sample(at, f64::from(self.open)) {
                self.progress = progress;
            } else if self.open {
                self.progress = 1.;
                self.zooming = None;
            } else {
                self.reset();
            }
        }
    }
}

impl Nagi {
    pub(crate) fn set_overview(&mut self, enable: Option<bool>) -> bool {
        let open = enable.unwrap_or(!self.scene.overview.open());
        if open == self.scene.overview.open() {
            return false;
        }
        if open
            && (self.scene.output().is_none()
                || self.session_lock_active()
                || self.scene.exclusive_layer().is_some()
                || self.drag.is_some()
                || self
                    .popup_grab
                    .as_ref()
                    .is_some_and(|grab| !grab.has_ended())
                || self.seat.get_touch().is_some_and(|t| t.is_grabbed())
                || self.seat.get_pointer().is_some_and(|p| p.is_grabbed()))
        {
            return false;
        }
        self.cancel_key_repeat();
        self.input_trigger = None;
        if !open {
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
        true
    }

    pub(crate) fn overview_swipe_update(&mut self, delta_up: f64) {
        let overview = &mut self.scene.overview;
        if overview.swipe_origin.is_none() {
            return;
        }
        let next = (overview.progress + delta_up / 300.).clamp(0., 1.);
        if next != overview.progress {
            overview.progress = next;
            self.redraw_active_placement();
        }
    }

    pub(crate) fn overview_swipe_end(&mut self, cancelled: bool) {
        let Some(origin) = self.scene.overview.swipe_origin else {
            return;
        };
        let open = if cancelled {
            origin
        } else {
            self.scene.overview.progress >= 0.5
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
            state.overview_swipe_update(240.);
            assert!(!state.overview_swipe_begin());
            assert!(
                (state.scene.overview.options.zoom..1.).contains(&state.scene.overview.scale())
            );
            state.overview_swipe_end(true);
            assert!(!state.scene.overview.visible());
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(240.);
            state.overview_swipe_end(false);
            assert!(state.scene.overview.open());
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(-210.);
            state.overview_swipe_end(true);
            assert_eq!(
                state.scene.overview.scale(),
                state.scene.overview.options.zoom
            );
            assert!(state.overview_swipe_begin());
            state.overview_swipe_update(-240.);
            state.settle_overview_swipe();
            state.overview_swipe_end(false);
            assert!(state.scene.overview.open());
            assert!(state.overview_swipe_begin());
            state.dismiss_overview();
            state.overview_swipe_update(300.);
            state.overview_swipe_end(false);
            assert!(!state.scene.overview.visible());
        });
    }

    #[test]
    fn reverse_from_current_projection_and_stop_after_exit() {
        let mut overview = Overview::default();
        let opts = LayoutConfig {
            animation_curve: AnimationCurve::Linear,
            ..LayoutConfig::default()
        };
        overview.transition(true, &opts);
        let start = overview.zooming.as_ref().unwrap().start;
        overview.advance(start + Duration::from_millis(100));
        let progress = 100. / f64::from(opts.animation_duration_ms);
        assert!((overview.scale() - (1. - progress * (1. - overview.options.zoom))).abs() < 1e-12);
        overview.switch(0, 1, &opts);
        overview.transition(false, &opts);
        assert!((overview.scale() - (1. - progress * (1. - overview.options.zoom))).abs() < 1e-12);
        assert!(!overview.open() && overview.visible());
        overview.advance(Instant::now() + Duration::from_secs(1));
        assert!(!overview.visible() && !overview.animating());
        assert_eq!(overview.scale(), 1.);
        assert_eq!(overview.offset_y, 0.);
    }
}
