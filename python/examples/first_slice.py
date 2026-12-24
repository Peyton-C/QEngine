"""The API plan's First slice: reserve, start leased, prepare access, wait for
the application, check it is stable, screenshot, then collect and stop whatever
happened.

    uv run --project python python python/examples/first_slice.py api-boot-jp24 \
        --accel hvf --out build/boot.1

With --host the instance is pushed to that ssh destination and runs there, with
every command issued from here. A ci-minimal build is first checked to be
uninstrumented.

Results land in --out: instance.json, start.json, health.json, setup.png and
everything collect writes, and with --host probe.json and push.json. Assertions
are this script's; the client only reports.
"""

import argparse
import json
import sys
import time
from pathlib import Path

from qengine_client import QEngine, QEngineError, Timeout


def wait_for_app(s, seconds: int) -> None:
    """Wait for the application, preparing access again as needed: MPC Sample's
    takes the guest's network down as it starts, and SSH with it."""
    deadline = time.monotonic() + seconds
    while True:
        left = max(1, int(deadline - time.monotonic()))
        try:
            s.access_prepare(timeout=left)
            s.wait("app-running", timeout=min(30, left))
            # It can have gone just after that answer.
            s.access_prepare(timeout=max(1, int(deadline - time.monotonic())))
            return
        except Timeout:
            if time.monotonic() >= deadline:
                raise


def screenshot_of_ui(s, path: str, seconds: int) -> dict:
    """A console and a boot logo are a handful of colours; an application's UI is
    not. Engine 5.4.0 as JC11S is up and stable about 25 s before it draws its own
    on a Raspberry Pi 400."""
    deadline = time.monotonic() + seconds
    while True:
        shot = s.screenshot(path)
        if shot["stats"]["sampled_colors"] > 32:
            return shot
        assert time.monotonic() < deadline, shot["stats"]
        time.sleep(3)


def is_ci_minimal(report: dict) -> bool:
    """By the build's manifest or by instance.env, whichever says so."""
    build = report["build"]
    manifest = (build.get("build_info") or {}).get("summary") or {}
    profile = (build.get("plan") or {}).get("profile") or {}
    return "ci-minimal" in (manifest.get("profile"), profile.get("value"))


def prepare_host(q: QEngine, local: QEngine, instance: str, report: dict, out: Path) -> None:
    if is_ci_minimal(report):
        report = local.inspect(instance, "--require-uninstrumented")
        (out / "instance.json").write_text(json.dumps(report, indent=2))
    (out / "probe.json").write_text(json.dumps(q.host_probe(), indent=2))
    (out / "push.json").write_text(json.dumps(q.push(instance), indent=2))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("instance")
    ap.add_argument("--out", required=True)
    ap.add_argument("--accel", default="kvm")
    ap.add_argument("--lease", default="15m")
    ap.add_argument("--qengine", default="qengine")
    ap.add_argument("--host", help="ssh destination to push the instance to and run it on")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)

    local = QEngine(binary=a.qengine)
    q = QEngine(binary=a.qengine, host=a.host)
    report = local.inspect(a.instance)
    (out / "instance.json").write_text(json.dumps(report, indent=2))
    try:
        if a.host:
            prepare_host(q, local, a.instance, report, out)
        with q.session(a.instance, out=str(out), lease=a.lease, require_accel=a.accel,
                       ephemeral=True, audio_backend="none") as s:
            print("session", s.id, file=sys.stderr)
            (out / "start.json").write_text(json.dumps(s.started, indent=2))
            assert s.started["accel_actual"] == a.accel, s.started["accel_actual"]
            wait_for_app(s, 300)
            health = s.health(observe=10, require_stable_app=True)
            (out / "health.json").write_text(json.dumps(health, indent=2))
            shot = screenshot_of_ui(s, str(out / "setup.png"), 120)
            print("screenshot", shot["path"], shot["stats"], file=sys.stderr)
    except QEngineError as e:
        print(f"failed: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    print("collected", s.collected and len(s.collected["items"]), "items; stop:",
          s.stopped and s.stopped["stop"]["steps"], file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
