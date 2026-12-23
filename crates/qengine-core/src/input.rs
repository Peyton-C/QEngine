//! Input to a session's guest: touch and the panel's controls, with one owner
//! at a time and nothing left held.
//!
//! An event goes over exactly one transport. QMP's input-send-event reaches
//! QEMU's tablet in every session, whatever its display, and touchbridge makes
//! a touch of it. Legacy Engine draws and listens only on its own VNC server,
//! so there both the events and the frames go over one connection to it. The
//! panel's controls are lines for a shim in the guest; see controls.rs.
//!
//! Whoever sends holds a claim in the session's record. A client that dies
//! between a press and its release leaves a finger on the screen, and one that
//! is stopped can do so without dying, so the claim says what may be held and
//! until when, and the session's supervisor lets go of it: `Releaser`.

use crate::controls::{self, Ack, Control, Controls, Line, Midi, Surface};
use crate::error::{Error, Result, Status};
use crate::guest::{self, SshTarget};
use crate::instance::Repo;
use crate::process::{self, ProcId};
use crate::qmp::Qmp;
use crate::screen::{self, Area, Change, Frames, Region};
use crate::screenshot::{self, Image};
use crate::session::{self, Paths, Record, SessionState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Whose turn it is to send input, kept in the session's record. The supervisor
/// releases what an owner that died or gave up left held.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputClaim {
    pub id: String,
    pub by: Option<ProcId>,
    /// tap, double_tap, drag, control or midi.
    pub what: String,
    /// qmp, engine_vnc or surface.
    pub transport: String,
    pub head: Option<u32>,
    /// The GPU has more than one output, so its events name the device.
    pub multi_head: bool,
    pub started_at: String,
    /// The longest it still takes from when this was written: the gesture's or
    /// the line's own length, and until that begins --timeout with it.
    pub length_ms: u64,
    pub until_unix_ms: u64,
    /// Its owner could not release it and left it to the supervisor.
    pub abandoned: bool,
    /// The supervisor is at it, and the owner may not drop it any more.
    pub releasing: bool,
}

/// How much later than planned a gesture may end before it counts as stuck.
const GRACE_MS: u64 = 3000;
/// Between a release QEMU took and the end of the claim. The guest may not
/// have it yet, and a snapshot could be made in between.
const SETTLE: Duration = Duration::from_millis(500);
/// A shim that cannot answer has written its release by this much after the
/// line's length, unless the guest stood still.
const UNSAID: Duration = Duration::from_millis(500);
/// How long a claim that is about to be cleared is waited for.
const STALE_WAIT: Duration = Duration::from_secs(5);
/// From the move that wakes the tablet to the press. A press whose device had
/// been idle reached MPC Live III 3.11.0 under TCG about 80 ms late, all but on
/// top of its release.
const WAKE: Duration = Duration::from_millis(60);
/// Between a drag's moves, as often as a 60 Hz panel reports.
const STEP: Duration = Duration::from_millis(16);
/// A drag rests this long at its end, or the release makes it a fling.
const REST: Duration = Duration::from_millis(50);
/// One monitor command of a gesture.
const EVENT_TIMEOUT: Duration = Duration::from_secs(2);

static SIGNALLED: AtomicBool = AtomicBool::new(false);

/// Have SIGINT, SIGTERM and SIGHUP set the flag this returns rather than end the
/// process, so that a gesture can let go of what it holds first. One that is
/// ignored, as SIGHUP is under nohup, stays ignored.
pub fn catch_signals() -> &'static AtomicBool {
    extern "C" fn note(_: libc::c_int) {
        SIGNALLED.store(true, Ordering::Relaxed);
    }
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler does nothing but store to an atomic. SA_RESTART
        // because a record's flock would fail with EINTR otherwise; every wait
        // that could be long looks at the flag by itself.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(sig, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN {
                continue;
            }
            let mut new: libc::sigaction = std::mem::zeroed();
            new.sa_sigaction = note as extern "C" fn(libc::c_int) as libc::sighandler_t;
            new.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut new.sa_mask);
            libc::sigaction(sig, &new, std::ptr::null_mut());
        }
    }
    &SIGNALLED
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn ms(d: Duration) -> u64 {
    d.as_millis() as u64
}

// ---- the claim --------------------------------------------------------------

/// Whether anybody sends input to this session, for a snapshot about to pause
/// it. Both are decided under the record's lock and each looks for the other,
/// so no snapshot is made with a finger down.
pub fn claimable(r: &Record) -> Result<()> {
    match &r.input {
        None => Ok(()),
        Some(c) => Err(busy(r, c)),
    }
}

fn busy(r: &Record, c: &InputClaim) -> Error {
    Error::conflict(
        "input_busy",
        format!(
            "process {} is sending input to session {} ({}, since {})",
            c.by.as_ref().map_or(0, |p| p.pid),
            r.id,
            c.what,
            c.started_at
        ),
    )
    .with_details(json!({
        "pid": c.by.as_ref().map(|p| p.pid),
        "what": c.what,
        "started_at": c.started_at,
        "input": c,
    }))
}

/// Whether input may be sent to this session, whoever else does.
fn sendable(r: &Record) -> Result<()> {
    guest::running(r)?;
    if r.stop_requested_at.is_some() || r.state != SessionState::Running {
        return Err(Error::conflict(
            "session_not_running",
            format!("session {} is stopping", r.id),
        ));
    }
    if !r.supervisor.as_ref().is_some_and(process::alive) {
        return Err(Error::conflict(
            "session_unsupervised",
            format!(
                "session {} has lost its supervisor, which would release what a killed client held; stop it",
                r.id
            ),
        ));
    }
    if !r.input_release {
        return Err(Error::conflict(
            "input_unsupervised",
            format!(
                "session {} was started by an older qengine, whose supervisor would leave held what a killed client pressed; start it again",
                r.id
            ),
        ));
    }
    Ok(())
}

/// A claim the supervisor is about to clear.
fn stale(c: &InputClaim) -> bool {
    c.abandoned || c.releasing || !c.by.as_ref().is_some_and(process::alive) || unix_ms() > c.until_unix_ms
}

/// This process's claim, and everything that ends a gesture early.
struct Owner {
    paths: Paths,
    session: String,
    id: String,
    until_unix_ms: u64,
    deadline: Instant,
    cancel: &'static AtomicBool,
    next_look: Instant,
}

