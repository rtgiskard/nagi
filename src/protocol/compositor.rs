use std::time::Instant;

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    desktop::utils::with_surfaces_surface_tree,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, Resource,
        backend::ClientId,
        delegate_dispatch, delegate_global_dispatch,
        protocol::{
            wl_buffer, wl_callback::WlCallback, wl_compositor::WlCompositor, wl_region::WlRegion,
            wl_subcompositor::WlSubcompositor, wl_subsurface, wl_subsurface::WlSubsurface,
            wl_surface::WlSurface,
        },
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, RegionUserData,
            SUBSURFACE_ROLE, SubsurfaceUserData, SurfaceUserData, add_destruction_hook, get_parent,
            get_role, is_sync_subsurface, with_states,
        },
        shell::xdg::XDG_POPUP_ROLE,
        shm::{ShmHandler, ShmState},
    },
};

use crate::{
    protocol::client::ClientState,
    state::Nagi,
    window::{SubsurfaceCount, WindowCommit, tree_root},
};

// Delegate everything except wl_subsurface: Smithay has no role-destruction hook.
delegate_global_dispatch!(Nagi: [WlCompositor: ()] => CompositorState);
delegate_global_dispatch!(Nagi: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(Nagi: [WlCompositor: ()] => CompositorState);
delegate_dispatch!(Nagi: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(Nagi: [WlSurface: SurfaceUserData] => CompositorState);
delegate_dispatch!(Nagi: [WlRegion: RegionUserData] => CompositorState);
delegate_dispatch!(Nagi: [WlCallback: ()] => CompositorState);

impl Dispatch<WlSubsurface, SubsurfaceUserData> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        role: &WlSubsurface,
        request: wl_subsurface::Request,
        data: &SubsurfaceUserData,
        handle: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        CompositorState::request(state, client, role, request, data, handle, init);
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        role: &WlSubsurface,
        data: &SubsurfaceUserData,
    ) {
        let child = data.surface();
        let parent = get_parent(child);
        CompositorState::destroyed(state, client, role, data);
        if let Some(parent) = parent {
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
        &client
            .get_data::<ClientState>()
            .expect("client state")
            .compositor_state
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
                WindowCommit::Mapped | WindowCommit::Callbacks(_) => Some(id),
                WindowCommit::Unmapped => None,
            }
        } else {
            on_commit_buffer_handler::<Self>(surface);
            if get_role(surface) == Some(XDG_POPUP_ROLE) {
                super::xdg_shell::handle_popup_commit(&mut self.popups, surface);
            }
            if let Some(id) = self.scene.windows.owner(surface) {
                self.update_window_tree(id);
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
        self.request_redraw();
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        self.fractional_surfaces.remove(surface);
        if let Some(crate::backend::Backend::Drm(direct)) = &mut self.backend {
            direct.cursor_destroyed(surface);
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
