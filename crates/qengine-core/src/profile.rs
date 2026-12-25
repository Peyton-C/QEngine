//! Build profiles: the plan new_instance.sh resolved, read back as data.
//!
//! The rules live in scripts/build_scripts/build_profile.sh alone. It writes
//! what it decided, with where each value came from, to the build's plan.env
//! and the lasting part of it to instance.env. This module reads either and
//! reports it the same way, so `qengine build --dry-run`, `build inspect` and
//! `inspect` agree without a second copy of the rules. An instance.env from
//! before profiles has MONTERO alone, and is reported as that.

use crate::envfile::EnvFile;
use crate::error::{Error, Result, Status};
use crate::session::StartOptions;
use serde_json::{Value, json};

pub const BUILD_PROFILES: &[&str] = &["minimal", "desktop", "ci", "ci-minimal"];

/// Launch profiles for `qengine start`. They choose launch settings only,
/// never what is in the guest.
pub const RUNTIME_PROFILES: &[&str] = &["default", "boot"];

/// Keys new_instance.sh records about the build plan in instance.env.
pub const PLAN_KEYS: &[&str] = &[
    "BUILD_PROFILE",
    "CI_MODS",
    "ENGINE_RELEASE",
    "GUEST_QT",
    "HEALTH_PROBES",
    "INSTALLED_MODS",
    "MONTERO_MODS_DIR",
    "MONTERO_OVERRIDE",
    "MONTERO_REQUESTED",
    "MONTERO_SOURCE",
    "MONTERO_UNAVAILABLE",
    "OVERLAY",
    "OVERLAY_DIGEST",
    "PRELOAD_OWNER",
    "SETTINGS_ENTRY",
];

/// Fills in what a launch profile sets and the options leave unset. `boot`
/// is the first slice's: the guest's sound card with no host audio device,
/// so a headless host needs no PipeWire. Serial access and loopback listeners
/// are every session's already. A build profile here is refused: what is in
/// the guest is chosen at build time.
pub fn apply_runtime(options: &mut StartOptions) -> Result<()> {
    match options.profile.as_deref() {
        None | Some("default") => {}
        Some("boot") => {
            if options.audio_backend.is_none() {
                options.audio_backend = Some("none".into());
            }
        }
        Some(p) if BUILD_PROFILES.contains(&p) => {
            return Err(Error::invalid(
                "build_profile_at_start",
                format!(
                    "{p} is a build profile, which chooses what is in the guest; rebuild with `qengine build --profile {p}`. start takes {}",
                    RUNTIME_PROFILES.join(" or ")
                ),
            ));
        }
        Some(p) => {
            return Err(Error::invalid(
                "unknown_profile",
                format!("start --profile takes {} (got '{p}')", RUNTIME_PROFILES.join(" or ")),
            ));
        }
    }
    Ok(())
}

/// The display the boot profile puts in place of one the instance would open
/// as a window: the VNC mode with the same rendering. None when the caller
/// chose a display, the profile is not boot, or the mode is headless already,
/// as every Legacy instance's VNC is.
pub fn boot_display(options: &StartOptions, requested: &str) -> Option<String> {
    if options.profile.as_deref() != Some("boot") || options.display.is_some() {
        return None;
    }
    match requested {
        "sdl-gl" => Some("egl-vnc".into()),
        "sdl" | "cocoa" => Some("vnc".into()),
        _ => None,
    }
}

/// Where the report was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// plan.env from a dry run or a build.
    Plan,
    /// instance.env of a built instance.
    Instance,
}

fn words(v: Option<&str>) -> Vec<String> {
    v.unwrap_or("").split_whitespace().map(str::to_string).collect()
}

fn opt(file: &EnvFile, key: &str) -> Option<String> {
    file.get(key).filter(|v| !v.is_empty()).map(str::to_string)
}

