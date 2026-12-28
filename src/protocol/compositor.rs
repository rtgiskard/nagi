use std::{any::Any, time::Instant};

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::utils::with_surfaces_surface_tree,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::ClientId,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    wayland::{
        Dispatch2, GlobalDispatch2,
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, SUBSURFACE_ROLE,
            SubsurfaceUserData, add_destruction_hook, get_parent, get_role, is_sync_subsurface,
            with_states,
        },
        shell::xdg::XDG_POPUP_ROLE,
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    state::Nagi,
    window::{SubsurfaceCount, WindowCommit, tree_root},
};

// As delegate_dispatch2!, except for the missing subsurface unlink notification.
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

impl<I: Resource, U: Dispatch2<I, Self> + Any> Dispatch<I, U> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &I,
        request: I::Request,
        data: &U,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        data.request(state, client, resource, request, handle, init);
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &I, data: &U) {
        let removed = (data as &dyn Any)
            .downcast_ref::<SubsurfaceUserData>()
            .and_then(|data| {
                let child = data.surface();
                get_parent(child).map(|parent| (child, parent))
            });
        data.destroyed(state, client, resource);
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
                WindowCommit::Callbacks(output) if self.scene.output() == Some(&output) => {
                    if let (Some(metrics), Some(at)) = (&mut self.benchmark, committed_at) {
                        metrics.record_commit(Some(id), surface, at);
                    }
                    if let Err(error) = self.schedule_callbacks(&output) {
                        self.fail(error);
                    }
                    return;
                }
                WindowCommit::Mapped | WindowCommit::Callbacks(_) => {
                    redraw = self.scene.affects_frame(id);
                    Some(id)
                }
                WindowCommit::Unmapped => None,
            }
        } else {
            on_commit_buffer_handler::<Self>(surface);
            if get_role(surface) == Some(XDG_POPUP_ROLE) {
                super::xdg_shell::handle_popup_commit(&mut self.popups, surface);
            }
            if let Some(id) = self.scene.windows.owner(surface) {
                redraw = self.update_window_tree(id);
            }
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
        self.fractional_surfaces.remove(surface);
        if let Some(crate::backend::Backend::Drm(direct)) = &mut self.backend
            && direct.cursor_destroyed(surface)
        {
            self.request_redraw();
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
            _ => self.destroy_toplevel(surface),
        }
    }
}

impl Nagi {
    fn leave_surface_tree(&self, surface: &WlSurface) {
        if let Some(output) = self.scene.output() {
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
        } else if let Some(crate::backend::Backend::Drm(direct)) = &self.backend
            && direct.cursor_surface() == Some(root.as_ref())
        {
            self.request_redraw();
        }
    }

    pub(super) fn remove_popup(&mut self, surface: &WlSurface) {
        self.popups.cleanup();
        if self
            .popup_grab
            .as_ref()
            .is_some_and(|grab| grab.has_ended())
        {
            self.release_popup(smithay::utils::SERIAL_COUNTER.next_serial());
        }
        if let Some(id) = self.scene.windows.owner(surface) {
            self.leave_surface_tree(surface);
            if self.update_window_tree(id) {
                self.request_redraw();
            }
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
