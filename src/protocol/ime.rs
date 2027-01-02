#[cfg(test)]
mod tests;

use crate::{scene::PopupChange, state::Nagi, window::SubsurfaceCount};
use smithay::{
    backend::renderer::{buffer_dimensions, utils::with_renderer_surface_state},
    desktop::utils::{surface_primary_scanout_output, with_surfaces_surface_tree},
    reexports::wayland_server::{
        Client, DisplayHandle,
        protocol::wl_surface::{Request, WlSurface},
    },
    utils::{Logical, Rectangle},
    wayland::{
        compositor::{
            BufferAssignment, Cacheable, Damage, SUBSURFACE_ROLE, SurfaceAttributes, SurfaceData,
            get_children, get_role, is_sync_subsurface, with_states,
        },
        input_method::{
            INPUT_POPUP_SURFACE_ROLE, InputMethodHandler, InputMethodManagerState, InputMethodSeat,
            PopupSurface,
        },
        presentation::PresentationFeedbackCachedState,
        text_input::{TextInputActivation, TextInputManagerState, TextInputSeat},
        viewporter::ViewportCachedState,
        virtual_keyboard::VirtualKeyboardManagerState,
    },
};

// SurfaceAttributes keeps the current regions, not whether they were set by
// this commit. Carry the request edges through the same transaction without
// copying region rectangles or treating a persistent region as fresh damage.
#[derive(Default)]
struct PopupRequests {
    input: bool,
    repaint: bool,
    // None leaves the previous content classification intact, including
    // across a temporary detach. A sync child can outlive its input focus.
    private_pixels: Option<bool>,
}

impl Cacheable for PopupRequests {
    fn commit(&mut self, _: &DisplayHandle) -> Self {
        std::mem::take(self)
    }

    fn merge_into(self, current: &mut Self, _: &DisplayHandle) {
        current.input |= self.input;
        current.repaint |= self.repaint;
        if self.private_pixels.is_some() {
            current.private_pixels = self.private_pixels;
        }
    }
}

pub(crate) fn private_pixels(states: &SurfaceData) -> bool {
    states
        .cached_state
        .get::<PopupRequests>()
        .current()
        .private_pixels
        == Some(true)
}

// Before the IME assigns a popup or subsurface role, an active protected
// editor can establish risk, but only a known popup parent can clear it.
fn pixel_policy(state: &Nagi, surface: &WlSurface) -> Option<bool> {
    if let Some(editor) = state.scene.input_popup_parent(surface) {
        return Some(state.scene.input_surface_private(editor));
    }
    let mut private = false;
    state.seat.text_input().with_active_text_input(|_, editor| {
        private = state.scene.input_surface_private(editor);
    });
    private.then_some(true)
}

// A private attachment stays private through a change of editor or policy.
// A public one can still become private before commit, and may reuse every
// pixel outside its damage. Classify before a synchronized commit can wait.
fn classify_pixels(states: &SurfaceData, private: bool) {
    let mut attrs = states.cached_state.get::<SurfaceAttributes>();
    let attrs = attrs.pending();
    let Some(BufferAssignment::NewBuffer(buffer)) = &attrs.buffer else {
        return;
    };
    let mut requests = states.cached_state.get::<PopupRequests>();
    let pending = requests.pending();
    if pending.private_pixels == Some(true) {
        return;
    }
    if !private {
        let Some(size) = buffer_dimensions(buffer) else {
            return;
        };
        let logical = size.to_logical(attrs.buffer_scale, attrs.buffer_transform.into());
        let mut viewport = states.cached_state.get::<ViewportCachedState>();
        let viewport = viewport.pending();
        // A cropped repaint says nothing about pixels a later viewport
        // can reveal. Only a complete refresh retires the previous mask.
        let full = attrs.damage.iter().any(|damage| match damage {
            Damage::Buffer(rect) => rect.contains_rect(Rectangle::from_size(size)),
            Damage::Surface(rect) => {
                viewport
                    .src
                    .is_none_or(|src| src == Rectangle::from_size(logical.to_f64()))
                    && rect.contains_rect(Rectangle::from_size(viewport.dst.unwrap_or(logical)))
            }
        });
        if !full {
            return;
        }
    }
    pending.private_pixels = Some(private);
}

fn has_children(states: &SurfaceData) -> bool {
    states
        .data_map
        .get::<SubsurfaceCount>()
        .is_some_and(|count| count.0.get() != 0)
}

fn classify_commit(surface: &WlSurface, private: bool) {
    let children = with_states(surface, |states| {
        classify_pixels(states, private);
        has_children(states)
    });
    // Smithay drains pending state without a child request or pre-commit hook
    // only at a non-synchronized commit. Each sync child then brings its whole
    // subtree, including descendants explicitly set to desync.
    if children && !is_sync_subsurface(surface) {
        for child in get_children(surface) {
            if is_sync_subsurface(&child) {
                with_surfaces_surface_tree(&child, |_, states| classify_pixels(states, private));
            }
        }
    }
}

