"""The client against a stub qengine that replays canned envelopes, so it runs
without a checkout or a VM:

    uv run --project python python -m unittest discover -s python/tests
"""

import json
import os
import stat
import tempfile
import unittest
from pathlib import Path

from qengine_client import (
    AppUnstable, Conflict, GuestCommandFailed, GuestFailure, InternalError, QEngine, QEngineError, TransportFailure,
)

STUB = r'''#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
with open(os.environ["STUB_LOG"], "a") as f:
    f.write(json.dumps(args) + "\n")
op = args[1]
def ok(result, operation=op):
    print(json.dumps({"api_version": 1, "operation": operation, "id": "abcdefghij", "status": "ok", "result": result}))
    sys.exit(0)
def err(status, code, details=None, rc=5):
    print(json.dumps({"api_version": 1, "operation": op, "id": "abcdefghij", "status": status,
                      "error": {"code": code, "message": code, "details": details}}))
    sys.exit(rc)
fail = os.environ.get("STUB_FAIL", "")
if op == "reserve": ok({"id": "abcdefghij"})
if op == "start":
    if fail == "start": err("conflict", "instance_busy", rc=4)
    ok({"id": "abcdefghij", "accel_actual": "hvf"})
if op == "exec":
    if "false" in args: err("guest_failure", "guest_exit_nonzero", {"exit_code": 1, "stdout": "o", "stderr": "e"})
    ok({"exit_code": 0, "stdout": " ".join(args[args.index("--") + 1:])})
if op == "wait" and fail == "wait": err("transport_failure", "guest_unreachable", rc=6)
if op == "health" and "--require-stable-app" in args and fail == "health": err("guest_failure", "app_unstable", {"stable_app": False})
if op == "collect" and fail == "collect": err("timeout", "guest_command_timeout", rc=7)
if op == "version": print("not json"); sys.exit(1)
ok({"items": [], "stop": {"steps": []}})
'''


class ClientTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        d = Path(self.dir.name)
        self.stub = d / "qengine"
        self.stub.write_text(STUB)
        self.stub.chmod(self.stub.stat().st_mode | stat.S_IEXEC)
        self.log = d / "log"
        self.out = d / "out"

    def tearDown(self):
        self.dir.cleanup()

    def q(self, fail=""):
        return QEngine(binary=str(self.stub), env={"STUB_LOG": str(self.log), "STUB_FAIL": fail})

    def calls(self):
        return [json.loads(l) for l in self.log.read_text().splitlines()]

    def test_argument_arrays_and_results(self):
        q = self.q()
        with q.session("inst", out=str(self.out), lease="15m", ephemeral=True, require_accel="hvf") as s:
            self.assertEqual(s.started["accel_actual"], "hvf")
            r = s.exec(["echo", "a b", "$HOME"])
            self.assertEqual(r["stdout"], "echo a b $HOME")
            with self.assertRaises(GuestCommandFailed) as cm:
                s.exec(["false"])
            self.assertEqual((cm.exception.exit_code, cm.exception.stdout), (1, "o"))
            self.assertIsInstance(cm.exception, GuestFailure)
            self.assertEqual(s.exec(["false"], check=False)["exit_code"], 1)
        calls = self.calls()
        self.assertEqual(calls[0], ["--json", "reserve", "inst"])
        self.assertEqual(calls[1], ["--json", "start", "--session", "abcdefghij", "--lease", "15m",
                                    "--ephemeral", "--require-accel", "hvf"])
        self.assertIn(["--json", "exec", "abcdefghij", "--timeout", "0", "--", "echo", "a b", "$HOME"], calls)
        self.assertEqual(calls[-2][1], "collect")
        self.assertEqual(calls[-1][1], "stop")

    def test_collects_and_stops_when_the_body_fails(self):
        with self.assertRaises(TransportFailure):
            with self.q("wait").session("inst", out=str(self.out)) as s:
                s.wait("guest-access")
        ops = [c[1] for c in self.calls()]
        self.assertEqual(ops[-2:], ["collect", "stop"])
        with self.assertRaises(AssertionError):
            with self.q().session("inst", out=str(self.out)):
                assert False
        self.assertEqual([c[1] for c in self.calls()][-2:], ["collect", "stop"])

    def test_stop_follows_a_failed_collect_and_start(self):
        with self.assertRaises(QEngineError) as cm:
            with self.q("collect").session("inst", out=str(self.out)):
                pass
        self.assertEqual(cm.exception.code, "guest_command_timeout")
        self.assertEqual([c[1] for c in self.calls()][-1], "stop")
        with self.assertRaises(Conflict) as cm:
            with self.q("start").session("inst", out=str(self.out)):
                self.fail("the body ran")
        self.assertEqual(cm.exception.code, "instance_busy")
        self.assertEqual([c[1] for c in self.calls()][-2:], ["collect", "stop"])

    def test_health_names_no_unit_unless_given(self):
        q = self.q("health")
        with q.session("inst", out=str(self.out)) as s:
            s.health()
            s.health(5, True, "jp07.service")
            with self.assertRaises(AppUnstable) as cm:
                s.health(observe=10, require_stable_app=True)
            self.assertIs(cm.exception.details["stable_app"], False)
            self.assertIsInstance(cm.exception, GuestFailure)
            s.wait("app-running")
        calls = [c[1:] for c in self.calls()]
        self.assertIn(["health", "abcdefghij", "--observe", "10"], calls)
        self.assertIn(["health", "abcdefghij", "--observe", "5", "--unit", "jp07.service",
                       "--require-stable-engine"], calls)
        self.assertIn(["health", "abcdefghij", "--observe", "10", "--require-stable-app"], calls)
        self.assertIn(["wait", "abcdefghij", "--until", "app-running", "--timeout", "60"], calls)

    def test_not_json(self):
        with self.assertRaises(InternalError):
            self.q().run("version")


if __name__ == "__main__":
    unittest.main()
