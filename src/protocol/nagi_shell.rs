use crate::{
    action::{Action, WindowTarget},
    layout::{FocusDirection, Resize, Transfer, WorkspaceId, WorkspaceTarget, WorkspaceView},
    scene::Scene,
    state::Nagi,
    window::{Mode, WindowId},
};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};
use std::collections::{HashMap, hash_map::Entry};
use wayland_server::{
    self, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
    backend::{ClientId, GlobalId, InvalidId},
    protocol::wl_output,
};

mod __interfaces {
    use wayland_server::protocol::__interfaces::*;
    wayland_scanner::generate_interfaces!("protocol/nagi-shell-v1.xml");
}
use __interfaces::*;
wayland_scanner::generate_server_code!("protocol/nagi-shell-v1.xml");

pub use nagi_shell_v1::NagiShellV1;
#[allow(unused_imports)]
pub use nagi_toplevel_v1::NagiToplevelV1;
#[allow(unused_imports)]
pub use nagi_workspace_v1::NagiWorkspaceV1;

pub fn register<D>(display: &DisplayHandle) -> GlobalId
where
    D: GlobalDispatch<NagiShellV1, ()> + 'static,
{
    display.create_global::<D, NagiShellV1, _>(1, ())
}

use nagi_control_v1::{self as control, NagiControlV1, Status};
use nagi_shell_v1::Capability;
use nagi_toplevel_v1::State as ToplevelState;
use nagi_workspace_v1::State as WorkspaceState;

const MAX_SUBSCRIPTIONS: usize = 8;

fn capabilities() -> Capability {
    Capability::Workspaces
        | Capability::Toplevels
        | Capability::WorkspaceToplevelLink
        | Capability::Focus
        | Capability::WorkspaceActivate
        | Capability::ToplevelActivate
        | Capability::ToplevelClose
        | Capability::Control
}

#[derive(Default)]
pub(crate) struct Shell {
    subscriptions: Vec<Subscription>,
    pending: bool,
}

impl Shell {
    pub(crate) fn changed(&mut self) {
        self.pending = !self.subscriptions.is_empty();
    }

    fn remove(&mut self, shell: &NagiShellV1) -> Option<Subscription> {
        let index = self.subscriptions.iter().position(|s| s.shell == *shell)?;
        Some(self.subscriptions.swap_remove(index))
    }
}

struct Subscription {
    shell: NagiShellV1,
    control: Option<NagiControlV1>,
    serial: u32,
    focus: Option<WindowId>,
    workspaces: HashMap<WorkspaceId, Workspace>,
    toplevels: HashMap<WindowId, Toplevel>,
}

// A child destroyed by the client stays retired until its desktop object
// disappears. It must not be recreated or referenced on the next change.
struct Workspace {
    resource: Option<NagiWorkspaceV1>,
    seen: bool,
    index: usize,
    state: WorkspaceState,
    selected: Option<WindowId>,
}

struct Toplevel {
    resource: Option<NagiToplevelV1>,
    seen: bool,
    workspace: Option<WorkspaceId>,
    state: ToplevelState,
    app_id: Option<String>,
    title: Option<String>,
}

impl Subscription {
    fn done(&mut self) {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.shell.done(self.serial);
    }

