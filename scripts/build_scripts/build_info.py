#!/usr/bin/env python3
"""build_info.py: write a build's identity, build-info.json, in three steps.

    build_info.py begin --out DRAFT --repo DIR --build-id ID --firmware PATH [KEY=VALUE ...]
    build_info.py display --draft DRAFT --out display.js
    build_info.py finalize --draft DRAFT --out FINAL [--qt X] [--release Y]
                           [--mods STAGED --mods-dest DIR --mods-root SRC] [--collector 0|1]
                           [--probe LIBRARY]

begin runs first, in new_instance.sh as soon as the plan is resolved, or in a
rootfs builder run by hand that finds no draft: the build ID is already
assigned by then (build_job.sh), and nothing about the guest is built yet. It
records the firmware image's digest, QEngine's version, the Git revision and
whether the checkout had changes, the UTC time, the profile and the explicit
overrides. KEY=VALUE pairs are the plan's settings as new_instance.sh records
them (BUILD_PROFILE, MONTERO_OVERRIDE, ...).

display writes the fields the Settings entry shows, and only those, as a QML
JavaScript library compiled into the entry's mod: version, revision with a
dirty marker, profile, build date and build ID. Nothing else of the manifest
goes into a mod, so the mods can be hashed afterwards without a cycle.

finalize runs in the builder once the mods are built and before the rootfs is
assembled: it hashes the staged .rcc files and the health probe's library, which
are the ones the builder copies in, adds the release and Qt the rootfs states, and writes the manifest
the builder puts in the guest and new_instance.sh publishes beside
instance.env. Its output is written whole and renamed into place.

The revision is the checkout the build ran from, read at build time. Nothing
reads it later from whatever is checked out then.
"""

import argparse
import datetime
import hashlib
import json
import os
import re
import subprocess
import sys
import xml.etree.ElementTree as ET

SCHEMA = "qengine.build-info"
SCHEMA_VERSION = 1
# The mods that are QEngine's own instrumentation, as opposed to mods a user
# or a profile adds for what they do in Engine.
QENGINE_MODS = ("qengine-health", "qengine-settings")
# Where build_mpc_rootfs.sh puts shims/qengine-health.
PROBE_PATH = "/root/qengine-health.so"


def write_json(path, value):
    tmp = "%s.%d.partial" % (path, os.getpid())
    with open(tmp, "w") as f:
        json.dump(value, f, indent=2, sort_keys=False)
        f.write("\n")
    os.replace(tmp, path)


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def qengine_version(repo):
    try:
        with open(os.path.join(repo, "Cargo.toml")) as f:
            text = f.read()
    except OSError:
        return None
    section = re.search(r"^\[workspace\.package\]\s*$(.*?)(?=^\[|\Z)", text, re.M | re.S)
    m = re.search(r'^version\s*=\s*"([^"]+)"', section.group(1) if section else text, re.M)
    return m.group(1) if m else None


