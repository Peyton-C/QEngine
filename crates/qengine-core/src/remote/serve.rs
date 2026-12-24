//! The execution host's side: the hidden `__remote` command, which sshd runs
//! for one request and which ends with it. No daemon.
//!
//! A command is run as a child of this process, the same qengine with the same
//! words, so that it can be ended when the caller goes away and cannot take the
//! connection down with it. Which commands end with the caller and which run on
//! is said by the CLI (Traits).

use super::push;
use super::wire::{self, Kind, Sender, Timed};
use crate::envelope::{API_VERSION, Envelope, QENGINE_VERSION};
use crate::error::{Error, Result};
use crate::host;
use crate::identity;
use crate::instance::Repo;
use crate::process;
use crate::session::{self, SessionState, flock, new_id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The hidden command's name, the same in every version, since asking for it is
/// how a client finds out what it has reached.
pub const COMMAND: &str = "__remote";

/// Names the descriptor a child writes its envelope to, its stdout and stderr
/// being the guest's.
pub const ENVELOPE_FD: &str = "QENGINE_ENVELOPE_FD";

/// What the CLI knows of a command it parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Traits {
    /// It runs to its end when the caller goes away: what it changes would
    /// otherwise be left half done.
    pub lives_on: bool,
}

/// The file setup_host.sh writes last. Without one this is a checkout or a test.
pub const INSTALL: &str = "install.json";

/// complete, unfinished or none. setup_host.sh leaves the second behind for as
/// long as it replaces files.
fn install_state(root: &Path) -> &'static str {
    if root.join(INSTALL).is_file() {
        "complete"
    } else if root.join(".installing").exists() {
        "unfinished"
    } else {
        "none"
    }
}

/// What setup_host.sh recorded, for `host probe`: whether the setup is whole,
/// and whether this very binary is the one it installed. None in a checkout.
pub fn install_record(root: &Path) -> Option<Value> {
    let state = install_state(root);
    if state == "none" {
        return None;
    }
    let v: Value = fs::read(root.join(INSTALL))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let own = std::env::current_exe().and_then(fs::read);
    let own = own.map(|b| wire::hex(&Sha256::digest(b))).ok();
    Some(json!({
        "root": root,
        "state": state,
        "installed_at": v["installed_at"],
        "git_revision": v["git_revision"],
        "git_dirty": v["git_dirty"],
        "target": v["target"],
        "binary_sha256": v["binary_sha256"],
        "binary_matches": own.is_some() && v["binary_sha256"].as_str() == own.as_deref(),
    }))
}

fn hello(root: &Path) -> Value {
    let b = identity::runtime_build();
    let h = host::RealHost::new(false);
    use host::Host;
    json!({
        "protocol": wire::PROTOCOL,
        "api_version": API_VERSION,
        "qengine_version": QENGINE_VERSION,
        "git_revision": b["git_revision"],
        "git_dirty": b["git_dirty"],
        "os": h.os(),
        "machine": h.machine(),
        "root": root,
        "install": install_state(root),
    })
}

/// Whoever asked is gone.
#[derive(Clone, Default)]
struct Gone(Arc<AtomicBool>);

