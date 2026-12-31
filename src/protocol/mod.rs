mod activation;
mod client;
mod compositor;
pub(crate) mod cursor;
mod decoration;
pub(crate) mod idle;
pub(crate) mod ime;
mod layer;
pub(crate) mod nagi_shell;
mod offer;
pub(crate) mod output_power;
pub(crate) mod presentation;
mod primary;
pub(crate) mod screencopy;
pub(crate) mod session_lock;
mod xdg_shell;

#[cfg(any(test, feature = "benchmark"))]
pub(crate) use client::ClientState;
pub(crate) use client::DeferredFocus;
pub(crate) use primary::PrimarySelection;

use offer::CheckedSource;
use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub(crate) const TABLET_CURSOR_ROLE: &str = "zwp_tablet_tool_v2_cursor";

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
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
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
        self.set_pointer_image(image);
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        if let Some(keys) = &mut self.ime_keys {
            keys.entered();
        }
        let client = focused.and_then(|surface| self.display_handle.get_client(surface.id()).ok());
        self.primary.focus(&self.display_handle, client.as_ref());
        set_data_device_focus(&self.display_handle, seat, client);
    }
}

impl Nagi {
    pub(crate) fn set_pointer_image(&mut self, image: smithay::input::pointer::CursorImageStatus) {
        use crate::backend::Backend;
        use smithay::input::pointer::{CursorIcon, CursorImageStatus};
        match &mut self.backend {
            Some(Backend::Drm(backend)) => backend.set_cursor(image),
            Some(Backend::Winit(backend)) => {
                let window = backend.window();
                let icon = match image {
                    CursorImageStatus::Hidden => return window.set_cursor_visible(false),
                    CursorImageStatus::Named(icon) => icon,
                    // Nested sessions use the host cursor, not a client buffer.
                    CursorImageStatus::Surface(_) => CursorIcon::Default,
                };
                window.set_cursor(icon.into());
                window.set_cursor_visible(true);
            }
            None => {}
        }
    }
}

impl PointerConstraintsHandler for Nagi {}

impl OutputHandler for Nagi {}

impl FractionalScaleHandler for Nagi {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        if let Some(scale) = self.scene.surface_scale(&surface) {
            set_surface_scale(&surface, scale);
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

// wl_data_device motion/leave/drop have no session id. Both input paths
// must agree which transfer is using the seat.
pub(crate) enum SeatDrag {
    Pointer(Drag),
    Touch(Drag),
}

// Smithay owns negotiation. Nagi only tracks the resources that bound the
// lifetime and scope of a drag. A null source means a client-local transfer.
pub(crate) struct Drag {
    origin: WlSurface,
    source: Option<WlDataSource>,
    target: Option<WlSurface>,
    rejected: Option<Arc<AtomicBool>>,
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
        let rejected = source.as_ref().map(|_| Arc::new(AtomicBool::new(false)));
        Some(Self {
            origin,
            source,
            target: None,
            rejected,
        })
    }

    pub(crate) fn target_changed(&mut self, target: Option<&WlSurface>) {
        if let Some(rejected) = &self.rejected
            && self.target.as_ref() != target
        {
            rejected.store(false, Ordering::Relaxed);
            self.target = target.cloned();
        }
    }

    pub(crate) fn rejected(&self) -> bool {
        self.rejected
            .as_ref()
            .is_some_and(|r| r.load(Ordering::Relaxed))
    }

    pub(crate) fn allows(&self, target: &WlSurface) -> bool {
        self.source.is_some() || self.origin.id().same_client_as(&target.id())
    }

    pub(crate) fn alive(&self) -> bool {
        self.origin.alive() && self.source.as_ref().is_none_or(IsAlive::alive)
    }
}

impl Nagi {
    pub(crate) fn move_pointer_icon(&mut self, position: Point<f64, Logical>) {
        if matches!(self.drag, Some(SeatDrag::Pointer(_))) && self.scene.move_icon(position) {
            self.request_redraw();
        }
    }

    fn end_icon(&mut self) {
        if self.scene.end_icon() {
            self.request_redraw();
        }
    }

    pub(crate) fn check_pointer_drop(&mut self) {
        if matches!(&self.drag, Some(SeatDrag::Pointer(drag)) if drag.rejected()) {
            let pointer = self.seat.get_pointer().expect("pointer device");
            let event = smithay::input::pointer::MotionEvent {
                location: pointer.current_location(),
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::now(),
            };
            pointer.motion(self, None, &event);
        }
    }

    pub(crate) fn touch_drag(&self) -> Option<&Drag> {
        match &self.drag {
            Some(SeatDrag::Touch(drag)) => Some(drag),
            _ => None,
        }
    }

    pub(crate) fn end_touch_drag(&mut self) -> bool {
        if self.touch_drag().is_none() {
            return false;
        }
        self.drag = None;
        self.end_icon();
        self.touch_drag_dirty = false;
        true
    }

    pub(crate) fn cancel_pointer_drag(&mut self) {
        self.update_pointer_drag(true);
    }

    pub(crate) fn sync_pointer_drag(&mut self) {
        self.update_pointer_drag(false);
    }

    fn update_pointer_drag(&mut self, cancel: bool) {
        let Some(SeatDrag::Pointer(drag)) = &self.drag else {
            return;
        };
        let pointer = self.seat.get_pointer().expect("pointer device");
        if pointer.with_grab(|_, grab| {
            grab.is::<DnDGrab<Self, CheckedSource<WlDataSource>, WlSurface>>()
                || grab.is::<DnDGrab<Self, CheckedSource<WlSurface>, WlSurface>>()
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
        self.drag = None;
        self.end_icon();
        self.invalidate_pointer();
    }
}

impl DndGrabHandler for Nagi {}

impl WaylandDndGrabHandler for Nagi {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        kind: GrabType,
    ) {
        // Smithay matches the serial, including explicit grabs. A popup may
        // have installed a pointer grab with a keyboard or touch serial.
        if self.drag.is_some() || self.popup_grab.is_some() {
            source.cancel();
            return;
        }
        match kind {
            GrabType::Pointer => {
                let pointer = seat.get_pointer().expect("validated pointer grab");
                let Some(start) = self.press_start(&pointer, serial) else {
                    source.cancel();
                    return;
                };
                let Some(drag) = start
                    .focus
                    .as_ref()
                    .and_then(|(origin, _)| Drag::new(origin.clone(), &source))
                else {
                    source.cancel();
                    return;
                };
                if let Some(icon) = icon {
                    self.scene.start_icon(icon, pointer.current_location());
                    self.request_redraw();
                }
                let source = CheckedSource {
                    source,
                    rejected: drag.rejected.clone(),
                };
                self.drag = Some(SeatDrag::Pointer(drag));
                let grab = DnDGrab::new_pointer(&self.display_handle, start, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Clear);
                self.reroute_pointer();
            }
            GrabType::Touch => {
                if !self.has_contact_grab(serial) {
                    source.cancel();
                    return;
                }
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
                if let Some(icon) = icon {
                    self.scene.start_icon(icon, start.location);
                    self.request_redraw();
                }
                let source = CheckedSource {
                    source,
                    rejected: drag.rejected.clone(),
                };
                self.drag = Some(SeatDrag::Touch(drag));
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
