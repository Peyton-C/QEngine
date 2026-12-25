//! Sessions end to end against a stand-in QEMU that serves real QMP: the real
//! run_instance.sh and run_qemu.sh run, and nothing boots.

mod common;

use common::{S, locked};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[test]
fn start_reconnect_stop() {
    let s = S::new();
    let (ssh, vnc) = s.instance("a");
    let before = common::snapshot(&s.root.instance_dir("a"));
    let (code, v) = s.q(&[
        "start",
        "a",
        "--ephemeral",
        "--audio-backend",
        "none",
        "--forward",
        "tcp::80",
    ]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    let id = r["id"].as_str().unwrap().to_string();
    assert_eq!(v["id"], id.as_str());
    assert_eq!(r["state"], "running");
    assert_eq!(r["accel_actual"], r["summary"]["accel_planned"]);
    assert_eq!(r["summary"]["arch"], "arm64");
    assert_eq!(r["summary"]["product"], "JP24");
    assert_eq!(r["endpoints"]["ssh"], format!("127.0.0.1:{ssh}").as_str());
    assert_eq!(r["endpoints"]["vnc"], format!("127.0.0.1:{vnc}").as_str());
    assert!(locked(&s.lock("a")), "the instance is not locked while running");

    // Every TCP listener is on loopback, in the launch that actually ran.
    let launch = &r["launch"];
    for l in launch["listeners"].as_array().unwrap() {
        assert_eq!(l["loopback"], true, "{l}");
    }
    assert!(launch["qemu_argv"].as_array().unwrap().iter().any(|a| a == "-snapshot"));
    std::net::TcpStream::connect(("127.0.0.1", ssh)).expect("SSH forward listens on loopback");
    let fwd = r["endpoints"]["forwards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["guest_port"] == 80)
        .unwrap();
    std::net::TcpStream::connect(("127.0.0.1", fwd["host_port"].as_u64().unwrap() as u16)).unwrap();

    // The private directories are private, and the sockets are in them.
    use std::os::unix::fs::PermissionsExt;
    let runtime = PathBuf::from(r["paths"]["runtime"].as_str().unwrap());
    assert_eq!(std::fs::metadata(&runtime).unwrap().permissions().mode() & 0o777, 0o700);
    let dir = PathBuf::from(r["paths"]["dir"].as_str().unwrap());
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        std::fs::metadata(dir.join("session.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(runtime.join("qmp.sock").exists() && runtime.join("serial.sock").exists());

    // The starting client has exited; a new one finds the session and QMP.
    let (code, v) = s.q(&["session", "inspect", &id]);
    assert_eq!(code, 0);
    assert_eq!(v["result"]["observed"]["effective_state"], "running");
    assert_eq!(v["result"]["observed"]["qmp"]["status"], "running");
    assert_eq!(v["result"]["observed"]["supervisor_alive"], true);
    let (code, _) = s.q(&["wait", &id, "--until", "qmp", "--timeout", "5"]);
    assert_eq!(code, 0);

    let (code, v) = s.q(&["stop", &id, "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["state"], "exited");
    assert_eq!(r["exit"]["code"], 0);
    assert_eq!(r["exit"]["after_stop"], true);
    assert_eq!(r["stop"]["steps"][0], "system_powerdown");
    assert!(!runtime.exists(), "sockets left behind");
    assert!(!locked(&s.lock("a")), "the lock outlived QEMU");
    assert!(
        std::fs::read_to_string(dir.join("serial.log"))
            .unwrap()
            .contains("login")
    );

    // Stopping again is fine and changes nothing.
    let (code, v) = s.q(&["stop", &id]);
    assert_eq!(code, 0);
    assert_eq!(v["result"]["stop"]["already_stopped"], true);

    // Only the lock file is new in the instance directory.
    let mut after = common::snapshot(&s.root.instance_dir("a"));
    after.remove(&s.lock("a"));
    assert_eq!(before, after);
}

#[test]
fn one_of_two_competing_starts_wins() {
    let s = S::new();
    s.instance("b");
    let spawn = || {
        let mut c = std::process::Command::new(common::qengine());
        c.env_clear().envs(s.root.base_env()).envs(&s.env).args([
            "--root",
            s.root.path().to_str().unwrap(),
            "start",
            "b",
            "--audio-backend",
            "none",
            "--json",
        ]);
        c.stdout(std::process::Stdio::piped()).spawn().unwrap()
    };
    let (a, b) = (spawn(), spawn());
    let outs = [a.wait_with_output().unwrap(), b.wait_with_output().unwrap()];
    let results: Vec<(i32, Value)> = outs
        .iter()
        .map(|o| (o.status.code().unwrap(), serde_json::from_slice(&o.stdout).unwrap()))
        .collect();
    let ok: Vec<_> = results.iter().filter(|(c, _)| *c == 0).collect();
    let busy: Vec<_> = results.iter().filter(|(c, _)| *c == 4).collect();
    assert_eq!((ok.len(), busy.len()), (1, 1), "{results:?}");
    assert_eq!(busy[0].1["status"], "conflict");
    assert_eq!(busy[0].1["error"]["code"], "instance_busy");
    assert_eq!(
        busy[0].1["error"]["details"]["sessions"][0], ok[0].1["id"],
        "the refusal names the winner"
    );
    // The loser created nothing.
    let (_, list) = s.q(&["session", "list"]);
    assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);

    // A third start, after the fact, is refused the same way, and names the session.
    let (code, v) = s.q(&["start", "b"]);
    assert_eq!(code, 4);
    assert_eq!(v["error"]["details"]["sessions"][0], ok[0].1["id"]);
}

#[test]
fn stale_records_cannot_signal_another_process() {
    let s = S::new();
    s.instance("c");
    let (code, v) = s.q(&["start", "c", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let record_path = PathBuf::from(v["result"]["paths"]["record"].as_str().unwrap());

    // Kill both processes outright, as a crash or a reboot would.
    let sup = v["result"]["supervisor"]["pid"].as_i64().unwrap() as i32;
    let qemu = v["result"]["qemu"]["pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(sup, libc::SIGKILL);
        libc::kill(qemu, libc::SIGKILL);
    }
    let until = Instant::now() + Duration::from_secs(5);
    while locked(&s.lock("c")) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!locked(&s.lock("c")), "the lock outlived both processes");

    // Point the record's QEMU at an unrelated live process with its PID but
    // not its start time, as PID reuse would.
    let mut bystander = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    rec["qemu"]["pid"] = Value::from(bystander.id());
    rec["supervisor"]["pid"] = Value::from(bystander.id());
    std::fs::write(&record_path, serde_json::to_vec(&rec).unwrap()).unwrap();

    let (_, v) = s.q(&["session", "inspect", &id]);
    assert_eq!(v["result"]["observed"]["effective_state"], "lost");
    assert_eq!(v["result"]["observed"]["qemu_alive"], false);
    let (code, v) = s.q(&["stop", &id, "--timeout", "3"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["stop"]["already_stopped"], true);
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "stop signalled an unrelated process"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
    assert_eq!(v["result"]["state"], "lost");

    // The instance is free again.
    let (code, v) = s.q(&["start", "c", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id2 = v["result"]["id"].as_str().unwrap().to_string();
    let (code, _) = s.q(&["stop", &id2, "--force", "--timeout", "5"]);
    assert_eq!(code, 0);
    let (code, v) = s.q(&["session", "prune", "--remove"]);
    assert_eq!(code, 0);
    let removed = v["result"]["removed"].as_array().unwrap();
    assert!(removed.contains(&Value::from(id.as_str())) && removed.contains(&Value::from(id2.as_str())));
}

/// A QEMU that dies with nobody having asked is a failure, and says how.
#[test]
fn a_qemu_that_dies_is_a_failure() {
    let s = S::new();
    s.instance("d");
    for (signal, state) in [(libc::SIGKILL, "failed"), (0, "exited")] {
        let (code, v) = s.q(&["start", "d", "--audio-backend", "none"]);
        assert_eq!(code, 0, "{v}");
        let id = v["result"]["id"].as_str().unwrap().to_string();
        if signal != 0 {
            unsafe { libc::kill(v["result"]["qemu"]["pid"].as_i64().unwrap() as i32, signal) };
        } else {
            // The guest powering off is an ordinary end.
            s.q(&["access", "prepare", &id, "--timeout", "20"]);
            s.q(&["exec", &id, "--", "poweroff"]);
        }
        let (code, v) = s.q(&["wait", &id, "--until", "exited", "--timeout", "20"]);
        assert_eq!(code, 0, "{v}");
        let r = record_of(&s, &id);
        assert_eq!(
            (r["state"].as_str(), &r["exit"]["after_stop"]),
            (Some(state), &json!(false)),
            "{r}"
        );
        if signal != 0 {
            assert_eq!(
                (&r["failure"]["code"], &r["exit"]["signal"]),
                (&json!("qemu_failed"), &json!(signal))
            );
            assert!(r["failure"]["message"].as_str().unwrap().contains("signal: 9"), "{r}");
        } else {
            assert!(r["failure"].is_null(), "{r}");
        }
        assert!(!locked(&s.lock("d")));
    }
}

/// A guest that writes to its console for days leaves both ends of what it said,
/// and the console goes on being read past what was taken out.
#[test]
fn a_console_log_is_held_to_its_limit() {
    use std::io::Write;
    let s = S::new();
    s.instance("d");
    let env = s.with(&[("QENGINE_TEST_SERIAL_CAP", "80000")]);
    let (code, v) = s.q_env(&["start", "d", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let path = PathBuf::from(v["result"]["paths"]["serial_log"].as_str().unwrap());
    assert!(record_of(&s, &id).get("serial_cut").is_none());
    let mut said = 0;
    for round in 1..=2 {
        let mut guest = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        for n in 0..5000 {
            said += guest.write(format!("line {round}.{n:04} of it\n").as_bytes()).unwrap() as u64;
        }
        let end = Instant::now() + Duration::from_secs(10);
        while std::fs::metadata(&path).unwrap().len() >= 80000 {
            assert!(Instant::now() < end, "never cut");
            std::thread::sleep(Duration::from_millis(100));
        }
        guest.write_all(b"localhost login: ").unwrap();
        let log = std::fs::read_to_string(&path).unwrap();
        assert!(log.starts_with("fake console: login:\n"), "{}", &log[..100]);
        assert!(log.contains("bytes of this log were dropped here]\nline "));
        assert!(log.ends_with(&format!("line {round}.4999 of it\nlocalhost login: ")));
    }
    let r = record_of(&s, &id);
    let cut = r["serial_cut"]["bytes"].as_u64().unwrap();
    assert!(cut > said - 80000 && cut < said, "{r}");
    let (code, v) = s.q(&["access", "prepare", &id, "--timeout", "20"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = s.q(&["stop", &id]);
    assert_eq!(code, 0, "{v}");
}

#[test]
fn supervisor_loss_is_survivable() {
    let s = S::new();
    s.instance("d");
    let (code, v) = s.q(&["start", "d", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let sup = v["result"]["supervisor"]["pid"].as_i64().unwrap() as i32;
    unsafe { libc::kill(sup, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    // QEMU still holds the lock and still answers.
    assert!(locked(&s.lock("d")));
    let (_, v) = s.q(&["session", "inspect", &id]);
    assert_eq!(v["result"]["observed"]["supervisor_alive"], false);
    assert_eq!(v["result"]["observed"]["qmp"]["status"], "running");
    let (code, v) = s.q(&["stop", &id, "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["state"], "exited");
    assert!(!locked(&s.lock("d")));
}

/// Nobody is left to end a leased VM, so it goes with its supervisor. One
/// without a lease stays, as above.
#[cfg(target_os = "linux")]
#[test]
fn a_leased_vm_ends_with_its_supervisor() {
    let s = S::new();
    s.instance("leased");
    s.instance("free");
    let killed = |args: &[&str]| {
        let (code, v) = s.q(args);
        assert_eq!(code, 0, "{v}");
        let pid = |k: &str| v["result"][k]["pid"].as_i64().unwrap() as i32;
        unsafe { libc::kill(pid("supervisor"), libc::SIGKILL) };
        (v["result"]["id"].as_str().unwrap().to_string(), pid("qemu"))
    };
    let (free, free_qemu) = killed(&["start", "free", "--audio-backend", "none"]);
    let (leased, qemu) = killed(&["start", "leased", "--audio-backend", "none", "--lease", "1h"]);
    let until = Instant::now() + Duration::from_secs(10);
    while pid_alive(qemu) {
        assert!(Instant::now() < until, "QEMU outlived the supervisor of its lease");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(record_of(&s, &leased)["observed"]["effective_state"], "lost");
    assert!(!locked(&s.lock("leased")));
    assert!(pid_alive(free_qemu) && locked(&s.lock("free")));
    assert_eq!(record_of(&s, &free)["observed"]["effective_state"], "running");
}

#[test]
fn stop_escalates_when_the_guest_ignores_power_off() {
    let s = S::new();
    s.instance("e");
    let env = s.with(&[("FAKE_QEMU_POWERDOWN", "ignore")]);
    let (code, v) = s.q_env(&["start", "e", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["stop", &id, "--timeout", "3"]);
    assert_eq!(code, 0, "{v}");
    let steps: Vec<&str> = v["result"]["stop"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert_eq!(steps, ["system_powerdown", "guest did not power off", "quit"]);
    assert_eq!(v["result"]["state"], "exited");
}

#[test]
fn stop_while_starting_rejects_the_late_start() {
    let s = S::new();
    s.instance("f");
    let env = s.with(&[("FAKE_QEMU_QMP_DELAY", "30")]);
    let (code, v) = s.q_env(&["start", "f", "--audio-backend", "none", "--timeout", "1"], &env);
    assert_eq!(code, 7, "{v}");
    assert_eq!(v["status"], "timeout");
    let id = v["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["stop", &id, "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["state"], "failed");
    assert_eq!(v["result"]["failure"]["code"], "cancelled");
    assert!(!locked(&s.lock("f")));
}

#[test]
fn refusals_create_nothing() {
    let s = S::new();
    s.root.add_fixture("incomplete-no-data", "g");
    let (code, v) = s.q(&["start", "g"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("instance_not_launchable"))
    );
    let (code, v) = s.q(&["start", "nope"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("instance_not_found")));
    s.instance("h");
    let (code, v) = s.q(&["start", "h", "--require-accel", "nonexistent"]);
    assert_eq!(
        (code, v["status"].as_str(), v["error"]["code"].as_str()),
        (3, Some("unsupported"), Some("accel_unavailable"))
    );
    let (code, v) = s.q(&["start", "h", "--forward", "tcp:1:2,guestfwd=x"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_forward")));
    let (code, v) = s.q(&["start", "h", "--display", "spice"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("instance_not_launchable"))
    );
    assert!(
        !s.root.path().join("state").exists(),
        "a refused start left state behind"
    );
    assert!(!s.lock("h").exists() && !s.lock("g").exists());
    let (code, v) = s.q(&["stop", "zzzzzzzzzz"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("session_not_found")));
    let (code, v) = s.q(&["session", "inspect", "../../etc"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_session_id")));
}

#[test]
fn a_taken_port_is_a_conflict_and_releases_the_lock() {
    let s = S::new();
    let (ssh, _) = s.instance("i");
    let hold = std::net::TcpListener::bind(("127.0.0.1", ssh)).unwrap();
    let (code, v) = s.q(&["start", "i", "--audio-backend", "none"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("port_in_use")), "{v}");
    assert!(!locked(&s.lock("i")));
    drop(hold);
    let (code, v) = s.q(&["start", "i", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
}

#[test]
fn a_qemu_that_fails_is_recorded() {
    let s = S::new();
    s.instance("j");
    let env = s.with(&[("FAKE_QEMU_FAIL", "1")]);
    let (code, v) = s.q_env(&["start", "j", "--audio-backend", "none"], &env);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v["status"], "guest_failure");
    assert_eq!(v["error"]["code"], "launch_failed");
    assert!(v["error"]["message"].as_str().unwrap().contains("fake failure"));
    let id = v["id"].as_str().unwrap();
    let (_, v) = s.q(&["session", "inspect", id]);
    assert_eq!(v["result"]["state"], "failed");
    assert_eq!(v["result"]["exit"]["code"], 1);
    assert!(!locked(&s.lock("j")));
}

#[test]
fn snapshot_overlays_live_in_the_session() {
    let s = S::new();
    s.instance("k");
    let env_file = s.root.path().join("k-env.json");
    let env = s.with(&[("FAKE_QEMU_ENV", env_file.to_str().unwrap())]);
    let (code, v) = s.q_env(&["start", "k", "--ephemeral", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let seen: Value = serde_json::from_slice(&std::fs::read(&env_file).unwrap()).unwrap();
    assert_eq!(seen["TMPDIR"], v["result"]["paths"]["tmp"]);
    assert_eq!(
        seen["pid"], v["result"]["qemu"]["pid"],
        "QEMU's PID is the one the supervisor recorded"
    );
    let id = v["result"]["id"].as_str().unwrap();
    s.q(&["stop", id, "--timeout", "5"]);
    assert!(!PathBuf::from(v["result"]["paths"]["tmp"].as_str().unwrap()).exists());
}

/// QEMU before 10.1 has no query-accelerators; the running process's own
/// -accel is then the record.
#[test]
fn accelerator_from_the_command_line_on_older_qemu() {
    let s = S::new();
    s.instance("l");
    let env = s.with(&[("FAKE_QEMU_ACCEL", "none")]);
    let (code, v) = s.q_env(&["start", "l", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["accel_actual"], r["summary"]["accel_planned"]);
    s.q(&["stop", r["id"].as_str().unwrap(), "--force"]);
}

/// A forged record cannot aim prune or stop at anything outside the session.
#[test]
fn forged_paths_are_ignored() {
    let s = S::new();
    s.instance("m");
    let (code, v) = s.q(&["start", "m", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["stop", &id, "--force"]);
    let victim = s.root.path().join("victim");
    std::fs::create_dir_all(victim.join("keep")).unwrap();
    let record_path = PathBuf::from(v["result"]["paths"]["record"].as_str().unwrap());
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    for k in ["dir", "runtime", "tmp"] {
        rec["paths"][k] = Value::from(victim.to_str().unwrap());
    }
    std::fs::write(&record_path, serde_json::to_vec(&rec).unwrap()).unwrap();
    let (code, v) = s.q(&["session", "prune", "--remove"]);
    assert_eq!(code, 0, "{v}");
    assert!(victim.join("keep").exists(), "prune followed a forged path");
    assert!(!record_path.exists(), "the session's own directory should be removed");

    // A record copied under another session's name is not that session.
    let (code, v) = s.q(&["start", "m", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let other = s.root.path().join("state").join("aaaaaaaaaa");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(
        v["result"]["paths"]["record"].as_str().unwrap(),
        other.join("session.json"),
    )
    .unwrap();
    let (code, v) = s.q(&["stop", "aaaaaaaaaa"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (1, Some("session_record_invalid")),
        "{v}"
    );
    let (_, v) = s.q(&["session", "inspect", &id]);
    assert_eq!(v["result"]["observed"]["effective_state"], "running");
}

fn pid_alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

fn record_of(s: &S, id: &str) -> Value {
    s.q(&["session", "inspect", id]).1["result"].clone()
}

/// The supervisor dies after starting QEMU but before QMP is up.
#[test]
fn supervisor_death_while_starting_leaves_no_qemu() {
    let s = S::new();
    s.instance("n");
    let env = s.with(&[("FAKE_QEMU_QMP_DELAY", "60")]);
    // The start client is gone (it timed out), so stop is what must reach QEMU.
    let (code, v) = s.q_env(&["start", "n", "--audio-backend", "none", "--timeout", "1"], &env);
    assert_eq!(code, 7, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let r = record_of(&s, &id);
    let (sup, qemu) = (
        r["supervisor"]["pid"].as_i64().unwrap() as i32,
        r["qemu"]["pid"].as_i64().unwrap() as i32,
    );
    unsafe { libc::kill(sup, libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(record_of(&s, &id)["observed"]["effective_state"], "starting");
    let (code, v) = s.q(&["stop", &id, "--timeout", "4"]);
    assert_eq!(code, 0, "{v}");
    assert!(!pid_alive(qemu), "QEMU outlived stop");
    assert!(
        v["result"]["state"]
            .as_str()
            .is_some_and(|st| st == "exited" || st == "failed"),
        "{v}"
    );
    assert!(!locked(&s.lock("n")));

    // With the start client still waiting, it is the one that cleans up.
    let child = std::process::Command::new(common::qengine())
        .env_clear()
        .envs(s.root.base_env())
        .envs(&env)
        .args([
            "--root",
            s.root.path().to_str().unwrap(),
            "start",
            "n",
            "--audio-backend",
            "none",
            "--timeout",
            "30",
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let state = s.root.path().join("state");
    let until = Instant::now() + Duration::from_secs(10);
    let (sup, qemu) = loop {
        let found = std::fs::read_dir(&state).unwrap().filter_map(|e| e.ok()).find_map(|e| {
            let r: Value = serde_json::from_slice(&std::fs::read(e.path().join("session.json")).ok()?).ok()?;
            (r["state"] == "starting" && r["qemu"]["pid"].is_i64()).then(|| {
                (
                    r["supervisor"]["pid"].as_i64().unwrap() as i32,
                    r["qemu"]["pid"].as_i64().unwrap() as i32,
                )
            })
        });
        if let Some(p) = found {
            break p;
        }
        assert!(Instant::now() < until, "no starting session appeared");
        std::thread::sleep(Duration::from_millis(50));
    };
    unsafe { libc::kill(sup, libc::SIGKILL) };
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (out.status.code(), v["error"]["code"].as_str()),
        (Some(5), Some("supervisor_died")),
        "{v}"
    );
    assert!(!pid_alive(qemu), "start left QEMU running after its supervisor died");
}

/// A missing required accelerator never shows as running.
#[test]
fn accelerator_mismatch_is_never_running() {
    let s = S::new();
    s.instance("o");
    let (_, plan) = s.q(&["inspect", "o"]);
    let planned = plan["result"]["launch"]["qemu"]["accel"]["value"]
        .as_str()
        .unwrap()
        .to_string();
    let env = s.with(&[("FAKE_QEMU_ACCEL", "somethingelse")]);
    let (code, v) = s.q_env(
        &["start", "o", "--audio-backend", "none", "--require-accel", &planned],
        &env,
    );
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (5, Some("accel_unavailable")),
        "{v}"
    );
    let r = &v["error"]["details"]["record"];
    assert_eq!(r["state"], "failed");
    assert!(r["accel_actual"] == "somethingelse" && r["failure"]["code"] == "accel_unavailable");
    assert!(!locked(&s.lock("o")));
}

/// Sessions refuse what they cannot vouch for.
#[test]
fn sessions_refuse_unvouched_arguments() {
    let s = S::new();
    s.instance("p");
    let env = s.with(&[("QEMU_EXTRA_ARGS", "-daemonize")]);
    let (code, v) = s.q_env(&["start", "p"], &env);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("extra_args_in_session")),
        "{v}"
    );
    let (code, v) = s.q(&["start", "p", "--audio-backend", "none -vnc 0.0.0.0:1"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("invalid_audio_backend")),
        "{v}"
    );
    assert!(!s.lock("p").exists());
}

/// A supervisor not handed the instance lock launches nothing.
#[test]
fn a_supervisor_without_the_lock_launches_nothing() {
    let s = S::new();
    s.instance("q");
    let (code, v) = s.q(&["start", "q", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    s.q(&["stop", &id, "--force"]);
    // A starting record nobody holds the lock for.
    let forged = s.root.path().join("state/bbbbbbbbbb");
    std::fs::create_dir_all(&forged).unwrap();
    let mut rec: Value =
        serde_json::from_slice(&std::fs::read(v["result"]["paths"]["record"].as_str().unwrap()).unwrap()).unwrap();
    rec["id"] = "bbbbbbbbbb".into();
    rec["state"] = "starting".into();
    for k in ["qemu", "supervisor", "exit", "failure", "stop_requested_at"] {
        rec[k] = Value::Null;
    }
    std::fs::write(forged.join("session.json"), serde_json::to_vec(&rec).unwrap()).unwrap();
    let marker = s.root.path().join("launched.json");
    let out = std::process::Command::new(common::qengine())
        .env_clear()
        .envs(s.root.base_env())
        .envs(&s.with(&[
            ("FAKE_QEMU_ENV", marker.to_str().unwrap()),
            ("QENGINE_SESSION", "bbbbbbbbbb"),
        ]))
        .args(["--root", s.root.path().to_str().unwrap(), "__supervise", "bbbbbbbbbb"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!marker.exists(), "QEMU was launched without the lock");
    assert_eq!(record_of(&s, "bbbbbbbbbb")["failure"]["code"], "lock_not_held");
}

#[test]
fn an_instance_in_use_is_not_removed() {
    let s = S::new();
    s.instance("rm");
    let dir = s.root.instance_dir("rm");
    let (code, v) = s.q(&["start", "rm", "--audio-backend", "none"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["instance", "remove", "rm"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("instance_busy")), "{v}");
    assert_eq!(v["error"]["details"]["sessions"][0], id.as_str(), "{v}");
    assert!(dir.join("instance.env").is_file());
    let (code, v) = s.q(&["stop", &id, "--force"]);
    assert_eq!(code, 0, "{v}");

    let (code, v) = s.q(&["instance", "remove", "rm"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["operation"], "instance.remove");
    assert!(!dir.exists());
    let left: Vec<_> = std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains("rm"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    let (code, v) = s.q(&["instance", "remove", "rm"]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("instance_not_found")));
    let (code, v) = s.q(&["instance", "remove", ".."]);
    assert_eq!((code, v["error"]["code"].as_str()), (2, Some("invalid_instance_name")));

    // A link is refused, and what it points at is kept.
    s.instance("real");
    let real = s.root.instance_dir("real");
    std::os::unix::fs::symlink(&real, real.with_file_name("alias")).unwrap();
    let (code, v) = s.q(&["instance", "remove", "alias"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("instance_not_directory")),
        "{v}"
    );
    assert!(real.join("instance.env").is_file());
}

/// ACCEL may carry the accelerator's options; --require-accel names the
/// accelerator, as QMP and the command line report it.
#[test]
fn a_required_accelerator_with_options_is_met() {
    let s = S::new();
    s.instance("t");
    for qmp in ["tcg", "none"] {
        let env = s.with(&[("ACCEL", "tcg,thread=multi,tb-size=1024"), ("FAKE_QEMU_ACCEL", qmp)]);
        let (code, v) = s.q_env(
            &["start", "t", "--audio-backend", "none", "--require-accel", "tcg"],
            &env,
        );
        assert_eq!(code, 0, "{qmp}: {v}");
        let r = &v["result"];
        assert_eq!(r["accel_actual"], "tcg", "{qmp}: {v}");
        assert_eq!(r["summary"]["accel_planned"], "tcg,thread=multi,tb-size=1024");
        s.q(&["stop", r["id"].as_str().unwrap(), "--force"]);
    }
    let env = s.with(&[("ACCEL", "tcg,thread=multi")]);
    let (code, v) = s.q_env(
        &["start", "t", "--audio-backend", "none", "--require-accel", "kvm"],
        &env,
    );
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (3, Some("accel_unavailable")),
        "{v}"
    );
}