impl Owner {
    /// Take the claim, waiting a little for one that nobody holds any more.
    /// Until `arm` it allows for --timeout, since what comes first can take
    /// that long: other clients of the monitor, a frame, SSH.
    fn claim(
        r: &Record,
        mut c: InputClaim,
        length: Duration,
        timeout: Duration,
        cancel: &'static AtomicBool,
    ) -> Result<Owner> {
        let started = Instant::now();
        let deadline = started + timeout;
        c.id = session::new_id()?;
        c.by = process::identify(std::process::id() as i32);
        c.started_at = session::now();
        c.length_ms = ms(timeout + length);
        let mut r = r.clone();
        loop {
            sendable(&r)?;
            let mut held = r.input.clone();
            if held.is_none() {
                c.until_unix_ms = unix_ms() + c.length_ms + GRACE_MS;
                let mut refused = None;
                session::update(&r.paths, |r| {
                    refused = sendable(r).err();
                    held = r.input.clone();
                    if refused.is_none() && held.is_none() {
                        r.input = Some(c.clone());
                    }
                })?;
                if let Some(e) = refused {
                    return Err(e);
                }
            }
            let Some(h) = held else {
                return Ok(Owner {
                    paths: r.paths.clone(),
                    session: r.id.clone(),
                    id: c.id,
                    until_unix_ms: c.until_unix_ms,
                    deadline,
                    cancel,
                    next_look: Instant::now(),
                });
            };
            if !stale(&h) || started.elapsed() >= STALE_WAIT.min(timeout) {
                return Err(busy(&r, &h));
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled("interrupted"));
            }
            std::thread::sleep(Duration::from_millis(100));
            r = session::read_record(&r.paths.dir)?;
        }
    }

    /// Say how long it takes from now on.
    fn arm(&mut self, length_ms: u64) -> Result<()> {
        self.arm_with(length_ms, GRACE_MS)
    }

    fn arm_with(&mut self, length_ms: u64, grace_ms: u64) -> Result<()> {
        let until = unix_ms() + length_ms + grace_ms;
        let mut mine = false;
        session::update(&self.paths, |r| {
            if let Some(c) = r.input.as_mut().filter(|c| c.id == self.id && !c.releasing) {
                c.length_ms = length_ms;
                c.until_unix_ms = until;
                mine = true;
            }
        })?;
        if !mine {
            return Err(late());
        }
        self.until_unix_ms = until;
        Ok(())
    }

    /// Whether to go on. Asked before and after every event, and every 20 ms
    /// of a wait. The clock is the one the supervisor goes by, so an owner that
    /// was stopped and goes on sees that its claim is no longer its own.
    fn check(&mut self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(cancelled("interrupted"));
        }
        if unix_ms() > self.until_unix_ms || Instant::now() >= self.deadline {
            return Err(late());
        }
        if Instant::now() >= self.next_look {
            self.next_look = Instant::now() + Duration::from_millis(100);
            if let Ok(r) = session::read_record(&self.paths.dir) {
                if r.stop_requested_at.is_some() || r.state != SessionState::Running {
                    return Err(cancelled(&format!("session {} is stopping", self.session)));
                }
                if r.input.as_ref().is_none_or(|c| c.id != self.id || c.releasing) {
                    return Err(late());
                }
            }
        }
        Ok(())
    }

    fn nap_until(&mut self, at: Instant) -> Result<()> {
        loop {
            self.check()?;
            let left = at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    fn nap(&mut self, d: Duration) -> Result<()> {
        self.nap_until(Instant::now() + d)
    }

    fn still_there(&self) -> bool {
        session::read_record(&self.paths.dir).is_ok_and(|r| r.input.is_some_and(|c| c.id == self.id))
    }

    /// Give the claim up. One the supervisor is at is its to clear.
    fn drop_claim(&self) {
        let _ = session::update(&self.paths, |r| {
            if r.input.as_ref().is_some_and(|c| c.id == self.id && !c.releasing) {
                r.input = None;
            }
        });
    }

    /// Leave the release to the supervisor. Should this fail too, it sees that
    /// this process is gone.
    fn abandon(&self) {
        let _ = session::update(&self.paths, |r| {
            if let Some(c) = r.input.as_mut().filter(|c| c.id == self.id) {
                c.abandoned = true;
            }
        });
    }
}

fn cancelled(why: &str) -> Error {
    Error::new(
        Status::Cancelled,
        "input_cancelled",
        format!("the input was cut short: {why}"),
    )
}

fn late() -> Error {
    Error::timeout("input_timeout", "the input took longer than it may")
}

/// What a wait elsewhere says when the flag ends it, as this module's own.
fn own_code(e: Error) -> Error {
    if e.code == "cancelled" {
        cancelled("interrupted")
    } else {
        e
    }
}

/// An error after the claim, with what became of the press.
fn after_claim(e: Error, pressed: bool, released: bool, release_by: Option<&str>) -> Error {
    let mut details = json!({ "pressed": pressed, "released": released });
    if let Some(by) = release_by {
        details["release_by"] = json!(by);
    }
    match &e.details {
        Some(Value::Object(more)) => {
            for (k, v) in more {
                details[k] = v.clone();
            }
        }
        Some(other) => details["cause"] = other.clone(),
        None => {}
    }
    Error {
        details: Some(details),
        ..e
    }
}

// ---- touch --------------------------------------------------------------------

/// Pixel `v` of `size` on input-send-event's axis, 0 to 32767. The middle of the
/// pixel, since touchbridge turns it back with `raw * size / 32767`, rounding
/// down.
pub fn axis(v: u32, size: u32) -> u32 {
    ((2 * v as u64 + 1) * 32767 / (2 * size as u64)) as u32
}

/// The pixel beside this one, for the move that wakes the tablet. Off on both
/// axes, so that the press carries both: the kernel drops an axis whose value
/// does not change, and touchbridge starts from 0,0.
fn beside(v: u32, size: u32) -> u32 {
    if v > 0 { v - 1 } else { 1.min(size - 1) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Tap,
    DoubleTap { gap: Duration },
    Drag { to: (i64, i64), duration: Duration },
}

#[derive(Debug, Clone)]
pub struct Observe {
    /// None for the whole screen.
    pub region: Option<Region>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct TouchRequest {
    pub gesture: Gesture,
    pub at: (i64, i64),
    pub head: Option<u32>,
    pub hold: Duration,
    pub observe: Option<Observe>,
    pub timeout: Duration,
}

fn limit(what: &str, v: Duration, low: u64, high: u64) -> Result<()> {
    if (low..=high).contains(&ms(v)) {
        return Ok(());
    }
    Err(Error::invalid(
        "invalid_arguments",
        format!("{what} takes {low} to {high} ms (got {})", ms(v)),
    ))
}

impl TouchRequest {
    fn what(&self) -> &'static str {
        match self.gesture {
            Gesture::Tap => "tap",
            Gesture::DoubleTap { .. } => "double_tap",
            Gesture::Drag { .. } => "drag",
        }
    }

    fn check(&self) -> Result<Duration> {
        limit("--hold", self.hold, 1, 10_000)?;
        let length = WAKE
            + match self.gesture {
                Gesture::Tap => self.hold,
                Gesture::DoubleTap { gap } => {
                    limit("--gap", gap, 1, 2000)?;
                    self.hold * 2 + gap
                }
                Gesture::Drag { duration, .. } => {
                    limit("--duration", duration, 20, 30_000)?;
                    self.hold + duration + REST
                }
            };
        if length >= self.timeout {
            return Err(Error::invalid(
                "invalid_arguments",
                format!(
                    "this takes {} ms, more than --timeout {} s allows",
                    ms(length),
                    self.timeout.as_secs()
                ),
            ));
        }
        Ok(length)
    }
}

/// A touch under way, over QMP or over Legacy Engine's VNC connection, which
/// `frames` has.
struct Hand {
    owner: Owner,
    frames: Option<Frames>,
    vnc: bool,
    q: Option<Qmp>,
    /// The head, where the events have to name one.
    target: Option<u32>,
    size: (u32, u32),
    at: (u32, u32),
    /// A press may have been sent.
    pressed: bool,
    /// One may have been sent whose release was not answered.
    held: bool,
    moves: u32,
}

fn button(down: bool) -> Value {
    json!({ "type": "btn", "data": { "button": "left", "down": down } })
}

fn send_events(q: &mut Qmp, target: Option<u32>, events: Vec<Value>) -> Result<()> {
    let mut args = json!({ "events": events });
    // QEMU takes a head only with its device, which has a name only when it has
    // more than one output (JP22).
    if let Some(h) = target {
        args["device"] = json!("qengine-gpu");
        args["head"] = json!(h);
    }
    q.execute("input-send-event", Some(args)).map(|_| ())
}

impl Hand {
    /// The session's monitor, however long another client has it.
    fn connect(&mut self) -> Result<()> {
        loop {
            self.owner.check()?;
            let left = self.owner.deadline.saturating_duration_since(Instant::now());
            match Qmp::connect(&self.owner.paths.qmp, left.min(Duration::from_secs(1))) {
                Ok(q) => {
                    self.q = Some(q);
                    return Ok(());
                }
                Err(e) if e.code == "qmp_timeout" && left > Duration::from_secs(1) => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn monitor(&mut self) -> Result<&mut Qmp> {
        self.q
            .as_mut()
            .ok_or_else(|| Error::transport("qmp_unavailable", "the monitor connection is gone"))
    }

    fn position(&self, (x, y): (u32, u32)) -> Vec<Value> {
        let one = |axis: &str, value: u32| json!({ "type": "abs", "data": { "axis": axis, "value": value } });
        vec![one("x", axis(x, self.size.0)), one("y", axis(y, self.size.1))]
    }

    fn events(&mut self, events: Vec<Value>) -> Result<()> {
        let (target, id) = (self.target, self.owner.session.clone());
        let q = self.monitor()?;
        match send_events(q, target, events) {
            // What QEMU says then is only "VM not running".
            Err(e) if e.code == "qmp_error" && matches!(screen::runs(q), Ok(false)) => Err(screen::paused(&id)),
            r => r,
        }
    }

    fn vnc_pointer(&mut self, p: (u32, u32), down: bool) -> Result<()> {
        let deadline = self.owner.deadline;
        let f = self.frames.as_mut().expect("a VNC hand has frames");
        f.client(deadline)?.0.pointer(p.0, p.1, down)
    }

    fn move_to(&mut self, p: (u32, u32)) -> Result<()> {
        self.owner.check()?;
        if self.vnc {
            self.vnc_pointer(p, true)?;
        } else {
            let e = self.position(p);
            self.events(e)?;
        }
        self.at = p;
        self.moves += 1;
        Ok(())
    }

    fn press(&mut self) -> Result<()> {
        self.owner.check()?;
        self.pressed = true;
        self.held = true;
        let at = self.at;
        if self.vnc {
            self.vnc_pointer(at, true)?;
        } else {
            let mut e = self.position(at);
            e.push(button(true));
            self.events(e)?;
        }
        // This process may have been stopped on the way into that.
        self.owner.check()
    }

    fn release(&mut self) -> Result<()> {
        if self.vnc {
            let at = self.at;
            self.vnc_pointer(at, false)?;
        } else {
            self.events(vec![button(false)])?;
        }
        self.held = false;
        Ok(())
    }

    /// A frame asked for after everything sent shows that it all arrived.
    fn confirm(&mut self) -> Result<()> {
        if self.vnc {
            let deadline = Instant::now() + Duration::from_secs(5);
            let f = self.frames.as_mut().expect("a VNC hand has frames");
            f.next(None, true, deadline)?;
        }
        Ok(())
    }

    /// The gesture itself, its first point being where `at` is.
    fn perform(&mut self, req: &TouchRequest, to: (u32, u32)) -> Result<()> {
        let from = self.at;
        self.press()?;
        self.owner.nap(req.hold)?;
        match req.gesture {
            Gesture::Tap => {}
            Gesture::DoubleTap { gap } => {
                self.release()?;
                self.owner.nap(gap)?;
                self.press()?;
                self.owner.nap(req.hold)?;
            }
            Gesture::Drag { duration, .. } => {
                let started = Instant::now();
                for step in 1.. {
                    let gone = started.elapsed();
                    if gone >= duration {
                        break;
                    }
                    let p = along(from, to, gone.as_secs_f64() / duration.as_secs_f64());
                    if p != self.at {
                        self.move_to(p)?;
                    }
                    self.owner.nap_until(started + (STEP * step).min(duration))?;
                }
                if self.at != to {
                    self.move_to(to)?;
                }
                self.owner.nap(REST)?;
            }
        }
        self.release()?;
        self.confirm()
    }

    /// Let go after something went wrong, and say whether that was answered.
    fn let_go(&mut self) -> bool {
        if !self.pressed {
            return true;
        }
        if self.vnc {
            // The signal that brought us here must not end this too.
            self.owner.deadline = Instant::now() + Duration::from_secs(3);
            let f = self.frames.as_mut().expect("a VNC hand has frames");
            f.cancel_on(None);
            let done = self.release().and_then(|()| self.confirm()).is_ok();
            if !done {
                // The bridge releases what a client held when it closes.
                self.frames = None;
            }
            return done;
        }
        if !self.held {
            return true;
        }
        if let Some(q) = &mut self.q {
            q.set_timeout(EVENT_TIMEOUT);
        }
        if self.release().is_ok() {
            return true;
        }
        // A command that was not answered leaves the connection unusable. QEMU
        // reads what is left in the old one before it serves the new.
        self.q = None;
        if let Ok(q) = Qmp::connect(&self.owner.paths.qmp, EVENT_TIMEOUT) {
            self.q = Some(q);
            if self.release().is_ok() {
                return true;
            }
        }
        self.q = None;
        false
    }

    /// End a gesture that failed: nothing held, or the supervisor told.
    fn failed(mut self, e: Error) -> Error {
        let (vnc, pressed) = (self.vnc, self.pressed);
        let released = self.let_go();
        self.q = None;
        self.frames = None;
        if !pressed {
            self.owner.drop_claim();
        } else if released {
            std::thread::sleep(SETTLE);
            self.owner.drop_claim();
        } else {
            self.owner.abandon();
        }
        let mut e = after_claim(own_code(e), pressed, released, (!released).then_some("supervisor"));
        if let Some(d) = &mut e.details {
            d["transport"] = json!(if vnc { "engine_vnc" } else { "qmp" });
        }
        e
    }
}

/// The pixel a share of the way along a line.
fn along(from: (u32, u32), to: (u32, u32), share: f64) -> (u32, u32) {
    let one = |a: u32, b: u32| (a as f64 + (b as f64 - a as f64) * share).round() as u32;
    (one(from.0, to.0), one(from.1, to.1))
}

/// What QEMU shows for a display the guest drives nothing on, with "Display
/// output is not active" in it. A touch scaled to it lands somewhere else on the
/// touchscreen. JP22 5.3.0's second and third displays stay like this under vnc,
/// and MPC Live III 3.11.0's only one for some seconds of its start.
const PLACEHOLDER: (u32, u32) = (640, 480);

/// The size the launcher gave the display, which the guest takes up once its
/// driver or its application does.
pub(crate) fn launch_size(r: &Record) -> Result<(u32, u32)> {
    let screen = r.launch["display"]["screen"]["value"].as_str().unwrap_or("");
    screen
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or_else(|| {
            Error::unsupported(
                "display_size_unknown",
                format!("session {} records no size for its display", r.id),
            )
        })
}

fn on_display((x, y): (i64, i64), (w, h): (u32, u32)) -> Result<(u32, u32)> {
    if (0..w as i64).contains(&x) && (0..h as i64).contains(&y) {
        return Ok((x as u32, y as u32));
    }
    Err(Error::invalid(
        "point_outside_display",
        format!("{x},{y} is not on the {w}x{h} display"),
    )
    .with_details(json!({ "x": x, "y": y, "width": w, "height": h })))
}

/// Tap, double-tap or drag on a session's screen.
pub fn touch(repo: &Repo, id: &str, req: &TouchRequest, cancel: &'static AtomicBool) -> Result<Value> {
    let started = Instant::now();
    let length = req.check()?;
    let r = session::find(repo, id)?;
    sendable(&r)?;
    let vnc = r.endpoints["engine_vnc"].is_string();
    let outputs = if vnc { 1 } else { screenshot::outputs(&r) };
    if !vnc {
        screenshot::named_head(&r, req.head)?;
    }
    let mut frames = match Frames::of(&r, req.head) {
        Ok(f) => Some(f),
        Err(e) if vnc || req.observe.is_some() => return Err(e),
        // Input goes where frames do not come from.
        Err(_) => None,
    };
    if let Some(f) = &mut frames {
        f.cancel_on(Some(cancel));
    }
    let claim = InputClaim {
        what: req.what().into(),
        transport: if vnc { "engine_vnc" } else { "qmp" }.into(),
        head: req.head,
        multi_head: outputs > 1,
        ..Default::default()
    };
    let owner = Owner::claim(&r, claim, length, req.timeout, cancel)?;
    let mut hand = Hand {
        owner,
        frames,
        vnc,
        q: None,
        target: req.head.filter(|_| outputs > 1),
        size: (0, 0),
        at: (0, 0),
        pressed: false,
        held: false,
        moves: 0,
    };
    let (baseline, size_from, to) = match hold_and_send(&mut hand, req, &r, length) {
        Ok(v) => v,
        Err(e) => return Err(hand.failed(e)),
    };
    let Hand {
        owner,
        mut frames,
        q,
        size,
        moves,
        ..
    } = hand;
    // Released and answered. Others may have the monitor back, and frames from
    // here on take it for a moment each.
    drop(q);
    let mut settle = Settle::new(&owner, SETTLE);
    let from = req.at;
    let mut result = json!({
        "what": req.what(),
        "transport": if vnc { "engine_vnc" } else { "qmp" },
        "head": req.head.unwrap_or(0),
        "width": size.0,
        "height": size.1,
        "size_from": size_from,
        "from": { "x": from.0, "y": from.1 },
        "to": { "x": to.0, "y": to.1 },
        "hold_ms": ms(req.hold),
        "length_ms": ms(length),
        "moves": moves,
        "pressed": true,
        "released": true,
        "sent": true,
        // Neither QEMU nor Engine's server says what became of a touch.
        "accepted": null,
        "accepted_why": "transport_cannot_say",
    });
    observe(
        &mut result,
        req.observe.as_ref().zip(baseline.as_ref()),
        frames.as_mut(),
        &mut settle,
        cancel,
        started,
    )
}

/// Everything from the claim to the release's answer.
fn hold_and_send(
    hand: &mut Hand,
    req: &TouchRequest,
    r: &Record,
    length: Duration,
) -> Result<(Option<Baseline>, &'static str, (u32, u32))> {
    hand.connect()?;
    if !screen::runs(hand.monitor()?)? {
        return Err(screen::paused(&r.id));
    }
    if hand.vnc {
        // Only asked. Its events and frames go over the one VNC connection.
        hand.q = None;
    }
    let started = Instant::now();
    let deadline = hand.owner.deadline;
    if let Some(q) = &mut hand.q {
        q.set_timeout(Duration::from_secs(10));
    }
    let first = match hand.frames.as_mut().map(|f| f.next(hand.q.as_mut(), true, deadline)) {
        Some(Ok(img)) => Some(img),
        Some(Err(e)) if hand.vnc || req.observe.is_some() || e.code == "cancelled" => return Err(e),
        Some(Err(_)) => {
            // Without its answer the monitor's connection may be of no more use,
            // and QEMU serves the next only when it is closed.
            hand.q = None;
            hand.connect()?;
            None
        }
        None => None,
    };
    let (size, size_from) = match &first {
        Some(i) => ((i.width as u32, i.height as u32), "frame"),
        None => (launch_size(r)?, "launch"),
    };
    if !hand.vnc && size == PLACEHOLDER && launch_size(r).is_ok_and(|s| s != PLACEHOLDER) {
        return Err(Error::conflict(
            "display_inactive",
            format!("the guest of session {} has not turned this display on", r.id),
        )
        .with_details(json!({ "head": req.head, "width": size.0, "height": size.1 })));
    }
    hand.size = size;
    hand.at = on_display(req.at, size)?;
    let to = match req.gesture {
        Gesture::Drag { to, .. } => on_display(to, size)?,
        _ => hand.at,
    };
    let mut baseline = match (&req.observe, first) {
        (Some(o), Some(img)) => Some(Baseline::new(img, o, started)?),
        _ => None,
    };
    for n in 1..4 {
        let Some(b) = &mut baseline else { break };
        hand.owner.nap_until(started + BASELINE_STEP * n)?;
        let f = hand.frames.as_mut().expect("observing needs frames");
        b.add(f.next(hand.q.as_mut(), true, deadline)?);
    }
    if baseline.is_some() {
        hand.owner.nap_until(started + BASELINE_STEP * 4 - WAKE)?;
    }
    if let Some(q) = &mut hand.q {
        q.set_timeout(EVENT_TIMEOUT);
    }
    hand.owner.arm(ms(length))?;
    if !hand.vnc {
        let wake = (beside(hand.at.0, size.0), beside(hand.at.1, size.1));
        hand.owner.check()?;
        let e = hand.position(wake);
        hand.events(e)?;
    }
    // vnctouchbridge does the same itself with each touch.
    hand.owner.nap(WAKE)?;
    if let Some(b) = &mut baseline {
        let f = hand.frames.as_mut().expect("observing needs frames");
        b.add(f.next(hand.q.as_mut(), true, deadline)?);
        // A slow frame is not to come out of the gesture's own time.
        hand.owner.arm(ms(length))?;
    }
    hand.perform(req, to)?;
    Ok((baseline, size_from, to))
}

// ---- observing ------------------------------------------------------------------

/// Four of these are the 1.2 s before the input in which nothing may change.
const BASELINE_STEP: Duration = Duration::from_millis(300);

/// The watched part of the screen before the input.
struct Baseline {
    area: Area,
    region: Region,
    /// The newest, which what follows is held to.
    last: Image,
    started: Instant,
    taken: Instant,
    /// It changed by itself, so a change after the input says nothing.
    moved: Option<Change>,
}

impl Baseline {
    fn new(img: Image, o: &Observe, started: Instant) -> Result<Baseline> {
        Ok(Baseline {
            area: Area::new(img.width, img.height, o.region, &[])?,
            region: o.region.unwrap_or(Region {
                x: 0,
                y: 0,
                width: img.width as u32,
                height: img.height as u32,
            }),
            last: img,
            started,
            taken: Instant::now(),
            moved: None,
        })
    }

    fn add(&mut self, img: Image) {
        if let Some(c) = self.area.change(&self.last, &img) {
            self.moved = Some(c);
        }
        self.last = img;
        self.taken = Instant::now();
    }

    fn report(&self, change: Option<&Change>, after: Option<Duration>) -> Value {
        json!({
            "baseline_ms": ms(self.taken.duration_since(self.started)),
            "region": self.region,
            "changed": change.map(|c| c.region),
            "changed_pixels": change.map(|c| c.pixels),
            "after_ms": after.map(ms),
        })
    }
}

/// When the claim is given up while other things go on.
struct Settle<'a> {
    owner: Option<&'a Owner>,
    at: Instant,
    /// The supervisor gives it up, for a surface that cannot say when it is
    /// done: only it sees whether the guest stood still meanwhile. This process
    /// waits for that, but not past `at`.
    left: bool,
}

impl<'a> Settle<'a> {
    fn new(owner: &'a Owner, after: Duration) -> Settle<'a> {
        Settle {
            owner: Some(owner),
            at: Instant::now() + after,
            left: false,
        }
    }

    fn left(owner: &'a Owner, after: Duration) -> Settle<'a> {
        Settle {
            left: true,
            ..Settle::new(owner, after)
        }
    }

    /// Nothing to give up, or it is somebody else's to.
    fn done() -> Settle<'static> {
        Settle {
            owner: None,
            at: Instant::now(),
            left: false,
        }
    }

    fn look(&mut self) {
        if Instant::now() < self.at {
            return;
        }
        if let Some(o) = self.owner.take()
            && !self.left
        {
            o.drop_claim();
        }
    }

    fn finish(&mut self) {
        while let Some(o) = self.owner {
            // Nobody who pressed Ctrl-C waits for a shim to finish.
            if self.left && (o.cancel.load(Ordering::Relaxed) || !o.still_there()) {
                return;
            }
            std::thread::sleep(
                self.at
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            );
            self.look();
        }
    }
}

/// Fill in `observed` and end the claim. Observed false is an error that
/// carries the whole result; null never is one.
fn observe(
    result: &mut Value,
    what: Option<(&Observe, &Baseline)>,
    frames: Option<&mut Frames>,
    settle: &mut Settle,
    cancel: &'static AtomicBool,
    started: Instant,
) -> Result<Value> {
    let seen = match (what, frames) {
        (Some((_, b)), _) if b.moved.is_some() => {
            // The region changes on its own, so what follows proves nothing.
            Ok((None, Some("changing_before"), b.report(b.moved.as_ref(), None)))
        }
        (Some((o, b)), Some(f)) => watch_after(o, b, f, settle, cancel),
        _ => Ok((None, Some("not_asked"), Value::Null)),
    };
    settle.finish();
    result["elapsed_ms"] = json!(ms(started.elapsed()));
    match seen {
        Ok((observed, why, observation)) => {
            result["observed"] = json!(observed);
            if let Some(why) = why {
                result["observed_why"] = json!(why);
            }
            result["observation"] = observation;
            if observed == Some(false) {
                return Err(Error::timeout(
                    "not_observed",
                    "the input was sent and the watched part of the screen did not change",
                )
                .with_details(result.take()));
            }
            Ok(result.take())
        }
        Err(e) => {
            result["observed"] = Value::Null;
            result["observed_why"] = json!("cancelled");
            Err(e.with_details(result.take()))
        }
    }
}

/// How long after --observe-timeout a frame may be there and count.
const LATE_FRAME: Duration = Duration::from_secs(1);

type Seen = (Option<bool>, Option<&'static str>, Value);

/// Frames after the input until one differs or the time is over.
fn watch_after(
    o: &Observe,
    b: &Baseline,
    f: &mut Frames,
    settle: &mut Settle,
    cancel: &'static AtomicBool,
) -> Result<Seen> {
    let from = Instant::now();
    let deadline = from + o.timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled("interrupted while watching the screen"));
        }
        settle.look();
        let over = Instant::now() >= deadline;
        // The last one whole, since a VNC server that says nothing may hang.
        let until = deadline.max(Instant::now() + Duration::from_secs(3));
        let why = match one_look(f, over, until) {
            Ok(None) => Some("guest_paused"),
            Ok(Some(img)) => {
                if let Some(c) = b.area.change(&b.last, &img) {
                    // A frame that took this long to come may show what happened
                    // well after the time the caller gave it.
                    if Instant::now() > deadline + LATE_FRAME {
                        return Ok((None, Some("no_frame"), b.report(None, None)));
                    }
                    return Ok((Some(true), None, b.report(Some(&c), Some(from.elapsed()))));
                }
                None
            }
            Err(e) if e.code == "cancelled" => continue,
            Err(_) => {
                if f.is_rfb() && !over {
                    // Legacy Engine's server is not to be dialled any faster.
                    std::thread::sleep(Duration::from_millis(900));
                }
                Some("no_frame")
            }
        };
        if over {
            // Nobody being able to look at the end is not the same as seeing
            // that nothing happened.
            return Ok((why.is_none().then_some(false), why, b.report(None, None)));
        }
        std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
    }
}

/// A frame of a running guest, None while it is paused.
fn one_look(f: &mut Frames, whole: bool, deadline: Instant) -> Result<Option<Image>> {
    let mut q = f.monitor(Duration::from_secs(2))?;
    if !screen::runs(&mut q)? {
        return Ok(None);
    }
    if f.is_rfb() {
        drop(q);
        return f.next(None, whole, deadline).map(Some);
    }
    f.next(Some(&mut q), whole, deadline).map(Some)
}

// ---- the panel ------------------------------------------------------------------

/// What to send to the panel's shim.
#[derive(Debug, Clone)]
pub enum Panel {
    Control {
        name: String,
        action: String,
        value: Option<i64>,
        hold: Option<u64>,
    },
    Midi(Midi),
}

#[derive(Debug, Clone)]
pub struct PanelRequest {
    pub panel: Panel,
    /// The display to observe.
    pub head: Option<u32>,
    pub observe: Option<Observe>,
    pub timeout: Duration,
}

struct Planned {
    line: Line,
    control: Option<Control>,
    warning: Option<String>,
}

fn plan(c: &Controls, surface: Surface, product: &str, p: &Panel) -> Result<Planned> {
    let hold = match p {
        Panel::Control { hold, .. } => *hold,
        Panel::Midi(Midi::Press { hold, .. }) => *hold,
        Panel::Midi(_) => None,
    };
    if let Some(h) = hold {
        limit("--hold", Duration::from_millis(h), 1, 10_000)?;
    }
    match p {
        Panel::Control {
            name, action, value, ..
        } => {
            let control = c.find(product, name, action)?;
            Ok(Planned {
                line: controls::line(surface, &control, *value, hold)?,
                control: Some(control),
                warning: None,
            })
        }
        Panel::Midi(m) => {
            let (line, warning) = controls::midi_line(surface, product, m)?;
            Ok(Planned {
                line,
                control: None,
                warning,
            })
        }
    }
}

/// Work a control of the panel, or send a raw message as the panel would.
pub fn panel(repo: &Repo, id: &str, req: &PanelRequest, cancel: &'static AtomicBool) -> Result<Value> {
    let started = Instant::now();
    let r = session::find(repo, id)?;
    let table = Controls::load(Some(&repo.root))?;
    let (surface, product) = controls::surface_of(&table, &r)?;
    let p = plan(&table, surface, &product, &req.panel)?;
    let length = Duration::from_millis(p.line.length_ms);
    if length >= req.timeout {
        return Err(Error::invalid(
            "invalid_arguments",
            format!(
                "this takes {} ms, more than --timeout {} s allows",
                p.line.length_ms,
                req.timeout.as_secs()
            ),
        ));
    }
    sendable(&r)?;
    let target = SshTarget::from_record(&r)?;
    let mut frames = match &req.observe {
        Some(_) => {
            screenshot::named_head(&r, req.head)?;
            let mut f = Frames::of(&r, req.head)?;
            f.cancel_on(Some(cancel));
            Some(f)
        }
        None => None,
    };
    let what = if p.control.is_some() { "control" } else { "midi" };
    let claim = InputClaim {
        what: what.into(),
        transport: "surface".into(),
        ..Default::default()
    };
    let mut owner = Owner::claim(&r, claim, length, req.timeout, cancel)?;
    let mut result = json!({
        "what": what,
        "transport": "surface",
        "surface": surface,
        "product": product,
        "line": p.line.text,
        "length_ms": p.line.length_ms,
        "warnings": p.warning.iter().collect::<Vec<_>>(),
        // The shim times the press by itself, whatever becomes of this process.
        "release_by": "surface",
    });
    match &req.panel {
        Panel::Control { value, .. } => {
            let c = p.control.as_ref().expect("a control was planned");
            result["control"] = json!(c.name);
            result["action"] = json!(c.action);
            result["value"] = json!(value);
            result["checked"] = json!(c.checked);
        }
        Panel::Midi(_) => result["raw"] = json!(true),
    }

    if frames.is_some() {
        result["head"] = json!(req.head.unwrap_or(0));
    }
    let before = before_line(&mut owner, frames.as_mut(), req, &r, &target, surface, length);
    let (ready, mut baseline) = match before {
        Ok(v) => v,
        Err(e) => {
            owner.drop_claim();
            return Err(after_claim(own_code(e), false, true, None));
        }
    };
    // Past this the script writes nothing, in the guest's own time, so that one
    // held up in SSH cannot press under the next owner's claim.
    let limit = ready.uptime + req.timeout.as_secs();
    let until = owner.deadline + length + LINE_REST;
    let line = p.line.clone();
    let (there, is_there) = std::sync::mpsc::channel();
    let (go, told) = std::sync::mpsc::channel();
    let cue = crate::guest::Cue { ready: there, go: told };
    let sending = background(move || controls::send(&r, &target, surface, &line, &ready, limit, until, cue));
    // The guest's shell is there and waits, so the last frame before the line is
    // as near to it as one before a touch is.
    let mut asked = true;
    let last = (|| {
        use std::sync::mpsc::RecvTimeoutError;
        loop {
            match is_there.recv_timeout(Duration::from_millis(20)) {
                Ok(()) => break,
                // Over before it asked, and `sending` says why.
                Err(RecvTimeoutError::Disconnected) => {
                    asked = false;
                    return Ok(());
                }
                Err(RecvTimeoutError::Timeout) => owner.check()?,
            }
        }
        if let (Some(b), Some(f)) = (&mut baseline, &mut frames) {
            b.add(f.next(None, true, owner.deadline)?);
        }
        owner.check()
    })();
    if let Err(e) = last {
        // Without its cue the guest writes nothing.
        drop(go);
        owner.drop_claim();
        return Err(after_claim(own_code(e), false, true, None));
    }
    if asked {
        let _ = go.send(());
    } else {
        drop(go);
    }
    let sent = wait_for(cancel, sending);
    let ack = match sent {
        Ok(ack) => ack,
        Err(e) => {
            if !asked || e.details.as_ref().is_some_and(|d| d["sent"] == false) {
                owner.drop_claim();
                let mut e = after_claim(own_code(e), false, true, None);
                e.details.as_mut().expect("just set")["sent"] = json!(false);
                e.details.as_mut().expect("just set")["warnings"] = result["warnings"].take();
                return Err(e);
            }
            // Perhaps written, so the claim stays until it must be over.
            let mut e = after_claim(own_code(e), true, false, Some("surface"));
            e.details.as_mut().expect("just set")["sent"] = Value::Null;
            e.details.as_mut().expect("just set")["warnings"] = result["warnings"].take();
            return Err(e);
        }
    };
    // From here it takes the line's own length. An answer means that it is over,
    // and one that did not come that something holds the shim up.
    let _ = match &ack {
        Ack::CannotSay => owner.arm_with(p.line.length_ms, ms(UNSAID)),
        _ => owner.arm(p.line.length_ms),
    };
    result["sent"] = json!(true);
    let mut settle = match &ack {
        Ack::Ok | Ack::Refused(_) => {
            owner.drop_claim();
            Settle::done()
        }
        // With time for a supervisor's round or two, and its look at the guest.
        Ack::CannotSay => Settle::left(&owner, length + UNSAID + Duration::from_secs(3)),
        // Whatever holds the shim up may still hold the press.
        Ack::NoAnswer => Settle::done(),
    };
    let (accepted, why) = match &ack {
        Ack::Ok => (Some(true), None),
        Ack::Refused(_) => (Some(false), None),
        Ack::CannotSay => (None, Some("shim_cannot_say")),
        Ack::NoAnswer => (None, Some("no_answer")),
    };
    result["accepted"] = json!(accepted);
    if let Some(why) = why {
        result["accepted_why"] = json!(why);
    }
    if let Ack::Refused(reason) = ack {
        result["observed"] = Value::Null;
        result["observed_why"] = json!("refused");
        result["reason"] = json!(reason);
        // surfaceack.h's words for a press that the application got and a
        // release that it did not.
        if reason.starts_with("the release") {
            result["released"] = json!(false);
        }
        result["elapsed_ms"] = json!(ms(started.elapsed()));
        return Err(Error::new(
            Status::GuestFailure,
            "control_refused",
            format!(
                "the panel's shim did not take '{}': {}",
                p.line.text,
                if reason.is_empty() { "no reason given" } else { &reason }
            ),
        )
        .with_details(result));
    }
    observe(
        &mut result,
        req.observe.as_ref().zip(baseline.as_ref()),
        frames.as_mut(),
        &mut settle,
        cancel,
        started,
    )
}

/// What the script may take past --timeout and the line's length: the wait for
/// an answer, a clock cut to whole seconds, and SSH.
const LINE_REST: Duration = Duration::from_secs(controls::ANSWER_SECS + 4);

/// The first of the two commands, and the frames before the line.
fn before_line(
    owner: &mut Owner,
    mut frames: Option<&mut Frames>,
    req: &PanelRequest,
    r: &Record,
    target: &SshTarget,
    surface: Surface,
    length: Duration,
) -> Result<(controls::Ready, Option<Baseline>)> {
    let wait = |o: &Owner| {
        o.deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(100), Duration::from_secs(5))
    };
    owner.check()?;
    if !screen::guest_runs(&owner.paths, wait(owner))? {
        return Err(screen::paused(&r.id));
    }
    let ready = {
        let (r, target, deadline) = (r.clone(), target.clone(), owner.deadline);
        in_background(owner.cancel, move || controls::probe(&r, &target, surface, deadline))?
    };
    // The script's own limit counts from that look at the guest's clock, and it
    // goes on for as long as `panel` lets it.
    owner.arm(ms(req.timeout + length + LINE_REST))?;
    let mut baseline: Option<Baseline> = None;
    if let (Some(o), Some(f)) = (&req.observe, &mut frames) {
        let started = Instant::now();
        for n in 0..5 {
            owner.nap_until(started + BASELINE_STEP * n)?;
            let img = f.next(None, true, owner.deadline)?;
            match &mut baseline {
                Some(b) => b.add(img),
                None => baseline = Some(Baseline::new(img, o, started)?),
            }
        }
    }
    owner.check()?;
    Ok((ready, baseline))
}

/// Run something that waits for ssh, without waiting for it once cancelled.
/// It then goes on by itself, which a claim in the record allows for.
fn in_background<T: Send + 'static>(
    cancel: &'static AtomicBool,
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    wait_for(cancel, background(f))
}

type Doing<T> = std::sync::mpsc::Receiver<Result<T>>;

fn background<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Doing<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx
}

