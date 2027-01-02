use super::*;
use wayland_client::WEnum::Value as Known;

fn output(reply: &mut Reply, link: LinkStatus) {
    monitor(reply, link, "DP-1", -10000000, 20, Transform::Flipped90);
}
fn monitor(reply: &mut Reply, link: LinkStatus, name: &str, x: i32, y: i32, transform: Transform) {
    reply
        .event(Event::Output {
            name: name.into(),
            identity: None,
            connector_id: 61,
            crtc: 72,
            mode_fallback: 1,
            vrr_requested: 0,
            link: Known(link),
        })
        .unwrap();
    reply
        .event(Event::Geometry {
            width: 2560,
            height: 1440,
            refresh_mhz: 59940,
            width_mm: 500,
            height_mm: 300,
            x,
            y,
            scale_120: 151,
            transform: Known(transform),
        })
        .unwrap();
}

fn gpu(reply: &mut Reply) {
    reply
        .event(Event::Gpu {
            seat: "seat0".into(),
            active: 0,
            card: "/dev/dri/card1".into(),
            render_node: None,
            driver: Some("driver".into()),
            egl_vendor: None,
            gles_renderer: None,
            kms: Known(Kms::Legacy),
            cursor_width: 64,
            cursor_height: 32,
            cursor_requested: Known(CursorMode::Auto),
        })
        .unwrap();
}

#[test]
fn outputs_preserve_scale_rotation_and_distinct_null_modes() {
    let mut reply = Reply::new(Query::Outputs);
    output(&mut reply, LinkStatus::Bad);
    reply
        .event(Event::RequestedMode {
            width: 3840,
            height: 2160,
            refresh_mhz: 0,
        })
        .unwrap();
    monitor(
        &mut reply,
        LinkStatus::Unknown,
        "DP-2",
        0,
        0,
        Transform::Normal,
    );
    reply.event(Event::Done { cookie: COOKIE }).unwrap();
    let scale = 151. / 120.;
    let outputs = &reply.value["outputs"];
    assert_eq!(
        outputs[0],
        json!({
            "name": "DP-1", "identity": null, "connector_id": 61, "crtc": 72,
            "mode_fallback": true, "vrr_requested": false, "link_status": "bad",
            "requested_mode": {"size": [3840, 2160], "refresh_mhz": null},
            "size": [2560,1440], "refresh_mhz": 59940, "physical_mm": [500,300],
            "position": [-10000000,20], "transform": "flipped-90", "scale": scale,
            "logical_size": [1440. / scale, 2560. / scale],
        })
    );
    assert_eq!(outputs[1].get("link_status"), Some(&Value::Null));
    assert_eq!(outputs[1].get("requested_mode"), Some(&Value::Null));
}

#[test]
fn outputs_follow_layout_order_and_use_config_transform_names() {
    let mut reply = Reply::new(Query::Outputs);
    for (name, x, y, t) in [
        ("D", 1, -3, Transform::_90),
        ("C", 0, 3, Transform::Flipped180),
        ("B", 0, 3, Transform::_270),
        ("A", 0, -1, Transform::Normal),
    ] {
        monitor(&mut reply, LinkStatus::Good, name, x, y, t);
    }
    reply.event(Event::Done { cookie: COOKIE }).unwrap();
    let outputs = reply.value["outputs"].as_array().unwrap();
    assert!(
        outputs
            .iter()
            .map(|o| (
                o["name"].as_str().unwrap(),
                o["transform"].as_str().unwrap()
            ))
            .eq([
                ("A", "normal"),
                ("B", "270"),
                ("C", "flipped-180"),
                ("D", "90")
            ])
    );
}

#[test]
fn drm_without_primary_has_explicit_nulls() {
    let mut reply = Reply::new(Query::Drm);
    gpu(&mut reply);
    reply.event(Event::Done { cookie: COOKIE }).unwrap();
    assert_eq!(
        reply.value,
        json!({
            "seat": "seat0", "active": false, "cursor_requested": "auto",
            "gpu": { "card": "/dev/dri/card1", "render_node": null, "driver": "driver",
                "egl_vendor": null, "gles_renderer": null, "kms": "legacy", "cursor_size": [64,32] },
            "output": null, "scanout": null,
        })
    );
}

