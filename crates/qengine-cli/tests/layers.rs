//! Layers and snapshots end to end against the stand-in QEMU: the real
//! launchers run, over the toy qcow2 images of tests/support/fake_qcow.py.
//! Where a guest matters it is fake_guest.py, which runs qengine's scripts in a
//! real shell. Nothing boots.

mod common;

use common::{S, locked};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BOOT: &str = "0a1b2c3d-0000-4000-8000-0000000000aa";

/// What every start here passes: no host audio, and a sound card and display
/// whose state QEMU can save.
const PLAIN: &[&str] = &["--audio-backend", "none"];

fn start(s: &S, args: &[&str]) -> (i32, Value) {
    s.q(&[&["start", "i"], PLAIN, args].concat())
}

fn started(s: &S, args: &[&str]) -> Value {
    let (code, v) = start(s, args);
    assert_eq!(code, 0, "{v}");
    v["result"].clone()
}

fn id(r: &Value) -> String {
    r["id"].as_str().unwrap().into()
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

fn stop(s: &S, id: &str) {
    let (code, v) = s.q(&["stop", id, "--force", "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
}

fn record(s: &S, id: &str) -> Value {
    s.q(&["session", "inspect", id]).1["result"].clone()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "gave up waiting: {what}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn setup() -> S {
    let s = S::new();
    s.instance("i");
    s
}

/// With a guest behind the console and SSH.
fn with_guest(restored: Value) -> S {
    let mut s = setup();
    let entry = |n: u64, ms: u64, pid: &str, text: &str| {
        json!({ "__CURSOR": format!("s=ab;i={n}"), "_BOOT_ID": BOOT.replace('-', ""),
                "__MONOTONIC_TIMESTAMP": (ms * 1000).to_string(),
                "__REALTIME_TIMESTAMP": ((1_797_998_000_000u64 + ms) * 1000).to_string(),
                "_PID": pid, "UNIT": "engine.service", "MESSAGE": text })
    };
    let state = json!({
        "boot_id": BOOT, "console": "login", "uptime": 200, "unit": "engine.service", "pid": 633,
        "start": 900, "exe": "/usr/Engine/Engine",
        "threads": [[640, 910, "AudioRender (1)"], [663, 950, "Thread (pooled)"]],
        "pcms": { "card0/pcm0p/sub0": "RUNNING" },
        "journal": [entry(1, 9_000, "1", "Started Engine."), entry(2, 100_000, "400", "up")],
        "restored": restored,
    });
    let file = s.root.path().join("guest.json");
    fs::write(&file, state.to_string()).unwrap();
    s.env.insert("FAKE_GUEST_REAL".into(), file.display().to_string());
    s
}

/// A prepared session on layer `a` and a snapshot `snap` of it.
fn snapshotted(restored: Value) -> (S, String) {
    let s = with_guest(restored);
    let origin = id(&started(&s, &["--layer", "a"]));
    let (code, v) = s.q(&["access", "prepare", &origin, "--timeout", "60"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = s.q(&["snapshot", "create", &origin, "snap"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["baseline_problem"], Value::Null, "{v}");
    (s, origin)
}

/// Take a session down with its supervisor, as a host that dies does.
fn crash(s: &S, r: &Value) {
    for p in ["supervisor", "qemu"] {
        let pid = r[p]["pid"].as_i64().unwrap() as i32;
        // SAFETY: both are this test's own.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    until("both to be gone", || {
        record(s, &id(r))["observed"]["effective_state"] == "lost"
    });
    let dir = PathBuf::from(r["disks"]["directory"].as_str().unwrap());
    until("the disks' lock", || !locked(&dir.join(".lock")));
}

/// `snapshot create` in the background.
fn creating(s: &S, sid: &str) -> std::process::Child {
    let maker = std::process::Command::new(common::qengine())
        .env_clear()
        .envs(s.root.base_env())
        .envs(&s.env)
        .args(["--root", s.root.path().to_str().unwrap(), "--json"])
        .args(["snapshot", "create", sid, "snap"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    until("savevm", || record(s, sid)["operation"]["phase"] == "saving");
    maker
}

fn on_layer(s: &S, savevm: &str) -> String {
    let env = s.with(&[("FAKE_QEMU_SAVEVM", savevm)]);
    let (c, v) = s.q_env(&["start", "i", "--audio-backend", "none", "--layer", "a"], &env);
    assert_eq!(c, 0, "{v}");
    id(&v["result"])
}

/// One command on the session's own monitor.
fn qmp(r: &Value, command: &str) {
    use std::io::{BufRead, Write};
    let mut c = std::os::unix::net::UnixStream::connect(r["endpoints"]["qmp"].as_str().unwrap()).unwrap();
    let mut lines = std::io::BufReader::new(c.try_clone().unwrap()).lines();
    let mut answer = || loop {
        let line = lines.next().unwrap().unwrap();
        if line.contains("\"return\"") || line.contains("\"QMP\"") {
            return;
        }
        assert!(!line.contains("\"error\""), "{line}");
    };
    answer();
    for what in ["qmp_capabilities", command] {
        writeln!(c, "{{\"execute\": \"{what}\"}}").unwrap();
        answer();
    }
}

fn store(s: &S, what: &str) -> PathBuf {
    s.root.path().join("build").join(what).join("i")
}

/// Every entry and leftover under a store directory, but not the store's lock.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != ".lock")
        .collect();
    v.sort();
    v
}

/// The toy image's JSON: its snapshots, and the sessions that ran from it.
fn image(path: &Path) -> Value {
    let b = fs::read(path).unwrap();
    serde_json::from_slice(&b[4104..]).unwrap()
}

fn base_of(s: &S) -> Vec<(Vec<u8>, std::time::SystemTime)> {
    ["rootfs.img", "data_disk.img"]
        .iter()
        .map(|f| {
            let p = s.root.instance_dir("i").join(f);
            (fs::read(&p).unwrap(), fs::metadata(&p).unwrap().modified().unwrap())
        })
        .collect()
}

#[test]
fn a_layer_is_made_held_reopened_and_removed() {
    let s = setup();
    let before = base_of(&s);
    let r = started(&s, &["--layer", "a"]);
    let first = id(&r);
    let dir = store(&s, "layers").join("a");
    assert_eq!(r["kind"], "boot");
    assert_eq!(r["disks"]["mode"], "layer");
    assert_eq!(
        (&r["disks"]["layer"], &r["disks"]["layer_created"]),
        (&json!("a"), &json!(true))
    );
    assert_eq!(r["disks"]["instance_lock"], "shared");
    let files = r["disks"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    for f in files {
        assert!(Path::new(f["path"].as_str().unwrap()).starts_with(&dir), "{f}");
        assert!(f["base"].as_str().unwrap().ends_with(".img"), "{f}");
    }
    // The launch that ran attaches the overlays and never the images.
    let argv = r["launch"]["qemu_argv"].to_string();
    assert!(argv.contains("rootfs.qcow2,format=qcow2") && !argv.contains("rootfs.img"));
    assert!(!argv.contains("-snapshot"));
    // Nobody else reads what holds the guest's keys.
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&dir), mode(&dir.join("rootfs.qcow2"))), (0o700, 0o600));

    let (c, v) = start(&s, &["--layer", "a"]);
    assert_eq!((c, code(&v)), (4, "layer_busy"), "{v}");
    let (c, v) = s.q(&["layer", "remove", "i", "a"]);
    assert_eq!((c, code(&v)), (4, "layer_busy"), "{v}");
    let (_, v) = s.q(&["layer", "inspect", "i", "a"]);
    let l = &v["result"];
    assert_eq!((&l["in_use_by"], &l["usable"]), (&json!(first), &json!(true)), "{l}");
    assert!(l["size_bytes"].as_u64().unwrap() > 0);

    // A power cut keeps the layer, and a cold boot goes on from it.
    stop(&s, &first);
    let r = started(&s, &["--layer", "a"]);
    assert_eq!(
        (&r["kind"], &r["disks"]["layer_created"]),
        (&json!("boot"), &json!(false))
    );
    assert_eq!(
        image(&dir.join("rootfs.qcow2"))["files"]["sessions"],
        json!([first, id(&r)])
    );
    stop(&s, &id(&r));
    let (_, v) = s.q(&["layer", "list"]);
    assert_eq!(v["result"]["layers"][0]["in_use_by"], Value::Null);
    let (c, v) = s.q(&["layer", "remove", "i", "a"]);
    assert_eq!(c, 0, "{v}");
    assert!(names(&store(&s, "layers")).is_empty());
    let (c, v) = s.q(&["layer", "inspect", "i", "a"]);
    assert_eq!((c, code(&v)), (2, "layer_not_found"));
    assert_eq!(before, base_of(&s));
}

#[test]
fn sessions_that_only_read_the_images_share_the_instance() {
    let s = setup();
    let a = started(&s, &["--layer", "a"]);
    let b = started(&s, &["--layer", "b"]);
    let e = started(&s, &["--ephemeral"]);
    let all = [&a, &b, &e];
    // Every one its own endpoints, and they are what listens.
    for kind in ["ssh", "vnc"] {
        let mut ports: Vec<&str> = all.iter().map(|r| r["endpoints"][kind].as_str().unwrap()).collect();
        for p in &ports {
            std::net::TcpStream::connect(p).unwrap_or_else(|e| panic!("{kind} {p}: {e}"));
        }
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), 3, "{kind}: {ports:?}");
    }
    assert_eq!(a["endpoints"]["allocated"], json!([]));
    assert_eq!(b["endpoints"]["allocated"], json!(["ssh", "vnc"]));
    assert_eq!(e["disks"]["instance_lock"], "shared");

    // Whoever writes the images waits for all of them.
    let (c, v) = start(&s, &["--write-base"]);
    assert_eq!((c, code(&v)), (4, "instance_busy"), "{v}");
    assert_eq!(v["error"]["details"]["sessions"].as_array().unwrap().len(), 3);
    let (c, v) = s.q(&["instance", "remove", "i", "--remove-dependents"]);
    assert_eq!((c, code(&v)), (4, "instance_busy"), "{v}");
    let by_hand = |s: &S| {
        std::process::Command::new("/bin/bash")
            .arg(s.root.path().join("scripts/qemu/run_instance.sh"))
            .args(["--name", "i"])
            .env_clear()
            .envs(s.root.base_env())
            .env("FAKE_QEMU_ARGV", s.root.path().join("argv"))
            .output()
            .unwrap()
    };
    if cfg!(target_os = "linux") {
        let out = by_hand(&s);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("already running"));
    }
    // Forwards the caller names are taken as they are, and free ones found.
    let c1 = started(&s, &["--layer", "c", "--forward", "tcp::8086"]);
    let c2 = started(&s, &["--layer", "d", "--forward", "tcp::8086"]);
    let port = |r: &Value| {
        let f = r["endpoints"]["forwards"].as_array().unwrap();
        f.iter().find(|f| f["guest_port"] == 8086).unwrap()["host_port"]
            .as_u64()
            .unwrap()
    };
    assert_ne!(port(&c1), port(&c2));
    let taken = format!("tcp:{}:8086", port(&c1));
    let (c, v) = start(&s, &["--layer", "e", "--forward", &taken]);
    assert_eq!((c, code(&v)), (4, "port_in_use"), "{v}");
    for r in [&a, &b, &e, &c1, &c2] {
        stop(&s, &id(r));
    }
    assert!(!locked(&s.lock("i")));

    // Alone again, an ephemeral session has the instance's own ports.
    let e = started(&s, &["--ephemeral"]);
    assert_eq!(e["endpoints"]["ssh"], a["endpoints"]["ssh"]);
    stop(&s, &id(&e));
}

#[test]
fn an_exclusive_session_keeps_layers_out() {
    let s = setup();
    let r = started(&s, &[]);
    assert_eq!(r["disks"]["mode"], "base");
    assert_eq!(r["disks"]["instance_lock"], "exclusive");
    for args in [&["--layer", "a"][..], &["--ephemeral"], &[]] {
        let (c, v) = start(&s, args);
        assert_eq!((c, code(&v)), (4, "instance_busy"), "{args:?}: {v}");
        assert_eq!(v["error"]["details"]["sessions"], json!([id(&r)]));
    }
    assert!(names(&store(&s, "layers")).is_empty(), "a refused start left a layer");
}

#[test]
fn writing_the_images_under_a_layer_is_asked_for() {
    let s = setup();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
    let (c, v) = start(&s, &[]);
    assert_eq!((c, code(&v)), (4, "dependents_exist"), "{v}");
    assert_eq!(v["error"]["details"]["layers"], json!(["a"]));
    let (c, v) = s.q(&["instance", "remove", "i"]);
    assert_eq!((c, code(&v)), (4, "dependents_exist"), "{v}");
    stop(&s, &id(&started(&s, &["--write-base"])));

    // What that did to the images shows, down to the time alone.
    let img = s.root.instance_dir("i").join("data_disk.img");
    fs::write(&img, b"written").unwrap();
    let (c, v) = start(&s, &["--layer", "a"]);
    assert_eq!((c, code(&v)), (4, "base_changed"), "{v}");
    let (_, v) = s.q(&["layer", "inspect", "i", "a"]);
    assert_eq!(v["result"]["usable"], false);
    assert_eq!(v["result"]["problems"][0]["code"], "base_changed");
    // A layer that is lost anyway holds nobody back.
    stop(&s, &id(&started(&s, &[])));

    let (c, v) = s.q(&["instance", "remove", "i", "--remove-dependents"]);
    assert_eq!(c, 0, "{v}");
    assert!(!s.root.instance_dir("i").exists());
    assert!(names(&store(&s, "layers")).is_empty());

    // Deleted by hand, an instance leaves its layers, which can still go.
    s.instance("j");
    let (c, v) = s.q(&["start", "j", "--audio-backend", "none", "--layer", "a"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&v["result"]));
    fs::remove_dir_all(s.root.instance_dir("j")).unwrap();
    let (_, v) = s.q(&["layer", "list"]);
    assert_eq!(
        v["result"]["layers"][0]["problems"][0]["code"], "instance_not_found",
        "{v}"
    );
    let (c, v) = s.q(&["layer", "remove", "j", "a"]);
    assert_eq!(c, 0, "{v}");
}

/// Settings that point elsewhere for a while cost a layer nothing, so it still
/// keeps a plain session off the images it lies on.
#[test]
fn a_layer_counts_while_its_images_are_whole() {
    let s = setup();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
    let env = s.root.instance_dir("i").join("instance.env");
    let was = fs::read_to_string(&env).unwrap();
    let other = s.root.path().join("other.img");
    fs::copy(s.root.instance_dir("i").join("data_disk.img"), &other).unwrap();
    let lines: Vec<String> = was
        .lines()
        .map(|l| {
            if l.starts_with("DATA_IMG=") {
                format!("DATA_IMG={}", other.display())
            } else {
                l.into()
            }
        })
        .collect();
    fs::write(&env, lines.join("\n") + "\n").unwrap();
    let (c, v) = start(&s, &["--layer", "a"]);
    assert_eq!((c, code(&v)), (4, "base_changed"), "{v}");
    let (c, v) = start(&s, &[]);
    assert_eq!((c, code(&v)), (4, "dependents_exist"), "{v}");
    fs::write(&env, was).unwrap();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
}

/// A layer moved away and linked back is not emptied through the link.
#[test]
fn a_linked_layer_is_left_alone() {
    let s = setup();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
    let (at, away) = (store(&s, "layers").join("a"), s.root.path().join("away"));
    fs::rename(&at, &away).unwrap();
    std::os::unix::fs::symlink(&away, &at).unwrap();
    for args in [
        &["layer", "remove", "i", "a"][..],
        &["layer", "inspect", "i", "a"],
        &["start", "i", "--audio-backend", "none", "--layer", "a"],
    ] {
        let (c, v) = s.q(args);
        assert_eq!((c, code(&v)), (4, "layer_unreadable"), "{args:?}: {v}");
    }
    let (c, v) = start(&s, &[]);
    assert_eq!((c, code(&v)), (4, "dependents_exist"), "{v}");
    // Listed, so that whoever is refused finds it.
    let (_, v) = s.q(&["layer", "list", "i"]);
    let l = &v["result"]["layers"][0];
    assert_eq!((&l["name"], &l["usable"]), (&json!("a"), &json!(false)), "{v}");
    assert_eq!(l["problems"][0]["code"], "layer_unreadable");
    assert!(away.join("rootfs.qcow2").exists() && away.join("layer.json").exists());
    fs::remove_file(&at).unwrap();
    fs::rename(&away, &at).unwrap();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
}

/// QEMU is given every overlay by its role, so none may be left out or shared.
#[test]
fn a_layer_owns_every_overlay() {
    let s = setup();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
    let dir = store(&s, "layers").join("a");
    let refused = |want: &str| {
        let (_, v) = s.q(&["layer", "inspect", "i", "a"]);
        assert_eq!(v["result"]["usable"], false, "{v}");
        assert_eq!(v["result"]["problems"][0]["code"], want, "{v}");
        let (c, v) = start(&s, &["--layer", "a"]);
        assert_eq!((c, code(&v)), (4, want), "{v}");
    };
    let second = s.root.path().join("second");
    fs::hard_link(dir.join("data.qcow2"), &second).unwrap();
    refused("overlay_corrupt");
    fs::remove_file(&second).unwrap();
    let meta = fs::read(dir.join("layer.json")).unwrap();
    let mut v: Value = serde_json::from_slice(&meta).unwrap();
    v["disks"].as_array_mut().unwrap().retain(|d| d["role"] != "data");
    fs::write(dir.join("layer.json"), v.to_string()).unwrap();
    refused("layer_unreadable");
    fs::write(dir.join("layer.json"), meta).unwrap();
    stop(&s, &id(&started(&s, &["--layer", "a"])));
}

/// A reservation may never be started, so it moves nobody's ports.
#[test]
fn a_reservation_is_no_neighbour() {
    let s = setup();
    let r = started(&s, &["--ephemeral"]);
    let ssh = r["endpoints"]["ssh"].as_str().unwrap().to_string();
    stop(&s, &id(&r));
    let (c, v) = s.q(&["reserve", "i"]);
    assert_eq!(c, 0, "{v}");
    let _other = std::net::TcpListener::bind(&ssh).unwrap();
    let (c, v) = start(&s, &["--ephemeral"]);
    assert_eq!((c, code(&v)), (4, "port_in_use"), "{v}");
}

/// The first part of the exit test: two restores at once, each its own.
#[test]
fn two_restores_run_apart_from_each_other_and_their_origin() {
    let (s, origin) = snapshotted(json!({}));
    let before = base_of(&s);
    let o = record(&s, &origin);
    // The origin runs on, with nothing of the snapshot left in its layer.
    assert_eq!(o["observed"]["qmp"]["status"], "running");
    assert_eq!(o["operation"], Value::Null);
    assert_eq!(o["snapshots"][0]["name"], "snap");
    let layer = store(&s, "layers").join("a/rootfs.qcow2");
    assert_eq!(image(&layer)["snapshots"], json!([]));
    let (_, v) = s.q(&["snapshot", "inspect", "i", "snap"]);
    let snap = &v["result"];
    assert_eq!(snap["usable"], true, "{snap}");
    assert_eq!(snap["origin"]["session"], origin.as_str());
    assert_eq!(snap["compat"]["machine"], "virt-10.1", "the alias was recorded");

    let a = started(&s, &["--from", "snap", "--observe", "2"]);
    let b = started(&s, &["--from", "snap", "--layer", "kept", "--observe", "2"]);
    for r in [&a, &b] {
        assert_eq!(r["kind"], "restore");
        assert_eq!(r["restore"]["origin_session"], origin.as_str());
        assert!(r["restore"]["verified_at"].is_string(), "{}", r["restore"]);
        let at = r["restore"]["attempts"].as_array().unwrap();
        assert_eq!((at.len(), &at[0]["result"]), (1, &json!("ok")));
        // The boot is the origin's, and says so.
        assert_eq!(r["boots"][0]["boot_id"], BOOT);
        assert_eq!(r["boots"][0]["inherited"], true);
        assert_eq!(r["boots"][0]["origin_session"], origin.as_str());
        // The guest was told the origin's channel before this session existed.
        assert_eq!(r["channel"], origin.as_str());
        assert_eq!(r["identity"]["montero_session"], origin.as_str());
    }
    assert_eq!(
        (&a["disks"]["mode"], &b["disks"]["mode"]),
        (&json!("copy"), &json!("layer"))
    );

    // A command over each one's own key, and nobody else's.
    let exec = |id: &str| s.q(&["exec", id, "--", "echo", "here"]);
    for r in [&a, &b] {
        let (c, v) = exec(&id(r));
        assert_eq!((c, v["result"]["stdout"].as_str()), (0, Some("here\n")), "{v}");
    }
    // As pinned over each one's console: the third field on, past its own alias.
    let host_key = |r: &Value| {
        let known = record(&s, &id(r))["access"]["known_hosts"]
            .as_str()
            .unwrap()
            .to_string();
        let line = fs::read_to_string(known).unwrap();
        line.split_whitespace().nth(2).unwrap().to_string()
    };
    let hosts = [host_key(&a), host_key(&b), host_key(&o)];
    assert!(
        hosts[0] != hosts[1] && hosts[0] != hosts[2] && hosts[1] != hosts[2],
        "{hosts:?}"
    );
    let ssh = |key: &Value, to: &Value| {
        let addr = to["endpoints"]["ssh"].as_str().unwrap();
        std::process::Command::new(s.root.path().join("bin/ssh"))
            .args(["-F", "/dev/null", "-i"])
            .arg(Path::new(key["paths"]["dir"].as_str().unwrap()).join("ssh/id_ed25519"))
            .args([
                "-p",
                addr.rsplit(':').next().unwrap(),
                "root@127.0.0.1",
                "--",
                "echo in",
            ])
            .output()
            .unwrap()
            .status
            .code()
    };
    for (i, key) in [&a, &b, &o].iter().enumerate() {
        for (j, to) in [&a, &b, &o].iter().enumerate() {
            assert_eq!(ssh(key, to), Some(if i == j { 0 } else { 255 }), "key {i} at guest {j}");
        }
    }

    // Each writes its own overlay, over images nobody wrote.
    let copy = PathBuf::from(a["disks"]["directory"].as_str().unwrap());
    let kept = store(&s, "layers").join("kept");
    let ran = |d: &Path| image(&d.join("rootfs.qcow2"))["files"]["sessions"].clone();
    assert_eq!(ran(&copy), json!([origin, id(&a)]));
    assert_eq!(ran(&kept), json!([origin, id(&b)]));
    assert_eq!(before, base_of(&s));

    // The copy goes with its session, the layer stays and boots cold.
    stop(&s, &id(&a));
    stop(&s, &id(&b));
    assert!(!copy.exists());
    let again = started(&s, &["--layer", "kept"]);
    assert_eq!(again["kind"], "boot");
    assert!(!again["launch"]["qemu_argv"].to_string().contains("loadvm"));
    let (c, v) = start(&s, &["--from", "snap", "--layer", "kept"]);
    assert_eq!((c, code(&v)), (4, "layer_exists"), "{v}");
    let (c, v) = start(&s, &["--from", "nope"]);
    assert_eq!((c, code(&v)), (2, "snapshot_not_found"), "{v}");
    let (c, v) = s.q(&["snapshot", "remove", "i", "snap"]);
    assert_eq!(c, 0, "{v}");
}

#[test]
fn a_snapshot_needs_a_layer_and_a_free_name() {
    let s = setup();
    let e = id(&started(&s, &["--ephemeral"]));
    let (c, v) = s.q(&["snapshot", "create", &e, "snap"]);
    assert_eq!((c, code(&v)), (4, "layer_needed"), "{v}");
    let a = id(&started(&s, &["--layer", "a"]));
    for bad in ["../up", ".hidden", "a/b", ""] {
        let (c, v) = s.q(&["snapshot", "create", &a, bad]);
        assert_eq!((c, code(&v)), (2, "invalid_name"), "{bad}: {v}");
    }
    let (c, v) = s.q(&["snapshot", "create", &a, "snap"]);
    assert_eq!(c, 0, "{v}");
    // Without access there is nothing to hold a restore to, and it says so.
    assert!(v["result"]["baseline_problem"].is_string());
    let (c, v) = start(&s, &["--from", "snap", "--observe", "5"]);
    assert_eq!((c, code(&v)), (4, "baseline_missing"), "{v}");
    let (c, v) = s.q(&["snapshot", "create", &a, "snap"]);
    assert_eq!((c, code(&v)), (4, "snapshot_exists"), "{v}");
}

/// However a create fails, the session runs on and nothing is listed.
#[test]
fn a_create_that_fails_leaves_the_session_running() {
    for (how, args, want) in [
        ("error", &[][..], (5, "snapshot_failed")),
        ("slow:4", &["--timeout", "2"], (7, "snapshot_timeout")),
    ] {
        let s = setup();
        let env = s.with(&[("FAKE_QEMU_SAVEVM", how)]);
        let (c, v) = s.q_env(&["start", "i", "--audio-backend", "none", "--layer", "a"], &env);
        assert_eq!(c, 0, "{v}");
        let sid = id(&v["result"]);
        let (c, v) = s.q(&[&["snapshot", "create", &sid, "snap"], args].concat());
        assert_eq!((c, code(&v)), want, "{how}: {v}");
        until("the guest to run on", || {
            let r = record(&s, &sid);
            r["operation"].is_null() && r["observed"]["qmp"]["status"] == "running"
        });
        assert_eq!(record(&s, &sid)["state"], "running");
        assert_eq!(s.q(&["snapshot", "list"]).1["result"]["snapshots"], json!([]));
        assert!(names(&store(&s, "snapshots")).is_empty());
        assert_eq!(
            image(&store(&s, "layers").join("a/rootfs.qcow2"))["snapshots"],
            json!([])
        );
    }
}

/// A create has the instance as well, and stop returns once it is free.
#[test]
fn a_stop_waits_for_the_create_it_ends() {
    // Also for one whose guest has just gone by itself.
    for gone in [false, true] {
        let mut s = setup();
        s.env.insert("FAKE_QEMU_IMG_SLOW".into(), "check".into());
        let sid = on_layer(&s, "slow:1");
        let mut maker = creating(&s, &sid);
        until("the checks", || record(&s, &sid)["operation"]["phase"] == "verifying");
        if gone {
            let qemu = record(&s, &sid)["qemu"]["pid"].as_i64().unwrap() as i32;
            // SAFETY: this test's own QEMU.
            unsafe { libc::kill(qemu, libc::SIGKILL) };
            until("the end", || record(&s, &sid)["state"] == "exited");
        }
        stop(&s, &sid);
        let (c, v) = s.q(&["instance", "remove", "i", "--remove-dependents"]);
        assert_eq!(c, 0, "{v}");
        assert!(!maker.wait().unwrap().success());
        assert!(names(&store(&s, "snapshots")).is_empty());
    }
}

/// The creator is killed with the guest paused: the supervisor resumes it.
#[test]
fn a_killed_create_is_undone_by_the_supervisor() {
    let s = setup();
    let sid = on_layer(&s, "slow:2");
    let mut maker = creating(&s, &sid);
    // A second one is told of the first.
    let (c, v) = s.q(&["snapshot", "create", &sid, "other"]);
    assert_eq!((c, code(&v)), (4, "session_busy"), "{v}");
    maker.kill().unwrap();
    maker.wait().unwrap();
    until("the supervisor to undo it", || {
        let r = record(&s, &sid);
        r["operation"].is_null() && r["observed"]["qmp"]["status"] == "running"
    });
    assert!(names(&store(&s, "snapshots")).is_empty());
    assert_eq!(
        image(&store(&s, "layers").join("a/rootfs.qcow2"))["snapshots"],
        json!([])
    );
    // And the session can still be snapshotted.
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!(c, 0, "{v}");
}

/// QEMU dies in the middle of savevm, or is stopped, or everything goes at once.
/// Nothing is listed, and the layer boots cold with what that left cleared away.
#[test]
fn an_end_while_saving_keeps_the_layer() {
    for how in ["dies", "is stopped", "goes with its supervisor and the maker"] {
        let mut s = setup();
        let calls = s.root.path().join("qemu-img.log");
        s.env.insert("FAKE_QEMU_IMG_LOG".into(), calls.display().to_string());
        let sid = on_layer(&s, if how == "dies" { "die" } else { "slow:3" });
        if how == "dies" {
            let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
            assert_eq!(c, 5, "{v}");
            until("the session to end", || record(&s, &sid)["state"] == "exited");
        } else {
            let mut maker = creating(&s, &sid);
            if how == "is stopped" {
                stop(&s, &sid);
                let out = maker.wait_with_output().unwrap();
                let v: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!((out.status.code(), code(&v)), (Some(5), "session_ended"), "{v}");
            } else {
                let r = record(&s, &sid);
                // SAFETY: the test's own supervisor, first so it undoes nothing.
                unsafe { libc::kill(r["supervisor"]["pid"].as_i64().unwrap() as i32, libc::SIGKILL) };
                maker.kill().unwrap();
                maker.wait().unwrap();
                crash(&s, &r);
            }
        }
        let r = record(&s, &sid);
        let left = if r["operation"].is_null() {
            "interrupted"
        } else {
            "operation"
        };
        assert_eq!(r[left]["name"], "snap", "QEMU {how}: {r}");
        assert_eq!(s.q(&["snapshot", "list"]).1["result"]["snapshots"], json!([]));
        let repairs = || {
            let log = fs::read_to_string(&calls).unwrap_or_default();
            log.lines()
                .filter(|l| l.starts_with("check") && l.contains("-r leaks"))
                .count()
        };
        fs::remove_file(&calls).ok();
        let again = id(&started(&s, &["--layer", "a"]));
        assert_eq!(repairs(), 2, "one for each overlay, QEMU {how}");
        let layer = store(&s, "layers").join("a/rootfs.qcow2");
        assert_eq!(image(&layer)["snapshots"], json!([]));
        assert!(names(&store(&s, "snapshots")).is_empty(), "QEMU {how}");
        // Once is enough.
        stop(&s, &again);
        stop(&s, &id(&started(&s, &["--layer", "a"])));
        assert_eq!(repairs(), 2);
    }
}

/// QEMU will not drop the state of a snapshot that failed: the guest runs on,
/// and the next snapshot clears it away first.
#[test]
fn a_state_that_stays_is_dropped_by_the_next_create() {
    let mut s = setup();
    let refused = s.root.path().join("refused");
    fs::write(&refused, "2").unwrap();
    s.env.insert("FAKE_QEMU_DELVM".into(), refused.display().to_string());
    let sid = on_layer(&s, "");
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!((c, code(&v)), (5, "snapshot_failed"), "{v}");
    let r = record(&s, &sid);
    assert_eq!(
        (&r["operation"], &r["interrupted"]["name"]),
        (&Value::Null, &json!("snap"))
    );
    assert_eq!(r["observed"]["qmp"]["status"], "running");
    let layer = store(&s, "layers").join("a/rootfs.qcow2");
    assert_eq!(image(&layer)["snapshots"].as_array().unwrap().len(), 1);
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(image(&layer)["snapshots"], json!([]));
    assert_eq!(record(&s, &sid)["interrupted"], Value::Null);
}

/// The maker died after the snapshot had its name: it is made, and said to be.
#[test]
fn a_snapshot_whose_maker_died_last_is_recorded() {
    let s = setup();
    let sid = id(&started(&s, &["--layer", "a"]));
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!(c, 0, "{v}");
    let r = record(&s, &sid);
    let at = Path::new(r["paths"]["dir"].as_str().unwrap()).join("session.json");
    let mut file: Value = serde_json::from_slice(&fs::read(&at).unwrap()).unwrap();
    let meta: Value =
        serde_json::from_slice(&fs::read(store(&s, "snapshots").join("snap/snapshot.json")).unwrap()).unwrap();
    file["snapshots"] = json!([]);
    file["operation"] = json!({
        "kind": "snapshot_create", "name": "snap", "tag": meta["tag"], "by": null, "was_running": true,
        "partial": store(&s, "snapshots").join(".new-gone"), "phase": "verifying", "started_at": "",
    });
    fs::write(&at, file.to_string()).unwrap();
    until("the supervisor to see it", || record(&s, &sid)["operation"].is_null());
    assert_eq!(record(&s, &sid)["snapshots"][0]["name"], "snap");
    let (_, v) = s.q(&["snapshot", "inspect", "i", "snap"]);
    assert_eq!(v["result"]["usable"], true, "{v}");
}

/// The copy fails with the guest paused: it runs on, or stays as it was.
#[test]
fn a_copy_that_fails_puts_the_guest_back() {
    let s = setup();
    let sid = on_layer(&s, "no-copy");
    for paused in [false, true] {
        let was = if paused { "paused" } else { "running" };
        if paused {
            qmp(&record(&s, &sid), "stop");
        }
        let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
        assert_eq!((c, code(&v)), (5, "snapshot_failed"), "{v}");
        assert_eq!(v["error"]["details"]["cause"], "copy_failed", "{v}");
        let r = record(&s, &sid);
        assert_eq!(
            (&r["operation"], r["observed"]["qmp"]["status"].as_str()),
            (&Value::Null, Some(was))
        );
        assert!(names(&store(&s, "snapshots")).is_empty());
    }
    stop(&s, &sid);
    // One that works leaves a paused guest paused too.
    let sid = id(&started(&s, &["--layer", "a"]));
    qmp(&record(&s, &sid), "stop");
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(record(&s, &sid)["observed"]["qmp"]["status"], "paused");
}

/// QEMU or a kernel replaced under a running session: it no longer says what the
/// guest runs.
#[test]
fn a_launch_that_changed_is_not_snapshotted() {
    let s = setup();
    let sid = id(&started(&s, &["--layer", "a"]));
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(s.root.path().join("build/vmlinuz-generic-arm64"), b"another").unwrap();
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!((c, code(&v)), (4, "launch_changed"), "{v}");
    assert_eq!(record(&s, &sid)["observed"]["qmp"]["status"], "running");

    // One replaced between the reservation and the start is the one that runs.
    stop(&s, &sid);
    let sid = id(&s.q(&["reserve", "i"]).1["result"]);
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(s.root.path().join("build/vmlinuz-generic-arm64"), b"a third").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let (c, v) = s.q(&[&["start", "--session", &sid, "--layer", "a"], PLAIN].concat());
    assert_eq!(c, 0, "{v}");
    let (c, v) = s.q(&["snapshot", "create", &sid, "snap"]);
    assert_eq!(c, 0, "{v}");
}

#[test]
fn a_crashed_restore_leaves_no_copy() {
    let (s, _) = snapshotted(json!({}));
    let old = id(&started(&s, &["--from", "snap"]));
    stop(&s, &old);
    // Whatever command comes next clears it, while the record stays.
    for next in [
        &["layer", "list"][..],
        &["snapshot", "list"],
        &["session", "list"],
        &["session", "prune"],
        &["reserve", "i"],
        &["stop", &old],
        &["start", "i", "--ephemeral", "--audio-backend", "none"],
    ] {
        let r = started(&s, &["--from", "snap"]);
        let copy = PathBuf::from(r["disks"]["directory"].as_str().unwrap());
        assert!(copy.join("rootfs.qcow2").exists());
        crash(&s, &r);
        assert!(copy.exists());
        let (c, v) = s.q(next);
        assert_eq!(c, 0, "{v}");
        assert!(!copy.exists(), "{next:?} left the copy of a session that died");
        assert_eq!(record(&s, &id(&r))["id"], r["id"]);
    }
}

/// The same with a layer: it is not taken for one that booted.
#[test]
fn a_crashed_restore_into_a_layer_leaves_it_incomplete() {
    let (s, _) = snapshotted(json!({}));
    let into = &["--from", "snap", "--layer", "b", "--observe", "600", "--attempts", "2"];
    let (c, v) = start(&s, &[&into[..], &["--timeout", "3"]].concat());
    assert_eq!((c, code(&v)), (7, "start_timeout"), "{v}");
    let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
    // It may copy the snapshot once more, so nobody can remove it.
    let (c, v) = s.q(&["snapshot", "remove", "i", "snap"]);
    assert_eq!((c, code(&v)), (4, "snapshot_busy"), "{v}");
    assert_eq!(v["error"]["details"]["sessions"], json!([id(&r)]));
    crash(&s, &r);
    let (_, v) = s.q(&["layer", "inspect", "i", "b"]);
    assert_eq!(
        (&v["result"]["state"], &v["result"]["usable"]),
        (&json!("incomplete"), &json!(false))
    );
    let (c, v) = start(&s, &["--layer", "b"]);
    assert_eq!((c, code(&v)), (4, "layer_incomplete"), "{v}");
    let r = started(&s, &["--from", "snap", "--layer", "b"]);
    assert_eq!(s.q(&["layer", "inspect", "i", "b"]).1["result"]["usable"], true);
    stop(&s, &id(&r));
    stop(&s, &id(&started(&s, &["--layer", "b"])));
}

/// Only a layer that says its restore never finished makes way for another.
#[test]
fn a_restore_replaces_no_layer_it_cannot_read() {
    let (s, _) = snapshotted(json!({}));
    stop(&s, &id(&started(&s, &["--layer", "b"])));
    let meta = store(&s, "layers").join("b/layer.json");
    let was: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    let mut later = was.clone();
    later["schema_version"] = json!(3);
    let mut silent = was.clone();
    silent.as_object_mut().unwrap().remove("state");
    for (text, want) in [
        (later.to_string(), "layer_unreadable"),
        ("{".into(), "layer_unreadable"),
        (silent.to_string(), "layer_exists"),
        (was.to_string(), "layer_exists"),
    ] {
        fs::write(&meta, &text).unwrap();
        let (c, v) = start(&s, &["--from", "snap", "--layer", "b"]);
        assert_eq!((c, code(&v)), (4, want), "{text}: {v}");
        assert_eq!(fs::read_to_string(&meta).unwrap(), text);
        assert!(meta.with_file_name("rootfs.qcow2").exists());
    }
}

/// Once a restore runs, the attempts it had left keep no hold of the snapshot.
#[test]
fn a_running_restore_lets_its_snapshot_go() {
    let (s, _) = snapshotted(json!({}));
    let r = started(&s, &["--from", "snap", "--observe", "1", "--attempts", "3"]);
    let (c, v) = s.q(&["snapshot", "remove", "i", "snap"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(record(&s, &id(&r))["state"], "running");
}

/// An application that is stable in another boot than the snapshot's is another
/// application, also when no reset was reported.
#[test]
fn a_guest_that_booted_again_is_no_restore() {
    let other = "0a1b2c3d-0000-4000-8000-0000000000bb";
    let (s, _) = snapshotted(json!({ "boot_id": other }));
    let (c, v) = start(&s, &["--from", "snap", "--observe", "2"]);
    assert_eq!((c, code(&v)), (5, "restore_unstable"), "{v}");
    let r = &v["error"]["details"]["record"];
    let a = &r["restore"]["attempts"][0];
    assert_eq!(a["reason"]["code"], "app_unstable");
    assert!(a["reason"]["message"].as_str().unwrap().contains("booted again"), "{a}");
    assert_eq!(
        (&a["boots"][1]["boot_id"], &a["boots"][1]["inherited"]),
        (&json!(other), &json!(false))
    );
}

/// A launcher that cannot be started ends the attempt like any other failure.
#[test]
fn a_launcher_that_does_not_start_is_an_attempt() {
    let (s, _) = snapshotted(json!({}));
    let (c, v) = s.q(&["reserve", "i"]);
    assert_eq!(c, 0, "{v}");
    let sid = id(&v["result"]);
    let dir = PathBuf::from(record(&s, &sid)["paths"]["dir"].as_str().unwrap());
    fs::create_dir(dir.join("launcher.log")).unwrap();
    assert_eq!(record(&s, &sid)["started_at"], Value::Null);
    let args = [
        &["start", "--session", &sid, "--from", "snap", "--attempts", "1"],
        PLAIN,
    ]
    .concat();
    let (c, v) = s.q(&args);
    assert!(record(&s, &sid)["started_at"].is_string());
    assert_eq!((c, code(&v)), (5, "restore_failed"), "{v}");
    assert_eq!(v["error"]["details"]["reason"], "launch_failed");
    let a = &v["error"]["details"]["record"]["restore"]["attempts"][0];
    assert_eq!(a["result"], "failed");
    assert!(!dir.join("disks").exists());
}

/// The supervisor is this very program, gone by the time it is to be run.
#[test]
fn a_supervisor_that_does_not_start_leaves_no_layer() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let (s, _) = snapshotted(json!({}));
    let program = s.root.path().join("qengine-gone");
    fs::copy(common::qengine(), &program).unwrap();
    let child = std::process::Command::new(&program)
        .env_clear()
        .envs(s.root.base_env())
        .envs(&s.env)
        .args(["--root", s.root.path().to_str().unwrap(), "--json"])
        .args([&["start", "i", "--from", "snap", "--layer", "b"], PLAIN].concat())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // It has been executed by now and is far from starting its supervisor.
    fs::remove_file(&program).unwrap();
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(code(&v), "supervisor_spawn_failed", "{v}");
    let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
    assert_eq!(r["state"], "failed");
    assert_eq!(names(&store(&s, "layers")), ["a"]);
    // Nothing kept the snapshot either.
    let (c, v) = s.q(&["snapshot", "remove", "i", "snap"]);
    assert_eq!(c, 0, "{v}");
}

/// Of two starts on one reservation one runs, with everything it needs.
#[test]
fn a_reservation_is_taken_up_once() {
    let s = setup();
    started(&s, &["--layer", "n"]);
    let sid = id(&s.q(&["reserve", "i"]).1["result"]);
    let both: Vec<(i32, Value)> = std::thread::scope(|t| {
        let of = |layer: &'static str| {
            let (s, sid) = (&s, &sid);
            t.spawn(move || s.q(&[&["start", "--session", sid, "--layer", layer], PLAIN].concat()))
        };
        let all = [of("a"), of("b")];
        all.map(|h| h.join().unwrap()).into()
    });
    let lost: Vec<_> = both.iter().filter(|(c, _)| *c != 0).collect();
    assert_eq!(lost.len(), 1, "{both:?}");
    assert!(
        ["session_already_started", "session_stopped"].contains(&code(&lost[0].1)),
        "{lost:?}"
    );
    let r = record(&s, &sid);
    assert_eq!(
        (&r["state"], r["observed"]["qmp"]["status"].as_str()),
        (&json!("running"), Some("running")),
        "{r}"
    );
    for f in ["qmp", "serial"] {
        assert!(Path::new(r["endpoints"][f].as_str().unwrap()).exists(), "{f}");
    }
    assert!(Path::new(r["paths"]["tmp"].as_str().unwrap()).is_dir());
    // And the one that lost left no layer.
    assert_eq!(names(&store(&s, "layers")).len(), 2);
}

/// Only what is certainly a session's copy is cleared away.
#[test]
fn a_sweep_deletes_no_layer() {
    let s = setup();
    for name in ["disks", "a"] {
        stop(&s, &id(&started(&s, &["--layer", name])));
    }
    let sessions = s.root.path().join("state");
    let layers = store(&s, "layers");
    std::os::unix::fs::symlink(&layers, sessions.join("abcdefghij")).unwrap();
    // The same entry in a directory that is no link, and one nobody locked.
    let real = sessions.join("abcdefghik");
    fs::create_dir(&real).unwrap();
    fs::rename(layers.join("a"), real.join("disks")).unwrap();
    let own = sessions.join("abcdefghim").join("disks");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join("mine"), "x").unwrap();
    // What a removal that was killed leaves goes.
    let empty = sessions.join("abcdefghin").join("disks");
    fs::create_dir_all(&empty).unwrap();
    let (c, v) = s.q(&["layer", "list"]);
    assert_eq!(c, 0, "{v}");
    for kept in [
        layers.join("disks/layer.json"),
        real.join("disks/layer.json"),
        own.join("mine"),
    ] {
        assert!(kept.exists(), "{}", kept.display());
    }
    assert!(!empty.exists());
}

