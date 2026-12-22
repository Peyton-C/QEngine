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
//! This runs on the execution host, next to QEMU and the session record. A
//! remote host later runs the same code through its own qengine over SSH, so
//! nothing here needs to reach further than 127.0.0.1.

use crate::error::{Error, Result, Status};
use crate::instance::{self, Repo};
use crate::registry::{Application, Registry};
use crate::session::{self, Access, Nic, Record, SessionState};
use serde::Serialize;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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

/// Read a stream to its end, keeping `cap` bytes. Past the cap the last
/// TAIL bytes are kept too and appended after a newline when `keep_tail`.
fn reader_thread(
    mut r: impl Read + Send + 'static,
    cap: usize,
    keep_tail: bool,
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

/// Run a command to completion or until the deadline, when it is killed. Output
/// beyond `cap` bytes per stream is read and dropped.
pub fn run_bounded(cmd: &mut Command, deadline: Option<Instant>, cap: usize) -> std::io::Result<Bounded> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let out = reader_thread(child.stdout.take().expect("piped"), cap, false);
    let err = reader_thread(child.stderr.take().expect("piped"), cap, true);
    let mut timed_out = false;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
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

/// Run a shell command in the guest and capture its output. Ok whatever the
/// command's own status; Err only when the transport failed or time ran out.
pub fn run(r: &Record, target: &SshTarget, cmd: &str, deadline: Instant, cap: usize) -> Result<GuestOutput> {
    let started = Instant::now();
    let w = wrap(cmd);
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_secs()
        .clamp(1, 30);
    let b = run_bounded(&mut target.command(left, &w.remote), Some(deadline), cap)
        .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
    let (seen, rc, stderr) = unmark(&b.stderr, &w);
    if b.timed_out {
        return Err(Error::timeout(
            "guest_command_timeout",
            format!("the guest command did not finish in time (session {})", r.id),
        )
        .with_details(json!({ "started": seen })));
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
    let err = reader_thread(child.stderr.take().expect("piped"), 1 << 20, true);
    let mut timed_out = false;
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break Some(s);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (stderr, _) = err.join().unwrap_or_default();
    let (seen, rc, stderr) = unmark(&stderr, &w);
    let written = out.metadata().map(|m| m.len()).unwrap_or(0);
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
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped());
    let mut child = c
        .spawn()
        .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
    let err = child.stderr.take().expect("piped");
    let (start, end) = (w.start.clone(), w.end.clone());
    // Forward stderr line by line, holding back the markers. Each line waits
    // for the next, so the newline the wrapper puts before the status can be
    // taken off the last one.
    let t = std::thread::spawn(move || {
        let mut started = false;
        let mut rc = None;
        let mut tail = Vec::new();
        let mut held: Option<Vec<u8>> = None;
        let mut r = BufReader::new(err);
        let mut line = Vec::new();
        let mut stderr = std::io::stderr();
        while r.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
            let text = String::from_utf8_lossy(&line).trim_end().to_string();
            if text == start {
                started = true;
            } else if let Some(v) = text.strip_prefix(&end) {
                rc = v.trim().parse::<i32>().ok();
                if let Some(mut h) = held.take() {
                    if h.last() == Some(&b'\n') {
                        h.pop();
                    }
                    let _ = stderr.write_all(&h);
                }
            } else {
                if let Some(h) = held.replace(line.clone()) {
                    let _ = stderr.write_all(&h);
                }
                if !started {
                    tail.extend_from_slice(&line);
                }
            }
            line.clear();
        }
        if let Some(h) = held {
            let _ = stderr.write_all(&h);
        }
        (started, rc, tail)
    });
    let mut timed_out = false;
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break Some(s);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            timed_out = true;
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let (seen, rc, tail) = t.join().unwrap_or((false, None, Vec::new()));
    if timed_out {
        return Err(Error::timeout(
            "guest_command_timeout",
            "the guest command did not finish in time",
        ));
    }
    match classify(seen, rc, status.and_then(|s| s.code())) {
        Marked::Status(code) => Ok(to_output(code, Vec::new(), Vec::new(), false, started)),
        Marked::NotStarted => Err(transport_error(
            "guest_unreachable",
            r,
            String::from_utf8_lossy(&tail).trim(),
        )),
        Marked::Lost => Err(transport_error(
            "connection_lost",
            r,
            "the connection ended before the command reported its status",
        )),
    }
}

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
                && self.buf.windows(u.len()).any(|w| w == u)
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
        self.run_line(&format!("sh {file}; rc=$?; rm -f {file}; (exit $rc)"), deadline)
    }

    /// Run one command line and return its status and output. The tag is split
    /// on the command line so the echo of the line itself never matches.
    fn run_line(&mut self, cmd: &str, deadline: Instant) -> Result<(i32, String)> {
        let tag = format!("QE{}", nonce());
        self.take();
        self.send(&format!("echo {tag}''BEGIN; {cmd}; echo {tag}''END $?\n"))?;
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
        let begin = format!("{tag}BEGIN\n");
        let (Some(b), Some(e)) = (text.find(&begin), text.rfind(&end)) else {
            return Err(Error::timeout(
                "serial_not_ready",
                "the serial console did not run the command in time",
            ));
        };
        if e < b {
            return Err(Error::timeout(
                "serial_not_ready",
                "the serial console answered out of order",
            ));
        }
        let out = text[b + begin.len()..e].to_string();
        let rc = text[e + end.len()..]
            .split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .unwrap_or(-1);
        Ok((rc, out))
    }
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

