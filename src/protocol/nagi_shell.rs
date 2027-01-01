use crate::{
    layout::{WorkspaceId, WorkspaceView},
    output::OutputId,
    scene::Scene,
    state::Nagi,
    window::{Mode, WindowId, WindowStatus},
};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use wayland_server::{
    self, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    backend::{ClientId, GlobalId, ObjectId},
    protocol::wl_output,
};

// The scanner reads the XML inside its proc macros, outside rustc's dep-info.
const _: &[u8] = include_bytes!("../../protocol/nagi-shell-v1.xml");

mod __interfaces {
    wayland_scanner::generate_interfaces!("protocol/nagi-shell-v1.xml");
}
use __interfaces::*;
wayland_scanner::generate_server_code!("protocol/nagi-shell-v1.xml");

pub(crate) mod client {
    use super::__interfaces::*;
    use wayland_client::{self, protocol::wl_output};
    wayland_scanner::generate_client_code!("protocol/nagi-shell-v1.xml");
}

pub use nagi_overview_v1::NagiOverviewV1;
pub use nagi_shell_v1::NagiShellV1;
#[allow(unused_imports)]
pub use nagi_toplevel_v1::NagiToplevelV1;
#[allow(unused_imports)]
pub use nagi_workspace_v1::NagiWorkspaceV1;

pub fn register<D>(display: &DisplayHandle) -> GlobalId
where
    D: GlobalDispatch<NagiShellV1, ()> + 'static,
{
    display.create_global::<D, NagiShellV1, _>(NagiShellV1::interface().version, ())
}

mod control;
mod desktop;
mod diagnostics;
mod inspect;

use nagi_control_v1::NagiControlV1;
use nagi_diagnostics_v1::NagiDiagnosticsV1;
use nagi_inspect_v1::NagiInspectV1;
use nagi_overview_v1::State as OverviewState;
use nagi_shell_v1::{Capability, Error as ShellError};
use nagi_toplevel_v1::State as ToplevelState;
use nagi_workspace_v1::State as WorkspaceState;

const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_ROOTS: usize = MAX_SUBSCRIPTIONS + 8;
const MAX_RETIRED: usize = 4096;

// Removed children can outlive their root and a new mapping of the same
// logical ID. Wire numbers are unique within one client until destroyed(),
// which releases the number before it can be reused.
#[derive(Default)]
struct Retired(HashMap<ClientId, HashSet<u32>>);

impl Retired {
    fn add(&mut self, shell: &NagiShellV1, client: &Client, id: ObjectId) {
        let children = self.0.entry(client.id()).or_default();
        if children.len() == MAX_RETIRED {
            shell.post_error(
                ShellError::SubscriptionLimit,
                "too many removed shell objects awaiting destroy",
            );
        } else {
            children.insert(id.protocol_id());
        }
    }

    fn release(&mut self, client: ClientId, id: ObjectId) {
        if let Entry::Occupied(mut entry) = self.0.entry(client) {
            entry.get_mut().remove(&id.protocol_id());
            if entry.get().is_empty() {
                entry.remove();
            }
        }
    }
}

fn toplevel_flags(status: WindowStatus, focused: bool, floating: bool) -> ToplevelState {
    let mut flags = ToplevelState::empty();
    flags.set(ToplevelState::Focused, focused);
    flags.set(ToplevelState::Urgent, status.urgent);
    flags.set(ToplevelState::Floating, floating);
    flags.set(
        ToplevelState::Fullscreen,
        status.mode == Some(Mode::Fullscreen),
    );
    flags.set(
        ToplevelState::Maximized,
        status.mode == Some(Mode::Maximize),
    );
    flags
}

#[derive(Default)]
pub(crate) struct Shell {
    subscriptions: Vec<Subscription>,
    retired: Retired,
    measurement: Option<diagnostics::Measurement>,
    pending: Pending,
}

// A terminal may update its title on every command. Keep that common batch
// constant-size; mixed batches still use the desktop's ordering and lifetime rules.
#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Pending {
    #[default]
    Idle,
    Drag,
    // Geometry is read via inspection. Only metadata needs child events.
    Sample(Option<WindowId>),
    Desktop,
}

impl Pending {
    fn ready(self) -> bool {
        matches!(self, Self::Sample(_) | Self::Desktop)
    }
}

impl Shell {
    pub(super) fn metadata_changed(&mut self, id: WindowId) {
        let mut known = false;
        for sub in &mut self.subscriptions {
            if let Some(item) = sub.toplevels.get_mut(&id) {
                item.metadata_dirty = true;
                known = true;
            }
        }
        // An unmapped window will publish current metadata on its first map.
        if known {
            self.pending = match self.pending {
                Pending::Idle | Pending::Drag | Pending::Sample(None) => Pending::Sample(Some(id)),
                Pending::Sample(Some(old)) if old == id => self.pending,
                _ => Pending::Desktop,
            };
        }
    }

