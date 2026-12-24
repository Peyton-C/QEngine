"""A small client for the qengine CLI.

Every call runs qengine with an argument array and --json, reads the one JSON
document it writes and returns its result, or raises the exception its status
and error code map to. Assertions stay in the caller.

    from qengine_client import QEngine

    q = QEngine()
    with q.session("api-boot-jp24", out="build/boot.1", lease="15m") as s:
        s.access_prepare(timeout=180)
        s.wait("app-running", timeout=120)
        s.health(observe=10, require_stable_app=True)

The session context manager collects diagnostics and stops the session on the
way out, whether the body finished or raised.

A snapshot skips the boot and the setup for every session after the first:

    with q.session("api-boot-jp24", out="build/setup", layer="setup", display="vnc") as s:
        s.access_prepare()
        s.wait("app-running", timeout=120)
        s.snapshot("ready")
    with q.session("api-boot-jp24", out="build/run.1", from_snapshot="ready", observe=10, attempts=3) as s:
        s.exec(["true"])

Input is sent by coordinate or by the name of a panel control, and a screen
can be waited for:

        s.wait_screen_stable(min_lit=0.02)
        s.tap(640, 640, observe="screen")
        s.control("play", "press")

With a host, an ssh destination, the instance is copied there and runs there,
while every call and every file collected stays here:

    q = QEngine(host="pi@pi-engine.local")
    q.push("jc11s-5.4.0")
    with q.session("jc11s-5.4.0", out="build/run.2") as s:
        s.access_prepare()
"""

from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from typing import Any, Optional, Sequence

API_VERSION = 1

# Seconds the client allows a start or a snapshot beyond qengine's own timeout.
# Hashing kernels and QEMU comes before that timeout runs and undoing a create
# after it, and both are slow on a host whose cores are busy with TCG guests.
SLOW_MARGIN = 60

# Seconds the client allows input and a screen wait beyond everything they were
# asked to take. qengine lets go of what it pressed on its way out and waits for
# the guest to have that; killed before then, it leaves the press to the
# session's supervisor.
INPUT_MARGIN = 30

# Seconds more for a session on another host. qengine gives a connection 45 s to
# be made, and one that is made 45 s of silence before it calls it lost. Killed
# before either, it could not say which, nor whether the command may have run.
HOST_MARGIN = 90

# Seconds more for collect to bring its files here, after its own timeout ran on
# the host. Two journals at their cap of 512 MiB are the worst case, and qengine
# notices a dead connection itself, so this only ends one that crawls. The files
# it did not bring stay on the host for the next collect.
TRANSFER_MARGIN = 900


def host_margin(session: str) -> int:
    """HOST_MARGIN for a session reference, HOST:ID, and nothing for a local ID,
    which never holds a colon."""
    return HOST_MARGIN if ":" in session else 0


class QEngineError(Exception):
    """A qengine result with a status other than ok."""

    def __init__(self, envelope: dict):
        self.envelope = envelope
        err = envelope.get("error") or {}
        self.status = envelope.get("status", "internal_error")
        self.code = err.get("code", "unknown")
        self.message = err.get("message", "")
        self.details = err.get("details")
        self.operation = envelope.get("operation")
        self.id = envelope.get("id")
        super().__init__(f"{self.operation} {self.id or ''}: {self.code}: {self.message}".strip())


class InvalidRequest(QEngineError):
    pass


class Unsupported(QEngineError):
    pass


class Conflict(QEngineError):
    pass


class GuestFailure(QEngineError):
    pass


class TransportFailure(QEngineError):
    pass


class Timeout(QEngineError):
    pass


class Cancelled(QEngineError):
    pass


class InternalError(QEngineError):
    pass


class GuestCommandFailed(GuestFailure):
    """The guest command ran and exited non-zero."""

    @property
    def exit_code(self) -> int:
        return (self.details or {}).get("exit_code", -1)

    @property
    def stdout(self) -> str:
        return (self.details or {}).get("stdout", "")

    @property
    def stderr(self) -> str:
        return (self.details or {}).get("stderr", "")


