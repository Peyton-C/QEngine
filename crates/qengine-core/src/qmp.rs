//! A minimal synchronous QMP client over a session's private unix socket.
//!
//! QEMU sends one JSON object per line. Events can arrive between a command and
//! its reply, so replies are read until a line with `return` or `error`, and the
//! events seen on the way are kept for the caller. A read that times out keeps
//! whatever part of a line it got, so a caller can poll for events.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub struct Qmp {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    /// Bytes of a line not yet complete when a read timed out.
    pending: Vec<u8>,
    timeout: Duration,
    pub greeting: Value,
    pub events: Vec<Value>,
}

fn transport(msg: impl Into<String>) -> Error {
    Error::transport("qmp_unavailable", msg)
}

impl Qmp {
    pub fn connect(path: &Path, timeout: Duration) -> Result<Qmp> {
        let stream = UnixStream::connect(path).map_err(|e| transport(format!("QMP at {}: {e}", path.display())))?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        let reader = BufReader::new(stream.try_clone().map_err(|e| transport(e.to_string()))?);
        let mut q = Qmp {
            writer: stream,
            reader,
            pending: Vec::new(),
            timeout,
            greeting: Value::Null,
            events: Vec::new(),
        };
        q.greeting = q.read_line()?;
        if q.greeting.get("QMP").is_none() {
            return Err(transport(format!("unexpected QMP greeting: {}", q.greeting)));
        }
        q.execute("qmp_capabilities", None)?;
        Ok(q)
    }

    fn read_line(&mut self) -> Result<Value> {
        let n = self.reader.read_until(b'\n', &mut self.pending).map_err(|e| {
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                Error::timeout("qmp_timeout", "QMP did not answer in time")
            } else {
                transport(format!("reading QMP: {e}"))
            }
        })?;
        if n == 0 || !self.pending.ends_with(b"\n") {
            return Err(transport("QMP closed the connection"));
        }
        let line = std::mem::take(&mut self.pending);
        serde_json::from_slice(&line).map_err(|e| {
            transport(format!(
                "QMP sent invalid JSON ({e}): {}",
                String::from_utf8_lossy(&line)
            ))
        })
    }

    /// The next event, waiting up to `wait` for one. Events that arrived during a
    /// command come first.
    pub fn next_event(&mut self, wait: Duration) -> Result<Option<Value>> {
        if !self.events.is_empty() {
            return Ok(Some(self.events.remove(0)));
        }
        self.reader
            .get_ref()
            .set_read_timeout(Some(wait.max(Duration::from_millis(1))))
            .ok();
        let got = self.read_line();
        self.reader.get_ref().set_read_timeout(Some(self.timeout)).ok();
        match got {
            Ok(v) if v.get("event").is_some() => Ok(Some(v)),
            Ok(_) => Ok(None),
            Err(e) if e.code == "qmp_timeout" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Run a command. A QMP error reply is a guest-side failure, not transport.
    pub fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let mut msg = json!({ "execute": command });
        if let Some(a) = arguments {
            msg["arguments"] = a;
        }
        let mut text = msg.to_string();
        text.push('\n');
        self.writer
            .write_all(text.as_bytes())
            .map_err(|e| transport(format!("writing QMP: {e}")))?;
        // One deadline for the reply, however many events or partial lines
        // arrive before it.
        let deadline = std::time::Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::timeout("qmp_timeout", "QMP did not answer in time"));
            }
            self.reader.get_ref().set_read_timeout(Some(left)).ok();
            let v = self.read_line()?;
            if self.events.len() > 1024 {
                self.events.remove(0);
            }
            if let Some(r) = v.get("return") {
                return Ok(r.clone());
            }
            if let Some(e) = v.get("error") {
                return Err(Error::new(
                    crate::Status::GuestFailure,
                    "qmp_error",
                    format!(
                        "QMP {command}: {}",
                        e.get("desc").and_then(Value::as_str).unwrap_or("error")
                    ),
                )
                .with_details(e.clone()));
            }
            if v.get("event").is_some() {
                self.events.push(v);
            }
        }
    }
}
