//! The panels QEngine's shims stand in for: which controls a product has, the
//! line that works each one, and sending it into the guest.
//!
//! registry/controls.txt is the only list of names. The shims take lines on a
//! fifo in the guest, reached over the access `access prepare` set up. A shim
//! that writes FIFO.ack says whether it knew the control and had somewhere to
//! send it, never whether the application acted on it.

use crate::error::{Error, Result, Status};
use crate::guest::{self, SshTarget, shell_quote};
use crate::session::{self, Record};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use std::time::Instant;

const CONTROLS: &str = include_str!("../../../scripts/build_scripts/registry/controls.txt");
pub const CONTROLS_PATH: &str = "scripts/build_scripts/registry/controls.txt";

/// What a press takes when nothing says otherwise, and in the shims too.
const PRESS_MS: u64 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Surface {
    Midisurface,
    Mpcsurface,
    Vx5surface,
}

impl Surface {
    fn parse(s: &str) -> Option<Surface> {
        Some(match s {
            "midisurface" => Surface::Midisurface,
            "mpcsurface" => Surface::Mpcsurface,
            "vx5surface" => Surface::Vx5surface,
            _ => return None,
        })
    }

    /// Where the shim or its unit makes the fifo.
    pub fn fifo(self) -> &'static str {
        match self {
            Surface::Midisurface => "/run/midisurface.fifo",
            Surface::Mpcsurface => "/run/mpcsurface.fifo",
            Surface::Vx5surface => "/run/vx5surface.fifo",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Press,
    Turn,
    Set,
    Touch,
}

impl Action {
    pub fn parse(s: &str) -> Option<Action> {
        Some(match s {
            "press" => Action::Press,
            "turn" => Action::Turn,
            "set" => Action::Set,
            "touch" => Action::Touch,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Action::Press => "press",
            Action::Turn => "turn",
            Action::Set => "set",
            Action::Touch => "touch",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub products: Vec<String>,
    pub surface: Surface,
    pub names: Vec<String>,
    pub actions: Vec<Action>,
    /// (product code, firmware) where these were seen to act.
    pub checked: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct Controls {
    pub rows: Vec<Row>,
}

/// One control of one product with one of its actions.
#[derive(Debug, Clone, Serialize)]
pub struct Control {
    pub name: String,
    pub action: Action,
    /// The firmware it was seen to act on as this product. Null for never.
    pub checked: Option<Vec<String>>,
}

/// `pad-1..16` as its sixteen names, anything else as itself.
fn expand(name: &str) -> Option<Vec<String>> {
    let Some((first, last)) = name.split_once("..") else {
        return Some(vec![name.to_string()]);
    };
    let digits = first.len() - first.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, from) = first.split_at(first.len() - digits);
    let (from, to): (u32, u32) = (from.parse().ok()?, last.parse().ok()?);
    (!stem.is_empty() && from < to && to <= 128).then(|| (from..=to).map(|n| format!("{stem}{n}")).collect())
}

fn word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn parse(text: &str, file: &str) -> Result<Controls> {
    let mut rows: Vec<Row> = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let bad = |msg: &str| Error::internal("registry_invalid", format!("{file} line {}: {msg}", i + 1));
        let f: Vec<&str> = l.split('|').collect();
        if f.len() != 5 {
            return Err(bad("expected 5 fields"));
        }
        let products: Vec<String> = f[0].split(',').map(str::to_string).collect();
        if products
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err(bad("products are comma-separated codes"));
        }
        let surface = Surface::parse(f[1]).ok_or_else(|| bad("unknown surface"))?;
        let mut names = Vec::new();
        for n in f[2].split(',') {
            names.extend(expand(n).ok_or_else(|| bad("a range is name-1..16"))?);
        }
        if !names.iter().all(|n| word(n)) {
            return Err(bad("names are small letters, digits and -"));
        }
        let actions = f[3]
            .split(',')
            .map(Action::parse)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("actions are press, turn, set and touch"))?;
        let checked = match f[4] {
            "-" => Vec::new(),
            list => list
                .split(',')
                .map(|c| {
                    c.split_once(' ')
                        .filter(|(code, fw)| products.iter().any(|p| p == code) && !fw.is_empty() && !fw.contains(' '))
                        .map(|(code, fw)| (code.to_string(), fw.to_string()))
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| bad("checked is - or a list of one of the row's codes and a firmware"))?,
        };
        let row = Row {
            products,
            surface,
            names,
            actions,
            checked,
        };
        for r in &rows {
            if let Some(p) = r.products.iter().find(|p| row.products.contains(p)) {
                if r.surface != row.surface {
                    return Err(bad(&format!("{p} has two surfaces")));
                }
                if r.actions.iter().any(|a| row.actions.contains(a))
                    && let Some(n) = r.names.iter().find(|n| row.names.contains(n))
                {
                    return Err(bad(&format!("{p} has {n} twice")));
                }
            }
        }
        rows.push(row);
    }
    Ok(Controls { rows })
}

impl Controls {
    /// A checkout's own file, or the built-in copy without one.
    pub fn load(root: Option<&Path>) -> Result<Controls> {
        if let Some(path) = root.map(|r| r.join(CONTROLS_PATH)).filter(|p| p.is_file()) {
            let text = std::fs::read_to_string(&path).map_err(|e| Error::io("reading", &path, e))?;
            return parse(&text, CONTROLS_PATH);
        }
        parse(CONTROLS, CONTROLS_PATH)
    }

