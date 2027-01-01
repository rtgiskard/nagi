use crate::{
    action::{Action, OutputTransfer, WindowTarget},
    layout::{
        ColumnDisplay, FocusDirection, Resize, Transfer, WorkspaceId, WorkspaceTarget,
        WorkspaceView,
    },
    output::OutputId,
    scene::Scene,
    state::Nagi,
    window::{Mode, TagAction, WindowId, WindowStatus},
};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};
use std::collections::{HashMap, HashSet, hash_map::Entry};
use wayland_server::{
    self, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::{ClientId, GlobalId, InvalidId, ObjectId},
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

mod diagnostics;
mod inspect;

use nagi_control_v1::{self as control, NagiControlV1, Status};
use nagi_diagnostics_v1::NagiDiagnosticsV1;
use nagi_inspect_v1::NagiInspectV1;
use nagi_overview_v1::State as OverviewState;
use nagi_shell_v1::Capability;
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
            shell.post_error(0u32, "too many removed shell objects awaiting destroy");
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

fn capabilities() -> Capability {
    Capability::Workspaces
        | Capability::Toplevels
        | Capability::WorkspaceToplevelLink
        | Capability::Focus
        | Capability::WorkspaceActivate
        | Capability::ToplevelActivate
        | Capability::ToplevelClose
        | Capability::Control
        | Capability::Inspection
        | Capability::Overview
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

struct Subscription {
    shell: NagiShellV1,
    desktop: bool,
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
    version: u32,
    mut f: impl FnMut(WorkspaceView<'a>, Option<&'a OutputId>) -> Result<(), E>,
) -> Result<(), E> {
    if version < 2 || scene.layout.active_output().is_none() {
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

    fn publish_workspace(
        &mut self,
        display: &DisplayHandle,
        client: &Client,
        ws: &WorkspaceView<'_>,
        output: Option<&OutputId>,
    ) -> Result<(), InvalidId> {
        let (item, new) = match self.workspaces.entry(ws.id) {
            Entry::Occupied(entry) => (entry.into_mut(), false),
            Entry::Vacant(entry) => {
                let resource = client.create_resource::<NagiWorkspaceV1, _, Nagi>(
                    display,
                    self.shell.version(),
                    ws.id,
                )?;
                self.shell.workspace(&resource);
                resource.id(ws.id.0.to_string());
                let item = entry.insert(Workspace {
                    resource: Some(resource),
                    seen: false,
                    index: 0,
                    state: WorkspaceState::empty(),
                    selected: None,
                    output: None,
                });
                (item, true)
            }
        };
        item.seen = true;
        let Some(resource) = &item.resource else {
            return Ok(());
        };
        if item.index != ws.index {
            resource.name(ws.index.to_string());
            resource.index(ws.index as i32);
            item.index = ws.index;
        }
        if resource.version() >= 2 && (new || item.output.as_ref() != output) {
            item.output = output.cloned();
            resource.output(output.map(|id| id.0.to_string()));
        }
        Ok(())
    }

    fn publish(
        &mut self,
        display: &DisplayHandle,
        client: &Client,
        scene: &Scene,
        focused: Option<WindowId>,
        retired: &mut Retired,
    ) -> Result<(), InvalidId> {
        let version = self.shell.version();
        if version >= 2 {
            let focus = scene.layout.active_output();
            for id in scene.output_ids() {
                let state = (focus == Some(id), scene.primary_output_id() == Some(id));
                if self.outputs.get(id) != Some(&state) {
                    self.shell
                        .output(id.0.to_string(), state.0.into(), state.1.into());
                    self.outputs.insert(id.clone(), state);
                }
            }
            self.outputs.retain(|id, _| {
                if scene.layout.stack_for_output(id).is_some() {
                    return true;
                }
                self.shell.output_removed(id.0.to_string());
                false
            });
            if self.serial == 0 || self.output_focus.as_ref() != focus {
                self.shell.output_focus(focus.map(|id| id.0.to_string()));
                self.output_focus = focus.cloned();
            }
        }

        each_workspace(scene, version, |ws, output| {
            self.publish_workspace(display, client, &ws, output)?;
            let mut urgent = false;
            for (id, floating) in ws.members() {
                // An opted-out toplevel still contributes to workspace urgency.
                let status = scene.windows.status(id);
                urgent |= status.urgent;
                let (item, new) = match self.toplevels.entry(id) {
                    Entry::Occupied(entry) => (entry.into_mut(), false),
                    Entry::Vacant(entry) => {
                        let resource =
                            client.create_resource::<NagiToplevelV1, _, Nagi>(display, 1, id)?;
                        self.shell.toplevel(&resource);
                        resource.id(id.to_string());
                        let item = entry.insert(Toplevel {
                            resource: Some(resource),
                            seen: false,
                            workspace: None,
                            state: ToplevelState::empty(),
                            metadata_dirty: false,
                            app_id: None,
                            title: None,
                        });
                        (item, true)
                    }
                };
                item.seen = true;
                if new || item.metadata_dirty {
                    item.publish_metadata(scene, id, new);
                }
                let Some(resource) = &item.resource else {
                    continue;
                };
                let flags = toplevel_flags(status, focused == Some(id), floating);
                if new || item.state != flags {
                    resource.state(flags);
                    item.state = flags;
                }
                if item.workspace != Some(ws.id) {
                    if let Some(old) = item.workspace
                        && let Some(old) = &self.workspaces[&old].resource
                    {
                        resource.workspace_leave(old);
                    }
                    if let Some(next) = &self.workspaces[&ws.id].resource {
                        resource.workspace_enter(next);
                    }
                    item.workspace = Some(ws.id);
                }
            }
            self.workspaces
                .get_mut(&ws.id)
                .unwrap()
                .update(&ws, urgent, &self.toplevels);
            Ok(())
        })?;

        // Keep old workspace resources through all leaves, even if a move
        // removes the source workspace in this same batch.
        self.toplevels.retain(|_, item| {
            if std::mem::take(&mut item.seen) {
                return true;
            }
            if let Some(resource) = &item.resource {
                resource.removed();
                retired.add(&self.shell, client, Resource::id(resource));
            }
            false
        });
        self.workspaces.retain(|_, item| {
            if std::mem::take(&mut item.seen) {
                return true;
            }
            if let Some(resource) = &item.resource {
                resource.removed();
                retired.add(&self.shell, client, Resource::id(resource));
            }
            false
        });
        let focus =
            focused.filter(|id| self.toplevels.get(id).is_some_and(|t| t.resource.is_some()));
        if self.serial == 0 || focus != self.focus {
            self.shell
                .focus(focus.and_then(|id| self.toplevels[&id].resource.as_ref()));
            self.focus = focus;
        }
        // A pending publication is also a valid empty batch. This keeps the
        // shell done barrier aligned with catalog-only redraw samples used by
        // the inspection-backed event stream.
        self.done();
        Ok(())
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
                if !sub.desktop {
                    sub.done();
                }
            }
            if sub.desktop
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
            if sub.desktop
                && !sub.shell.client().is_some_and(|client| {
                    sub.publish(
                        &self.display_handle,
                        &client,
                        &self.scene,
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
        display: &DisplayHandle,
        client: &Client,
        resource: New<NagiShellV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shell = data_init.init(resource, ());
        let subscriptions = &state.nagi_shell.subscriptions;
        if subscriptions.len() >= MAX_ROOTS
            || subscriptions
                .iter()
                .any(|s| s.shell.id().same_client_as(&shell.id()))
        {
            shell.post_error(0u32, "shell subscription limit reached");
            return;
        }
        // Keep short requests usable even when every desktop stream is taken.
        let desktop = subscriptions.iter().filter(|sub| sub.desktop).count() < MAX_SUBSCRIPTIONS;
        let mut flags = if desktop {
            capabilities()
        } else {
            Capability::Control | Capability::Inspection | Capability::Overview
        };
        flags.set(Capability::Diagnostics, state.direct_session());
        flags.set(Capability::Outputs, shell.version() >= 2);
        shell.capabilities(flags);
        let mut sub = Subscription {
            shell,
            desktop,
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
        if !desktop {
            sub.done();
        } else if sub
            .publish(
                display,
                client,
                &state.scene,
                state.focused_window(),
                &mut state.nagi_shell.retired,
            )
            .is_err()
        {
            sub.cancel(display);
            return;
        }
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
            nagi_shell_v1::Request::Diagnostics { diagnostics } => {
                let diagnostics = data_init.init(diagnostics, ());
                if !state.direct_session() {
                    shell.post_error(0u32, "diagnostics capability not advertised");
                    return;
                }
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(0u32, "inactive shell subscription");
                    return;
                };
                if sub.diagnostics.is_some() {
                    shell.post_error(0u32, "diagnostics object already exists");
                } else {
                    sub.diagnostics = Some(diagnostics);
                }
            }
            nagi_shell_v1::Request::Inspect { inspection } => {
                let inspection = data_init.init(inspection, ());
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(0u32, "inactive shell subscription");
                    return;
                };
                if !capabilities().contains(Capability::Inspection) {
                    shell.post_error(0u32, "inspection capability not advertised");
                    return;
                }
                if sub.inspection.is_some() {
                    shell.post_error(0u32, "inspection object already exists");
                    return;
                }
                // The backend finishes initializing this new_id after request
                // dispatch returns. Neither done nor failed may destroy it here.
                sub.inspection = Some(inspection.clone());
                sub.inspection_serial = sub.inspection_serial.wrapping_add(1).max(1);
                let serial = sub.inspection_serial;
                inspect::publish(state, &inspection, serial);
            }
            nagi_shell_v1::Request::Control { control } => {
                let control = data_init.init(control, ());
                let subscriptions = &mut state.nagi_shell.subscriptions;
                let Some(sub) = subscriptions.iter_mut().find(|sub| sub.shell == *shell) else {
                    shell.post_error(0u32, "inactive shell subscription");
                    return;
                };
                if !capabilities().contains(Capability::Control) {
                    shell.post_error(0u32, "control capability not advertised");
                } else if sub.control.is_some() {
                    shell.post_error(0u32, "control object already exists");
                } else {
                    sub.control = Some(control);
                }
            }
            nagi_shell_v1::Request::Destroy => {
                if let Some(sub) = state.nagi_shell.remove(shell) {
                    diagnostics::cancel(state, sub.diagnostics.as_ref());
                    sub.cancel(display);
                }
            }
            nagi_shell_v1::Request::Stop => {
                if let Some(sub) = state.nagi_shell.remove(shell) {
                    diagnostics::cancel(state, sub.diagnostics.as_ref());
                    sub.finish(client, &mut state.nagi_shell.retired);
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
                    shell.post_error(0u32, "inactive shell subscription");
                    return;
                };
                if !capabilities().contains(Capability::Overview) {
                    shell.post_error(0u32, "overview capability not advertised");
                } else if sub.overview.is_some() {
                    shell.post_error(0u32, "overview object already exists");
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
        request: nagi_overview_v1::Request,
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
        let enabled = match request {
            nagi_overview_v1::Request::Open => Some(true),
            nagi_overview_v1::Request::Close => Some(false),
            nagi_overview_v1::Request::Toggle => None,
            nagi_overview_v1::Request::Destroy => {
                sub.overview = None;
                sub.overview_state = None;
                return;
            }
        };
        state.apply_control(Action::SetOverview(enabled));
    }
}

fn control_window_id(identifier: &str) -> Option<WindowId> {
    if identifier.starts_with(['+', '0']) {
        return None;
    }
    identifier.parse::<u64>().ok().map(WindowId::from_raw)
}

fn control_focus(target: WEnum<control::FocusTarget>) -> Option<Action> {
    use control::FocusTarget::*;
    let target = target.into_result().ok()?;
    let direction = match target {
        Up | UpWrap => FocusDirection::Up,
        Down | DownWrap => FocusDirection::Down,
        Left => FocusDirection::Left,
        Right => FocusDirection::Right,
        Urgent => return Some(Action::FocusWindow(WindowTarget::Urgent)),
        Previous => return Some(Action::FocusWindow(WindowTarget::Previous)),
    };
    Some(Action::Focus {
        direction,
        wrap: matches!(target, UpWrap | DownWrap),
    })
}

fn control_mode(mode: WEnum<control::Mode>, state: WEnum<control::State>) -> Option<Action> {
    let enable = match state.into_result().ok()? {
        control::State::Off => Some(false),
        control::State::On => Some(true),
        control::State::Toggle => None,
    };
    Some(match mode.into_result().ok()? {
        control::Mode::Fullscreen => Action::SetMode(Mode::Fullscreen, enable),
        control::Mode::Maximized => Action::SetMode(Mode::Maximize, enable),
        control::Mode::Floating => Action::SetFloating(enable),
        control::Mode::FullWidth => Action::Resize(Resize::FullWidth(enable)),
    })
}

fn control_tag(operation: WEnum<control::TagOperation>, name: Option<String>) -> Option<Action> {
    use control::TagOperation::*;
    Some(Action::Tag(match operation.into_result().ok()? {
        Add => TagAction::Add(name?.parse().ok()?),
        Remove => TagAction::Remove(name?.parse().ok()?),
        Toggle => TagAction::Toggle(name?.parse().ok()?),
        Clear if name.is_none() => TagAction::Clear,
        Clear => return None,
    }))
}

fn control_workspace(
    target: WEnum<control::WorkspaceTarget>,
    index_hi: u32,
    index_lo: u32,
    transfer: WEnum<control::Transfer>,
) -> Option<Action> {
    let index = (u64::from(index_hi) << 32) | u64::from(index_lo);
    let target = match (target.into_result().ok()?, index) {
        (control::WorkspaceTarget::Up, 0) => WorkspaceTarget::Up,
        (control::WorkspaceTarget::Down, 0) => WorkspaceTarget::Down,
        (control::WorkspaceTarget::Index, n) => {
            WorkspaceTarget::Index(usize::try_from(n).ok()?.try_into().ok()?)
        }
        _ => return None,
    };
    let transfer = match transfer.into_result().ok()? {
        control::Transfer::Focus => Transfer::Focus,
        control::Transfer::Window => Transfer::Window,
        control::Transfer::Column => Transfer::Column,
    };
    Some(Action::Workspace { target, transfer })
}

fn control_resize(kind: WEnum<control::ResizeKind>, value: i32) -> Option<Action> {
    use control::ResizeKind::*;
    let change = match (kind.into_result().ok()?, value) {
        (WidthPixels, 1..=100_000) => Resize::SetWidth(value),
        (HeightPixels, 1..=100_000) => Resize::SetHeight(value),
        (WidthPercent, 1..=1000) => Resize::WidthPercent(value),
        (HeightPercent, 1..=100) => Resize::HeightPercent(value),
        (WidthPixelsDelta, -100_000..=-1 | 1..=100_000) => Resize::WidthPixels(value),
        (HeightPixelsDelta, -100_000..=-1 | 1..=100_000) => Resize::HeightPixels(value),
        (WidthPercentDelta, -1000..=-1 | 1..=1000) => Resize::WidthDelta(value),
        (HeightPercentDelta, -100..=-1 | 1..=100) => Resize::HeightDelta(value),
        (WidthPreset, -1 | 1) => Resize::PresetWidth(value == 1),
        (HeightPreset, -1 | 1) => Resize::PresetHeight(value == 1),
        (ResetWidth, 0) => Resize::ResetWidth,
        (ResetHeight, 0) => Resize::ResetHeight,
        _ => return None,
    };
    Some(Action::Resize(change))
}

fn control_output(target: String, transfer: WEnum<control::OutputTransfer>) -> Option<Action> {
    let transfer = match transfer.into_result().ok()? {
        control::OutputTransfer::Focus => OutputTransfer::Focus,
        control::OutputTransfer::Window => OutputTransfer::Window,
        control::OutputTransfer::Column => OutputTransfer::Column,
        control::OutputTransfer::Workspace => OutputTransfer::Workspace,
    };
    Action::output(target, transfer)
}

impl Nagi {
    fn control_blocked(&self) -> bool {
        self.stopping
            || self.session_lock_active()
            || self
                .popup_grab
                .as_ref()
                .is_some_and(|grab| !grab.has_ended())
    }

    fn apply_control(&mut self, action: Action) -> Status {
        if self.control_blocked() {
            return Status::NotApplied;
        }
        if let Action::FocusWindow(WindowTarget::Id(id)) = action
            && self.scene.windows.mapped_toplevel(id).is_none()
        {
            return Status::NotFound;
        }
        if let Action::Workspace {
            target: WorkspaceTarget::Index(index),
            ..
        } = action
        {
            // A jump just past the last occupied workspace can open an empty
            // slot. Let the layout try it before classifying a missing index.
            if self.execute_action(action) {
                return Status::Applied;
            }
            if !self
                .scene
                .layout
                .workspaces()
                .any(|ws| ws.index == index.get())
            {
                return Status::NotFound;
            }
            return Status::NotApplied;
        }
        if self.execute_action(action) {
            Status::Applied
        } else {
            Status::NotApplied
        }
    }

    fn close_shell_toplevel(&self, id: WindowId) -> Status {
        if self.control_blocked() {
            return Status::NotApplied;
        }
        let Some(surface) = self.scene.windows.mapped_toplevel(id) else {
            return Status::NotFound;
        };
        surface.send_close();
        Status::Applied
    }
}

impl Dispatch<NagiControlV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        control: &NagiControlV1,
        request: control::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use control::{Direction, Request};
        let (serial, action) = match request {
            Request::Tag {
                serial,
                operation,
                name,
            } => (serial, control_tag(operation, name)),
            Request::SetColumnDisplay { serial, display } => (
                serial,
                display.into_result().ok().map(|display| {
                    Action::SetColumnDisplay(match display {
                        control::ColumnDisplay::Normal => Some(ColumnDisplay::Normal),
                        control::ColumnDisplay::Tabbed => Some(ColumnDisplay::Tabbed),
                        control::ColumnDisplay::Toggle => None,
                    })
                }),
            ),
            Request::SetOverview { serial, state } => (
                serial,
                state.into_result().ok().map(|state| {
                    Action::SetOverview(match state {
                        control::State::Off => Some(false),
                        control::State::On => Some(true),
                        control::State::Toggle => None,
                    })
                }),
            ),
            Request::SwitchLayer { serial } => (serial, Some(Action::SwitchLayer)),
            Request::CycleFloating { serial } => (serial, Some(Action::CycleFloating)),
            Request::CenterColumn { serial } => (serial, Some(Action::CenterColumn)),
            Request::ExpandColumn { serial } => (serial, Some(Action::ExpandColumn)),
            Request::MoveSelection { serial, direction } => (
                serial,
                direction.into_result().ok().map(|direction| {
                    Action::Move(match direction {
                        Direction::Up => FocusDirection::Up,
                        Direction::Down => FocusDirection::Down,
                        Direction::Left => FocusDirection::Left,
                        Direction::Right => FocusDirection::Right,
                    })
                }),
            ),
            Request::ConsumeOrExpel { serial, direction } => (
                serial,
                match direction {
                    WEnum::Value(Direction::Left) => Some(Action::ConsumeOrExpel { right: false }),
                    WEnum::Value(Direction::Right) => Some(Action::ConsumeOrExpel { right: true }),
                    _ => None,
                },
            ),
            Request::MoveWorkspace { serial, direction } => (
                serial,
                match direction {
                    WEnum::Value(Direction::Up) => Some(Action::MoveWorkspace { down: false }),
                    WEnum::Value(Direction::Down) => Some(Action::MoveWorkspace { down: true }),
                    _ => None,
                },
            ),
            Request::Workspace {
                serial,
                target,
                index_hi,
                index_lo,
                transfer,
            } => (
                serial,
                control_workspace(target, index_hi, index_lo, transfer),
            ),
            Request::Output {
                serial,
                target,
                transfer,
            } => (serial, control_output(target, transfer)),
            Request::CloseFocused { serial } => (serial, Some(Action::CloseFocused)),
            Request::Quit { serial } => (serial, Some(Action::Quit)),
            Request::ActivateWorkspace { serial, index } => {
                let action = (index as usize)
                    .try_into()
                    .ok()
                    .map(|index| Action::Workspace {
                        target: WorkspaceTarget::Index(index),
                        transfer: Transfer::Focus,
                    });
                (serial, action)
            }
            Request::ActivateToplevel { serial, identifier } => {
                let action = control_window_id(&identifier)
                    .map(|id| Action::FocusWindow(WindowTarget::Id(id)));
                (serial, action)
            }
            Request::CloseToplevel { serial, identifier } => {
                let status = control_window_id(&identifier)
                    .map_or(Status::Rejected, |id| state.close_shell_toplevel(id));
                control.result(serial, status);
                return;
            }
            Request::FocusWindow { serial, target } => (serial, control_focus(target)),
            Request::SetMode {
                serial,
                mode,
                state,
            } => (serial, control_mode(mode, state)),
            Request::Resize {
                serial,
                kind,
                value,
            } => (serial, control_resize(kind, value)),
            Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    if sub.control.as_ref() == Some(control) {
                        sub.control = None;
                        break;
                    }
                }
                return;
            }
        };
        let status = action.map_or(Status::Rejected, |action| state.apply_control(action));
        control.result(serial, status);
    }
}

impl Dispatch<NagiWorkspaceV1, WorkspaceId> for Nagi {
    fn destroyed(state: &mut Self, client: ClientId, resource: &NagiWorkspaceV1, _: &WorkspaceId) {
        state
            .nagi_shell
            .retired
            .release(client, Resource::id(resource));
    }
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &NagiWorkspaceV1,
        request: nagi_workspace_v1::Request,
        id: &WorkspaceId,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            nagi_workspace_v1::Request::Activate => {
                let active = state
                    .nagi_shell
                    .subscriptions
                    .iter()
                    .any(|sub| sub.workspace_active(id, resource));
                if !active || state.control_blocked() {
                    return;
                }
                let layout = &state.scene.layout;
                let local = layout.workspaces().find(|w| w.id == *id).map(|w| w.index);
                if let Some(index) = local {
                    state.execute_action(Action::Workspace {
                        target: WorkspaceTarget::Index(index.try_into().unwrap()),
                        transfer: Transfer::Focus,
                    });
                } else if resource.version() >= 2 {
                    let target = state.scene.output_ids().find_map(|target| {
                        let ws = layout.workspaces_for(target).find(|ws| ws.id == *id)?;
                        Some((target.clone(), ws.index, ws.active))
                    });
                    match target {
                        Some((output, _, true)) => {
                            state.navigate_output(&output, OutputTransfer::Focus);
                        }
                        Some((output, index, false)) => {
                            let target = WorkspaceTarget::Index(index.try_into().unwrap());
                            state.focus_other_output(&output, |layout| {
                                layout.switch_workspace(target, Transfer::Focus)
                            });
                        }
                        None => {}
                    }
                }
            }
            nagi_workspace_v1::Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    if let Some(item) = sub.workspaces.get_mut(id)
                        && item.resource.as_ref() == Some(resource)
                    {
                        item.resource = None;
                        break;
                    }
                }
            }
        }
    }
}

