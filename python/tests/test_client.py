"""The client against a stub qengine that replays canned envelopes, so it runs
without a checkout or a VM:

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

import qengine_client
from qengine_client import (
    AppUnstable, Conflict, GuestCommandFailed, GuestFailure, InternalError, QEngine, QEngineError, TransportFailure,
    Unsupported,
)

EXAMPLE = Path(__file__).parents[1] / "examples" / "first_slice.py"

STUB = r'''#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
with open(os.environ["STUB_LOG"], "a") as f:
    f.write(json.dumps(args) + "\n")
# As qengine does it: the envelope's id is the reference on a host, while the
# result is the host's own.
host = args[2] if args[1] == "--host" else None
if host: del args[1:3]
op = args[1]
id = (host + ":" if host else "") + "abcdefghij"
for a in args:
    if a.endswith(":abcdefghij"): id = a
lost = {"request": "may_have_run", "reference": id}
def ok(result, operation=op):
    print(json.dumps({"api_version": 1, "operation": operation, "id": id, "status": "ok", "result": result}))
    sys.exit(0)
def err(status, code, details=None, rc=5):
    print(json.dumps({"api_version": 1, "operation": op, "id": id, "status": status,
                      "error": {"code": code, "message": code, "details": details}}))
    sys.exit(rc)
fail = os.environ.get("STUB_FAIL", "")
if fail in ("unreachable", "missing"):
    err(*{"unreachable": ("transport_failure", "host_unreachable", {"host": host}, 6),
          "missing": ("unsupported", "remote_cli_missing", None, 3)}[fail])
if op == fail.partition("lost ")[2]: err("transport_failure", "host_connection_lost", lost, 6)
if op == "inspect":
    if "--require-uninstrumented" in args and fail == "instrumented": err("unsupported", "instrumented", rc=3)
    ok({"build": {"build_info": {"summary": {"profile": os.environ.get("STUB_PROFILE")}}}})
if op == "screenshot": ok({"path": args[3], "stats": {"sampled_colors": 100}})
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


class ClientFixture(unittest.TestCase):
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


class ClientTest(ClientFixture):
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


REF = "pi@host.local:abcdefghij"


class HostTest(ClientFixture):
    def host(self, fail=""):
        q = self.q(fail)
        q.host = "pi@host.local"
        return q

    def every_call(self, q):
        q.inspect("inst", "--no-host-probe")
        q.host_probe()
        q.push("inst")
        q.push("inst", keep_data=True)
        q.push("inst", replace_data=True)
        q.reserve("inst", ttl="5m")
        with mock.patch.object(q, "_envelope", wraps=lambda *a, **k: {
                **QEngine._envelope(q, *a, **k), "result": {"layers": [], "snapshots": []}}):
            q.layer_list()
            q.layer_list("inst")
            q.snapshot_list("inst")
        q.layer_inspect("inst", "l")
        q.layer_drop_drive("inst", "l", "s")
        q.layer_remove("inst", "l")
        q.snapshot_inspect("inst", "s", "--require-usable")
        q.snapshot_remove("inst", "s")

    CALLS = [
        ["inspect", "inst", "--no-host-probe"], ["host", "probe"], ["push", "inst"], ["push", "inst", "--keep-data"],
        ["push", "inst", "--replace-data"], ["reserve", "inst", "--ttl", "5m"], ["layer", "list"],
        ["layer", "list", "inst"], ["snapshot", "list", "inst"], ["layer", "inspect", "inst", "l"],
        ["layer", "drop-drive", "inst", "l", "s"], ["layer", "remove", "inst", "l"],
        ["snapshot", "inspect", "inst", "s", "--require-usable"], ["snapshot", "remove", "inst", "s"],
    ]

    def test_calls_name_the_host_only_when_there_is_one(self):
        self.every_call(self.q())
        self.assertEqual(self.calls(), [["--json", *c] for c in self.CALLS])
        self.log.unlink()
        self.every_call(self.host())
        self.assertEqual(self.calls(), [["--json", "--host", "pi@host.local", *c] for c in self.CALLS])

    def test_run_leaves_the_host_out(self):
        self.host().run("firmware", "inspect", "x.img")
        self.assertEqual(self.calls(), [["--json", "firmware", "inspect", "x.img"]])

    def test_a_session_is_its_reference(self):
        self.assertEqual(self.q().reserve("inst"), "abcdefghij")
        self.log.unlink()
        with self.host().session("inst", out=str(self.out), lease="15m") as s:
            self.assertEqual(s.id, REF)
            s.access_prepare()
            s.access_probe()
            s.wait("app-running")
            s.wait_screen_stable()
            s.tap(1, 2)
            s.controls()
            s.exec(["true"])
            s.health()
            s.snapshot("snap")
            s.screenshot("a.png")
            s.inspect()
        reserve, start, *rest = self.calls()
        self.assertEqual(reserve, ["--json", "--host", "pi@host.local", "reserve", "inst"])
        self.assertEqual(start, ["--json", "start", "--session", REF, "--lease", "15m"])
        self.assertEqual(len(rest), 13)
        for c in rest:
            self.assertIn(REF, c)
            self.assertNotIn("--host", c)

    def deadlines(self, q):
        """The deadline of each command, None for none."""
        seen, run = {}, subprocess.run

        def record(argv, timeout=None, **kw):
            words = argv[argv.index("--json") + 1:]
            words = words[2:] if words[0] == "--host" else words
            seen[words[0]] = timeout
            return run(argv, timeout=timeout, **kw)

        with mock.patch.object(qengine_client.subprocess, "run", record):
            q.push("inst")
            with q.session("inst", out=str(self.out), collect_timeout=60, stop_timeout=30, timeout=100) as s:
                s.wait_screen_stable(timeout=60)
                s.tap(1, 2, timeout=30)
                s.snapshot("snap", timeout=300)
                s.screenshot("a.png")
        return seen

    def test_deadlines_allow_for_the_connection_and_the_files(self):
        self.assertEqual(self.deadlines(self.q()), {
            "push": None, "reserve": None, "start": 160, "wait": 90, "input": 60, "snapshot": 360,
            "screenshot": None, "collect": 75, "stop": 45})
        self.assertGreater(qengine_client.HOST_MARGIN, 45)
        self.assertEqual(self.deadlines(self.host()), {
            "push": None, "reserve": None, "start": 250, "wait": 180, "input": 150, "snapshot": 450,
            "screenshot": None, "collect": 165 + qengine_client.TRANSFER_MARGIN, "stop": 135})

    def test_a_lost_connection_is_raised_and_cleaned_up_once(self):
        with self.assertRaises(TransportFailure) as cm:
            with self.host("lost exec").session("inst", out=str(self.out)) as s:
                s.exec(["true"], check=False)
        self.assertEqual((cm.exception.code, cm.exception.id), ("host_connection_lost", REF))
        self.assertEqual(cm.exception.details, {"request": "may_have_run", "reference": REF})
        self.assertEqual([c[1] for c in self.calls()[1:]], ["start", "exec", "collect", "stop"])

    def test_a_lost_start_and_a_lost_collect_still_stop(self):
        for lost, ops in (("start", ["start", "collect", "stop"]), ("collect", ["start", "collect", "stop"])):
            with self.subTest(lost):
                self.log.unlink(missing_ok=True)
                s = self.host("lost " + lost).session("inst", out=str(self.out))
                with self.assertRaises(TransportFailure) as cm:
                    with s:
                        self.assertNotEqual(lost, "start")
                self.assertEqual(cm.exception.code, "host_connection_lost")
                self.assertEqual([c[1] for c in self.calls()[1:]], ops)
                self.assertIsNotNone(s.stopped)

    def test_errors_map_by_status_and_nothing_is_retried(self):
        for fail, cls, code in (("unreachable", TransportFailure, "host_unreachable"),
                                ("missing", Unsupported, "remote_cli_missing")):
            with self.subTest(code):
                self.log.unlink(missing_ok=True)
                with self.assertRaises(cls) as cm:
                    self.host(fail).session("inst", out=str(self.out))
                self.assertEqual(cm.exception.code, code)
                self.assertEqual(len(self.calls()), 1)

    def example(self, *args, fail="", profile=""):
        self.log.unlink(missing_ok=True)
        env = {**os.environ, "STUB_LOG": str(self.log), "STUB_FAIL": fail, "STUB_PROFILE": profile}
        p = subprocess.run([sys.executable, str(EXAMPLE), "inst", "--qengine", str(self.stub), "--accel", "hvf",
                            "--out", str(self.out), *args], env=env, capture_output=True, text=True, timeout=60)
        return p.returncode, self.calls()

    def test_first_slice(self):
        host = ["--json", "--host", "pi@host.local"]
        rc, local = self.example(profile="ci-minimal")
        self.assertEqual(rc, 0)
        self.assertEqual(local[:2], [["--json", "inspect", "inst"], ["--json", "reserve", "inst"]])

        rc, calls = self.example("--host", "pi@host.local", profile="ci-minimal")
        self.assertEqual(rc, 0)
        self.assertEqual(calls[:5], [
            ["--json", "inspect", "inst"], ["--json", "inspect", "inst", "--require-uninstrumented"],
            [*host, "host", "probe"], [*host, "push", "inst"], [*host, "reserve", "inst"]])
        # From there on it is the local run, on the reference.
        self.assertEqual([[REF if w == "abcdefghij" else w for w in c] for c in local[2:]], calls[5:])
        self.assertTrue((self.out / "push.json").exists())

        rc, calls = self.example("--host", "pi@host.local", profile="ci")
        self.assertEqual((rc, calls[1]), (0, [*host, "host", "probe"]))

        rc, calls = self.example("--host", "pi@host.local", profile="ci-minimal", fail="instrumented")
        self.assertEqual((rc, len(calls)), (1, 2))


if __name__ == "__main__":
    unittest.main()
