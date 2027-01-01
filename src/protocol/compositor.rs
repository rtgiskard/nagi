use std::any::Any;

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::utils::with_surfaces_surface_tree,
    input::pointer::CursorImageSurfaceData,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::ClientId,
        protocol::{
            wl_buffer, wl_data_device, wl_data_source::WlDataSource, wl_seat, wl_surface,
            wl_surface::WlSurface,
        },
    },
    wayland::{
        Dispatch2, GlobalDispatch2,
        buffer::BufferHandler,
        compositor::{
            Blocker, BlockerState, CompositorClientState, CompositorHandler, CompositorState,
            SUBSURFACE_ROLE, SubsurfaceUserData, SurfaceAttributes, add_blocker,
            add_destruction_hook, add_pre_commit_hook, get_parent, get_role, is_sync_subsurface,
            with_states,
        },
        input_method::INPUT_POPUP_SURFACE_ROLE,
        seat::CURSOR_IMAGE_ROLE,
        selection::data_device::DND_ICON_ROLE,
        session_lock::ExtLockSurfaceUserData,
        shell::{wlr_layer::LAYER_SURFACE_ROLE, xdg::XDG_POPUP_ROLE},
        shm::{ShmHandler, ShmState},
    },
};

use smithay::reexports::calloop::Interest;
use smithay::wayland::{
    dmabuf::get_dmabuf,
    drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler},
};

use crate::{
    state::Nagi,
    window::{SubsurfaceCount, tree_root},
};

// As delegate_dispatch2!, preserving request data that Smithay consumes.
impl<I: Resource, U: GlobalDispatch2<I, Self>> GlobalDispatch<I, U> for Nagi {
    fn bind(
        state: &mut Self,
        handle: &DisplayHandle,
        client: &Client,
        resource: New<I>,
        data: &U,
        init: &mut DataInit<'_, Self>,
    ) {
        data.bind(state, handle, client, resource, init);
    }

    fn can_view(client: Client, data: &U) -> bool {
        data.can_view(&client)
    }
}

impl<I: Resource<Request: 'static> + Any, U: Dispatch2<I, Self> + Any> Dispatch<I, U> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &I,
        request: I::Request,
        data: &U,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        // Keep the actual source for cancellation and disconnects. Smithay's
        // new_selection callback exposes MIME types but not the resource.
        if let Some(wl_data_device::Request::SetSelection { source, .. }) =
            (&request as &dyn Any).downcast_ref::<wl_data_device::Request>()
        {
            if state
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| keyboard.client_of_object_has_focus(&resource.id()))
            {
                state
                    .selections
                    .set_clipboard(handle, &state.seat, source.as_ref());
            }
            return;
        }
        // Smithay passes only the source (not origin) for non-local drags.
        // Reject before it assigns an icon role or registers the source.
        if let Some(wl_data_device::Request::StartDrag {
            origin,
            source,
            serial,
            ..
        }) = (&request as &dyn Any).downcast_ref::<wl_data_device::Request>()
            && !state.drag_origin_matches(origin, (*serial).into())
        {
            if let Some(source) = source {
                source.cancelled();
            }
            return;
        }
        if let Some(req) = (&request as &dyn Any).downcast_ref::<wl_surface::Request>()
            && let Some(surface) = (resource as &dyn Any).downcast_ref::<WlSurface>()
        {
            super::ime::track_popup_request(state, client, surface, req);
            let opaque = matches!(
                req,
                wl_surface::Request::SetOpaqueRegion { region: Some(_) }
            );
            data.request(state, client, resource, request, handle, init);
            if opaque {
                clip_opaque_region(surface);
            }
            return;
        }
        let bind_touch = matches!(
            (&request as &dyn Any).downcast_ref::<wl_seat::Request>(),
            Some(wl_seat::Request::GetTouch { .. })
        );
        if bind_touch {
            state.prepare_touch_bind(client);
        }
        data.request(state, client, resource, request, handle, init);
        if bind_touch {
            state.replay_touch_bind(client);
        }
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &I, data: &U) {
        let removed = (data as &dyn Any)
            .downcast_ref::<SubsurfaceUserData>()
            .and_then(|data| {
                let child = data.surface();
                get_parent(child).map(|parent| (child, parent))
            });
        data.destroyed(state, client, resource);
        if (data as &dyn Any).is::<ExtLockSurfaceUserData>() {
            state.lock_role_destroyed();
        }
        if let Some(source) = (resource as &dyn Any).downcast_ref::<WlDataSource>() {
            state.selection_source_destroyed(source.id());
        }
        if let Some((child, parent)) = removed {
            state.leave_surface_tree(child);
            state.subsurface_removed(&parent);
        }
    }
}

