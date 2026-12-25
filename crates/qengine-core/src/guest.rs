//! Guest access: the serial console and SSH into a session's guest.
//!
//! Engine OS ships OpenSSH with the service disabled and root limited to keys,
//! so `prepare` logs in on the serial console and starts the guest's own sshd
//! for this boot with the session's key, everything under /run, as
//! docs/REMOTE_ACCESS.md does by hand. The guest generates its host key there
//! and prints the public half back over serial, so the host pins it rather than
//! trusting the first key it sees. Nothing is written to the rootfs, and a
//! reboot takes it all away.
//!
//! Every guest command goes through ssh to the session's loopback forward. The
//! command is wrapped in two markers on stderr, one before and one after with
//! its status, so a guest command that exits 255 is never mistaken for ssh
//! failing to connect, and a connection lost mid-command is not mistaken for
//! the command's own exit.
//!
//! Which application a guest runs, and where, comes from its family's row in the
//! registry. Nothing here falls back to Engine for a family that is not Engine.
//!
//! A guest resumed from a snapshot comes with its origin's sshd, keys and
//! journal follower running, so its first `prepare` ends those before anything
//! else and gives it a host key made on the host (prepare_restored).
//!
//! This runs on the execution host, next to QEMU and the session record. A
//! remote host later runs the same code through its own qengine over SSH, so
//! nothing here needs to reach further than 127.0.0.1.

use crate::error::{Error, Result, Status};
use crate::identity;
use crate::instance::{self, Repo};
use crate::network::Mode;
use crate::registry::{Application, Registry};
use crate::restore::{Baseline, BaselineApp, Clock, ClockSet, ClockStep, Pcm, SnapshotMade, Thread};
use crate::session::{self, Access, Boot, Nic, Record, SessionState};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Where the guest runs the session's sshd from, and keeps its keys.
const GUEST_DIR: &str = "/run/qengine";

/// The output of a process that was given a deadline.
pub struct Bounded {
    pub status: Option<ExitStatus>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub truncated: bool,
}

/// The bytes of a stream past its cap that are kept anyway, so the status
/// trailer at the very end of stderr survives output too large to hold.
const TAIL: usize = 4096;

/// What the threads that read a guest command's streams tell the one waiting for
/// ssh. ssh stays for as long as anything in the guest holds the command's
/// output open, a daemon it left behind say, so its end is not the command's.
#[derive(Default)]
struct Streams {
    /// The status marker has arrived.
    ended: AtomicBool,
    bytes: AtomicU64,
    /// Output is on its way out of here, to whoever reads it at their own pace.
    busy: AtomicBool,
}

/// How long the streams have to be silent once the command has ended. What it
/// wrote can still be on its way, since the marker comes by the other stream.
const DRAINED: Duration = Duration::from_secs(2);

/// And how long ssh is given at most from there, for a daemon that never stops
/// writing. Time spent handing output on does not count.
const DRAIN_AT_MOST: Duration = Duration::from_secs(10);

/// Wait for ssh to end, or for the command to have and its output with it, or
/// for the deadline. Ssh's own status if it ended by itself, and whether time
/// ran out. `written` is a count of what does not come through here.
fn wait_ssh(
    child: &mut Child,
    deadline: Option<Instant>,
    streams: &Streams,
    written: impl Fn() -> u64,
) -> std::io::Result<(Option<ExitStatus>, bool)> {
    const TICK: Duration = Duration::from_millis(20);
    let (mut quiet, mut open, mut size) = (Duration::ZERO, Duration::ZERO, 0);
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok((Some(s), false));
        }
        if streams.ended.load(Ordering::Acquire) && !streams.busy.load(Ordering::Acquire) {
            let now = streams.bytes.load(Ordering::Acquire) + written();
            quiet = if now == size { quiet + TICK } else { Duration::ZERO };
            size = now;
            open += TICK;
        }
        let over = quiet >= DRAINED || open >= DRAIN_AT_MOST;
        if over || deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            // A command that ended in time did so, whatever still holds ssh.
            return Ok((None, !over && !streams.ended.load(Ordering::Acquire)));
        }
        std::thread::sleep(TICK);
    }
}

/// Looks for the status marker's line in stderr as it arrives, however much of
/// it is kept.
struct EndWatch {
    mark: Vec<u8>,
    held: Vec<u8>,
    streams: Arc<Streams>,
}

impl EndWatch {
    fn new(w: &Wrapped, streams: &Arc<Streams>) -> EndWatch {
        EndWatch {
            mark: format!("{} ", w.end).into_bytes(),
            held: Vec::new(),
            streams: streams.clone(),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if self.streams.ended.load(Ordering::Acquire) {
            return;
        }
        self.held.extend_from_slice(bytes);
        match self.held.windows(self.mark.len()).position(|x| x == self.mark) {
            Some(at) if self.held[at..].contains(&b'\n') => self.streams.ended.store(true, Ordering::Release),
            Some(at) => drop(self.held.drain(..at)),
            None => {
                let keep = self.held.len().min(self.mark.len());
                self.held.drain(..self.held.len() - keep);
            }
        }
    }
}

/// Read a stream to its end, keeping `cap` bytes. Past the cap the last
/// TAIL bytes are kept too and appended after a newline when `keep_tail`.
fn reader_thread(
    mut r: impl Read + Send + 'static,
    cap: usize,
    keep_tail: bool,
    streams: Arc<Streams>,
    mut end: Option<EndWatch>,
) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut tail: Vec<u8> = Vec::new();
        let mut buf = [0u8; 16384];
        let mut truncated = false;
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    streams.bytes.fetch_add(n as u64, Ordering::AcqRel);
                    if let Some(e) = &mut end {
                        e.feed(&buf[..n]);
                    }
                    let mut rest = &buf[..n];
                    if out.len() < cap {
                        let take = n.min(cap - out.len());
                        out.extend_from_slice(&rest[..take]);
                        rest = &rest[take..];
                    }
                    if !rest.is_empty() {
                        truncated = true;
                        tail.extend_from_slice(rest);
                        if tail.len() > TAIL {
                            tail.drain(..tail.len() - TAIL);
                        }
                    }
                }
            }
        }
        if keep_tail && truncated {
            out.push(b'\n');
            out.extend_from_slice(&tail);
        }
        (out, truncated)
    })
}

/// A command that waits to be told to go on, so that the caller can do
/// something at the last moment. It says it is there with `ready=1` as its first
/// line, and is given a line in answer. Without one its standard input ends.
pub struct Cue {
    pub ready: std::sync::mpsc::Sender<()>,
    pub go: std::sync::mpsc::Receiver<()>,
}

const READY: &[u8] = b"ready=1\n";

/// A stream that passes the word on once its first line is there.
struct Watched<R> {
    from: R,
    seen: Vec<u8>,
    ready: Option<std::sync::mpsc::Sender<()>>,
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(buf)?;
        if self.ready.is_some() {
            let more = READY.len() - self.seen.len();
            self.seen.extend_from_slice(&buf[..n.min(more)]);
            if self.seen.len() == READY.len()
                && let Some(t) = self.ready.take()
                && self.seen == READY
            {
                let _ = t.send(());
            }
        }
        Ok(n)
    }
}

/// Run the wrapped command to its end or until the deadline, when ssh is killed.
/// Output beyond `cap` bytes per stream is read and dropped.
fn bounded(
    cmd: &mut Command,
    w: &Wrapped,
    deadline: Option<Instant>,
    cap: usize,
    cue: Option<Cue>,
) -> std::io::Result<Bounded> {
    let streams = Arc::new(Streams::default());
    cmd.stdin(if cue.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped");
    let out = match cue {
        None => reader_thread(stdout, cap, false, streams.clone(), None),
        Some(Cue { ready, go }) => {
            let mut stdin = child.stdin.take().expect("piped");
            // Ends with the caller's half of the cue, whatever became of ssh.
            std::thread::spawn(move || {
                if go.recv().is_ok() {
                    let _ = stdin.write_all(b"go\n");
                }
            });
            let from = Watched {
                from: stdout,
                seen: Vec::new(),
                ready: Some(ready),
            };
            reader_thread(from, cap, false, streams.clone(), None)
        }
    };
    let end = EndWatch::new(w, &streams);
    let err = reader_thread(
        child.stderr.take().expect("piped"),
        cap,
        true,
        streams.clone(),
        Some(end),
    );
    let (status, timed_out) = wait_ssh(&mut child, deadline, &streams, || 0)?;
    let (stdout, t1) = out.join().unwrap_or_default();
    let (stderr, t2) = err.join().unwrap_or_default();
    Ok(Bounded {
        status,
        stdout,
        stderr,
        timed_out,
        truncated: t1 || t2,
    })
}

/// Quote a word for the guest's POSIX shell.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./_-".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A systemd unit name, as the probes put it on a command line.
pub fn check_unit(unit: &str) -> Result<()> {
    if !unit.is_empty()
        && unit.len() < 256
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._:-\\".contains(&b))
    {
        Ok(())
    } else {
        Err(Error::invalid(
            "invalid_unit",
            format!("'{unit}' is not a systemd unit name"),
        ))
    }
}

/// Where and as whom to reach a session's guest over SSH.
#[derive(Debug, Clone)]
pub struct SshTarget {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity: PathBuf,
    pub known_hosts: PathBuf,
    /// Names the guest in known_hosts, so its key belongs to the session rather
    /// than to a port another session may use next.
    pub alias: String,
    pub pinned: bool,
}

impl SshTarget {
    fn endpoint(r: &Record) -> Result<(String, u16)> {
        let ep = r.endpoints["ssh"].as_str().unwrap_or("");
        let (h, p) = ep.rsplit_once(':').unwrap_or(("", ""));
        match p.parse::<u16>() {
            Ok(port) if !h.is_empty() => Ok((h.to_string(), port)),
            _ => Err(Error::unsupported(
                "no_ssh_forward",
                format!("session {} has no SSH forward to reach the guest through", r.id),
            )),
        }
    }

    /// The access `prepare` recorded.
    pub fn from_record(r: &Record) -> Result<SshTarget> {
        let a = r.access.as_ref().ok_or_else(|| {
            Error::invalid(
                "access_not_prepared",
                format!(
                    "session {} has no guest access yet; run `qengine access prepare {}`",
                    r.id, r.id
                ),
            )
        })?;
        let (host, port) = SshTarget::endpoint(r)?;
        Ok(SshTarget {
            host,
            port,
            user: a.user.clone(),
            identity: a.identity.clone(),
            known_hosts: a.known_hosts.clone(),
            alias: format!("qengine-{}", r.id),
            pinned: a.host_key_pinned,
        })
    }

    fn session(r: &Record, identity: PathBuf, pinned: bool) -> Result<SshTarget> {
        let (host, port) = SshTarget::endpoint(r)?;
        Ok(SshTarget {
            host,
            port,
            user: "root".into(),
            identity,
            known_hosts: r.paths.ssh.join("known_hosts"),
            alias: format!("qengine-{}", r.id),
            pinned,
        })
    }

    /// ssh's arguments up to the remote command. The user's ssh config and
    /// agent are left out, so neither can change what a session connects to.
    pub fn args(&self, connect_timeout: u64) -> Vec<String> {
        let mut a: Vec<String> = vec!["-F".into(), "/dev/null".into()];
        for o in [
            "BatchMode=yes".to_string(),
            "IdentitiesOnly=yes".to_string(),
            "IdentityAgent=none".to_string(),
            // ssh reads this as a config line, which splits on spaces.
            format!("UserKnownHostsFile=\"{}\"", self.known_hosts.display()),
            "GlobalKnownHostsFile=/dev/null".to_string(),
            format!("HostKeyAlias={}", self.alias),
            format!(
                "StrictHostKeyChecking={}",
                if self.pinned { "yes" } else { "accept-new" }
            ),
            format!("ConnectTimeout={}", connect_timeout.max(1)),
            "ServerAliveInterval=5".to_string(),
            "ServerAliveCountMax=3".to_string(),
            "LogLevel=ERROR".to_string(),
        ] {
            a.push("-o".into());
            a.push(o);
        }
        a.extend([
            "-i".into(),
            self.identity.display().to_string(),
            "-p".into(),
            self.port.to_string(),
            format!("{}@{}", self.user, self.host),
        ]);
        a
    }

    pub fn command(&self, connect_timeout: u64, remote: &str) -> Command {
        let mut c = Command::new("ssh");
        c.args(self.args(connect_timeout)).arg("--").arg(remote);
        c
    }
}

/// A guest command's result, once ssh reached the guest.
#[derive(Debug, Clone, Serialize)]
pub struct GuestOutput {
    pub exit_code: i32,
    /// Set when the shell reported death by a signal (status above 128).
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_base64: Option<String>,
    pub truncated: bool,
    pub elapsed_ms: u128,
}

fn nonce() -> String {
    session::new_id().unwrap_or_else(|_| format!("{}", std::process::id()))
}

/// The markers around a guest command, and the command wrapped in them.
struct Wrapped {
    start: String,
    end: String,
    remote: String,
}

/// The command runs in a subshell, so an `exit` in it cannot skip the status.
/// The status starts on a line of its own, whatever the command left
/// unterminated on stderr; `unmark` takes that newline back out.
fn wrap(cmd: &str) -> Wrapped {
    let n = nonce();
    let start = format!("qengine-{n}-start");
    let end = format!("qengine-{n}-status");
    let remote =
        format!("printf '%s\\n' {start} >&2\n( {cmd}\n)\nrc=$?\nprintf '\\n%s %s\\n' {end} \"$rc\" >&2\nexit \"$rc\"");
    Wrapped { start, end, remote }
}

/// What the markers say about how the command ended.
enum Marked {
    /// ssh never reached the guest's shell.
    NotStarted,
    Status(i32),
    /// The command started and the connection ended without its status.
    Lost,
}

fn classify(started: bool, status_line: Option<i32>, ssh_status: Option<i32>) -> Marked {
    match (started, status_line, ssh_status) {
        (false, _, _) => Marked::NotStarted,
        (true, Some(rc), _) => Marked::Status(rc),
        (true, None, Some(c)) if c != 255 => Marked::Status(c),
        _ => Marked::Lost,
    }
}

/// Strip the markers from stderr and read them.
fn unmark(stderr: &[u8], w: &Wrapped) -> (bool, Option<i32>, Vec<u8>) {
    let mut started = false;
    let mut rc = None;
    let mut rest = Vec::new();
    for line in stderr.split_inclusive(|&b| b == b'\n') {
        let text = String::from_utf8_lossy(line);
        let t = text.trim_end();
        if t == w.start {
            started = true;
        } else if let Some(v) = t.strip_prefix(&w.end).map(str::trim) {
            rc = v.parse().ok();
            // The newline the wrapper put before the status.
            if rest.last() == Some(&b'\n') {
                rest.pop();
            }
        } else {
            rest.extend_from_slice(line);
        }
    }
    (started, rc, rest)
}

/// `unmark` for stderr on its way through. What arrives goes on at once, but
/// for what may still become a marker's line, and a newline, which may be the
/// one the wrapper puts before the status.
struct Forward {
    start: String,
    end: String,
    /// What is held back of the line under way.
    line: Vec<u8>,
    /// The line under way is known to be no marker's.
    plain: bool,
    newline: bool,
    started: bool,
    rc: Option<i32>,
    /// What came before the start marker, which is ssh's own.
    tail: Vec<u8>,
}

impl Forward {
    fn new(w: &Wrapped) -> Forward {
        Forward {
            start: w.start.clone(),
            end: w.end.clone(),
            line: Vec::new(),
            plain: false,
            newline: false,
            started: false,
            rc: None,
            tail: Vec::new(),
        }
    }

    /// Take what arrived and return what to show of it.
    fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            self.line.extend_from_slice(part);
            let whole = part.ends_with(b"\n");
            if !self.plain {
                let hold = if whole { self.marker() } else { self.undecided() };
                if hold {
                    continue;
                }
            }
            self.pass(&mut out);
            self.plain = !whole;
        }
        out
    }

    /// The rest, once nothing more comes.
    fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.line.is_empty() && (self.plain || !self.marker()) {
            self.pass(&mut out);
        }
        if std::mem::take(&mut self.newline) {
            out.push(b'\n');
        }
        out
    }

    /// Whether the line so far can still be a marker's.
    fn undecided(&self) -> bool {
        [&self.start, &self.end]
            .iter()
            .any(|m| m.as_bytes().starts_with(&self.line) || self.line.starts_with(m.as_bytes()))
    }

    /// Whether the complete line is a marker's, and then what it says.
    fn marker(&mut self) -> bool {
        let text = String::from_utf8_lossy(&self.line);
        let text = text.trim_end();
        if text == self.start {
            self.started = true;
        } else if let Some(v) = text.strip_prefix(&self.end) {
            self.rc = v.trim().parse().ok();
            self.newline = false;
        } else {
            return false;
        }
        self.line.clear();
        true
    }

    fn pass(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            self.tail.extend_from_slice(&self.line);
        }
        if std::mem::take(&mut self.newline) {
            out.push(b'\n');
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
            self.newline = true;
        }
        out.append(&mut self.line);
    }
}

fn transport_error(code: &str, r: &Record, detail: &str) -> Error {
    Error::transport(
        code,
        format!(
            "could not reach session {}'s guest over SSH: {}",
            r.id,
            if detail.is_empty() { "no answer" } else { detail }
        ),
    )
}

fn to_output(code: i32, stdout: Vec<u8>, stderr: Vec<u8>, truncated: bool, started: Instant) -> GuestOutput {
    use base64ish::encode;
    let (text, b64) = match String::from_utf8(stdout) {
        Ok(s) => (s, None),
        Err(e) => {
            let bytes = e.into_bytes();
            (String::from_utf8_lossy(&bytes).into_owned(), Some(encode(&bytes)))
        }
    };
    GuestOutput {
        exit_code: code,
        signal: (code > 128 && code < 160).then_some(code - 128),
        stdout: text,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        stdout_base64: b64,
        truncated,
        elapsed_ms: started.elapsed().as_millis(),
    }
}

