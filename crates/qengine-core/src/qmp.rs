//! A minimal synchronous QMP client over a session's private unix socket.
//!
//! QEMU sends one JSON object per line. Events can arrive between a command and
//! its reply, so replies are read until a line with `return` or `error`, and the
//! events seen on the way are kept for the caller.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub struct Qmp {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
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
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|e| {
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) {
                Error::timeout("qmp_timeout", "QMP did not answer in time")
            } else {
                transport(format!("reading QMP: {e}"))
            }
        })?;
        if n == 0 {
            return Err(transport("QMP closed the connection"));
        }
        serde_json::from_str(&line).map_err(|e| transport(format!("QMP sent invalid JSON ({e}): {line}")))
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
        loop {
            let v = self.read_line()?;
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