// Smithay clamps a negative origin without shortening the rectangle. Clip
// the surface's copy once, preserving operation order and future resizes.
fn clip_opaque_region(surface: &WlSurface) {
    with_states(surface, |states| {
        let mut attrs = states.cached_state.get::<SurfaceAttributes>();
        if let Some(region) = &mut attrs.pending().opaque_region {
            region.rects.retain_mut(|(_, rect)| {
                if rect.loc.x < 0 {
                    rect.size.w += rect.loc.x;
                    rect.loc.x = 0;
                }
                if rect.loc.y < 0 {
                    rect.size.h += rect.loc.y;
                    rect.loc.y = 0;
                }
                rect.size.w > 0 && rect.size.h > 0
            });
        }
    });
}

impl DrmSyncobjHandler for Nagi {
    fn drm_syncobj_state(&mut self) -> Option<&mut smithay::wayland::drm_syncobj::DrmSyncobjState> {
        self.drm_syncobj_state.as_mut()
    }
}

struct CancelledBlocker;

impl Blocker for CancelledBlocker {
    fn state(&self) -> BlockerState {
        BlockerState::Cancelled
    }
}

impl CompositorHandler for Nagi {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        super::client_compositor_state(client)
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            if state.drm_syncobj_state.is_none() {
                return;
            }
            let acquire_point = with_states(surface, |states| {
                states
                    .cached_state
                    .get::<DrmSyncobjCachedState>()
                    .pending()
                    .acquire_point
                    .clone()
            });
            let Some(dmabuf) = with_states(surface, |states| {
                states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        smithay::wayland::compositor::BufferAssignment::NewBuffer(buffer) => {
                            get_dmabuf(buffer).ok().cloned()
                        }
                        _ => None,
                    })
            }) else {
                return;
            };
            let Some(client) = surface.client() else {
                return;
            };
            let surface_id = surface.id().protocol_id();
            macro_rules! register_source {
                ($source:expr, $blocker:expr, $kind:literal) => {{
                    state.next_drm_syncobj_source = state.next_drm_syncobj_source.wrapping_add(1);
                    let source_id = state.next_drm_syncobj_source;
                    let token = state.events.insert_source($source, move |_, _, state| {
                        state.drm_syncobj_sources.entry(surface_id).and_modify(|sources| {
                            sources.retain(|(id, _)| *id != source_id);
                        });
                        let display = state.display_handle.clone();
                        state
                            .client_compositor_state(&client)
                            .blocker_cleared(state, &display);
                        Ok(())
                    });
                    match token {
                        Ok(token) => {
                            state
                                .drm_syncobj_sources
                                .entry(surface_id)
                                .or_default()
                                .push((source_id, token));
                            add_blocker(surface, $blocker);
                        }
                        Err(error) => {
                            eprintln!(
                                "nagi: surface {surface_id}: failed to register {} acquire source: {error}",
                                $kind
                            );
                            add_blocker(surface, CancelledBlocker);
                        }
                    }
                }};
            }
            if let Some((blocker, source)) = acquire_point
                .as_ref()
                .and_then(|point| point.generate_blocker().ok())
            {
                register_source!(source, blocker, "DRM syncobj");
            } else if acquire_point.is_none()
                && let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ)
            {
                register_source!(source, blocker, "DMA-BUF");
            } else if acquire_point.is_some() {
                eprintln!(
                    "nagi: surface {surface_id}: failed to create DRM syncobj acquire blocker"
                );
                add_blocker(surface, CancelledBlocker);
            }
        });
        add_destruction_hook::<Self, _>(surface, |state, surface| {
            let surface_id = surface.id().protocol_id();
            if let Some(sources) = state.drm_syncobj_sources.remove(&surface_id) {
                for (_, token) in sources {
                    state.events.remove(token);
                }
            }
        });
    }

    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) {
        with_states(parent, |states| {
            let count = &states.data_map.get_or_insert(SubsurfaceCount::default).0;
            count.set(count.get() + 1);
        });
        self.inherit_scale(surface, parent);
    }

    fn commit(&mut self, surface: &WlSurface) {
        #[cfg(feature = "benchmark")]
        if let Some(metrics) = &mut self.benchmark {
            metrics.record_commit();
        }
        if is_sync_subsurface(surface) {
            return;
        }
        if let Some(id) = self.scene.windows.id_for_surface(surface) {
            self.commit_window(id, surface);
            return;
        } else {
            let role = get_role(surface);
            let popup = if role == Some(INPUT_POPUP_SURFACE_ROLE) {
                super::ime::PopupCommit::take(surface)
            } else {
                super::ime::PopupCommit::Tree
            };
            on_commit_buffer_handler::<Self>(surface);
            match role {
                Some(SUBSURFACE_ROLE | XDG_POPUP_ROLE) => {
                    if role == Some(XDG_POPUP_ROLE) {
                        self.handle_popup_commit(surface);
                    }
                    self.child_tree_changed(&tree_root(surface));
                }
                Some(INPUT_POPUP_SURFACE_ROLE) => self.input_popup_commit(surface, popup),
                Some(LAYER_SURFACE_ROLE) => self.layer_tree_changed(surface, true),
                Some(CURSOR_IMAGE_ROLE | super::TABLET_CURSOR_ROLE) => {
                    with_states(surface, |states| {
                        if let Some(delta) = states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take()
                        {
                            let mut image = states
                                .data_map
                                .get::<CursorImageSurfaceData>()
                                .expect("cursor role")
                                .lock()
                                .unwrap();
                            image.hotspot.x = image.hotspot.x.saturating_sub(delta.x);
                            image.hotspot.y = image.hotspot.y.saturating_sub(delta.y);
                        }
                    });
                    if self.scene.overlay_changed(surface, None) {
                        self.request_active_redraw();
                    }
                }
                Some(DND_ICON_ROLE) => {
                    let delta = with_states(surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take()
                    });
                    if self.scene.overlay_changed(surface, delta) {
                        self.request_active_redraw();
                    }
                }
                _ => {
                    if let Some(output) = self.session_lock.output_for_root(surface).cloned() {
                        self.request_output_redraw(&output);
                    }
                }
            }
        }
        // A synchronized child can unmap and remap in successive parent
        // commits before the next input refresh.
        self.refresh_touch_contacts();
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.idle.surface_destroyed(surface);
        self.fractional_surfaces.remove(surface);
        if self
            .scene
            .drag_icon()
            .is_some_and(|icon| &icon.surface == surface)
        {
            self.end_icon();
        } else if self.scene.overlay_surfaces().any(|s| s == surface) {
            self.scene.set_cursor_tree(None);
        }
        if let Some(crate::backend::Backend::Drm(direct)) = &mut self.backend
            && direct.cursor_destroyed(surface)
        {
            self.request_active_redraw();
        }
        self.session_lock_surface_destroyed(surface);
        match get_role(surface) {
            Some(SUBSURFACE_ROLE) => {
                if let Some(parent) = get_parent(surface) {
                    self.leave_surface_tree(surface);
                    // Surface cleanup unlinks after this callback, before hooks.
                    let parent = parent.downgrade();
                    add_destruction_hook(surface, move |state: &mut Self, _| {
                        if let Ok(parent) = parent.upgrade() {
                            state.subsurface_removed(&parent);
                        }
                    });
                }
            }
            Some(XDG_POPUP_ROLE) => self.remove_popup(surface),
            Some(LAYER_SURFACE_ROLE) => self.remove_layer(surface),
            Some(INPUT_POPUP_SURFACE_ROLE) => {
                if self
                    .scene
                    .input_popup_role()
                    .is_some_and(|role| role.wl_surface() == surface)
                {
                    self.dismiss_input_popup();
                }
            }
            _ => self.destroy_toplevel(surface),
        }
    }
}