fn wait_for<T>(cancel: &'static AtomicBool, rx: Doing<T>) -> Result<T> {
    use std::sync::mpsc::RecvTimeoutError;
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(r) => return r,
            Err(RecvTimeoutError::Timeout) if cancel.load(Ordering::Relaxed) => {
                return Err(Error::new(Status::Cancelled, "cancelled", "interrupted"));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::internal("thread_failed", "the guest command's thread ended"));
            }
        }
    }
}

// ---- the supervisor's half --------------------------------------------------------

/// A guest that runs again after a pause has not had the time it was paused
/// for. For the supervisor, on QMP's RESUME.
pub fn on_resume(paths: &Paths) {
    // Every start and restore resumes too, with nothing to write.
    if !session::read_record(&paths.dir).is_ok_and(|r| r.input.is_some()) {
        return;
    }
    let _ = session::update(paths, |r| {
        if let Some(c) = &mut r.input {
            c.until_unix_ms = c.until_unix_ms.max(unix_ms() + c.length_ms + GRACE_MS);
        }
    });
}

/// Lets go of what a client left held, one look at a time.
#[derive(Default)]
pub struct Releaser {
    /// The claim the rest is about.
    id: String,
    /// QEMU took its release then.
    released: Option<Instant>,
    /// When its owner was first found gone, with the guest running since.
    gone: Option<Instant>,
    /// When the monitor was first found taken.
    refused: Option<Instant>,
    next_try: Option<Instant>,
    said: bool,
    /// The guest was last found not running.
    paused: bool,
    /// The events connection was gone, and a pause with it may have been missed.
    blind: bool,
}