/// QEMU dying under observation ends the attempt, not the window.
#[test]
fn an_attempt_ends_with_its_qemu() {
    let (s, _) = snapshotted(json!({}));
    let (c, v) = start(&s, &["--from", "snap", "--observe", "600", "--timeout", "3"]);
    assert_eq!((c, code(&v)), (7, "start_timeout"), "{v}");
    let sid = v["error"]["details"]["session"].as_str().unwrap().to_string();
    until("the window", || record(&s, &sid)["restore"]["phase"] == "observing");
    let pid = record(&s, &sid)["qemu"]["pid"].as_i64().unwrap() as i32;
    // SAFETY: this test's own QEMU.
    unsafe { libc::kill(pid, libc::SIGKILL) };
    until("the session to end", || record(&s, &sid)["state"] == "failed");
    let r = record(&s, &sid);
    assert_eq!(r["restore"]["attempts"][0]["reason"]["code"], "app_unstable", "{r}");
    assert!(!Path::new(r["disks"]["directory"].as_str().unwrap()).exists());
}

#[test]
fn a_state_that_does_not_load_is_not_retried() {
    let (mut s, _) = snapshotted(json!({}));
    let fails = s.root.path().join("fails");
    fs::write(&fails, "1").unwrap();
    s.env.insert("FAKE_QEMU_LOADVM".into(), fails.display().to_string());
    let (c, v) = start(&s, &["--from", "snap", "--observe", "2", "--attempts", "3"]);
    assert_eq!((c, code(&v)), (5, "restore_failed"), "{v}");
    assert_eq!(v["error"]["details"]["reason"], "load_failed");
    let r = &v["error"]["details"]["record"];
    let at = r["restore"]["attempts"].as_array().unwrap();
    assert_eq!((at.len(), at[0]["result"].as_str()), (1, Some("failed")));
    assert!(!Path::new(r["disks"]["directory"].as_str().unwrap()).exists());
}

