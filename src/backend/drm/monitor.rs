use std::{cmp::Reverse, collections::HashMap, io};

use smithay::{
    backend::{allocator::format::FormatSet, drm::DrmDevice},
    output::{Mode, Output, PhysicalProperties, Scale},
    reexports::{
        drm::control::{self, Device, ModeFlags, ModeTypeFlags, connector, crtc},
        wayland_server::backend::GlobalId,
    },
    utils::Transform,
};

use crate::{
    Result,
    config::outputs::{Mode as RequestedMode, Outputs, Position, Rule},
    output::OutputId,
    protocol::nagi_shell::nagi_diagnostics_v1::{LinkStatus, NagiDiagnosticsV1},
    protocol::output_management::{Head, Settings, StaleTopology, Timing},
    state::Nagi,
};

#[derive(Clone, PartialEq)]
pub(super) struct Target {
    pub(super) connector: connector::Handle,
    pub(super) crtc: crtc::Handle,
    pub(super) mode: control::Mode,
    requested: Option<RequestedMode>,
    fallback: bool,
    pub(super) name: String,
    pub(super) variable_refresh_rate: bool,
    pub(super) scale: f64,
    pub(super) transform: Transform,
    position: Position,
    auto_position: bool,
    size: (u32, u32),
    subpixel: connector::SubPixel,
    identity: Option<Identity>,
}

impl Target {
    pub(super) fn same_monitor(&self, other: &Target) -> bool {
        self.connector == other.connector
            && self.name == other.name
            && self.identity == other.identity
            && self.size == other.size
            && self.subpixel == other.subpixel
    }

    pub(super) fn settings(&self, adaptive_sync: bool) -> Settings {
        Settings {
            mode: self.mode.into(),
            position: self.position,
            transform: self.transform,
            scale: self.scale,
            adaptive_sync,
        }
    }

    fn configure(&mut self, settings: Settings, modes: &[control::Mode]) -> bool {
        let Some(mode) = modes.iter().find(|&&mode| {
            !mode.flags().contains(ModeFlags::INTERLACE) && Mode::from(mode) == settings.mode
        }) else {
            return false;
        };
        self.mode = *mode;
        self.requested = Some(RequestedMode {
            size: mode.size(),
            refresh_mhz: Some(settings.mode.refresh),
        });
        self.fallback = false;
        self.position = settings.position;
        self.auto_position = false;
        self.scale = settings.scale;
        self.transform = settings.transform;
        self.variable_refresh_rate = settings.adaptive_sync;
        true
    }

    pub(super) fn matches(&self, name: &str) -> bool {
        matches_output(&self.name, self.identity.as_ref(), name)
    }
}

