mod client;
mod compositor;
pub(crate) mod presentation;
mod xdg_shell;

use std::any::Any;

use smithay::{
    backend::{allocator::dmabuf::Dmabuf, input::InputTime, renderer::ImportDma},
    input::{
        Seat, SeatHandler, SeatState,
        dnd::{DnDGrab, DndGrabHandler, GrabType, Source},
        pointer::Focus,
    },
    reexports::wayland_server::{
        Client, Resource,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    utils::{IsAlive, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::CompositorClientState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        fractional_scale::{FractionalScaleHandler, with_fractional_scale},
        output::OutputHandler,
        pointer_constraints::PointerConstraintsHandler,
        selection::{
            SelectionHandler,
            data_device::{
                DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, set_data_device_focus,
            },
        },
    },
};

use crate::state::Nagi;

pub(crate) fn client_compositor_state(client: &Client) -> &CompositorClientState {
    &client
        .get_data::<client::ClientState>()
        .expect("client state")
        .compositor_state
}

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

impl PointerConstraintsHandler for Nagi {}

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

// Smithay owns negotiation. Nagi only tracks the resources that bound the
// lifetime and scope of a drag. A null source means a client-local transfer.
pub(crate) struct Drag {
    origin: WlSurface,
    source: Option<WlDataSource>,
}

impl Drag {
    fn new(origin: WlSurface, source: &dyn Any) -> Option<Self> {
        let source = if let Some(resource) = source.downcast_ref::<WlDataSource>() {
            if !resource.id().same_client_as(&origin.id()) {
                return None;
            }
            Some(resource.clone())
        } else {
            if source.downcast_ref::<WlSurface>()? != &origin {
                return None;
            }
            None
        };
        Some(Self { origin, source })
    }

    pub(crate) fn allows(&self, target: &WlSurface) -> bool {
        self.source.is_some() || self.origin.id().same_client_as(&target.id())
    }

    pub(crate) fn alive(&self) -> bool {
        self.origin.alive() && self.source.as_ref().is_none_or(IsAlive::alive)
    }
}

impl Nagi {
    pub(crate) fn cancel_pointer_drag(&mut self) {
        self.update_pointer_drag(true);
    }

    pub(crate) fn sync_pointer_drag(&mut self) {
        self.update_pointer_drag(false);
    }

    fn update_pointer_drag(&mut self, cancel: bool) {
        let Some(drag) = &self.pointer_drag else {
            return;
        };
        let pointer = self.seat.get_pointer().expect("pointer device");
        if pointer.with_grab(|_, grab| {
            grab.is::<DnDGrab<Self, WlDataSource, WlSurface>>()
                || grab.is::<DnDGrab<Self, WlSurface, WlSurface>>()
        }) == Some(true)
        {
            if !cancel && drag.alive() {
                return;
            }
            // unset_grab restores pending focus. Clear it while DnD still
            // owns motion so synthetic releases cannot reach the drop target.
            let time = InputTime::now();
            let motion = smithay::input::pointer::MotionEvent {
                location: pointer.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            };
            pointer.motion(self, None, &motion);
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        // A client-local drag may have suppressed the actual pointer target.
        self.pointer_drag = None;
        self.invalidate_pointer();
    }
}

impl DndGrabHandler for Nagi {}

impl WaylandDndGrabHandler for Nagi {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        kind: GrabType,
    ) {
        match kind {
            GrabType::Pointer => {
                let pointer = seat.get_pointer().expect("validated pointer grab");
                let start = pointer.grab_start_data().unwrap();
                let Some(drag) = start
                    .focus
                    .as_ref()
                    .and_then(|(origin, _)| Drag::new(origin.clone(), &source))
                else {
                    source.cancel();
                    return;
                };
                if self.pointer_drag.is_some() {
                    source.cancel();
                    return;
                }
                self.pointer_drag = Some(drag);
                let grab = DnDGrab::new_pointer(&self.display_handle, start, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Clear);
            }
            GrabType::Touch => {
                let touch = seat.get_touch().expect("validated touch grab");
                let mut start = touch.grab_start_data().unwrap();
                // Keep the origin here so cancellation also clears the contact.
                let Some(drag) = start
                    .focus
                    .take()
                    .and_then(|(origin, _)| Drag::new(origin, &source))
                else {
                    source.cancel();
                    return;
                };
                self.touch_drag = Some(drag);
                self.touch_drag_dirty = true;
                let grab = DnDGrab::new_touch(&self.display_handle, start, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}

impl DataDeviceHandler for Nagi {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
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