/// Every attempt is kept with its reason, and the last one decides.
#[test]
fn attempts_are_recorded() {
    // The render thread did not come back with the guest.
    let (s, origin) = snapshotted(json!({ "threads": [[663, 950, "Thread (pooled)"]] }));
    let (c, v) = start(
        &s,
        &["--from", "snap", "--layer", "b", "--observe", "2", "--attempts", "2"],
    );
    assert_eq!((c, code(&v)), (5, "restore_unstable"), "{v}");
    assert_eq!(v["error"]["details"]["reason"], "app_unstable");
    let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
    assert_eq!(
        (&r["state"], &r["restore"]["phase"]),
        (&json!("failed"), &json!("failed"))
    );
    let at = r["restore"]["attempts"].as_array().unwrap();
    assert_eq!(at.len(), 2);
    for (i, a) in at.iter().enumerate() {
        assert_eq!((&a["number"], &a["result"]), (&json!(i + 1), &json!("failed")));
        assert_eq!(a["reason"]["code"], "app_unstable");
        assert!(a["reason"]["message"].as_str().unwrap().contains("AudioRender"), "{a}");
        assert_eq!(a["boots"][0]["inherited"], true);
        let evidence = names(Path::new(a["evidence"].as_str().unwrap()));
        for f in ["health.json", "serial.log", "launcher.log"] {
            assert!(evidence.iter().any(|n| n == f), "attempt {} has {evidence:?}", i + 1);
        }
    }
    // What the last one saw is at the top as well.
    for f in ["boots", "applications"] {
        assert!(!r[f].as_array().unwrap().is_empty(), "{f}: {r}");
        assert_eq!(r[f], at[1][f]);
    }
    assert_eq!(r["restore"]["clock"], at[1]["clock"]);
    // The layer it was to become is not left half made, and the origin runs.
    assert!(!store(&s, "layers").join("b").exists());
    assert_eq!(record(&s, &origin)["state"], "running");
}

