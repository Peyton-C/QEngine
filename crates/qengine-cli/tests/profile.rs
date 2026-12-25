//! Build profiles, MONTERO's override and the overlay, without building
//! anything. build_profile.sh's rules run on their own over a table of cases;
//! the real new_instance.sh runs as far as its plan against fixture instances
//! whose rootfs is a directory a stand-in debugfs reads; and the rootfs steps
//! run over scratch directories laid out like a rootfs.

mod common;

use common::{S, repo};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const OUTPUTS: &[&str] = &[
    "BUILD_PROFILE",
    "BUILD_PROFILE_SOURCE",
    "MONTERO_OVERRIDE",
    "MONTERO_OVERRIDE_SOURCE",
    "RECORD_OVERRIDE",
    "MONTERO_REQUESTED",
    "MONTERO_SOURCE",
    "MONTERO",
    "MONTERO_UNAVAILABLE_REASON",
    "CI_MODS",
    "INSTALLED_MODS",
    "MONTERO_MODS_LIST",
    "MONTERO_MODS_DIR",
    "MONTERO_MODS_ONLY",
    "HEALTH_PROBES",
    "SETTINGS_ENTRY",
    "PLAN_ERROR_CODE",
    "PLAN_WARNINGS",
];

/// build_profile.sh's two calls, under the shell new_instance.sh runs in, with
/// `inputs` as its variables. MONTERO_CAPABLE defaults to 1, ENGINE_BUILDER
/// to 1, ENGINE_RELEASE to 5.3.0 and MODS_ROOT to the checkout's mods.
fn resolve(inputs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let script = repo().join("scripts/build_scripts/build_profile.sh");
    let mut env: BTreeMap<String, String> = [
        ("MONTERO_CAPABLE", "1"),
        ("ENGINE_BUILDER", "1"),
        ("ENGINE_RELEASE", "5.3.0"),
        ("MODS_ROOT", &repo().join("shims/montero/mods").display().to_string()),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    for (k, v) in inputs {
        env.insert(k.to_string(), v.to_string());
    }
    let body = format!(
        r#"set -eu
. "$1"
rc=0
if resolve_build_profile; then finish_build_plan || rc=$?; else rc=$?; fi
echo "rc=$rc"
for k in {}; do eval "v=\"\${{$k:-}}\""; printf '%s=%s\n' "$k" "$v" | tr '\n' '|'; echo; done"#,
        OUTPUTS.join(" ")
    );
    let out = Command::new("/bin/bash")
        .arg("-c")
        .arg(body)
        .arg("bash")
        .arg(&script)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(&env)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|l| {
            let l = l.trim_end_matches('|');
            l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// The migration and precedence table, case by case: the inputs, then what
/// must come out. `E` is PLAN_ERROR_CODE and `W` a word the warnings carry.
#[test]
fn precedence_and_migration_table() {
    const APP: (&str, &str) = ("HEALTH_PROBE_KIND", "app");
    const NO_MONTERO: (&str, &str) = ("MONTERO_CAPABLE", "0");
    const OLD_LIBC: (&str, &str) = (
        "APP_PROBE_UNAVAILABLE",
        "this rootfs has glibc 2.32 and the health probe needs 2.34",
    );
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a [(&'a str, &'a str)]);
    let cases: &[Case] = &[
        // New instances.
        (
            "unprofiled default",
            &[],
            &[
                ("rc", "0"),
                ("BUILD_PROFILE", ""),
                ("MONTERO_OVERRIDE", "auto"),
                ("MONTERO_OVERRIDE_SOURCE", "default"),
                ("RECORD_OVERRIDE", "0"),
                ("MONTERO_SOURCE", "builder"),
                ("MONTERO", "0"),
            ],
        ),
        (
            "unprofiled --montero",
            &[("ARG_MONTERO", "on")],
            &[
                ("MONTERO_OVERRIDE_SOURCE", "argument"),
                ("RECORD_OVERRIDE", "1"),
                ("MONTERO_SOURCE", "override"),
                ("MONTERO", "1"),
                ("MONTERO_MODS_LIST", "all"),
                ("INSTALLED_MODS", "flx10"),
                ("MONTERO_MODS_DIR", "/root/montero/mods"),
                ("MONTERO_MODS_ONLY", "0"),
            ],
        ),
        (
            "desktop",
            &[("ARG_PROFILE", "desktop")],
            &[
                ("BUILD_PROFILE_SOURCE", "argument"),
                ("MONTERO_OVERRIDE", "auto"),
                ("RECORD_OVERRIDE", "1"),
                ("MONTERO_SOURCE", "profile"),
                ("MONTERO", "1"),
                ("INSTALLED_MODS", "flx10 qengine-health qengine-settings"),
                ("MONTERO_MODS_LIST", "flx10 qengine-health qengine-settings"),
                ("HEALTH_PROBES", "effective"),
                ("SETTINGS_ENTRY", "effective"),
            ],
        ),
        (
            "desktop on a release the Settings entry is not fitted to",
            &[("ARG_PROFILE", "desktop"), ("ENGINE_RELEASE", "5.1.0")],
            &[
                ("INSTALLED_MODS", "flx10 qengine-health"),
                ("HEALTH_PROBES", "effective"),
                ("SETTINGS_ENTRY", "unsupported"),
                ("W", "fitted to Engine 5.3.0"),
            ],
        ),
        (
            "desktop --no-montero disables the probe and the entry",
            &[("ARG_PROFILE", "desktop"), ("ARG_MONTERO", "off")],
            &[
                ("MONTERO", "0"),
                ("INSTALLED_MODS", ""),
                ("HEALTH_PROBES", "disabled"),
                ("SETTINGS_ENTRY", "disabled"),
            ],
        ),
        (
            "desktop on a target without Qt 6 leaves MONTERO out",
            &[
                ("ARG_PROFILE", "desktop"),
                ("MONTERO_CAPABLE", "0"),
                ("MONTERO_UNAVAILABLE", "Qt 5"),
            ],
            &[
                ("rc", "0"),
                ("MONTERO_REQUESTED", "1"),
                ("MONTERO", "0"),
                ("MONTERO_UNAVAILABLE_REASON", "Qt 5"),
                ("HEALTH_PROBES", "unsupported"),
                ("SETTINGS_ENTRY", "unsupported"),
                ("W", "left out"),
            ],
        ),
        (
            "explicit --montero on a target without Qt 6 is refused",
            &[
                ("ARG_PROFILE", "desktop"),
                ("ARG_MONTERO", "on"),
                ("MONTERO_CAPABLE", "0"),
                ("MONTERO_UNAVAILABLE", "Qt 5"),
            ],
            &[("rc", "1"), ("E", "montero_unsupported")],
        ),
        (
            "ci fails its preflight without MONTERO",
            &[("ARG_PROFILE", "ci"), ("MONTERO_CAPABLE", "0")],
            &[("rc", "1"), ("E", "instrumentation_unavailable")],
        ),
        (
            "ci with no mods: its probe alone, in a directory of its own",
            &[("ARG_PROFILE", "ci")],
            &[
                ("MONTERO", "1"),
                ("CI_MODS", ""),
                ("MONTERO_MODS_LIST", "qengine-health"),
                ("INSTALLED_MODS", "qengine-health"),
                ("MONTERO_MODS_DIR", "/usr/share/qengine/montero-mods"),
                ("MONTERO_MODS_ONLY", "1"),
                ("HEALTH_PROBES", "effective"),
                ("SETTINGS_ENTRY", "not_requested"),
            ],
        ),
        (
            "ci with the mods asked for",
            &[("ARG_PROFILE", "ci"), ("ARG_MODS_GIVEN", "1"), ("ARG_MODS", "flx10")],
            &[
                ("CI_MODS", "flx10"),
                ("MONTERO_MODS_LIST", "flx10 qengine-health"),
                ("INSTALLED_MODS", "flx10 qengine-health"),
            ],
        ),
        (
            "ci opts in to the Settings entry through --mods",
            &[
                ("ARG_PROFILE", "ci"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", "qengine-settings"),
            ],
            &[
                ("INSTALLED_MODS", "qengine-health qengine-settings"),
                ("SETTINGS_ENTRY", "effective"),
            ],
        ),
        (
            "ci asking for the Settings entry where it is not fitted is refused",
            &[
                ("ARG_PROFILE", "ci"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", "qengine-settings"),
                ("ENGINE_RELEASE", "5.1.0"),
            ],
            &[("rc", "1"), ("E", "settings_unsupported")],
        ),
        (
            "ci --no-montero",
            &[("ARG_PROFILE", "ci"), ("ARG_MONTERO", "off")],
            &[("rc", "1"), ("E", "ci_needs_montero")],
        ),
        (
            "ci-minimal",
            &[("ARG_PROFILE", "ci-minimal")],
            &[
                ("rc", "0"),
                ("MONTERO", "0"),
                ("MONTERO_SOURCE", "profile"),
                ("HEALTH_PROBES", "not_requested"),
                ("SETTINGS_ENTRY", "not_requested"),
            ],
        ),
        (
            "ci-minimal --montero",
            &[("ARG_PROFILE", "ci-minimal"), ("ARG_MONTERO", "on")],
            &[("rc", "1"), ("E", "ci_minimal_instrumented")],
        ),
        (
            "minimal --montero: the loader alone",
            &[("ARG_PROFILE", "minimal"), ("ARG_MONTERO", "on")],
            &[
                ("MONTERO", "1"),
                ("MONTERO_MODS_LIST", ""),
                ("INSTALLED_MODS", ""),
                ("MONTERO_MODS_DIR", "/root/montero/mods"),
            ],
        ),
        (
            "minimal",
            &[("ARG_PROFILE", "minimal")],
            &[("MONTERO", "0"), ("MONTERO_SOURCE", "profile")],
        ),
        (
            "--mods without ci",
            &[("ARG_MODS_GIVEN", "1"), ("ARG_MODS", "flx10")],
            &[("rc", "1"), ("E", "mods_need_ci")],
        ),
        (
            "an unknown mod",
            &[
                ("ARG_PROFILE", "ci"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", "flx10,nope"),
            ],
            &[("rc", "1"), ("E", "unknown_mod")],
        ),
        (
            "an unknown profile",
            &[("ARG_PROFILE", "boot")],
            &[("rc", "1"), ("E", "unknown_profile")],
        ),
        (
            "not an Engine builder, unprofiled",
            &[("ENGINE_BUILDER", "0")],
            &[("rc", "0"), ("MONTERO", "0")],
        ),
        (
            "not an Engine builder, --montero",
            &[("ENGINE_BUILDER", "0"), ("ARG_MONTERO", "on")],
            &[("rc", "1"), ("E", "montero_unsupported")],
        ),
        (
            "not an Engine builder, desktop",
            &[("ENGINE_BUILDER", "0"), ("ARG_PROFILE", "desktop")],
            &[
                ("rc", "0"),
                ("MONTERO", "0"),
                (
                    "MONTERO_UNAVAILABLE_REASON",
                    "this firmware is not built by an Engine builder",
                ),
            ],
        ),
        // Instances from before profiles: MONTERO alone.
        (
            "old MONTERO=1, plain rebuild keeps it and writes no override",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "1")],
            &[
                ("MONTERO_OVERRIDE", "on"),
                ("MONTERO_OVERRIDE_SOURCE", "legacy"),
                ("RECORD_OVERRIDE", "0"),
                ("MONTERO", "1"),
                ("PLAN_WARNINGS", ""),
            ],
        ),
        (
            "old MONTERO=0, plain rebuild",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "0")],
            &[
                ("MONTERO_OVERRIDE", "auto"),
                ("MONTERO_OVERRIDE_SOURCE", "legacy"),
                ("RECORD_OVERRIDE", "0"),
                ("MONTERO_SOURCE", "builder"),
                ("MONTERO", "0"),
                ("PLAN_WARNINGS", ""),
            ],
        ),
        (
            "old MONTERO=1, first profile: on",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "1"), ("ARG_PROFILE", "minimal")],
            &[
                ("MONTERO_OVERRIDE", "on"),
                ("MONTERO_OVERRIDE_SOURCE", "migrated"),
                ("RECORD_OVERRIDE", "1"),
                ("MONTERO_SOURCE", "override"),
                ("MONTERO", "1"),
                ("W", "kept as the override on"),
            ],
        ),
        (
            "old MONTERO=0, first profile: auto, with the warning",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "0"), ("ARG_PROFILE", "desktop")],
            &[
                ("MONTERO_OVERRIDE", "auto"),
                ("MONTERO_OVERRIDE_SOURCE", "migrated"),
                ("MONTERO_SOURCE", "profile"),
                ("MONTERO", "1"),
                ("W", "cannot be told from the old default"),
            ],
        ),
        (
            "old MONTERO=0, first profile with --no-montero keeps it off",
            &[
                ("REC_EXISTS", "1"),
                ("REC_MONTERO", "0"),
                ("ARG_PROFILE", "desktop"),
                ("ARG_MONTERO", "off"),
            ],
            &[
                ("MONTERO_OVERRIDE", "off"),
                ("MONTERO_OVERRIDE_SOURCE", "argument"),
                ("MONTERO", "0"),
                ("PLAN_WARNINGS", ""),
            ],
        ),
        (
            "old MONTERO=1 to ci-minimal is refused, whatever the label says",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "1"), ("ARG_PROFILE", "ci-minimal")],
            &[("rc", "1"), ("E", "ci_minimal_instrumented")],
        ),
        (
            "old MONTERO=1 on a target that cannot take it",
            &[("REC_EXISTS", "1"), ("REC_MONTERO", "1"), ("MONTERO_CAPABLE", "0")],
            &[("rc", "1"), ("E", "montero_unsupported")],
        ),
        // Profiled instances: a profile change drops the old default and keeps
        // an override.
        (
            "desktop's default goes with it",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "desktop"),
                ("REC_OVERRIDE", "auto"),
                ("REC_MONTERO", "1"),
                ("ARG_PROFILE", "minimal"),
            ],
            &[
                ("MONTERO_OVERRIDE", "auto"),
                ("MONTERO_OVERRIDE_SOURCE", "instance"),
                ("MONTERO_SOURCE", "profile"),
                ("MONTERO", "0"),
            ],
        ),
        (
            "an override stays across a profile change",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "minimal"),
                ("REC_OVERRIDE", "on"),
                ("REC_MONTERO", "1"),
                ("ARG_PROFILE", "desktop"),
            ],
            &[
                ("MONTERO_OVERRIDE", "on"),
                ("MONTERO_OVERRIDE_SOURCE", "instance"),
                ("MONTERO_SOURCE", "override"),
                ("MONTERO", "1"),
            ],
        ),
        (
            "an off override stays and ci refuses it",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "desktop"),
                ("REC_OVERRIDE", "off"),
                ("REC_MONTERO", "0"),
                ("ARG_PROFILE", "ci"),
            ],
            &[("rc", "1"), ("E", "ci_needs_montero")],
        ),
        (
            "--montero-auto drops the override",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "desktop"),
                ("REC_OVERRIDE", "off"),
                ("REC_MONTERO", "0"),
                ("ARG_MONTERO", "auto"),
            ],
            &[
                ("MONTERO_OVERRIDE", "auto"),
                ("MONTERO_OVERRIDE_SOURCE", "argument"),
                ("MONTERO_SOURCE", "profile"),
                ("MONTERO", "1"),
            ],
        ),
        (
            "the profile is kept by a plain rebuild",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "ci-minimal"),
                ("REC_OVERRIDE", "auto"),
                ("REC_MONTERO", "0"),
            ],
            &[
                ("BUILD_PROFILE", "ci-minimal"),
                ("BUILD_PROFILE_SOURCE", "instance"),
                ("MONTERO", "0"),
            ],
        ),
        (
            "ci keeps its mods",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "ci"),
                ("REC_OVERRIDE", "auto"),
                ("REC_MONTERO", "1"),
                ("REC_CI_MODS", "flx10"),
            ],
            &[("CI_MODS", "flx10"), ("INSTALLED_MODS", "flx10 qengine-health")],
        ),
        (
            "ci's mods go when the profile does",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "ci"),
                ("REC_OVERRIDE", "auto"),
                ("REC_MONTERO", "1"),
                ("REC_CI_MODS", "flx10"),
                ("ARG_PROFILE", "desktop"),
            ],
            &[("CI_MODS", ""), ("MONTERO_MODS_ONLY", "0"), ("W", "is dropped")],
        ),
        (
            "--mods '' asks for none",
            &[
                ("REC_EXISTS", "1"),
                ("REC_PROFILE", "ci"),
                ("REC_OVERRIDE", "auto"),
                ("REC_MONTERO", "1"),
                ("REC_CI_MODS", "flx10"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", ""),
            ],
            &[("CI_MODS", ""), ("INSTALLED_MODS", "qengine-health")],
        ),
        // MPC, Force and MPC Sample, whose probe is preloaded and needs no MONTERO.
        (
            "MPC as ci has its probe alone",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "ci")],
            &[
                ("MONTERO", "0"),
                ("HEALTH_PROBES", "effective"),
                ("SETTINGS_ENTRY", "not_requested"),
                ("INSTALLED_MODS", ""),
                ("PLAN_WARNINGS", ""),
            ],
        ),
        (
            "MPC as desktop has it too",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "desktop")],
            &[
                ("MONTERO", "0"),
                ("HEALTH_PROBES", "effective"),
                ("SETTINGS_ENTRY", "unsupported"),
            ],
        ),
        (
            "turning MONTERO off takes nothing from an MPC ci build",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "ci"), ("ARG_MONTERO", "off")],
            &[("MONTERO_OVERRIDE", "off"), ("HEALTH_PROBES", "effective")],
        ),
        (
            "MPC as ci with MONTERO asked for",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "ci"), ("ARG_MONTERO", "on")],
            &[("rc", "1"), ("E", "montero_unsupported")],
        ),
        (
            "MPC as ci with mods",
            &[
                APP,
                NO_MONTERO,
                ("ARG_PROFILE", "ci"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", "flx10"),
            ],
            &[("rc", "1"), ("E", "mods_unsupported")],
        ),
        (
            "MPC as ci with no mods, said out loud",
            &[
                APP,
                NO_MONTERO,
                ("ARG_PROFILE", "ci"),
                ("ARG_MODS_GIVEN", "1"),
                ("ARG_MODS", ""),
            ],
            &[("HEALTH_PROBES", "effective"), ("INSTALLED_MODS", "")],
        ),
        (
            "MPC as ci-minimal",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "ci-minimal")],
            &[("MONTERO", "0"), ("HEALTH_PROBES", "not_requested")],
        ),
        (
            "MPC as minimal",
            &[APP, NO_MONTERO, ("ARG_PROFILE", "minimal")],
            &[("HEALTH_PROBES", "not_requested")],
        ),
        (
            "MPC with no profile",
            &[APP, NO_MONTERO],
            &[("BUILD_PROFILE", ""), ("HEALTH_PROBES", "not_requested")],
        ),
        (
            "MPC 2.x as ci, whose libc is too old",
            &[APP, NO_MONTERO, OLD_LIBC, ("ARG_PROFILE", "ci")],
            &[("rc", "1"), ("E", "instrumentation_unavailable")],
        ),
        (
            "MPC 2.x as desktop goes without, and says so",
            &[APP, NO_MONTERO, OLD_LIBC, ("ARG_PROFILE", "desktop")],
            &[("HEALTH_PROBES", "unsupported"), ("W", "glibc 2.32")],
        ),
    ];
    for (name, inputs, want) in cases {
        let got = resolve(inputs);
        for (k, v) in *want {
            match *k {
                "E" => assert_eq!(got["PLAN_ERROR_CODE"], *v, "{name}: {got:?}"),
                "W" => assert!(
                    got["PLAN_WARNINGS"].contains(v),
                    "{name}: warnings {:?}",
                    got["PLAN_WARNINGS"]
                ),
                k => assert_eq!(got.get(k).map(String::as_str), Some(*v), "{name}: {k} in {got:?}"),
            }
        }
        if !want.iter().any(|(k, _)| *k == "rc") {
            assert_eq!(got["rc"], "0", "{name}: {got:?}");
        }
    }
}

