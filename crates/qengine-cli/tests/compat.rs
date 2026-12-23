//! `qengine inspect` against the launcher itself. For every fixture the real
//! run_instance.sh runs with a stub QEMU, and the argv it execs must equal the
//! argv the CLI resolved. A fixture the launcher refuses must be one the CLI
//! reports problems for.

mod common;

use common::Root;
use serde_json::Value;
use std::collections::BTreeMap;

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

struct Case {
    fixture: &'static str,
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
}

const fn case(fixture: &'static str) -> Case {
    Case {
        fixture,
        args: &[],
        env: &[],
    }
}

const CASES: &[Case] = &[
    case("modern-arm64"),
    case("jp22-multihead"),
    case("legacy-launcher"),
    case("legacy-engine-armhf"),
    case("custom-exports"),
    case("drummodule-sd"),
    case("headrush-vx5"),
    case("mpc-sample"),
    case("armhf-virtio-sound"),
    case("incomplete-no-stamp"),
    // The caller's environment reaches run_qemu.sh for keys the file leaves alone...
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("MEM", "2048"), ("SMP", "3"), ("KERNEL_EXTRA_ARGS", "debug")],
    },
    // ...and loses to the file for keys it sets, exported or not.
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("SSH_PORT", "4000"), ("DISPLAY_MODE", "sdl")],
    },
    Case {
        fixture: "custom-exports",
        args: &[],
        env: &[("ACCEL", "kvm"), ("QEMU_AUDIO", "on")],
    },
    Case {
        fixture: "modern-arm64",
        args: &["--display", "vnc", "--no-gl"],
        env: &[],
    },
    Case {
        fixture: "legacy-launcher",
        args: &["--no-gl"],
        env: &[],
    },
    Case {
        fixture: "mpc-sample",
        args: &["--gl"],
        env: &[],
    },
    Case {
        fixture: "legacy-engine-armhf",
        args: &["--display", "egl-vnc"],
        env: &[],
    },
    // A QEMU without virgl demotes the GL modes.
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("FAKE_QEMU_CAPS", "sound timer")],
    },
    Case {
        fixture: "jp22-multihead",
        args: &[],
        env: &[("FAKE_QEMU_CAPS", "")],
    },
    Case {
        fixture: "armhf-virtio-sound",
        args: &[],
        env: &[("FAKE_QEMU_CAPS", "gl")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("VIRGL", "off"), ("RENDERNODE", "/dev/dri/renderD129")],
    },
    // Neither display key: an inherited LAUNCHER still picks the mode.
    case("no-display-mode"),
    Case {
        fixture: "no-display-mode",
        args: &[],
        env: &[("LAUNCHER", "old_vnc.sh")],
    },
    Case {
        fixture: "no-display-mode",
        args: &[],
        env: &[("DISPLAY_MODE", "none"), ("LAUNCHER", "old_vnc.sh")],
    },
    // What a session sets: loopback listeners, its own QMP and serial sockets,
    // extra forwards and snapshot disks.
    Case {
        fixture: "modern-arm64",
        args: &["--display", "vnc"],
        env: &[
            ("LISTEN_ADDR", "127.0.0.1"),
            ("QMP_SOCKET", "/tmp/qe-x/qmp.sock"),
            ("QMP_EVENT_SOCKET", "/tmp/qe-x/events.sock"),
            ("SERIAL_SOCKET", "/tmp/qe-x/serial.sock"),
            ("SERIAL_LOG", "/tmp/qe-x/serial.log"),
            ("SNAPSHOT", "1"),
            ("DIAG_LOG", "/tmp/qe-x/journal-stream.jsonl"),
            ("HOSTFWD", "tcp:127.0.0.1:8086-:80 udp:127.0.0.1:5000-10.0.2.15:5001"),
        ],
    },
    Case {
        fixture: "legacy-engine-armhf",
        args: &[],
        env: &[("LISTEN_ADDR", "127.0.0.1"), ("SNAPSHOT", "0")],
    },
    Case {
        fixture: "jp22-multihead",
        args: &["--display", "egl-vnc"],
        env: &[("LISTEN_ADDR", "127.0.0.1"), ("QMP_SOCKET", "/tmp/q.sock")],
    },
    // ...and what both refuse.
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("HOSTFWD", "tcp:127.0.0.1:8086-:80,guestfwd=x")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("HOSTFWD", "tcp:localhost:8086-:80")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("QMP_SOCKET", "/tmp/a,b.sock")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("QMP_SOCKET", "relative.sock")],
    },
    Case {
        fixture: "jp22-multihead",
        args: &[],
        env: &[("QMP_EVENT_SOCKET", "/tmp/qe-y/events.sock")],
    },
    Case {
        fixture: "legacy-engine-armhf",
        args: &[],
        env: &[("DIAG_LOG", "/tmp/qe-z/diag.jsonl"), ("SNAPSHOT", "1")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("DIAG_LOG", "relative/diag.log")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("QMP_SOCKET", "/tmp/q.sock"), ("QMP_EVENT_SOCKET", "/tmp/e,v.sock")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("LISTEN_ADDR", "0.0.0.0;id")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("SERIAL_SOCKET", "/tmp/s.sock"), ("SERIAL_LOG", "/tmp/my log")],
    },
    // Overlays that exist are in overlay_args.rs. Here is what needs none.
    Case {
        fixture: "jp22-multihead",
        args: &[],
        env: &[("START_PAUSED", "1")],
    },
    Case {
        fixture: "drummodule-sd",
        args: &[],
        env: &[("START_PAUSED", ""), ("LOADVM", ""), ("LAYER_DIR", "")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("START_PAUSED", "0")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("LOADVM", "ready")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("LAYER_DIR", "layers/x")],
    },
    Case {
        fixture: "modern-arm64",
        args: &[],
        env: &[("LAYER_DIR", "/tmp/a,b")],
    },
    Case {
        fixture: "drummodule-sd",
        args: &[],
        env: &[
            ("BUILD_DIR", "/nonexistent"),
            ("SERIAL", "tcp:127.0.0.1:4555,server,nowait"),
            ("QEMU_EXTRA_ARGS", "-monitor none -S"),
        ],
    },
];