/// The attempt that worked is what the record shows, and the one before it
/// keeps its own.
#[test]
fn a_second_attempt_can_work() {
    let threads = json!([[663, 950, "Thread (pooled)"]]);
    let (s, origin) = snapshotted(json!([{ "threads": threads }, {}]));
    let r = started(&s, &["--from", "snap", "--observe", "2", "--attempts", "3"]);
    let at = r["restore"]["attempts"].as_array().unwrap();
    let results: Vec<&str> = at.iter().map(|a| a["result"].as_str().unwrap()).collect();
    assert_eq!(results, ["failed", "ok"], "{at:?}");
    assert_eq!(at[0]["reason"]["code"], "app_unstable");
    assert_eq!(at[0]["boots"][0]["boot_id"], BOOT);
    assert_eq!((&r["state"], &r["kind"]), (&json!("running"), &json!("restore")));
    assert_eq!((&r["failure"], &r["resets"]), (&Value::Null, &json!(0)));
    assert_eq!(
        (
            r["boots"].as_array().unwrap().len(),
            r["applications"].as_array().unwrap().len()
        ),
        (1, 1)
    );
    assert_eq!(r["boots"][0]["origin_session"], origin.as_str());
    let (c, v) = s.q(&["exec", &id(&r), "--", "echo", "in"]);
    assert_eq!((c, v["result"]["stdout"].as_str()), (0, Some("in\n")), "{v}");
}

