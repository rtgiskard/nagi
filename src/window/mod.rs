mod catalog;
pub(crate) use catalog::WindowRow;
mod geometry;
pub(crate) use geometry::{apply_popup_geometry, popup_origin, popups, track_geometry};
mod lifecycle;
mod mode;
mod outputs;
mod tags;
pub(crate) use mode::Mode;
pub(crate) use tags::{Tag, TagAction};

use std::{borrow::Cow, collections::HashMap};

use crate::output::OutputId;

use smithay::{
    desktop::Window,
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{Logical, Serial, Size},
    wayland::{
        compositor::{SUBSURFACE_ROLE, get_parent, get_role, with_states},
        shell::xdg::{
            ToplevelSurface, XDG_POPUP_ROLE, XdgPopupSurfaceData, XdgToplevelSurfaceData,
        },
    },
};

// Direct children still linked to this surface.
#[derive(Default)]
pub(crate) struct SubsurfaceCount(pub std::cell::Cell<usize>);

// Walk the live links, not PopupManager's visible list: a popup is already
// filtered out there when its role or underlying surface is destroyed.
pub(crate) fn tree_root(surface: &WlSurface) -> Cow<'_, WlSurface> {
    let mut root = Cow::Borrowed(surface);
    loop {
        let parent = match get_role(&root) {
            Some(SUBSURFACE_ROLE) => get_parent(&root),
            Some(XDG_POPUP_ROLE) => with_states(&root, |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .expect("xdg popup data")
                    .lock()
                    .expect("xdg popup state")
                    .parent
                    .clone()
            }),
            _ => None,
        };
        let Some(parent) = parent else {
            return root;
        };
        root = Cow::Owned(parent);
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WindowId(u64);

impl std::fmt::Display for WindowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl WindowId {
    pub(crate) const fn from_raw(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Clone, Copy)]
enum Mapping {
    AwaitingCommit,
    AwaitingBuffer(Serial),
    Mapped,
}

