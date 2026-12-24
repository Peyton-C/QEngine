//! This side of a request to another host: starting ssh, telling its failures
//! from the host's and the guest's, and taking what comes back.
//!
//! ssh runs with the user's own configuration, keys and known_hosts. The
//! remote command is the same for every request; what is asked goes to its
//! stdin, so no argument is quoted for a shell or seen by ssh. Nothing here
//! sends a request twice.

use super::wire::{self, Kind, Sender, Timed};
use super::{Host, root};
use crate::envelope::{API_VERSION, Envelope};
use crate::error::{Error, Result, Status};
use crate::session::{self, new_id};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What holds whatever the user's ssh_config says for the host. Nothing about
/// host keys, identities or timeouts: those are the user's. BatchMode keeps ssh
/// from asking anything, an unknown host key included, which it then refuses.
const OPTIONS: &[&str] = &[
    "LogLevel=ERROR",
    "BatchMode=yes",
    "RequestTTY=no",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
    // One of the user's that is there is used, and none is left behind.
    "ControlMaster=no",
    "PermitLocalCommand=no",
    "RemoteCommand=none",
    "ForkAfterAuthentication=no",
    "StdinNull=no",
    "SessionType=default",
];

/// The arguments ssh gets, all of them.
pub fn ssh_args(host: &Host, root: &str) -> Vec<String> {
    let mut args = Vec::new();
    for o in OPTIONS {
        args.push("-o".to_string());
        args.push(o.to_string());
    }
    args.push("--".into());
    args.push(host.as_str().into());
    args.push(format!("exec {root}/bin/qengine __remote"));
    args
}

pub fn setup_hint(host: &Host) -> String {
    format!("run scripts/remote/setup_host.sh {host}")
}

/// Text from a host, fit for a terminal: nothing in it moves the cursor or
/// starts an escape sequence.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

