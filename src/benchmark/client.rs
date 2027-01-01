use std::{
    collections::{HashMap, HashSet},
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use smithay::reexports::rustix::fs::{MemfdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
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

use super::{Builtin, Control, Timing};
use crate::{Result, stats::Samples};
use serde_json::{Value, json};

const INITIAL_SIZE: (i32, i32) = (320, 240);
const PATCH: (i32, i32, i32, i32) = (304, 104, 32, 32);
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

struct Window {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
}

impl Drop for Window {
    fn drop(&mut self) {
        self.toplevel.destroy();
        self.xdg.destroy();
        self.surface.destroy();
    }
}

struct Client {
    queue: EventQueue<ClientState>,
    qh: QueueHandle<ClientState>,
    state: ClientState,
    compositor: wl_compositor::WlCompositor,
    shell: xdg_wm_base::XdgWmBase,
    presentation: wp_presentation::WpPresentation,
    title: String,
}

impl Client {
    fn create(&self) -> Window {
        let surface = self.compositor.create_surface(&self.qh, ());
        let xdg = self
            .shell
            .get_xdg_surface(&surface, &self.qh, AtomicBool::new(false));
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_title(self.title.clone());
        surface.commit();
        Window {
            surface,
            xdg,
            toplevel,
        }
    }

    fn sync(&mut self) -> Result<()> {
        self.state
            .sync_outputs(|state| self.queue.roundtrip(state).map_err(Into::into))
    }

    fn dispatch(&mut self) -> Result<()> {
        self.queue.blocking_dispatch(&mut self.state)?;
        self.state.check()
    }

    fn configured(&mut self, count: u16) -> Result<()> {
        while self.state.configured < count {
            self.dispatch()?;
        }
        self.state.configured = 0;
        Ok(())
    }

    fn present(
        &mut self,
        window: &Window,
        buffer: &wl_buffer::WlBuffer,
        damage: (i32, i32, i32, i32),
    ) -> Result<u64> {
        self.presentation.feedback(&window.surface, &self.qh, ());
        window.surface.attach(Some(buffer), 0, 0);
        window
            .surface
            .damage(damage.0, damage.1, damage.2, damage.3);
        window.surface.commit();
        loop {
            self.dispatch()?;
            if let Some(timestamp) = self.state.presented.take() {
                return Ok(timestamp);
            }
        }
    }

    fn callback(&mut self, window: &Window) -> Result<()> {
        window.surface.frame(&self.qh, ());
        window.surface.commit();
        while !std::mem::take(&mut self.state.frame_done) {
            self.dispatch()?;
        }
        Ok(())
    }
}

// Both images are immutable. Full and partial damage change the same pixels,
// so they differ only in what the client asks the compositor to repaint.
fn buffers(
    workload: Builtin,
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<ClientState>,
) -> Result<wl_shm_pool::WlShmPool> {
    let length = match workload {
        Builtin::Resize => RESIZES.iter().map(|(w, h)| w * h * 4).max().unwrap(),
        Builtin::Callbacks => INITIAL_SIZE.0 * INITIAL_SIZE.1 * 4,
        Builtin::Map | Builtin::Scroll => WINDOW_SIZE.0 * WINDOW_SIZE.1 * 4,
        Builtin::Windows(_) | Builtin::Damage => WINDOW_SIZE.0 * WINDOW_SIZE.1 * 8,
    };
    let file = File::from(memfd_create("nagi-benchmark", MemfdFlags::CLOEXEC)?);
    file.set_len(length as u64)?;
    if matches!(workload, Builtin::Windows(_) | Builtin::Damage) {
        let (x, y, _, h) = PATCH;
        for row in y..y + h {
            let offset = length / 2 + (row * WINDOW_SIZE.0 + x) * 4;
            file.write_all_at(&[255; PATCH.2 as usize * 4], offset as u64)?;
        }
    }
    Ok(shm.create_pool(file.as_fd(), length, qh, ()))
}

enum Updates {
    Resize {
        window: Window,
        buffers: Box<[wl_buffer::WlBuffer; RESIZES.len()]>,
        index: usize,
    },
    Paint {
        window: Window,
        buffers: [wl_buffer::WlBuffer; 2],
        damage: (i32, i32, i32, i32),
    },
    Callbacks(Window),
    Map {
        buffer: wl_buffer::WlBuffer,
        previous: Option<Window>,
    },
}

impl Updates {
    fn clear_previous(&mut self, client: &mut Client) -> Result<()> {
        if let Self::Map { previous, .. } = self
            && let Some(window) = previous.take()
        {
            drop(window);
            client.sync()?;
        }
        Ok(())
    }

    fn step(&mut self, client: &mut Client) -> Result<Option<u64>> {
        let stamp = match self {
            Self::Resize {
                window,
                buffers,
                index,
            } => {
                let (w, h) = RESIZES[*index];
                window.xdg.set_window_geometry(0, 0, w, h);
                let stamp = client.present(window, &buffers[*index], (0, 0, w, h))?;
                *index = (*index + 1) % buffers.len();
                stamp
            }
            Self::Paint {
                window,
                buffers,
                damage,
            } => {
                let stamp = client.present(window, &buffers[0], *damage)?;
                buffers.swap(0, 1);
                stamp
            }
            Self::Callbacks(window) => {
                client.callback(window)?;
                return Ok(None);
            }
            Self::Map { buffer, previous } => {
                let window = client.create();
                client.configured(1)?;
                let stamp =
                    client.present(&window, buffer, (0, 0, WINDOW_SIZE.0, WINDOW_SIZE.1))?;
                *previous = Some(window);
                stamp
            }
        };
        Ok(Some(stamp))
    }
}

pub(super) fn run(
    connection: Connection,
    workload: Builtin,
    timing: Timing,
    control: Option<&Control>,
) -> Result<Value> {
    let (globals, queue) = registry_queue_init::<ClientState>(&connection)?;
    let qh = queue.handle();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ())?;
    let mut client = Client {
        queue,
        state: ClientState::default(),
        compositor: globals.bind(&qh, 1..=1, ())?,
        shell: globals.bind(&qh, 1..=1, ())?,
        presentation: globals.bind(&qh, 1..=1, ())?,
        title: format!("nagi {} benchmark", workload.name()),
        qh,
    };
    let count = match workload {
        Builtin::Windows(count) => {
            let outputs = globals.contents().with_list(|list| {
                list.iter()
                    .filter(|g| g.interface == wl_output::WlOutput::interface().name)
                    .map(|g| {
                        (
                            g.name,
                            globals
                                .registry()
                                .bind(g.name, g.version.min(3), &client.qh, ()),
                        )
                    })
                    .collect::<HashMap<_, _>>()
            });
            if outputs.is_empty() {
                return Err("windows benchmark requires a wl_output".into());
            }
            client.state.outputs = Some(outputs);
            count
        }
        Builtin::Scroll => 16,
        _ => 1,
    };
    let qh = client.queue.handle();
    let pool = buffers(workload, &shm, &qh)?;
    let make_buffer =
        |(w, h), offset| pool.create_buffer(offset, w, h, w * 4, wl_shm::Format::Xrgb8888, &qh, ());
    let size = if matches!(workload, Builtin::Callbacks | Builtin::Resize) {
        INITIAL_SIZE
    } else {
        WINDOW_SIZE
    };
    let initial = make_buffer(size, 0);
    if workload == Builtin::Map {
        pool.destroy();
        client.sync()?;
        return measure(
            &mut client,
            Updates::Map {
                buffer: initial,
                previous: None,
            },
            timing,
            control,
        );
    }
    let backgrounds: Vec<_> = (1..count)
        .map(|_| (client.create(), make_buffer(size, 0)))
        .collect();
    let front = client.create();
    client.configured(count)?;
    for (window, buffer) in &backgrounds {
        window.surface.attach(Some(buffer), 0, 0);
        window.surface.damage(0, 0, size.0, size.1);
        window.surface.commit();
    }
    let full = (0, 0, size.0, size.1);
    client.present(&front, &initial, full)?;
    let updates = match workload {
        Builtin::Resize => Updates::Resize {
            window: front,
            buffers: Box::new(RESIZES.map(|size| make_buffer(size, 0))),
            index: 0,
        },
        Builtin::Damage | Builtin::Windows(_) => Updates::Paint {
            window: front,
            buffers: [make_buffer(size, size.0 * size.1 * 4), initial],
            damage: if workload == Builtin::Damage {
                PATCH
            } else {
                full
            },
        },
        Builtin::Callbacks => Updates::Callbacks(front),
        Builtin::Scroll => {
            pool.destroy();
            return scroll(
                &mut client,
                control.ok_or("scroll requires a nested compositor")?,
                timing,
            );
        }
        Builtin::Map => unreachable!(),
    };
    pool.destroy();
    client.sync()?;
    let report = measure(&mut client, updates, timing, control)?;
    // Large batches flush destroy requests before disconnect. Drain replies
    // after measuring membership, while the client can still receive them.
    if !backgrounds.is_empty() {
        drop(backgrounds);
        client.sync()?;
    }
    Ok(report)
}

fn measure(
    client: &mut Client,
    mut updates: Updates,
    timing: Timing,
    control: Option<&Control>,
) -> Result<Value> {
    let warmup = Instant::now();
    while warmup.elapsed() < timing.warmup {
        updates.step(client)?;
        updates.clear_previous(client)?;
    }
    if client.state.outputs.is_some() {
        client
            .state
            .begin_updates(|state| client.queue.roundtrip(state).map_err(Into::into))?;
    }
    let mut latency = Samples::default();
    let mut interval = Samples::default();
    let mut previous = None;
    let mut first = None;
    let mut last = None;
    let mut operations = 0u64;
    if let Some(control) = control {
        control.begin()?;
    }
    let start = Instant::now();
    let elapsed = loop {
        // The server interval includes teardown; time individual maps only
        // once the preceding window has gone through the server.
        updates.clear_previous(client)?;
        let at = Instant::now();
        let timestamp = updates.step(client)?;
        let now = Instant::now();
        operations += 1;
        latency.record(now - at);
        if let Some(previous) = previous.replace(now) {
            interval.record(now - previous);
        }
        if let Some(stamp) = timestamp {
            first.get_or_insert(stamp);
            last = Some(stamp);
        }
        let elapsed = now - start;
        if elapsed >= timing.duration {
            break elapsed;
        }
    };
    if let Some(control) = control {
        control.end()?;
    }
    let mut report = json!({
        "duration_ms": elapsed.as_micros() as f64 / 1000.,
        "operations": operations,
        "latency_us": latency.report(),
        "interval_us": interval.report(),
    });
    if first.is_some() {
        report["first_presented_ns"] = json!(first);
        report["last_presented_ns"] = json!(last);
    }
    if client.state.outputs.is_some() {
        client.sync()?;
        report["on_output"] = json!(client.state.on_output());
        report["membership_changed"] = json!(client.state.membership_changed);
    }
    Ok(report)
}

const SCROLL_PERIOD: Duration = Duration::from_millis(200);

// Advance on the original time grid. Missed slots are not replayed in bursts.
fn next_scroll(elapsed: Duration) -> Duration {
    SCROLL_PERIOD * ((elapsed.as_nanos() / SCROLL_PERIOD.as_nanos()) as u32 + 1)
}

fn scroll(client: &mut Client, control: &Control, timing: Timing) -> Result<Value> {
    let mut phase = |duration: Duration| -> Result<(u64, Duration)> {
        let start = Instant::now();
        let mut operations = 0;
        while start.elapsed() < duration {
            control.scroll()?;
            operations += 1;
            // Drain configure and ping events. A roundtrip is not a frame fence.
            client.sync()?;
            let due = next_scroll(start.elapsed()).min(duration);
            std::thread::sleep(due.saturating_sub(start.elapsed()));
        }
        Ok((operations, start.elapsed()))
    };
    if !timing.warmup.is_zero() {
        // Don't issue the first measured input right after a partial warmup slot.
        let slots = timing
            .warmup
            .as_millis()
            .div_ceil(SCROLL_PERIOD.as_millis());
        phase(SCROLL_PERIOD * slots as u32)?;
    }
    control.begin()?;
    let (operations, elapsed) = phase(timing.duration)?;
    control.end()?;
    Ok(json!({"operations":operations, "duration_ms":elapsed.as_micros() as f64 / 1000.}))
}

#[derive(Default)]
struct ClientState {
    configured: u16,
    outputs: Option<HashMap<u32, wl_output::WlOutput>>,
    output_bind_pending: bool,
    memberships: HashSet<(ObjectId, ObjectId)>,
    membership_changed: bool,
    frame_done: bool,
    presented: Option<u64>,
    error: Option<&'static str>,
}

impl ClientState {
    fn check(&self) -> Result<()> {
        match self.error {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    }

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
            self.check()?;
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

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, ()> for ClientState {
    fn event(
        state: &mut Self,
        _feedback: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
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
                let seconds = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                state.presented = Some(seconds * 1_000_000_000 + u64::from(tv_nsec));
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
    fn delayed_scroll_stays_on_the_time_grid_without_replaying_missed_steps() {
        let ms = Duration::from_millis;
        assert_eq!(next_scroll(ms(35)), ms(200));
        assert_eq!(next_scroll(ms(227)), ms(400));
        assert_eq!(next_scroll(ms(840)), ms(1000));
    }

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
