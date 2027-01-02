use crate::state::Nagi;
use smithay::{
    reexports::{
        calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
        wayland_server::{Display, backend::ClientData},
    },
    wayland::{compositor::CompositorClientState, socket::ListeningSocketSource},
};
use std::{ffi::OsString, sync::Arc};

// During wl_client_destroy a keyboard or pointer can outlive its client ID.
// Never send leave to a sibling resource partway through that destruction.
#[derive(Default)]
pub(crate) struct DeferredFocus {
    pub(crate) keyboard: Option<smithay::utils::Serial>,
    pub(super) popup_end: Option<(smithay::utils::Serial, smithay::backend::input::InputTime)>,
}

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
                state.dispatch_wayland(unsafe { display.get_mut() })?;
                Ok(PostAction::Continue)
            },
        )?;

        Ok(socket_name)
    }

    pub(super) fn dispatch_wayland(&mut self, display: &mut Display<Self>) -> std::io::Result<()> {
        self.deferred_focus = Some(DeferredFocus::default());
        let result = display.dispatch_clients(self);
        let pending = self.deferred_focus.take().unwrap();
        result?;
        if self.popup_grab.is_none() {
            if let Some((serial, time)) = pending.popup_end {
                self.unset_popup_pointer(serial, time);
            }
            if let Some(serial) = pending.keyboard {
                self.restore_keyboard_root(serial);
            }
        }
        self.sync_pointer_drag();
        self.cancel_dead_touch_drag();
        // A client may destroy a whole menu chain in one dispatch.
        // Restore only the surviving parent, not intermediate popups.
        if let Some(grab) = &self.popup_grab
            && !grab.has_ended()
            && let Some(keyboard) = self.seat.get_keyboard()
            && let Some(parent) = grab.current_grab()
            && keyboard.current_focus().as_ref() != Some(&parent)
        {
            keyboard.set_focus(
                self,
                Some(parent),
                smithay::utils::SERIAL_COUNTER.next_serial(),
            );
        }
        if pending.keyboard.is_some() {
            self.sync_text_input();
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
}

impl ClientData for ClientState {}
