use std::{
    fs::{File, OpenOptions, remove_file},
    os::fd::AsFd,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface},
};
use wayland_protocols::{
    wp::presentation_time::client::{wp_presentation, wp_presentation_feedback},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let connection = Connection::connect_to_env()?;
    let mut event_queue = connection.new_event_queue();
    let queue_handle = event_queue.handle();
    connection.display().get_registry(&queue_handle, ());

    let mut state = ClientState::new();
    while state.running {
        event_queue.blocking_dispatch(&mut state)?;
    }

    if state.resize_count != 8 {
        return Err("incomplete resize benchmark".into());
    }
    {
        state.resize_latencies.sort_unstable();
        let count = state.resize_latencies.len();
        let p50 = state.resize_latencies[(count - 1) / 2];
        println!(
            "NAGI_CLIENT_BENCHMARK resize_presented count={count} min_us={} p50_us={p50} max_us={}",
            state.resize_latencies[0],
            state.resize_latencies[count - 1],
        );
    }
    if !state.presentation_timestamps.is_empty() {
        println!(
            "NAGI_CLIENT_BENCHMARK presentation_timestamp_ns count={} first={} last={}",
            state.presentation_timestamps.len(),
            state.presentation_timestamps[0],
            state.presentation_timestamps[state.presentation_timestamps.len() - 1],
        );
    }
    Ok(())
}

#[derive(Default)]
struct ClientState {
    running: bool,
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    presentation: Option<wp_presentation::WpPresentation>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    configured: bool,
    initial_committed: bool,
    resize_count: usize,
    backings: Vec<Backing>,
    resize_latencies: Vec<u128>,
    presentation_timestamps: Vec<u128>,
}

struct Backing {
    _file: File,
    _pool: wl_shm_pool::WlShmPool,
    _buffer: wl_buffer::WlBuffer,
}

struct FeedbackData {
    committed_at: Instant,
    resize: bool,
}

impl ClientState {
    fn new() -> Self {
        Self {
            running: true,
            ..Self::default()
        }
    }

    fn maybe_init_xdg(&mut self, qh: &QueueHandle<Self>) {
        if self.xdg_surface.is_some() {
            return;
        }
        let (Some(surface), Some(wm_base)) = (self.surface.as_ref(), self.wm_base.as_ref()) else {
            return;
        };
        let surface = surface.clone();
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, ());
        let toplevel = xdg_surface.get_toplevel(qh, ());
        toplevel.set_title("Nagi client resize benchmark".into());
        surface.commit();
        self.toplevel = Some(toplevel);
        self.xdg_surface = Some(xdg_surface);
    }

    fn maybe_commit_initial(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured || self.initial_committed {
            return;
        }
        let Some(_shm) = self.shm.as_ref() else {
            return;
        };
        self.initial_committed = true;
        self.commit_buffer(qh, 320, 240, false);
    }

    fn commit_buffer(&mut self, qh: &QueueHandle<Self>, width: u32, height: u32, resize: bool) {
        let shm = self.shm.as_ref().expect("wl_shm");
        let surface = self.surface.as_ref().expect("surface").clone();
        let xdg_surface = self.xdg_surface.as_ref().expect("xdg surface");
        let stride = width.checked_mul(4).expect("buffer stride");
        let length = stride.checked_mul(height).expect("buffer length");
        let file = create_shm_file(length as u64).expect("create benchmark shm file");
        file.set_len(length as u64)
            .expect("resize benchmark shm file");
        let pool = shm.create_pool(file.as_fd(), length as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        xdg_surface.set_window_geometry(0, 0, width as i32, height as i32);
        if let Some(presentation) = &self.presentation {
            presentation.feedback(
                &surface,
                qh,
                FeedbackData {
                    committed_at: Instant::now(),
                    resize,
                },
            );
        }
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width as i32, height as i32);
        surface.commit();
        self.backings.push(Backing {
            _file: file,
            _pool: pool,
            _buffer: buffer,
        });
    }

    fn commit_next_resize(&mut self, qh: &QueueHandle<Self>) {
        let step = self.resize_count as u32;
        self.commit_buffer(qh, 480 + step * 16, 320 + step * 12, true);
    }
}

fn create_shm_file(length: u64) -> std::io::Result<File> {
    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    let path = PathBuf::from(format!(
        "/dev/shm/nagi-benchmark-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.set_len(length)?;
    let _ = remove_file(path);
    Ok(file)
}

delegate_noop!(ClientState: ignore wl_compositor::WlCompositor);
delegate_noop!(ClientState: ignore wl_shm::WlShm);
delegate_noop!(ClientState: ignore wl_shm_pool::WlShmPool);
delegate_noop!(ClientState: ignore wl_buffer::WlBuffer);
delegate_noop!(ClientState: ignore wl_surface::WlSurface);
delegate_noop!(ClientState: ignore wp_presentation::WpPresentation);

impl Dispatch<wl_registry::WlRegistry, ()> for ClientState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_compositor" => {
                state.compositor = Some(registry.bind(name, 1, qh, ()));
                let compositor = state.compositor.as_ref().expect("compositor");
                state.surface = Some(compositor.create_surface(qh, ()));
                state.maybe_init_xdg(qh);
            }
            "wl_shm" => {
                state.shm = Some(registry.bind(name, 1, qh, ()));
                state.maybe_commit_initial(qh);
            }
            "xdg_wm_base" => {
                state.wm_base = Some(registry.bind(name, 1, qh, ()));
                state.maybe_init_xdg(qh);
            }
            "wp_presentation" => {
                state.presentation = Some(registry.bind(name, 1, qh, ()));
            }
            _ => {}
        }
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
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
            state.maybe_commit_initial(qh);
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
            state.running = false;
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, FeedbackData> for ClientState {
    fn event(
        state: &mut Self,
        _feedback: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        data: &FeedbackData,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                ..
            } => {
                let latency = data.committed_at.elapsed().as_micros();
                let presentation_timestamp_ns =
                    (((u128::from(tv_sec_hi) << 32) | u128::from(tv_sec_lo)) * 1_000_000_000)
                        + u128::from(tv_nsec);
                state
                    .presentation_timestamps
                    .push(presentation_timestamp_ns);
                if data.resize {
                    state.resize_latencies.push(latency);
                    state.resize_count += 1;
                    if state.resize_count >= 8 {
                        state.running = false;
                    } else {
                        state.commit_next_resize(qh);
                    }
                } else {
                    state.commit_next_resize(qh);
                }
            }
            wp_presentation_feedback::Event::Discarded => {
                eprintln!("nagi benchmark client: presentation feedback discarded");
                state.running = false;
            }
            _ => {}
        }
    }
}