/// A scratch root that runs the real new_instance.sh as far as its plan.
struct P {
    s: S,
}

const SCRIPTS: &[&str] = &[
    "new_instance.sh",
    "build_job.sh",
    "cancel_build.sh",
    "extract_rootfs.sh",
    "build_profile.sh",
    "build_info.sh",
    "build_info.py",
    "detect_guest.sh",
    "overlay.py",
    "internal_drive.sh",
];

impl P {
    fn new() -> P {
        let s = S::new();
        let root = s.root.path();
        let real = repo().join("scripts/build_scripts");
        for f in SCRIPTS {
            fs::copy(real.join(f), root.join("scripts/build_scripts").join(f)).unwrap();
        }
        for m in ["flx10", "qengine-health", "qengine-settings"] {
            let mods = root.join("shims/montero/mods").join(m);
            fs::create_dir_all(&mods).unwrap();
            for e in fs::read_dir(repo().join("shims/montero/mods").join(m)).unwrap() {
                let e = e.unwrap();
                fs::copy(e.path(), mods.join(e.file_name())).unwrap();
            }
        }
        let debugfs = root.join("bin/debugfs");
        fs::copy(repo().join("crates/qengine-cli/tests/support/debugfs"), &debugfs).unwrap();
        fs::set_permissions(&debugfs, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("fw.img"), b"firmware\n").unwrap();
        P { s }
    }

    fn root(&self) -> PathBuf {
        self.s.root.path()
    }

    /// The modern-arm64 fixture, MONTERO=1, with a rootfs of `qt` and the
    /// given extra instance.env lines in place of its MONTERO line.
    fn instance(&self, name: &str, qt: &str, record: &str) -> PathBuf {
        self.s.root.add_fixture("modern-arm64", name);
        let dir = self.s.root.instance_dir(name);
        let env = dir.join("instance.env");
        let text = fs::read_to_string(&env).unwrap().replace("MONTERO=1\n", record);
        fs::write(&env, text).unwrap();
        let tree = dir.join("rootfs.img.tree");
        for d in ["lib", "usr/lib", "usr/Engine/Scripts"] {
            fs::create_dir_all(tree.join(d)).unwrap();
        }
        fs::write(tree.join("lib/ld-linux-aarch64.so.1"), b"").unwrap();
        if qt.starts_with('6') {
            fs::write(tree.join(format!("usr/lib/libQt6Core.so.{qt}")), b"").unwrap();
            fs::write(
                tree.join("usr/Engine/Scripts/publish_manifest.yml"),
                "version: 1\nrelease:\n  version: 5.3.0\n  commit: df4eb4ab4688\n",
            )
            .unwrap();
            fs::write(tree.join("usr/Engine/Engine"), b"\x7fELF").unwrap();
        } else {
            fs::write(tree.join(format!("usr/lib/libQt5Core.so.{qt}")), b"").unwrap();
            fs::write(tree.join("usr/Engine/Engine"), b"\x7fELF\0\x014.3.4.8e09db28ef\0\x02").unwrap();
        }
        dir
    }

