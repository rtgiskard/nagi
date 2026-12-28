use crate::state::Nagi;
use smithay::{
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::{Display, backend::ClientData},
    },
    wayland::{compositor::CompositorClientState, socket::ListeningSocketSource},
};
use std::{ffi::OsString, sync::Arc};

impl Nagi {
    pub(crate) fn init_wayland_listener(
        display: Display<Self>,
        event_loop: &mut EventLoop<Self>,
    ) -> crate::Result<OsString> {
        let listening_socket = ListeningSocketSource::new_auto()?;
        let socket_name = listening_socket.socket_name().to_os_string();
        let handle = event_loop.handle();

        handle.insert_source(listening_socket, move |stream, _, state| {
            state
                .display_handle
                .insert_client(stream, Arc::new(ClientState::default()))
                .expect("Wayland client insertion");
        })?;

        handle.insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // Dispatch does not replace or close the registered display fd.
                unsafe { display.get_mut().dispatch_clients(state)? };
                state.sync_pointer_drag();
                state.cancel_dead_touch_drag();
                // A client may destroy a whole menu chain in one dispatch.
                // Restore only the surviving parent, not intermediate popups.
                if let Some(grab) = &state.popup_grab
                    && !grab.has_ended()
                    && let Some(keyboard) = state.seat.get_keyboard()
                    && let Some(parent) = grab.current_grab()
                    && keyboard.current_focus().as_ref() != Some(&parent)
                {
                    keyboard.set_focus(
                        state,
                        Some(parent),
                        smithay::utils::SERIAL_COUNTER.next_serial(),
                    );
                }
                Ok(PostAction::Continue)
            },
        )?;

        Ok(socket_name)
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {}
