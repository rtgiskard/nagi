use std::{
    fs::{File, OpenOptions, remove_file},
    os::fd::AsFd,
    time::Instant,
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::{
    wp::presentation_time::client::{wp_presentation, wp_presentation_feedback},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

const INITIAL_SIZE: (i32, i32) = (320, 240);
const RESIZES: [(i32, i32); 8] = [
    (480, 320),
    (512, 344),
    (544, 368),
    (576, 392),
    (528, 356),
    (496, 332),
    (464, 308),
    INITIAL_SIZE,
];

pub fn run(workload: super::Builtin) -> crate::Result<()> {
    let connection = Connection::connect_to_env()?;
    let (globals, mut queue) = registry_queue_init::<ClientState>(&connection)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=1, ())?;
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ())?;
    let presentation: wp_presentation::WpPresentation = globals.bind(&qh, 1..=1, ())?;
    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg_surface.get_toplevel(&qh, ());
    toplevel.set_title(format!("Nagi {} benchmark", workload.name()));
    surface.commit();

    let mut state = ClientState::default();
    while !state.configured {
        queue.blocking_dispatch(&mut state)?;
        if let Some(error) = state.error {
            return Err(error.into());
        }
    }

    // All frames read the same zero-filled pixels; the client never writes to the pool.
    let resizes = match workload {
        super::Builtin::Resize => RESIZES.as_slice(),
        super::Builtin::Callbacks => &[],
    };
    let sizes = std::iter::once(INITIAL_SIZE).chain(resizes.iter().copied());
    let length = sizes.clone().map(|(w, h)| w * h * 4).max().unwrap();
    let file = create_shm_file(length as u64)?;
    let pool = shm.create_pool(file.as_fd(), length, &qh, ());
    drop(file);
    let mut latencies = [0; RESIZES.len()];
    let mut timestamps = [0; RESIZES.len() + 1];
    for (index, (width, height)) in sizes.enumerate() {
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        xdg_surface.set_window_geometry(0, 0, width, height);
        presentation.feedback(&surface, &qh, Instant::now());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width, height);
        surface.commit();
        let (latency, timestamp) = loop {
            queue.blocking_dispatch(&mut state)?;
            if let Some(error) = state.error {
                return Err(error.into());
            }
            if let Some(sample) = state.presented.take() {
                break sample;
            }
        };
        buffer.destroy();
        timestamps[index] = timestamp;
        if index > 0 {
            latencies[index - 1] = latency;
        }
    }
    pool.destroy();
    if matches!(workload, super::Builtin::Callbacks) {
        // Start after presentation so the initial buffer cannot satisfy a sample.
        const COUNT: usize = 24;
        let start = Instant::now();
        for _ in 0..COUNT {
            surface.frame(&qh, ());
            surface.commit();
            while !std::mem::take(&mut state.frame_done) {
                queue.blocking_dispatch(&mut state)?;
                if let Some(error) = state.error {
                    return Err(error.into());
                }
            }
        }
        println!(
            "NAGI_CLIENT_BENCHMARK callbacks count={COUNT} elapsed_us={}",
            start.elapsed().as_micros()
        );
        return Ok(());
    }
    latencies.sort_unstable();
    let count = latencies.len();
    println!(
        "NAGI_CLIENT_BENCHMARK resize_presented count={count} min_us={} p50_us={} max_us={}",
        latencies[0],
        latencies[(count - 1) / 2],
        latencies[count - 1],
    );
    println!(
        "NAGI_CLIENT_BENCHMARK presentation_timestamp_ns count={} first={} last={}",
        timestamps.len(),
        timestamps[0],
        timestamps[count],
    );
    Ok(())
}

#[derive(Default)]
struct ClientState {
    configured: bool,
    frame_done: bool,
    presented: Option<(u128, u128)>,
    error: Option<&'static str>,
}

fn create_shm_file(length: u64) -> std::io::Result<File> {
    let path = format!("/dev/shm/nagi-benchmark-{}", std::process::id());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    remove_file(path)?;
    file.set_len(length)?;
    Ok(file)
}

delegate_noop!(ClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(ClientState: ignore wl_shm::WlShm);
delegate_noop!(ClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(ClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(ClientState: ignore wl_surface::WlSurface);
delegate_noop!(ClientState: ignore wp_presentation::WpPresentation);

impl Dispatch<wl_callback::WlCallback, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.frame_done = true;
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for ClientState {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Close = event {
            state.error = Some("benchmark window closed before completion");
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, Instant> for ClientState {
    fn event(
        state: &mut Self,
        _feedback: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        committed_at: &Instant,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                ..
            } => {
                let latency = committed_at.elapsed().as_micros();
                let presentation_timestamp_ns =
                    (((u128::from(tv_sec_hi) << 32) | u128::from(tv_sec_lo)) * 1_000_000_000)
                        + u128::from(tv_nsec);
                state.presented = Some((latency, presentation_timestamp_ns));
            }
            wp_presentation_feedback::Event::Discarded => {
                state.error = Some("presentation feedback discarded");
            }
            _ => {}
        }
    }
}
