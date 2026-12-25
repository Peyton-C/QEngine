//! Build identity without building or booting anything: build_info.py on its
//! own; the real new_instance.sh through `qengine build` with a stand-in
//! extractor and builder, for the manifest's publication; the rootfs steps on
//! scratch trees; the health collector's rules through its replay mode; and
//! health and collect against the stand-in guest in tests/support/fake_qmp.py.

mod common;

use common::{S, repo};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn py(args: &[&str]) -> std::process::Output {
    Command::new("python3")
        .arg("-I")
        .arg(repo().join("scripts/build_scripts/build_info.py"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn build_info_py_writes_the_manifest_in_three_steps() {
    let t = tempfile::tempdir().unwrap();
    let d = t.path();
    let fw = d.join("fw.img");
    fs::write(&fw, b"firmware\n").unwrap();
    let draft = d.join("draft.json");
    let out = py(&[
        "begin",
        "--out",
        draft.to_str().unwrap(),
        "--repo",
        d.to_str().unwrap(),
        "--build-id",
        "b1",
        "--firmware",
        fw.to_str().unwrap(),
        "PRODUCT_CODE=JP24",
        "PRODUCT_CODE_SOURCE=argument",
        "ARCH=arm64",
        "BUILD_PROFILE=ci",
        "MONTERO=1",
        "MONTERO_OVERRIDE=auto",
        "INSTALLED_MODS=qengine-health",
        "HEALTH_PROBES=effective",
        "CI_MODS=",
        "CI_MODS_GIVEN=1",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&fs::read(&draft).unwrap()).unwrap();
    assert_eq!(v["draft"], true);
    assert_eq!(v["build_id"], "b1");
    assert_eq!(v["firmware"]["image_sha256"], sha256(b"firmware\n"));
    assert_eq!(v["firmware"]["product_code"], "JP24");
    // Not a checkout: the revision is unknown, never guessed.
    assert_eq!(v["build"]["git_revision"], Value::Null);
    assert_eq!(v["build"]["overrides"]["montero"], Value::Null, "auto is no override");
    assert_eq!(v["build"]["overrides"]["product_code"], "JP24");
    assert_eq!(v["build"]["overrides"]["mods"], json!([]));

    // The display fields and nothing else.
    let js = d.join("qengine-display.js");
    assert!(
        py(&[
            "display",
            "--draft",
            draft.to_str().unwrap(),
            "--out",
            js.to_str().unwrap()
        ])
        .status
        .success()
    );
    let text = fs::read_to_string(&js).unwrap();
    let vars: Vec<&str> = text.lines().filter_map(|l| l.strip_prefix("var ")).collect();
    assert_eq!(vars.len(), 5, "{text}");
    for k in ["version", "revision", "profile", "built", "buildId"] {
        assert!(vars.iter().any(|v| v.starts_with(&format!("{k} = "))), "{k} in {text}");
    }
    assert!(
        text.contains("\"unknown\""),
        "revision unknown outside a checkout: {text}"
    );

    // Finalized with the staged mods' digests.
    let stage = d.join("stage/qengine-health");
    fs::create_dir_all(&stage).unwrap();
    fs::write(stage.join("qengine-health.rcc"), b"rcc bytes").unwrap();
    let fin = d.join("build-info.json");
    let mods_root = repo().join("shims/montero/mods");
    let args = |collector: &str| {
        vec![
            "finalize".to_string(),
            "--draft".into(),
            draft.display().to_string(),
            "--out".into(),
            fin.display().to_string(),
            "--qt".into(),
            "6.7.2".into(),
            "--release".into(),
            "5.3.0".into(),
            "--mods".into(),
            d.join("stage").display().to_string(),
            "--mods-dest".into(),
            "/usr/share/qengine/montero-mods".into(),
            "--mods-root".into(),
            mods_root.display().to_string(),
            "--collector".into(),
            collector.into(),
        ]
    };
    let a = args("1");
    let out = py(&a.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&fs::read(&fin).unwrap()).unwrap();
    assert!(v.get("draft").is_none());
    assert_eq!(v["firmware"]["release"], "5.3.0");
    let m = &v["features"]["mods"][0];
    assert_eq!(m["id"], "qengine-health");
    assert_eq!(m["qengine"], true);
    assert_eq!(
        m["files"][0]["path"],
        "/usr/share/qengine/montero-mods/qengine-health/qengine-health.rcc"
    );
    assert_eq!(m["files"][0]["sha256"], sha256(b"rcc bytes"));
    assert_eq!(m["autoload"][0], "qrc:/montero/autoload/qengine-health.qml");
    assert_eq!(v["features"]["collector"]["effective"], true);
    // The same image passes; one changed since begin hashed it does not.
    let mut a = args("1");
    a.extend(["--firmware".to_string(), fw.display().to_string()]);
    assert!(py(&a.iter().map(String::as_str).collect::<Vec<_>>()).status.success());
    fs::write(&fw, b"other firmware\n").unwrap();
    let out = py(&a.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(String::from_utf8_lossy(&out.stderr).contains("changed during the build"));
    fs::write(&fw, b"firmware\n").unwrap();

    // A probe without its collector, and mods other than the plan's, refused,
    // with the earlier manifest left whole and no partial file beside it.
    let before = fs::read(&fin).unwrap();
    let a = args("0");
    assert!(!py(&a.iter().map(String::as_str).collect::<Vec<_>>()).status.success());
    fs::create_dir_all(d.join("stage/flx10")).unwrap();
    fs::write(d.join("stage/flx10/flx10.rcc"), b"x").unwrap();
    let a = args("1");
    let out = py(&a.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("plan installs"));
    assert_eq!(fs::read(&fin).unwrap(), before);
    let partial = fs::read_dir(d)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("partial"))
        .count();
    assert_eq!(partial, 0);
}

/// A root whose new_instance.sh is real and whose extractor and arm64 builder
/// are stand-ins: the extractor writes a fake ext4 superblock and a tree the
/// stand-in debugfs reads; the builder finishes the manifest with the real
/// build_info.sh and writes its guest copy with the real rootfs step.
struct B {
    s: S,
}

const STAND_IN_EXTRACT: &str = r#"# Stand-in for extract_rootfs.sh: a superblock and a tree.
extract_rootfs() {
    python3 -I -c 'import sys
b = bytearray(4096); b[1080:1082] = bytes([0x53, 0xef]); b[1128:1144] = bytes(range(16))
open(sys.argv[1], "wb").write(b)' "$2"
    rm -rf "$2.tree"
    if [ -n "${STAND_IN_MPC_LD:-}" ]; then
        mkdir -p "$2.tree/lib" "$2.tree/usr/bin"
        : > "$2.tree/lib/$STAND_IN_MPC_LD"
        printf '\177ELF' > "$2.tree/usr/bin/MPC"
        return 0
    fi
    mkdir -p "$2.tree/lib" "$2.tree/usr/lib" "$2.tree/usr/Engine/Scripts"
    : > "$2.tree/lib/ld-linux-aarch64.so.1"
    : > "$2.tree/usr/lib/libQt6Core.so.6.7.2"
    printf '\177ELF' > "$2.tree/usr/Engine/Engine"
    printf 'release:\n  version: 5.3.0\n' > "$2.tree/usr/Engine/Scripts/publish_manifest.yml"
}
"#;

const STAND_IN_BUILDER: &str = r#"#!/bin/bash
# Stand-in for build_arm64_rootfs.sh and build_mpc_rootfs.sh.
set -euo pipefail
echo "stand-in builder: INTERNAL_DRIVE=${INTERNAL_DRIVE:-}"
SCRIPT_DIR_SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR_SELF/build_job.sh"
build_job_init
trap 'build_job_finish $?' EXIT
while [ $# -gt 0 ]; do
    case "$1" in --firmware) FIRMWARE_IMG="$2"; shift 2 ;; --out) OUT_PATH="$2"; shift 2 ;; *) shift ;; esac
done
. "$SCRIPT_DIR_SELF/extract_rootfs.sh"
. "$SCRIPT_DIR_SELF/build_info.sh"
. "$SCRIPT_DIR_SELF/rootfs_steps/write_build_info.sh"
extract_rootfs "$FIRMWARE_IMG" "$OUT_PATH"
if [ "${HEALTH_PROBE_KIND:-}" = app ] && [ "${HEALTH_PROBES:-}" = effective ]; then
    # As build_mpc_rootfs.sh: the library first, then the manifest with its digest.
    echo "stand-in library for $APP_EXE" > "$OUT_PATH.lib"
    build_info_finalize "$OUT_PATH" "" "" 1 "$OUT_PATH.lib"
    mkdir -p "$OUT_PATH.tree/root"
    mv "$OUT_PATH.lib" "$OUT_PATH.tree/root/qengine-health.so"
    [ -z "${STAND_IN_OTHER_PROBE:-}" ] || echo other > "$OUT_PATH.tree/root/qengine-health.so"
else
    build_info_finalize "$OUT_PATH"
fi
write_build_info "$OUT_PATH.tree" "$(build_info_file)"
if [ -n "${STAND_IN_TAMPER:-}" ]; then
    sed -i.bak 's/"profile_source"/"profile_sourcE"/' "$OUT_PATH.tree/usr/share/qengine/build-info.json"
fi
"#;

impl B {
    fn new() -> B {
        let s = S::new();
        let root = s.root.path();
        let real = repo().join("scripts/build_scripts");
        let scripts = root.join("scripts/build_scripts");
        fs::create_dir_all(scripts.join("rootfs_steps")).unwrap();
        for f in [
            "new_instance.sh",
            "build_job.sh",
            "cancel_build.sh",
            "build_profile.sh",
            "build_info.sh",
            "build_info.py",
            "detect_guest.sh",
            "overlay.py",
            "internal_drive.sh",
        ] {
            fs::copy(real.join(f), scripts.join(f)).unwrap();
        }
        fs::copy(
            real.join("rootfs_steps/write_build_info.sh"),
            scripts.join("rootfs_steps/write_build_info.sh"),
        )
        .unwrap();
        fs::write(scripts.join("extract_rootfs.sh"), STAND_IN_EXTRACT).unwrap();
        let exe = |p: &Path, text: &str| {
            fs::write(p, text).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        exe(&scripts.join("build_arm64_rootfs.sh"), STAND_IN_BUILDER);
        exe(&scripts.join("build_mpc_rootfs.sh"), STAND_IN_BUILDER);
        exe(
            &scripts.join("clean_override.sh"),
            "#!/bin/sh\necho \"stand-in cleaner: $1\"\nexit \"${STAND_IN_CLEANER:-0}\"\n",
        );
        exe(
            &scripts.join("make_disk.sh"),
            "#!/bin/sh\n# Stand-in: the last argument is the image, which holds its layout's name.\nfor a; do last=$a; done\necho \"$2\" > \"$last\"\n",
        );
        fs::create_dir_all(root.join("shims/montero/mods")).unwrap();
        let support = repo().join("crates/qengine-cli/tests/support");
        exe(
            &root.join("bin/debugfs"),
            &fs::read_to_string(support.join("debugfs")).unwrap(),
        );
        fs::copy(support.join("fake_docker.py"), root.join("bin/fake_docker.py")).unwrap();
        exe(
            &root.join("bin/docker"),
            "#!/bin/sh\nexec python3 -I \"$(dirname \"$0\")/fake_docker.py\" \"$@\"\n",
        );
        fs::write(root.join("fw.img"), b"firmware\n").unwrap();
        let mut s = s;
        s.env
            .insert("FAKE_DOCKER_STATE".into(), root.join("docker").display().to_string());
        s.env.insert("FAKE_DEBUGFS_EMPTY".into(), "1".into());
        B { s }
    }

    fn build(&self, name: &str, extra: &[&str], env: &[(&str, &str)]) -> (i32, Value) {
        let fw = self.s.root.path().join("fw.img").display().to_string();
        let mut args = vec!["build", name, "--firmware", &fw, "--wait", "--timeout", "120"];
        args.extend_from_slice(extra);
        self.s.q_env(&args, &self.s.with(env))
    }

    /// The tree the stand-in debugfs reads for the instance's rootfs, which
    /// the build's rename leaves behind: what a real image would hold.
    fn settle(&self, name: &str) {
        let tree = self.s.root.instance_dir(name).join("rootfs.img.tree");
        for d in ["lib", "usr/Engine/Scripts", "usr/lib"] {
            fs::create_dir_all(tree.join(d)).unwrap();
        }
        fs::write(tree.join("lib/ld-linux-aarch64.so.1"), b"").unwrap();
        fs::write(tree.join("usr/Engine/Engine"), b"\x7fELF").unwrap();
    }

    fn manifest(&self, name: &str) -> Option<Value> {
        fs::read(self.s.root.instance_dir(name).join("build-info.json"))
            .ok()
            .map(|b| serde_json::from_slice(&b).unwrap())
    }
}

#[test]
fn a_build_publishes_its_manifest_with_its_rootfs() {
    let b = B::new();
    let (code, v) = b.build("a", &[], &[]);
    let log = |v: &Value| {
        v["error"]["details"]["log"]
            .as_str()
            .and_then(|p| fs::read_to_string(p).ok())
            .unwrap_or_default()
    };
    assert_eq!(code, 0, "{v}\n{}", log(&v));
    let id = v["id"].as_str().unwrap().to_string();
    let m = b.manifest("a").expect("published");
    assert_eq!(m["build_id"], id.as_str(), "the build's own ID");
    assert_eq!(m["firmware"]["image_sha256"], sha256(b"firmware\n"));
    assert_eq!(
        m["firmware"]["product_code"],
        Value::Null,
        "the builder's default, not guessed"
    );
    assert_eq!(m["firmware"]["product_code_source"], "builder_default");
    assert_eq!(m["firmware"]["architecture"], "arm64");
    assert_eq!(m["firmware"]["release"], "5.3.0");
    assert_eq!(m["build"]["profile"], Value::Null, "unprofiled");
    assert_eq!(m["features"]["montero"]["effective"], false);
    assert_eq!(m["features"]["health_probes"]["state"], "not_requested");
    assert!(m.get("draft").is_none());
    let dir = b.s.root.instance_dir("a");
    let env = fs::read_to_string(dir.join("instance.env")).unwrap();
    assert!(
        !env.contains("HEALTH_PROBES"),
        "unprofiled instance.env as before: {env}"
    );

    // inspect, offline, reports it as the build wrote it.
    let (code, i) = b.s.q(&["inspect", "a", "--no-host-probe"]);
    assert_eq!(code, 0, "{i}");
    let bi = &i["result"]["build"]["build_info"];
    assert_eq!(bi["status"], "present");
    assert_eq!(bi["build_id"], id.as_str());
    assert_eq!(bi["summary"]["release"], "5.3.0");

    // A run that keeps the rootfs keeps its manifest; --force makes a new one.
    b.settle("a");
    let (code, v) = b.build("a", &[], &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(b.manifest("a").unwrap()["build_id"], id.as_str());
    let (code, v) = b.build("a", &["--force"], &[]);
    assert_eq!(code, 0, "{v}");
    let id2 = v["id"].as_str().unwrap();
    assert_ne!(id2, id);
    assert_eq!(b.manifest("a").unwrap()["build_id"], id2);

    // A guest copy that is not the build's fails the build, and the instance
    // keeps the manifest of the rootfs it still has.
    let (code, v) = b.build("a", &["--force"], &[("STAND_IN_TAMPER", "1")]);
    assert_eq!(code, 5, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("not build"), "{v}");
    assert_eq!(b.manifest("a").unwrap()["build_id"], id2);

    // An instance from before build identity is unknown, not an error.
    b.s.root.add_fixture("modern-arm64", "old");
    let (_, i) = b.s.q(&["inspect", "old", "--no-host-probe"]);
    assert_eq!(i["result"]["build"]["build_info"]["status"], "unknown");
}

/// MPC's preloaded probe in the manifest: its digest where the build has it, null
/// where it does not, and a rootfs with another library than that fails the build.
#[test]
fn a_preloaded_probe_is_in_the_manifest() {
    let b = B::new();
    let ld = ("STAND_IN_MPC_LD", "ld-linux-aarch64.so.1");
    let (code, v) = b.build("m", &["--profile", "ci"], &[ld]);
    let id = v["id"].as_str().unwrap_or_default();
    let log = fs::read_to_string(b.s.root.path().join("build/builds").join(id).join("build.log"));
    assert_eq!(code, 0, "{v}\n{log:?}");
    let m = b.manifest("m").unwrap();
    let hp = &m["features"]["health_probes"];
    assert_eq!((&hp["state"], &hp["kind"]), (&json!("effective"), &json!("preload")));
    assert_eq!(
        hp["library"],
        json!({ "path": "/root/qengine-health.so", "sha256": sha256(b"stand-in library for /usr/bin/MPC\n") })
    );
    assert_eq!(m["features"]["collector"]["effective"], true);
    assert_eq!(m["features"]["montero"]["effective"], false);
    let env = fs::read_to_string(b.s.root.instance_dir("m").join("instance.env")).unwrap();
    assert!(
        env.contains("HEALTH_PROBES=effective\n") && !env.contains("HEALTH_PROBE_KIND"),
        "{env}"
    );
    let (_, i) = b.s.q(&["inspect", "m", "--no-host-probe"]);
    let summary = &i["result"]["build"]["build_info"]["summary"];
    assert_eq!(summary["health_probe_library"], hp["library"], "{summary}");

    let (code, v) = b.build("m", &["--force"], &[ld, ("STAND_IN_OTHER_PROBE", "1")]);
    assert_eq!(code, 5, "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("qengine-health.so"),
        "{v}"
    );
    assert_eq!(b.manifest("m").unwrap(), m);

    let (code, v) = b.build("m", &["--force", "--profile", "ci-minimal"], &[ld]);
    assert_eq!(code, 0, "{v}");
    let m = b.manifest("m").unwrap();
    let hp = &m["features"]["health_probes"];
    assert_eq!(
        (&hp["state"], &hp["kind"]),
        (&json!("not_requested"), &json!("preload"))
    );
    assert_eq!(
        (&hp["library"], &m["features"]["collector"]["effective"]),
        (&Value::Null, &json!(false))
    );
    // Engine's is as it was, with no word of a library.
    let (code, v) = b.build("e", &[], &[]);
    assert_eq!(code, 0, "{v}");
    let hp = b.manifest("e").unwrap()["features"]["health_probes"].clone();
    let keys: Vec<&String> = hp.as_object().unwrap().keys().collect();
    assert_eq!(keys.len(), 4, "{hp}");
    assert!(hp.get("kind").is_none() && hp.get("library").is_none(), "{hp}");
}

/// The real new_instance.sh from extraction to instance.env, twice over: the
/// drive's image is made once, and what is recorded follows the options.
#[test]
fn an_internal_drive_is_made_once_and_recorded() {
    for (code, ld, image, layout, other) in [
        ("ACVG", "ld-linux-aarch64.so.1", "nvme.img", "nvme-user", "ACVB"),
        (
            "ACVR",
            "ld-linux-armhf.so.3",
            "emmc_content.img",
            "emmc-content",
            "ACV8",
        ),
    ] {
        let b = B::new();
        let armhf = ld.contains("armhf");
        let dir = b.s.root.instance_dir("m");
        let build = |extra: &[&str], env: &[(&str, &str)]| {
            let env = [&[("STAND_IN_MPC_LD", ld)], env].concat();
            let (code, v) = b.build("m", extra, &env);
            let id = v["id"].as_str().unwrap_or_default();
            let log = fs::read_to_string(b.s.root.path().join("build/builds").join(id).join("build.log"));
            assert_eq!(code, 0, "{v}\n{log:?}");
            (log.unwrap(), fs::read_to_string(dir.join("instance.env")).unwrap())
        };
        let sd = |env: &str| {
            let line = env.lines().find_map(|l| l.strip_prefix("SD_IMG="));
            line.unwrap().to_string()
        };

        let (log, env) = build(&["--product-code", code], &[]);
        assert!(
            !env.contains("INTERNAL_DRIVE") && env.contains("DRIVES_OFFERED=1\n"),
            "{env}"
        );
        assert_eq!(sd(&env), "");
        assert!(!dir.join(image).exists());
        assert!(
            !log.contains("stand-in cleaner"),
            "a new data disk has nothing to clean"
        );

        let (log, env) = build(&["--force", "--internal-drive"], &[]);
        assert!(log.contains("INTERNAL_DRIVE=1"), "the builder was not told: {log}");
        assert!(env.contains("INTERNAL_DRIVE=1\n"), "{env}");
        assert_eq!(sd(&env), dir.join(image).display().to_string());
        assert_eq!(fs::read_to_string(dir.join(image)).unwrap(), format!("{layout}\n"));
        assert_eq!(b.manifest("m").unwrap()["build"]["overrides"]["internal_drive"], true);
        // Only RK3288 keeps /etc on the disk that outlives the rootfs.
        assert_eq!(log.contains("stand-in cleaner"), armhf, "{log}");

        // The guest's now, and no rebuild makes it again.
        fs::write(dir.join(image), "a guest's\n").unwrap();
        let (_, env) = build(&["--force"], &[("STAND_IN_CLEANER", "1")]);
        assert!(env.contains("INTERNAL_DRIVE=1\n"), "{env}");
        assert_eq!(fs::read_to_string(dir.join(image)).unwrap(), "a guest's\n");

        let (log, env) = build(&["--force", "--no-internal-drive"], &[]);
        assert!(env.contains("INTERNAL_DRIVE=0\n"), "{env}");
        assert_eq!(sd(&env), "");
        assert!(log.contains(&format!("{image} is left in the instance")), "{log}");
        assert_eq!(fs::read_to_string(dir.join(image)).unwrap(), "a guest's\n");

        // A product without one is refused, and the instance stays as it was.
        let before = fs::read(dir.join("instance.env")).unwrap();
        let (code, v) = b.build(
            "m",
            &["--force", "--internal-drive", "--product-code", other],
            &[("STAND_IN_MPC_LD", ld)],
        );
        assert_eq!(code, 5, "{v}");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("no internal drive"),
            "{v}"
        );
        assert_eq!(fs::read(dir.join("instance.env")).unwrap(), before);
    }
}

fn steps_shell(body: &str, args: &[&Path]) -> std::process::Output {
    let steps = repo().join("scripts/build_scripts/rootfs_steps");
    let script = format!(
        "set -eu\n. '{}'\n. '{}'\n{body}",
        steps.join("write_build_info.sh").display(),
        steps.join("check_uninstrumented.sh").display()
    );
    Command::new("/bin/bash")
        .arg("-c")
        .arg(script)
        .arg("bash")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn overlays_cannot_bring_the_collector() {
    for rel in [
        "root/healthcollector",
        "etc/systemd/system/qengine-health.service",
        "etc/systemd/system/multi-user.target.wants/qengine-health.service",
        "etc/systemd/system/qengine-health.service.d/x.conf",
    ] {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join(rel);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, b"x").unwrap();
        let out = Command::new("python3")
            .arg("-I")
            .arg(repo().join("scripts/build_scripts/overlay.py"))
            .arg(t.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{rel} was accepted");
        assert!(String::from_utf8_lossy(&out.stderr).contains("QEngine's own"), "{rel}");
    }
}

#[test]
fn the_guest_copy_and_the_uninstrumented_check() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join("rootfs");
    for d in ["root", "usr/share", "etc/systemd/system/multi-user.target.wants"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    let src = t.path().join("build-info.json");
    fs::write(&src, b"{\"build_id\":\"b1\"}\n").unwrap();
    let out = steps_shell(
        "write_build_info \"$1\" \"$2\"\nwrite_build_info \"$1\" \"$2\"",
        &[&root, &src],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let dst = root.join("usr/share/qengine/build-info.json");
    assert_eq!(fs::read(&dst).unwrap(), fs::read(&src).unwrap());
    assert_eq!(fs::metadata(&dst).unwrap().permissions().mode() & 0o777, 0o644);
    // The manifest alone is not instrumentation.
    let out = steps_shell("check_uninstrumented \"$1\"", &[&root]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    // The collector and its unit are.
    fs::write(root.join("root/healthcollector"), b"").unwrap();
    let out = steps_shell("check_uninstrumented \"$1\"", &[&root]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("/root/healthcollector"));
    fs::remove_file(root.join("root/healthcollector")).unwrap();
    fs::write(root.join("etc/systemd/system/qengine-health.service"), b"").unwrap();
    assert!(!steps_shell("check_uninstrumented \"$1\"", &[&root]).status.success());
    // A link where the manifest goes is refused, not followed.
    let other = t.path().join("rootfs2");
    fs::create_dir_all(other.join("usr/share")).unwrap();
    std::os::unix::fs::symlink(t.path(), other.join("usr/share/qengine")).unwrap();
    let out = steps_shell("write_build_info \"$1\" \"$2\"", &[&other, &src]);
    assert!(!out.status.success());
    assert!(!t.path().join("build-info.json.new").exists());
}

/// The collector built for this host, for its replay mode.
fn collector() -> Option<PathBuf> {
    let out = std::env::temp_dir().join(format!("qengine-healthcollector-{}", std::process::id()));
    let ok = Command::new("cc")
        .args(["-O2", "-Wall", "-o"])
        .arg(&out)
        .arg(repo().join("shims/healthcollector/healthcollector.c"))
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(out)
}

fn replay(bin: &Path, lines: &[String]) -> Value {
    use std::io::Write;
    let mut c = Command::new(bin)
        .arg("replay")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(lines.join("\n").as_bytes()).unwrap();
    let out = c.wait_with_output().unwrap();
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn sample(ms: u64, cred: &str, exe: &str, unit: u8, start: u64, payload: &str) -> String {
    format!("{ms} {cred} {exe} {unit} {start} {payload}")
}

fn qeh(seq: u64, pid: u32, start: u64, gen_: &str) -> String {
    format!("QEH 1 seq={seq} pid={pid} start={start} gen={gen_} root=1 window=1 visible=1 planck=1 decks=4")
}

#[test]
fn the_collectors_ordering_and_generation_rules() {
    let Some(bin) = collector() else {
        eprintln!("no C compiler: skipped");
        return;
    };
    let e = "/usr/Engine/Engine";
    let v = replay(
        &bin,
        &[
            // Samples before the collector listened are not a gap.
            sample(1000, "100", e, 1, 500, &qeh(3, 100, 500, "aa")),
            sample(1500, "100", e, 1, 500, &qeh(4, 100, 500, "aa")),
            // A repeat and a step back are out of order.
            sample(1600, "100", e, 1, 500, &qeh(4, 100, 500, "aa")),
            sample(1700, "100", e, 1, 500, &qeh(2, 100, 500, "aa")),
            // A gap of two.
            sample(2600, "100", e, 1, 500, &qeh(7, 100, 500, "aa")),
            // The kernel's sender, not the payload's.
            sample(2700, "-", e, 1, 500, &qeh(8, 100, 500, "aa")),
            sample(2700, "101", "/bin/sh", 1, 500, &qeh(8, 101, 500, "aa")),
            sample(2700, "100", e, 0, 500, &qeh(8, 100, 500, "aa")),
            sample(2700, "100", e, 1, 500, &qeh(8, 999, 500, "aa")),
            sample(2700, "100", e, 1, 500, &qeh(8, 100, 501, "aa")),
            sample(2700, "100", e, 1, 500, "QEH 2 seq=8"),
            sample(2700, "100", e, 1, 500, "QEH 1 seq=8 pid=100"),
            // A flag that is not 0 or 1 is malformed, not narrowed to 1.
            sample(
                2750,
                "100",
                e,
                1,
                500,
                &qeh(8, 100, 500, "aa").replace("visible=1", "visible=4294967297"),
            ),
            // A key a later probe adds is skipped, whatever its value.
            sample(
                2800,
                "100",
                e,
                1,
                500,
                &format!("{} mode=playing gain=-3", qeh(8, 100, 500, "aa")),
            ),
        ],
    );
    let g = &v["generation"];
    assert_eq!((g["first_seq"].as_u64(), g["last_seq"].as_u64()), (Some(3), Some(8)));
    assert_eq!((g["gaps"].as_u64(), g["missed"].as_u64()), (Some(1), Some(2)));
    assert_eq!(g["accepted"], 4);
    assert_eq!(g["last_rx_mono_ns"], 2_800_000_000u64);
    let r = &v["rejected"];
    assert_eq!(r["out_of_order"], 2);
    assert_eq!(r["no_credentials"], 1);
    assert_eq!(r["not_engine"], 1);
    assert_eq!(r["outside_unit"], 1);
    assert_eq!(r["identity_mismatch"], 2);
    assert_eq!(r["malformed"], 3);

    // A restarted Engine starts a generation and forgets the old one; the old
    // process is then rejected; a probe created again in one process is a
    // generation of its own.
    let v = replay(
        &bin,
        &[
            sample(1000, "100", e, 1, 500, &qeh(10, 100, 500, "aa")),
            sample(2000, "200", e, 1, 900, &qeh(1, 200, 900, "bb")),
            sample(2100, "100", e, 1, 500, &qeh(11, 100, 500, "aa")),
            sample(2200, "200", e, 1, 900, &qeh(2, 200, 900, "bb")),
            sample(3000, "200", e, 1, 900, &qeh(1, 200, 900, "cc")),
        ],
    );
    assert_eq!(v["generations"], 3);
    assert_eq!(v["rejected"]["old_generation"], 1);
    let g = &v["generation"];
    assert_eq!((g["pid"].as_u64(), g["gen"].as_str()), (Some(200), Some("cc")));
    assert_eq!((g["first_seq"].as_u64(), g["accepted"].as_u64()), (Some(1), Some(1)));

    // A probe the process has replaced cannot come back; a sequence too large
    // to follow is malformed rather than the end of the generation.
    let v = replay(
        &bin,
        &[
            sample(1000, "100", e, 1, 500, &qeh(10, 100, 500, "aa")),
            sample(1100, "100", e, 1, 500, &qeh(1, 100, 500, "bb")),
            sample(1200, "100", e, 1, 500, &qeh(2, 100, 500, "aa")),
            sample(1300, "100", e, 1, 500, &qeh(99_999_999_999_999_999, 100, 500, "bb")),
            sample(1400, "100", e, 1, 500, &qeh(2, 100, 500, "bb")),
        ],
    );
    assert_eq!(v["rejected"]["old_generation"], 1);
    assert_eq!(v["rejected"]["malformed"], 1);
    let g = &v["generation"];
    assert_eq!((g["gen"].as_str(), g["last_seq"].as_u64()), (Some("bb"), Some(2)));
    let _ = fs::remove_file(bin);
}

/// A stand-in session on an instance with the given manifest, and the guest
/// state the stand-in answers the identity probe from.
fn session_with(s: &S, name: &str, manifest: Option<&Value>, guest: Value) -> (String, PathBuf) {
    s.instance(name);
    let dir = s.root.instance_dir(name);
    if let Some(m) = manifest {
        fs::write(dir.join("build-info.json"), serde_json::to_vec_pretty(m).unwrap()).unwrap();
    }
    let state = s.root.path().join(format!("{name}-guest.json"));
    fs::write(&state, serde_json::to_vec(&guest).unwrap()).unwrap();
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    let (code, v) = s.q_env(&["start", name, "--ephemeral", "--audio-backend", "none"], &env);
    assert_eq!(code, 0, "{v}");
    let id = v["result"]["id"].as_str().unwrap().to_string();
    let (code, v) = s.q_env(&["access", "prepare", &id, "--timeout", "20"], &env);
    assert_eq!(code, 0, "{v}");
    (id, state)
}

fn manifest(id: &str, montero: bool) -> Value {
    json!({
        "schema": "qengine.build-info", "schema_version": 1, "build_id": id,
        "firmware": { "product_code": "JP24", "architecture": "arm64", "release": "5.3.0", "image_sha256": "ab" },
        "build": { "qengine_version": "0.1.0", "git_revision": "0123456789abcdef", "git_dirty": false,
                   "built_at": "2026-12-20T00:00:00Z", "profile": if montero { "ci" } else { "ci-minimal" } },
        "features": {
            "montero": { "effective": montero },
            "health_probes": if montero { json!({ "state": "effective" }) }
                             else { json!({ "state": "not_requested", "reason": "ci-minimal is the uninstrumented reference" }) },
            "settings_entry": { "state": "not_requested" },
            "mods": if montero { json!([{
                "id": "qengine-health",
                "files": [{ "path": "/usr/share/qengine/montero-mods/qengine-health/qengine-health.rcc", "sha256": "aa" }],
                "autoload": ["qrc:/montero/autoload/qengine-health.qml"],
            }]) } else { json!([]) },
        },
    })
}

fn health(s: &S, id: &str, state: &Path, extra: &[&str]) -> (i32, Value) {
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    let mut args = vec!["health", id, "--observe", "2", "--interval-ms", "500"];
    args.extend_from_slice(extra);
    s.q_env(&args, &env)
}

fn obs<'a>(v: &'a Value, name: &str) -> &'a Value {
    let r = if v["status"] == "ok" {
        &v["result"]
    } else {
        &v["error"]["details"]
    };
    r["observations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["name"] == name)
        .unwrap_or_else(|| panic!("{name} in {v}"))
}

#[test]
fn health_and_collect_tie_the_guest_to_its_build() {
    let s = S::new();
    let m = manifest("b1", true);
    let reg = "montero: registered /usr/share/qengine/montero-mods/qengine-health/qengine-health.rcc pid={pid} start={start} sha256=aa";
    let init = "montero: autoloaded qrc:/montero/autoload/qengine-health.qml pid={pid} start={start}";
    let done = "montero: searched /usr/share/qengine/montero-mods pid={pid} start={start}";
    let guest_m = s.root.path().join("guest-b1.json");
    fs::write(&guest_m, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
    let (id, state) = session_with(
        &s,
        "ci",
        Some(&m),
        json!({
            "guest_manifest": guest_m, "montero_log": [reg, init, done], "maps_montero": 5,
            "collector": { "written_age_ms": 100, "last_rx_age_ms": 100 },
        }),
    );
    // The session recorded the build it started on and the runtime's identity.
    let (_, rec) = s.q(&["session", "inspect", &id]);
    assert_eq!(rec["result"]["summary"]["build_id"], "b1");
    assert_eq!(rec["result"]["identity"]["instance_build"]["build_id"], "b1");
    assert_eq!(rec["result"]["identity"]["runtime"]["qengine_version"], "0.1.0");
    assert_eq!(rec["result"]["session_env"]["MONTERO_SESSION"], id.as_str());

    let (code, v) = health(
        &s,
        &id,
        &state,
        &[
            "--require",
            "build_identity",
            "--require",
            "mods",
            "--require",
            "ui_responsiveness",
        ],
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(obs(&v, "build_identity")["detail"]["status"], "match");
    assert_eq!(obs(&v, "mods")["detail"]["status"], "verified");
    assert_eq!(obs(&v, "mods")["detail"]["mods"][0]["initialization"], "initialized");
    assert_eq!(obs(&v, "ui_responsiveness")["status"], "ok");
    assert!(obs(&v, "ui_responsiveness")["detail"]["advanced_by"].as_i64().unwrap() > 0);
    assert_eq!(obs(&v, "initialization")["status"], "ok");
    assert_eq!(obs(&v, "deck_activity")["status"], "unsupported");
    let (_, rec) = s.q(&["session", "inspect", &id]);
    assert_eq!(rec["result"]["identity"]["last_check"]["manifest"], "match");

    // A stopped collector is the collector's state, never a stalled UI.
    let set = |guest: Value| fs::write(&state, serde_json::to_vec(&guest).unwrap()).unwrap();
    let base = json!({ "guest_manifest": guest_m, "montero_log": [reg, init, done], "maps_montero": 5 });
    let with = |k: &str, c: Value| {
        let mut g = base.clone();
        g[k] = c;
        g
    };
    set(with("collector", json!({ "stopped": true })));
    let (code, v) = health(&s, &id, &state, &["--require", "ui_responsiveness"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v["error"]["code"], "requirement_unmet");
    let ui = obs(&v, "ui_responsiveness");
    assert_eq!(
        (ui["status"].as_str(), ui["detail"]["reason"].as_str()),
        (Some("unavailable"), Some("collector_stopped"))
    );
    set(with(
        "collector",
        json!({ "written_age_ms": 9000, "last_rx_age_ms": 9000 }),
    ));
    let (_, v) = health(&s, &id, &state, &[]);
    assert_eq!(obs(&v, "ui_responsiveness")["detail"]["reason"], "collector_stalled");
    // A collector that keeps writing with an old sample: the UI is stale.
    set(with(
        "collector",
        json!({ "written_age_ms": 100, "last_rx_age_ms": 9000, "seq": 40 }),
    ));
    let (_, v) = health(&s, &id, &state, &[]);
    assert_eq!(obs(&v, "ui_responsiveness")["status"], "stale");
    // An Engine that exited after the last unit sample: the heartbeat the
    // collector still holds from it is not taken as this moment's.
    set(with("collector", json!({ "written_age_ms": 100 })));
    let mut gone = base.clone();
    gone["collector"] = json!({ "written_age_ms": 100 });
    gone["engine_gone_since_probe"] = json!(true);
    set(gone);
    let (_, v) = health(&s, &id, &state, &[]);
    assert_eq!(obs(&v, "ui_responsiveness")["detail"]["reason"], "no_live_engine");
    assert_eq!(obs(&v, "mods")["detail"]["status"], "inconclusive");
    // Samples from an Engine that has since restarted are discarded.
    set(with("collector", json!({ "generation": { "pid": 7, "start": 1 } })));
    let (_, v) = health(&s, &id, &state, &[]);
    let ui = obs(&v, "ui_responsiveness");
    assert_eq!(ui["status"], "awaiting_first_sample");
    assert_eq!(ui["detail"]["discarded"]["pid"], 7);

    // Another build's manifest in the guest is stale; the same build ID with
    // other contents a mismatch; a digest the manifest does not give a mismatch.
    let mut other = m.clone();
    other["build_id"] = json!("b0");
    let stale = s.root.path().join("guest-b0.json");
    fs::write(&stale, serde_json::to_vec(&other).unwrap()).unwrap();
    set(json!({ "guest_manifest": stale, "montero_log": [reg], "collector": { "written_age_ms": 100 } }));
    let (code, v) = health(&s, &id, &state, &["--require", "build_identity"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(obs(&v, "build_identity")["detail"]["status"], "stale_build_id");
    // Nothing else required is accepted from another build either, the
    // stable-Engine check included.
    for req in [
        &["--require", "ui_responsiveness"][..],
        &["--require-stable-engine"][..],
    ] {
        let (code, v) = health(&s, &id, &state, req);
        assert_eq!(code, 5, "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("not the session's build"),
            "{v}"
        );
    }
    // Below a second, a stale threshold could not be told from the
    // collector's own write interval.
    let (code, v) = health(&s, &id, &state, &["--stale-after", "0.5"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (2, Some("invalid_arguments")),
        "{v}"
    );
    let mut changed = m.clone();
    changed["build"]["profile"] = json!("desktop");
    let mism = s.root.path().join("guest-b1x.json");
    fs::write(&mism, serde_json::to_vec(&changed).unwrap()).unwrap();
    set(
        json!({ "guest_manifest": mism, "montero_log": [reg.replace("sha256=aa", "sha256=bb")],
                "collector": { "written_age_ms": 100 } }),
    );
    let (_, v) = health(&s, &id, &state, &[]);
    assert_eq!(obs(&v, "build_identity")["detail"]["status"], "mismatch");
    assert_eq!(obs(&v, "mods")["status"], "failed");
    assert_eq!(
        obs(&v, "mods")["detail"]["mods"][0]["files"][0]["state"],
        "digest_mismatch"
    );

    // collect: identity.json beside the rest, and quit history tied to the build.
    set(
        json!({ "guest_manifest": guest_m, "montero_log": [reg, init, done], "maps_montero": 5,
                "collector": { "written_age_ms": 100 } }),
    );
    let out = s.root.path().join("out");
    let env = s.with(&[("FAKE_GUEST_STATE", state.to_str().unwrap())]);
    let (code, v) = s.q_env(
        &["collect", &id, "--out", out.to_str().unwrap(), "--timeout", "30"],
        &env,
    );
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["build_id"], "b1");
    assert_eq!(v["result"]["guest_manifest"], "match");
    let ident: Value = serde_json::from_slice(&fs::read(out.join("identity.json")).unwrap()).unwrap();
    assert_eq!(ident["build"]["build_id"], "b1");
    assert_eq!(ident["guest"]["mods"]["status"], "verified");
    assert_eq!(ident["guest"]["ui_responsiveness"]["status"], "ok");
    assert_eq!(ident["runtime"]["at_start"]["launch_profile"], "default");
    let quit: Value = serde_json::from_slice(&fs::read(out.join("quit-reasons.json")).unwrap()).unwrap();
    assert_eq!(quit["build"]["build_id"], "b1");
    assert_eq!(quit["runtime"]["qengine"]["qengine_version"], "0.1.0");
    assert_eq!(quit["coverage"]["firmware"]["launcher_reviewed"], true);
    assert!(quit["coverage"]["gaps"].is_array());
}

#[test]
fn an_uninstrumented_build_reports_its_probes_unsupported() {
    let s = S::new();
    let m = manifest("c1", false);
    let guest_m = s.root.path().join("guest-c1.json");
    fs::write(&guest_m, serde_json::to_vec(&m).unwrap()).unwrap();
    let (id, state) = session_with(
        &s,
        "cimin",
        Some(&m),
        json!({ "guest_manifest": guest_m, "montero_log": null, "maps_montero": 0 }),
    );
    let (code, v) = health(&s, &id, &state, &["--require", "mods"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(obs(&v, "mods")["detail"]["status"], "uninstrumented");
    for n in ["ui_responsiveness", "initialization", "health_collector"] {
        assert_eq!(obs(&v, n)["status"], "unsupported", "{n}");
    }
    assert_eq!(
        obs(&v, "ui_responsiveness")["detail"]["reason"],
        "ci-minimal is the uninstrumented reference"
    );
    // MONTERO found in Engine's maps anyway.
    fs::write(
        &state,
        serde_json::to_vec(&json!({ "guest_manifest": guest_m, "maps_montero": 2 })).unwrap(),
    )
    .unwrap();
    let (code, v) = health(&s, &id, &state, &["--require", "mods"]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(obs(&v, "mods")["detail"]["status"], "mismatch");

    // No manifest at all: unknown, and probes unsupported rather than failed.
    let (id2, state2) = session_with(&s, "old", None, json!({ "maps_montero": 0 }));
    let (code, v) = health(&s, &id2, &state2, &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(obs(&v, "build_identity")["status"], "unsupported");
    assert_eq!(obs(&v, "ui_responsiveness")["status"], "unsupported");
}
