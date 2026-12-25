//! `inspect --require-uninstrumented` against small real ext4 images, made
//! with mke2fs and read back with the host's debugfs, no root needed.

mod common;

use common::{Root, snapshot};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

const PARTITION: u64 = 1 << 20;
const SIZE: u64 = 8 << 20;
const DROPIN: &str = "etc/systemd/system/engine.service.d/qengine.conf";

fn tool(name: &str) -> Option<PathBuf> {
    ["/usr/sbin", "/sbin", "/opt/homebrew/opt/e2fsprogs/sbin"]
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
}

struct T {
    root: Root,
    mke2fs: PathBuf,
}

impl T {
    /// An instance as a ci-minimal build leaves it, its data disk still blank.
    /// None on a host without mke2fs.
    fn new() -> Option<T> {
        let Some(mke2fs) = tool("mke2fs") else {
            eprintln!("skipped: no mke2fs");
            return None;
        };
        let root = Root::new();
        root.add_fixture("modern-arm64", "m");
        let env = root.instance_dir("m").join("instance.env");
        let text = fs::read_to_string(&env).unwrap();
        fs::write(&env, text.replace("MONTERO=1", "MONTERO=0")).unwrap();
        let t = T { root, mke2fs };
        t.write(
            "rootfs",
            "usr/lib/systemd/system/engine.service",
            "[Service]\nExecStart=/usr/Engine/Engine\n",
        );
        t.write(
            "rootfs",
            "usr/lib/systemd/system/sshd.service",
            "[Service]\nEnvironmentFile=-/etc/default/ssh\n",
        );
        t.write(
            "rootfs",
            DROPIN,
            "[Service]\n# Without MONTERO.\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/quitshim.so\n",
        );
        t.write("rootfs", "root/dtshim.so", "x");
        t.link("rootfs", "lib", "usr/lib");
        t.link("rootfs", "etc/systemd/system/masked.service", "/dev/null");
        // Too long to be kept in its inode.
        t.link(
            "rootfs",
            "etc/systemd/system/long.service",
            &format!("/{}/x", "long/".repeat(20)),
        );
        t.make_rootfs();
        fs::write(t.dir().join("data_disk.img"), t.gpt()).unwrap();
        t.manifest(json!([]), false);
        Some(t)
    }

    fn dir(&self) -> PathBuf {
        self.root.instance_dir("m")
    }

