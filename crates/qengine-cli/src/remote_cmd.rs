//! `--host`, `HOST:ID`, push, tunnel and the hidden `__remote`: the CLI over
//! qengine_core::remote.
//!
//! A command for another host is sent as the caller's own words, not as a
//! rebuilt command line, so an option this file knows nothing of still arrives.
//! Which word is what comes from clap's definitions.

use crate::{Cli, Command, HostCmd};
use clap::{Args, CommandFactory, Parser, ValueEnum};
use qengine_core::envelope::Envelope;
use qengine_core::error::Status;
use qengine_core::instance::Repo;
use qengine_core::remote::client::{self, Files, Into, Run, clean};
use qengine_core::remote::serve::{self, Traits};
use qengine_core::remote::{self, Host, push, tunnel};
use qengine_core::{Error, Result, input, launch, session};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct PushArgs {
    /// The instance under build/instances to copy to --host.
    pub instance: String,
    /// Leave a data disk, SD card or internal drive as it is on the host when
    /// it changed there, and update the rest.
    #[arg(long, conflicts_with = "replace_data")]
    pub keep_data: bool,
    /// Overwrite such a disk with the one here. What the host's guests wrote to
    /// it is lost.
    #[arg(long)]
    pub replace_data: bool,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum EndpointArg {
    /// The display's VNC server.
    Vnc,
    /// The forward to the guest's SSH.
    Ssh,
    /// Legacy Engine's own VNC server.
    EngineVnc,
    /// A forward made with `start --forward`.
    Forward,
}

#[derive(Args)]
pub struct TunnelArgs {
    /// The session, as HOST:ID.
    pub session: String,
    /// Which of its endpoints to reach.
    #[arg(long, value_enum, default_value = "vnc")]
    pub to: EndpointArg,
    /// With --to forward, the guest's port, needed when there is more than one.
    #[arg(long, value_name = "PORT")]
    pub guest_port: Option<u16>,
    /// The port to listen on at 127.0.0.1. A free one by default.
    #[arg(long, value_name = "PORT", default_value_t = 0)]
    pub port: u16,
}

// ---- the caller's words ----------------------------------------------------

/// One argument of the command line, with its value if that was a word of its
/// own.
#[derive(Debug)]
struct Word {
    raw: Vec<String>,
    /// clap's name for the option or positional, a subcommand's own name, or
    /// `--`.
    id: String,
    value: Option<String>,
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Sub,
    Opt,
    Pos,
    Dashes,
}

/// Tell the words of a command line apart, which clap has accepted already.
fn words(args: &[String]) -> Vec<Word> {
    let mut root = Cli::command();
    root.build();
    let mut cmd = &root;
    let mut at = 0;
    let mut dashed = false;
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if !dashed && a == "--" {
            dashed = true;
            out.push(Word {
                raw: vec![a.clone()],
                id: "--".into(),
                value: None,
                kind: Kind::Dashes,
            });
            continue;
        }
        if !dashed && let Some(long) = a.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (long, None),
            };
            let arg = cmd.get_arguments().find(|x| x.get_long() == Some(name));
            let mut raw = vec![a.clone()];
            let mut value = inline;
            if value.is_none()
                && arg.is_some_and(|x| x.get_action().takes_values())
                && let Some(v) = it.next()
            {
                raw.push(v.clone());
                value = Some(v.clone());
            }
            out.push(Word {
                raw,
                id: arg.map_or(name, |x| x.get_id().as_str()).to_string(),
                value,
                kind: Kind::Opt,
            });
            continue;
        }
        if !dashed && let Some(sub) = cmd.find_subcommand(a) {
            cmd = sub;
            at = 0;
            out.push(Word {
                raw: vec![a.clone()],
                id: sub.get_name().to_string(),
                value: None,
                kind: Kind::Sub,
            });
            continue;
        }
        let last = cmd.get_positionals().find(|p| p.is_last_set()).filter(|_| dashed);
        let arg = last.or_else(|| cmd.get_positionals().nth(at));
        if last.is_none() && !arg.is_some_and(|p| p.get_num_args().is_some_and(|n| n.max_values() > 1)) {
            at += 1;
        }
        out.push(Word {
            raw: vec![a.clone()],
            id: arg.map_or("", |p| p.get_id().as_str()).to_string(),
            value: Some(a.clone()),
            kind: Kind::Pos,
        });
    }
    out
}

