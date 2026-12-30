use std::{any::Any, sync::Mutex, time::Instant};

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::utils::with_surfaces_surface_tree,
    input::pointer::CursorImageSurfaceData,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::ClientId,
        protocol::{wl_buffer, wl_data_device, wl_seat, wl_surface, wl_surface::WlSurface},
    },
    wayland::{
        Dispatch2, GlobalDispatch2,
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, SUBSURFACE_ROLE,
            SubsurfaceUserData, SurfaceAttributes, add_destruction_hook, get_parent, get_role,
            is_sync_subsurface, with_states,
        },
        input_method::{
            INPUT_POPUP_SURFACE_ROLE, InputMethodPopupSurfaceUserData, InputMethodSeat,
            InputMethodUserData,
        },
        seat::CURSOR_IMAGE_ROLE,
        selection::data_device::DND_ICON_ROLE,
        shell::{wlr_layer::LAYER_SURFACE_ROLE, xdg::XDG_POPUP_ROLE},
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    state::Nagi,
    window::{SubsurfaceCount, WindowCommit, tree_root},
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
        if let Some(request) = (&request as &dyn Any).downcast_ref::<wl_surface::Request>()
            && let Some(surface) = (resource as &dyn Any).downcast_ref::<WlSurface>()
        {
            super::ime::track_popup_request(client, surface, request);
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
        if ((data as &dyn Any).is::<InputMethodPopupSurfaceUserData>()
            && state
                .scene
                .input_popup_role()
                .is_some_and(|role| !role.alive()))
            || ((data as &dyn Any).is::<InputMethodUserData<Self>>()
                && !state.seat.input_method().has_instance())
        {
            state.dismiss_input_popup();
        }
        if let Some((child, parent)) = removed {
            state.leave_surface_tree(child);
            state.subsurface_removed(&parent);
        }
    }
}

impl CompositorHandler for Nagi {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        super::client_compositor_state(client)
    }

    fn new_subsurface(&mut self, _surface: &WlSurface, parent: &WlSurface) {
        with_states(parent, |states| {
            let count = &states.data_map.get_or_insert(SubsurfaceCount::default).0;
            count.set(count.get() + 1);
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        let committed_at = self.benchmark.as_ref().map(|_| Instant::now());
        if is_sync_subsurface(surface) {
            if let (Some(metrics), Some(at)) = (&mut self.benchmark, committed_at) {
                metrics.record_commit(None, surface, at);
            }
            return;
        }
        let mut redraw = true;
        let window_id = if let Some(id) = self.scene.windows.id_for_surface(surface) {
            match self.commit_window(id, surface) {
                WindowCommit::Callbacks(output) => {
                    if let (Some(metrics), Some(at)) = (&mut self.benchmark, committed_at) {
                        metrics.record_commit(Some(id), surface, at);
                    }
                    if let Err(error) = self.schedule_callbacks(&output) {
                        self.fail(error);
                    }
                    return;
                }
                WindowCommit::Mapped => {
                    redraw = self.scene.affects_frame(id);
                    Some(id)
                }
                WindowCommit::Unmapped => None,
            }
        } else {
            let role = get_role(surface);
            let popup = if role == Some(INPUT_POPUP_SURFACE_ROLE) {
                super::ime::PopupCommit::take(surface)
            } else {
                super::ime::PopupCommit::Tree
            };
            on_commit_buffer_handler::<Self>(surface);
            let delta = match role {
                Some(XDG_POPUP_ROLE) => {
                    self.handle_popup_commit(surface);
                    None
                }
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
                    None
                }
                Some(DND_ICON_ROLE) => with_states(surface, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take()
                }),
                _ => None,
            };
            let root = tree_root(surface);
            redraw = if with_states(&root, |states| {
                states
                    .data_map
                    .get::<Mutex<smithay::wayland::session_lock::LockSurfaceData>>()
                    .is_some()
            }) {
                self.session_lock_surface_commit(&root);
                true
            } else if let Some(id) = self.scene.windows.id_for_surface(&root) {
                self.update_window_tree(id)
            } else if get_role(&root) == Some(INPUT_POPUP_SURFACE_ROLE) {
                self.input_popup_commit(&root, popup);
                false
            } else if get_role(&root) == Some(LAYER_SURFACE_ROLE) {
                if root.as_ref() == surface {
                    self.commit_layer(surface)
                } else {
                    self.layer_tree_changed(&root)
                }
            } else {
                self.scene.overlay_changed(&root, delta)
            };
            None
        };
        if let (Some(metrics), Some(at)) = (&mut self.benchmark, committed_at) {
            metrics.record_commit(window_id, surface, at);
            if let Some(id) = window_id
                && self.scene.windows.measure_resize(id)
            {
                metrics.record_client_resize(id, surface, at);
            }
        }
        if redraw {
            self.request_redraw();
        }
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        let lock_surface = with_states(surface, |states| {
            states
                .data_map
                .get::<Mutex<smithay::wayland::session_lock::LockSurfaceData>>()
                .is_some()
        });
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
            self.request_redraw();
        }
        if lock_surface {
            self.session_lock_surface_destroyed(surface);
        }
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
            && pointer.with_grab(|active, grab| {
                active == serial
                    && grab
                        .start_data()
                        .focus
                        .as_ref()
                        .is_some_and(|(s, _)| s == origin)
            }) == Some(true)
        {
            return true;
        }
        self.seat.get_touch().and_then(|touch| {
            touch.with_grab(|active, grab| {
                active == serial
                    && grab
                        .start_data()
                        .focus
                        .as_ref()
                        .is_some_and(|(s, _)| s == origin)
            })
        }) == Some(true)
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
        let root = tree_root(parent);
        if let Some(id) = self.scene.windows.id_for_surface(&root) {
            if self.update_window_tree(id) {
                self.request_redraw();
            }
        } else if get_role(&root) == Some(INPUT_POPUP_SURFACE_ROLE) {
            self.input_popup_commit(&root, super::ime::PopupCommit::Tree);
        } else if self.layer_tree_changed(&root) || self.scene.overlay_changed(&root, None) {
            self.request_redraw();
        }
    }
}

impl BufferHandler for Nagi {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for Nagi {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}
