//! Overlays, resumed state, port flags and the instance lock: what
//! run_instance.sh and run_qemu.sh do with them, that inspection says the same,
//! and that without any of them both scripts behave as they did before.

mod common;

use common::{Root, repo};
use qengine_core::envfile::EnvFile;
use qengine_core::host::{FixedHost, Host, RealHost};
use qengine_core::instance::{self, InstanceReport, Repo};
use qengine_core::launch::{self, LaunchPlan, LaunchRequest, Ports, Source, Support, snapshot_support};
use qengine_core::registry::Registry;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

type Env = BTreeMap<String, String>;

fn env(pairs: &[(&str, &str)]) -> Env {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// One script run to its end with the stub QEMU.
#[derive(Debug, PartialEq)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// None when QEMU was never reached.
    argv: Option<Vec<String>>,
}

fn run(root: &Root, script: &str, args: &[&str], env: &Env) -> Run {
    let argv_file = root.path().join("argv");
    let _ = fs::remove_file(&argv_file);
    let out: Output = Command::new("/bin/bash")
        .env_clear()
        .envs(root.base_env())
        .env("FAKE_QEMU_ARGV", &argv_file)
        .envs(env)
        .arg(root.path().join("scripts/qemu").join(script))
        .args(args)
        .output()
        .unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        argv: fs::read(&argv_file).ok().map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8(s.to_vec()).unwrap())
                .collect()
        }),
    }
}

fn launch(root: &Root, name: &str, args: &[&str], env: &Env) -> Run {
    let mut all = vec!["--name", name];
    all.extend(args);
    run(root, "run_instance.sh", &all, env)
}

fn edit_env(root: &Root, name: &str, f: impl FnOnce(String) -> String) {
    let p = root.instance_dir(name).join("instance.env");
    let text = fs::read_to_string(&p).unwrap();
    fs::write(p, f(text)).unwrap();
}

/// A fixture as an instance of another family that shares its disk layout.
fn add_as(root: &Root, fixture: &str, name: &str, device: &str, product: &str) {
    root.add_fixture(fixture, name);
    edit_env(root, name, |t| {
        t.lines()
            .map(|l| match l.split_once('=').map(|(k, _)| k) {
                Some("DEVICE") => format!("DEVICE={device}\n"),
                Some("PRODUCT_CODE") => format!("PRODUCT_CODE={product}\n"),
                Some("ENGINE_VNC_PORT") => String::new(),
                _ => format!("{l}\n"),
            })
            .collect()
    });
}

