//! What the two ends of an ssh connection say to each other: one line each to
//! begin with, then frames of a type, a length and that many bytes.
//!
//! The first lines carry a nonce, so whatever a login shell prints before the
//! remote command starts is told apart from it.

use crate::error::{Error, Result};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bumped for a change the other end would misread.
pub const PROTOCOL: u64 = 1;
pub const MAGIC: &str = "QENGINE-REMOTE";
/// The largest frame either end takes. Larger things go in pieces.
pub const MAX_FRAME: usize = 2 << 20;
/// A piece of data in one frame.
pub const PIECE: usize = 1 << 20;
/// The most a result may add up to. `exec --json` keeps up to 64 MiB of each
/// stream, which JSON can make several times that.
pub const MAX_RESULT: usize = 1 << 30;
/// What a login shell may print before the remote command does.
pub const MAX_NOISE: usize = 64 << 10;

pub const KEEPALIVE: Duration = Duration::from_secs(10);
/// Without a single byte for this long the other end is taken for gone: a
/// connection whose network went away ends by itself only when TCP gives up,
/// many minutes later, and an idle one never does.
pub const SILENCE: Duration = Duration::from_secs(45);
/// The same for a write, longer, since an SD card that catches up on what was
/// written to it holds the other end up for a while.
pub const STALL: Duration = Duration::from_secs(120);
/// PIPE_BUF: what a pipe with room takes without blocking.
const PIPE_PIECE: usize = if cfg!(target_os = "linux") { 4096 } else { 512 };

macro_rules! kinds {
    ($($(#[$about:meta])* $name:ident = $n:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Kind { $($(#[$about])* $name = $n),* }
        impl Kind {
            fn of(n: u8) -> Option<Kind> {
                match n { $($n => Some(Kind::$name),)* _ => None }
            }
        }
    };
}

kinds! {
    Keepalive = 0,
    // From the host.
    Hello = 1,
    Stdout = 2,
    Stderr = 3,
    /// The ID of the session a start will use, before it is started.
    Session = 4,
    /// A file begins: JSON with its name and size.
    File = 5,
    Data = 6,
    /// It ends: its SHA-256 in hex.
    FileEnd = 7,
    /// All files are sent.
    FilesDone = 8,
    /// Which chunks a push still needs.
    Want = 9,
    Progress = 10,
    /// Part of the result.
    Result = 11,
    ResultEnd = 12,
    /// Nothing more comes of the stream relayed or written.
    StdoutEnd = 13,
    /// A relay is connected.
    Ready = 14,
    // From the client.
    Request = 32,
    Stdin = 33,
    StdinEnd = 34,
    Ack = 35,
    /// Part of a push's manifest.
    Manifest = 36,
    ManifestEnd = 37,
    Chunk = 38,
}

/// What a sender writes to: a descriptor, so that it can be asked whether it
/// takes anything.
trait Out: Write + AsRawFd + Send {}
impl<T: Write + AsRawFd + Send> Out for T {}

/// The sending end, shared by whoever has something to say.
#[derive(Clone)]
pub struct Sender {
    to: Arc<Mutex<Box<dyn Out>>>,
    dead: Arc<AtomicBool>,
    /// Milliseconds after which a write that gets nowhere is given up, or 0.
    stall: Arc<AtomicU64>,
}

/// Write it all, or give up once nothing was taken for `stall`. In pieces no
/// larger than a pipe takes whole once poll says it has room, so that no write
/// blocks past that.
fn write_within(to: &mut dyn Out, mut bytes: &[u8], stall: Duration) -> io::Result<()> {
    let mut until = Instant::now() + stall;
    while !bytes.is_empty() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "nothing is taken any more"));
        }
        let mut p = libc::pollfd {
            fd: to.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: poll on one caller-owned entry.
        let n = unsafe { libc::poll(&mut p, 1, left.as_millis().clamp(1, 60_000) as i32) };
        if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(io::Error::last_os_error());
        }
        if n > 0 {
            let n = to.write(&bytes[..bytes.len().min(PIPE_PIECE)])?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
            until = Instant::now() + stall;
        }
    }
    to.flush()
}

impl Sender {
    pub fn new(to: impl Write + AsRawFd + Send + 'static) -> Sender {
        Sender {
            to: Arc::new(Mutex::new(Box::new(to))),
            dead: Arc::new(AtomicBool::new(false)),
            stall: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Fail a write that gets nowhere for so long. For an end that hears nothing
    /// while it sends; where somebody listens, a slow reader is no failure.
    pub fn give_up_after(&self, stall: Duration) {
        self.stall.store(stall.as_millis() as u64, Ordering::Relaxed);
    }

    pub fn send(&self, kind: Kind, payload: &[u8]) -> io::Result<()> {
        self.send_parts(kind, &[payload])
    }

    pub fn send_parts(&self, kind: Kind, parts: &[&[u8]]) -> io::Result<()> {
        let len: usize = parts.iter().map(|p| p.len()).sum();
        if len > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large"));
        }
        if self.dead.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let mut frame = Vec::with_capacity(5 + len);
        frame.push(kind as u8);
        frame.extend_from_slice(&(len as u32).to_be_bytes());
        for p in parts {
            frame.extend_from_slice(p);
        }
        let mut to = self.to.lock().unwrap_or_else(|p| p.into_inner());
        let done = match self.stall.load(Ordering::Relaxed) {
            0 => to.write_all(&frame).and_then(|_| to.flush()),
            ms => write_within(&mut **to, &frame, Duration::from_millis(ms)),
        };
        if done.is_err() {
            self.dead.store(true, Ordering::Relaxed);
        }
        done
    }

    /// Bytes outside any frame, for the first lines.
    pub fn raw(&self, bytes: &[u8]) -> io::Result<()> {
        let mut to = self.to.lock().unwrap_or_else(|p| p.into_inner());
        to.write_all(bytes).and_then(|_| to.flush())
    }

    pub fn json(&self, kind: Kind, v: &Value) -> io::Result<()> {
        self.send(kind, v.to_string().as_bytes())
    }

    /// Something of any size, as frames of `kind` and one of `end`.
    pub fn pieces(&self, kind: Kind, end: Kind, bytes: &[u8]) -> io::Result<()> {
        for p in bytes.chunks(PIECE) {
            self.send(kind, p)?;
        }
        self.send(end, b"")
    }

    /// Nothing more is sent: whoever tries is told the connection is gone.
    pub fn close(&self) {
        self.dead.store(true, Ordering::Relaxed);
    }

    /// Say something now and then for as long as the connection lasts.
    pub fn keep_alive(&self) {
        let me = self.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(KEEPALIVE);
                if me.send(Kind::Keepalive, b"").is_err() {
                    return;
                }
            }
        });
    }
}

