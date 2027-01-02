use super::WindowRegistry;
use crate::{
    layout::{LayoutState, OutputItem},
    output::OutputId,
    state::Nagi,
};
use smithay::{backend::input::InputTime, output::Output, utils::SERIAL_COUNTER};

impl WindowRegistry {
    pub(super) fn resize_stack(&mut self, layout: &LayoutState, column: Option<usize>) {
        let selected = layout.focused_window();
        for (id, size, floating) in layout.sizes(column) {
            let window = self.windows.get_mut(&id).expect("mapped window");
            if window.modes.active() && selected == Some(id) {
                window.resize_to(window.modes.size(layout));
            } else {
                // Only a change of selection *within this workspace* displaces
                // its cover. Moving keyboard focus to another output doesn't.
                window.configure_layout(size, floating);
            }
        }
    }
}

impl Nagi {
    pub(crate) fn resize_output(&mut self, output: &OutputId) {
        let windows = &mut self.scene.windows;
        self.scene
            .layout
            .with_output(output, |layout| windows.resize_stack(layout, None));
    }

    pub(crate) fn attach_secondary_output(&mut self, output: &Output) {
        self.configure_desktop_output(output, false);
    }

    pub(super) fn refresh_surface_scales(&self) {
        for surface in &self.fractional_surfaces {
            self.refresh_surface_scale(surface);
        }
    }

    pub(super) fn configure_desktop_output(&mut self, output: &Output, primary: bool) {
        let active = self.scene.output().is_none() || self.scene.is_active_output(output);
        if active {
            self.cancel_window_drag();
            if !primary && self.direct_session() {
                self.cancel_absolute_input();
            }
        }
        let previous = self.scene.scale_for(output);
        if primary {
            self.scene.set_output(output);
        } else {
            self.scene.attach_output(output, false);
        }
        self.capture.output_changed(output, &self.scene);
        if previous != self.scene.scale_for(output) {
            self.refresh_surface_scales();
        }
        let id = self.scene.output_id(output).unwrap().clone();
        self.resize_output(&id);
        if active {
            self.refresh_keyboard_root(SERIAL_COUNTER.next_serial());
            let pointer = self.seat.get_pointer().expect("pointer device");
            let size = self.scene.physical_size().expect("active output");
            self.pointer_state
                .initialize_at_center(&pointer, size, self.scene.scale());
            self.invalidate_pointer();
        }
        self.desktop_changed();
        self.request_output_redraw(output);
    }

    pub(super) fn can_switch_output(&self) -> bool {
        !self.session_lock_active()
            && self.scene.exclusive_layer().is_none()
            && !self
                .popup_grab
                .as_ref()
                .is_some_and(|grab| !grab.has_ended())
            && self.drag.is_none()
            && !self.seat.get_pointer().is_some_and(|p| p.is_grabbed())
            && !self.seat.get_touch().is_some_and(|t| t.is_grabbed())
    }

    // All selection edits have already succeeded. Publish the new seat owner
    // once, without activating the previous selection of the destination first.
    pub(super) fn enter_output(&mut self, output: &OutputId, center_pointer: bool) {
        self.dismiss_overview();
        self.cancel_window_drag();
        if self.direct_session() {
            self.cancel_absolute_input();
        }
        self.request_active_redraw();
        self.scene.activate_output(output);
        self.input_trigger = None;
        self.focus_selection(SERIAL_COUNTER.next_serial());
        self.desktop_changed();
        self.invalidate_pointer();
        if center_pointer {
            let size = self.scene.physical_size().expect("active output");
            let center = size
                .to_f64()
                .to_logical(self.scene.scale())
                .to_point()
                .downscale(2.);
            self.pointer_absolute(InputTime::now(), center);
        }
        self.request_active_redraw();
    }

    // The real pointer event still owns its serial, time and relative delta.
    pub(crate) fn switch_output(&mut self, output: &OutputId) -> bool {
        if !self.can_switch_output() {
            return false;
        }
        self.enter_output(output, false);
        true
    }

    pub(crate) fn navigate_output(
        &mut self,
        output: &OutputId,
        transfer: Option<OutputItem>,
    ) -> bool {
        if !self.can_switch_output() || !self.scene.layout.transfer_output(output, transfer) {
            return false;
        }
        if transfer.is_some() {
            self.capture_windows_moved(output);
            self.resize_layout(None);
            self.resize_output(output);
        }
        self.enter_output(output, true);
        true
    }