/// One instance per family and architecture that differs in how it launches,
/// named for it, with the roles of its disks.
fn families(root: &Root) -> Vec<(&'static str, &'static [&'static str])> {
    root.add_fixture("modern-arm64", "engine");
    root.add_fixture("jp22-multihead", "engine-heads");
    root.add_fixture("legacy-engine-armhf", "legacy");
    add_as(root, "modern-arm64", "mpc", "mpc", "ACVG");
    add_as(root, "legacy-engine-armhf", "mpc-armhf", "mpc", "ACVA");
    root.add_fixture("mpc-sample", "mpc-sample");
    root.add_fixture("drummodule-sd", "drummodule");
    root.add_fixture("headrush-vx5", "headrush");
    let two = &["rootfs", "data"][..];
    vec![
        ("engine", two),
        ("engine-heads", two),
        ("legacy", two),
        ("mpc", two),
        ("mpc-armhf", two),
        ("mpc-sample", two),
        ("drummodule", &["rootfs", "data", "sd"]),
        ("headrush", two),
    ]
}

fn overlays(root: &Root, name: &str, roles: &[&str]) -> PathBuf {
    let dir = root.path().join("build/layers").join(name).join("work");
    fs::create_dir_all(&dir).unwrap();
    for r in roles {
        fs::write(dir.join(format!("{r}.qcow2")), b"overlay").unwrap();
    }
    dir
}

fn inspect(root: &Root, name: &str, env: &Env) -> Value {
    let (code, v) = root.qengine_json(&["inspect", name], env);
    assert_eq!(code, 0, "{name}: {v}");
    v["result"].clone()
}

fn strings(v: &Value) -> Vec<String> {
    let list = v.as_array().unwrap();
    list.iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

fn codes(notes: &Value) -> Vec<String> {
    let list = notes.as_array().unwrap();
    list.iter().map(|n| n["code"].as_str().unwrap().to_string()).collect()
}

/// The scripts as they were before overlays, over the ones under test.
fn put_scripts(root: &Root, from: &Path) {
    for f in ["run_instance.sh", "run_qemu.sh"] {
        fs::copy(from.join(f), root.path().join("scripts/qemu").join(f)).unwrap();
    }
}

/// fixtures/launchers-before-layers holds both scripts from before overlays.
/// A change to how raw images are launched goes into that copy too.
#[test]
fn without_the_new_settings_both_scripts_are_as_before() {
    let root = Root::new();
    let names: Vec<&str> = families(&root).into_iter().map(|(n, _)| n).collect();
    root.add_fixture("incomplete-no-data", "no-data");
    root.add_fixture("modern-arm64", "half-built");
    fs::write(root.instance_dir("half-built").join(".build"), "BUILD_ID=b1\n").unwrap();
    root.add_fixture("modern-arm64", "held");
    let held = lock(&root, "held");

    let session = [
        ("LISTEN_ADDR", "127.0.0.1"),
        ("QMP_SOCKET", "/tmp/qe-x/qmp.sock"),
        ("QMP_EVENT_SOCKET", "/tmp/qe-x/events.sock"),
        ("SERIAL_SOCKET", "/tmp/qe-x/serial.sock"),
        ("SERIAL_LOG", "/tmp/qe-x/serial.log"),
        ("SNAPSHOT", "1"),
        ("DIAG_LOG", "/tmp/qe-x/diag.jsonl"),
        ("HOSTFWD", "tcp:127.0.0.1:8086-:80"),
        ("MONTERO_SESSION", "s1"),
    ];
    let by_hand = [
        ("MEM", "2048"),
        ("KERNEL_EXTRA_ARGS", "debug quiet"),
        ("QEMU_EXTRA_ARGS", "-monitor none"),
        ("ENGINE_VNC_PORT", "6001"),
    ];
    let mut runs: Vec<(&str, Vec<&str>, Env)> = Vec::new();
    for name in &names {
        for e in [&[][..], &session[..], &by_hand[..], &[("HOSTFWD", "nonsense")][..]] {
            runs.push(("run_instance.sh", vec!["--name", name], env(e)));
        }
        runs.push((
            "run_instance.sh",
            vec!["--name", name, "--display", "vnc", "--no-gl"],
            env(&[]),
        ));
        runs.push(("run_instance.sh", vec!["--name", name, "--display", "spice"], env(&[])));
    }
    for args in [
        vec![],
        vec!["--list"],
        vec!["--bogus"],
        vec!["--name", "nobody"],
        vec!["--name", "no-data"],
        vec!["--name", "half-built"],
        vec!["--name", "held"],
    ] {
        runs.push(("run_instance.sh", args, env(&[])));
    }
    // run_qemu.sh by itself, on its defaults and on images named by hand.
    let (rootfs, sd) = (
        root.instance_dir("drummodule").join("rootfs.img"),
        root.instance_dir("drummodule").join("sdcard.img"),
    );
    let by_name = [
        ("ROOTFS_IMG", rootfs.to_str().unwrap()),
        ("SD_IMG", sd.to_str().unwrap()),
    ];
    runs.push(("run_qemu.sh", vec![], env(&[])));
    runs.push(("run_qemu.sh", vec![], env(&by_name)));

    let new: Vec<Run> = runs.iter().map(|(s, a, e)| run(&root, s, a, e)).collect();
    put_scripts(
        &root,
        &repo().join("crates/qengine-cli/tests/fixtures/launchers-before-layers"),
    );
    let mut launched = 0;
    for ((script, args, e), new) in runs.iter().zip(new) {
        let old = run(&root, script, args, e);
        launched += old.argv.is_some() as usize;
        assert_eq!(old, new, "{script} {args:?} {e:?}");
    }
    // Four of each family's six reach QEMU, and one of run_qemu.sh's own.
    assert_eq!(launched, names.len() * 4 + 1);
    drop(held);
}

#[test]
fn overlay_arguments_agree_for_every_family() {
    let root = Root::new();
    for (name, roles) in families(&root) {
        let plain = launch(&root, name, &[], &env(&[])).argv.unwrap();
        let dir = overlays(&root, name, roles);
        let d = dir.display().to_string();
        let e = env(&[
            ("LAYER_DIR", &d),
            ("LOADVM", "qengine-1.a_b"),
            ("START_PAUSED", "1"),
            ("DIAG_LOG", "/tmp/qe-x/diag.jsonl"),
        ]);
        let r = launch(&root, name, &[], &e);
        let argv = r.argv.unwrap_or_else(|| panic!("{name}: {}", r.stderr));
        let report = inspect(&root, name, &e);
        let l = &report["launch"];
        assert_eq!(argv[1..], strings(&l["qemu_argv"])[1..], "{name}");
        assert_eq!(report["launchable_here"], true, "{name}");

        // Every -drive, and nothing else in the machine, is another one.
        let id = |role: &str| launch::drive_id(role);
        let want: Vec<String> = roles
            .iter()
            .map(|r| format!("if=none,file={d}/{r}.qcow2,format=qcow2,discard=unmap,id={}", id(r)))
            .collect();
        let drives =
            |a: &[String]| -> Vec<String> { a.iter().filter(|x| x.starts_with("if=none,")).cloned().collect() };
        assert_eq!(drives(&argv), want, "{name}");
        let mut undone = argv.clone();
        for (new, old) in want.iter().zip(drives(&plain)) {
            let at = undone.iter().position(|a| a == new).unwrap();
            undone[at] = old;
        }
        let at = undone.iter().position(|a| a == "-loadvm").unwrap();
        let added: Vec<String> = undone.drain(at..at + 3).collect();
        assert_eq!(added, ["-loadvm", "qengine-1.a_b", "-S"], "{name}");
        // The diagnostic port comes after them, as it did after -snapshot.
        assert_eq!(undone[at..at + 2], ["-device", "virtio-serial-device"], "{name}");
        undone.drain(at..at + 6);
        assert_eq!(undone, plain, "{name}");

        assert_eq!(l["layer_dir"], json!(d));
        assert_eq!((&l["loadvm"], &l["paused"]), (&json!("qengine-1.a_b"), &json!(true)));
        let listed: Vec<Value> = roles
            .iter()
            .map(|r| json!({ "role": r, "drive_id": id(r), "path": format!("{d}/{r}.qcow2") }))
            .collect();
        assert_eq!(l["overlays"], json!(listed), "{name}");
        // The base images stay what `disks` names, and give the root UUID.
        let base: Vec<Value> = l["disks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["role"].clone())
            .collect();
        assert_eq!(base, roles.iter().map(|r| json!(r)).collect::<Vec<_>>());
        assert!(
            l["disks"].as_array().unwrap().iter().all(|x| {
                let p = x["path"]["value"].as_str().unwrap();
                p.starts_with(root.instance_dir(name).to_str().unwrap()) && p.ends_with(".img")
            }),
            "{name}"
        );
    }
}

#[test]
fn both_refuse_the_same_settings() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let good = overlays(&root, "a", &["rootfs", "data"]).display().to_string();
    let long = "x".repeat(65);
    let relative = &good[1..];
    let comma = format!("{good},x");
    let space = format!("{good} x");
    let cases: &[(&[(&str, &str)], &str)] = &[
        (&[("LAYER_DIR", relative)], "invalid_layer_dir"),
        (&[("LAYER_DIR", &comma)], "invalid_layer_dir"),
        (&[("LAYER_DIR", &space)], "invalid_layer_dir"),
        (&[("LAYER_DIR", &good), ("SNAPSHOT", "1")], "layer_with_snapshot"),
        (&[("LAYER_DIR", &good), ("LOADVM", "a b")], "invalid_loadvm"),
        (&[("LAYER_DIR", &good), ("LOADVM", "a,b")], "invalid_loadvm"),
        (&[("LAYER_DIR", &good), ("LOADVM", &long)], "invalid_loadvm"),
        (&[("LOADVM", "ready")], "loadvm_without_layer"),
        (&[("START_PAUSED", "0")], "invalid_start_paused"),
        (&[("START_PAUSED", "yes")], "invalid_start_paused"),
    ];
    for (e, code) in cases {
        let e = env(e);
        let r = launch(&root, "a", &[], &e);
        assert_eq!((r.code, &r.argv), (Some(1), &None), "{e:?}");
        assert!(r.stderr.contains("ERROR: "), "{e:?}: {}", r.stderr);
        let report = inspect(&root, "a", &e);
        assert_eq!(codes(&report["launch"]["problems"]), [*code], "{e:?}");
        assert_eq!(report["launch"]["qemu_argv"], json!([]), "{e:?}");
    }
    // Their edges are taken by both.
    for e in [
        &[("LAYER_DIR", good.as_str()), ("SNAPSHOT", "0")][..],
        &[("LAYER_DIR", good.as_str()), ("LOADVM", &long[1..])][..],
        &[("LAYER_DIR", ""), ("LOADVM", ""), ("START_PAUSED", "")][..],
    ] {
        let e = env(e);
        let argv = launch(&root, "a", &[], &e).argv.unwrap();
        assert_eq!(
            argv[1..],
            strings(&inspect(&root, "a", &e)["launch"]["qemu_argv"])[1..],
            "{e:?}"
        );
    }
}

const SERIALS: [&str; 5] = [
    "qengine-0123456789ab",
    "qengine-ffffffffffff",
    "qengine-000000000000",
    "qengine-00000000000a",
    "qengine-00000000000b",
];

/// Raw images named by hand, and EXTRA_DRIVES for the modes given.
fn drives(root: &Root, modes: &[&str]) -> (Vec<String>, String) {
    let paths: Vec<String> = (0..modes.len())
        .map(|i| {
            let p = root.path().join(format!("drive{i}.img"));
            fs::write(&p, vec![0u8; 1024 * (i + 1)]).unwrap();
            p.display().to_string()
        })
        .collect();
    let entry = |(i, m): (usize, &&str)| format!("{}:{m}:{}", SERIALS[i], paths[i]);
    let value: Vec<String> = modes.iter().enumerate().map(entry).collect();
    (paths, value.join(" "))
}

/// The drives of a run come after the instance's disks and change nothing else,
/// and both sides build the same arguments of them.
#[test]
fn extra_drives_follow_the_disks_of_every_family() {
    let root = Root::new();
    let (paths, value) = drives(&root, &["rw", "ro", "rw", "ro"]);
    for (name, roles) in families(&root) {
        let plain = launch(&root, name, &[], &env(&[])).argv.unwrap();
        let empty = launch(&root, name, &[], &env(&[("EXTRA_DRIVES", "")])).argv.unwrap();
        assert_eq!(empty, plain, "{name}");
        let dir = overlays(&root, name, roles);
        for i in [0, 2] {
            let overlay = format!("drive-{}.qcow2", &SERIALS[i]["qengine-".len()..]);
            fs::write(dir.join(overlay), b"overlay").unwrap();
        }
        let d = dir.display().to_string();
        for layer in [None, Some(&d)] {
            let mut e = env(&[("EXTRA_DRIVES", &value)]);
            if let Some(d) = layer {
                e.insert("LAYER_DIR".into(), d.to_string());
            }
            let r = launch(&root, name, &[], &e);
            let argv = r.argv.unwrap_or_else(|| panic!("{name}: {}", r.stderr));
            let report = inspect(&root, name, &e);
            assert_eq!(argv[1..], strings(&report["launch"]["qemu_argv"])[1..], "{name}");

            let mut want: Vec<String> = Vec::new();
            for (i, path) in paths.iter().enumerate() {
                let file = match (i % 2 == 0, layer) {
                    (true, Some(d)) => format!(
                        "if=none,file={d}/drive-{}.qcow2,format=qcow2,discard=unmap,id=extra{i}",
                        &SERIALS[i]["qengine-".len()..]
                    ),
                    (true, None) => format!("if=none,file={path},format=raw,id=extra{i}"),
                    (false, _) => format!("if=none,file={path},format=raw,readonly=on,id=extra{i}"),
                };
                want.extend([
                    "-drive".into(),
                    file,
                    "-device".into(),
                    format!("virtio-blk-device,drive=extra{i},serial={}", SERIALS[i]),
                ]);
            }
            let at = argv.iter().position(|a| *a == want[1]).unwrap() - 1;
            assert_eq!(argv[at..at + want.len()], want, "{name}");
            assert_eq!(argv[at + want.len()], "-netdev", "{name}: right after the disks");
            let last = launch::drive_id(roles.last().unwrap());
            assert_eq!(argv[at - 1], format!("virtio-blk-device,drive={last}"), "{name}");
            let mut rest = argv.clone();
            rest.drain(at..at + want.len());
            if layer.is_none() {
                assert_eq!(rest, plain, "{name}");
            }

            let l = &report["launch"]["drives"];
            assert_eq!(l.as_array().unwrap().len(), 4);
            assert_eq!((&l[1]["read_only"], &l[1]["overlay"]), (&json!(true), &Value::Null));
            assert_eq!((&l[2]["path"], &l[2]["size"]), (&json!(paths[2]), &json!(3072)));
            assert_eq!(l[0]["overlay"].is_null(), layer.is_none());
        }
    }
}

#[test]
fn both_refuse_the_same_drives() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let (paths, _) = drives(&root, &["rw"]);
    let (good, s) = (&paths[0], SERIALS[0]);
    let odd = |name: &str| {
        let p = root.path().join(name);
        fs::write(&p, b"x").unwrap();
        format!("{s}:rw:{}", p.display())
    };
    let five: Vec<String> = SERIALS.iter().map(|s| format!("{s}:ro:{good}")).collect();
    let bad: Vec<String> = vec![
        good.clone(),
        format!("{s}:{good}"),
        format!("{s}:rx:{good}"),
        format!("{s}::{good}"),
        format!("{s}:rw:"),
        format!("{s}:rw:{}", &good[1..]),
        format!("qengine-0123456789AB:rw:{good}"),
        format!("qengine-0123456789a:rw:{good}"),
        format!("qengine-0123456789abc:rw:{good}"),
        format!("x,drive=rootfs:rw:{good}"),
        // Every one of these files exists, so it is the name that is refused.
        odd("a,readonly=off"),
        odd("a b"),
        odd("a*"),
        odd("a?"),
        odd("a[b"),
        odd("a\\b"),
        odd("a'b"),
        odd("a\"b"),
        odd("a\tb"),
        odd("a\nb"),
        format!("{s}:rw:{good} {s}:ro:{good}"),
        five.join(" "),
        // Between two, where a space would do.
        five[..2].join("\t"),
        format!("{s}:ro:{good}\n"),
    ];
    let refused = |value: &str, layer: Option<&str>, code: &str| {
        let mut e = env(&[("EXTRA_DRIVES", value)]);
        if let Some(d) = layer {
            e.insert("LAYER_DIR".into(), d.into());
        }
        let r = launch(&root, "a", &[], &e);
        assert_eq!((r.code, &r.argv), (Some(1), &None), "{value:?}");
        assert!(r.stderr.contains("ERROR: "), "{value:?}: {}", r.stderr);
        let report = inspect(&root, "a", &e);
        assert_eq!(codes(&report["launch"]["problems"]), [code], "{value:?}");
        assert_eq!(report["launchable_here"], false, "{value:?}");
    };
    for value in &bad {
        refused(value, None, "invalid_drives");
    }
    refused(
        &format!("{s}:rw:{}", root.path().join("gone.img").display()),
        None,
        "drive_missing",
    );
    refused(&format!("{s}:ro:{}", root.path().display()), None, "drive_missing");
    // A layer that has no overlay for a drive that is to be written.
    let layer = overlays(&root, "a", &["rootfs", "data"]).display().to_string();
    refused(&format!("{s}:rw:{good}"), Some(&layer), "overlay_missing");
    // Four is allowed, and more than one space between them.
    let four = [
        &five[..3],
        &[odd("\u{e9}t\u{e9}\u{a0}$x;(1)&.img").replacen(s, SERIALS[3], 1)],
    ]
    .concat();
    let e = env(&[("EXTRA_DRIVES", &format!(" {} ", four.join("  ")))]);
    let argv = launch(&root, "a", &[], &e).argv.unwrap();
    assert_eq!(argv[1..], strings(&inspect(&root, "a", &e)["launch"]["qemu_argv"])[1..]);
}

/// An overlay that is not there stops the launcher. Inspection names it, and
/// still plans the launch, which a restore compares before it copies them.
#[test]
fn a_missing_overlay_is_named() {
    let root = Root::new();
    root.add_fixture("drummodule-sd", "d");
    let dir = overlays(&root, "d", &["rootfs", "data", "sd"]);
    let e = env(&[("LAYER_DIR", dir.to_str().unwrap())]);
    let whole = strings(&inspect(&root, "d", &e)["launch"]["qemu_argv"]);
    for role in ["rootfs", "data", "sd"] {
        let file = dir.join(format!("{role}.qcow2"));
        for what in ["absent", "empty", "directory"] {
            fs::remove_file(&file).unwrap();
            match what {
                "empty" => fs::write(&file, b"").unwrap(),
                "directory" => fs::create_dir(&file).unwrap(),
                _ => {}
            }
            let r = launch(&root, "d", &[], &e);
            assert_eq!((r.code, &r.argv), (Some(1), &None), "{role} {what}");
            assert!(r.stderr.contains(file.to_str().unwrap()), "{role} {what}: {}", r.stderr);
            let report = inspect(&root, "d", &e);
            assert_eq!(
                codes(&report["launch"]["problems"]),
                ["overlay_missing"],
                "{role} {what}"
            );
            assert_eq!(report["launchable_here"], false);
            assert_eq!(report["state"], "ready", "the instance itself is whole");
            assert_eq!(strings(&report["launch"]["qemu_argv"]), whole, "{role} {what}");
            if what == "directory" {
                fs::remove_dir(&file).unwrap();
            }
            fs::write(&file, b"overlay").unwrap();
        }
    }
    // With any other problem the plan stays empty, as ever.
    fs::remove_file(dir.join("sd.qcow2")).unwrap();
    let mut both = e.clone();
    both.insert("HOSTFWD".into(), "nonsense".into());
    let l = &inspect(&root, "d", &both)["launch"];
    assert_eq!(codes(&l["problems"]), ["invalid_hostfwd", "overlay_missing"]);
    assert_eq!(l["qemu_argv"], json!([]));
}

/// instance.env is sourced over the environment, so what it says of these keys
/// has to be what inspection says of them, as for SNAPSHOT.
#[test]
fn the_new_keys_in_instance_env_are_seen() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let dir = overlays(&root, "a", &["rootfs", "data"]).display().to_string();
    let other = root.path().join("other").display().to_string();
    let original = fs::read_to_string(root.instance_dir("a").join("instance.env")).unwrap();
    let agree = |text: &str, e: &[(&str, &str)]| -> Value {
        edit_env(&root, "a", |_| format!("{original}{text}"));
        let e = env(e);
        let argv = launch(&root, "a", &[], &e).argv.unwrap();
        let report = inspect(&root, "a", &e);
        assert_eq!(argv[1..], strings(&report["launch"]["qemu_argv"])[1..], "{text}");
        report
    };
    // Plain, it never leaves run_instance.sh's shell.
    let r = agree(&format!("LAYER_DIR={dir}\nLOADVM=x\nSTART_PAUSED=1\n"), &[]);
    let l = &r["launch"];
    assert_eq!(
        (&l["layer_dir"], &l["loadvm"], &l["paused"]),
        (&Value::Null, &Value::Null, &json!(false))
    );
    for key in ["LAYER_DIR", "LOADVM", "START_PAUSED"] {
        let ignored = json!({ "key": key, "reason": "not_exported" });
        assert!(l["ignored"].as_array().unwrap().contains(&ignored), "{key}");
        let kind = r["config"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["key"] == key)
            .unwrap();
        assert_eq!(kind["kind"], "session");
    }
    // Exported, or named by the caller as well, it does.
    let r = agree(
        &format!("export LAYER_DIR={dir}\nexport LOADVM=x\nexport START_PAUSED=1\n"),
        &[],
    );
    assert_eq!(r["launch"]["layer_dir"], json!(dir));
    let r = agree(&format!("LAYER_DIR={dir}\n"), &[("LAYER_DIR", &other)]);
    assert_eq!(r["launch"]["layer_dir"], json!(dir));
    assert!(codes(&r["launch"]["warnings"]).contains(&"environment_shadowed".to_string()));

    // A session that sets one refuses an instance that does too.
    let file = EnvFile::parse(&format!("{original}LAYER_DIR={dir}\n")).unwrap();
    let mut req = request(&root);
    req.session_env.insert("LAYER_DIR".into(), dir);
    let plan = launch::resolve(&file, &req, &host(&root));
    assert!(plan.problems.iter().any(|p| p.code == "session_key_in_instance"));
}