impl Gone {
    fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

type Input = Timed<File>;

struct Link {
    repo: Repo,
    tx: Sender,
    rx: Input,
}

/// Serve one request and exit. `judge` refuses a command that is not for a
/// remote caller.
pub fn main(repo: Repo, judge: &dyn Fn(&[String]) -> Result<Traits>) -> ! {
    // SAFETY: umask and signal cannot fail here, and no thread runs yet. What a
    // push writes can hold accounts and keys. sshd sends no hangup without a
    // terminal, but a shell between may.
    unsafe {
        libc::umask(0o077);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let _ = std::env::set_current_dir(&repo.root);
    // The descriptors themselves: std's stdin reads ahead into a buffer, where
    // poll does not see what is left of it.
    // SAFETY: both are this process's own, open until it ends, and nothing
    // else here uses them.
    let (from, to) = unsafe { (File::from_raw_fd(0), File::from_raw_fd(1)) };
    let mut rx = Timed::new(from);
    rx.deadline = Some(Instant::now() + wire::SILENCE);
    let first: Value = match wire::line(&mut rx, 4096) {
        Ok(l) => serde_json::from_slice(&l).unwrap_or_default(),
        Err(_) => std::process::exit(1),
    };
    let nonce = first["nonce"].as_str().unwrap_or_default();
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("error: {COMMAND} is what another qengine runs over ssh, not a command of its own");
        std::process::exit(2);
    }
    let tx = Sender::new(to);
    let ok = tx
        .raw(format!("\n{} {nonce}\n", wire::MAGIC).as_bytes())
        .and_then(|_| tx.json(Kind::Hello, &hello(&repo.root)));
    if ok.is_err() {
        std::process::exit(1);
    }
    tx.keep_alive();
    rx.deadline = None;
    // The caller judges the hello, and asks nothing of a version it does not
    // know.
    let request: Value = loop {
        match wire::receive(&mut rx) {
            Ok((Kind::Keepalive, _)) => {}
            Ok((Kind::Request, p)) => break serde_json::from_slice(&p).unwrap_or_default(),
            _ => std::process::exit(0),
        }
    };
    let link = Link { repo, tx, rx };
    match request["op"].as_str() {
        Some("run") => run(link, &request, judge),
        Some("push") => serve_push(link, &request),
        Some("relay") => relay(link, &request),
        Some("watch") => watch(link, &request),
        _ => {
            let e = Error::unsupported("remote_cli_incompatible", "the host does not know this request");
            let _ = result(&link.tx, &Envelope::err("cli", None, e));
        }
    }
    // A thread may still be blocked reading or writing the connection.
    std::process::exit(0);
}

fn result(tx: &Sender, e: &Envelope) -> io::Result<()> {
    result_bytes(tx, &serde_json::to_vec(e).expect("envelopes serialize"))
}

fn result_bytes(tx: &Sender, bytes: &[u8]) -> io::Result<()> {
    tx.pieces(Kind::Result, Kind::ResultEnd, bytes)
}

// ---- run -------------------------------------------------------------------

fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills two descriptors, owned from here on. Closed on exec
    // but for the one the child is told of.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) < 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        Ok((File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])))
    }
}

struct Running {
    child: Child,
    envelope: std::thread::JoinHandle<Vec<u8>>,
}

/// This qengine again, in a process group of its own, with its envelope on a
/// pipe.
fn spawn(
    repo: &Repo,
    words: &[String],
    as_json: bool,
    asked_by: Option<&str>,
    (stdin, out, err): (Stdio, Stdio, Stdio),
) -> Result<Running> {
    let failed = |e: io::Error| Error::internal("remote_cli_failed", format!("running qengine on the host: {e}"));
    // By the descriptor the kernel has of this very binary, where it can: setup
    // may have put another in its place since this began.
    let program = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        std::env::current_exe().map_err(failed)?
    };
    let (mut from, to) = pipe().map_err(failed)?;
    let fd = to.as_raw_fd();
    let mut cmd = Command::new(program);
    cmd.arg("--root").arg(&repo.root);
    if as_json {
        cmd.arg("--json");
    }
    if let Some(id) = asked_by {
        cmd.env(session::START_REQUEST, id);
    }
    cmd.args(words)
        .env(ENVELOPE_FD, fd.to_string())
        .process_group(0)
        .stdin(stdin)
        .stdout(out)
        .stderr(err);
    // SAFETY: fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn().map_err(failed)?;
    drop(to);
    let envelope = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = from.read_to_end(&mut out);
        out
    });
    Ok(Running { child, envelope })
}

/// A command's stdout or stderr on its way to the caller.
struct Pump {
    thread: std::thread::JoinHandle<()>,
    state: Arc<Mutex<Pumped>>,
}

struct Pumped {
    /// When it last came back from sending, or None while it does.
    idle_since: Option<Instant>,
    /// Nothing may follow the result.
    over: bool,
}