/// The end of what a command that ran out of time had said.
fn last_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(TAIL)..]).into_owned()
}

/// Run a shell command in the guest and capture its output. Ok whatever the
/// command's own status; Err only when the transport failed or time ran out.
pub fn run(r: &Record, target: &SshTarget, cmd: &str, deadline: Instant, cap: usize) -> Result<GuestOutput> {
    run_on_cue(r, target, cmd, deadline, cap, None)
}

pub fn run_on_cue(
    r: &Record,
    target: &SshTarget,
    cmd: &str,
    deadline: Instant,
    cap: usize,
    cue: Option<Cue>,
) -> Result<GuestOutput> {
    let started = Instant::now();
    let w = wrap(cmd);
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .clamp(1, 30);
    let b = bounded(&mut target.command(left, &w.remote), &w, Some(deadline), cap, cue)
        .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
    let (seen, rc, stderr) = unmark(&b.stderr, &w);
    if b.timed_out {
        return Err(Error::timeout(
            "guest_command_timeout",
            format!("the guest command did not finish in time (session {})", r.id),
        )
        .with_details(json!({
            "started": seen,
            "stdout": last_text(&b.stdout),
            "stderr": last_text(&stderr),
        })));
    }
    match classify(seen, rc, b.status.and_then(|s| s.code())) {
        Marked::Status(code) => Ok(to_output(code, b.stdout, stderr, b.truncated, started)),
        Marked::NotStarted => Err(transport_error(
            "guest_unreachable",
            r,
            String::from_utf8_lossy(&stderr).trim(),
        )),
        Marked::Lost => Err(transport_error(
            "connection_lost",
            r,
            &format!(
                "the connection ended before the command reported its status: {}",
                String::from_utf8_lossy(&stderr).trim()
            ),
        )),
    }
}

/// Run a guest command with its stdout written to `out`, for output too large
/// to hold. Returns the bytes written; a non-zero status is a guest failure.
pub fn run_into(r: &Record, target: &SshTarget, cmd: &str, deadline: Instant, out: fs::File) -> Result<u64> {
    let w = wrap(cmd);
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .clamp(1, 30);
    let mut c = target.command(left, &w.remote);
    c.stdin(Stdio::null())
        .stdout(
            out.try_clone()
                .map_err(|e| Error::internal("io_error", e.to_string()))?,
        )
        .stderr(Stdio::piped());
    let mut child = c
        .spawn()
        .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
    let streams = Arc::new(Streams::default());
    let end = EndWatch::new(&w, &streams);
    let err = reader_thread(
        child.stderr.take().expect("piped"),
        1 << 20,
        true,
        streams.clone(),
        Some(end),
    );
    let size = || out.metadata().map(|m| m.len()).unwrap_or(0);
    let (status, timed_out) = wait_ssh(&mut child, Some(deadline), &streams, size)
        .map_err(|e| Error::internal("wait_failed", e.to_string()))?;
    let (stderr, _) = err.join().unwrap_or_default();
    let (seen, rc, stderr) = unmark(&stderr, &w);
    let written = size();
    if timed_out {
        return Err(Error::timeout(
            "guest_command_timeout",
            format!("the guest command did not finish in time; {written} bytes kept"),
        ));
    }
    match classify(seen, rc, status.and_then(|s| s.code())) {
        Marked::Status(0) => Ok(written),
        Marked::Status(code) => Err(Error::new(
            Status::GuestFailure,
            "guest_exit_nonzero",
            format!(
                "the guest command exited {code}: {}",
                String::from_utf8_lossy(&stderr).trim()
            ),
        )),
        Marked::NotStarted => Err(transport_error(
            "guest_unreachable",
            r,
            String::from_utf8_lossy(&stderr).trim(),
        )),
        Marked::Lost => Err(transport_error(
            "connection_lost",
            r,
            "the connection ended mid-command",
        )),
    }
}

/// Run argv in the guest with stdout and stderr passed straight through, for
/// people. Returns the command's status.
pub fn run_streaming(
    r: &Record,
    target: &SshTarget,
    cmd: &str,
    deadline: Option<Instant>,
    stdin: bool,
) -> Result<GuestOutput> {
    let started = Instant::now();
    let w = wrap(cmd);
    let mut c = target.command(10, &w.remote);
    c.stdin(if stdin { Stdio::inherit() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c
        .spawn()
        .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
    let streams = Arc::new(Streams::default());
    // Through here rather than straight to our own stdout, or nothing would say
    // whether the reader at its other end has had all of it.
    let mut from = child.stdout.take().expect("piped");
    let live = streams.clone();
    let out = std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        let mut chunk = [0u8; 65536];
        loop {
            match from.read(&mut chunk) {
                Ok(0) => return None,
                Ok(n) => {
                    live.busy.store(true, Ordering::Release);
                    live.bytes.fetch_add(n as u64, Ordering::AcqRel);
                    let shown = stdout.write_all(&chunk[..n]).and_then(|()| stdout.flush());
                    live.busy.store(false, Ordering::Release);
                    // Whoever read it left: ssh finds its pipe closed, as it
                    // would with ours.
                    if let Err(e) = shown {
                        return Some(e.kind());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return None,
            }
        }
    });
    let mut err = child.stderr.take().expect("piped");
    let mut filter = Forward::new(&w);
    let live = streams.clone();
    let t = std::thread::spawn(move || {
        let mut stderr = std::io::stderr();
        // With our own stderr closed, ssh's is still read to its end: the
        // status comes through it, and ssh would die writing to a closed pipe.
        let mut open = true;
        let mut show = |bytes: &[u8]| {
            open = open && (bytes.is_empty() || stderr.write_all(bytes).and_then(|()| stderr.flush()).is_ok());
        };
        let mut chunk = [0u8; 8192];
        loop {
            match err.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    live.bytes.fetch_add(n as u64, Ordering::AcqRel);
                    show(&filter.feed(&chunk[..n]));
                    if filter.rc.is_some() {
                        live.ended.store(true, Ordering::Release);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        show(&filter.finish());
        (filter.started, filter.rc, filter.tail)
    });
    let (status, timed_out) =
        wait_ssh(&mut child, deadline, &streams, || 0).map_err(|e| Error::internal("wait_failed", e.to_string()))?;
    // Out of time is out of time, also for a reader that is not reading.
    let unread = if timed_out { None } else { out.join().unwrap_or(None) };
    let (seen, rc, tail) = t.join().unwrap_or((false, None, Vec::new()));
    if timed_out {
        return Err(Error::timeout(
            "guest_command_timeout",
            "the guest command did not finish in time",
        ));
    }
    // Output that was lost, as to a full disk, is not what the command's own status
    // says of it, whether it was done by then or ended by it.
    if seen && let Some(why) = unread.filter(|w| *w != std::io::ErrorKind::BrokenPipe) {
        return Err(output_ended(why));
    }
    match classify(seen, rc, status.and_then(|s| s.code())) {
        // SIGPIPE, as a command here has it from a pipe nobody reads.
        Marked::Status(141) if unread == Some(std::io::ErrorKind::BrokenPipe) => {
            Err(output_ended(std::io::ErrorKind::BrokenPipe))
        }
        Marked::Status(code) => Ok(to_output(code, Vec::new(), Vec::new(), false, started)),
        Marked::NotStarted => Err(transport_error(
            "guest_unreachable",
            r,
            String::from_utf8_lossy(&tail).trim(),
        )),
        // Ended from here, by not taking any more of its output.
        Marked::Lost => Err(match unread {
            Some(why) => output_ended(why),
            None => transport_error(
                "connection_lost",
                r,
                "the connection ended before the command reported its status",
            ),
        }),
    }
}

/// What a streamed command ends with when our own stdout stopped taking its
/// output: `output_closed`, which nobody is told of, when its reader left.
pub fn output_ended(why: std::io::ErrorKind) -> Error {
    match why {
        std::io::ErrorKind::BrokenPipe => Error::new(Status::Cancelled, OUTPUT_CLOSED, "nothing reads the output"),
        why => Error::new(
            Status::InternalError,
            "output_failed",
            format!("the output could not be written to stdout: {why}"),
        ),
    }
}

pub const OUTPUT_CLOSED: &str = "output_closed";

/// argv as one guest shell command line.
pub fn argv_command(argv: &[String]) -> String {
    argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
}

/// The serial console, logged in as root.
pub struct Console {
    stream: UnixStream,
    buf: Vec<u8>,
}

/// How much of a command goes to the console at once. One longer than two goes
/// to a file in the guest first.
const PIECE: usize = 160;

impl Console {
    pub fn connect(path: &Path) -> Result<Console> {
        let stream = UnixStream::connect(path).map_err(|e| {
            Error::transport(
                "serial_unavailable",
                format!("serial console at {}: {e}", path.display()),
            )
        })?;
        stream.set_read_timeout(Some(Duration::from_millis(200))).ok();
        stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
        Ok(Console {
            stream,
            buf: Vec::new(),
        })
    }

    fn send(&mut self, text: &str) -> Result<()> {
        self.stream
            .write_all(text.as_bytes())
            .map_err(|e| Error::transport("serial_unavailable", format!("writing to the serial console: {e}")))
    }

    /// Read until `until` appears in what arrived since the last take, or for
    /// `quiet` with nothing new, or the deadline.
    fn read(&mut self, until: Option<&[u8]>, quiet: Duration, deadline: Instant) -> Result<()> {
        let mut last = Instant::now();
        let mut chunk = [0u8; 8192];
        while Instant::now() < deadline {
            if let Some(u) = until
                && contains(&self.buf, u)
            {
                return Ok(());
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(Error::transport("serial_closed", "the serial console closed")),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    last = Instant::now();
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    if until.is_none() && !self.buf.is_empty() && last.elapsed() >= quiet {
                        return Ok(());
                    }
                }
                Err(e) => {
                    return Err(Error::transport(
                        "serial_unavailable",
                        format!("reading the serial console: {e}"),
                    ));
                }
            }
        }
        Ok(())
    }

    fn take(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.buf)).replace('\r', "")
    }

    /// Log in as root if a login prompt shows. Engine OS's root has no password.
    pub fn login(&mut self, deadline: Instant) -> Result<()> {
        self.send("\n")?;
        self.read(
            None,
            Duration::from_millis(800),
            deadline.min(Instant::now() + Duration::from_secs(3)),
        )?;
        let seen = self.take();
        // Nothing back, not even the echo: no getty is reading yet, and more
        // would only fill the UART (await_prompt).
        if seen.is_empty() {
            return Err(Error::timeout(
                "serial_not_ready",
                "the serial console did not answer a newline",
            ));
        }
        if wants_login(&seen) {
            self.send("root\n")?;
            self.read(
                Some(b"assword"),
                Duration::from_millis(1500),
                deadline.min(Instant::now() + Duration::from_secs(4)),
            )?;
            if self.take().contains("assword") {
                self.send("\n")?;
                self.read(
                    None,
                    Duration::from_millis(1000),
                    deadline.min(Instant::now() + Duration::from_secs(4)),
                )?;
                self.take();
            }
        }
        Ok(())
    }

    /// Run a command and return its status and output. One that would make a
    /// long line goes to a file under /run in short pieces first: under TCG
    /// the armhf guest's console drops the end of a line of about 1 KB (Prime 4
    /// 1.4.1), and each piece waits for the one before.
    pub fn run(&mut self, cmd: &str, deadline: Instant) -> Result<(i32, String)> {
        if cmd.len() <= 2 * PIECE {
            return self.run_line(cmd, deadline);
        }
        let file = self.store(cmd, deadline)?;
        self.run_line(&format!("sh {file}; rc=$?; rm -f {file}; (exit $rc)"), deadline)
    }

    /// Put a script in a file under /run, a piece at a time, and return it.
    fn store(&mut self, cmd: &str, deadline: Instant) -> Result<String> {
        let file = format!("/run/qengine-cmd-{}", nonce());
        let mut start = 0;
        while start < cmd.len() {
            let mut end = (start + PIECE).min(cmd.len());
            while !cmd.is_char_boundary(end) {
                end -= 1;
            }
            let (rc, out) = self.run_line(
                &format!("printf '%s' {} >> {file}", shell_quote(&cmd[start..end])),
                deadline,
            )?;
            if rc != 0 {
                return Err(Error::new(
                    Status::GuestFailure,
                    "serial_write_failed",
                    format!("writing {file} in the guest failed ({rc}): {}", out.trim()),
                ));
            }
            start = end;
        }
        Ok(file)
    }

    /// End what the console was left with, once: a half-typed line, a program
    /// in the foreground or an answer still arriving. Checked on a running MPC
    /// 3.11.0 guest, where one Ctrl-C clears the line.
    fn wake(&mut self, deadline: Instant) -> Result<()> {
        self.send("\x03\x15")?;
        self.read(
            None,
            Duration::from_millis(500),
            deadline.min(Instant::now() + Duration::from_secs(2)),
        )?;
        self.take();
        Ok(())
    }

    /// Run a script that reads `lines` from the console with its echo off, and
    /// return its status and output. A line goes only once the script has said
    /// `TAG-N-`, which it does after `stty -echo` and again before each read, so
    /// none can reach a shell or an echoing terminal, or outrun the UART. The
    /// tag is the script's first argument, and `: TAG` tells it to stop: to a
    /// shell that is a comment, should it arrive after the script has gone.
    fn run_secret(&mut self, script: &str, lines: &[String], deadline: Instant) -> Result<(i32, String)> {
        let file = self.store(script, deadline)?;
        let tag = format!("QE{}", nonce());
        self.take();
        self.send(&format!(
            "echo {tag}''BEGIN; sh {file} {tag}; rc=$?; rm -f {file}; echo {tag}''END $rc\n"
        ))?;
        let end = format!(": {tag}\n");
        for (n, line) in lines.iter().map(|l| format!("{l}\n")).chain([end.clone()]).enumerate() {
            let asked = format!("{tag}-{n}-");
            let until = deadline.min(Instant::now() + Duration::from_secs(10));
            self.read(Some(asked.as_bytes()), Duration::ZERO, until)?;
            if !contains(&self.buf, asked.as_bytes()) {
                // The echo comes back on when the script stops.
                let _ = self.send(&end);
                if contains(&self.buf, format!("{tag}END {NO_ECHO_OFF}").as_bytes()) {
                    return Err(Error::new(
                        Status::GuestFailure,
                        "console_echo_on",
                        "the guest could not turn its console's echo off",
                    ));
                }
                return Err(Error::timeout(
                    "serial_not_ready",
                    "the serial console did not ask for the next line in time",
                ));
            }
            self.send(&line)?;
        }
        self.finish(&tag, deadline)
    }

    /// Run one command line and return its status and output. The tag is split
    /// on the command line so the echo of the line itself never matches.
    fn run_line(&mut self, cmd: &str, deadline: Instant) -> Result<(i32, String)> {
        let tag = format!("QE{}", nonce());
        self.take();
        self.send(&format!("echo {tag}''BEGIN; {cmd}; echo {tag}''END $?\n"))?;
        self.finish(&tag, deadline)
    }

    /// Wait for the end tag and return the status after it and what came before.
    fn finish(&mut self, tag: &str, deadline: Instant) -> Result<(i32, String)> {
        let end = format!("{tag}END ");
        self.read(Some(end.as_bytes()), Duration::ZERO, deadline)?;
        // The status follows the tag; wait for the end of its line.
        let line_end = deadline.min(Instant::now() + Duration::from_secs(2));
        while Instant::now() < line_end {
            let at = self.buf.windows(end.len()).position(|w| w == end.as_bytes());
            if at.is_some_and(|i| self.buf[i..].contains(&b'\n')) {
                break;
            }
            self.read(None, Duration::from_millis(100), line_end)?;
        }
        let text = self.take();
        answer(&text, tag)
    }
}

/// The status and output of a command between its tags. The kernel can write in
/// the middle of any line, its own text up to a newline, so what follows a tag
/// on its line may not be the shell's: "QExBEGIN[   64.5] audit: ..." and
/// "QExEND 0[   64.5] audit: ...". A status with no digit to it is no answer,
/// never a failed command.
fn answer(text: &str, tag: &str) -> Result<(i32, String)> {
    let not_ready = |why: &str| Error::timeout("serial_not_ready", why);
    let (begin, end) = (format!("{tag}BEGIN"), format!("{tag}END "));
    let (Some(b), Some(e)) = (text.find(&begin), text.rfind(&end)) else {
        return Err(not_ready("the serial console did not run the command in time"));
    };
    let from = text[b..].find('\n').map_or(text.len(), |n| b + n + 1);
    if e < from {
        return Err(not_ready("the serial console answered out of order"));
    }
    let status = &text[e + end.len()..];
    let digits = status.find(|c: char| !c.is_ascii_digit()).unwrap_or(status.len());
    match status[..digits].parse() {
        Ok(rc) => Ok((rc, text[from..e].to_string())),
        Err(_) => Err(not_ready("the serial console gave no status for the command")),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether the console is at a login prompt: a "login:" after the last shell
/// prompt. Not the last line's end, because Legacy units also write Engine's
/// output to the console, and on Prime 4 1.3.3 it runs on from the prompt on
/// the same line ("buildroot login: [  536.66] start_legacy_engine.sh...").
fn wants_login(seen: &str) -> bool {
    let login = seen.rfind("login:");
    let shell = seen.rfind("# ").max(seen.rfind("$ "));
    login.is_some_and(|l| shell.is_none_or(|p| l > p))
}

/// The part of a session's console log that is this boot's. It runs on across the
/// guest's reboots, and between the reset and the kernel's first line only where
/// it was at the reset tells the old boot's prompt from this one's.
fn this_boot<'a>(r: &Record, log: &'a [u8]) -> &'a [u8] {
    &log[(r.reset_log as usize).min(log.len())..]
}

/// Whether this boot has put a login or shell prompt on the console. Only the last
/// kernel's part of the log counts.
fn prompt_seen(log: &str) -> bool {
    let boot = &log[log.rfind("Booting Linux on").unwrap_or(0)..];
    boot.contains("login:") || boot.lines().last().is_some_and(|l| l.trim_end().ends_with('#'))
}

/// Whether the guest's console has shown a prompt in this boot. A restored
/// session's log starts empty, so until it resets its snapshot says.
pub fn prompt_shown(r: &Record) -> bool {
    r.restored().is_some_and(|v| v.prompt_seen)
        || fs::read(&r.paths.serial_log).is_ok_and(|l| prompt_seen(&String::from_utf8_lossy(this_boot(r, &l))))
}

/// How long a console says nothing before it is tried without a prompt.
const CONSOLE_QUIET: Duration = Duration::from_secs(30);

/// Whether to type at a console whose log for this boot is this and has not grown
/// for `quiet`. An empty log is a guest not yet booted, unless it `ran` before:
/// restored, it said it all to its origin, and after a reset that was seen late
/// what it said counts as the old boot's.
fn may_type(log: &[u8], quiet: Duration, ran: bool) -> bool {
    prompt_seen(&String::from_utf8_lossy(log)) || ((ran || !log.is_empty()) && quiet >= CONSOLE_QUIET)
}

/// Which boot the console is in: the resets so far, and where the last kernel began
/// in the log, which shows one whose event was missed.
fn console_boot(r: &Record, attempt: Option<u32>) -> Result<(u32, Option<usize>)> {
    let now = still(r, attempt)?;
    let log = fs::read(&r.paths.serial_log).unwrap_or_default();
    let mark = b"Booting Linux on";
    Ok((now.resets, log.windows(mark.len()).rposition(|w| w == mark)))
}

/// Wait, typing nothing, until the guest has shown a prompt. What is typed before
/// the getty opens the UART waits in QEMU, and with more than the FIFO holds the
/// console can stay deaf for that boot: ACVG 3.11.0 and JC11S 5.4.0 under TCG
/// never echoed a byte when prepared from QEMU's start, and logged in at once
/// when left alone until the prompt. A console gone quiet for CONSOLE_QUIET
/// without a prompt this knows is tried anyway, and so is one with no log.
fn await_prompt(r: &Record, attempt: Option<u32>, deadline: Instant) -> Result<()> {
    let mut size = 0;
    let mut changed = Instant::now();
    while Instant::now() < deadline {
        // Each time as it is now: the guest may reboot while this waits.
        let r = &still(r, attempt)?;
        if r.restored().is_some_and(|v| v.prompt_seen) {
            return Ok(());
        }
        let Ok(log) = std::fs::read(&r.paths.serial_log) else {
            return Ok(());
        };
        let log = this_boot(r, &log);
        if log.len() != size {
            size = log.len();
            changed = Instant::now();
        }
        if may_type(log, changed.elapsed(), r.restored().is_some() || r.resets > 0) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())));
    }
    Err(Error::timeout(
        "serial_not_ready",
        format!("session {} showed no prompt on its serial console in time", r.id),
    ))
}