/// A step the guest's own timesyncd makes after the restore is in the record.
#[test]
fn a_clock_step_is_recorded() {
    let entry = |n: u64, ms: u64, ahead: u64| {
        json!({ "__CURSOR": format!("s=ab;i={n}"), "_BOOT_ID": BOOT.replace('-', ""),
                "__MONOTONIC_TIMESTAMP": (ms * 1000).to_string(),
                "__REALTIME_TIMESTAMP": ((1_797_998_000_000u64 + ms + ahead) * 1000).to_string(),
                "_PID": "400", "MESSAGE": "on" })
    };
    let (s, _) = snapshotted(json!({ "journal": [entry(3, 900_000, 0), entry(4, 901_000, 7_000)] }));
    let r = started(&s, &["--from", "snap", "--observe", "2"]);
    until("the step", || {
        let c = record(&s, &id(&r))["restore"]["clock"].clone();
        c["steps"][0]["by_ms"] == 7000 && c["steps"][0]["source"] == "journal"
    });
    assert!(record(&s, &id(&r))["restore"]["clock"]["offset_ms"].is_number());
}

#[test]
fn a_restore_out_of_its_lease_says_so() {
    let (s, _) = snapshotted(json!({}));
    let (c, v) = start(&s, &["--from", "snap", "--observe", "600", "--lease", "3s"]);
    assert_eq!((c, code(&v)), (8, "lease_expired"), "{v}");
    let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
    assert_eq!(r["restore"]["attempts"][0]["reason"]["code"], "lease_expired");
}

