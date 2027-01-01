//! The client owns the workload clock. The compositor acknowledges each
//! boundary before the client can submit another request or destroy a window.
use super::{
    Builtin, Timing, client,
    runner::{Measurement, dispatch},
};
use crate::{
    Result, layout::FocusDirection, operation::Operation, protocol::ClientState, state::Nagi,
};
use serde_json::Value;
use smithay::reexports::calloop::{
    EventLoop,
    channel::{self, Event},
    timer::{TimeoutAction, Timer},
};
use std::{
    net::Shutdown,
    os::{fd::AsFd, unix::net::UnixStream},
    rc::Rc,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

enum Request {
    Begin,
    End,
    Scroll,
}

pub(super) struct Control {
    requests: channel::Sender<Request>,
    completed: mpsc::Receiver<()>,
}

impl Control {
    fn request(&self, request: Request) -> Result<()> {
        self.requests
            .send(request)
            .map_err(|_| "benchmark stopped")?;
        self.completed.recv()?;
        Ok(())
    }

    pub(super) fn begin(&self) -> Result<()> {
        self.request(Request::Begin)
    }
    pub(super) fn end(&self) -> Result<()> {
        self.request(Request::End)
    }
    pub(super) fn scroll(&self) -> Result<()> {
        self.request(Request::Scroll)
    }
}

// In standalone mode there is no server event loop to interrupt a blocked
// registry roundtrip, initial configure, callback or presentation wait.
pub(super) fn standalone(workload: Builtin, timing: Timing) -> Result<Value> {
    let connection = wayland_client::Connection::connect_to_env()?;
    let socket = UnixStream::from(connection.as_fd().try_clone_to_owned()?);
    with_timeout(socket, timing.timeout(), || {
        client::run(connection, workload, timing, None)
    })
}

fn with_timeout<T>(
    socket: UnixStream,
    timeout: Duration,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let (done, wait) = mpsc::channel::<()>();
    let watchdog = thread::spawn(move || {
        if matches!(
            wait.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Timeout)
        ) {
            let _ = socket.shutdown(Shutdown::Both);
            return true;
        }
        false
    });
    let result = run();
    drop(done);
    if watchdog.join().expect("benchmark watchdog") {
        return Err("benchmark client timed out".into());
    }
    result
}

pub(super) fn run(
    events: &mut EventLoop<Nagi>,
    state: &mut Nagi,
    workload: Builtin,
    timing: Timing,
    measurement: Rc<Measurement>,
) -> Result<Value> {
    let (server, socket) = UnixStream::pair()?;
    state
        .display_handle
        .insert_client(server, Arc::new(ClientState::default()))?;
    let connection = wayland_client::Connection::from_socket(socket.try_clone()?)?;
    let (requests, source) = channel::channel();
    let (ack, completed) = mpsc::channel();
    let mut direction = FocusDirection::Left;
    let token = events
        .handle()
        .insert_source(source, move |event, _, state| {
            match event {
                Event::Msg(Request::Begin) => measurement.begin(state),
                Event::Msg(Request::End) => measurement.finish(state),
                Event::Msg(Request::Scroll) => {
                    if !scroll(state, &mut direction) {
                        state.fail("scroll requires tiled columns wider than the output".into());
                        return;
                    }
                }
                Event::Closed => return state.loop_signal.stop(),
            }
            if ack.send(()).is_err() {
                state.fail("benchmark client disconnected".into());
            }
        })?;
    events
        .handle()
        .insert_source(Timer::from_duration(timing.timeout()), |_, _, state| {
            state.fail("benchmark client timed out".into());
            TimeoutAction::Drop
        })?;
    let worker = thread::spawn(move || {
        let control = Control {
            requests,
            completed,
        };
        client::run(connection, workload, timing, Some(&control)).map_err(|error| error.to_string())
    });
    let outcome = dispatch(events, state);
    // An interrupted worker may be waiting for either an acknowledgement or
    // a Wayland event. Release both waits before joining, including on error.
    events.handle().remove(token);
    let _ = socket.shutdown(Shutdown::Both);
    let report = worker.join().map_err(|_| "benchmark client panicked")?;
    outcome?;
    Ok(report?)
}

// Adjacent columns can both fit. Advance to the next viewport change, reversing
// at the workspace edge, using the same focus actions as keys and IPC.
fn scroll(state: &mut Nagi, direction: &mut FocusDirection) -> bool {
    let start = state.scene.layout.view_x();
    for _ in 0..2 {
        while state
            .execute_operation(&Operation::Focus(
                crate::operation::FocusTarget::Direction {
                    direction: *direction,
                    wrap: false,
                },
            ))
            .applied()
        {
            if state.scene.layout.view_x() != start {
                return true;
            }
        }
        *direction = if *direction == FocusDirection::Left {
            FocusDirection::Right
        } else {
            FocusDirection::Left
        };
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_interrupts_an_unanswered_wayland_roundtrip() {
        let (_server, socket) = UnixStream::pair().unwrap();
        let connection =
            wayland_client::Connection::from_socket(socket.try_clone().unwrap()).unwrap();
        let error =
            with_timeout(socket, Duration::ZERO, || Ok(connection.roundtrip()?)).unwrap_err();
        assert_eq!(error.to_string(), "benchmark client timed out");
    }
}
