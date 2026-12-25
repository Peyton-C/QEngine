//! Two QEngine roots and a stand-in ssh between them (support/remote_ssh): push,
//! --host, references, tunnels and lost connections. The host's side is the real
//! `qengine __remote` in a root of its own, whose QEMU and guest are the stand-ins
//! of the other tests. No ssh, network or guest is involved.

mod common;

use common::{S, locked, repo, snapshot};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const MIB: u64 = 1 << 20;

/// This side, with ssh reaching `pi`.
struct Two {
    here: S,
    pi: S,
    hosts: PathBuf,
    env: BTreeMap<String, String>,
}

impl Two {
    fn new() -> Two {
        let (here, mut pi) = (S::new(), S::new());
        pi.env.remove("QENGINE_STATE_DIR");
        fs::copy(common::qengine(), pi.root.path().join("bin/qengine")).unwrap();
        let hosts = here.root.path().join("hosts");
        fs::create_dir(&hosts).unwrap();
        fs::copy(
            repo().join("crates/qengine-cli/tests/support/remote_ssh"),
            here.root.path().join("bin/ssh"),
        )
        .unwrap();
        let mut env = here.env.clone();
        env.insert("FAKE_SSH_HOSTS".into(), hosts.display().to_string());
        env.insert("QENGINE_REMOTE_ROOT".into(), pi.root.path().display().to_string());
        let t = Two { here, pi, hosts, env };
        t.host("pi", &t.login(&[]));
        t
    }

    /// The host's file with more in the login's environment.
    fn login(&self, extra: &[(&str, &str)]) -> Value {
        let mut env = self.pi.root.base_env();
        env.extend(self.pi.with(extra));
        json!({ "root": self.pi.root.path(), "env": env })
    }

    fn host(&self, name: &str, v: &Value) {
        fs::write(self.hosts.join(name), v.to_string()).unwrap();
    }

    fn q(&self, args: &[&str]) -> (i32, Value) {
        self.q_env(args, &[])
    }

    fn q_env(&self, args: &[&str], extra: &[(&str, &str)]) -> (i32, Value) {
        self.here.root.qengine_json(args, &self.more(extra))
    }

    fn more(&self, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut e = self.env.clone();
        e.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        e
    }

    fn text(&self, args: &[&str]) -> Output {
        self.here.root.qengine(args, &self.env)
    }

    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> Command {
        let mut c = Command::new(common::qengine());
        c.env_clear()
            .envs(self.here.root.base_env())
            .envs(self.more(extra))
            .arg("--root")
            .arg(self.here.root.path())
            .args(args);
        c
    }

    fn connections(&self) -> usize {
        fs::read_to_string(self.hosts.join("log")).map_or(0, |t| t.lines().count())
    }

    /// Forget the connections so far, so that the next is the first again.
    fn fresh(&self) {
        for e in fs::read_dir(&self.hosts).unwrap().flatten() {
            let name = e.file_name().into_string().unwrap();
            if name == "log" || name.starts_with("up-") {
                fs::remove_file(e.path()).unwrap();
            }
        }
    }

    /// How many requests to start something went out.
    fn starts_asked(&self) -> usize {
        (fs::read_dir(&self.hosts).unwrap().flatten())
            .filter(|e| e.file_name().to_string_lossy().starts_with("up-"))
            .filter(|e| {
                let b = fs::read(e.path()).unwrap();
                String::from_utf8_lossy(&b).contains(r#""argv":["start""#)
            })
            .count()
    }

    /// An instance here with images of some size: data at both ends and a hole.
    fn source(&self, name: &str) {
        self.here.instance(name);
        for (f, size) in [("rootfs.img", 6 * MIB), ("data_disk.img", 4 * MIB + 5000)] {
            let f = open(&self.here.root.instance_dir(name).join(f));
            f.set_len(size).unwrap();
            f.write_all_at(name.as_bytes(), size - 100).unwrap();
            f.write_all_at(b"second", MIB + 9000).unwrap();
        }
    }

    fn pushed(&self, name: &str) -> Value {
        self.source(name);
        let (c, v) = self.q(&["push", name, "--host", "pi"]);
        assert_eq!(c, 0, "{v}");
        v
    }

    fn there(&self, name: &str, file: &str) -> PathBuf {
        self.pi.root.instance_dir(name).join(file)
    }

    fn started(&self, name: &str, extra: &[&str]) -> String {
        let mut args = vec!["--host", "pi", "start", name];
        args.extend(extra);
        let (c, v) = self.q(&args);
        assert_eq!(c, 0, "{v}");
        v["id"].as_str().unwrap().to_string()
    }
}

fn open(p: &Path) -> fs::File {
    fs::OpenOptions::new().read(true).write(true).open(p).unwrap()
}

fn code(v: &Value) -> &str {
    v["error"]["code"].as_str().unwrap_or("")
}

fn bare(reference: &str) -> &str {
    reference.strip_prefix("pi:").unwrap_or_else(|| panic!("{reference}"))
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn action<'a>(v: &'a Value, role: &str) -> &'a str {
    let files = v["result"]["files"].as_array().unwrap();
    let f = files.iter().find(|f| f["role"] == role).unwrap();
    f["action"].as_str().unwrap()
}

// ---- reaching a host -------------------------------------------------------