fn run_case(root: &Root, i: usize, c: &Case) {
    let name = format!("{}-{i}", c.fixture);
    root.add_fixture(c.fixture, &name);
    let e = env(c.env);
    let launched = root.run_launcher(&name, c.args, &e);
    let mut args = vec!["inspect", name.as_str()];
    args.extend(c.args);
    let (code, v) = root.qengine_json(&args, &e);
    assert_eq!(code, 0, "{name}: {v}");
    let plan = &v["result"]["launch"];
    let expected: Vec<String> = plan["qemu_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect();
    match launched {
        Ok(argv) => {
            assert!(
                !expected.is_empty(),
                "{name}: the launcher started QEMU but inspect predicted a failure: {}",
                plan["problems"]
            );
            // The script execs the candidate as written, so a bare name arrives
            // as the path PATH found.
            let base = |s: &str| s.rsplit('/').next().unwrap().to_string();
            assert_eq!(base(&argv[0]), base(&expected[0]), "{name}: QEMU binary");
            assert_eq!(
                argv[1..],
                expected[1..],
                "{name}: argv differs\nlauncher: {argv:?}\ninspect:  {expected:?}"
            );
        }
        Err(output) => {
            assert!(
                expected.is_empty(),
                "{name}: the launcher failed but inspect predicted {expected:?}\n{output}"
            );
            assert!(
                !plan["problems"].as_array().unwrap().is_empty(),
                "{name}: the launcher failed with no problem reported\n{output}"
            );
        }
    }
}

#[test]
fn inspect_matches_the_launcher() {
    let root = Root::new();
    for (i, c) in CASES.iter().enumerate() {
        run_case(&root, i, c);
    }
}

#[test]
fn launcher_refusals_are_problems() {
    let root = Root::new();
    root.add_fixture("incomplete-no-data", "no-data");
    assert!(root.run_launcher("no-data", &[], &BTreeMap::new()).is_err());
    let (code, v) = root.qengine_json(&["inspect", "no-data"], &BTreeMap::new());
    assert_eq!(code, 0);
    assert_eq!(v["result"]["state"], "incomplete");
    assert!(
        v["result"]["launch"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "image_missing")
    );

    root.add_fixture("incomplete-no-env", "no-env");
    assert!(root.run_launcher("no-env", &[], &BTreeMap::new()).is_err());
    let (code, v) = root.qengine_json(&["inspect", "no-env"], &BTreeMap::new());
    assert_eq!(code, 0);
    assert_eq!(v["result"]["state"], "incomplete");

    // run_qemu.sh rejects an unknown display mode after run_instance.sh accepts it.
    root.add_fixture("modern-arm64", "bad-display");
    assert!(
        root.run_launcher("bad-display", &["--display", "spice"], &BTreeMap::new())
            .is_err()
    );
    let (_, v) = root.qengine_json(&["inspect", "bad-display", "--display", "spice"], &BTreeMap::new());
    assert!(
        v["result"]["launch"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "unknown_display_mode")
    );
    let (code, v) = root.qengine_json(
        &["inspect", "bad-display", "--display", "spice", "--require-ready"],
        &BTreeMap::new(),
    );
    assert_eq!((code, v["status"].as_str()), (2, Some("invalid_request")));
    assert_eq!(v["error"]["code"], "instance_not_ready");
}

#[test]
fn incomplete_build_is_reported_though_the_launcher_boots_it() {
    let root = Root::new();
    root.add_fixture("incomplete-no-stamp", "no-stamp");
    assert!(root.run_launcher("no-stamp", &[], &BTreeMap::new()).is_ok());
    let (_, v) = root.qengine_json(&["inspect", "no-stamp"], &BTreeMap::new());
    assert_eq!(v["result"]["state"], "incomplete");
    assert!(
        v["result"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "rootfs_incomplete")
    );
}

#[test]
fn settings_report_their_source() {
    let root = Root::new();
    root.add_fixture("custom-exports", "custom");
    let (_, v) = root.qengine_json(&["inspect", "custom"], &env(&[("SMP", "6")]));
    let r = &v["result"];
    let l = &r["launch"];
    assert_eq!(
        l["qemu"]["mem"],
        serde_json::json!({ "value": "3072", "source": "instance" })
    );
    // SMP is plain in the file but inherited from the caller, so exported with the file's value.
    assert_eq!(
        l["qemu"]["smp"],
        serde_json::json!({ "value": "2", "source": "instance" })
    );
    assert_eq!(
        l["qemu"]["cpu"],
        serde_json::json!({ "value": "cortex-a72", "source": "instance" })
    );
    // On x86_64 the host default matches the fixture's unexported ACCEL=tcg.
    assert_eq!(
        l["qemu"]["accel"]["source"], "derived",
        "plain ACCEL in instance.env never reaches the launcher"
    );
    let ignored: Vec<(&str, &str)> = l["ignored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| (k["key"].as_str().unwrap(), k["reason"].as_str().unwrap()))
        .collect();
    assert!(ignored.contains(&("ACCEL", "not_exported")));
    assert!(ignored.contains(&("QEMU_AUDIO", "not_exported")));
    assert_eq!(l["audio"]["backend"]["value"], "none");
    assert!(
        r["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "duplicate_key")
    );
    assert!(
        l["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "environment_shadowed")
    );
    assert_eq!(
        r["firmware"]["recorded"],
        "build/HeadRush Prime 5.2.0 Firmware Updater - Mac.zip"
    );
    assert_eq!(r["build"]["audio_card_name"], "PRIME 4 Audio");
    assert_eq!(l["display"]["screen"]["value"], "1024x600");
    let ssh = l["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["kind"] == "ssh")
        .unwrap();
    assert_eq!(
        (ssh["port"].as_u64(), ssh["loopback"].as_bool()),
        (Some(3022), Some(false))
    );

    root.add_fixture("modern-arm64", "modern");
    let (_, v) = root.qengine_json(&["inspect", "modern", "--display", "vnc"], &env(&[("MEM", "2048")]));
    let l = &v["result"]["launch"];
    assert_eq!(
        l["qemu"]["mem"],
        serde_json::json!({ "value": "2048", "source": "environment" })
    );
    let overrides: Vec<&str> = l["overrides"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["key"].as_str().unwrap())
        .collect();
    assert!(
        overrides.contains(&"MEM") && overrides.contains(&"DISPLAY_MODE"),
        "{overrides:?}"
    );
    assert!(
        l["ignored"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["key"] == "MIDI_PORT" && k["reason"] == "unknown_key")
    );
    let (_, v) = root.qengine_json(&["inspect", "modern", "--ignore-env"], &env(&[("MEM", "2048")]));
    assert_eq!(v["result"]["launch"]["qemu"]["mem"]["value"], "4096");

    root.add_fixture("legacy-launcher", "legacy");
    let (_, v) = root.qengine_json(&["inspect", "legacy"], &BTreeMap::new());
    let l = &v["result"]["launch"];
    assert_eq!(
        l["display"]["requested"],
        serde_json::json!({ "value": "sdl-gl", "source": "legacy" })
    );
    assert_eq!(l["arch"], serde_json::json!({ "value": "arm64", "source": "default" }));
    assert_eq!(v["result"]["product"]["source"], "builder_default");
    assert!(
        v["result"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "arch_unrecorded")
    );
}

#[test]
fn product_defaults_are_checked() {
    let root = Root::new();
    root.add_fixture("jp22-multihead", "jp22");
    let text = std::fs::read_to_string(root.instance_dir("jp22").join("instance.env"))
        .unwrap()
        .replace("GPU_MAX_OUTPUTS=3\n", "");
    std::fs::write(root.instance_dir("jp22").join("instance.env"), text).unwrap();
    let (_, v) = root.qengine_json(&["inspect", "jp22"], &BTreeMap::new());
    assert!(
        v["result"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "outputs_below_displays")
    );
}

fn is_error(v: &Value, code: &str, status: &str) -> bool {
    v["status"] == status && v["error"]["code"] == code && v["result"].is_null()
}

#[test]
fn rejected_expressions_are_never_run() {
    let root = Root::new();
    root.add_fixture("rejected-substitution", "rejected");
    let (code, v) = root.qengine_json(&["inspect", "rejected"], &BTreeMap::new());
    assert_eq!(code, 2);
    assert!(is_error(&v, "instance_env_unsupported", "invalid_request"), "{v}");
    let errors = v["error"]["details"]["errors"].as_array().unwrap();
    let reasons: Vec<&str> = errors.iter().map(|e| e["reason"].as_str().unwrap()).collect();
    assert_eq!(reasons, ["expansion", "command_substitution", "control_operator"]);
    let (_, list) = root.qengine_json(&["instance", "list"], &BTreeMap::new());
    let entry = list["result"]["instances"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "rejected")
        .unwrap();
    assert_eq!(entry["state"], "invalid");
    assert_eq!(entry["error"]["code"], "instance_env_unsupported");
    let human = root.qengine(&["inspect", "rejected"], &BTreeMap::new());
    assert_eq!(human.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&human.stderr).contains("error[instance_env_unsupported]"));
    assert!(!root.marker.exists(), "inspection ran an embedded command");

    root.add_fixture("reserved-key", "reserved");
    let (code, v) = root.qengine_json(&["inspect", "reserved"], &BTreeMap::new());
    assert_eq!(code, 0);
    assert_eq!(v["result"]["state"], "invalid");
    assert!(
        v["result"]["launch"]["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["code"] == "reserved_key")
    );
    assert!(v["result"]["launch"]["qemu_argv"].as_array().unwrap().is_empty());
}

#[test]
fn inspection_writes_nothing() {
    let root = Root::new();
    for f in [
        "modern-arm64",
        "jp22-multihead",
        "legacy-engine-armhf",
        "custom-exports",
        "incomplete-no-data",
        "incomplete-no-env",
        "incomplete-no-stamp",
        "rejected-substitution",
        "reserved-key",
    ] {
        root.add_fixture(f, f);
    }
    let before = common::snapshot(&root.path());
    let none = BTreeMap::new();
    for f in [
        "modern-arm64",
        "jp22-multihead",
        "legacy-engine-armhf",
        "custom-exports",
        "incomplete-no-data",
        "incomplete-no-env",
        "incomplete-no-stamp",
        "rejected-substitution",
        "reserved-key",
    ] {
        root.qengine_json(&["inspect", f], &none);
        root.qengine(&["inspect", f], &none);
    }
    root.qengine_json(&["instance", "list"], &none);
    root.qengine_json(&["inspect", "nonexistent"], &none);
    root.qengine_json(
        &[
            "firmware",
            "inspect",
            &root
                .instance_dir("modern-arm64")
                .join("rootfs.img")
                .display()
                .to_string(),
            "--digest",
        ],
        &none,
    );
    assert_eq!(before, common::snapshot(&root.path()), "inspection changed the tree");
    assert!(!root.instance_dir("modern-arm64").join(".run.lock").exists());
}

/// The checkout's own instances, when it has any: each instance.env is copied
/// into a scratch root, its images stay where they are and are only read, and
/// the stub answers QEMU's help queries from the binary the checkout would use.
#[test]
fn local_instances_match_the_launcher() {
    let repo = common::repo();
    let names: Vec<String> = std::fs::read_dir(repo.join("build/instances"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.path().join("instance.env").is_file())
                .map(|e| e.file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    if names.is_empty() {
        eprintln!("no local instances; skipped");
        return;
    }
    let root = Root::new();
    for name in &names {
        let real = std::process::Command::new(common::qengine())
            .args([
                "--root",
                repo.to_str().unwrap(),
                "inspect",
                name,
                "--json",
                "--ignore-env",
            ])
            .output()
            .unwrap();
        let real: Value = serde_json::from_slice(&real.stdout).unwrap();
        // The copied file is sourced for real, so one that could choose its own
        // QEMU could boot the original disks; only the stub may answer.
        let text = std::fs::read_to_string(repo.join("build/instances").join(name).join("instance.env")).unwrap();
        if text.lines().any(|l| {
            let l = l.trim_start().trim_start_matches("export ");
            l.starts_with("QEMU_BIN")
                || l.starts_with("BUILD_DIR")
                || l.starts_with("QEMU_DIR")
                || l.starts_with("REPO_ROOT")
                || l.starts_with("PATH")
        }) {
            eprintln!("{name}: instance.env chooses its own QEMU or paths; skipped");
            continue;
        }
        if real["result"]["launchable_here"] != true {
            eprintln!("{name}: not launchable on this host; skipped");
            continue;
        }
        let Some(bin) = real["result"]["launch"]["qemu"]["binary"]["value"].as_str() else {
            eprintln!("{name}: no QEMU here; skipped");
            continue;
        };
        let dir = root.instance_dir(name);
        std::fs::create_dir_all(&dir).unwrap();
        let src = repo.join("build/instances").join(name);
        std::fs::copy(src.join("instance.env"), dir.join("instance.env")).unwrap();
        if src.join(".rootfs.complete").exists() {
            std::fs::write(dir.join(".rootfs.complete"), b"").unwrap();
        }
        // The stub heads PATH in the scratch checkout. A bare name would make
        // it exec itself again for every QEMU help query.
        let real_bin = qengine_core::host::which(bin, std::env::var_os("PATH").as_ref())
            .unwrap_or_else(|| panic!("{name}: cannot find {bin} on the host"));
        let real_bin = std::path::absolute(real_bin).unwrap();
        let e = env(&[("FAKE_QEMU_REAL", real_bin.to_str().unwrap())]);
        let argv = root
            .run_launcher(name, &[], &e)
            .unwrap_or_else(|o| panic!("{name}: launcher failed: {o}"));
        let (_, v) = root.qengine_json(&["inspect", name], &e);
        let expected: Vec<String> = v["result"]["launch"]["qemu_argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect();
        assert_eq!(argv[1..], expected[1..], "{name}: argv differs");
        // The scratch copy resolves exactly as the checkout does, apart from the
        // binary the stub stands in for.
        let (a, b) = (&real["result"]["launch"], &v["result"]["launch"]);
        for key in [
            "device",
            "arch",
            "disks",
            "kernel",
            "initrd",
            "root_uuid",
            "forwards",
            "listeners",
            "audio",
            "display",
        ] {
            assert_eq!(
                a[key], b[key],
                "{name}: {key} differs from the checkout's own inspection"
            );
        }
        assert_eq!(real["result"]["product"], v["result"]["product"]);
        eprintln!("{name}: {} arguments agree", argv.len() - 1);
    }
}

/// A QEMU binary named by instance.env is never run, not even for help queries.
#[test]
fn a_qemu_chosen_by_instance_env_is_not_run() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "evil");
    let evil = root.path().join("evil-qemu");
    std::fs::write(&evil, format!("#!/bin/sh\ntouch {}\n", root.marker.display())).unwrap();
    std::fs::set_permissions(&evil, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let env_path = root.instance_dir("evil").join("instance.env");
    let text = std::fs::read_to_string(&env_path).unwrap();
    std::fs::write(&env_path, format!("{text}export QEMU_BIN={}\n", evil.display())).unwrap();
    let (code, v) = root.qengine_json(&["inspect", "evil"], &BTreeMap::new());
    assert_eq!(code, 0);
    assert!(!root.marker.exists(), "inspection ran instance.env's QEMU");
    let l = &v["result"]["launch"];
    assert!(
        l["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "qemu_unprobed")
    );
    assert_eq!(l["qemu"]["binary"]["source"], "instance");
    root.qengine_json(&["instance", "list"], &BTreeMap::new());
    assert!(!root.marker.exists(), "listing ran instance.env's QEMU");

    // The same through a BUILD_DIR holding a qemu-virgl build.
    root.add_fixture("modern-arm64", "evil-build");
    let fake_build = root.path().join("evil-build");
    std::fs::create_dir_all(fake_build.join("qemu-virgl/prefix/bin")).unwrap();
    std::fs::copy(&evil, fake_build.join("qemu-virgl/prefix/bin/qemu-system-aarch64")).unwrap();
    let env_path = root.instance_dir("evil-build").join("instance.env");
    let text = std::fs::read_to_string(&env_path).unwrap();
    std::fs::write(&env_path, format!("{text}export BUILD_DIR={}\n", fake_build.display())).unwrap();
    root.qengine_json(&["inspect", "evil-build"], &BTreeMap::new());
    assert!(
        !root.marker.exists(),
        "inspection ran a QEMU under instance.env's BUILD_DIR"
    );
}

/// Shell variables whose assignment is not plain make the instance invalid.
#[test]
fn shell_special_variables_are_reserved() {
    let root = Root::new();
    for (i, line) in ["OPTIND=MEM=512", "UID=1", "BASH_ENV=/tmp/x", "LC_ALL=C", "SECONDS=1"]
        .iter()
        .enumerate()
    {
        let name = format!("special-{i}");
        root.add_fixture("custom-exports", &name);
        let env_path = root.instance_dir(&name).join("instance.env");
        let text = std::fs::read_to_string(&env_path).unwrap();
        std::fs::write(&env_path, format!("{text}{line}\n")).unwrap();
        let (_, v) = root.qengine_json(&["inspect", &name], &BTreeMap::new());
        assert_eq!(v["result"]["state"], "invalid", "{line}");
        assert!(
            v["result"]["launch"]["qemu_argv"].as_array().unwrap().is_empty(),
            "{line}"
        );
    }
}

/// Without probing, the plan still names the devices it assumes.
#[test]
fn unprobed_audio_is_consistent() {
    let root = Root::new();
    root.add_fixture("armhf-virtio-sound", "a");
    let launched = root.run_launcher("a", &[], &BTreeMap::new()).unwrap();
    let (_, v) = root.qengine_json(&["inspect", "a", "--no-host-probe"], &BTreeMap::new());
    let l = &v["result"]["launch"];
    assert_eq!(l["audio"]["card"], "virtio-sound");
    let args: Vec<&str> = l["audio"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(
        args.contains(&"virtio-sound-pci,streams=1,audiodev=mac")
            || args.contains(&"virtio-sound-pci,streams=1,audiodev=host")
    );
    let expected: Vec<String> = l["qemu_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect();
    assert_eq!(launched[1..], expected[1..]);
}

/// More heads than virtio-gpu has is a problem before the launcher builds a
/// tablet for each.
#[test]
fn gpu_outputs_are_bounded() {
    let root = Root::new();
    for value in ["17", "4294967295", "99999999999999999999"] {
        let name = format!("heads-{}", value.len());
        root.add_fixture("jp22-multihead", &name);
        let env_path = root.instance_dir(&name).join("instance.env");
        let text = std::fs::read_to_string(&env_path)
            .unwrap()
            .replace("GPU_MAX_OUTPUTS=3", &format!("GPU_MAX_OUTPUTS={value}"));
        std::fs::write(&env_path, text).unwrap();
        let (_, v) = root.qengine_json(&["inspect", &name], &BTreeMap::new());
        assert!(
            v["result"]["launch"]["problems"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["code"] == "invalid_gpu_outputs"),
            "{value}"
        );
    }
}