fn request(root: &Root) -> LaunchRequest {
    LaunchRequest {
        repo_root: root.path(),
        ..Default::default()
    }
}

/// This host as the launcher sees it in a scratch root.
fn host(root: &Root) -> FixedHost {
    let real = RealHost::new(false);
    let qemu = root.path().join("bin/qemu-system-aarch64");
    let help = |args: &[&str]| {
        let out = Command::new(&qemu).args(args).output().unwrap();
        (args.join(" "), String::from_utf8(out.stdout).unwrap())
    };
    FixedHost {
        os: real.os().into(),
        machine: real.machine().into(),
        qemu_help: Some(HashMap::from([
            help(&["-device", "help"]),
            help(&["-display", "help"]),
            help(&["-accel", "help"]),
            help(&["-device", "hda-output,help"]),
        ])),
        kvm: real.kvm_accessible(),
        executables: HashMap::from([
            ("qemu-system-aarch64".to_string(), qemu),
            ("dumpe2fs".to_string(), root.path().join("bin/dumpe2fs")),
        ]),
    }
}

fn inspect_with(root: &Root, name: &str, ports: Ports, env: &Env) -> InstanceReport {
    let req = LaunchRequest {
        caller_env: env.clone(),
        ports,
        ..request(root)
    };
    let repo = Repo { root: root.path() };
    let registry = Registry::load(Some(&repo.root)).unwrap();
    instance::inspect(&repo, &registry, name, &req, &host(root)).unwrap()
}