#[test]
fn a_host_that_cannot_be_used_says_why() {
    let t = Two::new();
    t.source("a");
    let install = t.pi.root.path();
    let not_known = "Host key verification failed.";
    let changed = "@@@\nWARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!\nHost key verification failed.";
    let hello = |protocol: u32, api: u32| json!({ "hello": { "protocol": protocol, "api_version": api } });
    for (host, v, want, status) in [
        (
            "down",
            json!({ "code": 255, "stderr": "ssh: connect to host down port 22: No route to host" }),
            "host_unreachable",
            6,
        ),
        (
            "stranger",
            json!({ "code": 255, "stderr": not_known }),
            "host_key_refused",
            6,
        ),
        (
            "changed",
            json!({ "code": 255, "stderr": changed }),
            "host_key_refused",
            6,
        ),
        (
            "locked",
            json!({ "code": 255, "stderr": "x@y: Permission denied (publickey)." }),
            "host_auth_failed",
            6,
        ),
        (
            "bare",
            json!({ "code": 127, "stderr": "sh: qengine: not found" }),
            "remote_cli_missing",
            3,
        ),
        (
            "old",
            json!({ "code": 2, "stderr": "error: unrecognized subcommand '__remote'" }),
            "remote_cli_incompatible",
            3,
        ),
        ("protocol", hello(2, 1), "remote_cli_incompatible", 3),
        ("api", hello(1, 2), "remote_cli_incompatible", 3),
    ] {
        t.host(host, &v);
        for args in [
            &["host", "probe", host][..],
            &["push", "a", "--host", host],
            &["--host", host, "session", "list"],
        ] {
            t.fresh();
            let (c, v) = t.q(args);
            assert_eq!((code(&v), c), (want, status), "{args:?}: {v}");
            assert_eq!(v["host"], host);
            assert_eq!(v["error"]["details"]["reachable"], status == 3, "{v}");
            if status == 3 {
                assert!(v["error"]["message"].as_str().unwrap().contains("setup_host.sh"), "{v}");
            }
            // Asked once, and nothing told to a host of another version.
            assert_eq!(t.connections(), 1);
            let up = t.hosts.join("up-1");
            assert!(fs::read(up).unwrap_or_default().is_empty(), "{args:?}");
        }
    }
    let (c, v) = t.q(&["--host", "nowhere", "session", "list"]);
    assert_eq!((code(&v), c), ("host_unreachable", 6), "{v}");
    assert!(v["error"]["details"]["ssh"].as_str().unwrap().contains("resolve"));

    // A setup under way, or cut off.
    fs::write(install.join(".installing"), b"").unwrap();
    let (c, v) = t.q(&["host", "probe", "pi"]);
    assert_eq!((code(&v), c), ("remote_cli_incompatible", 3), "{v}");
    fs::remove_file(install.join(".installing")).unwrap();

    let (c, v) = t.q(&["host", "probe", "pi"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!((&v["operation"], &v["host"]), (&json!("host.probe"), &json!("pi")));
    assert!(
        v["result"]["guests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["starts"] == true),
        "{v}"
    );
    assert!(
        v["result"]["disk"]["path"]
            .as_str()
            .unwrap()
            .starts_with(install.to_str().unwrap())
    );
}

/// Nothing a caller types becomes an option of ssh's, a word for a shell, or a
/// path outside the host's root.
#[test]
fn hostile_names() {
    let t = Two::new();
    t.pushed("a");
    t.fresh();
    for args in [
        &["--host=-oProxyCommand=touch x", "session", "list"][..],
        &["--host", "pi;id", "session", "list"],
        &["--host", "$(id)", "push", "a"],
        &["--host", "pi/../x", "session", "list"],
        &["--host", "%h", "session", "list"],
        &["stop", "-oX=y:abcdefgh23"],
        &["stop", "pi:$(id)"],
        &["--host", "pi", "stop", "../../x"],
        &["push", "../a", "--host", "pi"],
        &["push", "-a", "--host", "pi"],
        &["push", "a b", "--host", "pi"],
    ] {
        let (c, v) = t.q(args);
        assert_eq!(c, 2, "{args:?}: {v}");
    }
    assert_eq!(t.connections(), 0, "refused before ssh is run");
    let mut env = t.env.clone();
    for root in ["~/x;id", "$HOME/x", "relative", "~/../x", "/a b", "~root/x"] {
        env.insert("QENGINE_REMOTE_ROOT".into(), root.into());
        let (c, v) = t.here.root.qengine_json(&["--host", "pi", "session", "list"], &env);
        assert_eq!((c, code(&v)), (2, "invalid_remote_root"), "{root}: {v}");
    }
    assert_eq!(t.connections(), 0);

    // What gets there is data, and the same words refuse it as here.
    let before = snapshot(&t.pi.root.path().join("build/instances"));
    for (args, want) in [
        (&["--host", "pi", "inspect", "../../../etc"][..], 2),
        (&["--host", "pi", "start", "a; touch PWNED"], 2),
        (&["--host", "pi", "start", "$(touch PWNED)"], 2),
        (&["--host", "pi", "instance", "remove", "../instances/a"], 2),
        (&["--host", "pi", "layer", "remove", "a", "../../instances/a"], 2),
    ] {
        let (c, v) = t.q(args);
        assert_eq!(c, want, "{args:?}: {v}");
        assert_eq!(v["host"], "pi", "{v}");
    }
    assert_eq!(snapshot(&t.pi.root.path().join("build/instances")), before);
    assert!(!t.pi.root.path().join("PWNED").exists());
    for l in fs::read_to_string(t.hosts.join("log")).unwrap().lines() {
        let argv: Vec<String> = serde_json::from_str(l).unwrap();
        assert!(
            !argv.iter().any(|a| a.contains("PWNED") || a.contains("etc")),
            "{argv:?}"
        );
    }

    for args in [
        &["--host", "pi", "version"][..],
        &["--host", "pi", "build", "list"],
        &["--host", "pi", "product", "list"],
        &["--host", "pi", "firmware", "inspect", "x"],
    ] {
        let (c, v) = t.q(args);
        assert_eq!((c, code(&v)), (3, "host_unsupported"), "{args:?}: {v}");
    }
}

// ---- push ------------------------------------------------------------------

#[test]
fn a_first_copy_and_what_later_ones_send() {
    let t = Two::new();
    let v = t.pushed("a");
    let r = &v["result"];
    assert_eq!((&r["action"], &v["host"]), (&json!("created"), &json!("pi")));
    assert!(r["sent_bytes"].as_u64().unwrap() > 4 * MIB);
    let src = t.here.root.instance_dir("a");
    for (from, to) in [
        ("rootfs.img", "rootfs.img"),
        ("data_disk.img", "data.img"),
        ("build-info.json", "build-info.json"),
    ] {
        assert_eq!(fs::read(src.join(from)).ok(), fs::read(t.there("a", to)).ok(), "{from}");
    }
    // Holes stay holes, and nobody else reads any of it.
    let m = fs::metadata(t.there("a", "rootfs.img")).unwrap();
    assert!(m.blocks() * 512 < 2 * MIB, "{}", m.blocks());
    assert_eq!(m.permissions().mode() & 0o077, 0);
    let env = fs::read_to_string(t.there("a", "instance.env")).unwrap();
    let root = t.pi.root.path();
    assert!(!env.contains(&format!("{}/", t.here.root.path().display())), "{env}");
    assert!(
        env.contains(&format!("KERNEL_IMG={}/build/kernels/", root.display())),
        "{env}"
    );
    // Provenance, whether or not there is such a file anywhere.
    assert!(env.contains("FIRMWARE_IMG=build/Restore_Images/PRIME4G2-5.3.0-Update.img"));
    assert!(!t.there("a", ".build").exists());
    let (c, v) = t.q(&["--host", "pi", "inspect", "a", "--require-ready"]);
    assert_eq!(c, 0, "{v}");

    // Again: nothing sent, nothing touched.
    let (here, there) = (snapshot(&src), snapshot(&t.pi.root.instance_dir("a")));
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!(
        (c, &v["result"]["action"], &v["result"]["sent_bytes"]),
        (0, &json!("unchanged"), &json!(0)),
        "{v}"
    );
    assert_eq!(snapshot(&t.pi.root.instance_dir("a")), there);
    assert_eq!(snapshot(&src), here, "the source stays as it is");

    // A rebuilt rootfs sends the chunk that differs.
    open(&src.join("rootfs.img")).write_all_at(b"rebuilt", 3 * MIB).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!(
        (c, &v["result"]["action"], &v["result"]["sent_bytes"]),
        (0, &json!("updated"), &json!(MIB)),
        "{v}"
    );
    assert_eq!(
        (action(&v, "rootfs"), action(&v, "data"), action(&v, "kernel")),
        ("replaced", "unchanged", "unchanged")
    );
    assert_eq!(
        fs::read(src.join("rootfs.img")).unwrap(),
        fs::read(t.there("a", "rootfs.img")).unwrap()
    );
    // And what became zeros is zeros there.
    open(&src.join("rootfs.img")).write_all_at(&[0; 7], 3 * MIB).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, &v["result"]["sent_bytes"]), (0, &json!(0)), "{v}");
    assert_eq!(
        fs::read(src.join("rootfs.img")).unwrap(),
        fs::read(t.there("a", "rootfs.img")).unwrap()
    );

    // A copy that was damaged on the host's disk is found and made good, the
    // kernel's too.
    open(&t.there("a", "rootfs.img")).write_all_at(b"rot", 2 * MIB).unwrap();
    let kernels: Vec<PathBuf> = fs::read_dir(root.join("build/kernels"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(kernels.len(), 1, "{kernels:?}");
    let kernel = kernels[0].join("vmlinuz-generic-arm64");
    fs::write(&kernel, b"kernex").unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, action(&v, "rootfs")), (0, "replaced"), "{v}");
    assert_eq!(fs::read(&kernel).unwrap(), b"kernel");
    assert_eq!(
        fs::read(src.join("rootfs.img")).unwrap(),
        fs::read(t.there("a", "rootfs.img")).unwrap()
    );
    // A second instance on the same kernel shares it.
    let v = t.pushed("b");
    assert_eq!(action(&v, "kernel"), "unchanged");
    let left = |d: &str| fs::read_dir(root.join(d)).map_or(0, |d| d.count());
    assert_eq!(left("build/kernels"), 1);
    assert_eq!(left("build/incoming/a/parts") + left("build/incoming/b/parts"), 0);
}

#[test]
fn a_data_disk_that_changed_there_is_never_overwritten_unasked() {
    let t = Two::new();
    t.pushed("a");
    let src = t.here.root.instance_dir("a");
    let there = t.there("a", "data.img");
    let guest = || open(&there).write_all_at(b"a guest was here", 2 * MIB).unwrap();
    guest();
    let kept = fs::read(&there).unwrap();
    for change_here in [false, true] {
        if change_here {
            open(&src.join("data_disk.img"))
                .write_all_at(b"and here", 3 * MIB)
                .unwrap();
            open(&src.join("rootfs.img")).write_all_at(b"rebuilt", 3 * MIB).unwrap();
        }
        let before = snapshot(&t.pi.root.instance_dir("a"));
        let (c, v) = t.q(&["push", "a", "--host", "pi"]);
        assert_eq!((c, code(&v)), (4, "data_changed_on_host"), "{v}");
        assert_eq!(v["error"]["details"]["disks"], json!(["data"]));
        assert_eq!(snapshot(&t.pi.root.instance_dir("a")), before);
    }
    let (c, v) = t.q(&["push", "a", "--host", "pi", "--keep-data"]);
    assert_eq!(
        (c, action(&v, "data"), action(&v, "rootfs")),
        (0, "kept", "replaced"),
        "{v}"
    );
    assert_eq!(fs::read(&there).unwrap(), kept);
    // Keeping it once does not make it what was pushed.
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "data_changed_on_host"), "{v}");
    let (c, v) = t.q(&["push", "a", "--host", "pi", "--replace-data"]);
    assert_eq!((c, action(&v, "data")), (0, "replaced"), "{v}");
    assert_eq!(fs::read(&there).unwrap(), fs::read(src.join("data_disk.img")).unwrap());

    // The same without a record of what was pushed.
    guest();
    fs::remove_file(t.there("a", "push.json")).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "data_changed_on_host"), "{v}");
    let (c, v) = t.q(&["push", "a", "--host", "pi", "--keep-data", "--replace-data"]);
    assert_eq!((c, code(&v)), (2, "invalid_arguments"), "{v}");
}