pub struct Conn {
    pub host: Host,
    pub hello: Value,
    pub tx: Sender,
    rx: Timed<ChildStdout>,
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.tx.close();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Conn {
    /// Connect, see that the qengine there speaks as this one does, and stop
    /// short of asking for anything.
    pub fn open(host: &Host) -> Result<Conn> {
        let root = root()?;
        let mut cmd = Command::new("ssh");
        cmd.args(ssh_args(host, &root))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        die_with_parent(&mut cmd, libc::SIGTERM);
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::transport("ssh_unavailable", format!("running ssh: {e}")))?;
        let stdin = child.stdin.take().expect("piped");
        let mut errors = child.stderr.take().expect("piped");
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let kept = stderr.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = errors.read(&mut buf) {
                let mut k = kept.lock().unwrap_or_else(|p| p.into_inner());
                if k.len() < 64 << 10 {
                    k.extend_from_slice(&buf[..n]);
                }
            }
        });
        let mut conn = Conn {
            host: host.clone(),
            hello: Value::Null,
            tx: Sender::new(stdin),
            rx: Timed::new(child.stdout.take().expect("piped")),
            child,
            stderr,
        };
        match conn.greet() {
            Ok(()) => {}
            Err(e) => return Err(conn.refused(&e)),
        }
        conn.check_version()?;
        conn.tx.keep_alive();
        Ok(conn)
    }

    fn greet(&mut self) -> io::Result<()> {
        let nonce = wire::nonce().map_err(|e| io::Error::other(e.message))?;
        self.rx.deadline = Some(Instant::now() + wire::SILENCE);
        let first = json!({ "protocol": wire::PROTOCOL, "nonce": nonce }).to_string() + "\n";
        self.tx.raw(first.as_bytes())?;
        let wanted = format!("{} {nonce}", wire::MAGIC).into_bytes();
        let mut left = wire::MAX_NOISE;
        loop {
            let l = wire::line(&mut self.rx, left)?;
            if l == wanted {
                break;
            }
            left = left.saturating_sub(l.len() + 1);
        }
        let (kind, payload) = wire::receive(&mut self.rx)?;
        if kind != Kind::Hello {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "no hello"));
        }
        self.hello = serde_json::from_slice(&payload).map_err(io::Error::other)?;
        self.rx.deadline = None;
        Ok(())
    }

    fn said(&self) -> String {
        // What ssh printed as it ended may still be on its way.
        std::thread::sleep(Duration::from_millis(50));
        let k = self.stderr.lock().unwrap_or_else(|p| p.into_inner());
        clean(String::from_utf8_lossy(&k).trim())
    }

    /// Why there was no hello. Only here does ssh's own exit status mean
    /// anything: with a hello, whatever failed after it is said in frames.
    fn refused(&mut self, why: &io::Error) -> Error {
        let until = Instant::now() + Duration::from_secs(2);
        let mut code = None;
        if why.kind() != io::ErrorKind::TimedOut {
            while Instant::now() < until {
                if let Ok(Some(s)) = self.child.try_wait() {
                    code = s.code();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let said = self.said();
        before_hello(&self.host, code, why.kind() == io::ErrorKind::TimedOut, &said)
    }

    fn check_version(&self) -> Result<()> {
        let h = &self.hello;
        let host = &self.host;
        let bad = |what: String| {
            Err(
                Error::unsupported("remote_cli_incompatible", format!("{what}; {}", setup_hint(host))).with_details(
                    json!({
                        "host": host.as_str(),
                        "reachable": true,
                        "remote": h,
                        "protocol": wire::PROTOCOL,
                        "api_version": API_VERSION,
                    }),
                ),
            )
        };
        if h["protocol"] != wire::PROTOCOL {
            return bad(format!(
                "the qengine on {host} speaks protocol {}, this one {}",
                h["protocol"],
                wire::PROTOCOL
            ));
        }
        if h["api_version"] != API_VERSION {
            return bad(format!(
                "the qengine on {host} has API version {}, this one {API_VERSION}",
                h["api_version"]
            ));
        }
        if h["install"] == "unfinished" {
            return bad(format!("setup of {host} did not finish"));
        }
        Ok(())
    }

    pub fn request(&mut self, v: &Value) -> Result<()> {
        self.tx.json(Kind::Request, v).map_err(|_| self.lost("not_sent", None))
    }

    /// The next frame that says something.
    pub fn heard(&mut self) -> io::Result<(Kind, Vec<u8>)> {
        loop {
            let (kind, payload) = wire::receive(&mut self.rx)?;
            if kind != Kind::Keepalive {
                return Ok((kind, payload));
            }
        }
    }

    /// The connection ended while something was still to come. `request` says
    /// whether what was asked may have been done: not_sent or may_have_run.
    pub fn lost(&self, request: &str, id: Option<&str>) -> Error {
        let said = self.said();
        let host = &self.host;
        let mut message = format!("the connection to {host} was lost");
        if !said.is_empty() {
            message += &format!(" ({})", said.lines().last().unwrap_or_default());
        }
        message += match request {
            "not_sent" => "; nothing was asked of it",
            _ => "; what was asked may have been done",
        };
        let mut details = json!({ "host": host.as_str(), "request": request, "ssh": said });
        if let Some(id) = id {
            details["reference"] = json!(host.reference(id));
        }
        Error::transport("host_connection_lost", message).with_details(details)
    }

    /// Take the rest of a result that began with `first`.
    fn result(&mut self, first: Vec<u8>) -> io::Result<Vec<u8>> {
        let mut out = first;
        loop {
            match self.heard()? {
                (Kind::Result, p) => {
                    if out.len() + p.len() > wire::MAX_RESULT {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "result too large"));
                    }
                    out.extend_from_slice(&p);
                }
                (Kind::ResultEnd, _) => return Ok(out),
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "out of turn")),
            }
        }
    }

    /// The envelope that ends a request, whose first piece may be there already.
    /// What the host said before it is passed over.
    pub fn finish(&mut self, first: Vec<u8>) -> io::Result<Envelope> {
        let mut first = first;
        while first.is_empty() {
            if let (Kind::Result, p) = self.heard()? {
                first = p;
            }
        }
        let bytes = self.result(first)?;
        self.envelope(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.message))
    }

    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn envelope(&self, bytes: &[u8]) -> Result<Envelope> {
        let v: Value = serde_json::from_slice(bytes).unwrap_or_default();
        let Some(mut e) = Envelope::from_host(&v) else {
            return Err(unreadable(&self.host));
        };
        // This side took the same words, so an older one there does not know
        // them.
        let here = crate::identity::runtime_build();
        if e.operation == "cli"
            && let Some(err) = &e.error
            && err.code == "invalid_arguments"
            && self.hello["git_revision"] != here["git_revision"]
        {
            e.error = Some(
                Error::unsupported(
                    "remote_cli_incompatible",
                    format!(
                        "the qengine on {}, at another revision, does not take this: {}; {}",
                        self.host,
                        err.message,
                        setup_hint(&self.host)
                    ),
                )
                .with_details(json!({ "host": self.host.as_str(), "remote": self.hello })),
            );
            e.status = Status::Unsupported;
        }
        // The ID becomes a reference to this very host. One that already names a
        // host, or that is anything else, would send the caller elsewhere.
        if e.id.as_deref().is_some_and(|id| id.contains(':')) {
            return Err(unreadable(&self.host));
        }
        e.host = Some(self.host.as_str().to_string());
        Ok(e)
    }
}

