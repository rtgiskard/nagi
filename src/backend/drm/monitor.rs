use std::{cmp::Reverse, io};

use smithay::{
    backend::drm::DrmDevice,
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
    state::Nagi,
};

#[derive(PartialEq)]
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
    size: (u32, u32),
    subpixel: connector::SubPixel,
    identity: Option<Identity>,
}

impl Target {
    pub(super) fn matches(&self, name: &str) -> bool {
        matches_output(&self.name, self.identity.as_ref(), name)
    }
}

fn matches_output(connector: &str, identity: Option<&Identity>, name: &str) -> bool {
    connector.eq_ignore_ascii_case(name)
        || identity.is_some_and(|id| id.name.eq_ignore_ascii_case(name))
}

#[derive(Debug, PartialEq, Eq)]
struct Identity {
    make: String,
    model: String,
    serial: String,
    name: String,
}

impl Identity {
    fn read(device: &DrmDevice, handle: connector::Handle) -> io::Result<Option<Self>> {
        for (property, value) in device.get_properties(handle)? {
            let info = device.get_property(property)?;
            if info.name() == c"EDID" {
                let blob = info.value_type().convert_value(value).as_blob();
                return Self::read_blob(blob, |id| device.get_property_blob(id));
            }
        }
        Ok(None)
    }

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

pub(super) fn candidates(
    device: &DrmDevice,
    current: Option<&Monitor>,
    outputs: &Outputs,
) -> Result<impl Iterator<Item = Target> + use<>> {
    let mut resources = device.resource_handles()?;
    // On equal priority keep the current connector, then follow DRM order.
    if let Some(current) = current
        && let Some(i) = resources
            .connectors
            .iter()
            .position(|&c| c == current.target.connector)
    {
        resources.connectors[..=i].rotate_right(1);
    }
    let default = Rule::default();
    let mut candidates = Vec::new();
    'connectors: for &handle in resources.connectors() {
        let info = device.get_connector(handle, true)?;
        if info.state() != connector::State::Connected {
            continue;
        }
        let name = info.to_string();
        let identity = Identity::read(device, handle)?;
        let (priority, rule) = outputs
            .0
            .iter()
            .enumerate()
            .find(|(_, rule)| matches_output(&name, identity.as_ref(), &rule.name))
            .unwrap_or((outputs.0.len(), &default));
        if rule.off {
            continue;
        }
        let Some((mode, fallback)) = pick_mode(info.modes(), rule.mode) else {
            continue;
        };
        let crtc = 'encoders: {
            for &encoder in info.encoders() {
                let mask = device.get_encoder(encoder)?.possible_crtcs();
                for crtc in resources.filter_crtcs(mask) {
                    if !device.planes(&crtc)?.primary.is_empty() {
                        break 'encoders crtc;
                    }
                }
            }
            continue 'connectors;
        };
        let target = Target {
            connector: handle,
            crtc,
            mode,
            requested: rule.mode,
            fallback,
            name,
            variable_refresh_rate: rule.variable_refresh_rate,
            scale: rule.scale(),
            transform: rule.transform.0,
            position: rule.position,
            size: info.size().unwrap_or_default(),
            subpixel: info.subpixel(),
            identity,
        };
        candidates.push((priority, target));
    }
    candidates.sort_by_key(|(priority, ..)| *priority);
    Ok(candidates.into_iter().map(|(_, target)| {
        if target.fallback {
            eprintln!(
                "nagi: requested mode unavailable on {}, using automatic mode selection",
                target.name
            );
        }
        target
    }))
}

pub(super) struct Monitor {
    pub target: Target,
    pub output: Output,
    pub global: GlobalId,
    pub(super) link_property: std::cell::OnceCell<Option<control::property::Handle>>,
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
    pub(super) fn snapshot(&self) -> serde_json::Value {
        let t = &self.target;
        let mode = Mode::from(t.mode);
        let size = t
            .transform
            .transform_size(mode.size)
            .to_f64()
            .to_logical(t.scale);
        serde_json::json!({
            "name": t.name, "identity": t.identity.as_ref().map(|id| &id.name),
            "connector_id": u32::from(t.connector), "crtc": u32::from(t.crtc),
            "requested_mode": t.requested.map(|m| serde_json::json!({"size": m.size, "refresh_mhz": m.refresh_mhz})),
            "mode_fallback": t.fallback, "size": t.mode.size(), "refresh_mhz": mode.refresh,
            "physical_mm": t.size, "logical_size": [size.w, size.h],
            "position": [t.position.x, t.position.y], "scale": t.scale,
            "transform": format!("{:?}", t.transform), "vrr_requested": t.variable_refresh_rate,
        })
    }
    pub fn publish(target: Target, output: Output, state: &mut Nagi) -> Self {
        let mode = Mode::from(target.mode);
        let id = target.identity.as_ref();
        let global = output.create_global::<Nagi>(&state.display_handle);
        state.set_output(&output);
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
            link_property: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