#[test]
fn a_push_waits_for_nobody_and_disturbs_nobody() {
    let t = Two::new();
    // The source is in use by something that writes it.
    t.source("a");
    let (c, v) = t.here.q(&["start", "a", "--audio-backend", "none"]);
    assert_eq!(c, 0, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "source_busy"), "{v}");
    assert_eq!(t.connections(), 0);
    t.here.q(&["stop", &id, "--force"]);
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!(c, 0, "{v}");

    // In use there, whether or not the guest writes the images themselves.
    open(&t.here.root.instance_dir("a").join("rootfs.img"))
        .write_all_at(b"new", 3 * MIB)
        .unwrap();
    for mode in [&["--ephemeral"][..], &["--layer", "l"], &[]] {
        let mut args = mode.to_vec();
        if mode.is_empty() {
            args.push("--write-base");
        }
        let id = t.started("a", &args);
        let (c, v) = t.q(&["push", "a", "--host", "pi"]);
        assert_eq!((c, code(&v)), (4, "instance_busy"), "{mode:?}: {v}");
        assert_eq!(v["error"]["details"]["sessions"][0], bare(&id), "{v}");
        t.q(&["stop", &id, "--force"]);
    }
    // A layer there is made over the images there.
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    if c == 0 {
        panic!("a push took the images from under a layer: {v}");
    }
    // Its guest wrote to the base, so the layer is of no use already, and says
    // so by itself.
    assert!(["dependents_exist", "data_changed_on_host"].contains(&code(&v)), "{v}");
}

#[test]
fn a_layer_there_keeps_its_images() {
    let t = Two::new();
    t.pushed("a");
    let id = t.started("a", &["--layer", "l"]);
    t.q(&["stop", &id, "--force"]);
    // What changes nothing is no trouble.
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, &v["result"]["action"]), (0, &json!("unchanged")), "{v}");
    open(&t.here.root.instance_dir("a").join("rootfs.img"))
        .write_all_at(b"new", 3 * MIB)
        .unwrap();
    let before = fs::read(t.there("a", "rootfs.img")).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi", "--replace-data"]);
    assert_eq!((c, code(&v)), (4, "dependents_exist"), "{v}");
    assert_eq!(fs::read(t.there("a", "rootfs.img")).unwrap(), before);
    let (c, v) = t.q(&["--host", "pi", "layer", "remove", "a", "l"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(t.q(&["push", "a", "--host", "pi"]).0, 0);
}

#[test]
fn a_host_that_cannot_run_it_gets_nothing() {
    let t = Two::new();
    t.source("a");
    t.host(
        "pi",
        &t.login(&[("FAKE_QEMU_REFUSES", "qemu: CPU model 'host' requires KVM")]),
    );
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (3, "instance_unsupported_on_host"), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("requires KVM"), "{v}");
    assert!(!t.pi.root.instance_dir("a").exists());
    let (c, v) = t.q(&["push", "nope", "--host", "pi"]);
    assert_eq!((c, code(&v)), (2, "instance_not_found"), "{v}");
    let (c, v) = t.q(&["push", "a"]);
    assert_eq!((c, code(&v)), (2, "invalid_arguments"), "{v}");
}