pub fn unreadable(host: &Host) -> Error {
    Error::unsupported(
        "remote_cli_incompatible",
        format!(
            "the qengine on {host} gave a result this one cannot read; {}",
            setup_hint(host)
        ),
    )
    .with_details(json!({ "host": host.as_str() }))
}

/// Have a child end with the thread that starts it, where the kernel can.
/// Elsewhere ssh notices by its stdin ending.
pub(crate) fn die_with_parent(cmd: &mut Command, signal: libc::c_int) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        let parent = std::process::id() as i32;
        // SAFETY: prctl and getppid are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, signal as libc::c_ulong) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::other("the parent is gone"));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (cmd, signal);
}

fn before_hello(host: &Host, code: Option<i32>, silent: bool, said: &str) -> Error {
    let has = |s: &str| said.contains(s);
    let last = said.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let unsupported = |code: &str, message: String| {
        Error::unsupported(code, message).with_details(json!({ "host": host.as_str(), "reachable": true, "ssh": said }))
    };
    let transport = |code: &str, message: String| {
        Error::transport(code, message).with_details(json!({ "host": host.as_str(), "reachable": false, "ssh": said }))
    };
    if silent {
        return transport(
            "host_unreachable",
            format!("{host} gave no answer in {} s", wire::SILENCE.as_secs()),
        );
    }
    match code {
        Some(255) | None => {
            if has("REMOTE HOST IDENTIFICATION HAS CHANGED") {
                transport(
                    "host_key_refused",
                    format!("the host key of {host} is not the one in known_hosts; ssh refused it"),
                )
            } else if has("Host key verification failed") || has("host key is known for") {
                transport(
                    "host_key_refused",
                    format!("ssh does not know the host key of {host}; connect to it once by hand and check the key"),
                )
            } else if has("Permission denied") || has("Too many authentication failures") {
                transport(
                    "host_auth_failed",
                    format!("{host} did not let ssh in without asking: {last}"),
                )
            } else if has("Bad configuration option") {
                Error::unsupported(
                    "ssh_unsupported",
                    format!(
                        "the ssh here does not take what qengine asks of it, which needs OpenSSH 8.7 or later: {last}"
                    ),
                )
                .with_details(json!({ "host": host.as_str(), "ssh": said }))
            } else if last.is_empty() {
                transport("host_unreachable", format!("ssh could not connect to {host}"))
            } else {
                transport("host_unreachable", format!("ssh could not connect to {host}: {last}"))
            }
        }
        // 126 and 127 are what POSIX shells and fish say; csh exits 1.
        Some(126 | 127) => unsupported(
            "remote_cli_missing",
            format!("{host} has no qengine for this; {}", setup_hint(host)),
        ),
        Some(1) if has("not found") || has("No such file") => unsupported(
            "remote_cli_missing",
            format!("{host} has no qengine for this; {}", setup_hint(host)),
        ),
        Some(c) => unsupported(
            "remote_cli_incompatible",
            format!(
                "the qengine on {host} does not take requests from this one (it exited {c}{}); {}",
                if last.is_empty() {
                    String::new()
                } else {
                    format!(", {last}")
                },
                setup_hint(host)
            ),
        ),
    }
}