fn is_session(w: &Word) -> bool {
    matches!(w.kind, Kind::Pos | Kind::Opt) && matches!(w.id.as_str(), "session" | "sessions")
}

/// What a command line asks of another host.
pub struct Request {
    pub host: Host,
    words: Vec<Word>,
    /// The subcommands' names.
    path: Vec<String>,
}

/// The host a command line names, by --host or by a reference, or None for one
/// that is for here.
pub fn target(args: &[String], flag: Option<&str>) -> Result<Option<Request>> {
    // Every local command comes through here, so nothing is taken apart that
    // names no host.
    if flag.is_none() && !args.iter().any(|a| a.contains(':')) {
        return Ok(None);
    }
    let words = words(args);
    let mut host = flag.map(Host::parse).transpose()?;
    let mut bare = false;
    for w in words.iter().filter(|w| is_session(w)) {
        match remote::parse_reference(w.value.as_deref().unwrap_or_default())? {
            None => bare = true,
            Some((h, _)) => match &host {
                Some(o) if *o != h => {
                    return Err(Error::invalid(
                        "host_mismatch",
                        format!("this names both {o} and {h}; one command is for one host"),
                    ));
                }
                _ => host = Some(h),
            },
        }
    }
    let Some(host) = host else { return Ok(None) };
    if bare && flag.is_none() {
        return Err(Error::invalid(
            "host_mismatch",
            format!("this names sessions of {host} and of this host; one command is for one host"),
        ));
    }
    let path = (words.iter())
        .filter(|w| w.kind == Kind::Sub)
        .map(|w| w.id.clone())
        .collect();
    Ok(Some(Request { host, words, path }))
}

/// Whether a command can run on another host, and how.
fn traits(path: &[&str]) -> Option<Traits> {
    let lives_on = match path {
        ["exec" | "wait" | "health" | "screenshot" | "input", ..] | ["access", "probe"] => false,
        // Whatever these do is finished whether or not anyone waits for it.
        [
            "inspect" | "instance" | "reserve" | "start" | "stop" | "session" | "layer" | "snapshot" | "access"
            | "collect",
            ..,
        ] => true,
        ["host", "probe"] => false,
        _ => return None,
    };
    Some(Traits { lives_on })
}

/// The envelope's operation for a command that got no envelope from the host.
fn operation(path: &[String]) -> String {
    let p: Vec<&str> = path.iter().map(String::as_str).collect();
    match p.as_slice() {
        ["inspect"] => "instance.inspect".into(),
        ["exec"] => "guest.exec".into(),
        ["push"] => "instance.push".into(),
        ["tunnel"] => "tunnel".into(),
        [one] => format!("session.{one}"),
        [a, b, ..] => format!("{a}.{}", b.replace('-', "_")),
        [] => "cli".into(),
    }
}

fn unsupported(path: &[String]) -> Error {
    Error::unsupported(
        "host_unsupported",
        format!(
            "qengine {} works on this host alone and takes no --host",
            path.join(" ")
        ),
    )
}

// ---- running one -----------------------------------------------------------

/// The words as the host gets them, and what they say about files here.
struct Sent {
    argv: Vec<String>,
    session: Option<String>,
    out: Option<PathBuf>,
    instance: Option<String>,
}

impl Request {
    fn has(&self, id: &str) -> bool {
        self.words.iter().any(|w| w.kind == Kind::Opt && w.id == id)
    }