/// `access prepare` empties a restored guest's stream of what its origin sent.
/// That does not begin one again that reached its cap.
#[test]
fn a_restore_does_not_reopen_an_ended_stream() {
    let (mut s, _) = snapshotted(json!({}));
    s.env.insert("QENGINE_TEST_JOURNAL_CAP".into(), "100000".into());
    let r = started(&s, &["--from", "snap"]);
    let sid = id(&r);
    let stream = PathBuf::from(r["paths"]["journal_stream"].as_str().unwrap());
    fs::write(&stream, "x".repeat(100_000)).unwrap();
    until("the cut", || !record(&s, &sid)["journal_cut"].is_null());
    let (c, v) = s.q(&["access", "prepare", &sid, "--timeout", "30"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(v["result"]["journal"], "virtio");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(fs::metadata(&stream).unwrap().len(), 0);
    assert_eq!(record(&s, &sid)["journal_cut"]["bytes"], 100_000);
}

#[test]
fn a_stopped_application_has_nothing_to_observe() {
    let s = with_guest(json!({}));
    let file = s.root.path().join("guest.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    state["state"] = json!("T");
    fs::write(&file, state.to_string()).unwrap();
    let origin = id(&started(&s, &["--layer", "a"]));
    let (c, v) = s.q(&["access", "prepare", &origin, "--timeout", "60"]);
    assert_eq!(c, 0, "{v}");
    let (c, v) = s.q(&["snapshot", "create", &origin, "snap"]);
    assert_eq!(c, 0, "{v}");
    let (c, v) = start(&s, &["--from", "snap", "--observe", "2"]);
    assert_eq!((c, code(&v)), (4, "application_stopped"), "{v}");
    // It can still be resumed without.
    stop(&s, &id(&started(&s, &["--from", "snap"])));
}

/// A snapshot with no baseline: the origin's restarts still are not this guest's.
#[test]
fn restarts_before_a_snapshot_without_a_baseline_do_not_count() {
    let s = with_guest(json!({}));
    let file = s.root.path().join("guest.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    state["n_restarts"] = json!(2);
    fs::write(&file, state.to_string()).unwrap();
    let origin = id(&started(&s, &["--layer", "a"]));
    let (c, v) = s.q(&["snapshot", "create", &origin, "snap"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(v["result"]["baseline"], Value::Null);
    let r = id(&started(&s, &["--from", "snap"]));
    let (c, v) = s.q(&["access", "prepare", &r, "--timeout", "60"]);
    assert_eq!(c, 0, "{v}");
    let (c, v) = s.q(&["health", &r, "--observe", "2", "--require-stable-app"]);
    assert_eq!(c, 0, "{v}");
}

/// On a filesystem too small for it, a restore is refused before it leaves
/// anything, and a create before the guest is paused.
#[test]
fn what_does_not_fit_is_refused() {
    let (s, origin) = snapshotted(json!({}));
    let small = s.root.path().join("small");
    fs::create_dir(&small).unwrap();
    let on_tmpfs = |at: &Path, env: &[(&str, &str)], args: &[&str], after: &str| -> Option<(Value, String)> {
        let out = std::process::Command::new("unshare")
            .args(["-Urm", "sh", "-c"])
            .arg("at=$1; shift; mount -t tmpfs -o size=32m tmpfs \"$at\" || exit 99; \"$@\"; echo; ls -A \"$at\"")
            .args(["sh", at.to_str().unwrap()])
            .arg(common::qengine())
            .args(["--root", s.root.path().to_str().unwrap(), "--json"])
            .args(args)
            .env_clear()
            .envs(s.root.base_env())
            .envs(&s.env)
            .envs(env.iter().copied())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        if out.status.code() == Some(99) || text.is_empty() {
            eprintln!("skipped, no user namespace with a tmpfs here");
            return None;
        }
        let (v, left) = text.split_once('\n').unwrap();
        let v: Value = serde_json::from_str(v).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert!(!left.contains(after), "left {left}");
        Some((v, left.into()))
    };
    let created = on_tmpfs(
        &s.root.path().join("build/snapshots"),
        &[],
        &["snapshot", "create", &origin, "second"],
        "second",
    );
    let Some((v, _)) = created else { return };
    assert_eq!(code(&v), "insufficient_space", "{v}");
    let r = record(&s, &origin);
    assert_eq!(
        (&r["operation"], r["observed"]["qmp"]["status"].as_str()),
        (&Value::Null, Some("running"))
    );
    let events = fs::read_to_string(Path::new(r["paths"]["dir"].as_str().unwrap()).join("qmp-events.jsonl")).unwrap();
    assert_eq!(
        events.matches("\"STOP\"").count(),
        1,
        "paused for a snapshot refused: {events}"
    );

    // Its ports would be another program's to a start that cannot see it.
    stop(&s, &origin);
    let state = [("QENGINE_STATE_DIR", small.to_str().unwrap())];
    let ask = ["snapshot", "inspect", "i", "snap", "--require-usable"];
    let (v, _) = on_tmpfs(&small, &state, &ask, "disks").unwrap();
    assert_eq!(v["error"]["details"]["copy"]["fits"], false, "{v}");
    assert_eq!(
        v["error"]["details"]["problems"][0]["code"], "insufficient_space",
        "{v}"
    );
    let args = [&["start", "i", "--from", "snap"], PLAIN].concat();
    let (v, left) = on_tmpfs(&small, &state, &args, "disks").unwrap();
    assert_eq!(
        (code(&v), &v["status"]),
        ("insufficient_space", &json!("conflict")),
        "{v}"
    );
    let d = &v["error"]["details"];
    assert!(
        d["needed_bytes"].as_u64() > d["available_bytes"].as_u64() && d["path"].is_string(),
        "{v}"
    );
    assert!(
        left.lines().all(|l| l.is_empty() || l.starts_with('.')),
        "a refusal made a session: {left}"
    );
}

#[test]
fn a_stop_ends_a_restore_as_cancelled() {
    let (s, _) = snapshotted(json!({}));
    let (c, v) = start(&s, &["--from", "snap", "--observe", "600", "--timeout", "3"]);
    assert_eq!((c, code(&v)), (7, "start_timeout"), "{v}");
    let sid = v["error"]["details"]["session"].as_str().unwrap().to_string();
    let r = record(&s, &sid);
    assert_eq!(r["state"], "starting", "a restore under observation is not running yet");
    stop(&s, &sid);
    let r = record(&s, &sid);
    assert_eq!(r["failure"]["code"], "cancelled");
    assert_eq!(r["restore"]["attempts"][0]["result"], "stopped");
    assert!(!Path::new(r["disks"]["directory"].as_str().unwrap()).exists());
}

/// One launch difference at a time, each refused before anything is made and
/// named, and the instance's own launch still taken afterwards.
#[test]
fn a_different_launch_is_refused_by_name() {
    let (s, _) = snapshotted(json!({}));
    let sessions = |s: &S| {
        s.q(&["session", "list"]).1["result"]["sessions"]
            .as_array()
            .unwrap()
            .len()
    };
    let before = sessions(&s);
    let refused = |env: &std::collections::BTreeMap<String, String>, args: &[&str], field: &str| {
        let (c, v) = s.q_env(&[&["start", "i", "--from", "snap"], PLAIN, args].concat(), env);
        assert_eq!((c, code(&v)), (4, "snapshot_incompatible"), "{field}: {v}");
        let fields: Vec<&str> = v["error"]["details"]["mismatches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["field"].as_str().unwrap())
            .collect();
        assert!(fields.contains(&field), "{field} not in {fields:?}");
        assert!(v["error"]["message"].as_str().unwrap().contains(field), "{v}");
        let (_, v) = s.q_env(&["snapshot", "inspect", "i", "snap"], env);
        assert_eq!(v["result"]["usable"], false, "inspect disagrees about {field}: {v}");
    };
    refused(&s.with(&[("MEM", "3G")]), &[], "memory_mib");
    let (c, v) = s.q_env(
        &["snapshot", "inspect", "i", "snap", "--require-usable"],
        &s.with(&[("MEM", "3G")]),
    );
    assert_eq!((c, code(&v)), (4, "snapshot_unusable"), "{v}");
    assert_eq!(s.q(&["snapshot", "inspect", "i", "snap", "--require-usable"]).0, 0);
    refused(&s.with(&[("CPU", "cortex-a53")]), &[], "cpu");
    refused(&s.with(&[("SMP", "2")]), &[], "smp");
    refused(&s.with(&[("FAKE_QEMU_VERSION", "10.1.1")]), &[], "qemu_version");
    refused(&s.with(&[("FAKE_QEMU_MACHINE", "virt-10.2")]), &[], "machine");
    for file in ["vmlinuz-generic-arm64", "initrd-generic-arm64"] {
        let p = s.root.path().join("build").join(file);
        let was = fs::read(&p).unwrap();
        fs::write(&p, b"another").unwrap();
        let field = if file.starts_with('v') {
            "kernel_sha256"
        } else {
            "initrd_sha256"
        };
        refused(&s.env, &[], field);
        fs::write(&p, was).unwrap();
    }
    // One from another host, as a copied build/ would bring.
    let meta = store(&s, "snapshots").join("snap/snapshot.json");
    let was = fs::read_to_string(&meta).unwrap();
    let mut other: Value = serde_json::from_str(&was).unwrap();
    other["compat"]["host"] = json!("another");
    fs::write(&meta, other.to_string()).unwrap();
    refused(&s.env, &[], "host");
    fs::write(&meta, was).unwrap();
    // virgl is refused for what it is, not as a difference.
    let (c, v) = start(&s, &["--from", "snap", "--gl"]);
    assert_eq!((c, code(&v)), (3, "snapshot_unsupported"), "{v}");
    assert_eq!(sessions(&s), before, "a refusal made a session");
    stop(&s, &id(&started(&s, &["--from", "snap"])));

    fs::write(s.root.instance_dir("i").join("data_disk.img"), b"other").unwrap();
    let (c, v) = start(&s, &["--from", "snap"]);
    assert_eq!((c, code(&v)), (4, "base_changed"), "{v}");
    assert!(v["error"]["details"]["mismatches"].to_string().contains("data"), "{v}");
}

#[test]
fn what_cannot_be_saved_is_refused_and_never_swapped() {
    let s = setup();
    // virgl, asked for by the caller.
    let (_, v) = s.q(&["inspect", "i"]);
    assert_eq!(v["result"]["snapshot_support"]["snapshots"], "supported", "{v}");
    let (_, v) = s.q(&["inspect", "i", "--gl"]);
    let sup = &v["result"]["snapshot_support"];
    assert_eq!(sup["snapshots"], "unsupported");
    assert_eq!(sup["reasons"][0]["code"], "virgl", "{sup}");
    let r = started(&s, &["--layer", "gl", "--gl"]);
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!((c, code(&v)), (3, "snapshot_unsupported"), "{v}");
    assert_eq!(record(&s, &id(&r))["observed"]["qmp"]["status"], "running");
    stop(&s, &id(&r));

    // virtio-sound, which its Legacy rootfs asks for.
    s.root.add_fixture("armhf-virtio-sound", "v");
    let (_, v) = s.q(&["inspect", "v", "--no-gl"]);
    let sup = &v["result"]["snapshot_support"];
    assert_eq!(sup["snapshots"], "unsupported", "{sup}");
    assert!(sup["reasons"].to_string().contains("virtio_sound"), "{sup}");
    let (c, v) = s.q(&["start", "v", "--no-gl", "--audio-backend", "none", "--layer", "a"]);
    assert_eq!(c, 0, "{v}");
    let (c, v) = s.q(&["snapshot", "create", &id(&v["result"]), "snap"]);
    assert_eq!((c, code(&v)), (3, "snapshot_unsupported"), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("virtio-sound"), "{v}");
}

/// Untried products are told so and not refused, and what KVM made stays KVM's.
#[test]
fn a_snapshot_under_kvm_resumes_only_under_kvm() {
    let s = setup();
    let kvm = s.with(&[("ACCEL", "kvm"), ("FAKE_QEMU_ACCEL", "kvm")]);
    let start = |more: &[&str], env| s.q_env(&[&["start", "i"], PLAIN, more].concat(), env);
    let (c, v) = start(&["--layer", "a"], &kvm);
    assert_eq!(c, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["accel_actual"], "kvm");
    // What it runs with is what a restore is held to, whatever was planned.
    let odd = s.with(&[("ACCEL", "tcg"), ("FAKE_QEMU_ACCEL", "kvm")]);
    let (_, v) = s.q_env(&["start", "i", "--layer", "odd", "--audio-backend", "none"], &odd);
    let odd = v["result"]["id"].as_str().unwrap();
    let (_, v) = s.q(&["snapshot", "create", odd, "odd"]);
    assert_eq!(v["error"]["code"], "launch_changed", "{v}");
    assert_eq!(
        v["error"]["details"]["changed"],
        "the accelerator, kvm and planned as tcg,"
    );
    s.q(&["stop", odd, "--force"]);
    let sup = &r["snapshot_support"];
    assert_eq!(sup["snapshots"], "untested", "{sup}");
    assert_eq!(sup["reasons"][0]["code"], "product_untested_kvm");
    let (c, v) = s.q_env(&["snapshot", "create", &id(r), "snap"], &kvm);
    assert_eq!(c, 0, "{v}");
    assert_eq!(v["result"]["compat"]["accel"], "kvm", "{v}");
    stop(&s, &id(r));

    let tcg = s.with(&[("ACCEL", "tcg"), ("FAKE_QEMU_ACCEL", "tcg")]);
    let (c, v) = start(&["--from", "snap"], &tcg);
    assert_eq!((c, code(&v)), (4, "snapshot_incompatible"), "{v}");
    assert!(v["error"]["details"]["mismatches"].to_string().contains("accel"), "{v}");
    let (c, v) = start(&["--from", "snap"], &kvm);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&v["result"]));
}

/// `session prune --remove ID...` takes the ones named and no others.
#[test]
fn prune_takes_the_sessions_named() {
    let s = setup();
    let ids: Vec<String> = (0..3)
        .map(|_| {
            let i = id(&started(&s, &["--ephemeral"]));
            stop(&s, &i);
            i
        })
        .collect();
    let live = id(&started(&s, &["--ephemeral"]));
    let (c, v) = s.q(&["session", "prune", "--remove", &ids[0], &live]);
    assert_eq!((c, code(&v)), (4, "session_running"), "{v}");
    assert!(record(&s, &ids[0])["id"].is_string(), "one was removed with a refusal");
    let (c, v) = s.q(&["session", "prune", "--remove", &ids[0], &ids[1]]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(v["result"]["removed"].as_array().unwrap().len(), 2);
    assert!(record(&s, &ids[2])["id"].is_string());
    let (c, v) = s.q(&["session", "prune", "--remove", "zzzzzzzzzz"]);
    assert_eq!((c, code(&v)), (2, "session_not_found"), "{v}");
}

/// A record from before layers has none of the new fields. It reads, and what
/// it leaves out is what it was.
#[test]
fn records_from_before_layers_are_read() {
    let s = setup();
    let r = started(&s, &["--forward", "tcp::8086"]);
    let path = PathBuf::from(r["paths"]["record"].as_str().unwrap());
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let o = old.as_object_mut().unwrap();
    for new in [
        "kind",
        "disks",
        "channel",
        "operation",
        "snapshots",
        "snapshot_support",
        "restore",
        "interrupted",
    ] {
        o.remove(new);
    }
    // And of a boot and application seen then, with no word of an origin.
    o.insert("boots".into(), json!([{ "boot_id": BOOT, "first_seen": "t" }]));
    o.insert(
        "applications".into(),
        json!([{ "boot_id": BOOT, "pid": 1, "start_ticks": 2, "exe": "/x", "first_seen": "t" }]),
    );
    // A field of a later QEngine's goes through this one unharmed.
    o.insert("of_a_later_one".into(), json!({ "kept": true }));
    for new in ["layer", "from", "observe", "attempts", "set_clock", "write_base"] {
        old["options"].as_object_mut().unwrap().remove(new);
    }
    fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
    let (c, v) = s.q(&["session", "inspect", &id(&r)]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(v["result"]["kind"], "boot");
    assert_eq!(v["result"]["restore"], Value::Null);
    assert_eq!(v["result"]["observed"]["effective_state"], "running");
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!((c, code(&v)), (4, "layer_needed"), "{v}");
    stop(&s, &id(&r));
    let v = record(&s, &id(&r));
    assert_eq!(v["of_a_later_one"]["kept"], true);
    // The supervisor knew what the record had lost, and put it back.
    assert_eq!((&v["disks"]["mode"], &v["channel"]), (&json!("base"), &json!(id(&r))));
    assert_eq!(v["boots"][0]["inherited"], false);
    assert_eq!(v["applications"][0]["inherited"], false);
    assert_eq!(
        (&v["state"], &v["exit"]["after_stop"]),
        (&json!("exited"), &json!(true))
    );
}

// ---- the network ---------------------------------------------------------------

fn netdev(r: &Value) -> String {
    let pid = r["qemu"]["pid"].as_i64().unwrap() as i32;
    let argv = qengine_core::process::argv(pid).unwrap();
    argv[argv.iter().position(|a| a == "-netdev").unwrap() + 1].clone()
}

fn metadata(s: &S, what: &str, name: &str) -> Value {
    let file = format!("{name}/{}.json", what.trim_end_matches('s'));
    serde_json::from_slice(&fs::read(store(s, what).join(file)).unwrap()).unwrap()
}

fn said(r: &Value, what: &str) -> bool {
    let events = r["events"].as_array().unwrap();
    events.iter().any(|e| e["what"].as_str().unwrap().contains(what))
}

/// An isolated session with a service, what is written of it, and everything a
/// restore may ask for in its place.
#[test]
fn a_restore_keeps_isolation_and_asks_for_services() {
    let service = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let spec = format!("tcp:8080:127.0.0.1:{}", service.local_addr().unwrap().port());
    let s = setup();
    let isolated = ["--network", "isolated", "--host-service", &spec];
    let r = started(&s, &[&["--layer", "a"], &isolated[..]].concat());
    let n = &r["network"];
    assert_eq!((&n["mode"], &n["inherited"]), (&json!("isolated"), &json!(false)));
    assert_eq!(n["host_services"][0]["guest"], "10.0.2.100:8080");
    assert_eq!(n["host_services"][0]["listening_at_start"], true);
    let live = netdev(&r);
    assert!(live.starts_with("user,id=net0,restrict=on,ipv6=off,"), "{live}");
    let helper = PathBuf::from(r["paths"]["runtime"].as_str().unwrap()).join("host-service");
    let command = format!(
        ",guestfwd=tcp:10.0.2.100:8080-cmd:{} __host-service 127.0.0.1 ",
        helper.display()
    );
    assert!(live.contains(&command), "{live}");
    let copy = fs::read_link(&helper).unwrap();
    assert!(copy.starts_with(r["paths"]["tmp"].as_str().unwrap()));

    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&r));
    assert!(!helper.exists() && !copy.exists());
    // Neither may be read by a qengine that would give the guest a network.
    let snap = metadata(&s, "snapshots", "snap");
    assert_eq!(snap["schema_version"], 2);
    assert_eq!(snap["origin"]["launched_with"]["network"]["mode"], "isolated");
    let layer = metadata(&s, "layers", "a");
    assert_eq!(
        (&layer["schema_version"], &layer["network"]),
        (&json!(2), &json!("isolated"))
    );

    // The host's port may be anybody's by now, so none is opened unasked.
    let inspect = |args: &[&str]| s.q(&[&["snapshot", "inspect", "i", "snap"], args].concat()).1["result"].clone();
    let (c, v) = start(&s, &["--from", "snap"]);
    assert_eq!((c, code(&v)), (4, "host_service_required"), "{v}");
    assert_eq!(v["error"]["details"]["guest_ports"], json!([8080]));
    let v = inspect(&[]);
    assert_eq!(v["usable"], false);
    assert_eq!(v["problems"][0]["code"], "host_service_required", "{v}");
    let (c, v) = start(&s, &["--from", "snap", "--host-service", "tcp:81:127.0.0.1:1"]);
    assert_eq!((c, code(&v)), (4, "host_service_required"), "{v}");

    for (args, mode, services, inherited) in [
        (&["--no-host-service"][..], "isolated", 0, true),
        (&["--host-service", "tcp:8080:127.0.0.1:1"], "isolated", 1, true),
        (&["--network", "isolated", "--no-host-service"], "isolated", 0, false),
        (&["--network", "default", "--no-host-service"], "default", 0, false),
    ] {
        let v = inspect(args);
        assert_eq!(
            (&v["usable"], &v["compared_with"]["network"]["mode"]),
            (&json!(true), &json!(mode)),
            "{v}"
        );
        let r = started(&s, &[&["--from", "snap"], args].concat());
        let n = &r["network"];
        assert_eq!((&n["mode"], &n["inherited"]), (&json!(mode), &json!(inherited)));
        assert_eq!(n["host_services"].as_array().unwrap().len(), services);
        assert_eq!(netdev(&r).contains("restrict=on"), mode == "isolated");
        assert_eq!(netdev(&r).contains("guestfwd"), services > 0);
        let changed = mode == "default";
        assert_eq!(
            r["restore"]["network_changed"],
            if changed { json!("isolated") } else { Value::Null }
        );
        assert_eq!(said(&r, "in place of isolated"), changed);
        // Its lease is the other network's, so the guest is made to ask again,
        // and sees that only while it runs.
        let events = fs::read_to_string(r["paths"]["events_log"].as_str().unwrap()).unwrap_or_default();
        let links: Vec<(Value, Value)> = events
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|e| if e["event"].is_null() { e["qmp"].clone() } else { e })
            .filter(|e| e["event"] == "FAKE_LINK")
            .map(|e| (e["data"]["up"].clone(), e["data"]["running"].clone()))
            .collect();
        let bounced = [(json!(false), json!(true)), (json!(true), json!(true))];
        assert_eq!(links, if changed { &bounced[..] } else { &[] }, "{events}");
        if services > 0 {
            assert_eq!(n["host_services"][0]["listening_at_start"], false);
        }
        assert_eq!(r["input_release"], true);
        stop(&s, &id(&r));
    }
}

/// An older qengine that makes a snapshot of an isolated session writes nothing
/// of its network.
#[test]
fn a_snapshot_by_an_older_qengine_is_still_isolated() {
    let s = setup();
    let r = started(&s, &["--layer", "a", "--network", "isolated"]);
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&r));
    let mut m = metadata(&s, "snapshots", "snap");
    m["schema_version"] = json!(1);
    m["origin"]["launched_with"].as_object_mut().unwrap().remove("network");
    let p = store(&s, "snapshots").join("snap/snapshot.json");
    fs::write(&p, m.to_string()).unwrap();
    let r = started(&s, &["--from", "snap"]);
    assert_eq!(
        (&r["network"]["mode"], &r["network"]["inherited"]),
        (&json!("isolated"), &json!(true))
    );
    stop(&s, &id(&r));
}

/// A layer is opened with the mode it last had, and a snapshot from before the
/// network was recorded has the default one.
#[test]
fn a_layer_keeps_its_mode_and_an_old_snapshot_has_none() {
    let s = setup();
    let on = |args: &[&str], mode: &str, inherited: bool| {
        let r = started(&s, &[&["--layer", "a"], args].concat());
        let n = &r["network"];
        assert_eq!(
            (&n["mode"], &n["inherited"]),
            (&json!(mode), &json!(inherited)),
            "{args:?}"
        );
        assert_eq!(netdev(&r).contains("restrict=on"), mode == "isolated");
        let l = metadata(&s, "layers", "a");
        let version = if mode == "isolated" { 2 } else { 1 };
        assert_eq!((&l["network"], &l["schema_version"]), (&json!(mode), &json!(version)));
        r
    };
    // Services are not kept, and one on the default network changes nothing
    // about the layer.
    let r = on(&["--host-service", "tcp:80:127.0.0.1:1"], "default", false);
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "served"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&r));
    assert_eq!(metadata(&s, "snapshots", "served")["schema_version"], 2);
    let r = on(&[], "default", false);
    assert!(!netdev(&r).contains("guestfwd"));
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&r));
    // Taken down with its supervisor, it is isolated all the same.
    let r = on(&["--network", "isolated"], "isolated", false);
    assert!(said(&r, "network isolated, asked for in place of default"));
    crash(&s, &r);
    stop(&s, &id(&on(&[], "isolated", true)));
    let r = on(&["--network", "default"], "default", false);
    assert!(said(&r, "network default, asked for in place of isolated"));
    stop(&s, &id(&r));
    stop(&s, &id(&on(&[], "default", false)));

    // As step 6b wrote it.
    let path = store(&s, "snapshots").join("snap/snapshot.json");
    let mut v = metadata(&s, "snapshots", "snap");
    assert_eq!(v["schema_version"], 1);
    let with = v["origin"]["launched_with"].as_object_mut().unwrap();
    assert_eq!(with.remove("network").unwrap()["mode"], "default");
    fs::write(&path, v.to_string()).unwrap();
    let r = started(&s, &["--from", "snap"]);
    assert_eq!(
        (&r["network"]["mode"], &r["restore"]["network_changed"]),
        (&json!("default"), &Value::Null)
    );
    stop(&s, &id(&r));
    let r = started(&s, &["--from", "snap", "--network", "isolated", "--layer", "b"]);
    assert_eq!(r["restore"]["network_changed"], "default");
    assert!(netdev(&r).contains("restrict=on"));
    stop(&s, &id(&r));
    assert_eq!(metadata(&s, "layers", "b")["network"], "isolated");

    // One of a mode, or with services, that cannot be made out.
    for network in [
        json!({ "mode": "half", "host_services": [] }),
        json!({ "host_services": [] }),
        json!({ "mode": "isolated" }),
        json!({ "mode": "isolated", "host_services": [{ "guest_port": 0, "host_address": "127.0.0.1", "host_port": 1 }] }),
    ] {
        v["origin"]["launched_with"]["network"] = network;
        fs::write(&path, v.to_string()).unwrap();
        let (c, e) = start(&s, &["--from", "snap"]);
        assert_eq!((c, code(&e)), (4, "snapshot_unreadable"), "{e}");
    }
    let path = store(&s, "layers").join("b/layer.json");
    let mut v = metadata(&s, "layers", "b");
    for network in [json!("half"), Value::Null] {
        v["network"] = network;
        fs::write(&path, v.to_string()).unwrap();
        let (c, e) = start(&s, &["--layer", "b"]);
        assert_eq!((c, code(&e)), (4, "layer_unreadable"), "{e}");
    }
}