#[test]
fn port_flags_win_over_instance_env() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "modern");
    root.add_fixture("legacy-engine-armhf", "legacy");
    let ports = Ports {
        ssh: Some(3001),
        vnc_display: Some(0),
        engine_vnc: None,
    };
    let e = env(&[("SSH_PORT", "4000")]);
    let r = launch(&root, "modern", &["--ssh-port", "3001", "--vnc-display", "0"], &e);
    let argv = r.argv.unwrap();
    assert!(r.stdout.contains("ssh -p 3001 "), "{}", r.stdout);
    assert!(r.stdout.contains("localhost:5900 (display :0)"), "{}", r.stdout);
    assert!(argv.contains(&"user,id=net0,hostfwd=tcp::3001-:22".to_string()));
    let plan = inspect_with(&root, "modern", ports, &e).launch;
    assert_eq!(argv[1..], plan.qemu_argv[1..]);
    assert_eq!(plan.inputs["SSH_PORT"].source, Source::Override);
    let port_of = |plan: &LaunchPlan, kind: &str| plan.listeners.iter().find(|l| l.kind == kind).unwrap().port;
    assert_eq!(port_of(&plan, "ssh"), Some(3001));
    assert_eq!(port_of(&plan, "qemu_vnc"), Some(5900));
    let said: Vec<_> = plan
        .overrides
        .iter()
        .map(|o| (o.key.as_str(), o.value.as_str(), o.instance_value.as_deref()))
        .collect();
    assert_eq!(
        said,
        [("SSH_PORT", "3001", Some("2250")), ("VNC_DISPLAY", "0", Some("50"))]
    );
    // The value it replaced is no one's loss to warn about.
    assert!(!plan.warnings.iter().any(|w| w.code == "environment_shadowed"));

    // Engine's own VNC server, on the instance that has one. The card stays.
    let r = launch(&root, "legacy", &["--engine-vnc-port", "6100"], &env(&[]));
    let argv = r.argv.unwrap();
    assert!(r.stdout.contains("Engine VNC: localhost:6100"), "{}", r.stdout);
    let ports = Ports {
        engine_vnc: Some(6100),
        ..Default::default()
    };
    let plan = inspect_with(&root, "legacy", ports, &env(&[])).launch;
    assert_eq!(argv[1..], plan.qemu_argv[1..]);
    assert_eq!(port_of(&plan, "engine_vnc"), Some(6100));
    assert_eq!(port_of(&plan, "ssh"), Some(2242));
    assert_eq!(plan.audio.card.as_deref(), Some("virtio-sound"));
}