/// Where files that come back go.
pub enum Into {
    /// `collect --out`: a directory, made if needed.
    Directory(PathBuf),
    /// `screenshot`: one file, whatever the host calls it.
    File(PathBuf),
}

/// The names collect writes. A host that sends another, a `.bashrc` for a
/// `--out` of the home directory, does not get it written.
const COLLECTED: &[&str] = &[
    "collect.json",
    "identity.json",
    "journal-stream.jsonl",
    "journal.jsonl",
    "journal.txt",
    "launcher.log",
    "qmp-events.jsonl",
    "quit-reasons.json",
    "serial.log",
    "session.json",
    "supervisor.log",
];
const MAX_FILES: usize = 10_000;

fn collected_name(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    let parts: Vec<&str> = p
        .components()
        .map(|c| match c {
            Component::Normal(c) => c.to_str().filter(|c| !c.starts_with('.')),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let clean = name.len() <= 1024 && !name.chars().any(char::is_control) && parts.join("/") == name;
    let known = match parts.as_slice() {
        [one] if COLLECTED.contains(one) => true,
        // A later qengine may collect more. It gets a directory of its own,
        // where no name means anything to anybody.
        [one] if clean => return Some(Path::new("other").join(one)),
        [_] => false,
        [first, ..] => ["attempts", "earlier"].contains(first) && parts.len() <= 8,
        [] => false,
    };
    (clean && known).then(|| p.to_path_buf())
}

/// Files arriving, each written beside its place and moved there once whole.
pub struct Files {
    to: Into,
    expected: Vec<String>,
    arrived: Vec<String>,
    problems: Vec<Value>,
    /// Whether the host has said what there is.
    listed: bool,
    open: Option<Arriving>,
}

struct Arriving {
    name: String,
    size: u64,
    got: u64,
    digest: Sha256,
    /// None once writing it failed: the rest is read and dropped.
    file: Option<(File, PathBuf, PathBuf)>,
}

impl Files {
    pub fn new(to: Into) -> Result<Files> {
        // Before anything is asked of the host, whose collect is of no use when
        // it has nowhere to go.
        match &to {
            Into::Directory(d) => fs::create_dir_all(d).map_err(|e| Error::io("creating", d, e))?,
            Into::File(f) => {
                if let Some(parent) = f.parent().filter(|p| !p.as_os_str().is_empty()) {
                    fs::create_dir_all(parent).map_err(|e| Error::io("creating", parent, e))?;
                }
                if f.is_dir() || f.file_name().is_none() {
                    return Err(Error::invalid(
                        "invalid_path",
                        format!("{} is a directory", f.display()),
                    ));
                }
            }
        }
        Ok(Files {
            to,
            expected: Vec::new(),
            arrived: Vec::new(),
            problems: Vec::new(),
            listed: false,
            open: None,
        })
    }

    /// The caller's own path for what comes back.
    pub fn path(&self) -> PathBuf {
        let p = match &self.to {
            Into::Directory(p) | Into::File(p) => p,
        };
        p.canonicalize()
            .or_else(|_| std::path::absolute(p))
            .unwrap_or_else(|_| p.clone())
    }

    fn place(&self, name: &str) -> io::Result<PathBuf> {
        let refuse = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        match &self.to {
            Into::File(p) => {
                if self.arrived.is_empty() {
                    Ok(p.clone())
                } else {
                    Err(refuse("more than one file for a screenshot"))
                }
            }
            Into::Directory(d) => {
                let rel = collected_name(name).ok_or_else(|| refuse("not a name collect writes"))?;
                let mut dir = d.clone();
                for c in rel.parent().into_iter().flat_map(Path::components) {
                    dir.push(c);
                    // A link left at a name is replaced, not followed.
                    if dir.is_symlink() {
                        fs::remove_file(&dir)?;
                    }
                    match fs::DirBuilder::new().mode(0o700).create(&dir) {
                        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                        _ => {}
                    }
                }
                Ok(d.join(rel))
            }
        }
    }

    fn begin(&mut self, v: &Value) -> io::Result<()> {
        if self.open.is_some() || self.arrived.len() + self.problems.len() >= MAX_FILES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "files out of turn"));
        }
        let name = v["name"].as_str().unwrap_or_default().to_string();
        let opened = self.place(&name).and_then(|dst| {
            let dir = dst
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let id = new_id().map_err(|e| io::Error::other(e.message))?;
            let base = dst.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let tmp = dir.join(format!(".{base}.{id}.partial"));
            let f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
            Ok((f, tmp, dst))
        });
        let file = match opened {
            Ok(f) => Some(f),
            Err(e) => {
                self.problems
                    .push(json!({ "name": clean(&name), "reason": e.to_string() }));
                None
            }
        };
        self.open = Some(Arriving {
            name,
            size: v["size"].as_u64().unwrap_or(0),
            got: 0,
            digest: Sha256::new(),
            file,
        });
        Ok(())
    }

    fn data(&mut self, bytes: &[u8]) -> io::Result<()> {
        let Some(a) = &mut self.open else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "data out of turn"));
        };
        a.got += bytes.len() as u64;
        // A file still growing when its size was taken is sent to that size.
        if a.got > a.size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "more than was announced"));
        }
        a.digest.update(bytes);
        if let Some((f, tmp, _)) = &mut a.file
            && let Err(e) = f.write_all(bytes)
        {
            let _ = fs::remove_file(tmp);
            self.problems
                .push(json!({ "name": clean(&a.name), "reason": e.to_string() }));
            a.file = None;
        }
        Ok(())
    }

    fn end(&mut self, digest: &[u8]) -> io::Result<()> {
        let Some(a) = self.open.take() else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "an end out of turn"));
        };
        let Some((f, tmp, dst)) = a.file else { return Ok(()) };
        let whole = a.got == a.size && wire::hex(&a.digest.finalize()).as_bytes() == digest;
        let done = if whole {
            f.sync_all().and_then(|_| fs::rename(&tmp, &dst))
        } else {
            Err(io::Error::other("it arrived damaged"))
        };
        match done {
            Ok(()) => self.arrived.push(a.name),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                self.problems
                    .push(json!({ "name": clean(&a.name), "reason": e.to_string() }));
            }
        }
        Ok(())
    }

    /// Once the host has sent all it will: whether that was all there had to be,
    /// and safe here. `ok` says whether the command that wrote it succeeded.
    fn settle(&mut self, ok: bool) {
        let mut wrong = |why: &str| self.problems.push(json!({ "name": null, "reason": why }));
        if self.open.is_some() {
            wrong("a file did not end");
        }
        if ok && !self.listed {
            wrong("the host did not say which files there are");
        }
        if ok && matches!(self.to, Into::File(_)) && self.arrived.len() != 1 {
            wrong("no picture came");
        }
        // The host deletes its own on our word, so the names have to last too.
        let dirs: std::collections::BTreeSet<PathBuf> = match &self.to {
            Into::Directory(d) => (self.arrived.iter())
                .filter_map(|n| collected_name(n))
                .flat_map(|n| n.ancestors().skip(1).map(|a| d.join(a)).collect::<Vec<_>>())
                .collect(),
            Into::File(f) => std::iter::once(match f.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
                _ => PathBuf::from("."),
            })
            .collect(),
        };
        for d in dirs {
            if let Err(e) = File::open(&d).and_then(|f| f.sync_all()) {
                self.problems
                    .push(json!({ "name": null, "reason": format!("syncing {}: {e}", d.display()) }));
            }
        }
    }

    fn missing(&self) -> Vec<String> {
        self.expected
            .iter()
            .filter(|n| !self.arrived.contains(n))
            .map(|n| clean(n))
            .collect()
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        if let Some(Arriving {
            file: Some((_, tmp, _)),
            ..
        }) = &self.open
        {
            let _ = fs::remove_file(tmp);
        }
    }
}

