#!/usr/bin/env -S uv run --script
"""Exercise two disposable runs and a killed input writer on Linux."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
from time import sleep

ROOT = Path(__file__).resolve().parents[2]
CLI = [os.environ.get("QENGINE_CLI", ROOT / "build/cli/qengine"), "--json"]


def call(*args, error=None):
    process = subprocess.run([*CLI, *args], cwd=ROOT, stdout=subprocess.PIPE, timeout=100)
    result = json.loads(process.stdout)
    if result.get("error") != error or bool(process.returncode) != bool(error):
        raise RuntimeError(args, result)
    return result


def interrupt(session, command, sig):
    with subprocess.Popen([*CLI, *command, "5000"], cwd=ROOT, stdout=subprocess.PIPE) as writer:
        try:
            sleep(0.8)
            call("tap", session, "10", "10", error="input_busy")
            writer.send_signal(sig)
            output = writer.communicate(timeout=4)[0]
            if sig != signal.SIGKILL and json.loads(output).get("error") != "interrupted":
                raise RuntimeError(output)
        finally:
            if writer.poll() is None:
                writer.kill()


def check(first, second):
    live = []
    try:
        for instance in (first, second):
            live.append(call("start", instance, "--accel", "rootstock"))
        panel, other = live
        a, b = panel["id"], other["id"]
        if a == b or panel["vnc"] == other["vnc"] or panel["ssh"] == other["ssh"]:
            raise RuntimeError("shared endpoints")
        call("wait", a, "login", "90000")
        call("sshd", a)
        call("wait", a, "guest", "10000")
        call("wait", a, "application", "100", error="probe_unavailable")
        for run in live:
            call("capture", run["id"], str(Path(run["directory"]) / "frame.ppm"))
            call("capture", run["id"], "invalid.ppm", str(run["heads"]), error="invalid_head")
        # A stale socket path must not authorize quit on the other VM.
        record = Path(panel["directory"]) / "run.json"
        saved = record.read_bytes()
        try:
            record.write_text(json.dumps(dict(panel, runtime=other["runtime"])))
            call("stop", a, error="stale_run")
        finally:
            record.write_bytes(saved)
        call("status", b)
        # Engine enumerates MIDI twice during startup. Wait for it to light
        # the surface before checking whether a new client gets those lamps.
        for _ in range(30):
            if call("press", a, "deck1.cue")["lamp_replay"]:
                break
            sleep(1)
        else:
            raise RuntimeError("surface never lit")
        def releases():
            log = call("exec", a, "journalctl -u midibridge --no-pager")["stdout"]
            return [line.partition("released host note ")[2] for line in log.splitlines()
                    if "released host note " in line]

        before = releases()
        for note in ("deck1.cue", "deck1.jog"):
            interrupt(a, ["press", a, note], signal.SIGKILL)
            if not call("press", a, note)["lamp_replay"]:
                raise RuntimeError("missing lamp replay")
        released = releases()[len(before):]
        if len(set(released)) != 2:
            raise RuntimeError("expected two distinct guest releases", released)
        for sig in (signal.SIGINT, signal.SIGTERM):
            interrupt(a, ["press", a, "deck1.cue"], sig)
        interrupt(a, ["tap", a, "800", "106"], signal.SIGKILL)
        call("tap", a, "800", "160")
        call("stop", b)
        live.pop()
        call("status", a)
    finally:
        for run in reversed(live):
            call("stop", run["id"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("jp24")
    parser.add_argument("other")
    args = parser.parse_args()
    check(args.jp24, args.other)