#[test]
fn port_flags_are_checked() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "modern");
    root.add_fixture("legacy-engine-armhf", "legacy");
    let refused = |name: &str, args: &[&str], e: &Env| {
        let r = launch(&root, name, args, e);
        assert_eq!((r.code, &r.argv), (Some(1), &None), "{args:?}");
        assert!(
            r.stderr.contains(&format!("ERROR: {}", args[0])),
            "{args:?}: {}",
            r.stderr
        );
    };
    for bad in [
        "", "0", "08", "65536", "99999", "123456", "-1", "+1", "1 ", "ssh", "1;id",
    ] {
        refused("legacy", &["--ssh-port", bad], &env(&[]));
        refused("legacy", &["--engine-vnc-port", bad], &env(&[]));
    }
    for bad in ["", "01", "59636", ":1"] {
        refused("legacy", &["--vnc-display", bad], &env(&[]));
    }
    let problem = |name: &str, ports: Ports, e: &Env| -> Vec<&'static str> {
        let plan = inspect_with(&root, name, ports, e).launch;
        assert!(plan.qemu_argv.is_empty());
        plan.problems.iter().map(|p| p.code).collect()
    };
    let none = Ports::default();
    let ssh = Ports { ssh: Some(0), ..none };
    assert_eq!(problem("legacy", ssh, &env(&[])), ["invalid_port"]);
    let engine_vnc = Ports {
        engine_vnc: Some(0),
        ..none
    };
    assert_eq!(problem("legacy", engine_vnc, &env(&[])), ["invalid_port"]);
    // Once, whether or not the mode serves VNC.
    let vnc_display = Ports {
        vnc_display: Some(59636),
        ..none
    };
    for mode in ["vnc", "none"] {
        edit_env(&root, "legacy", |t| {
            t.replace("DISPLAY_MODE=vnc", &format!("DISPLAY_MODE={mode}"))
        });
        assert_eq!(
            problem("legacy", vnc_display, &env(&[])),
            ["invalid_vnc_display"],
            "{mode}"
        );
        refused("legacy", &["--vnc-display", "59636"], &env(&[]));
    }
    assert!(
        launch(&root, "modern", &["--vnc-display", "59635"], &env(&[]))
            .argv
            .is_some(),
        "the highest one is port 65535"
    );

    // Only the instance's own key allows Engine's port, set to something and not
    // merely inherited from the caller.
    let engine_vnc = Ports {
        engine_vnc: Some(6100),
        ..none
    };
    let unset = ["engine_vnc_port_unset"];
    for e in [env(&[]), env(&[("ENGINE_VNC_PORT", "6001")])] {
        refused("modern", &["--engine-vnc-port", "6100"], &e);
        assert_eq!(problem("modern", engine_vnc, &e), unset);
    }
    edit_env(&root, "modern", |t| format!("{t}ENGINE_VNC_PORT=\n"));
    refused("modern", &["--engine-vnc-port", "6100"], &env(&[]));
    assert_eq!(problem("modern", engine_vnc, &env(&[])), unset);
}

/// A request that names no ports, as every caller made before there were any.
#[test]
fn default_ports_change_nothing() {
    let root = Root::new();
    for (name, _) in families(&root) {
        let argv = launch(&root, name, &[], &env(&[])).argv.unwrap();
        let report = inspect_with(&root, name, Default::default(), &env(&[]));
        assert!(report.launchable_here, "{name}: {:?}", report.launch.problems);
        let plan = report.launch;
        assert_eq!(argv[1..], plan.qemu_argv[1..], "{name}");
        assert!(plan.overrides.is_empty(), "{name}");
        assert_eq!(plan.inputs["SSH_PORT"].source, Source::Instance);
        assert!(plan.layer_dir.is_none() && plan.overlays.is_empty() && plan.loadvm.is_none() && !plan.paused);
    }
}

