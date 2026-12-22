"""The API plan's First slice, locally: reserve, start leased, prepare access,
wait for the application, check it is stable, screenshot, then collect and stop whatever
happened.

    uv run --project python python python/examples/first_slice.py api-boot-jp24 \
        --accel hvf --out build/boot.1

Results land in --out: start.json, health.json, setup.png and everything
collect writes. Assertions are this script's; the client only reports.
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


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("instance")
    ap.add_argument("--out", required=True)
    ap.add_argument("--accel", default="kvm")
    ap.add_argument("--lease", default="15m")
    ap.add_argument("--qengine", default="qengine")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)

    q = QEngine(binary=a.qengine)
    (out / "instance.json").write_text(json.dumps(q.inspect(a.instance), indent=2))
    try:
        with q.session(a.instance, out=str(out), lease=a.lease, require_accel=a.accel,
                       ephemeral=True, audio_backend="none") as s:
            print("session", s.id, file=sys.stderr)
            (out / "start.json").write_text(json.dumps(s.started, indent=2))
            assert s.started["accel_actual"] == a.accel, s.started["accel_actual"]
            wait_for_app(s, 300)
            health = s.health(observe=10, require_stable_app=True)
            (out / "health.json").write_text(json.dumps(health, indent=2))
            shot = s.screenshot(str(out / "setup.png"))
            # A console is mostly black in a handful of colours; an application's UI is not.
            assert shot["stats"]["sampled_colors"] > 32, shot["stats"]
            print("screenshot", shot["path"], shot["stats"], file=sys.stderr)
    except QEngineError as e:
        print(f"failed: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    print("collected", s.collected and len(s.collected["items"]), "items; stop:",
          s.stopped and s.stopped["stop"]["steps"], file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
