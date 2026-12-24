//! `qengine build` against a stand-in new_instance.sh and a fake docker, so
//! nothing is built. The stand-in uses the real build_job.sh, which takes the
//! instance lock and handles a cancel, and the real cancel_build.sh cleans up
//! after it; the fake docker runs containers as detached host processes and
//! keeps a loop-device table that the privileged container writes to.

mod common;

use common::{S, repo, snapshot};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct B {
    s: S,
}

impl B {
    fn new() -> B {
        let mut s = S::new();
        let root = s.root.path();
        let real = repo().join("scripts/build_scripts");
        let support = repo().join("crates/qengine-cli/tests/support");
        let scripts = root.join("scripts/build_scripts");
        fs::create_dir_all(&scripts).unwrap();
        for f in ["build_job.sh", "cancel_build.sh"] {
            fs::copy(real.join(f), scripts.join(f)).unwrap();
        }
        fs::copy(support.join("fake_new_instance.sh"), scripts.join("new_instance.sh")).unwrap();
        fs::copy(support.join("fake_docker.py"), root.join("bin/fake_docker.py")).unwrap();
        let docker = root.join("bin/docker");
        fs::write(
            &docker,
            "#!/bin/sh\nexec python3 -I \"$(dirname \"$0\")/fake_docker.py\" \"$@\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o755)).unwrap();
        s.env
            .insert("FAKE_DOCKER_STATE".into(), root.join("docker").display().to_string());
        B { s }
    }

    fn root(&self) -> PathBuf {
        self.s.root.path()
    }

    fn firmware(&self, name: &str, how: &str) -> String {
        let p = self.root().join(name);
        fs::write(&p, format!("{how}\n")).unwrap();
        p.display().to_string()
    }

    fn q(&self, args: &[&str]) -> (i32, Value) {
        self.s.q(args)
    }

    fn start(&self, name: &str, fw: &str, extra: &[&str]) -> String {
        let mut args = vec!["build", name, "--firmware", fw];
        args.extend_from_slice(extra);
        let (code, v) = self.q(&args);
        assert_eq!(code, 0, "{v}");
        v["result"]["id"].as_str().unwrap().to_string()
    }

    fn inspect(&self, id: &str) -> Value {
        let (code, v) = self.q(&["build", "inspect", id]);
        assert_eq!(code, 0, "{v}");
        v["result"].clone()
    }

    /// Poll inspect until `done` holds.
    fn until(&self, id: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let r = self.inspect(id);
            if done(&r) {
                return r;
            }
            assert!(Instant::now() < deadline, "{id} never reached {what}: {r}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn mounted(&self, id: &str) -> Value {
        self.until(id, "a mounted rootfs", |r| {
            r["observed"]["resources"]["mounts"]
                .as_array()
                .is_some_and(|m| m.iter().any(|m| m["released"] == false))
        })
    }

    /// The fake kernel's loop devices, with the build each belongs to.
    fn loops(&self) -> Vec<Value> {
        fs::read_to_string(self.root().join("docker/loops.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<Value>>(&t).ok())
            .unwrap_or_default()
    }

    fn loops_of(&self, id: &str) -> usize {
        self.loops()
            .iter()
            .filter(|l| l["backing"].as_str().unwrap_or("").contains(id))
            .count()
    }

    /// Containers whose process still runs, by build label.
    fn containers_of(&self, id: &str) -> usize {
        let dir = self.root().join("docker/containers");
        fs::read_dir(dir)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| serde_json::from_str::<Value>(&fs::read_to_string(e.path()).ok()?).ok())
                    .filter(|c| c["labels"]["org.qengine.build"] == id)
                    // SAFETY: kill with signal 0 only checks.
                    .filter(|c| unsafe { libc::kill(c["pid"].as_i64().unwrap() as i32, 0) } == 0)
                    .count()
            })
            .unwrap_or(0)
    }
}

impl Drop for B {
    fn drop(&mut self) {
        let (_, list) = self.q(&["build", "list"]);
        for b in list["result"]["builds"].as_array().into_iter().flatten() {
            if b["state"] == "running" || b["state"] == "starting" || b["state"] == "cancelling" {
                self.q(&["build", "cancel", b["id"].as_str().unwrap(), "--timeout", "30"]);
            }
        }
    }
}

#[test]
fn build_runs_detached_and_records_what_it_allocated() {
    let b = B::new();
    let fw = b.firmware("fw.img", "ok");
    // Without --json it prints the ID alone, for `id=$(qengine build ...)`.
    let out = b.s.root.qengine(
        &[
            "build",
            "api-one",
            "--firmware",
            &fw,
            "--product-code",
            "JP24",
            "--no-montero",
            "--internal-drive",
        ],
        &b.s.env,
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let id = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert_eq!(id.len(), 10, "{id}");

    let (code, v) = b.q(&["build", "wait", &id, "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["state"], "succeeded");
    assert_eq!(r["exit"]["code"], 0);
    assert_eq!(r["cleanup"]["ok"], true, "{}", r["cleanup"]);
    assert_eq!(r["instance_created"], true);

    let dir = b.root().join("build/builds").join(&id);
    let args = fs::read_to_string(dir.join("args")).unwrap();
    assert!(args.contains("--product-code\nJP24\n--no-montero"), "{args}");
    assert!(args.contains(&format!("--firmware\n{fw}")), "{args}");
    assert!(args.lines().any(|a| a == "--internal-drive"), "{args}");
    assert!(!dir.join("work").exists(), "a finished build's workspace goes");
    assert!(dir.join("build.log").exists());

    let inst = b.root().join("build/instances/api-one");
    assert_eq!(
        fs::read_to_string(inst.join("rootfs.img")).unwrap(),
        format!("rootfs {id}\n")
    );
    assert!(inst.join(".rootfs.complete").exists() && !inst.join(".build").exists());
    assert!(!common::locked(&inst.join(".run.lock")), "the lock goes with the build");

    let r = b.inspect(&id);
    let res = &r["observed"]["resources"];
    let phases: Vec<&str> = res["phases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(phases, ["probe", "rootfs", "rootfs-privileged", "commit", "done"]);
    let containers = res["containers"].as_array().unwrap();
    assert_eq!(containers.len(), 2);
    for c in containers {
        assert_eq!(c["released"], true, "{c}");
        assert_eq!(c["id"].as_str().unwrap().len(), 64, "the cidfile names it: {c}");
        assert!(
            c["name"].as_str().unwrap().starts_with(&format!("qengine-{id}-")),
            "{c}"
        );
    }
    assert_eq!(res["images"].as_array().unwrap().len(), 2);
    assert!(res["images"][0]["id"].as_str().unwrap().starts_with("sha256:"));
    assert_eq!(res["loops"][0]["released"], true);
    assert_eq!(res["mounts"][0]["released"], true);

    let (_, list) = b.q(&["build", "list"]);
    assert_eq!(list["result"]["builds"][0]["id"], id.as_str());
    assert_eq!(list["result"]["builds"][0]["observed"]["effective_state"], "succeeded");
}

#[test]
fn cancel_stops_one_build_and_not_its_sibling() {
    let b = B::new();
    let slow = b.firmware("slow.img", "ok 30");
    let quick = b.firmware("quick.img", "ok 8");
    let a = b.start("api-a", &slow, &[]);
    let s = b.start("api-b", &quick, &[]);
    b.mounted(&a);
    b.mounted(&s);
    assert_eq!((b.loops_of(&a), b.loops_of(&s)), (1, 1));

    let (code, v) = b.q(&["build", "cancel", &a, "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["state"], "cancelled");
    assert_eq!(r["cleanup"]["ok"], true, "{}", r["cleanup"]);
    assert_eq!(r["cancel"]["already_finished"], false);
    assert_eq!(b.containers_of(&a), 0, "the cancelled build's containers are gone");
    assert_eq!(b.loops_of(&a), 0, "and its loop device");
    assert_eq!(b.loops_of(&s), 1, "the sibling keeps its loop device");
    assert_eq!(b.containers_of(&s), 1, "and its privileged container");
    // A new instance the cancelled build made goes again, and its workspace with it.
    assert!(!b.root().join("build/instances/api-a").exists());
    assert!(!b.root().join("build/builds").join(&a).join("work").exists());
    let res = &b.inspect(&a)["observed"]["resources"];
    assert!(res["loops"][0]["released"] == true, "{res}");

    let (code, v) = b.q(&["build", "wait", &s, "--timeout", "30"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["state"], "succeeded");
    assert_eq!(b.loops_of(&s), 0);

    // Waiting on the cancelled one reports the cancel; cancelling again is harmless.
    let (code, v) = b.q(&["build", "wait", &a]);
    assert_eq!((code, v["status"].as_str()), (8, Some("cancelled")), "{v}");
    assert_eq!(v["error"]["code"], "build_cancelled");
    let (code, v) = b.q(&["build", "cancel", &a]);
    assert_eq!(code, 0);
    assert_eq!(v["result"]["cancel"]["already_finished"], true);
}

#[test]
fn cancel_detaches_a_loop_device_the_kernel_did_not_free() {
    let b = B::new();
    let mut env = b.s.env.clone();
    env.insert("FAKE_LOOP_AUTOCLEAR".into(), "0".into());
    let fw = b.firmware("slow.img", "ok 30");
    let (code, v) = b.s.q_env(&["build", "api-leak", "--firmware", &fw], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    b.mounted(&id);
    let (code, v) = b.s.q_env(&["build", "cancel", &id], &env);
    assert_eq!(code, 0, "{v}");
    let c = &v["result"]["cleanup"];
    assert_eq!(c["ok"], true, "{c}");
    assert_eq!(b.loops_of(&id), 0, "{:?}", b.loops());
    // new_instance.sh's own pass detached it; the record says so.
    let events = fs::read_to_string(b.root().join("build/builds").join(&id).join("events.jsonl")).unwrap();
    assert!(events.contains(r#""loops_detached":"1""#), "{events}");
}

#[test]
fn a_failed_build_keeps_its_log_and_workspace() {
    let b = B::new();
    let fw = b.firmware("bad.img", "fail-rootfs");
    let id = b.start("api-fail", &fw, &[]);
    let (code, v) = b.q(&["build", "wait", &id, "--timeout", "30"]);
    assert_eq!((code, v["status"].as_str()), (5, Some("guest_failure")), "{v}");
    assert_eq!(v["error"]["code"], "build_failed");
    assert_eq!(v["error"]["message"], "ERROR: no MPC application in this rootfs.");
    let r = &v["error"]["details"]["record"];
    assert_eq!(r["state"], "failed");
    assert_eq!(r["cleanup"]["ok"], true);
    let dir = b.root().join("build/builds").join(&id);
    assert!(dir.join("build.log").exists());
    assert!(
        dir.join("work").join(format!("rootfs-{id}.img")).exists(),
        "the workspace stays"
    );
    // Nothing was put in the new instance, so it goes.
    assert!(!b.root().join("build/instances/api-fail").exists());

    let fw = b.firmware("unreadable.img", "fail-extract");
    let id = b.start("api-unreadable", &fw, &[]);
    let (code, v) = b.q(&["build", "wait", &id, "--timeout", "30"]);
    assert_eq!(code, 5, "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not a firmware container")
    );

    // A firmware path that does not exist is refused before anything is made.
    let (code, v) = b.q(&["build", "api-missing", "--firmware", "/nonexistent/fw.img"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("firmware_not_found")),
        "{v}"
    );
    assert!(!b.root().join("build/instances/api-missing").exists());
    let (_, list) = b.q(&["build", "list"]);
    assert_eq!(list["result"]["builds"].as_array().unwrap().len(), 2);

    // prune --remove deletes finished builds whose cleanup found nothing left.
    let (code, v) = b.q(&["build", "prune", "--remove"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["removed"].as_array().unwrap().len(), 2);
    assert!(!dir.exists());
}

#[test]
fn the_instance_lock_keeps_builds_and_sessions_apart() {
    let b = B::new();
    b.s.instance("api-busy");
    let inst = b.root().join("build/instances/api-busy");
    fs::write(inst.join(".run.lock"), b"").unwrap();
    let before = snapshot(&inst);

    let fw = b.firmware("slow.img", "ok 30");
    let id = b.start("api-busy", &fw, &["--force"]);
    b.mounted(&id);
    let (code, v) = b.q(&["build", "api-busy", "--firmware", &fw]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("instance_busy")), "{v}");
    assert_eq!(v["error"]["details"]["builds"][0], id.as_str());
    let (code, v) = b.q(&["start", "api-busy", "--ephemeral"]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("instance_busy")), "{v}");
    assert_eq!(v["error"]["details"]["builds"][0], id.as_str());

    // Cancelled before it committed anything, the instance is as it was.
    let (code, v) = b.q(&["build", "cancel", &id]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(snapshot(&inst), before);

    // And a build is refused while a session runs.
    let (code, v) = b.q(&["start", "api-busy", "--ephemeral"]);
    assert_eq!(code, 0, "{v}");
    let session = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = b.q(&["build", "api-busy", "--firmware", &fw]);
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("instance_busy")), "{v}");
    assert_eq!(v["error"]["details"]["sessions"][0], session.as_str());
    b.q(&["stop", &session, "--force"]);
}

#[test]
fn a_build_whose_processes_died_is_settled_and_pruned() {
    let b = B::new();
    let fw = b.firmware("slow.img", "ok 30");
    let id = b.start("api-lost", &fw, &[]);
    let r = b.mounted(&id);
    let sup = r["supervisor"]["pid"].as_i64().unwrap() as i32;
    let builder = r["builder"]["pid"].as_i64().unwrap() as i32;
    // SAFETY: test processes this build started.
    unsafe {
        libc::kill(sup, libc::SIGKILL);
        libc::killpg(builder, libc::SIGKILL);
    }
    b.until(&id, "lost", |r| r["observed"]["effective_state"] == "lost");
    assert_eq!(
        b.containers_of(&id),
        1,
        "its container outlived it, as a real one would"
    );

    let (code, v) = b.q(&["build", "prune"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["lost"][0], id.as_str());
    let r = b.inspect(&id);
    assert_eq!(r["state"], "lost");
    assert_eq!(r["failure"]["code"], "build_lost");
    assert_eq!(r["cleanup"]["ok"], true, "{}", r["cleanup"]);
    assert_eq!((b.containers_of(&id), b.loops_of(&id)), (0, 0));
    assert!(r["observed"]["instance_locked"] == false);

    let (code, v) = b.q(&["build", "prune", "--remove"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["removed"][0], id.as_str());
}

#[test]
fn an_unfinished_build_marks_the_instance_incomplete() {
    let b = B::new();
    b.s.instance("api-half");
    fs::write(b.root().join("build/instances/api-half/.build"), "abcdefghij\n").unwrap();
    let (code, v) = b.q(&["inspect", "api-half", "--no-host-probe"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["state"], "incomplete");
    let codes: Vec<&str> = v["result"]["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"build_unfinished"), "{codes:?}");
}

/// The outcome is in the record a moment before the supervisor exits and lets
/// go of the instance. wait and cancel used to return in between, so a start
/// straight after `build --wait` could find the instance busy.
#[test]
fn an_ended_build_is_waited_for_until_its_supervisor_has_gone() {
    let b = B::new();
    let fw = b.firmware("fw.img", "ok");
    let (code, v) = b.q(&["build", "api-linger", "--firmware", &fw, "--wait"]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let record = b.root().join("build/builds").join(&id).join("build.json");
    let linger = |secs: &str| {
        let child = std::process::Command::new("sleep").arg(secs).spawn().unwrap();
        let me = qengine_core::process::identify(child.id() as i32).unwrap();
        let mut r: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        r["supervisor"] = serde_json::to_value(me).unwrap();
        fs::write(&record, r.to_string()).unwrap();
        child
    };

    for args in [vec!["build", "wait", &id], vec!["build", "cancel", &id]] {
        let mut child = linger("1");
        let (code, v) = b.q(&args);
        assert_eq!(code, 0, "{v}");
        assert!(
            child.try_wait().unwrap().is_some(),
            "{args:?} returned before the supervisor exited"
        );
    }

    // One that stays is reported rather than passed over, and not pruned.
    let mut child = linger("60");
    let (_, v) = b.q(&["build", "wait", &id, "--timeout", "1"]);
    assert_eq!(v["error"]["code"], "wait_timeout", "{v}");
    let (_, v) = b.q(&["build", "prune", "--remove"]);
    assert_eq!(v["result"]["removed"], serde_json::json!([]), "{v}");
    child.kill().unwrap();
    child.wait().unwrap();
    let (_, v) = b.q(&["build", "prune", "--remove"]);
    assert_eq!(v["result"]["removed"], serde_json::json!([id]), "{v}");
}

/// Refused at once and before a build exists, and passed on when asked for.
#[test]
fn a_build_under_a_layer_needs_leave_to_remove_it() {
    let b = B::new();
    let fw = b.firmware("fw.img", "ok");
    let (code, v) = b.q(&["build", "api-dep", "--firmware", &fw, "--wait"]);
    assert_eq!(code, 0, "{v}");
    fs::create_dir_all(b.root().join("build/layers/api-dep/work")).unwrap();
    let (code, v) = b.q(&["build", "api-dep", "--firmware", &fw, "--force"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (4, Some("dependents_exist")),
        "{v}"
    );
    let (_, v) = b.q(&["build", "list"]);
    assert_eq!(v["result"]["builds"].as_array().unwrap().len(), 1, "{v}");
    // One that keeps the images needs none.
    let (code, v) = b.q(&["build", "api-dep", "--firmware", &fw, "--wait"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = b.q(&[
        "build",
        "api-dep",
        "--firmware",
        &fw,
        "--force",
        "--remove-dependents",
        "--wait",
    ]);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap();
    let args = fs::read_to_string(b.root().join("build/builds").join(id).join("args")).unwrap();
    assert!(args.lines().any(|a| a == "--remove-dependents"), "{args}");
}

/// The lock is let go by whoever removed the instance: a build that waited for
/// it has the lock of a file that is gone, and says so.
#[test]
fn a_lock_won_on_a_removed_instance_is_no_lock() {
    let b = B::new();
    let script = r#"
. scripts/build_scripts/build_job.sh
mkdir gone; : > gone/.run.lock
python3 -I -c '
import fcntl, os, time
f = open("gone/.run.lock"); fcntl.flock(f, fcntl.LOCK_EX); print("held", flush=True)
time.sleep(0.15); os.rename("gone", "away")
' > said & while ! [ -s said ]; do sleep 0.01; done
exec 9<>gone/.run.lock
rc=0; _build_flock 9 "$PWD/gone/.run.lock" || rc=$?
wait; exit "$rc"
"#;
    let out = std::process::Command::new("/bin/bash")
        .args(["-c", script])
        .current_dir(b.root())
        .env_clear()
        .envs(b.s.root.base_env())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
}