/// How long a dead client's connection to Legacy Engine's VNC bridge gets to
/// be noticed there.
const BRIDGE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(1);

impl Releaser {
    /// Called every round of the supervisor's loop while QEMU is up, with the
    /// record it has just read and its connection to the events monitor.
    pub fn tick(&mut self, paths: &Paths, r: &Record, events: Option<&mut Qmp>) {
        let Some(c) = &r.input else {
            if !self.id.is_empty() {
                *self = Releaser::default();
            }
            return;
        };
        if self.id != c.id {
            *self = Releaser {
                id: c.id.clone(),
                ..Default::default()
            };
        }
        if let Some(at) = self.released {
            if at.elapsed() >= SETTLE {
                self.clear(paths, c);
            }
            return;
        }
        let gone = c.abandoned || !c.by.as_ref().is_some_and(process::alive);
        let over = unix_ms() > c.until_unix_ms;
        match c.transport.as_str() {
            "qmp" if gone || over => {
                if self.next_try.is_some_and(|t| Instant::now() < t) || !self.mark(paths, gone) {
                    return;
                }
                match self.release(paths, c, gone, events) {
                    Ok(()) => self.released = Some(Instant::now()),
                    Err(e) => {
                        if !self.said {
                            session::log(paths, &format!("releasing input {}: {}", c.id, e.message));
                            self.said = true;
                        }
                        self.next_try = Some(Instant::now() + RETRY);
                    }
                }
            }
            // The bridge released when the connection closed. One stopped with
            // its connection open keeps its touch, and its claim with it.
            "engine_vnc" if gone => match self.gone {
                None => self.gone = Some(Instant::now()),
                Some(at) if at.elapsed() < BRIDGE => {}
                Some(_) => {
                    if self.guest_runs(paths, events) {
                        self.clear(paths, c);
                    } else {
                        // The bridge is in the guest, so its time stands still too.
                        self.gone = Some(Instant::now());
                    }
                }
            },
            // The shim releases by its own clock, whoever is still alive.
            // Without the events connection a pause would go unseen, so nothing
            // is cleared until it is back, and then it has as long again.
            "surface" if events.is_none() => self.blind = true,
            "surface" if self.blind => {
                if self.guest_runs(paths, events) {
                    on_resume(paths);
                    self.blind = false;
                    self.paused = false;
                }
            }
            // One that was paused has got its time for that by now.
            "surface" if !over => self.paused = false,
            "surface" => {
                let was_paused = self.paused;
                let mut events = events;
                if self.guest_runs(paths, events.as_deref_mut()) {
                    // One that came in with that answer has not been acted on.
                    let resumed = events.is_some_and(|q| q.events.iter().any(|e| e["event"] == "RESUME"));
                    if was_paused || resumed {
                        // Its RESUME may not have been read yet, or was lost with
                        // the events connection.
                        on_resume(paths);
                        self.paused = false;
                    } else {
                        self.clear(paths, c);
                    }
                }
            }
            _ => {}
        }
    }