#[test]
fn writing_under_layers_is_warned_about() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    root.add_fixture("modern-arm64", "b");
    let warned = |name: &str, e: &[(&str, &str)]| {
        let r = launch(&root, name, &[], &env(e));
        assert!(r.argv.is_some(), "{}", r.stderr);
        assert!(!r.stdout.contains("WARNING"));
        r.stderr.matches("has layers or snapshots").count()
    };
    let build = root.path().join("build");
    assert_eq!(warned("a", &[]), 0);
    // Neither an emptied directory, its lock nor an unfinished entry depends on
    // the images, and another instance's layer is no concern of this one.
    fs::create_dir_all(build.join("layers/a/.new-0123456789")).unwrap();
    fs::write(build.join("layers/a/.lock"), b"").unwrap();
    fs::create_dir_all(build.join("snapshots/a/.gone-1")).unwrap();
    fs::create_dir_all(build.join("layers/b/work")).unwrap();
    assert_eq!(warned("a", &[]), 0);
    assert_eq!(warned("b", &[]), 1);

    fs::create_dir_all(build.join("snapshots/a/ready")).unwrap();
    assert_eq!(warned("a", &[]), 1, "a snapshot alone is enough");
    let dir = overlays(&root, "a", &["rootfs", "data"]).display().to_string();
    fs::create_dir_all(build.join("layers/a/second")).unwrap();
    assert_eq!(warned("a", &[]), 1, "said once however many there are");
    assert_eq!(warned("a", &[("SNAPSHOT", "0")]), 1);
    assert_eq!(warned("a", &[("SNAPSHOT", "1")]), 0);
    assert_eq!(warned("a", &[("LAYER_DIR", &dir)]), 0);
    // A plain key in instance.env does not reach QEMU, so the images are written.
    edit_env(&root, "a", |t| format!("{t}SNAPSHOT=1\nLAYER_DIR={dir}\n"));
    assert_eq!(warned("a", &[]), 1);
    edit_env(&root, "a", |t| t.replace("SNAPSHOT=1", "export SNAPSHOT=1"));
    assert_eq!(warned("a", &[]), 0);
}

fn lock(root: &Root, name: &str) -> fs::File {
    let f = fs::File::create(root.instance_dir(name).join(".run.lock")).unwrap();
    // SAFETY: flock on an open descriptor.
    assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
    f
}

/// A lock let go within 0.3 s is waited out, one that stays held refuses, and a
/// flock that cannot wait still locks.
#[test]
fn the_instance_lock_is_waited_for_briefly() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    let bin = root.path().join("bin");
    let script = |name: &str, text: &str| {
        fs::write(bin.join(name), text).unwrap();
        fs::set_permissions(bin.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    };
    let path = std::env::var_os("PATH");
    let which = |n: &str| qengine_core::host::which(n, path.as_ref());
    // A PATH with no flock command, as on macOS: what the scripts use, by link.
    let bare = root.path().join("bare");
    fs::create_dir(&bare).unwrap();
    for tool in [
        "awk", "basename", "bash", "cat", "dirname", "grep", "od", "python3", "sed", "tr", "uname",
    ] {
        if let Some(p) = which(tool) {
            std::os::unix::fs::symlink(p, bare.join(tool)).unwrap();
        }
    }
    for tool in ["qemu-system-aarch64", "dumpe2fs"] {
        std::os::unix::fs::symlink(bin.join(tool), bare.join(tool)).unwrap();
    }
    let python = env(&[("PATH", bare.to_str().unwrap())]);

    let refused = |e: &Env| {
        let held = lock(&root, "a");
        let r = launch(&root, "a", &[], e);
        assert_eq!((r.code, &r.argv), (Some(1), &None));
        assert_eq!(r.stderr, "ERROR: instance a is already running or being built.\n");
        drop(held);
        let r = launch(&root, "a", &[], e);
        assert!(r.argv.is_some(), "a free lock is taken: {}", r.stderr);
    };
    let waited = |e: &Env| {
        // A probe holds the lock for moments. On a loaded machine one try can
        // find it still held at 0.3 s, so any of a few counts.
        let ok = (0..5).any(|_| {
            let held = lock(&root, "a");
            let release = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(120));
                drop(held);
            });
            let r = launch(&root, "a", &[], e);
            release.join().unwrap();
            r.argv.is_some()
        });
        assert!(ok);
    };
    refused(&python);
    waited(&python);
    let Some(flock) = which("flock") else {
        eprintln!("no flock command here; only the Python fallback was tried");
        return;
    };
    refused(&env(&[]));
    waited(&env(&[]));
    // BusyBox's flock has -n and a usage error for -w. Whatever -w returns
    // without locking, a held lock still refuses.
    for code in [1, 0, 64] {
        script(
            "flock",
            &format!(
                "#!/bin/sh\n[ \"$1\" = -w ] && exit {code}\nexec {} \"$@\"\n",
                flock.display()
            ),
        );
        refused(&env(&[]));
    }
}

/// A plan for an instance.env's worth of settings, on a host described here.
fn plan(root: &Root, host: &FixedHost, settings: &[(&str, &str)]) -> LaunchPlan {
    let text: String = settings.iter().map(|(k, v)| format!("export {k}={v}\n")).collect();
    launch::resolve(&EnvFile::parse(&text).unwrap(), &request(root), host)
}

/// TCG refuses `-cpu host`, so ACCEL=tcg on an arm64 host takes the CPU a PC
/// gives the guest. The scripts are told of the host by a stand-in uname; only
/// /dev/kvm is this one's.
#[test]
fn the_cpu_follows_the_accelerator() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a64");
    add_as(&root, "legacy-engine-armhf", "a32", "mpc", "ACVA");
    let uname = root.path().join("bin/uname");
    let kvm = RealHost::new(false).kvm_accessible();
    let a32_host = if kvm { "host,aarch64=off" } else { "cortex-a15" };
    for (machine, a64_host, a32_host) in [("aarch64", "host", a32_host), ("x86_64", "max", a32_host)] {
        // Written by a child, so no other test's fork holds it open for writing.
        let script = format!("printf '#!/bin/sh\\ncase $1 in -s) echo Linux ;; *) echo {machine} ;; esac\\n' > \"$1\"");
        let made = Command::new("sh")
            .args(["-c", &format!("{script} && chmod 755 \"$1\""), "sh"])
            .arg(&uname)
            .status();
        assert!(made.unwrap().success());
        let on = FixedHost {
            os: "Linux".into(),
            machine: machine.into(),
            ..host(&root)
        };
        for (accel, cpu, a64, a32) in [
            (None, None, a64_host, a32_host),
            (Some("tcg"), None, "max", "cortex-a15"),
            (Some("tcg,thread=multi"), None, "max", "cortex-a15"),
            (Some("tcg"), Some("cortex-a72"), "cortex-a72", "cortex-a72"),
            (Some("kvm"), None, a64_host, a32_host),
            (Some("kvm,dirty-ring-size=1024"), None, a64_host, a32_host),
            (Some("kvm"), Some("cortex-a72"), "cortex-a72", "cortex-a72"),
        ] {
            let settings: Env = [("ACCEL", accel), ("CPU", cpu)]
                .iter()
                .filter_map(|(k, v)| v.map(|v| (k.to_string(), v.to_string())))
                .collect();
            for (name, want) in [("a64", a64), ("a32", a32)] {
                let case = format!("{name} on {machine} with {settings:?}");
                let r = launch(&root, name, &[], &settings);
                let argv = r.argv.unwrap_or_else(|| panic!("{case}: {}", r.stderr));
                let of = |argv: &[String], o: &str| argv[argv.iter().position(|a| a == o).unwrap() + 1].clone();
                assert_eq!(of(&argv, "-cpu"), want, "{case}");
                let text = fs::read_to_string(root.instance_dir(name).join("instance.env")).unwrap();
                let req = LaunchRequest {
                    caller_env: settings.clone(),
                    ..request(&root)
                };
                let plan = launch::resolve(&EnvFile::parse(&text).unwrap(), &req, &on);
                assert_eq!(plan.qemu_argv[1..], argv[1..], "{case}");
                if let Some(a) = accel {
                    assert_eq!(of(&argv, "-accel"), a, "{case}");
                }
            }
        }
    }
}