fn matches_output(connector: &str, identity: Option<&Identity>, name: &str) -> bool {
    connector.eq_ignore_ascii_case(name)
        || identity.is_some_and(|id| id.name.eq_ignore_ascii_case(name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    make: String,
    model: String,
    serial: String,
    name: String,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct Link {
    pub property: Option<control::property::Handle>,
    pub bad: bool,
}

impl Link {
    // The connector has been detached. Clear BAD before
    // Smithay tests the new mode; its request only sets the connector's CRTC_ID.
    pub fn repair(self, device: &DrmDevice, connector: connector::Handle) -> io::Result<()> {
        if self.bad
            && let Some(property) = self.property
        {
            device.set_property(connector, property, 0)?;
        }
        Ok(())
    }
}

#[derive(PartialEq)]
pub(super) struct Candidate {
    pub priority: usize,
    pub target: Target,
    pub link: Link,
    pub vrr_capable: bool,
}

#[derive(Default)]
struct Properties {
    edid: Option<u64>,
    link: Link,
    vrr_capable: bool,
}

impl Properties {
    fn desktop(device: &DrmDevice, handle: connector::Handle) -> io::Result<Option<Self>> {
        let mut props = Self::default();
        for (property, value) in device.get_properties(handle)? {
            let info = device.get_property(property)?;
            match info.name().to_bytes() {
                b"non-desktop" if value != 0 => return Ok(None),
                b"EDID" => props.edid = info.value_type().convert_value(value).as_blob(),
                b"vrr_capable" => props.vrr_capable = value != 0,
                b"link-status" => {
                    props.link = Link {
                        property: Some(property),
                        bad: value == 1,
                    }
                }
                _ => (),
            }
        }
        Ok(Some(props))
    }
}

impl Identity {
    fn read_blob(
        blob: Option<u64>,
        load: impl FnOnce(u64) -> io::Result<Vec<u8>>,
    ) -> io::Result<Option<Self>> {
        // A zero blob ID means the connector has no EDID, not a failed read.
        match blob {
            None | Some(0) => Ok(None),
            Some(id) => Ok(Self::from_edid(&load(id)?)),
        }
    }

    fn from_edid(bytes: &[u8]) -> Option<Self> {
        // All identity fields are in the 128-byte EDID base block.
        let block = bytes.get(..128)?;
        if block[..8] != [0, 255, 255, 255, 255, 255, 255, 0]
            || block.iter().copied().fold(0u8, u8::wrapping_add) != 0
        {
            return None;
        }
        let vendor = u16::from_be_bytes([block[8], block[9]]);
        let mut make = String::with_capacity(3);
        for shift in [10, 5, 0] {
            let letter = ((vendor >> shift) & 31) as u8;
            if !(1..=26).contains(&letter) {
                return None;
            }
            make.push(char::from(b'A' + letter - 1));
        }
        let descriptor = |tag| {
            let record = block[54..126]
                .as_chunks::<18>()
                .0
                .iter()
                .find(|d| d[..5] == [0, 0, 0, tag, 0])?;
            let text = record[5..].split(|&b| b == b'\n' || b == 0).next()?;
            let text = std::str::from_utf8(text).ok()?.trim();
            (!text.is_empty() && text.bytes().all(|b| (32..=126).contains(&b))).then_some(text)
        };
        let model = descriptor(0xfc).map(str::to_owned).unwrap_or_else(|| {
            let product = u16::from_le_bytes([block[10], block[11]]);
            format!("0x{product:04X}")
        });
        let serial =
            descriptor(0xff).map(str::to_owned).unwrap_or_else(|| {
                match u32::from_le_bytes([block[12], block[13], block[14], block[15]]) {
                    0 => "Unknown".into(),
                    n => n.to_string(),
                }
            });
        let name = format!("{make} {model} {serial}");
        Some(Self {
            make,
            model,
            serial,
            name,
        })
    }
}

// Whole Hz selects the DRM label; the rounded millihertz timing cannot
// reliably reconstruct it. Fractional requests select an exact timing.
fn refresh_priority(request: Option<i32>, nominal: u32, actual: i32) -> Option<Reverse<u32>> {
    match request {
        Some(mhz) if mhz % 1000 == 0 => {
            (nominal == (mhz / 1000) as u32).then_some(Reverse(mhz.abs_diff(actual)))
        }
        Some(mhz) => (mhz == actual).then_some(Reverse(0)),
        None => Some(Reverse(i32::MAX.abs_diff(actual))),
    }
}

fn pick_mode(
    modes: &[control::Mode],
    request: Option<RequestedMode>,
) -> Option<(control::Mode, bool)> {
    let progressive = modes
        .iter()
        .filter(|m| !m.flags().contains(ModeFlags::INTERLACE));
    if let Some(request) = request
        && let Some((_, &mode)) = progressive
            .clone()
            .filter(|m| m.size() == request.size)
            .filter_map(|m| {
                Some((
                    refresh_priority(request.refresh_mhz, m.vrefresh(), Mode::from(*m).refresh)?,
                    m,
                ))
            })
            .max_by_key(|(priority, _)| *priority)
    {
        return Some((mode, false));
    }
    progressive
        .clone()
        .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
        .or_else(|| {
            progressive.max_by_key(|m| {
                let (w, h) = m.size();
                (u32::from(w) * u32::from(h), m.vrefresh())
            })
        })
        .map(|&mode| (mode, request.is_some()))
}

// Keep the active route first within a connector, without promoting it
// above a higher priority output rule. Encoders can share the same CRTC.
fn add_route<T: Copy + Eq>(routes: &mut Vec<T>, route: T, current: Option<T>) {
    let index = routes.iter().position(|&r| r == route).unwrap_or_else(|| {
        routes.push(route);
        routes.len() - 1
    });
    if Some(route) == current {
        routes[..=index].rotate_right(1);
    }
}

// Prefer free CRTCs, then reroute earlier connectors along an augmenting
// path. A lower-priority output can never evict a higher-priority one.
pub(super) fn match_routes<R: Copy + Eq>(routes: &[Vec<R>]) -> Vec<Option<R>> {
    fn assign<R: Copy + Eq>(
        index: usize,
        routes: &[Vec<R>],
        selected: &mut [Option<R>],
        visited: &mut [bool],
    ) -> bool {
        if std::mem::replace(&mut visited[index], true) {
            return false;
        }
        for &route in &routes[index] {
            if !selected.contains(&Some(route)) {
                selected[index] = Some(route);
                return true;
            }
        }
        for &route in &routes[index] {
            let owner = selected.iter().position(|&r| r == Some(route)).unwrap();
            if assign(owner, routes, selected, visited) {
                selected[index] = Some(route);
                return true;
            }
        }
        false
    }
    let mut selected = vec![None; routes.len()];
    let mut visited = vec![false; routes.len()];
    for index in 0..routes.len() {
        visited.fill(false);
        assign(index, routes, &mut selected, &mut visited);
    }
    selected
}

// With more connectors than live scanouts, distinguish a full set of CRTCs
// from a failed setup that deserves another attempt. Existing routes come
// first; a rematch that moves even one of them requires staging again.
fn saturated_routes<R: Copy + Eq>(routes: &[Vec<R>], live: usize) -> Option<Vec<Option<R>>> {
    let plan = match_routes(routes);
    if plan.iter().flatten().count() != live
        || plan
            .iter()
            .zip(routes)
            .any(|(route, choices)| route.is_some() && route.as_ref() != choices.first())
    {
        return None;
    }
    Some(plan)
}

// Setup can invalidate an edge that passed the plane preflight. Rematch
// without that edge, releasing changed plane claims before acquiring new
// ones. Staged scanouts are never visible to draw or vblank dispatch.
pub(super) fn stage_routes<R: Copy + Eq, S>(
    mut routes: Vec<Vec<R>>,
    require_all: bool,
    mut setup: impl FnMut(usize, R) -> Result<Option<S>>,
) -> Result<Vec<Option<S>>> {
    let mut staged: Vec<Option<(R, S)>> = (0..routes.len()).map(|_| None).collect();
    'rematch: loop {
        let selected = match_routes(&routes);
        if require_all && selected.iter().any(Option::is_none) {
            return Err("cannot stage every requested output".into());
        }
        for (slot, &route) in staged.iter_mut().zip(&selected) {
            if slot.as_ref().map(|(r, _)| *r) != route {
                *slot = None;
            }
        }
        for (index, route) in selected.into_iter().enumerate() {
            let Some(route) = route else { continue };
            if staged[index].is_none() {
                let Some(scanout) = setup(index, route)? else {
                    routes[index].retain(|&r| r != route);
                    continue 'rematch;
                };
                staged[index] = Some((route, scanout));
            }
        }
        return Ok(staged.into_iter().map(|s| s.map(|(_, v)| v)).collect());
    }
}

pub(super) struct Snapshot {
    pub heads: Vec<Head>,
    pub candidates: Vec<Candidate>,
    pub routes: Vec<Vec<crtc::Handle>>,
}

impl Snapshot {
    pub fn routable(&self) -> bool {
        match_routes(&self.routes).iter().all(Option::is_some)
    }

    pub(super) fn unchanged(&mut self, current: &HashMap<OutputId, super::OutputSlot>) -> bool {
        let healthy = |candidate: &Candidate| {
            current.values().any(|slot| {
                slot.scanout.is_some()
                    && !slot.recovery.recovering
                    && !candidate.link.bad
                    && slot.monitor.target == candidate.target
                    && slot.monitor.link_property == candidate.link.property
                    && slot.monitor.vrr_capable == candidate.vrr_capable
            })
        };
        if self.candidates.len() <= current.len() {
            return self.candidates.len() == current.len() && self.candidates.iter().all(healthy);
        }
        let Some(plan) = saturated_routes(&self.routes, current.len()) else {
            return false;
        };
        // As after staging, unassigned connectors reserve no desktop space.
        place(&mut self.candidates, |i| plan[i].is_some());
        self.candidates
            .iter()
            .zip(plan)
            .all(|(candidate, route)| route.is_none() || healthy(candidate))
    }
}

fn logical_width(mode: Mode, transform: Transform, scale: f64) -> i32 {
    (f64::from(transform.transform_size(mode.size).w) / scale).ceil() as i32
}

// Reserve explicit locations first, including those of lower-priority outputs.
// Recalculate after staging so a rejected route cannot leave a gap.
pub(super) fn place(candidates: &mut [Candidate], enabled: impl Fn(usize) -> bool) {
    let width = |t: &Target| logical_width(t.mode.into(), t.transform, t.scale);
    let mut x = candidates
        .iter()
        .enumerate()
        .filter(|(i, c)| enabled(*i) && !c.target.auto_position)
        .map(|(_, c)| c.target.position.x + width(&c.target))
        .max()
        .unwrap_or(0)
        .max(0);
    for (i, candidate) in candidates.iter_mut().enumerate() {
        let t = &mut candidate.target;
        if enabled(i) && t.auto_position {
            t.position.x = x;
            x += width(t);
        }
    }
}

pub(super) fn candidates(
    device: &DrmDevice,
    current: &HashMap<OutputId, super::OutputSlot>,
    outputs: &Outputs,
    formats: &FormatSet,
    tolerate_missing: bool,
    previous: &[Head],
    requested: Option<&[Option<Settings>]>,
) -> Result<Snapshot> {
    let resources = device.resource_handles()?;
    let mut heads = Vec::new();
    let default = Rule::default();
    let mut candidates = Vec::new();
    // Plane discovery reads every plane's properties. Share the result
    // across connectors, never across topology snapshots.
    let mut usable = Vec::new();
    let mut probe = |handle, candidates: &mut Vec<_>, heads: &mut Vec<Head>| -> Result<()> {
        let info = device.get_connector(handle, true)?;
        if info.state() != connector::State::Connected || info.modes().is_empty() {
            return Ok(());
        }
        let Some(props) = Properties::desktop(device, handle)? else {
            return Ok(());
        };
        let name = info.to_string();
        let identity = Identity::read_blob(props.edid, |id| device.get_property_blob(id))?;
        let (priority, rule) = outputs
            .0
            .iter()
            .enumerate()
            .find(|(_, rule)| matches_output(&name, identity.as_ref(), &rule.name))
            .unwrap_or((outputs.0.len(), &default));
        let Some((mode, fallback)) = pick_mode(info.modes(), rule.mode) else {
            return Ok(());
        };
        let existing = current
            .values()
            .find(|s| s.monitor.target.connector == handle);
        let mut routes = Vec::new();
        let mut preferred = existing.map(|s| s.monitor.target.crtc);
        for &handle in info.encoders() {
            let encoder = device.get_encoder(handle)?;
            if current.is_empty() && info.current_encoder() == Some(handle) {
                preferred = encoder.crtc();
            }
            for crtc in resources.filter_crtcs(encoder.possible_crtcs()) {
                add_route(&mut routes, crtc, preferred);
            }
        }
        // Probe all routes before disabling the current scanout. Plane
        // formats are necessary, not sufficient: GBM and KMS still test them.
        for &crtc in &routes {
            if !usable.iter().any(|(id, _)| *id == crtc) {
                let compatible = device
                    .planes(&crtc)?
                    .primary
                    .iter()
                    .any(|plane| super::output::shared_format(&plane.formats, formats));
                usable.push((crtc, compatible));
            }
        }
        routes.retain(|id| usable.contains(&(*id, true)));
        let Some(&crtc) = routes.first() else {
            return Ok(());
        };
        let mut target = Target {
            connector: handle,
            crtc,
            mode,
            requested: rule.mode,
            fallback,
            name,
            variable_refresh_rate: rule.variable_refresh_rate,
            scale: rule.scale(),
            transform: rule.transform,
            position: rule.position.unwrap_or_default(),
            auto_position: rule.position.is_none(),
            size: info.size().unwrap_or_default(),
            subpixel: info.subpixel(),
            identity,
        };
        let mut modes: Vec<Timing> = Vec::new();
        for &raw in info.modes() {
            if raw.flags().contains(ModeFlags::INTERLACE) {
                continue;
            }
            let mode = Mode::from(raw);
            let preferred = raw.mode_type().contains(ModeTypeFlags::PREFERRED);
            if let Some(timing) = modes.iter_mut().find(|t| t.mode == mode) {
                timing.preferred |= preferred;
            } else {
                modes.push(Timing { mode, preferred });
            }
        }
        let mut head = Head {
            connector: handle.into(),
            name: target.name.clone(),
            identity: target
                .identity
                .as_ref()
                .map(|id| [id.make.clone(), id.model.clone(), id.serial.clone()]),
            size: target.size,
            modes,
            vrr_capable: props.vrr_capable && device.is_atomic(),
            defaults: target
                .settings(target.variable_refresh_rate && props.vrr_capable && device.is_atomic()),
            current: None,
            live: None,
        };
        let prior = previous
            .iter()
            .enumerate()
            .find(|(_, old)| old.same_device(&head));
        head.live = if let Some(requested) = requested {
            let (index, _) = prior
                .filter(|(_, old)| old.same_catalog(&head))
                .ok_or(StaleTopology)?;
            Some(requested[index])
        } else {
            prior.and_then(|(_, old)| old.live)
        };
        if let Some(Some(settings)) = head.live
            && !target.configure(settings, info.modes())
        {
            if requested.is_some() {
                return Err(StaleTopology.into());
            }
            head.live = None;
        }
        let enabled = head.live.map_or(!rule.off, |value| value.is_some());
        heads.push(head);
        if !enabled {
            return Ok(());
        }
        let existing = existing.filter(|s| s.monitor.target.same_monitor(&target));
        // Placement runs after route ordering. An automatic origin other than
        // (0, 0) must not make a rejected scanout look like a new request.
        if target.auto_position
            && let Some(slot) = existing.filter(|s| s.monitor.target.auto_position)
        {
            target.position = slot.monitor.target.position;
        }
        let rejected = existing.is_some_and(|s| s.recovery.rejected && s.monitor.target == target);
        if rejected {
            // Let a working connector keep its CRTC. Keep the failed edge as
            // a last resort for the single permitted submission rebuild.
            routes.rotate_left(1);
        }
        let key = (rejected, priority, existing.is_none());
        let candidate = Candidate {
            priority,
            target,
            link: props.link,
            vrr_capable: props.vrr_capable,
        };
        candidates.push((key, (candidate, routes)));
        Ok(())
    };
    for &handle in resources.connectors() {
        if let Err(error) = probe(handle, &mut candidates, &mut heads) {
            if !tolerate_missing || !super::topology_error(error.as_ref()) {
                return Err(error);
            }
            if let Some(old) = previous.iter().find(|h| h.connector == u32::from(handle)) {
                heads.push(old.clone());
            }
            // A second incomplete read is not a confirmed disconnect. Test
            // the last known route if the connector still exists in KMS.
            if let Some(slot) = current
                .values()
                .find(|s| s.monitor.target.connector == handle)
            {
                let monitor = &slot.monitor;
                let candidate = Candidate {
                    priority: slot.priority,
                    target: monitor.target.clone(),
                    link: Link {
                        property: monitor.link_property,
                        bad: false,
                    },
                    vrr_capable: monitor.vrr_capable,
                };
                let key = (slot.recovery.rejected, slot.priority, false);
                candidates.push((key, (candidate, vec![monitor.target.crtc])));
            }
            eprintln!("nagi: incomplete connector {handle:?}: {error}");
        }
    }
    if requested.is_some() && heads.len() != previous.len() {
        return Err(StaleTopology.into());
    }
    candidates.sort_by_key(|(priority, _)| *priority);
    let (mut candidates, routes): (Vec<_>, Vec<_>) =
        candidates.into_iter().map(|(_, pair)| pair).unzip();
    place(&mut candidates, |_| true);
    Ok(Snapshot {
        heads,
        candidates,
        routes,
    })
}

pub(super) struct Monitor {
    pub target: Target,
    pub output: Output,
    pub global: GlobalId,
    pub(super) link_property: Option<control::property::Handle>,
    pub(super) vrr_capable: bool,
}

impl Target {
    pub fn output(&self) -> Output {
        let target = self;
        let mode = Mode::from(target.mode);
        let id = target.identity.as_ref();
        let output = Output::new(
            target.name.clone(),
            PhysicalProperties {
                size: (target.size.0 as i32, target.size.1 as i32).into(),
                subpixel: target.subpixel.into(),
                make: id.map_or_else(|| "Unknown".into(), |id| id.make.clone()),
                model: id.map_or_else(|| target.name.clone(), |id| id.model.clone()),
                serial_number: id.map_or_else(|| "Unknown".into(), |id| id.serial.clone()),
            },
        );
        output.change_current_state(
            Some(mode),
            Some(target.transform),
            Some(Scale::Fractional(target.scale)),
            Some((target.position.x, target.position.y).into()),
        );
        output.set_preferred(mode);
        output
    }
}

impl Monitor {
    pub(super) fn publish_info(&self, resource: &NagiDiagnosticsV1, link: LinkStatus) {
        let t = &self.target;
        resource.output(
            t.name.clone(),
            t.identity.as_ref().map(|id| id.name.clone()),
            t.connector.into(),
            t.crtc.into(),
            t.fallback.into(),
            t.variable_refresh_rate.into(),
            link,
        );
        let (width, height) = t.mode.size();
        resource.geometry(
            width.into(),
            height.into(),
            Mode::from(t.mode).refresh,
            t.size.0,
            t.size.1,
            t.position.x,
            t.position.y,
            (t.scale * 120.).round() as u32,
            t.transform.into(),
        );
        if let Some(mode) = t.requested {
            resource.requested_mode(
                mode.size.0.into(),
                mode.size.1.into(),
                mode.refresh_mhz.unwrap_or(0),
            );
        }
    }

    pub(super) fn update(&mut self, candidate: Candidate) -> bool {
        let old = Mode::from(self.target.mode);
        let changed = self.target.scale != candidate.target.scale
            || self.target.transform != candidate.target.transform
            || self.target.position != candidate.target.position;
        self.target = candidate.target;
        self.vrr_capable = candidate.vrr_capable;
        self.link_property = candidate.link.property;
        let new = Mode::from(self.target.mode);
        if old == new && !changed {
            return false;
        }
        if old != new {
            self.output.set_preferred(new);
        }
        let target = &self.target;
        self.output.change_current_state(
            (old != new).then_some(new),
            Some(target.transform),
            Some(Scale::Fractional(target.scale)),
            Some((target.position.x, target.position.y).into()),
        );
        if old != new {
            self.output.delete_mode(old);
        }
        true
    }

    pub fn publish(candidate: Candidate, output: Output, state: &mut Nagi) -> Self {
        let target = candidate.target;
        let mode = Mode::from(target.mode);
        let id = target.identity.as_ref();
        if target.fallback {
            eprintln!(
                "nagi: requested mode unavailable on {}, using automatic mode selection",
                target.name
            );
        }
        let origin = (target.position.x, target.position.y).into();
        if output.current_location() != origin {
            output.change_current_state(None, None, None, Some(origin));
        }
        let global = output.create_global::<Nagi>(&state.display_handle);
        eprintln!(
            "nagi: DRM {} ({}) {}x{} @ {:.3} Hz",
            target.name,
            id.map_or("unknown monitor", |id| id.name.as_str()),
            mode.size.w,
            mode.size.h,
            mode.refresh as f64 / 1000.0
        );
        Self {
            target,
            output,
            global,
            link_property: candidate.link.property,
            vrr_capable: candidate.vrr_capable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_uses_rotated_logical_extent_and_rounds_outwards() {
        let mode = Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        assert_eq!(logical_width(mode, Transform::Flipped90, 1.75), 618);
        assert_eq!(logical_width(mode, Transform::Normal, 1.25), 1536);
    }

    #[test]
    fn shared_encoders_keep_the_current_route_and_distinct_alternatives() {
        let mut routes = Vec::new();
        for route in [3, 1, 3, 2, 1] {
            add_route(&mut routes, route, Some(2));
        }
        assert_eq!(routes, [2, 3, 1]);
    }

    #[test]
    fn active_encoder_can_follow_an_idle_encoder_with_the_same_routes() {
        let mut routes = Vec::new();
        for current in [None, Some(3)] {
            for route in [1, 2, 3] {
                add_route(&mut routes, route, current);
            }
        }
        assert_eq!(routes, [3, 1, 2]);
        assert_eq!(match_routes(&[routes, vec![1, 3]]), [Some(3), Some(1)]);
    }

    #[test]
    fn a_saturated_card_keeps_live_routes_but_not_a_failed_or_changed_assignment() {
        let routes = [vec![1, 2], vec![2, 1], vec![1]];
        assert_eq!(
            saturated_routes(&routes, 2),
            Some(vec![Some(1), Some(2), None])
        );
        // A setup failure left a usable route idle, or another CRTC appeared.
        assert_eq!(saturated_routes(&routes, 1), None);
        assert_eq!(
            saturated_routes(&[vec![1, 2], vec![2, 3], vec![1]], 2),
            None
        );
        // Same number of heads, but a higher priority head now needs CRTC 1.
        assert_eq!(saturated_routes(&[vec![1, 2], vec![1], vec![2]], 2), None);
    }

    #[test]
    fn constrained_connectors_can_move_an_entire_chain_of_routes() {
        assert_eq!(
            match_routes(&[vec![1, 2], vec![2, 3], vec![1], vec![3]]),
            [Some(2), Some(3), Some(1), None]
        );
    }

    #[test]
    fn rejected_setup_reassigns_the_crtc_without_rebuilding_unaffected_outputs() {
        let mut attempts = Vec::new();
        let staged = stage_routes(
            vec![vec![3], vec![1, 2], vec![1], vec![2]],
            false,
            |i, route| {
                attempts.push((i, route));
                Ok((i != 1 || route != 2).then_some(route))
            },
        )
        .unwrap();
        assert_eq!(staged, [Some(3), Some(1), None, Some(2)]);
        assert_eq!(attempts, [(0, 3), (1, 2), (1, 1), (3, 2)]);
    }

    #[test]
    fn failed_connector_releases_its_route_and_preserves_the_healthy_desktop() {
        let staged = stage_routes(vec![vec![1], vec![2, 3], vec![2]], false, |i, crtc| {
            Ok((i != 1).then_some(crtc))
        })
        .unwrap();
        assert_eq!(staged, [Some(1), None, Some(2)]);
        let fallback = stage_routes(vec![vec![1, 2]], true, |_, crtc| {
            Ok((crtc != 1).then_some(crtc))
        })
        .unwrap();
        assert_eq!(fallback, [Some(2)]);
    }

    #[test]
    fn explicit_apply_drops_staged_outputs_instead_of_silently_disabling_a_head() {
        let retained = std::rc::Rc::new(());
        let result = stage_routes(vec![vec![1], vec![2, 3]], true, |index, _| {
            Ok((index == 0).then(|| retained.clone()))
        });
        assert!(result.is_err());
        assert_eq!(std::rc::Rc::strong_count(&retained), 1);
    }

    #[test]
    fn a_failed_probe_cannot_leave_a_partially_staged_scanout_alive() {
        let resource = std::rc::Rc::new(());
        let result = stage_routes(vec![vec![1], vec![2]], false, |_, route| match route {
            1 => Ok(Some(resource.clone())),
            _ => Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
        });
        assert!(result.is_err());
        assert_eq!(std::rc::Rc::strong_count(&resource), 1);
        let empty = stage_routes::<u8, ()>(Vec::new(), true, |_, _| unreachable!()).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn matches_connector_or_checked_edid_identity() {
        let mut block = [0u8; 128];
        block[..10].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0, 0x10, 0xac]);
        block[57] = 0xfc;
        block[59..70].copy_from_slice(b"Wide Panel\n");
        block[75] = 0xff;
        block[77..82].copy_from_slice(b"ABC9 ");
        block[127] = block.iter().copied().fold(0u8, u8::wrapping_sub);
        let id = Identity::from_edid(&block).unwrap();
        assert!(matches_output("DP-1", Some(&id), "del Wide Panel abc9"));
        assert!(!matches_output("DP-1", Some(&id), "DEL Wide Panel ABC8"));
        assert!(matches_output("DP-1", None, "dp-1"));
        assert!(Identity::from_edid(&block[..127]).is_none());
        block[77] ^= 1;
        assert!(Identity::from_edid(&block).is_none());
    }

    #[test]
    fn missing_or_invalid_edid_is_not_a_device_error() {
        let failed = |_| Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(Identity::read_blob(None, failed).unwrap(), None);
        assert_eq!(Identity::read_blob(Some(0), failed).unwrap(), None);
        assert_eq!(
            Identity::read_blob(Some(1), |_| Ok(vec![0; 128])).unwrap(),
            None
        );
        assert_eq!(
            Identity::read_blob(Some(1), failed).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn integer_refresh_uses_the_drm_label_at_the_rounding_boundary() {
        assert!(refresh_priority(Some(60000), 60, 59500).is_some());
        assert!(refresh_priority(Some(60000), 59, 59500).is_none());
        assert!(refresh_priority(Some(59000), 59, 59500).is_some());
        assert!(refresh_priority(Some(59500), 60, 59500).is_some());
        assert!(refresh_priority(Some(59500), 60, 59501).is_none());
    }

    #[test]
    fn selects_closest_nominal_or_highest_unspecified_refresh() {
        let choose = |requested| {
            [(60, 59940), (60, 60005), (144, 144000)]
                .into_iter()
                .filter_map(|(label, mhz)| Some((refresh_priority(requested, label, mhz)?, mhz)))
                .max()
                .map(|(_, mhz)| mhz)
        };
        assert_eq!(choose(Some(60000)), Some(60005));
        assert_eq!(choose(Some(59940)), Some(59940));
        assert_eq!(choose(None), Some(144000));
        assert_eq!(choose(Some(75000)), None);
    }
}