    /// Say that the claim is the supervisor's now. Its owner may have finished
    /// since the record was read, and another one's press is not to be lifted.
    /// One that is gone cannot, so its press is lifted even when the record
    /// cannot be written, on a full disk.
    fn mark(&self, paths: &Paths, gone: bool) -> bool {
        let mut mine = false;
        let written = session::update(paths, |r| {
            if let Some(c) = r.input.as_mut().filter(|c| c.id == self.id) {
                c.releasing = true;
                mine = true;
            }
        });
        mine && (gone || written.is_ok())
    }

    fn release(&mut self, paths: &Paths, c: &InputClaim, gone: bool, events: Option<&mut Qmp>) -> Result<()> {
        let target = c.head.filter(|_| c.multi_head);
        let up = vec![button(false)];
        if gone {
            // On the clients' own monitor. QEMU serves one client after the
            // other there, so whatever the dead one had still in the socket,
            // its press perhaps, comes first.
            match Qmp::connect(&paths.qmp, Duration::from_millis(600)) {
                Ok(mut q) => return send_events(&mut q, target, up),
                Err(e) => {
                    // Another client holding it for long means that QEMU is past
                    // the dead one's.
                    let since = *self.refused.get_or_insert_with(Instant::now);
                    if since.elapsed() < STALE_WAIT {
                        return Err(e);
                    }
                }
            }
        }
        // An owner that is alive but stopped still has that monitor.
        match events {
            Some(q) => send_events(q, target, up),
            None => Err(Error::transport("qmp_unavailable", "no events monitor")),
        }
    }

