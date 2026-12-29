use crate::Result;
use serde_json::{Value, json};
use smithay::reexports::calloop::PostAction;
use std::io::{self, Read, Write};

pub(super) const MAX_BYTES: usize = 1024 * 1024;
const TOO_LARGE: &str = "IPC response exceeds 1 MiB";

// Limit encoded bytes, including JSON escapes. No part of the snapshot can
// reach the socket until we know whether to send it or the error instead.
struct Buffer(Vec<u8>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.0.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let len = self.0.len() + bytes.len();
        if len > self.0.capacity() {
            self.0.reserve_exact(len.next_power_of_two() - self.0.len());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) struct Response {
    pub(super) bytes: Vec<u8>,
    sent: usize,
}

impl Response {
    pub(super) fn new(value: Value) -> Self {
        let mut buffer = Buffer(Vec::with_capacity(128));
        // A JSON Value is serializable; only the bounded writer can fail.
        if serde_json::to_writer(&mut buffer, &value).is_err() {
            buffer.0.clear();
            serde_json::to_writer(&mut buffer, &json!({"error": TOO_LARGE}))
                .expect("size error fits in an IPC response");
        }
        Self {
            bytes: buffer.0,
            sent: 0,
        }
    }

    pub(super) fn line(value: Value) -> Self {
        let mut response = Self::new(value);
        response.bytes.reserve_exact(1);
        response.bytes.push(b'\n');
        response
    }

    // One nonblocking write per readiness event, retaining only the offset.
    pub(super) fn send(&mut self, socket: impl Write) -> PostAction {
        let Ok(n) = write_some(socket, &self.bytes[self.sent..]) else {
            return PostAction::Remove;
        };
        self.sent += n;
        if self.sent == self.bytes.len() {
            PostAction::Remove
        } else {
            PostAction::Continue
        }
    }
}

pub(super) fn write_some(mut socket: impl Write, bytes: &[u8]) -> io::Result<usize> {
    match socket.write(bytes) {
        Ok(0) => Err(io::ErrorKind::WriteZero.into()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(0)
        }
        result => result,
    }
}

pub(super) fn read(mut stream: impl Read) -> Result<Value> {
    let mut bytes = Vec::new();
    stream
        .by_ref()
        .take(MAX_BYTES as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() == MAX_BYTES && stream.read(&mut [0])? != 0 {
        return Err(TOO_LARGE.into());
    }
    decode(&bytes)
}

pub(super) fn decode(bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes)?;
    if let Some(error) = value["error"].as_str() {
        return Err(error.into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_limit_snapshot_survives_short_writes() {
        let title = "x".repeat(MAX_BYTES - r#"{"windows":[{"title":""}]}"#.len());
        let mut response = Response::new(json!({"windows": [{"title": title}]}));
        let mut bytes = vec![0; MAX_BYTES];
        let mut chunks = bytes.chunks_mut(4096);
        let last = chunks.next_back().unwrap();
        for chunk in chunks {
            assert_eq!(response.send(chunk), PostAction::Continue);
        }
        assert_eq!(response.send(last), PostAction::Remove);
        assert_eq!(read(&bytes[..]).unwrap()["windows"][0]["title"], title);

        // Even a valid JSON prefix must not conceal an oversized reply.
        bytes.push(b' ');
        assert_eq!(read(&bytes[..]).unwrap_err().to_string(), TOO_LARGE);
    }

    #[test]
    fn oversize_after_escaping_returns_only_an_error() {
        let title = "\n".repeat(MAX_BYTES / 2);
        let mut response = Response::new(json!({"focused_window": {"title": title}}));
        let mut bytes = Vec::new();
        assert_eq!(response.send(&mut bytes), PostAction::Remove);
        assert_eq!(read(&bytes[..]).unwrap_err().to_string(), TOO_LARGE);
    }
}