    fn publish_workspace(
        &mut self,
        display: &DisplayHandle,
        client: &Client,
        ws: WorkspaceView<'_>,
        urgent: bool,
    ) -> Result<bool, InvalidId> {
        let item = match self.workspaces.entry(ws.id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let resource = client.create_resource::<NagiWorkspaceV1, _, Nagi>(
                    display,
                    self.shell.version(),
                    ws.id,
                )?;
                self.shell.workspace(&resource);
                resource.id(ws.id.0.to_string());
                entry.insert(Workspace {
                    resource: Some(resource),
                    seen: false,
                    index: 0,
                    state: WorkspaceState::empty(),
                    selected: None,
                })
            }
        };
        item.seen = true;
        let Some(resource) = &item.resource else {
            return Ok(false);
        };
        let mut flags = if ws.active {
            WorkspaceState::Active
        } else {
            WorkspaceState::Hidden
        };
        flags.set(WorkspaceState::Urgent, urgent);
        let mut changed = false;
        if item.index != ws.index {
            resource.name(ws.index.to_string());
            resource.index(ws.index as i32);
            item.index = ws.index;
            changed = true;
        }
        if item.state != flags {
            resource.state(flags);
            item.state = flags;
            changed = true;
        }
        Ok(changed)
    }

    fn publish(
        &mut self,
        display: &DisplayHandle,
        client: &Client,
        scene: &Scene,
        focused: Option<WindowId>,
    ) -> Result<(), InvalidId> {
        let mut changed = false;
        for ws in scene.layout.workspaces() {
            let urgent = ws.members().any(|(id, _)| scene.windows.urgent(id));
            changed |= self.publish_workspace(display, client, ws, urgent)?;
        }

        for ws in scene.layout.workspaces() {
            for (id, floating) in ws.members() {
                let (item, new) = match self.toplevels.entry(id) {
                    Entry::Occupied(entry) => (entry.into_mut(), false),
                    Entry::Vacant(entry) => {
                        let resource = client.create_resource::<NagiToplevelV1, _, Nagi>(
                            display,
                            self.shell.version(),
                            id,
                        )?;
                        self.shell.toplevel(&resource);
                        resource.id(id.to_string());
                        let item = entry.insert(Toplevel {
                            resource: Some(resource),
                            seen: false,
                            workspace: None,
                            state: ToplevelState::empty(),
                            app_id: None,
                            title: None,
                        });
                        (item, true)
                    }
                };
                item.seen = true;
                let Some(resource) = &item.resource else {
                    continue;
                };
                let windows = &scene.windows;
                let surface = windows.get(id).toplevel().expect("mapped xdg toplevel");
                let (app_changed, title_changed) = with_states(surface.wl_surface(), |states| {
                    let role = states
                        .data_map
                        .get::<XdgToplevelSurfaceData>()
                        .expect("xdg toplevel data")
                        .lock()
                        .unwrap();
                    let app_changed = new || item.app_id.as_deref() != role.app_id.as_deref();
                    let title_changed = new || item.title.as_deref() != role.title.as_deref();
                    if app_changed {
                        item.app_id = role.app_id.clone();
                    }
                    if title_changed {
                        item.title = role.title.clone();
                    }
                    (app_changed, title_changed)
                });
                if app_changed {
                    resource.app_id(item.app_id.clone());
                    changed = true;
                }
                if title_changed {
                    resource.title(item.title.clone());
                    changed = true;
                }
                let fullscreen = windows.fullscreen(id);
                let mut flags = ToplevelState::empty();
                flags.set(ToplevelState::Focused, focused == Some(id));
                flags.set(ToplevelState::Urgent, windows.urgent(id));
                flags.set(ToplevelState::Floating, floating);
                flags.set(ToplevelState::Fullscreen, fullscreen);
                flags.set(
                    ToplevelState::Maximized,
                    !fullscreen && windows.mode_enabled(id, Mode::Maximize),
                );
                if new || item.state != flags {
                    resource.state(flags);
                    item.state = flags;
                    changed = true;
                }
                if item.workspace != Some(ws.id) {
                    if let Some(old) = item.workspace
                        && let Some(old) = &self.workspaces[&old].resource
                    {
                        resource.workspace_leave(old);
                        changed = true;
                    }
                    if let Some(next) = &self.workspaces[&ws.id].resource {
                        resource.workspace_enter(next);
                        changed = true;
                    }
                    item.workspace = Some(ws.id);
                }
            }
        }

        for ws in scene.layout.workspaces() {
            let selected = ws.selected();
            let Some(item) = self.workspaces.get_mut(&ws.id) else {
                continue;
            };
            if item.selected != selected {
                let selected_resource = selected
                    .and_then(|id| self.toplevels.get(&id))
                    .and_then(|item| item.resource.as_ref());
                if let Some(resource) = &item.resource {
                    resource.selected(selected_resource);
                }
                item.selected = selected;
                changed = true;
            }
        }

        // Keep old workspace resources through all leaves, even if a move
        // removes the source workspace in this same batch.
        self.toplevels.retain(|_, item| {
            let live = std::mem::take(&mut item.seen);
            if !live && let Some(resource) = &item.resource {
                resource.removed();
                changed = true;
            }
            live
        });
        self.workspaces.retain(|_, item| {
            let live = std::mem::take(&mut item.seen);
            if !live && let Some(resource) = &item.resource {
                resource.removed();
                changed = true;
            }
            live
        });
        let focus =
            focused.filter(|id| self.toplevels.get(id).is_some_and(|t| t.resource.is_some()));
        if self.serial == 0 || focus != self.focus {
            self.shell
                .focus(focus.and_then(|id| self.toplevels[&id].resource.as_ref()));
            self.focus = focus;
            changed = true;
        }
        if changed {
            self.done();
        }
        Ok(())
    }

    fn finish(mut self) {
        if let Some(control) = self.control.take() {
            control.removed();
        }
        for item in self.toplevels.values().filter_map(|t| t.resource.as_ref()) {
            item.removed();
        }
        for item in self.workspaces.values().filter_map(|w| w.resource.as_ref()) {
            item.removed();
        }
        self.done();
        self.shell.finished();
    }

    fn cancel(self, display: &DisplayHandle) {
        let handle = display.backend_handle();
        if let Some(control) = self.control {
            let _ = handle.destroy_object::<Nagi>(&control.id());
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
    pub(crate) fn publish_shell(&mut self) {
        if !std::mem::take(&mut self.nagi_shell.pending) {
            return;
        }
        let focused = self.focused_window();
        self.nagi_shell.subscriptions.retain_mut(|sub| {
            sub.shell.client().is_some_and(|client| {
                sub.publish(&self.display_handle, &client, &self.scene, focused)
                    .is_ok()
            })
        });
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
        if subscriptions.len() >= MAX_SUBSCRIPTIONS
            || subscriptions
                .iter()
                .any(|s| s.shell.id().same_client_as(&shell.id()))
        {
            shell.post_error(0u32, "shell subscription limit reached");
            return;
        }
        shell.capabilities(capabilities());
        let mut sub = Subscription {
            shell,
            control: None,
            serial: 0,
            focus: None,
            workspaces: HashMap::new(),
            toplevels: HashMap::new(),
        };
        if sub
            .publish(display, client, &state.scene, state.focused_window())
            .is_ok()
        {
            state.nagi_shell.subscriptions.push(sub);
        }
    }
}

impl Dispatch<NagiShellV1, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        shell: &NagiShellV1,
        request: nagi_shell_v1::Request,
        _: &(),
        display: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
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
                    sub.cancel(display);
                }
            }
            nagi_shell_v1::Request::Stop => {
                if let Some(sub) = state.nagi_shell.remove(shell) {
                    sub.finish();
                }
            }
            nagi_shell_v1::Request::Overview { .. } => {
                shell.post_error(0u32, "overview capability not advertised");
            }
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, shell: &NagiShellV1, _: &()) {
        state.nagi_shell.remove(shell);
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

impl Nagi {
    fn apply_control(&mut self, action: Action) -> Status {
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
        if self.session_lock_active() {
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
        use control::Request;
        let (serial, action) = match request {
            Request::CloseFocused { serial } => (serial, Some(Action::CloseFocused)),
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
                let index = state
                    .scene
                    .layout
                    .workspaces()
                    .find(|w| w.id == *id)
                    .map(|w| w.index);
                if let Some(index) = index {
                    state.execute_action(Action::Workspace {
                        target: WorkspaceTarget::Index(index.try_into().unwrap()),
                        transfer: Transfer::Focus,
                    });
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
                state.execute_action(Action::FocusWindow(WindowTarget::Id(*id)));
            }
            nagi_toplevel_v1::Request::Close => {
                state.close_shell_toplevel(*id);
            }
            nagi_toplevel_v1::Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    if let Some(item) = sub.toplevels.get_mut(id)
                        && item.resource.as_ref() == Some(resource)
                    {
                        item.resource = None;
                        state.nagi_shell.pending = true;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