/// A QEMU that runs without the isolation it was to have, as under a wrapper or
/// a launcher from before there was any.
#[test]
fn isolation_that_is_not_there_ends_the_session() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup();
    let bin = s.root.path().join("bin");
    let qemu = bin.join("qemu-system-aarch64");
    fs::rename(&qemu, bin.join("real-qemu")).unwrap();
    // The same file throughout, or a restore would refuse it as another QEMU.
    let wrapper = "#!/bin/bash\nd=${0%/*}\n\
        [ -e \"$d/strip\" ] && set -- \"${@/,restrict=on,ipv6=off/}\"\n\
        [ -e \"$d/die\" ] && [ $# -gt 9 ] && exit 1\n\
        [ -e \"$d/set\" ] && [ $# -gt 9 ] && set -- \"$@\" -set netdev.net0.restrict=off\n\
        [ -e \"$d/behind\" ] && [ $# -gt 9 ] && { \"$d/real-qemu\" \"${@/,restrict=on,ipv6=off/}\"; exit; }\n\
        exec \"$d/real-qemu\" \"$@\"\n";
    fs::write(&qemu, wrapper).unwrap();
    fs::set_permissions(&qemu, fs::Permissions::from_mode(0o755)).unwrap();
    let r = started(&s, &["--layer", "a", "--network", "isolated"]);
    // It ran nothing before it was looked at, and does now.
    assert!(said(&r, "guest paused"), "{r}");
    let qmp = PathBuf::from(r["paths"]["qmp"].as_str().unwrap());
    let mut q = qengine_core::qmp::Qmp::connect(&qmp, std::time::Duration::from_secs(5)).unwrap();
    assert_eq!(q.execute("query-status", None).unwrap()["running"], true);
    drop(q);
    let (c, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(c, 0, "{v}");
    stop(&s, &id(&r));

    // Asked for the default network, a start that fails changes nothing about
    // the layer: no guest ran with it.
    fs::write(bin.join("die"), "").unwrap();
    let (c, v) = start(&s, &["--layer", "a", "--network", "default"]);
    assert_ne!(c, 0, "{v}");
    fs::remove_file(bin.join("die")).unwrap();
    assert_eq!(metadata(&s, "layers", "a")["network"], "isolated");
    let r = started(&s, &["--layer", "a"]);
    assert!(netdev(&r).contains("restrict=on"));
    stop(&s, &id(&r));

    fs::write(bin.join("strip"), "").unwrap();
    for args in [&["--ephemeral", "--network", "isolated"][..], &["--from", "snap"]] {
        let (c, v) = start(&s, args);
        assert_eq!((c, code(&v)), (5, "isolation_unconfirmed"), "{v}");
        let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
        assert_eq!(
            (&r["state"], &r["observed"]["qemu_alive"]),
            (&json!("failed"), &json!(false))
        );
        assert!(said(&r, "guest paused"), "{r}");
        if args[0] == "--from" {
            // Before the guest went on.
            assert_eq!(r["restore"]["resumed_at"], Value::Null);
            assert_eq!(r["restore"]["attempts"][0]["reason"]["code"], "isolation_unconfirmed");
        }
    }
    fs::remove_file(bin.join("strip")).unwrap();
    // One that changes it from elsewhere on the line, and one that stays in
    // front of the QEMU it starts, which has to go with it.
    for how in ["set", "behind"] {
        fs::write(bin.join(how), "").unwrap();
        let (c, v) = start(&s, &["--ephemeral", "--network", "isolated"]);
        assert_eq!((c, code(&v)), (5, "isolation_unconfirmed"), "{how}: {v}");
        let r = record(&s, v["error"]["details"]["session"].as_str().unwrap());
        let port: u16 = r["endpoints"]["ssh"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "{how}: its QEMU still runs"
        );
        fs::remove_file(bin.join(how)).unwrap();
    }
    // Services are QEMU's to run, so whoever runs them has to be known.
    fs::write(bin.join("behind"), "").unwrap();
    let (c, v) = start(&s, &["--ephemeral", "--host-service", "tcp:80:127.0.0.1:1"]);
    assert_eq!((c, code(&v)), (5, "isolation_unconfirmed"), "{v}");
    fs::remove_file(bin.join("behind")).unwrap();
    // The default network promises nothing, so nothing is looked for.
    stop(&s, &id(&started(&s, &["--ephemeral"])));
}

