//! Drives of the user's attached for one run: where their writes go, who may have
//! an image when, and what a layer or a snapshot makes of one that changed. The
//! real launchers run against the stand-in QEMU, which opens the images as QEMU
//! does. Nothing boots.

mod common;

use common::{S, locked};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};

fn setup() -> S {
    let s = S::new();
    s.instance("i");
    s
}

fn start(s: &S, args: &[&str]) -> (i32, Value) {
    s.q(&[&["start", "i", "--audio-backend", "none"], args].concat())
}

fn started(s: &S, args: &[&str]) -> Value {
    let (code, v) = start(s, args);
    assert_eq!(code, 0, "{v}");
    v["result"].clone()
}

fn refused(s: &S, args: &[&str], code: &str) -> Value {
    let (exit, v) = start(s, args);
    assert_ne!(exit, 0, "{args:?}: {v}");
    assert_eq!(v["error"]["code"], code, "{args:?}: {v}");
    v["error"].clone()
}

fn id(r: &Value) -> String {
    r["id"].as_str().unwrap().into()
}

fn stop(s: &S, r: &Value) {
    let (code, v) = s.q(&["stop", &id(r), "--force", "--timeout", "10"]);
    assert_eq!(code, 0, "{v}");
}

fn ok(s: &S, args: &[&str]) -> Value {
    let (code, v) = s.q(args);
    assert_eq!(code, 0, "{args:?}: {v}");
    v["result"].clone()
}

