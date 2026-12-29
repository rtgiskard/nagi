use crate::state::Nagi;
use smithay::{
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::{Client, Display, backend::ClientData},
    },
    wayland::{compositor::CompositorClientState, socket::ListeningSocketSource},
};
use std::{ffi::OsString, os::unix::net::UnixStream, sync::Arc};

// During wl_client_destroy a keyboard or pointer can outlive its client ID.
// Never send leave to a sibling resource partway through that destruction.
#[derive(Default)]
pub(crate) struct DeferredFocus {
    pub(crate) keyboard: Option<smithay::utils::Serial>,
    pub(super) popup_end: Option<(smithay::utils::Serial, smithay::backend::input::InputTime)>,
}

impl Nagi {
    pub(crate) fn input_method_socket(&mut self) -> std::io::Result<UnixStream> {
        let (server, socket) = UnixStream::pair()?;
        let data = ClientState {
            input_method: true,
            ..Default::default()
        };
        self.display_handle.insert_client(server, Arc::new(data))?;
        Ok(socket)
    }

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
                state.deferred_focus = Some(DeferredFocus::default());
                // Dispatch does not replace or close the registered display fd.
                unsafe { display.get_mut().dispatch_clients(state)? };
                let pending = state.deferred_focus.take().unwrap();
                if state.popup_grab.is_none() {
                    if let Some((serial, time)) = pending.popup_end {
                        state.unset_popup_pointer(serial, time);
                    }
                    if let Some(serial) = pending.keyboard {
                        state.restore_keyboard_root(serial);
                    }
                }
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
    input_method: bool,
}

impl ClientData for ClientState {}

pub(crate) fn is_input_method(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|state| state.input_method)
}