    pub fn surface(&self, product: &str) -> Option<Surface> {
        self.rows
            .iter()
            .find(|r| r.products.iter().any(|p| p == product))
            .map(|r| r.surface)
    }

    /// Everything a product has, in the file's order.
    pub fn of(&self, product: &str) -> Vec<Control> {
        let mut out = Vec::new();
        for r in self.rows.iter().filter(|r| r.products.iter().any(|p| p == product)) {
            let on: Vec<String> = r
                .checked
                .iter()
                .filter(|(c, _)| c == product)
                .map(|(_, fw)| fw.clone())
                .collect();
            for name in &r.names {
                for &action in &r.actions {
                    out.push(Control {
                        name: name.clone(),
                        action,
                        checked: (!on.is_empty()).then(|| on.clone()),
                    });
                }
            }
        }
        out
    }

    /// The control, or why there is none.
    pub fn find(&self, product: &str, name: &str, action: &str) -> Result<Control> {
        let all = self.of(product);
        let named: Vec<&Control> = all.iter().filter(|c| c.name == name).collect();
        if named.is_empty() {
            let mut names: Vec<&str> = all.iter().map(|c| c.name.as_str()).collect();
            let mut seen = std::collections::BTreeSet::new();
            names.retain(|n| seen.insert(*n));
            return Err(
                Error::unsupported("unknown_control", format!("{product} has no control named '{name}'"))
                    .with_details(json!({ "names": names })),
            );
        }
        let actions: Vec<&str> = named.iter().map(|c| c.action.name()).collect();
        named
            .iter()
            .find(|c| c.action.name() == action)
            .map(|c| (*c).clone())
            .ok_or_else(|| {
                Error::unsupported(
                    "unsupported_action",
                    format!("{name} on {product} takes {}, not '{action}'", actions.join(" or ")),
                )
                .with_details(json!({ "actions": actions }))
            })
    }
}

/// The surface of a running session's guest.
pub fn surface_of(c: &Controls, r: &Record) -> Result<(Surface, String)> {
    let product = r.summary["product"].as_str().unwrap_or("").to_string();
    let (family, arch) = (
        r.summary["device"].as_str().unwrap_or(""),
        r.summary["arch"].as_str().unwrap_or(""),
    );
    let none = |why: String| Err(Error::unsupported("no_control_surface", why));
    // Legacy Engine runs without midisurface: it draws and takes touch only.
    if r.endpoints["engine_vnc"].is_string() {
        return none(format!(
            "session {} runs Legacy Engine, which gets no control surface",
            r.id
        ));
    }
    let fits = |s: Surface| match s {
        Surface::Midisurface => family == "engine",
        Surface::Mpcsurface => family == "mpc" || family == "mpc-sample",
        Surface::Vx5surface => family == "headrush" && arch == "arm64",
    };
    match c.surface(&product).filter(|s| fits(*s)) {
        Some(s) => Ok((s, product)),
        None => none(format!(
            "QEngine has no control surface for {} ({family} on {arch})",
            if product.is_empty() {
                "an unknown product"
            } else {
                &product
            }
        )),
    }
}

/// One line for a surface, and how long the shim is at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub length_ms: u64,
}

fn arg(msg: impl Into<String>) -> Error {
    Error::invalid("invalid_arguments", msg)
}

fn within(what: &str, v: i64, low: i64, high: i64) -> Result<i64> {
    if (low..=high).contains(&v) {
        Ok(v)
    } else {
        Err(arg(format!("{what} takes {low} to {high} (got {v})")))
    }
}

/// The line for a control `find` returned. `value` is a pad's velocity, a
/// turn's steps or what a knob is set to.
pub fn line(surface: Surface, c: &Control, value: Option<i64>, hold: Option<u64>) -> Result<Line> {
    let name = c.name.as_str();
    let plain = |text: String, length_ms| Ok(Line { text, length_ms });
    if hold.is_some() && !matches!(c.action, Action::Press | Action::Touch) {
        return Err(Error::unsupported(
            "unsupported_action",
            format!("{} has no hold; only press and touch do", c.action.name()),
        ));
    }
    let pad = name.strip_prefix("pad-").and_then(|n| n.parse::<u32>().ok());
    if value.is_some() && (c.action == Action::Touch || (c.action == Action::Press && pad.is_none())) {
        return Err(arg(format!("{name} {} takes no value", c.action.name())));
    }
    let ms = hold.unwrap_or(PRESS_MS);
    let wanted = |what: &str| {
        value.ok_or_else(|| {
            arg(format!(
                "{name} {} needs {what}",
                match c.action {
                    Action::Turn => "turn",
                    _ => "set",
                }
            ))
        })
    };
    let steps = || -> Result<i64> {
        let n = within("STEPS", wanted("STEPS")?, -100, 100)?;
        if n == 0 {
            return Err(arg("STEPS must not be 0"));
        }
        Ok(n)
    };
    match (surface, c.action) {
        (Surface::Midisurface, Action::Press) => {
            if hold.is_some() {
                return Err(Error::unsupported(
                    "unsupported_action",
                    "midisurface times its own press, so there is no hold to choose",
                ));
            }
            // RMZ2's motor is a chord, Slip inside Shift with 150 ms either
            // side; see toggle_motor in midisurface.c.
            let length = if name.starts_with("motor-") { 380 } else { PRESS_MS };
            plain(name.replacen('-', " ", 1), length)
        }
        (Surface::Mpcsurface, Action::Press) => match pad {
            Some(n) => {
                let velocity = within("a pad's velocity", value.unwrap_or(100), 1, 127)?;
                plain(format!("pad {n} {velocity} {ms}"), ms)
            }
            None => plain(format!("button {name} {ms}"), ms),
        },
        (Surface::Mpcsurface, Action::Touch) => plain(format!("touch {name} {ms}"), ms),
        (Surface::Mpcsurface, Action::Turn) => {
            let n = steps()?;
            plain(format!("turn {name} {n}"), n.unsigned_abs() * 20)
        }
        (Surface::Mpcsurface, Action::Set) => {
            plain(format!("set {name} {}", within(name, wanted("VALUE")?, 0, 127)?), 0)
        }
        (Surface::Vx5surface, Action::Press) => plain(format!("press {name} {ms}"), ms),
        (Surface::Vx5surface, Action::Turn) => {
            let n = steps()?;
            plain(
                format!("turn {} {n}", name.trim_start_matches("encoder-")),
                n.unsigned_abs() * 20,
            )
        }
        (Surface::Vx5surface, Action::Set) => plain(format!("volume {}", within(name, wanted("VALUE")?, 0, 100)?), 0),
        (_, a) => Err(Error::unsupported(
            "unsupported_action",
            format!("{name} does not take {}", a.name()),
        )),
    }
}

/// A raw message. Channels are 0 to 15 whatever the surface counts from.
#[derive(Debug, Clone)]
pub enum Midi {
    Press {
        channel: i64,
        note: i64,
        hold: Option<u64>,
        allow_panel_stop: bool,
    },
    Cc {
        channel: i64,
        cc: i64,
        value: i64,
    },
    Sysex {
        hex: Vec<String>,
    },
}

/// The bytes of `F0 47 7F ... F7`, in as many words as they come.
fn sysex_bytes(hex: &[String]) -> Result<Vec<u8>> {
    let bad = |why: String| Error::invalid("invalid_sysex", why);
    let mut out = Vec::new();
    for w in hex.iter().flat_map(|h| h.split_whitespace()) {
        if !w.bytes().all(|b| b.is_ascii_hexdigit()) || (w.len() > 2 && w.len() % 2 != 0) {
            return Err(bad(format!("'{w}' is not hex bytes")));
        }
        for pair in w.as_bytes().chunks(2) {
            let text = std::str::from_utf8(pair).unwrap_or("");
            out.push(u8::from_str_radix(text, 16).map_err(|_| bad(format!("'{w}' is not hex bytes")))?);
        }
    }
    if out.len() > 256 {
        return Err(bad(format!("a SysEx message may have 256 bytes, not {}", out.len())));
    }
    // mpcsurface sends whatever bytes it is given, so a note could hide in
    // what is only called SysEx.
    match out.as_slice() {
        [0xF0, data @ .., 0xF7] if !data.is_empty() => match data.iter().find(|b| **b > 0x7F) {
            Some(b) => Err(bad(format!("{b:02X} between F0 and F7 is not a 7-bit byte"))),
            None => Ok(out),
        },
        _ => Err(bad("a SysEx message begins with F0 and ends with F7".into())),
    }
}

/// The line for a raw message, with a warning where it can do damage.
pub fn midi_line(surface: Surface, product: &str, m: &Midi) -> Result<(Line, Option<String>)> {
    let no = |what: &str| {
        Err(Error::unsupported(
            "unsupported_action",
            format!("vx5surface sends no raw {what}"),
        ))
    };
    match m {
        Midi::Press {
            channel,
            note,
            hold,
            allow_panel_stop,
        } => {
            let (ch, note) = (within("CH", *channel, 0, 15)?, within("NOTE", *note, 0, 127)?);
            if surface == Surface::Vx5surface {
                return no("press");
            }
            let mut warning = None;
            // One past its fourth Q-Link's touch note. MPC 3.10.0 as ACVA3
            // stops listening to the panel on it; see mpcsurface.c.
            if product == "ACVA3" && ch == 0 && note == 0x58 {
                let what = "note 88 on channel 0 stops MPC listening to ACVA3's panel until acvs.service restarts";
                if !allow_panel_stop {
                    return Err(Error::invalid(
                        "panel_would_stop",
                        format!("{what}; --allow-panel-stop sends it"),
                    ));
                }
                warning = Some(what.to_string());
            }
            let ms = hold.unwrap_or(PRESS_MS);
            Ok((
                Line {
                    text: format!("press {ch} {note} {ms}"),
                    length_ms: ms,
                },
                warning,
            ))
        }
        Midi::Cc { channel, cc, value } => {
            let (ch, cc, value) = (
                within("CH", *channel, 0, 15)?,
                within("CC", *cc, 0, 127)?,
                within("VALUE", *value, 0, 127)?,
            );
            let text = if surface == Surface::Vx5surface {
                // It counts channels from 1 and takes them last.
                format!("cc {cc} {value} {}", ch + 1)
            } else {
                format!("cc {ch} {cc} {value}")
            };
            Ok((Line { text, length_ms: 0 }, None))
        }
        Midi::Sysex { hex } => {
            let bytes = sysex_bytes(hex)?;
            if surface == Surface::Vx5surface {
                return no("SysEx");
            }
            let words: Vec<String> = bytes.iter().map(|b| format!("{b:02X}")).collect();
            Ok((
                Line {
                    text: format!("sysex {}", words.join(" ")),
                    length_ms: 0,
                },
                None,
            ))
        }
    }
}

/// What the shim said of a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ack {
    /// It has no way to say.
    CannotSay,
    NoAnswer,
    Ok,
    Refused(String),
}