/// A raw image: a FAT32 filesystem's boot sector with this label and ID, over
/// 1 MiB, with something in it to compare afterwards.
fn image(s: &S, name: &str, label: &str, volume: u32) -> PathBuf {
    let mut b = vec![0u8; 1 << 20];
    b[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
    b[3..11].copy_from_slice(b"mkfs.fat");
    b[11..13].copy_from_slice(&512u16.to_le_bytes());
    b[13] = 1;
    b[14..16].copy_from_slice(&32u16.to_le_bytes());
    b[16] = 2;
    b[21] = 0xf8;
    b[32..36].copy_from_slice(&2048u32.to_le_bytes());
    b[36..40].copy_from_slice(&16u32.to_le_bytes());
    b[66] = 0x29;
    b[67..71].copy_from_slice(&volume.to_le_bytes());
    b[71..82].copy_from_slice(format!("{label:<11}").as_bytes());
    b[82..90].copy_from_slice(b"FAT32   ");
    b[510..512].copy_from_slice(&[0x55, 0xaa]);
    b[600_000..600_005].copy_from_slice(b"music");
    let p = s.root.path().join(name);
    fs::write(&p, b).unwrap();
    p
}

fn text(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn overlay(r: &Value) -> PathBuf {
    let serial = r["drives"][0]["serial"].as_str().unwrap();
    let dir = PathBuf::from(r["disks"]["directory"].as_str().unwrap());
    dir.join(format!("drive-{}.qcow2", serial.strip_prefix("qengine-").unwrap()))
}

#[test]
fn a_session_says_where_a_drives_writes_go() {
    let s = setup();
    let (one, two) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    let before = (fs::read(&one).unwrap(), fs::read(&two).unwrap());
    let args = ["--read-only-drive", text(&two), "--drive", text(&one)];
    for (more, writes, exclusive) in [
        (&[][..], "file", true),
        (&["--ephemeral"][..], "dropped", false),
        (&["--network", "isolated"][..], "file", true),
        (&["--layer", "a"][..], "layer", false),
    ] {
        let r = started(&s, &[&args[..], more].concat());
        let d = &r["drives"];
        assert_eq!(d.as_array().unwrap().len(), 2, "{more:?}");
        // Those the guest writes to come first.
        assert_eq!((&d[0]["path"], &d[1]["path"]), (&json!(one), &json!(two)));
        assert_eq!((&d[0]["writes"], &d[1]["writes"]), (&json!(writes), &json!("none")));
        assert_eq!((&d[0]["read_only"], &d[1]["read_only"]), (&json!(false), &json!(true)));
        let serial = d[0]["serial"].as_str().unwrap();
        assert!(serial.starts_with("qengine-") && serial.len() == 20, "{serial}");
        assert_eq!(d[0]["guest_path"], format!("/dev/disk/by-id/virtio-{serial}"));
        assert_eq!(d[0]["size_bytes"], 1 << 20);
        let f = &d[0]["filesystems"][0];
        assert_eq!(
            (&f["filesystem"], &f["label"]),
            (&json!("vfat"), &json!("MUSIC")),
            "{f}"
        );
        assert_eq!(f["uuid"], "0000-0001");
        // Built before drives were let through to the application.
        assert_eq!(r["drive_warnings"][0]["code"], "drive_not_offered", "{more:?}");

        // Held as the guest needs it: a reader fits beside readers.
        let f = fs::File::open(&one).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: flock on an open descriptor.
        let beside = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
        assert_eq!(beside, !exclusive, "{more:?}");
        drop(f);
        assert!(locked(&one) && locked(&two), "{more:?}");
        if writes == "layer" {
            assert!(overlay(&r).exists());
            assert_eq!(r["disks"]["files"][2]["source"], "drive", "{}", r["disks"]);
        }
        // Killing the supervisor's child is as good as a normal end for the lock.
        stop(&s, &r);
        assert!(!locked(&one) && !locked(&two), "{more:?}");
    }
    assert_eq!((fs::read(&one).unwrap(), fs::read(&two).unwrap()), before);

    // Another start without them, and one of an instance that offers drives.
    let r = started(&s, &["--ephemeral"]);
    assert_eq!((&r["drives"], &r["drive_warnings"]), (&json!([]), &json!([])));
    stop(&s, &r);
    let env = s.root.instance_dir("i").join("instance.env");
    let was = fs::read_to_string(&env).unwrap();
    fs::write(&env, format!("{was}DRIVES_OFFERED=1\n")).unwrap();
    let r = started(&s, &["--ephemeral", "--drive", text(&one)]);
    assert_eq!(r["drive_warnings"], json!([]));
    stop(&s, &r);
}

#[test]
fn an_image_has_one_writer_or_any_readers() {
    let s = setup();
    s.instance("j");
    let one = image(&s, "one.img", "MUSIC", 1);
    let hard = s.root.path().join("hard.img");

    let a = started(&s, &["--drive", text(&one)]);
    // To write or to read, whichever instance asks, and by another name made since.
    fs::hard_link(&one, &hard).unwrap();
    for path in [&one, &hard] {
        for how in [&["--read-only-drive"][..], &["--layer", "l", "--drive"]] {
            let args = [&["start", "j", "--audio-backend", "none"], how, &[text(path)]].concat();
            let (_, v) = s.q(&args);
            assert_eq!(v["error"]["code"], "drive_busy", "{args:?}: {v}");
            assert_eq!(v["error"]["details"]["sessions"], json!([id(&a)]), "{args:?}: {v}");
        }
    }
    fs::remove_file(&hard).unwrap();
    let (_, v) = s.q(&["start", "j", "--audio-backend", "none", "--drive", text(&one)]);
    assert_eq!(v["error"]["code"], "drive_busy", "{v}");
    // Nothing of those starts is left.
    let (_, v) = s.q(&["layer", "list"]);
    assert_eq!(v["result"]["layers"], json!([]));
    stop(&s, &a);

    let a = started(&s, &["--read-only-drive", text(&one)]);
    let j = |how: &[&str]| s.q(&[&["start", "j", "--audio-backend", "none"], how, &[text(&one)]].concat());
    let (_, v) = j(&["--drive"]);
    assert_eq!(v["error"]["code"], "drive_busy", "{v}");
    let (code, v) = j(&["--ephemeral", "--drive"]);
    assert_eq!(code, 0, "{v}");
    stop(&s, &v["result"]);
    let (code, v) = j(&["--layer", "l", "--drive"]);
    assert_eq!(code, 0, "{v}");
    stop(&s, &v["result"]);
    stop(&s, &a);
}

#[test]
fn what_is_no_drive_is_refused() {
    let s = setup();
    let one = image(&s, "one.img", "MUSIC", 1);
    let root = s.root.path();
    let odd = |name: &str| {
        let p = root.join(name);
        fs::copy(&one, &p).unwrap();
        p
    };
    for name in [
        "a,readonly=off.img",
        "a b.img",
        "a*.img",
        "a\"b.img",
        "a\nb.img",
        "a\\b.img",
    ] {
        refused(&s, &["--drive", text(&odd(name))], "drive_path");
    }
    let gone = root.join("gone.img");
    refused(&s, &["--drive", text(&gone)], "drive_missing");
    refused(&s, &["--drive", "/dev/null"], "drive_not_a_file");
    refused(&s, &["--drive", text(&root)], "drive_not_a_file");
    // An overlay is no raw image, whatever it is called.
    let q = root.join("q.img");
    fs::write(&q, [b"QFI\xfb\0\0\0\x03".as_slice(), &[0; 4096]].concat()).unwrap();
    refused(&s, &["--drive", text(&q)], "drive_format");
    // An instance's own disk, by its name, a link or another name of the file.
    let disk = s.root.instance_dir("i").join("data_disk.img");
    let (soft, hard) = (root.join("soft.img"), root.join("hard.img"));
    symlink(&disk, &soft).unwrap();
    fs::hard_link(&disk, &hard).unwrap();
    fs::write(&disk, vec![0; 4096]).unwrap();
    for (p, code) in [
        (&disk, "drive_is_instance_disk"),
        (&hard, "drive_is_instance_disk"),
        (&soft, "drive_link"),
    ] {
        for how in ["--drive", "--read-only-drive"] {
            refused(&s, &["--ephemeral", how, text(p)], code);
        }
    }
    // Two of one, and more than there are places for.
    let twice = ["--drive", text(&one), "--read-only-drive", text(&one)];
    refused(&s, &twice, "invalid_arguments");
    let five: Vec<String> = (0..5).map(|i| text(&odd(&format!("n{i}.img"))).to_string()).collect();
    let five: Vec<&str> = five.iter().flat_map(|p| ["--read-only-drive", p.as_str()]).collect();
    refused(&s, &five, "invalid_arguments");
    // Two filesystems the guest could not tell apart.
    let same = odd("same.img");
    refused(
        &s,
        &["--drive", text(&one), "--drive", text(&same)],
        "drive_id_conflict",
    );
    let (_, v) = s.q(&["session", "list"]);
    assert_eq!(v["result"]["sessions"], json!([]), "none of them became a session");
}

#[test]
fn a_layer_keeps_a_drives_changes() {
    let s = setup();
    let (one, two) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    let serial = r["drives"][0]["serial"].as_str().unwrap().to_string();
    let file = overlay(&r);
    let inode = fs::metadata(&file).unwrap().ino();
    let busy = s.q(&["layer", "drop-drive", "i", "a", &serial]).1;
    assert_eq!(busy["error"]["code"], "layer_busy", "{busy}");
    stop(&s, &r);

    // The image itself now has a layer over it, for any instance.
    s.instance("j");
    for (instance, more) in [("i", &["--write-base"][..]), ("j", &["--write-base"]), ("j", &[])] {
        let args = [
            &["start", instance, "--audio-backend", "none", "--drive", text(&one)],
            more,
        ]
        .concat();
        let (_, v) = s.q(&args);
        assert_eq!(v["error"]["code"], "dependents_exist", "{args:?}: {v}");
        assert_eq!(v["error"]["details"]["layers"], json!(["i/a"]), "{v}");
    }
    stop(&s, &started(&s, &["--ephemeral", "--drive", text(&one)]));
    stop(&s, &started(&s, &["--write-base", "--read-only-drive", text(&one)]));

    // Without it, beside another, and with it again: the same overlay.
    let r = started(&s, &["--layer", "a", "--drive", text(&two)]);
    let warned = r["drive_warnings"].as_array().unwrap();
    let w = warned.iter().find(|w| w["code"] == "layer_drives_unplugged").unwrap();
    assert_eq!(w["paths"], json!([one]));
    stop(&s, &r);
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    assert_eq!(fs::metadata(overlay(&r)).unwrap().ino(), inode);
    stop(&s, &r);
    let e = refused(&s, &["--layer", "a", "--read-only-drive", text(&one)], "drive_in_layer");
    assert_eq!(e["details"]["layer"], "a");
    // Under another name it would get a second, empty overlay.
    let moved = s.root.path().join("moved.img");
    fs::rename(&one, &moved).unwrap();
    refused(&s, &["--layer", "a", "--drive", text(&moved)], "drive_in_layer");
    let l = ok(&s, &["layer", "inspect", "i", "a"]);
    assert_eq!(l["drives"].as_array().unwrap().len(), 2);
    assert_eq!(l["drive_problems"][0]["code"], "drive_missing", "{l}");
    assert_eq!(l["problems"], json!([]), "it starts without them");
    fs::rename(&moved, &one).unwrap();

    // Changed by someone else: the overlay is worth nothing over it.
    let mut b = fs::read(&one).unwrap();
    b[600_000] = b'M';
    fs::write(&one, &b).unwrap();
    let e = refused(&s, &["--layer", "a", "--drive", text(&one)], "drive_changed");
    assert_eq!(e["details"]["path"], json!(one), "{e}");
    let v = ok(&s, &["layer", "drop-drive", "i", "a", &serial]);
    assert_eq!((&v["serial"], &v["path"]), (&json!(serial), &json!(one)));
    assert!(!file.exists());
    let (_, v) = s.q(&["layer", "drop-drive", "i", "a", &serial]);
    assert_eq!(v["error"]["code"], "drive_not_found", "{v}");
    let (_, v) = s.q(&["layer", "drop-drive", "i", "a", "../../data"]);
    assert_eq!(v["error"]["code"], "invalid_arguments", "{v}");
    stop(&s, &started(&s, &["--write-base", "--drive", text(&one)]));
    stop(&s, &started(&s, &["--layer", "a", "--drive", text(&one)]));
    assert_eq!(fs::read(&one).unwrap(), b, "no guest wrote to it");
}

#[test]
fn a_snapshot_brings_its_drives() {
    let s = setup();
    let (one, two) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    let r = started(
        &s,
        &["--layer", "a", "--drive", text(&one), "--read-only-drive", text(&two)],
    );
    let v = ok(&s, &["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(v["drives"].as_array().unwrap().len(), 2, "{v}");
    stop(&s, &r);
    let entry = PathBuf::from(v["directory"].as_str().unwrap());
    let meta: Value = serde_json::from_slice(&fs::read(entry.join("snapshot.json")).unwrap()).unwrap();
    // Not for a qengine that would start it without them.
    assert_eq!(meta["schema_version"], 3);
    let roles: Vec<&str> = (meta["disks"].as_array().unwrap().iter())
        .map(|d| d["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles.len(), 3, "rootfs, data and the drive that is written: {roles:?}");
    assert!(!entry.join("two.img").exists());

    ok(&s, &["layer", "remove", "i", "a"]);
    let (_, v) = start(&s, &["--write-base", "--drive", text(&one)]);
    assert_eq!(v["error"]["details"]["snapshots"], json!(["i/snap"]), "{v}");

    let (_, v) = start(&s, &["--from", "snap", "--drive", text(&one)]);
    assert_eq!(v["error"]["code"], "invalid_arguments", "{v}");
    let usable = |s: &S| ok(s, &["snapshot", "inspect", "i", "snap"]);
    assert_eq!(usable(&s)["usable"], true, "{}", usable(&s));

    for (more, writes) in [(&[][..], "copy"), (&["--layer", "b"][..], "layer")] {
        let r = started(&s, &[&["--from", "snap"][..], more].concat());
        let d = &r["drives"];
        assert_eq!((&d[0]["path"], &d[1]["path"]), (&json!(one), &json!(two)));
        assert_eq!((&d[0]["writes"], &d[1]["writes"]), (&json!(writes), &json!("none")));
        let copy = overlay(&r);
        assert!(copy.exists());
        assert!(locked(&one) && locked(&two));
        stop(&s, &r);
        assert_eq!(copy.exists(), writes == "layer");
    }
    // The layer made from it goes on with the drive, and a snapshot of a restored
    // session has them too.
    let r = started(
        &s,
        &["--layer", "b", "--drive", text(&one), "--read-only-drive", text(&two)],
    );
    let v = ok(&s, &["snapshot", "create", &id(&r), "second"]);
    assert_eq!(v["drives"].as_array().unwrap().len(), 2);
    stop(&s, &r);

    // Missing, then another file under the name, then as it was.
    let away = s.root.path().join("away");
    for (path, what) in [(&one, "the written one"), (&two, "the read-only one")] {
        fs::rename(path, &away).unwrap();
        refused(&s, &["--from", "snap"], "drive_missing");
        let v = usable(&s);
        assert_eq!(v["usable"], false, "{what}: {v}");
        let codes: Vec<&Value> = v["problems"].as_array().unwrap().iter().map(|p| &p["code"]).collect();
        assert_eq!(codes, [&json!("drive_missing")], "{what}: {v}");
        fs::copy(&away, path).unwrap();
        refused(&s, &["--from", "snap"], "drive_changed");
        assert_eq!(usable(&s)["usable"], false, "{what}");
        fs::rename(&away, path).unwrap();
        assert_eq!(usable(&s)["usable"], true, "{what}");
    }
}

/// flock keeps other sessions off an image, and nobody who mounts it.
#[test]
fn an_image_changed_under_a_session_is_not_snapshotted() {
    let s = setup();
    let one = image(&s, "one.img", "MUSIC", 1);
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    let mut b = fs::read(&one).unwrap();
    b[0] = 0;
    fs::write(&one, b).unwrap();
    let (_, v) = s.q(&["snapshot", "create", &id(&r), "snap"]);
    assert_eq!(v["error"]["code"], "drive_changed", "{v}");
    let v = ok(&s, &["session", "inspect", &id(&r)]);
    assert_eq!(v["observed"]["effective_state"], "running");
    stop(&s, &r);
}

/// QEMU opens the images by name, after everything was checked. The supervisor
/// looks at what it opened before the guest runs.
#[test]
fn a_qemu_with_another_image_does_not_run() {
    let s = setup();
    let (one, other) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    for (value, more) in [
        (text(&other), &[][..]),
        ("forget", &[][..]),
        (text(&other), &["--layer", "a"][..]),
        // There already, from the start before.
        (text(&other), &["--layer", "a"][..]),
    ] {
        let env = s.with(&[("FAKE_QEMU_DRIVES", value)]);
        let args = [&["start", "i", "--audio-backend", "none", "--drive", text(&one)], more].concat();
        let (code, v) = s.q_env(&args, &env);
        assert_ne!(code, 0, "{v}");
        let sid = v["id"].as_str().unwrap();
        let r = ok(&s, &["session", "inspect", sid]);
        assert_eq!(r["failure"]["code"], "drive_swapped", "{value} {more:?}: {r}");
        assert_eq!(r["observed"]["effective_state"], "failed", "{value} {more:?}");
        assert!(!locked(&one));
        if !more.is_empty() {
            let l = ok(&s, &["layer", "inspect", "i", "a"]);
            assert!(l["drives"].as_array().is_none_or(|d| d.is_empty()), "{l}");
        }
    }
}

/// Else an image nobody wrote to would have a dependent.
#[test]
fn a_start_that_fails_leaves_no_drive_on_the_layer() {
    let s = setup();
    let (one, two) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    let r = started(&s, &["--layer", "a", "--drive", text(&two)]);
    let dir = PathBuf::from(r["disks"]["directory"].as_str().unwrap());
    let file = overlay(&r);
    stop(&s, &r);
    let serial = r["drives"][0]["serial"].as_str().unwrap();
    ok(&s, &["layer", "drop-drive", "i", "a", serial]);
    let before = fs::read(dir.join("layer.json")).unwrap();
    // The second overlay cannot be made.
    fs::create_dir(&file).unwrap();
    let (code, v) = start(&s, &["--layer", "a", "--drive", text(&one), "--drive", text(&two)]);
    assert_ne!(code, 0, "{v}");
    let now: Value = serde_json::from_slice(&fs::read(dir.join("layer.json")).unwrap()).unwrap();
    let before: Value = serde_json::from_slice(&before).unwrap();
    assert_eq!((&now["drives"], &now["disks"]), (&before["drives"], &before["disks"]));
    let left = fs::read_dir(&dir).unwrap().filter(|e| {
        let e = e.as_ref().unwrap();
        e.file_name().to_string_lossy().starts_with("drive-") && e.path().is_file()
    });
    assert_eq!(left.count(), 0);
    assert!(!locked(&one));

    // Nor when it is QEMU that fails, which the supervisor cleans up after.
    fs::remove_dir(&file).unwrap();
    let args = [
        "start",
        "i",
        "--audio-backend",
        "none",
        "--layer",
        "a",
        "--drive",
        text(&one),
    ];
    let (code, v) = s.q_env(&args, &s.with(&[("FAKE_QEMU_FAIL", "1")]));
    assert_ne!(code, 0, "{v}");
    let l = ok(&s, &["layer", "inspect", "i", "a"]);
    assert!(l["drives"].as_array().is_none_or(|d| d.is_empty()), "{l}");
    stop(&s, &started(&s, &["--write-base", "--drive", text(&one)]));

    // A link where the overlay goes is replaced, and what it leads to is not
    // written.
    symlink(&one, &file).unwrap();
    let was = fs::read(&one).unwrap();
    let r = started(&s, &["--layer", "a", "--drive", text(&two)]);
    assert!(fs::symlink_metadata(&file).unwrap().is_file());
    assert_eq!(fs::read(&one).unwrap(), was);
    // One whose guest ran keeps it.
    stop(&s, &r);
    assert_eq!(ok(&s, &["layer", "inspect", "i", "a"])["drives"][0]["path"], json!(two));
}

/// An image is what a layer lies on under any name, for as long as nothing else
/// is, and when the layer cannot be asked.
#[test]
fn a_moved_or_hidden_dependent_still_counts() {
    let s = setup();
    s.instance("j");
    let (one, two) = (image(&s, "one.img", "MUSIC", 1), image(&s, "two.img", "OTHER", 2));
    stop(&s, &started(&s, &["--layer", "a", "--drive", text(&one)]));
    let direct = |p: &Path| s.q(&["start", "j", "--audio-backend", "none", "--drive", text(p)]).1;
    let taken = |p: &Path, why: &str| {
        let v = direct(p);
        assert_eq!(v["error"]["code"], "dependents_exist", "{why}: {v}");
        assert_eq!(v["error"]["details"]["layers"], json!(["i/a"]), "{why}: {v}");
    };
    let free = |p: &Path| {
        let v = direct(p);
        assert_eq!(v["status"], "ok", "{v}");
        stop(&s, &v["result"]);
    };
    // With its dates, as `cp -p` makes one.
    let copy = s.root.path().join("copy.img");
    let copied = |from: &Path, to: &Path| {
        fs::copy(from, to).unwrap();
        let when = fs::metadata(from).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(to)
            .unwrap()
            .set_modified(when)
            .unwrap();
    };
    copied(&one, &copy);
    free(&copy);
    let old = s.root.path().join("old.img");
    fs::rename(&one, &old).unwrap();
    taken(&old, "nothing has its name");
    fs::copy(&two, &one).unwrap();
    taken(&old, "another file has its name");
    fs::remove_file(&copy).unwrap();
    copied(&old, &copy);
    taken(&copy, "a copy, and the original has gone from its place");
    fs::rename(&old, &one).unwrap();
    free(&copy);

    // The instance's layers moved to another disk, which layers still work from.
    let layers = s.root.path().join("build/layers/i");
    let elsewhere = s.root.path().join("elsewhere");
    fs::rename(&layers, &elsewhere).unwrap();
    symlink(&elsewhere, &layers).unwrap();
    taken(&one, "behind a link");
    // And that disk not mounted now, which says nothing about what is on it.
    let away = s.root.path().join("away");
    fs::rename(&elsewhere, &away).unwrap();
    let v = direct(&one);
    assert_eq!(v["error"]["code"], "io_error", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("build/layers/i"),
        "{v}"
    );
    fs::rename(&away, &elsewhere).unwrap();
    fs::remove_file(&layers).unwrap();
    fs::rename(&elsewhere, &layers).unwrap();

    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
    let metadata = layers.join("a/layer.json");
    mode(&metadata, 0);
    // Root reads it all the same.
    if fs::read(&metadata).is_err() {
        taken(&one, "metadata that cannot be read");
        mode(&layers, 0);
        assert_eq!(direct(&one)["status"], "internal_error");
        mode(&layers, 0o700);
    }
    mode(&metadata, 0o600);
}

/// `stop` can end a session whose supervisor is up but not on record yet. The
/// supervisor then finds it ended, and holds the only lock on its layer.
#[test]
fn a_start_stopped_before_its_supervisor_leaves_the_layer_without_the_drive() {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let s = setup();
    let one = image(&s, "one.img", "MUSIC", 1);
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    let file = overlay(&r);
    stop(&s, &r);
    let path = s.root.path().join("state").join(id(&r)).join("session.json");
    let record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let supervise = |qemu: Value| {
        let mut rec = record.clone();
        rec["state"] = "failed".into();
        rec["qemu"] = qemu;
        rec["drives"][0]["added"] = true.into();
        fs::write(&path, serde_json::to_vec(&rec).unwrap()).unwrap();
        let lock = fs::File::open(file.with_file_name(".lock")).unwrap();
        let fd = lock.as_raw_fd();
        assert_eq!(unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let mut c = std::process::Command::new(common::qengine());
        c.env_clear()
            .envs(s.root.base_env())
            .envs(s.with(&[("QENGINE_SESSION", &id(&r)), ("QENGINE_LAYER_LOCK_FD", &fd.to_string())]))
            .args(["--root", text(&s.root.path()), "__supervise", &id(&r)]);
        unsafe {
            c.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                0 => Ok(()),
                _ => Err(std::io::Error::last_os_error()),
            })
        };
        let out = c.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    // With a QEMU on record a guest may have written to it.
    supervise(record["qemu"].clone());
    assert!(file.exists());
    supervise(Value::Null);
    assert!(!file.exists());
    let v = ok(&s, &["layer", "inspect", "i", "a"]);
    assert_eq!(v["drives"].as_array().map_or(0, Vec::len), 0, "{v}");
    s.instance("j");
    stop(
        &s,
        &ok(&s, &["start", "j", "--audio-backend", "none", "--drive", text(&one)]),
    );
}

/// A drive that is away takes nothing from the layer but itself, also when the
/// session that had it left something to clean up.
#[test]
fn a_layer_starts_without_a_drive_that_is_away() {
    let s = setup();
    let one = image(&s, "one.img", "MUSIC", 1);
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    let (file, inode) = (overlay(&r), fs::metadata(overlay(&r)).unwrap().ino());
    stop(&s, &r);
    ok(&s, &["session", "prune", "--remove", &id(&r)]);
    let away = s.root.path().join("away.img");
    fs::rename(&one, &away).unwrap();
    let log = s.root.path().join("img.log");
    let env = s.with(&[("FAKE_QEMU_IMG_LOG", text(&log))]);
    let args = ["start", "i", "--audio-backend", "none", "--layer", "a"];
    let start = |more: &[&str]| -> Value {
        let (code, v) = s.q_env(&[&args, more].concat(), &env);
        assert_eq!(code, 0, "{v}");
        stop(&s, &v["result"]);
        v["result"].clone()
    };
    let name = file.file_name().unwrap().to_str().unwrap().to_string();
    start(&[]);
    let said = fs::read_to_string(&log).unwrap();
    assert!(said.contains("rootfs.qcow2") && !said.contains(&name), "{said}");
    // Looked at once it is back, and again only for a reason.
    fs::rename(&away, &one).unwrap();
    fs::remove_file(&log).unwrap();
    start(&["--drive", text(&one)]);
    let said = fs::read_to_string(&log).unwrap();
    assert!(said.contains(&name) && !said.contains("rootfs.qcow2"), "{said}");
    fs::remove_file(&log).unwrap();
    start(&["--drive", text(&one)]);
    assert!(!log.exists());
    assert_eq!(fs::metadata(&file).unwrap().ino(), inode);
}

/// QEMU is given an overlay for every drive that is written, listed or not.
#[test]
fn an_overlay_that_is_not_listed_is_refused() {
    let s = setup();
    let one = image(&s, "one.img", "MUSIC", 1);
    let r = started(&s, &["--layer", "a", "--drive", text(&one)]);
    let snap = ok(&s, &["snapshot", "create", &id(&r), "snap"]);
    stop(&s, &r);
    let unlist = |p: PathBuf| {
        let mut v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        v["disks"]
            .as_array_mut()
            .unwrap()
            .retain(|d| !d["role"].as_str().unwrap().starts_with("drive-"));
        fs::write(p, v.to_string()).unwrap();
    };
    unlist(overlay(&r).with_file_name("layer.json"));
    refused(&s, &["--layer", "a", "--drive", text(&one)], "layer_unreadable");
    unlist(PathBuf::from(snap["directory"].as_str().unwrap()).join("snapshot.json"));
    refused(&s, &["--from", "snap"], "snapshot_unreadable");
    let v = ok(&s, &["snapshot", "inspect", "i", "snap"]);
    assert_eq!(v["problems"][0]["code"], "snapshot_unreadable", "{v}");
}