    pub(crate) fn focus_other_output(
        &mut self,
        output: &OutputId,
        select: impl FnOnce(&mut LayoutState) -> bool,
    ) -> bool {
        if !self.can_switch_output() || !self.scene.layout.with_output(output, select) {
            return false;
        }
        self.resize_output(output);
        self.enter_output(output, true);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{operation::Operation, protocol::test_support::Server};
    use smithay::output::{Mode, PhysicalProperties, Scale, Subpixel};
    use wayland_client::protocol::{wl_compositor, wl_output};
    use wayland_protocols::xdg::shell::client::xdg_wm_base::XdgWmBase;

    fn secondary(server: &mut Server) -> Output {
        let output = Output::new(
            "DP-2".into(),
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
                size: (900, 600).into(),
                refresh: 60_000,
            }),
            None,
            Some(Scale::Fractional(1.5)),
            Some((800, 0).into()),
        );
        server.nagi.attach_secondary_output(&output);
        output
    }

    #[test]
    fn overview_animation_only_keeps_the_active_output_running() {
        let mut server = Server::new();
        let other = secondary(&mut server);
        let nagi = &mut server.nagi;
        nagi.scene.layout.options.animation_duration_ms = 200;
        assert!(nagi.set_overview(Some(true)));
        for output in [&server.output, &other] {
            nagi.finish_tick(
                output,
                std::time::Instant::now(),
                crate::backend::FrameOutcome {
                    submitted: false,
                    callbacks_pending: false,
                },
            )
            .unwrap();
        }
        assert!(nagi.scanout_settled(&other));
        assert!(!nagi.scanout_settled(&server.output));
    }

    #[test]
    fn successive_transfers_retire_each_source_without_disturbing_other_outputs() {
        let mut server = Server::new();
        let mut peer = server.connect();
        let root = peer.editor(&mut server);
        let second = secondary(&mut server);
        let add = |name: &str, x| {
            let output = Output::new(name.into(), second.physical_properties());
            output.change_current_state(second.current_mode(), None, None, Some((x, 0).into()));
            output
        };
        let third = add("DP-3", 1600);
        let idle = add("DP-4", 2500);
        let state = &mut server.nagi;
        state.attach_secondary_output(&third);
        state.attach_secondary_output(&idle);
        state.scene.sync_outputs();
        for output in [&server.output, &second, &third, &idle] {
            state.scene.render_candidates_for(output).for_each(drop);
            state.finish_frame(std::time::Instant::now(), output, &Default::default(), None);
        }
        let transfer =
            |target| Operation::parse("move-window-to-output", Some(target), None, None).unwrap();
        assert!(state.execute_operation(&transfer("DP-2")).applied());
        assert!(!state.scanout_settled(&server.output));
        assert!(!state.scanout_settled(&second));
        assert!(state.scanout_settled(&third));
        assert_eq!(state.scene.render_candidates_for(&second).count(), 1);
        state.finish_frame(
            std::time::Instant::now(),
            &second,
            &Default::default(),
            None,
        );
        assert!(state.execute_operation(&transfer("DP-3")).applied());
        assert!(!state.scanout_settled(&second));
        assert!(!state.scanout_settled(&third));
        assert_eq!(state.scene.render_candidates_for(&third).count(), 1);
        state.finish_frame(std::time::Instant::now(), &third, &Default::default(), None);
        // Neither membership nor the source draws have caught up yet.
        root.attach(Some(&peer.buffer()), 0, 0);
        root.commit();
        peer.sync(&mut server);
        let state = &mut server.nagi;
        assert!(!state.scanout_settled(&third));
        assert!(state.scanout_settled(&idle));
        assert_eq!(state.scene.render_candidates_for(&second).count(), 0);
        assert_eq!(state.scene.render_candidates_for(&server.output).count(), 0);
        assert_eq!(state.scene.callback_windows(&third).count(), 1);
    }

    #[test]
    fn destination_draw_before_source_retirement_keeps_the_window_live() {
        let mut server = Server::new();
        let mut peer = server.connect();
        peer.editor(&mut server);
        let id = server.nagi.focused_window().unwrap();
        let other = secondary(&mut server);
        let source = &server.output;
        assert_eq!(server.nagi.scene.render_candidates_for(source).count(), 1);
        assert!(
            server
                .nagi
                .execute_operation(
                    &Operation::parse("move-window-to-output", Some("DP-2"), None, None).unwrap()
                )
                .applied()
        );
        let scene = &mut server.nagi.scene;
        assert_eq!(scene.render_candidates_for(&other).count(), 1);
        assert_eq!(scene.render_candidates_for(source).count(), 0);
        assert!(scene.affects_frame(id));
        assert_eq!(scene.callback_windows(source).count(), 0);
        // Rebuild once before collecting feedback, as on a failed submit.
        scene.invalidate_layout();
        assert_eq!(scene.render_candidates_for(source).count(), 0);
        let window = scene.windows.get(id).clone();
        assert_eq!(scene.take_feedback_windows(source).next(), Some(&window));
        assert_eq!(scene.render_candidates_for(source).count(), 0);
        assert_eq!(scene.take_feedback_windows(source).count(), 0);
        assert_eq!(
            scene.callback_windows(&other).next(),
            Some(scene.windows.get(id))
        );
    }

    #[test]
    fn fullscreen_preference_and_background_unmap_use_the_windows_own_output() {
        let mut server = Server::new();
        let mut peer = server.connect();
        let first = peer.editor(&mut server);
        let original = server.nagi.focused_window().unwrap();
        let other = secondary(&mut server);
        other.create_global::<Nagi>(&server.display.handle());
        peer.sync(&mut server);
        let output = peer.bind::<wl_output::WlOutput>();
        let q = peer.queue.handle();
        let root = peer
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = peer.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        peer.track_scale(&root);
        let top = xdg.get_toplevel(&q, ());
        top.set_fullscreen(Some(&output));
        root.commit();
        peer.sync(&mut server);
        assert_eq!(
            peer.events.scales,
            [(root.clone(), 150), (root.clone(), 180)]
        );
        top.unset_fullscreen();
        peer.sync(&mut server);
        assert_eq!(peer.events.scales.last(), Some(&(root.clone(), 150)));
        top.set_fullscreen(Some(&output));
        peer.sync(&mut server);
        assert_eq!(peer.events.scales.last(), Some(&(root.clone(), 180)));
        assert_eq!(server.nagi.focused_window(), Some(original));
        root.attach(Some(&peer.buffer()), 0, 0);
        root.commit();
        peer.sync(&mut server);
        let fullscreen = server.nagi.focused_window().unwrap();
        assert_ne!(fullscreen, original);
        assert_eq!(server.nagi.scene.output(), Some(&other));
        assert!(server.nagi.scene.windows.fullscreen(fullscreen));
        assert_eq!(
            server
                .nagi
                .scene
                .visible_cover_area(fullscreen)
                .unwrap()
                .size,
            (600., 400.).into()
        );
        assert!(server.nagi.focus_window_by_id(original));
        assert_eq!(server.nagi.scene.output(), Some(&server.output));
        assert!(server.nagi.scene.windows.fullscreen(fullscreen));
        server.nagi.scene.sync_outputs();
        let settle = |server: &mut Server| {
            for output in [&server.output, &other] {
                server
                    .nagi
                    .scene
                    .render_candidates_for(output)
                    .for_each(drop);
                server.nagi.finish_frame(
                    std::time::Instant::now(),
                    output,
                    &Default::default(),
                    None,
                );
            }
        };
        settle(&mut server);
        let epoch = server.nagi.scene.geometry_epoch();
        xdg.set_window_geometry(4, 4, 120, 56);
        root.commit();
        peer.sync(&mut server);
        assert!(server.nagi.scanout_settled(&server.output));
        assert!(!server.nagi.scanout_settled(&other));
        assert_eq!(server.nagi.scene.geometry_epoch(), epoch);
        assert!(
            server
                .nagi
                .execute_operation(
                    &Operation::parse("focus-output", Some("right"), None, None).unwrap()
                )
                .applied()
        );
        assert_eq!(server.nagi.focused_window(), Some(fullscreen));
        settle(&mut server);
        first.attach(None, 0, 0);
        first.commit();
        peer.sync(&mut server);
        assert!(!server.nagi.scanout_settled(&server.output));
        assert!(server.nagi.scanout_settled(&other));
        assert!(!server.nagi.focus_window_by_id(original));
        server.nagi.remove_output(&other);
        assert_eq!(server.nagi.focused_window(), Some(fullscreen));
        assert_eq!(
            server
                .nagi
                .scene
                .visible_cover_area(fullscreen)
                .unwrap()
                .size,
            (800., 600.).into()
        );
    }

    #[test]
    fn late_scale_binding_follows_opening_rules_until_the_target_leaves() {
        let mut server = Server::new();
        let mut peer = server.connect();
        let other = secondary(&mut server);
        server.nagi.scene.windows.rules = crate::config::Config::for_test(
            r#"rules { window { rule { match app-id=editor; open { output "DP-2"; }; }; } }"#,
        )
        .windows;
        let q = peer.queue.handle();
        let root = peer
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        let xdg = peer.bind::<XdgWmBase>().get_xdg_surface(&root, &q, ());
        let top = xdg.get_toplevel(&q, ());
        top.set_app_id("editor".into());
        root.commit();
        peer.sync(&mut server);
        peer.track_scale(&root);
        peer.sync(&mut server);
        assert_eq!(peer.events.scales, [(root.clone(), 180)]);
        other.change_current_state(None, None, Some(Scale::Fractional(1.75)), None);
        server.nagi.attach_secondary_output(&other);
        peer.sync(&mut server);
        assert_eq!(peer.events.scales.last(), Some(&(root.clone(), 210)));
        server.nagi.remove_output(&other);
        peer.sync(&mut server);
        assert_eq!(peer.events.scales.last(), Some(&(root.clone(), 150)));
        root.attach(Some(&peer.buffer()), 0, 0);
        root.commit();
        peer.sync(&mut server);
        assert!(server.nagi.focused_window().is_some());
        assert_eq!(server.nagi.scene.output(), Some(&server.output));
    }

    #[test]
    fn overview_zoom_does_not_change_the_preferred_buffer_scale_after_a_transfer() {
        let mut server = Server::new();
        let mut app = server.connect();
        secondary(&mut server);
        let root = app.editor(&mut server);
        app.track_scale(&root);
        app.sync(&mut server);
        assert_eq!(app.events.scales, [(root.clone(), 150)]);
        assert!(
            server
                .nagi
                .execute_operation(
                    &Operation::parse("move-window-to-output", Some("DP-2"), None, None).unwrap()
                )
                .applied()
        );
        server.nagi.scene.layout.options.animation_duration_ms = 0;
        assert!(server.nagi.set_overview(Some(true)));
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert_eq!(
            app.events.scales,
            [(root.clone(), 150), (root.clone(), 180)]
        );
        assert!(server.nagi.set_overview(Some(false)));
        server.nagi.scene.sync_outputs();
        app.sync(&mut server);
        assert_eq!(app.events.scales, [(root.clone(), 150), (root, 180)]);
    }

    #[test]
    fn transferring_the_focused_client_moves_its_ime_popup_without_reactivation() {
        use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
        use wayland_protocols_misc::zwp_input_method_v2::client::zwp_input_method_manager_v2::ZwpInputMethodManagerV2;
        let mut server = Server::new();
        let mut app = server.connect();
        let mut ime = server.connect();
        let other = secondary(&mut server);
        let q = ime.queue.handle();
        let method = ime
            .bind::<ZwpInputMethodManagerV2>()
            .get_input_method(&ime.bind(), &q, ());
        let popup = ime
            .bind::<wl_compositor::WlCompositor>()
            .create_surface(&q, ());
        method.get_input_popup_surface(&popup, &q, ());
        popup.attach(Some(&ime.buffer()), 0, 0);
        popup.commit();
        ime.sync(&mut server);
        let text = app.bind::<ZwpTextInputManagerV3>().get_text_input(
            &app.bind(),
            &app.queue.handle(),
            (),
        );
        app.editor(&mut server);
        text.enable();
        text.set_cursor_rectangle(1000, 1000, 0, 16);
        text.commit();
        app.sync(&mut server);
        let state = &mut server.nagi;
        state.scene.sync_outputs();
        let (surface, origin) = state.scene.input_popup_trees().next().unwrap();
        let surface = surface.clone();
        assert_eq!(origin, (840, 670).into());
        let focus = state.seat.get_keyboard().unwrap().current_focus();
        assert!(
            state
                .execute_operation(
                    &Operation::parse("move-window-to-output", Some("DP-2"), None, None).unwrap()
                )
                .applied()
        );
        state.scene.sync_outputs();
        assert_eq!(state.scene.output(), Some(&other));
        assert_eq!(state.seat.get_keyboard().unwrap().current_focus(), focus);
        assert_eq!(
            state.scene.input_popup_trees().next(),
            Some((&surface, (708, 504).into()))
        );
        let hit = state.scene.hit((475., 340.).into()).unwrap();
        assert_eq!(hit.surface, surface);
        assert!(hit.target.is_none());
    }
}
