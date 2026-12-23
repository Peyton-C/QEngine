//! Input and the stable screen end to end, against the stand-in's screen and
//! event log (support/fake_input.py). The supervisor's half is driven from here
//! through `Releaser`, on the session's own record and monitor.

mod common;

use common::S;
use qengine_core::input::{self, InputClaim, Releaser};
use qengine_core::process::{self, ProcId};
use qengine_core::qmp::Qmp;
use qengine_core::session::{self, Record};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

struct T {
    s: S,
    id: String,
    /// What fake_input.py and this share.
    dir: PathBuf,
    paths: session::Paths,
}

impl T {
    fn new() -> T {
        T::with("", &[])
    }

    /// An instance with changes to its instance.env, `KEY=was` to `KEY=is`.
    fn with(screen: &str, conf: &[(&str, &str)]) -> T {
        let s = S::new();
        s.instance("i");
        T::start(s, screen, conf, &["--ephemeral"])
    }

    fn legacy(screen: &str) -> T {
        let s = S::new();
        s.root.add_fixture("legacy-engine-armhf", "i");
        let ports = [common::free_port(), common::free_port(), common::free_port()];
        let conf = [
            ("SSH_PORT=2242", format!("SSH_PORT={}", ports[0])),
            ("VNC_DISPLAY=42", format!("VNC_DISPLAY={}", ports[1] - 5900)),
            ("ENGINE_VNC_PORT=6042", format!("ENGINE_VNC_PORT={}", ports[2])),
        ];
        let conf: Vec<(&str, &str)> = conf.iter().map(|(a, b)| (*a, b.as_str())).collect();
        T::start(s, screen, &conf, &["--ephemeral"])
    }

    fn start(s: S, screen: &str, conf: &[(&str, &str)], disks: &[&str]) -> T {
        let p = s.root.instance_dir("i").join("instance.env");
        let mut text = std::fs::read_to_string(&p).unwrap();
        for (was, is) in conf {
            assert!(text.contains(was), "{was}");
            text = text.replace(was, is);
        }
        std::fs::write(p, text).unwrap();
        let dir = s.root.path().join("input");
        std::fs::create_dir_all(dir.join("run")).unwrap();
        std::fs::write(dir.join("screen.json"), screen).unwrap();
        let env = s.with(&[
            ("FAKE_INPUT", dir.to_str().unwrap()),
            ("FAKE_GUEST_SSH_OPEN", "1"),
            ("FAKE_QEMU_POWERDOWN", "ignore"),
        ]);
        let (code, v) = s.q_env(&[&["start", "i", "--audio-backend", "none"], disks].concat(), &env);
        assert_eq!(code, 0, "{v}");
        let paths: session::Paths = serde_json::from_value(v["result"]["paths"].clone()).unwrap();
        let t = T {
            id: v["result"]["id"].as_str().unwrap().into(),
            s,
            dir,
            paths,
        };
        // Most of these look at what is left before a supervisor gets to it, or
        // drive its half themselves, so the session's own stands still.
        t.supervisor(libc::SIGSTOP);
        t
    }

    fn supervisor(&self, sig: i32) {
        let p = self.record().supervisor.unwrap();
        // SAFETY: the supervisor of this test's session, which is still up.
        assert_eq!(unsafe { libc::kill(p.pid, sig) }, 0);
    }

    fn record(&self) -> Record {
        session::read_record(&self.paths.dir).unwrap()
    }

    fn patch(&self, f: impl FnOnce(&mut Record)) {
        session::update(&self.paths, f).unwrap();
    }

    fn screen(&self, v: Value) {
        let p = self.dir.join("screen.json");
        std::fs::write(p.with_extension("new"), v.to_string()).unwrap();
        std::fs::rename(p.with_extension("new"), p).unwrap();
    }

    fn fail(&self, on: &str, how: &str, skip: u32, times: u32) {
        let v = json!({ "on": on, "how": how, "skip": skip, "times": times });
        std::fs::write(self.dir.join("fail.json"), v.to_string()).unwrap();
    }

