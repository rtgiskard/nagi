use super::wayland::Client;
use crate::{
    Result,
    protocol::nagi_shell::client::{
        nagi_diagnostics_v1::{
            Counter, CursorMode, CursorPath, Event, Failure, Kms, LinkStatus, NagiDiagnosticsV1,
            PlaneSet, Series, Support,
        },
        nagi_shell_v1::Capability,
    },
};
use serde_json::{Value, json};
use std::time::Duration;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, protocol::wl_output::Transform};

#[cfg(test)]
mod tests;

const COOKIE: u32 = 1;

#[derive(Clone, Copy)]
pub(super) enum Query {
    Outputs,
    Drm,
    Stats { warmup_ms: u32, duration_ms: u32 },
}

pub(super) fn run(query: Query, json_out: bool) -> Result<()> {
    let (mut client, mut queue) = Client::connect(Capability::Diagnostics, Reply::new(query))?;
    let resource = client.shell().diagnostics(&queue.handle(), ());
    let mut measurement = Duration::ZERO;
    match query {
        Query::Outputs => resource.query_outputs(COOKIE),
        Query::Drm => resource.query_drm(COOKIE),
        Query::Stats {
            warmup_ms,
            duration_ms,
        } => {
            measurement = Duration::from_millis(u64::from(warmup_ms) + u64::from(duration_ms));
            resource.stats(COOKIE, warmup_ms, duration_ms);
        }
    }
    client.wait_for(&mut queue, measurement, |client| client.data.done)?;
    super::print_response(&client.data.value, json_out)
}

impl Dispatch<NagiDiagnosticsV1, ()> for Client<Reply> {
    fn event(
        client: &mut Self,
        resource: &NagiDiagnosticsV1,
        event: Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, Event::Done { .. } | Event::Failed { .. }) {
            resource.destroy();
        }
        if client.error.is_none() {
            client.error = client.data.event(event).err();
        }
    }
}

struct Reply {
    query: Query,
    value: Value,
    output: Option<Value>,
    done: bool,
}

fn known<T>(value: WEnum<T>) -> Result<T, &'static str> {
    match value {
        WEnum::Value(value) => Ok(value),
        WEnum::Unknown(_) => Err("unknown diagnostics enum"),
    }
}

fn cursor_mode(mode: CursorMode) -> &'static str {
    match mode {
        CursorMode::Auto => "auto",
        CursorMode::Hardware => "hardware",
        CursorMode::Software => "software",
    }
}