#[test]
fn a_copy_that_does_not_fit_is_refused_first() {
    let t = Two::new();
    t.source("a");
    // Larger than any disk this runs on, and nearly all of it a hole here. Its
    // chunks are counted, so the claim another push made has to fill the space.
    let incoming = t.pi.root.path().join("build/incoming/other");
    fs::create_dir_all(&incoming).unwrap();
    fs::write(
        incoming.join("space.json"),
        json!({ "bytes": u64::MAX / 4 }).to_string(),
    )
    .unwrap();
    let lock = fs::File::create(incoming.join(".lock")).unwrap();
    // One that is not held is a dead push's.
    assert_eq!(t.q(&["push", "a", "--host", "pi"]).0, 0);
    lock.lock().unwrap();
    open(&t.here.root.instance_dir("a").join("rootfs.img"))
        .write_all_at(b"new", 3 * MIB)
        .unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "insufficient_space"), "{v}");
    assert!(v["error"]["details"]["needed_bytes"].as_u64().unwrap() >= MIB);
    // A guest's layer there minds it too.
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "insufficient_space"), "{v}");
    drop(lock);
    assert_eq!(t.q(&["push", "a", "--host", "pi"]).0, 0);
}

/// Cut anywhere, a push leaves nothing that looks finished and nothing of the
/// instance that was there changed, and the next one completes it.
#[test]
fn an_interrupted_push_goes_on() {
    let t = Two::new();
    t.source("a");
    let src = t.here.root.instance_dir("a");
    let whole =
        || fs::read(src.join("rootfs.img")).unwrap() == fs::read(t.there("a", "rootfs.img")).unwrap_or_default();
    let mut resumed = false;
    for cut in [
        "up:50",
        "up:60",
        "up:700",
        "up:1500000",
        "up:3000000",
        "up:4500000",
        "down:10",
        "down:400",
        "down:900",
    ] {
        let _ = fs::remove_dir_all(t.pi.root.instance_dir("a"));
        let _ = fs::remove_dir_all(t.pi.root.path().join("build/incoming"));
        t.fresh();
        let (c, v) = t.q_env(&["push", "a", "--host", "pi"], &[("FAKE_SSH_CUT", cut)]);
        let want = if ["up:50", "down:10"].contains(&cut) {
            "host_unreachable"
        } else {
            "host_connection_lost"
        };
        assert_eq!((c, code(&v)), (6, want), "{cut}: {v}");
        // The host's end goes on for a moment, to the end if it has it all.
        wait_for("the host's end to let go", 20, || {
            let lock = t.pi.root.path().join("build/incoming/a/.lock");
            !lock.exists() || !locked(&lock)
        });
        let (ic, i) = t.pi.q(&["inspect", "a", "--require-ready"]);
        if ic == 0 {
            assert!(whole(), "{cut}: ready and not whole");
        } else {
            assert!(
                ["instance_not_found", "instance_not_ready"].contains(&code(&i)),
                "{cut}: {i}"
            );
        }
        let (c, v) = t.q(&["push", "a", "--host", "pi"]);
        assert_eq!(c, 0, "{cut}: {v}");
        assert!(whole(), "{cut}");
        let sent = v["result"]["sent_bytes"].as_u64().unwrap();
        resumed |= sent > 0 && sent < 4 * MIB;
    }
    assert!(resumed, "no push went on where an earlier one stopped");

    // Over one that is there, which stays as it is until the new one is whole.
    let before = fs::read(t.there("a", "rootfs.img")).unwrap();
    for i in 0..5 {
        open(&src.join("rootfs.img"))
            .write_all_at(b"rebuilt", i * MIB + 77_000)
            .unwrap();
    }
    let (c, v) = t.q_env(
        &["push", "a", "--host", "pi"],
        &[("FAKE_SSH_CUT", "up:2500000"), ("FAKE_SSH_CUT_FIRST", "")],
    );
    assert_eq!(c, 0, "an empty number cuts none: {v}");
    assert_ne!(fs::read(t.there("a", "rootfs.img")).unwrap(), before);
    let before = fs::read(t.there("a", "rootfs.img")).unwrap();
    for i in 0..5 {
        open(&src.join("rootfs.img"))
            .write_all_at(b"again", i * MIB + 77_000)
            .unwrap();
    }
    t.fresh();
    let (c, _) = t.q_env(&["push", "a", "--host", "pi"], &[("FAKE_SSH_CUT", "up:2500000")]);
    assert_eq!(c, 6);
    assert_eq!(fs::read(t.there("a", "rootfs.img")).unwrap(), before);
    assert_eq!(t.pi.q(&["inspect", "a", "--require-ready"]).0, 0);
}

/// An instance somebody makes on the host while one of its name is on the way.
#[test]
fn what_came_there_meanwhile_is_not_replaced() {
    let t = Two::new();
    t.source("a");
    let go = t.here.root.path().join("go");
    let child = t
        .command(
            &["--json", "push", "a", "--host", "pi"],
            &[("FAKE_SSH_HOLD", &format!("1500000:{}", go.display()))],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the push to be held", 20, || go.with_extension("held").exists());
    t.pi.instance("a");
    fs::write(t.there("a", "data.img"), b"somebody's own").unwrap();
    fs::write(t.pi.lock("a"), b"").unwrap();
    let before = snapshot(&t.pi.root.instance_dir("a"));
    fs::write(&go, b"").unwrap();
    let out = child.wait_with_output().unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), code(&v)), (Some(4), "instance_busy"), "{v}");
    assert_eq!(snapshot(&t.pi.root.instance_dir("a")), before);
    // Its data.img is not the disk its settings name, so nobody has looked at it.
    let (c, v) = t.q(&["push", "a", "--host", "pi", "--replace-data"]);
    assert_eq!((c, code(&v)), (4, "path_taken_on_host"), "{v}");
    assert_eq!(snapshot(&t.pi.root.instance_dir("a")), before);
    fs::remove_file(t.there("a", "data.img")).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "data_changed_on_host"), "{v}");
}

#[test]
fn settings_there_that_hide_a_disk_refuse_a_push() {
    let t = Two::new();
    t.pushed("a");
    open(&t.here.root.instance_dir("a").join("rootfs.img"))
        .write_all_at(b"rebuilt", 3 * MIB)
        .unwrap();
    let env = t.there("a", "instance.env");
    let whole = fs::read_to_string(&env).unwrap();
    let refused = |text: &[u8], options: &[&str], want: &str| {
        fs::write(&env, text).unwrap();
        let before = snapshot(&t.pi.root.instance_dir("a"));
        let mut args = vec!["push", "a", "--host", "pi"];
        args.extend(options);
        let (c, v) = t.q(&args);
        assert_eq!((c, code(&v)), (4, want), "{v}");
        assert_eq!(snapshot(&t.pi.root.instance_dir("a")), before);
    };
    let all = ["--replace-data"];
    refused(format!("{whole}X=$(id)\n").as_bytes(), &all, "instance_env_unreadable");
    refused(b"DATA_IMG=\xff\n", &all, "instance_env_unreadable");
    // On a disk that is not mounted.
    let away = format!("{whole}DATA_IMG=/nowhere/data.img\n");
    refused(away.as_bytes(), &[], "disk_missing_on_host");
    refused(away.as_bytes(), &["--keep-data"], "disk_missing_on_host");
    // The data disk has the name the rootfs is to get.
    let other = t.there("a", "os.img");
    fs::rename(t.there("a", "data.img"), &other).unwrap();
    fs::rename(t.there("a", "rootfs.img"), t.there("a", "x")).unwrap();
    fs::rename(&other, t.there("a", "rootfs.img")).unwrap();
    fs::rename(t.there("a", "x"), &other).unwrap();
    open(&t.there("a", "rootfs.img")).write_all_at(b"a guest", MIB).unwrap();
    let swapped = format!(
        "{whole}ROOTFS_IMG={}\nDATA_IMG={}\n",
        other.display(),
        t.there("a", "rootfs.img").display()
    );
    refused(swapped.as_bytes(), &["--keep-data"], "path_taken_on_host");
    refused(swapped.as_bytes(), &["--replace-data"], "path_taken_on_host");
}