/// What the first of the two commands found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub acks: bool,
    /// Whole seconds since the guest booted.
    pub uptime: u64,
}

const PROBE: &str = "f=\"$1\"\n\
     [ -p \"$f\" ] && echo fifo=1\n\
     [ -f \"$f.ack\" ] && echo ack=1\n\
     read -r u x < /proc/uptime && echo \"uptime=${u%%.*}\"\n\
     :";

/// Say it is there, wait to be told to go on, then write the line and wait for
/// its answer. Whatever ends the connection first ends it with nothing
/// written, and once it goes on nothing slow is left to do. The fifo is opened in a subshell,
/// since opening one nobody reads blocks for ever, and a second one ends it.
/// The time is looked at once it is open, with nothing left that could wait
/// between that and the write. `read` takes only a line that ends in a newline
/// for one, so an answer half written is not taken for a whole one.
const SEND: &str = "f=\"$1\"; l=\"$2\"; limit=\"$3\"; token=\"$4\"; answer=\"$5\"\n\
     echo ready=1\n\
     read -r go && [ \"$go\" = go ] || { echo state=never; exit 0; }\n\
     [ -p \"$f\" ] || { echo state=nofifo; exit 0; }\n\
     now() { read -r u x < /proc/uptime; echo \"${u%%.*}\"; }\n\
     (\n\
     exec 3> \"$f\" || exit 1\n\
     [ \"$(now)\" -le \"$limit\" ] || { echo state=late; exit 1; }\n\
     printf '%s\\n' \"$l\" >&3 && echo state=sent\n\
     ) &\n\
     w=$!\n\
     ( sleep 3; kill -9 $w ) > /dev/null 2>&1 < /dev/null &\n\
     d=$!\n\
     wait $w 2> /dev/null; rc=$?\n\
     kill $d 2> /dev/null\n\
     [ $rc = 0 ] || exit 0\n\
     [ -n \"$token\" ] || exit 0\n\
     end=$(( $(now) + answer ))\n\
     while :; do\n\
     while read -r t said; do\n\
     [ \"$t\" = \"$token\" ] && { printf 'answer=%s\\n' \"$said\"; exit 0; }\n\
     done < \"$f.ack\"\n\
     [ \"$(now)\" -lt \"$end\" ] || exit 0\n\
     sleep 0.1 2> /dev/null || sleep 1\n\
     done";

