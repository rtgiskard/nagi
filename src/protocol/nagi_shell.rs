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
            known |= match &mut sub.stream {
                Stream::Desktop(d) => d.mark_metadata(id),
                stream => stream.invalidate(),
            };
        }
        if known {
            self.pending = match self.pending {
                Pending::Idle | Pending::Drag | Pending::Sample(None) => Pending::Sample(Some(id)),
                Pending::Sample(Some(old)) if old == id => self.pending,
                _ => Pending::Desktop,
            };
        }
    }

    pub(crate) fn changed(&mut self) {
        for sub in &mut self.subscriptions {
            if sub.stream.invalidate() || sub.overview.is_some() {
                self.pending = Pending::Desktop;
            }
        }
    }

    // Geometry and appearance have no desktop child properties. Keep the
    // batch barrier without replacing pending metadata or membership work.
    pub(crate) fn catalog_changed(&mut self) {
        self.schedule_sample(Pending::Sample(None));
    }

    pub(crate) fn drag_changed(&mut self) {
        self.schedule_sample(Pending::Drag);
    }

    fn schedule_sample(&mut self, sample: Pending) {
        let mut invalidated = false;
        for sub in &mut self.subscriptions {
            invalidated |= sub.stream.invalidate();
        }
        if invalidated && matches!(self.pending, Pending::Idle | Pending::Drag) {
            self.pending = sample;
        }
    }
    pub(crate) fn flush_drag(&mut self) {
        if self.pending == Pending::Drag {
            self.pending = Pending::Sample(None);
        }
    }

    fn subscription(&mut self, shell: &NagiShellV1) -> Option<&mut Subscription> {
        let sub = self
            .subscriptions
            .iter_mut()
            .find(|sub| sub.shell == *shell);
        if sub.is_none() {
            shell.post_error(
                ShellError::InactiveSubscription,
                "inactive shell subscription",
            );
        }
        sub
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

enum Stream {
    None,
    Desktop(Box<desktop::Desktop>),
    Inspection(Watch),
}
// One outstanding notification per root. An inspect request consumes all
// changes up to the point at which the compositor reads the snapshot.
#[derive(PartialEq, Eq)]
enum Watch {
    Ready,
    Dirty,
    Notified,
}
impl Stream {
    fn desktop(&self) -> Option<&desktop::Desktop> {
        if let Self::Desktop(d) = self {
            Some(d)
        } else {
            None
        }
    }
    fn invalidate(&mut self) -> bool {
        match self {
            Self::Inspection(w @ Watch::Ready) => {
                *w = Watch::Dirty;
                true
            }
            Self::Inspection(Watch::Dirty) | Self::Desktop(_) => true,
            _ => false,
        }
    }
}

struct Subscription {
    shell: NagiShellV1,
    stream: Stream,
    control: Option<NagiControlV1>,
    inspection: Option<NagiInspectV1>,
    diagnostics: Option<NagiDiagnosticsV1>,
    overview: Option<NagiOverviewV1>,
    overview_state: Option<OverviewState>,
    inspection_serial: u32,
    serial: u32,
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
        if let Stream::Desktop(d) = &self.stream {
            d.finish(client, retired);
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
        if let Stream::Desktop(d) = &self.stream {
            d.cancel(display);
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
        let focused = matches!(pending, Pending::Desktop)
            .then(|| self.focused_window())
            .flatten();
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
                if !matches!(sub.stream, Stream::Desktop(_)) {
                    sub.done();
                }
            }
            match &mut sub.stream {
                Stream::Inspection(w @ Watch::Dirty) => {
                    sub.shell.inspection_changed();
                    *w = Watch::Notified;
                }
                Stream::Desktop(d) => {
                    if let Pending::Sample(metadata) = pending {
                        d.sample(&self.scene, metadata);
                    } else if !sub.shell.client().is_some_and(|client| {
                        d.publish(
                            &self.display_handle,
                            &client,
                            &self.scene,
                            &self.capture,
                            focused,
                            &mut self.nagi_shell.retired,
                        )
                        .is_ok()
                    }) {
                        let sub = self.nagi_shell.subscriptions.swap_remove(i);
                        diagnostics::cancel(self, sub.diagnostics.as_ref());
                        sub.cancel(&self.display_handle);
                        continue;
                    }
                    sub.done();
                }
                _ => {}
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
        let mut flags = Capability::Desktop
            | Capability::Overview
            | Capability::Control
            | Capability::Inspection;
        flags.set(Capability::Diagnostics, state.direct_session());
        shell.capabilities(flags);
        let mut sub = Subscription {
            shell,
            stream: Stream::None,
            control: None,
            inspection: None,
            diagnostics: None,
            overview: None,
            overview_state: None,
            inspection_serial: 0,
            serial: 0,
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
            nagi_shell_v1::Request::SubscribeDesktop
            | nagi_shell_v1::Request::SubscribeInspection => {
                let watch = matches!(request, nagi_shell_v1::Request::SubscribeInspection);
                let subscriptions = &state.nagi_shell.subscriptions;
                let Some(index) = subscriptions.iter().position(|s| s.shell == *shell) else {
                    shell.post_error(
                        ShellError::InactiveSubscription,
                        "inactive shell subscription",
                    );
                    return;
                };
                if !matches!(subscriptions[index].stream, Stream::None) {
                    shell.post_error(ShellError::DuplicateExtension, "stream already active");
                    return;
                }
                if subscriptions
                    .iter()
                    .filter(|s| !matches!(s.stream, Stream::None))
                    .count()
                    >= MAX_SUBSCRIPTIONS
                {
                    shell.subscription_failed();
                    return;
                }
                if watch {
                    state.nagi_shell.subscriptions[index].stream =
                        Stream::Inspection(Watch::Notified);
                    shell.inspection_changed();
                } else {
                    let mut desktop = Box::new(desktop::Desktop::new(shell.clone()));
                    let focused = state.focused_window();
                    if desktop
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
                        desktop.cancel(display);
                        let sub = state.nagi_shell.subscriptions.swap_remove(index);
                        diagnostics::cancel(state, sub.diagnostics.as_ref());
                        sub.cancel(display);
                        return;
                    }
                    let sub = &mut state.nagi_shell.subscriptions[index];
                    sub.stream = Stream::Desktop(desktop);
                    sub.done();
                }
            }
            nagi_shell_v1::Request::Overview { overview } => {
                let overview = data_init.init(overview, ());
                let pending = state.nagi_shell.pending.ready();
                let Some(sub) = state.nagi_shell.subscription(shell) else {
                    return;
                };
                if sub.overview.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "overview object already exists",
                    );
                } else {
                    if !pending {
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
                let Some(sub) = state.nagi_shell.subscription(shell) else {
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
            nagi_shell_v1::Request::Inspect { inspection, scope } => {
                let inspection = data_init.init(inspection, ());
                let Some(sub) = state.nagi_shell.subscription(shell) else {
                    return;
                };
                if sub.inspection.is_some() {
                    shell.post_error(
                        ShellError::DuplicateExtension,
                        "inspection object already exists",
                    );
                    return;
                }
                let Ok(scope) = scope.into_result() else {
                    shell.post_error(ShellError::InvalidScope, "unknown inspection scope");
                    return;
                };
                if let Stream::Inspection(w) = &mut sub.stream {
                    *w = Watch::Ready;
                }
                // The backend finishes initializing this new_id after request
                // dispatch returns. Neither done nor failed may destroy it here.
                sub.inspection = Some(inspection.clone());
                sub.inspection_serial = sub.inspection_serial.wrapping_add(1).max(1);
                let serial = sub.inspection_serial;
                inspect::publish(state, &inspection, serial, scope);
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
                let Some(sub) = state.nagi_shell.subscription(shell) else {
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