/// One command for the host's qengine.
pub struct Run<'a> {
    pub argv: Vec<String>,
    pub json: bool,
    /// Pass the guest's own output on as it is, for `exec`. Whatever else the
    /// host prints is made fit for a terminal, and none of it is a result.
    pub raw: bool,
    /// Names this request, for a start, in the session's record.
    pub start_request: Option<String>,
    /// The session it is about, for `collect` and `screenshot`.
    pub session: Option<String>,
    /// Pass this process's stdin on.
    pub stdin: bool,
    /// Reserve a session for this instance first and start under it.
    pub reserve: Option<String>,
    /// Told of the reserved session before it starts.
    pub on_session: Option<&'a mut dyn FnMut(&str)>,
    pub files: Option<Files>,
}

/// How a request failed, and the session it had by then.
pub struct Failed {
    pub error: Error,
    pub session: Option<String>,
    /// Whether the connection was lost after the request went out.
    pub lost: bool,
}

impl From<Error> for Failed {
    fn from(error: Error) -> Failed {
        Failed {
            error,
            session: None,
            lost: false,
        }
    }
}

pub fn run(host: &Host, mut r: Run) -> std::result::Result<Envelope, Failed> {
    let mut conn = Conn::open(host)?;
    let out = match &r.files {
        None => Value::Null,
        Some(Files {
            to: Into::Directory(_), ..
        }) => json!("collect"),
        Some(_) => json!("screenshot"),
    };
    conn.request(&json!({
        "op": "run",
        "argv": r.argv,
        "json": r.json,
        "session": r.session,
        "stdin": r.stdin,
        "reserve": r.reserve,
        "start_request": r.start_request,
        "out": out,
    }))?;
    if r.stdin {
        let tx = conn.tx.clone();
        std::thread::spawn(move || {
            let mut from = io::stdin();
            let mut buf = vec![0u8; 64 << 10];
            loop {
                match from.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) if tx.send(Kind::Stdin, &buf[..n]).is_ok() => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    _ => return,
                }
            }
            let _ = tx.send(Kind::StdinEnd, b"");
        });
    }
    let mut session = None;
    let mut envelope = None;
    let ended = loop {
        let (kind, payload) = match conn.heard() {
            Ok(f) => f,
            Err(e) => break Err(e),
        };
        let took = match kind {
            Kind::Stdout if r.raw => {
                let mut o = io::stdout().lock();
                if o.write_all(&payload).and_then(|_| o.flush()).is_err() {
                    // As a local exec ends when nobody reads it any more.
                    return Err(Error::new(Status::Cancelled, "output_closed", "nothing reads the output").into());
                }
                Ok(())
            }
            Kind::Stdout => Ok(()),
            Kind::Stderr if r.raw => {
                let _ = io::stderr().lock().write_all(&payload);
                Ok(())
            }
            Kind::Stderr => {
                let _ = io::stderr()
                    .lock()
                    .write_all(clean(&String::from_utf8_lossy(&payload)).as_bytes());
                Ok(())
            }
            Kind::Session => {
                let id = String::from_utf8_lossy(&payload).into_owned();
                match session::check_id(&id) {
                    Ok(()) => {
                        if let Some(f) = &mut r.on_session {
                            f(&id);
                        }
                        session = Some(id);
                        conn.tx.send(Kind::Ack, b"")
                    }
                    Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e.message)),
                }
            }
            Kind::Result => match conn.result(payload) {
                Ok(bytes) => {
                    envelope = Some(conn.envelope(&bytes)?);
                    if r.files.is_none() {
                        break Ok(());
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Kind::Progress if r.files.is_some() => {
                let v: Value = serde_json::from_slice(&payload).unwrap_or_default();
                if let (Some(f), Some(names)) = (&mut r.files, v["files"].as_array()) {
                    f.expected = names.iter().filter_map(|n| n.as_str().map(str::to_string)).collect();
                    f.listed = true;
                    if let Some(p) = v["problem"].as_str() {
                        f.problems.push(json!({ "name": null, "reason": clean(p) }));
                    }
                }
                Ok(())
            }
            Kind::File | Kind::Data | Kind::FileEnd | Kind::FilesDone if r.files.is_some() => {
                let f = r.files.as_mut().expect("asked above");
                match kind {
                    Kind::File => f.begin(&serde_json::from_slice(&payload).unwrap_or_default()),
                    Kind::Data => f.data(&payload),
                    Kind::FileEnd => f.end(&payload),
                    _ => {
                        let ok = envelope.as_ref().is_some_and(|e| e.error.is_none());
                        f.settle(ok);
                        let whole = f.missing().is_empty() && f.problems.is_empty();
                        // Kept there unless all of them are safe here.
                        let _ = conn.tx.send(Kind::Ack, if whole { b"ok" } else { b"kept" });
                        // The host ends once it has heard. An ssh killed before
                        // that may take the ack along, and the files would stay
                        // there.
                        conn.rx.deadline = Some(Instant::now() + Duration::from_secs(10));
                        while conn.heard().is_ok() {}
                        break Ok(());
                    }
                }
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "out of turn")),
        };
        if let Err(e) = took {
            break Err(e);
        }
    };
    let id = session.clone().or(r.session.clone());
    let Some(mut envelope) = envelope else {
        return Err(Failed {
            error: conn.lost("may_have_run", id.as_deref()),
            session,
            lost: true,
        });
    };
    if let Some(f) = &r.files {
        let problem = ended.is_err() || !f.missing().is_empty() || !f.problems.is_empty();
        localise(&mut envelope, f);
        if problem {
            let error = Error::transport(
                "transfer_incomplete",
                format!(
                    "{} of {} files arrived from {host}; all of them stay there for the next try",
                    f.arrived.len(),
                    f.expected.len()
                ),
            )
            .with_details(json!({
                "host": host.as_str(),
                "arrived": f.arrived,
                "missing": f.missing(),
                "problems": f.problems,
                "result": envelope.result,
                "error": envelope.error,
            }));
            envelope.status = error.status;
            envelope.error = Some(error);
            envelope.result = None;
        }
    }
    Ok(envelope)
}

