use std::sync::Mutex;

use smithay::{
    output::Mode,
    reexports::{
        wayland_protocols_wlr::output_management::v1::server::{
            zwlr_output_configuration_head_v1::{
                self as change, ZwlrOutputConfigurationHeadV1 as Change,
            },
            zwlr_output_configuration_v1::{
                self as config, ZwlrOutputConfigurationV1 as Configuration,
            },
            zwlr_output_head_v1::{
                self as head, AdaptiveSyncState, ZwlrOutputHeadV1 as HeadResource,
            },
            zwlr_output_manager_v1::{self as manager, ZwlrOutputManagerV1 as Manager},
            zwlr_output_mode_v1::{self as mode, ZwlrOutputModeV1 as ModeResource},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum, Weak,
            backend::{ClientId, InvalidId, ObjectId},
            protocol::wl_output,
        },
    },
    utils::Transform,
};

use crate::{config::outputs::Position, state::Nagi};

pub(crate) fn register(display: &DisplayHandle) {
    display.create_global::<Nagi, Manager, _>(4, ());
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Settings {
    pub mode: Mode,
    pub position: Position,
    pub transform: Transform,
    pub scale: f64,
    pub adaptive_sync: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Timing {
    pub mode: Mode,
    pub preferred: bool,
}

#[derive(Clone)]
pub(crate) struct Head {
    pub connector: u32,
    pub name: String,
    pub identity: Option<[String; 3]>,
    pub size: (u32, u32),
    pub modes: Vec<Timing>,
    pub vrr_capable: bool,
    pub defaults: Settings,
    pub current: Option<Settings>,
    // A live override belongs to this attachment, not to a connector name.
    pub live: Option<Option<Settings>>,
}

impl Head {
    pub fn same_device(&self, other: &Self) -> bool {
        self.connector == other.connector
            && self.name == other.name
            && self.identity == other.identity
            && self.size == other.size
    }

    pub fn same_catalog(&self, other: &Self) -> bool {
        self.same_device(other)
            && self.modes == other.modes
            && self.vrr_capable == other.vrr_capable
    }
}

#[derive(Default)]
pub(crate) struct OutputManagement {
    pub heads: Vec<Head>,
    serial: u32,
    bindings: Vec<Binding>,
}

struct Binding {
    manager: Manager,
    views: Vec<View>,
}

struct View {
    name: String,
    resource: HeadResource,
    modes: Vec<ModeResource>,
}

struct ModeData {
    head: ObjectId,
    mode: Mode,
}

impl View {
    fn announce(
        client: &Client,
        dh: &DisplayHandle,
        manager: &Manager,
        head: &Head,
    ) -> Result<Self, InvalidId> {
        let version = manager.version();
        let resource = client.create_resource::<HeadResource, _, Nagi>(dh, version, ())?;
        manager.head(&resource);
        resource.name(head.name.clone());
        let (make, model) = head
            .identity
            .as_ref()
            .map_or(("Unknown", head.name.as_str()), |[make, model, _]| {
                (make.as_str(), model.as_str())
            });
        // Match Smithay Output::new, including when a disabled head has no wl_output.
        resource.description(format!("{make} - {model} - {}", head.name));
        if let (w @ 1.., h @ 1..) = head.size {
            resource.physical_size(w as i32, h as i32);
        }
        if version >= 2
            && let Some([make, model, serial]) = &head.identity
        {
            resource.make(make.clone());
            resource.model(model.clone());
            if serial != "Unknown" {
                resource.serial_number(serial.clone());
            }
        }
        let mut modes = Vec::with_capacity(head.modes.len());
        for timing in &head.modes {
            let mode = timing.mode;
            let object = client.create_resource::<ModeResource, _, Nagi>(
                dh,
                version.min(3),
                ModeData {
                    head: resource.id(),
                    mode,
                },
            )?;
            resource.mode(&object);
            object.size(mode.size.w, mode.size.h);
            if mode.refresh > 0 {
                object.refresh(mode.refresh);
            }
            if timing.preferred {
                object.preferred();
            }
            modes.push(object);
        }
        let view = Self {
            name: head.name.clone(),
            resource,
            modes,
        };
        view.send_changes(None, head, true);
        Ok(view)
    }

    fn send_changes(&self, old: Option<Settings>, head: &Head, initial: bool) {
        if initial || old.is_some() != head.current.is_some() {
            self.resource.enabled(head.current.is_some().into());
        }
        let adaptive_sync = head.current.is_some_and(|s| s.adaptive_sync);
        if self.resource.version() >= 4
            && (initial || old.is_some_and(|s| s.adaptive_sync) != adaptive_sync)
        {
            self.resource.adaptive_sync(if adaptive_sync {
                AdaptiveSyncState::Enabled
            } else {
                AdaptiveSyncState::Disabled
            });
        }
        let Some(current) = head.current else { return };
        if old.is_none_or(|s| s.mode != current.mode)
            && let Some(index) = head.modes.iter().position(|t| t.mode == current.mode)
            && self.modes[index].is_alive()
        {
            self.resource.current_mode(&self.modes[index]);
        }
        if old.is_none_or(|s| s.position != current.position) {
            self.resource
                .position(current.position.x, current.position.y);
        }
        if old.is_none_or(|s| s.transform != current.transform) {
            self.resource.transform(current.transform.into());
        }
        if old.is_none_or(|s| s.scale != current.scale) {
            self.resource.scale(current.scale);
        }
    }

    fn finish(&self) {
        for mode in &self.modes {
            if mode.is_alive() {
                mode.finished();
            }
        }
        if self.resource.is_alive() {
            self.resource.finished();
        }
    }
}

impl Binding {
    fn update(
        &mut self,
        dh: &DisplayHandle,
        old: &[Head],
        new: &[Head],
        serial: u32,
    ) -> Result<(), InvalidId> {
        self.views.retain(|view| {
            let previous = old.iter().find(|h| h.name == view.name).unwrap();
            let Some(head) = new.iter().find(|h| h.same_catalog(previous)) else {
                view.finish();
                return false;
            };
            if view.resource.is_alive() {
                view.send_changes(previous.current, head, false);
            }
            true
        });
        for head in new {
            if !self.views.iter().any(|view| view.name == head.name)
                && let Some(client) = self.manager.client()
            {
                self.views
                    .push(View::announce(&client, dh, &self.manager, head)?);
            }
        }
        self.manager.done(serial);
        Ok(())
    }
}

impl OutputManagement {
    pub fn publish(&mut self, dh: &DisplayHandle, heads: Vec<Head>) {
        if heads.len() != self.heads.len()
            || heads.iter().any(|h| {
                !self
                    .heads
                    .iter()
                    .any(|old| old.same_catalog(h) && old.current == h.current)
            })
        {
            self.serial = self.serial.wrapping_add(1);
            self.bindings
                .retain_mut(|binding| binding.update(dh, &self.heads, &heads, self.serial).is_ok());
        }
        self.heads = heads;
    }

    // Only the actual scanout can observe a late VRR fallback or a lost route.
    pub fn scanout_changed(&mut self, name: &str, adaptive_sync: Option<bool>) {
        let Some(head) = self.heads.iter_mut().find(|h| h.name == name) else {
            return;
        };
        let old = head.current;
        head.current = old
            .zip(adaptive_sync)
            .map(|(s, adaptive_sync)| Settings { adaptive_sync, ..s });
        if old == head.current {
            return;
        }
        self.serial = self.serial.wrapping_add(1);
        for binding in &self.bindings {
            if let Some(view) = binding
                .views
                .iter()
                .find(|view| view.name == name && view.resource.is_alive())
            {
                view.send_changes(old, head, false);
            }
            binding.manager.done(self.serial);
        }
    }
}

impl GlobalDispatch<Manager, ()> for Nagi {
    fn bind(
        state: &mut Self,
        dh: &DisplayHandle,
        _: &Client,
        resource: New<Manager>,
        _: &(),
        init: &mut DataInit<'_, Self>,
    ) {
        let mut binding = Binding {
            manager: init.init(resource, ()),
            views: Vec::new(),
        };
        let outputs = &mut state.output_management;
        if binding
            .update(dh, &[], &outputs.heads, outputs.serial)
            .is_ok()
        {
            outputs.bindings.push(binding);
        }
    }
}

impl Dispatch<Manager, ()> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        manager: &Manager,
        request: manager::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        match request {
            manager::Request::CreateConfiguration { id, serial } => {
                init.init(
                    id,
                    Mutex::new(Draft {
                        manager: manager.id(),
                        serial,
                        entries: Vec::new(),
                        used: false,
                    }),
                );
            }
            manager::Request::Stop => {
                let bindings = &mut state.output_management.bindings;
                if let Some(index) = bindings.iter().position(|b| b.manager == *manager) {
                    for view in bindings.swap_remove(index).views {
                        view.finish();
                    }
                }
                manager.finished();
            }
            _ => unreachable!(),
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &Manager, _: &()) {
        state
            .output_management
            .bindings
            .retain(|b| b.manager != *resource);
    }
}

impl Dispatch<HeadResource, ()> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &HeadResource,
        _: head::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<ModeResource, ModeData> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ModeResource,
        _: mode::Request,
        _: &ModeData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

struct Draft {
    manager: ObjectId,
    serial: u32,
    entries: Vec<(ObjectId, Option<Change>)>,
    used: bool,
}

struct ChangeData {
    parent: Weak<Configuration>,
    head: ObjectId,
    delta: Mutex<Delta>,
}

#[derive(Default)]
struct Delta {
    mode: Option<Mode>,
    position: Option<Position>,
    transform: Option<Transform>,
    scale: Option<f64>,
    adaptive_sync: Option<bool>,
}

impl Delta {
    fn resolve(&self, head: &Head) -> Option<Settings> {
        let mut settings = head.current.unwrap_or(head.defaults);
        if let Some(request) = self.mode {
            settings.mode = head
                .modes
                .iter()
                .map(|t| t.mode)
                .filter(|m| {
                    m.size == request.size && (request.refresh == 0 || request.refresh == m.refresh)
                })
                .max_by_key(|m| m.refresh)?;
        }
        if let Some(position) = self.position {
            let limit = Position::LIMIT;
            if !(-limit..=limit).contains(&position.x) || !(-limit..=limit).contains(&position.y) {
                return None;
            }
            settings.position = position;
        }
        if let Some(transform) = self.transform {
            settings.transform = transform;
        }
        if let Some(scale) = self.scale {
            // A wl_fixed scale has 8 fractional bits, not 1/120 precision.
            settings.scale = (scale * 120.).round() / 120.;
            if !(0.1..=10.).contains(&settings.scale) {
                return None;
            }
        }
        if let Some(adaptive_sync) = self.adaptive_sync {
            settings.adaptive_sync = adaptive_sync;
        }
        (!settings.adaptive_sync || head.vrr_capable).then_some(settings)
    }
}

#[derive(Debug, PartialEq)]
enum Rejection {
    Stale,
    Incomplete,
    Unsupported,
}

impl Draft {
    fn resolve(&self, outputs: &OutputManagement) -> Result<Vec<Option<Settings>>, Rejection> {
        if outputs.serial != self.serial {
            return Err(Rejection::Stale);
        }
        let binding = outputs
            .bindings
            .iter()
            .find(|b| b.manager.id() == self.manager)
            .ok_or(Rejection::Stale)?;
        if self.entries.len() != outputs.heads.len() {
            return Err(Rejection::Incomplete);
        }
        let mut plan = vec![None; outputs.heads.len()];
        let mut supported = true;
        for (id, change) in &self.entries {
            let view = binding
                .views
                .iter()
                .find(|v| v.resource.id() == *id)
                .ok_or(Rejection::Stale)?;
            // A retired head cancels the whole draft, regardless of which
            // head the client configured first. Keep checking identities.
            if supported && let Some(change) = change {
                let index = outputs
                    .heads
                    .iter()
                    .position(|h| h.name == view.name)
                    .unwrap();
                let delta = change.data::<ChangeData>().unwrap().delta.lock().unwrap();
                plan[index] = delta.resolve(&outputs.heads[index]);
                supported = plan[index].is_some();
            }
        }
        supported.then_some(plan).ok_or(Rejection::Unsupported)
    }
}

impl Dispatch<Configuration, Mutex<Draft>> for Nagi {
    fn request(
        state: &mut Self,
        _: &Client,
        config: &Configuration,
        request: config::Request,
        draft: &Mutex<Draft>,
        dh: &DisplayHandle,
        init: &mut DataInit<'_, Self>,
    ) {
        use config::{Error, Request};
        let mut draft = draft.lock().unwrap();
        let test = matches!(request, Request::Test);
        let entry = match request {
            Request::Destroy => {
                for (_, change) in draft.entries.drain(..) {
                    if let Some(change) = change {
                        let _ = dh.backend_handle().destroy_object::<Self>(&change.id());
                    }
                }
                return;
            }
            Request::EnableHead { id, head } => {
                let change = init.init(
                    id,
                    ChangeData {
                        parent: config.downgrade(),
                        head: head.id(),
                        delta: Mutex::default(),
                    },
                );
                Some((head.id(), Some(change)))
            }
            Request::DisableHead { head } => Some((head.id(), None)),
            Request::Apply | Request::Test => None,
            _ => unreachable!(),
        };
        if draft.used {
            config.post_error(Error::AlreadyUsed, "configuration already submitted");
        } else if let Some(entry) = entry {
            if draft.entries.iter().any(|(id, _)| *id == entry.0) {
                config.post_error(Error::AlreadyConfiguredHead, "head configured twice");
            } else {
                draft.entries.push(entry);
            }
        } else {
            draft.used = true;
            let plan = draft.resolve(&state.output_management);
            drop(draft);
            match plan {
                Err(Rejection::Stale) => config.cancelled(),
                Err(Rejection::Incomplete) => {
                    config.post_error(Error::UnconfiguredHead, "missing head")
                }
                Err(Rejection::Unsupported) => config.failed(),
                Ok(plan) => {
                    if state.session_lock_active() {
                        config.failed();
                        return;
                    }
                    match state.configure_outputs(&plan, test) {
                        Ok(()) => config.succeeded(),
                        Err(error) if error.is::<StaleTopology>() => config.cancelled(),
                        Err(error) => {
                            eprintln!("nagi: output configuration rejected: {error}");
                            config.failed();
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct StaleTopology;
impl std::fmt::Display for StaleTopology {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("output topology changed")
    }
}
impl std::error::Error for StaleTopology {}

impl Dispatch<Change, ChangeData> for Nagi {
    fn request(
        _: &mut Self,
        _: &Client,
        change: &Change,
        request: change::Request,
        data: &ChangeData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use change::{Error, Request};
        let Ok(config) = data.parent.upgrade() else {
            return;
        };
        if config.data::<Mutex<Draft>>().unwrap().lock().unwrap().used {
            config.post_error(
                config::Error::AlreadyUsed,
                "configuration already submitted",
            );
            return;
        }
        let mut delta = data.delta.lock().unwrap();
        let repeated = match request {
            Request::SetMode { mode } => {
                let mode = mode.data::<ModeData>().unwrap();
                if mode.head != data.head {
                    change.post_error(Error::InvalidMode, "mode belongs to another head");
                    return;
                }
                delta.mode.replace(mode.mode).is_some()
            }
            Request::SetCustomMode {
                width,
                height,
                refresh,
            } => {
                if width <= 0 || height <= 0 || refresh < 0 {
                    change.post_error(Error::InvalidCustomMode, "invalid dimensions or refresh");
                    return;
                }
                delta
                    .mode
                    .replace(Mode {
                        size: (width, height).into(),
                        refresh,
                    })
                    .is_some()
            }
            Request::SetPosition { x, y } => delta.position.replace(Position { x, y }).is_some(),
            Request::SetTransform { transform } => {
                let Some(transform) = [
                    Transform::Normal,
                    Transform::_90,
                    Transform::_180,
                    Transform::_270,
                    Transform::Flipped,
                    Transform::Flipped90,
                    Transform::Flipped180,
                    Transform::Flipped270,
                ]
                .into_iter()
                .find(|&t| WEnum::Value(wl_output::Transform::from(t)) == transform) else {
                    change.post_error(Error::InvalidTransform, "invalid transform");
                    return;
                };
                delta.transform.replace(transform).is_some()
            }
            Request::SetScale { scale } => {
                if scale <= 0. {
                    change.post_error(Error::InvalidScale, "scale must be positive");
                    return;
                }
                delta.scale.replace(scale).is_some()
            }
            Request::SetAdaptiveSync { state } => {
                let enabled = match state {
                    WEnum::Value(AdaptiveSyncState::Enabled) => true,
                    WEnum::Value(AdaptiveSyncState::Disabled) => false,
                    _ => {
                        change.post_error(
                            Error::InvalidAdaptiveSyncState,
                            "invalid adaptive sync state",
                        );
                        return;
                    }
                };
                delta.adaptive_sync.replace(enabled).is_some()
            }
            _ => unreachable!(),
        };
        if repeated {
            change.post_error(Error::AlreadySet, "property set twice");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};
    use std::{os::unix::net::UnixStream, sync::Arc};
    use wayland_client::{
        Connection, Dispatch as ClientDispatch, Proxy, QueueHandle, delegate_noop,
        event_created_child,
        protocol::{wl_callback, wl_registry},
    };
    use wayland_protocols_wlr::output_management::v1::client::{
        zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1 as ClientChange,
        zwlr_output_configuration_v1::{
            self as configuration, ZwlrOutputConfigurationV1 as ClientConfig,
        },
        zwlr_output_head_v1::{self as output, ZwlrOutputHeadV1 as ClientHead},
        zwlr_output_manager_v1::{self as outputs, ZwlrOutputManagerV1 as ClientManager},
        zwlr_output_mode_v1::{self as timing, ZwlrOutputModeV1 as ClientMode},
    };

    fn panel() -> Head {
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 59_940,
        };
        let defaults = Settings {
            mode,
            position: Position { x: -960, y: 0 },
            transform: Transform::_90,
            scale: 1.25,
            adaptive_sync: false,
        };
        Head {
            connector: 9,
            name: "DP-1".into(),
            size: (400, 230),
            identity: None,
            modes: vec![
                Timing {
                    mode,
                    preferred: true,
                },
                Timing {
                    mode: Mode {
                        refresh: 120_000,
                        ..mode
                    },
                    preferred: false,
                },
            ],
            vrr_capable: false,
            defaults,
            current: None,
            live: None,
        }
    }

    #[test]
    fn reenable_uses_defaults_and_matches_only_supported_timings() {
        let head = panel();
        let mut delta = Delta::default();
        assert_eq!(delta.resolve(&head), Some(head.defaults));
        delta.mode = Some(Mode {
            refresh: 60_000,
            ..head.defaults.mode
        });
        assert_eq!(delta.resolve(&head), None);
        delta.mode.as_mut().unwrap().refresh = 0;
        let requested = delta.resolve(&head).unwrap();
        assert_eq!(requested.mode.refresh, 120_000);
        assert_eq!(requested.position.x, -960);
        assert_eq!(requested.transform, Transform::_90);
        delta.adaptive_sync = Some(true);
        assert_eq!(delta.resolve(&head), None);
    }

    #[test]
    fn pending_scale_and_position_cannot_overflow_the_logical_desktop() {
        let mut head = panel();
        head.current = Some(Settings {
            scale: 2.,
            ..head.defaults
        });
        let mut delta = Delta::default();
        assert_eq!(delta.resolve(&head).unwrap().scale, 2.);
        delta.scale = Some(26. / 256.);
        assert_eq!(delta.resolve(&head).unwrap().scale, 0.1);
        delta.scale = Some(32.);
        assert_eq!(delta.resolve(&head), None);
        delta.scale = None;
        delta.position = Some(Position { x: i32::MIN, y: 0 });
        assert_eq!(delta.resolve(&head), None);
    }

    #[derive(Default)]
    struct Events {
        global: Option<u32>,
        head: Option<ClientHead>,
        serials: Vec<u32>,
        enabled: Vec<i32>,
        adaptive_sync: Vec<WEnum<output::AdaptiveSyncState>>,
        finished: bool,
        removed_modes: usize,
        results: Vec<&'static str>,
    }

    delegate_noop!(Events: ignore ClientChange);
    delegate_noop!(Events: ignore wl_callback::WlCallback);

    impl ClientDispatch<wl_registry::WlRegistry, ()> for Events {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name, interface, ..
            } = event
                && interface == ClientManager::interface().name
            {
                state.global = Some(name);
            }
        }
    }

    impl ClientDispatch<ClientManager, ()> for Events {
        event_created_child!(Events, ClientManager, [outputs::EVT_HEAD_OPCODE => (ClientHead, ())]);
        fn event(
            state: &mut Self,
            _: &ClientManager,
            event: outputs::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                outputs::Event::Head { head } => state.head = Some(head),
                outputs::Event::Done { serial } => state.serials.push(serial),
                outputs::Event::Finished => state.finished = true,
                _ => unreachable!(),
            }
        }
    }

    impl ClientDispatch<ClientHead, ()> for Events {
        event_created_child!(Events, ClientHead, [output::EVT_MODE_OPCODE => (ClientMode, ())]);
        fn event(
            state: &mut Self,
            head: &ClientHead,
            event: output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                output::Event::Enabled { enabled } => state.enabled.push(enabled),
                output::Event::AdaptiveSync { state: value } => state.adaptive_sync.push(value),
                output::Event::Finished => {
                    if head.version() >= 3 {
                        head.release();
                    }
                    state.head = None;
                }
                _ => (),
            }
        }
    }

    impl ClientDispatch<ClientMode, ()> for Events {
        fn event(
            state: &mut Self,
            mode: &ClientMode,
            event: timing::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let timing::Event::Finished = event {
                if mode.version() >= 3 {
                    mode.release();
                }
                state.removed_modes += 1;
            }
        }
    }

    impl ClientDispatch<ClientConfig, ()> for Events {
        fn event(
            state: &mut Self,
            _: &ClientConfig,
            event: configuration::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            state.results.push(match event {
                configuration::Event::Failed => "failed",
                configuration::Event::Cancelled => "cancelled",
                configuration::Event::Succeeded => "succeeded",
                _ => unreachable!(),
            });
        }
    }

    struct Wire {
        state: Nagi,
        client: Events,
        display: Display<Nagi>,
        conn: Connection,
        queue: wayland_client::EventQueue<Events>,
        q: QueueHandle<Events>,
    }

    impl Wire {
        fn sync(&mut self) {
            self.conn.display().sync(&self.q, ());
            self.conn.flush().unwrap();
            self.display.dispatch_clients(&mut self.state).unwrap();
            self.display.flush_clients().unwrap();
            self.queue.prepare_read().unwrap().read().unwrap();
            self.queue.dispatch_pending(&mut self.client).unwrap();
        }

        fn publish(&mut self, heads: Vec<Head>) {
            self.state
                .output_management
                .publish(&self.state.display_handle, heads);
        }
    }

    fn connect(version: u32, head: Head) -> (Wire, ClientManager) {
        let display = Display::new().unwrap();
        let dh = display.handle();
        let events = EventLoop::try_new().unwrap();
        let mut state = Nagi::with_display(
            &events,
            dh.clone(),
            Default::default(),
            &mut crate::config::Config::default(),
        )
        .unwrap();
        register(&dh);
        state.output_management.publish(&dh, vec![head]);
        let (server, socket) = UnixStream::pair().unwrap();
        display
            .handle()
            .insert_client(server, Arc::new(crate::protocol::ClientState::default()))
            .unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let queue = conn.new_event_queue();
        let q = queue.handle();
        let registry = conn.display().get_registry(&q, ());
        let mut wire = Wire {
            state,
            client: Events::default(),
            display,
            conn,
            queue,
            q,
        };
        wire.sync();
        let manager = registry.bind(wire.client.global.unwrap(), version, &wire.q, ());
        wire.sync();
        (wire, manager)
    }

    #[test]
    fn retired_head_cancels_even_if_another_head_requests_an_unsupported_mode_first() {
        let head = panel();
        // Older clients have no release request: the old object is still
        // addressable, even after a new panel takes the same connector name.
        let (mut wire, manager) = connect(2, head.clone());
        let first = wire.client.head.clone().unwrap();
        let mut second = panel();
        second.name = "DP-2".into();
        second.connector = 10;
        wire.publish(vec![head.clone(), second.clone()]);
        wire.sync();
        let retired = wire.client.head.clone().unwrap();
        second.size = (500, 300);
        wire.publish(vec![head, second]);
        wire.sync();
        let replacement = wire.client.head.as_ref().unwrap();
        assert_ne!(replacement, &retired);
        let serial = *wire.client.serials.last().unwrap();
        let submit = |other: &ClientHead, disable_first| {
            let draft = manager.create_configuration(serial, &wire.q, ());
            if disable_first {
                draft.disable_head(other);
            }
            draft
                .enable_head(&first, &wire.q, ())
                .set_custom_mode(1000, 1000, 0);
            if !disable_first {
                draft.disable_head(other);
            }
            draft.test();
            draft
        };
        let drafts = [
            submit(&retired, false),
            submit(&retired, true),
            submit(replacement, false),
        ];
        wire.sync();
        assert_eq!(wire.client.results, ["cancelled", "cancelled", "failed"]);
        for draft in drafts {
            draft.destroy();
        }
    }

    #[test]
    fn enabling_a_fixed_rate_head_does_not_resend_disabled_adaptive_sync() {
        use output::AdaptiveSyncState::{Disabled, Enabled};
        let mut head = panel();
        head.vrr_capable = true;
        let (mut wire, _manager) = connect(4, head.clone());
        head.current = Some(head.defaults);
        wire.publish(vec![head.clone()]);
        head.current.as_mut().unwrap().adaptive_sync = true;
        wire.publish(vec![head.clone()]);
        head.current = None;
        wire.publish(vec![head]);
        wire.sync();
        assert_eq!(wire.client.enabled, [0, 1, 0]);
        assert_eq!(
            wire.client.adaptive_sync,
            [Disabled, Enabled, Disabled].map(WEnum::Value)
        );
    }

    #[test]
    fn unplug_cancels_an_inflight_change_and_finishes_modes_on_the_wire() {
        let mut head = panel();
        let (mut wire, manager) = connect(4, head.clone());
        let resource = wire.client.head.clone().unwrap();
        let unsupported = manager.create_configuration(wire.client.serials[0], &wire.q, ());
        unsupported
            .enable_head(&resource, &wire.q, ())
            .set_custom_mode(1000, 1000, 0);
        unsupported.test();
        wire.sync();
        unsupported.destroy();
        assert_eq!(wire.client.results, ["failed"]);
        assert_eq!(wire.client.enabled, [0]);
        head.current = Some(head.defaults);
        wire.publish(vec![head.clone()]);
        wire.publish(vec![head]);
        wire.sync();
        assert_eq!(wire.client.head.as_ref(), Some(&resource));
        assert_eq!(wire.client.enabled, [0, 1]);
        assert_eq!(wire.client.serials.len(), 2);
        assert_ne!(wire.client.serials[0], wire.client.serials[1]);
        let pending = manager.create_configuration(wire.client.serials[1], &wire.q, ());
        pending.enable_head(&resource, &wire.q, ()).set_scale(1.5);
        wire.sync();
        wire.publish(vec![]);
        pending.apply();
        wire.sync();
        assert_eq!(wire.client.results, ["failed", "cancelled"]);
        assert!(wire.client.head.is_none());
        assert_eq!(wire.client.removed_modes, 2);
        pending.destroy();
        manager.stop();
        wire.sync();
        assert!(wire.client.finished);
        wire.publish(vec![panel()]);
        wire.sync();
        assert!(wire.client.head.is_none());
    }
}