/// Whether this boot has put a login or shell prompt on the console. A session's
/// log runs on across the guest's reboots, so only the last kernel's part counts.
fn prompt_seen(log: &str) -> bool {
    let boot = &log[log.rfind("Booting Linux on").unwrap_or(0)..];
    boot.contains("login:") || boot.lines().last().is_some_and(|l| l.trim_end().ends_with('#'))
}

/// Wait, typing nothing, until the guest has shown a prompt. What is typed before
/// the getty opens the UART waits in QEMU, and with more than the FIFO holds the
/// console can stay deaf for that boot: ACVG 3.11.0 and JC11S 5.4.0 under TCG
/// never echoed a byte when prepared from QEMU's start, and logged in at once
/// when left alone until the prompt. A console gone quiet for QUIET without a
/// prompt this knows is tried anyway, and so is one with no log.
fn await_prompt(r: &Record, deadline: Instant) -> Result<()> {
    const QUIET: Duration = Duration::from_secs(30);
    let mut size = 0;
    let mut changed = Instant::now();
    while Instant::now() < deadline {
        if session::effective_state(&session::read_record(&r.paths.dir)?).terminal() {
            return Err(session_over(r));
        }
        let Ok(log) = std::fs::read(&r.paths.serial_log) else {
            return Ok(());
        };
        if prompt_seen(&String::from_utf8_lossy(&log)) {
            return Ok(());
        }
        if log.len() != size {
            size = log.len();
            changed = Instant::now();
        } else if size > 0 && changed.elapsed() >= QUIET {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now())));
    }
    Err(Error::timeout(
        "serial_not_ready",
        format!("session {} showed no prompt on its serial console in time", r.id),
    ))
}