/// What the caller's shell exports is no session's network.
#[test]
fn an_exported_network_reaches_no_session() {
    let s = setup();
    let env = s.with(&[
        ("GUEST_NETWORK", "isolated"),
        ("HOST_SERVICES", "80:127.0.0.1:81"),
        ("HOST_SERVICE_HELPER", "/bin/true"),
    ]);
    let (c, v) = s.q_env(&["start", "i", "--audio-backend", "none", "--ephemeral"], &env);
    assert_eq!(c, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["network"]["mode"], "default");
    let live = netdev(r);
    assert!(!live.contains("restrict") && !live.contains("guestfwd"), "{live}");
    // One that is refused makes nothing.
    let before = names(&s.root.path().join("build/sessions"));
    for (args, want) in [
        (
            &["--host-service", "tcp:80:192.0.2.1:80"][..],
            "host_service_not_loopback",
        ),
        (
            &["--host-service", "tcp:80:127.0.0.1:80,restrict=off"],
            "invalid_host_service",
        ),
        (
            &[
                "--host-service",
                "tcp:80:127.0.0.1:1",
                "--host-service",
                "tcp:80:127.0.0.1:2",
            ],
            "duplicate_host_service",
        ),
        (
            &["--network", "isolated", "--forward", "udp::5000"],
            "udp_forward_isolated",
        ),
    ] {
        let (_, v) = start(&s, &[&["--ephemeral"], args].concat());
        assert_eq!(code(&v), want, "{v}");
    }
    assert_eq!(names(&s.root.path().join("build/sessions")), before);
}

/// A session a qengine from before this step started.
#[test]
fn records_from_before_input_and_the_network_are_read() {
    let s = setup();
    let r = started(&s, &["--ephemeral"]);
    let path = PathBuf::from(r["paths"]["record"].as_str().unwrap());
    let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for key in ["network", "input", "input_release"] {
        v.as_object_mut().unwrap().remove(key).unwrap();
        for sub in ["options", "launch"] {
            v[sub].as_object_mut().unwrap().remove(key);
        }
    }
    fs::write(&path, v.to_string()).unwrap();
    let r = record(&s, &id(&r));
    assert_eq!(r["network"]["mode"], "default");
    assert_eq!((&r["input"], &r["input_release"]), (&Value::Null, &json!(false)));
    // Its supervisor would leave held what a killed client pressed.
    let (c, v) = s.q(&["input", &id(&r), "tap", "1", "1"]);
    assert_eq!((c, code(&v)), (4, "input_unsupervised"));
}
