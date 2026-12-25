//! Reservations, leases and the guest side of a session, against the stand-in
//! QEMU and its small guest in tests/support/fake_qmp.py: a serial console,
//! sshd once started, engine.service, a journal, QMP events, a screendump and
//! an RFB server. Nothing boots.

mod common;

use common::{S, locked};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn started(s: &S, name: &str, extra: &[&str]) -> String {
    s.instance(name);
    let mut args = vec!["start", name, "--ephemeral", "--audio-backend", "none"];
    args.extend(extra);
    let (code, v) = s.q(&args);
    assert_eq!(code, 0, "{v}");
    v["result"]["id"].as_str().unwrap().to_string()
}

fn prepared(s: &S, name: &str) -> String {
    let id = started(s, name, &[]);
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    id
}

fn record(s: &S, id: &str) -> Value {
    s.q(&["session", "inspect", id]).1["result"].clone()
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn reservations() {
    let s = S::new();
    s.instance("a");
    let out = s.root.qengine(&["reserve", "a"], &s.env);
    assert!(out.status.success());
    // Without --json, only the ID.
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_eq!(id.len(), 10, "{id}");
    let r = record(&s, &id);
    assert_eq!(r["state"], "reserved");
    assert_eq!(r["observed"]["effective_state"], "reserved");
    assert!(!locked(&s.lock("a")), "a reservation locks nothing");

    // Started under the reservation, the session keeps its ID.
    let (code, v) = s.q(&["start", "--session", &id, "--ephemeral", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["id"], id.as_str());
    assert_eq!(v["result"]["state"], "running");
    assert!(v["result"]["reservation"]["expires_at"].is_string());
    let (code, v) = s.q(&["start", "--session", &id]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (4, Some("session_already_started")),
        "{v}"
    );
    s.q(&["stop", &id, "--force"]);

    // Stopped while reserved, a late start is refused and nothing locks.
    let (_, v) = s.q(&["reserve", "a"]);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["stop", &id]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["state"], "failed");
    assert_eq!(v["result"]["failure"]["code"], "cancelled");
    let (code, _) = s.q(&["stop", &id]);
    assert_eq!(code, 0, "stop is idempotent");
    let (code, v) = s.q(&["start", "--session", &id]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("session_stopped")), "{v}");
    assert!(!locked(&s.lock("a")));

    // A reservation for another instance, or a missing one, is refused.
    s.instance("b");
    let (_, v) = s.q(&["reserve", "a"]);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["start", "b", "--session", &id]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("reservation_mismatch")));
    let (code, v) = s.q(&["reserve", "nope"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("instance_not_found")));

    // Unused reservations expire and are removed.
    let (_, v) = s.q(&["reserve", "a", "--ttl", "1s"]);
    let short = v["result"]["id"].as_str().unwrap().to_string();
    std::thread::sleep(Duration::from_millis(2100));
    let (code, v) = s.q(&["start", "--session", &short]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("session_not_found")),
        "{v}"
    );
    let (_, list) = s.q(&["session", "list"]);
    assert!(
        !list["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["id"] == short.as_str())
    );
}