/// Wait for a shell on the serial console, logging in when asked.
fn serial_ready(r: &Record, deadline: Instant) -> Result<(Console, u128)> {
    let started = Instant::now();
    await_prompt(r, deadline)?;
    let mut last_err = None;
    while Instant::now() < deadline {
        if session::effective_state(&session::read_record(&r.paths.dir)?).terminal() {
            return Err(session_over(r));
        }
        match Console::connect(&r.paths.serial).and_then(|mut c| {
            c.login(deadline)?;
            let (rc, out) = c.run("true", deadline.min(Instant::now() + Duration::from_secs(8)))?;
            if rc == 0 {
                Ok(c)
            } else {
                Err(Error::new(
                    Status::GuestFailure,
                    "serial_not_ready",
                    format!("`true` returned {rc}: {out}"),
                ))
            }
        }) {
            Ok(c) => return Ok((c, started.elapsed().as_millis())),
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(Duration::from_secs(2).min(deadline.saturating_duration_since(Instant::now())));
    }
    Err(Error::timeout(
        "serial_not_ready",
        format!("session {}'s serial console did not give a shell in time", r.id),
    )
    .with_details(json!({ "last_error": last_err })))
}

fn session_over(r: &Record) -> Error {
    Error::new(
        Status::GuestFailure,
        "session_ended",
        format!("session {} is no longer running", r.id),
    )
}

/// A running session or why it is not one.
pub fn running(r: &Record) -> Result<()> {
    match session::effective_state(r) {
        SessionState::Running => Ok(()),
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
        let out = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-C"])
            .arg(format!("qengine-{}", r.id))
            .arg("-f")
            .arg(&key)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Error::unsupported("ssh_keygen_missing", format!("running ssh-keygen: {e}")))?;
        if !out.status.success() {
            return Err(Error::internal(
                "ssh_keygen_failed",
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
    }
    Ok(key)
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
}

/// Make SSH into the guest work for this boot. With `identity`, a key the guest
/// already accepts is used and nothing is started; it fails if that key does
/// not get in.
pub fn prepare(repo: &Repo, id: &str, timeout: Duration, identity: Option<&Path>) -> Result<Prepared> {
    let started = Instant::now();
    let deadline = started + timeout;
    let r = session::find(repo, id)?;
    running(&r)?;
    let record_access = |r: &Record,
                         t: &SshTarget,
                         method: &str,
                         boot: Option<String>,
                         journal: &str,
                         nic: Option<Nic>|
     -> Result<Access> {
        let access = Access {
            journal: journal.to_string(),
            nic,
            method: method.to_string(),
            user: t.user.clone(),
            identity: t.identity.clone(),
            known_hosts: t.known_hosts.clone(),
            host_key_pinned: t.pinned,
            boot_id: boot.clone(),
            prepared_at: session::now(),
        };
        let a = access.clone();
        session::update(&r.paths, |r| {
            if let Some(b) = &boot {
                r.saw_boot(b);
            }
            r.event(format!("guest access: {method}"));
            r.access = Some(a);
        })?;
        Ok(access)
    };

    // A guest that already lets us in needs nothing started.
    if let Some(i) = identity {
        session::private_dir(&r.paths.ssh)?;
        let t = SshTarget::session(&r, std::path::absolute(i).unwrap_or(i.to_path_buf()), false)?;
        let boot = ssh_works(&r, &t, Duration::from_secs(10).min(timeout))?;
        let access = record_access(&r, &t, "existing", Some(boot.clone()), "none", None)?;
        return Ok(Prepared {
            journal: access.journal.clone(),
            method: "existing".into(),
            started_sshd: false,
            configured_nic: false,
            boot_id: Some(boot),
            serial_ready_ms: None,
            elapsed_ms: started.elapsed().as_millis(),
            access,
        });
    }
    if let Ok(t) = SshTarget::from_record(&r)
        && let Ok(boot) = ssh_works(&r, &t, Duration::from_secs(5).min(timeout))
    {
        let mut access = r.access.clone().expect("from_record checked it");
        if access.method == "session_sshd" {
            let journal = start_journal(&r, &t, deadline);
            if journal != access.journal {
                access = record_access(&r, &t, &access.method, Some(boot.clone()), &journal, access.nic.clone())?;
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
        });
    }

    let key = session_key(&r)?;
    let pubkey = fs::read_to_string(key.with_extension("pub"))
        .map_err(|e| Error::io("reading", &key.with_extension("pub"), e))?;
    let (mut console, serial_ms) = serial_ready(&r, deadline)?;
    // The guest makes its own host key under /run; its public half comes back
    // over the console and is the only key the host will accept. sshd runs as
    // a transient unit without default dependencies where systemd-run exists:
    // started from the console it would sit in the login session, which a
    // poweroff stops first, and the journal follower would lose the launcher's
    // last lines (seen on JP24 5.3.0). Engine OS's sshd does not use PAM, so
    // its connections stay in that unit. Legacy firmware (Prime 4 1.4.1) runs
    // its own sshd on port 22 with root limited to keys it does not know, so
    // that is stopped for this boot first, as scripts/test/sshd.sh does; the
    // next boot starts it again.
    let script = format!(
        "( umask 077; mkdir -p /run/sshd {d} && cd {d} && printf '%s\\n' {pk} > authorized_keys && \
         {{ [ -f host_key ] || ssh-keygen -q -t ed25519 -N '' -f host_key >/dev/null 2>&1 || \
         {{ cp /etc/ssh/ssh_host_ed25519_key host_key && cp /etc/ssh/ssh_host_ed25519_key.pub host_key.pub; }}; }} && \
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
    );
    let (rc, out) = console.run(&script, deadline)?;
    let host_key = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("qengine-hostkey "))
        .map(str::trim)
        .filter(|k| k.starts_with("ssh-"));
    let Some(host_key) = (rc == 0).then_some(host_key).flatten() else {
        return Err(Error::new(
            Status::GuestFailure,
            "sshd_failed",
            format!("starting sshd in the guest failed ({rc}): {}", out.trim()),
        ));
    };
    let target = SshTarget::session(&r, key, true)?;
    let kh_line = format!(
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
        .and_then(|mut f| f.write_all(kh_line.as_bytes()))
        .map_err(|e| Error::io("writing", &target.known_hosts, e))?;
    // Let go of the console: while a client is connected and not reading, a
    // guest that logs to it fills the socket, and QEMU then stops until it is
    // read, its port forwards included. Prime 4 1.3.3's Engine does within
    // seconds, and SSH then never gets in. With no client QEMU keeps only the
    // log.
    drop(console);
    let mut last = None;
    let mut nic = None;
    let mut check_route: Option<Instant> = None;
    while Instant::now() < deadline {
        match ssh_works(
            &r,
            &target,
            Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())),
        ) {
            Ok(boot) => {
                let journal = start_journal(&r, &target, deadline);
                // An interface configured earlier in this boot is still that.
                let kept = r
                    .access
                    .as_ref()
                    .filter(|a| a.boot_id.as_deref() == Some(boot.as_str()))
                    .and_then(|a| a.nic.clone());
                let access = record_access(
                    &r,
                    &target,
                    "session_sshd",
                    Some(boot.clone()),
                    &journal,
                    nic.clone().or(kept),
                )?;
                return Ok(Prepared {
                    journal: access.journal.clone(),
                    method: "session_sshd".into(),
                    started_sshd: true,
                    configured_nic: nic.is_some(),
                    boot_id: Some(boot),
                    serial_ready_ms: Some(serial_ms),
                    elapsed_ms: started.elapsed().as_millis(),
                    access,
                });
            }
            Err(e) => last = Some(e),
        }
        // Only once SSH has failed, so a guest whose own network works is
        // never touched, and again while it fails, since the application can
        // take the interface down at any moment while it starts. Not after
        // every failure: a command takes seconds on a console Engine logs to.
        let now = Instant::now();
        let due = check_route.is_none_or(|t| now >= t);
        if due {
            match bring_up_nic(&r, deadline) {
                Ok(Some(n)) => {
                    let _ = session::update(&r.paths, |r| {
                        r.event(format!(
                            "guest NIC {} configured over the serial console: {} via {}",
                            n.interface.as_deref().unwrap_or("?"),
                            n.address,
                            n.gateway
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

/// QEMU user networking's address for the guest, which its port forwards go
/// to, and its gateway. run_qemu.sh leaves both at QEMU's defaults.
const NIC_ADDRESS: &str = "10.0.2.15/24";
const NIC_GATEWAY: &str = "10.0.2.2";
/// How long a default route seen while SSH fails counts as still there.
const ROUTE_RECHECK: Duration = Duration::from_secs(30);

/// Whether the guest has a default route, in one short line for a slow console.
const ROUTE_CHECK: &str = "grep -Eq '^[^*[:space:]]+[[:space:]]+00000000[[:space:]]' /proc/net/route";

/// Configure the guest's interface over the console if it has no default route:
/// what was configured, or None when there was nothing to do. The console is
/// held only for this, and never for the whole of `prepare`'s timeout.
fn bring_up_nic(r: &Record, deadline: Instant) -> Result<Option<Nic>> {
    let mut console = Console::connect(&r.paths.serial)?;
    let soon = |s| deadline.min(Instant::now() + Duration::from_secs(s));
    console.login(soon(10))?;
    match console.run(ROUTE_CHECK, soon(20))?.0 {
        0 => Ok(None),
        1 => {
            let (rc, out) = console.run(&nic_script(), soon(60))?;
            Ok(parse_nic(rc, &out))
        }
        rc => Err(Error::new(
            Status::GuestFailure,
            "route_unknown",
            format!("looking for a default route returned {rc}"),
        )),
    }
}

/// The script's status when it configured the interface. The console can put a
/// kernel message in the middle of what the script prints.
const NIC_CONFIGURED: i32 = 10;

/// Configure QEMU's interface when the guest has no default route: MPC Sample
/// has connman power wired networking off each time the application starts
/// (1.4.0), which takes the interface down and its address with it. Only the
/// kernel's interface state changes, nothing in the rootfs, on /data or in
/// connman, whose own setting is kept on /data. Name resolution is left alone.
/// A route still on its way, from a DHCP client that has just started, is
/// given five seconds first.
fn nic_script() -> String {
    // One line, as everything typed at the console is.
    format!(
        "r() {{ while read -r i d g x; do [ \"$i\" != '*' ] && [ \"$d\" = 00000000 ] && return 0; done < /proc/net/route; return 1; }}; \
         n=0; while ! r && [ $n -lt 5 ]; do n=$((n+1)); sleep 1; done; \
         if r; then echo nic=route; exit 0; fi; \
         i=; for p in /sys/class/net/*; do \
         case \"$(readlink \"$p/device/driver\")\" in */virtio_net) i=${{p##*/}}; break ;; esac; done; \
         if [ -z \"$i\" ]; then echo nic=none; exit 11; fi; \
         ip link set \"$i\" up; \
         ip addr add {NIC_ADDRESS} dev \"$i\" 2>/dev/null; \
         ip route add default via {NIC_GATEWAY} dev \"$i\" 2>/dev/null; \
         if r; then echo \"nic=configured $i\"; exit {NIC_CONFIGURED}; fi; \
         echo nic=failed; exit 12"
    )
}

/// What the script did, when that was to configure the interface.
fn parse_nic(rc: i32, out: &str) -> Option<Nic> {
    let said = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("nic=configured "))
        .map(str::trim)
        .filter(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_graphic()));
    (rc == NIC_CONFIGURED || said.is_some()).then(|| Nic {
        interface: said.map(str::to_string),
        address: NIC_ADDRESS.into(),
        gateway: NIC_GATEWAY.into(),
    })
}

/// Send the guest journal to the host for the rest of this boot, from its
/// start: over the diagnostics port when the guest has it, where QEMU writes it
/// straight to the session directory, else over SSH, followed by the
/// supervisor. A poweroff takes the network down before the launcher's last
/// lines reach the journal reader, so only the port keeps them (JP24 5.3.0).
/// Runs as a transient unit without default dependencies, so shutdown leaves
/// it until the end. Idempotent within a boot.
fn start_journal(r: &Record, t: &SshTarget, deadline: Instant) -> String {
    let script = r#"p=/dev/virtio-ports/org.qengine.diag
if [ ! -e "$p" ]; then
  for n in /sys/class/virtio-ports/*/name; do
    [ "$(cat "$n" 2>/dev/null)" = org.qengine.diag ] && p=/dev/$(basename "$(dirname "$n")")
  done
fi
if [ -e "$p" ] && command -v systemd-run >/dev/null 2>&1; then
  systemctl -q is-active qengine-journal || {
    systemctl reset-failed qengine-journal 2>/dev/null
    systemd-run -q --unit=qengine-journal -p DefaultDependencies=no /bin/sh -c "exec journalctl -b 0 -o json --no-pager -n all -f > $p"
  }
  # Under TCG the unit can take a few seconds to be active (Prime 4 1.3.3).
  for i in 1 2 3 4 5 6 7 8 9 10; do
    systemctl -q is-active qengine-journal && echo journal=virtio && exit 0
    sleep 1
  done
fi
echo journal=ssh"#;
    let until = (Instant::now() + Duration::from_secs(10)).min(deadline.max(Instant::now() + Duration::from_secs(3)));
    match run(r, t, script, until, 4096) {
        Ok(o) if o.stdout.contains("journal=virtio") => "virtio".into(),
        Ok(_) => "ssh".into(),
        Err(_) => "ssh".into(),
    }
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
/// executable and start time from /proc.
pub fn unit_probe_script(unit: &str) -> String {
    format!(
        r#"u={unit}
echo "boot_id=$(cat /proc/sys/kernel/random/boot_id)"
echo "uptime=$(cut -d' ' -f1 /proc/uptime)"
systemctl show "$u" -p LoadState -p ActiveState -p SubState -p NRestarts -p MainPID -p ControlGroup
cg=$(systemctl show "$u" -p ControlGroup | cut -d= -f2-)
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
    t=$(sed 's/.*) //' /proc/$p/stat 2>/dev/null)
    s=$(echo "$t" | cut -d' ' -f20)
    e=$(readlink /proc/$p/exe 2>/dev/null)
    if [ -n "$s" ]; then echo "proc=$p $s $e"; fi
    # Unread and still there, or alive with no executable read (a zombie has
    # none to read): the list is incomplete.
    if [ -z "$s" ]; then [ ! -d /proc/$p ] || ok=0
    elif [ -z "$e" ] && [ "$(echo "$t" | cut -d' ' -f1)" != Z ]; then ok=0; fi
  done
  echo "procs_complete=$ok"
fi
true"#,
        unit = shell_quote(unit)
    )
}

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
        let _ = session::update(&r.paths, |r| {
            r.saw_boot(&p.boot_id);
            if let Some((name, s)) = &seen {
                r.saw_app(s, app.is_engine(), name);
            }
        });
    }
    Ok(p)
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
        let check = |rows: &str| {
            let mut c = Command::new("sh")
                .args(["-c", &ROUTE_CHECK.replace(" /proc/net/route", "")])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let table = format!("{head}{rows}");
            c.stdin.take().unwrap().write_all(table.as_bytes()).unwrap();
            c.wait().unwrap().code()
        };
        let default = "enp0s5\t00000000\t0202000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n";
        let subnet = "enp0s5\t0002000A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n";
        assert_eq!(check(&format!("{default}{subnet}")), Some(0));
        assert_eq!(check(subnet), Some(1));
        assert_eq!(check(""), Some(1));
        assert_eq!(
            check("*\t00000000\t00000000\t0200\t0\t0\t0\t00000000\t0\t0\t0\n"),
            Some(1)
        );
        assert!(ROUTE_CHECK.len() < PIECE);
    }

    /// The script itself, with `ip`, the route table and /sys/class/net of its
    /// own: it configures the virtio interface, and only without a route.
    #[test]
    fn the_nic_script_configures_only_without_a_route() {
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
        let row = "enp0s5 00000000 0202000A 0003 0 0 0 00000000 0 0 0";
        let (r, l) = (route.display(), log.display());
        // A default route appears only from the right command.
        stub(
            "ip",
            &format!(
                "echo \"$*\" >> {l}\n[ \"$*\" = 'route add default via 10.0.2.2 dev enp0s5' ] && echo '{row}' >> {r}\ntrue"
            ),
        );
        let script = nic_script()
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
        assert_eq!(
            did,
            "link set enp0s5 up\naddr add 10.0.2.15/24 dev enp0s5\nroute add default via 10.0.2.2 dev enp0s5\n"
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
        let script = nic_script();
        // One line, and long enough that Console::run sends it as a file: run
        // on the line itself its exit would end the console's shell.
        assert!(!script.contains('\n') && script.len() > 2 * PIECE, "{script}");
        let ok = Command::new("sh").args(["-nc", &script]).status().unwrap();
        assert!(ok.success(), "{script}");
        let nic = parse_nic(10, "nic=configured enp0s5\n").unwrap();
        assert_eq!(nic.interface.as_deref(), Some("enp0s5"));
        assert_eq!(
            (nic.address.as_str(), nic.gateway.as_str()),
            ("10.0.2.15/24", "10.0.2.2")
        );
        // A kernel message in the middle of the line, or of the status.
        assert_eq!(
            parse_nic(10, "nic=conf[  192.1] x\nigured enp0s5\n").unwrap().interface,
            None
        );
        assert!(parse_nic(-1, "nic=configured enp0s5\n").is_some());
        for (rc, out) in [(0, "nic=route\n"), (11, "nic=none\n"), (12, "nic=failed\n"), (-1, "")] {
            assert!(parse_nic(rc, out).is_none(), "{out}");
        }
    }
}