    fn log(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// What of the log is input: "move X Y", "press X Y", "release" in QMP's
    /// values, "down X Y" and "up X Y" in a VNC client's pixels, "refused KIND".
    fn sent(&self) -> Vec<(f64, String)> {
        self.log()
            .iter()
            .filter_map(|l| {
                let t = l["t"].as_f64().unwrap();
                if let Some(kind) = l["refused"].as_str() {
                    return Some((t, format!("refused {kind}")));
                }
                if let Some(down) = l["down"].as_bool() {
                    return Some((t, format!("{} {} {}", if down { "down" } else { "up" }, l["x"], l["y"])));
                }
                let events = l["events"].as_array()?;
                let at: Vec<String> = events
                    .iter()
                    .filter(|e| e["type"] == "abs")
                    .map(|e| e["data"]["value"].to_string())
                    .collect();
                let button = events.iter().find(|e| e["type"] == "btn").map(|e| {
                    assert_eq!(e["data"]["button"], "left");
                    e["data"]["down"] == true
                });
                let word = match button {
                    None => "move",
                    Some(true) => "press",
                    Some(false) => "release",
                };
                Some((t, [&[word.to_string()], &at[..]].concat().join(" ")))
            })
            .collect()
    }

    fn words(&self) -> Vec<String> {
        self.sent()
            .into_iter()
            .map(|(_, w)| w.split(' ').next().unwrap().to_string())
            .collect()
    }

    fn input(&self, args: &[&str]) -> (i32, Value) {
        self.s.q(&[&["input", &self.id], args].concat())
    }

    fn ok(&self, args: &[&str]) -> Value {
        let (code, v) = self.input(args);
        assert_eq!(code, 0, "{args:?}: {v}");
        v["result"].clone()
    }

    /// The error's code and details, after making sure nothing is left held by
    /// somebody nobody knows about.
    fn err(&self, args: &[&str]) -> (String, Value) {
        let (code, v) = self.input(args);
        assert_ne!(code, 0, "{args:?}: {v}");
        (
            v["error"]["code"].as_str().unwrap().into(),
            v["error"]["details"].clone(),
        )
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.spawn_any(&[&["input", &self.id], args].concat())
    }

    fn spawn_any(&self, args: &[&str]) -> Child {
        Command::new(common::qengine())
            .env_clear()
            .envs(self.s.root.base_env())
            .envs(&self.s.env)
            .args(["--json", "--root"])
            .arg(self.s.root.path())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn until(&self, what: &str, mut f: impl FnMut(&T) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !f(self) {
            assert!(
                Instant::now() < end,
                "never {what}: {:?} {:?}",
                self.words(),
                self.record().input
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pressed(&self) {
        self.until("pressed", |t| t.words().iter().any(|w| w == "press" || w == "down"));
    }

    /// The supervisor's rounds from here until dropped.
    fn supervise(&self, events: bool) -> Rounds {
        let end = Arc::new(AtomicBool::new(false));
        let (paths, stop) = (self.paths.clone(), end.clone());
        let thread = std::thread::spawn(move || {
            let mut q = events.then(|| Qmp::connect(&paths.qmp_events, Duration::from_secs(5)).unwrap());
            let mut releaser = Releaser::default();
            while !stop.load(Ordering::Relaxed) {
                if let Ok(r) = session::read_record(&paths.dir) {
                    releaser.tick(&paths, &r, q.as_mut());
                }
                // As the session's own supervisor does.
                while let Some(e) = q.as_mut().and_then(|q| q.next_event(Duration::from_millis(1)).unwrap()) {
                    if e["event"] == "RESUME" {
                        input::on_resume(&paths);
                    }
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        Rounds(end, Some(thread))
    }

    fn qmp(&self, command: &str) {
        let mut q = Qmp::connect(&self.paths.qmp, Duration::from_secs(5)).unwrap();
        q.execute(command, None).unwrap();
    }

    fn free(&self) -> bool {
        self.record().input.is_none()
    }
}

struct Rounds(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

impl Drop for T {
    fn drop(&mut self) {
        // S stops the session, which its supervisor has to record.
        if let Some(p) = session::read_record(&self.paths.dir).ok().and_then(|r| r.supervisor)
            && process::alive(&p)
        {
            // SAFETY: as above, and the same process by its start time.
            unsafe { libc::kill(p.pid, libc::SIGCONT) };
        }
    }
}

impl Drop for Rounds {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        let done = self.1.take().unwrap().join();
        assert!(done.is_ok() || std::thread::panicking());
    }
}

fn finish(c: Child) -> (i32, Value) {
    let o = c.wait_with_output().unwrap();
    let text = String::from_utf8(o.stdout).unwrap();
    (
        o.status.code().unwrap_or(-1),
        serde_json::from_str(&text).unwrap_or(Value::Null),
    )
}

fn signal(c: &Child, sig: i32) {
    // SAFETY: a child this test has not waited for yet.
    assert_eq!(unsafe { libc::kill(c.id() as i32, sig) }, 0);
}

/// Somebody who has just ended.
fn dead() -> ProcId {
    let mut c = Command::new("sleep").arg("60").spawn().unwrap();
    let p = process::identify(c.id() as i32).unwrap();
    c.kill().unwrap();
    c.wait().unwrap();
    p
}

fn gap(a: &(f64, String), b: &(f64, String)) -> f64 {
    b.0 - a.0
}

fn near(ms: f64, low: f64) {
    // Late is only the machine's load; early would be wrong.
    assert!(ms >= low - 3.0 && ms < low + 400.0, "{ms} ms, not {low}");
}

fn value(v: u32, size: u32) -> u32 {
    input::axis(v, size)
}

// ---- gestures ------------------------------------------------------------------

#[test]
fn a_tap_and_what_it_says() {
    let t = T::new();
    let r = t.ok(&["tap", "10", "20"]);
    let sent = t.sent();
    let words: Vec<&str> = sent.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(
        words,
        [
            format!("move {} {}", value(9, 320), value(19, 200)),
            format!("press {} {}", value(10, 320), value(20, 200)),
            "release".into(),
        ]
    );
    near(gap(&sent[0], &sent[1]), 60.0);
    near(gap(&sent[1], &sent[2]), 80.0);
    // One display, so the events name no device.
    assert!(
        t.log()
            .iter()
            .all(|l| l.get("device").is_none() && l.get("head").is_none())
    );
    assert_eq!((r["width"].as_u64(), r["height"].as_u64()), (Some(320), Some(200)));
    assert_eq!(r["size_from"], "frame");
    assert_eq!(r["transport"], "qmp");
    assert_eq!(r["sent"], true);
    // Neither of these is anybody's to say, and neither is made up from sent.
    assert_eq!((&r["accepted"], &r["observed"]), (&Value::Null, &Value::Null));
    assert_eq!(r["accepted_why"], "transport_cannot_say");
    assert_eq!(r["observed_why"], "not_asked");
    assert!(t.free());

    // The corners, whose wake-up move has to stay on the display.
    for (x, y, bx, by) in [(0, 0, 1, 1), (319, 199, 318, 198)] {
        t.ok(&["tap", &x.to_string(), &y.to_string(), "--hold", "1"]);
        let sent = t.sent();
        let last = &sent[sent.len() - 3..];
        assert_eq!(last[0].1, format!("move {} {}", value(bx, 320), value(by, 200)));
        assert_eq!(last[1].1, format!("press {} {}", value(x, 320), value(y, 200)));
    }
}

#[test]
fn double_tap_and_drag() {
    let t = T::new();
    t.ok(&["double-tap", "5", "5", "--hold", "50", "--gap", "120"]);
    let sent = t.sent();
    assert_eq!(t.words(), ["move", "press", "release", "press", "release"]);
    for (i, ms) in [60.0, 50.0, 120.0, 50.0].into_iter().enumerate() {
        near(gap(&sent[i], &sent[i + 1]), ms);
    }

    let r = t.ok(&["drag", "10", "150", "300", "50", "--hold", "30", "--duration", "300"]);
    assert_eq!(r["to"], json!({ "x": 300, "y": 50 }));
    let drag = &t.sent()[5..];
    let words: Vec<&str> = drag.iter().map(|(_, w)| w.split(' ').next().unwrap()).collect();
    assert_eq!(
        (words[0], words[1], *words.last().unwrap()),
        ("move", "press", "release")
    );
    let moves = &drag[2..drag.len() - 1];
    assert!(moves.len() > 5 && moves.len() <= 20, "{} moves", moves.len());
    let at: Vec<(u32, u32)> = moves
        .iter()
        .map(|(_, w)| {
            let n: Vec<&str> = w.split(' ').collect();
            assert_eq!(n[0], "move");
            (n[1].parse().unwrap(), n[2].parse().unwrap())
        })
        .collect();
    assert!(at.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 >= w[1].1), "{at:?}");
    assert_eq!(*at.last().unwrap(), (value(300, 320), value(50, 200)));
    near(gap(&drag[1], &moves[moves.len() - 1]), 330.0);
    near(gap(&moves[moves.len() - 1], &drag[drag.len() - 1]), 50.0);

    // One that goes nowhere has no moves, and still ends.
    t.ok(&["drag", "10", "10", "10", "10", "--duration", "40"]);
    assert_eq!(t.words()[t.words().len() - 3..], ["move", "press", "release"]);
}

#[test]
fn refused_before_anything_is_sent() {
    let t = T::new();
    for args in [
        &["tap", "320", "0"][..],
        &["tap", "0", "200"],
        &["tap", "-1", "0"],
        &["drag", "0", "0", "320", "0"],
    ] {
        let (code, d) = t.err(args);
        assert_eq!(code, "point_outside_display", "{args:?}");
        assert_eq!((d["width"].as_u64(), d["height"].as_u64()), (Some(320), Some(200)));
        assert_eq!((&d["pressed"], &d["released"]), (&json!(false), &json!(true)));
        assert!(t.free());
    }
    for args in [
        &["tap", "0", "0", "--hold", "0"][..],
        &["tap", "0", "0", "--hold", "10001"],
        &["tap", "0", "0", "--hold", "5000", "--timeout", "5"],
        &["double-tap", "0", "0", "--gap", "2001"],
        &["drag", "0", "0", "1", "1", "--duration", "19"],
        &["tap", "0", "0", "--observe", "screen", "--observe-timeout", "0"],
    ] {
        assert_eq!(t.err(args).0, "invalid_arguments", "{args:?}");
    }
    assert_eq!(t.err(&["tap", "0", "0", "--observe", "1,2,3"]).0, "invalid_region");
    assert_eq!(t.err(&["tap", "0", "0", "--observe", "0,0,321,1"]).0, "invalid_region");
    assert_eq!(t.err(&["tap", "0", "0", "--head", "1"]).0, "invalid_head");
    assert_eq!(t.words(), Vec::<String>::new());

    // Three displays: which one has to be said, and goes with the device.
    t.patch(|r| r.launch["display"]["outputs"]["value"] = json!(3));
    let (code, d) = t.err(&["tap", "0", "0"]);
    assert_eq!((code.as_str(), &d["outputs"]), ("display_required", &json!(3)));
    assert_eq!(t.err(&["tap", "0", "0", "--head", "3"]).0, "invalid_head");
    t.ok(&["tap", "0", "0", "--head", "2"]);
    let events: Vec<Value> = t.log().into_iter().filter(|l| l["events"].is_array()).collect();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e["device"] == "qengine-gpu" && e["head"] == 2));
}

/// QEMU's own picture for a display that is off is no place to scale a touch to.
#[test]
fn a_display_that_is_off() {
    let t = T::new();
    t.screen(json!({ "width": 640, "height": 480 }));
    let (code, d) = t.err(&["tap", "10", "10"]);
    assert_eq!(
        (code.as_str(), &d["pressed"]),
        ("display_inactive", &json!(false)),
        "{d}"
    );
    assert!(t.sent().is_empty() && t.free());
    // A display that is meant to be that size is on.
    t.patch(|r| r.launch["display"]["screen"]["value"] = json!("640x480"));
    t.ok(&["tap", "10", "10"]);
}

/// sdl-gl has no frames, and takes input all the same.
#[test]
fn without_frames() {
    let t = T::new();
    t.patch(|r| {
        r.launch["display"]["mode"] = json!("sdl-gl");
        r.launch["display"]["needs_gl"] = json!(true);
    });
    let r = t.ok(&["tap", "1279", "799"]);
    assert_eq!((&r["size_from"], &r["width"]), (&json!("launch"), &json!(1280)));
    assert_eq!(
        t.sent()[1].1,
        format!("press {} {}", value(1279, 1280), value(799, 800))
    );
    assert!(t.log().iter().all(|l| l.get("frame").is_none()));
    assert_eq!(t.err(&["tap", "1280", "0"]).0, "point_outside_display");
    assert_eq!(t.err(&["tap", "0", "0", "--observe", "screen"]).0, "no_frames");
    let (code, v) = t.s.q(&["wait", &t.id, "--until", "screen-stable"]);
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("no_frames")));
}

// ---- release on every way out ----------------------------------------------------

#[test]
fn an_error_releases() {
    let t = T::new();
    // The press's own answer is an error, and it may have been taken.
    t.fail("press", "error", 0, 1);
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!(code, "qmp_error");
    assert_eq!((&d["pressed"], &d["released"]), (&json!(true), &json!(true)), "{d}");
    assert_eq!(t.words(), ["move", "refused", "release"]);
    assert!(t.free());

    // In the middle of a drag.
    t.fail("move", "error", 3, 1);
    let (code, d) = t.err(&["drag", "5", "5", "300", "5"]);
    assert_eq!((code.as_str(), &d["released"]), ("qmp_error", &json!(true)));
    assert_eq!(t.words().last().unwrap(), "release");
    assert!(t.free());

    // Before the press there is nothing to release.
    let before = t.words().len();
    t.fail("move", "error", 0, 1);
    let (_, d) = t.err(&["tap", "5", "5"]);
    assert_eq!((&d["pressed"], &d["released"]), (&json!(false), &json!(true)));
    assert_eq!(t.words().len(), before + 1);

    // The first release fails and the second does not.
    t.fail("release", "error", 0, 1);
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!((code.as_str(), &d["released"]), ("qmp_error", &json!(true)));
    assert!(t.free());
}

/// A press that is never answered: the connection is of no more use, and the
/// release goes over a new one.
#[test]
fn a_silent_monitor_releases_over_a_new_connection() {
    let t = T::new();
    t.fail("press", "silent", 0, 1);
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!((code.as_str(), &d["released"]), ("qmp_timeout", &json!(true)), "{d}");
    assert_eq!(t.words(), ["move", "press", "release"]);
    assert!(t.free());
}

/// Time that runs out with the finger down, on a monitor that is slow.
#[test]
fn a_timeout_releases() {
    let t = T::new();
    t.fail("move", "slow", 3, 1);
    let (code, d) = t.err(&["drag", "5", "5", "300", "5", "--duration", "800", "--timeout", "2"]);
    assert!(["input_timeout", "qmp_timeout"].contains(&code.as_str()), "{code}");
    assert_eq!((&d["pressed"], &d["released"]), (&json!(true), &json!(true)), "{d}");
    let words = t.words();
    assert_eq!(words.iter().filter(|w| *w == "press").count(), 1);
    assert_eq!(words.last().unwrap(), "release");
    assert!(t.free());
}

/// Nothing the client does releases it, so the supervisor does.
#[test]
fn a_release_that_fails_is_the_supervisors() {
    let t = T::new();
    t.fail("release", "error", 0, 3);
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!(code, "qmp_error");
    assert_eq!(
        (&d["released"], &d["release_by"]),
        (&json!(false), &json!("supervisor"))
    );
    let c = t.record().input.unwrap();
    assert!(c.abandoned && !c.releasing);
    let rounds = t.supervise(false);
    // Its first try takes the last failure, and the next comes a second later.
    t.until("released", |t| t.words().last().unwrap() == "release");
    assert!(t.record().input.unwrap().releasing);
    t.until("cleared", T::free);
    let settle = unix_ms() as f64 - t.sent().last().unwrap().0;
    assert!(settle >= 490.0, "cleared {settle} ms after the release");
    drop(rounds);
    assert!(t.record().events.iter().any(|e| e.what.contains("released")));
}

#[test]
fn signals_release() {
    let t = T::new();
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        std::fs::remove_file(t.dir.join("log")).ok();
        let c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
        t.pressed();
        let at = Instant::now();
        signal(&c, sig);
        let (code, v) = finish(c);
        assert!(at.elapsed() < Duration::from_secs(2));
        assert_eq!((code, v["error"]["code"].as_str()), (8, Some("input_cancelled")), "{v}");
        assert_eq!(v["error"]["details"]["released"], true);
        assert_eq!(t.words(), ["move", "press", "release"]);
        assert!(t.free());
    }
}

#[test]
fn a_stop_request_releases() {
    let t = T::new();
    let c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
    t.pressed();
    t.patch(|r| r.stop_requested_at = Some("now".into()));
    let (code, v) = finish(c);
    assert_eq!((code, v["error"]["code"].as_str()), (8, Some("input_cancelled")), "{v}");
    assert_eq!(t.words(), ["move", "press", "release"]);
    assert!(t.free());
    assert_eq!(t.err(&["tap", "5", "5"]).0, "session_not_running");
}

/// Not even a handler runs on SIGKILL.
#[test]
fn a_killed_client_is_released_by_the_supervisor() {
    let t = T::new();
    let rounds = t.supervise(true);
    let mut c = t.spawn(&["drag", "5", "5", "300", "150", "--duration", "8000"]);
    t.until("moving", |t| t.words().len() > 12);
    c.kill().unwrap();
    c.wait().unwrap();
    t.until("cleared", T::free);
    drop(rounds);
    let words = t.words();
    assert_eq!(words[..2], ["move", "press"]);
    assert!(words[2..words.len() - 1].iter().all(|w| w == "move"));
    assert_eq!(words.last().unwrap(), "release");
    let since = unix_ms() as f64 - t.sent().last().unwrap().0;
    assert!(since >= 490.0, "cleared {since} ms after the release");
    // The next one has the session to itself.
    t.ok(&["tap", "6", "6"]);
}

/// One that is stopped still has the clients' monitor, so its release goes over
/// the other. When it goes on it sees that its time is over.
#[test]
fn a_stopped_client_past_its_time() {
    let t = T::new();
    let c = t.spawn(&["drag", "5", "5", "300", "150", "--duration", "600"]);
    t.pressed();
    signal(&c, libc::SIGSTOP);
    let until = t.record().input.unwrap().until_unix_ms;
    let rounds = t.supervise(true);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!t.words().contains(&"release".into()), "released before its time");
    t.until("cleared", T::free);
    assert!(unix_ms() > until);
    drop(rounds);
    let held = t.words().len();
    signal(&c, libc::SIGCONT);
    let (_, v) = finish(c);
    assert_eq!(v["error"]["code"], "input_timeout", "{v}");
    // One more release does no harm. A press or a move would.
    assert!(t.words()[held..].iter().all(|w| w == "release"), "{:?}", t.words());
}

// ---- pauses ------------------------------------------------------------------------

#[test]
fn a_paused_guest() {
    let t = T::new();
    t.qmp("stop");
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!((code.as_str(), &d["pressed"]), ("guest_paused", &json!(false)));
    assert_eq!(t.words(), Vec::<String>::new());
    assert!(t.free());
    t.qmp("cont");

    // Paused between the press and its release, which QEMU then refuses until
    // the guest goes on.
    t.fail("release", "pause", 0, 1);
    let (code, d) = t.err(&["tap", "5", "5"]);
    assert_eq!(code, "guest_paused");
    assert_eq!(
        (&d["released"], &d["release_by"]),
        (&json!(false), &json!("supervisor"))
    );
    let rounds = t.supervise(true);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!t.free(), "a claim is not dropped with a finger down");
    t.qmp("cont");
    t.until("cleared", T::free);
    drop(rounds);
    assert_eq!(t.words().last().unwrap(), "release");
}

#[test]
fn a_resume_gives_the_time_back() {
    let t = T::new();
    let c = InputClaim {
        id: "x".into(),
        by: process::identify(std::process::id() as i32),
        transport: "surface".into(),
        length_ms: 2000,
        until_unix_ms: unix_ms() - 10,
        ..Default::default()
    };
    t.patch(|r| r.input = Some(c));
    input::on_resume(&t.paths);
    let until = t.record().input.unwrap().until_unix_ms;
    assert!((unix_ms() + 4500..=unix_ms() + 5000).contains(&until));
    // One that has longer keeps it.
    t.patch(|r| r.input.as_mut().unwrap().until_unix_ms += 60_000);
    input::on_resume(&t.paths);
    assert_eq!(t.record().input.unwrap().until_unix_ms, until + 60_000);
}

/// A surface's claim ends by the clock, but not while the guest and the shim in
/// it stand still.
#[test]
fn a_surface_claim_waits_for_the_guest() {
    let t = T::new();
    t.qmp("stop");
    t.patch(|r| {
        r.input = Some(InputClaim {
            id: "x".into(),
            by: Some(dead()),
            transport: "surface".into(),
            until_unix_ms: unix_ms() + 300,
            ..Default::default()
        });
    });
    let rounds = t.supervise(true);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!t.free());
    t.qmp("cont");
    t.until("cleared", T::free);
    drop(rounds);
    assert_eq!(t.words(), Vec::<String>::new());
}