    /// An MPC instance of `code` on `arch`, with the given extra instance.env lines.
    fn mpc(&self, name: &str, code: &str, arch: &str, record: &str) -> PathBuf {
        self.s.root.add_fixture("mpc-sample", name);
        let dir = self.s.root.instance_dir(name);
        let env = dir.join("instance.env");
        let text = fs::read_to_string(&env)
            .unwrap()
            .replace("DEVICE=mpc-sample\n", "DEVICE=mpc\n")
            .replace("PRODUCT_CODE=AC50\n", &format!("PRODUCT_CODE={code}\n"))
            .replace("arm64", arch);
        fs::write(&env, format!("{text}{record}")).unwrap();
        let tree = dir.join("rootfs.img.tree");
        let ld = match arch {
            "arm64" => "ld-linux-aarch64.so.1",
            _ => "ld-linux-armhf.so.3",
        };
        fs::create_dir_all(tree.join("lib")).unwrap();
        fs::create_dir_all(tree.join("usr/bin")).unwrap();
        fs::write(tree.join("lib").join(ld), b"").unwrap();
        fs::write(tree.join("usr/bin/MPC"), b"\x7fELF").unwrap();
        dir
    }

    fn q(&self, args: &[&str]) -> (i32, Value) {
        self.s.q(args)
    }

    fn plan(&self, name: &str, extra: &[&str]) -> (i32, Value) {
        let fw = self.root().join("fw.img").display().to_string();
        let mut args = vec!["build", name, "--firmware", &fw, "--dry-run"];
        args.extend_from_slice(extra);
        self.q(&args)
    }
}

const DESKTOP: &str = "MONTERO=1\nBUILD_PROFILE=desktop\nMONTERO_OVERRIDE=auto\nMONTERO_SOURCE=profile\n\
    MONTERO_UNAVAILABLE=''\nGUEST_QT=6.7.2\nENGINE_RELEASE=5.3.0\n\
    INSTALLED_MODS=flx10\\ qengine-health\\ qengine-settings\nMONTERO_MODS_DIR=/root/montero/mods\n\
    HEALTH_PROBES=effective\nSETTINGS_ENTRY=effective\nOVERLAY=''\nOVERLAY_DIGEST=\n";