/// The host died between the disks and the record of them. The source changed
/// before the next push, and still no guest there has touched the disk.
#[test]
fn a_disk_put_there_by_a_push_that_died_is_not_a_guests() {
    let t = Two::new();
    t.pushed("a");
    let src = t.here.root.instance_dir("a").join("data_disk.img");
    let mut record: Value = serde_json::from_slice(&fs::read(t.there("a", "push.json")).unwrap()).unwrap();
    let digest = record["files"]["data"].take();
    record["files"]["data"] = json!("0".repeat(64));
    fs::write(t.there("a", "push.json"), record.to_string()).unwrap();
    fs::write(t.there("a", ".build"), "BUILD_ID=push\n").unwrap();
    open(&src).write_all_at(b"changed", 3 * MIB).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "data_changed_on_host"), "{v}");
    // The second of two cut off, neither of which another had finished.
    record["pending"] = json!({ "data": [digest, "0".repeat(64)] });
    fs::write(t.there("a", "push.json"), record.to_string()).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, action(&v, "data")), (0, "replaced"), "{v}");
    let now: Value = serde_json::from_slice(&fs::read(t.there("a", "push.json")).unwrap()).unwrap();
    assert!(now.get("pending").is_none(), "{now}");
}

/// The same, where the settings name the disk otherwise: the image has moved
/// into place and the settings, which are written last, do not know of it.
#[test]
fn a_push_that_died_before_the_settings_goes_on() {
    let t = Two::new();
    t.pushed("a");
    let (env, own) = (t.there("a", "instance.env"), t.there("a", "rootfs.img"));
    let named = t.there("a", "os.img");
    let whole = fs::read(&own).unwrap();
    fs::copy(&own, &named).unwrap();
    open(&named).write_all_at(b"an older one", MIB).unwrap();
    let text = fs::read_to_string(&env).unwrap();
    fs::write(&env, format!("{text}ROOTFS_IMG={}\n", named.display())).unwrap();
    fs::write(t.there("a", ".build"), "BUILD_ID=push\n").unwrap();
    let mut record: Value = serde_json::from_slice(&fs::read(t.there("a", "push.json")).unwrap()).unwrap();
    record["pending"] = json!({ "rootfs": [record["files"]["rootfs"]] });
    fs::write(t.there("a", "push.json"), record.to_string()).unwrap();
    // Another's file by the same name is still refused.
    open(&own).write_all_at(b"somebody's", MIB).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, code(&v)), (4, "path_taken_on_host"), "{v}");
    fs::write(&own, whole).unwrap();
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, action(&v, "rootfs")), (0, "replaced"), "{v}");
    assert_eq!(t.q(&["--host", "pi", "inspect", "a", "--require-ready"]).0, 0);
    assert!(!fs::read_to_string(&env).unwrap().contains("os.img"));
}

/// The marker new_instance.sh uses, so nothing starts what a push left open.
#[test]
fn a_push_that_died_while_publishing() {
    let t = Two::new();
    t.pushed("a");
    fs::write(t.there("a", ".build"), "BUILD_ID=push\n").unwrap();
    let (c, v) = t.q(&["--host", "pi", "start", "a"]);
    assert_ne!(c, 0, "{v}");
    let (c, v) = t.q(&["--host", "pi", "inspect", "a", "--require-ready"]);
    assert_eq!((c, code(&v)), (2, "instance_not_ready"), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("push it again"), "{v}");
    let (c, v) = t.q(&["push", "a", "--host", "pi"]);
    assert_eq!((c, &v["result"]["sent_bytes"]), (0, &json!(0)), "{v}");
    assert_eq!(t.q(&["--host", "pi", "inspect", "a", "--require-ready"]).0, 0);
}

#[test]
fn two_pushes_at_once() {
    let t = Two::new();
    t.source("a");
    let one = t
        .command(&["--json", "push", "a", "--host", "pi"], &[])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let two = t.q(&["push", "a", "--host", "pi"]);
    let one = one.wait_with_output().unwrap();
    let one = (
        one.status.code().unwrap(),
        serde_json::from_slice::<Value>(&one.stdout).unwrap(),
    );
    // Either order, and either may be over before the other looks.
    for (c, v) in [&one, &two] {
        assert!(*c == 0 || (*c, code(v)) == (4, "push_busy"), "{v}");
    }
    assert!(one.0 == 0 || two.0 == 0);
    assert_eq!(t.q(&["--host", "pi", "inspect", "a", "--require-ready"]).0, 0);
}

// ---- sessions --------------------------------------------------------------