/// What would fail the same way again, however often the console is tried.
const FINAL: &[&str] = &["sshd_failed", "console_echo_on"];

/// What is tried again, since a garbled line can be the reason, and is the
/// answer when it was still so at the end.
const TOLD: &[&str] = &["origin_access_kept", "host_key_garbled"];

/// Log in on the serial console and do `work` there, from the login again
/// whenever the console gave no usable answer: it may not be up yet, and a
/// kernel message can land in the middle of any output. With `wake`, what the
/// console was left with is ended first, on the first try only: Legacy's
/// busybox getty exits on Ctrl-C, and would again each time it came back.
fn on_console<T>(
    r: &Record,
    attempt: Option<u32>,
    deadline: Instant,
    mut wake: bool,
    mut work: impl FnMut(&mut Console) -> Result<T>,
) -> Result<(Console, T, u128)> {
    let started = Instant::now();
    let told = |e: &Error| TOLD.contains(&e.code.as_str());
    let mut last_err: Option<Error> = None;
    let mut ready = None;
    while Instant::now() < deadline {
        // Once for each boot, since the guest may have rebooted since the last try.
        let boot = console_boot(r, attempt)?;
        if ready != Some(boot) {
            match await_prompt(r, attempt, deadline) {
                Ok(()) => ready = Some(console_boot(r, attempt)?),
                Err(_) if last_err.is_some() && Instant::now() >= deadline => break,
                Err(e) => return Err(e),
            }
        }
        match Console::connect(&r.paths.serial).and_then(|mut c| {
            if std::mem::take(&mut wake) {
                c.wake(deadline)?;
            }
            c.login(deadline)?;
            // The newline a login begins with is all a guest that reset just now
            // has been sent.
            if Some(console_boot(r, attempt)?) != ready {
                return Err(Error::timeout("serial_not_ready", "the guest reset during the login"));
            }
            let done = work(&mut c)?;
            Ok((c, done))
        }) {
            Ok((c, done)) => return Ok((c, done, started.elapsed().as_millis())),
            Err(e) if FINAL.contains(&e.code.as_str()) => return Err(e),
            // A try the deadline cut short says only that, and not over why the
            // ones before it failed.
            Err(_) if Instant::now() >= deadline && last_err.as_ref().is_some_and(told) => {}
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())));
    }
    if let Some(e) = last_err.take_if(|e| told(e)) {
        return Err(e);
    }
    Err(Error::timeout(
        "serial_not_ready",
        format!("session {}'s serial console did not give a shell in time", r.id),
    )
    .with_details(json!({ "last_error": last_err })))
}

/// Whether the session, and the restore attempt this works for, still goes on.
fn still(r: &Record, attempt: Option<u32>) -> Result<Record> {
    let now = session::read_record(&r.paths.dir)?;
    if session::effective_state(&now).terminal() {
        return Err(session_over(r));
    }
    if attempt.is_some() {
        in_attempt(&now, attempt)?;
    }
    Ok(now)
}

/// An attempt is over once another has begun, it has ended or its QEMU has, or
/// the session was asked to stop. The supervisor waits for whatever still works
/// on one, and says failed first so that it does not wait long.
fn in_attempt(r: &Record, attempt: Option<u32>) -> Result<()> {
    let last = r.restore.as_ref().and_then(|v| v.attempts.last());
    if r.stop_requested_at.is_none() && last.is_some_and(|a| Some(a.number) == attempt && a.result == "running") {
        return Ok(());
    }
    Err(Error::conflict("attempt_over", "this restore attempt has ended"))
}

fn session_over(r: &Record) -> Error {
    Error::new(
        Status::GuestFailure,
        "session_ended",
        format!("session {} is no longer running", r.id),
    )
}

/// Refused while a snapshot is being made: the guest is paused, and what it is
/// asked to do could land in the snapshot.
pub fn not_busy(r: &Record) -> Result<()> {
    match &r.operation {
        None => Ok(()),
        Some(o) => Err(Error::conflict(
            "session_busy",
            format!("a snapshot of session {} is being made ({})", r.id, o.name),
        )
        .with_details(json!({ "operation": o }))),
    }
}

/// `running` for whoever works on the session: the supervisor on one of its
/// restore attempts, whose session is still starting, or anyone else.
pub fn running_for(r: &Record, attempt: Option<u32>) -> Result<()> {
    if attempt.is_none() {
        return running(r);
    }
    match session::effective_state(r) {
        SessionState::Starting | SessionState::Running => in_attempt(r, attempt),
        _ => running(r),
    }
}

/// A running session or why it is not one.
pub fn running(r: &Record) -> Result<()> {
    match session::effective_state(r) {
        SessionState::Running => not_busy(r),
        s if s.terminal() => Err(session_over(r)),
        s => Err(Error::conflict(
            "session_not_running",
            format!("session {} is {s:?}, not running", r.id),
        )),
    }
}

/// The session's own client key, made on first use.
fn session_key(r: &Record) -> Result<PathBuf> {
    session::private_dir(&r.paths.ssh)?;
    let key = r.paths.ssh.join("id_ed25519");
    if !key.exists() {
        ssh_keygen(&key, &format!("qengine-{}", r.id))?;
    }
    Ok(key)
}