def git(repo, *args):
    try:
        p = subprocess.run(
            ["git", "--no-optional-locks", "-C", repo, *args],
            capture_output=True, text=True, timeout=60,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return p.stdout if p.returncode == 0 else None


def revision(repo):
    """The commit and whether the checkout differs from it, untracked files
    included: a new mod or shim nobody has added yet still changes the build."""
    head = git(repo, "rev-parse", "--verify", "HEAD")
    if head is None:
        return None, None
    status = git(repo, "status", "--porcelain", "--untracked-files=normal")
    return head.strip(), (None if status is None else status.strip() != "")


def words(v):
    return v.split() if v else []


def begin(a):
    plan = {}
    for kv in a.settings:
        k, sep, v = kv.partition("=")
        if not sep or not re.fullmatch(r"[A-Z][A-Z0-9_]*", k):
            sys.exit("build_info.py: settings are KEY=VALUE, got %r" % kv)
        plan[k] = v
    get = lambda k: plan.get(k) or None  # noqa: E731
    rev, dirty = revision(a.repo)
    override = get("MONTERO_OVERRIDE")
    override_source = get("MONTERO_OVERRIDE_SOURCE")
    overlay_digest = get("OVERLAY_DIGEST")
    draft = {
        "schema": SCHEMA,
        "schema_version": SCHEMA_VERSION,
        "build_id": a.build_id,
        "firmware": {
            "file": os.path.basename(a.firmware),
            "image_sha256": sha256_file(a.firmware),
            "product_code": get("PRODUCT_CODE"),
            # A code nobody chose is the builder's default, which some
            # builders work out from the rootfs, so it stays null.
            "product_code_source": "builder_default" if not get("PRODUCT_CODE") else get("PRODUCT_CODE_SOURCE"),
            "architecture": get("ARCH"),
            "device": get("DEVICE"),
            "release": get("ENGINE_RELEASE"),
            "qt": get("GUEST_QT"),
        },
        "build": {
            "qengine_version": qengine_version(a.repo),
            "git_revision": rev,
            "git_dirty": dirty,
            "built_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "builder": get("BUILDER"),
            "profile": get("BUILD_PROFILE"),
            "profile_source": get("BUILD_PROFILE_SOURCE") or "none",
            # Only what someone chose rather than what a profile or builder
            # defaulted to.
            "overrides": {
                "montero": ({"value": override, "source": override_source}
                            if override and override != "auto" else None),
                # Asked for now or carried forward from an earlier --mods.
                "mods": (words(get("CI_MODS"))
                         if get("BUILD_PROFILE") == "ci" and (plan.get("CI_MODS_GIVEN") == "1" or get("CI_MODS"))
                         else None),
                "product_code": get("PRODUCT_CODE") if get("PRODUCT_CODE_SOURCE") in ("argument", "instance") else None,
                "overlay": {"digest": overlay_digest} if overlay_digest else None,
                "audio_card_name": get("AUDIO_CARD_NAME"),
                # The firmware's launcher sets Engine's preload (--preload-owner).
                "preload_owner": "launcher" if get("PRELOAD_OWNER") == "launcher" else None,
                "internal_drive": {"1": True, "0": False}.get(plan.get("INTERNAL_DRIVE")),
            },
        },
        "features": {
            "montero": {
                "effective": plan.get("MONTERO") == "1",
                "source": get("MONTERO_SOURCE") or "builder",
                "unavailable": get("MONTERO_UNAVAILABLE"),
            },
            "mods_dir": get("MONTERO_MODS_DIR"),
            "mods_only": plan.get("MONTERO_MODS_ONLY") == "1",
            # None when a builder run by hand began the draft: then whatever
            # it staged is what it installs.
            "installed_mods": words(get("INSTALLED_MODS")) if "INSTALLED_MODS" in plan else None,
            "health_probes": {
                "state": get("HEALTH_PROBES") or "not_requested",
                "reason": get("HEALTH_PROBES_REASON"),
                "what": "UI heartbeat and initialization" if get("HEALTH_PROBES") == "effective" else None,
                "channel": "qengine/health" if get("HEALTH_PROBES") == "effective" else None,
            },
            "device_state_probes": {
                "state": "not_implemented" if get("BUILD_PROFILE") == "ci" else "not_requested",
                "reason": "ci's device state and transition probes are not built yet" if get("BUILD_PROFILE") == "ci" else None,
            },
            "settings_entry": {
                "state": get("SETTINGS_ENTRY") or "not_requested",
                "reason": get("SETTINGS_ENTRY_REASON"),
            },
            "telemetry_blocked": True,
        },
        "draft": True,
    }
    if get("HEALTH_PROBE_KIND") == "app":
        # A library preloaded into the application, which reports its message loop
        # alone. Said whether or not this build has it, so one without can be told
        # from a build made before there was one.
        hp = draft["features"]["health_probes"]
        hp["kind"] = "preload"
        hp["library"] = None
        if hp["state"] == "effective":
            hp["what"] = "UI heartbeat"
    write_json(a.out, draft)


def display(a):
    with open(a.draft) as f:
        d = json.load(f)
    b = d["build"]
    rev = b.get("git_revision")
    shown = (rev[:12] if rev else "unknown") + ("-dirty" if b.get("git_dirty") else "")
    fields = {
        "version": b.get("qengine_version") or "unknown",
        "revision": shown,
        "profile": b.get("profile") or "none",
        "built": (b.get("built_at") or "")[:10] or "unknown",
        "buildId": d["build_id"],
    }
    lines = ["// Generated by build_info.py display for build %s. Do not edit." % d["build_id"], ".pragma library"]
    for k, v in fields.items():
        lines.append("var %s = %s;" % (k, json.dumps(v)))
    tmp = "%s.%d.partial" % (a.out, os.getpid())
    with open(tmp, "w") as f:
        f.write("\n".join(lines) + "\n")
    os.replace(tmp, a.out)


def autoload_of(mods_root, mod):
    """The qrc:/montero/autoload files a mod's .qrc puts in, which is how its
    initialization shows in MONTERO's log."""
    out = []
    src = os.path.join(mods_root, mod)
    for name in sorted(os.listdir(src)) if os.path.isdir(src) else []:
        if not name.endswith(".qrc"):
            continue
        root = ET.parse(os.path.join(src, name)).getroot()
        for res in root.iter("qresource"):
            prefix = "/" + (res.get("prefix") or "").strip("/")
            for f in res.iter("file"):
                path = (prefix.rstrip("/") + "/" + (f.get("alias") or f.text or "").strip()).replace("//", "/")
                if path.startswith("/montero/autoload/") and path.endswith(".qml"):
                    out.append("qrc:" + path)
    return out


def finalize(a):
    with open(a.draft) as f:
        d = json.load(f)
    fw = d["firmware"]
    # The image the builder extracted must be the one begin hashed, and what
    # the builder read off its rootfs must agree with what the plan read.
    if a.firmware and sha256_file(a.firmware) != fw["image_sha256"]:
        sys.exit("build_info.py: %s changed during the build" % a.firmware)
    for key, got in (("qt", a.qt), ("release", a.release)):
        if got and fw.get(key) and fw[key] != got:
            sys.exit("build_info.py: the plan read %s %s and the builder %s" % (key, fw[key], got))
    if a.qt is not None and not fw.get("qt"):
        fw["qt"] = a.qt or None
    if a.release is not None and not fw.get("release"):
        fw["release"] = a.release or None
    fw["release_source"] = "rootfs" if fw.get("release") else "unknown"
    feats = d["features"]
    mods = []
    if a.mods and os.path.isdir(a.mods):
        for mod in sorted(os.listdir(a.mods)):
            mdir = os.path.join(a.mods, mod)
            if not os.path.isdir(mdir):
                continue
            files = []
            for name in sorted(os.listdir(mdir)):
                if name.endswith(".rcc"):
                    files.append({
                        "path": "%s/%s/%s" % (a.mods_dest.rstrip("/"), mod, name),
                        "sha256": sha256_file(os.path.join(mdir, name)),
                    })
            mods.append({
                "id": mod,
                "qengine": mod in QENGINE_MODS,
                "files": files,
                "autoload": autoload_of(a.mods_root, mod) if a.mods_root else [],
            })
    installed = feats.get("installed_mods")
    built = [m["id"] for m in mods]
    if installed is None:
        feats["installed_mods"] = built
    elif feats["montero"]["effective"] and sorted(built) != sorted(installed):
        sys.exit("build_info.py: the build staged mods %s, and the plan installs %s" % (built, installed))
    feats["mods"] = mods
    # A feature the manifest calls effective must have its mod in the build.
    preloaded = feats["health_probes"].get("kind") == "preload"
    for feature, mod in (("health_probes", "qengine-health"), ("settings_entry", "qengine-settings")):
        if feature == "health_probes" and preloaded:
            continue
        if feats[feature]["state"] == "effective" and mod not in built:
            sys.exit("build_info.py: %s is effective and the build staged no %s" % (feature, mod))
    feats["collector"] = {
        "effective": a.collector == "1",
        "unit": "qengine-health.service" if a.collector == "1" else None,
        "path": "/root/healthcollector" if a.collector == "1" else None,
    }
    if (feats["health_probes"]["state"] == "effective") != (a.collector == "1"):
        sys.exit("build_info.py: the health probes are %s and the collector is %s"
                 % (feats["health_probes"]["state"], "in" if a.collector == "1" else "out"))
    if preloaded and feats["health_probes"]["state"] == "effective":
        if not a.probe:
            sys.exit("build_info.py: the health probe is effective and the build has no library of it")
        feats["health_probes"]["library"] = {"path": PROBE_PATH, "sha256": sha256_file(a.probe)}
    elif a.probe:
        sys.exit("build_info.py: the build has a health probe's library and the plan none")
    d.pop("draft", None)
    write_json(a.out, d)


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    b = sub.add_parser("begin")
    b.add_argument("--out", required=True)
    b.add_argument("--repo", required=True)
    b.add_argument("--build-id", required=True)
    b.add_argument("--firmware", required=True)
    b.add_argument("settings", nargs="*")
    s = sub.add_parser("display")
    s.add_argument("--draft", required=True)
    s.add_argument("--out", required=True)
    f = sub.add_parser("finalize")
    f.add_argument("--draft", required=True)
    f.add_argument("--out", required=True)
    f.add_argument("--qt")
    f.add_argument("--release")
    f.add_argument("--mods")
    f.add_argument("--mods-dest", default="/root/montero/mods")
    f.add_argument("--mods-root")
    f.add_argument("--collector", default="0")
    f.add_argument("--probe")
    f.add_argument("--firmware")
    a = p.parse_args()
    {"begin": begin, "display": display, "finalize": finalize}[a.cmd](a)


if __name__ == "__main__":
    main()