// ---- ownership ---------------------------------------------------------------------

#[test]
fn one_at_a_time() {
    let t = T::new();
    let c = t.spawn(&["tap", "5", "5", "--hold", "2500"]);
    t.pressed();
    let (code, d) = t.err(&["tap", "6", "6"]);
    assert_eq!(code, "input_busy");
    assert_eq!((&d["pid"], &d["what"]), (&json!(c.id()), &json!("tap")));
    assert!(d["started_at"].is_string());
    let e = input::claimable(&t.record()).unwrap_err();
    assert_eq!(e.code, "input_busy");
    assert_eq!(finish(c).0, 0);
    assert!(input::claimable(&t.record()).is_ok());
    assert_eq!(t.words(), ["move", "press", "release"]);
}

/// Somebody killed, one that gave up and one past its time are waited for while
/// the supervisor sees to them, and are in the way when nobody does.
#[test]
fn stale_claims() {
    let t = T::new();
    let me = process::identify(std::process::id() as i32);
    let claim = InputClaim {
        id: "x".into(),
        by: me,
        what: "drag".into(),
        transport: "qmp".into(),
        until_unix_ms: unix_ms() + 60_000,
        ..Default::default()
    };
    let gone = [
        InputClaim {
            by: Some(dead()),
            ..claim.clone()
        },
        InputClaim {
            abandoned: true,
            ..claim.clone()
        },
        InputClaim {
            until_unix_ms: unix_ms() - 1,
            ..claim.clone()
        },
    ];
    t.patch(|r| r.input = Some(gone[0].clone()));
    let at = Instant::now();
    assert_eq!(t.err(&["tap", "5", "5", "--timeout", "1"]).0, "input_busy");
    assert!(at.elapsed() >= Duration::from_secs(1), "it was not waited for");
    t.patch(|r| r.input = Some(claim));
    let at = Instant::now();
    assert_eq!(t.err(&["tap", "5", "5", "--timeout", "4"]).0, "input_busy");
    assert!(at.elapsed() < Duration::from_secs(3), "a live owner is not waited for");
    assert_eq!(t.words(), Vec::<String>::new());

    let _rounds = t.supervise(true);
    for (n, c) in gone.into_iter().enumerate() {
        t.patch(|r| {
            r.input = Some(InputClaim {
                id: format!("x{n}"),
                ..c
            })
        });
        t.ok(&["tap", "5", "5"]);
        let w = t.words();
        assert_eq!(w[w.len() - 4..], ["release", "move", "press", "release"]);
    }
}