fn ssh_keygen(key: &Path, comment: &str) -> Result<()> {
    let out = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", comment, "-f"])
        .arg(key)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::unsupported("ssh_keygen_missing", format!("running ssh-keygen: {e}")))?;
    if !out.status.success() {
        return Err(Error::internal(
            "ssh_keygen_failed",
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// One cheap command, to see whether SSH works with these settings now.
fn ssh_works(r: &Record, t: &SshTarget, wait: Duration) -> std::result::Result<String, Error> {
    let out = run(r, t, "cat /proc/sys/kernel/random/boot_id", Instant::now() + wait, 4096)?;
    if out.exit_code == 0 {
        Ok(out.stdout.trim().to_string())
    } else {
        Err(Error::new(Status::GuestFailure, "probe_failed", out.stderr))
    }
}

#[derive(Debug, Serialize)]
pub struct Probe {
    pub ssh: Value,
    pub serial: Value,
}

/// What access the guest gives now, starting nothing: whether the recorded or
/// given SSH settings get in, and whether the serial socket takes a connection.
pub fn probe(r: &Record, identity: Option<&Path>, wait: Duration) -> Result<Probe> {
    running(r)?;
    let target = match identity {
        Some(i) => Some(SshTarget::session(
            r,
            std::path::absolute(i).unwrap_or(i.to_path_buf()),
            false,
        )?),
        None => SshTarget::from_record(r).ok(),
    };
    let ssh = match &target {
        None => json!({ "accepted": false, "reason": "access_not_prepared" }),
        Some(t) => match ssh_works(r, t, wait) {
            Ok(boot) => json!({ "accepted": true, "boot_id": boot, "identity": t.identity, "pinned": t.pinned }),
            Err(e) => json!({ "accepted": false, "reason": e.code, "message": e.message }),
        },
    };
    let serial = match UnixStream::connect(&r.paths.serial) {
        Ok(_) => json!({ "connectable": true }),
        Err(e) => json!({ "connectable": false, "message": e.to_string() }),
    };
    Ok(Probe { ssh, serial })
}

#[derive(Debug, Serialize)]
pub struct Prepared {
    /// How the guest journal reaches the host: virtio, ssh or none.
    pub journal: String,
    /// The access method now recorded: session_sshd or existing.
    pub method: String,
    /// False when SSH already worked and nothing was started.
    pub started_sshd: bool,
    /// Whether this call configured the guest's network interface, as
    /// `access.nic` then says.
    pub configured_nic: bool,
    pub boot_id: Option<String>,
    pub serial_ready_ms: Option<u128>,
    pub elapsed_ms: u128,
    pub access: Access,
    /// On a guest restored from a snapshot: whether this call took it over
    /// from the origin, and its clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored: Option<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct PrepareRequest<'a> {
    pub timeout: Duration,
    /// A key the guest already accepts.
    pub identity: Option<&'a Path>,
    /// Set a restored guest's clock from the host's.
    pub set_clock: bool,
    /// The restore attempt the supervisor prepares, None for anyone else.
    pub attempt: Option<u32>,
}

/// Record how to reach the guest.
fn record_access(
    r: &Record,
    attempt: Option<u32>,
    t: &SshTarget,
    method: &str,
    boot: Option<String>,
    journal: &str,
    nic: Option<Nic>,
) -> Result<Access> {
    let access = access_of(t, method, boot.clone(), journal, nic);
    let a = access.clone();
    session::update_attempt(&r.paths, attempt, |r| {
        if let Some(b) = &boot {
            r.saw_boot(b);
        }
        r.event(format!("guest access: {method}"));
        r.access = Some(a);
    })?;
    Ok(access)
}

fn access_of(t: &SshTarget, method: &str, boot: Option<String>, journal: &str, nic: Option<Nic>) -> Access {
    Access {
        journal: journal.to_string(),
        nic,
        method: method.to_string(),
        user: t.user.clone(),
        identity: t.identity.clone(),
        known_hosts: t.known_hosts.clone(),
        host_key_pinned: t.pinned,
        boot_id: boot,
        prepared_at: session::now(),
    }
}

/// Make SSH into the guest work for this boot. With `identity`, a key the guest
/// already accepts is used and nothing is started; it fails if that key does
/// not get in. A guest still running from a snapshot is taken over from its
/// origin first, once, whichever way in is asked for.
pub fn prepare(repo: &Repo, id: &str, req: PrepareRequest) -> Result<Prepared> {
    let started = Instant::now();
    let deadline = started + req.timeout;
    let r = session::find(repo, id)?;
    running_for(&r, req.attempt)?;
    let Some(restore) = r.restored() else {
        if req.set_clock {
            return Err(Error::invalid(
                "not_restored",
                format!("--set-clock is for a guest resumed from a snapshot, and session {id}'s booted"),
            ));
        }
        return prepare_boot(&r, &req, started, deadline);
    };
    if restore.rekeyed_at.is_none() {
        return prepare_restored(&r, &req, started, deadline);
    }
    let mut p = prepare_boot(&r, &req, started, deadline)?;
    let t = SshTarget::from_record(&session::find(repo, id)?)?;
    let look = clock_look(&r, &t, deadline)?;
    let mut clock = record_clock(&r, req.attempt, &look)?;
    // One asked for at start and not done by the first prepare still is.
    if req.set_clock || (r.options.set_clock && clock.set.is_none()) {
        clock = set_clock(&r, &t, &look, req.attempt, deadline)?;
    }
    p.restored = Some(json!({ "rekeyed": false, "clock": clock }));
    p.elapsed_ms = started.elapsed().as_millis();
    Ok(p)
}

/// The ordinary path: a guest that booted in this session, or one already taken
/// over from its origin.
fn prepare_boot(r: &Record, req: &PrepareRequest, started: Instant, deadline: Instant) -> Result<Prepared> {
    let (timeout, attempt) = (req.timeout, req.attempt);
    // A guest that already lets us in needs nothing started.
    if let Some(i) = req.identity {
        session::private_dir(&r.paths.ssh)?;
        let t = SshTarget::session(r, std::path::absolute(i).unwrap_or(i.to_path_buf()), false)?;
        let boot = ssh_works(r, &t, Duration::from_secs(10).min(timeout))?;
        let access = record_access(r, attempt, &t, "existing", Some(boot.clone()), "none", None)?;
        return Ok(Prepared {
            journal: access.journal.clone(),
            method: "existing".into(),
            started_sshd: false,
            configured_nic: false,
            boot_id: Some(boot),
            serial_ready_ms: None,
            elapsed_ms: started.elapsed().as_millis(),
            access,
            restored: None,
        });
    }
    if let Ok(t) = SshTarget::from_record(r)
        && let Ok(boot) = ssh_works(r, &t, Duration::from_secs(5).min(timeout))
    {
        let mut access = r.access.clone().expect("from_record checked it");
        if access.method == "session_sshd" {
            let journal = start_journal(r, &t, &boot, journal_from(r).as_deref(), deadline);
            if journal == "none" && gone(r, &t, &boot) {
                return prepare_next_boot(r, req, started, deadline);
            }
            if journal != access.journal || access.boot_id.as_deref() != Some(boot.as_str()) {
                access = record_access(
                    r,
                    attempt,
                    &t,
                    &access.method,
                    Some(boot.clone()),
                    &journal,
                    access.nic.clone(),
                )?;
            }
        }
        return Ok(Prepared {
            journal: access.journal.clone(),
            method: access.method.clone(),
            started_sshd: false,
            configured_nic: false,
            boot_id: Some(boot),
            serial_ready_ms: None,
            elapsed_ms: started.elapsed().as_millis(),
            access,
            restored: None,
        });
    }

    let key = session_key(r)?;
    let pubkey = read_pubkey(&key)?;
    let waited = Instant::now();
    let mut serial_ms = 0;
    let (console, host_key, _) = on_console(r, attempt, deadline, false, |c| {
        // Something short first, which says soon whether there is a shell.
        c.run("true", soon(deadline, 8))?;
        serial_ms = waited.elapsed().as_millis();
        let (rc, out) = c.run(&sshd_script(&pubkey, None), deadline)?;
        started_sshd(rc, &out)
    })?;
    let target = SshTarget::session(r, key, true)?;
    pin_host_key(&target, &host_key)?;
    // Let go of the console: while a client is connected and not reading, a
    // guest that logs to it fills the socket, and QEMU then stops until it is
    // read, its port forwards included. Prime 4 1.3.3's Engine does within
    // seconds, and SSH then never gets in. With no client QEMU keeps only the
    // log.
    drop(console);
    let (boot, nic) = ssh_in(r, &target, attempt, deadline)?;
    let journal = start_journal(r, &target, &boot, journal_from(r).as_deref(), deadline);
    if journal == "none" && gone(r, &target, &boot) {
        return prepare_next_boot(r, req, started, deadline);
    }
    // An interface configured earlier in this boot is still that.
    let kept = r
        .access
        .as_ref()
        .filter(|a| a.boot_id.as_deref() == Some(boot.as_str()))
        .and_then(|a| a.nic.clone());
    let access = record_access(
        r,
        attempt,
        &target,
        "session_sshd",
        Some(boot.clone()),
        &journal,
        nic.clone().or(kept),
    )?;
    Ok(Prepared {
        journal: access.journal.clone(),
        method: "session_sshd".into(),
        started_sshd: true,
        configured_nic: nic.is_some(),
        boot_id: Some(boot),
        serial_ready_ms: Some(serial_ms),
        elapsed_ms: started.elapsed().as_millis(),
        access,
        restored: None,
    })
}

/// Whether SSH no longer reaches this boot of the guest. A JC11S 5.4.0 that was
/// already on its way down let SSH in once more and then answered nothing, and
/// access was reported for a boot that was over.
fn gone(r: &Record, t: &SshTarget, boot: &str) -> bool {
    !ssh_works(r, t, Duration::from_secs(10)).is_ok_and(|b| b == boot)
}

/// prepare_boot again, for the boot the guest is on its way to.
fn prepare_next_boot(r: &Record, req: &PrepareRequest, started: Instant, deadline: Instant) -> Result<Prepared> {
    if Instant::now() >= deadline {
        return Err(Error::timeout(
            "guest_access_timeout",
            "the guest stopped answering over SSH while access was being prepared, as when it reboots",
        ));
    }
    prepare_boot(&still(r, req.attempt)?, req, started, deadline)
}

fn read_pubkey(key: &Path) -> Result<String> {
    let p = key.with_extension("pub");
    fs::read_to_string(&p).map_err(|e| Error::io("reading", &p, e))
}

/// The script that starts the session's sshd and prints its host key.
///
/// The guest makes its own host key under /run; its public half comes back
/// over the console and is the only key the host will accept. After a restore
/// the key is there already, and `sent` is its public half. sshd runs as
/// a transient unit without default dependencies where systemd-run exists:
/// started from the console it would sit in the login session, which a
/// poweroff stops first, and the journal follower would lose the launcher's
/// last lines (seen on JP24 5.3.0). Engine OS's sshd does not use PAM, so
/// its connections stay in that unit. Legacy firmware (Prime 4 1.4.1) runs
/// its own sshd on port 22 with root limited to keys it does not know, so
/// that is stopped for this boot first, as scripts/test/sshd.sh does; the
/// next boot starts it again.
fn sshd_script(pubkey: &str, sent: Option<&str>) -> String {
    let host_key = match sent {
        None => "{ [ -f host_key ] || ssh-keygen -q -t ed25519 -N '' -f host_key >/dev/null 2>&1 || \
                 { cp /etc/ssh/ssh_host_ed25519_key host_key && cp /etc/ssh/ssh_host_ed25519_key.pub host_key.pub; }; }"
            .to_string(),
        Some(p) => format!("[ -s host_key ] && printf '%s\\n' {} > host_key.pub", shell_quote(p)),
    };
    format!(
        "( umask 077; mkdir -p /run/sshd {d} && cd {d} && printf '%s\\n' {pk} > authorized_keys && \
         {host_key} && \
         {{ [ -f sshd.pid ] && kill \"$(cat sshd.pid)\" 2>/dev/null; systemctl stop qengine-sshd 2>/dev/null; \
         systemctl stop sshd.socket sshd.service 2>/dev/null; \
         systemctl reset-failed qengine-sshd 2>/dev/null; true; }} && \
         a=\"-h {d}/host_key -o AuthorizedKeysFile={d}/authorized_keys -o PidFile={d}/sshd.pid\" && \
         if command -v systemd-run >/dev/null 2>&1; then \
         systemd-run -q --unit=qengine-sshd -p DefaultDependencies=no /usr/sbin/sshd -D $a && sleep 1 && \
         systemctl -q is-active qengine-sshd; else /usr/sbin/sshd $a; fi && \
         printf 'qengine-hostkey %s\\n' \"$(cat host_key.pub)\" )",
        d = GUEST_DIR,
        pk = shell_quote(pubkey.trim()),
    )
}

/// The host key sshd_script printed, once sshd runs with it.
fn started_sshd(rc: i32, out: &str) -> Result<String> {
    if rc != 0 {
        return Err(Error::new(
            Status::GuestFailure,
            "sshd_failed",
            format!("starting sshd in the guest failed ({rc}): {}", out.trim()),
        ));
    }
    // A kernel message in the middle of the line, which begins with "[", would be
    // pinned as part of the key and SSH never get in.
    let whole = |k: &&str| {
        let mut words = k.split_whitespace();
        let kind = words
            .next()
            .is_some_and(|w| w.starts_with("ssh-") && w.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        kind && words
            .next()
            .is_some_and(|w| w.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)))
    };
    out.lines()
        .find_map(|l| l.trim().strip_prefix("qengine-hostkey "))
        .map(str::trim)
        .filter(whole)
        .map(str::to_string)
        .ok_or_else(|| {
            Error::new(
                Status::GuestFailure,
                "host_key_garbled",
                format!(
                    "sshd runs in the guest, but its host key did not arrive whole: {}",
                    out.trim()
                ),
            )
        })
}

/// Accept only this host key from the session's guest.
fn pin_host_key(target: &SshTarget, host_key: &str) -> Result<()> {
    let line = format!(
        "{} {}\n",
        target.alias,
        host_key.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
    );
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&target.known_hosts)
        .and_then(|mut f| f.write_all(line.as_bytes()))
        .map_err(|e| Error::io("writing", &target.known_hosts, e))
}

/// Wait for SSH with these settings, giving the guest's interface an address
/// over the console if it has none. The boot, and the interface if this
/// configured it.
fn ssh_in(r: &Record, target: &SshTarget, attempt: Option<u32>, deadline: Instant) -> Result<(String, Option<Nic>)> {
    let mut last = None;
    let mut nic = None;
    let mut check_route: Option<Instant> = None;
    while Instant::now() < deadline {
        if attempt.is_some() {
            still(r, attempt)?;
        }
        match ssh_works(
            r,
            target,
            Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())),
        ) {
            Ok(boot) => return Ok((boot, nic)),
            Err(e) => last = Some(e),
        }
        // Only once SSH has failed, so a guest whose own network works is
        // never touched, and again while it fails, since the application can
        // take the interface down at any moment while it starts. Not after
        // every failure: a command takes seconds on a console Engine logs to.
        let now = Instant::now();
        let due = check_route.is_none_or(|t| now >= t);
        if due {
            match bring_up_nic(r, deadline) {
                Ok(Some(n)) => {
                    let _ = session::update_attempt(&r.paths, attempt, |r| {
                        r.event(format!(
                            "guest NIC {} configured over the serial console: {}{}",
                            n.interface.as_deref().unwrap_or("?"),
                            n.address,
                            if n.gateway.is_empty() {
                                String::new()
                            } else {
                                format!(" via {}", n.gateway)
                            }
                        ))
                    });
                    nic = Some(n);
                }
                Ok(None) => check_route = Some(Instant::now() + ROUTE_RECHECK),
                // A console that gave no answer, or one a kernel message
                // broke, is asked again sooner than one that showed a route.
                Err(_) => check_route = Some(Instant::now() + ROUTE_RECHECK / 3),
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(Error::timeout(
        "guest_access_timeout",
        "sshd started in the guest but SSH did not get in before the timeout",
    )
    .with_details(json!({ "last_error": last, "nic": nic })))
}

// ---- after a restore -------------------------------------------------------

/// run_secret's script's status when it could not turn the echo off.
const NO_ECHO_OFF: i32 = 90;

/// The first command a restored guest is given: the origin's keys go, then its
/// sshd with every connection it holds, so from here its key gets nothing,
/// whatever fails later. SIGKILL to the whole unit, since a plain stop waits for
/// a follower or shell to end by itself. Without systemd-run (Legacy) sshd is no
/// unit, and only /proc finds it and its connections. `own` leaves the guest's
/// own sshd listening, which --identity goes in through, by the path in its
/// command line; a connection's says "sshd: root@notty". Short enough that the
/// console takes it as one line, with nothing sent before it.
fn end_origin_script(own: bool) -> String {
    let (stop, kill) = if own {
        (
            "",
            "case $(tr '\\0' ' ' <$p/cmdline) in *run/qengine*) ;; */sshd*) continue;; esac; kill -9 ${p##*/}",
        )
    } else {
        (" sshd.socket sshd.service", "kill -9 ${p##*/}")
    };
    format!(
        "{{ rm -rf {GUEST_DIR}; systemctl kill -s KILL qengine-sshd; systemctl stop qengine-sshd{stop}; \
         for p in /proc/[0-9]*; do case $(readlink $p/exe) in */sshd*) {kill};; esac; done; \
         }} 2>/dev/null; [ ! -e {GUEST_DIR} ]"
    )
}

/// The script behind run_secret that takes the host key: a line of the host's
/// randomness, then the key's lines, then the digest of what arrived. The
/// randomness goes to /dev/urandom, since every copy of a snapshot resumes with
/// the same kernel generator; that mixes it in at the next reseed, up to a
/// minute later.
fn receive_key_script() -> String {
    format!(
        "umask 077; mkdir -p {GUEST_DIR} && cd {GUEST_DIR} && : > host_key && stty -echo || exit {NO_ECHO_OFF}; \
         trap 'stty echo; exit 91' HUP INT TERM; n=0; \
         while echo \"$1-$n-\"; read -r l; do case $l in \": $1\") break;; esac; \
         if [ $n = 0 ]; then echo \"$l\" > /dev/urandom; else printf '%s\\n' \"$l\" >> host_key; fi; \
         n=$((n+1)); done; stty echo; echo \"host_key=$(sha256sum < host_key)\""
    )
}

/// A key pair for the guest's sshd, made on the host and left nowhere on it:
/// the private half as text, and the public half. Two copies of a snapshot
/// could make the same one in the guest.
fn host_key_pair(r: &Record) -> Result<(String, String)> {
    session::private_dir(&r.paths.ssh)?;
    let path = r.paths.ssh.join(format!("host-{}", nonce()));
    let made = ssh_keygen(&path, "qengine").and_then(|_| {
        let private = fs::read_to_string(&path).map_err(|e| Error::io("reading", &path, e))?;
        Ok((private, read_pubkey(&path)?.trim().to_string()))
    });
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(path.with_extension("pub"));
    made
}

/// 32 bytes of the host's randomness, in hex.
fn host_randomness() -> Result<String> {
    let mut b = [0u8; 32];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| Error::io("reading", Path::new("/dev/urandom"), e))?;
    Ok(hex(&b))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Send the host key to the guest without the console echoing it, so it is in
/// no serial log, and check that all of it arrived.
fn send_host_key(console: &mut Console, private: &str, deadline: Instant) -> Result<()> {
    let mut lines = vec![host_randomness()?];
    lines.extend(private.lines().map(str::to_string));
    let (rc, out) = console.run_secret(&receive_key_script(), &lines, deadline)?;
    let want = hex(&Sha256::digest(
        private.lines().map(|l| format!("{l}\n")).collect::<String>(),
    ));
    if rc == 0 && out.contains(&format!("host_key={want}")) {
        return Ok(());
    }
    Err(Error::new(
        Status::GuestFailure,
        "host_key_garbled",
        format!("the host key did not reach the guest whole ({rc})"),
    ))
}

/// Try a guest command again when the connection failed, a few times.
fn retried<T>(deadline: Instant, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut left = 3;
    loop {
        left -= 1;
        match f() {
            Err(e)
                if left > 0
                    && Instant::now() < deadline
                    && matches!(e.status, Status::TransportFailure | Status::Timeout) =>
            {
                std::thread::sleep(Duration::from_millis(500));
            }
            done => return done,
        }
    }
}

fn soon(deadline: Instant, secs: u64) -> Instant {
    deadline.min(Instant::now() + Duration::from_secs(secs))
}

/// Take a restored guest over from its origin and give it access of its own.
///
/// SSH may work at once, and says nothing: it is the origin's sshd, with the
/// origin's key, in every copy of the snapshot. So the console comes first, and
/// what the origin left there is cleared before anything is typed.
fn prepare_restored(r: &Record, req: &PrepareRequest, started: Instant, deadline: Instant) -> Result<Prepared> {
    let attempt = req.attempt;
    let restore = r.restored().expect("prepare checked it");
    // Refused before the origin's access is ended, like the rest below that
    // needs nothing of the guest.
    let given = req
        .identity
        .map(|i| {
            session::private_dir(&r.paths.ssh)?;
            SshTarget::session(r, std::path::absolute(i).unwrap_or(i.to_path_buf()), false)
        })
        .transpose()?;
    let keys = match &given {
        Some(_) => None,
        None => {
            let key = session_key(r)?;
            let pubkey = read_pubkey(&key)?;
            Some((SshTarget::session(r, key, true)?, pubkey, host_key_pair(r)?))
        }
    };
    let (console, _, serial_ms) = on_console(r, attempt, deadline, true, |c| {
        let (rc, out) = c.run(&end_origin_script(given.is_some()), soon(deadline, 45))?;
        if rc != 0 {
            return Err(Error::new(
                Status::GuestFailure,
                "origin_access_kept",
                format!("ending the origin's access returned {rc}: {}", out.trim()),
            ));
        }
        let Some((_, pubkey, (private, public))) = &keys else {
            return Ok(());
        };
        send_host_key(c, private, soon(deadline, 60))?;
        let (rc, out) = c.run(&sshd_script(pubkey, Some(public)), soon(deadline, 60))?;
        // The host knows the key it sent, however the guest's copy printed.
        if rc != 0 {
            started_sshd(rc, &out).map(drop)
        } else {
            Ok(())
        }
    })?;
    // As in prepare_boot: a console held and not read stops the guest.
    drop(console);
    let (target, method) = match (&given, &keys) {
        (Some(t), _) => (t.clone(), "existing"),
        (None, Some((t, _, (_, public)))) => {
            pin_host_key(t, public)?;
            (t.clone(), "session_sshd")
        }
        (None, None) => unreachable!("one of them was made"),
    };
    let (boot, mut nic) = ssh_in(r, &target, attempt, deadline)?;
    let mut before = restore.nic.clone();
    if restore.network_changed.is_some() {
        // Where the guest's own network is off, as MPC Sample's, nothing asked
        // for an address when the cable was put back, and what was configured
        // by hand is the other network's.
        before = None;
        if nic.is_none() {
            nic = retried(deadline, || readdress(r, &target, soon(deadline, 30)))?;
        }
    }

    let guest = retried(deadline, || identity::probe(r, &target, None, soon(deadline, 20)))?;
    let manifest = identity::manifest_check(
        &identity::session_manifest(r),
        &guest.manifest,
        r.identity["instance_build"]["build_id"].as_str(),
    );
    if identity::manifest_bad(&manifest) {
        let m = manifest.clone();
        session::update_attempt(&r.paths, attempt, |r| {
            r.event("the restored guest is not the instance's build");
            if let Some(v) = &mut r.restore {
                v.manifest = m;
            }
        })?;
        return Err(Error::new(
            Status::GuestFailure,
            "manifest_mismatch",
            format!(
                "the restored guest is not the build session {} is for: {}",
                r.id,
                manifest["detail"].as_str().unwrap_or("")
            ),
        )
        .with_details(manifest));
    }

    let baseline_cursor = restore.baseline.as_ref().map(|b| b.journal_cursor.as_str());
    let cursor = retried(deadline, || {
        end_origin_journal(r, &target, baseline_cursor, soon(deadline, 30))
    })?;
    // What the origin's follower wrote to this session's stream since the
    // guest resumed is its own idea of where to start. QEMU appends, so the
    // next entry goes to the beginning.
    if let Ok(f) = fs::OpenOptions::new().write(true).open(&r.paths.diag_log) {
        f.set_len(0).map_err(|e| Error::io("emptying", &r.paths.diag_log, e))?;
    }
    let journal = start_journal(r, &target, &boot, cursor.as_deref(), deadline);

    let look = clock_look(r, &target, deadline)?;
    let (resume, resume_max) = (resume_uptime(r, &look), resume_uptime_max(r, &look));
    let configured_nic = nic.is_some();
    let access = access_of(&target, method, Some(boot.clone()), &journal, nic.or(before));
    let (a, b, origin) = (access.clone(), boot.clone(), restore.origin_session.clone());
    let saved = restore.baseline.as_ref().map(|b| b.boot_id.clone());
    let rec = session::update_attempt(&r.paths, attempt, |r| {
        match r.boots.iter_mut().find(|x| x.boot_id == b) {
            Some(x) => {
                x.inherited = true;
                x.origin_session = Some(origin.clone());
            }
            // Not the boot the snapshot holds, so one of this session's own.
            None if saved.is_some_and(|s| s != b) => r.saw_boot(&b),
            None => r.boots.push(Boot {
                boot_id: b,
                first_seen: session::now(),
                inherited: true,
                origin_session: Some(origin.clone()),
            }),
        }
        r.event(format!("guest access: {method}, session {origin}'s ended"));
        r.access = Some(a);
        let snapshots = r.snapshots.clone();
        if let Some(v) = &mut r.restore {
            v.rekeyed_at = Some(session::now());
            v.manifest = manifest;
            v.journal_cursor = cursor;
            v.resume_uptime_ns = resume;
            v.resume_uptime_max_ns = resume_max;
            note_offset(&mut v.clock, &snapshots, look.offset_ms, &session::now());
        }
    })?;
    // Last, so a clock that cannot be set leaves the access recorded.
    let clock = if req.set_clock || r.options.set_clock {
        set_clock(r, &target, &look, attempt, deadline)?
    } else {
        rec.restore.map(|v| v.clock).unwrap_or_default()
    };
    Ok(Prepared {
        journal,
        method: method.into(),
        started_sshd: given.is_none(),
        configured_nic,
        boot_id: Some(boot),
        serial_ready_ms: Some(serial_ms),
        elapsed_ms: started.elapsed().as_millis(),
        access,
        restored: Some(json!({ "rekeyed": true, "clock": clock })),
    })
}

/// Stop the origin's journal follower and return where this session's starts:
/// the baseline's cursor, or the journal's end when there is none.
fn end_origin_journal(r: &Record, t: &SshTarget, from: Option<&str>, deadline: Instant) -> Result<Option<String>> {
    let script = format!(
        "systemctl stop qengine-journal 2>/dev/null; systemctl reset-failed qengine-journal 2>/dev/null; {}; true",
        if from.is_some_and(cursor_ok) {
            "true"
        } else {
            LAST_CURSOR
        }
    );
    let o = run(r, t, &script, deadline, 1 << 16)?;
    let now = o.stdout.lines().find_map(|l| l.strip_prefix("cursor="));
    // A baseline whose look at the journal failed has an empty one.
    let ok = |c: &&str| cursor_ok(c);
    Ok(from.filter(ok).or(now.map(str::trim).filter(ok)).map(str::to_string))
}

/// Print the cursor of the journal's last entry as `cursor=...`.
const LAST_CURSOR: &str =
    "journalctl -n 1 -o cat --show-cursor --no-pager 2>/dev/null | sed -n 's/^-- cursor: /cursor=/p'";

/// What journald makes a cursor of, so one can go into a guest command.
fn cursor_ok(c: &str) -> bool {
    !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric() || b"=;".contains(&b))
}

/// Where the journal sent to the host starts in a guest still running from a
/// snapshot, None for its beginning. For the boot in `access`.
pub fn journal_from(r: &Record) -> Option<String> {
    let v = r.restored().filter(|v| v.rekeyed_at.is_some())?;
    v.journal_cursor.clone().filter(|c| cursor_ok(c))
}

/// The guest's clocks at one moment.
struct ClockLook {
    uptime_ns: u64,
    /// The host's wall clock then, when the answer had arrived.
    host_ms: i64,
    /// And before it was asked.
    asked_ms: i64,
    /// The guest's wall clock less the host's.
    offset_ms: i64,
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Wait for the wall clock's next second and print it with the uptime. The
/// guest's busybox date has no %N (1.36.1 in MPC 3.11.0, 1.29.3 in Legacy), so
/// only the moment a second begins is known to better than one.
const WALL_CLOCK: &str = "s=$(date +%s); while w=$(date +%s); [ \"$w\" = \"$s\" ]; do :; done; \
     read -r t x < /proc/uptime; echo \"wall=$w $t\"";

/// `/proc/uptime`'s first field in nanoseconds.
fn uptime_ns(s: &str) -> Option<u64> {
    s.trim().parse::<f64>().ok().map(|u| (u * 1e9) as u64)
}

/// WALL_CLOCK's line, with the host's clock when it had arrived.
fn parse_wall(text: &str, asked_ms: i64, host_ms: i64) -> Option<ClockLook> {
    let (w, t) = text.lines().find_map(|l| l.strip_prefix("wall="))?.split_once(' ')?;
    Some(ClockLook {
        uptime_ns: uptime_ns(t)?,
        host_ms,
        asked_ms,
        offset_ms: w.parse::<i64>().ok()? * 1000 - host_ms,
    })
}

/// Read the guest's clocks. The output is timed as it arrives, since reaching
/// the guest takes a second or more under TCG and the answer comes at once.
fn clock_look(r: &Record, t: &SshTarget, deadline: Instant) -> Result<ClockLook> {
    retried(deadline, || {
        let asked = unix_ms();
        let o = run(r, t, WALL_CLOCK, soon(deadline, 20), 4096)?;
        parse_wall(&o.stdout, asked, unix_ms()).ok_or_else(|| {
            Error::new(
                Status::GuestFailure,
                "clock_unread",
                format!("the guest's clock could not be read: {}{}", o.stdout, o.stderr.trim()),
            )
        })
    })
}

/// The guest's uptime when it resumed. Never before the snapshot's own look at
/// it, whatever the host's clock has done since.
fn resume_uptime(r: &Record, now: &ClockLook) -> Option<u64> {
    resume_uptime_at(r, now, now.host_ms)
}

/// The latest it can have resumed at. The guest read its clock at some point while
/// it was being asked, so counting back from before that is never early.
fn resume_uptime_max(r: &Record, now: &ClockLook) -> Option<u64> {
    resume_uptime_at(r, now, now.asked_ms)
}

fn resume_uptime_at(r: &Record, now: &ClockLook, host_ms: i64) -> Option<u64> {
    let v = r.restored()?;
    let before = v.baseline.as_ref().map(|b| b.uptime_ns);
    let since = v
        .resumed_unix_ms
        .map(|m| (host_ms - m as i64).max(0) as u64 * 1_000_000);
    since
        .map(|s| now.uptime_ns.saturating_sub(s))
        .into_iter()
        .chain(before)
        .max()
}

/// A change of the offset smaller than this is how it is measured.
const OFFSET_NOISE_MS: i64 = 1000;

/// Note an offset, and a step nothing else accounts for: neither the journal's
/// entries since the last look, nor a snapshot made since, which holds the
/// guest's clock back while it is paused.
fn note_offset(c: &mut Clock, snapshots: &[SnapshotMade], offset_ms: i64, at: &str) {
    if let (Some(last), Some(then)) = (c.last_offset_ms, c.last_measured_at.clone()) {
        let known: i64 = c.steps.iter().filter(|s| s.at > then).map(|s| s.by_ms).sum();
        let by_ms = offset_ms - last - known;
        let paused = by_ms < 0 && snapshots.iter().any(|s| s.at > then);
        // A step the journal showed only after the last measurement had it: as
        // on a restored MPC Sample 1.4.0, whose timesyncd steps the clock while
        // access is prepared.
        let still = (offset_ms - last).abs() <= OFFSET_NOISE_MS;
        if by_ms.abs() > OFFSET_NOISE_MS && !still && !paused {
            c.steps.push(ClockStep {
                at: at.to_string(),
                by_ms,
                uptime_ms: None,
                source: "measured".into(),
            });
        }
    } else {
        c.offset_ms = Some(offset_ms);
        c.measured_at = Some(at.to_string());
    }
    c.last_offset_ms = Some(offset_ms);
    c.last_measured_at = Some(at.to_string());
}

/// Add the steps the supervisor found in the journal. One a caller asked for
/// shows there too and is not the guest's own, and one already noted because
/// the offset had changed is the same step.
pub fn note_steps(c: &mut Clock, found: Vec<ClockStep>) {
    for s in found {
        if c.set
            .as_ref()
            .is_some_and(|set| session::age_secs(&set.at) < 120 && is_set(set, &s))
        {
            continue;
        }
        if let Some(last) = c.steps.last_mut()
            && last.source == "measured"
            && (last.by_ms - s.by_ms).abs() <= OFFSET_NOISE_MS
        {
            // At the time it was measured: a later one would have the next
            // measurement, whose last offset holds it, count it again.
            let at = std::mem::take(&mut last.at);
            *last = ClockStep { at, ..s };
            continue;
        }
        c.steps.push(s);
    }
}

fn is_set(set: &ClockSet, s: &ClockStep) -> bool {
    s.source == "journal" && (set.after_ms - set.before_ms - s.by_ms).abs() <= OFFSET_NOISE_MS / 2
}

/// Measure the clock again and record it.
fn record_clock(r: &Record, attempt: Option<u32>, look: &ClockLook) -> Result<Clock> {
    let rec = session::update_attempt(&r.paths, attempt, |r| {
        let snapshots = r.snapshots.clone();
        if let Some(v) = &mut r.restore {
            note_offset(&mut v.clock, &snapshots, look.offset_ms, &session::now());
        }
    })?;
    Ok(rec.restore.map(|v| v.clock).unwrap_or_default())
}

/// Look at a restored guest's clock once more, for a step nobody saw.
pub fn check_clock(r: &Record, t: &SshTarget, attempt: Option<u32>, deadline: Instant) -> Result<()> {
    record_clock(r, attempt, &clock_look(r, t, deadline)?).map(drop)
}

/// Step the guest's clock to the host's. `date` takes whole seconds, so the
/// guest waits by its uptime for the moment one begins on the host.
fn set_clock(r: &Record, t: &SshTarget, before: &ClockLook, attempt: Option<u32>, deadline: Instant) -> Result<Clock> {
    let second = (unix_ms() + 2500) / 1000;
    let at_ns = before.uptime_ns as i64 + (second * 1000 - before.host_ms) * 1_000_000;
    let script = format!(
        "a={}; while read -r t x < /proc/uptime; c=${{t%.*}}${{t#*.}}; [ \"$c\" -lt \"$a\" ]; do :; done; \
         date -s \"@$(({second} + (c - a) / 100))\" >/dev/null",
        at_ns / 10_000_000
    );
    let o = run(r, t, &script, soon(deadline, 20), 4096)?;
    if o.exit_code != 0 {
        return Err(Error::new(
            Status::GuestFailure,
            "clock_not_set",
            format!(
                "setting the guest's clock failed ({}): {}",
                o.exit_code,
                o.stderr.trim()
            ),
        ));
    }
    let after = clock_look(r, t, deadline)?;
    let rec = session::update_attempt(&r.paths, attempt, |r| {
        r.event(format!(
            "guest clock set, {} ms off before and {} ms after",
            before.offset_ms, after.offset_ms
        ));
        if let Some(v) = &mut r.restore {
            let set = ClockSet {
                at: session::now(),
                before_ms: before.offset_ms,
                after_ms: after.offset_ms,
            };
            // The supervisor may have found it in the journal already.
            if v.clock.steps.last().is_some_and(|s| is_set(&set, s)) {
                v.clock.steps.pop();
            }
            v.clock.last_offset_ms = Some(after.offset_ms);
            v.clock.last_measured_at = Some(set.at.clone());
            v.clock.set = Some(set);
        }
    })?;
    Ok(rec.restore.map(|v| v.clock).unwrap_or_default())
}

/// QEMU user networking's address for the guest, which its port forwards go
/// to, and its gateway. run_qemu.sh leaves both at QEMU's defaults.
const NIC_ADDRESS: &str = "10.0.2.15/24";
const NIC_GATEWAY: &str = "10.0.2.2";
/// How long a default route seen while SSH fails counts as still there.
const ROUTE_RECHECK: Duration = Duration::from_secs(30);

/// The destination, as /proc/net/route prints it, of the route a working NIC
/// has. By default that is the default route. QEMU's DHCP gives an isolated
/// guest none, so there it is NIC_ADDRESS's own subnet, a route the kernel keeps
/// for as long as the address is set and the interface up.
fn nic_route(isolated: bool) -> &'static str {
    if isolated { "0002000A" } else { "00000000" }
}

/// Whether the guest has that route, in one short line for a slow console.
fn route_check(isolated: bool) -> String {
    format!(
        "grep -Eq '^[^*[:space:]]+[[:space:]]+{}[[:space:]]' /proc/net/route",
        nic_route(isolated)
    )
}

/// Configure the guest's interface over the console if it has no nic_route:
/// what was configured, or None when there was nothing to do. The console is
/// held only for this, and never for the whole of `prepare`'s timeout.
fn bring_up_nic(r: &Record, deadline: Instant) -> Result<Option<Nic>> {
    let isolated = r.network.mode == Mode::Isolated;
    let mut console = Console::connect(&r.paths.serial)?;
    console.login(soon(deadline, 10))?;
    match console.run(&route_check(isolated), soon(deadline, 20))?.0 {
        0 => Ok(None),
        1 => {
            let (rc, out) = console.run(&nic_script(isolated), soon(deadline, 60))?;
            Ok(parse_nic(rc, &out, isolated))
        }
        rc => Err(Error::new(
            Status::GuestFailure,
            "route_unknown",
            format!("looking for the guest's route returned {rc}"),
        )),
    }
}

/// Give a guest that is reached over SSH what its network has now: a default
/// route, or isolated none by way of a gateway that is not there.
fn readdress(r: &Record, t: &SshTarget, deadline: Instant) -> Result<Option<Nic>> {
    let isolated = r.network.mode == Mode::Isolated;
    let script = if isolated {
        format!("ip route del default via {NIC_GATEWAY} 2>/dev/null; :")
    } else {
        nic_script(false)
    };
    let o = run(r, t, &script, deadline, 4096)?;
    Ok(if isolated {
        None
    } else {
        parse_nic(o.exit_code, &o.stdout, false)
    })
}

/// The script's status when it configured the interface. The console can put a
/// kernel message in the middle of what the script prints.
const NIC_CONFIGURED: i32 = 10;

/// Configure QEMU's interface when the guest has no nic_route: MPC Sample
/// has connman power wired networking off each time the application starts
/// (1.4.0), which takes the interface down and its address with it. Only the
/// kernel's interface state changes, nothing in the rootfs, on /data or in
/// connman, whose own setting is kept on /data. Name resolution is left alone.
/// A route still on its way, from a DHCP client that has just started, is
/// given five seconds first. An isolated guest is given no default route: there
/// is nothing behind it, and connections would hang where they now fail at once.
fn nic_script(isolated: bool) -> String {
    let (wanted, gateway) = (
        nic_route(isolated),
        if isolated {
            String::new()
        } else {
            format!("ip route add default via {NIC_GATEWAY} dev \"$i\" 2>/dev/null; ")
        },
    );
    // One line, as everything typed at the console is.
    format!(
        "r() {{ while read -r i d g x; do [ \"$i\" != '*' ] && [ \"$d\" = {wanted} ] && return 0; done < /proc/net/route; return 1; }}; \
         n=0; while ! r && [ $n -lt 5 ]; do n=$((n+1)); sleep 1; done; \
         if r; then echo nic=route; exit 0; fi; \
         i=; for p in /sys/class/net/*; do \
         case \"$(readlink \"$p/device/driver\")\" in */virtio_net) i=${{p##*/}}; break ;; esac; done; \
         if [ -z \"$i\" ]; then echo nic=none; exit 11; fi; \
         ip link set \"$i\" up; \
         ip addr add {NIC_ADDRESS} dev \"$i\" 2>/dev/null; \
         {gateway}\
         if r; then echo \"nic=configured $i\"; exit {NIC_CONFIGURED}; fi; \
         echo nic=failed; exit 12"
    )
}

/// What the script did, when that was to configure the interface.
fn parse_nic(rc: i32, out: &str, isolated: bool) -> Option<Nic> {
    let said = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("nic=configured "))
        .map(str::trim)
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_graphic()));
    (rc == NIC_CONFIGURED || said.is_some()).then(|| Nic {
        interface: said.map(str::to_string),
        address: NIC_ADDRESS.into(),
        gateway: if isolated { "" } else { NIC_GATEWAY }.into(),
    })
}