/// The probes and Settings entry, as build_profile.sh decided them: effective,
/// disabled (MONTERO overridden off), unsupported (the target cannot take
/// them), not_requested, or not_implemented for ci's device state probes. A
/// record from before build identity has none of it, and what its profile
/// would have asked for is reported as never built.
fn features(file: &EnvFile, profile: Option<&str>, montero: bool) -> Value {
    let what = |name: &str| match name {
        "health_probes" => Some("UI heartbeat and initialization"),
        "settings_entry" => Some("QEngine entry in Engine's Settings"),
        _ => Some("device state and transitions"),
    };
    let entry = |name: &str, key: &str| {
        let state = opt(file, key);
        let reason = opt(file, &format!("{key}_REASON"));
        let asked = match name {
            "health_probes" => matches!(profile, Some("desktop" | "ci")),
            _ => profile == Some("desktop"),
        };
        let (state, reason) = match state {
            Some(s) => (s, reason),
            // Recorded before build identity: the profile asked, and nothing
            // of it was built then.
            None if asked => (
                "not_built".to_string(),
                Some(if montero {
                    "built before QEngine had it; rebuild with --force".to_string()
                } else {
                    "needs MONTERO, which this build does not have".to_string()
                }),
            ),
            None => ("not_requested".to_string(), None),
        };
        // One in effect without MONTERO is the library preloaded into MPC, Force or
        // MPC Sample, which reports the message loop alone.
        let what = match name {
            "health_probes" if state == "effective" && !montero => Some("UI heartbeat"),
            _ => what(name),
        };
        json!({
            "feature": name,
            "state": state,
            "requested": !matches!(state.as_str(), "not_requested"),
            "effective": state == "effective",
            "what": what,
            "reason": reason,
        })
    };
    let device = if profile == Some("ci") {
        json!({
            "feature": "device_state_probes", "state": "not_implemented", "requested": true, "effective": false,
            "what": what("device_state_probes"), "reason": "ci's device state and transition probes are not built yet",
        })
    } else {
        json!({
            "feature": "device_state_probes", "state": "not_requested", "requested": false, "effective": false,
            "what": what("device_state_probes"), "reason": null,
        })
    };
    json!([
        entry("health_probes", "HEALTH_PROBES"),
        entry("settings_entry", "SETTINGS_ENTRY"),
        device,
    ])
}

/// The resolved plan as one JSON object, from plan.env or instance.env.
pub fn report(file: &EnvFile, origin: Origin) -> Value {
    let montero = file.get("MONTERO") == Some("1");
    // An instance from before profiles records MONTERO and nothing of the plan.
    let profiled_record = origin == Origin::Plan || file.get("BUILD_PROFILE").is_some();
    let profile = opt(file, "BUILD_PROFILE");
    let profile_source = match origin {
        Origin::Plan => opt(file, "BUILD_PROFILE_SOURCE").unwrap_or_else(|| "none".into()),
        Origin::Instance if profile.is_some() => "instance".into(),
        Origin::Instance => "none".into(),
    };
    // Without the plan's keys, as an unprofiled build without an override
    // writes and every build before profiles did, MONTERO=1 is the override
    // on that build_profile.sh reads it as, and 0 the builder's default.
    let override_value = opt(file, "MONTERO_OVERRIDE")
        .or_else(|| (origin == Origin::Instance).then(|| if montero { "on" } else { "auto" }.to_string()));
    let override_source = match origin {
        Origin::Plan => opt(file, "MONTERO_OVERRIDE_SOURCE"),
        Origin::Instance if file.get("MONTERO_OVERRIDE").is_some() => Some("instance".into()),
        Origin::Instance => Some("unrecorded".into()),
    };
    let montero_source = match opt(file, "MONTERO_SOURCE") {
        Some(s) => s,
        None if montero => "override".into(),
        None => "builder".into(),
    };
    let unavailable = opt(file, "MONTERO_UNAVAILABLE");
    let requested = match opt(file, "MONTERO_REQUESTED") {
        Some(r) => r == "1",
        None => montero || unavailable.is_some(),
    };
    let overlay = opt(file, "OVERLAY").map(|p| json!({ "path": p, "digest": opt(file, "OVERLAY_DIGEST") }));
    let mut warnings = Vec::new();
    for n in 1.. {
        match opt(file, &format!("PLAN_WARNING_{n}")) {
            Some(w) => warnings.push(w),
            None => break,
        }
    }
    let error = opt(file, "PLAN_ERROR_CODE").map(|code| json!({ "code": code, "message": opt(file, "PLAN_ERROR") }));
    let mut v = json!({
        "recorded": if profiled_record { "plan" } else { "before_profiles" },
        "profile": { "value": profile, "source": profile_source },
        "montero": {
            "effective": montero,
            "requested": requested,
            "source": montero_source,
            "override": { "value": override_value, "source": override_source },
            "unavailable": unavailable,
        },
        "target": {
            "qt": opt(file, "GUEST_QT"),
            "engine_release": opt(file, "ENGINE_RELEASE"),
        },
        "mods": {
            "installed": words(file.get("INSTALLED_MODS")),
            "directory": opt(file, "MONTERO_MODS_DIR"),
            "only": file.get("MONTERO_MODS_ONLY") == Some("1")
                || opt(file, "MONTERO_MODS_DIR").as_deref() == Some("/usr/share/qengine/montero-mods"),
            "requested": profile.as_deref().filter(|p| *p == "ci").map(|_| words(file.get("CI_MODS"))),
        },
        "overlay": overlay,
        // Who sets Engine's LD_PRELOAD; launcher only when the firmware's own
        // launcher was declared to (new_instance.sh --preload-owner).
        "preload_owner": opt(file, "PRELOAD_OWNER").unwrap_or_else(|| "qengine".into()),
        // null until --internal-drive or --no-internal-drive was first given.
        "internal_drive": opt(file, "INTERNAL_DRIVE").map(|v| v == "1"),
        "features": features(file, profile.as_deref(), montero),
        "warnings": warnings,
        "error": error,
    });
    if origin == Origin::Plan {
        v["rebuilds_rootfs"] = json!(file.get("KEEP_ROOTFS") != Some("1"));
        // Layers and snapshots over the instance's images, which a build that
        // replaces one would leave useless.
        v["dependents"] = json!({
            "layers": words(file.get("DEPENDENT_LAYERS")),
            "snapshots": words(file.get("DEPENDENT_SNAPSHOTS")),
        });
    }
    if !profiled_record {
        v["target"] = json!({ "qt": null, "engine_release": null, "note": "not recorded before profiles" });
    }
    v
}