class EngineUnstable(GuestFailure):
    """health --require-stable-engine failed; details hold the full report."""


class AppUnstable(GuestFailure):
    """health --require-stable-app failed; details hold the full report."""


class SessionNotFound(InvalidRequest):
    pass


class InstanceBusy(Conflict):
    pass


class LayerNotFound(InvalidRequest):
    pass


class SnapshotNotFound(InvalidRequest):
    pass


class InputBusy(Conflict):
    """Another client is sending input to the session; details name it."""


class UnknownControl(Unsupported):
    """The product has no control of that name; details list those it has."""


class NotObserved(Timeout):
    """The input was sent and the watched region did not change in time. details
    hold the whole result, with sent and accepted."""


class ScreenUnstable(Timeout):
    """The screen kept changing; details["changing"] says where."""


class ScreenDark(Timeout):
    """The screen was still, but never lit as much as min_lit asks."""


class RestoreFailed(GuestFailure):
    """No attempt at resuming the snapshot worked. The session's record holds
    every attempt with its reason."""

    @property
    def reason(self) -> Optional[str]:
        """The last attempt's reason code, such as "load_failed"."""
        return (self.details or {}).get("reason")


class RestoreUnstable(RestoreFailed):
    """The snapshot resumed, but the application did not last the window."""


BY_STATUS = {
    "invalid_request": InvalidRequest,
    "unsupported": Unsupported,
    "conflict": Conflict,
    "guest_failure": GuestFailure,
    "transport_failure": TransportFailure,
    "timeout": Timeout,
    "cancelled": Cancelled,
    "internal_error": InternalError,
}

# Codes with their own class. Each is a subclass of its status's class, so a
# caller can catch either.
BY_CODE = {
    "guest_exit_nonzero": GuestCommandFailed,
    "engine_unstable": EngineUnstable,
    "app_unstable": AppUnstable,
    "session_not_found": SessionNotFound,
    "instance_busy": InstanceBusy,
    "layer_not_found": LayerNotFound,
    "snapshot_not_found": SnapshotNotFound,
    "input_busy": InputBusy,
    "unknown_control": UnknownControl,
    "not_observed": NotObserved,
    "screen_unstable": ScreenUnstable,
    "screen_dark": ScreenDark,
    "restore_failed": RestoreFailed,
    "restore_unstable": RestoreUnstable,
}


def error_for(envelope: dict) -> QEngineError:
    code = (envelope.get("error") or {}).get("code")
    cls = BY_CODE.get(code) or BY_STATUS.get(envelope.get("status"), InternalError)
    return cls(envelope)


