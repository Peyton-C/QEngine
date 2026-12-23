//! A guest resumed from a snapshot: taking its access over from its origin, and
//! holding its application to what it was. Against tests/support/fake_guest.py,
//! which runs every script qengine sends in a real shell on a real terminal,
//! with the guest's files, services and clock stood in for. The records are
//! written by hand, as `start --from` leaves them. Nothing boots.

mod common;

use common::free_port;
use qengine_core::error::Status;
use qengine_core::guest::{self, PrepareRequest, Prepared, SshTarget};
use qengine_core::health::{self, HealthRequest};
use qengine_core::instance::Repo;
use qengine_core::restore::{Attempt, Baseline, Operation, Restore};
use qengine_core::session::{self, Nic, Record};
use qengine_core::{Result, collect, process};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const ID: &str = "restored22";
const BOOT: &str = "0a1b2c3d-0000-4000-8000-0000000000aa";

/// ssh, first on this process's PATH, since the library runs it by name.
fn support() -> &'static Path {
    static BIN: OnceLock<tempfile::TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let from = common::repo().join("crates/qengine-cli/tests/support/ssh");
        fs::copy(from, dir.path().join("ssh")).unwrap();
        fs::set_permissions(dir.path().join("ssh"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
        // SAFETY: every test comes here first, and none has read or changed the
        // environment before.
        unsafe { std::env::set_var("PATH", path) };
        dir
    })
    .path()
}

/// Two restores of one snapshot differ in nothing the guest can say, so these
/// are the origin's.
fn entry(n: u64, mono_ms: u64, ahead_ms: i64, pid1: bool, text: &str) -> Value {
    json!({
        "__CURSOR": format!("s=ab;i={n}"), "_BOOT_ID": BOOT.replace('-', ""),
        "__MONOTONIC_TIMESTAMP": (mono_ms * 1000).to_string(),
        "__REALTIME_TIMESTAMP": ((1_797_998_000_000 + mono_ms as i64 + ahead_ms) * 1000).to_string(),
        "_PID": if pid1 { "1" } else { "400" }, "UNIT": "engine.service", "MESSAGE": text,
    })
}

struct G {
    dir: tempfile::TempDir,
    repo: Repo,
    child: Child,
    origin: PathBuf,
}

