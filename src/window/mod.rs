mod catalog;
mod geometry;
pub(crate) use geometry::{apply_popup_geometry, popup_origin, popups, track_geometry};
mod lifecycle;
mod mode;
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
    limits: crate::layout::Limits,
    root_surface: RootSurface,
    geometry: Option<WindowGeometry>,
    overlap_dirty: std::cell::Cell<bool>,
    render_candidate: std::cell::Cell<bool>,
    last_output_epoch: RefCell<HashMap<OutputId, bool>>,
    resize: Option<Resize>,
    measured_size: Option<Size<i32, Logical>>,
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
                limits: Default::default(),
                root_surface: RootSurface::Single,
                geometry: None,
                overlap_dirty: Default::default(),
                render_candidate: Default::default(),
                last_output_epoch: Default::default(),
                resize: None,
                measured_size: None,
            },
        );
    }

    pub(crate) fn focus_surface(&self, id: WindowId) -> Option<WlSurface> {
        self.windows
            .get(&id)
            .filter(|state| matches!(state.mapping, Mapping::Mapped))
            .map(|state| state.toplevel().wl_surface().clone())
    }

    pub(crate) fn mark_urgent(&mut self, id: WindowId) -> bool {
        let state = self.windows.get_mut(&id).unwrap();
        if state.urgent_since.is_some() {
            return false;
        }
        state.urgent_since = Some(std::time::Instant::now());
        if state.policy.focus_ring {
            state.decoration_commit.increment();
        }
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

    pub(crate) fn activate(&mut self, previous: Option<WindowId>, focused: Option<WindowId>) {
        for id in [previous, focused].into_iter().flatten() {
            if let Some(state) = self.windows.get_mut(&id)
                && matches!(state.mapping, Mapping::Mapped)
            {
                let active = Some(id) == focused;
                let urgent_cleared = active && state.urgent_since.take().is_some();
                if active {
                    self.focus_order += 1;
                    state.last_focus = std::num::NonZeroU64::new(self.focus_order);
                }
                if state.policy.focus_ring && (active || urgent_cleared) {
                    state.decoration_commit.increment();
                }
                state.window.set_activated(active);
                state.toplevel().send_pending_configure();
            }
        }
    }

    pub(crate) fn refresh_policy(&mut self, id: WindowId, floating: bool) -> bool {
        let rules = &self.rules;
        let state = self.windows.get_mut(&id).expect("registered window");
        let policy = with_states(state.toplevel().wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .expect("xdg toplevel data")
                .lock()
                .unwrap();
            rules.policy(crate::config::windows::WindowMatch {
                app_id: role.app_id.as_deref(),
                title: role.title.as_deref(),
                floating,
                tags: &state.tags,
            })
        });
        if state.policy == policy {
            return false;
        }
        state.policy = policy;
        state.decoration_commit.increment();
        true
    }

    pub(crate) fn render_window(
        &self,
        id: WindowId,
    ) -> (
        &Window,
        crate::config::windows::WindowPolicy,
        CommitCounter,
        bool,
    ) {
        let state = &self.windows[&id];
        (
            &state.window,
            state.policy,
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

    pub(crate) fn begin_measurement(&mut self) {
        for state in self.windows.values_mut() {
            if matches!(state.mapping, Mapping::Mapped) {
                state.measured_size = state.geometry.map(|geometry| geometry.visual.size);
            }
        }
    }

    pub(crate) fn measure_resize(&mut self, id: WindowId) -> bool {
        let state = self.windows.get_mut(&id).expect("registered window");
        let size = state.geometry.expect("mapped window").visual.size;
        record_size(&mut state.measured_size, size)
    }

    pub(crate) fn owner(&self, surface: &WlSurface) -> Option<WindowId> {
        self.id_for_surface(&tree_root(surface))
    }

    pub fn id_for_surface(&self, surface: &WlSurface) -> Option<WindowId> {
        self.surfaces.get(&surface.id()).copied()
    }
}

fn record_size(previous: &mut Option<Size<i32, Logical>>, size: Size<i32, Logical>) -> bool {
    previous.replace(size).is_some_and(|old| old != size)
}

#[cfg(test)]
mod tests {
    use super::{Mapping, record_size};

    #[test]
    fn resize_uses_the_previous_committed_geometry_in_both_directions() {
        let mut last = None;
        assert!(!record_size(&mut last, (800, 600).into()));
        assert!(record_size(&mut last, (400, 300).into()));
        assert!(!record_size(&mut last, (400, 300).into()));
        assert!(record_size(&mut last, (800, 600).into()));
    }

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