    fn sent(&self) -> Result<Sent> {
        let path: Vec<&str> = self.path.iter().map(String::as_str).collect();
        let command = path[0];
        let mut s = Sent {
            argv: Vec::new(),
            session: None,
            out: None,
            instance: None,
        };
        for w in &self.words {
            let value = w.value.clone().unwrap_or_default();
            match (w.kind, w.id.as_str()) {
                (Kind::Opt, "json" | "root" | "on") => {}
                // The host puts in a directory of its own for these.
                (Kind::Opt, "out") if command == "collect" => s.out = Some(value.into()),
                (Kind::Pos, "path") if command == "screenshot" => s.out = Some(value.into()),
                (Kind::Pos, "on_host") if command == "host" => {}
                _ if is_session(w) => {
                    let id = match remote::parse_reference(&value)? {
                        Some((_, id)) => id,
                        None => value,
                    };
                    session::check_id(&id)?;
                    if w.kind == Kind::Opt {
                        s.argv.push("--session".into());
                    }
                    s.argv.push(id.clone());
                    s.session = Some(id);
                }
                // A path from here would name another file there, or none.
                (Kind::Opt, "drive" | "read_only_drive" | "identity") if !value.starts_with('/') => {
                    return Err(Error::invalid(
                        "path_not_absolute",
                        format!(
                            "--{} {value} names a file on {}, and has to be an absolute path there",
                            w.id.replace('_', "-"),
                            self.host
                        ),
                    ));
                }
                (kind, id) => {
                    if kind == Kind::Pos && id == "instance" {
                        s.instance = Some(value);
                    }
                    s.argv.extend(w.raw.iter().cloned());
                    // An ssh login has no display and no PipeWire of a desktop.
                    if kind == Kind::Sub && id == "start" && command == "start" && !self.has("profile") {
                        s.argv.extend(["--profile".to_string(), "boot".into()]);
                    }
                }
            }
        }
        Ok(s)
    }

    /// Say which of the caller's launcher settings stay here.
    fn note_environment(&self) {
        let launches = matches!(self.path[0].as_str(), "start" | "inspect")
            || self.path[0] == "instance" && self.path[1] != "remove"
            || self.path == ["snapshot", "inspect"];
        if !launches || self.has("ignore_env") {
            return;
        }
        let set: Vec<&str> = (launch::LAUNCH_KEYS.iter().copied())
            .filter(|k| std::env::var_os(k).is_some())
            .collect();
        if !set.is_empty() {
            eprintln!(
                "note      {} set here is not passed on to {}",
                set.join(", "),
                self.host
            );
        }
    }

    fn failed(&self, id: Option<&str>, e: Error) -> Envelope {
        let mut e = Envelope::err(&operation(&self.path), id.map(|i| self.host.reference(i)), e);
        e.host = Some(self.host.as_str().into());
        e
    }

    pub fn run(&self, json: bool) -> Envelope {
        match self.run_inner(json) {
            Ok(e) => e,
            Err(e) => self.failed(None, e),
        }
    }

    fn run_inner(&self, json: bool) -> Result<Envelope> {
        let path: Vec<&str> = self.path.iter().map(String::as_str).collect();
        if traits(&path).is_none() {
            return Err(unsupported(&self.path));
        }
        let sent = self.sent()?;
        self.note_environment();
        let starting = path[0] == "start";
        let files = match (&sent.out, path[0]) {
            (Some(p), "collect") => Some(Files::new(Into::Directory(p.clone()))?),
            (Some(p), _) => Some(Files::new(Into::File(p.clone()))?),
            (None, _) => None,
        };
        let start_request = starting.then(session::new_id).transpose()?;
        let of_session = |e: &Envelope| {
            ["session.", "access.", "guest.", "input."]
                .iter()
                .any(|p| e.operation.starts_with(p))
        };
        let mut say = |id: &str| eprintln!("session   {}", self.host.reference(id));
        let asked = Instant::now();
        let done = client::run(
            &self.host,
            Run {
                argv: sent.argv,
                json,
                raw: path[0] == "exec" && !json,
                start_request: start_request.clone(),
                session: sent.session.clone(),
                stdin: path[0] == "exec" && self.has("stdin") && !json,
                reserve: sent.instance.filter(|_| starting && sent.session.is_none()),
                on_session: Some(&mut say),
                files,
            },
        );
        let named = sent.session.clone();
        let mut e = match done {
            Ok(e) => e,
            Err(f) => {
                let id = f.session.or(sent.session);
                match &id {
                    Some(id) if f.lost && starting => {
                        self.reconcile(id, start_request.as_deref().unwrap_or_default(), f.error, asked)
                    }
                    _ => return Ok(self.failed(id.as_deref(), f.error)),
                }
            }
        };
        // The reference later commands take, where the host has its own ID.
        if of_session(&e)
            && let Some(id) = e.id.take()
        {
            if session::check_id(&id).is_err() || named.is_some_and(|n| n != id) {
                return Err(client::unreadable(&self.host));
            }
            e.id = Some(self.host.reference(&id));
        }
        Ok(e)
    }

