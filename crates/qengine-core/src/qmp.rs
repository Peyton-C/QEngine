//! A minimal synchronous QMP client over a session's private unix socket.
//!
//! QEMU sends one JSON object per line. Events can arrive between a command and
//! its reply, so replies are read until a line with `return` or `error`, and the
//! events seen on the way are kept for the caller. A read that times out keeps
//! whatever part of a line it got, so a caller can poll for events.

use crate::error::{Error, Result};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

pub struct Qmp {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    /// Bytes of a line not yet complete when a read timed out.
    pending: Vec<u8>,
    timeout: Duration,
    /// A command timed out, so its late reply may still arrive and would be
    /// taken for the next one's.
    lost: bool,
    pub greeting: Value,
    pub events: Vec<Value>,
}

/// The process behind the other end of a unix socket.
#[cfg(target_os = "linux")]
fn peer_of(s: &UnixStream) -> Option<i32> {
    // SAFETY: a ucred is plain numbers, and its length is passed along.
    unsafe {
        let mut c: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let p = (&mut c as *mut libc::ucred).cast();
        (libc::getsockopt(s.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, p, &mut len) == 0 && c.pid > 0)
            .then_some(c.pid)
    }
}

#[cfg(target_os = "macos")]
fn peer_of(s: &UnixStream) -> Option<i32> {
    // SAFETY: a pid_t, and its length is passed along.
    unsafe {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        let p = (&mut pid as *mut libc::pid_t).cast();
        (libc::getsockopt(s.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID, p, &mut len) == 0 && pid > 0)
            .then_some(pid)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_of(_: &UnixStream) -> Option<i32> {
    None
}

fn transport(msg: impl Into<String>) -> Error {
    Error::transport("qmp_unavailable", msg)
}

/// Connect without ever blocking past the deadline. QEMU listens for QMP with
/// a backlog of one and serves one client at a time, so on Linux a third
/// client blocks inside connect(), before any socket timeout applies, for as
/// long as the first holds the monitor. Taking a snapshot holds it for seconds
/// and a hung QEMU for good, and a stop has to get past both.
fn connect_by(path: &Path, deadline: Instant) -> Result<UnixStream> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let fail = |e: std::io::Error| transport(format!("QMP at {}: {e}", path.display()));
    // SAFETY: a zeroed sockaddr_un is a valid one, filled in below.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() {
        return Err(transport(format!(
            "QMP at {}: the path is too long for a socket",
            path.display()
        )));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    loop {
        // SAFETY: socket() returns a new descriptor or -1; UnixStream owns it.
        let stream = unsafe {
            let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
            if fd < 0 {
                return Err(fail(std::io::Error::last_os_error()));
            }
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            UnixStream::from_raw_fd(fd)
        };
        stream.set_nonblocking(true).map_err(fail)?;
        // SAFETY: addr is a sockaddr_un of the length given.
        let rc = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                &addr as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            stream.set_nonblocking(false).map_err(fail)?;
            return Ok(stream);
        }
        let e = std::io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
            return Err(fail(e));
        }
        if Instant::now() >= deadline {
            return Err(Error::timeout(
                "qmp_timeout",
                format!("QMP at {} is busy with other clients", path.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl Qmp {
    /// The process that serves this monitor, which is QEMU itself, whatever
    /// started it.
    pub fn peer(&self) -> Option<i32> {
        peer_of(&self.writer)
    }

    pub fn connect(path: &Path, timeout: Duration) -> Result<Qmp> {
        let stream = connect_by(path, Instant::now() + timeout)?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();
        let reader = BufReader::new(stream.try_clone().map_err(|e| transport(e.to_string()))?);
        let mut q = Qmp {
            writer: stream,
            reader,
            pending: Vec::new(),
            timeout,
            lost: false,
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

    /// Whether an earlier command went unanswered, after which this connection
    /// runs no more of them.
    pub fn is_lost(&self) -> bool {
        self.lost
    }

    /// How long later commands may take.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout.max(Duration::from_millis(1));
        self.writer.set_write_timeout(Some(self.timeout)).ok();
    }

    /// Run a human monitor command and return what it printed. QMP calls it a
    /// success whatever that says, so the caller reads it.
    pub fn hmp(&mut self, line: &str) -> Result<String> {
        let v = self.execute("human-monitor-command", Some(json!({ "command-line": line })))?;
        Ok(v.as_str().unwrap_or_default().trim().to_string())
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
        if self.lost {
            return Err(transport("an earlier QMP command timed out; connect again"));
        }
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
        let deadline = Instant::now() + self.timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.lost = true;
                return Err(Error::timeout("qmp_timeout", "QMP did not answer in time"));
            }
            self.reader.get_ref().set_read_timeout(Some(left)).ok();
            let v = match self.read_line() {
                Ok(v) => v,
                Err(e) => {
                    self.lost = true;
                    return Err(e);
                }
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixListener;

    /// Two clients nobody serves fill the queue QEMU listens with. The next
    /// used to block in connect() with no timeout at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_backlog_ends_at_the_deadline() {
        let dir = std::env::temp_dir().join(format!("qengine-qmp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("qmp.sock");
        let l = UnixListener::bind(&path).unwrap();
        // SAFETY: listen() again on this listener's own descriptor, to QEMU's backlog.
        assert_eq!(unsafe { libc::listen(l.as_raw_fd(), 1) }, 0);
        let soon = || Instant::now() + Duration::from_millis(50);
        let _held: Vec<_> = (0..2).map(|_| connect_by(&path, soon()).unwrap()).collect();
        let t = Instant::now();
        let e = Qmp::connect(&path, Duration::from_millis(200)).err().unwrap();
        assert_eq!(e.code, "qmp_timeout");
        assert!(t.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_late_reply_is_never_taken_for_the_next_one() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let mut q = Qmp {
            reader: BufReader::new(a.try_clone().unwrap()),
            writer: a,
            pending: Vec::new(),
            timeout: Duration::from_millis(50),
            lost: false,
            greeting: Value::Null,
            events: Vec::new(),
        };
        assert_eq!(q.execute("savevm", None).unwrap_err().code, "qmp_timeout");
        b.write_all(b"{\"return\": \"late\"}\n").unwrap();
        assert_eq!(q.execute("cont", None).unwrap_err().code, "qmp_unavailable");
    }
}