impl Mapping {
    fn accepts_buffer(self, ack: Option<Serial>) -> bool {
        match self {
            Self::AwaitingCommit => false,
            Self::AwaitingBuffer(initial) => ack.is_some_and(|serial| serial >= initial),
            Self::Mapped => true,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootSurface {
    Plain,
    Single,
    Tree,
}

struct WindowState {
    window: Window,
    mapping: Mapping,
    urgent_since: Option<std::time::Instant>,
    last_focus: Option<std::num::NonZeroU64>,
    tags: Vec<Tag>,
    policy: crate::config::windows::WindowPolicy,
    modes: mode::Modes,
    fullscreen_output: Option<OutputId>,
    limits: crate::layout::Limits,
    root_surface: RootSurface,
    geometry: Option<WindowGeometry>,
    render_candidate: std::cell::Cell<bool>,
    resize: Option<Resize>,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct WindowGeometry {
    pub visual: smithay::utils::Rectangle<i32, Logical>,
    pub bounds: smithay::utils::Rectangle<i32, Logical>,
}

struct Resize {
    serial: Serial,
    latest: Option<Size<i32, Logical>>,
}

pub(crate) struct ProjectedWindow<'a> {
    pub geometry: WindowGeometry,
    state: &'a WindowState,
}

impl ProjectedWindow<'_> {
    pub fn mark_candidate(&self) {
        self.state.render_candidate.set(true);
    }
}

pub(crate) struct WindowStatus {
    pub urgent: bool,
    pub mode: Option<Mode>,
    pub corner_radius: f32,
}

impl WindowStatus {
    pub(crate) fn allows_tabs(&self) -> bool {
        self.mode.is_none()
    }
}

impl WindowState {
    fn status(&self) -> WindowStatus {
        let mode = self.modes.effective();
        WindowStatus {
            urgent: self.urgent_since.is_some(),
            mode,
            corner_radius: self
                .policy
                .corner_radius
                .unwrap_or(if mode == Some(Mode::Fullscreen) {
                    0.
                } else {
                    4.
                }),
        }
    }

    fn toplevel(&self) -> &ToplevelSurface {
        self.window.toplevel().expect("registered xdg toplevel")
    }
}

#[derive(Default)]
pub struct WindowRegistry {
    pub(crate) rules: crate::config::windows::Windows,
    next_id: u64,
    focus_order: u64,
    surfaces: HashMap<ObjectId, WindowId>,
    windows: HashMap<WindowId, WindowState>,
}

impl WindowRegistry {
    pub(crate) fn insert(&mut self, surface: ToplevelSurface) {
        track_geometry(surface.wl_surface());
        self.next_id += 1;
        let id = WindowId(self.next_id);
        self.surfaces.insert(surface.wl_surface().id(), id);
        self.windows.insert(
            id,
            WindowState {
                window: Window::new_wayland_window(surface),
                mapping: Mapping::AwaitingCommit,
                urgent_since: None,
                last_focus: None,
                tags: Vec::new(),
                // Mapping resolves the current role metadata and final layer.
                policy: Default::default(),
                modes: Default::default(),
                fullscreen_output: None,
                limits: Default::default(),
                root_surface: RootSurface::Single,
                geometry: None,
                render_candidate: Default::default(),
                resize: None,
            },
        );
    }

    pub(crate) fn mapped_toplevel(&self, id: WindowId) -> Option<&ToplevelSurface> {
        self.windows
            .get(&id)
            .filter(|state| matches!(state.mapping, Mapping::Mapped))
            .map(WindowState::toplevel)
    }

    pub(crate) fn focus_surface(&self, id: WindowId) -> Option<WlSurface> {
        self.mapped_toplevel(id).map(|top| top.wl_surface().clone())
    }

    pub(crate) fn status(&self, id: WindowId) -> WindowStatus {
        self.windows[&id].status()
    }

    pub(crate) fn mark_urgent(&mut self, id: WindowId) -> bool {
        let state = self.windows.get_mut(&id).unwrap();
        if state.urgent_since.is_some() {
            return false;
        }
        state.urgent_since = Some(std::time::Instant::now());
        true
    }

    pub(crate) fn oldest_urgent(&self) -> Option<WindowId> {
        self.windows
            .iter()
            .filter_map(|(&id, state)| Some((state.urgent_since?, id)))
            .min()
            .map(|(_, id)| id)
    }

    pub(crate) fn previous_window(&self, focused: Option<WindowId>) -> Option<WindowId> {
        self.windows
            .iter()
            .filter(|&(&id, _)| Some(id) != focused)
            .filter_map(|(&id, state)| Some((state.last_focus?, id)))
            .max()
            .map(|(_, id)| id)
    }

    pub(crate) fn activate(
        &mut self,
        previous: Option<WindowId>,
        focused: Option<WindowId>,
    ) -> Option<WindowId> {
        let mut cleared = None;
        for id in [previous, focused].into_iter().flatten() {
            if let Some(state) = self.windows.get_mut(&id)
                && matches!(state.mapping, Mapping::Mapped)
            {
                let active = Some(id) == focused;
                if active {
                    cleared = state.urgent_since.take().map(|_| id);
                    self.focus_order += 1;
                    state.last_focus = std::num::NonZeroU64::new(self.focus_order);
                }
                // A hidden client can ack a resize but defer its commit until
                // the next frame callback. Supersede the wait on activation
                // rather than showing the intermediate size for another frame.
                if state.window.set_activated(active)
                    && active
                    && let Some(resize) = state.resize.take()
                {
                    state
                        .toplevel()
                        .with_pending_state(|pending| pending.size = resize.latest);
                }
                state.toplevel().send_pending_configure();
            }
        }
        cleared
    }

    pub(crate) fn refresh_policy(&mut self, id: WindowId, floating: bool) -> bool {
        let state = self.windows.get_mut(&id).expect("registered window");
        Self::apply_policy(state, &self.rules, floating)
    }

    fn apply_policy(
        state: &mut WindowState,
        rules: &crate::config::windows::Windows,
        floating: bool,
    ) -> bool {
        let window = crate::config::windows::WindowMatch {
            floating,
            tags: &state.tags,
            ..Default::default()
        };
        let policy = if !rules.depends_on_title() && !rules.depends_on_app_id() {
            rules.policy(window)
        } else {
            with_states(state.toplevel().wl_surface(), |states| {
                let role = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .expect("xdg toplevel data")
                    .lock()
                    .unwrap();
                rules.policy(crate::config::windows::WindowMatch {
                    app_id: role.app_id.as_deref(),
                    title: role.title.as_deref(),
                    ..window
                })
            })
        };
        if state.policy == policy {
            return false;
        }
        state.policy = policy;
        true
    }

    pub(crate) fn opening(&self, id: WindowId) -> crate::config::windows::OpenPolicy {
        if !self.rules.has_opening_rules() {
            return crate::config::windows::OpenPolicy {
                floating: self.rules.open_floating,
                ..Default::default()
            };
        }
        let state = &self.windows[&id];
        let window = crate::config::windows::WindowMatch {
            tags: &state.tags,
            ..Default::default()
        };
        with_states(state.toplevel().wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .expect("xdg toplevel data")
                .lock()
                .unwrap();
            self.rules.opening(crate::config::windows::WindowMatch {
                app_id: role.app_id.as_deref(),
                title: role.title.as_deref(),
                ..window
            })
        })
    }

    pub(crate) fn place_window(
        &mut self,
        layout: &mut crate::layout::LayoutState,
        id: WindowId,
        parent: Option<WindowId>,
        limits: crate::layout::Limits,
        policy: crate::config::windows::OpenPolicy,
    ) -> bool {
        let state = self.windows.get_mut(&id).expect("registered window");
        state.modes = state.modes.opening(&policy);
        let floating = policy.opens_floating(parent, limits);
        if !policy.tags.is_empty() {
            state.tags = policy.tags;
        }
        let current = if floating {
            let fallback = state.geometry.unwrap().visual.size.to_f64();
            let size = (
                policy.width.map_or(fallback.w, f64::from),
                policy.height.map_or(fallback.h, f64::from),
            )
                .into();
            if let Some(parent) = parent {
                layout.insert_floating(id, limits, size, parent)
            } else {
                layout.insert_floating_root(id, limits, size);
                true
            }
        } else {
            layout.insert_mapped_window(id, limits, state.geometry.unwrap().visual.size.w);
            if let Some(width) = policy.width {
                layout.resize_focused(crate::layout::Resize::width_px(width as i32));
            }
            if let Some(height) = policy.height {
                layout.resize_focused(crate::layout::Resize::height_px(height as i32));
            }
            true
        };
        self.refresh_policy(id, floating);
        current
    }

    pub(crate) fn render_window(
        &self,
        id: WindowId,
    ) -> (&Window, &crate::config::windows::WindowPolicy, WindowStatus) {
        let state = &self.windows[&id];
        (&state.window, &state.policy, state.status())
    }

    pub(crate) fn get(&self, id: WindowId) -> &Window {
        &self.windows[&id].window
    }

    pub(crate) fn projected_window(&self, id: WindowId) -> ProjectedWindow<'_> {
        let state = &self.windows[&id];
        ProjectedWindow {
            geometry: state.geometry.expect("mapped window geometry"),
            state,
        }
    }