    pub(crate) fn changed(&mut self) {
        if !self.subscriptions.is_empty() {
            self.pending = Pending::Desktop;
        }
    }

    pub(crate) fn drag_changed(&mut self) {
        if !self.subscriptions.is_empty() && self.pending == Pending::Idle {
            self.pending = Pending::Drag;
        }
    }

    pub(crate) fn flush_drag(&mut self) {
        if self.pending == Pending::Drag {
            self.pending = Pending::Sample(None);
        }
    }

    fn remove(&mut self, shell: &NagiShellV1) -> Option<Subscription> {
        let index = self.subscriptions.iter().position(|s| s.shell == *shell)?;
        let removed = self.subscriptions.swap_remove(index);
        if self.subscriptions.is_empty() {
            self.pending = Pending::Idle;
        }
        Some(removed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Desktop {
    Unavailable,
    Available,
    Active,
}

struct Subscription {
    shell: NagiShellV1,
    desktop: Desktop,
    control: Option<NagiControlV1>,
    inspection: Option<NagiInspectV1>,
    diagnostics: Option<NagiDiagnosticsV1>,
    overview: Option<NagiOverviewV1>,
    overview_state: Option<OverviewState>,
    inspection_serial: u32,
    serial: u32,
    focus: Option<WindowId>,
    workspaces: HashMap<WorkspaceId, Workspace>,
    toplevels: HashMap<WindowId, Toplevel>,
    outputs: HashMap<OutputId, (bool, bool)>,
    output_focus: Option<OutputId>,
}

// A missing resource means the client opted out of this still-live object.
struct Workspace {
    resource: Option<NagiWorkspaceV1>,
    seen: bool,
    index: usize,
    state: WorkspaceState,
    // Only links actually sent to this subscriber, not the layout selection.
    selected: Option<WindowId>,
    output: Option<OutputId>,
}

impl Workspace {
    fn update(
        &mut self,
        ws: &WorkspaceView<'_>,
        urgent: bool,
        toplevels: &HashMap<WindowId, Toplevel>,
    ) {
        let Some(resource) = &self.resource else {
            return;
        };
        let mut flags = if ws.active {
            WorkspaceState::Active
        } else {
            WorkspaceState::Hidden
        };
        flags.set(WorkspaceState::Urgent, urgent);
        if self.state != flags {
            resource.state(flags);
            self.state = flags;
        }
        let selected = ws.selected();
        if selected != self.selected {
            let top = selected.and_then(|id| toplevels[&id].resource.as_ref());
            if top.is_some() || self.selected.is_some() {
                resource.selected(top);
                self.selected = top.and(selected);
            }
        }
    }
}

struct Toplevel {
    resource: Option<NagiToplevelV1>,
    seen: bool,
    workspace: Option<WorkspaceId>,
    state: ToplevelState,
    metadata_dirty: bool,
    app_id: Option<String>,
    title: Option<String>,
}

impl Toplevel {
    fn publish_metadata(&mut self, scene: &Scene, id: WindowId, new: bool) {
        let Some(resource) = &self.resource else {
            return;
        };
        self.metadata_dirty = false;
        let surface = scene
            .windows
            .get(id)
            .toplevel()
            .expect("mapped xdg toplevel");
        with_states(surface.wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            if new || self.app_id != role.app_id {
                self.app_id.clone_from(&role.app_id);
                resource.app_id(self.app_id.clone());
            }
            if new || self.title != role.title {
                self.title.clone_from(&role.title);
                resource.title(self.title.clone());
            }
        });
    }
}

fn each_workspace<'a, E>(
    scene: &'a Scene,
    mut f: impl FnMut(WorkspaceView<'a>, Option<&'a OutputId>) -> Result<(), E>,
) -> Result<(), E> {
    if scene.layout.active_output().is_none() {
        for ws in scene.layout.workspaces() {
            f(ws, None)?;
        }
    } else {
        for id in scene.output_ids() {
            for ws in scene.layout.workspaces_for(id) {
                f(ws, Some(id))?;
            }
        }
    }
    Ok(())
}

impl Subscription {
    fn workspace_active(&self, id: &WorkspaceId, resource: &NagiWorkspaceV1) -> bool {
        self.workspaces
            .get(id)
            .is_some_and(|item| item.resource.as_ref() == Some(resource))
    }

    fn toplevel_active(&self, id: &WindowId, resource: &NagiToplevelV1) -> bool {
        self.toplevels
            .get(id)
            .is_some_and(|item| item.resource.as_ref() == Some(resource))
    }

    fn done(&mut self) {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.shell.done(self.serial);
    }