#[test]
fn a_run_from_reserve_to_stop() {
    let t = Two::new();
    t.pushed("a");
    // For people: the reference, and nothing else.
    let out = t.text(&["reserve", "a", "--host", "pi"]);
    let reference = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let id = bare(&reference).to_string();
    assert_eq!(id.len(), 10);
    let (c, v) = t.q(&["start", "--session", &reference, "--lease", "10m"]);
    assert_eq!(c, 0, "{v}");
    assert_eq!((&v["id"], &v["host"]), (&json!(reference), &json!("pi")));
    // The result is the host's own.
    assert_eq!(
        (&v["result"]["id"], &v["result"]["state"]),
        (&json!(id), &json!("running"))
    );
    assert!(v.get("reconciled").is_none());
    assert_eq!(
        v["result"]["identity"]["launch_profile"], "boot",
        "{}",
        v["result"]["identity"]
    );

    // Found by another client, with the reference or with --host.
    let (_, l) = t.q(&["--host", "pi", "session", "list"]);
    assert_eq!(l["result"]["sessions"][0]["id"], id.as_str());
    let list = String::from_utf8(t.text(&["--host", "pi", "session", "list"]).stdout).unwrap();
    assert!(list.starts_with(&reference), "{list}");
    assert_eq!(t.q(&["--host", "pi", "session", "inspect", &id]).0, 0);
    let (c, v) = t.q(&["session", "inspect", &id]);
    assert_eq!(
        (c, code(&v)),
        (2, "session_not_found"),
        "it is not a session of this host"
    );
    let (c, v) = t.q(&["--host", "down", "session", "inspect", &reference]);
    assert_eq!((c, code(&v)), (2, "host_mismatch"), "{v}");

    assert_eq!(t.q(&["access", "prepare", &reference, "--timeout", "20"]).0, 0);
    assert_eq!(t.q(&["wait", &reference, "--until", "guest-access"]).0, 0);

    // The guest's words and its exit code, 255 included, which is also ssh's.
    for rc in [3, 255] {
        let script = format!("echo out; echo err >&2; exit {rc}");
        let (c, v) = t.q(&["exec", &reference, "--", "sh", "-c", &script]);
        assert_eq!((c, code(&v)), (5, "guest_exit_nonzero"), "{v}");
        let d = &v["error"]["details"];
        assert_eq!(
            (&d["exit_code"], &d["stdout"], &d["stderr"]),
            (&json!(rc), &json!("out\n"), &json!("err\n"))
        );
        let out = t.text(&["exec", &reference, "--", "sh", "-c", &script]);
        assert_eq!(out.status.code(), Some(5));
        assert_eq!(out.stdout, b"out\n");
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("err"), "{out:?}");
    }
    let (c, v) = t.q(&["exec", &reference, "--", "echo", "it's $(here)", "--host", "a;b"]);
    assert_eq!(
        (c, &v["result"]["stdout"]),
        (0, &json!("it's $(here) --host a;b\n")),
        "{v}"
    );
    let mut child = t
        .command(&["exec", &reference, "--stdin", "--", "fake-cat"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"\x00typed\xff").unwrap();
    assert_eq!(child.wait_with_output().unwrap().stdout, b"\x00typed\xff");

    // Files come here, under the names the caller gave.
    let shot = t.here.root.path().join("shots/one.png");
    let (c, v) = t.q(&["screenshot", &reference, shot.to_str().unwrap()]);
    assert_eq!((c, &v["result"]["path"]), (0, &json!(shot)), "{v}");
    assert!(v["result"]["host_path"].as_str().unwrap().contains("build/outgoing/"));
    assert!(fs::read(&shot).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(fs::metadata(&shot).unwrap().permissions().mode() & 0o077, 0);
    let out = t.here.root.path().join("evidence");
    let (c, v) = t.q(&["collect", &reference, "--out", out.to_str().unwrap()]);
    assert_eq!((c, &v["result"]["out"]), (0, &json!(out)), "{v}");
    let record: Value = serde_json::from_slice(&fs::read(out.join("session.json")).unwrap()).unwrap();
    assert_eq!(record["id"], id.as_str());
    assert!(out.join("collect.json").exists() && out.join("serial.log").exists());
    wait_for("the host to drop what has arrived", 10, || {
        fs::read_dir(t.pi.root.path().join("build/outgoing")).unwrap().count() == 0
    });

    let (c, v) = t.q(&["stop", &reference]);
    assert_eq!((c, &v["id"]), (0, &json!(reference)), "{v}");
    assert!(!locked(&t.pi.lock("a")));
    // After its end as well.
    let (c, v) = t.q(&["collect", &reference, "--out", out.to_str().unwrap()]);
    assert_eq!(c, 0, "{v}");
    let (c, v) = t.q(&["session", "prune", "--remove", &reference]);
    assert_eq!((c, &v["result"]["removed"]), (0, &json!([id])), "{v}");
}

#[test]
fn a_failure_there_is_told_as_it_was() {
    let t = Two::new();
    t.pushed("a");
    let (c, v) = t.q(&["--host", "pi", "start", "nope"]);
    assert_eq!(
        (c, code(&v), &v["operation"]),
        (2, "instance_not_found", &json!("session.start")),
        "{v}"
    );
    // Refused after it was reserved: the reservation goes with it.
    let (c, v) = t.q(&["--host", "pi", "start", "a", "--require-accel", "xen"]);
    assert_ne!(c, 0, "{v}");
    let (_, l) = t.q(&["--host", "pi", "session", "list"]);
    let left = l["result"]["sessions"].as_array().unwrap();
    assert!(left.iter().all(|s| s["state"] != "reserved"), "{l}");
    let (c, v) = t.q(&["--host", "pi", "start", "a", "--drive", "disk.img"]);
    assert_eq!((c, code(&v)), (2, "path_not_absolute"), "{v}");
    // One that somebody else has.
    let id = t.started("a", &["--ephemeral"]);
    let (c, v) = t.q(&["start", "--session", &id]);
    assert_eq!((c, code(&v)), (4, "session_already_started"), "{v}");
    let (c, v) = t.q(&["--host", "pi", "start", "a"]);
    assert_eq!(c, 4, "{v}");
    let (c, _) = t.q(&["session", "inspect", &id]);
    assert_eq!(c, 0, "the refused start did not take it along");
    let out = t.here.root.path().join("x");
    let (c, v) = t.q(&["collect", "pi:abcdefgh23", "--out", out.to_str().unwrap()]);
    assert_eq!((c, code(&v)), (2, "session_not_found"), "{v}");
    assert!(!t.pi.root.path().join("build/outgoing/abcdefgh23").exists());
}

/// At most one session, never one nobody was told of, and what the caller is
/// told is so.
#[test]
fn a_start_whose_connection_is_lost() {
    let t = Two::new();
    t.pushed("a");
    let cuts = [
        "up:50", "up:90", "up:330", "down:250", "down:500", "down:530", "time:0.3", "time:0.5", "time:0.8", "time:1.2",
    ];
    let mut found = Vec::new();
    for cut in cuts {
        t.fresh();
        let (c, v) = t.q_env(
            &["--host", "pi", "start", "a", "--timeout", "30"],
            &[("FAKE_SSH_CUT", cut), ("FAKE_SSH_CUT_FIRST", "1")],
        );
        assert!(t.starts_asked() <= 1, "{cut}: asked to start more than once");
        let (_, l) = t.pi.q(&["session", "list"]);
        let live: Vec<&Value> = (l["result"]["sessions"].as_array().unwrap().iter())
            .filter(|s| {
                ["running", "starting", "reserved"].contains(&s["observed"]["effective_state"].as_str().unwrap())
            })
            .collect();
        assert!(live.len() <= 1, "{cut}: {l}");
        if c == 0 {
            assert_eq!(
                (&v["operation"], &v["result"]["state"]),
                (&json!("session.start"), &json!("running")),
                "{cut}: {v}"
            );
            assert_eq!(v["id"], format!("pi:{}", live[0]["id"].as_str().unwrap()), "{cut}");
            if v["reconciled"] == true {
                found.push("reconciled");
            }
        } else {
            // The first before a hello, which these two may be cut in as well.
            let unheard = code(&v) == "host_unreachable" && ["up:50", "down:250"].contains(&cut);
            assert!(c == 6 && (unheard || code(&v) == "host_connection_lost"), "{cut}: {v}");
            assert!(live.is_empty(), "{cut}: {v} and yet {l}");
            found.push("nothing");
        }
        for s in live {
            t.pi.q(&["stop", s["id"].as_str().unwrap(), "--force"]);
        }
        assert!(!locked(&t.pi.lock("a")), "{cut}");
    }
    assert!(found.contains(&"reconciled") && found.contains(&"nothing"), "{found:?}");

    // With a reservation of the caller's own, which stays theirs.
    let (_, v) = t.q(&["--host", "pi", "reserve", "a"]);
    let reference = v["id"].as_str().unwrap().to_string();
    t.fresh();
    let (c, v) = t.q_env(
        &["start", "--session", &reference, "--timeout", "30"],
        &[("FAKE_SSH_CUT", "time:0.4"), ("FAKE_SSH_CUT_FIRST", "1")],
    );
    assert_eq!((c, &v["id"]), (0, &json!(reference)), "{v}");
}

/// What is said when asking after it settles nothing, with nothing asked twice.
#[test]
fn a_lost_start_that_did_not_run_says_so() {
    let t = Two::new();
    let id = "abcdefgh23";
    let answer = |more: Value| {
        let mut v = json!({ "api_version": 1, "qengine_version": "9", "operation": "session.inspect", "id": id });
        v.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        v.to_string()
    };
    let none =
        json!({ "status": "invalid_request", "error": { "code": "session_not_found", "message": "no session" } });
    let reserved = json!({ "status": "ok", "result": { "id": id, "state": "reserved" } });
    for (says, state) in [(none, "not_started"), (reserved, "reserved")] {
        let host = json!({
            "hello": { "protocol": 1, "api_version": 1 },
            "cut_after": [[[4, id]]],
            "frames": [[11, answer(says)], [12, ""]],
        });
        for args in [
            vec!["--host", "odd", "start", "a"],
            vec!["start", "--session", "odd:abcdefgh23"],
        ] {
            t.host("odd", &host);
            t.fresh();
            let (c, v) = t.q(&args);
            assert_eq!((c, code(&v)), (6, "host_connection_lost"), "{v}");
            assert_eq!(
                (
                    &v["id"],
                    &v["error"]["details"]["state"],
                    &v["error"]["details"]["reference"]
                ),
                (&json!("odd:abcdefgh23"), &json!(state), &json!("odd:abcdefgh23")),
                "{v}"
            );
            assert_eq!(v["operation"], "session.start");
        }
    }
}

/// The start that lost its answer is not taken for the one that won.
#[test]
fn a_reservation_another_client_took_up() {
    let t = Two::new();
    t.pushed("a");
    let (_, v) = t.q(&["--host", "pi", "reserve", "a"]);
    let reference = v["id"].as_str().unwrap().to_string();
    let (c, _) = t.q(&["start", "--session", &reference, "--ephemeral"]);
    assert_eq!(c, 0);
    let mut lost = 0;
    for cut in ["down:450", "down:550", "down:650"] {
        t.fresh();
        let (c, v) = t.q_env(
            &["start", "--session", &reference, "--lease", "5m"],
            &[("FAKE_SSH_CUT", cut), ("FAKE_SSH_CUT_FIRST", "1")],
        );
        assert_eq!((c, code(&v)), (4, "session_already_started"), "{cut}: {v}");
        assert_eq!(v["id"], reference);
        lost += (t.connections() > 1) as u32;
    }
    assert!(lost > 0, "no cut came between the request and its answer");
}

/// A host that says what it should not.
#[test]
fn a_host_cannot_write_to_the_terminal_or_name_another() {
    let t = Two::new();
    let hello = json!({ "protocol": 1, "api_version": 1 });
    let say = |frames: Value| t.host("odd", &json!({ "hello": hello, "frames": frames }));
    let id = "abcdefgh23";
    let answer = |operation: &str, id: &str| {
        json!({ "api_version": 1, "qengine_version": "9", "operation": operation, "id": id, "status": "ok", "result": { "id": id } })
            .to_string()
    };
    let escape = "\u{1b}]52;c;eA==\u{7}";
    let list = json!({ "api_version": 1, "qengine_version": "9", "operation": "session.list", "id": null, "status": "ok", "result": { "sessions": [] } }).to_string();
    say(json!([[2, escape], [3, escape], [11, list], [12, ""]]));
    let out = t.text(&["--json", "--host", "odd", "session", "list"]);
    let v: Value = serde_json::from_slice(&out.stdout).expect("one document and nothing before it");
    assert_eq!(v["status"], "ok", "{v}");
    assert!(!out.stderr.contains(&0x1b), "{out:?}");
    // The guest's own words stay as they are.
    say(json!([[2, escape], [11, answer("guest.exec", id)], [12, ""]]));
    let out = t.text(&["exec", &format!("odd:{id}"), "--", "x"]);
    assert_eq!(out.stdout, escape.as_bytes());
    for wrong in ["elsewhere:abcdefgh23", "zzzzzzzz99", "../x"] {
        say(json!([[11, answer("session.stop", wrong)], [12, ""]]));
        let (c, v) = t.q(&["stop", &format!("odd:{id}")]);
        assert_eq!((c, code(&v)), (3, "remote_cli_incompatible"), "{wrong}: {v}");
    }
    // A picture that is said to be there and never came.
    let shot = t.here.root.path().join("old.png");
    fs::write(&shot, b"old").unwrap();
    say(json!([[11, answer("session.screenshot", id)], [12, ""], [8, ""]]));
    let (c, v) = t.q(&["screenshot", &format!("odd:{id}"), shot.to_str().unwrap()]);
    assert_eq!((c, code(&v)), (6, "transfer_incomplete"), "{v}");
}

/// A reader that is slower than the guest still gets all of it.
#[test]
fn output_a_slow_reader_takes_later_is_not_lost() {
    let t = Two::new();
    t.pushed("a");
    let id = t.started("a", &["--ephemeral"]);
    assert_eq!(t.q(&["access", "prepare", &id, "--timeout", "20"]).0, 0);
    let mut c = t
        .command(&["exec", &id, "--stdin", "--", "fake-cat"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let sent: Vec<u8> = (0..900_000u32).flat_map(|n| n.to_le_bytes()).collect();
    let mut to = c.stdin.take().unwrap();
    let all = sent.clone();
    let feeding = std::thread::spawn(move || to.write_all(&all));
    // Longer than a stream that is only held open is waited for.
    std::thread::sleep(Duration::from_secs(4));
    let mut got = Vec::new();
    c.stdout.take().unwrap().read_to_end(&mut got).unwrap();
    let _ = feeding.join();
    assert!(c.wait().unwrap().success());
    assert!(got == sent, "{} of {} bytes", got.len(), sent.len());
}

/// With nobody to read the reference it is told to a person by, a start is still
/// acknowledged, runs and is found again.
#[test]
fn a_start_nobody_reads() {
    let t = Two::new();
    t.pushed("j");
    let args = ["--host", "pi", "start", "j", "--ephemeral", "--audio-backend", "none"];
    let mut c = t.command(&args, &[]);
    let status = c.stdout(common::unread()).stderr(common::unread()).status().unwrap();
    assert_eq!(status.code(), Some(0));
    let (_, v) = t.q(&["session", "list", "--host", "pi"]);
    let list = v["result"]["sessions"].as_array().unwrap();
    assert_eq!((list.len(), list[0]["state"].as_str()), (1, Some("running")));
    let id = format!("pi:{}", list[0]["id"].as_str().unwrap());
    let mut c = t.command(&["stop", &id], &[]);
    let status = c.stdout(common::unread()).stderr(common::unread()).status().unwrap();
    assert_eq!(status.code(), Some(0));
    assert_eq!(t.q(&["session", "inspect", &id]).1["result"]["state"], "exited");
}

/// A client that is killed: what it ran for itself ends with it, what it
/// changes is finished.
#[test]
fn a_client_that_goes_away() {
    let t = Two::new();
    t.pushed("a");
    let id = t.started("a", &["--ephemeral", "--lease", "10m"]);
    assert_eq!(t.q(&["access", "prepare", &id, "--timeout", "20"]).0, 0);
    let running = |what: &str| {
        let out = Command::new("pgrep").args(["-f", what]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().count()
    };
    // Its own words, so that no other test's are counted.
    let words = format!("{} exec {}", t.pi.root.path().display(), bare(&id));
    let mut c = t
        .command(&["exec", &id, "--", "fake-linger"], &[])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0; 3];
    c.stdout.as_mut().unwrap().read_exact(&mut first).unwrap();
    assert_eq!(&first, b"up\n", "output comes while the command runs");
    assert!(running(&words) > 0);
    c.kill().unwrap();
    c.wait().unwrap();
    wait_for("the exec there to end", 15, || running(&words) == 0);

    // The session is not the client's to take along.
    assert_eq!(t.q(&["wait", &id, "--until", "running"]).0, 0);
    let mut c = t
        .command(&["stop", &id], &[("FAKE_SSH_CUT", "time:0.3")])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    c.wait().unwrap();
    wait_for("the stop to be finished", 40, || !locked(&t.pi.lock("a")));
    assert_eq!(t.q(&["stop", &id]).0, 0);
}

#[test]
fn a_collection_that_did_not_arrive_stays_there() {
    let t = Two::new();
    t.pushed("a");
    let id = t.started("a", &["--ephemeral"]);
    t.q(&["stop", &id, "--force"]);
    let out = t.here.root.path().join("evidence");
    let mut kept = 0;
    let mut partial = false;
    for cut in ["down:3000", "down:6000", "down:9000"] {
        t.fresh();
        let (c, v) = t.q_env(
            &["collect", &id, "--out", out.to_str().unwrap()],
            &[("FAKE_SSH_CUT", cut)],
        );
        assert_eq!(c, 6, "{cut}: {v}");
        assert!(
            ["transfer_incomplete", "host_connection_lost"].contains(&code(&v)),
            "{v}"
        );
        if code(&v) == "transfer_incomplete" {
            partial = true;
            assert!(!v["error"]["details"]["missing"].as_array().unwrap().is_empty(), "{v}");
        }
        kept += 1;
        let there = t.pi.root.path().join("build/outgoing").join(bare(&id));
        assert_eq!(fs::read_dir(there).unwrap().count(), kept, "{cut}");
        assert!(
            !fs::read_dir(&out)
                .unwrap()
                .any(|e| e.unwrap().file_name().to_string_lossy().contains("partial"))
        );
    }
    assert!(partial);
    let (c, v) = t.q(&["collect", &id, "--out", out.to_str().unwrap()]);
    assert_eq!(c, 0, "{v}");
    assert_eq!(fs::read_dir(out.join("earlier")).unwrap().count(), kept);
    wait_for("the host to drop what has arrived", 10, || {
        !t.pi.root.path().join("build/outgoing").join(bare(&id)).exists()
    });
}

#[test]
fn a_tunnel_and_its_end() {
    let t = Two::new();
    t.pushed("a");
    let id = t.started("a", &["--ephemeral"]);
    let (_, v) = t.q(&["session", "inspect", &id]);
    let vnc = v["result"]["endpoints"]["vnc"].as_str().unwrap().to_string();
    let open = |args: &[&str]| {
        let mut all = vec!["--json", "tunnel", &id];
        all.extend(args);
        let mut c = t
            .command(&all, &[])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // One line, and then it stays.
        let mut line = Vec::new();
        let o = c.stdout.as_mut().unwrap();
        let mut b = [0];
        while o.read(&mut b).unwrap() == 1 && b[0] != b'\n' {
            line.push(b[0]);
        }
        (c, serde_json::from_slice::<Value>(&line).unwrap())
    };
    let greeting = |at: &str| {
        let mut s = TcpStream::connect(at).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b = [0; 12];
        s.read_exact(&mut b).map(|_| b)
    };
    let (mut c, v) = open(&[]);
    let at = v["result"]["endpoint"].as_str().unwrap().to_string();
    assert!(at.starts_with("127.0.0.1:"), "{v}");
    assert_eq!((&v["result"]["remote_endpoint"], &v["id"]), (&json!(vnc), &json!(id)));
    assert_eq!(&greeting(&at).unwrap(), b"RFB 003.008\n");
    assert_eq!(&greeting(&at).unwrap(), b"RFB 003.008\n");
    // Asked to end, it leaves nothing.
    unsafe { libc::kill(c.id() as i32, libc::SIGTERM) };
    assert_eq!(c.wait().unwrap().code(), Some(0));
    assert!(TcpStream::connect(&at).is_err());
    // And it ends with the session.
    let (mut c, v) = open(&[]);
    let at = v["result"]["endpoint"].as_str().unwrap().to_string();
    t.q(&["stop", &id, "--force"]);
    assert_eq!(c.wait().unwrap().code(), Some(0));
    assert!(TcpStream::connect(&at).is_err());

    let (c, v) = t.q(&["tunnel", &id]);
    assert_eq!((c, code(&v)), (5, "session_ended"), "{v}");
    let (c, v) = t.q(&["tunnel", &id, "--guest-port", "80"]);
    assert_eq!((c, code(&v)), (2, "invalid_arguments"), "{v}");

    // A session of this host says where it is instead.
    t.here.instance("local");
    let (_, v) = t.here.q(&["start", "local", "--ephemeral", "--audio-backend", "none"]);
    let local = v["id"].as_str().unwrap().to_string();
    let (c, e) = t.q(&["tunnel", &local]);
    assert_eq!((c, code(&e)), (3, "session_is_local"), "{e}");
    assert_eq!(e["error"]["details"]["endpoint"], v["result"]["endpoints"]["vnc"]);
}

/// Nothing of another host shows in what a command for this one prints.
#[test]
fn local_output_has_no_trace_of_hosts() {
    let s = S::new();
    s.instance("a");
    for args in [
        &["inspect", "a"][..],
        &["session", "list"],
        &["reserve", "a"],
        &["version"],
        &["stop", "abcdefgh23"],
    ] {
        let (_, v) = s.q(args);
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        assert!(
            !keys.iter().any(|k| ["host", "reconciled"].contains(&k.as_str())),
            "{args:?}: {keys:?}"
        );
    }
}