impl Dispatch<NagiToplevelV1, WindowId> for Nagi {
    fn destroyed(state: &mut Self, client: ClientId, resource: &NagiToplevelV1, _: &WindowId) {
        state
            .nagi_shell
            .retired
            .release(client, Resource::id(resource));
    }
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &NagiToplevelV1,
        request: nagi_toplevel_v1::Request,
        id: &WindowId,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            nagi_toplevel_v1::Request::Activate => {
                let active = state
                    .nagi_shell
                    .subscriptions
                    .iter()
                    .any(|sub| sub.toplevel_active(id, resource));
                if active {
                    state.apply_control(Action::FocusWindow(WindowTarget::Id(*id)));
                }
            }
            nagi_toplevel_v1::Request::Close => {
                let active = state
                    .nagi_shell
                    .subscriptions
                    .iter()
                    .any(|sub| sub.toplevel_active(id, resource));
                if active {
                    state.close_shell_toplevel(*id);
                }
            }
            nagi_toplevel_v1::Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    if let Some(item) = sub.toplevels.get_mut(id)
                        && item.resource.as_ref() == Some(resource)
                    {
                        item.resource = None;
                        // A local opt-out is not a desktop change. Clear only
                        // references this client has already seen.
                        let mut changed = false;
                        if let Some(ws) = item.workspace.and_then(|ws| sub.workspaces.get_mut(&ws))
                            && ws.selected == Some(*id)
                            && let Some(resource) = &ws.resource
                        {
                            ws.selected = None;
                            resource.selected(None);
                            changed = true;
                        }
                        if sub.focus == Some(*id) {
                            sub.focus = None;
                            sub.shell.focus(None);
                            changed = true;
                        }
                        if changed {
                            sub.done();
                        }
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