class QEngine:
    """The qengine binary, and the checkout and environment it runs with.

    With host, an ssh destination, instances, layers, snapshots and sessions are
    that host's. Nothing is sent twice: a connection that fails raises
    TransportFailure with code host_unreachable, host_connection_lost or the
    like, and details say whether the command may have run."""

    def __init__(self, binary: str = "qengine", root: Optional[str] = None, env: Optional[dict] = None,
                 host: Optional[str] = None):
        self.binary = binary
        self.root = root
        self.env = env
        self.host = host

    def run(self, *args: Any, timeout: Optional[float] = None) -> Any:
        """Run one qengine command as given and return its result. It never adds
        the host: a session's reference names its own, and commands such as
        build and firmware are refused with one."""
        return self._envelope(*args, timeout=timeout)["result"]

    def run_on_host(self, *args: Any, timeout: Optional[float] = None) -> Any:
        """run, on the host if there is one."""
        return self._envelope(*self._host_flags(), *args, timeout=timeout)["result"]

    def _host_flags(self) -> list:
        return [] if self.host is None else ["--host", self.host]

    def _envelope(self, *args: Any, timeout: Optional[float] = None) -> dict:
        argv = [self.binary, "--json"]
        if self.root:
            argv += ["--root", str(self.root)]
        argv += [str(a) for a in args]
        env = None if self.env is None else {**os.environ, **self.env}
        p = subprocess.run(argv, capture_output=True, text=True, timeout=timeout, env=env)
        try:
            envelope = json.loads(p.stdout)
        except ValueError:
            raise InternalError({
                "status": "internal_error",
                "operation": args[0] if args else None,
                "error": {"code": "not_json", "message": p.stdout[-500:] + p.stderr[-2000:]},
            })
        if envelope.get("api_version") != API_VERSION:
            raise InternalError({
                "status": "internal_error",
                "operation": envelope.get("operation"),
                "error": {"code": "api_version", "message": f"qengine speaks API {envelope.get('api_version')}"},
            })
        if envelope.get("status") != "ok":
            raise error_for(envelope)
        return envelope

    def host_probe(self) -> dict:
        """What the host, or this machine without one, can run."""
        return self.run_on_host("host", "probe")

    def push(self, name: str, keep_data: bool = False, replace_data: bool = False) -> dict:
        """Copy an instance to the host. Where a guest there changed its data
        disk since the last push this raises Conflict, unless keep_data keeps the
        host's disk or replace_data overwrites it. It has no deadline, as an
        instance is gigabytes; one that was interrupted continues when called
        again."""
        return self.run_on_host("push", name, *flags({"keep_data": keep_data, "replace_data": replace_data}))

    def inspect(self, instance: str, *flags: str) -> dict:
        return self.run_on_host("inspect", instance, *flags)

    def reserve(self, instance: str, ttl: Optional[str] = None) -> str:
        """Reserve a session and return its ID, or its reference, HOST:ID, on a
        host. Everything that takes a session takes either."""
        args = ["reserve", instance] + (["--ttl", ttl] if ttl else [])
        envelope = self._envelope(*self._host_flags(), *args)
        # The result is the host's own and holds its bare ID, which here would
        # name a local session.
        return envelope["result"]["id"] if self.host is None else envelope["id"]

    def session(self, instance: str, out: str, collect_timeout: int = 60, stop_timeout: int = 30,
                stop_force: bool = False, **start: Any) -> "Session":
        """A session reserved now and started on entering the context. Keyword
        arguments become start's flags: lease="15m", require_accel="hvf",
        ephemeral=True, audio_backend="none", layer="setup", write_base=True,
        and for a restore from_snapshot="ready", observe=10, attempts=3,
        set_clock=True. network="isolated" cuts the guest off, and
        host_service="tcp:8080:127.0.0.1:9000", or a list of those, lets it
        reach a service of the host, with allow_remote_host_service=True for one
        that is not on loopback. no_host_service=True restores a snapshot that
        had services without them. drive="card.img", or a list, attaches raw
        images for the run, and read_only_drive="music.img" ones the guest
        cannot write to. On a host, both are absolute paths there; out is always
        here.

        stop_force quits QEMU at once on the way out. inMusic's firmware
        ignores the power button, so a stop without it waits out most of
        stop_timeout first. What the guest has not synced is lost with it,
        which matters for the base images and for a layer that is kept."""
        return Session(self, self.reserve(instance), out, start, collect_timeout, stop_timeout, stop_force)

    def layer_list(self, instance: Optional[str] = None) -> list:
        return self.run_on_host("layer", "list", *([instance] if instance else []))["layers"]

    def layer_inspect(self, instance: str, name: str) -> dict:
        return self.run_on_host("layer", "inspect", instance, name)

    def layer_drop_drive(self, instance: str, name: str, serial: str) -> dict:
        """Forget a drive guests on the layer wrote to, with what they wrote."""
        return self.run_on_host("layer", "drop-drive", instance, name, serial)

    def layer_remove(self, instance: str, name: str) -> dict:
        return self.run_on_host("layer", "remove", instance, name)

    def snapshot_create(self, session: str, name: str, timeout: int = 300) -> dict:
        """Snapshot a session on a layer or a restored copy. The guest is
        paused while its memory is written and its disks are copied, and runs
        on afterwards, also when this raises."""
        return self.run("snapshot", "create", session, name, "--timeout", timeout,
                        timeout=timeout + SLOW_MARGIN + host_margin(session))

    def snapshot_list(self, instance: Optional[str] = None) -> list:
        return self.run_on_host("snapshot", "list", *([instance] if instance else []))["snapshots"]

    def snapshot_inspect(self, instance: str, name: str, *flags: str) -> dict:
        """Compare the snapshot with the launch flags name, such as "--display",
        "vnc". With "--require-usable" one that would be refused raises."""
        return self.run_on_host("snapshot", "inspect", instance, name, *flags)

    def snapshot_remove(self, instance: str, name: str) -> dict:
        return self.run_on_host("snapshot", "remove", instance, name)