/// Name the caller's own paths in a result whose files have come here.
fn localise(e: &mut Envelope, f: &Files) {
    let Some(r) = e.result.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    let key = match f.to {
        Into::Directory(_) => "out",
        Into::File(_) => "path",
    };
    if let Some(was) = r.insert(key.into(), json!(f.path())) {
        r.insert("host_path".into(), was);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Host {
        Host::parse("qengine-1").unwrap()
    }

    #[test]
    fn ssh_gets_no_word_of_the_request() {
        let a = ssh_args(&host(), "~/qengine-host");
        assert_eq!(
            &a[a.len() - 3..],
            ["--", "qengine-1", "exec ~/qengine-host/bin/qengine __remote"]
        );
        let text = a.join(" ");
        assert!(!text.to_lowercase().contains("hostkey"));
        assert!(!text.contains("KnownHosts"));
        assert!(text.contains("ForwardAgent=no"));
    }

    #[test]
    fn failures_before_a_hello() {
        let c = |code, silent, said| {
            let e = before_hello(&host(), code, silent, said);
            (e.code.clone(), e.status, e.details.unwrap()["reachable"].clone())
        };
        let t = Status::TransportFailure;
        let u = Status::Unsupported;
        for (code, silent, said, want, status, reachable) in [
            (
                Some(255),
                false,
                "ssh: connect to host x port 22: No route to host",
                "host_unreachable",
                t,
                false,
            ),
            (
                Some(255),
                false,
                "ssh: Could not resolve hostname x: Name or service not known",
                "host_unreachable",
                t,
                false,
            ),
            (Some(255), false, "", "host_unreachable", t, false),
            (None, true, "", "host_unreachable", t, false),
            (
                Some(255),
                false,
                "@@@\nREMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.",
                "host_key_refused",
                t,
                false,
            ),
            (
                Some(255),
                false,
                "No ED25519 host key is known for x and you have requested strict checking.\nHost key verification failed.",
                "host_key_refused",
                t,
                false,
            ),
            (
                Some(255),
                false,
                "p@x: Permission denied (publickey).",
                "host_auth_failed",
                t,
                false,
            ),
            (
                Some(127),
                false,
                "bash: line 1: /home/p/qengine-host/bin/qengine: No such file or directory",
                "remote_cli_missing",
                u,
                true,
            ),
            (Some(126), false, "", "remote_cli_missing", u, true),
            (
                Some(2),
                false,
                "error: unrecognized subcommand '__remote'",
                "remote_cli_incompatible",
                u,
                true,
            ),
            (Some(0), false, "", "remote_cli_incompatible", u, true),
        ] {
            assert_eq!(c(code, silent, said), (want.into(), status, json!(reachable)), "{said}");
        }
        let e = before_hello(
            &host(),
            Some(255),
            false,
            "command-line: line 0: Bad configuration option: sessiontype",
        );
        assert_eq!((e.code.as_str(), e.status), ("ssh_unsupported", u));
        // An ssh that says so in escapes says it without them.
        assert_eq!(clean("a\x1b[2Jb\u{9b}c\n"), "a\u{fffd}[2Jb\u{fffd}c\n");
    }

    #[test]
    fn names_a_host_may_give_a_collected_file() {
        for ok in [
            "session.json",
            "attempts/1/serial.log",
            "earlier/abcdefgh23/journal.txt",
        ] {
            assert!(collected_name(ok).is_some(), "{ok}");
        }
        for bad in [
            "",
            ".bashrc",
            "../session.json",
            "/etc/passwd",
            "attempts/../../x",
            "attempts/.ssh/x",
            "attempts//x",
            "./session.json",
            "attempts/a\nb",
            "other/x",
        ] {
            assert!(collected_name(bad).is_none(), "{bad:?}");
        }
        assert_eq!(collected_name("Makefile"), Some("other/Makefile".into()));
    }

    fn take(f: &mut Files, name: &str, bytes: &[u8]) {
        f.begin(&json!({ "name": name, "size": bytes.len() })).unwrap();
        f.data(bytes).unwrap();
        f.end(wire::hex(&Sha256::digest(bytes)).as_bytes()).unwrap();
    }

    #[test]
    fn files_arrive_whole_or_not_at_all() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        let mut f = Files::new(Into::Directory(out.clone())).unwrap();
        f.expected = vec![
            "session.json".into(),
            "attempts/1/a.log".into(),
            ".bashrc".into(),
            "serial.log".into(),
        ];
        take(&mut f, "session.json", b"one");
        // A link where a directory goes is replaced, and nothing goes through it.
        std::os::unix::fs::symlink(d.path(), out.join("attempts")).unwrap();
        take(&mut f, "attempts/1/a.log", b"two");
        assert!(!d.path().join("1").exists());
        take(&mut f, ".bashrc", b"three");
        f.begin(&json!({ "name": "serial.log", "size": 4 })).unwrap();
        f.data(b"dama").unwrap();
        f.end(b"00").unwrap();
        assert_eq!(fs::read(out.join("session.json")).unwrap(), b"one");
        assert_eq!(fs::read(out.join("attempts/1/a.log")).unwrap(), b"two");
        assert_eq!(f.missing(), [".bashrc", "serial.log"]);
        assert_eq!(f.problems.len(), 2);
        f.listed = true;
        f.settle(true);
        assert_eq!(f.problems.len(), 2, "nothing else is wrong");
        // One that never ends leaves nothing.
        f.begin(&json!({ "name": "launcher.log", "size": 9 })).unwrap();
        f.data(b"x").unwrap();
        assert!(f.data(&[0; 9]).is_err());
        drop(f);
        let mut left: Vec<_> = fs::read_dir(&out).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["attempts", "session.json"]);
    }

    #[test]
    fn a_screenshot_goes_where_the_caller_said() {
        let d = tempfile::tempdir().unwrap();
        let mut f = Files::new(Into::File(d.path().join("shot.png"))).unwrap();
        take(&mut f, "../../.bashrc", b"png");
        assert_eq!(fs::read(d.path().join("shot.png")).unwrap(), b"png");
        f.listed = true;
        f.settle(true);
        assert!(f.problems.is_empty());
        take(&mut f, "another", b"png");
        assert_eq!(f.problems.len(), 1);
        // An older picture at the path is not the one asked for.
        let mut f = Files::new(Into::File(d.path().join("shot.png"))).unwrap();
        f.settle(true);
        assert_eq!(f.problems.len(), 2);
        // A command that failed has none to send.
        let mut f = Files::new(Into::File(d.path().join("shot.png"))).unwrap();
        f.settle(false);
        assert!(f.problems.is_empty());
        assert!(Files::new(Into::File(d.path().to_path_buf())).is_err());
    }
}