#[test]
fn dry_run_reports_the_plan_and_changes_nothing() {
    let p = P::new();
    let dir = p.instance("old", "6.7.2", "MONTERO=1\n");
    let before = common::snapshot(&dir);
    let (code, v) = p.plan("old", &[]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(v["operation"], "build.plan");
    assert_eq!(r["profile"]["value"], Value::Null);
    assert_eq!(r["montero"]["effective"], true);
    assert_eq!(r["montero"]["override"]["source"], "legacy");
    assert_eq!(r["target"]["qt"], "6.7.2");
    assert_eq!(r["target"]["engine_release"], "5.3.0");
    assert_eq!(r["mods"]["installed"][0], "flx10");
    assert_eq!(r["rebuilds_rootfs"], false);
    assert_eq!(common::snapshot(&dir), before, "a dry run wrote into the instance");
    // No lock taken, no build directory left.
    assert!(!dir.join(".run.lock").exists());
    let builds = p.root().join("build/builds");
    assert!(!builds.exists() || fs::read_dir(&builds).unwrap().next().is_none());

    // Run by hand inside another build's environment, a dry run leaves that
    // build's workspace alone.
    let other = p.root().join("build/builds/otherbuild1");
    fs::create_dir_all(other.join("work")).unwrap();
    fs::write(other.join("work/keep"), b"x").unwrap();
    let out = Command::new(p.root().join("scripts/build_scripts/new_instance.sh"))
        .args(["--name", "old", "--firmware"])
        .arg(p.root().join("fw.img"))
        .arg("--dry-run")
        .env_clear()
        .envs(p.s.root.base_env())
        .env("QENGINE_BUILD_ID", "otherbuild1")
        .env("QENGINE_BUILD_DIR", &other)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(other.join("work/keep").exists());
    fs::remove_dir_all(&other).unwrap();

    // Selecting a profile on a kept rootfs that would change it needs --force.
    let (code, v) = p.plan("old", &["--profile", "desktop"]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["error"]["code"], "rebuild_required");
    let plan = &v["error"]["details"]["plan"];
    assert_eq!(plan["profile"]["value"], "desktop");
    assert_eq!(plan["montero"]["override"]["source"], "migrated");
    assert!(
        plan["warnings"][0]
            .as_str()
            .unwrap()
            .contains("kept as the override on")
    );
    assert_eq!(common::snapshot(&dir), before);
}

#[test]
fn dry_run_and_inspect_agree_on_a_profiled_instance() {
    let p = P::new();
    p.instance("desk", "6.7.2", DESKTOP);
    let (code, v) = p.plan("desk", &[]);
    assert_eq!(code, 0, "{v}");
    let planned = &v["result"];
    let (code, v) = p.q(&["inspect", "desk", "--no-host-probe"]);
    assert_eq!(code, 0, "{v}");
    let inspected = &v["result"]["build"]["plan"];
    for path in [
        &["profile", "value"][..],
        &["montero", "effective"],
        &["montero", "source"],
        &["montero", "override", "value"],
        &["target", "qt"],
        &["target", "engine_release"],
        &["mods", "installed"],
        &["mods", "directory"],
        &["features"],
    ] {
        let get = |v: &Value| path.iter().fold(v.clone(), |v, k| v[*k].clone());
        assert_eq!(get(planned), get(inspected), "{path:?}");
    }
    assert_eq!(planned["profile"]["source"], "instance");
    // The plan's keys are build records, not unknown keys.
    let config = v["result"]["config"].as_array().unwrap();
    for key in ["BUILD_PROFILE", "MONTERO_OVERRIDE", "INSTALLED_MODS", "OVERLAY_DIGEST"] {
        let k = config.iter().find(|c| c["key"] == key).unwrap();
        assert_eq!(k["kind"], "record", "{key}");
    }
    // A change of profile on the kept rootfs: the old default goes.
    let (code, v) = p.plan("desk", &["--profile", "minimal"]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["error"]["details"]["plan"]["montero"]["effective"], false);
}

#[test]
fn a_kept_rootfs_without_a_record_is_not_relabelled() {
    let p = P::new();
    let dir = p.instance("bare", "6.7.2", "MONTERO=0\n");
    fs::remove_file(dir.join("instance.env")).unwrap();
    let fw = p.root().join("fw.img").display().to_string();
    let (code, v) = p.q(&["build", "bare", "--firmware", &fw, "--device", "engine", "--dry-run"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = p.q(&[
        "build",
        "bare",
        "--firmware",
        &fw,
        "--device",
        "engine",
        "--profile",
        "ci-minimal",
        "--dry-run",
    ]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["error"]["code"], "rebuild_required");
}

#[test]
fn unsupported_requests_are_refused() {
    let p = P::new();
    p.instance("qt5", "5.15.2", "MONTERO=0\n");
    let (code, v) = p.plan("qt5", &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["target"]["qt"], "5.15.2");
    assert_eq!(v["result"]["target"]["engine_release"], "4.3.4");

    let (code, v) = p.plan("qt5", &["--montero"]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["error"]["code"], "montero_unsupported");
    assert!(v["error"]["message"].as_str().unwrap().contains("Qt 5.15.2"));

    let (code, v) = p.plan("qt5", &["--profile", "ci"]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["error"]["code"], "instrumentation_unavailable");

    let (code, v) = p.plan("qt5", &["--profile", "ci-minimal", "--montero"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "ci_minimal_instrumented");

    let (code, v) = p.plan("qt5", &["--mods", "flx10"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "mods_need_ci");

    // Checked before new_instance.sh runs.
    let (code, v) = p.plan("qt5", &["--profile", "boot"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "unknown_profile");
    assert!(v["error"]["message"].as_str().unwrap().contains("launch profile"));

    // desktop on Qt 5: MONTERO reported unavailable, the profile still applies.
    let (code, v) = p.plan("qt5", &["--profile", "desktop"]);
    assert_eq!(code, 4, "the kept rootfs would change profile: {v}");
    let plan = &v["error"]["details"]["plan"];
    assert_eq!(plan["montero"]["requested"], true);
    assert_eq!(plan["montero"]["effective"], false);
    assert!(plan["montero"]["unavailable"].as_str().unwrap().contains("needs Qt 6"));
    assert_eq!(plan["features"][0]["state"], "unsupported");
    assert!(
        plan["features"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("needs MONTERO, and this rootfs has Qt 5")
    );

    // An instance that asked for MONTERO off is reported so, though its target
    // could not have taken it anyway.
    p.instance(
        "qt5off",
        "5.15.2",
        "MONTERO=0\nBUILD_PROFILE=desktop\nMONTERO_OVERRIDE=off\nMONTERO_REQUESTED=0\nMONTERO_SOURCE=override\n\
         MONTERO_UNAVAILABLE=Qt\\ 5\nGUEST_QT=5.15.2\nENGINE_RELEASE=4.3.4\nINSTALLED_MODS=''\nMONTERO_MODS_DIR=\n\
         OVERLAY=''\nOVERLAY_DIGEST=\n",
    );
    let (code, v) = p.plan("qt5off", &[]);
    assert_eq!(code, 0, "{v}");
    let (_, i) = p.q(&["inspect", "qt5off", "--no-host-probe"]);
    assert_eq!(v["result"]["montero"]["requested"], false);
    assert_eq!(i["result"]["build"]["plan"]["montero"]["requested"], false);
}

#[test]
fn a_refused_build_fails_before_anything_is_built() {
    let p = P::new();
    let dir = p.instance("ref", "6.7.2", DESKTOP);
    let before = common::snapshot(&dir);
    let fw = p.root().join("fw.img").display().to_string();
    let (code, v) = p.q(&[
        "build",
        "ref",
        "--firmware",
        &fw,
        "--profile",
        "ci-minimal",
        "--montero",
        "--wait",
        "--timeout",
        "60",
    ]);
    assert_eq!(code, 5, "{v}");
    assert_eq!(v["error"]["code"], "build_failed");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("uninstrumented reference"),
        "{v}"
    );
    let id = v["id"].as_str().unwrap();
    // The plan it refused is in the build's record.
    let (_, b) = p.q(&["build", "inspect", id]);
    assert_eq!(
        b["result"]["observed"]["plan"]["error"]["code"],
        "ci_minimal_instrumented"
    );
    assert_eq!(
        b["result"]["observed"]["resources"]["containers"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );
    let mut after = common::snapshot(&dir);
    after.remove(&dir.join(".run.lock"));
    assert_eq!(after, before);
}

/// The real new_instance.sh, by hand and through the CLI: what would replace an
/// image under a layer or a snapshot is refused before anything is extracted.
#[test]
fn a_rebuild_under_layers_is_refused() {
    let p = P::new();
    let dir = p.instance("dep", "6.7.2", DESKTOP);
    let build = p.root().join("build");
    for d in ["layers/dep/work", "layers/dep/.gone-x-old", "snapshots/dep/ready"] {
        fs::create_dir_all(build.join(d)).unwrap();
    }
    let by_hand = |args: &[&str]| {
        let out = Command::new(p.root().join("scripts/build_scripts/new_instance.sh"))
            .args(["--name", "dep", "--firmware"])
            .arg(p.root().join("fw.img"))
            .args(args)
            .env_clear()
            .envs(p.s.root.base_env())
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let before = common::snapshot(&dir);
    let same = || {
        let mut now = common::snapshot(&dir);
        now.remove(&dir.join(".run.lock"));
        assert_eq!(now, before, "a refused build changed the instance");
        assert!(build.join("layers/dep/work").exists() && build.join("snapshots/dep/ready").exists());
    };
    let (ok, said) = by_hand(&["--force"]);
    assert!(!ok);
    assert!(
        said.contains("dep has layers (work) and snapshots (ready)") && said.contains("--remove-dependents"),
        "{said}"
    );
    same();
    // One that cannot be listed may hold any number. Root can list it.
    let locked_up = build.join("layers/dep");
    let mode = |m| fs::set_permissions(&locked_up, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    mode(0o300);
    if fs::read_dir(&locked_up).is_err() {
        let (ok, said) = by_hand(&["--force", "--remove-dependents"]);
        assert!(!ok && said.contains("cannot be listed"), "{said}");
        mode(0o700);
        same();
    }
    mode(0o700);
    let fw = p.root().join("fw.img").display().to_string();
    let (code, v) = p.q(&["build", "dep", "--firmware", &fw, "--force"]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (4, Some("dependents_exist")),
        "{v}"
    );
    assert_eq!(v["error"]["details"]["layers"], serde_json::json!(["work"]));
    assert_eq!(v["error"]["details"]["snapshots"], serde_json::json!(["ready"]));
    same();

    // The plan names them, whether or not the build would take them. A build
    // that keeps every image may go on, one that makes a disk may not.
    let (code, v) = p.plan("dep", &[]);
    assert_eq!(v["result"]["dependents"]["layers"], serde_json::json!(["work"]), "{v}");
    assert_eq!((code, &v["result"]["rebuilds_rootfs"]), (0, &Value::Bool(false)), "{v}");
    fs::remove_file(dir.join("data_disk.img")).unwrap();
    let (ok, said) = by_hand(&[]);
    assert!(!ok && said.contains("--remove-dependents"), "{said}");
    let (code, v) = p.q(&["build", "dep", "--firmware", &fw]);
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (4, Some("dependents_exist")),
        "{v}"
    );
}

/// new_instance.sh's own commit takes the dependents with the image under them,
/// and only then. A session on one of them keeps every build out before that.
#[test]
fn a_commit_takes_the_dependents_along() {
    use std::os::fd::AsRawFd;
    let p = P::new();
    let dir = p.instance("dep", "6.7.2", DESKTOP);
    let build = p.root().join("build");
    let fw = p.root().join("fw.img").display().to_string();
    for d in ["layers/dep/work", "layers/other/work", "snapshots/dep/ready"] {
        fs::create_dir_all(build.join(d)).unwrap();
        fs::write(build.join(d).join("f"), "x").unwrap();
    }
    let lock = fs::File::create(dir.join(".run.lock")).unwrap();
    // SAFETY: flock on an open descriptor, shared as a session on a layer has it.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH) }, 0);
    let args = ["dep", "--firmware", &fw, "--force", "--remove-dependents"];
    let (code, v) = p.q(&[&["build"], &args[..]].concat());
    assert_eq!((code, v["error"]["code"].as_str()), (4, Some("instance_busy")), "{v}");
    let out = Command::new(p.root().join("scripts/build_scripts/new_instance.sh"))
        .arg("--name")
        .args(args)
        .env_clear()
        .envs(p.s.root.base_env())
        .output()
        .unwrap();
    assert!(!out.status.success(), "a build ran beside a session");
    drop(lock);
    assert!(build.join("layers/dep/work/f").exists() && build.join("snapshots/dep/ready/f").exists());

    let commit = |new_data: &str| {
        let out = Command::new("/bin/bash")
            .args(["-euc", "eval \"$(sed -n '/^reject_plan() {/,/^}/p; /^write_plan() {/,/^}/p; /^disk_wanted() {/,/^}/p; /^check_new_disks() {/,/^}/p; /^DEPENDENTS_GONE=()/,/^}/p; /^for _d in ..DEPENDENTS_GONE/,/^done/p' \"$1\" | sed 's/^for _d in ..DEPENDENTS_GONE/check_new_disks; commit_disks; &/')\"", "sh"])
            .arg(repo().join("scripts/build_scripts/new_instance.sh"))
            .env("REPO_ROOT", p.root())
            .env("PLAN_FILE", p.root().join("plan.env"))
            .env("DRY_RUN", "0")
            .env("NAME", "dep")
            .env("QENGINE_BUILD_ID", "b1")
            .env("INSTANCE_DIR", &dir)
            .env("DATA_IMG", dir.join("data_disk.img"))
            .envs([("BUILT_ROOTFS", ""), ("NEW_SD", ""), ("NEW_DATA", new_data)])
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (ok, said) = commit("");
    assert!(ok, "{said}");
    assert!(
        build.join("layers/dep/work/f").exists(),
        "a build that kept every image"
    );
    let new = p.root().join("new.img");
    fs::write(&new, "new").unwrap();
    // A disk that got the name meanwhile, and one whose link leads nowhere now,
    // are not this build's to replace, and cost no layer.
    let disk = dir.join("data_disk.img");
    fs::write(&disk, "mine").unwrap();
    let (ok, said) = commit(new.to_str().unwrap());
    assert!(!ok && said.contains("appeared"), "{said}");
    assert_eq!(fs::read(&disk).unwrap(), b"mine");
    fs::remove_file(&disk).unwrap();
    std::os::unix::fs::symlink(p.root().join("unmounted/data.img"), &disk).unwrap();
    let (ok, said) = commit(new.to_str().unwrap());
    assert!(!ok && said.contains("is a link to"), "{said}");
    assert!(fs::symlink_metadata(&disk).unwrap().is_symlink());
    assert!(build.join("layers/dep/work/f").exists());
    fs::remove_file(&disk).unwrap();
    let (ok, said) = commit(new.to_str().unwrap());
    assert!(ok, "{said}");
    assert_eq!(fs::read(&disk).unwrap(), b"new");
    for d in ["layers/dep", "snapshots/dep"] {
        assert_eq!(fs::read_dir(build.join(d)).unwrap().count(), 0, "{d}");
    }
    assert!(build.join("layers/other/work/f").exists(), "another instance's");
}

#[test]
fn the_overlay_is_checked_and_recorded() {
    let p = P::new();
    p.instance("ov", "6.7.2", DESKTOP);
    let ok = p.root().join("overlay-ok");
    fs::create_dir_all(ok.join("etc/qengine")).unwrap();
    fs::write(ok.join("etc/qengine/hello"), b"hi\n").unwrap();
    let (code, v) = p.plan("ov", &["--overlay", ok.to_str().unwrap()]);
    // A new overlay changes a kept rootfs.
    assert_eq!(code, 4, "{v}");
    let plan = &v["error"]["details"]["plan"];
    assert_eq!(plan["overlay"]["path"], ok.display().to_string());
    let digest = plan["overlay"]["digest"].as_str().unwrap().to_string();
    assert!(digest.starts_with("sha256:"));
    // The same content gives the same digest.
    let (_, v) = p.plan("ov", &["--overlay", ok.to_str().unwrap()]);
    assert_eq!(v["error"]["details"]["plan"]["overlay"]["digest"], digest);

    // An instance from before overlays records no digest, which is not the
    // one just worked out.
    p.instance("old", "6.7.2", "MONTERO=1\n");
    let (code, v) = p.plan("old", &["--overlay", ok.to_str().unwrap()]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["error"]["code"], "rebuild_required");
    assert!(v["error"]["message"].as_str().unwrap().contains("overlay"), "{v}");

    let bad = p.root().join("overlay-bad");
    fs::create_dir_all(bad.join("usr/Engine/qml")).unwrap();
    fs::write(bad.join("usr/Engine/Engine"), b"\x7fELF...").unwrap();
    fs::write(bad.join("usr/Engine/qml/Main.qml"), b"Item {}").unwrap();
    let (code, v) = p.plan("ov", &["--overlay", bad.to_str().unwrap()]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "overlay_refused");

    let (code, v) = p.plan("ov", &["--overlay", "/nonexistent/overlay"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "overlay_not_found");
}

#[test]
fn start_profiles_choose_launch_settings_only() {
    let s = S::new();
    s.instance("rt");
    let (code, v) = s.q(&["start", "rt", "--profile", "desktop"]);
    assert_eq!(code, 2, "{v}");
    assert_eq!(v["error"]["code"], "build_profile_at_start");
    let (code, v) = s.q(&["start", "rt", "--profile", "boot"]);
    assert_eq!(code, 0, "{v}");
    let r = &v["result"];
    assert_eq!(r["options"]["profile"], "boot");
    assert_eq!(r["options"]["audio_backend"], "none");
    // The build's own settings, which the launch profile cannot change.
    assert_eq!(r["summary"]["montero"], true);
    assert_eq!(r["summary"]["build_profile"], Value::Null);
    let id = r["id"].as_str().unwrap().to_string();
    let (code, v) = s.q(&["stop", &id, "--force"]);
    assert_eq!(code, 0, "{v}");
}

/// Runs `script` with every rootfs step sourced, under the shell the
/// privileged container uses, over `root`.
fn steps(script: &str, root: &Path) -> (bool, String) {
    let steps = repo().join("scripts/build_scripts/rootfs_steps");
    let out = Command::new("/bin/bash")
        .arg("-c")
        .arg(format!(
            "set -euo pipefail\nfor f in \"$1\"/*.sh; do . \"$f\"; done\nR=\"$2\"\n{script}"
        ))
        .arg("bash")
        .arg(&steps)
        .arg(root)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn rootfs() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let r = t.path();
    for d in [
        "etc/systemd/system/engine.service.d",
        "usr/lib/systemd/system",
        "usr/Engine/Scripts",
        "root",
    ] {
        fs::create_dir_all(r.join(d)).unwrap();
    }
    fs::write(r.join("etc/hosts"), "127.0.0.1 localhost\n").unwrap();
    fs::write(r.join("etc/nsswitch.conf"), "hosts: files myhostname dns\n").unwrap();
    fs::write(r.join("usr/Engine/Engine"), b"\x7fELF engine").unwrap();
    fs::write(
        r.join("usr/Engine/Scripts/engine"),
        "#!/bin/sh\n/usr/Engine/Engine -x\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("Engine", r.join("usr/Engine/JC11")).unwrap();
    std::os::unix::fs::symlink("../usr/Engine", r.join("etc/engine-link")).unwrap();
    fs::write(
        r.join("usr/lib/systemd/system/engine.service"),
        "[Service]\nExecStart=/usr/Engine/Scripts/runengine\nEnvironment=LD_PRELOAD=/usr/lib/vendor.so\n",
    )
    .unwrap();
    t
}

#[test]
fn overlay_step_refuses_engine_binaries_and_qml() {
    let t = rootfs();
    let r = t.path();
    let ov = tempfile::tempdir().unwrap();
    let o = ov.path();
    fs::create_dir_all(o.join("etc/engine-link")).unwrap();
    fs::create_dir_all(o.join("usr/Engine")).unwrap();
    // Not an ELF itself, but it would replace one, through a link in /etc.
    fs::write(o.join("etc/engine-link/Engine"), b"#!/bin/sh\n").unwrap();
    // A link that is itself the Engine binary, replaced.
    fs::write(o.join("usr/Engine/JC11"), b"text").unwrap();
    fs::write(o.join("etc/Main.qml"), b"Item {}").unwrap();
    fs::write(o.join("etc/motd"), b"hello\n").unwrap();
    let engine = fs::read(r.join("usr/Engine/Engine")).unwrap();
    let (ok, out) = steps(&format!("apply_overlay \"$R\" {}", o.display()), r);
    assert!(!ok, "{out}");
    assert!(
        out.contains("/etc/engine-link/Engine would replace the application's executable"),
        "{out}"
    );
    assert!(out.contains("/usr/Engine/JC11 would replace"), "{out}");
    assert!(out.contains("/etc/Main.qml QML"), "{out}");
    // Nothing of it went in.
    assert!(!r.join("etc/motd").exists());
    assert_eq!(fs::read(r.join("usr/Engine/Engine")).unwrap(), engine);

    // Two names for one place, and links where the build writes later.
    std::os::unix::fs::symlink("usr/lib", r.join("lib")).unwrap();
    fs::create_dir_all(r.join("usr/lib/foo")).unwrap();
    let ov = tempfile::tempdir().unwrap();
    let o = ov.path();
    fs::create_dir_all(o.join("lib/foo")).unwrap();
    fs::create_dir_all(o.join("usr/lib/foo")).unwrap();
    fs::create_dir_all(o.join("etc/systemd/system")).unwrap();
    fs::write(o.join("lib/foo/x"), b"a").unwrap();
    fs::write(o.join("usr/lib/foo/x"), b"b").unwrap();
    std::os::unix::fs::symlink("/etc/hosts", o.join("etc/hosts")).unwrap();
    std::os::unix::fs::symlink("/out", o.join("etc/systemd/system/other.service.d")).unwrap();
    let (ok, out) = steps(&format!("apply_overlay \"$R\" {}", o.display()), r);
    assert!(!ok, "{out}");
    assert!(out.contains("lands on /usr/lib/foo/x as /lib/foo/x does"), "{out}");
    assert!(out.contains("/etc/hosts is a link at /etc/hosts"), "{out}");
    assert!(out.contains("/etc/systemd/system/other.service.d is a link"), "{out}");
    assert!(!r.join("usr/lib/foo/x").exists());

    // | is refused; links under /usr/qt too.
    let ov = tempfile::tempdir().unwrap();
    let o = ov.path();
    fs::create_dir_all(o.join("etc")).unwrap();
    fs::create_dir_all(o.join("usr/qt/plugins")).unwrap();
    fs::write(o.join("etc/a|b"), b"x").unwrap();
    std::os::unix::fs::symlink("/tmp", o.join("usr/qt/plugins/scenegraph")).unwrap();
    let (ok, out) = steps(&format!("apply_overlay \"$R\" {}", o.display()), r);
    assert!(!ok && out.contains("has | in its name"), "{out}");
    assert!(out.contains("/usr/qt/plugins/scenegraph is a link"), "{out}");

    // A directory the rootfs has as an absolute link lands where its target
    // names in the rootfs, never in the builder's own filesystem.
    std::os::unix::fs::symlink("/usr/Engine/Scripts", r.join("etc/abs")).unwrap();
    let ov = tempfile::tempdir().unwrap();
    let o = ov.path();
    fs::create_dir_all(o.join("etc/abs")).unwrap();
    fs::write(o.join("etc/abs/extra.sh"), b"#!/bin/sh\n").unwrap();
    let (ok, out) = steps(&format!("apply_overlay \"$R\" {}", o.display()), r);
    assert!(ok, "{out}");
    assert!(r.join("usr/Engine/Scripts/extra.sh").is_file());

    // A launcher script may be replaced, and the step can run twice.
    let ov = tempfile::tempdir().unwrap();
    let o = ov.path();
    fs::create_dir_all(o.join("usr/Engine/Scripts")).unwrap();
    fs::create_dir_all(o.join("etc/qengine/new")).unwrap();
    fs::write(
        o.join("usr/Engine/Scripts/engine"),
        "#!/bin/sh\n/usr/Engine/Engine -y\n",
    )
    .unwrap();
    fs::write(o.join("etc/qengine/new/file"), "x\n").unwrap();
    fs::set_permissions(o.join("etc/qengine/new/file"), fs::Permissions::from_mode(0o600)).unwrap();
    for _ in 0..2 {
        let (ok, out) = steps(&format!("apply_overlay \"$R\" {}", o.display()), r);
        assert!(ok, "{out}");
    }
    assert!(
        fs::read_to_string(r.join("usr/Engine/Scripts/engine"))
            .unwrap()
            .contains("-y")
    );
    let m = fs::metadata(r.join("etc/qengine/new/file")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read(r.join("usr/Engine/Engine")).unwrap(), engine);
}

#[test]
fn preload_is_composed_once_and_sorts_last() {
    let t = rootfs();
    let r = t.path();
    // An old drop-in that preloads MONTERO, as an /etc overlay could keep.
    fs::write(
        r.join("etc/systemd/system/engine.service.d/override.conf"),
        "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/montero.so:/usr/lib/extra.so\n",
    )
    .unwrap();
    let dropin = r.join("etc/systemd/system/engine.service.d/qengine.conf");
    fs::write(&dropin, "[Service]\nEnvironment=A=1\n").unwrap();
    let compose = "set_unit_preload \"$R\" engine.service /root/dtshim.so /root/alsashim.so";
    for _ in 0..2 {
        let (ok, out) = steps(compose, r);
        assert!(ok, "{out}");
    }
    let text = fs::read_to_string(&dropin).unwrap();
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("LD_PRELOAD")).collect();
    // The leftover's QEngine entries go; what is not QEngine's is kept.
    assert_eq!(
        lines,
        ["Environment=LD_PRELOAD=/root/dtshim.so:/root/alsashim.so:/usr/lib/extra.so"]
    );
    // MONTERO stays last, after the firmware's own.
    let (ok, out) = steps(
        "set_unit_preload \"$R\" engine.service /root/dtshim.so /root/montero.so /root/alsashim.so",
        r,
    );
    assert!(ok, "{out}");
    assert!(
        fs::read_to_string(&dropin)
            .unwrap()
            .contains("LD_PRELOAD=/root/dtshim.so:/root/alsashim.so:/usr/lib/extra.so:/root/montero.so\n"),
        "{out}"
    );
    assert!(text.starts_with("[Service]\nEnvironment=A=1\n"));

    // One that would sort after QEngine's and replace it is refused.
    fs::write(
        r.join("etc/systemd/system/engine.service.d/zz-late.conf"),
        "[Service]\nEnvironment=LD_PRELOAD=/x.so\n",
    )
    .unwrap();
    let (ok, out) = steps(compose, r);
    assert!(!ok && out.contains("zz-late.conf"), "{out}");
    fs::remove_file(r.join("etc/systemd/system/engine.service.d/zz-late.conf")).unwrap();

    // Nor may anything change MONTERO_MODS later, unset either variable, or
    // read them from a file.
    for (name, text, want) in [
        (
            "zz-mods.conf",
            "[Service]\nEnvironment=MONTERO_MODS=\n",
            "sets MONTERO_MODS",
        ),
        ("zz-clear.conf", "[Service]\nEnvironment=\n", "clears the environment"),
        (
            "zz-spaced.conf",
            "[Service]\nEnvironment = A=1 \\\n  LD_PRELOAD=/x.so\n",
            "sets LD_PRELOAD",
        ),
        (
            "aa-unset.conf",
            "[Service]\nUnsetEnvironment=LD_PRELOAD\n",
            "unsets LD_PRELOAD",
        ),
        (
            "aa-file.conf",
            "[Service]\nEnvironmentFile=-/run/engine.env\n",
            "does not hold",
        ),
    ] {
        let f = r.join("etc/systemd/system/engine.service.d").join(name);
        fs::write(&f, text).unwrap();
        let (ok, out) = steps(compose, r);
        assert!(!ok && out.contains(want), "{name}: {out}");
        fs::remove_file(&f).unwrap();
    }
    // A drop-in every service takes, whatever its name.
    fs::create_dir_all(r.join("etc/systemd/system/service.d")).unwrap();
    let f = r.join("etc/systemd/system/service.d/00-all.conf");
    fs::write(&f, "[Service]\nEnvironment=LD_PRELOAD=/x.so\n").unwrap();
    let (ok, out) = steps(compose, r);
    assert!(!ok && out.contains("00-all.conf sets LD_PRELOAD"), "{out}");
    fs::remove_file(&f).unwrap();

    fs::write(r.join("etc/engine.env"), "LD_PRELOAD=/x.so\n").unwrap();
    let f = r.join("etc/systemd/system/engine.service.d/aa-file.conf");
    fs::write(&f, "[Service]\nEnvironmentFile=/etc/engine.env\n").unwrap();
    let (ok, out) = steps(compose, r);
    assert!(!ok && out.contains("/etc/engine.env, read by"), "{out}");
    fs::remove_file(&f).unwrap();

    // The Legacy unit carries its preload itself: any drop-in setting it fails.
    let legacy = r.join("etc/systemd/system/jp07.service");
    fs::write(&legacy, "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so\n").unwrap();
    let (ok, out) = steps("guard_unit_env \"$R\" jp07.service", r);
    assert!(ok, "{out}");
    fs::create_dir_all(r.join("etc/systemd/system/jp07.service.d")).unwrap();
    fs::write(
        r.join("etc/systemd/system/jp07.service.d/a.conf"),
        "[Service]\nEnvironment=LD_PRELOAD=/x.so\n",
    )
    .unwrap();
    let (ok, out) = steps("guard_unit_env \"$R\" jp07.service", r);
    assert!(!ok && out.contains("sets LD_PRELOAD"), "{out}");

    // And a global preload, on every Engine build.
    let (ok, out) = steps("refuse_global_preload \"$R\"", r);
    assert!(ok, "{out}");
    fs::write(r.join("etc/ld.so.preload"), "/root/dtshim.so\n").unwrap();
    let (ok, out) = steps("refuse_global_preload \"$R\"", r);
    assert!(!ok && out.contains("ld.so.preload"), "{out}");
}

#[test]
fn telemetry_is_checked_after_everything() {
    let t = rootfs();
    let r = t.path();
    let (ok, out) = steps(
        "block_telemetry \"$R\"; block_telemetry \"$R\"; verify_telemetry_blocked \"$R\"",
        r,
    );
    assert!(ok, "{out}");
    let hosts = fs::read_to_string(r.join("etc/hosts")).unwrap();
    assert_eq!(hosts.matches("127.0.0.1 analytics.inmusicbrands.com").count(), 1);

    // An earlier line pointing a host elsewhere wins in the resolver.
    fs::write(
        r.join("etc/hosts"),
        format!("10.0.0.1 analytics.inmusicbrands.com\n{hosts}"),
    )
    .unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(!ok && out.contains("analytics.inmusicbrands.com(10.0.0.1)"), "{out}");
    fs::write(r.join("etc/hosts"), &hosts).unwrap();

    // Every line naming the host counts, in any case.
    fs::write(
        r.join("etc/hosts"),
        format!("{hosts}10.0.0.2 Analytics.InMusicBrands.com\n"),
    )
    .unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(!ok && out.contains("(10.0.0.2)"), "{out}");
    fs::write(r.join("etc/hosts"), &hosts).unwrap();

    for ns in [
        "hosts: files [SUCCESS=continue] dns\n",
        "hosts: files [!NOTFOUND=continue] dns\n",
        "hosts: files [success=merge] dns\n",
    ] {
        fs::write(r.join("etc/nsswitch.conf"), ns).unwrap();
        let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
        assert!(!ok && out.contains("can go on to DNS"), "{ns}: {out}");
    }
    fs::write(r.join("etc/nsswitch.conf"), "  hosts : dns files\n").unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(!ok && out.contains("does not ask /etc/hosts first"), "{out}");
    fs::write(r.join("etc/nsswitch.conf"), "hosts: files [NOTFOUND=return] dns\n").unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(ok, "{out}");

    fs::write(r.join("etc/nsswitch.conf"), "hosts: dns files\n").unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(!ok && out.contains("does not ask /etc/hosts first"), "{out}");
    fs::write(r.join("etc/nsswitch.conf"), "hosts: files dns\n").unwrap();

    fs::remove_file(r.join("etc/hosts")).unwrap();
    std::os::unix::fs::symlink("/etc/hosts", r.join("etc/hosts")).unwrap();
    let (ok, out) = steps("verify_telemetry_blocked \"$R\"", r);
    assert!(!ok && out.contains("not a plain file"), "{out}");
}

#[test]
fn montero_goes_where_the_profile_says_and_ci_minimal_is_checked() {
    let t = rootfs();
    let r = t.path();
    let stage = tempfile::tempdir().unwrap();
    let st = stage.path();
    fs::create_dir_all(st.join("montero-mods/flx10")).unwrap();
    fs::write(st.join("montero_arm64.so"), b"lib").unwrap();
    fs::write(st.join("montero-mods/flx10/flx10.rcc"), b"rcc").unwrap();
    let (ok, out) = steps("check_uninstrumented \"$R\"", r);
    assert!(ok, "{out}");

    let ci = format!(
        "install_montero \"$R\" arm64 {} /usr/share/qengine/montero-mods",
        st.display()
    );
    for _ in 0..2 {
        let (ok, out) = steps(&ci, r);
        assert!(ok, "{out}");
    }
    assert!(r.join("root/montero.so").is_file());
    assert!(r.join("usr/share/qengine/montero-mods/flx10/flx10.rcc").is_file());
    assert_eq!(fs::read_dir(r.join("root/montero/mods")).unwrap().count(), 0);

    let (ok, out) = steps("check_uninstrumented \"$R\"", r);
    assert!(!ok, "{out}");
    assert!(
        out.contains("/root/montero.so") && out.contains("/usr/share/qengine/montero-mods"),
        "{out}"
    );

    // MPC's probe is, by its library, by a copy of it elsewhere, and by a preload of
    // it that finds none.
    for (path, text) in [
        ("root/qengine-health.so", ""),
        ("usr/lib/qengine-health-2.so", ""),
        (
            "etc/systemd/system/acvs.service.d/10-qengine.conf",
            "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/qengine-health.so\n",
        ),
    ] {
        let t = rootfs();
        let r = t.path();
        fs::create_dir_all(r.join(path).parent().unwrap()).unwrap();
        fs::write(r.join(path), text).unwrap();
        let (ok, out) = steps("check_uninstrumented \"$R\"", r);
        assert!(!ok && out.contains(&format!("/{path}")), "{path}: {out}");
    }

    // A unit that names MONTERO is found too, with no library in sight.
    let t = rootfs();
    let r = t.path();
    fs::write(
        r.join("etc/systemd/system/engine.service.d/qengine.conf"),
        "[Service]\nEnvironment=MONTERO_MODS=/data/mods\n",
    )
    .unwrap();
    let (ok, out) = steps("check_uninstrumented \"$R\"", r);
    assert!(!ok && out.contains("qengine.conf"), "{out}");
}

#[test]
fn every_engine_invocation_gets_the_flag() {
    let t = rootfs();
    let r = t.path();
    let launcher = r.join("usr/Engine/Scripts/engine");
    fs::write(
        &launcher,
        "#!/bin/sh\n# runs /usr/Engine/Engine -skipFirmwareUpdate\n\t/usr/Engine/Engine -d0\n\
         exec \"/usr/Engine/Engine\" \"$@\" # -skipFirmwareUpdate\nexec '/usr/Engine/Engine' -a\n\
         /usr/Engine/Engine\n/usr/Engine/Engine -skipFirmwareUpdate -z\n",
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        let (ok, out) = steps("skip_firmware_update \"$R\"", r);
        assert!(ok, "{out}");
    }
    assert_eq!(
        fs::read_to_string(&launcher).unwrap(),
        "#!/bin/sh\n# runs /usr/Engine/Engine -skipFirmwareUpdate\n\t/usr/Engine/Engine -skipFirmwareUpdate -d0\n\
         exec \"/usr/Engine/Engine\" -skipFirmwareUpdate \"$@\" # -skipFirmwareUpdate\n\
         exec '/usr/Engine/Engine' -skipFirmwareUpdate -a\n/usr/Engine/Engine -skipFirmwareUpdate\n\
         /usr/Engine/Engine -skipFirmwareUpdate -z\n"
    );
    assert_eq!(fs::metadata(&launcher).unwrap().permissions().mode() & 0o777, 0o755);

    fs::write(&launcher, "#!/bin/sh\nexec /usr/bin/env Engine\n").unwrap();
    let (ok, out) = steps("skip_firmware_update \"$R\"", r);
    assert!(!ok && out.contains("no line"), "{out}");
}

#[test]
fn an_engine_handed_to_a_wrapper_script_gets_the_flag() {
    // EngineX 5.4.0.4's launcher, with a plain line beside it.
    let t = rootfs();
    let r = t.path();
    fs::create_dir_all(r.join("etc/enginex")).unwrap();
    let guard = r.join("etc/enginex/engine-ui-guard");
    fs::write(&guard, "#!/bin/sh\nshift; exec \"$@\"\n").unwrap();
    fs::set_permissions(&guard, fs::Permissions::from_mode(0o755)).unwrap();
    let launcher = r.join("usr/Engine/Scripts/engine");
    fs::write(
        &launcher,
        "#!/bin/sh\n\t/etc/enginex/engine-ui-guard launch /usr/Engine/Engine -d0 -loggerOptions \"Type\"\n\
         [ -x /usr/Engine/Engine ] && echo present\n/usr/Engine/Engine -x\n",
    )
    .unwrap();
    for _ in 0..2 {
        let (ok, out) = steps("skip_firmware_update \"$R\"", r);
        assert!(
            ok && out.contains("Engine runs through /etc/enginex/engine-ui-guard"),
            "{out}"
        );
    }
    assert_eq!(
        fs::read_to_string(&launcher).unwrap(),
        "#!/bin/sh\n\t/etc/enginex/engine-ui-guard launch /usr/Engine/Engine -skipFirmwareUpdate -d0 \
         -loggerOptions \"Type\"\n[ -x /usr/Engine/Engine ] && echo present\n/usr/Engine/Engine -skipFirmwareUpdate -x\n"
    );

    // A wrapper that is not a script of the rootfs is refused and nothing changes.
    for (wrapper, setup) in [
        ("/bin/pidof", "elf"),
        ("/etc/enginex/missing", "none"),
        ("/etc/enginex/linked", "link"),
        ("/etc/enginex/../enginex/engine-ui-guard", "none"),
        // A link along the way, which the builder would follow out of the rootfs.
        ("/etc/viadir/engine-ui-guard", "dirlink"),
        // Not executable, and a pattern that must not be expanded.
        ("/etc/enginex/plain", "plain"),
        ("/etc/enginex/*", "none"),
    ] {
        match setup {
            "elf" => {
                fs::create_dir_all(r.join("bin")).unwrap();
                fs::write(r.join("bin/pidof"), b"\x7fELF").unwrap();
            }
            "dirlink" => std::os::unix::fs::symlink("enginex", r.join("etc/viadir")).unwrap(),
            "plain" => fs::write(r.join("etc/enginex/plain"), "#!/bin/sh\n").unwrap(),
            "link" => std::os::unix::fs::symlink("/etc/enginex/engine-ui-guard", r.join("etc/enginex/linked")).unwrap(),
            _ => {}
        }
        let body = format!("#!/bin/sh\n{wrapper} /usr/Engine/Engine\n/usr/Engine/Engine -x\n");
        fs::write(&launcher, &body).unwrap();
        let (ok, out) = steps("skip_firmware_update \"$R\"", r);
        assert!(
            !ok && out.contains("which is not a script in this rootfs"),
            "{wrapper}: {out}"
        );
        assert_eq!(fs::read_to_string(&launcher).unwrap(), body);
    }
}

#[test]
fn a_launcher_that_owns_the_preload_is_left_to_it() {
    // EngineX 5.4.0.4's drop-ins: the unit's LD_PRELOAD is unset for a guard
    // script to set, and an environment file appears only at run time.
    let t = rootfs();
    let r = t.path();
    let d = r.join("etc/systemd/system/engine.service.d");
    fs::write(
        d.join("60-ui-hook.conf"),
        "[Service]\nUnsetEnvironment=LD_PRELOAD\nExecStart=\nExecStart=/etc/enginex/engine-ui-guard service /usr/Engine/Scripts/runengine\n",
    )
    .unwrap();
    fs::write(
        d.join("70-ui-scale.conf"),
        "[Service]\nEnvironmentFile=-/data/enginex/ui-scale.env\n",
    )
    .unwrap();
    fs::write(d.join("qengine.conf"), "[Service]\n").unwrap();
    let compose = "set_unit_preload \"$R\" engine.service /root/dtshim.so /root/alsashim.so";
    let (ok, out) = steps(compose, r);
    assert!(!ok && out.contains("unsets LD_PRELOAD"), "{out}");
    assert!(out.contains("ui-scale.env, which the image does not hold"), "{out}");

    let launcher = format!("PRELOAD_OWNER=launcher; {compose}");
    for _ in 0..2 {
        let (ok, out) = steps(&launcher, r);
        assert!(ok, "{out}");
        assert!(
            out.contains("60-ui-hook.conf changes LD_PRELOAD, left to the firmware's launcher"),
            "{out}"
        );
        assert!(out.contains("as QENGINE_PRELOAD"), "{out}");
    }
    let text = fs::read_to_string(d.join("qengine.conf")).unwrap();
    assert_eq!(text.matches("Environment=QENGINE_PRELOAD=").count(), 1, "{text}");
    assert!(
        text.contains("Environment=QENGINE_PRELOAD=/root/dtshim.so:/root/alsashim.so:/usr/lib/vendor.so\n"),
        "{text}"
    );
    assert_eq!(text.matches("Environment=LD_PRELOAD=").count(), 1, "{text}");

    // MONTERO_MODS stays QEngine's, and an emptied environment is still refused.
    for (name, body, want) in [
        (
            "zz-mods.conf",
            "[Service]\nEnvironment=MONTERO_MODS=\n",
            "sets MONTERO_MODS",
        ),
        ("zz-clear.conf", "[Service]\nEnvironment=\n", "clears the environment"),
        (
            "zz-list.conf",
            "[Service]\nEnvironment=QENGINE_PRELOAD=/x.so\n",
            "sets QENGINE_PRELOAD",
        ),
    ] {
        let f = d.join(name);
        fs::write(&f, body).unwrap();
        let (ok, out) = steps(&launcher, r);
        assert!(!ok && out.contains(want), "{name}: {out}");
        fs::remove_file(&f).unwrap();
    }
    // An environment file in the image as a link is still refused.
    std::os::unix::fs::symlink("/etc/hosts", r.join("etc/linked.env")).unwrap();
    let f = d.join("80-linked.conf");
    fs::write(&f, "[Service]\nEnvironmentFile=/etc/linked.env\n").unwrap();
    let (ok, out) = steps(&launcher, r);
    assert!(!ok && out.contains("which the image does not hold as a file"), "{out}");
    fs::remove_file(&f).unwrap();

    // Back to QEngine owning it, the extra variable goes.
    fs::remove_file(d.join("60-ui-hook.conf")).unwrap();
    fs::remove_file(d.join("70-ui-scale.conf")).unwrap();
    let (ok, out) = steps(compose, r);
    assert!(ok, "{out}");
    assert!(
        !fs::read_to_string(d.join("qengine.conf"))
            .unwrap()
            .contains("QENGINE_PRELOAD")
    );
}

#[test]
fn the_preload_owner_is_planned_and_kept() {
    let p = P::new();
    p.instance("ex", "6.7.2", DESKTOP);
    let (code, v) = p.plan("ex", &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["preload_owner"], "qengine");

    // Handing the preload over changes the rootfs, so a kept one needs --force.
    let (code, v) = p.plan("ex", &["--preload-owner", "launcher"]);
    assert_eq!(code, 4, "{v}");
    assert_eq!(v["error"]["code"], "rebuild_required");
    assert!(v["error"]["message"].as_str().unwrap().contains("preload owner"), "{v}");
    let plan = &v["error"]["details"]["plan"];
    assert_eq!(plan["preload_owner"], "launcher");
    assert!(
        plan["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("launcher")),
        "{plan}"
    );

    // Recorded, it is the instance's from then on, and inspect says so.
    let env = p.s.root.instance_dir("ex").join("instance.env");
    let text = fs::read_to_string(&env).unwrap();
    fs::write(&env, format!("{text}PRELOAD_OWNER=launcher\n")).unwrap();
    let (code, v) = p.plan("ex", &[]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["result"]["preload_owner"], "launcher");
    let (_, i) = p.q(&["inspect", "ex", "--no-host-probe"]);
    assert_eq!(i["result"]["build"]["plan"]["preload_owner"], "launcher");
    let (code, v) = p.plan("ex", &["--preload-owner", "qengine"]);
    assert_eq!(code, 4, "{v}");

    let (code, v) = p.plan("ex", &["--preload-owner", "guard"]);
    assert_eq!(code, 2, "{v}");
}

#[test]
fn mpcs_probe_is_planned_by_its_profile() {
    let p = P::new();
    // The kept rootfs has none of these profiles, so the plan comes with the refusal.
    let plan = |name: &str, profile: &str| {
        let (code, v) = p.plan(name, &["--profile", profile]);
        assert_eq!((code, &v["error"]["code"]), (4, &"rebuild_required".into()), "{v}");
        v["error"]["details"]["plan"]["features"][0].clone()
    };
    for (name, code, arch) in [("gen2", "ACVG", "arm64"), ("gen1", "ACVA", "armhf")] {
        let dir = p.mpc(name, code, arch, "");
        for (profile, want) in [
            ("ci", "effective"),
            ("desktop", "effective"),
            ("minimal", "not_requested"),
            ("ci-minimal", "not_requested"),
        ] {
            assert_eq!(plan(name, profile)["state"], want, "{name} {profile}");
        }
        let (code, v) = p.plan(name, &["--profile", "ci", "--mods", "flx10"]);
        assert_eq!((code, &v["error"]["code"]), (3, &"mods_unsupported".into()), "{v}");
        assert!(v["error"]["message"].as_str().unwrap().contains("flx10"), "{v}");

        // Without --force the kept rootfs has to have what the plan says: the same
        // build recorded before there was a probe does not.
        let env = dir.join("instance.env");
        let text = fs::read_to_string(&env).unwrap();
        let rec = "BUILD_PROFILE=desktop\nMONTERO=0\nMONTERO_OVERRIDE=auto\nINSTALLED_MODS=''\n";
        fs::write(&env, format!("{text}{rec}HEALTH_PROBES=effective\n")).unwrap();
        assert_eq!(p.plan(name, &[]).0, 0);
        fs::write(&env, format!("{text}{rec}HEALTH_PROBES=unsupported\n")).unwrap();
        let (code, v) = p.plan(name, &[]);
        assert_eq!((code, &v["error"]["code"]), (4, &"rebuild_required".into()), "{v}");
        assert!(v["error"]["message"].as_str().unwrap().contains("health probe"), "{v}");
        // Nor does one from before that was recorded at all, unless it is to have none.
        fs::write(&env, format!("{text}{rec}")).unwrap();
        let (code, v) = p.plan(name, &[]);
        assert_eq!((code, &v["error"]["code"]), (4, &"rebuild_required".into()), "{v}");
        fs::write(&env, format!("{text}{}", rec.replace("desktop", "minimal"))).unwrap();
        assert_eq!(p.plan(name, &[]).0, 0);
        fs::write(&env, &text).unwrap();

        // MPC 2.x, by its libc's own name.
        let lib = dir.join("rootfs.img.tree/usr/lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libc-2.32.so"), b"").unwrap();
        let (code, v) = p.plan(name, &["--profile", "ci"]);
        assert_eq!(
            (code, &v["error"]["code"]),
            (3, &"instrumentation_unavailable".into()),
            "{v}"
        );
        assert_eq!(plan(name, "desktop")["state"], "unsupported");
        assert_eq!(p.plan(name, &[]).0, 0);
    }
}

/// Every family has a line in probes.txt or none, and only families there are.
#[test]
fn the_probe_registry_agrees_with_the_families() {
    let read = |f: &str| {
        let text = fs::read_to_string(repo().join("scripts/build_scripts/registry").join(f)).unwrap();
        text.lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .map(|l| l.split('|').map(str::to_string).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let families = read("families.txt");
    let mut seen = Vec::new();
    for row in read("probes.txt") {
        assert_eq!(row.len(), 2, "{row:?}");
        assert!(["montero", "app"].contains(&row[1].as_str()), "{row:?}");
        assert!(!seen.contains(&row[0]), "{} twice", row[0]);
        let of: Vec<_> = families.iter().filter(|f| f[0] == row[0]).collect();
        assert!(!of.is_empty(), "no family {}", row[0]);
        for f in of.iter().filter(|_| row[1] == "app") {
            // The library is built for one executable, and the unit's collector
            // accepts that one whole.
            assert!(f[9].starts_with('/') && !f[9].contains([',', '{', '"']), "{f:?}");
            assert_eq!(f[3], "build_mpc_rootfs.sh");
        }
        seen.push(row[0].clone());
    }
}

#[test]
fn the_internal_drive_is_planned_and_kept() {
    let p = P::new();
    for (name, code, arch) in [("xl", "ACVC", "arm64"), ("one", "ACVA2", "armhf")] {
        let dir = p.mpc(name, code, arch, "");
        let (code, v) = p.plan(name, &[]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["result"]["internal_drive"], Value::Null, "never asked for: {v}");
        // Off is what a rootfs without a record of it has.
        let (code, v) = p.plan(name, &["--no-internal-drive"]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["result"]["internal_drive"], false);

        // The guest is told of the drive by files in its rootfs.
        let before = common::snapshot(&dir);
        let (code, v) = p.plan(name, &["--internal-drive"]);
        assert_eq!(code, 4, "{v}");
        assert_eq!(v["error"]["code"], "rebuild_required");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("internal drive"),
            "{v}"
        );
        assert_eq!(v["error"]["details"]["plan"]["internal_drive"], true);
        assert_eq!(common::snapshot(&dir), before);

        // Recorded, it is the instance's from then on, and inspect says so.
        let env = dir.join("instance.env");
        let text = fs::read_to_string(&env).unwrap();
        fs::write(&env, format!("{text}INTERNAL_DRIVE=1\nDRIVES_OFFERED=1\n")).unwrap();
        let (code, v) = p.plan(name, &[]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["result"]["internal_drive"], true);
        let (_, i) = p.q(&["inspect", name, "--no-host-probe"]);
        assert_eq!(i["result"]["build"]["plan"]["internal_drive"], true, "{i}");
        for key in ["INTERNAL_DRIVE", "DRIVES_OFFERED"] {
            let config = i["result"]["config"].as_array().unwrap();
            let k = config.iter().find(|c| c["key"] == key).unwrap();
            assert_eq!(k["kind"], "record", "{key}");
        }
        let (code, v) = p.plan(name, &["--no-internal-drive"]);
        assert_eq!(code, 4, "{v}");
        assert_eq!(v["error"]["code"], "rebuild_required");
        // Another device in the same family would not find it.
        let (code, v) = p.plan(name, &["--product-code", "ACV8"]);
        assert_eq!(code, 3, "{v}");
        assert_eq!(v["error"]["code"], "internal_drive_unsupported");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("--no-internal-drive"),
            "{v}"
        );
    }
}

/// A disk kept on a drive that is not mounted now is not a missing one, whether
/// or not a layer lies on it.
#[test]
fn a_disk_behind_a_broken_link_ends_the_plan() {
    let p = P::new();
    p.mpc("one", "ACVA", "armhf", "INTERNAL_DRIVE=1\n");
    let dir = p.root().join("build/instances/one");
    let away = p.root().join("unmounted/disk.img");
    for (disk, args) in [("emmc.img", &[][..]), ("emmc_content.img", &["--remove-dependents"])] {
        let disk = dir.join(disk);
        let _ = fs::remove_file(&disk);
        std::os::unix::fs::symlink(&away, &disk).unwrap();
        let (code, v) = p.plan("one", args);
        assert_eq!(
            (code, v["error"]["code"].as_str()),
            (2, Some("disk_link_broken")),
            "{v}"
        );
        fs::remove_file(&disk).unwrap();
        fs::write(&disk, "").unwrap();
    }
    assert_eq!(p.plan("one", &[]).0, 0);
    // Layers there may be, as far as anyone can tell now.
    let layers = p.root().join("build/layers");
    let _ = fs::remove_dir_all(&layers);
    std::os::unix::fs::symlink(p.root().join("unmounted"), &layers).unwrap();
    let (_, v) = p.plan("one", &["--force"]);
    assert_eq!(v["error"]["code"], "dependents_unreadable", "{v}");
}

#[test]
fn an_internal_drive_no_guest_would_find_is_refused() {
    let p = P::new();
    p.mpc("live", "ACV8", "armhf", "");
    p.mpc("gen1", "ACVG", "armhf", "");
    p.instance("eng", "6.7.2", DESKTOP);
    for (name, says) in [
        ("live", "--drive"),
        ("gen1", "on arm64 firmware only"),
        ("eng", "no internal drive"),
    ] {
        let (code, v) = p.plan(name, &["--internal-drive"]);
        assert_eq!(code, 3, "{name}: {v}");
        assert_eq!(v["error"]["code"], "internal_drive_unsupported", "{name}");
        assert!(v["error"]["message"].as_str().unwrap().contains(says), "{name}: {v}");
    }
    // By its code alone, before the firmware, which is not even a container here,
    // is extracted.
    let (code, v) = p.plan("fresh", &["--product-code", "ACVB", "--internal-drive"]);
    assert_eq!(code, 3, "{v}");
    assert_eq!(v["error"]["code"], "internal_drive_unsupported");
    // The code has a drive, but this is Engine's firmware.
    let (code, v) = p.plan("eng", &["--product-code", "ACVG", "--internal-drive"]);
    assert_eq!(code, 3, "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("MPC firmware"), "{v}");
    // Both at once is not a request.
    let (code, _) = p.plan("live", &["--internal-drive", "--no-internal-drive"]);
    assert_eq!(code, 2);
}

fn drives(body: &str) -> (bool, String) {
    drives_of(&repo().join("scripts/build_scripts/internal_drive.sh"), body)
}

fn drives_of(script: &Path, body: &str) -> (bool, String) {
    let out = Command::new("/bin/bash")
        .args(["-c", &format!("set -euo pipefail\n. \"$1\"\n{body}"), "bash"])
        .arg(script)
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (out.status.success(), String::from_utf8(text).unwrap())
}

#[test]
fn the_drive_registry_agrees_with_the_products_and_disk_layouts() {
    let scripts = repo().join("scripts/build_scripts");
    let rows = |f: &str| -> Vec<Vec<String>> {
        fs::read_to_string(scripts.join("registry").join(f))
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split('|').map(str::to_string).collect())
            .collect()
    };
    let products = rows("products.txt");
    let make_disk = fs::read_to_string(scripts.join("make_disk.sh")).unwrap();
    let dtshim = fs::read_to_string(repo().join("shims/dtshim/dtshim.c")).unwrap();
    for row in rows("drives.txt") {
        for code in row[0].split(',') {
            let known = products
                .iter()
                .any(|p| p.iter().any(|f| f == code) && p.iter().any(|f| f == "mpc"));
            assert!(known, "{code} is not an MPC in products.txt");
            let (ok, said) = drives(&format!("internal_drive_lookup {code} {} && echo $DRIVE_IMAGE", row[1]));
            assert!(ok && said.trim() == row[5], "{code}: {said}");
        }
        assert!(make_disk.contains(&row[4]), "make_disk.sh has no {}", row[4]);
        assert!(
            dtshim.contains(&format!("inmusic,{}", row[2])),
            "dtshim does not serve {}",
            row[2]
        );
    }

    // A file that is not what its header says is an error, not a product without a drive.
    let t = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join("registry")).unwrap();
    let script = t.path().join("internal_drive.sh");
    fs::copy(scripts.join("internal_drive.sh"), &script).unwrap();
    let good = "ACVC,ACVG|arm64|nvme-fitted|/nvme|nvme-user|nvme.img|-\n";
    for (row, why) in [
        ("ACVA|armhf|flag|/storage|layout|other.img\n", "7 fields"),
        ("ACVA|arm|flag|/storage|layout|other.img|-\n", "arch"),
        ("ACVA, ACVR|armhf|flag|/storage|layout|other.img|-\n", "product code"),
        ("ACVG|armhf|flag|/storage|layout|other.img|-\n", "another row"),
        ("ACVA|armhf|flag|/storage|layout|nvme.img|-\n", "this image"),
        ("ACVA|armhf|flag|/storage|layout|../other.img|-\n", "image name"),
    ] {
        fs::write(t.path().join("registry/drives.txt"), format!("{good}{row}")).unwrap();
        let (_, said) = drives_of(
            &script,
            "rc=0; internal_drive_lookup ACVC arm64 || rc=$?; echo \"rc=$rc\"",
        );
        assert!(said.contains("rc=2") && said.contains(why), "{row}: {said}");
    }
}

/// A rootfs with the units and generator of the firmware's own drives, as far as
/// the step looks at them.
fn mpc_rootfs() -> tempfile::TempDir {
    let t = tempfile::tempdir().unwrap();
    let units = t.path().join("usr/lib/systemd/system");
    fs::create_dir_all(units.join("../system-generators")).unwrap();
    fs::create_dir_all(t.path().join("root")).unwrap();
    fs::write(
        units.join("nvme.mount"),
        "[Unit]\nConditionPathExists=/sys/firmware/devicetree/base/chosen/inmusic,nvme-fitted\n[Mount]\n\
         What=/dev/disk/by-path/platform-a40000000.pcie-pci-0000:01:00.0-nvme-1-part2\nWhere=/nvme\n",
    )
    .unwrap();
    fs::write(
        units.join("acvs-content-resize.service"),
        "[Unit]\nConditionPathExists=/proc/device-tree/chosen/inmusic,acvs-emmc-content\n",
    )
    .unwrap();
    fs::write(
        units.join("media-acvs\\x2dcontent.mount"),
        "[Unit]\nConditionPathExists=/storage\n",
    )
    .unwrap();
    fs::write(
        units.join("../system-generators/acva-emmc-content-generator"),
        "#!/bin/sh\n# PARTUUID=3857e64c-f4b9-5946-961b-3e20e0089aa1\n",
    )
    .unwrap();
    t
}

#[test]
fn the_internal_drive_step_wires_each_generation() {
    let lifted = "[Unit]\nConditionPathExists=\n";
    let t = mpc_rootfs();
    let r = t.path();
    let etc = r.join("etc/systemd/system");
    let (ok, said) = steps("install_internal_drive \"$R\" nvme-fitted", r);
    assert!(ok, "{said}");
    let once = common::snapshot(r);
    let (ok, said) = steps("install_internal_drive \"$R\" nvme-fitted", r);
    assert!(ok, "{said}");
    assert_eq!(common::snapshot(r).len(), once.len(), "a second run adds nothing");
    assert!(r.join("root/fake-dt/chosen/inmusic,nvme-fitted").is_file());
    assert!(!r.join("root/fake-dt/chosen/inmusic,acvs-emmc-content").exists());
    assert_eq!(
        fs::read_to_string(etc.join("nvme.mount.d/qengine.conf")).unwrap(),
        lifted
    );
    // The condition on the device unit is lifted too, by its escaped name.
    let device =
        "dev-disk-by\\x2dpath-platform\\x2da40000000.pcie\\x2dpci\\x2d0000:01:00.0\\x2dnvme\\x2d1\\x2dpart2.device.d";
    assert_eq!(
        fs::read_to_string(etc.join(device).join("qengine.conf")).unwrap(),
        lifted
    );
    // The partition GUID make_disk.sh gives it, under the name nvme.mount wants.
    let rule = fs::read_to_string(r.join("etc/udev/rules.d/90-qengine-internal-drive.rules")).unwrap();
    let guid = "5d2a1e5c-0a1b-4c2d-9e3f-51d0c0a1e5d2";
    assert!(
        rule.contains(guid) && rule.contains("disk/by-path/platform-a40000000.pcie-pci-0000:01:00.0-nvme-1-part2"),
        "{rule}"
    );
    let make_disk = fs::read_to_string(repo().join("scripts/build_scripts/make_disk.sh")).unwrap();
    for g in [guid, "3857e64c-f4b9-5946-961b-3e20e0089aa1"] {
        assert!(make_disk.to_lowercase().contains(g), "make_disk.sh has no {g}");
    }

    let t = mpc_rootfs();
    let r = t.path();
    let etc = r.join("etc/systemd/system");
    let (ok, said) = steps("install_internal_drive \"$R\" acvs-emmc-content", r);
    assert!(ok, "{said}");
    assert!(r.join("root/fake-dt/chosen/inmusic,acvs-emmc-content").is_file());
    assert_eq!(
        fs::read_to_string(etc.join("acvs-content-resize.service.d/qengine.conf")).unwrap(),
        lifted
    );
    // It asks for a directory the rootfs has, not for the drive.
    assert!(!etc.join("media-acvs\\x2dcontent.mount.d").exists());
    let wrapper = r.join("etc/systemd/system-generators/acva-emmc-content-generator");
    assert!(fs::metadata(&wrapper).unwrap().permissions().mode() & 0o111 != 0);
    assert!(
        fs::read_to_string(&wrapper)
            .unwrap()
            .contains("LD_PRELOAD=/root/dtshim.so exec /usr/lib/systemd/system-generators/acva-emmc-content-generator")
    );
}

#[test]
fn firmware_without_the_drives_units_is_refused() {
    for (flag, file, names) in [
        ("nvme-fitted", "usr/lib/systemd/system/nvme.mount", "platform-"),
        (
            "acvs-emmc-content",
            "usr/lib/systemd/system-generators/acva-emmc-content-generator",
            "3857e64c",
        ),
    ] {
        let t = mpc_rootfs();
        let r = t.path();
        let f = r.join(file);
        let refused = |says: &str| {
            let (ok, said) = steps(&format!("install_internal_drive \"$R\" {flag}"), r);
            assert!(
                !ok && said.contains(&format!("/{file}")) && said.contains(says),
                "{said}"
            );
            // MPC is not told of a drive nothing mounts.
            assert!(!r.join("root/fake-dt").exists(), "{flag}");
        };
        let text = fs::read_to_string(&f).unwrap();
        fs::write(&f, text.replace(names, "other")).unwrap();
        refused("does not name");
        fs::remove_file(&f).unwrap();
        refused("has no");
    }
}

#[test]
fn a_drive_attached_for_one_run_is_not_hidden() {
    let t = tempfile::tempdir().unwrap();
    let (ok, said) = steps("hide_internal_disks \"$R\" && hide_internal_disks \"$R\"", t.path());
    assert!(ok, "{said}");
    let rule = fs::read_to_string(t.path().join("etc/udev/rules.d/90-qengine-edisks.rules")).unwrap();
    let rules: Vec<&str> = rule.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(rules.len(), 1, "{rule}");
    assert!(rules[0].contains(r#"ENV{ID_SERIAL}!="qengine-*""#), "{rule}");
}

#[test]
fn only_an_override_qengine_wrote_is_dropped() {
    let old = "[Service]\nEnvironment=LD_PRELOAD=/root/dtshim.so:/root/mpcsurface.so:/root/alsashim.so\n\
        Environment=ALSASHIM_AS=off ALSASHIM_NOPLUG=1 ALSASHIM_BUFFER_SCALE=1 ALSASHIM_MIDI_CARD=-1\n";
    let run = |text: Option<&str>, mode: &str| {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("system/etc/overlay/systemd/system/acvs.service.d");
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("override.conf");
        if let Some(text) = text {
            fs::write(&f, text).unwrap();
        }
        let (ok, said) = steps(&format!("drop_stale_override \"$R\" {mode}"), t.path());
        assert!(ok, "{said}");
        (said.trim().to_string(), f.exists())
    };
    assert_eq!(run(Some(old), "look"), ("stale acvs.service".into(), true));
    assert_eq!(run(Some(old), "remove"), ("removed acvs.service".into(), false));
    assert_eq!(run(None, "remove"), (String::new(), false));
    // Any other line is somebody's: tuning, a library, or a comment.
    for theirs in [
        old.replace("BUFFER_SCALE=1", "BUFFER_SCALE=4"),
        old.replace("alsashim.so", "alsashim.so:/root/mine.so"),
        format!("{old}# louder\n"),
        format!("{old}Environment=MINE=1"),
    ] {
        assert_eq!(
            run(Some(&theirs), "remove"),
            ("foreign acvs.service".into(), true),
            "{theirs}"
        );
    }

    // A link the guest put in the way is not followed out of the disk.
    let t = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let units = t.path().join("system/etc/overlay/systemd/system");
    fs::create_dir_all(&units).unwrap();
    fs::write(outside.path().join("override.conf"), old).unwrap();
    std::os::unix::fs::symlink(outside.path(), units.join("acvs.service.d")).unwrap();
    let (ok, said) = steps("drop_stale_override \"$R\" remove", t.path());
    assert!(ok && said.is_empty(), "{said}");
    assert!(outside.path().join("override.conf").exists());
}
