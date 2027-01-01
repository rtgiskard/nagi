use super::*;
use crate::{
    operation::{FocusTarget, Operation, WindowTarget},
    protocol::capture::Capture,
};
use wayland_server::backend::InvalidId;

pub(super) struct Desktop {
    shell: NagiShellV1,
    initial: bool,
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
        let (app_changed, title_changed) = with_states(surface.wl_surface(), |states| {
            let role = states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .unwrap()
                .lock()
                .unwrap();
            let app_changed = new || self.app_id != role.app_id;
            let title_changed = new || self.title != role.title;
            if app_changed {
                self.app_id.clone_from(&role.app_id);
            }
            if title_changed {
                self.title.clone_from(&role.title);
            }
            (app_changed, title_changed)
        });
        if app_changed {
            resource.app_id(self.app_id.clone());
        }
        if title_changed {
            resource.title(self.title.clone());
        }
    }
}

impl Desktop {
    pub(super) fn new(shell: NagiShellV1) -> Self {
        Self {
            shell,
            initial: true,
            focus: None,
            workspaces: HashMap::new(),
            toplevels: HashMap::new(),
            outputs: HashMap::new(),
            output_focus: None,
        }
    }
    pub(super) fn mark_metadata(&mut self, id: WindowId) -> bool {
        let Some(item) = self.toplevels.get_mut(&id) else {
            return false;
        };
        // Opting out of child properties does not suppress the root batch.
        item.metadata_dirty = item.resource.is_some();
        true
    }
    pub(super) fn sample(&mut self, scene: &Scene, metadata: Option<WindowId>) {
        if let Some(id) = metadata
            && let Some(item) = self.toplevels.get_mut(&id)
            && item.metadata_dirty
        {
            item.publish_metadata(scene, id, false);
        }
    }
    pub(super) fn finish(&self, client: &Client, retired: &mut Retired) {
        for item in self.toplevels.values().filter_map(|t| t.resource.as_ref()) {
            item.removed();
            retired.add(&self.shell, client, Resource::id(item));
        }
        for item in self.workspaces.values().filter_map(|w| w.resource.as_ref()) {
            item.removed();
            retired.add(&self.shell, client, Resource::id(item));
        }
    }
    pub(super) fn cancel(&self, display: &DisplayHandle) {
        let handle = display.backend_handle();
        for item in self.toplevels.values().filter_map(|t| t.resource.as_ref()) {
            let _ = handle.destroy_object::<Nagi>(&Resource::id(item));
        }
        for item in self.workspaces.values().filter_map(|w| w.resource.as_ref()) {
            let _ = handle.destroy_object::<Nagi>(&Resource::id(item));
        }
    }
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
            resource.index(ws.index as u32);
            item.index = ws.index;
        }
        if new || item.output.as_ref() != output {
            item.output = output.cloned();
            resource.output(output.map(|id| id.0.to_string()));
        }
        Ok(())
    }

    pub(super) fn publish(
        &mut self,
        display: &DisplayHandle,
        client: &Client,
        scene: &Scene,
        capture: &Capture,
        focused: Option<WindowId>,
        retired: &mut Retired,
    ) -> Result<(), InvalidId> {
        let output_focus = scene.layout.active_output();
        let primary = scene.primary_output_id();
        for id in scene.output_ids() {
            let state = (output_focus == Some(id), primary == Some(id));
            if self.outputs.get(id) != Some(&state) {
                self.shell
                    .output(id.0.to_string(), state.0.into(), state.1.into());
                self.outputs.insert(id.clone(), state);
            }
        }
        self.outputs.retain(|id, _| {
            if scene.output_ids().any(|current| current == id) {
                return true;
            }
            self.shell.output_removed(id.0.to_string());
            false
        });
        if self.initial || self.output_focus.as_ref() != output_focus {
            self.shell
                .output_focus(output_focus.map(|id| id.0.to_string()));
            self.output_focus = output_focus.cloned();
        }

        each_workspace(scene, |ws, output| {
            self.publish_workspace(display, client, &ws, output)?;
            let mut urgent = false;
            for (id, floating) in ws.members() {
                // An opted-out toplevel still contributes to workspace urgency.
                let status = scene.windows.status(id);
                urgent |= status.urgent;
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
                        resource.foreign_identifier(capture.foreign_identifier(id));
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
        if self.initial || focus != self.focus {
            self.shell
                .focus(focus.and_then(|id| self.toplevels[&id].resource.as_ref()));
            self.focus = focus;
        }
        // A pending publication is also a valid empty batch. This keeps the
        // shell done barrier aligned with catalog-only redraw samples used by
        // the inspection-backed event stream.
        self.initial = false;
        Ok(())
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
                    .filter_map(|sub| sub.stream.desktop())
                    .any(|sub| sub.workspace_active(id, resource));
                if !active || state.control_blocked() {
                    return;
                }
                state.activate_workspace(*id);
            }
            nagi_workspace_v1::Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    let Stream::Desktop(desktop) = &mut sub.stream else {
                        continue;
                    };
                    if let Some(item) = desktop.workspaces.get_mut(id)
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
                    .filter_map(|sub| sub.stream.desktop())
                    .any(|sub| sub.toplevel_active(id, resource));
                if active {
                    state.apply_control(Operation::Focus(FocusTarget::Window(*id)));
                }
            }
            nagi_toplevel_v1::Request::Close => {
                let active = state
                    .nagi_shell
                    .subscriptions
                    .iter()
                    .filter_map(|sub| sub.stream.desktop())
                    .any(|sub| sub.toplevel_active(id, resource));
                if active {
                    state.apply_control(Operation::Close(WindowTarget::Id(*id)));
                }
            }
            nagi_toplevel_v1::Request::Destroy => {
                for sub in &mut state.nagi_shell.subscriptions {
                    let Stream::Desktop(desktop) = &mut sub.stream else {
                        continue;
                    };
                    if let Some(item) = desktop.toplevels.get_mut(id)
                        && item.resource.as_ref() == Some(resource)
                    {
                        item.resource = None;
                        // A local opt-out is not a desktop change. Clear only
                        // references this client has already seen.
                        let mut changed = false;
                        if let Some(ws) = item
                            .workspace
                            .and_then(|ws| desktop.workspaces.get_mut(&ws))
                            && ws.selected == Some(*id)
                            && let Some(resource) = &ws.resource
                        {
                            ws.selected = None;
                            resource.selected(None);
                            changed = true;
                        }
                        if desktop.focus == Some(*id) {
                            desktop.focus = None;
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