    fn finish(mut self, client: &Client, retired: &mut Retired) {
        if let Some(control) = self.control.take() {
            control.removed();
        }
        if let Some(inspection) = self.inspection.take() {
            inspection.removed();
        }
        if let Some(diagnostics) = self.diagnostics.take() {
            diagnostics.removed();
        }
        if let Some(overview) = self.overview.take() {
            overview.removed();
        }
        for item in self.toplevels.values().filter_map(|t| t.resource.as_ref()) {
            item.removed();
            retired.add(&self.shell, client, Resource::id(item));
        }
        for item in self.workspaces.values().filter_map(|w| w.resource.as_ref()) {
            item.removed();
            retired.add(&self.shell, client, Resource::id(item));
        }
        self.done();
        self.shell.finished();
    }

    fn cancel(self, display: &DisplayHandle) {
        let handle = display.backend_handle();
        if let Some(control) = self.control {
            let _ = handle.destroy_object::<Nagi>(&control.id());
        }
        if let Some(inspection) = self.inspection {
            let _ = handle.destroy_object::<Nagi>(&inspection.id());
        }
        if let Some(diagnostics) = self.diagnostics {
            let _ = handle.destroy_object::<Nagi>(&diagnostics.id());
        }
        if let Some(overview) = self.overview {
            let _ = handle.destroy_object::<Nagi>(&overview.id());
        }
        for item in self.toplevels.values().filter_map(|t| t.resource.as_ref()) {
            let _ = handle.destroy_object::<Nagi>(&Resource::id(item));
        }
        for item in self.workspaces.values().filter_map(|w| w.resource.as_ref()) {
            let _ = handle.destroy_object::<Nagi>(&Resource::id(item));
        }
    }
}

impl Nagi {
    pub(crate) fn cancel_pending_measurement(&mut self) {
        diagnostics::cancel_pending(self);
    }

    pub(crate) fn publish_shell(&mut self) {
        if !self.nagi_shell.pending.ready() {
            return;
        }
        let pending = std::mem::take(&mut self.nagi_shell.pending);
        let focused = self.focused_window();
        let overview_state = if self.scene.overview.open() {
            OverviewState::Open
        } else {
            OverviewState::Closed
        };
        for i in (0..self.nagi_shell.subscriptions.len()).rev() {
            let sub = &mut self.nagi_shell.subscriptions[i];
            if let Some(overview) = &sub.overview
                && sub.overview_state != Some(overview_state)
            {
                overview.state(overview_state);
                sub.overview_state = Some(overview_state);
                if sub.desktop != Desktop::Active {
                    sub.done();
                }
            }
            if sub.desktop == Desktop::Active
                && let Pending::Sample(metadata) = pending
            {
                if let Some(id) = metadata
                    && let Some(item) = sub.toplevels.get_mut(&id)
                    && item.metadata_dirty
                {
                    item.publish_metadata(&self.scene, id, false);
                }
                // Inspection streams also rely on empty done barriers.
                sub.done();
                continue;
            }
            if sub.desktop == Desktop::Active
                && !sub.shell.client().is_some_and(|client| {
                    sub.publish(
                        &self.display_handle,
                        &client,
                        &self.scene,
                        &self.capture,
                        focused,
                        &mut self.nagi_shell.retired,
                    )
                    .is_ok()
                })
            {
                let sub = self.nagi_shell.subscriptions.swap_remove(i);
                diagnostics::cancel(self, sub.diagnostics.as_ref());
                sub.cancel(&self.display_handle);
            }
        }
    }
}

impl GlobalDispatch<NagiShellV1, ()> for Nagi {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<NagiShellV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shell = data_init.init(resource, ());
        if shell.version() != NagiShellV1::interface().version {
            shell.post_error(
                ShellError::UnsupportedVersion,
                "unsupported nagi_shell_v1 interface version",
            );
            return;
        }
        let subscriptions = &state.nagi_shell.subscriptions;
        if subscriptions.len() >= MAX_ROOTS
            || subscriptions
                .iter()
                .any(|s| s.shell.id().same_client_as(&shell.id()))
        {
            shell.post_error(
                ShellError::SubscriptionLimit,
                "shell subscription limit reached",
            );
            return;
        }
        // Keep short requests usable even when every desktop stream is taken.
        let desktop = subscriptions
            .iter()
            .filter(|sub| sub.desktop == Desktop::Active)
            .count()
            < MAX_SUBSCRIPTIONS;
        let mut flags = Capability::Overview | Capability::Control | Capability::Inspection;
        flags.set(Capability::Desktop, desktop);
        flags.set(Capability::Diagnostics, state.direct_session());
        shell.capabilities(flags);
        let mut sub = Subscription {
            shell,
            desktop: if desktop {
                Desktop::Available
            } else {
                Desktop::Unavailable
            },
            control: None,
            inspection: None,
            diagnostics: None,
            overview: None,
            overview_state: None,
            inspection_serial: 0,
            serial: 0,
            focus: None,
            workspaces: HashMap::new(),
            toplevels: HashMap::new(),
            outputs: HashMap::new(),
            output_focus: None,
        };
        sub.done();
        state.nagi_shell.subscriptions.push(sub);
    }
}

