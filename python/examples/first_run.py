"""Click through an application's first-run pages: boot, wait until the first
one is drawn, then tap where told, with a screenshot before and after each tap.

    uv run --project python python python/examples/first_run.py acvg-3.11.0 \
        --out build/first-run.1 --tap 640,640

That is NEXT on the welcome page of the MPC Live III, 1280x800, on 3.11.0.
Coordinates are the display's own pixels, so read them off a screenshot. The
session is ephemeral: the next run finds the same first page.

Results land in --out: before-N.png, after-N.png and everything collect writes.
"""

import argparse
import json
import sys
from pathlib import Path

from first_slice import wait_for_app

from qengine_client import NotObserved, QEngine, QEngineError


def numbers(count: int):
    def parse(text: str) -> tuple:
        values = tuple(int(v) for v in text.split(","))
        if len(values) != count:
            raise ValueError
        return values
    parse.__name__ = "point" if count == 2 else "region"
    return parse


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("instance")
    ap.add_argument("--out", required=True)
    ap.add_argument("--tap", action="append", required=True, type=numbers(2), metavar="X,Y")
    ap.add_argument("--ignore", action="append", default=[], type=numbers(4), metavar="X,Y,W,H",
                    help="a part of the screen that never stops, such as a clock")
    # The console an application starts over is still as well, and about 0.002
    # of it is lit. Engine 5.4.0's first page on JP24 is dark too, with 0.024.
    ap.add_argument("--min-lit", type=float, default=0.02)
    ap.add_argument("--accel", default="tcg")
    ap.add_argument("--lease", default="30m")
    ap.add_argument("--qengine", default="qengine")
    a = ap.parse_args()
    out = Path(a.out)

    q = QEngine(binary=a.qengine)
    try:
        with q.session(a.instance, out=str(out), stop_force=True, lease=a.lease, require_accel=a.accel,
                       ephemeral=True, display="vnc", audio_backend="none") as s:
            print("session", s.id, file=sys.stderr)
            wait_for_app(s, 600)
            for n, (x, y) in enumerate(a.tap, 1):
                # A splash screen is still and lit too, more than the page after
                # it on that JP24, so wait for the button first and only then
                # for the page. Both have to be brighter than black.
                s.wait_screen_stable(region=(max(x - 20, 0), max(y - 10, 0), 40, 20), min_lit=0.5, timeout=300)
                s.wait_screen_stable(period=5, min_lit=a.min_lit, ignore=a.ignore, timeout=120)
                s.screenshot(str(out / f"before-{n}.png"))
                missed = None
                try:
                    result = s.tap(x, y, observe="screen", observe_timeout=30, timeout=60)
                except NotObserved as e:
                    missed, result = e, e.details
                print(json.dumps({"tap": [x, y], **{k: result[k] for k in ("sent", "accepted", "observed")}}))
                if missed is None:
                    s.wait_screen_stable(period=5, min_lit=a.min_lit, ignore=a.ignore, timeout=120)
                s.screenshot(str(out / f"after-{n}.png"))
                # The next tap is meant for a page that did not come.
                if missed:
                    raise missed
    except QEngineError as e:
        print(f"failed: {type(e).__name__}: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
