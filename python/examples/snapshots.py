"""Boot once, then test from a snapshot: a setup session on a layer ends in a
snapshot, two restores of it run at once and each writes its own file, and a
third goes into a named layer, is stopped with force and started again cold.

    uv run --project python python python/examples/snapshots.py acvg-3.11.0 \
        --accel tcg --out build/snapshots.1

Works for any family whose application qengine knows. Each session's
diagnostics land in a directory of --out. The layers, the snapshot and every
session are gone when it ends, whichever way it ends. Assertions are this
script's; the client only reports.
"""

import argparse
import sys
import time
import uuid
from pathlib import Path

from first_slice import wait_for_app

from qengine_client import LayerNotFound, QEngine, QEngineError, RestoreFailed, SnapshotNotFound

# On the data disk of every platform: bound from /data on RK3588, under the
# /var overlay on RK3288.
FILE = "/var/lib/qengine-example"


def write(s, word: str) -> None:
    s.exec(["sh", "-c", f"echo {word} > {FILE}"])


def read(s) -> str:
    return s.exec(["cat", FILE])["stdout"].strip()


def run(q: QEngine, instance: str, name: str, out: Path, lease: str, accel: str, settle: float) -> None:
    def session(directory: str, **start):
        # Nothing here outlives the run, so no stop has to wait for the guest.
        # Every start asks for the same launch: a snapshot resumes only on the
        # devices it was made with, and none has been made with a virgl display.
        print("starting", directory, file=sys.stderr)
        return q.session(instance, out=str(out / directory), stop_force=True, lease=lease, require_accel=accel,
                         display="vnc", audio_backend="none", **start)

    with session("setup", layer=f"{name}-setup") as s:
        wait_for_app(s, 600)
        s.health(observe=10, require_stable_app=True)
        # Stable is not finished loading: the MPC Live's MPC, under TCG, opens its
        # audio half a minute later, and a thread of its loading that the
        # snapshot caught would be missed in every restore.
        time.sleep(settle)
        write(s, "setup")
        made = s.snapshot(name)
        print("snapshot", made["name"], made["size_bytes"], "bytes; paused ms", made["timing"]["paused_ms"],
              file=sys.stderr)

    # With observe, a start returns once SSH works and the application has
    # lasted the window, so there is no access to prepare.
    restore = {"from_snapshot": name, "observe": 10, "attempts": 3}
    with session("one", **restore) as one, session("two", **restore) as two:
        for s in (one, two):
            assert s.started["kind"] == "restore", s.started["kind"]
            print(s.id, "attempts", len(s.started["restore"]["attempts"]), "ssh", s.started["endpoints"]["ssh"],
                  file=sys.stderr)
            assert read(s) == "setup"
        # Both run, on ports of their own, and neither sees the other's disk.
        assert one.started["endpoints"]["ssh"] != two.started["endpoints"]["ssh"]
        write(one, "one")
        write(two, "two")
        assert (read(one), read(two)) == ("one", "two")

    # A power cut: only what the guest synced is on the layer afterwards.
    with session("cut", layer=f"{name}-cut", **restore) as s:
        write(s, "cut")
        s.exec(["sync"])
    with session("cold", layer=f"{name}-cut") as s:
        assert s.started["kind"] == "boot", s.started["kind"]
        wait_for_app(s, 600)
        assert read(s) == "cut"


def remove(q: QEngine, instance: str, name: str) -> list:
    """Remove what the run made, each whatever became of the others, and return
    what is still there. The names are this run's alone, so one that is missing
    was never made, or went with the restore that made it."""
    left = []
    for removal, entry in ((q.snapshot_remove, name), (q.layer_remove, f"{name}-setup"),
                           (q.layer_remove, f"{name}-cut")):
        try:
            removal(instance, entry)
        except (LayerNotFound, SnapshotNotFound):
            pass
        except Exception as e:
            left.append(f"{entry}: {e}")
    return left


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("instance")
    ap.add_argument("--out", required=True)
    ap.add_argument("--accel", default="tcg")
    ap.add_argument("--lease", default="30m")
    ap.add_argument("--settle", type=float, default=60, help="seconds to let a stable application finish loading")
    ap.add_argument("--qengine", default="qengine")
    a = ap.parse_args()

    q = QEngine(binary=a.qengine)
    name = f"example-{uuid.uuid4().hex[:8]}"
    code = 0
    try:
        run(q, a.instance, name, Path(a.out), a.lease, a.accel, a.settle)
    except RestoreFailed as e:
        print(f"restore failed, last with {e.reason}: {e}", file=sys.stderr)
        code = 1
    except QEngineError as e:
        print(f"failed: {type(e).__name__}: {e}", file=sys.stderr)
        code = 1
    finally:
        for left in remove(q, a.instance, name):
            print("not removed:", left, file=sys.stderr)
            code = 1
    return code


if __name__ == "__main__":
    sys.exit(main())
