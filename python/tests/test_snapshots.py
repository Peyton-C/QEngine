"""Layers, snapshots and restores through the client, and the snapshots example
from end to end, against a fake qengine that keeps sessions, layers, snapshots
and each guest's file in one JSON document. Nothing boots:

    uv run --project python python -m unittest discover -s python/tests
"""

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from qengine_client import (
    Conflict, GuestFailure, InvalidRequest, LayerNotFound, QEngine, RestoreFailed, RestoreUnstable, SnapshotNotFound,
    Timeout, Unsupported,
)

EXAMPLE = Path(__file__).parents[1] / "examples" / "snapshots.py"

# FAKE_FAIL is the start of a command, as "start --from", that fails with
# FAKE_ERROR: status, code and details as JSON. A leading number is which match
# fails, "2 start --from" for the second.
FAKE = r'''#!/usr/bin/env python3
import json, os, sys
home = os.environ["FAKE_HOME"]
args = [a for a in sys.argv[1:] if a != "--json"]
with open(home + "/log", "a") as f:
    f.write(json.dumps(args) + "\n")
state = {"n": 0, "sessions": {}, "layers": {}, "snapshots": {}, "matched": 0}
if os.path.exists(home + "/state"):
    state = json.load(open(home + "/state"))
def end(status, body, key, rc):
    with open(home + "/state", "w") as f:
        json.dump(state, f)
    print(json.dumps({"api_version": 1, "operation": args[0], "id": None, "status": status, key: body}))
    sys.exit(rc)
def ok(result): end("ok", result, "result", 0)
def err(status, code, details=None): end(status, {"code": code, "message": code, "details": details}, "error", 5)
def opt(name): return args[args.index(name) + 1] if name in args else None

which, words = 1, os.environ.get("FAKE_FAIL", "").split()
if words and words[0].isdigit(): which, words = int(words[0]), words[1:]
if words and args[0] == words[0] and all(w in args for w in words):
    state["matched"] += 1
    if state["matched"] == which: err(*json.loads(os.environ["FAKE_ERROR"]))

op, sessions = args[0], state["sessions"]
if op == "reserve":
    state["n"] += 1
    id = "session%03d" % state["n"]
    sessions[id] = {"state": "reserved"}
    ok({"id": id})
if op == "start":
    id, layer, snap = opt("--session"), opt("--layer"), opt("--from")
    if snap and snap not in state["snapshots"]: err("invalid_request", "snapshot_not_found")
    if snap and layer in state["layers"]: err("conflict", "layer_exists")
    created = bool(layer) and layer not in state["layers"]
    disk = state["snapshots"][snap] if snap else state["layers"].get(layer, "")
    if layer: state["layers"][layer] = disk
    running = [i for i, s in sessions.items() if s["state"] == "running"]
    sessions[id] = {"state": "running", "layer": layer, "memory": disk, "disk": disk, "beside": running}
    ok({"id": id, "kind": "restore" if snap else "boot", "endpoints": {"ssh": "127.0.0.1:" + str(2200 + state["n"])},
        "disks": {"layer": layer, "layer_created": created}, "restore": {"attempts": [{}]} if snap else None})
if op == "stop":
    sessions[args[1]]["state"] = "exited"
    ok({"stop": {"steps": []}})
if op == "exec":
    s, argv = sessions[args[1]], args[args.index("--") + 1:]
    if s["state"] != "running": err("conflict", "session_not_running")
    if argv[0] == "sh": s["memory"] = argv[2].split()[1]
    # Only a sync reaches the layer: every stop here is a power cut.
    if argv[0] == "sync" and s["layer"]: state["layers"][s["layer"]] = s["memory"]
    ok({"exit_code": 0, "stdout": s["memory"] + "\n" if argv[0] == "cat" else ""})
if op in ("layer", "snapshot"):
    kept = state[op + "s"]
    if args[1] == "create":
        state["snapshots"][args[3]] = sessions[args[2]]["memory"]
        ok({"name": args[3], "size_bytes": 1, "timing": {"paused_ms": 1}})
    if args[1] == "list": ok({op + "s": [{"name": n} for n in kept]})
    if args[3] not in kept: err("invalid_request", op + "_not_found")
    if args[1] == "remove":
        if any(s["state"] == "running" and s["layer"] == args[3] for s in sessions.values()): err("conflict", "layer_busy")
        del kept[args[3]]
    ok({"name": args[3]})
ok({"items": []})
'''


class FakeTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.home = Path(self.dir.name)
        self.fake = self.home / "qengine"
        self.fake.write_text(FAKE)
        self.fake.chmod(self.fake.stat().st_mode | stat.S_IEXEC)

    def tearDown(self):
        self.dir.cleanup()

    def env(self, fail="", error=()):
        return {"FAKE_HOME": str(self.home), "FAKE_FAIL": fail, "FAKE_ERROR": json.dumps(error)}

    def q(self, fail="", error=()):
        return QEngine(binary=str(self.fake), env=self.env(fail, error))

    def session(self, q, **options):
        return q.session("inst", out=str(self.home / "out"), **options)

    def calls(self):
        return [json.loads(line) for line in (self.home / "log").read_text().splitlines()]

    def forget(self):
        for f in ("state", "log"):
            (self.home / f).unlink(missing_ok=True)

    def state(self):
        return json.loads((self.home / "state").read_text())


class ClientTest(FakeTest):
    def test_layers_and_snapshots(self):
        q = self.q()
        with self.session(q, layer="base", write_base=False) as s:
            self.assertEqual(s.snapshot("ready", timeout=120)["name"], "ready")
        self.assertEqual([x["name"] for x in q.layer_list("inst")], ["base"])
        self.assertEqual([x["name"] for x in q.snapshot_list()], ["ready"])
        q.layer_inspect("inst", "base")
        q.snapshot_inspect("inst", "ready", "--display", "vnc", "--require-usable")
        q.snapshot_remove("inst", "ready")
        q.layer_remove("inst", "base")
        with self.assertRaises(LayerNotFound) as cm:
            q.layer_remove("inst", "base")
        self.assertIsInstance(cm.exception, InvalidRequest)
        with self.assertRaises(SnapshotNotFound):
            q.snapshot_inspect("inst", "ready")
        calls = self.calls()
        self.assertIn(["start", "--session", "session001", "--layer", "base"], calls)
        self.assertIn(["snapshot", "create", "session001", "ready", "--timeout", "120"], calls)
        self.assertIn(["layer", "list", "inst"], calls)
        self.assertIn(["snapshot", "list"], calls)
        self.assertIn(["snapshot", "inspect", "inst", "ready", "--display", "vnc", "--require-usable"], calls)

    def test_drives(self):
        q = self.q()
        with self.session(q, layer="base", drive=["a.img", "b.img"], read_only_drive="c.img"):
            pass
        q.layer_drop_drive("inst", "base", "qengine-0123456789ab")
        calls = self.calls()
        self.assertIn(["start", "--session", "session001", "--layer", "base", "--drive", "a.img", "--drive", "b.img",
                       "--read-only-drive", "c.img"], calls)
        self.assertIn(["layer", "drop-drive", "inst", "base", "qengine-0123456789ab"], calls)

    def test_restore_options_and_a_forced_stop(self):
        q = self.q()
        with self.session(q, layer="base") as s:
            s.snapshot("ready")
        self.assertNotIn("--force", self.calls()[-1])
        with self.session(q, stop_force=True, from_snapshot="ready", layer="cut", observe=10, attempts=3,
                          set_clock=True) as s:
            s.access_prepare(set_clock=True)
        calls = self.calls()
        self.assertIn(["start", "--session", "session002", "--from", "ready", "--layer", "cut", "--observe", "10",
                       "--attempts", "3", "--set-clock"], calls)
        self.assertIn(["access", "prepare", "session002", "--timeout", "180", "--set-clock"], calls)
        self.assertEqual(calls[-1], ["stop", "session002", "--timeout", "30", "--force"])

    def test_restore_errors_keep_their_reason(self):
        for code, reason, cls in (("restore_failed", "load_failed", RestoreFailed),
                                  ("restore_unstable", "app_unstable", RestoreUnstable)):
            self.forget()
            details = {"reason": reason, "session": "session001"}
            q = self.q("start --from", ["guest_failure", code, details])
            with self.assertRaises(cls) as cm:
                with self.session(q, from_snapshot="ready"):
                    self.fail("the body ran")
            e = cm.exception
            self.assertEqual((e.status, e.code, e.reason, e.details), ("guest_failure", code, reason, details))
            self.assertIsInstance(e, RestoreFailed)
            self.assertIsInstance(e, GuestFailure)
            self.assertEqual([c[0] for c in self.calls()][-2:], ["collect", "stop"])

    def test_refusals_map_by_status(self):
        for status, code, cls in (("conflict", "snapshot_incompatible", Conflict),
                                  ("conflict", "dependents_exist", Conflict),
                                  ("unsupported", "snapshot_unsupported", Unsupported),
                                  ("timeout", "snapshot_timeout", Timeout)):
            self.forget()
            with self.assertRaises(cls) as cm:
                self.q("snapshot create", [status, code, {"x": 1}]).snapshot_create("session001", "ready")
            self.assertEqual((cm.exception.code, cm.exception.details), (code, {"x": 1}))

    def test_slow_calls_outlast_qengines_own_timeouts(self):
        q = self.q()
        with mock.patch("qengine_client.subprocess.run", wraps=subprocess.run) as run:
            with self.session(q, layer="base") as s:
                s.snapshot("ready", timeout=600)
            with self.session(q, from_snapshot="ready", attempts=3, observe=10, timeout=900):
                pass
        allowed = {}
        for call in run.call_args_list:
            allowed.setdefault(call.args[0][2], []).append(call.kwargs["timeout"])
        # qengine alone knows how long a restore's copy takes.
        self.assertIsNone(allowed["start"][0])
        self.assertGreater(allowed["start"][1], 900)
        self.assertGreater(allowed["snapshot"][0], 600)