/// Pass a stream on until it ends, reading it still when nobody takes it, so
/// that a command which runs on is not stopped by a full pipe.
fn pump(mut from: impl Read + Send + 'static, kind: Kind, tx: Sender) -> Pump {
    let state = Arc::new(Mutex::new(Pumped {
        idle_since: Some(Instant::now()),
        over: false,
    }));
    let mine = state.clone();
    let set = move |idle: Option<Instant>| {
        let mut s = mine.lock().unwrap_or_else(|p| p.into_inner());
        s.idle_since = idle;
        !s.over
    };
    let thread = std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 << 10];
        loop {
            match from.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if !set(None) {
                        return;
                    }
                    let _ = tx.send(kind, &buf[..n]);
                    set(Some(Instant::now()));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    Pump { thread, state }
}

impl Pump {
    /// Whether all a command that has ended wrote is on its way, and nothing
    /// more will be. Something it left running may hold the stream open, so one
    /// that has been quiet for a while since the command `exited` is over as
    /// well; one whose caller is slow to take it is not. Quiet before that says
    /// nothing: a command may sleep and then write its last words.
    fn over(&self, exited: Instant) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.over |= self.thread.is_finished()
            || (s.idle_since).is_some_and(|t| t.max(exited).elapsed() > Duration::from_secs(2));
        s.over
    }
}

/// Whether the other end of a descriptor has closed it, asked without reading.
fn hung_up(fd: i32) -> bool {
    #[cfg(target_os = "linux")]
    let events = libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let events = 0;
    let mut p = libc::pollfd { fd, events, revents: 0 };
    // SAFETY: poll on one caller-owned entry.
    unsafe { libc::poll(&mut p, 1, 0) > 0 && p.revents != 0 }
}

/// Hand something to a thread that may be slow to take it, noticing meanwhile
/// when the caller goes. False once either is gone.
fn hand(to: &SyncSender<Option<Vec<u8>>>, mut what: Option<Vec<u8>>, fd: i32) -> bool {
    loop {
        match to.try_send(what) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return true,
            Err(TrySendError::Full(w)) => what = w,
        }
        if hung_up(fd) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A thread writing what it is handed, until None or an error.
fn feed(mut to: impl Write + Send + 'static, end: impl FnOnce() + Send + 'static) -> SyncSender<Option<Vec<u8>>> {
    let (tx, rx) = sync_channel::<Option<Vec<u8>>>(4);
    std::thread::spawn(move || {
        while let Ok(Some(b)) = rx.recv() {
            if to.write_all(&b).and_then(|_| to.flush()).is_err() {
                break;
            }
        }
        drop(to);
        end();
    });
    tx
}

/// Read the connection for as long as the command runs: its stdin, the caller's
/// acks, and the caller's end, which is what `at_end` is told.
fn listen(
    mut rx: Input,
    stdin: Option<SyncSender<Option<Vec<u8>>>>,
    gone: Gone,
    at_end: impl FnOnce() + Send + 'static,
) -> Receiver<Vec<u8>> {
    let (acks, out) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            let fine = match wire::receive(&mut rx) {
                Ok((Kind::Keepalive, _)) => true,
                Ok((Kind::Ack, p)) => {
                    let _ = acks.send(p);
                    true
                }
                Ok((Kind::Stdin, p)) => stdin.as_ref().is_some_and(|s| hand(s, Some(p), rx.fd())),
                Ok((Kind::StdinEnd, _)) => stdin.as_ref().is_none_or(|s| hand(s, None, rx.fd())),
                _ => false,
            };
            if !fine {
                gone.set();
                at_end();
                return;
            }
        }
    });
    out
}

