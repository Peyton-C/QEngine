"""Input, screen waits and the network options through the client, and the two
examples that use them, against a fake qengine. Its guest is a page number that
a tap turns, and a wget that follows the host services it was started with:

    uv run --project python python -m unittest discover -s python/tests
"""

import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from qengine_client import (
    Conflict, InputBusy, NotObserved, QEngine, ScreenDark, ScreenUnstable, Timeout, UnknownControl, Unsupported,
)

EXAMPLES = Path(__file__).parents[1] / "examples"

# FAKE_FAIL is words of a command that fails with FAKE_ERROR: status, code and
# details as JSON.
FAKE = r'''#!/usr/bin/env python3
import json, os, sys, urllib.request
home = os.environ["FAKE_HOME"]
args = sys.argv[2:]
with open(home + "/log", "a") as f:
    f.write(json.dumps(args) + "\n")
def end(status, body, key, rc):
    print(json.dumps({"api_version": 1, "operation": args[0], "id": None, "status": status, key: body}))
    sys.exit(rc)
def ok(result): end("ok", result, "result", 0)
def err(status, code, details=None): end(status, {"code": code, "message": code, "details": details}, "error", 5)
words = os.environ.get("FAKE_FAIL", "").split()
if words and all(w in args for w in words): err(*json.loads(os.environ["FAKE_ERROR"]))

if args[0] == "reserve": ok({"id": "abcdefghij"})
if args[0] == "start":
    services = []
    for flag, value in zip(args, args[1:]):
        if flag == "--host-service":
            _, port, host, host_port = value.split(":")
            services.append({"guest_port": int(port), "guest": "10.0.2.100:" + port, "host_address": host,
                             "host_port": int(host_port)})
    with open(home + "/services", "w") as f: json.dump(services, f)
    mode = args[args.index("--network") + 1] if "--network" in args else "default"
    ok({"id": "abcdefghij", "network": {"mode": mode, "host_services": services}})
if args[0] == "exec" and "wget" in args:
    for s in json.load(open(home + "/services")):
        if "//" + s["guest"] + "/" in args[-1]:
            url = args[-1].replace(s["guest"], "%s:%d" % (s["host_address"], s["host_port"]))
            ok({"exit_code": 0, "stdout": urllib.request.urlopen(url).read().decode(), "stderr": ""})
    err("guest_failure", "guest_exit_nonzero", {"exit_code": 1, "stdout": "", "stderr": "wget: download timed out\n"})
if args[0] == "input":
    ok({"sent": True, "accepted": None, "accepted_why": "x", "observed": True if "--observe" in args else None})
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

    def session(self, fail="", error=(), **options):
        q = QEngine(binary=str(self.fake), env=self.env(fail, error))
        return q.session("inst", out=str(self.home / "out"), **options)

    def calls(self):
        return [json.loads(line) for line in (self.home / "log").read_text().splitlines()]


class ClientTest(FakeTest):
    def test_input_arguments(self):
        s = self.session()
        s.tap(640, 0)
        s.tap(1, 2, head=0, hold=300, observe=(0, 10, 20, 30), observe_timeout=5, timeout=40)
        s.double_tap(3, 4, gap=60, observe="screen")
        s.drag(1, 2, 3, 4, hold=10, duration=700)
        s.controls()
        s.control("play", "press", hold=100)
        s.control("dial", "turn", -3)
        s.control("k1", "set", 0)
        s.midi_press(0, 88, allow_panel_stop=True)
        s.midi_cc(0, 100, 127)
        s.midi_sysex("F0 7E F7")
        s.midi_sysex(bytes([0xF0, 0x01, 0xF7]), observe="screen")
        self.assertEqual([c[2:] for c in self.calls()[1:]], [
            ["tap", "640", "0", "--timeout", "30"],
            ["tap", "1", "2", "--head", "0", "--hold", "300", "--observe", "0,10,20,30", "--observe-timeout", "5",
             "--timeout", "40"],
            ["double-tap", "3", "4", "--gap", "60", "--observe", "screen", "--timeout", "30"],
            ["drag", "1", "2", "3", "4", "--hold", "10", "--duration", "700", "--timeout", "30"],
            ["controls"],
            ["control", "play", "press", "--hold", "100", "--timeout", "30"],
            ["control", "dial", "turn", "-3", "--timeout", "30"],
            ["control", "k1", "set", "0", "--timeout", "30"],
            ["midi", "press", "0", "88", "--allow-panel-stop"],
            ["midi", "cc", "0", "100", "127"],
            ["midi", "sysex", "F0", "7E", "F7"],
            ["midi", "sysex", "F0", "01", "F7", "--observe", "screen"],
        ])
        self.assertEqual({tuple(c[:2]) for c in self.calls()[1:]}, {("input", "abcdefghij")})

    def test_a_result_is_returned_as_it_is(self):
        r = self.session().tap(1, 2)
        self.assertEqual(r, {"sent": True, "accepted": None, "accepted_why": "x", "observed": None})

    def test_screen_wait_and_screenshot_arguments(self):
        s = self.session()
        s.wait_screen_stable()
        s.wait_screen_stable(period=0.5, interval=100, region=(0, 0, 640, 400), ignore=[(1, 2, 3, 4), (5, 6, 7, 8)],
                             min_lit=0.02, head=0, timeout=90)
        s.wait_screen_stable(period="2s")
        s.screenshot("a.png")
        s.screenshot("b.png", "qmp", head=1)
        wait = ["wait", "abcdefghij", "--until", "screen-stable"]
        self.assertEqual(self.calls()[1:], [
            [*wait, "--timeout", "60"],
            [*wait, "--period", "500ms", "--interval", "100", "--region", "0,0,640,400", "--ignore", "1,2,3,4",
             "--ignore", "5,6,7,8", "--min-lit", "0.02", "--head", "0", "--timeout", "90"],
            [*wait, "--period", "2s", "--timeout", "60"],
            ["screenshot", "abcdefghij", "a.png", "--method", "auto"],
            ["screenshot", "abcdefghij", "b.png", "--method", "qmp", "--head", "1"],
        ])

    def test_codes_with_a_class_of_their_own(self):
        details = {"sent": True, "accepted": None, "observed": False}
        for call, status, code, cls, base in (
            (lambda s: s.tap(1, 2), "conflict", "input_busy", InputBusy, Conflict),
            (lambda s: s.tap(1, 2, observe="screen"), "timeout", "not_observed", NotObserved, Timeout),
            (lambda s: s.tap(1, 2), "timeout", "input_timeout", Timeout, Timeout),
            (lambda s: s.control("x", "press"), "unsupported", "unknown_control", UnknownControl, Unsupported),
            (lambda s: s.wait_screen_stable(), "timeout", "screen_unstable", ScreenUnstable, Timeout),
            (lambda s: s.wait_screen_stable(min_lit=0.5), "timeout", "screen_dark", ScreenDark, Timeout),
        ):
            with self.subTest(code=code), self.assertRaises(base) as cm:
                call(self.session("abcdefghij", [status, code, details]))
            self.assertIs(type(cm.exception), cls)
            self.assertEqual((cm.exception.code, cm.exception.details), (code, details))

    def test_a_client_never_gives_up_before_qengine(self):
        s = self.session()
        for call, least in (
            (lambda: s.tap(1, 2), 30),
            (lambda: s.tap(1, 2, hold=10000, observe="screen", timeout=50), 50 + 10 + 10),
            (lambda: s.double_tap(1, 2, hold=10000, gap=2000), 30 + 22),
            (lambda: s.drag(1, 2, 3, 4, hold=1000, duration=30000, observe="screen", observe_timeout=60), 30 + 31 + 60),
            (lambda: s.midi_press(0, 1, hold=5000), 30 + 5),
            (lambda: s.wait_screen_stable(timeout=600), 600),
        ):
            with mock.patch("qengine_client.subprocess.run", wraps=subprocess.run) as run:
                call()
            self.assertGreaterEqual(run.call_args.kwargs["timeout"], least + 15)

    def test_network_options(self):
        one, two = "tcp:80:127.0.0.1:8000", "tcp:81:192.0.2.1:8001"
        with self.session(network="isolated", host_service=one):
            pass
        with self.session(host_service=[one, two], allow_remote_host_service=True):
            pass
        with self.session(from_snapshot="ready", no_host_service=True):
            pass
        self.assertEqual([c[3:] for c in self.calls() if c[0] == "start"], [
            ["--network", "isolated", "--host-service", one],
            ["--host-service", one, "--host-service", two, "--allow-remote-host-service"],
            ["--from", "ready", "--no-host-service"],
        ])


class ExampleTest(FakeTest):
    def example(self, name, *args, fail="", error=()):
        return subprocess.run(
            [sys.executable, str(EXAMPLES / name), "inst", "--out", str(self.home / "out"), "--qengine",
             str(self.fake), *args],
            capture_output=True, text=True, timeout=60, env={**os.environ, **self.env(fail, error)})

    def test_first_run(self):
        p = self.example("first_run.py", "--tap", "640,640", "--tap", "10,20")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertEqual([json.loads(line) for line in p.stdout.splitlines()], [
            {"tap": [640, 640], "sent": True, "accepted": None, "observed": True},
            {"tap": [10, 20], "sent": True, "accepted": None, "observed": True},
        ])
        calls = self.calls()
        start = next(c for c in calls if c[0] == "start")
        self.assertIn("--ephemeral", start)
        self.assertEqual(start[start.index("--display") + 1], "vnc")
        steps = [c[0] for c in calls if c[0] in ("input", "screenshot") or "screen-stable" in c]
        self.assertEqual(steps, ["wait", "wait", "screenshot", "input", "wait", "screenshot"] * 2)
        self.assertEqual([c[0] for c in calls][-2:], ["collect", "stop"])

    def test_first_run_stops_at_a_tap_that_changed_nothing(self):
        p = self.example("first_run.py", "--tap", "1,2", "--tap", "3,4", fail="input tap",
                         error=["timeout", "not_observed", {"sent": True, "accepted": None, "observed": False}])
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertEqual(json.loads(p.stdout), {"tap": [1, 2], "sent": True, "accepted": None, "observed": False})
        self.assertIn("NotObserved", p.stderr)
        calls = self.calls()
        self.assertEqual(sum(c[0] == "input" for c in calls), 1)
        self.assertEqual([c[0] for c in calls][-3:], ["screenshot", "collect", "stop"])

    def test_first_run_refuses_a_bad_point(self):
        p = self.example("first_run.py", "--tap", "1,2,3")
        self.assertEqual(p.returncode, 2)
        self.assertFalse((self.home / "log").exists())

    def test_host_service(self):
        p = self.example("host_service.py")
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertRegex(p.stdout, r"10\.0\.2\.100:8080 serves the file: [0-9a-f]{32}\n10\.0\.2\.2:\d+ is out of reach")
        start = next(c for c in self.calls() if c[0] == "start")
        self.assertIn("isolated", start)
        given = re.search(r"tcp:8080:127\.0\.0\.1:(\d+)", " ".join(start)).group(1)
        self.assertNotIn(f"10.0.2.2:{given} ", p.stdout)
        self.assertEqual([c[0] for c in self.calls()][-2:], ["collect", "stop"])


if __name__ == "__main__":
    unittest.main()