class ExampleTest(FakeTest):
    def example(self, fail="", error=()):
        return subprocess.run(
            [sys.executable, str(EXAMPLE), "inst", "--settle", "0", "--out", str(self.home / "out"), "--qengine", str(self.fake)],
            capture_output=True, text=True, timeout=60, env={**os.environ, **self.env(fail, error)})

    def assert_nothing_left(self):
        s = self.state()
        self.assertEqual((s["layers"], s["snapshots"]), ({}, {}))
        self.assertEqual({x["state"] for x in s["sessions"].values()}, {"exited"})

    def test_runs_and_leaves_nothing(self):
        p = self.example()
        self.assertEqual(p.returncode, 0, p.stderr)
        sessions = self.state()["sessions"]
        self.assertEqual(len(sessions), 5)
        self.assertEqual([x["beside"] for x in sessions.values()], [[], [], ["session002"], [], []])
        self.assertEqual([x["memory"] for x in sessions.values()], ["setup", "one", "two", "cut", "cut"])
        self.assert_nothing_left()

    def test_leaves_nothing_after_a_failure_anywhere(self):
        restore = ["guest_failure", "restore_failed", {"reason": "load_failed"}]
        for fail, error in (
            ("wait", ["guest_failure", "session_ended"]),
            ("snapshot create", ["guest_failure", "snapshot_failed"]),
            ("start --from", restore),
            ("2 start --from", restore),
            ("start --from --layer", restore),
            ("exec sync", ["transport_failure", "guest_unreachable"]),
            ("2 start --layer", ["conflict", "port_in_use"]),
            ("collect", ["timeout", "guest_command_timeout"]),
        ):
            with self.subTest(fail=fail):
                self.forget()
                p = self.example(fail, error)
                self.assertEqual(p.returncode, 1, p.stderr)
                self.assertGreater(self.state()["matched"], 0)
                self.assertNotIn("Traceback", p.stderr)
                self.assertEqual("load_failed" in p.stderr, error is restore)
                self.assert_nothing_left()

    def test_says_what_it_could_not_remove(self):
        p = self.example("layer remove", ["conflict", "layer_busy"])
        self.assertEqual(p.returncode, 1)
        self.assertIn("not removed: example-", p.stderr)
        self.assertEqual(len(self.state()["layers"]), 1)


if __name__ == "__main__":
    unittest.main()