/// End a process group: asked first, so that input lets go of what it holds.
/// `reaped` is set, under its lock, before the child is waited for and its
/// number can go to another.
fn end_group(pid: i32, reaped: Arc<Mutex<bool>>) {
    let signal = |s| {
        let gone = reaped.lock().unwrap_or_else(|p| p.into_inner());
        if !*gone {
            // SAFETY: a signal to the group of a child not yet waited for.
            unsafe { libc::kill(-pid, s) };
        }
        !*gone
    };
    let until = Instant::now() + Duration::from_secs(5);
    if !signal(libc::SIGTERM) {
        return;
    }
    while Instant::now() < until {
        if *reaped.lock().unwrap_or_else(|p| p.into_inner()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signal(libc::SIGKILL);
}

/// Keep setup_host.sh from replacing the runtime while a session starts from it:
/// the supervisor and the launcher scripts have to be of one version. None in a
/// checkout, which has no setup.
fn hold_runtime(root: &Path) -> Result<Option<File>> {
    let Ok(f) = File::open(root.join(".setup.lock")) else {
        return Ok(None);
    };
    let until = Instant::now() + Duration::from_secs(20);
    while flock(&f, libc::LOCK_SH | libc::LOCK_NB).is_err() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    if flock(&f, libc::LOCK_SH | libc::LOCK_NB).is_err() || install_state(root) == "unfinished" {
        return Err(Error::unsupported(
            "remote_cli_incompatible",
            "setup of this host is under way or did not finish; run scripts/remote/setup_host.sh again",
        ));
    }
    Ok(Some(f))
}

/// Whether logind ends what a login leaves running, with which no session
/// outlives the connection that started it.
fn kills_sessions() -> bool {
    host::run_query(
        Path::new("busctl"),
        &[
            "get-property",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "KillUserProcesses",
        ],
        Duration::from_secs(3),
    )
    .is_some_and(|s| s.trim() == "b true")
}

fn run(link: Link, req: &Value, judge: &dyn Fn(&[String]) -> Result<Traits>) {
    let Link { repo, tx, mut rx } = link;
    let mut argv: Vec<String> = req["argv"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect();
    let as_json = req["json"] == true;
    let out = req["out"].as_str();
    let refuse = |operation: &str, e: Error| {
        let _ = result(&tx, &Envelope::err(operation, None, e));
        // Whoever awaits files is told there are none.
        if out.is_some() {
            let _ = tx.send(Kind::FilesDone, b"");
        }
    };
    // The caller's path is not among the words, and this host's own is not
    // known yet.
    let mut judged = argv.clone();
    match out {
        _ if judged.is_empty() => {}
        Some("collect") => judged.splice(1..1, ["--out".to_string(), "x".into()]).for_each(drop),
        Some(_) => judged.insert(judged.len(), "x".into()),
        None => {}
    }
    let traits = match judge(&judged) {
        Ok(t) => t,
        Err(e) => return refuse("cli", e),
    };
    let starting = argv.first().is_some_and(|a| a == "start");
    if starting && kills_sessions() {
        return refuse(
            "session.start",
            Error::unsupported(
                "host_kills_sessions",
                "logind there has KillUserProcesses=yes, so a session would end with this connection",
            ),
        );
    }
    let _runtime = match starting.then(|| hold_runtime(&repo.root)).transpose() {
        Ok(l) => l,
        Err(e) => return refuse("session.start", e),
    };

    let mut reserved = None;
    if let Some(instance) = req["reserve"].as_str().filter(|_| starting) {
        let words = ["reserve".to_string(), "--".into(), instance.into()];
        let (e, code) = match spawn(&repo, &words, true, None, (Stdio::null(), Stdio::null(), Stdio::null())) {
            Ok(mut r) => {
                let status = r.child.wait();
                (
                    r.envelope.join().unwrap_or_default(),
                    status.ok().and_then(|s| s.code()),
                )
            }
            Err(e) => return refuse("session.start", e),
        };
        let v: Value = serde_json::from_slice(&e).unwrap_or_default();
        let Some(id) = v["result"]["id"].as_str().filter(|i| session::check_id(i).is_ok()) else {
            let mut e = Envelope::from_host(&v).unwrap_or_else(|| {
                Envelope::err(
                    "session.start",
                    None,
                    Error::internal(
                        "remote_cli_failed",
                        format!("reserving gave no session (exit {code:?})"),
                    ),
                )
            });
            e.operation = "session.start".into();
            let _ = result(&tx, &e);
            return;
        };
        // Nothing starts before the caller has the ID, or a session could run
        // that nobody knows of.
        let told = tx.send(Kind::Session, id.as_bytes()).is_ok()
            && loop {
                match wire::receive(&mut rx) {
                    Ok((Kind::Keepalive, _)) => {}
                    Ok((Kind::Ack, _)) => break true,
                    _ => break false,
                }
            };
        if !told {
            session::release_reservation(&repo, id);
            return;
        }
        argv.splice(1..1, ["--session".to_string(), id.to_string()]);
        reserved = Some(id.to_string());
    }

    let outgoing = match (out, req["session"].as_str()) {
        (None, _) => None,
        (Some(_), None) => return refuse("cli", Error::invalid("invalid_arguments", "no session to collect from")),
        (Some(kind), Some(id)) => match Outgoing::new(&repo, id) {
            Ok(o) => {
                let words = if kind == "collect" {
                    vec!["--out".into(), o.dir.display().to_string()]
                } else {
                    vec![]
                };
                // Right after the command's name, before any `--`.
                argv.splice(1..1, words);
                if kind == "screenshot" {
                    argv.push(o.dir.join("shot.png").display().to_string());
                }
                Some(o)
            }
            Err(e) => return refuse("cli", e),
        },
    };

    let wants_stdin = req["stdin"] == true;
    let stdin = if wants_stdin { Stdio::piped() } else { Stdio::null() };
    let asked_by = req["start_request"].as_str().filter(|_| starting);
    let streams = (stdin, Stdio::piped(), Stdio::piped());
    let mut running = match spawn(&repo, &argv, as_json, asked_by, streams) {
        Ok(r) => r,
        Err(e) => {
            if let Some(id) = &reserved {
                session::release_reservation(&repo, id);
            }
            return refuse(if starting { "session.start" } else { "cli" }, e);
        }
    };
    let child = &mut running.child;
    let pid = child.id() as i32;
    let feeding = child.stdin.take().map(|s| feed(s, || {}));
    let gone = Gone::default();
    let reaped = Arc::new(Mutex::new(false));
    let acks = {
        let (tx, reaped) = (tx.clone(), reaped.clone());
        listen(rx, feeding, gone.clone(), move || {
            tx.close();
            if !traits.lives_on {
                end_group(pid, reaped);
            }
        })
    };
    let pumps = [
        pump(child.stdout.take().expect("piped"), Kind::Stdout, tx.clone()),
        pump(child.stderr.take().expect("piped"), Kind::Stderr, tx.clone()),
    ];
    // Waited for without reaping, so that its number stays its own until
    // nothing signals it any more.
    wait_exit(pid);
    *reaped.lock().unwrap_or_else(|p| p.into_inner()) = true;
    let status = child.wait();
    let exited = Instant::now();
    while !gone.is() && pumps.iter().filter(|p| !p.over(exited)).count() > 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut bytes = running.envelope.join().unwrap_or_default();
    if let Some(id) = &reserved {
        // Refused before it took the reservation up. Whoever has it by now
        // keeps it.
        session::release_reservation(&repo, id);
    }
    if gone.is() {
        if out == Some("screenshot")
            && let Some(o) = outgoing
        {
            o.delete();
        }
        return;
    }
    if serde_json::from_slice::<Value>(&bytes).is_err() {
        let how = status.map_or_else(|e| e.to_string(), |s| s.to_string());
        let e = Error::internal(
            "remote_cli_failed",
            format!("qengine on the host ended without a result ({how})"),
        );
        bytes = serde_json::to_vec(&Envelope::err("cli", None, e)).expect("envelopes serialize");
    }
    if result_bytes(&tx, &bytes).is_err() {
        return;
    }
    if let Some(o) = outgoing {
        o.send(&tx, &acks, &gone, out == Some("collect"));
    }
}

fn wait_exit(pid: i32) {
    // SAFETY: waitid fills a caller-owned struct and leaves the child to be
    // reaped.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        while libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

// ---- files on their way out ------------------------------------------------

/// A directory for what a command writes for the caller: build/outgoing/ID/N,
/// outside the session's own, which `collect` rightly refuses to write into. It
/// is locked by who made it until its files have arrived, so another collect
/// takes only what nobody else is sending.
struct Outgoing {
    dir: PathBuf,
    parent: PathBuf,
    name: String,
    _lock: File,
}

const LOCK: &str = ".lock";

pub fn outgoing_root(repo: &Repo) -> PathBuf {
    repo.root.join("build/outgoing")
}

fn lock_nb(dir: &Path) -> Option<File> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.join(LOCK))
        .ok()?;
    flock(&f, libc::LOCK_EX | libc::LOCK_NB).ok()?;
    Some(f)
}

impl Outgoing {
    fn new(repo: &Repo, id: &str) -> Result<Outgoing> {
        // The session has to be there, or a directory would stay for one that
        // never was.
        session::find(repo, id)?;
        let parent = outgoing_root(repo).join(id);
        let name = new_id()?;
        let dir = parent.join(&name);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| Error::io("creating", &dir, e))?;
        let lock =
            lock_nb(&dir).ok_or_else(|| Error::internal("io_error", format!("{} cannot be locked", dir.display())))?;
        Ok(Outgoing {
            dir,
            parent,
            name,
            _lock: lock,
        })
    }

    /// What earlier collects of the session left: their caller was gone before
    /// it had arrived.
    fn earlier(&self) -> Vec<(String, PathBuf, File)> {
        let mut out: Vec<_> = fs::read_dir(&self.parent)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                if name == self.name || session::check_id(&name).is_err() {
                    return None;
                }
                let lock = lock_nb(&e.path())?;
                Some((name, e.path(), lock))
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    fn delete(self) {
        let _ = fs::remove_dir_all(&self.dir);
        // Only when it was the last.
        let _ = fs::remove_dir(&self.parent);
    }

    fn send(self, tx: &Sender, acks: &Receiver<Vec<u8>>, gone: &Gone, with_earlier: bool) {
        let earlier = if with_earlier { self.earlier() } else { Vec::new() };
        let mut files = Vec::new();
        let mut problem = files_in(&self.dir, "", &mut files).err();
        for (name, dir, _) in &earlier {
            problem = files_in(dir, &format!("earlier/{name}/"), &mut files).err().or(problem);
        }
        let names: Vec<&String> = files.iter().map(|(n, _)| n).collect();
        // Told of one that could not be listed, the caller has all of it kept.
        let problem = problem.map(|e| e.to_string());
        let sent = tx
            .json(Kind::Progress, &json!({ "files": names, "problem": problem }))
            .and_then(|_| files.iter().try_for_each(|(n, p)| send_file(tx, n, p)))
            .and_then(|_| tx.send(Kind::FilesDone, b""));
        if sent.is_err() {
            return;
        }
        // Deleted only when the caller says all of it is safe there.
        while !gone.is() {
            match acks.recv_timeout(Duration::from_millis(200)) {
                Ok(a) if a == b"ok" => {
                    for (_, dir, _lock) in earlier {
                        let _ = fs::remove_dir_all(dir);
                    }
                    self.delete();
                    return;
                }
                Ok(_) => return,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => return,
            }
        }
    }
}

/// The plain files below a directory, by their names there, sorted.
fn files_in(dir: &Path, prefix: &str, out: &mut Vec<(String, PathBuf)>) -> io::Result<()> {
    let from = out.len();
    let mut dirs = vec![(dir.to_path_buf(), prefix.to_string())];
    while let Some((d, p)) = dirs.pop() {
        for e in fs::read_dir(&d)? {
            let e = e?;
            let t = e.file_type()?;
            let name = e
                .file_name()
                .into_string()
                .map_err(|n| io::Error::other(format!("{n:?} is not a name collect writes")))?;
            if t.is_dir() {
                dirs.push((e.path(), format!("{p}{name}/")));
            } else if t.is_file() && !name.starts_with('.') {
                // Not a temporary file of a write that was cut off, or the lock.
                out.push((format!("{p}{name}"), e.path()));
            }
        }
    }
    out[from..].sort();
    Ok(())
}

fn send_file(tx: &Sender, name: &str, path: &Path) -> io::Result<()> {
    let mut f = match File::open(path).and_then(|f| f.metadata().map(|m| (f, m.len()))) {
        Ok(f) => f,
        // Left out, and so named as missing by the caller, who has the list.
        Err(_) => return Ok(()),
    };
    tx.json(Kind::File, &json!({ "name": name, "size": f.1 }))?;
    let mut digest = Sha256::new();
    let mut left = f.1;
    let mut buf = vec![0u8; wire::PIECE];
    while left > 0 {
        let n = (left as usize).min(buf.len());
        let Ok(n @ 1..) = f.0.read(&mut buf[..n]) else { break };
        digest.update(&buf[..n]);
        tx.send(Kind::Data, &buf[..n])?;
        left -= n as u64;
    }
    tx.send(Kind::FileEnd, wire::hex(&digest.finalize()).as_bytes())
}

/// Remove what a session's collects left behind, with the session. What is
/// being sent at this moment stays.
pub fn remove_outgoing(repo: &Repo, id: &str) {
    if session::check_id(id).is_err() {
        return;
    }
    let parent = outgoing_root(repo).join(id);
    for e in fs::read_dir(&parent).into_iter().flatten().flatten() {
        if e.file_type().is_ok_and(|t| t.is_dir())
            && let Some(_lock) = lock_nb(&e.path())
        {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    let _ = fs::remove_dir(&parent);
}

// ---- push ------------------------------------------------------------------

fn serve_push(link: Link, req: &Value) {
    let Link { repo, tx, mut rx } = link;
    let done = push::receive(&repo, req, &tx, &mut || {
        loop {
            match wire::receive(&mut rx)? {
                (Kind::Keepalive, _) => {}
                f => return Ok(f),
            }
        }
    });
    let id = req["instance"].as_str().map(str::to_string);
    let e = match done {
        Ok(v) => Envelope::ok("instance.push", id, v),
        Err(e) => Envelope::err("instance.push", id, e),
    };
    let _ = result(&tx, &e);
}

// ---- tunnels ---------------------------------------------------------------

/// A session's endpoint by the tunnel's name for it: an address and a port.
pub fn endpoint(r: &session::Record, to: &str, guest_port: Option<u16>) -> Result<(String, u16)> {
    let none = |m: String| Error::unsupported("no_such_endpoint", m);
    if to != "forward" {
        let key = match to {
            "vnc" => "vnc",
            "ssh" => "ssh",
            "engine-vnc" => "engine_vnc",
            _ => {
                return Err(Error::invalid(
                    "invalid_arguments",
                    format!("no endpoint is called {to}"),
                ));
            }
        };
        return r.endpoints[key]
            .as_str()
            .and_then(|e| e.rsplit_once(':'))
            .and_then(|(a, p)| Some((a.to_string(), p.parse().ok()?)))
            .map(reachable)
            .ok_or_else(|| none(format!("session {} has no {to} endpoint", r.id)));
    }
    let found: Vec<&Value> = r.endpoints["forwards"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["owner"] != "launcher" && guest_port.is_none_or(|p| f["guest_port"] == p))
        .collect();
    let f = match found.as_slice() {
        [] => return Err(none(format!("session {} has no such forward", r.id))),
        [one] => one,
        _ => {
            return Err(Error::invalid(
                "forward_ambiguous",
                format!("session {} has more than one forward; name one with --guest-port", r.id),
            )
            .with_details(json!({ "forwards": found })));
        }
    };
    if f["protocol"] != "tcp" {
        return Err(none("only TCP forwards can be tunnelled, and this one is UDP".into()));
    }
    let port = f["host_port"].as_u64().and_then(|p| u16::try_from(p).ok());
    Ok(reachable((
        f["host_address"].as_str().unwrap_or_default().to_string(),
        port.ok_or_else(|| none("the forward has no port".into()))?,
    )))
}

/// Every interface is reached through loopback.
fn reachable((addr, port): (String, u16)) -> (String, u16) {
    match addr.as_str() {
        "" | "0.0.0.0" | "*" | "localhost" => ("127.0.0.1".into(), port),
        _ => (addr, port),
    }
}

fn of_live_session(repo: &Repo, req: &Value) -> Result<(session::Record, (String, u16))> {
    let r = session::find(repo, req["session"].as_str().unwrap_or_default())?;
    crate::guest::running(&r)?;
    let port = req["guest_port"].as_u64().and_then(|p| u16::try_from(p).ok());
    let at = endpoint(&r, req["to"].as_str().unwrap_or_default(), port)?;
    Ok((r, at))
}

/// One connection of a tunnel. The session is looked up again for each, and its
/// QEMU seen alive after connecting: it holds its listeners for as long as it
/// lives, so what was reached is this session's and not that of a guest which
/// got the port after it.
fn relay(link: Link, req: &Value) {
    let Link { repo, tx, rx } = link;
    let connected = of_live_session(&repo, req).and_then(|(r, (addr, port))| {
        let s = TcpStream::connect((addr.as_str(), port)).map_err(|e| {
            Error::transport(
                "endpoint_unreachable",
                format!("connecting to {addr}:{port} on the host: {e}"),
            )
        })?;
        if !r.qemu.as_ref().is_some_and(process::alive) {
            return Err(Error::conflict(
                "session_not_running",
                format!("session {} has ended", r.id),
            ));
        }
        Ok(s)
    });
    let sock = match connected {
        Ok(s) => s,
        Err(e) => {
            let _ = result(&tx, &Envelope::err("tunnel", None, e));
            return;
        }
    };
    let _ = sock.set_nodelay(true);
    let clones = sock.try_clone().and_then(|a| Ok((a, sock.try_clone()?)));
    let (Ok((writing, ending)), Ok(())) = (clones, tx.send(Kind::Ready, b"")) else {
        return;
    };
    let gone = Gone::default();
    let written = Arc::new(Mutex::new(false));
    let feeding = {
        let written = written.clone();
        feed(writing, move || {
            let _ = ending.shutdown(Shutdown::Write);
            *written.lock().unwrap_or_else(|p| p.into_inner()) = true;
        })
    };
    let at_end = sock.try_clone().ok();
    let _acks = listen(rx, Some(feeding), gone.clone(), move || {
        if let Some(s) = at_end {
            let _ = s.shutdown(Shutdown::Both);
        }
    });
    let mut sock = sock;
    let mut buf = vec![0u8; 64 << 10];
    while let Ok(n @ 1..) = sock.read(&mut buf) {
        if tx.send(Kind::Stdout, &buf[..n]).is_err() {
            return;
        }
    }
    let _ = tx.send(Kind::StdoutEnd, b"");
    // The other direction may still have something to say.
    while !gone.is() && !*written.lock().unwrap_or_else(|p| p.into_inner()) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Say where the endpoint is, then nothing until the session is over.
fn watch(link: Link, req: &Value) {
    let Link { repo, tx, rx } = link;
    let id = req["session"].as_str().unwrap_or_default().to_string();
    let (addr, port) = match of_live_session(&repo, req) {
        Ok((_, at)) => at,
        Err(e) => {
            let _ = result(&tx, &Envelope::err("tunnel", None, e));
            return;
        }
    };
    if tx
        .json(Kind::Ready, &json!({ "endpoint": format!("{addr}:{port}") }))
        .is_err()
    {
        return;
    }
    let gone = Gone::default();
    let _acks = listen(rx, None, gone.clone(), || {});
    while !gone.is() {
        let state = session::find(&repo, &id).map(|r| {
            let qemu = r.qemu.as_ref().is_some_and(process::alive);
            (session::effective_state(&r), qemu)
        });
        match state {
            Ok((s, true)) if !s.terminal() => {}
            Ok((s, _)) => {
                let s = if s.terminal() { s } else { SessionState::Stopping };
                let _ = result(&tx, &Envelope::ok("tunnel", Some(id), json!({ "state": s })));
                return;
            }
            Err(e) => {
                let _ = result(&tx, &Envelope::err("tunnel", Some(id), e));
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that is quiet and then writes as it exits: how long it was
    /// quiet before is no sign that nothing more comes.
    #[test]
    fn quiet_counts_from_the_exit() {
        let (from, to) = pipe().unwrap();
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        let p = pump(from, Kind::Stdout, Sender::new(null));
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        p.state.lock().unwrap().idle_since = Some(long_ago);
        assert!(!p.over(Instant::now()));
        assert!(p.over(long_ago), "held open by something left running");
        drop(to);
    }
}