    /// A file for the next image made from `tree`.
    fn write(&self, tree: &str, path: &str, text: &str) {
        let p = self.root.path().join(tree).join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn link(&self, tree: &str, path: &str, target: &str) {
        let p = self.root.path().join(tree).join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        symlink(target, p).unwrap();
    }

    fn mke2fs(&self, tree: &str, image: &Path, offset: u64) {
        let out = Command::new(&self.mke2fs)
            .args([
                "-q",
                "-F",
                "-t",
                "ext4",
                "-b",
                "4096",
                "-E",
                &format!("offset={offset}"),
            ])
            .arg("-d")
            .arg(self.root.path().join(tree))
            .arg(image)
            .arg(format!("{}k", SIZE >> 10))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    fn make_rootfs(&self) {
        let image = self.dir().join("rootfs.img");
        let _ = fs::remove_file(&image);
        self.mke2fs("rootfs", &image, 0);
    }

    /// A protective MBR and a GPT whose only partition starts at 1 MiB.
    fn gpt(&self) -> Vec<u8> {
        let mut b = vec![0u8; (PARTITION + SIZE + PARTITION) as usize];
        let mut put = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
        put(450, &[0xee]);
        put(454, &1u32.to_le_bytes());
        put(458, &u32::MAX.to_le_bytes());
        put(510, &[0x55, 0xaa]);
        put(512, b"EFI PART");
        put(512 + 72, &2u64.to_le_bytes());
        put(512 + 80, &128u32.to_le_bytes());
        put(512 + 84, &128u32.to_le_bytes());
        put(1024, &[1; 32]);
        put(1024 + 32, &(PARTITION / 512).to_le_bytes());
        put(1024 + 40, &((PARTITION + SIZE) / 512 - 1).to_le_bytes());
        b
    }

    fn make_data(&self) {
        let image = self.dir().join("data_disk.img");
        fs::write(&image, self.gpt()).unwrap();
        self.mke2fs("data", &image, PARTITION);
    }

    fn manifest(&self, mods: Value, montero: bool) {
        let m = json!({
            "schema": "qengine.build-info", "schema_version": 1, "build_id": "abcdefghij",
            "build": { "overrides": { "preload_owner": null } },
            "features": {
                "montero": { "effective": montero },
                "mods": mods,
                "health_probes": { "state": "not_requested" },
                "collector": { "effective": false },
            },
        });
        fs::write(self.dir().join("build-info.json"), m.to_string()).unwrap();
    }

    fn patch(&self, image: &str, at: u64, bytes: &[u8]) {
        let f = OpenOptions::new().write(true).open(self.dir().join(image)).unwrap();
        f.write_all_at(bytes, at).unwrap();
    }

    fn inspect(&self) -> Value {
        let before = snapshot(&self.dir());
        let (exit, v) = self
            .root
            .qengine_json(&["inspect", "m", "--require-uninstrumented"], &BTreeMap::new());
        assert_eq!(snapshot(&self.dir()), before, "inspect changed the instance");
        assert_eq!(exit, if v["status"] == "ok" { 0 } else { 2 }, "{v}");
        v
    }

    fn passes(&self) -> Value {
        let v = self.inspect();
        assert_eq!(v["status"], "ok", "{v}");
        assert_eq!(v["result"]["uninstrumented"]["verdict"], "uninstrumented");
        v["result"]["uninstrumented"]["checks"].clone()
    }

    /// The named check's findings or reason, after a refusal with this code.
    fn refused(&self, code: &str, what: &str) -> String {
        let v = self.inspect();
        assert_eq!(v["error"]["code"], code, "{v}");
        let d = &v["error"]["details"];
        let (verdict, status) = match code {
            "instance_instrumented" => ("instrumented", "found"),
            _ => ("unknown", "unknown"),
        };
        assert_eq!(d["verdict"], verdict);
        let check = named(&d["checks"], what);
        assert_eq!(check["status"], status, "{v}");
        if status == "found" {
            check["found"].to_string()
        } else {
            check["reason"].to_string()
        }
    }

    fn found(&self, what: &str) -> String {
        self.refused("instance_instrumented", what)
    }

    fn unknown(&self, what: &str) -> String {
        self.refused("instrumentation_unknown", what)
    }
}

fn named(checks: &Value, what: &str) -> Value {
    let found = checks.as_array().unwrap().iter().find(|c| c["what"] == what);
    found.unwrap_or_else(|| panic!("no {what} in {checks}")).clone()
}

#[test]
fn a_clean_instance_passes() {
    let Some(t) = T::new() else { return };
    let checks = t.passes();
    assert!(
        checks.as_array().unwrap().iter().all(|c| c["status"] == "clean"),
        "{checks}"
    );
    assert_eq!(
        named(&checks, "rootfs_units")["preloaded"],
        json!([{ "file": format!("/{DROPIN}"), "libraries": ["/root/dtshim.so", "/root/quitshim.so"] }])
    );
    assert!(!t.dir().join(".run.lock").exists());
    // Without the flag nothing is added.
    let (_, v) = t.root.qengine_json(&["inspect", "m"], &BTreeMap::new());
    assert!(v["result"].get("uninstrumented").is_none());

    // Booted since, with changes of the guest's own.
    t.write("data", "system/etc/overlay/default/ssh", "OPTIONS=-v\n");
    t.write("data", "Engine Library/notes", "x");
    t.make_data();
    t.passes();
}

#[test]
fn an_instrumented_rootfs_is_found() {
    let Some(t) = T::new() else { return };
    t.write("rootfs", "root/montero.so", "x");
    t.write("rootfs", "usr/share/qengine/montero-mods/a/a.rcc", "x");
    t.write("rootfs", "etc/ld.so.preload", "/root/dtshim.so\n");
    t.write(
        "rootfs",
        DROPIN,
        "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/montero.so\n",
    );
    t.write(
        "rootfs",
        "usr/lib/systemd/system/x.service",
        "[Service]\nEnvironment=LD_PRELOAD=/opt/other.so\n",
    );
    t.make_rootfs();
    let files = t.found("rootfs_files");
    for f in [
        "/root/montero.so",
        "/usr/share/qengine/montero-mods",
        "/etc/ld.so.preload",
    ] {
        assert!(files.contains(f), "{files}");
    }
    let units = t.found("rootfs_units");
    assert!(
        units.contains("montero.so") && units.contains("/opt/other.so"),
        "{units}"
    );
}

#[test]
fn the_build_and_the_launch_are_asked_too() {
    let Some(t) = T::new() else { return };
    t.manifest(json!([{ "id": "flx10" }]), true);
    let m = t.found("manifest");
    assert!(m.contains("MONTERO") && m.contains("flx10"), "{m}");
    fs::remove_file(t.dir().join("build-info.json")).unwrap();
    t.unknown("manifest");

    t.manifest(json!([]), false);
    let env = t.dir().join("instance.env");
    let text = fs::read_to_string(&env).unwrap();
    // Not exported, so this launch ignores it, but the next shell may not.
    fs::write(
        &env,
        format!("{text}\nKERNEL_EXTRA_ARGS=systemd.setenv=LD_PRELOAD=/x.so\n"),
    )
    .unwrap();
    t.unknown("kernel_arguments");
    fs::write(&env, format!("{text}\nPRELOAD_OWNER=launcher\n")).unwrap();
    t.unknown("preload_owner");
}

#[test]
fn an_instrumented_data_disk_is_found() {
    let Some(t) = T::new() else { return };
    let upper = "system/etc/overlay/systemd/system/engine.service.d";
    t.write(
        "data",
        &format!("{upper}/zz.conf"),
        "[Service]\nEnvironment=MONTERO_MODS=/data/x\n",
    );
    t.write("data", "mods/a/a.rcc", "x");
    t.make_data();
    assert!(t.found("data_files").contains("/data/mods"));
    let units = t.found("data_units");
    assert!(
        units.contains("/system/etc/overlay/systemd/system/engine.service.d/zz.conf"),
        "{units}"
    );
}

#[test]
fn an_environment_file_of_the_guests_reaches_a_rootfs_unit() {
    let Some(t) = T::new() else { return };
    t.write("data", "system/etc/overlay/default/ssh", "LD_PRELOAD=/opt/other.so\n");
    t.make_data();
    assert!(t.found("rootfs_units").contains("/opt/other.so"));
}

#[test]
fn a_unit_kept_where_no_image_is_cannot_be_told() {
    let Some(t) = T::new() else { return };
    t.link("data", "system/etc/overlay/systemd/system/x.service", "/data/x.service");
    t.make_data();
    assert!(t.unknown("data_units").contains("/data/x.service"));
}

#[test]
fn a_filesystem_in_need_of_recovery_cannot_be_told() {
    let Some(t) = T::new() else { return };
    t.write("data", "x", "x");
    t.make_data();
    // INCOMPAT_FILETYPE, RECOVER and EXTENTS, in the superblock's low byte.
    t.patch("data_disk.img", PARTITION + 1024 + 0x60, &[0x46]);
    assert!(t.unknown("data_files").contains("journal"));
    // A rootfs without a journal says it was mounted by its state instead.
    t.make_data();
    t.patch("rootfs.img", 1024 + 0x3a, &[0]);
    assert!(t.unknown("rootfs_files").contains("not unmounted cleanly"));
}

#[test]
fn what_cannot_be_read_cannot_be_told() {
    let Some(t) = T::new() else { return };
    // Its inodes are gone, the superblock is not.
    let len = fs::metadata(t.dir().join("rootfs.img")).unwrap().len();
    t.patch("rootfs.img", 8192, &vec![0xff; (len - 8192) as usize]);
    t.unknown("rootfs_files");
    t.unknown("rootfs_units");
    t.make_rootfs();
    // No table, and a partition that holds something else.
    fs::write(t.dir().join("data_disk.img"), vec![0; 4 << 20]).unwrap();
    assert!(t.unknown("data_files").contains("GPT"));
    fs::write(t.dir().join("data_disk.img"), t.gpt()).unwrap();
    t.patch("data_disk.img", PARTITION + 5000, b"x");
    assert!(t.unknown("data_files").contains("neither ext4 nor blank"));
}

#[test]
fn a_running_writer_makes_it_unknown() {
    let Some(t) = T::new() else { return };
    let lock = File::create(t.dir().join(".run.lock")).unwrap();
    let flock = |op| assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), op) }, 0);
    flock(libc::LOCK_EX);
    assert!(t.unknown("rootfs_files").contains("writing"));
    // Other readers are no matter.
    flock(libc::LOCK_SH);
    t.passes();
}

