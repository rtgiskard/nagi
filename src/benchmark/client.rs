use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions, remove_file},
    os::fd::AsFd,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::ObjectId,
    delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool,
        wl_surface,
    },
};
use wayland_protocols::{
    wp::presentation_time::client::{wp_presentation, wp_presentation_feedback},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

const INITIAL_SIZE: (i32, i32) = (320, 240);
const UPDATES: usize = 24;
const WINDOW_SIZE: (i32, i32) = (640, 240);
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
    let create_window = || {
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, AtomicBool::new(false));
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title(format!("Nagi {} benchmark", workload.name()));
        surface.commit();
        (surface, xdg_surface, toplevel)
    };
    let mut state = ClientState::default();
    let count = if let super::Builtin::Windows(count) = workload {
        // wl_surface.enter/leave are only sent for bound outputs.
        let outputs = globals.contents().with_list(|list| {
            list.iter()
                .filter(|global| global.interface == wl_output::WlOutput::interface().name)
                .map(|global| {
                    let output =
                        globals
                            .registry()
                            .bind(global.name, global.version.min(3), &qh, ());
                    (global.name, output)
                })
                .collect::<HashMap<_, _>>()
        });
        if outputs.is_empty() {
            return Err("windows benchmark requires a wl_output".into());
        }
        state.outputs = Some(outputs);
        count
    } else {
        1
    };
    let backgrounds: Vec<_> = (1..count).map(|_| create_window()).collect();
    let (surface, xdg_surface, _toplevel) = create_window();
    while state.configured < count {
        queue.blocking_dispatch(&mut state)?;
        if let Some(error) = state.error {
            return Err(error.into());
        }
    }

    // All frames read the same zero-filled pixels; the client never writes to the pool.
    let (initial, updates) = match workload {
        super::Builtin::Resize => (INITIAL_SIZE, RESIZES.as_slice()),
        super::Builtin::Callbacks => (INITIAL_SIZE, &[][..]),
        super::Builtin::Windows(_) => (WINDOW_SIZE, &[WINDOW_SIZE; UPDATES][..]),
    };
    let sizes = std::iter::once(initial).chain(updates.iter().copied());
    let length = sizes.clone().map(|(w, h)| w * h * 4).max().unwrap();
    let file = create_shm_file(length as u64)?;
    let pool = shm.create_pool(file.as_fd(), length, &qh, ());
    drop(file);
    let format = if matches!(workload, super::Builtin::Windows(_)) {
        wl_shm::Format::Xrgb8888
    } else {
        wl_shm::Format::Argb8888
    };
    let make_buffer =
        |(width, height)| pool.create_buffer(0, width, height, width * 4, format, &qh, ());
    for (background, _, _) in &backgrounds {
        let buffer = make_buffer(initial);
        background.attach(Some(&buffer), 0, 0);
        background.damage(0, 0, initial.0, initial.1);
        background.commit();
    }
    let mut latencies = [0; UPDATES];
    let mut timestamps = [0; UPDATES + 1];
    for (index, (width, height)) in sizes.enumerate() {
        let buffer = make_buffer((width, height));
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
        } else if matches!(workload, super::Builtin::Windows(_)) {
            // The initial presentation can precede the first surface enters.
            state.begin_updates(|state| queue.roundtrip(state).map_err(Into::into))?;
        }
    }
    pool.destroy();
    if matches!(workload, super::Builtin::Callbacks) {
        // Start after presentation so the initial buffer cannot satisfy a sample.
        let start = Instant::now();
        for _ in 0..UPDATES {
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
            "NAGI_CLIENT_BENCHMARK callbacks count={UPDATES} elapsed_us={}",
            start.elapsed().as_micros()
        );
        return Ok(());
    }
    if let super::Builtin::Windows(total) = workload {
        state.sync_outputs(|state| queue.roundtrip(state).map_err(Into::into))?;
        println!(
            "NAGI_CLIENT_BENCHMARK windows total={total} on_output={} membership_changed={}",
            state.on_output(),
            state.membership_changed
        );
    }
    let count = updates.len();
    let latencies = &mut latencies[..count];
    latencies.sort_unstable();
    println!(
        "NAGI_CLIENT_BENCHMARK {}_presented count={count} min_us={} p50_us={} max_us={}",
        workload.name(),
        latencies[0],
        latencies[(count - 1) / 2],
        latencies[count - 1],
    );
    println!(
        "NAGI_CLIENT_BENCHMARK presentation_timestamp_ns count={} first={} last={}",
        count + 1,
        timestamps[0],
        timestamps[count],
    );
    Ok(())
}