/// The supervisor's copy of the record names a claim that has since ended.
#[test]
fn a_stale_look_leaves_the_next_owner_alone() {
    let t = T::new();
    let claim = |id: &str, by| InputClaim {
        id: id.into(),
        by,
        transport: "qmp".into(),
        until_unix_ms: unix_ms() + 60_000,
        ..Default::default()
    };
    t.patch(|r| r.input = Some(claim("old", Some(dead()))));
    let old = t.record();
    let next = claim("next", process::identify(std::process::id() as i32));
    t.patch(|r| r.input = Some(next.clone()));
    let mut releaser = Releaser::default();
    for _ in 0..3 {
        releaser.tick(&t.paths, &old, None);
    }
    assert_eq!(t.record().input, Some(next));
    assert_eq!(t.words(), Vec::<String>::new());
}

#[test]
fn sessions_that_take_no_input() {
    let t = T::new();
    t.patch(|r| r.input_release = false);
    assert_eq!(t.err(&["tap", "5", "5"]).0, "input_unsupervised");
    let real = t.record().supervisor;
    let gone = dead();
    t.patch(|r| {
        r.input_release = true;
        r.supervisor = Some(gone);
    });
    let code = t.err(&["tap", "5", "5"]).0;
    t.patch(|r| r.supervisor = real);
    assert_eq!(code, "session_unsupervised");
    // A snapshot under way and a claim keep each other out.
    t.patch(|r| {
        r.operation = Some(
            serde_json::from_value(json!({
                "kind": "snapshot_create", "phase": "saving", "name": "n", "tag": "g", "started_at": "now",
                "by": { "pid": 1, "start": "x" },
            }))
            .unwrap(),
        );
    });
    let code = t.err(&["tap", "5", "5"]).0;
    t.patch(|r| r.operation = None);
    assert_eq!(code, "session_busy");
    assert_eq!(t.words(), Vec::<String>::new());
}

// ---- observing ---------------------------------------------------------------------

#[test]
fn observed_true_false_and_unknown() {
    let page = json!([[100, 50, 40, 20, [255, 255, 255]]]);
    let t = T::with(&json!({ "touched": page }).to_string(), &[]);
    // A part of the screen where nothing happens, first: the page stays.
    let (code, d) = t.err(&["tap", "5", "5", "--observe", "0,0,50,50", "--observe-timeout", "1"]);
    assert_eq!(code, "not_observed");
    assert_eq!(
        (&d["sent"], &d["accepted"], &d["observed"]),
        (&json!(true), &Value::Null, &json!(false))
    );
    assert_eq!(d["observation"]["changed"], Value::Null);
    assert!(d["observation"]["baseline_ms"].as_u64().unwrap() >= 1150, "{d}");
    assert!(t.free());

    let t = T::with(&json!({ "touched": page }).to_string(), &[]);
    let r = t.ok(&["tap", "5", "5", "--observe", "screen"]);
    assert_eq!((&r["observed"], &r["accepted"]), (&json!(true), &Value::Null));
    let o = &r["observation"];
    assert_eq!(o["changed"], json!({ "x": 100, "y": 50, "width": 40, "height": 20 }));
    assert_eq!(o["changed_pixels"], 800);
    assert!(o["after_ms"].is_u64());
    // The last frame of the baseline is from after the wake-up move.
    let log = t.log();
    let place = |f: &dyn Fn(&Value) -> bool| log.iter().position(f).unwrap();
    let first_move = place(&|l| l["events"].is_array());
    let frames = |from: usize, to: usize| log[from..to].iter().filter(|l| l["frame"] == true).count();
    let press = place(&|l| l["events"].as_array().is_some_and(|e| e.len() == 3));
    assert_eq!((frames(0, first_move), frames(first_move, press)), (4, 1));

    // A frame that comes long after the time that was given is no answer.
    let t = T::with(&json!({ "touched": page, "late": 2.6 }).to_string(), &[]);
    let r = t.ok(&["tap", "5", "5", "--observe", "screen", "--observe-timeout", "1"]);
    assert_eq!((&r["observed"], &r["observed_why"]), (&Value::Null, &json!("no_frame")));

    // Something that moves by itself proves nothing, wherever it stands. Not at a
    // rate that the baseline's looks, 300 ms apart, could keep in step with.
    t.screen(json!({ "blink": [0, 0, 5, 5, [255, 0, 0]], "blink_ms": 230 }));
    let r = t.ok(&["tap", "5", "5", "--observe", "0,0,50,50"]);
    assert_eq!(
        (&r["observed"], &r["observed_why"]),
        (&Value::Null, &json!("changing_before"))
    );
    assert_eq!(r["observation"]["changed_pixels"], 25);
}