    /// Find out what became of a start whose connection was lost. It is asked
    /// after by its reservation and never sent again.
    fn reconcile(&self, id: &str, request: &str, lost: Error, asked: Instant) -> Envelope {
        let number = |key: &str| {
            let w = self.words.iter().find(|w| w.kind == Kind::Opt && w.id == key);
            w.and_then(|w| w.value.as_deref()?.parse::<u64>().ok())
        };
        // A restore has its copy, attempts and window to go through first.
        let patience = Duration::from_secs(number("timeout").unwrap_or(if self.has("from") { 900 } else { 90 }));
        let until = asked + patience.max(Duration::from_secs(30));
        eprintln!(
            "note      the connection to {} was lost; asking after the session",
            self.host
        );
        let ask = |words: &[&str]| {
            client::run(
                &self.host,
                Run {
                    argv: words.iter().map(|w| w.to_string()).collect(),
                    json: true,
                    raw: false,
                    start_request: None,
                    session: Some(id.into()),
                    stdin: false,
                    reserve: None,
                    on_session: None,
                    files: None,
                },
            )
        };
        let gave_up = |state: &str, what: String| {
            let mut e = lost.clone();
            e.message = format!("the connection to {} was lost during the start; {what}", self.host);
            let d = e.details.get_or_insert_with(|| json!({}));
            d["state"] = json!(state);
            d["reference"] = json!(self.host.reference(id));
            let mut e = self.failed(Some(id), e);
            // As the host names it, which is what the caller of this expects.
            e.id = Some(id.into());
            e
        };
        let mut reserved: Option<Instant> = None;
        loop {
            if let Ok(e) = ask(&["session", "inspect", id]) {
                let state = e.result.as_ref().and_then(|r| r["state"].as_str()).unwrap_or_default();
                let state = state.to_string();
                match &e.error {
                    Some(x) if x.code == "session_not_found" => {
                        return gave_up("not_started", "nothing was started, and its reservation is gone".into());
                    }
                    Some(_) => return self.found(e, id),
                    None if state == "reserved" => {
                        if reserved.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(15) {
                            return gave_up(
                                "reserved",
                                format!(
                                    "it is still reserved; start it with --session {}",
                                    self.host.reference(id)
                                ),
                            );
                        }
                    }
                    // Another client took up the same reservation, or stopped
                    // it. What it started is not what was asked for here.
                    None if e.result.as_ref().is_some_and(|r| r["start_request"] != request) => {
                        let r = e.result.unwrap_or_default();
                        let code = if r["stop_requested_at"].is_null() {
                            "session_already_started"
                        } else {
                            "session_stopped"
                        };
                        let e = Error::conflict(
                            code,
                            format!("session {id} is {state} by another request; reserve a new one"),
                        );
                        let mut e = self.failed(Some(id), e.with_details(json!({ "session": id })));
                        e.id = Some(id.into());
                        return e;
                    }
                    None => {
                        let left = until.saturating_duration_since(Instant::now()).as_secs().max(1);
                        if let Ok(mut e) = ask(&["wait", id, "--until", "running", "--timeout", &left.to_string()]) {
                            e.error = e.error.map(as_a_start_says_it);
                            if let Some(x) = &e.error {
                                e.status = x.status;
                            }
                            return self.found(e, id);
                        }
                    }
                }
            }
            if Instant::now() >= until {
                return gave_up(
                    "unknown",
                    format!(
                        "whether it runs is not known; ask with qengine session inspect {}",
                        self.host.reference(id)
                    ),
                );
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    fn found(&self, mut e: Envelope, id: &str) -> Envelope {
        e.operation = "session.start".into();
        e.id = Some(id.into());
        e.reconciled = true;
        e
    }

    pub fn session(&self) -> Result<String> {
        let id = self.sent()?.session;
        id.ok_or_else(|| Error::invalid("invalid_arguments", "no session is named"))
    }

    pub fn push(&self, repo: Result<Repo>, a: &PushArgs) -> Envelope {
        let options = push::Options {
            keep_data: a.keep_data,
            replace_data: a.replace_data,
        };
        let done = repo.and_then(|r| {
            push::push(&r, &self.host, &a.instance, options, &mut |m| {
                eprintln!("push      {m}");
            })
        });
        done.unwrap_or_else(|e| {
            let mut e = Envelope::err("instance.push", Some(a.instance.clone()), e);
            e.host = Some(self.host.as_str().into());
            e
        })
    }

    /// Open a tunnel, say where through `deliver`, and serve it to its end,
    /// whose exit code this returns.
    pub fn tunnel(&self, a: &TunnelArgs, deliver: &dyn Fn(&Envelope)) -> i32 {
        let opened = self.session().and_then(|id| {
            let to = endpoint_name(a)?;
            let t = tunnel::open(
                &self.host,
                &tunnel::Request {
                    session: &id,
                    to,
                    guest_port: a.guest_port,
                    port: a.port,
                },
            )?;
            Ok((id, to, t))
        });
        let (id, to, t) = match opened {
            Ok(t) => t,
            Err(e) => {
                let e = self.failed(self.session().ok().as_deref(), e);
                deliver(&e);
                return e.exit_code();
            }
        };
        let stop = input::catch_signals();
        let mut e = Envelope::ok(
            "tunnel",
            Some(self.host.reference(&id)),
            json!({ "endpoint": t.local.to_string(), "to": to, "remote_endpoint": t.remote }),
        );
        e.host = Some(self.host.as_str().into());
        deliver(&e);
        match t.serve(stop) {
            tunnel::Ending::Stopped => 0,
            tunnel::Ending::Session(state) => {
                eprintln!("tunnel    closed, the session is {state}");
                0
            }
            // The one document is out already.
            tunnel::Ending::Failed(e) => {
                eprintln!("tunnel    closed: {}", clean(&e.message));
                e.status.exit_code()
            }
        }
    }
}

/// What `wait` says of a session that did not come up, as the start whose
/// answer was lost would have.
fn as_a_start_says_it(e: Error) -> Error {
    let record = e.details.as_ref().map(|d| d["record"].clone()).unwrap_or_default();
    match e.code.as_str() {
        "session_ended" => match serde_json::from_value::<session::Record>(record) {
            Ok(r) => session::start_failure(&r),
            Err(_) => e,
        },
        "wait_timeout" => Error {
            code: "start_timeout".into(),
            ..e
        },
        _ => e,
    }
}

fn endpoint_name(a: &TunnelArgs) -> Result<&'static str> {
    if a.guest_port.is_some() && !matches!(a.to, EndpointArg::Forward) {
        return Err(Error::invalid(
            "invalid_arguments",
            "--guest-port goes with --to forward",
        ));
    }
    Ok(match a.to {
        EndpointArg::Vnc => "vnc",
        EndpointArg::Ssh => "ssh",
        EndpointArg::EngineVnc => "engine-vnc",
        EndpointArg::Forward => "forward",
    })
}

/// A session of this host needs no tunnel: say where it is instead.
pub fn local_tunnel(repo: Result<Repo>, a: &TunnelArgs) -> Result<Value> {
    let r = repo.and_then(|repo| session::find(&repo, &a.session))?;
    let (addr, port) = serve::endpoint(&r, endpoint_name(a)?, a.guest_port)?;
    Err(Error::unsupported(
        "session_is_local",
        format!("session {} is on this host; it is at {addr}:{port}", r.id),
    )
    .with_details(json!({ "endpoint": format!("{addr}:{port}") })))
}

pub fn push_needs_host() -> Error {
    Error::invalid("invalid_arguments", "push needs --host")
}

/// The same envelope for a terminal: sessions by their references, and nothing
/// from the host that a terminal would act on.
pub fn for_people(e: &Envelope) -> Envelope {
    fn walk(v: &mut Value) {
        match v {
            Value::String(s) => *s = clean(s),
            Value::Array(a) => a.iter_mut().for_each(walk),
            Value::Object(o) => o.values_mut().for_each(walk),
            _ => {}
        }
    }
    let mut e = e.clone();
    let Some(host) = e.host.clone().and_then(|h| Host::parse(&h).ok()) else {
        return e;
    };
    let refer = |v: &mut Value| {
        if let Some(id) = v["id"].as_str().filter(|i| session::check_id(i).is_ok()) {
            v["id"] = json!(host.reference(id));
        }
    };
    e.operation = clean(&e.operation);
    if let Some(r) = &mut e.result {
        walk(r);
        if e.operation.starts_with("session.") {
            if r.is_object() {
                refer(r);
            }
            if let Some(list) = r.get_mut("sessions").and_then(Value::as_array_mut) {
                list.iter_mut().filter(|s| s.is_object()).for_each(refer);
            }
        }
    }
    if let Some(x) = &mut e.error {
        x.code = clean(&x.code);
        x.message = clean(&x.message);
        if let Some(d) = &mut x.details {
            walk(d);
        }
    }
    e
}

// ---- the other side --------------------------------------------------------

/// `__remote`: serve one request in the tree this executable is installed in,
/// with nothing of the login's own settings for qengine.
pub fn serve_remote() -> ! {
    let ours: Vec<_> = std::env::vars_os()
        .map(|(k, _)| k)
        .filter(|k| k.to_string_lossy().starts_with("QENGINE_"))
        .collect();
    for k in ours {
        // SAFETY: no thread runs yet.
        unsafe { std::env::remove_var(k) };
    }
    let root = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .ok()
        .and_then(|e| Some(e.parent()?.parent()?.to_path_buf()))
        .filter(|r| r.join("scripts/qemu/run_instance.sh").is_file());
    let Some(root) = root else {
        eprintln!("error: this qengine is not installed for remote use");
        std::process::exit(Status::Unsupported.exit_code());
    };
    serve::main(Repo { root }, &judge)
}

/// Take a command from another host, or refuse it.
fn judge(argv: &[String]) -> Result<Traits> {
    let args: Vec<String> = std::iter::once("qengine".to_string())
        .chain(argv.iter().cloned())
        .collect();
    let cli = Cli::try_parse_from(&args).map_err(|e| {
        let text = e.render().to_string();
        let first = text.lines().next().unwrap_or("invalid arguments");
        Error::invalid("invalid_arguments", first.trim_start_matches("error: "))
    })?;
    let path: Vec<String> = (words(argv).into_iter())
        .filter(|w| w.kind == Kind::Sub)
        .map(|w| w.id)
        .collect();
    let refuse = Err(unsupported(&path));
    if cli.on.is_some() || cli.root.is_some() {
        return refuse;
    }
    match cli.command {
        Command::Supervise(_) | Command::BuildSupervise(_) => refuse,
        Command::Host(HostCmd::Probe { on_host: Some(_) }) => refuse,
        _ => traits(&path.iter().map(String::as_str).collect::<Vec<_>>()).ok_or_else(|| unsupported(&path)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(line: &[&str]) -> Vec<String> {
        line.iter().map(|w| w.to_string()).collect()
    }

    fn request(line: &[&str]) -> Result<Request> {
        let args = split(line);
        let cli = Cli::try_parse_from(std::iter::once("qengine".to_string()).chain(args.iter().cloned()))
            .unwrap_or_else(|e| panic!("{line:?}: {e}"));
        target(&args, cli.on.as_deref()).map(|r| r.expect("a host"))
    }

    fn sent(line: &[&str]) -> Vec<String> {
        request(line).unwrap().sent().unwrap().argv
    }

    fn code(line: &[&str]) -> String {
        match request(line).and_then(|r| r.sent().map(|_| ())) {
            Ok(()) => String::new(),
            Err(e) => e.code,
        }
    }

    const ID: &str = "abcdefgh23";
    const REF: &str = "qengine-1:abcdefgh23";

    #[test]
    fn local_command_lines_stay_local() {
        for line in [
            &["start", "jp07", "--forward", "tcp::80"][..],
            &["exec", ID, "--", "echo", REF],
            &["exec", ID, "--", "--host", "x"],
            &["build", "a:b", "--name", "c"],
        ] {
            assert!(target(&split(line), None).unwrap().is_none(), "{line:?}");
        }
    }

    #[test]
    fn words_reach_the_host_as_they_were() {
        for (line, want) in [
            (&["--host", "h", "reserve", "jp07"][..], &["reserve", "jp07"][..]),
            (
                &["reserve", "jp07", "--host=h", "--ttl", "5m"],
                &["reserve", "jp07", "--ttl", "5m"],
            ),
            (&["stop", REF, "--json"], &["stop", ID]),
            (&["--root", "/x", "stop", "--force", REF], &["stop", "--force", ID]),
            (&["--host", "qengine-1", "stop", ID], &["stop", ID]),
            (
                &["start", "jp07", "--host", "h", "--forward", "tcp::80", "--drive=/a b"],
                &[
                    "start",
                    "--profile",
                    "boot",
                    "jp07",
                    "--forward",
                    "tcp::80",
                    "--drive=/a b",
                ],
            ),
            (
                &["start", "--session", REF, "--profile", "default"],
                &["start", "--session", ID, "--profile", "default"],
            ),
            (
                &["start", &format!("--session={REF}")],
                &["start", "--profile", "boot", "--session", ID],
            ),
            // What follows -- is the guest's, whatever it looks like.
            (
                &[
                    "exec",
                    REF,
                    "--timeout",
                    "5",
                    "--",
                    "sh",
                    "-c",
                    "a; $(b)",
                    "--json",
                    "--host",
                    REF,
                ],
                &[
                    "exec",
                    ID,
                    "--timeout",
                    "5",
                    "--",
                    "sh",
                    "-c",
                    "a; $(b)",
                    "--json",
                    "--host",
                    REF,
                ],
            ),
            (&["input", REF, "tap", "-5", "7"], &["input", ID, "tap", "-5", "7"]),
            (
                &["input", REF, "midi", "sysex", "F0", "F7", "--observe", "screen"],
                &["input", ID, "midi", "sysex", "F0", "F7", "--observe", "screen"],
            ),
            (
                &["collect", REF, "--out", "x", "--unit", "u"],
                &["collect", ID, "--unit", "u"],
            ),
            (&["collect", "--out=x", REF], &["collect", ID]),
            (
                &["screenshot", REF, "a.png", "--head", "1"],
                &["screenshot", ID, "--head", "1"],
            ),
            (
                &["session", "prune", "--remove", REF, REF],
                &["session", "prune", "--remove", ID, ID],
            ),
            (&["snapshot", "create", REF, "s"], &["snapshot", "create", ID, "s"]),
            (&["--host", "h", "inspect", "--", "-odd"], &["inspect", "--", "-odd"]),
        ] {
            assert_eq!(sent(line), want, "{line:?}");
        }
    }

    #[test]
    fn hosts_and_references_that_are_refused() {
        for (line, want) in [
            (&["--host", "-oProxyCommand=x", "session", "list"][..], "invalid_host"),
            (&["--host=-oProxyCommand=x", "session", "list"], "invalid_host"),
            (&["--host", "h;id", "session", "list"], "invalid_host"),
            (&["--host", "", "session", "list"], "invalid_host"),
            (&["--host", "h%n", "push", "x"], "invalid_host"),
            (&["stop", "$(id):abcdefgh23"], "invalid_host"),
            (&["stop", "h:abc"], "invalid_session_id"),
            (&["stop", "h:../../../x"], "invalid_session_id"),
            (&["--host", "h", "stop", "../x"], "invalid_session_id"),
            (&["--host", "h", "stop", REF], "host_mismatch"),
            (&["session", "prune", "--remove", REF, "h:abcdefgh23"], "host_mismatch"),
            (&["session", "prune", "--remove", REF, ID], "host_mismatch"),
            (
                &["--host", "h", "start", "x", "--drive", "disk.img"],
                "path_not_absolute",
            ),
            (&["access", "prepare", REF, "--identity", "key"], "path_not_absolute"),
        ] {
            // clap refuses a host that looks like an option by itself.
            let args = std::iter::once("qengine").chain(line.iter().copied());
            if Cli::try_parse_from(args).is_ok() {
                assert_eq!(code(line), want, "{line:?}");
            }
        }
    }

    #[test]
    fn commands_for_this_host_alone() {
        for line in [
            &["--host", "h", "version"][..],
            &["--host", "h", "product", "list"],
            &["--host", "h", "firmware", "inspect", "x"],
            &["--host", "h", "build", "list"],
            &["--host", "h", "__supervise", ID],
        ] {
            let e = request(line).unwrap().run(true).error.unwrap();
            assert_eq!(
                (e.code.as_str(), e.status),
                ("host_unsupported", Status::Unsupported),
                "{line:?}"
            );
        }
        // The other side holds to the same, whoever asks.
        for line in [
            &["version"][..],
            &["build", "list"],
            &["__supervise", ID],
            &["__build-supervise", "x"],
            &["--host", "x", "session", "list"],
            &["--root", "/", "session", "list"],
            &["host", "probe", "x"],
            &["tunnel", ID],
            &["push", "x"],
            &["nonsense"],
            &[],
        ] {
            assert!(judge(&split(line)).is_err(), "{line:?}");
        }
        assert!(judge(&split(&["start", "x"])).unwrap().lives_on);
        assert!(!judge(&split(&["exec", ID, "--", "x"])).unwrap().lives_on);
        assert!(judge(&split(&["access", "prepare", ID])).unwrap().lives_on);
        assert!(!judge(&split(&["access", "probe", ID])).unwrap().lives_on);
        assert!(!judge(&split(&["host", "probe"])).unwrap().lives_on);
    }

    /// `words` takes every argument to be long, with one value at most.
    #[test]
    fn every_option_is_one_words_can_tell() {
        fn check(c: &clap::Command) {
            for a in c.get_arguments().filter(|a| !a.is_positional()) {
                let id = a.get_id().as_str();
                assert!(a.get_short().is_none() || ["help", "version"].contains(&id), "{id}");
                assert!(a.get_num_args().is_none_or(|n| n.max_values() <= 1), "{id}");
                assert!(a.get_all_aliases().is_none_or(|l| l.is_empty()), "{id}");
            }
            c.get_subcommands().for_each(check);
        }
        let mut c = Cli::command();
        c.build();
        check(&c);
    }

    #[test]
    fn what_a_terminal_gets() {
        let mut e = Envelope::ok(
            "session.list",
            None,
            json!({ "sessions": [{ "id": ID, "instance": "a\u{1b}[2J" }] }),
        );
        e.host = Some("h".into());
        let r = for_people(&e).result.unwrap();
        assert_eq!(r["sessions"][0]["id"], format!("h:{ID}"));
        assert_eq!(r["sessions"][0]["instance"], "a\u{fffd}[2J");
    }
}
