use std::time::Instant;

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    reexports::wayland_server::{
        Client,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface,
        },
        shm::{ShmHandler, ShmState},
    },
};

use crate::{protocol::client::ClientState, state::Nagi};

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

    fn commit(&mut self, surface: &WlSurface) {
        let committed_at = self.benchmark.as_ref().map(|_| Instant::now());
        if is_sync_subsurface(surface) {
            if let (Some(metrics), Some(at)) = (&mut self.benchmark, committed_at) {
                metrics.record_commit(None, surface, at);
            }
            return;
        }
        on_commit_buffer_handler::<Self>(surface);
        let window_id = if let Some(id) = self.scene.windows.id_for_surface(surface) {
            self.commit_window(id).then_some(id)
        } else {
            if let Some(mut root) = get_parent(surface) {
                while let Some(parent) = get_parent(&root) {
                    root = parent;
                }
                if let Some(id) = self.scene.windows.id_for_surface(&root) {
                    self.update_subsurface(id);
                }
            } else {
                super::xdg_shell::handle_popup_commit(&mut self.popups, surface);
            }
            self.invalidate_scene();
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
        if let Some(crate::backend::Backend::Drm(direct)) = &mut self.backend {
            direct.cursor_destroyed(surface);
        }
        self.destroy_toplevel(surface);
        self.invalidate_scene();
        self.request_redraw();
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