/// How long past the end of its line a shim's answer is waited for, in whole
/// seconds of the guest's: one that the guest's clock is cut off by, one for
/// surfaceack.h's tries at a release, and two that it may be late.
pub const ANSWER_SECS: u64 = 4;

/// A fixed script with its arguments, for the guest's shell.
fn script(text: &str, args: &[&str]) -> String {
    let mut c = format!("sh -c {} qengine-surface", shell_quote(text));
    for a in args {
        c.push(' ');
        c.push_str(&shell_quote(a));
    }
    c
}

fn field<'a>(out: &'a str, key: &str) -> Option<&'a str> {
    out.lines()
        .find_map(|l| l.strip_prefix(key).and_then(|v| v.strip_prefix('=')))
}

fn no_fifo(surface: Surface, r: &Record) -> Error {
    Error::unsupported(
        "no_control_surface",
        format!("session {}'s guest has no {}", r.id, surface.fifo()),
    )
}

/// Whether the surface is there, and the guest's clock.
pub fn probe(r: &Record, t: &SshTarget, surface: Surface, deadline: Instant) -> Result<Ready> {
    let o = guest::run(r, t, &script(PROBE, &[surface.fifo()]), deadline, 4096)?;
    if field(&o.stdout, "fifo").is_none() {
        return Err(no_fifo(surface, r));
    }
    let uptime = field(&o.stdout, "uptime").and_then(|u| u.parse().ok()).ok_or_else(|| {
        Error::new(
            Status::GuestFailure,
            "guest_command_failed",
            "the guest did not say how long it has been up",
        )
    })?;
    Ok(Ready {
        acks: field(&o.stdout, "ack").is_some(),
        uptime,
    })
}