#[test]
fn drm_distinguishes_wrap_to_zero_and_unknown_vrr_from_false() {
    let mut reply = Reply::new(Query::Drm);
    gpu(&mut reply);
    output(&mut reply, LinkStatus::Good);
    reply
        .event(Event::Scanout {
            pending: 1,
            dirty: 0,
            has_sequence: 1,
            sequence: 0,
            swapchain_format: "Argb8888".into(),
            cursor_mode: Known(CursorMode::Software),
            cursor_fallback: Some("submission rejected".into()),
            vrr_supported: Known(Support::Unknown),
            vrr_fallback: None,
            vrr_configured: 0,
            defer_cursor: 0,
        })
        .unwrap();
    reply
        .event(Event::Planes {
            set: Known(PlaneSet::Queued),
            buffer_format: Some("Argb8888".into()),
            modifier: Some("implicit".into()),
            cursor: Known(CursorPath::Software),
            overlays: 1,
        })
        .unwrap();
    reply
        .event(Event::Planes {
            set: Known(PlaneSet::Presented),
            buffer_format: None,
            modifier: None,
            cursor: Known(CursorPath::Absent),
            overlays: 0,
        })
        .unwrap();
    reply.event(Event::Done { cookie: COOKIE }).unwrap();
    assert_eq!(reply.value["output"]["link_status"], "good");
    assert_eq!(
        reply.value["scanout"],
        json!({
            "pending": true, "dirty": false, "sequence": 0,
            "swapchain_format": "Argb8888", "cursor_mode": "software",
            "cursor_fallback": "submission rejected", "vrr_supported": null, "vrr_fallback": null,
            "vrr_configured": false, "defer_cursor": false,
            "queued_planes": {"primary":"composited", "buffer_format":"Argb8888", "modifier":"implicit", "cursor":"software", "overlays":1},
            "presented_planes": {"primary":"direct", "buffer_format":null, "modifier":null, "cursor":"absent", "overlays":0},
        })
    );
}

#[test]
fn stats_keep_wide_counters_and_omit_empty_percentiles_and_link() {
    let mut reply = Reply::new(Query::Stats {
        warmup_ms: 5,
        duration_ms: 10,
    });
    for (kind, hi, lo) in [
        (Counter::DurationUs, 0, 10001),
        (Counter::SequenceDelta, u32::MAX, u32::MAX),
        (Counter::CursorAbsent, 1, 9),
    ] {
        reply
            .event(Event::Metric {
                kind: Known(kind),
                value_hi: hi,
                value_lo: lo,
            })
            .unwrap();
    }
    for (series, count) in [(Series::FlipDispatch, 0), (Series::QueueToEvent, 5)] {
        reply
            .event(Event::Timing {
                kind: Known(series),
                count,
                dropped_hi: 0,
                dropped_lo: 3,
                min_hi: 0,
                min_lo: 1,
                p50_hi: 0,
                p50_lo: 2,
                p95_hi: 0,
                p95_lo: 3,
                p99_hi: 0,
                p99_lo: 4,
                max_hi: 1,
                max_lo: 5,
            })
            .unwrap();
    }
    output(&mut reply, LinkStatus::Unknown);
    reply.event(Event::Done { cookie: COOKIE }).unwrap();
    assert_eq!(reply.value["duration_ms"], 10.001);
    assert_eq!(reply.value["sequence_delta"], u64::MAX);
    assert_eq!(reply.value["planes"]["cursor_absent"], 4294967305u64);
    assert_eq!(
        reply.value["timing_us"]["flip_dispatch"],
        json!({"count":0, "dropped":3})
    );
    assert_eq!(
        reply.value["timing_us"]["queue_to_event"],
        json!({
            "count":5, "dropped":3, "min":1, "p50":2, "p95":3, "p99":4, "max":4294967301u64,
        })
    );
    assert_eq!(reply.value["output_at_end"]["name"], "DP-1");
    assert!(reply.value["output_at_end"].get("link_status").is_none());
}

#[test]
fn diagnostics_rejects_unmatched_or_failed_reply_without_publishing() {
    let mut reply = Reply::new(Query::Outputs);
    assert!(reply.event(Event::Done { cookie: COOKIE + 1 }).is_err());
    assert!(!reply.done);
    assert_eq!(
        reply.event(Event::Failed {
            cookie: COOKIE,
            reason: Known(Failure::Busy)
        }),
        Err("stats already pending")
    );
    assert!(!reply.done);
}