fn found(notes: &[launch::Note]) -> Vec<&'static str> {
    notes.iter().map(|n| n.code).collect()
}

/// An arm64 host is no promise of KVM: a container has no /dev/kvm, and a QEMU can
/// be built without it. The guest runs under TCG then, and both say so. /dev/kvm is
/// this machine's for the scripts, so there it is QEMU that lacks KVM.
#[test]
fn an_arm64_host_without_kvm_runs_tcg() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a64");
    add_as(&root, "legacy-engine-armhf", "a32", "mpc", "ACVA");
    let uname = root.path().join("bin/uname");
    for (machine, said) in [("aarch64", true), ("x86_64", false)] {
        let script = format!("printf '#!/bin/sh\\ncase $1 in -s) echo Linux ;; *) echo {machine} ;; esac\\n' > \"$1\"");
        let made = Command::new("sh")
            .args(["-c", &format!("{script} && chmod 755 \"$1\""), "sh"])
            .arg(&uname)
            .status();
        assert!(made.unwrap().success());
        let mut on = FixedHost {
            os: "Linux".into(),
            machine: machine.into(),
            kvm: true,
            ..host(&root)
        };
        let no_kvm = "Accelerators supported in QEMU binary:\ntcg\n";
        on.qemu_help
            .as_mut()
            .unwrap()
            .insert("-accel help".into(), no_kvm.into());
        for (name, cpu) in [("a64", "max"), ("a32", "cortex-a15")] {
            for accel in [None, Some("tcg")] {
                let mut settings = env(&[("FAKE_QEMU_CAPS", "gl sound timer")]);
                settings.extend(accel.map(|a| ("ACCEL".to_string(), a.to_string())));
                let case = format!("{name} on {machine} with {settings:?}");
                let r = launch(&root, name, &[], &settings);
                let argv = r.argv.unwrap_or_else(|| panic!("{case}: {}", r.stderr));
                let of = |o: &str| argv[argv.iter().position(|a| a == o).unwrap() + 1].as_str();
                assert_eq!((of("-accel"), of("-cpu")), ("tcg", cpu), "{case}");
                let said = said && accel.is_none();
                assert_eq!(r.stderr.contains("KVM is not available"), said, "{case}: {}", r.stderr);

                let text = fs::read_to_string(root.instance_dir(name).join("instance.env")).unwrap();
                let req = LaunchRequest {
                    caller_env: settings,
                    ..request(&root)
                };
                let file = EnvFile::parse(&text).unwrap();
                let plan = launch::resolve(&file, &req, &on);
                assert_eq!(plan.qemu_argv[1..], argv[1..], "{case}");
                assert_eq!(
                    plan.warnings.iter().any(|n| n.code == "kvm_unavailable"),
                    said,
                    "{case}"
                );

                // The same for a user /dev/kvm is closed to.
                let mut closed = on.clone();
                closed.kvm = false;
                closed
                    .qemu_help
                    .as_mut()
                    .unwrap()
                    .insert("-accel help".into(), "tcg\nkvm\n".into());
                assert_eq!(
                    launch::resolve(&file, &req, &closed).qemu_argv,
                    plan.qemu_argv,
                    "{case}"
                );
            }
        }
    }
}