impl Dispatch<NagiShellV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        client: &Client,
        shell: &NagiShellV1,
        request: nagi_shell_v1::Request,
        _: &(),
        display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            nagi_shell_v1::Request::SubscribeDesktop => {
                let focused = state.focused_window();
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let full = subscriptions
                    .iter()
                    .filter(|s| s.desktop == Desktop::Active)
                    .count()
                    >= MAX_SUBSCRIPTIONS;
                let Some(index) = subscriptions.iter().position(|s| s.shell == *shell) else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                let sub = &mut subscriptions[index];
                if sub.desktop == Desktop::Active {
                    shell.post_error(ShellError::DuplicateExtension, "desktop already subscribed");
                    return;
                }
                if sub.desktop == Desktop::Unavailable || full {
                    shell.post_error(
                        ShellError::SubscriptionLimit,
                        "desktop subscription limit reached",
                    );
                    return;
                }
                if sub
                    .publish(
                        display,
                        client,
                        &state.scene,
                        &state.capture,
                        focused,
                        &mut state.nagi_shell.retired,
                    )
                    .is_err()
                {
                    let sub = subscriptions.swap_remove(index);
                    diagnostics::cancel(state, sub.diagnostics.as_ref());
                    sub.cancel(display);
                } else {
                    sub.desktop = Desktop::Active;
                }
            }
            nagi_shell_v1::Request::Overview { overview } => {
                let overview = data_init.init(overview, ());
                let Some(sub) = state
                    .nagi_shell
                    .subscriptions
                    .iter_mut()
                    .find(|sub| sub.shell == *shell)
                else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                if sub.overview.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "overview object already exists",
                    );
                } else {
                    if !state.nagi_shell.pending.ready() {
                        let initial = if state.scene.overview.open() {
                            OverviewState::Open
                        } else {
                            OverviewState::Closed
                        };
                        overview.state(initial);
                        sub.overview_state = Some(initial);
                        sub.done();
                    }
                    sub.overview = Some(overview);
                }
            }
            nagi_shell_v1::Request::Control { control } => {
                let control = data_init.init(control, ());
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                if sub.control.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "control object already exists",
                    );
                } else {
                    sub.control = Some(control);
                }
            }
            nagi_shell_v1::Request::Inspect { inspection } => {
                let inspection = data_init.init(inspection, ());
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                if sub.inspection.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "inspection object already exists",
                    );
                    return;
                }
                // The backend finishes initializing this new_id after request
                // dispatch returns. Neither done nor failed may destroy it here.
                sub.inspection = Some(inspection.clone());
                sub.inspection_serial = sub.inspection_serial.wrapping_add(1).max(1);
                let serial = sub.inspection_serial;
                inspect::publish(state, &inspection, serial);
            }
            nagi_shell_v1::Request::Diagnostics { diagnostics } => {
                let diagnostics = data_init.init(diagnostics, ());
                if !state.direct_session() {
                    shell.post_error(
                        ShellError::UnsupportedExtension,
                        "diagnostics capability not advertised",
                    );
                    return;
                }
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                if sub.diagnostics.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "diagnostics object already exists",
                    );
                } else {
                    sub.diagnostics = Some(diagnostics);
                }
            }
            nagi_shell_v1::Request::Stop => {
                if let Some(sub) = state.nagi_shell.remove(shell) {
                    diagnostics::cancel(state, sub.diagnostics.as_ref());
                    sub.finish(client, &mut state.nagi_shell.retired);
                }
            }
            nagi_shell_v1::Request::Destroy => {
                if let Some(sub) = state.nagi_shell.remove(shell) {
                    diagnostics::cancel(state, sub.diagnostics.as_ref());
                    sub.cancel(display);
                }
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, shell: &NagiShellV1, _: &()) {
        if let Some(sub) = state.nagi_shell.remove(shell) {
            diagnostics::cancel(state, sub.diagnostics.as_ref());
        }
    }
}

impl Dispatch<NagiOverviewV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        overview: &NagiOverviewV1,
        nagi_overview_v1::Request::Destroy: nagi_overview_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        let Some(sub) = state
            .nagi_shell
            .subscriptions
            .iter_mut()
            .find(|sub| sub.overview.as_ref() == Some(overview))
        else {
            return;
        };
        sub.overview = None;
        sub.overview_state = None;
    }
}

#[cfg(test)]
mod tests;