# start's flags whose names Python will not take as keyword arguments.
FLAG_NAMES = {"from_snapshot": "from"}


def flags(options: dict) -> list:
    out = []
    for k, v in options.items():
        flag = "--" + FLAG_NAMES.get(k, k).replace("_", "-")
        if v is True:
            out.append(flag)
        elif v is False or v is None:
            continue
        elif isinstance(v, (list, tuple)):
            for x in v:
                out += [flag, str(x)]
        else:
            out += [flag, str(v)]
    return out


def area(value: Any) -> str:
    """A region as qengine takes it: "screen", or X,Y,W,H from four numbers."""
    return value if isinstance(value, str) else ",".join(str(v) for v in value)


def milliseconds(value: Any) -> str:
    """A duration in seconds, as a number, or one already written for qengine."""
    return value if isinstance(value, str) else f"{round(value * 1000)}ms"


class Session:
    def __init__(self, q: QEngine, id: str, out: str, start: dict, collect_timeout: int, stop_timeout: int,
                 stop_force: bool = False):
        self.q = q
        self.id = id
        self.out = Path(out)
        self.start_options = start
        self.collect_timeout = collect_timeout
        self.stop_timeout = stop_timeout
        self.stop_force = stop_force
        self.started: Optional[dict] = None
        self.collected: Optional[dict] = None
        self.stopped: Optional[dict] = None
        self.cleanup_errors: list = []

    def __enter__(self) -> "Session":
        self.out.mkdir(parents=True, exist_ok=True)
        try:
            # Without a timeout of the caller's, qengine works out how long a
            # restore may take from its copy, window and attempts. Only it
            # knows the copy, so no deadline is guessed here.
            timeout = self.start_options.get("timeout")
            self.started = self.q.run("start", "--session", self.id, *flags(self.start_options),
                                      timeout=None if timeout is None
                                      else timeout + SLOW_MARGIN + host_margin(self.id))
        except BaseException:
            self._finish()
            raise
        return self

    def __exit__(self, exc_type, exc, tb) -> bool:
        self._finish()
        if exc is None and self.cleanup_errors:
            raise self.cleanup_errors[0]
        return False

    def _finish(self) -> None:
        """Collect, then stop whatever happened to collect. Each call gets an
        outer deadline beyond qengine's own, so a hung one cannot keep stop
        from running."""
        try:
            self.collected = self.collect(self.out, timeout=self.collect_timeout)
        except Exception as e:
            self.cleanup_errors.append(e)
        finally:
            try:
                self.stopped = self.stop(timeout=self.stop_timeout, force=self.stop_force)
            except Exception as e:
                self.cleanup_errors.append(e)

    def access_prepare(self, timeout: int = 180, identity: Optional[str] = None, set_clock: bool = False) -> dict:
        """set_clock sets a restored guest's clock from the host's."""
        args = ["access", "prepare", self.id, "--timeout", timeout]
        if identity:
            args += ["--identity", identity]
        if set_clock:
            args.append("--set-clock")
        return self.q.run(*args)

    def access_probe(self, identity: Optional[str] = None) -> dict:
        return self.q.run("access", "probe", self.id, *(["--identity", identity] if identity else []))

    def wait(self, until: str, timeout: int = 60, unit: Optional[str] = None) -> Any:
        args = ["wait", self.id, "--until", until, "--timeout", timeout]
        if unit:
            args += ["--unit", unit]
        return self.q.run(*args)

    def wait_screen_stable(self, period: Any = None, interval: Optional[int] = None, region: Any = None,
                           ignore: Sequence = (), min_lit: Optional[float] = None, head: Optional[int] = None,
                           timeout: int = 60) -> dict:
        """Wait until the screen has not changed for period, in seconds or as
        "500ms". interval is the milliseconds between two frames. region and
        each of ignore are (x, y, w, h): leave out a clock or a meter that never
        stops. A black screen is still too, so give min_lit, the share of
        pixels that has to be lit, while an application may not have drawn yet."""
        options = {"period": None if period is None else milliseconds(period), "interval": interval,
                   "region": None if region is None else area(region), "ignore": [area(i) for i in ignore],
                   "min_lit": min_lit, "head": head, "timeout": timeout}
        return self.q.run("wait", self.id, "--until", "screen-stable", *flags(options),
                          timeout=timeout + INPUT_MARGIN + host_margin(self.id))

    def _input(self, *args: Any, length: int = 0, observe: Any = None, observe_timeout: Optional[int] = None,
               timeout: Optional[int] = None, **options: Any) -> dict:
        """Send input. length is what the gesture itself takes, in milliseconds.
        The deadline here adds it, the observation and qengine's own timeout up,
        whichever of them that timeout covers."""
        options = {**options, "observe": None if observe is None else area(observe),
                   "observe_timeout": observe_timeout, "timeout": timeout}
        deadline = (30 if timeout is None else timeout) + length / 1000 + INPUT_MARGIN + host_margin(self.id)
        if observe is not None:
            deadline += 10 if observe_timeout is None else observe_timeout
        return self.q.run("input", self.id, *args, *flags(options), timeout=deadline)

    # Every input returns qengine's result as it is. sent, accepted and observed
    # are each True, False or None, and None means that qengine cannot know: sent
    # says that the input left the host, never that the application acted on it.
    # With observe, "screen" or (x, y, w, h), a region that did not change raises
    # NotObserved.

    def tap(self, x: int, y: int, head: Optional[int] = None, hold: Optional[int] = None, observe: Any = None,
            observe_timeout: Optional[int] = None, timeout: int = 30) -> dict:
        """Touch the display at x, y in its own pixels, for hold milliseconds."""
        return self._input("tap", x, y, head=head, hold=hold, length=hold or 0, observe=observe,
                           observe_timeout=observe_timeout, timeout=timeout)

    def double_tap(self, x: int, y: int, head: Optional[int] = None, hold: Optional[int] = None,
                   gap: Optional[int] = None, observe: Any = None, observe_timeout: Optional[int] = None,
                   timeout: int = 30) -> dict:
        return self._input("double-tap", x, y, head=head, hold=hold, gap=gap, length=2 * (hold or 0) + (gap or 0),
                           observe=observe, observe_timeout=observe_timeout, timeout=timeout)

    def drag(self, x1: int, y1: int, x2: int, y2: int, head: Optional[int] = None, hold: Optional[int] = None,
             duration: Optional[int] = None, observe: Any = None, observe_timeout: Optional[int] = None,
             timeout: int = 30) -> dict:
        """Press at x1, y1, hold, move to x2, y2 over duration, and let go. Both
        are in milliseconds."""
        return self._input("drag", x1, y1, x2, y2, head=head, hold=hold, duration=duration,
                           length=(hold or 0) + (duration or 0), observe=observe, observe_timeout=observe_timeout,
                           timeout=timeout)

    def controls(self) -> dict:
        """The panel controls qengine has names for on this product."""
        return self.q.run("input", self.id, "controls")

    def control(self, name: str, action: str, value: Optional[int] = None, hold: Optional[int] = None,
                observe: Any = None, head: Optional[int] = None, observe_timeout: Optional[int] = None, timeout: int = 30) -> dict:
        """Use a named control: "press", "turn" by value steps, "set" to value
        or "touch". A pad takes its velocity as value. head is the display to
        observe, where there is more than one."""
        return self._input("control", name, action, *([] if value is None else [value]), hold=hold, length=hold or 0,
                           observe=observe, head=head, observe_timeout=observe_timeout, timeout=timeout)

    def midi_press(self, channel: int, note: int, hold: Optional[int] = None, allow_panel_stop: bool = False,
                   observe: Any = None, head: Optional[int] = None, observe_timeout: Optional[int] = None) -> dict:
        """A raw note on and off from the panel. Channels count from 0."""
        return self._input("midi", "press", channel, note, hold=hold, allow_panel_stop=allow_panel_stop,
                           length=hold or 0, observe=observe, head=head, observe_timeout=observe_timeout)

    def midi_cc(self, channel: int, cc: int, value: int, observe: Any = None, head: Optional[int] = None,
                observe_timeout: Optional[int] = None) -> dict:
        return self._input("midi", "cc", channel, cc, value, observe=observe, head=head, observe_timeout=observe_timeout)

    def midi_sysex(self, data: Any, observe: Any = None, head: Optional[int] = None, observe_timeout: Optional[int] = None) -> dict:
        """data is the whole message, F0 to F7, as bytes or as hex in a string."""
        parts = data.split() if isinstance(data, str) else [f"{b:02X}" for b in data]
        return self._input("midi", "sysex", *parts, observe=observe, head=head, observe_timeout=observe_timeout)

    def exec(self, argv: Sequence[str], check: bool = True, timeout: int = 0) -> dict:
        """Run argv in the guest. With check=False a non-zero exit returns its
        result instead of raising GuestCommandFailed."""
        try:
            return self.q.run("exec", self.id, "--timeout", timeout, "--", *argv)
        except GuestCommandFailed as e:
            if check:
                raise
            return e.details

    def health(self, observe: int = 10, require_stable_engine: bool = False, unit: Optional[str] = None,
               require: tuple = (), stale_after: float | None = None, require_stable_app: bool = False) -> dict:
        """require names observations that must be ok, such as
        "ui_responsiveness" or "build_identity"; one that is not raises. unit
        is the one that runs the family's application unless given.
        require_stable_app works for any family qengine knows the application
        of, require_stable_engine for Engine alone."""
        args = ["health", self.id, "--observe", observe]
        if unit:
            args += ["--unit", unit]
        if require_stable_app:
            args.append("--require-stable-app")
        if require_stable_engine:
            args.append("--require-stable-engine")
        for name in require:
            args += ["--require", name]
        if stale_after is not None:
            args += ["--stale-after", stale_after]
        return self.q.run(*args)

    def snapshot(self, name: str, timeout: int = 300) -> dict:
        """Snapshot this session; see QEngine.snapshot_create."""
        return self.q.snapshot_create(self.id, name, timeout)

    def screenshot(self, path: str, method: str = "auto", head: Optional[int] = None) -> dict:
        """head picks a display of a guest with more than one, with method "qmp".
        path is here, also for a guest on a host. There is no deadline here."""
        return self.q.run("screenshot", self.id, path, "--method", method, *flags({"head": head}))

    def collect(self, out: Path, timeout: int = 60) -> dict:
        margin = host_margin(self.id)
        return self.q.run("collect", self.id, "--out", out, "--timeout", timeout,
                          timeout=timeout + 15 + margin + (TRANSFER_MARGIN if margin else 0))

    def stop(self, timeout: int = 30, force: bool = False) -> dict:
        return self.q.run("stop", self.id, "--timeout", timeout, *(["--force"] if force else []),
                          timeout=timeout + 15 + host_margin(self.id))

    def inspect(self) -> dict:
        return self.q.run("session", "inspect", self.id)