impl Nagi {
    fn drag_origin_matches(&self, origin: &WlSurface, serial: smithay::utils::Serial) -> bool {
        if self.drag.is_some() || self.popup_grab.is_some() {
            return false;
        }
        if let Some(pointer) = self.seat.get_pointer()
            && let Some(start) = self.press_start(&pointer, serial)
        {
            return start.focus.is_some_and(|(s, _)| s == *origin);
        }
        self.contact_drag_matches(origin, serial)
    }

    pub(super) fn leave_surface_tree(&self, surface: &WlSurface) {
        for output in self.scene.outputs() {
            with_surfaces_surface_tree(surface, |child, _| output.leave(child));
        }
    }

    fn subsurface_removed(&mut self, parent: &WlSurface) {
        with_states(parent, |states| {
            let count = &states.data_map.get::<SubsurfaceCount>().unwrap().0;
            count.set(count.get() - 1);
        });
        self.child_tree_changed(&tree_root(parent));
        self.refresh_touch_contacts();
    }

    pub(super) fn child_tree_changed(&mut self, root: &WlSurface) {
        if let Some(id) = self.scene.windows.id_for_surface(root) {
            self.update_window_tree(id);
        } else if let Some(output) = self.session_lock.output_for_root(root).cloned() {
            self.request_output_redraw(&output);
        } else {
            match get_role(root) {
                Some(INPUT_POPUP_SURFACE_ROLE) => {
                    self.input_popup_commit(root, super::ime::PopupCommit::Tree)
                }
                Some(LAYER_SURFACE_ROLE) => self.layer_tree_changed(root, false),
                _ if self.scene.overlay_changed(root, None) => self.request_active_redraw(),
                _ => {}
            }
        }
    }
}

impl BufferHandler for Nagi {
    fn buffer_destroyed(&mut self, buffer: &wl_buffer::WlBuffer) {
        self.capture.buffer_destroyed(buffer);
        self.screencopy.buffer_destroyed(buffer);
    }
}

impl ShmHandler for Nagi {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
