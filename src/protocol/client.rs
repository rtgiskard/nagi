use crate::state::Nagi;
use smithay::{
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::{
            Display,
            backend::{ClientData, ClientId, DisconnectReason},
        },
    },
    wayland::{compositor::CompositorClientState, socket::ListeningSocketSource},
};
use std::{
    ffi::OsString,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

impl Nagi {
    pub(crate) fn init_wayland_listener(
        display: Display<Self>,
        event_loop: &mut EventLoop<Self>,
        lifecycle_dirty: Arc<AtomicBool>,
    ) -> OsString {
        let listening_socket = ListeningSocketSource::new_auto().expect("Wayland socket");
        let socket_name = listening_socket.socket_name().to_os_string();
        let handle = event_loop.handle();

        handle
            .insert_source(listening_socket, move |stream, _, state| {
                state
                    .display_handle
                    .insert_client(stream, Arc::new(ClientState::new(lifecycle_dirty.clone())))
                    .expect("Wayland client insertion");
            })
            .expect("Wayland socket source");

        handle
            .insert_source(
                Generic::new(display, Interest::READ, Mode::Level),
                |_, display, state| {
                    // Dispatch does not replace or close the registered display fd.
                    unsafe { display.get_mut().dispatch_clients(state)? };
                    if state.lifecycle_dirty.swap(false, Ordering::AcqRel)
                        && state.sync_window_lifecycle()
                    {
                        state.request_redraw();
                    }
                    Ok(PostAction::Continue)
                },
            )
            .expect("Wayland display source");

        socket_name
    }
}

pub struct ClientState {
    pub compositor_state: CompositorClientState,
    lifecycle_dirty: Arc<AtomicBool>,
}

impl ClientState {
    fn new(lifecycle_dirty: Arc<AtomicBool>) -> Self {
        Self {
            compositor_state: CompositorClientState::default(),
            lifecycle_dirty,
        }
    }
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.lifecycle_dirty.store(true, Ordering::Release);
    }
}