/// Reads a descriptor, giving up after SILENCE without a byte or at a deadline.
pub struct Timed<R> {
    from: R,
    pub deadline: Option<Instant>,
}

impl<R: Read + AsRawFd> Timed<R> {
    pub fn new(from: R) -> Timed<R> {
        Timed { from, deadline: None }
    }

    pub fn fd(&self) -> RawFd {
        self.from.as_raw_fd()
    }
}

impl<R: Read + AsRawFd> Read for Timed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let quiet = Instant::now() + SILENCE;
        let until = self.deadline.map_or(quiet, |d| d.min(quiet));
        loop {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "nothing heard"));
            }
            let mut p = libc::pollfd {
                fd: self.from.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll on one caller-owned entry.
            let n = unsafe { libc::poll(&mut p, 1, left.as_millis().clamp(1, 60_000) as i32) };
            if n > 0 {
                return self.from.read(buf);
            }
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// The next frame. End of file, silence and anything that is not a frame are
/// all errors: no end of a connection is expected while a frame is awaited.
pub fn receive(from: &mut impl Read) -> io::Result<(Kind, Vec<u8>)> {
    let mut head = [0u8; 5];
    from.read_exact(&mut head)?;
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let kind = Kind::of(head[0]).ok_or_else(|| bad("not a frame"))?;
    if len > MAX_FRAME {
        return Err(bad("a frame too large"));
    }
    let mut payload = vec![0u8; len];
    from.read_exact(&mut payload)?;
    Ok((kind, payload))
}

/// One line of at most `cap` bytes, without its newline.
pub fn line(from: &mut impl Read, cap: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    loop {
        from.read_exact(&mut b)?;
        if b[0] == b'\n' {
            return Ok(out);
        }
        if out.len() >= cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
        out.push(b[0]);
    }
}

pub fn nonce() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| Error::io("reading", std::path::Path::new("/dev/urandom"), e))?;
    Ok(hex(&b))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn frames() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let s = Sender::new(a);
        s.send(Kind::Stdout, b"hello").unwrap();
        s.send_parts(Kind::Chunk, &[b"ab", b"", b"c"]).unwrap();
        s.pieces(Kind::Result, Kind::ResultEnd, b"{}").unwrap();
        assert!(s.send(Kind::Data, &vec![0; MAX_FRAME + 1]).is_err());
        assert_eq!(receive(&mut b).unwrap(), (Kind::Stdout, b"hello".to_vec()));
        assert_eq!(receive(&mut b).unwrap(), (Kind::Chunk, b"abc".to_vec()));
        assert_eq!(receive(&mut b).unwrap(), (Kind::Result, b"{}".to_vec()));
        assert_eq!(receive(&mut b).unwrap(), (Kind::ResultEnd, vec![]));
        drop(s);
        assert!(receive(&mut b).is_err());
    }

    #[test]
    fn what_is_not_a_frame_is_refused() {
        // A length no end would send is refused before anything is allocated.
        let mut huge: &[u8] = &[2, 0xff, 0xff, 0xff, 0xff];
        assert_eq!(receive(&mut huge).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut unknown: &[u8] = &[200, 0, 0, 0, 0];
        assert_eq!(receive(&mut unknown).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let mut short: &[u8] = &[2, 0, 0, 0, 9, 1];
        assert_eq!(receive(&mut short).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut long: &[u8] = &[b'x'; 100];
        assert!(line(&mut long, 10).is_err());
    }

    #[test]
    fn silence_ends_at_the_deadline() {
        let (_a, b) = UnixStream::pair().unwrap();
        let mut t = Timed::new(b);
        t.deadline = Some(Instant::now() + Duration::from_millis(50));
        let e = receive(&mut t).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_write_nobody_takes_is_given_up() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let s = Sender::new(a);
        s.give_up_after(Duration::from_millis(100));
        let body = vec![7; 1 << 20];
        let e = s.send(Kind::Data, &body).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        // Half a frame went out, so nothing may follow it.
        assert!(s.send(Kind::Data, b"x").is_err());
        // One that is only slow is not.
        let (a, mut c) = UnixStream::pair().unwrap();
        std::mem::swap(&mut b, &mut c);
        let s = Sender::new(a);
        s.give_up_after(Duration::from_millis(500));
        let reads = std::thread::spawn(move || {
            let mut got = 0;
            let mut buf = vec![0; 200_000];
            while let Ok(n @ 1..) = b.read(&mut buf) {
                got += n;
                std::thread::sleep(Duration::from_millis(60));
            }
            got
        });
        s.send(Kind::Data, &body).unwrap();
        drop(s);
        assert_eq!(reads.join().unwrap(), body.len() + 5);
    }

    #[test]
    fn nonces_differ() {
        let (a, b) = (nonce().unwrap(), nonce().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
