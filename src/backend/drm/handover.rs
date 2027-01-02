//! Take over compatible atomic routes without blanking the display first.

use std::io;

use smithay::{
    backend::{
        allocator::format::FormatSet,
        drm::{DrmDevice, DrmError},
    },
    reexports::drm::control::{
        self, AtomicCommitFlags, Device, PlaneType, PropertyValueSet, atomic::AtomicModeReq, crtc,
        plane, property,
    },
};

use super::{Direct, StagedScanout, monitor};
use crate::Result;

fn property(
    device: &DrmDevice,
    props: &PropertyValueSet,
    name: &[u8],
) -> Result<(property::Handle, u64)> {
    for (&id, &value) in props {
        if device.get_property(id)?.name().to_bytes() == name {
            return Ok((id, value));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("missing DRM property {}", String::from_utf8_lossy(name)),
    )
    .into())
}

pub(super) fn can_reset(error: &(dyn std::error::Error + 'static)) -> bool {
    super::route_error(error)
        || super::topology_error(error)
        || error.downcast_ref::<io::Error>().is_some_and(|err| {
            err.kind() == io::ErrorKind::Unsupported || super::output::configuration_errno(err)
        })
}

struct Retained {
    crtc: crtc::Handle,
    primary: Option<plane::Handle>,
}

// A route is retained only if the final assignment agrees with KMS. In
// particular, a matching CRTC alone does not authorize a cloned connector.
fn cleanup(
    device: &DrmDevice,
    candidates: &[monitor::Candidate],
    plan: &[Option<crtc::Handle>],
) -> Result<Vec<Retained>> {
    let resources = device.resource_handles()?;
    let mut keep = Vec::new();
    let mut request = AtomicModeReq::new();
    let mut changed = false;
    for &connector in resources.connectors() {
        let props = device.get_properties(connector)?;
        let (id, value) = property(device, &props, b"CRTC_ID")?;
        let Some(crtc) = control::from_u32(value as u32) else {
            continue;
        };
        if candidates.iter().zip(plan).any(|(candidate, &route)| {
            candidate.target.connector == connector && !candidate.link.bad && route == Some(crtc)
        }) {
            keep.push(Retained {
                crtc,
                primary: None,
            });
        } else {
            request.add_property(connector, id, property::Value::CRTC(None));
            changed = true;
        }
    }
    if keep.is_empty() {
        return Ok(keep);
    }
    for &crtc in resources.crtcs() {
        if keep.iter().any(|r| r.crtc == crtc) || device.get_crtc(crtc)?.mode().is_none() {
            continue;
        }
        let props = device.get_properties(crtc)?;
        let (active, _) = property(device, &props, b"ACTIVE")?;
        let (mode, _) = property(device, &props, b"MODE_ID")?;
        request.add_property(crtc, active, property::Value::Boolean(false));
        request.add_property(crtc, mode, property::Value::Blob(0));
        changed = true;
    }
    for plane in device.plane_handles()? {
        let Some(crtc) = device.get_plane(plane)?.crtc() else {
            continue;
        };
        let props = device.get_properties(plane)?;
        if let Some(route) = keep.iter_mut().find(|r| r.crtc == crtc)
            && property(device, &props, b"type")?.1 == PlaneType::Primary as u64
        {
            if route.primary.replace(plane).is_some() {
                return Err(DrmError::UnsupportedPlaneConfiguration(plane).into());
            }
            continue;
        }
        let (id, _) = property(device, &props, b"CRTC_ID")?;
        let (fb, _) = property(device, &props, b"FB_ID")?;
        request.add_property(plane, id, property::Value::CRTC(None));
        request.add_property(plane, fb, property::Value::Framebuffer(None));
        changed = true;
    }
    if changed {
        device.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, request)?;
    }
    Ok(keep)
}

impl Direct {
    pub(super) fn handover(
        &mut self,
        candidates: &mut [monitor::Candidate],
        routes: &[Vec<crtc::Handle>],
        formats: &FormatSet,
    ) -> Result<Option<Vec<Option<StagedScanout>>>> {
        let device = &self.active.as_ref().expect("active DRM session").device;
        let plan = monitor::match_routes(routes);
        let keep = cleanup(device, candidates, &plan)?;
        if keep.is_empty() {
            return Ok(None);
        }
        // Never rematch against a partially retained configuration. Smithay
        // must replace every inherited primary with the first real frame.
        let mut staged = Vec::with_capacity(plan.len());
        for (candidate, route) in candidates.iter_mut().zip(plan) {
            let Some(crtc) = route else {
                staged.push(None);
                continue;
            };
            let output = self.setup_scanout(candidate, crtc, formats)?;
            if let Some(primary) = keep.iter().find(|r| r.crtc == crtc).and_then(|r| r.primary)
                && primary != output.2.primary_plane()
            {
                return Err(DrmError::UnsupportedPlaneConfiguration(primary).into());
            }
            staged.push(Some(output));
        }
        Ok(Some(staged))
    }
}
