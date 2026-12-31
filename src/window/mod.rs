mod catalog;
pub(crate) use catalog::WindowRow;
mod geometry;
pub(crate) use geometry::{apply_popup_geometry, popup_origin, popups, track_geometry};
mod lifecycle;
mod mode;
mod outputs;
mod tags;
pub(crate) use lifecycle::WindowCommit;
pub(crate) use mode::Mode;
pub(crate) use tags::{Tag, TagAction};

use std::{borrow::Cow, cell::RefCell, collections::HashMap};

use crate::output::OutputId;

use smithay::{
    backend::renderer::utils::CommitCounter,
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
    decoration_commit: CommitCounter,
    modes: mode::Modes,
    fullscreen_output: Option<OutputId>,
    limits: crate::layout::Limits,
    root_surface: RootSurface,
    geometry: Option<WindowGeometry>,
    overlap_dirty: std::cell::Cell<bool>,
    render_candidate: std::cell::Cell<bool>,
    last_output_epoch: RefCell<HashMap<OutputId, bool>>,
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
    pub window: &'a Window,
    pub geometry: WindowGeometry,
    state: &'a WindowState,
}

impl ProjectedWindow<'_> {
    pub fn mark_candidate(&self) {
        self.state.render_candidate.set(true);
    }

    pub fn sync_overlap(&self, output: &OutputId, epoch: bool, force: bool) -> bool {
        self.state
            .last_output_epoch
            .borrow_mut()
            .insert(output.clone(), epoch);
        self.state.overlap_dirty.get() || force
    }
}

impl WindowState {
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
                policy: self
                    .rules
                    .policy(crate::config::windows::WindowMatch::default()),
                decoration_commit: Default::default(),
                modes: Default::default(),
                fullscreen_output: None,
                limits: Default::default(),
                root_surface: RootSurface::Single,
                geometry: None,
                overlap_dirty: Default::default(),
                render_candidate: Default::default(),
                last_output_epoch: Default::default(),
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

    pub(crate) fn urgent(&self, id: WindowId) -> bool {
        self.windows[&id].urgent_since.is_some()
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

    pub(crate) fn ids(&self) -> impl Iterator<Item = WindowId> + '_ {
        self.windows.keys().copied()
    }

    pub(crate) fn activate(&mut self, previous: Option<WindowId>, focused: Option<WindowId>) {
        for id in [previous, focused].into_iter().flatten() {
            if let Some(state) = self.windows.get_mut(&id)
                && matches!(state.mapping, Mapping::Mapped)
            {
                let active = Some(id) == focused;
                if active {
                    state.urgent_since = None;
                    self.focus_order += 1;
                    state.last_focus = std::num::NonZeroU64::new(self.focus_order);
                }
                state.window.set_activated(active);
                state.toplevel().send_pending_configure();
            }
        }
    }

    pub(crate) fn refresh_policy(&mut self, id: WindowId, floating: bool) -> bool {
        let rules = &self.rules;
        let state = self.windows.get_mut(&id).expect("registered window");
        let window = crate::config::windows::WindowMatch {
            floating,
            tags: &state.tags,
            ..Default::default()
        };
        let policy = if rules.is_empty() {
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
        state.decoration_commit.increment();
        true
    }

    pub(crate) fn opening(&self, id: WindowId) -> crate::config::windows::OpenPolicy {
        if self.rules.is_empty() {
            return Default::default();
        }
        let state = &self.windows[&id];
        let window = crate::config::windows::WindowMatch {
            floating: false,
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
    ) {
        let state = self.windows.get_mut(&id).expect("registered window");
        state.modes = state.modes.opening(&policy);
        if !policy.tags.is_empty() {
            state.tags = policy.tags;
        }
        if parent.is_some() || policy.floating == Some(true) {
            let fallback = state.geometry.unwrap().visual.size.to_f64();
            let size = (
                policy.width.map_or(fallback.w, f64::from),
                policy.height.map_or(fallback.h, f64::from),
            )
                .into();
            if let Some(parent) = parent {
                layout.insert_floating(id, limits, size, parent);
            } else {
                layout.insert_floating_root(id, limits, size);
            }
        } else {
            layout.insert_window(id, limits);
            if let Some(width) = policy.width {
                layout.resize_focused(crate::layout::Resize::SetWidth(width as i32));
            }
            if let Some(height) = policy.height {
                layout.resize_focused(crate::layout::Resize::SetHeight(height as i32));
            }
        }
    }

    pub(crate) fn render_window(
        &self,
        id: WindowId,
    ) -> (
        &Window,
        &crate::config::windows::WindowPolicy,
        CommitCounter,
        bool,
    ) {
        let state = &self.windows[&id];
        (
            &state.window,
            &state.policy,
            state.decoration_commit,
            state.urgent_since.is_some(),
        )
    }

    pub(crate) fn get(&self, id: WindowId) -> &Window {
        &self.windows[&id].window
    }

    pub(crate) fn projected_window(&self, id: WindowId) -> ProjectedWindow<'_> {
        let state = &self.windows[&id];
        ProjectedWindow {
            window: &state.window,
            geometry: state.geometry.expect("mapped window geometry"),
            state,
        }
    }

    pub(crate) fn departed_candidate(
        &self,
        id: WindowId,
        output: &OutputId,
        epoch: bool,
    ) -> Option<&Window> {
        let state = &self.windows[&id];
        (state.last_output_epoch.borrow().get(output).copied() != Some(epoch))
            .then_some(&state.window)
    }

    pub(crate) fn clear_overlap_dirty(&self) {
        for state in self.windows.values() {
            state.overlap_dirty.set(false);
        }
    }

    pub(crate) fn mapped(&self, id: WindowId) -> bool {
        matches!(self.windows[&id].mapping, Mapping::Mapped)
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
