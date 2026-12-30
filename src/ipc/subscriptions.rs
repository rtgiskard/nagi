use super::{Connection, Response};
use crate::{Result, state::Nagi};
use smithay::reexports::calloop::{
    Dispatcher, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    rc::Rc,
    time::Duration,
};

pub(super) fn follow(stream: UnixStream, json: bool) -> Result<()> {
    let mut socket = BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = socket
            .by_ref()
            .take((super::response::MAX_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Err("event stream disconnected".into());
        }
        if line.last() != Some(&b'\n') {
            return Err("incomplete or oversized event".into());
        }
        let value = super::response::decode(&line)?;
        if json {
            let mut out = io::stdout().lock();
            if let Err(err) = out.write_all(&line).and_then(|_| out.flush()) {
                if err.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(err.into());
            }
        } else {
            crate::cli::print_human(&value);
            println!();
        }
    }
}

// Leave admission slots for queries, actions and measurements.
const MAX_STREAMS: usize = 8;
type Events = LoopHandle<'static, Nagi>;

#[derive(Default)]
pub(crate) struct Subscriptions {
    readers: Vec<Reader>,
    joining: Vec<Rc<Connection>>,
    latest: Option<Rc<Vec<u8>>>,
    pending: Pending,
    ready: bool,
}

#[derive(Default, PartialEq, Eq)]
enum Pending {
    #[default]
    Clean,
    Drag,
    Immediate,
}

impl Pending {
    fn drag(&mut self) {
        if *self == Self::Clean {
            *self = Self::Drag;
        }
    }

    fn flush_drag(&mut self) {
        if *self == Self::Drag {
            *self = Self::Immediate;
        }
    }

    fn take_due(&mut self) -> bool {
        if *self != Self::Immediate {
            return false;
        }
        *self = Self::Clean;
        true
    }
}

struct Reader {
    client: Rc<Connection>,
    source: Dispatcher<'static, Generic<Rc<Connection>>, Nagi>,
    token: RegistrationToken,
    deadline: Option<RegistrationToken>,
    ready: bool,
    closed: bool,
    delivery: Delivery,
}

// Only a partial line pins an older snapshot. All other readers use the
// shared latest state, including readers that blocked before the first byte.
enum Delivery {
    Current,
    Latest,
    Partial(Rc<Vec<u8>>, usize),
}

impl Delivery {
    fn send(&mut self, socket: impl Write, latest: &Rc<Vec<u8>>) -> io::Result<bool> {
        let (bytes, offset) = match self {
            Self::Current => return Ok(true),
            Self::Latest => (latest, 0),
            Self::Partial(bytes, offset) => (&*bytes, *offset),
        };
        let n = super::response::write_some(socket, &bytes[offset..])?;
        if offset + n < bytes.len() {
            if let Self::Partial(_, sent) = self {
                *sent += n;
            } else if n != 0 {
                *self = Self::Partial(latest.clone(), n);
            }
            return Ok(false);
        }
        *self = if Rc::ptr_eq(bytes, latest) || bytes == latest {
            Self::Current
        } else {
            Self::Latest
        };
        Ok(true)
    }
}

impl Reader {
    fn flush(&mut self, events: &Events, latest: &Rc<Vec<u8>>) -> Result<()> {
        if !self.ready || matches!(self.delivery, Delivery::Current) {
            return Ok(());
        }
        if self.delivery.send(&self.client.stream, latest)?
            && let Some(timer) = self.deadline.take()
        {
            events.remove(timer);
        }
        self.ready = matches!(self.delivery, Delivery::Current);
        let next = if self.ready {
            Interest::READ
        } else {
            Interest::BOTH
        };
        if self.source.as_source_ref().interest.writable != next.writable {
            self.source.as_source_mut().interest = next;
            events.update(&self.token)?;
        }
        if !self.ready && self.deadline.is_none() {
            let token = self.token;
            self.deadline = Some(events.insert_source(
                Timer::from_duration(Duration::from_secs(2)),
                move |_, _, state| {
                    let subs = &mut state.subscriptions;
                    if let Some(reader) = subs.readers.iter_mut().find(|r| r.token == token) {
                        reader.deadline = None;
                        reader.closed = true;
                        subs.ready = true;
                    }
                    TimeoutAction::Drop
                },
            )?);
        }
        Ok(())
    }
}