/// Send the guest journal to the host for the rest of this boot, from its
/// start: over the diagnostics port when the guest has it, where QEMU writes it
/// straight to the session directory, else over SSH, followed by the
/// supervisor. A poweroff takes the network down before the launcher's last
/// lines reach the journal reader, so only the port keeps them (JP24 5.3.0).
/// Runs as a transient unit without default dependencies, so shutdown leaves
/// it until the end. Idempotent within a boot. `from` starts it after an entry
/// instead, and on a new line: a stream cut off mid-line would swallow the
/// first entry.
///
/// Both ways end in the same file, and two writers cut each other's lines to
/// pieces, so there is only ever one: the unit is stopped before `ssh` is the
/// answer, `ssh` stays the answer for its boot, and where neither could be made
/// sure of it is `none`, until the next `access prepare`.
fn start_journal(r: &Record, t: &SshTarget, boot: &str, from: Option<&str>, deadline: Instant) -> String {
    let now = session::read_record(&r.paths.dir).ok().and_then(|r| r.access);
    if now.is_some_and(|a| a.journal == "ssh" && a.boot_id.as_deref() == Some(boot)) {
        return "ssh".into();
    }
    let follow = "exec journalctl -b 0 -o json --no-pager -n all -f";
    // The port opens once at a time.
    let follow = match from {
        Some(c) => format!("exec > $p; echo; {follow} --after-cursor='{c}'"),
        None => format!("{follow} > $p"),
    };
    let script = r#"p=/dev/virtio-ports/org.qengine.diag
if [ ! -e "$p" ]; then
  for n in /sys/class/virtio-ports/*/name; do
    [ "$(cat "$n" 2>/dev/null)" = org.qengine.diag ] && p=/dev/$(basename "$(dirname "$n")")
  done
fi
if [ -e "$p" ] && command -v systemd-run >/dev/null 2>&1; then
  systemctl -q is-active qengine-journal || {
    systemctl reset-failed qengine-journal 2>/dev/null
    systemd-run -q --unit=qengine-journal -p DefaultDependencies=no /bin/sh -c "@FOLLOW@"
  }
  # Under TCG the unit can take a few seconds to be active (Prime 4 1.3.3).
  for i in 1 2 3 4 5 6 7 8 9 10; do
    systemctl -q is-active qengine-journal && echo journal=virtio && exit 0
    sleep 1
  done
fi
if command -v systemctl >/dev/null 2>&1; then
  systemctl stop qengine-journal 2>/dev/null
  systemctl -q is-active qengine-journal && echo journal=none && exit 0
fi
echo journal=ssh"#
        .replace("@FOLLOW@", &follow);
    // More than the ten seconds of the loop, or a unit that is slow to start
    // would never be answered for.
    for secs in [25, 15] {
        let until = soon(deadline.max(Instant::now() + Duration::from_secs(3)), secs);
        if let Ok(o) = run(r, t, &script, until, 4096)
            && let Some(how) = o.stdout.lines().find_map(|l| l.strip_prefix("journal="))
        {
            return how.into();
        }
    }
    "none".into()
}

/// One look at a unit: systemd's view of it and every process in its cgroup.
#[derive(Debug, Clone, Serialize)]
pub struct UnitProbe {
    pub unit: String,
    pub boot_id: String,
    /// Guest seconds since boot, the clock observation ages are kept on.
    pub uptime: f64,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
    pub n_restarts: Option<u32>,
    pub main_pid: Option<i32>,
    pub control_group: String,
    pub cgroup_procs: Option<String>,
    pub procs: Vec<GuestProc>,
    /// Whether every process in the cgroup was read: the list itself, and the
    /// start time and executable of each one still alive. Only a complete
    /// list shows that a process is not there.
    #[serde(default)]
    pub procs_complete: bool,
}

/// A process by PID, its start time in clock ticks after boot and executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuestProc {
    pub pid: i32,
    pub start_ticks: u64,
    pub exe: String,
}

/// The application a session's guest runs, from its family's registry row.
#[derive(Debug, Clone, Serialize)]
pub struct GuestApp {
    pub family: String,
    pub arch: String,
    pub application: Option<Application>,
}

/// The family whose application is Engine: its launcher's quit reasons, MONTERO
/// and the Engine-only forms apply to no other.
pub const ENGINE_FAMILY: &str = "engine";

impl GuestApp {
    /// For a session, by the family and architecture it was started with, or
    /// its instance's while it is only reserved, with the launcher's defaults.
    pub fn of(repo: &Repo, r: &Record) -> Result<GuestApp> {
        let registry = Registry::load(Some(&repo.root))?;
        let env = r
            .summary
            .is_null()
            .then(|| instance::read_env(&r.instance_dir.join("instance.env")).ok())
            .flatten();
        let of = |summary: &str, key: &str, default: &str| match &env {
            Some(e) => e.get(key).filter(|v| !v.is_empty()).unwrap_or(default).to_string(),
            None => r.summary[summary].as_str().unwrap_or("").to_string(),
        };
        let (family, arch) = (of("device", "DEVICE", ENGINE_FAMILY), of("arch", "ARCH", "arm64"));
        let application = registry.family(&family, &arch).and_then(|f| f.application.clone());
        Ok(GuestApp {
            family,
            arch,
            application,
        })
    }

    pub fn is_engine(&self) -> bool {
        self.family == ENGINE_FAMILY
    }

    /// Why nothing can be said about this family's application.
    pub fn unknown_reason(&self) -> String {
        format!(
            "the registry records no units and executables for {} on {}",
            if self.family.is_empty() {
                "this family"
            } else {
                &self.family
            },
            if self.arch.is_empty() {
                "this architecture"
            } else {
                &self.arch
            }
        )
    }

    /// The application, or unsupported for a family with none recorded.
    pub fn require(&self) -> Result<&Application> {
        self.application
            .as_ref()
            .ok_or_else(|| Error::unsupported("app_unsupported", self.unknown_reason()))
    }

    /// The application where it is Engine, for the forms that mean Engine.
    pub fn require_engine(&self, form: &str, instead: &str) -> Result<&Application> {
        if self.is_engine() {
            return self.require();
        }
        Err(Error::unsupported(
            "engine_only",
            match &self.application {
                Some(a) => format!(
                    "{form} is for Engine, and this session runs {} ({}); use {instead}",
                    a.name(),
                    self.family
                ),
                None => format!("{form} is for Engine, and this session is {}", self.family),
            },
        ))
    }
}

impl UnitProbe {
    /// The live application in the unit's cgroup. What the unit starts may be a
    /// shell or systemd-inhibit; only a process whose executable is the
    /// application itself counts.
    pub fn app(&self, app: &Application) -> Option<&GuestProc> {
        self.procs.iter().find(|p| app.is(&p.exe))
    }

    pub fn active(&self) -> bool {
        self.active_state == "active" && self.sub_state == "running"
    }
}

/// The probe, in POSIX sh and the tools Engine OS ships: systemctl show, then
/// the unit's cgroup.procs under cgroup v2 or v1, then each process's
/// executable and start time from /proc. It starts as few programs as it can,
/// for the reason `look_script` gives.
pub fn unit_probe_script(unit: &str) -> String {
    format!("u={}\n{UNIT_PROBE}", shell_quote(unit))
}

/// The probe of the unit in $u. It leaves the processes' PIDs in $l. The newline
/// in a pattern is quoted, or busybox 1.24.1 and 1.27.2 (SC5000 1.0.1, Prime 4
/// 1.3.3) refuse the whole script with "missing '}'".
const UNIT_PROBE: &str = r#"echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
echo "uptime=$(cut -d' ' -f1 /proc/uptime)"
i=$(systemctl show "$u" -p LoadState -p ActiveState -p SubState -p NRestarts -p MainPID -p ControlGroup)
echo "$i"
cg=
case "$i" in *ControlGroup=*) cg=${i#*ControlGroup=}; cg=${cg%%"
"*} ;; esac
f=
if [ -n "$cg" ]; then
  for c in /sys/fs/cgroup$cg/cgroup.procs /sys/fs/cgroup/systemd$cg/cgroup.procs /sys/fs/cgroup/unified$cg/cgroup.procs; do
    if [ -r "$c" ]; then f=$c; break; fi
  done
fi
echo "cgroup_procs=$f"
if [ -n "$f" ] && l=$(cat "$f" 2>/dev/null); then
  ok=1
  for p in $l; do
    t=
    { read -r t < /proc/$p/stat; } 2>/dev/null
    set -- ${t##*) }
    s=${20}
    e=$(readlink /proc/$p/exe 2>/dev/null)
    if [ -n "$s" ]; then echo "proc=$p $s $e"; fi
    # Unread and still there, or alive with no executable read (a zombie has
    # none to read): the list is incomplete.
    if [ -z "$s" ]; then [ ! -d /proc/$p ] || ok=0
    elif [ -z "$e" ] && [ "$1" != Z ]; then ok=0; fi
  done
  echo "procs_complete=$ok"
fi
true"#;

pub fn parse_unit_probe(unit: &str, text: &str) -> Result<UnitProbe> {
    let mut p = UnitProbe {
        unit: unit.to_string(),
        boot_id: String::new(),
        uptime: 0.0,
        load_state: String::new(),
        active_state: String::new(),
        sub_state: String::new(),
        n_restarts: None,
        main_pid: None,
        control_group: String::new(),
        cgroup_procs: None,
        procs: Vec::new(),
        procs_complete: false,
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "boot_id" => p.boot_id = v.trim().to_string(),
            "uptime" => p.uptime = v.trim().parse().unwrap_or(0.0),
            "LoadState" => p.load_state = v.to_string(),
            "ActiveState" => p.active_state = v.to_string(),
            "SubState" => p.sub_state = v.to_string(),
            "NRestarts" => p.n_restarts = v.trim().parse().ok(),
            "MainPID" => p.main_pid = v.trim().parse().ok().filter(|p| *p > 0),
            "ControlGroup" => p.control_group = v.to_string(),
            "cgroup_procs" => p.cgroup_procs = Some(v.to_string()).filter(|s| !s.is_empty()),
            "procs_complete" => p.procs_complete = v.trim() == "1",
            "proc" => {
                let mut f = v.splitn(3, ' ');
                if let (Some(pid), Some(st)) = (f.next(), f.next())
                    && let (Ok(pid), Ok(st)) = (pid.parse(), st.parse())
                {
                    p.procs.push(GuestProc {
                        pid,
                        start_ticks: st,
                        exe: f.next().unwrap_or("").trim().to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    if p.boot_id.is_empty() || p.load_state.is_empty() {
        return Err(Error::new(
            Status::GuestFailure,
            "probe_unparsed",
            format!("the unit probe gave nothing usable: {}", text.trim()),
        ));
    }
    Ok(p)
}

/// The unit that runs the application in this guest, the first of its units that
/// is loaded. None when none is yet or the guest cannot be asked, so a caller
/// that waits asks again instead of settling on the wrong one.
///
/// Engine's are jp07.service on SC5000 1.0.1 to 1.2.0, whose application is
/// /usr/JP07/JP07, and engine.service on everything else. From SC5000 1.2.2
/// every product's image (JP07, JP08, JP11, JP13, JP14, JC11, JC16 up to 1.5.x)
/// names its binary after the product but starts it from engine.service, as
/// `runengine CODE`; none has a unit of its own.
pub fn app_unit(r: &Record, t: &SshTarget, app: &Application, deadline: Instant) -> Option<String> {
    let script = format!(
        "for u in {}; do [ \"$(systemctl show \"$u\" -p LoadState)\" = LoadState=loaded ] && echo \"$u\" && exit 0; done; true",
        app.units.join(" ")
    );
    let o = run(r, t, &script, deadline, 4096).ok().filter(|o| o.exit_code == 0)?;
    let said = o.stdout.lines().next().map(str::trim).unwrap_or("");
    app.units.iter().find(|u| *u == said).cloned()
}

/// Probe a unit once over SSH, noting the boot and the application process it
/// saw in the record.
pub fn unit_probe(r: &Record, t: &SshTarget, unit: &str, app: &GuestApp, deadline: Instant) -> Result<UnitProbe> {
    check_unit(unit)?;
    let out = run(r, t, &unit_probe_script(unit), deadline, 1 << 20)?;
    if out.exit_code != 0 {
        return Err(Error::new(
            Status::GuestFailure,
            "probe_failed",
            format!("the unit probe exited {}: {}", out.exit_code, out.stderr.trim()),
        ));
    }
    let p = parse_unit_probe(unit, &out.stdout)?;
    note_probe(r, &p, app, None);
    Ok(p)
}

/// Note the boot and the application process a probe saw in the record.
fn note_probe(r: &Record, p: &UnitProbe, app: &GuestApp, attempt: Option<u32>) {
    let new_boot = !r.boots.iter().any(|b| b.boot_id == p.boot_id);
    let seen = app.application.as_ref().and_then(|a| {
        p.app(a).map(|e| {
            (
                a.name(),
                session::AppSeen {
                    boot_id: p.boot_id.clone(),
                    pid: e.pid,
                    start_ticks: e.start_ticks,
                    exe: e.exe.clone(),
                    first_seen: session::now(),
                    inherited: inherited_process(r, &p.boot_id, e.start_ticks),
                },
            )
        })
    });
    let new_app = seen.as_ref().is_some_and(|(_, s)| {
        !r.applications
            .iter()
            .any(|x| x.boot_id == s.boot_id && x.pid == s.pid && x.start_ticks == s.start_ticks)
    });
    if new_boot || new_app {
        let _ = session::update_attempt(&r.paths, attempt, |r| {
            r.saw_boot(&p.boot_id);
            if let Some((name, s)) = &seen {
                r.saw_app(s, app.is_engine(), name);
            }
        });
    }
}

/// The boot a restored guest was resumed in, for as long as its history lasts,
/// so also once it has rebooted.
pub fn inherited_boot(r: &Record) -> Option<&str> {
    let b = r.restore.as_ref()?.baseline.as_ref().map(|b| b.boot_id.as_str());
    b.filter(|b| !b.is_empty())
        .or_else(|| r.boots.iter().find(|b| b.inherited).map(|b| b.boot_id.as_str()))
}

/// Guest uptime up to which that boot was the origin's.
pub fn resumed_at_uptime(r: &Record) -> Option<u64> {
    let v = r.restore.as_ref()?;
    v.resume_uptime_ns.or(v.baseline.as_ref().map(|b| b.uptime_ns))
}

/// Whether a process was the origin's before this session's guest resumed.
fn inherited_process(r: &Record, boot: &str, start_ticks: u64) -> bool {
    // USER_HZ is 100 on every Linux these guests run.
    inherited_boot(r) == Some(boot) && resumed_at_uptime(r).is_some_and(|u| start_ticks * 10_000_000 <= u)
}

// ---- the baseline ----------------------------------------------------------

/// A PCM substream as /proc/asound shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct PcmLook {
    /// card0/pcm0p/sub0.
    pub id: String,
    /// RUNNING, or closed.
    pub state: String,
    pub owner_pid: Option<i32>,
    pub hw_ptr: Option<u64>,
    /// When it was last started, as printed.
    pub trigger: String,
}

/// One look at everything a snapshot's baseline holds.
pub struct GuestLook {
    /// None for a family with no unit recorded.
    pub probe: Option<UnitProbe>,
    pub boot_id: String,
    pub uptime_ns: u64,
    /// Starts of the unit in this boot's journal, asked for where systemd has
    /// no NRestarts.
    pub starts: Option<u32>,
    /// Every thread of the unit's processes, with its process and state letter.
    pub threads: Vec<(i32, Thread, String)>,
    pub pcms: Vec<PcmLook>,
    pub cursor: String,
    pub collector: Option<Value>,
    wall: Option<ClockLook>,
}

impl GuestLook {
    /// The unit's restarts, from its starts for systemd before 235.
    pub fn n_restarts(&self) -> Option<u32> {
        let p = self.probe.as_ref()?;
        p.n_restarts.or(self.starts.and_then(|n| n.checked_sub(1)))
    }

    /// The state letter of a process, from its main thread.
    pub fn state(&self, pid: i32) -> Option<&str> {
        self.threads
            .iter()
            .find(|(p, t, _)| *p == pid && t.tid == pid)
            .map(|(_, _, s)| s.as_str())
    }

    pub fn has_thread(&self, pid: i32, t: &Thread) -> bool {
        self.threads
            .iter()
            .any(|(p, x, _)| *p == pid && x.tid == t.tid && x.start_ticks == t.start_ticks)
    }

    pub fn app(&self, app: &GuestApp) -> Option<&GuestProc> {
        self.probe.as_ref()?.app(app.application.as_ref()?)
    }
}

/// The look, as one script: the unit probe, then its threads, the PCMs and,
/// when `full`, what a baseline alone needs. One `grep` for all the threads and
/// one for the PCMs, since a guest under TCG takes 20 ms and more to start a
/// program, and an idle MPC has 49 threads and a dozen or more substreams. On
/// SC5000 5.4.0 under TCG (armv7, still loading its interface), a `cat` and a
/// `sed` per process and a second `systemctl show` took a look past its limit.
/// `collector` says the build has a health collector, or may.
fn look_script(unit: Option<&str>, app: &GuestApp, full: bool, collector: bool) -> String {
    let mut s = match (unit, &app.application) {
        (Some(u), _) => format!("u={}\n", shell_quote(u)),
        (None, Some(a)) => format!(
            "u=; for x in {}; do [ \"$(systemctl show \"$x\" -p LoadState)\" = LoadState=loaded ] && u=$x && break; done\n\
             [ -n \"$u\" ] || u={}\n",
            a.units.join(" "),
            a.units.first().map_or("", String::as_str)
        ),
        (None, None) => "u=\n".into(),
    };
    if unit.is_some() || app.application.is_some() {
        s += "echo \"unit=$u\"\nl=\n";
        s += UNIT_PROBE;
        s += r#"
f=
for p in $l; do f="$f /proc/$p/task/*/stat"; done
[ -z "$f" ] || grep -H '' $f 2>/dev/null
case "$i" in *NRestarts=?*) true ;; *) false ;; esac ||
  echo "starts=$(journalctl -b 0 _PID=1 UNIT="$u" -o cat --no-pager | grep -c '^Started ')"