/// MPC's probe, which is no MONTERO mod.
#[test]
fn a_preloaded_health_probe_is_found() {
    let Some(t) = T::new() else { return };
    let conf = "etc/systemd/system/acvs.service.d/10-qengine.conf";
    t.write(
        "rootfs",
        conf,
        "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/mpcsurface.so:/root/alsashim.so\n",
    );
    t.make_rootfs();
    t.passes();

    t.write("rootfs", "root/qengine-health.so", "x");
    t.make_rootfs();
    assert!(t.found("rootfs_files").contains("/root/qengine-health.so"));
    fs::remove_file(t.root.path().join("rootfs/root/qengine-health.so")).unwrap();
    t.write(
        "rootfs",
        conf,
        "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/qengine-health.so\n",
    );
    t.make_rootfs();
    assert!(t.found("rootfs_units").contains("qengine-health.so"));

    // By what the build says of itself, with nothing left in the rootfs.
    t.write("rootfs", conf, "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so\n");
    t.make_rootfs();
    t.passes();
    let path = t.dir().join("build-info.json");
    let mut m: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    m["features"]["health_probes"] = json!({
        "state": "effective", "kind": "preload",
        "library": { "path": "/root/qengine-health.so", "sha256": "aa" },
    });
    fs::write(&path, m.to_string()).unwrap();
    let v = t.inspect();
    assert_eq!(v["error"]["code"], "instance_instrumented", "{v}");
}