#[test]
fn snapshot_support_follows_the_launch() {
    use Support::{Supported, Unsupported, Untested};
    let root = Root::new();
    let build = root.path().join("build");
    let hda = build.join("vmlinuz-generic-armhf").display().to_string();
    let no_hda = build.join("vmlinuz-debian-armhf").display().to_string();
    let here = host(&root);
    let on = |os: &str, machine: &str, kvm: bool| FixedHost {
        os: os.into(),
        machine: machine.into(),
        kvm,
        ..here.clone()
    };
    let tcg = on("Linux", "x86_64", false);
    let mac = on("Darwin", "arm64", false);
    let pi = on("Linux", "aarch64", true);

    type Row<'a> = (
        &'a FixedHost,
        &'a [(&'a str, &'a str)],
        Option<&'a str>,
        Support,
        &'a [&'a str],
        &'a [&'a str],
    );
    let vnc = ("DISPLAY_MODE", "vnc");
    let gl = ("DISPLAY_MODE", "egl-vnc");
    let arm64 = ("ARCH", "arm64");
    let armhf = ("ARCH", "armhf");
    let same = &["same_host"][..];
    let gen2 = &["mpc_under_load", "same_host"][..];
    let gen1 = &["mpc_under_load", "mpc_gen1_restores", "same_host"][..];
    let rows: &[Row] = &[
        // TCG, the families this has been tried on.
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "engine")],
            Some("JP24"),
            Supported,
            &[],
            same,
        ),
        (&tcg, &[vnc, arm64, ("DEVICE", "engine")], None, Supported, &[], same),
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "mpc")],
            Some("ADA2S"),
            Untested,
            &["product_untested"],
            gen2,
        ),
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "mpc")],
            Some("ACVG"),
            Supported,
            &[],
            gen2,
        ),
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "mpc-sample")],
            Some("AC50"),
            Supported,
            &[],
            same,
        ),
        (
            &tcg,
            &[vnc, armhf, ("DEVICE", "mpc"), ("KERNEL_IMG", &hda)],
            Some("ACVA"),
            Supported,
            &[],
            gen1,
        ),
        (
            &tcg,
            &[vnc, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            Some("JC11S"),
            Supported,
            &[],
            same,
        ),
        // ...and the others.
        (
            &tcg,
            &[vnc, armhf, ("DEVICE", "drummodule")],
            Some("LDMD"),
            Untested,
            &["family_untested"],
            same,
        ),
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "headrush")],
            Some("HV03"),
            Untested,
            &["family_untested"],
            same,
        ),
        // The options of an accelerator are not its name.
        (
            &mac,
            &[vnc, arm64, ("DEVICE", "engine"), ("ACCEL", "tcg,thread=multi")],
            Some("RMZ2"),
            Supported,
            &[],
            same,
        ),
        // virgl, and the same launch without it.
        (
            &tcg,
            &[gl, arm64, ("DEVICE", "engine")],
            Some("JP24"),
            Unsupported,
            &["virgl"],
            same,
        ),
        (
            &tcg,
            &[gl, arm64, ("DEVICE", "engine"), ("VIRGL", "off")],
            Some("JP24"),
            Supported,
            &[],
            same,
        ),
        // virtio-sound: Legacy Engine whatever its kernel, and armhf without hda.
        (
            &tcg,
            &[
                vnc,
                armhf,
                ("DEVICE", "engine"),
                ("KERNEL_IMG", &hda),
                ("ENGINE_VNC_PORT", "6042"),
            ],
            Some("JP07"),
            Unsupported,
            &["virtio_sound"],
            same,
        ),
        (
            &tcg,
            &[vnc, armhf, ("DEVICE", "mpc"), ("KERNEL_IMG", &no_hda)],
            Some("ACVA"),
            Unsupported,
            &["virtio_sound"],
            gen1,
        ),
        (
            &tcg,
            &[
                vnc,
                armhf,
                ("DEVICE", "mpc"),
                ("KERNEL_IMG", &no_hda),
                ("QEMU_AUDIO", "off"),
            ],
            Some("ACVA"),
            Supported,
            &[],
            gen1,
        ),
        // KVM, by product and architecture.
        (
            &pi,
            &[vnc, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            Some("JC11S"),
            Supported,
            &[],
            same,
        ),
        (
            &pi,
            &[vnc, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            Some("JP11"),
            Untested,
            &["product_untested_kvm"],
            same,
        ),
        (
            &pi,
            &[vnc, armhf, ("DEVICE", "mpc"), ("KERNEL_IMG", &hda)],
            Some("ACVA"),
            Supported,
            &[],
            gen1,
        ),
        (
            &pi,
            &[vnc, armhf, ("DEVICE", "mpc"), ("KERNEL_IMG", &hda)],
            Some("ACV8"),
            Untested,
            &["product_untested_kvm"],
            gen1,
        ),
        (
            &pi,
            &[vnc, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            None,
            Untested,
            &["product_untested_kvm"],
            same,
        ),
        (
            &pi,
            &[vnc, arm64, ("DEVICE", "engine")],
            Some("JP24"),
            Untested,
            &["product_untested_kvm"],
            same,
        ),
        // What cannot be saved cannot under KVM either.
        (
            &pi,
            &[gl, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            Some("JC11S"),
            Unsupported,
            &["virgl"],
            same,
        ),
        // HVF, by product. Its 32-bit guests run under TCG.
        (
            &mac,
            &[vnc, arm64, ("DEVICE", "engine")],
            Some("JP24"),
            Supported,
            &[],
            same,
        ),
        (
            &mac,
            &[vnc, arm64, ("DEVICE", "mpc")],
            Some("ACVG"),
            Supported,
            &[],
            gen2,
        ),
        (
            &mac,
            &[vnc, arm64, ("DEVICE", "engine")],
            Some("JP22"),
            Untested,
            &["product_untested_hvf"],
            same,
        ),
        (
            &mac,
            &[vnc, arm64, ("DEVICE", "mpc-sample")],
            None,
            Untested,
            &["product_untested_hvf"],
            same,
        ),
        (
            &mac,
            &[vnc, armhf, ("DEVICE", "engine"), ("KERNEL_IMG", &hda)],
            Some("JC11S"),
            Supported,
            &[],
            same,
        ),
        // An accelerator nobody has named, and every reason at once.
        (
            &tcg,
            &[vnc, arm64, ("DEVICE", "engine"), ("ACCEL", "xen")],
            Some("JP24"),
            Untested,
            &["accel_untested"],
            same,
        ),
        (
            &mac,
            &[gl, arm64, ("DEVICE", "engine")],
            Some("JP22"),
            Unsupported,
            &["virgl", "product_untested_hvf"],
            same,
        ),
    ];
    for (i, (host, settings, product, want, reasons, notes)) in rows.iter().enumerate() {
        let got = snapshot_support(&plan(&root, host, settings), *product);
        let at = format!("row {i}: {settings:?} {product:?}");
        assert_eq!(got.layers, Supported, "{at}");
        assert_eq!(got.snapshots, *want, "{at}: {:?}", got.reasons);
        assert_eq!(found(&got.reasons), *reasons, "{at}");
        assert_eq!(found(&got.notes), *notes, "{at}");
    }
    // The refusal says what to start with instead.
    let virgl = snapshot_support(&plan(&root, &tcg, &[gl, arm64]), None);
    assert!(virgl.reasons[0].message.contains("--display vnc") && virgl.reasons[0].message.contains("--no-gl"));
}

#[test]
fn inspect_reports_snapshot_support() {
    let root = Root::new();
    root.add_fixture("modern-arm64", "a");
    // TCG whatever this host has, so the answer is the same everywhere.
    let e = env(&[("ACCEL", "tcg"), ("CPU", "max")]);
    let support = |args: &[&str]| {
        let mut all = vec!["inspect", "a"];
        all.extend(args);
        root.qengine_json(&all, &e).1["result"]["snapshot_support"].clone()
    };
    let gl = support(&[]);
    assert_eq!(
        (&gl["layers"], &gl["snapshots"]),
        (&json!("supported"), &json!("unsupported"))
    );
    assert_eq!(codes(&gl["reasons"]), ["virgl"]);
    assert_eq!(codes(&gl["notes"]), ["same_host"]);
    let soft = support(&["--no-gl"]);
    assert_eq!(
        (&soft["snapshots"], &soft["reasons"]),
        (&json!("supported"), &json!([]))
    );

    let out = root.qengine(&["inspect", "a"], &e);
    let text = String::from_utf8(out.stdout).unwrap();
    for (label, value) in [("layers", "supported"), ("snapshots", "unsupported")] {
        assert!(text.lines().any(|l| l == format!("{label:<9} {value}")), "{text}");
    }
    assert!(text.contains(gl["reasons"][0]["message"].as_str().unwrap()), "{text}");
}
