use crate::{input::InputTrigger, scene::Target, state::Nagi};
use smithay::{
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    wayland::xdg_activation::{
        XdgActivationHandler, XdgActivationState, XdgActivationToken, XdgActivationTokenData,
    },
};
use std::time::Duration;

const TOKEN_LIFETIME: Duration = Duration::from_secs(5);
const MAX_TOKENS: usize = 64;

impl Nagi {
    pub(crate) fn shortcut_activation(&mut self) -> XdgActivationToken {
        // Only the latest launch can take focus. Keep at most one external
        // token in addition to the bounded set of client requests.
        self.activation
            .retain_tokens(|_, data| data.client_id.is_some());
        self.activation.create_external_token(None).0.clone()
    }
}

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
        let Some(InputTrigger::Client {
            serial: press,
            target,
            received,
            activation_granted,
        }) = &mut self.input_trigger
        else {
            return false;
        };
        if *press != serial
            || *activation_granted
            || data.timestamp.duration_since(*received) >= TOKEN_LIFETIME
            || !self.seat.owns(&seat)
            || self.drag.is_some()
            || self.scene.exclusive_layer().is_some()
        {
            return false;
        }
        // The seat resource belongs to the requesting connection. Neither a
        // guessed serial nor the app_id hint identifies the event recipient.
        let owns_press = match target {
            Target::Window(id) => {
                self.keyboard_root == Some(Target::Window(*id))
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
                .is_some_and(|s| self.scene.owner(s).as_ref() != Some(target))
        {
            return false;
        }
        *activation_granted = true;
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
        // Both forms of focus authority are revoked by newer input or a
        // change of keyboard root, even when the old window regains focus.
        let authorized = match (data.client_id, data.serial) {
            (None, _) => {
                matches!(&self.input_trigger, Some(InputTrigger::Shortcut(grant)) if *grant == token)
            }
            (Some(_), Some((serial, _))) => matches!(&self.input_trigger,
                Some(InputTrigger::Client { serial: press, received, activation_granted: true, .. })
                if *press == serial && received.elapsed() < TOKEN_LIFETIME),
            (Some(_), None) => {
                if self.focused_window() != Some(id)
                    && self.scene.windows.mapped(id)
                    && self.scene.windows.mark_urgent(id)
                {
                    self.desktop_changed();
                    let (_, policy, _) = self.scene.windows.render_window(id);
                    if policy.focus_ring.enabled {
                        self.window_content_changed(id, false);
                    }
                }
                return;
            }
        };
        // Unlike overview navigation, an accepted activation transfers the
        // keyboard. A rejected selection must leave the current edit intact.
        if authorized && self.drag.is_none() && self.focus_window_by_id(id) {
            self.set_overview(Some(false));
        }
    }
}