"#;
    } else {
        s += r#"echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
echo "uptime=$(cut -d' ' -f1 /proc/uptime)"
"#;
    }
    s += "grep -E '^(closed|state|owner_pid|trigger_time|hw_ptr)' /proc/asound/card*/pcm*/sub*/status /dev/null 2>/dev/null\n";
    if full {
        if collector {
            s += &format!(
                "[ ! -x {c} ] || echo \"snapshot=$({c} snapshot | tr -d '\\n')\"\n",
                c = identity::COLLECTOR
            );
        }
        s += &format!("{LAST_CURSOR}\n{WALL_CLOCK}\n");
    }
    s + "true"
}

pub(crate) fn parse_look(text: &str, host_ms: i64) -> Result<GuestLook> {
    let get = |k: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(k)?.strip_prefix('='))
            .map(str::trim)
    };
    let boot_id = get("boot_id").unwrap_or("").to_string();
    let uptime = get("uptime").and_then(uptime_ns);
    let (false, Some(uptime_ns)) = (boot_id.is_empty(), uptime) else {
        return Err(Error::new(
            Status::GuestFailure,
            "probe_unparsed",
            format!("the look at the guest gave nothing usable: {}", text.trim()),
        ));
    };
    let mut pcms: Vec<PcmLook> = Vec::new();
    for l in text.lines().filter_map(|l| l.strip_prefix("/proc/asound/")) {
        // card0/pcm0p/sub0/status:hw_ptr      : 21248
        let Some((id, rest)) = l.split_once("/status:") else {
            continue;
        };
        if pcms.last().is_none_or(|p| p.id != id) {
            pcms.push(PcmLook {
                id: id.to_string(),
                state: "closed".into(),
                owner_pid: None,
                hw_ptr: None,
                trigger: String::new(),
            });
        }
        let (Some(p), Some((k, v))) = (pcms.last_mut(), rest.split_once(':')) else {
            continue;
        };
        match (k.trim(), v.trim()) {
            ("state", v) => p.state = v.to_string(),
            ("owner_pid", v) => p.owner_pid = v.parse().ok(),
            ("trigger_time", v) => p.trigger = v.to_string(),
            ("hw_ptr", v) => p.hw_ptr = v.parse().ok(),
            _ => {}
        }
    }
    Ok(GuestLook {
        probe: get("unit").map(|u| parse_unit_probe(u, text)).transpose()?,
        boot_id,
        uptime_ns,
        starts: get("starts").and_then(|v| v.parse().ok()),
        threads: text.lines().filter_map(parse_thread).collect(),
        pcms,
        cursor: get("cursor").unwrap_or("").to_string(),
        collector: get("snapshot").and_then(|v| serde_json::from_str(v).ok()),
        wall: parse_wall(text, host_ms, host_ms),
    })
}

