mod client;
mod compositor;
pub(crate) mod presentation;
mod xdg_shell;

use std::os::unix::io::OwnedFd;

use smithay::{
    backend::{allocator::dmabuf::Dmabuf, renderer::ImportDma},
    delegate_data_device, delegate_dmabuf, delegate_fractional_scale, delegate_output,
    delegate_presentation, delegate_seat, delegate_shm, delegate_viewporter, delegate_xdg_shell,
    input::{Seat, SeatHandler, SeatState},
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    wayland::{
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        fractional_scale::{FractionalScaleHandler, with_fractional_scale},
        output::OutputHandler,
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
    },
};

use crate::state::Nagi;

impl SeatHandler for Nagi {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        image: smithay::input::pointer::CursorImageStatus,
    ) {
        if let Some(crate::backend::Backend::Drm(backend)) = &mut self.backend {
            backend.set_cursor(image);
        }
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|surface| self.display_handle.get_client(surface.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client);
    }
}

impl OutputHandler for Nagi {}

impl FractionalScaleHandler for Nagi {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        if self.scene.bounds().is_some() {
            set_surface_scale(&surface, self.scene.scale());
        }
        self.fractional_surfaces.insert(surface);
    }
}

pub(crate) fn set_surface_scale(surface: &WlSurface, scale: f64) {
    smithay::wayland::compositor::with_states(surface, |states| {
        with_fractional_scale(states, |state| state.set_preferred_scale(scale));
    });
}
impl SelectionHandler for Nagi {
    type SelectionUserData = ();
}
impl ClientDndGrabHandler for Nagi {}
impl ServerDndGrabHandler for Nagi {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {}
}
impl DataDeviceHandler for Nagi {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl DmabufHandler for Nagi {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        let imported = self
            .backend
            .as_mut()
            .and_then(|backend| backend.renderer())
            .is_some_and(|renderer| renderer.import_dmabuf(&dmabuf, None).is_ok());
        if imported {
            let _ = notifier.successful::<Self>();
        } else {
            notifier.failed();
        }
    }
}

delegate_data_device!(Nagi);
delegate_dmabuf!(Nagi);
delegate_output!(Nagi);
delegate_fractional_scale!(Nagi);
delegate_viewporter!(Nagi);
delegate_presentation!(Nagi);
delegate_seat!(Nagi);
delegate_shm!(Nagi);
delegate_xdg_shell!(Nagi);