// ---- Legacy Engine -------------------------------------------------------------------

#[test]
fn legacy_engine_over_one_connection() {
    let t = T::legacy(&json!({ "touched": [[100, 50, 40, 20, [255, 255, 255]]] }).to_string());
    let r = t.ok(&["tap", "10", "20", "--observe", "screen"]);
    assert_eq!((&r["transport"], &r["observed"]), (&json!("engine_vnc"), &json!(true)));
    assert_eq!((&r["sent"], &r["accepted"]), (&json!(true), &Value::Null));
    let sent = t.sent();
    let words: Vec<&str> = sent.iter().map(|(_, w)| w.as_str()).collect();
    assert_eq!(words, ["down 10 20", "up 10 20"]);
    near(gap(&sent[0], &sent[1]), 80.0);
    let log = t.log();
    assert_eq!(log.iter().filter(|l| l["open"] == true).count(), 1, "one connection");
    assert!(log.iter().all(|l| l["how"] == "rfb"), "nothing goes to QEMU's tablet");
    // A whole frame comes before the first event, and one after the last shows
    // that all of it was read.
    let at = |f: &dyn Fn(&Value) -> bool| log.iter().position(f).unwrap();
    assert!(at(&|l| l["frame"] == true) < at(&|l| l["down"] == true));
    let up = at(&|l| l["down"] == false);
    assert!(log[up..].iter().any(|l| l["frame"] == true));
    assert!(t.free());

    t.ok(&["drag", "10", "20", "100", "20", "--duration", "100"]);
    let sent: Vec<String> = t.sent()[2..].iter().map(|(_, w)| w.clone()).collect();
    assert_eq!(sent[0], "down 10 20");
    assert_eq!(sent[sent.len() - 2..], ["down 100 20", "up 100 20"]);
    assert_eq!(t.err(&["tap", "0", "0", "--head", "1"]).0, "head_unsupported");
    assert_eq!(t.err(&["tap", "320", "0"]).0, "point_outside_display");
    assert_eq!(t.err(&["control", "play", "press"]).0, "no_control_surface");
    t.qmp("stop");
    assert_eq!(t.err(&["tap", "0", "0"]).0, "guest_paused");
    t.qmp("cont");
}

#[test]
fn legacy_engine_lets_go() {
    let t = T::legacy("");
    let c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
    t.pressed();
    signal(&c, libc::SIGINT);
    let (_, v) = finish(c);
    assert_eq!(v["error"]["details"]["released"], true, "{v}");
    assert_eq!(t.words(), ["down", "up"]);

    // The bridge sees a killed client's connection close. The claim outlives
    // that by two seconds.
    let rounds = t.supervise(true);
    let mut c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
    t.until("pressed", |t| t.words().len() == 3);
    c.kill().unwrap();
    c.wait().unwrap();
    let at = Instant::now();
    t.until("cleared", T::free);
    assert!(at.elapsed() >= Duration::from_secs(2));
    drop(rounds);
    assert!(t.log().iter().any(|l| l["let_go"] == true));
    assert!(t.log().iter().all(|l| l["how"] == "rfb"));
}

/// One that hangs with the finger down. The bridge lets go when the connection
/// closes, which QEngine does not see and leaves to the supervisor to sit out.
#[test]
fn legacy_engine_hangs() {
    let t = T::legacy("");
    let c = t.spawn(&["tap", "5", "5", "--hold", "1500", "--timeout", "3"]);
    t.pressed();
    t.screen(json!({ "hang": true }));
    let (code, v) = finish(c);
    assert_ne!(code, 0);
    let d = &v["error"]["details"];
    assert_eq!((&d["pressed"], &d["released"]), (&json!(true), &json!(false)), "{v}");
    assert_eq!(d["release_by"], "supervisor");
    assert!(t.record().input.unwrap().abandoned);
    let rounds = t.supervise(true);
    t.until("cleared", T::free);
    drop(rounds);
    assert_eq!(t.words(), ["down", "up"]);
}

/// Its first frame brings the cursor, without which it does not survive a
/// client that leaves, so neither time nor Ctrl-C ends the connection first.
#[test]
fn legacy_engine_is_not_left_early() {
    let t = T::legacy(&json!({ "hang": true }).to_string());
    let count = |t: &T, key: &str| t.log().iter().filter(|l| l[key] == true).count();
    for (n, args) in [
        &["input", &t.id, "tap", "5", "5", "--timeout", "1"][..],
        &["wait", &t.id, "--until", "screen-stable", "--timeout", "3"],
    ]
    .iter()
    .enumerate()
    {
        t.screen(json!({ "hang": true }));
        let c = t.spawn_any(args);
        t.until("asked", |t| count(t, "frame") > 0 && count(t, "open") == n + 1);
        std::thread::sleep(Duration::from_millis(if n == 0 { 1500 } else { 300 }));
        signal(&c, libc::SIGINT);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(count(&t, "close"), n, "left before its frame");
        t.screen(json!({}));
        let (code, v) = finish(c);
        assert_eq!(code, 8, "{v}");
        assert_eq!(t.words(), Vec::<String>::new());
        t.until("closed", |t| count(t, "close") == n + 1);
    }
}

/// egl-vnc: touch over QMP and frames from QEMU's VNC server.
#[test]
fn egl_vnc() {
    let t = T::legacy(&json!({ "touched": [[100, 50, 40, 20, [255, 255, 255]]] }).to_string());
    t.patch(|r| {
        r.endpoints["vnc"] = r.endpoints["engine_vnc"].take();
        r.launch["display"]["mode"] = json!("egl-vnc");
        r.launch["display"]["needs_gl"] = json!(true);
    });
    let r = t.ok(&["tap", "10", "20", "--observe", "screen"]);
    assert_eq!((&r["transport"], &r["observed"]), (&json!("qmp"), &json!(true)));
    assert_eq!(t.words(), ["move", "press", "release"]);
    let (code, r) = t.stable(&["--period", "300ms"]);
    assert_eq!((code.as_str(), &r["source"]), ("ok", &json!("rfb")), "{r}");
}

// ---- the panel -----------------------------------------------------------------------

/// A shim at the end of its fifo. `answer` gives what it writes to the ack
/// file for a line's token, None for no ack file at all.
struct Shim {
    lines: Arc<std::sync::Mutex<Vec<String>>>,
    fifo: PathBuf,
    end: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Shim {
    fn new(t: &T, name: &str, answer: Option<fn(&str) -> String>) -> Shim {
        use std::io::{BufRead, Write};
        let fifo = t.dir.join("run").join(format!("{name}.fifo"));
        make_fifo(&fifo);
        let ack = fifo.with_extension("fifo.ack");
        if answer.is_some() {
            std::fs::write(&ack, "").unwrap();
        } else {
            std::fs::remove_file(&ack).ok();
        }
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let end = Arc::new(AtomicBool::new(false));
        let (out, stop) = (lines.clone(), end.clone());
        // For writing too, so that no reader but this one ends it.
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&fifo).unwrap();
        let thread = std::thread::spawn(move || {
            for l in std::io::BufReader::new(f).lines().map_while(Result::ok) {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if let (Some(answer), Some(rest)) = (answer, l.strip_prefix('@')) {
                    let token = rest.split(' ').next().unwrap();
                    let mut f = std::fs::OpenOptions::new().append(true).open(&ack).unwrap();
                    f.write_all(answer(token).as_bytes()).unwrap();
                }
                out.lock().unwrap().push(l);
            }
        });
        Shim {
            lines,
            fifo,
            end,
            thread: Some(thread),
        }
    }

    fn last(&self) -> String {
        self.lines.lock().unwrap().last().cloned().unwrap_or_default()
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        self.end.store(true, Ordering::Relaxed);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&self.fifo)
            .and_then(|mut f| std::io::Write::write_all(&mut f, b"\n"))
            .unwrap();
        self.thread.take().unwrap().join().unwrap();
        std::fs::remove_file(&self.fifo).unwrap();
    }
}