/// `/proc/PID/task/TID/stat:` and that file's line. The name sits in parentheses and may
/// hold spaces and parentheses itself, as MPC Sample's `<MPCSample> Har` does.
fn parse_thread(l: &str) -> Option<(i32, Thread, String)> {
    let (pid, rest) = l.strip_prefix("/proc/")?.split_once("/task/")?;
    let (_, stat) = rest.split_once("/stat:")?;
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    // From field 3, the state; field 22 is the start time.
    let f: Vec<&str> = stat.get(close + 1..)?.split_whitespace().collect();
    Some((
        pid.parse().ok()?,
        Thread {
            tid: stat[..open].trim().parse().ok()?,
            start_ticks: f.get(19)?.parse().ok()?,
            name: stat.get(open + 1..close)?.to_string(),
        },
        f.first()?.to_string(),
    ))
}

/// Look once, noting the boot and application it saw as `unit_probe` does.
pub fn look(
    r: &Record,
    t: &SshTarget,
    unit: Option<&str>,
    app: &GuestApp,
    attempt: Option<u32>,
    deadline: Instant,
) -> Result<GuestLook> {
    let l = look_at(r, t, unit, app, false, deadline)?;
    if let Some(p) = &l.probe {
        note_probe(r, p, app, attempt);
    }
    Ok(l)
}

fn look_at(
    r: &Record,
    t: &SshTarget,
    unit: Option<&str>,
    app: &GuestApp,
    full: bool,
    deadline: Instant,
) -> Result<GuestLook> {
    let build = identity::session_manifest(r);
    let collector = app.is_engine() || identity::has_preloaded_probe(identity::manifest_of(&build));
    let o = run(r, t, &look_script(unit, app, full, collector), deadline, 4 << 20)?;
    let host_ms = unix_ms();
    if o.exit_code != 0 {
        return Err(Error::new(
            Status::GuestFailure,
            "probe_failed",
            format!("the look at the guest exited {}: {}", o.exit_code, o.stderr.trim()),
        ));
    }
    parse_look(&o.stdout, host_ms)
}

/// The session's application, for whoever has the record alone.
fn app_of(r: &Record) -> Result<GuestApp> {
    GuestApp::of(
        &Repo {
            root: r.repo_root.clone(),
        },
        r,
    )
}

/// What the guest is now, from two looks `gap` apart: only what was there in
/// both, so a thread or stream on its way out holds no restored guest to it.
/// For whoever makes a snapshot, whose own operation this does not refuse.
pub fn take_baseline(r: &Record, gap: Duration, deadline: Instant) -> Result<Baseline> {
    let (t, app) = (SshTarget::from_record(r)?, app_of(r)?);
    let first = look_at(r, &t, None, &app, false, deadline)?;
    std::thread::sleep(gap.min(deadline.saturating_duration_since(Instant::now())));
    let second = look_at(r, &t, None, &app, true, deadline)?;
    baseline_of(&first, &second, &app)
}

fn baseline_of(a: &GuestLook, b: &GuestLook, app: &GuestApp) -> Result<Baseline> {
    if let Some(why) = moved(a, b.app(app), b.n_restarts(), &b.boot_id, app) {
        return Err(Error::conflict(
            "baseline_unsettled",
            format!("the application changed while it was looked at: {why}"),
        ));
    }
    let process = b.app(app);
    Ok(Baseline {
        taken_at: session::now(),
        boot_id: b.boot_id.clone(),
        uptime_ns: b.wall.as_ref().map_or(b.uptime_ns, |w| w.uptime_ns),
        journal_cursor: b.cursor.clone(),
        unit: b.probe.as_ref().map(|p| p.unit.clone()),
        n_restarts: b.n_restarts(),
        main_pid: b.probe.as_ref().and_then(|p| p.main_pid),
        app: process.map(|p| BaselineApp {
            pid: p.pid,
            start_ticks: p.start_ticks,
            exe: p.exe.clone(),
            state: b.state(p.pid).unwrap_or("").to_string(),
        }),
        threads: b
            .threads
            .iter()
            .filter(|(pid, t, _)| process.is_some_and(|p| p.pid == *pid) && a.has_thread(*pid, t))
            .map(|(_, t, _)| t.clone())
            .collect(),
        pcms: b
            .pcms
            .iter()
            .filter(|p| p.state == "RUNNING")
            .filter_map(|p| {
                let before = a.pcms.iter().find(|x| x.id == p.id && x.state == "RUNNING")?;
                Some(Pcm {
                    id: p.id.clone(),
                    owner_pid: p.owner_pid,
                    moving: before.hw_ptr != p.hw_ptr,
                })
            })
            .collect(),
        collector: b.collector.as_ref().and_then(|s| {
            let g = &s["state"]["generation"];
            g.is_object()
                .then(|| json!({ "seq": g["last_seq"], "generation": g["gen"] }))
        }),
        wall_offset_ms: b.wall.as_ref().map(|w| w.offset_ms),
    })
}

/// Why a look is no longer of the application as it was.
fn moved(
    now: &GuestLook,
    process: Option<&GuestProc>,
    n_restarts: Option<u32>,
    boot: &str,
    app: &GuestApp,
) -> Option<String> {
    let say = |p: Option<&GuestProc>| p.map_or("none".to_string(), |p| format!("pid {}", p.pid));
    if now.boot_id != boot {
        return Some("the guest rebooted".into());
    }
    if now.app(app) != process {
        return Some(format!(
            "{} is now {} and not {}",
            app.application.as_ref().map(|a| a.name()).unwrap_or_default(),
            say(now.app(app)),
            say(process)
        ));
    }
    (now.n_restarts() != n_restarts).then(|| {
        let n = |v: Option<u32>| v.map_or("unknown".to_string(), |n| n.to_string());
        format!("{} restarts, and not {}", n(now.n_restarts()), n(n_restarts))
    })
}

pub fn process_of(a: &BaselineApp) -> GuestProc {
    GuestProc {
        pid: a.pid,
        start_ticks: a.start_ticks,
        exe: a.exe.clone(),
    }
}

/// Look again after a snapshot: why its baseline does not hold, None when the
/// same process still runs with the same restarts.
pub fn baseline_moved(r: &Record, b: &Baseline, deadline: Instant) -> Result<Option<String>> {
    let (t, app) = (SshTarget::from_record(r)?, app_of(r)?);
    let now = look_at(r, &t, b.unit.as_deref(), &app, false, deadline)?;
    let process = b.app.as_ref().map(process_of);
    Ok(moved(&now, process.as_ref(), b.n_restarts, &b.boot_id, &app))
}

/// The guest's boot_id, noted in the record, where there is no unit to probe.
pub fn boot_probe(r: &Record, t: &SshTarget, deadline: Instant) -> Result<String> {
    let boot = ssh_works(r, t, deadline.saturating_duration_since(Instant::now()))?;
    if !r.boots.iter().any(|b| b.boot_id == boot) {
        let _ = session::update(&r.paths, |r| r.saw_boot(&boot));
    }
    Ok(boot)
}

/// Minimal standard base64, for guest output that is not UTF-8.
mod base64ish {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
        for c in b.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for i in 0..4 {
                if i <= c.len() {
                    s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("abc"), "abc");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(
            argv_command(&["sh".into(), "-c".into(), "exit 3; $HOME".into()]),
            "sh -c 'exit 3; $HOME'"
        );
        assert!(check_unit("engine.service").is_ok());
        assert!(check_unit("getty@ttyAMA0.service").is_ok());
        assert!(check_unit("a;b").is_err() && check_unit("").is_err());
        assert_eq!(base64ish::encode(b"\xffab"), "/2Fi");
        assert_eq!(base64ish::encode(b"a"), "YQ==");
    }

    #[test]
    fn a_kernel_message_on_a_line_of_ours() {
        let rc = |text: &str| answer(text, "QEx").ok();
        let line = "# echo QEx''BEGIN; true; echo QEx''END $?\n";
        let ok = |rc: i32, out: &str| Some((rc, out.to_string()));
        assert_eq!(rc(&format!("{line}QExBEGIN\na\nQExEND 0\n# ")), ok(0, "a\n"));
        assert_eq!(rc("QExBEGIN[   64.5] audit: x\na\nQExEND 0\n"), ok(0, "a\n"));
        assert_eq!(rc("QExBEGIN\na\nQExEND 0[   64.5] audit: x\n"), ok(0, "a\n"));
        assert_eq!(rc("QExBEGIN\nQExEND 127[   64.5] audit: x\n"), ok(127, ""));
        // Before the status, or in a tag: nothing that can be read as one.
        for broken in [
            "QExBEGIN\nQExEND [   64.5] audit: x\n0\n",
            "QExBEGIN\nQExEN[   64.5] audit: x\nD 0\n",
            "QExBE[   64.5] audit: x\nGIN\nQExEND 0\n",
            "QExBEGIN",
        ] {
            let e = answer(broken, "QEx").unwrap_err();
            assert_eq!(e.code, "serial_not_ready", "{broken}");
        }
        let key = |out: &str| started_sshd(0, out).map_err(|e| e.code);
        let whole = "ssh-ed25519 AAAAC3Nz+/8= root@localhost";
        assert_eq!(key(&format!("qengine-hostkey {whole}\n")), Ok(whole.into()));
        for broken in [
            "ssh-ed25519 AAAAC3[   64.5] audit: x",
            "ssh-ed[   64.5] audit: x",
            "ssh-ed25519",
        ] {
            assert_eq!(
                key(&format!("qengine-hostkey {broken}\n")),
                Err("host_key_garbled".into())
            );
        }
        assert_eq!(started_sshd(1, "").unwrap_err().code, "sshd_failed");
    }

    #[test]
    fn the_status_is_seen_however_it_arrives() {
        let w = wrap("true");
        let all = format!("{}\n{}\n\n{} 0\n", w.start, "x".repeat(9000), w.end);
        for size in [1, 7, 4096, all.len()] {
            let streams = Arc::new(Streams::default());
            let mut e = EndWatch::new(&w, &streams);
            let ended = |s: &Streams| s.ended.load(Ordering::Acquire);
            let (most, last) = all.as_bytes().split_at(all.len() - 1);
            most.chunks(size).for_each(|c| e.feed(c));
            assert!(!ended(&streams), "before its line was whole");
            e.feed(last);
            assert!(ended(&streams), "in pieces of {size}");
        }
    }

    #[test]
    fn stderr_passes_as_it_comes() {
        let w = Wrapped {
            start: "qengine-n-start".into(),
            end: "qengine-n-status".into(),
            remote: String::new(),
        };
        for (input, shown, started, rc, tail) in [
            ("qengine-n-start\n\nqengine-n-status 0\n", "", true, Some(0), ""),
            (
                "qengine-n-start\none\n\n\nqengine-n-status 3\n",
                "one\n\n",
                true,
                Some(3),
                "",
            ),
            (
                "qengine-n-start\nno end\nqengine-n-status 4\n",
                "no end",
                true,
                Some(4),
                "",
            ),
            // Nearly a marker, and one that is not on a line of its own.
            (
                "qengine-n-start\nqengine-n-sta\nx qengine-n-status 9\nqengine-n-starts\nqengine-n\nqengine-n-status 1\n",
                "qengine-n-sta\nx qengine-n-status 9\nqengine-n-starts\nqengine-n",
                true,
                Some(1),
                "",
            ),
            // ssh's own words before and after, and with no guest at all.
            (
                "Warning: x\r\nqengine-n-start\r\nerr\n\nqengine-n-status 0\r\nbye\n",
                "Warning: x\r\nerr\nbye\n",
                true,
                Some(0),
                "Warning: x\r\n",
            ),
            ("refused\nagain", "refused\nagain", false, None, "refused\nagain"),
            // The connection ended in the middle.
            (
                "qengine-n-start\nhalf\nqengine-n-sta",
                "half\nqengine-n-sta",
                true,
                None,
                "",
            ),
            ("qengine-n-start\nhalf\n", "half\n", true, None, ""),
            ("", "", false, None, ""),
        ] {
            let b = input.as_bytes();
            let (seen, status, rest) = unmark(b, &w);
            assert_eq!(
                (seen, status, rest),
                (started, rc, shown.as_bytes().to_vec()),
                "{input:?}"
            );
            let check = |parts: &[&[u8]]| {
                let mut f = Forward::new(&w);
                let mut out: Vec<u8> = parts.iter().flat_map(|p| f.feed(p)).collect();
                out.extend(f.finish());
                assert_eq!(String::from_utf8_lossy(&out), shown, "{parts:?}");
                assert_eq!((f.started, f.rc), (started, rc), "{parts:?}");
                assert_eq!(String::from_utf8_lossy(&f.tail), tail, "{parts:?}");
            };
            check(&b.chunks(1).collect::<Vec<_>>());
            for i in 0..=b.len() {
                for j in i..=b.len() {
                    check(&[&b[..i], &b[i..j], &b[j..]]);
                }
            }
        }

        // Only what may be a marker's waits.
        let mut f = Forward::new(&w);
        assert_eq!(f.feed(b"qengine-n-start\n50%"), b"50%");
        assert_eq!(f.feed(b" 60%\r"), b" 60%\r");
        assert_eq!(f.feed(b"done\n"), b"done");
        assert_eq!(f.feed(b"qen"), b"");
        assert_eq!(f.feed(b"X"), b"\nqenX");
        assert_eq!(f.feed(b"qengine-n-status 1"), b"qengine-n-status 1");
        assert_eq!(f.feed(b"\xff\n\n"), b"\xff\n");
        assert_eq!(f.finish(), b"\n");
    }

    #[test]
    fn prompts_in_the_log() {
        assert!(!prompt_seen(""));
        assert!(!prompt_seen(
            "[    0.0] Booting Linux on physical CPU 0x0\n[  1.0] more"
        ));
        assert!(prompt_seen("localhost login: [   58.6] audit: type=1334"));
        assert!(prompt_seen("Booting Linux on physical CPU 0x0\nroot@localhost:~# "));
        // Rebooted: the old boot's prompt says nothing about this one.
        assert!(!prompt_seen(
            "Booting Linux on x\nlocalhost login: \nBooting Linux on x\n[ 1.0] a"
        ));
    }

    #[test]
    fn login_prompts() {
        assert!(wants_login("\nlocalhost login: "));
        assert!(wants_login(
            "buildroot login: [  536.667] start_legacy_engine.sh[412]: audio\n[  537.1] more"
        ));
        assert!(!wants_login("root@localhost:~# "));
        assert!(!wants_login("buildroot login: root\nPassword: \n# [  540.0] spam"));
        assert!(!wants_login("[  1.0] nothing yet"));
    }

    #[test]
    fn markers() {
        let w = wrap("exit 3");
        let err = format!("{}\nboom\n\n{} 255\n", w.start, w.end);
        let (s, rc, rest) = unmark(err.as_bytes(), &w);
        assert!(s);
        assert_eq!(rc, Some(255));
        assert_eq!(rest, b"boom\n");
        // stderr left without a newline still ends before the status.
        let err = format!("{}\nboom\n{} 255\n", w.start, w.end);
        let (_, rc, rest) = unmark(err.as_bytes(), &w);
        assert_eq!((rc, rest.as_slice()), (Some(255), &b"boom"[..]));
        // A guest 255 is the guest's, ssh's own 255 before the start is transport.
        assert!(matches!(classify(true, Some(255), Some(255)), Marked::Status(255)));
        assert!(matches!(classify(false, None, Some(255)), Marked::NotStarted));
        assert!(matches!(classify(true, None, Some(255)), Marked::Lost));
        assert!(matches!(classify(true, None, Some(4)), Marked::Status(4)));
    }

    fn application(family: &str, arch: &str) -> Application {
        let r = Registry::load(None).unwrap();
        r.family(family, arch).unwrap().application.clone().unwrap()
    }

    #[test]
    fn unit_probe_parses() {
        let engine = application("engine", "arm64");
        let text = "boot_id=1d2c\nuptime=81.20\nLoadState=loaded\nActiveState=active\nSubState=running\nNRestarts=0\nMainPID=412\nControlGroup=/system.slice/engine.service\ncgroup_procs=/sys/fs/cgroup/system.slice/engine.service/cgroup.procs\nproc=412 900 /usr/bin/bash\nproc=420 950 /usr/Engine/Engine\n";
        let p = parse_unit_probe("engine.service", text).unwrap();
        assert!(p.active());
        assert_eq!(p.n_restarts, Some(0));
        assert_eq!(
            p.app(&engine),
            Some(&GuestProc {
                pid: 420,
                start_ticks: 950,
                exe: "/usr/Engine/Engine".into()
            })
        );
        // The wrapper alone is not Engine.
        let wrapper_only = text.replace("proc=420 950 /usr/Engine/Engine\n", "");
        assert!(
            parse_unit_probe("engine.service", &wrapper_only)
                .unwrap()
                .app(&engine)
                .is_none()
        );
        assert!(parse_unit_probe("x", "nothing").is_err());
    }