/// Write one line once `cue` says so, unless the guest's uptime is past `limit`
/// by then. Every error with `sent` false in its details is one where the line was not written.
#[allow(clippy::too_many_arguments)]
pub fn send(
    r: &Record,
    t: &SshTarget,
    surface: Surface,
    line: &Line,
    ready: &Ready,
    limit: u64,
    deadline: Instant,
    cue: guest::Cue,
) -> Result<Ack> {
    let token = if ready.acks { session::new_id()? } else { String::new() };
    let text = if ready.acks {
        format!("@{token} {}", line.text)
    } else {
        line.text.clone()
    };
    let answer = line.length_ms.div_ceil(1000) + ANSWER_SECS;
    let cmd = script(
        SEND,
        &[surface.fifo(), &text, &limit.to_string(), &token, &answer.to_string()],
    );
    let not_sent = json!({ "sent": false });
    let o = guest::run_on_cue(r, t, &cmd, deadline, 4096, Some(cue))?;
    match field(&o.stdout, "state") {
        Some("sent") => {}
        Some("nofifo") => return Err(no_fifo(surface, r).with_details(not_sent)),
        Some("late") => {
            return Err(Error::timeout(
                "input_timeout",
                "the guest ran the command too late, so it wrote nothing",
            )
            .with_details(not_sent));
        }
        _ => {
            return Err(Error::new(
                Status::GuestFailure,
                "surface_not_listening",
                format!("nothing in session {}'s guest reads {}", r.id, surface.fifo()),
            )
            .with_details(not_sent));
        }
    }
    if !ready.acks {
        return Ok(Ack::CannotSay);
    }
    let said = field(&o.stdout, "answer").map(str::trim);
    Ok(match said {
        Some("ok") => Ack::Ok,
        Some(s) if s == "error" || s.starts_with("error ") => {
            Ack::Refused(s.trim_start_matches("error").trim().to_string())
        }
        _ => Ack::NoAnswer,
    })
}