fn make_fifo(p: &std::path::Path) {
    let c = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
    // SAFETY: a path that ends in a NUL.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
}

/// A session of a product with a panel, with access to its guest.
fn panel(product: &str, device: &str) -> T {
    let t = T::new();
    assert_eq!(t.err(&["control", "play-left", "press"]).0, "access_not_prepared");
    let (code, v) = t.s.q(&["access", "prepare", &t.id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    t.patch(|r| {
        r.summary["product"] = json!(product);
        r.summary["device"] = json!(device);
    });
    t
}

#[test]
fn controls_and_their_answers() {
    let t = panel("ACVA3", "mpc");
    let r = t.ok(&["controls"]);
    assert_eq!((&r["product"], &r["surface"]), (&json!("ACVA3"), &json!("mpcsurface")));
    let all = r["controls"].as_array().unwrap();
    let main = all.iter().find(|c| c["name"] == "main").unwrap();
    assert_eq!(
        main,
        &json!({ "name": "main", "action": "press", "checked": ["3.10.0"] })
    );
    assert!(all.iter().any(|c| c["name"] == "q1" && c["checked"].is_null()));

    // No shim there, and a fifo nobody reads.
    let (code, d) = t.err(&["control", "main", "press"]);
    assert_eq!((code.as_str(), &d["pressed"]), ("no_control_surface", &json!(false)));
    assert!(t.free());
    let fifo = t.dir.join("run/mpcsurface.fifo");
    make_fifo(&fifo);
    let (code, d) = t.err(&["control", "main", "press"]);
    assert_eq!((code.as_str(), &d["sent"]), ("surface_not_listening", &json!(false)));
    assert!(t.free());
    // One that died leaves its answer file too, which nothing will be put in.
    let ack = t.dir.join("run/mpcsurface.fifo.ack");
    std::fs::write(&ack, "").unwrap();
    let at = Instant::now();
    let (code, d) = t.err(&["control", "main", "press", "--hold", "8000"]);
    assert_eq!((code.as_str(), &d["sent"]), ("surface_not_listening", &json!(false)));
    assert!(at.elapsed() < Duration::from_secs(7), "waited for an answer");
    assert!(t.free());
    std::fs::remove_file(ack).unwrap();
    std::fs::remove_file(fifo).unwrap();

    let shim = Shim::new(&t, "mpcsurface", Some(|token| format!("{token} ok\n")));
    let r = t.ok(&["control", "main", "press", "--hold", "200"]);
    let line = shim.last();
    let (token, rest) = line.split_once(' ').unwrap();
    assert!(token.starts_with('@') && token.len() > 5);
    assert_eq!(rest, "button main 200");
    assert_eq!(
        (&r["sent"], &r["accepted"], &r["observed"]),
        (&json!(true), &json!(true), &Value::Null)
    );
    assert_eq!(
        (&r["checked"], &r["line"]),
        (&json!(["3.10.0"]), &json!("button main 200"))
    );
    assert!(t.free());
    t.ok(&["control", "dial", "turn", "-3"]);
    assert!(shim.last().ends_with(" turn dial -3"));

    // Raw ones, and the note that stops this panel.
    let sent = shim.lines.lock().unwrap().len();
    assert_eq!(t.err(&["midi", "press", "0", "88"]).0, "panel_would_stop");
    assert_eq!(t.err(&["midi", "press", "16", "8"]).0, "invalid_arguments");
    assert_eq!(t.err(&["midi", "sysex", "F0", "90", "F7"]).0, "invalid_sysex");
    assert_eq!(t.err(&["control", "main", "turn", "1"]).0, "unsupported_action");
    assert_eq!(t.err(&["control", "eject", "press"]).0, "unknown_control");
    assert_eq!(
        t.err(&["control", "main", "press", "--hold", "10001"]).0,
        "invalid_arguments"
    );
    assert_eq!(shim.lines.lock().unwrap().len(), sent);
    let r = t.ok(&["midi", "press", "0", "88", "--allow-panel-stop"]);
    assert_eq!((&r["raw"], r["warnings"].as_array().unwrap().len()), (&json!(true), 1));
    t.ok(&["midi", "sysex", "F0 7E 7F F7"]);
    assert!(shim.last().ends_with(" sysex F0 7E 7F F7"));
    drop(shim);

    // It knew nothing to do with it.
    let shim = Shim::new(&t, "mpcsurface", Some(|token| format!("{token} error no port open\n")));
    let (code, d) = t.err(&["control", "main", "press"]);
    assert_eq!(code, "control_refused");
    assert_eq!(
        (&d["sent"], &d["accepted"], &d["reason"]),
        (&json!(true), &json!(false), &json!("no port open"))
    );
    assert!(t.free());
    assert_eq!(d["released"], Value::Null);
    drop(shim);
    // It pressed and could not let go.
    let shim = Shim::new(
        &t,
        "mpcsurface",
        Some(|token| format!("{token} error the release was not taken, so it may still be down\n")),
    );
    let (code, d) = t.err(&["midi", "press", "0", "88", "--allow-panel-stop"]);
    assert_eq!((code.as_str(), &d["released"]), ("control_refused", &json!(false)));
    assert_eq!(d["warnings"].as_array().unwrap().len(), 1);
    drop(shim);

    // An old shim that has no way to say: the line goes without a token, and
    // the claim lasts as long as the press.
    let shim = Shim::new(&t, "mpcsurface", None);
    let rounds = t.supervise(true);
    let at = Instant::now();
    let r = t.ok(&["control", "main", "press", "--hold", "700"]);
    assert_eq!(shim.last(), "button main 700");
    assert_eq!((&r["sent"], &r["accepted"]), (&json!(true), &Value::Null));
    assert_eq!(r["accepted_why"], "shim_cannot_say");
    assert!(at.elapsed() >= Duration::from_millis(1200));
    // The supervisor's doing, and not at the end of the client's patience.
    assert!(at.elapsed() < Duration::from_millis(4000));
    assert!(t.free());
    drop(rounds);
    // A paused guest's shim takes nothing.
    t.qmp("stop");
    assert_eq!(t.err(&["control", "main", "press"]).0, "guest_paused");
    t.qmp("cont");
    drop(shim);
}

/// A shim that cannot say times its press by the guest's clock, which stands
/// still with the guest, so the claim goes on for as long.
#[test]
fn a_pause_during_a_press_theshim_times() {
    let t = panel("ACVA3", "mpc");
    let shim = Shim::new(&t, "mpcsurface", None);
    let rounds = t.supervise(true);
    let c = t.spawn(&["control", "main", "press", "--hold", "3000"]);
    t.until("sent", |t| {
        t.record().input.is_some_and(|c| c.until_unix_ms < unix_ms() + 7000) && !shim.last().is_empty()
    });
    t.qmp("stop");
    std::thread::sleep(Duration::from_millis(2500));
    t.qmp("cont");
    assert_eq!(finish(c).0, 0);
    let left = t.record().input.expect("the claim stays").until_unix_ms;
    t.until("cleared", T::free);
    assert!(unix_ms() > left);
    drop(rounds);
}

/// A pause between two looks is seen by the RESUME that waits to be read, and
/// one that may have been missed counts as one.
#[test]
fn a_pause_nobody_acted_on_yet() {
    let t = T::new();
    let claim = || {
        t.patch(|r| {
            r.input = Some(InputClaim {
                id: "x".into(),
                by: process::identify(std::process::id() as i32),
                transport: "surface".into(),
                length_ms: 1000,
                until_unix_ms: unix_ms() - 1,
                ..Default::default()
            });
        });
    };
    let left = || t.record().input.map(|c| c.until_unix_ms.saturating_sub(unix_ms()));
    let mut q = Qmp::connect(&t.paths.qmp_events, Duration::from_secs(5)).unwrap();
    let mut releaser = Releaser::default();
    claim();
    t.qmp("stop");
    t.qmp("cont");
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert!(left().unwrap() > 3000);
    while q.next_event(Duration::from_millis(50)).unwrap().is_some() {}

    // Once it has got its time it gets no more, however it got it.
    claim();
    t.qmp("stop");
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert_eq!(left(), Some(0));
    t.qmp("cont");
    while q.next_event(Duration::from_millis(50)).unwrap().is_some() {}
    input::on_resume(&t.paths);
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    t.patch(|r| r.input.as_mut().unwrap().until_unix_ms = unix_ms() - 1);
    std::thread::sleep(Duration::from_millis(1100));
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert!(t.free());

    claim();
    releaser.tick(&t.paths, &t.record(), None);
    assert_eq!(left(), Some(0));
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert!(left().unwrap() > 3000);

    // The same when the connection is back before the claim is over.
    t.patch(|r| r.input.as_mut().unwrap().until_unix_ms = unix_ms() + 2000);
    releaser.tick(&t.paths, &t.record(), None);
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert!(left().unwrap() > 3000);

    claim();
    releaser.tick(&t.paths, &t.record(), Some(&mut q));
    assert!(t.free());
}

/// A full disk, or anything else that keeps the record from being written.
#[test]
fn a_record_that_cannot_be_written_holds_no_release_up() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new();
    let mut c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
    t.pressed();
    c.kill().unwrap();
    c.wait().unwrap();
    let mode = |m| std::fs::set_permissions(&t.paths.dir, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    // Root writes regardless, as in a container.
    let rounds = t.supervise(true);
    t.until("released", |t| t.words().last().unwrap() == "release");
    std::thread::sleep(Duration::from_millis(1000));
    mode(0o700);
    t.until("cleared", T::free);
    assert_eq!(t.words(), ["move", "press", "release"]);
    drop(rounds);
}

/// Nothing but a whole line with this one's token is an answer.
#[test]
fn answers_that_are_none() {
    let t = panel("AC50", "mpc-sample");
    let kinds: [fn(&str) -> String; 3] = [
        |_| String::new(),
        |token| format!("{token} ok"),
        |_| "abcdefghij ok\nabcdefghij error x\n".into(),
    ];
    for answer in kinds {
        let shim = Shim::new(&t, "mpcsurface", Some(answer));
        let r = t.ok(&["control", "play", "press"]);
        assert_eq!((&r["sent"], &r["accepted"]), (&json!(true), &Value::Null));
        assert_eq!(r["accepted_why"], "no_answer");
        // What holds the shim up may hold the press too, so the claim stays
        // until the supervisor finds it over.
        let c = t.record().input.expect("the claim stays");
        assert!(c.until_unix_ms <= unix_ms() + 3100);
        let rounds = t.supervise(true);
        t.until("cleared", T::free);
        assert!(unix_ms() > c.until_unix_ms);
        drop(rounds);
        drop(shim);
    }
}

#[test]
fn a_control_that_is_seen() {
    let t = panel("JP24", "engine");
    let shim = Shim::new(&t, "midisurface", Some(|token| format!("{token} ok\n")));
    let (code, d) = t.err(&[
        "control",
        "play-left",
        "press",
        "--observe",
        "screen",
        "--observe-timeout",
        "1",
    ]);
    // Taken by the shim, which says nothing of what the application did.
    assert_eq!(code, "not_observed");
    assert_eq!((&d["accepted"], &d["observed"]), (&json!(true), &json!(false)));
    assert!(shim.last().ends_with(" play left"));
    assert_eq!(
        t.err(&["control", "play-left", "press", "--hold", "80"]).0,
        "unsupported_action"
    );
    drop(shim);

    // A page that opens by itself between the first frames and the line is not
    // what the control did.
    let shim = Shim::new(&t, "midisurface", Some(|token| format!("{token} ok\n")));
    t.screen(json!({ "slow_ssh": 3.5 }));
    let c = t.spawn(&["control", "cue-left", "press", "--observe", "screen"]);
    t.until("looked", |t| {
        t.log().iter().filter(|l| l["frame"] == true).count() >= 10
    });
    // Past the first frames, which take 1.2 s.
    std::thread::sleep(Duration::from_millis(1700));
    assert_eq!(shim.last(), "", "sent before its last frame");
    t.screen(json!({ "boxes": [[0, 0, 9, 9, [255, 0, 0]]] }));
    let (code, v) = finish(c);
    let r = &v["result"];
    assert_eq!((code, &r["observed"]), (0, &Value::Null), "{v}");
    assert_eq!(
        (&r["accepted"], &r["observed_why"]),
        (&json!(true), &json!("changing_before"))
    );

    // Nothing is written once the client is gone, however far ssh had come.
    t.screen(json!({ "slow_ssh": 1.0 }));
    let before = shim.lines.lock().unwrap().len();
    let mut c = t.spawn(&["control", "cue-left", "press"]);
    t.until("claimed", |t| t.record().input.is_some());
    std::thread::sleep(Duration::from_millis(700));
    c.kill().unwrap();
    c.wait().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(shim.lines.lock().unwrap().len(), before);
    t.patch(|r| r.input = None);

    // Nor when ssh fails before that, and then the next one need not wait.
    t.screen(json!({ "no_ssh": true }));
    let (code, d) = t.err(&["control", "cue-left", "press"]);
    assert_eq!(code, "guest_unreachable");
    assert_eq!((&d["pressed"], &d["sent"]), (&json!(false), &json!(false)), "{d}");
    assert!(t.free());
    assert_eq!(shim.lines.lock().unwrap().len(), before);
    t.screen(json!({}));

    // Which of several displays was watched is the caller's to say.
    assert_eq!(
        t.err(&["control", "cue-left", "press", "--head", "0"]).0,
        "invalid_arguments"
    );
    t.patch(|r| r.launch["display"]["outputs"]["value"] = json!(3));
    let watched = ["control", "cue-left", "press", "--observe", "screen"];
    assert_eq!(t.err(&watched).0, "display_required");
    assert_eq!(t.stable(&[]).0, "display_required");
    assert_eq!(t.stable(&["--head", "2", "--period", "200ms"]).1["head"], 2);
    let (_, d) = t.err(&[&watched[..], &["--head", "2", "--observe-timeout", "1"]].concat());
    assert_eq!(d["head"], 2);
}

// ---- screen-stable -------------------------------------------------------------------

impl T {
    fn stable(&self, args: &[&str]) -> (String, Value) {
        let (code, v) = self.s.q(&[
            &["wait", &self.id, "--until", "screen-stable", "--interval", "60"],
            args,
        ]
        .concat());
        assert_eq!(v["operation"], "session.wait");
        if code == 0 {
            return ("ok".into(), v["result"].clone());
        }
        (
            v["error"]["code"].as_str().unwrap().into(),
            v["error"]["details"].clone(),
        )
    }
}

const BLINK: &str = r#"{"blink": [200, 100, 30, 10, [255, 0, 0]], "blink_ms": 130}"#;

#[test]
fn a_screen_that_stands_still() {
    let t = T::new();
    let (code, r) = t.stable(&["--period", "500ms"]);
    assert_eq!(code, "ok", "{r}");
    assert_eq!(
        (&r["stable"], &r["source"], &r["dark"]),
        (&json!(true), &json!("qmp"), &json!(false))
    );
    assert!(r["still_ms"].as_u64().unwrap() >= 500 && r["frames"].as_u64().unwrap() >= 3);
    assert_eq!((&r["changes"], &r["changing"]), (&json!(0), &json!([])));
    assert_eq!(r["region"], json!({ "x": 0, "y": 0, "width": 320, "height": 200 }));

    // One corner never stops, and is said to be where.
    t.screen(serde_json::from_str(BLINK).unwrap());
    let (code, r) = t.stable(&["--period", "500ms", "--timeout", "3"]);
    assert_eq!(code, "screen_unstable", "{r}");
    let c = &r["changing"][0];
    assert_eq!(c["region"], json!({ "x": 200, "y": 100, "width": 30, "height": 10 }));
    assert!(c["times"].as_u64().unwrap() >= 3 && r["stable"] == false);
    // Left out, or not looked at, it does not matter.
    let period = ["--period", "500ms", "--timeout", "10"];
    let (code, r) = t.stable(&[&period[..], &["--ignore", "200,100,30,10"]].concat());
    assert_eq!((code.as_str(), r["ignored"].as_array().unwrap().len()), ("ok", 1));
    assert_eq!(t.stable(&[&period[..], &["--region", "0,0,200,200"]].concat()).0, "ok");
    // One that fits the size the display is to have is waited for, as an
    // application sets that after it has started.
    let size = |s: &str| t.patch(|r| r.launch["display"]["screen"]["value"] = json!(s));
    size("640x400");
    let early = ["--period", "500ms", "--timeout", "2", "--region", "600,300,30,30"];
    let (code, r) = t.stable(&early);
    assert_eq!((code.as_str(), &r["width"]), ("screen_unstable", &json!(320)), "{r}");
    assert_eq!(r["last_error"]["code"], "invalid_region");
    let c = t.spawn_any(&[
        "wait",
        &t.id,
        "--until",
        "screen-stable",
        "--interval",
        "60",
        "--period",
        "500ms",
        "--timeout",
        "20",
        "--region",
        "600,300,30,30",
    ]);
    std::thread::sleep(Duration::from_millis(1500));
    t.screen(json!({ "width": 640, "height": 400 }));
    let (status, v) = finish(c);
    assert_eq!((status, &v["result"]["width"]), (0, &json!(640)), "{v}");
    t.screen(serde_json::from_str(BLINK).unwrap());
    size("320x200");
    for bad in [
        &["--region", "0,0,321,10"][..],
        &["--ignore", "0,0,320,200"],
        &["--region", "200,100,30,10", "--ignore", "0,100,320,20"],
    ] {
        assert_eq!(t.stable(&[&period[..], bad].concat()).0, "invalid_region", "{bad:?}");
    }
    for bad in [
        &["--period", "99ms"][..],
        &["--interval", "49"],
        &["--min-lit", "1.1"],
        &["--period", "60s"],
    ] {
        // --interval may be given once only.
        let args = [&["wait", &t.id, "--until", "screen-stable"], bad].concat();
        assert_eq!(t.s.q(&args).1["error"]["code"], "invalid_arguments", "{bad:?}");
    }
    let (_, v) = t.s.q(&["wait", &t.id, "--until", "running", "--period", "1s"]);
    assert_eq!(v["error"]["code"], "invalid_arguments");
}

#[test]
fn a_dark_screen() {
    let t = T::with(
        r#"{"back": [0, 0, 0], "boxes": [[0, 0, 16, 10, [200, 200, 200]]]}"#,
        &[],
    );
    let (code, r) = t.stable(&["--period", "300ms"]);
    assert_eq!((code.as_str(), &r["dark"]), ("ok", &json!(true)));
    assert_eq!(r["lit_fraction"], 0.0025);
    let (code, r) = t.stable(&["--period", "300ms", "--min-lit", "0.05", "--timeout", "2"]);
    assert_eq!((code.as_str(), &r["stable"]), ("screen_dark", &json!(false)));
}

#[test]
fn a_size_change_starts_again() {
    let t = T::new();
    let id = t.id.clone();
    std::thread::scope(|s| {
        let waiting = s.spawn(|| {
            t.s.q(&[
                "wait",
                &id,
                "--until",
                "screen-stable",
                "--interval",
                "60",
                "--period",
                "1500ms",
            ])
        });
        t.until("looking", |t| t.log().iter().filter(|l| l["frame"] == true).count() > 3);
        t.screen(json!({ "width": 200, "height": 320 }));
        let (code, v) = waiting.join().unwrap();
        assert_eq!(code, 0, "{v}");
        let r = &v["result"];
        assert_eq!(
            (&r["width"], &r["height"], &r["changes"]),
            (&json!(200), &json!(320), &json!(1))
        );
        assert!(r["waited_ms"].as_u64().unwrap() > r["still_ms"].as_u64().unwrap() + 100);
    });
}

/// Perfectly still, and no sign of anything.
#[test]
fn a_paused_guest_is_not_stable() {
    let t = T::new();
    t.qmp("stop");
    assert_eq!(t.stable(&["--period", "300ms"]).0, "guest_paused");
    t.qmp("cont");
    // Paused later on: it waits for the guest to go on, and counts from there.
    std::thread::scope(|s| {
        let waiting = s.spawn(|| t.stable(&["--period", "1500ms"]));
        t.until("looking", |t| t.log().iter().filter(|l| l["frame"] == true).count() > 3);
        t.qmp("stop");
        std::thread::sleep(Duration::from_secs(2));
        let (gone, at) = (waiting.is_finished(), Instant::now());
        t.qmp("cont");
        assert!(!gone);
        let (code, r) = waiting.join().unwrap();
        assert_eq!(code, "ok", "{r}");
        assert!(at.elapsed() >= Duration::from_millis(1500));
    });
}

#[test]
fn a_session_that_ends_is_not_stable() {
    let t = T::with(BLINK, &[]);
    t.supervisor(libc::SIGCONT);
    std::thread::scope(|s| {
        let waiting = s.spawn(|| t.stable(&["--period", "5s"]));
        t.until("looking", |t| t.log().iter().any(|l| l["frame"] == true));
        assert_eq!(t.s.q(&["stop", &t.id, "--force"]).0, 0);
        assert_eq!(waiting.join().unwrap().0, "session_ended");
    });
}

/// One connection for all of it, and a whole frame to decide.
#[test]
fn legacy_engine_stands_still() {
    let t = T::legacy("");
    let (code, r) = t.stable(&["--period", "700ms"]);
    assert_eq!((code.as_str(), &r["source"]), ("ok", &json!("engine_vnc")), "{r}");
    let count = |t: &T, key: &str| t.log().iter().filter(|l| l[key] == true).count();
    assert_eq!((count(&t, "open"), count(&t, "frame")), (1, 2));

    // A server that hangs shows the same picture for ever, which is not taken
    // for a still screen.
    std::thread::scope(|s| {
        let waiting = s.spawn(|| t.stable(&["--period", "1500ms", "--timeout", "4"]));
        t.until("connected", |t| count(t, "frame") > 2);
        std::thread::sleep(Duration::from_millis(200));
        t.screen(json!({ "hang": true }));
        assert_eq!(waiting.join().unwrap().0, "screen_unstable");
    });
}

// ---- with session.rs's half -------------------------------------------------------------

/// `start` says that its supervisor releases, and it does.
#[test]
fn the_real_supervisor_releases() {
    let t = T::new();
    t.supervisor(libc::SIGCONT);
    assert!(t.record().input_release);
    let mut c = t.spawn(&["tap", "5", "5", "--hold", "8000"]);
    t.pressed();
    c.kill().unwrap();
    c.wait().unwrap();
    t.until("cleared", T::free);
    assert_eq!(t.words(), ["move", "press", "release"]);
}

#[test]
fn the_real_supervisor_and_a_pause() {
    let t = T::new();
    t.supervisor(libc::SIGCONT);
    t.patch(|r| {
        r.input = Some(InputClaim {
            id: "x".into(),
            by: process::identify(std::process::id() as i32),
            transport: "surface".into(),
            length_ms: 1000,
            until_unix_ms: unix_ms() + 60_000,
            ..Default::default()
        });
    });
    t.qmp("stop");
    t.patch(|r| r.input.as_mut().unwrap().until_unix_ms = unix_ms() + 200);
    std::thread::sleep(Duration::from_secs(1));
    assert!(!t.free(), "dropped while the guest was paused");
    let at = unix_ms();
    t.qmp("cont");
    t.until("extended", |t| {
        t.record().input.is_some_and(|c| c.until_unix_ms >= at + 4000)
    });
    t.until("cleared", T::free);
}

#[test]
fn no_snapshot_with_a_finger_down() {
    let s = S::new();
    s.instance("i");
    let t = T::start(s, "", &[], &["--layer", "l"]);
    let c = t.spawn(&["tap", "5", "5", "--hold", "3000"]);
    t.pressed();
    let (code, v) = t.s.q(&["snapshot", "create", &t.id, "n"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("input_busy")), "{v}");
    assert_eq!(finish(c).0, 0);
}