    /// The probe run for real, on a cgroup of this process's own making.
    /// GUEST_SHELL names a guest's own shell to run it with besides.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_unit_probe_runs_in_old_shells() {
        let dir = std::env::temp_dir().join(format!("qengine-unit-probe-{}", std::process::id()));
        fs::create_dir_all(dir.join("cg/system.slice/x.service")).unwrap();
        let me = std::process::id();
        fs::write(dir.join("cg/system.slice/x.service/cgroup.procs"), format!("{me}\n")).unwrap();
        let show = "LoadState=loaded\nActiveState=active\nSubState=running\nNRestarts=0\nMainPID=7\nControlGroup=/system.slice/x.service\nAfter=y";
        let stub = format!("systemctl() {{ printf '%s\\n' '{show}'; }}\n");
        let script =
            stub + &unit_probe_script("x.service").replace("/sys/fs/cgroup$cg", &format!("{}/cg$cg", dir.display()));
        let mut shells = vec!["sh".to_string()];
        shells.extend(std::env::var("GUEST_SHELL"));
        for shell in shells {
            let o = Command::new(&shell).args(["-c", &script]).output().unwrap();
            let text = String::from_utf8_lossy(&o.stdout);
            assert!(o.status.success(), "{shell}: {}", String::from_utf8_lossy(&o.stderr));
            let p = parse_unit_probe("x.service", &text).unwrap();
            assert_eq!(p.control_group, "/system.slice/x.service", "{shell}");
            assert!(p.active() && p.procs_complete, "{shell}: {text}");
            assert_eq!(p.procs.len(), 1, "{shell}: {text}");
            assert_eq!(p.procs[0].pid as u32, me);
            assert!(p.procs[0].start_ticks > 0, "{shell}: {text}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Nothing in it is what busybox 1.24.1 and 1.27.2 refuse: a newline in a ${}
    /// that no quote holds.
    #[test]
    fn the_unit_probe_quotes_its_newlines() {
        for s in [
            unit_probe_script("engine.service"),
            look_script(None, &engine_app(), true, true),
        ] {
            for body in s.split("${").skip(1) {
                let body = &body[..body.find('}').unwrap()];
                for (n, _) in body.match_indices('\n') {
                    assert_eq!(body[..n].matches('"').count() % 2, 1, "a bare newline in ${{{body}}}");
                }
            }
        }
    }

    /// A path with a space comes through whole, and a wrapper or helper beside
    /// it is not the application, whatever its name begins with.
    #[test]
    fn mpc_probes() {
        let text = |procs: &str| {
            format!(
                "boot_id=1d2c\nuptime=81.20\nLoadState=loaded\nActiveState=active\nSubState=running\nNRestarts=0\nMainPID=534\nControlGroup=/system.slice/x\ncgroup_procs=/x\n{procs}procs_complete=1\n"
            )
        };
        let sample = application("mpc-sample", "arm64");
        let p = parse_unit_probe("ac50.service", &text("proc=534 3100 /usr/bin/MPC Sample\n")).unwrap();
        assert_eq!(p.app(&sample).map(|p| p.exe.as_str()), Some("/usr/bin/MPC Sample"));
        assert!(p.app(&application("mpc", "arm64")).is_none());
        // As acvs.service starts it: MPC under systemd-inhibit.
        let mpc = application("mpc", "armhf");
        let wrapper = "proc=551 3000 /usr/bin/systemd-inhibit\nproc=571 3040 /usr/bin/crashpad_handler\n";
        let p = parse_unit_probe("acvs.service", &text(wrapper)).unwrap();
        assert!(p.active() && p.procs_complete && p.app(&mpc).is_none());
        let p = parse_unit_probe(
            "inmusic-mpc.service",
            &text(&format!("{wrapper}proc=560 3020 /usr/bin/MPC\n")),
        )
        .unwrap();
        assert_eq!(p.app(&mpc).map(|p| p.pid), Some(560));
    }

    /// The route check against tables as guests print them.
    #[test]
    fn a_default_route_is_seen() {
        let head = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";
        let checked = |isolated: bool, rows: &str| {
            let mut c = Command::new("sh")
                .args(["-c", &route_check(isolated).replace(" /proc/net/route", "")])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let table = format!("{head}{rows}");
            c.stdin.take().unwrap().write_all(table.as_bytes()).unwrap();
            c.wait().unwrap().code()
        };
        let check = |rows: &str| checked(false, rows);
        let default = "enp0s5\t00000000\t0202000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n";
        let subnet = "enp0s5\t0002000A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(check(&format!("{default}{subnet}")), Some(0));
        assert_eq!(check(subnet), Some(1));
        assert_eq!(check(""), Some(1));
        assert_eq!(
            check("*\t00000000\t00000000\t0200\t0\t0\t0\t00000000\t0\t0\t0\n"),
            Some(1)
        );
        // Isolated, the subnet's route is the one that counts.
        assert_eq!(checked(true, subnet), Some(0));
        assert_eq!(checked(true, default), Some(1));
        assert_eq!(checked(true, ""), Some(1));
        assert!(route_check(true).len() < PIECE);
    }

    /// The script itself, with `ip`, the route table and /sys/class/net of its
    /// own: it configures the virtio interface, and only without a route.
    #[test]
    fn the_nic_script_configures_only_without_a_route() {
        for isolated in [false, true] {
            nic_script_runs(isolated);
        }
    }

    fn nic_script_runs(isolated: bool) {
        let dir = std::env::temp_dir().join(format!("qengine-nic-{}", nonce()));
        let (bin, net, route, log) = (dir.join("bin"), dir.join("net"), dir.join("route"), dir.join("log"));
        fs::create_dir_all(&bin).unwrap();
        for (i, driver) in [("dummy0", "dummy"), ("enp0s5", "virtio_net")] {
            fs::create_dir_all(net.join(i).join("device")).unwrap();
            std::os::unix::fs::symlink(format!("/drivers/{driver}"), net.join(i).join("device/driver")).unwrap();
        }
        let stub = |name: &str, body: &str| {
            use std::os::unix::fs::PermissionsExt;
            fs::write(bin.join(name), format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        };
        let (row, last) = if isolated {
            (
                "enp0s5 0002000A 00000000 0001 0 0 0 00FFFFFF 0 0 0",
                "addr add 10.0.2.15/24 dev enp0s5",
            )
        } else {
            (
                "enp0s5 00000000 0202000A 0003 0 0 0 00000000 0 0 0",
                "route add default via 10.0.2.2 dev enp0s5",
            )
        };
        let (r, l) = (route.display(), log.display());
        // The route appears only from the right command.
        stub(
            "ip",
            &format!("echo \"$*\" >> {l}\n[ \"$*\" = '{last}' ] && echo '{row}' >> {r}\ntrue"),
        );
        let script = nic_script(isolated)
            .replace("/proc/net/route", route.to_str().unwrap())
            .replace("/sys/class/net", net.to_str().unwrap());
        let run = |sleep: &str, routes: &str| {
            stub("sleep", sleep);
            fs::write(&route, format!("Iface Destination Gateway\n{routes}")).unwrap();
            fs::write(&log, "").unwrap();
            let o = Command::new("sh")
                .args(["-c", &script])
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            (
                o.status.code().unwrap(),
                String::from_utf8(o.stdout).unwrap(),
                fs::read_to_string(&log).unwrap(),
            )
        };
        let (rc, out, did) = run("true", "");
        assert_eq!((rc, out.as_str()), (NIC_CONFIGURED, "nic=configured enp0s5\n"));
        let gateway = if isolated {
            ""
        } else {
            "route add default via 10.0.2.2 dev enp0s5\n"
        };
        assert_eq!(
            did,
            format!("link set enp0s5 up\naddr add 10.0.2.15/24 dev enp0s5\n{gateway}")
        );
        // A route already there, or arriving while it waits, is left alone.
        let route_only = (0, "nic=route\n".to_string(), String::new());
        assert_eq!(run("true", &format!("{row}\n")), route_only);
        assert_eq!(run(&format!("echo '{row}' >> {r}"), ""), route_only);
        stub("ip", "false");
        assert_eq!(run("true", "").0, 12);
        fs::remove_dir_all(net.join("enp0s5")).unwrap();
        assert_eq!(run("true", "").0, 11);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nic_results() {
        assert!(nic_script(true).len() > 2 * PIECE);
        let script = nic_script(false);
        // One line, and long enough that Console::run sends it as a file: run
        // on the line itself its exit would end the console's shell.
        assert!(!script.contains('\n') && script.len() > 2 * PIECE, "{script}");
        let ok = Command::new("sh").args(["-nc", &script]).status().unwrap();
        assert!(ok.success(), "{script}");
        let nic = parse_nic(10, "nic=configured enp0s5\n", false).unwrap();
        assert_eq!(nic.interface.as_deref(), Some("enp0s5"));
        assert_eq!(
            (nic.address.as_str(), nic.gateway.as_str()),
            ("10.0.2.15/24", "10.0.2.2")
        );
        assert_eq!(parse_nic(10, "nic=configured enp0s5\n", true).unwrap().gateway, "");
        // A kernel message in the middle of the line, or of the status.
        assert_eq!(
            parse_nic(10, "nic=conf[  192.1] x\nigured enp0s5\n", false)
                .unwrap()
                .interface,
            None
        );
        assert!(parse_nic(-1, "nic=configured enp0s5\n", false).is_some());
        for (rc, out) in [(0, "nic=route\n"), (11, "nic=none\n"), (12, "nic=failed\n"), (-1, "")] {
            assert!(parse_nic(rc, out, false).is_none(), "{out}");
        }
    }

    #[test]
    fn when_to_type() {
        let quiet = CONSOLE_QUIET;
        assert!(may_type(b"JP24 login: ", Duration::ZERO, false));
        assert!(!may_type(b"[    1.0] Booting", Duration::ZERO, false));
        assert!(may_type(b"[    1.0] Booting", quiet, false));
        // Nothing said yet: a guest still to boot, or one that said it to its
        // origin.
        assert!(!may_type(b"", quiet, false));
        assert!(!may_type(b"", Duration::ZERO, true));
        assert!(may_type(b"", quiet, true));
    }

    #[test]
    fn console_scripts_after_a_restore() {
        for own in [true, false] {
            let s = end_origin_script(own);
            // Sent on the line itself: as a file it would come second.
            assert!(s.len() <= 2 * PIECE && !s.contains('\n'), "{}: {s}", s.len());
            assert!(Command::new("sh").args(["-nc", &s]).status().unwrap().success(), "{s}");
        }
        let s = receive_key_script();
        // As a file, so what ends it ends no login shell.
        assert!(s.len() > 2 * PIECE && !s.contains('\n'), "{s}");
        assert!(Command::new("sh").args(["-nc", &s]).status().unwrap().success(), "{s}");
        for full in [true, false] {
            for app in [
                engine_app(),
                GuestApp {
                    application: None,
                    ..engine_app()
                },
            ] {
                let s = look_script(None, &app, full, app.is_engine());
                assert!(Command::new("sh").args(["-nc", &s]).status().unwrap().success(), "{s}");
            }
        }
    }

    fn engine_app() -> GuestApp {
        GuestApp {
            family: ENGINE_FAMILY.into(),
            arch: "arm64".into(),
            application: Some(application("engine", "arm64")),
        }
    }

    const LOOK: &str = "unit=engine.service
boot_id=b1
uptime=81.20
LoadState=loaded
ActiveState=active
SubState=running
NRestarts=2
MainPID=412
proc=412 900 /bin/bash
proc=420 950 /usr/Engine/Engine
procs_complete=1
/proc/412/task/412/stat:412 (bash) S 1 412 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 900 1 2
/proc/420/task/420/stat:420 (Engine) S 1 420 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 950 1 2
/proc/420/task/431/stat:431 (<MPCSample> Har) S 1 420 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 960 1 2
/proc/420/task/432/stat:432 (J:I:a) b (c)) R 1 420 0 0 0 0 0 0 0 0 0 0 0 0 20 0 1 0 970 1 2
/proc/asound/card0/pcm0p/sub0/status:state: RUNNING
/proc/asound/card0/pcm0p/sub0/status:owner_pid   : 645
/proc/asound/card0/pcm0p/sub0/status:trigger_time: 61.519004916
/proc/asound/card0/pcm0p/sub0/status:hw_ptr      : 21248
/proc/asound/card0/pcm1c/sub0/status:closed
cursor=s=1;i=9
snapshot={\"state\":{\"generation\":{\"gen\":\"g1\",\"last_seq\":44}}}
";

    fn look_of(change: &[(&str, &str)]) -> GuestLook {
        let text = change.iter().fold(LOOK.to_string(), |t, (a, b)| {
            assert!(t.contains(a), "{a}");
            t.replace(a, b)
        });
        parse_look(&text, 0).unwrap()
    }

    #[test]
    fn looks() {
        let l = look_of(&[]);
        assert_eq!(
            (l.boot_id.as_str(), l.uptime_ns, l.n_restarts()),
            ("b1", 81_200_000_000, Some(2))
        );
        assert_eq!(l.cursor, "s=1;i=9");
        assert_eq!((l.state(420), l.state(431)), (Some("S"), None));
        let names: Vec<_> = l
            .threads
            .iter()
            .map(|(p, t, _)| (*p, t.tid, t.start_ticks, t.name.as_str()))
            .collect();
        assert_eq!(
            names[2..],
            [(420, 431, 960, "<MPCSample> Har"), (420, 432, 970, "J:I:a) b (c)")]
        );
        assert_eq!(l.pcms.len(), 2);
        assert_eq!((l.pcms[0].state.as_str(), l.pcms[0].hw_ptr), ("RUNNING", Some(21248)));
        assert_eq!(
            (l.pcms[1].id.as_str(), l.pcms[1].state.as_str()),
            ("card0/pcm1c/sub0", "closed")
        );
        // systemd 234 has no NRestarts, and the journal the first start too.
        let old = look_of(&[("NRestarts=2\n", "starts=1\n")]);
        assert_eq!(old.n_restarts(), Some(0));
        for cut in ["", "420", "420 7", "420 7 (x", "420 7 (x) S 1", "x 7 (y) S"] {
            assert!(parse_thread(cut).is_none(), "{cut}");
        }
        assert_eq!(parse_look("boot_id=b1\n", 0).err().unwrap().code, "probe_unparsed");
    }

    #[test]
    fn baselines_hold_what_both_looks_saw() {
        let app = engine_app();
        let ran = [("hw_ptr      : 21248", "hw_ptr      : 21728")];
        let b = baseline_of(&look_of(&[]), &look_of(&ran), &app).unwrap();
        assert_eq!(
            (b.main_pid, b.n_restarts, b.app.as_ref().unwrap().pid),
            (Some(412), Some(2), 420)
        );
        assert_eq!(b.threads.iter().map(|t| t.tid).collect::<Vec<_>>(), [420, 431, 432]);
        assert_eq!(b.pcms.len(), 1);
        assert!(b.pcms[0].moving && b.pcms[0].owner_pid == Some(645));
        assert_eq!(b.collector, Some(json!({ "seq": 44, "generation": "g1" })));
        // Not one that stood still, that had only begun, or a new thread under
        // an old one's number.
        assert!(!baseline_of(&look_of(&[]), &look_of(&[]), &app).unwrap().pcms[0].moving);
        let before = look_of(&[("state: RUNNING", "state: PREPARED"), ("0 970 1", "0 969 1")]);
        let b = baseline_of(&before, &look_of(&[]), &app).unwrap();
        assert!(b.pcms.is_empty() && b.threads.iter().all(|t| t.tid != 432));
        for change in [
            ("proc=420 950", "proc=420 951"),
            ("NRestarts=2", "NRestarts=1"),
            ("boot_id=b1", "boot_id=b0"),
        ] {
            let e = baseline_of(&look_of(&[change]), &look_of(&[]), &app).unwrap_err();
            assert_eq!(e.code, "baseline_unsettled", "{change:?}");
        }
        // A family with no application recorded still has its streams.
        let none = GuestApp {
            application: None,
            ..engine_app()
        };
        let b = baseline_of(&look_of(&[]), &look_of(&ran), &none).unwrap();
        assert!(b.app.is_none() && b.threads.is_empty() && b.pcms.len() == 1);
    }

    fn step(at: &str, by_ms: i64) -> ClockStep {
        ClockStep {
            at: at.into(),
            by_ms,
            uptime_ms: Some(1),
            source: "journal".into(),
        }
    }

    #[test]
    fn clock_steps_are_noted_once() {
        let mut c = Clock::default();
        note_offset(&mut c, &[], -40_000, "2026-12-01T00:00:00Z");
        assert_eq!((c.offset_ms, c.steps.len()), (Some(-40_000), 0));
        // How it is measured, and then a step nobody saw.
        note_offset(&mut c, &[], -39_200, "2026-12-01T00:01:00Z");
        assert!(c.steps.is_empty());
        note_offset(&mut c, &[], 100, "2026-12-01T00:02:00Z");
        assert_eq!(
            (c.steps.len(), c.steps[0].by_ms, c.steps[0].source.as_str()),
            (1, 39_300, "measured")
        );
        assert_eq!((c.offset_ms, c.last_offset_ms), (Some(-40_000), Some(100)));
        // The journal's word for the same one, which is the better.
        note_steps(&mut c, vec![step("2026-12-01T00:02:01Z", 39_450)]);
        assert_eq!((c.steps.len(), c.steps[0].source.as_str()), (1, "journal"));
        // The journal first, and the offset has nothing to add.
        note_steps(&mut c, vec![step("2026-12-01T00:03:00Z", 5_000)]);
        note_offset(&mut c, &[], 5_100, "2026-12-01T00:04:00Z");
        assert_eq!(c.steps.len(), 2);
        // Paused for a snapshot, the guest falls behind. It never gets ahead so.
        let made = [SnapshotMade {
            name: "next".into(),
            at: "2026-12-01T00:04:30Z".into(),
        }];
        note_offset(&mut c, &made, -2_900, "2026-12-01T00:05:00Z");
        assert_eq!(c.steps.len(), 2);
        note_offset(&mut c, &made, -9_900, "2026-12-01T00:06:00Z");
        assert_eq!((c.steps.len(), c.steps[2].by_ms), (3, -7_000));
        // The journal shows a step only after a measurement that had it already,
        // and the next one has nothing to add.
        let mut late = Clock::default();
        note_offset(&mut late, &[], -30, "2026-12-01T00:00:00Z");
        note_steps(&mut late, vec![step("2026-12-01T00:00:01Z", 18_000)]);
        note_offset(&mut late, &[], -20, "2026-12-01T00:00:10Z");
        assert_eq!((late.steps.len(), late.steps[0].by_ms), (1, 18_000));
        // One a caller asked for is not the guest's own.
        c.set = Some(ClockSet {
            at: session::now(),
            before_ms: -9_900,
            after_ms: 10,
        });
        note_steps(&mut c, vec![step("x", 9_905), step("x", 480)]);
        assert_eq!((c.steps.len(), c.steps[3].by_ms), (4, 480));
    }
}