impl Drop for G {
    fn drop(&mut self) {
        // SAFETY: the group the guest leads, its shell and stand-ins with it.
        unsafe { libc::kill(-(self.child.id() as i32), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

fn keygen(path: &Path) -> String {
    let ok = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(path)
        .status()
        .unwrap();
    assert!(ok.success());
    fs::read_to_string(path.with_extension("pub")).unwrap().trim().into()
}

impl G {
    /// A restored session whose guest is `state` over the usual one, and whose
    /// record `change` has changed.
    fn new(state: Value, change: impl FnOnce(&mut Record)) -> G {
        support();
        // Short, for the sockets, and what the session module makes itself.
        let dir = tempfile::Builder::new().prefix("qg").tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        for d in ["guest", "run/qengine"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::set_permissions(root.join("run/qengine"), fs::Permissions::from_mode(0o700)).unwrap();
        let reg = root.join("scripts/build_scripts/registry");
        fs::create_dir_all(&reg).unwrap();
        for e in fs::read_dir(common::repo().join("scripts/build_scripts/registry")).unwrap() {
            let e = e.unwrap();
            fs::copy(e.path(), reg.join(e.file_name())).unwrap();
        }
        let repo = Repo { root: root.clone() };
        let paths = session::Paths::new(&root.join("build/sessions"), &root.join("run/qengine"), ID);
        fs::create_dir_all(&paths.dir).unwrap();
        session::private_dir(&paths.runtime).unwrap();
        fs::write(&paths.serial_log, "").unwrap();
        // What the origin's follower has written since the guest resumed.
        fs::write(&paths.diag_log, "of the origin's stream, and cut\n").unwrap();

        let origin = root.join("origin");
        let mut st = json!({
            "boot_id": BOOT, "console": "shell", "uptime": 200, "origin_key": keygen(&origin),
            "unit": "engine.service", "pid": 633, "start": 900, "exe": "/usr/Engine/Engine",
            "threads": [[640, 910, "AudioRender (1)"], [663, 950, "Thread (pooled)"]],
            "pcms": { "card0/pcm0p/sub0": "RUNNING", "card0/pcm1p/sub0": "closed" },
        });
        for (k, v) in state.as_object().unwrap() {
            st[k] = v.clone();
        }
        let g = root.join("guest");
        fs::write(g.join("state.json"), st.to_string()).unwrap();
        let journal: String = [
            entry(1, 9_000, 0, true, "Started Engine."),
            entry(
                2,
                90_000,
                0,
                true,
                "engine.service: Main process exited, code=killed, status=9/KILL",
            ),
            entry(3, 100_000, 0, false, "the last before the snapshot"),
            entry(4, 101_000, 0, false, "the first after it"),
            entry(5, 102_000, 480, false, "stepped"),
        ]
        .iter()
        .map(|e| format!("{e}\n"))
        .collect();
        fs::write(g.join("journal.jsonl"), journal).unwrap();

        let port = free_port();
        let child = Command::new("python3")
            .arg("-I")
            .arg(common::repo().join("crates/qengine-cli/tests/support/fake_guest.py"))
            .arg("serve")
            .args([&g, &paths.serial, &paths.serial_log])
            .arg(port.to_string())
            .arg(&paths.diag_log)
            .process_group(0)
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while !paths.serial.exists() {
            assert!(Instant::now() < until, "the guest did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut r: Record = serde_json::from_value(json!({
            "record_version": 1, "id": ID, "instance": "i", "instance_dir": root.join("build/instances/i"),
            "repo_root": root, "state": "running", "created_at": "t", "updated_at": session::now(), "host": {},
            "options": { "display": null, "gl": null, "ephemeral": false, "audio_backend": null,
                         "forwards": [], "require_accel": null, "start_timeout": 1 },
            "session_env": {}, "summary": { "device": "engine", "arch": "arm64" },
            "endpoints": { "ssh": format!("127.0.0.1:{port}") }, "paths": paths, "launch": {},
            "supervisor": null, "qemu": process::identify(child.id() as i32), "accel_actual": null,
            "qemu_version": null, "stop_requested_at": null, "exit": null, "failure": null, "events": [],
            "kind": "restore", "channel": "originsess",
        }))
        .unwrap();
        r.restore = Some(Restore {
            snapshot: "warm".into(),
            origin_session: "originsess".into(),
            prompt_seen: true,
            resumed_unix_ms: Some(unix_ms() - 40_000),
            baseline: Some(Baseline {
                boot_id: BOOT.into(),
                uptime_ns: 100_500_000_000,
                journal_cursor: "s=ab;i=3".into(),
                ..Default::default()
            }),
            ..Default::default()
        });
        change(&mut r);
        fs::write(&r.paths.record, serde_json::to_vec(&r).unwrap()).unwrap();
        G {
            dir,
            repo,
            child,
            origin,
        }
    }

    fn guest(&self, f: &str) -> PathBuf {
        self.dir.path().join("guest").join(f)
    }

    fn read(&self, f: &str) -> String {
        String::from_utf8_lossy(&fs::read(self.guest(f)).unwrap_or_default()).into_owned()
    }

    fn state(&self, f: impl FnOnce(&mut Value)) {
        let mut st: Value = serde_json::from_str(&self.read("state.json")).unwrap();
        f(&mut st);
        fs::write(self.guest("state.new"), st.to_string()).unwrap();
        fs::rename(self.guest("state.new"), self.guest("state.json")).unwrap();
        // The guest takes it up at its next turn.
        std::thread::sleep(Duration::from_millis(150));
    }

    fn record(&self) -> Record {
        session::find(&self.repo, ID).unwrap()
    }

    fn restore(&self) -> Restore {
        self.record().restore.unwrap()
    }

    fn change(&self, f: impl FnOnce(&mut Record)) {
        session::update(&self.record().paths, f).unwrap();
    }

    fn prepare(&self) -> Result<Prepared> {
        self.prepare_with(PrepareRequest::default())
    }

    fn prepare_with(&self, mut req: PrepareRequest) -> Result<Prepared> {
        if req.timeout.is_zero() {
            req.timeout = Duration::from_secs(60);
        }
        guest::prepare(&self.repo, ID, req)
    }

    /// Whether a key gets into the guest now, taking whatever host key it has.
    fn gets_in(&self, key: &Path) -> bool {
        let r = self.record();
        let port = r.endpoints["ssh"].as_str().unwrap().rsplit_once(':').unwrap().1;
        let t = SshTarget {
            host: "127.0.0.1".into(),
            port: port.parse().unwrap(),
            user: "root".into(),
            identity: key.to_path_buf(),
            known_hosts: self.dir.path().join("none"),
            alias: "x".into(),
            pinned: false,
        };
        guest::run(&r, &t, "true", Instant::now() + Duration::from_secs(10), 100).is_ok()
    }

    /// Every line of the host key, and that the console showed none of them.
    fn host_key_kept_quiet(&self) {
        let key = self.read("run/qengine/host_key");
        assert!(key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----\n") && key.ends_with("-----\n"));
        let said = fs::read_to_string(self.record().paths.serial_log).unwrap();
        for l in key.lines() {
            assert!(!said.contains(l), "{l} in {said}");
        }
        let seed = self.read("dev/urandom");
        assert_eq!(seed.trim().len(), 64, "{seed}");
        assert!(!said.contains(seed.trim()));
        // The echo is back on for whoever comes next, and the host kept no copy.
        assert!(said.trim_end().ends_with(['#', '$']), "{said}");
        let left: Vec<_> = fs::read_dir(self.record().paths.ssh)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("host-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    fn origin_ended(&self) {
        let calls = self.read("calls.log");
        for exe in ["/usr/sbin/sshd", "/usr/libexec/sshd-session"] {
            assert!(calls.contains(&format!("died {exe} 9")), "{exe}: {calls}");
        }
        assert!(!self.gets_in(&self.origin));
    }

    fn health(&self, observe_ms: u64, stable: bool) -> Result<Value> {
        health::health(
            &self.repo,
            ID,
            HealthRequest {
                unit: None,
                observe: Duration::from_millis(observe_ms),
                interval: Duration::from_millis(400),
                require_stable_app: stable,
                require_stable_engine: false,
                stale_after: Duration::from_secs(3),
                require: Vec::new(),
                attempt: None,
            },
        )
    }
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn observation(v: &Value, name: &str) -> Value {
    let all = v["observations"].as_array().unwrap();
    all.iter().find(|o| o["name"] == name).cloned().unwrap_or(Value::Null)
}

#[test]
fn a_restored_guest_is_rekeyed_once() {
    // Someone left a line half typed, and the origin's access still works, by
    // the very record this session has.
    let g = G::new(json!({ "console": "half" }), |r| {
        let key = r.repo_root.join("origin");
        r.access = Some(session::Access {
            method: "session_sshd".into(),
            user: "root".into(),
            identity: key,
            known_hosts: r.repo_root.join("none"),
            host_key_pinned: false,
            boot_id: Some(BOOT.into()),
            prepared_at: "t".into(),
            journal: "virtio".into(),
            nic: None,
        });
        r.restore.as_mut().unwrap().nic = Some(Nic {
            interface: Some("enp0s5".into()),
            address: "10.0.2.15/24".into(),
            gateway: "10.0.2.2".into(),
        });
    });
    assert!(g.gets_in(&g.origin));
    let p = g.prepare().unwrap();
    assert!(p.started_sshd && p.access.host_key_pinned && !p.configured_nic);
    assert_eq!((p.method.as_str(), p.journal.as_str()), ("session_sshd", "virtio"));
    assert_eq!(p.restored.as_ref().unwrap()["rekeyed"], true);
    g.origin_ended();
    g.host_key_kept_quiet();
    let typed = fs::read(g.guest("typed")).unwrap();
    assert!(typed.starts_with(b"\x03\x15\n"));
    assert_eq!(typed.iter().filter(|b| **b == 3).count(), 1);
    // The first command, whole on its line, ends the origin's access.
    let first = String::from_utf8_lossy(&typed);
    assert!(
        first.lines().nth(1).unwrap().contains("BEGIN; { rm -rf /run/qengine; "),
        "{first}"
    );

    let r = g.record();
    let v = g.restore();
    assert!(v.rekeyed_at.is_some());
    assert_eq!(r.boots.len(), 1);
    assert!(r.boots[0].inherited);
    assert_eq!(r.boots[0].origin_session.as_deref(), Some("originsess"));
    // The guest still has the address its origin gave it.
    assert_eq!(p.access.nic, v.nic);
    // Forty seconds on, at an uptime of about 200 s.
    let resumed = v.resume_uptime_ns.unwrap() / 1_000_000_000;
    assert!((155..=175).contains(&resumed), "{resumed}");
    assert!(v.clock.offset_ms.unwrap().abs() < 1500, "{:?}", v.clock);
    // The stream starts over after the snapshot, with nothing of the origin's.
    assert_eq!(v.journal_cursor.as_deref(), Some("s=ab;i=3"));
    let stream = fs::read_to_string(&r.paths.diag_log).unwrap();
    let texts: Vec<Value> = stream.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    assert_eq!(texts.len(), 2, "{stream}");
    assert_eq!(texts[0]["MESSAGE"], "the first after it");
    assert!(stream.starts_with('\n'), "{stream}");
    let steps = collect::ClockTail::new(&r.paths.diag_log).poll();
    assert_eq!(steps.iter().map(|s| s.by_ms).collect::<Vec<_>>(), [480]);

    // Again, it is a guest whose access works.
    fs::write(g.guest("typed"), "").unwrap();
    let again = g.prepare().unwrap();
    assert!(!again.started_sshd);
    assert_eq!(again.restored.as_ref().unwrap()["rekeyed"], false);
    assert_eq!(g.read("typed"), "");
    // And with its sshd gone, one that needs a new sshd and nothing else ended.
    fs::remove_file(g.guest("units/qengine-sshd")).unwrap();
    let again = g.prepare().unwrap();
    assert!(again.started_sshd);
    assert!(!g.read("typed").contains('\x03'));
    assert_eq!(g.restore().rekeyed_at, v.rekeyed_at);
    g.host_key_kept_quiet();
}

#[test]
fn a_login_prompt_and_a_noisy_console() {
    // Ctrl-C ends busybox's getty, so it goes once and the login waits for the
    // next; then a kernel message lands in the middle of an answer.
    let g = G::new(json!({ "console": "login", "noise": 1 }), |_| {});
    g.prepare().unwrap();
    g.origin_ended();
    g.host_key_kept_quiet();
    let typed = fs::read(g.guest("typed")).unwrap();
    assert_eq!(typed.iter().filter(|b| **b == 3).count(), 1);
}

/// Legacy firmware as QEngine runs it: sshd is no unit, the journal goes over
/// SSH, and systemd does not count restarts.
#[test]
fn a_guest_without_systemd_run() {
    let g = G::new(json!({ "no_systemd_run": true, "old_systemd": true }), |_| {});
    let p = g.prepare().unwrap();
    assert_eq!(p.journal, "ssh");
    g.origin_ended();
    g.host_key_kept_quiet();
    assert!(g.read("calls.log").contains("sshd -h "));
    assert_eq!(fs::read_to_string(g.record().paths.diag_log).unwrap(), "");
    // Which follows from the same entry, whoever starts it.
    assert_eq!(guest::journal_from(&g.record()).as_deref(), Some("s=ab;i=3"));
    let b = guest::take_baseline(&g.record(), Duration::from_millis(100), soon(20)).unwrap();
    assert_eq!(b.n_restarts, Some(0));
}

fn soon(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

#[test]
fn the_origins_access_ends_whatever_fails_later() {
    let g = G::new(json!({ "sshd_fails": true }), |_| {});
    let e = g.prepare().unwrap_err();
    assert_eq!((e.status, e.code.as_str()), (Status::GuestFailure, "sshd_failed"));
    g.origin_ended();
    let r = g.record();
    assert!(r.access.is_none() && r.boots.is_empty());
    assert!(g.restore().rekeyed_at.is_none());
    // The next one does it all again.
    g.state(|s| s["sshd_fails"] = json!(false));
    g.prepare().unwrap();
    assert!(g.restore().rekeyed_at.is_some());
}

/// What was in the way all along is the answer, not that the time ran out.
#[test]
fn an_origin_that_keeps_its_access_is_named() {
    // SAFETY: only asks. Nothing is in root's way.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let g = G::new(json!({}), |_| {});
    let stuck = g.guest("run/qengine/stuck");
    fs::create_dir_all(stuck.join("x")).unwrap();
    let mode = |m| fs::set_permissions(&stuck, fs::Permissions::from_mode(m)).unwrap();
    mode(0o500);
    let e = g
        .prepare_with(PrepareRequest {
            timeout: Duration::from_secs(8),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(
        (e.status, e.code.as_str()),
        (Status::GuestFailure, "origin_access_kept")
    );
    mode(0o700);
    g.prepare().unwrap();
}

#[test]
fn another_build_gets_no_access_recorded() {
    let g = G::new(json!({}), |r| {
        r.identity = json!({ "instance_build": {
            "status": "present", "build_id": "b1",
            "manifest": { "schema": "qengine.build-info", "schema_version": 1, "build_id": "b1" },
        } });
    });
    let e = g.prepare().unwrap_err();
    assert_eq!((e.status, e.code.as_str()), (Status::GuestFailure, "manifest_mismatch"));
    g.origin_ended();
    let v = g.restore();
    assert!(g.record().access.is_none() && v.rekeyed_at.is_none());
    assert_eq!(v.manifest["status"], "missing_in_guest");
}

#[test]
fn a_given_key_goes_in_through_the_guests_own_sshd() {
    let keys = tempfile::tempdir().unwrap();
    let mine = keys.path().join("mine");
    let public = keygen(&mine);
    let g = G::new(json!({ "own_key": public }), |_| {});
    let p = g
        .prepare_with(PrepareRequest {
            identity: Some(&mine),
            ..Default::default()
        })
        .unwrap();
    assert_eq!((p.method.as_str(), p.started_sshd), ("existing", false));
    assert_eq!(p.journal, "virtio");
    g.origin_ended();
    // Its own sshd was left alone, and nothing put where the origin's was.
    assert_eq!(g.read("calls.log").matches("died /usr/sbin/sshd").count(), 1);
    assert!(!g.guest("run/qengine").exists());
    assert!(g.restore().rekeyed_at.is_some() && g.record().boots[0].inherited);
    // Without a key the origin's is not a way in either.
    assert!(g.gets_in(&mine));
}

#[test]
fn after_a_reset_the_guest_is_this_sessions_own() {
    // A boot starts with an empty /run, so without the origin's sshd or keys.
    let g = G::new(json!({ "origin_key": null }), |r| r.resets = 1);
    // The booted guest's log has its own prompt.
    fs::write(g.record().paths.serial_log, "Booting Linux on x\nlocalhost login: ").unwrap();
    let e = g
        .prepare_with(PrepareRequest {
            set_clock: true,
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!((e.status, e.code.as_str()), (Status::InvalidRequest, "not_restored"));
    let p = g.prepare().unwrap();
    assert!(p.started_sshd && p.restored.is_none());
    assert!(!g.read("typed").contains('\x03'));
    assert!(!g.record().boots[0].inherited);
    assert!(g.restore().rekeyed_at.is_none());
}

/// QEMU's event for a reset can be missed. The boot the guest is in cannot.
#[test]
fn a_boot_the_snapshot_does_not_hold_is_not_inherited() {
    let g = G::new(json!({ "boot_id": "0a1b2c3d-0000-4000-8000-0000000000bb" }), |r| {
        r.boots = vec![session::Boot {
            boot_id: BOOT.into(),
            first_seen: "t".into(),
            inherited: true,
            origin_session: Some("originsess".into()),
        }];
    });
    assert!(g.record().restored().is_some());
    g.prepare().unwrap();
    let r = g.record();
    let boots: Vec<_> = r.boots.iter().map(|b| b.inherited).collect();
    assert_eq!(boots, [true, false]);
    assert!(r.restored().is_none() && r.baseline().is_none());
}

/// A baseline whose look at the journal failed names no entry to go on from.
#[test]
fn a_baseline_without_a_cursor_leaves_the_origins_journal_out() {
    let g = G::new(json!({}), |r| {
        let v = r.restore.as_mut().unwrap();
        v.baseline.as_mut().unwrap().journal_cursor = String::new();
    });
    g.prepare().unwrap();
    assert_eq!(g.restore().journal_cursor.as_deref(), Some("s=ab;i=5"));
}

#[test]
fn a_nic_the_application_took_down_comes_back() {
    let g = G::new(json!({ "nic": "down" }), |_| {});
    let p = g.prepare().unwrap();
    assert!(p.configured_nic);
    assert_eq!(p.access.nic.unwrap().interface.as_deref(), Some("enp0s5"));
}

#[test]
fn the_clock_is_set_only_when_asked() {
    let g = G::new(json!({}), |r| r.options.set_clock = true);
    fs::write(g.guest("clock"), "-7200.0").unwrap();
    let p = g.prepare().unwrap();
    let c = g.restore().clock;
    let set = c.set.clone().unwrap();
    assert!((-7_202_000..=-7_198_000).contains(&set.before_ms), "{set:?}");
    assert!(set.after_ms.abs() < 1500, "{set:?}");
    assert_eq!(c.offset_ms, Some(set.before_ms));
    assert_eq!(p.restored.unwrap()["clock"]["set"]["after_ms"], json!(set.after_ms));
    // Not a step of the guest's own, here or where the supervisor finds it.
    assert!(c.steps.is_empty(), "{c:?}");
    // One nobody saw in the journal is, at the next look.
    let ahead: f64 = g.read("clock").parse().unwrap();
    fs::write(g.guest("clock"), format!("{}", ahead + 30.0)).unwrap();
    g.prepare().unwrap();
    let c = g.restore().clock;
    assert_eq!((c.steps.len(), c.steps[0].source.as_str()), (1, "measured"));
    assert!((28_500..=31_500).contains(&c.steps[0].by_ms), "{c:?}");
    assert_eq!(c.set.unwrap().at, set.at, "set once");
    g.prepare_with(PrepareRequest {
        set_clock: true,
        ..Default::default()
    })
    .unwrap();
    assert!(g.restore().clock.last_offset_ms.unwrap().abs() < 1500);
}

#[test]
fn a_snapshot_being_made_refuses_guest_commands() {
    let g = G::new(json!({}), |_| {});
    g.prepare().unwrap();
    let b = guest::take_baseline(&g.record(), Duration::from_millis(200), soon(20)).unwrap();
    g.change(|r| {
        r.operation = Some(Operation {
            kind: "snapshot_create".into(),
            name: "next".into(),
            ..Default::default()
        })
    });
    let busy = |r: Result<Value>| {
        let e = r.unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (Status::Conflict, "session_busy"));
        assert_eq!(e.details.unwrap()["operation"]["name"], "next");
    };
    busy(g.prepare().map(|_| Value::Null));
    busy(g.health(100, false));
    busy(health::wait(
        &g.repo,
        ID,
        &health::GuestUntil::Access,
        Duration::from_secs(1),
    ));
    busy(guest::probe(&g.record(), None, Duration::from_secs(1)).map(|_| Value::Null));
    let out = tempfile::tempdir().unwrap();
    let collect = |timeout| {
        collect::collect(
            &g.repo,
            ID,
            collect::CollectRequest {
                out: out.path(),
                timeout,
                unit: None,
            },
        )
    };
    busy(collect(Duration::from_secs(5)));
    // The one making it still looks.
    assert_eq!(guest::baseline_moved(&g.record(), &b, soon(20)).unwrap(), None);
    g.state(|s| s["n_restarts"] = json!(1));
    let why = guest::baseline_moved(&g.record(), &b, soon(20)).unwrap().unwrap();
    assert!(why.contains("1 restarts, and not 0"), "{why}");
    g.state(|s| s["pid"] = json!(700));
    let why = guest::baseline_moved(&g.record(), &b, soon(20)).unwrap().unwrap();
    assert!(why.contains("pid 700 and not pid 633"), "{why}");
}

/// A session whose guest has been taken over and looked at, with that as the
/// baseline it was resumed from.
fn observed(state: Value) -> G {
    let g = G::new(state, |_| {});
    g.prepare().unwrap();
    let b = guest::take_baseline(&g.record(), Duration::from_millis(300), soon(20)).unwrap();
    assert_eq!(b.boot_id, BOOT);
    assert_eq!(b.journal_cursor, "s=ab;i=5");
    assert_eq!((b.unit.as_deref(), b.main_pid), (Some("engine.service"), Some(400)));
    let app = b.app.as_ref().unwrap();
    assert_eq!((app.pid, app.start_ticks, app.state.as_str()), (633, 900, "S"));
    let names: Vec<_> = b.threads.iter().map(|t| (t.tid, t.name.as_str())).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(
        sorted,
        [(633, "main"), (640, "AudioRender (1)"), (663, "Thread (pooled)")]
    );
    assert_eq!(b.pcms.len(), 1);
    assert_eq!(
        (b.pcms[0].id.as_str(), b.pcms[0].owner_pid),
        ("card0/pcm0p/sub0", Some(645))
    );
    assert!(b.pcms[0].moving && b.wall_offset_ms.unwrap().abs() < 1500);
    g.change(|r| {
        let v = r.restore.as_mut().unwrap();
        // As they were at the snapshot, before the guest resumed.
        v.baseline = Some(Baseline {
            uptime_ns: 100_500_000_000,
            ..b
        });
    });
    g
}

#[test]
fn an_application_is_held_to_its_snapshot_until_it_passes() {
    let g = observed(json!({ "n_restarts": 2 }));
    // Two restarts are the snapshot's own, and an exit in its journal the
    // origin's.
    g.state(|s| s["threads"][1] = json!([664, 990, "Thread (pooled)"]));
    let v = g.health(900, true).unwrap();
    let o = observation(&v, "restored_app");
    assert_eq!(
        (o["status"].as_str(), o["detail"]["decides"].as_bool()),
        (Some("ok"), Some(true))
    );
    let notes = o["detail"]["notes"].to_string();
    assert!(notes.contains("thread Thread (pooled) (663) gone"), "{notes}");
    let q = observation(&v, "quit_history");
    assert_eq!(
        (q["status"].as_str(), q["detail"]["exits"].as_u64()),
        (Some("ok"), Some(0)),
        "{q}"
    );
    assert!(
        q["detail"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["origin"] == true)
    );
    let r = g.record();
    assert!(r.applications[0].inherited);
    assert!(g.restore().verified_at.is_some());

    // Passed once, a test may close its audio and restart it.
    g.state(|s| s["pcms"]["card0/pcm0p/sub0"] = json!("closed"));
    let v = g.health(900, true).unwrap();
    let o = observation(&v, "restored_app");
    assert_eq!(
        (o["status"].as_str(), o["detail"]["decides"].as_bool()),
        (Some("failed"), Some(false))
    );
    g.state(|s| {
        s["pid"] = json!(700);
        s["start"] = json!(19_000);
        s["n_restarts"] = json!(0);
    });
    let v = g.health(900, true).unwrap();
    assert_eq!(v["stable_app"], true);
    let apps = g.record().applications;
    assert_eq!((apps.len(), apps[1].inherited), (2, false));

    // The collection has the attempts, and says whose the history is.
    let r = g.record();
    let kept = r.paths.dir.join("attempts/1");
    fs::create_dir_all(kept.join("more")).unwrap();
    fs::write(kept.join("serial.log"), "one").unwrap();
    fs::write(kept.join("more/health.json"), "{}").unwrap();
    let out = tempfile::tempdir().unwrap();
    let victim = out.path().join("victim");
    fs::create_dir(&victim).unwrap();
    std::os::unix::fs::symlink(&victim, out.path().join("attempts")).unwrap();
    let c = collect::collect(
        &g.repo,
        ID,
        collect::CollectRequest {
            out: out.path(),
            timeout: Duration::from_secs(30),
            unit: None,
        },
    )
    .unwrap();
    assert_eq!(c["quit_events"], 0, "{c}");
    let items = c["items"].to_string();
    for f in ["attempts/1/serial.log", "attempts/1/more/health.json"] {
        assert!(items.contains(f) && out.path().join(f).is_file(), "{f} in {items}");
    }
    assert_eq!(fs::read_dir(&victim).unwrap().count(), 0);
    let q: Value = serde_json::from_slice(&fs::read(out.path().join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(q["restored_from"]["session"], "originsess");
    assert!(
        q["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "main_killed" && e["origin"] == true)
    );
    let i: Value = serde_json::from_slice(&fs::read(out.path().join("identity.json")).unwrap()).unwrap();
    assert_eq!(i["runtime"]["channel"], "originsess");
}

#[test]
fn what_a_restore_can_break_fails_the_first_check() {
    let g = observed(json!({}));
    let fails = |why: &str| {
        let e = g.health(900, true).unwrap_err();
        assert_eq!(e.code, "app_unstable");
        assert!(e.message.contains(why), "{why}: {}", e.message);
        assert!(g.restore().verified_at.is_none());
    };
    g.state(|s| s["threads"] = json!([[663, 950, "Thread (pooled)"]]));
    fails("thread AudioRender (1) (640) gone at 0 ms");
    g.state(|s| s["threads"] = json!([[640, 910, "renamed by its job"], [663, 950, "x"]]));
    g.state(|s| s["pcms"]["card0/pcm0p/sub0"] = json!("frozen"));
    fails("PCM card0/pcm0p/sub0 never moved");
    g.state(|s| s["pcms"]["card0/pcm0p/sub0"] = json!("XRUN"));
    fails("PCM card0/pcm0p/sub0 XRUN from 0 ms");
    g.state(|s| s["pcms"]["card0/pcm0p/sub0"] = json!("closed"));
    fails("PCM card0/pcm0p/sub0 closed at 0 ms");
    g.state(|s| s["pcms"]["card0/pcm0p/sub0"] = json!("RUNNING"));
    g.state(|s| s["state"] = json!("T"));
    fails("Engine is stopped at 0 ms");
    g.state(|s| s["state"] = json!("S"));
    g.state(|s| s["n_restarts"] = json!(1));
    fails("1 restarts at 0 ms, 0 in the snapshot");
    g.state(|s| s["n_restarts"] = json!(0));
    // Reported without the requirement, and not taken for a pass.
    g.state(|s| s["threads"] = json!([]));
    assert_eq!(g.health(900, false).unwrap()["stable_app"], false);
    assert!(g.restore().verified_at.is_none());
    // Without a baseline there is nothing to hold it to.
    g.change(|r| {
        let v = r.restore.as_mut().unwrap();
        v.baseline = None;
        v.baseline_problem = Some("no guest access".into());
    });
    let v = g.health(900, true).unwrap();
    let o = observation(&v, "restored_app");
    assert_eq!(
        (o["status"].as_str(), o["detail"]["reason"].as_str()),
        (Some("unavailable"), Some("no guest access"))
    );
    // Nor after a reset, and then it is not observed at all.
    g.change(|r| r.resets = 1);
    let v = g.health(900, true).unwrap();
    assert!(observation(&v, "restored_app").is_null());
}

#[test]
fn an_attempt_has_the_session_while_it_starts() {
    let g = G::new(json!({}), |r| {
        r.state = session::SessionState::Starting;
        r.restore.as_mut().unwrap().attempts = vec![Attempt {
            number: 2,
            result: "running".into(),
            ..Default::default()
        }];
    });
    let of = |n| {
        g.prepare_with(PrepareRequest {
            attempt: n,
            ..Default::default()
        })
    };
    assert_eq!(of(None).unwrap_err().code, "session_not_running");
    assert_eq!(of(Some(1)).unwrap_err().code, "attempt_over");
    of(Some(2)).unwrap();
    let b = guest::take_baseline(&g.record(), Duration::from_millis(200), soon(20)).unwrap();
    g.change(|r| r.restore.as_mut().unwrap().baseline = Some(b));
    let check = |attempt| {
        health::health(
            &g.repo,
            ID,
            HealthRequest {
                unit: None,
                observe: Duration::from_millis(1500),
                interval: Duration::from_millis(300),
                require_stable_app: true,
                require_stable_engine: false,
                stale_after: Duration::from_secs(3),
                require: Vec::new(),
                attempt,
            },
        )
    };
    check(Some(2)).unwrap();
    assert!(g.restore().verified_at.is_some());
    // One that ends under the check has it stop and write nothing.
    let late = std::thread::scope(|s| {
        let h = s.spawn(|| check(Some(2)));
        std::thread::sleep(Duration::from_millis(400));
        g.change(|r| {
            let v = r.restore.as_mut().unwrap();
            v.verified_at = None;
            v.attempts.push(Attempt {
                number: 3,
                ..Default::default()
            });
        });
        h.join().unwrap()
    });
    assert_eq!(late.unwrap_err().code, "attempt_over");
    assert!(g.restore().verified_at.is_none());
}