/// The supervisor enforces the lease with no client left, keeps what it has
/// and releases the instance.
#[test]
fn lease_expiry_stops_the_vm() {
    let s = S::new();
    let id = started(&s, "c", &["--lease", "2s"]);
    assert!(locked(&s.lock("c")));
    let r = record(&s, &id);
    assert_eq!(r["lease"]["seconds"], 2);
    let qemu = r["qemu"]["pid"].as_i64().unwrap() as i32;
    let (code, v) = s.q(&["wait", &id, "--until", "exited", "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
    let r = record(&s, &id);
    assert_eq!(r["state"], "failed");
    assert_eq!(r["failure"]["code"], "lease_expired");
    assert!(r["stop_requested_at"].is_string());
    assert!(unsafe { libc::kill(qemu, 0) } != 0, "QEMU outlived its lease");
    assert!(!locked(&s.lock("c")), "the lock outlived the lease");
    let dir = PathBuf::from(r["paths"]["dir"].as_str().unwrap());
    let events = std::fs::read_to_string(dir.join("qmp-events.jsonl")).unwrap();
    assert!(events.contains("POWERDOWN"), "{events}");
    assert!(dir.join("serial.log").exists());
    // Leases are opt-in; an ordinary session has none.
    let id = started(&s, "c", &[]);
    assert!(record(&s, &id)["lease"].is_null());
}

#[test]
fn access_exec_and_waits() {
    let s = S::new();
    let id = started(&s, "d", &[]);

    // Before preparation, nothing to wait on and nothing accepted.
    let (code, v) = s.q(&["wait", &id, "--until", "guest-access", "--timeout", "2"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("access_not_prepared")));
    let (code, v) = s.q(&["access", "probe", &id]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["ssh"]["accepted"], false);
    assert_eq!(v["result"]["serial"]["connectable"], true);

    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    let p = &v["result"];
    assert_eq!(p["method"], "session_sshd");
    assert_eq!(p["started_sshd"], true);
    assert_eq!(p["journal"], "virtio");
    assert_eq!(p["access"]["host_key_pinned"], true);
    // A guest whose own network works is left alone.
    assert_eq!(p["configured_nic"], false);
    assert!(p["access"]["nic"].is_null(), "{p}");
    let kh = std::fs::read_to_string(p["access"]["known_hosts"].as_str().unwrap()).unwrap();
    assert!(kh.starts_with(&format!("qengine-{id} ssh-ed25519 ")), "{kh}");
    // Run again, it finds SSH working and starts nothing.
    let (code, v) = s.q(&["access", "prepare", &id]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["started_sshd"], false);
    let (_, v) = s.q(&["access", "probe", &id]);
    assert_eq!(v["result"]["ssh"]["accepted"], true);

    for until in [
        &["--until", "guest-access"][..],
        &["--until", "service-active", "--unit", "engine.service"],
        &["--until", "engine-running"],
        &["--until", "app-running"],
    ] {
        let mut args = vec!["wait", id.as_str(), "--timeout", "10"];
        args.extend(until);
        let (code, v) = s.q(&args);
        assert_eq!(code, 0, "{until:?}: {v}");
    }
    let (code, v) = s.q(&["wait", &id, "--until", "service-active"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_arguments")));

    // Human mode passes output straight through; the status is kept apart.
    let out = s.root.qengine(
        &["exec", &id, "--", "sh", "-c", "echo out; echo err >&2; exit 3"],
        &s.env,
    );
    assert_eq!(out.status.code(), Some(5));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "out\n");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("err\n") && !err.contains("qengine-"), "{err}");
    let (code, v) = s.q(&["exec", &id, "--", "echo", "it's here"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["stdout"], "it's here\n");
    assert_eq!(v["result"]["exit_code"], 0);
    // A guest command exiting 255 is the guest's status, not ssh failing.
    let (code, v) = s.q(&["exec", &id, "--", "sh", "-c", "exit 255"]);
    assert_eq!(
        (code, v["status"].as_str(), v["error"]["code"].as_str()),
        (5, Some("guest_failure"), Some("guest_exit_nonzero"))
    );
    assert_eq!(v["error"]["details"]["exit_code"], 255);
    // Nor when its stderr ends without a newline.
    let (code, v) = s.q(&["exec", &id, "--", "sh", "-c", "printf boom >&2; exit 255"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (5, Some("guest_exit_nonzero")),
        "{v}"
    );
    assert_eq!(v["error"]["details"]["stderr"], "boom");
    let out = s
        .root
        .qengine(&["exec", &id, "--", "sh", "-c", "printf boom >&2; exit 4"], &s.env);
    assert_eq!(out.status.code(), Some(5));
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("boom"));
}

#[test]
fn transport_failures_and_timeouts() {
    let s = S::new();
    let state = s.root.path().join("guest-state.json");
    std::fs::write(&state, r#"{"engine": false}"#).unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    s.instance("e");
    let (code, v) = s.q_env(&["start", "e", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["access", "prepare", &id, "--timeout", "20"]);

    // The wrapper alone is not Engine; the wait gives up and the VM stays up.
    let (code, v) = s.q(&["wait", &id, "--until", "engine-running", "--timeout", "2"]);
    assert_eq!((code, v["error"]["code"].as_str()), (7, Some("wait_timeout")), "{v}");
    assert_eq!(record(&s, &id)["observed"]["effective_state"], "running");

    // With the guest's sshd gone, exec is a transport failure.
    let r = record(&s, &id);
    let kh = PathBuf::from(r["access"]["known_hosts"].as_str().unwrap());
    let mut rec: Value =
        serde_json::from_slice(&std::fs::read(r["paths"]["record"].as_str().unwrap()).unwrap()).unwrap();
    rec["endpoints"]["ssh"] = Value::from(format!("127.0.0.1:{}", common::free_port()));
    std::fs::write(
        r["paths"]["record"].as_str().unwrap(),
        serde_json::to_vec(&rec).unwrap(),
    )
    .unwrap();
    let (code, v) = s.q(&["exec", &id, "--", "true"]);
    assert_eq!(
        (code, v["status"].as_str(), v["error"]["code"].as_str()),
        (6, Some("transport_failure"), Some("guest_unreachable")),
        "{v}"
    );
    assert!(kh.exists());

    // A console that never answers runs out the prepare timeout.
    let env = s.with(&[("FAKE_GUEST_BOOT", "60")]);
    s.instance("f");
    let (_, v) = s.q_env(&["start", "f", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let t = Instant::now();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "3"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (7, Some("serial_not_ready")),
        "{v}"
    );
    assert!(t.elapsed() < Duration::from_secs(10));
    // Guest commands need a running session.
    let (_, v) = s.q(&["reserve", "f"]);
    let reserved = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["exec", &reserved, "--", "true"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("session_not_running")));
}

/// Typing before the guest's getty has the UART can deafen the console for the
/// whole boot, so `access prepare` waits for the prompt first.
#[test]
fn prepare_types_nothing_before_the_prompt() {
    let s = S::new();
    let env = s.with(&[("FAKE_GUEST_BOOT", "6"), ("FAKE_GUEST_DEAF", "1")]);
    s.instance("early");
    let (_, v) = s.q_env(&["start", "early", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
}

/// The old boot's prompt is the last thing on the console until the new kernel
/// says something, and what is typed in between lands before the new getty.
#[test]
fn prepare_during_a_reboot_types_nothing_before_the_new_prompt() {
    let s = S::new();
    let env = s.with(&[
        ("FAKE_GUEST_BOOT", "4"),
        ("FAKE_GUEST_SHUTDOWN", "4"),
        ("FAKE_GUEST_DEAF", "16"),
    ]);
    s.instance("again");
    let (_, v) = s.q_env(&["start", "again", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
    let first = v["result"]["boot_id"].clone();
    assert_eq!(s.q(&["exec", &id, "--", "reboot"]).0, 0);
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(record(&s, &id)["resets"], 0);
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "40"]);
    assert_eq!(code, 0, "{v}");
    assert_ne!(v["result"]["boot_id"], first);
    let r = record(&s, &id);
    assert_eq!(r["resets"], 1);
    assert!(r["reset_log"].as_u64().unwrap() > 0, "{r}");
}

/// A guest on its way down can let SSH in once more. Access is for the next boot
/// then, not for the one that is over.
#[test]
fn prepare_goes_on_to_the_next_boot() {
    // While it is being set up, and while it is only confirmed.
    for asked in [1, 2] {
        let s = S::new();
        let state = s.root.path().join("guest.json");
        std::fs::write(&state, json!({ "diag_reboots": asked }).to_string()).unwrap();
        let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
        s.instance("down");
        let (_, v) = s.q_env(&["start", "down", "--audio-backend", "none"], &env);
        let id = v["result"]["id"].as_str().unwrap().to_string();
        for n in 1..=asked {
            let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "120"]);
            assert_eq!(code, 0, "{v}");
            let r = record(&s, &id);
            assert_eq!(r["resets"], u32::from(n == asked), "{r}");
            assert_eq!(r["access"]["journal"], "virtio", "{r}");
            let boots = r["boots"].as_array().unwrap();
            assert_eq!(r["access"]["boot_id"], boots.last().unwrap()["boot_id"], "{r}");
            let (code, v) = s.q(&["exec", &id, "--", "true"]);
            assert_eq!(code, 0, "{v}");
        }
    }
}

/// A kernel message on any line of the answer costs at most another try.
#[test]
fn prepare_survives_kernel_messages() {
    for noise in ["begin", "end", "key,status"] {
        let s = S::new();
        let env = s.with(&[("FAKE_GUEST_NOISE", noise)]);
        s.instance("noisy");
        let (_, v) = s.q_env(&["start", "noisy", "--audio-backend", "none"], &env);
        let id = v["result"]["id"].as_str().unwrap().to_string();
        let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "30"]);
        assert_eq!(code, 0, "{noise}: {v}");
        let known = std::fs::read_to_string(v["result"]["access"]["known_hosts"].as_str().unwrap()).unwrap();
        assert!(known.trim_end().ends_with("FAKEFAKEFAKEFAKE"), "{noise}: {known}");
    }
}

/// ssh stays open for what a command left running. The command has ended.
#[test]
fn exec_returns_when_the_command_has() {
    let s = S::new();
    let id = prepared(&s, "daemon");
    let started = std::time::Instant::now();
    let (code, v) = s.q(&["exec", &id, "--timeout", "60", "--", "fake-daemon"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (5, Some("guest_exit_nonzero")),
        "{v}"
    );
    let d = &v["error"]["details"];
    assert_eq!((&d["exit_code"], &d["stdout"]), (&json!(3), &json!("done\n")), "{v}");
    let out = std::process::Command::new(common::qengine())
        .env_clear()
        .envs(s.root.base_env())
        .envs(&s.env)
        .args([
            "--root",
            s.root.path().to_str().unwrap(),
            "exec",
            &id,
            "--",
            "fake-daemon",
        ])
        .output()
        .unwrap();
    assert_eq!((out.status.code(), &out.stdout[..]), (Some(5), &b"done\n"[..]));
    assert!(started.elapsed() < Duration::from_secs(30));
    // One that is out of time says what it had.
    let (code, v) = s.q(&["exec", &id, "--timeout", "2", "--", "fake-linger"]);
    assert_eq!((code, v["error"]["code"].as_str()), (7, Some("guest_command_timeout")));
    assert_eq!(v["error"]["details"]["stdout"], "up\n", "{v}");
}

/// The entries of a stream by cursor, and how many lines are not one.
fn cursors(stream: &std::path::Path) -> (Vec<String>, usize) {
    let text = std::fs::read_to_string(stream).unwrap();
    let all: Vec<Option<String>> = text
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| Some(serde_json::from_str::<Value>(l).ok()?["__CURSOR"].as_str()?.to_string()))
        .collect();
    let broken = all.iter().filter(|c| c.is_none()).count();
    (all.into_iter().flatten().collect(), broken)
}

fn each_once(stream: &std::path::Path) {
    let (mut all, broken) = cursors(stream);
    let n = all.len();
    all.sort();
    all.dedup();
    assert_eq!((all.len(), broken), (n, 0), "two writers in {}", stream.display());
}

/// The unit that writes to the port may run although nobody heard so, and a
/// follower beside it would write the same journal into the same file.
#[test]
fn the_journal_stream_has_one_writer() {
    let s = S::new();
    let state = s.root.path().join("guest-state.json");
    std::fs::write(&state, r#"{ "diag_dropped": true }"#).unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    s.instance("w");
    let (_, v) = s.q_env(&["start", "w", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["journal"], "virtio");
    std::thread::sleep(Duration::from_secs(4));
    let stream = PathBuf::from(record(&s, &id)["paths"]["journal_stream"].as_str().unwrap());
    assert!(!cursors(&stream).0.is_empty());
    each_once(&stream);
}

#[test]
fn a_cut_journal_is_no_clean_history() {
    let s = S::new();
    let state = s.root.path().join("guest-state.json");
    std::fs::write(&state, r#"{ "journal_cut": true }"#).unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    s.instance("cut");
    let (_, v) = s.q_env(&["start", "cut", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["access", "prepare", &id, "--timeout", "20"]);
    let (code, v) = s.q(&["health", &id, "--observe", "1", "--require", "quit_history"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (5, Some("requirement_unmet")),
        "{v}"
    );
    let text = v.to_string();
    assert!(text.contains("journal_incomplete"), "{v}");
}

/// A journal that does not come in time leaves what did, and time for the rest.
#[test]
fn collect_goes_on_after_a_slow_journal() {
    let s = S::new();
    let state = s.root.path().join("guest-state.json");
    std::fs::write(&state, r#"{ "journal_hangs": true }"#).unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    s.instance("slow");
    let (_, v) = s.q_env(&["start", "slow", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["access", "prepare", &id, "--timeout", "20"]);
    s.q(&["exec", &id, "--", "fake-engine-quit", "Bogus"]);
    let out = s.root.path().join("out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    let items = v["result"]["items"].as_array().unwrap();
    let live = items.iter().find(|i| i["name"] == "journal.jsonl").unwrap();
    assert_eq!(live["status"], "truncated", "{v}");
    let kept = std::fs::read(out.join("journal.jsonl")).unwrap();
    assert_eq!(live["bytes"], kept.len());
    assert!(!kept.is_empty());
    let read = |n: &str| -> Value { serde_json::from_slice(&std::fs::read(out.join(n)).unwrap()).unwrap() };
    let q = read("quit-reasons.json");
    assert_eq!(
        (&q["quit_file"]["content"], &q["coverage"]["journal"]),
        (&json!("Bogus"), &json!("live_truncated"))
    );
    assert!(q["live_app"]["pid"].is_i64(), "{q}");
    assert!(
        q["coverage"]["gaps"].to_string().contains("did not arrive whole"),
        "{q}"
    );
    assert_eq!(read("identity.json")["guest"]["status"], "asked");
    // The stream has what was cut off.
    let text = std::fs::read_to_string(out.join("journal.txt")).unwrap();
    assert!(text.contains("Unknown quit reason"), "{text}");
}

#[test]
fn health_requires_one_stable_engine() {
    let s = S::new();
    let state = s.root.path().join("guest-state.json");
    std::fs::write(&state, "{}").unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    s.instance("g");
    let (_, v) = s.q_env(&["start", "g", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["access", "prepare", &id, "--timeout", "20"]);

    let (code, v) = s.q(&[
        "health",
        &id,
        "--observe",
        "2",
        "--interval-ms",
        "500",
        "--require-stable-engine",
    ]);
    assert_eq!(code, 0, "{v}");
    let obs = v["result"]["observations"].as_array().unwrap();
    let by = |n: &str| obs.iter().find(|o| o["name"] == n).unwrap().clone();
    assert_eq!(by("vm")["status"], "ok");
    assert_eq!(by("vm")["source"], "qmp");
    assert_eq!(by("guest_access")["status"], "ok");
    let e = by("engine_process");
    assert_eq!(e["status"], "ok", "{e}");
    assert_eq!(e["detail"]["identity"]["exe"], "/usr/Engine/Engine");
    assert_eq!(e["detail"]["main_pid"], 400);
    assert!(e["detail"]["samples"].as_array().unwrap().len() >= 4);
    assert!(e["age_ms"].is_u64());
    assert_eq!(by("quit_history")["status"], "ok");
    assert_eq!(by("ui_responsiveness")["status"], "unsupported");
    assert_eq!(by("visible_ui")["status"], "not_observed");
    assert_eq!(record(&s, &id)["engines"].as_array().unwrap().len(), 1);

    for (bad, why, midway) in [
        (r#"{"engine": false}"#, "no Engine process", false),
        (r#"{"n_restarts": 1}"#, "1 restarts", false),
        // A restarted Engine that reused the PID: only the start time differs.
        (r#"{"engine_start": 999}"#, "Engine replaced", true),
    ] {
        std::fs::write(&state, if midway { "{}" } else { bad }).unwrap();
        let (st, bad) = (state.clone(), bad.to_string());
        let flip = std::thread::spawn(move || {
            if midway {
                std::thread::sleep(Duration::from_millis(700));
                std::fs::write(st, bad).unwrap();
            }
        });
        let (code, v) = s.q(&[
            "health",
            &id,
            "--observe",
            "2",
            "--interval-ms",
            "300",
            "--require-stable-engine",
        ]);
        flip.join().unwrap();
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (5, Some("engine_unstable")),
            "{why}: {v}"
        );
        assert!(v["error"]["message"].as_str().unwrap().contains(why), "{why}: {v}");
    }
    // Old systemd without NRestarts: the journal's starts of the unit count.
    std::fs::write(&state, r#"{"no_nrestarts": true}"#).unwrap();
    let (code, v) = s.q(&["health", &id, "--observe", "1", "--require-stable-engine"]);
    assert_eq!(code, 0, "{v}");
    let e = v["result"]["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "engine_process")
        .unwrap()
        .clone();
    assert_eq!(e["detail"]["restarts_source"], "journal", "{e}");
    // A journal that no longer has them says nothing about restarts.
    std::fs::write(&state, r#"{"no_nrestarts": true, "starts_lost": true}"#).unwrap();
    let (code, v) = s.q(&["health", &id, "--observe", "1", "--require-stable-engine"]);
    assert_eq!((code, v["error"]["code"].as_str()), (5, Some("engine_unstable")), "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("unknown restarts"),
        "{v}"
    );
    // Early SC5000 runs Engine from jp07.service, which is found unasked.
    std::fs::write(&state, r#"{"unit": "jp07.service"}"#).unwrap();
    let (code, v) = s.q(&["health", &id, "--observe", "1"]);
    assert_eq!(code, 0, "{v}");
    let unit = v["result"]["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == "engine_process")
        .unwrap()["detail"]["unit"]
        .clone();
    assert_eq!(unit, "jp07.service");
    // Without the requirement, the same window is reported, not failed.
    std::fs::write(&state, r#"{"n_restarts": 2}"#).unwrap();
    let (code, v) = s.q(&["health", &id, "--observe", "1"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["stable_engine"], false);
}

fn png_size(path: &str) -> (u32, u32) {
    let b = std::fs::read(path).unwrap();
    assert!(b.starts_with(b"\x89PNG\r\n\x1a\n"));
    (
        u32::from_be_bytes(b[16..20].try_into().unwrap()),
        u32::from_be_bytes(b[20..24].try_into().unwrap()),
    )
}

#[test]
fn screenshots() {
    let s = S::new();
    let id = started(&s, "h", &[]);
    let out = s.root.path().join("shots");
    for method in ["qmp", "rfb", "auto"] {
        let path = out.join(format!("{method}.png"));
        let (code, v) = s.q(&["screenshot", &id, path.to_str().unwrap(), "--method", method]);
        assert_eq!(code, 0, "{method}: {v}");
        assert_eq!(png_size(path.to_str().unwrap()), (4, 2));
        let r = &v["result"];
        assert_eq!((r["width"].as_u64(), r["height"].as_u64()), (Some(4), Some(2)));
        assert_eq!(r["stats"]["sampled_colors"], 8, "{method}: {v}");
        assert_eq!(r["stats"]["nonblack_fraction"], 0.875);
    }
    // A head the GPU lacks is refused before QEMU sees it.
    let (code, v) = s.q(&["screenshot", &id, out.join("h.png").to_str().unwrap(), "--head", "1"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_head")), "{v}");
    // vnc, not egl-vnc, so auto takes QMP.
    let (_, v) = s.q(&["screenshot", &id, out.join("x.png").to_str().unwrap()]);
    assert_eq!(v["result"]["method"], "qmp");
    s.q(&["stop", &id, "--force"]);
    let (code, v) = s.q(&["screenshot", &id, out.join("y.png").to_str().unwrap()]);
    assert_eq!((code, v["error"]["code"].as_str()), (5, Some("session_ended")));
}

#[test]
fn poweroff_from_the_guest_keeps_diagnostics() {
    let s = S::new();
    let id = prepared(&s, "i");
    let (code, v) = s.q(&["wait", &id, "--until", "engine-running", "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    let out = s.root.path().join("before");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    assert!(out.join("journal.jsonl").exists() && out.join("journal.txt").exists());
    let q: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(q["coverage"]["journal"], "live");
    assert_eq!(q["quit_file"]["state"], "missing");
    assert_eq!(q["coverage"]["launcher"], "logs_quit_reasons");

    let (code, v) = s.q(&["exec", &id, "--", "fake-engine-quit", "Poweroff"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = s.q(&["wait", &id, "--until", "exited", "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    let r = record(&s, &id);
    assert_eq!(r["state"], "exited");
    assert_eq!(r["exit"]["code"], 0);
    assert_eq!(r["exit"]["after_stop"], false);
    assert_eq!(r["guest_shutdown"]["data"]["reason"], "guest-shutdown");

    // Collected after the VM is gone, from what streamed out while it ran.
    let out = s.root.path().join("after");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["missing"][0]["reason"], "session_not_running");
    let q: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(q["coverage"]["journal"], "stream_only");
    let events = q["events"].as_array().unwrap();
    let quit = events
        .iter()
        .find(|e| e["kind"] == "quit_reason")
        .expect("the quit reason");
    assert_eq!(quit["reason"], "Poweroff");
    assert_eq!(quit["source"], "launcher");
    assert_eq!(quit["engine_pid"], 421);
    assert!(quit["at"].is_string() && quit["boot_id"].is_string());
    assert!(events.iter().any(|e| e["reason"] == "Powering off."));
    assert_eq!(q["qmp_events"].as_array().unwrap().last().unwrap()["event"], "SHUTDOWN");
    assert_eq!(q["qemu_exit"]["code"], 0);
    for f in [
        "serial.log",
        "session.json",
        "qmp-events.jsonl",
        "journal-stream.jsonl",
        "collect.json",
    ] {
        assert!(out.join(f).exists(), "{f}");
    }
    // Stop after that is still fine.
    let (code, _) = s.q(&["stop", &id]);
    assert_eq!(code, 0);
}

#[test]
fn reboot_starts_a_new_boot_in_the_same_session() {
    let s = S::new();
    let id = prepared(&s, "j");
    let first = record(&s, &id)["access"]["boot_id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["exec", &id, "--", "reboot"]);
    assert_eq!(code, 0, "{v}");
    wait_for("the reset", 10, || record(&s, &id)["resets"] == 1);
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["started_sshd"], true);
    let second = v["result"]["boot_id"].as_str().unwrap().to_string();
    assert_ne!(first, second);
    let r = record(&s, &id);
    assert_eq!(r["observed"]["effective_state"], "running");
    assert_eq!(r["boots"].as_array().unwrap().len(), 2);
    // Quit reasons belong to the boot they happened in.
    s.q(&["exec", &id, "--", "fake-engine-quit", "Bogus"]);
    let out = s.root.path().join("c");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    let q: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    let unknown = q["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "unknown_reason")
        .unwrap()
        .clone();
    assert_eq!(unknown["reason"], "Bogus");
    assert_eq!(unknown["boot_id"], second.replace('-', "").as_str());
    assert_eq!(q["quit_file"]["content"], "Bogus");
    assert_eq!(q["quit_file"]["provisional"], true);

    // The same directory again, for a session with no journal of its own:
    // the files left there are not taken for its history.
    let (_, v) = s.q(&["reserve", "j"]);
    let other = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["collect", &other, "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["quit_events"], 0);
    let q: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(q["coverage"]["journal"], "none");
}

/// The diagnostics port's stream ends at the cap, once and for as long as the
/// QEMU runs, and quit coverage says from when.
#[test]
fn the_journal_stream_ends_at_its_cap() {
    let s = S::new();
    s.instance("jc");
    // Refused at first, and tried again.
    let refuse = s.root.path().join("refuse");
    std::fs::write(&refuse, "1").unwrap();
    let env = s.with(&[
        ("QENGINE_TEST_JOURNAL_CAP", "3000"),
        ("FAKE_QEMU_CHARDEV", refuse.to_str().unwrap()),
    ]);
    let (code, v) = s.q_env(&["start", "jc", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    let r = record(&s, &id);
    let stream = PathBuf::from(r["paths"]["journal_stream"].as_str().unwrap());
    let size = || std::fs::metadata(&stream).unwrap().len();
    let quit = || assert_eq!(s.q(&["exec", &id, "--", "fake-engine-quit", "Bogus"]).0, 0);
    let gap = |out: &str| {
        let out = s.root.path().join(out);
        let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap()]);
        assert_eq!(code, 0, "{v}");
        let q: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
        let gaps = q["coverage"]["gaps"].as_array().unwrap().clone();
        gaps.iter()
            .find(|g| g.as_str().unwrap().contains("journal stream ended"))
            .cloned()
    };
    assert!(size() < 3000 && r["journal_cut"].is_null());
    assert_eq!(gap("before"), None);
    while size() < 3000 {
        quit();
    }
    wait_for("the cut", 15, || !record(&s, &id)["journal_cut"].is_null());
    let cut = record(&s, &id)["journal_cut"].clone();
    let ended = size();
    assert!(cut["bytes"].as_u64().unwrap() >= 3000, "{cut}");
    quit();
    let (code, v) = s.q(&["exec", &id, "--", "reboot"]);
    assert_eq!(code, 0, "{v}");
    wait_for("the reset", 10, || record(&s, &id)["resets"] == 1);
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    quit();
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(size(), ended, "the stream went on");
    let r = record(&s, &id);
    assert_eq!(r["journal_cut"], cut);
    let events = std::fs::read_to_string(r["paths"]["events_log"].as_str().unwrap()).unwrap();
    assert_eq!(events.matches("FAKE_CHARDEV").count(), 2, "{events}");
    let text = gap("after").expect("a gap");
    assert!(text.as_str().unwrap().contains(cut["at"].as_str().unwrap()), "{text}");
}

/// Every command to its end though nobody reads what it says: the same exit
/// codes, no panic, and sessions as they are otherwise.
#[test]
fn nobody_reads_the_output() {
    let s = S::new();
    s.instance("a");
    let run = |args: &[&str], out: std::process::Stdio, err: std::process::Stdio| {
        let o = std::process::Command::new(common::qengine())
            .env_clear()
            .envs(s.root.base_env())
            .envs(&s.env)
            .arg("--root")
            .arg(s.root.path())
            .args(args)
            .stdout(out)
            .stderr(err)
            .output()
            .unwrap();
        (o.status.code(), String::from_utf8(o.stderr).unwrap())
    };
    let quiet = |args: &[&str]| {
        let (code, said) = run(args, common::unread(), std::process::Stdio::piped());
        assert_eq!((code, said.as_str()), (Some(0), ""), "{args:?}");
        // As with `2>&1 | head`.
        assert_eq!(run(args, common::unread(), common::unread()).0, Some(0), "{args:?}");
    };
    quiet(&["product", "list"]);
    quiet(&["--json", "product", "list"]);
    quiet(&["inspect", "a"]);
    assert_eq!(run(&["inspect", "b"], common::unread(), common::unread()).0, Some(2));
    assert_eq!(run(&["inspct"], common::unread(), common::unread()).0, Some(2));

    // Started, and as whole as any other: its record says so and it stops.
    let start = ["start", "a", "--ephemeral", "--audio-backend", "none"];
    assert_eq!(run(&start, common::unread(), common::unread()).0, Some(0));
    let (_, v) = s.q(&["session", "list"]);
    let list = v["result"]["sessions"].as_array().unwrap();
    assert_eq!((list.len(), list[0]["state"].as_str()), (1, Some("running")), "{v}");
    let id = list[0]["id"].as_str().unwrap().to_string();
    quiet(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(record(&s, &id)["access"]["method"], "session_sshd");
    quiet(&["health", &id, "--observe", "0"]);
    assert_eq!(run(&["stop", &id], common::unread(), common::unread()).0, Some(0));
    assert_eq!(record(&s, &id)["state"], "exited");
    assert!(!locked(&s.lock("a")));

    // A reader that left is one thing, a result that did not arrive another.
    if let Ok(full) = std::fs::OpenOptions::new().write(true).open("/dev/full") {
        let (code, said) = run(&["product", "list"], full.into(), std::process::Stdio::piped());
        assert_eq!(code, Some(1));
        assert!(said.starts_with("error[output_failed]"), "{said}");
    }
}

/// The guest's command ends when nobody reads it any more, as it would in a
/// pipe here, and nothing is said of it.
#[test]
fn exec_ends_with_its_reader() {
    let s = S::new();
    let id = prepared(&s, "a");
    ssh_as_a_shell(&s);
    let mut child = exec_with(&s, &id, "while echo line; do :; done", std::process::Stdio::piped());
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(out.status.code(), Some(8));

    // One that ends by itself keeps its status, however little of it was read.
    let mut child = exec_with(&s, &id, "sleep 0.5; echo a; exit 3", std::process::Stdio::piped());
    drop(child.stdout.take());
    assert_eq!(child.wait().unwrap().code(), Some(5));
    assert_eq!(record(&s, &id)["state"], "running");
}

/// Output a full disk did not take is a failure, whatever the command's status.
#[cfg(target_os = "linux")]
#[test]
fn exec_says_when_its_output_was_lost() {
    let s = S::new();
    let id = prepared(&s, "a");
    ssh_as_a_shell(&s);
    for script in ["echo a", "echo a; exit 3", "while echo line; do :; done"] {
        let full = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let out = exec_with(&s, &id, script, full.into()).wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("could not be written to stdout"), "{script}: {said}");
        assert_eq!(out.status.code(), Some(1), "{script}");
    }
}

fn exec_here(s: &S, id: &str, script: &str) -> std::process::Child {
    exec_with(s, id, script, std::process::Stdio::null())
}

/// ssh as a shell that runs what it is given here, so output comes as written.
fn ssh_as_a_shell(s: &S) {
    let made = std::process::Command::new("sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\nfor c; do :; done\nexec sh -c "$c"\n' > "$1.new" && chmod 755 "$1.new" && mv "$1.new" "$1""#,
            "sh",
        ])
        .arg(s.root.path().join("bin/ssh"))
        .status();
    assert!(made.unwrap().success());
}

fn exec_with(s: &S, id: &str, script: &str, stdout: std::process::Stdio) -> std::process::Child {
    std::process::Command::new(common::qengine())
        .env_clear()
        .envs(s.root.base_env())
        .envs(&s.env)
        .args([
            "--root",
            s.root.path().to_str().unwrap(),
            "exec",
            id,
            "--",
            "sh",
            "-c",
            script,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn exec_shows_stderr_as_it_is_written() {
    use std::io::Read;
    let s = S::new();
    let id = prepared(&s, "st");
    ssh_as_a_shell(&s);
    let go = s.root.path().join("go");
    // A prompt without a newline, then nothing until it was seen.
    let script = format!(
        "printf 'sure? ' >&2; while [ ! -e {} ]; do sleep 0.05; done; echo yes >&2; exit 3",
        go.display()
    );
    let mut child = exec_here(&s, &id, &script);
    let mut err = child.stderr.take().unwrap();
    let mut first = [0u8; 6];
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        err.read_exact(&mut first).unwrap();
        tx.send(first).unwrap();
        let mut rest = String::new();
        err.read_to_string(&mut rest).unwrap();
        rest
    });
    let seen = rx.recv_timeout(Duration::from_secs(20));
    std::fs::write(&go, "").unwrap();
    assert_eq!(&seen.expect("the prompt was held back"), b"sure? ");
    let rest = reader.join().unwrap();
    assert!(rest.starts_with("yes\nerror[guest_exit_nonzero]"), "{rest}");
    assert_eq!(child.wait().unwrap().code(), Some(5));

    // Whoever read it left. The command runs on and its status still counts.
    std::fs::remove_file(&go).unwrap();
    let done = s.root.path().join("done");
    let script = format!(
        "while [ ! -e {} ]; do sleep 0.05; done; for i in 1 2 3; do echo $i >&2; sleep 0.1; done; : > {}; exit 3",
        go.display(),
        done.display()
    );
    let mut child = exec_here(&s, &id, &script);
    drop(child.stderr.take());
    std::fs::write(&go, "").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(5));
    assert!(done.exists(), "the command was cut short");
}

#[test]
fn collect_works_on_what_exists() {
    let s = S::new();
    s.instance("k");
    let (_, v) = s.q(&["reserve", "k"]);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let out = s.root.path().join("out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "5"]);
    assert_eq!(code, 0, "{v}");
    let items = v["result"]["items"].as_array().unwrap();
    let st = |n: &str| items.iter().find(|i| i["name"] == n).unwrap()["status"].clone();
    assert_eq!(st("session.json"), "copied");
    assert_eq!(st("serial.log"), "missing");
    assert!(out.join("quit-reasons.json").exists() && out.join("collect.json").exists());

    // Never into session storage, and never through a link at an output name.
    let state = s.root.path().join("state").join(&id);
    let (code, v) = s.q(&["collect", &id, "--out", state.to_str().unwrap()]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("out_in_session_storage")));
    let victim = s.root.path().join("victim.json");
    std::fs::write(&victim, "keep").unwrap();
    let linked = s.root.path().join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(&victim, linked.join("session.json")).unwrap();
    let (code, _) = s.q(&["collect", &id, "--out", linked.to_str().unwrap()]);
    assert_eq!(code, 0);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    assert!(!linked.join("session.json").is_symlink());

    // A started session without access: everything but the journal.
    let id = started(&s, "k", &[]);
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "5"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["missing"][0]["reason"], "access_not_prepared");
}

/// A guest without the diagnostics port has its journal followed over SSH by
/// the supervisor instead.
#[test]
fn journal_over_ssh_without_the_port() {
    let s = S::new();
    let env = s.with(&[("FAKE_GUEST_NO_DIAG", "1")]);
    s.instance("l");
    let (_, v) = s.q_env(&["start", "l", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["journal"], "ssh");
    let stream = PathBuf::from(record(&s, &id)["paths"]["journal_stream"].as_str().unwrap());
    wait_for("the followed journal", 15, || {
        std::fs::read_to_string(&stream).is_ok_and(|t| t.contains("Started Engine."))
    });
    // The next boot's, once access is prepared for it, and nothing twice.
    assert_eq!(s.q(&["exec", &id, "--", "reboot"]).0, 0);
    wait_for("the reset", 10, || record(&s, &id)["resets"] == 1);
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!((code, v["result"]["journal"].as_str()), (0, Some("ssh")), "{v}");
    let boot = v["result"]["boot_id"].as_str().unwrap().replace('-', "");
    wait_for("the second boot's journal", 15, || {
        std::fs::read_to_string(&stream).is_ok_and(|t| t.contains(&boot))
    });
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!((code, v["result"]["journal"].as_str()), (0, Some("ssh")), "{v}");
    std::thread::sleep(Duration::from_secs(4));
    each_once(&stream);
}

/// The guest's own sshd, with a key it already accepts: nothing is started.
#[test]
fn existing_access_starts_nothing() {
    let s = S::new();
    let env = s.with(&[("FAKE_GUEST_SSH_OPEN", "1")]);
    s.instance("m");
    let (_, v) = s.q_env(&["start", "m", "--audio-backend", "none"], &env);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let key = s.root.path().join("mykey");
    std::fs::write(&key, "private").unwrap();
    std::fs::write(key.with_extension("pub"), "ssh-ed25519 AAAAmine me").unwrap();
    let (code, v) = s.q(&["access", "probe", &id, "--identity", key.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["ssh"]["accepted"], true);
    let (code, v) = s.q(&["access", "prepare", &id, "--identity", key.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["method"], "existing");
    assert_eq!(v["result"]["started_sshd"], false);
    assert_eq!(v["result"]["access"]["host_key_pinned"], false);
    let serial = record(&s, &id)["paths"]["serial_log"].as_str().unwrap().to_string();
    assert!(
        !std::fs::read_to_string(serial).unwrap().contains("authorized_keys"),
        "the console was used"
    );
}

/// Legacy Engine draws only to its own VNC server, so auto takes that one,
/// asking for the cursor as Qt's server needs.
#[test]
fn legacy_engine_vnc() {
    let s = S::new();
    s.root.add_fixture("legacy-engine-armhf", "n");
    let (ssh, vnc, evnc) = (common::free_port(), common::free_port(), common::free_port());
    let p = s.root.instance_dir("n").join("instance.env");
    let text = std::fs::read_to_string(&p)
        .unwrap()
        .replace("SSH_PORT=2242", &format!("SSH_PORT={ssh}"))
        .replace("VNC_DISPLAY=42", &format!("VNC_DISPLAY={}", vnc - 5900))
        .replace("ENGINE_VNC_PORT=6042", &format!("ENGINE_VNC_PORT={evnc}"));
    std::fs::write(p, text).unwrap();
    let (code, v) = s.q(&["start", "n", "--ephemeral", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        v["result"]["endpoints"]["engine_vnc"],
        format!("127.0.0.1:{evnc}").as_str()
    );
    let out = s.root.path().join("legacy.png");
    let (code, v) = s.q(&["screenshot", &id, out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["method"], "engine_vnc");
    assert_eq!(png_size(out.to_str().unwrap()), (4, 2));
    let (code, v) = s.q(&["screenshot", &id, out.to_str().unwrap(), "--head", "1"]);
    assert_eq!((code, v["error"]["code"].as_str()), (3, Some("head_unsupported")));
}

/// A session of another family, on the same small guest.
fn family(s: &S, name: &str, device: &str, arch: &str, state: &str) -> (String, PathBuf) {
    family_with(s, name, device, arch, state, None)
}

/// The same, of a build with this manifest.
fn family_with(
    s: &S,
    name: &str,
    device: &str,
    arch: &str,
    state: &str,
    manifest: Option<&Value>,
) -> (String, PathBuf) {
    let path = s.root.path().join(format!("{name}-state.json"));
    std::fs::write(&path, state).unwrap();
    s.instance(name);
    let conf = s.root.instance_dir(name).join("instance.env");
    let text = std::fs::read_to_string(&conf)
        .unwrap()
        .replace("DEVICE=engine", &format!("DEVICE={device}"))
        .replace("ARCH=arm64", &format!("ARCH={arch}"))
        .replace("-generic-arm64", &format!("-generic-{arch}"))
        .replace("PRODUCT_CODE=JP24", "PRODUCT_CODE=")
        .replace("MONTERO=1", "MONTERO=0");
    std::fs::write(conf, text).unwrap();
    if let Some(m) = manifest {
        std::fs::write(s.root.instance_dir(name).join("build-info.json"), m.to_string()).unwrap();
    }
    let env = s.with(&[("FAKE_GUEST_STATE", path.to_str().unwrap())]);
    let (code, v) = s.q_env(&["start", name, "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    (id, path)
}

fn prepare(s: &S, id: &str) -> Value {
    let (code, v) = s.q(&["access", "prepare", id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    v["result"].clone()
}

fn observation(report: &Value, name: &str) -> Value {
    report["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {report}"))
        .clone()
}

const SAMPLE: &str = r#"{"unit": "ac50.service", "procs": ["534 3100 /usr/bin/MPC Sample"]}"#;

/// Every family with an application recorded gets the same check, from its own
/// unit and by the whole path of its executable, a space in it included.
#[test]
fn any_family_has_a_stable_application() {
    let s = S::new();
    for (name, device, arch, state, unit, exe) in [
        (
            "mpc",
            "mpc",
            "arm64",
            r#"{"unit": "acvs.service", "procs": ["571 90 /usr/bin/crashpad_handler", "560 80 /usr/bin/MPC"]}"#,
            "acvs.service",
            "/usr/bin/MPC",
        ),
        (
            "mpc2",
            "mpc",
            "armhf",
            r#"{"unit": "inmusic-mpc.service", "procs": ["551 80 /usr/bin/systemd-inhibit", "560 80 /usr/bin/MPC"]}"#,
            "inmusic-mpc.service",
            "/usr/bin/MPC",
        ),
        (
            "sample",
            "mpc-sample",
            "arm64",
            SAMPLE,
            "ac50.service",
            "/usr/bin/MPC Sample",
        ),
        (
            "vx5",
            "headrush",
            "arm64",
            r#"{"unit": "HV03.service", "procs": ["560 80 /usr/bin/HV03"]}"#,
            "HV03.service",
            "/usr/bin/HV03",
        ),
        (
            "engine",
            "engine",
            "arm64",
            "{}",
            "engine.service",
            "/usr/Engine/Engine",
        ),
    ] {
        let (id, _) = family(&s, name, device, arch, state);
        prepare(&s, &id);
        let (code, v) = s.q(&["wait", &id, "--until", "app-running", "--timeout", "10"]);
        assert_eq!(code, 0, "{name}: {v}");
        assert_eq!(v["result"]["app"]["exe"], exe);
        assert_eq!(v["result"]["probe"]["unit"], unit);
        let (code, v) = s.q(&[
            "health",
            &id,
            "--observe",
            "1",
            "--interval-ms",
            "300",
            "--require-stable-app",
        ]);
        assert_eq!(code, 0, "{name}: {v}");
        let r = &v["result"];
        assert_eq!(
            (&r["stable_app"], &r["family"]),
            (&Value::Bool(true), &Value::from(device))
        );
        let a = observation(r, "app_process");
        assert_eq!(
            (&a["status"], &a["detail"]["unit"]),
            (&Value::from("ok"), &Value::from(unit))
        );
        assert_eq!(a["detail"]["identity"]["exe"], exe);
        assert_eq!(a["detail"]["samples"][0]["app"]["exe"], exe);
        let engine = observation(r, "engine_process");
        let seen = record(&s, &id);
        assert_eq!(seen["applications"][0]["exe"], exe);
        if device == "engine" {
            assert_eq!(
                (&engine["status"], &r["stable_engine"]),
                (&Value::from("ok"), &Value::Bool(true))
            );
            assert_eq!(engine["detail"]["samples"][0]["engine"]["exe"], exe);
            assert!(engine["detail"]["samples"][0].get("app").is_none());
            assert_eq!(seen["engines"][0]["exe"], exe);
        } else {
            assert_eq!(
                (&engine["status"], &r["stable_engine"]),
                (&Value::from("unsupported"), &Value::Null)
            );
            for o in ["mods", "health_collector", "ui_responsiveness", "initialization"] {
                assert_eq!(observation(r, o)["status"], "unsupported", "{name} {o}");
            }
            assert_eq!(seen["engines"], serde_json::json!([]));
        }
        s.q(&["stop", &id, "--force"]);
    }
}

/// A wait that starts before any of the family's units is loaded looks for them
/// again, rather than settling on the first.
#[test]
fn a_unit_loaded_during_the_wait_is_found() {
    let s = S::new();
    let (id, state) = family(&s, "late", "mpc", "armhf", r#"{"unit": "other.service", "procs": []}"#);
    prepare(&s, &id);
    let flip = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        let up = r#"{"unit": "inmusic-mpc.service", "procs": ["560 80 /usr/bin/MPC"]}"#;
        std::fs::write(state, up).unwrap();
    });
    let (code, v) = s.q(&["wait", &id, "--until", "app-running", "--timeout", "15"]);
    flip.join().unwrap();
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["probe"]["unit"], "inmusic-mpc.service");
}

#[test]
fn an_unstable_application_fails() {
    let s = S::new();
    let (id, state) = family(&s, "sample", "mpc-sample", "arm64", SAMPLE);
    prepare(&s, &id);
    let wrapper = r#"{"unit": "ac50.service", "procs": ["534 3100 /bin/sh", "540 3101 /usr/bin/MPC"]}"#;
    let replaced = r#"{"unit": "ac50.service", "procs": ["534 9900 /usr/bin/MPC Sample"]}"#;
    let restarted = r#"{"unit": "ac50.service", "n_restarts": 1, "procs": ["534 3100 /usr/bin/MPC Sample"]}"#;
    for (bad, why, midway) in [
        (wrapper, "no MPC Sample process in the unit's cgroup", false),
        (restarted, "1 restarts", false),
        (replaced, "MPC Sample replaced by pid 534", true),
        (wrapper, "MPC Sample gone", true),
    ] {
        std::fs::write(&state, if midway { SAMPLE } else { bad }).unwrap();
        let st = state.clone();
        let flip = std::thread::spawn(move || {
            if midway {
                std::thread::sleep(Duration::from_millis(700));
                std::fs::write(st, bad).unwrap();
            }
        });
        let (code, v) = s.q(&[
            "health",
            &id,
            "--observe",
            "2",
            "--interval-ms",
            "300",
            "--require-stable-app",
        ]);
        flip.join().unwrap();
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (5, Some("app_unstable")),
            "{why}: {v}"
        );
        assert!(v["error"]["message"].as_str().unwrap().contains(why), "{why}: {v}");
        assert_eq!(v["error"]["details"]["stable_app"], false);
    }
    // The wrapper alone, its unit active, is not the application running.
    let (code, v) = s.q(&["wait", &id, "--until", "app-running", "--timeout", "2"]);
    assert_eq!((code, v["error"]["code"].as_str()), (7, Some("wait_timeout")), "{v}");
}

/// The probe preloaded into MPC Sample, by what its collector and the guest say.
#[test]
fn a_preloaded_probe_is_reported() {
    let s = S::new();
    let sha = "ab".repeat(32);
    let manifest = |state: &str| {
        let on = state == "effective";
        json!({
            "schema": "qengine.build-info", "schema_version": 1, "build_id": "b1",
            "firmware": { "product_code": "AC50", "architecture": "arm64" },
            "build": { "profile": if on { "ci" } else { "ci-minimal" } },
            "features": {
                "montero": { "effective": false }, "mods": [],
                "health_probes": {
                    "state": state, "kind": "preload", "reason": if on { Value::Null } else { json!("not here") },
                    "library": if on { json!({ "path": "/root/qengine-health.so", "sha256": sha }) } else { Value::Null },
                },
            },
        })
    };
    let guest = |name: &str, m: &Value, collector: Value, library: Value| {
        let path = s.root.path().join(format!("{name}-manifest.json"));
        std::fs::write(&path, m.to_string()).unwrap();
        json!({
            "unit": "ac50.service", "procs": ["534 3100 /usr/bin/MPC Sample"], "engine_pid": 534, "engine_start": 3100,
            "guest_manifest": path, "collector": collector, "library": library,
        })
        .to_string()
    };
    let m = manifest("effective");
    let live = json!({ "app": true });
    let (id, state) = family_with(
        &s,
        "probed",
        "mpc-sample",
        "arm64",
        &guest("probed", &m, live.clone(), json!(sha)),
        Some(&m),
    );
    prepare(&s, &id);
    let health = |id: &str| s.q(&["health", id, "--observe", "2", "--interval-ms", "500"]);
    let (code, v) = health(&id);
    assert_eq!(code, 0, "{v}");
    let ui = observation(&v["result"], "ui_responsiveness");
    assert_eq!(
        (&ui["status"], &ui["source"]),
        (&json!("ok"), &json!("app_probe")),
        "{ui}"
    );
    assert!(ui["detail"]["advanced_by"].as_i64() >= Some(2), "{ui}");
    assert_eq!(ui["detail"]["application"]["pid"], 534);
    let init = observation(&v["result"], "initialization");
    assert_eq!(init["status"], "unsupported");
    let b = observation(&v["result"], "build_identity");
    assert_eq!(
        (&b["status"], &b["detail"]["probe"]["state"]),
        (&json!("ok"), &json!("match")),
        "{b}"
    );
    assert_eq!(observation(&v["result"], "mods")["status"], "unsupported");

    // The UI held, the collector stopped, and another library than the build's.
    for (collector, library, name, status) in [
        (
            json!({ "app": true, "last_rx_age_ms": 9_000, "seq": 5 }),
            json!(sha),
            "ui_responsiveness",
            "stale",
        ),
        (
            json!({ "stopped": true }),
            json!(sha),
            "health_collector",
            "unavailable",
        ),
        (
            json!({ "stopped": true }),
            json!(sha),
            "ui_responsiveness",
            "unavailable",
        ),
        (live.clone(), json!("cd".repeat(32)), "build_identity", "failed"),
        (live.clone(), Value::Null, "build_identity", "failed"),
    ] {
        std::fs::write(&state, guest("probed", &m, collector.clone(), library)).unwrap();
        let (_, v) = health(&id);
        let r = if v["status"] == "ok" {
            &v["result"]
        } else {
            &v["error"]["details"]
        };
        assert_eq!(observation(r, name)["status"], status, "{collector}: {v}");
    }

    // A look at the unit that fails, as a slow guest's does, is not an application
    // that is gone. One that is gone is said to be.
    for (key, value, reason) in [
        ("unit_fails", json!(true), "application_not_observed"),
        ("procs_incomplete", json!(true), "application_not_observed"),
        ("procs", json!([]), "no_live_application"),
        ("active", json!(false), "no_live_application"),
    ] {
        let mut g: Value = serde_json::from_str(&guest("probed", &m, live.clone(), json!(sha))).unwrap();
        // MPC is not among those that could be read.
        if key == "procs_incomplete" {
            g["procs"] = json!([]);
        }
        g[key] = value;
        std::fs::write(&state, g.to_string()).unwrap();
        let (_, v) = health(&id);
        let r = if v["status"] == "ok" {
            &v["result"]
        } else {
            &v["error"]["details"]
        };
        let ui = observation(r, "ui_responsiveness");
        assert_eq!(
            (&ui["status"], &ui["detail"]["reason"]),
            (&json!("unavailable"), &json!(reason)),
            "{v}"
        );
        assert_eq!(observation(r, "health_collector")["status"], "ok");
        // A collection says the same.
        let out = s.root.path().join(format!("out-{key}"));
        s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "20"]);
        let said: Value = serde_json::from_slice(&std::fs::read(out.join("identity.json")).unwrap()).unwrap();
        let ui = &said["guest"]["ui_responsiveness"];
        assert_eq!(ui["status"], "unavailable", "{key}: {said}");
        assert_eq!(ui["detail"]["reason"], reason, "{key}: {said}");
    }

    // One built without it.
    let m = manifest("not_requested");
    let bare = guest("bare", &m, Value::Null, Value::Null);
    let (id, bare_state) = family_with(&s, "bare", "mpc-sample", "arm64", &bare, Some(&m));
    prepare(&s, &id);
    let (code, v) = health(&id);
    assert_eq!(code, 0, "{v}");
    for name in ["ui_responsiveness", "health_collector", "initialization"] {
        let o = observation(&v["result"], name);
        assert_eq!(
            (&o["status"], &o["detail"]["reason"]),
            (&json!("unsupported"), &json!("not here"))
        );
    }
    assert_eq!(
        observation(&v["result"], "build_identity")["detail"]["probe"]["state"],
        "absent"
    );
    // The manifest here says that much, whatever becomes of the look at the guest.
    let mut g: Value = serde_json::from_str(&bare).unwrap();
    g["identity_fails"] = json!(true);
    std::fs::write(&bare_state, g.to_string()).unwrap();
    let (_, v) = health(&id);
    let r = if v["status"] == "ok" {
        &v["result"]
    } else {
        &v["error"]["details"]
    };
    assert_eq!(observation(r, "build_identity")["status"], "unavailable", "{v}");
    for name in ["ui_responsiveness", "health_collector", "initialization"] {
        let o = observation(r, name);
        assert_eq!(
            (&o["status"], &o["detail"]["reason"]),
            (&json!("unsupported"), &json!("not here")),
            "{name}: {v}"
        );
    }
}

/// Forms that mean Engine are refused on another family, and say what to use.
#[test]
fn engine_forms_are_engine_only() {
    let s = S::new();
    let state = r#"{"unit": "acvs.service", "procs": ["560 80 /usr/bin/MPC"]}"#;
    let (id, _) = family(&s, "mpc", "mpc", "arm64", state);
    prepare(&s, &id);
    for (args, instead) in [
        (
            &["wait", &id, "--until", "engine-running", "--timeout", "30"][..],
            "app-running",
        ),
        (
            &["health", &id, "--observe", "1", "--require-stable-engine"],
            "--require-stable-app",
        ),
    ] {
        let t = Instant::now();
        let (code, v) = s.q(args);
        assert_eq!(
            (code, v["status"].as_str(), v["error"]["code"].as_str()),
            (3, Some("unsupported"), Some("engine_only")),
            "{v}"
        );
        assert!(v["error"]["message"].as_str().unwrap().contains(instead), "{v}");
        assert!(t.elapsed() < Duration::from_secs(5), "refused at once");
    }
}

/// A reservation has no launch to name its family, so its instance does, and
/// it is refused, waited for and collected from as before.
#[test]
fn a_reserved_session_has_its_instances_family() {
    let s = S::new();
    s.instance("r");
    let (_, v) = s.q(&["reserve", "r"]);
    let id = v["result"]["id"].as_str().unwrap().to_string();
    for flag in ["--require-stable-engine", "--require-stable-app"] {
        let (code, v) = s.q(&["health", &id, "--observe", "1", flag]);
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (4, Some("session_not_running")),
            "{v}"
        );
    }
    for until in ["engine-running", "app-running"] {
        let (code, v) = s.q(&["wait", &id, "--until", until, "--timeout", "1"]);
        assert_eq!((code, v["error"]["code"].as_str()), (7, Some("wait_timeout")), "{v}");
    }
    let out = s.root.path().join("reserved-out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    let quit: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(
        (&quit["family"], &quit["unit"]),
        (&Value::from("engine"), &Value::from("engine.service"))
    );
    assert_eq!(quit["coverage"]["unsupported"], false);
}

/// A family with no application recorded is unsupported, and is never looked
/// for in engine.service, though this guest has one running Engine.
#[test]
fn a_family_without_an_application() {
    let s = S::new();
    let (id, _) = family(&s, "drum", "drummodule", "armhf", "{}");
    prepare(&s, &id);
    for args in [
        &["wait", &id, "--until", "app-running", "--timeout", "30"][..],
        &["health", &id, "--observe", "1", "--require-stable-app"],
    ] {
        let (code, v) = s.q(args);
        assert_eq!((code, v["error"]["code"].as_str()), (3, Some("app_unsupported")), "{v}");
    }
    let (code, v) = s.q(&["health", &id, "--observe", "1"]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!((&r["stable_app"], &r["stable_engine"]), (&Value::Null, &Value::Null));
    assert_eq!(observation(r, "guest_access")["status"], "ok");
    for o in ["app_process", "engine_process", "quit_history"] {
        assert_eq!(observation(r, o)["status"], "unsupported", "{o}: {v}");
    }
    assert!(!v.to_string().contains("engine.service"), "{v}");
    let out = s.root.path().join("drum-out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    let quit: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert!(quit["unit"].is_null() && quit["application"].is_null(), "{quit}");
    assert_eq!(
        (&quit["events"], &quit["coverage"]["unsupported"]),
        (&serde_json::json!([]), &Value::Bool(true))
    );
    // A unit given by name is still watched.
    let (code, v) = s.q(&["wait", &id, "--until", "service-active", "--unit", "engine.service"]);
    assert_eq!(code, 0, "{v}");
}

/// MPC Sample takes its interface down when the application starts, so SSH
/// fails with sshd running: `access prepare` configures the interface over the
/// serial console, records it, and does so again after a restart. What systemd
/// logged of the restart is the quit history.
#[test]
fn prepare_configures_a_guest_without_a_route() {
    let s = S::new();
    let up = SAMPLE.replace('{', r#"{"nic": "down", "#);
    let (id, _) = family(&s, "sample", "mpc-sample", "arm64", &up);
    let p = prepare(&s, &id);
    assert_eq!(
        (&p["started_sshd"], &p["configured_nic"]),
        (&Value::Bool(true), &Value::Bool(true)),
        "{p}"
    );
    assert_eq!(p["access"]["nic"]["interface"], "enp0s5");
    assert_eq!(p["access"]["nic"]["address"], "10.0.2.15/24");
    let configured = |r: &Value| {
        r["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e.to_string().contains("configured over the serial console"))
            .count()
    };
    assert_eq!(configured(&record(&s, &id)), 1);
    // Still up, nothing is configured again, and the record keeps it.
    let p = prepare(&s, &id);
    assert_eq!(
        (&p["started_sshd"], &p["configured_nic"]),
        (&Value::Bool(false), &Value::Bool(false))
    );
    assert_eq!(p["access"]["nic"]["interface"], "enp0s5");
    let (code, v) = s.q(&["wait", &id, "--until", "app-running", "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");

    s.q(&["exec", &id, "--", "fake-app-kill"]);
    let (code, v) = s.q(&["wait", &id, "--until", "app-running", "--timeout", "2"]);
    assert_eq!((code, v["error"]["code"].as_str()), (7, Some("wait_timeout")), "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("access prepare"),
        "{v}"
    );
    let (code, v) = s.q(&["health", &id, "--observe", "1", "--require-stable-app"]);
    assert_eq!((code, v["error"]["code"].as_str()), (5, Some("app_unstable")), "{v}");
    assert_eq!(
        observation(&v["error"]["details"], "app_process")["status"],
        "unavailable"
    );
    let p = prepare(&s, &id);
    assert_eq!(p["configured_nic"], true, "{p}");
    assert_eq!(configured(&record(&s, &id)), 2);

    let out = s.root.path().join("sample-out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    let quit: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(
        (&quit["unit"], &quit["application"]),
        (&Value::from("ac50.service"), &Value::from("MPC Sample"))
    );
    assert_eq!(quit["live_app"]["pid"], 534);
    assert!(quit["live_engine"].is_null());
    assert_eq!(quit["quit_file"]["state"], "unsupported");
    let events = quit["events"].as_array().unwrap();
    assert!(
        events
            .iter()
            .all(|e| e["source"] == "systemd" && e["engine_pid"].is_null()),
        "{quit}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["kind"] == "main_killed" && e["signal"] == "SIGKILL"),
        "{quit}"
    );
    let ident: Value = serde_json::from_slice(&std::fs::read(out.join("identity.json")).unwrap()).unwrap();
    assert_eq!(ident["guest"]["app"]["pid"], 534);
    assert_eq!(ident["guest"]["mods"]["status"], "unsupported");
    assert!(ident["guest"]["engine"].is_null());
}

/// A guest that logs to its console stops, port forwards included, once a
/// client that is connected there and not reading has let the socket fill, as
/// Prime 4 1.3.3's Engine does: `access prepare` is off the console before it
/// tries SSH.
#[test]
fn prepare_leaves_the_console_before_ssh() {
    let s = S::new();
    let (id, _) = family(
        &s,
        "noisy",
        "mpc",
        "arm64",
        r#"{"noisy": true, "unit": "acvs.service"}"#,
    );
    let p = prepare(&s, &id);
    assert_eq!(p["started_sshd"], true, "{p}");
    assert_eq!(p["configured_nic"], false, "{p}");
}

/// Bash reads the same rows: the columns new_instance.sh needs come out as
/// before, and the last ones survive a space in a path.
#[test]
fn bash_reads_the_registry() {
    let file = common::repo().join("scripts/build_scripts/registry/families.txt");
    let script = r#"
while IFS='|' read -r fam arch markers builder layout data extra product units exes; do
  case "$fam" in ''|'#'*) continue ;; esac
  echo "$fam|$arch|$markers|$builder|$layout|$data|$extra|$product|$units|$exes"
done < "$1""#;
    let out = std::process::Command::new("bash")
        .args(["-c", script, "bash"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(out.status.success());
    let read = String::from_utf8(out.stdout).unwrap();
    let text = std::fs::read_to_string(&file).unwrap();
    let rows: Vec<&str> = text.lines().filter(|l| !l.starts_with('#') && !l.is_empty()).collect();
    assert_eq!(read.lines().collect::<Vec<_>>(), rows);
    assert!(read.contains("|AC50|ac50.service|/usr/bin/MPC Sample\n"), "{read}");
}

/// With the guest running and its SSH gone, collect finds a family's second
/// unit in the journal it streamed.
#[test]
fn collect_finds_the_unit_in_the_stream() {
    let s = S::new();
    let state = r#"{"nic": "down", "unit": "inmusic-mpc.service", "procs": ["560 80 /usr/bin/MPC"]}"#;
    let (id, _) = family(&s, "stream", "mpc", "armhf", state);
    prepare(&s, &id);
    s.q(&["exec", &id, "--", "fake-app-kill"]);
    let out = s.root.path().join("stream-out");
    let (code, v) = s.q(&["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "15"]);
    assert_eq!(code, 0, "{v}");
    let quit: Value = serde_json::from_slice(&std::fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(quit["coverage"]["journal"], "stream_only", "{quit}");
    assert_eq!(quit["unit"], "inmusic-mpc.service");
    let events = quit["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["kind"] == "main_killed"), "{quit}");
}