#[derive(Default)]
struct ClientState {
    configured: u16,
    outputs: Option<HashMap<u32, wl_output::WlOutput>>,
    output_bind_pending: bool,
    memberships: HashSet<(ObjectId, ObjectId)>,
    membership_changed: bool,
    frame_done: bool,
    presented: Option<(u128, u128)>,
    error: Option<&'static str>,
}

impl ClientState {
    fn begin_updates(
        &mut self,
        roundtrip: impl FnMut(&mut Self) -> crate::Result<usize>,
    ) -> crate::Result<()> {
        self.sync_outputs(roundtrip)?;
        self.membership_changed = false;
        Ok(())
    }

    fn sync_outputs(
        &mut self,
        mut roundtrip: impl FnMut(&mut Self) -> crate::Result<usize>,
    ) -> crate::Result<()> {
        // Drain enters/leaves after presentation, including any new output
        // bindings requested while processing the barrier itself.
        loop {
            self.output_bind_pending = false;
            roundtrip(self)?;
            if let Some(error) = self.error {
                return Err(error.into());
            }
            if !self.output_bind_pending {
                return Ok(());
            }
        }
    }

    fn on_output(&self) -> usize {
        self.memberships
            .iter()
            .map(|(surface, _)| surface)
            .collect::<HashSet<_>>()
            .len()
    }

    fn membership(&mut self, surface: ObjectId, output: ObjectId, entered: bool) {
        self.membership_changed |= if entered {
            self.memberships.insert((surface, output))
        } else {
            self.memberships.remove(&(surface, output))
        };
    }

    fn remove_output(&mut self, id: ObjectId) {
        let before = self.memberships.len();
        self.memberships.retain(|(_, output)| *output != id);
        self.membership_changed |= self.memberships.len() != before;
    }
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
delegate_noop!(ClientState: ignore wl_output::WlOutput);
delegate_noop!(ClientState: ignore wp_presentation::WpPresentation);

impl Dispatch<wl_surface::WlSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        surface: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_surface::Event::Enter { output } => {
                state.membership(surface.id(), output.id(), true);
            }
            wl_surface::Event::Leave { output } => {
                state.membership(surface.id(), output.id(), false);
            }
            _ => {}
        }
    }
}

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
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let Some(outputs) = &mut state.outputs else {
            return;
        };
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                outputs.insert(name, registry.bind(name, version.min(3), qh, ()));
                state.output_bind_pending = true;
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(output) = outputs.remove(&name) {
                    state.remove_output(output.id());
                    if output.version() >= 3 {
                        output.release();
                    }
                }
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

impl Dispatch<xdg_surface::XdgSurface, AtomicBool> for ClientState {
    fn event(
        state: &mut Self,
        xdg_surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        configured: &AtomicBool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            // A second configure for one window cannot authorize another's first buffer.
            if !configured.swap(true, Ordering::Relaxed) {
                state.configured += 1;
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_count_includes_enters_from_binds_during_final_sync() {
        let mut state = ClientState {
            output_bind_pending: true,
            ..ClientState::default()
        };
        let mut syncs = 0;
        state
            .sync_outputs(|state| {
                syncs += 1;
                match syncs {
                    1 => state.output_bind_pending = true,
                    2 => state.membership(ObjectId::null(), ObjectId::null(), true),
                    _ => panic!("unexpected sync without a new bind"),
                }
                Ok(1)
            })
            .unwrap();
        assert_eq!(state.on_output(), 1);
        assert!(state.membership_changed);
    }

    #[test]
    fn returning_to_the_initial_membership_does_not_erase_disruption() {
        let mut state = ClientState::default();
        let enter =
            |state: &mut ClientState| state.membership(ObjectId::null(), ObjectId::null(), true);
        state
            .begin_updates(|state| {
                enter(state);
                Ok(1)
            })
            .unwrap();
        assert_eq!(state.on_output(), 1);
        enter(&mut state);
        assert!(!state.membership_changed);
        state.membership(ObjectId::null(), ObjectId::null(), false);
        assert!(state.membership_changed);
        enter(&mut state);
        assert_eq!(state.on_output(), 1);
        assert!(state.membership_changed);
        state.membership_changed = false;
        state.remove_output(ObjectId::null());
        assert!(state.membership_changed);
        assert_eq!(state.on_output(), 0);
    }
}
