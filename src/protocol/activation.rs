use crate::state::Nagi;
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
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
        count < MAX_TOKENS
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
        if self.focused_window() != Some(id)
            && self.scene.windows.mapped(id)
            && self.scene.windows.mark_urgent(id)
        {
            self.subscriptions.changed();
        }
    }
}