/// The error a refused plan becomes: unsupported for what the target cannot
/// take, conflict for a kept rootfs that would need rebuilding, invalid
/// request for the rest.
pub fn rejection(file: &EnvFile) -> Option<Error> {
    let code = opt(file, "PLAN_ERROR_CODE")?;
    let message = opt(file, "PLAN_ERROR").unwrap_or_else(|| code.clone());
    let status = match code.as_str() {
        "montero_unsupported"
        | "instrumentation_unavailable"
        | "overlay_unsupported"
        | "settings_unsupported"
        | "mods_unsupported"
        | "preload_owner_unsupported"
        | "internal_drive_unsupported" => Status::Unsupported,
        "rebuild_required" | "dependents_exist" | "dependents_unreadable" => Status::Conflict,
        _ => Status::InvalidRequest,
    };
    Some(Error::new(status, &code, message).with_details(json!({ "plan": report(file, Origin::Plan) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(text: &str) -> EnvFile {
        EnvFile::parse(text).unwrap()
    }

    #[test]
    fn before_profiles() {
        let v = report(&env("MONTERO=1\nPRODUCT_CODE=JP24\n"), Origin::Instance);
        assert_eq!(v["recorded"], "before_profiles");
        assert_eq!(v["profile"]["value"], Value::Null);
        assert_eq!(v["montero"]["effective"], true);
        assert_eq!(v["montero"]["source"], "override");
        assert_eq!(v["montero"]["override"]["value"], "on");
        assert_eq!(v["montero"]["override"]["source"], "unrecorded");
        assert_eq!(v["features"][0]["requested"], false);
        let v = report(&env("PRODUCT_CODE=JP24\n"), Origin::Instance);
        assert_eq!(v["montero"]["effective"], false);
        assert_eq!(v["montero"]["source"], "builder");
    }

    #[test]
    fn desktop_instance() {
        let v = report(
            &env(
                "MONTERO=1\nBUILD_PROFILE=desktop\nMONTERO_OVERRIDE=auto\nMONTERO_SOURCE=profile\n\
                 MONTERO_UNAVAILABLE=''\nGUEST_QT=6.7.2\nENGINE_RELEASE=5.3.0\nINSTALLED_MODS=flx10\n\
                 MONTERO_MODS_DIR=/root/montero/mods\nOVERLAY=''\nOVERLAY_DIGEST=\n",
            ),
            Origin::Instance,
        );
        assert_eq!(v["recorded"], "plan");
        assert_eq!(v["profile"]["value"], "desktop");
        assert_eq!(v["profile"]["source"], "instance");
        assert_eq!(v["montero"]["source"], "profile");
        assert_eq!(v["montero"]["override"]["value"], "auto");
        assert_eq!(v["target"]["qt"], "6.7.2");
        assert_eq!(v["mods"]["installed"][0], "flx10");
        assert_eq!(v["mods"]["only"], false);
        assert_eq!(v["overlay"], Value::Null);
        assert_eq!(v["features"][0]["requested"], true);
        assert_eq!(v["features"][0]["effective"], false);
        assert_eq!(v["features"][1]["feature"], "settings_entry");
        assert_eq!(v["features"][1]["requested"], true);
    }

    #[test]
    fn mpcs_probe() {
        let v = report(
            &env("MONTERO=0\nBUILD_PROFILE=ci\nMONTERO_OVERRIDE=auto\nHEALTH_PROBES=effective\n"),
            Origin::Instance,
        );
        let f = &v["features"][0];
        assert_eq!((&f["effective"], &f["what"]), (&json!(true), &json!("UI heartbeat")));
        // One built before there was one for it, as ever.
        let v = report(
            &env("MONTERO=0\nBUILD_PROFILE=desktop\nMONTERO_OVERRIDE=auto\nHEALTH_PROBES=unsupported\n"),
            Origin::Instance,
        );
        let f = &v["features"][0];
        assert_eq!(
            (&f["effective"], &f["what"]),
            (&json!(false), &json!("UI heartbeat and initialization"))
        );
    }

    #[test]
    fn unavailable_and_refused() {
        let f = env(
            "BUILD_PROFILE=desktop\nBUILD_PROFILE_SOURCE=argument\nMONTERO_OVERRIDE=auto\n\
             MONTERO_OVERRIDE_SOURCE=default\nMONTERO_REQUESTED=1\nMONTERO_SOURCE=profile\nMONTERO=0\n\
             MONTERO_UNAVAILABLE=this\\ rootfs\\ has\\ Qt\\ 5.12.4\\ and\\ MONTERO\\ needs\\ Qt\\ 6\n\
             KEEP_ROOTFS=0\nPLAN_WARNING_1=MONTERO\\ is\\ left\\ out\nPLAN_ERROR_CODE=''\n",
        );
        let v = report(&f, Origin::Plan);
        assert_eq!(v["montero"]["requested"], true);
        assert_eq!(v["montero"]["effective"], false);
        assert_eq!(
            v["montero"]["unavailable"],
            "this rootfs has Qt 5.12.4 and MONTERO needs Qt 6"
        );
        assert_eq!(
            v["features"][0]["reason"],
            "needs MONTERO, which this build does not have"
        );
        assert_eq!(v["rebuilds_rootfs"], true);
        assert_eq!(v["warnings"][0], "MONTERO is left out");
        assert!(rejection(&f).is_none());

        let f = env("PLAN_ERROR_CODE=montero_unsupported\nPLAN_ERROR='no Qt 6'\n");
        let e = rejection(&f).unwrap();
        assert_eq!(e.status, Status::Unsupported);
        assert_eq!(e.code, "montero_unsupported");
        let f = env("PLAN_ERROR_CODE=rebuild_required\n");
        assert_eq!(rejection(&f).unwrap().status, Status::Conflict);
        let f = env("PLAN_ERROR_CODE=ci_minimal_instrumented\n");
        assert_eq!(rejection(&f).unwrap().status, Status::InvalidRequest);
    }

    #[test]
    fn runtime_profiles() {
        let mut o = StartOptions {
            profile: Some("boot".into()),
            ..Default::default()
        };
        apply_runtime(&mut o).unwrap();
        assert_eq!(o.audio_backend.as_deref(), Some("none"));
        // A per-run option wins over the profile.
        let mut o = StartOptions {
            profile: Some("boot".into()),
            audio_backend: Some("coreaudio".into()),
            ..Default::default()
        };
        apply_runtime(&mut o).unwrap();
        assert_eq!(o.audio_backend.as_deref(), Some("coreaudio"));
        let mut o = StartOptions {
            profile: Some("desktop".into()),
            ..Default::default()
        };
        assert_eq!(apply_runtime(&mut o).unwrap_err().code, "build_profile_at_start");
        let mut o = StartOptions::default();
        apply_runtime(&mut o).unwrap();
        assert_eq!(o.audio_backend, None);

        let boot = StartOptions {
            profile: Some("boot".into()),
            ..Default::default()
        };
        assert_eq!(boot_display(&boot, "sdl-gl").as_deref(), Some("egl-vnc"));
        assert_eq!(boot_display(&boot, "cocoa").as_deref(), Some("vnc"));
        assert_eq!(boot_display(&boot, "egl-vnc"), None);
        let chosen = StartOptions {
            display: Some("sdl".into()),
            ..boot.clone()
        };
        assert_eq!(boot_display(&chosen, "sdl"), None);
        assert_eq!(boot_display(&StartOptions::default(), "sdl"), None);
    }

    #[test]
    fn ci_mods_only() {
        let v = report(
            &env(
                "MONTERO=1\nBUILD_PROFILE=ci\nMONTERO_OVERRIDE=auto\nMONTERO_SOURCE=profile\nCI_MODS=''\n\
                 INSTALLED_MODS=''\nMONTERO_MODS_DIR=/usr/share/qengine/montero-mods\n",
            ),
            Origin::Instance,
        );
        assert_eq!(v["mods"]["only"], true);
        assert_eq!(v["mods"]["requested"], json!([]));
        assert_eq!(v["features"][1]["requested"], false);
    }
}
