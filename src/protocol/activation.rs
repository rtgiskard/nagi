use crate::{scene::Target, state::Nagi};
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    wayland::xdg_activation::{
        XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
    },
};
use std::time::Duration;

const TOKEN_LIFETIME: Duration = Duration::from_secs(5);
const MAX_TOKENS: usize = 64;

impl XdgActivationHandler for Nagi {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.activation
    }

    fn token_created(&mut self, _: XdgActivationToken, data: XdgActivationTokenData) -> bool {
        // Bound unused grants without a periodic timer. Smithay inserts the new
        // token after this callback and leaves removal to the compositor.
        let mut count = 0;
        self.activation.retain_tokens(|_, pending| {
            let fresh = data.timestamp.duration_since(pending.timestamp) < TOKEN_LIFETIME;
            count += usize::from(fresh);
            fresh
        });
        if count >= MAX_TOKENS {
            return false;
        }
        let Some((serial, seat)) = data.serial else {
            // A bell or a similar attention request carries no input authority.
            return true;
        };
        let Some(press) = &mut self.input_trigger else {
            return false;
        };
        if press.serial != serial
            || press.activation_granted
            || data.timestamp.duration_since(press.received) >= TOKEN_LIFETIME
            || !self.seat.owns(&seat)
            || self.drag.is_some()
            || self.scene.exclusive_layer().is_some()
        {
            return false;
        }
        // The seat resource belongs to the requesting connection. Neither a
        // guessed serial nor the app_id hint identifies the event recipient.
        let owns_press = match &press.target {
            Target::Window(id) => {
                self.keyboard_root.as_ref() == Some(&press.target)
                    && self
                        .scene
                        .windows
                        .focus_surface(*id)
                        .is_some_and(|root| root.id().same_client_as(&seat.id()))
            }
            Target::Layer(root) => {
                self.scene.layer_input(root).is_some() && root.id().same_client_as(&seat.id())
            }
        };
        if !owns_press
            || data
                .surface
                .as_ref()
                .is_some_and(|s| self.scene.owner(s).as_ref() != Some(&press.target))
        {
            return false;
        }
        press.activation_granted = true;
        true
    }

    fn request_activation(
        &mut self,
        token: XdgActivationToken,
        data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        self.activation.remove_token(&token);
        if data.timestamp.elapsed() >= TOKEN_LIFETIME {
            return;
        }
        let Some(id) = self.scene.windows.id_for_surface(&surface) else {
            return;
        };
        if let Some((serial, _)) = data.serial {
            // A newer press or a change of keyboard root revokes outstanding
            // authority, even if the old window has since regained focus.
            if self.input_trigger.as_ref().is_some_and(|press| {
                press.activation_granted
                    && press.serial == serial
                    && press.received.elapsed() < TOKEN_LIFETIME
            }) && self.drag.is_none()
            {
                self.focus_window_by_id(id);
            }
        } else if self.focused_window() != Some(id)
            && self.scene.windows.mapped(id)
            && self.scene.windows.mark_urgent(id)
        {
            self.subscriptions.changed();
        }
    }
}
