use super::*;
use crate::{
    operation::{FocusTarget, Operation, WindowTarget},
    protocol::capture::Capture,
};
use wayland_server::backend::InvalidId;

impl Subscription {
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
        if self.desktop != Desktop::Active || self.output_focus.as_ref() != output_focus {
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
        if self.desktop != Desktop::Active || focus != self.focus {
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
                state.activate_workspace(*id);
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
                    state.apply_control(Operation::Focus(FocusTarget::Window(*id)));
                }
            }
            nagi_toplevel_v1::Request::Close => {
                let active = state
                    .nagi_shell
                    .subscriptions
                    .iter()
                    .any(|sub| sub.toplevel_active(id, resource));
                if active {
                    state.apply_control(Operation::Close(WindowTarget::Id(*id)));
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