    pub(crate) fn mapped(&self, id: WindowId) -> bool {
        matches!(self.windows[&id].mapping, Mapping::Mapped)
    }

    pub(crate) fn is_candidate(&self, id: WindowId) -> bool {
        self.windows[&id].render_candidate.get()
    }

    pub(crate) fn clear_candidate(&self, id: WindowId) {
        self.windows[&id].render_candidate.set(false);
    }

    pub(crate) fn owner(&self, surface: &WlSurface) -> Option<WindowId> {
        self.id_for_surface(&tree_root(surface))
    }

    pub fn id_for_surface(&self, surface: &WlSurface) -> Option<WindowId> {
        self.surfaces.get(&surface.id()).copied()
    }
}

impl crate::state::Nagi {
    pub(crate) fn refresh_window_style(&mut self, id: WindowId) {
        let floating = self.scene.layout.is_floating(id);
        let windows = &mut self.scene.windows;
        let state = windows.windows.get_mut(&id).expect("registered window");
        let segment = |state: &WindowState| {
            let ring = &state.policy.focus_ring;
            if state.urgent_since.is_some() {
                ring.urgent
            } else {
                crate::config::paint::Paint::Solid(ring.inactive_color)
            }
        };
        let old = (!floating && self.scene.layout.options.tab_indicator.is_some())
            .then(|| segment(state));
        if !WindowRegistry::apply_policy(state, &windows.rules, floating)
            || !matches!(state.mapping, Mapping::Mapped)
        {
            return;
        }
        if old.is_some_and(|paint| paint != segment(state))
            && let Some(owner) = self.scene.tab_indicator_owner(id)
            && owner != id
        {
            self.window_content_changed(owner, false);
        }
        // An input grab can outlive the projection of its original target.
        self.window_content_changed(id, true);
    }
}

#[cfg(test)]
mod tests {
    use super::Mapping;

    #[test]
    fn remap_requires_an_ack_from_the_new_configure_sequence() {
        let old = u32::MAX.into();
        assert!(!Mapping::AwaitingCommit.accepts_buffer(Some(old)));
        let remap = Mapping::AwaitingBuffer(1.into());
        assert!(!remap.accepts_buffer(None));
        assert!(!remap.accepts_buffer(Some(old)));
        assert!(remap.accepts_buffer(Some(1.into())));
        assert!(remap.accepts_buffer(Some(2.into())));
    }
}