/// What `input ID controls` returns.
pub fn list(repo: &crate::instance::Repo, id: &str) -> Result<Value> {
    let r = session::find(repo, id)?;
    let c = Controls::load(Some(&repo.root))?;
    let (surface, product) = surface_of(&c, &r)?;
    Ok(json!({
        "product": product,
        "surface": surface,
        "fifo": surface.fifo(),
        "firmware": r.summary["firmware"],
        "controls": c.of(&product),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    fn built_in() -> Controls {
        parse(CONTROLS, CONTROLS_PATH).unwrap()
    }

    /// The text of a C table, from its name to the end of its initializer.
    fn table<'a>(src: &'a str, name: &str) -> &'a str {
        let from = src.find(&format!("{name} = {{")).unwrap_or_else(|| panic!("no {name}"));
        let rest = &src[from..];
        &rest[..rest.find("\n};").unwrap()]
    }

    /// The first string of every `{"..."` in a table.
    fn firsts(table: &str) -> Vec<String> {
        table
            .split("{\"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap().to_string())
            .collect()
    }

    type Had = BTreeMap<String, BTreeSet<(String, &'static str)>>;

    /// What the shims' tables give every product, in this file's names.
    fn from_c() -> Had {
        let midi = include_str!("../../../shims/midisurface/midisurface.c");
        let mpc = include_str!("../../../shims/mpcsurface/mpcsurface.c");
        let vx5 = include_str!("../../../shims/vx5surface/vx5surface.c");
        let mut had = Had::new();
        let mut decks: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for l in table(midi, "DEVICE_CONTROLS[]").lines().skip(1) {
            let strings: Vec<&str> = l.split('"').skip(1).step_by(2).collect();
            let [code, on @ ..] = strings.as_slice() else { continue };
            let suffixes: Vec<String> = match on {
                ["Deck"] => vec![String::new()],
                two => two.iter().map(|d| format!("-{}", d.to_lowercase())).collect(),
            };
            let has = had.entry(code.to_string()).or_default();
            for d in &suffixes {
                has.insert((format!("play{d}"), "press"));
                has.insert((format!("cue{d}"), "press"));
                if !l.contains("-1}") {
                    has.insert((format!("load{d}"), "press"));
                }
            }
            decks.insert(code.to_string(), suffixes);
        }
        for code in firsts(table(midi, "MOTOR_TOGGLES[]")) {
            for d in &decks[&code] {
                had.get_mut(&code).unwrap().insert((format!("motor{d}"), "press"));
            }
        }
        let buttons: BTreeMap<String, String> = table(mpc, " } BUTTONS[]")
            .lines()
            .filter_map(|l| l.trim().strip_prefix("{\"")?.split_once("\", "))
            .map(|(code, t)| (code.to_string(), t.trim_end_matches("},").to_string()))
            .collect();
        for l in table(mpc, "struct product PRODUCTS[]").lines().skip(1) {
            let Some(code) = firsts(l).first().cloned() else {
                continue;
            };
            let tail: Vec<&str> = l.trim().trim_end_matches("},").rsplitn(3, ", ").collect();
            let (uart, pads): (u32, u32) = (tail[0].trim().parse().unwrap(), tail[1].trim().parse().unwrap());
            let has = had.entry(code.clone()).or_default();
            has.extend((1..=pads).map(|n| (format!("pad-{n}"), "press")));
            has.insert(("dial".into(), "turn"));
            if uart == 0 {
                for q in 1..=if pads == 64 { 8 } else { 4 } {
                    has.insert((format!("q{q}"), "turn"));
                    has.insert((format!("q{q}"), "touch"));
                }
            } else {
                let pots = mpc.split("NAMES[POTS] = {").nth(1).unwrap().split('}').next().unwrap();
                has.extend(pots.split('"').skip(1).step_by(2).map(|p| (p.to_string(), "set")));
            }
            if let Some(t) = buttons.get(&code) {
                has.extend(firsts(table(mpc, &format!("{t}[]"))).into_iter().map(|b| (b, "press")));
            }
        }
        let has = had.entry("HV03".into()).or_default();
        has.extend(firsts(table(vx5, "switches[]")).into_iter().map(|b| (b, "press")));
        has.extend((1..=3).map(|n| (format!("encoder-{n}"), "turn")));
        has.insert(("volume".into(), "set"));
        had
    }

    /// Nothing the shims know is missing here, and nothing here is unknown to
    /// them.
    #[test]
    fn the_file_is_what_the_shims_have() {
        let c = built_in();
        let mut listed = Had::new();
        for code in c.rows.iter().flat_map(|r| &r.products) {
            let all = c.of(code).into_iter().map(|c| (c.name, c.action.name())).collect();
            listed.insert(code.clone(), all);
        }
        let c_side = from_c();
        // 17 Engine products, 13 MPCs, 2 Forces, the Sample and the VX5, or the
        // tables were read wrongly.
        assert_eq!(c_side.len(), 34);
        for code in listed.keys().chain(c_side.keys()) {
            assert_eq!(listed.get(code), c_side.get(code), "{code}");
        }
    }

    #[test]
    fn every_product_is_in_the_registry_and_fits_its_surface() {
        let reg = crate::registry::Registry::load(None).unwrap();
        for r in &built_in().rows {
            for p in &r.products {
                let family = &reg.product(p).unwrap_or_else(|| panic!("{p}")).family;
                let fits: &[&str] = match r.surface {
                    Surface::Midisurface => &["engine"],
                    Surface::Mpcsurface => &["mpc", "mpc-sample"],
                    Surface::Vx5surface => &["headrush"],
                };
                assert!(fits.contains(&family.as_str()), "{p} is {family}");
            }
        }
    }

    /// Every control of every product makes a line, and each other action of it
    /// is refused as such.
    #[test]
    fn every_control_has_a_line_and_no_more_than_its_actions() {
        let c = built_in();
        let codes: BTreeSet<&String> = c.rows.iter().flat_map(|r| &r.products).collect();
        for code in codes {
            let surface = c.surface(code).unwrap();
            let all = c.of(code);
            for one in &all {
                let value = matches!(one.action, Action::Turn | Action::Set).then_some(1);
                let l = line(surface, one, value, None).unwrap_or_else(|e| panic!("{code} {}: {e:?}", one.name));
                assert!(!l.text.contains('\n') && l.text.len() < 40, "{}", l.text);
                for other in ["press", "turn", "set", "touch", "hold", ""] {
                    if all.iter().any(|o| o.name == one.name && o.action.name() == other) {
                        continue;
                    }
                    let e = c.find(code, &one.name, other).unwrap_err();
                    assert_eq!(e.code, "unsupported_action", "{code} {} {other}", one.name);
                }
            }
            let e = c.find(code, "eject", "press").unwrap_err();
            assert_eq!((e.code.as_ref(), e.status), ("unknown_control", Status::Unsupported));
            assert!(!e.details.unwrap()["names"].as_array().unwrap().is_empty());
        }
    }

    fn text(code: &str, name: &str, action: &str, value: Option<i64>, hold: Option<u64>) -> Result<Line> {
        let c = built_in();
        line(c.surface(code).unwrap(), &c.find(code, name, action)?, value, hold)
    }

    #[test]
    fn lines() {
        let ok = |code, name, action, value, hold, want: &str, ms| {
            let l = text(code, name, action, value, hold).unwrap();
            assert_eq!((l.text.as_str(), l.length_ms), (want, ms));
        };
        ok("JP24", "play-left", "press", None, None, "play left", 80);
        ok("JP08", "play", "press", None, None, "play", 80);
        ok("RMZ2", "motor-right", "press", None, None, "motor right", 380);
        ok(
            "ACVA3",
            "play-start",
            "press",
            None,
            Some(500),
            "button play-start 500",
            500,
        );
        ok("ACVG", "pad-16", "press", None, None, "pad 16 100 80", 80);
        ok("ADA2", "pad-64", "press", Some(1), Some(9), "pad 64 1 9", 9);
        ok("ACVG", "dial", "turn", Some(-3), None, "turn dial -3", 60);
        ok("ADA2", "q8", "touch", None, None, "touch q8 80", 80);
        ok("AC50", "k1", "set", Some(127), None, "set k1 127", 0);
        ok("HV03", "encoder-2", "turn", Some(100), None, "turn 2 100", 2000);
        ok("HV03", "phantom", "press", None, None, "press phantom 80", 80);
        ok("HV03", "volume", "set", Some(0), None, "volume 0", 0);
    }

    #[test]
    fn values_out_of_range() {
        let bad = |code, name, action, value, hold, want: &str| {
            assert_eq!(text(code, name, action, value, hold).unwrap_err().code, want, "{name}");
        };
        let args = "invalid_arguments";
        for v in [Some(0), Some(101), Some(-101), None] {
            bad("ACVG", "dial", "turn", v, None, args);
        }
        bad("ACVG", "pad-1", "press", Some(0), None, args);
        bad("ACVG", "pad-1", "press", Some(128), None, args);
        bad("AC50", "play", "press", Some(1), None, args);
        bad("AC50", "k1", "set", Some(128), None, args);
        bad("HV03", "volume", "set", Some(101), None, args);
        bad("HV03", "volume", "set", None, None, args);
        bad("JP24", "play-left", "press", None, Some(80), "unsupported_action");
        bad("ACVG", "dial", "turn", Some(1), Some(80), "unsupported_action");
    }

    #[test]
    fn checked_is_the_products_own() {
        let c = built_in();
        let checked = |code: &str, name| c.find(code, name, "press").unwrap().checked;
        assert_eq!(checked("JP08", "play"), Some(vec!["5.3.0".into()]));
        assert_eq!(checked("JP08", "cue"), None);
        assert_eq!(checked("ADA2S", "matrix"), Some(vec!["3.10.0".into()]));
        assert_eq!(checked("ADA2", "matrix"), None);
    }

    #[test]
    fn bad_files() {
        for bad in [
            "JP24|midisurface|play|press",
            "JP24|fader|play|press|-",
            "JP24|midisurface|play|slam|-",
            "JP24|midisurface|Play|press|-",
            "JP24|midisurface|pad-3..1|press|-",
            "JP24|midisurface|play|press|JP08 5.3.0",
            "JP24|midisurface|play|press|-\nJP24|midisurface|play|press|-",
            "JP24|midisurface|play|press|-\nJP24|mpcsurface|cue|press|-",
        ] {
            assert_eq!(parse(bad, "t").unwrap_err().code, "registry_invalid", "{bad}");
        }
    }

    fn session(product: &str, device: &str, arch: &str, legacy: bool) -> Record {
        let mut r = crate::input::tests::record();
        r.summary = json!({ "product": product, "device": device, "arch": arch });
        r.endpoints = json!({ "engine_vnc": legacy.then_some("127.0.0.1:1") });
        r
    }

    #[test]
    fn surfaces_by_session() {
        let c = built_in();
        let of = |r: &Record| surface_of(&c, r).map(|s| s.0).map_err(|e| e.code.to_string());
        let none = Err("no_control_surface".to_string());
        assert_eq!(of(&session("JP24", "engine", "arm64", false)), Ok(Surface::Midisurface));
        assert_eq!(of(&session("JP07", "engine", "armhf", true)), none);
        assert_eq!(of(&session("ACVG", "mpc", "arm64", false)), Ok(Surface::Mpcsurface));
        assert_eq!(
            of(&session("AC50", "mpc-sample", "arm64", false)),
            Ok(Surface::Mpcsurface)
        );
        assert_eq!(
            of(&session("HV03", "headrush", "arm64", false)),
            Ok(Surface::Vx5surface)
        );
        assert_eq!(of(&session("HV01", "headrush", "armhf", false)), none);
        assert_eq!(of(&session("LDMD", "drummodule", "armhf", false)), none);
        assert_eq!(of(&session("", "engine", "arm64", false)), none);
    }

    fn raw(s: Surface, product: &str, m: Midi) -> Result<(String, bool)> {
        midi_line(s, product, &m).map(|(l, w)| (l.text, w.is_some()))
    }

    fn press(channel: i64, note: i64, allow_panel_stop: bool) -> Midi {
        Midi::Press {
            channel,
            note,
            hold: None,
            allow_panel_stop,
        }
    }

    #[test]
    fn raw_messages() {
        use Surface::*;
        let is = |r: Result<(String, bool)>, want: &str, warned| assert_eq!(r.unwrap(), (want.to_string(), warned));
        let code = |r: Result<(String, bool)>| r.unwrap_err().code.to_string();
        is(raw(Midisurface, "JP24", press(4, 1, false)), "press 4 1 80", false);
        for (ch, note) in [(-1, 0), (16, 0), (0, -1), (0, 128)] {
            assert_eq!(
                code(raw(Mpcsurface, "ACVG", press(ch, note, false))),
                "invalid_arguments"
            );
        }
        assert_eq!(code(raw(Vx5surface, "HV03", press(0, 1, false))), "unsupported_action");
        // That note stops ACVA3's panel, and no other's.
        assert_eq!(code(raw(Mpcsurface, "ACVA3", press(0, 88, false))), "panel_would_stop");
        is(raw(Mpcsurface, "ACVA3", press(0, 88, true)), "press 0 88 80", true);
        is(raw(Mpcsurface, "ACVA3", press(1, 88, false)), "press 1 88 80", false);
        is(raw(Mpcsurface, "ACVG", press(0, 88, false)), "press 0 88 80", false);
        let cc = |channel, cc, value| Midi::Cc { channel, cc, value };
        is(raw(Mpcsurface, "ACVG", cc(15, 100, 127)), "cc 15 100 127", false);
        // It counts channels from 1 and takes them last.
        is(raw(Vx5surface, "HV03", cc(0, 7, 5)), "cc 7 5 1", false);
        assert_eq!(code(raw(Mpcsurface, "ACVG", cc(0, 128, 0))), "invalid_arguments");
        assert_eq!(code(raw(Mpcsurface, "ACVG", cc(0, 0, 128))), "invalid_arguments");
    }

    #[test]
    fn sysex() {
        let send = |words: &[&str]| {
            let hex = words.iter().map(|w| w.to_string()).collect();
            raw(Surface::Mpcsurface, "ACVG", Midi::Sysex { hex })
        };
        for same in [
            &["f0", "7e", "7F", "F7"][..],
            &["F07E7FF7"],
            &["F0 7E 7F F7"],
            &["F0", "7E7F", "F7"],
        ] {
            assert_eq!(send(same).unwrap().0, "sysex F0 7E 7F F7");
        }
        let long = vec!["01"; 255];
        for bad in [
            &["7E", "7F", "F7"][..],
            &["F0", "7E"],
            &["F0", "F7"],
            &[],
            // A note hidden inside, and one after the end.
            &["F0", "90", "3C", "7F", "F7"],
            &["F0", "01", "F7", "90", "3C", "F7"],
            &["F0", "0x1", "F7"],
            &["F0", "123", "F7"],
            &["F0", "zz", "F7"],
            &[&["F0"][..], &long, &["F7"]].concat(),
        ] {
            assert_eq!(send(bad).unwrap_err().code, "invalid_sysex", "{bad:?}");
        }
        let hex = vec!["F0".into(), "01".into(), "F7".into()];
        let e = raw(Surface::Vx5surface, "HV03", Midi::Sysex { hex }).unwrap_err();
        assert_eq!(e.code, "unsupported_action");
    }
}
