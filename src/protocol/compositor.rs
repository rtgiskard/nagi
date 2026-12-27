use std::time::Instant;

use smithay::{
    backend::renderer::utils::on_commit_buffer_handler,
    reexports::wayland_server::{
        Client,
        protocol::{wl_buffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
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
        on_commit_buffer_handler::<Self>(surface);
        super::xdg_shell::handle_commit(&mut self.popups, &self.space, surface);
        let window_id = self.windows.id_for_surface(surface);
        let mut client_resize = false;
        if let Some(window) = self.space.elements().find(|window| {
            window
                .toplevel()
                .is_some_and(|toplevel| toplevel.wl_surface() == surface)
        }) {
            let old_size = window.geometry().size;
            window.on_commit();
            client_resize = old_size != (0, 0).into() && old_size != window.geometry().size;
        }
        if let Some(metrics) = &mut self.benchmark {
            let committed_at = Instant::now();
            metrics.record_commit(window_id, surface, committed_at);
            if client_resize && let Some(window_id) = window_id {
                metrics.record_client_resize(window_id, surface, committed_at);
            }
        }
        self.space.refresh();
        self.request_redraw();
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        if self.windows.id_for_surface(surface).is_some() {
            self.lifecycle_dirty
                .store(true, std::sync::atomic::Ordering::Release);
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