pub(super) fn track_popup_request(
    state: &Nagi,
    client: &Client,
    surface: &WlSurface,
    request: &Request,
) {
    let ime = || state.seat.input_method().client().as_ref() == Some(client);
    let candidate = || {
        if !ime() {
            return None;
        }
        let root = crate::window::tree_root(surface);
        matches!(
            get_role(&root),
            None | Some(INPUT_POPUP_SURFACE_ROLE | SUBSURFACE_ROLE)
        )
        .then_some(root)
    };
    let input = match request {
        Request::Attach { buffer, .. } => {
            let Some(root) = candidate() else { return };
            // Only the last attach survives, including replacement by null.
            // None preserves the current mask; only commit can clear it.
            let private = buffer.is_some() && pixel_policy(state, &root) == Some(true);
            return with_states(surface, |states| {
                states
                    .cached_state
                    .get::<PopupRequests>()
                    .pending()
                    .private_pixels = private.then_some(true);
            });
        }
        Request::Commit => {
            if let Some(root) = candidate()
                && let Some(private) = pixel_policy(state, &root)
            {
                classify_commit(surface, private);
            }
            return;
        }
        Request::SetInputRegion { .. } => true,
        Request::SetOpaqueRegion { .. }
        | Request::SetBufferScale { .. }
        | Request::SetBufferTransform { .. } => false,
        _ => return,
    };
    if ime() && get_role(surface) == Some(INPUT_POPUP_SURFACE_ROLE) {
        with_states(surface, |states| {
            let mut requests = states.cached_state.get::<PopupRequests>();
            requests.pending().input |= input;
            requests.pending().repaint |= !input;
        });
    }
}

pub(super) enum PopupCommit {
    Tree,
    Root {
        input: bool,
        repaint: bool,
        callbacks: bool,
    },
}

impl PopupCommit {
    // Smithay consumes buffer assignments and damage in on_commit_buffer_handler.
    pub(super) fn take(surface: &WlSurface) -> Self {
        with_states(surface, |states| {
            let mut requests = states.cached_state.get::<PopupRequests>();
            let changes = requests.current();
            let input = std::mem::take(&mut changes.input);
            let repaint = std::mem::take(&mut changes.repaint);
            if has_children(states) {
                return Self::Tree;
            }
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let attrs = attrs.current();
            Self::Root {
                input,
                repaint: repaint
                    || attrs.buffer.is_some()
                    || attrs.buffer_delta.is_some()
                    || !attrs.damage.is_empty()
                    || !states
                        .cached_state
                        .get::<PresentationFeedbackCachedState>()
                        .current()
                        .callbacks
                        .is_empty(),
                callbacks: !attrs.frame_callbacks.is_empty(),
            }
        })
    }
}

impl Nagi {
    pub(crate) fn register_input_method(display: &DisplayHandle) {
        TextInputManagerState::new::<Self>(display);
        InputMethodManagerState::new::<Self, _>(display, |_| true);
        VirtualKeyboardManagerState::new::<Self, _>(display, |_| true);
    }

    fn input_popup_changed(&mut self) {
        self.scene.invalidate_surface_input();
        self.invalidate_pointer();
        self.request_active_redraw();
    }

    pub(super) fn input_popup_commit(&mut self, root: &WlSurface, commit: PopupCommit) {
        let change = self.scene.commit_input_popup(root);
        if matches!(change, PopupChange::Hidden) {
            return;
        }
        // A child commit or removal can change hits and pixels independently
        // of the root's view, as can a synchronized child on a parent commit.
        let PopupCommit::Root {
            input,
            repaint,
            callbacks,
        } = commit
        else {
            return self.input_popup_changed();
        };
        if matches!(change, PopupChange::Geometry) {
            return self.input_popup_changed();
        }
        if input {
            self.invalidate_pointer();
        }
        if repaint || matches!(change, PopupChange::Sampling) {
            self.request_active_redraw();
        } else if callbacks {
            if let Some(output) = with_states(root, |s| surface_primary_scanout_output(root, s))
                && self.scene.output() == Some(&output)
                && self.scanout_settled(&output)
            {
                if let Err(error) = self.schedule_callbacks(&output) {
                    self.fail(error);
                }
            } else {
                self.request_active_redraw();
            }
        }
    }

    pub(super) fn dismiss_input_popup(&mut self, root: &WlSurface) {
        if self.scene.remove_input_popup(root) {
            self.input_popup_changed();
        }
    }
}

// Smithay pairs text-input enter/leave with wl_keyboard focus and forwards
// committed state, preedit and text between the two protocol endpoints.
impl TextInputActivation for Nagi {}

impl InputMethodHandler for Nagi {
    fn keyboard_grab_ended(&mut self) {
        self.end_ime_grab();
    }

    fn new_popup(&mut self, surface: PopupSurface) {
        if surface.alive()
            && let Some(parent) = surface.get_parent()
            && self.scene.add_input_popup(
                surface.wl_surface(),
                &parent.surface,
                surface.text_input_rectangle(),
            )
        {
            self.input_popup_changed();
        }
    }

    fn dismiss_popup(&mut self, surface: PopupSurface) {
        self.dismiss_input_popup(surface.wl_surface());
    }

    fn popup_repositioned(&mut self, surface: PopupSurface) {
        if self
            .scene
            .reposition_input_popup(surface.wl_surface(), surface.text_input_rectangle())
        {
            self.input_popup_changed();
        }
    }

    fn parent_geometry(&self, parent: &WlSurface) -> Rectangle<i32, Logical> {
        let Some(mapping) = self.scene.surface_mapping(parent) else {
            return Rectangle::default();
        };
        let size = with_renderer_surface_state(parent, |s| s.surface_size())
            .flatten()
            .unwrap_or_default();
        Rectangle::new(mapping.global(Default::default()).to_i32_round(), size)
    }
}
