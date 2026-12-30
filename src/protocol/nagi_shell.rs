use crate::{
    action::{Action, WindowTarget},
    layout::{Transfer, WorkspaceId, WorkspaceTarget, WorkspaceView},
    scene::Scene,
    state::Nagi,
    window::{Mode, WindowId},
};
use smithay::wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData};
use std::collections::{HashMap, hash_map::Entry};
use wayland_server::{
    self, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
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

use nagi_shell_v1::Capability;
use nagi_toplevel_v1::State as ToplevelState;
use nagi_workspace_v1::State as WorkspaceState;

const MAX_SUBSCRIPTIONS: usize = 8;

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
}

struct Toplevel {
    resource: Option<NagiToplevelV1>,
    seen: bool,
    workspace: Option<WorkspaceId>,
    state: ToplevelState,
    app_id: String,
    title: String,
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
                            app_id: String::new(),
                            title: String::new(),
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
                    let app_id = role.app_id.as_deref().unwrap_or_default();
                    let title = role.title.as_deref().unwrap_or_default();
                    let app_changed = new || item.app_id != app_id;
                    let title_changed = new || item.title != title;
                    if app_changed {
                        app_id.clone_into(&mut item.app_id);
                    }
                    if title_changed {
                        title.clone_into(&mut item.title);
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
        shell.capabilities(
            Capability::Workspaces
                | Capability::Toplevels
                | Capability::WorkspaceToplevelLink
                | Capability::Focus
                | Capability::WorkspaceActivate
                | Capability::ToplevelActivate
                | Capability::ToplevelClose,
        );
        let mut sub = Subscription {
            shell,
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
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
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
                if !state.session_lock_active()
                    && let Some(surface) = state.scene.windows.mapped_toplevel(*id)
                {
                    surface.send_close();
                }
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