fn join(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn output_order(output: &Value) -> (i64, i64, &str) {
    let position = &output["position"];
    (
        position[0].as_i64().unwrap(),
        position[1].as_i64().unwrap(),
        output["name"].as_str().unwrap(),
    )
}

impl Reply {
    fn new(query: Query) -> Self {
        let value = match query {
            Query::Outputs => json!({"outputs": []}),
            Query::Drm => Value::Null,
            Query::Stats { .. } => json!({"planes": {}, "timing_us": {}}),
        };
        Self {
            query,
            value,
            output: None,
            done: false,
        }
    }

    fn finish_output(&mut self) -> Result<(), &'static str> {
        let Some(output) = self.output.take() else {
            return Ok(());
        };
        if output.get("size").is_none() {
            return Err("missing output geometry");
        }
        match self.query {
            Query::Outputs => self.value["outputs"].as_array_mut().unwrap().push(output),
            Query::Drm => self.value["output"] = output,
            Query::Stats { .. } => self.value["output_at_end"] = output,
        }
        Ok(())
    }

    fn event(&mut self, event: Event) -> Result<(), &'static str> {
        match event {
            Event::Gpu {
                seat,
                active,
                card,
                render_node,
                driver,
                egl_vendor,
                gles_renderer,
                kms,
                cursor_width,
                cursor_height,
                cursor_requested,
            } if matches!(self.query, Query::Drm) => {
                let kms = match known(kms)? {
                    Kms::Atomic => "atomic",
                    Kms::Legacy => "legacy",
                };
                self.value = json!({
                    "seat": seat, "active": active != 0,
                    "gpu": {"card": card, "render_node": render_node, "driver": driver,
                        "egl_vendor": egl_vendor, "gles_renderer": gles_renderer, "kms": kms,
                        "cursor_size": [cursor_width, cursor_height]},
                    "cursor_requested": cursor_mode(known(cursor_requested)?),
                    "output": null, "scanout": null,
                });
            }
            Event::Output {
                name,
                identity,
                connector_id,
                crtc,
                mode_fallback,
                vrr_requested,
                link,
            } => {
                self.finish_output()?;
                let mut output = json!({
                    "name": name, "identity": identity, "connector_id": connector_id,
                    "crtc": crtc, "mode_fallback": mode_fallback != 0,
                    "vrr_requested": vrr_requested != 0, "requested_mode": null,
                });
                if !matches!(self.query, Query::Stats { .. }) {
                    output["link_status"] = match known(link)? {
                        LinkStatus::Unknown => Value::Null,
                        LinkStatus::Good => "good".into(),
                        LinkStatus::Bad => "bad".into(),
                    };
                }
                self.output = Some(output);
            }
            Event::Geometry {
                width,
                height,
                refresh_mhz,
                width_mm,
                height_mm,
                x,
                y,
                scale_120,
                transform,
            } if scale_120 != 0 => {
                let output = self.output.as_mut().ok_or("geometry outside output")?;
                let scale = f64::from(scale_120) / 120.;
                let transform = known(transform)?;
                let (name, rotated) = match transform {
                    Transform::Normal => ("normal", false),
                    Transform::_90 => ("90", true),
                    Transform::_180 => ("180", false),
                    Transform::_270 => ("270", true),
                    Transform::Flipped => ("flipped", false),
                    Transform::Flipped90 => ("flipped-90", true),
                    Transform::Flipped180 => ("flipped-180", false),
                    Transform::Flipped270 => ("flipped-270", true),
                    _ => return Err("unknown output transform"),
                };
                let (w, h) = if rotated {
                    (height, width)
                } else {
                    (width, height)
                };
                output["size"] = json!([width, height]);
                output["refresh_mhz"] = refresh_mhz.into();
                output["physical_mm"] = json!([width_mm, height_mm]);
                output["logical_size"] = json!([f64::from(w) / scale, f64::from(h) / scale]);
                output["position"] = json!([x, y]);
                output["scale"] = scale.into();
                output["transform"] = name.into();
            }
            Event::RequestedMode {
                width,
                height,
                refresh_mhz,
            } => {
                let output = self
                    .output
                    .as_mut()
                    .ok_or("requested mode outside output")?;
                output["requested_mode"] = json!({
                    "size": [width, height], "refresh_mhz": (refresh_mhz != 0).then_some(refresh_mhz)
                });
            }
            Event::Scanout {
                pending,
                dirty,
                has_sequence,
                sequence,
                swapchain_format,
                cursor_mode: mode,
                cursor_fallback,
                vrr_supported,
                vrr_fallback,
                vrr_configured,
                defer_cursor,
            } if matches!(self.query, Query::Drm) => {
                let support = match known(vrr_supported)? {
                    Support::Unknown => None,
                    Support::Supported => Some(true),
                    Support::Unsupported => Some(false),
                };
                self.value["scanout"] = json!({
                    "pending": pending != 0, "dirty": dirty != 0,
                    "queued_planes": null, "presented_planes": null,
                    "sequence": (has_sequence != 0).then_some(sequence),
                    "swapchain_format": swapchain_format, "cursor_mode": cursor_mode(known(mode)?),
                    "cursor_fallback": cursor_fallback, "vrr_supported": support,
                    "vrr_fallback": vrr_fallback, "vrr_configured": vrr_configured != 0,
                    "defer_cursor": defer_cursor != 0,
                });
            }
            Event::Planes {
                set,
                buffer_format,
                modifier,
                cursor,
                overlays,
            } if self.value["scanout"].is_object() => {
                let key = match known(set)? {
                    PlaneSet::Queued => "queued_planes",
                    PlaneSet::Presented => "presented_planes",
                };
                let cursor = match known(cursor)? {
                    CursorPath::Hardware => "hardware",
                    CursorPath::Software => "software",
                    CursorPath::Absent => "absent",
                };
                self.value["scanout"][key] = json!({
                    "primary": if buffer_format.is_some() { "composited" } else { "direct" },
                    "buffer_format": buffer_format, "modifier": modifier,
                    "cursor": cursor, "overlays": overlays,
                });
            }
            Event::Metric {
                kind,
                value_hi,
                value_lo,
            } if matches!(self.query, Query::Stats { .. }) => {
                self.metric(known(kind)?, join(value_hi, value_lo));
            }
            Event::Timing {
                kind,
                count,
                dropped_hi,
                dropped_lo,
                min_hi,
                min_lo,
                p50_hi,
                p50_lo,
                p95_hi,
                p95_lo,
                p99_hi,
                p99_lo,
                max_hi,
                max_lo,
            } if matches!(self.query, Query::Stats { .. }) => {
                let key = match known(kind)? {
                    Series::Prepare => "prepare",
                    Series::Capture => "capture",
                    Series::Render => "render",
                    Series::SyncWait => "sync_wait",
                    Series::Queue => "queue",
                    Series::DrawToQueue => "draw_to_queue",
                    Series::QueueToFlip => "queue_to_flip",
                    Series::QueueToEvent => "queue_to_event",
                    Series::FlipDispatch => "flip_dispatch",
                    Series::EventLead => "event_lead",
                    Series::PresentationInterval => "presentation_interval",
                };
                let mut timing = json!({"count": count, "dropped": join(dropped_hi, dropped_lo)});
                if count != 0 {
                    timing["min"] = join(min_hi, min_lo).into();
                    timing["p50"] = join(p50_hi, p50_lo).into();
                    timing["p95"] = join(p95_hi, p95_lo).into();
                    timing["p99"] = join(p99_hi, p99_lo).into();
                    timing["max"] = join(max_hi, max_lo).into();
                }
                self.value["timing_us"][key] = timing;
            }
            Event::Done { cookie: COOKIE } => {
                self.finish_output()?;
                match self.query {
                    Query::Drm if self.value.get("gpu").is_none() => {
                        return Err("missing DRM device");
                    }
                    Query::Stats { .. } if self.value.get("output_at_end").is_none() => {
                        return Err("missing measured output");
                    }
                    Query::Outputs => self.value["outputs"]
                        .as_array_mut()
                        .unwrap()
                        .sort_unstable_by(|a, b| output_order(a).cmp(&output_order(b))),
                    _ => {}
                }
                self.done = true;
            }
            Event::Failed {
                cookie: COOKIE,
                reason,
            } => {
                return Err(match known(reason)? {
                    Failure::Busy => "stats already pending",
                    Failure::InvalidInterval => "invalid measurement interval",
                    Failure::Scheduling => "cannot schedule measurement",
                    Failure::Unavailable => "measured DRM output is unavailable",
                });
            }
            Event::Removed => return Err("diagnostics object removed"),
            _ => return Err("unexpected diagnostics event"),
        }
        Ok(())
    }

    fn metric(&mut self, kind: Counter, value: u64) {
        let report = &mut self.value;
        match kind {
            Counter::DurationUs => report["duration_ms"] = (value as f64 / 1000.).into(),
            Counter::Draws => report["draws"] = value.into(),
            Counter::RenderAttempts => report["render_attempts"] = value.into(),
            Counter::NoDamage => report["no_damage"] = value.into(),
            Counter::Queued => report["queued"] = value.into(),
            Counter::Presented => report["presented"] = value.into(),
            Counter::Abandoned => report["abandoned"] = value.into(),
            Counter::InFlight => report["in_flight"] = value.into(),
            Counter::ScanoutResets => report["scanout_resets"] = value.into(),
            Counter::Captures => report["captures"] = value.into(),
            Counter::SyncWaits => report["sync_waits"] = value.into(),
            Counter::CursorFallbacks => report["cursor_fallbacks"] = value.into(),
            Counter::VrrFallbacks => report["vrr_fallbacks"] = value.into(),
            Counter::MissingTimestamps => report["missing_timestamps"] = value.into(),
            Counter::NonmonotonicTimestamps => report["nonmonotonic_timestamps"] = value.into(),
            Counter::FlipBeforeQueueReturn => report["flip_before_queue_return"] = value.into(),
            Counter::SequenceDelta => report["sequence_delta"] = value.into(),
            Counter::PrimaryDirect => report["planes"]["primary_direct"] = value.into(),
            Counter::PrimaryComposited => report["planes"]["primary_composited"] = value.into(),
            Counter::CursorHardware => report["planes"]["cursor_hardware"] = value.into(),
            Counter::CursorSoftware => report["planes"]["cursor_software"] = value.into(),
            Counter::CursorAbsent => report["planes"]["cursor_absent"] = value.into(),
            Counter::OverlayFrames => report["planes"]["overlay_frames"] = value.into(),
        }
    }
}