impl Subscriptions {
    pub(crate) fn changed(&mut self) {
        if !self.readers.is_empty() {
            self.pending = Pending::Immediate;
        }
    }

    // Every interactive placement requests a redraw. Sample its latest
    // geometry at that tick, not on each pointer report or resize commit.
    pub(crate) fn drag_changed(&mut self) {
        if !self.readers.is_empty() {
            self.pending.drag();
        }
    }

    pub(crate) fn flush_drag(&mut self) {
        self.pending.flush_drag();
    }

    pub(super) fn subscribe(&mut self, client: &Rc<Connection>) -> bool {
        if self.readers.len() + self.joining.len() >= MAX_STREAMS {
            return false;
        }
        // The request reader still owns this fd until its callback returns.
        self.joining.push(client.clone());
        self.ready = true;
        true
    }
}

impl Reader {
    fn new(events: &Events, client: Rc<Connection>) -> Result<Self> {
        let source = Dispatcher::new(
            Generic::new(client.clone(), Interest::READ, Mode::Level),
            |event, client, state: &mut Nagi| {
                let subs = &mut state.subscriptions;
                let reader = subs
                    .readers
                    .iter_mut()
                    .find(|r| Rc::ptr_eq(&r.client, client))
                    .unwrap();
                reader.closed |= event.readable || event.error;
                reader.ready = event.writable;
                subs.ready = true;
                Ok(PostAction::Continue)
            },
        );
        let token = events.register_dispatcher(source.clone())?;
        Ok(Self {
            client,
            source,
            token,
            deadline: None,
            ready: true,
            closed: false,
            delivery: Delivery::Latest,
        })
    }
}

impl Nagi {
    pub(crate) fn publish_desktop(&mut self) {
        let subs = &mut self.subscriptions;
        if !subs.ready && subs.pending != Pending::Immediate {
            return;
        }
        subs.ready = false;
        // A new reader must see the current position, even between frames.
        if !subs.joining.is_empty() {
            subs.flush_drag();
        }
        for client in subs.joining.drain(..) {
            match Reader::new(&self.events, client) {
                Ok(reader) => subs.readers.push(reader),
                Err(e) => eprintln!("nagi: IPC: {e}"),
            }
        }
        if subs.readers.is_empty() {
            return;
        }
        if subs.pending.take_due() || subs.latest.is_none() {
            let bytes = Response::line(self.desktop_snapshot()).bytes;
            let subs = &mut self.subscriptions;
            if subs.latest.as_deref() != Some(&bytes) {
                subs.latest = Some(Rc::new(bytes));
                for reader in &mut subs.readers {
                    if matches!(reader.delivery, Delivery::Current) {
                        reader.delivery = Delivery::Latest;
                    }
                }
            }
        }
        let subs = &mut self.subscriptions;
        let latest = subs.latest.as_ref().unwrap();
        subs.readers.retain_mut(|reader| {
            if !reader.closed && reader.flush(&self.events, latest).is_ok() {
                return true;
            }
            self.events.remove(reader.token);
            if let Some(timer) = reader.deadline.take() {
                self.events.remove(timer);
            }
            false
        });
        if subs.readers.is_empty() {
            subs.latest = None;
            subs.pending = Pending::Clean;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_updates_survive_unrelated_wakeups_and_never_delay_a_due_snapshot() {
        let mut pending = Pending::default();
        for _ in 0..3 {
            pending.drag();
            assert!(!pending.take_due());
        }
        pending.flush_drag();
        pending.drag();
        assert!(pending.take_due());
        pending.flush_drag();
        assert!(!pending.take_due());

        pending.drag();
        pending.flush_drag();
        assert!(pending.take_due());
        assert!(!pending.take_due());
    }

    #[test]
    fn partial_snapshot_is_completed_before_skipping_stale_updates() {
        let line = |id| Rc::new(Response::line(serde_json::json!({"windows":[{"id":id}]})).bytes);
        let (first, skipped, last) = (line(1), line(2), line(3));
        let mut delivery = Delivery::Latest;
        let mut output = vec![0; 5];
        assert!(!delivery.send(&mut output[..3], &first).unwrap());
        assert!(!delivery.send(&mut output[3..], &skipped).unwrap());
        assert!(delivery.send(&mut output, &last).unwrap());
        assert!(delivery.send(&mut output, &last).unwrap());
        assert_eq!(output, [first.as_slice(), last.as_slice()].concat());
    }
}