    fn guest_runs(&mut self, paths: &Paths, events: Option<&mut Qmp>) -> bool {
        if self.next_try.is_some_and(|t| Instant::now() < t) {
            return false;
        }
        let runs = match events {
            Some(q) => screen::runs(q),
            None => screen::guest_runs(paths, Duration::from_millis(600)),
        };
        self.paused |= matches!(runs, Ok(false));
        if !matches!(runs, Ok(true)) {
            self.next_try = Some(Instant::now() + RETRY);
        }
        matches!(runs, Ok(true))
    }

    fn clear(&self, paths: &Paths, c: &InputClaim) {
        let _ = session::update(paths, |r| {
            // Not one that got more time since it was read.
            if r.input
                .as_ref()
                .is_some_and(|now| now.id == self.id && now.until_unix_ms == c.until_unix_ms)
            {
                r.input = None;
                r.event(format!(
                    "cleared the input claim of process {} ({}{})",
                    c.by.as_ref().map_or(0, |p| p.pid),
                    c.what,
                    if self.released.is_some() { ", released" } else { "" }
                ));
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session::StartOptions;

    /// The least of a record. It has no Default, since nothing makes one so.
    pub(crate) fn record() -> Record {
        let paths = Paths::new(std::path::Path::new("/s"), std::path::Path::new("/r"), "s");
        serde_json::from_value(json!({
            "record_version": 1, "id": "s", "instance": "i", "instance_dir": "/i", "repo_root": "/",
            "state": "running", "created_at": "", "updated_at": "", "host": {}, "options": StartOptions::default(),
            "session_env": {}, "summary": {}, "endpoints": {}, "paths": paths, "launch": {},
            "events": [],
        }))
        .unwrap()
    }

    /// QEMU scales nothing on the way, and touchbridge does `raw * size / 32767`
    /// rounding down.
    #[test]
    fn every_pixel_comes_back() {
        for size in [1280u32, 800, 480, 320, 240, 160, 128, 1, 2] {
            let mut last = None;
            for v in 0..size {
                let raw = axis(v, size);
                assert!(raw <= 32767, "{v} of {size}");
                assert_eq!(raw as u64 * size as u64 / 32767, v as u64, "{v} of {size}");
                assert!(last < Some(raw), "{v} of {size} is its neighbour's value");
                last = Some(raw);
            }
        }
    }

    #[test]
    fn the_wake_move_is_another_pixel_on_the_display() {
        for size in [1280, 800, 128, 2] {
            for v in 0..size {
                let b = beside(v, size);
                assert!(b < size && b.abs_diff(v) == 1);
            }
        }
    }

    #[test]
    fn points() {
        let size = (1280, 800);
        assert_eq!(on_display((0, 0), size).unwrap(), (0, 0));
        assert_eq!(on_display((1279, 799), size).unwrap(), (1279, 799));
        for p in [(1280, 0), (0, 800), (-1, 0), (0, -1), (i64::MAX, 0), (1 << 32, 0)] {
            let e = on_display(p, size).unwrap_err();
            assert_eq!(e.code, "point_outside_display");
            assert_eq!(e.details.unwrap()["width"], 1280);
        }
    }

    #[test]
    fn a_line_ends_where_it_should() {
        let (a, b) = ((10, 700), (1279, 0));
        assert_eq!(along(a, b, 0.0), a);
        assert_eq!(along(a, b, 1.0), b);
        assert_eq!(along(a, b, 0.5), (645, 350));
    }

    fn request(gesture: Gesture, hold: u64, timeout: u64) -> TouchRequest {
        TouchRequest {
            gesture,
            at: (0, 0),
            head: None,
            hold: Duration::from_millis(hold),
            observe: None,
            timeout: Duration::from_secs(timeout),
        }
    }

    #[test]
    fn limits() {
        let gap = |ms| Gesture::DoubleTap {
            gap: Duration::from_millis(ms),
        };
        let drag = |ms| Gesture::Drag {
            to: (0, 0),
            duration: Duration::from_millis(ms),
        };
        for (g, hold, timeout) in [
            (Gesture::Tap, 1, 1),
            (Gesture::Tap, 10_000, 11),
            (gap(1), 80, 30),
            (gap(2000), 80, 30),
            (drag(20), 80, 30),
            (drag(30_000), 80, 31),
        ] {
            assert!(request(g, hold, timeout).check().is_ok(), "{g:?} {hold} {timeout}");
        }
        for (g, hold, timeout) in [
            (Gesture::Tap, 0, 30),
            (Gesture::Tap, 10_001, 30),
            (Gesture::Tap, 10_000, 10),
            (Gesture::Tap, 80, 0),
            (gap(0), 80, 30),
            (gap(2001), 80, 30),
            (drag(19), 80, 30),
            (drag(30_001), 80, 60),
            (drag(30_000), 80, 30),
        ] {
            let e = request(g, hold, timeout).check().unwrap_err();
            assert_eq!(
                (e.code.as_ref(), e.status),
                ("invalid_arguments", Status::InvalidRequest)
            );
        }
    }

    #[test]
    fn a_claim_keeps_others_out() {
        let mut r = record();
        assert!(claimable(&r).is_ok());
        r.input = Some(InputClaim {
            by: process::identify(std::process::id() as i32),
            what: "tap".into(),
            started_at: "then".into(),
            until_unix_ms: unix_ms() + 1000,
            ..Default::default()
        });
        let e = claimable(&r).unwrap_err();
        assert_eq!((e.code.as_ref(), e.status), ("input_busy", Status::Conflict));
        let d = e.details.unwrap();
        assert_eq!(d["pid"], std::process::id());
        assert_eq!(
            (d["what"].as_str(), d["started_at"].as_str()),
            (Some("tap"), Some("then"))
        );

        // Whatever the state it is in, a claim is one until it is cleared.
        let c = r.input.clone().unwrap();
        assert!(!stale(&c));
        for gone in [
            InputClaim {
                until_unix_ms: 1,
                ..c.clone()
            },
            InputClaim {
                abandoned: true,
                ..c.clone()
            },
            InputClaim {
                releasing: true,
                ..c.clone()
            },
            InputClaim { by: None, ..c.clone() },
        ] {
            assert!(stale(&gone));
            r.input = Some(gone);
            assert!(claimable(&r).is_err());
        }
    }

    /// A record from before this has neither, and one written by this is read
    /// by it.
    #[test]
    fn records_without_a_claim() {
        let mut v = serde_json::to_value(record()).unwrap();
        let o = v.as_object_mut().unwrap();
        o.remove("input");
        o.remove("input_release");
        let r: Record = serde_json::from_value(v).unwrap();
        assert!(r.input.is_none() && !r.input_release);
    }
}
