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
    "restore_failed": RestoreFailed,
    "restore_unstable": RestoreUnstable,
}


def error_for(envelope: dict) -> QEngineError:
    code = (envelope.get("error") or {}).get("code")
    cls = BY_CODE.get(code) or BY_STATUS.get(envelope.get("status"), InternalError)
    return cls(envelope)


class QEngine:
    """The qengine binary, and the checkout and environment it runs with."""

    def __init__(self, binary: str = "qengine", root: Optional[str] = None, env: Optional[dict] = None):
        self.binary = binary
        self.root = root
        self.env = env

    def run(self, *args: Any, timeout: Optional[float] = None) -> Any:
        """Run one qengine command and return its result."""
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
        return envelope["result"]

    def inspect(self, instance: str, *flags: str) -> dict:
        return self.run("inspect", instance, *flags)

    def reserve(self, instance: str, ttl: Optional[str] = None) -> str:
        args = ["reserve", instance] + (["--ttl", ttl] if ttl else [])
        return self.run(*args)["id"]

    def session(self, instance: str, out: str, collect_timeout: int = 60, stop_timeout: int = 30,
                stop_force: bool = False, **start: Any) -> "Session":
        """A session reserved now and started on entering the context. Keyword
        arguments become start's flags: lease="15m", require_accel="hvf",
        ephemeral=True, audio_backend="none", layer="setup", write_base=True,
        and for a restore from_snapshot="ready", observe=10, attempts=3,
        set_clock=True.

        stop_force quits QEMU at once on the way out. inMusic's firmware
        ignores the power button, so a stop without it waits out most of
        stop_timeout first. What the guest has not synced is lost with it,
        which matters for the base images and for a layer that is kept."""
        return Session(self, self.reserve(instance), out, start, collect_timeout, stop_timeout, stop_force)

    def layer_list(self, instance: Optional[str] = None) -> list:
        return self.run("layer", "list", *([instance] if instance else []))["layers"]

    def layer_inspect(self, instance: str, name: str) -> dict:
        return self.run("layer", "inspect", instance, name)

    def layer_remove(self, instance: str, name: str) -> dict:
        return self.run("layer", "remove", instance, name)

    def snapshot_create(self, session: str, name: str, timeout: int = 300) -> dict:
        """Snapshot a session on a layer or a restored copy. The guest is
        paused while its memory is written and its disks are copied, and runs
        on afterwards, also when this raises."""
        return self.run("snapshot", "create", session, name, "--timeout", timeout, timeout=timeout + SLOW_MARGIN)

    def snapshot_list(self, instance: Optional[str] = None) -> list:
        return self.run("snapshot", "list", *([instance] if instance else []))["snapshots"]

    def snapshot_inspect(self, instance: str, name: str, *flags: str) -> dict:
        """Compare the snapshot with the launch flags name, such as "--display",
        "vnc". With "--require-usable" one that would be refused raises."""
        return self.run("snapshot", "inspect", instance, name, *flags)

    def snapshot_remove(self, instance: str, name: str) -> dict:
        return self.run("snapshot", "remove", instance, name)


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
                                      timeout=None if timeout is None else timeout + SLOW_MARGIN)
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

    def screenshot(self, path: str, method: str = "auto") -> dict:
        return self.q.run("screenshot", self.id, path, "--method", method)

    def collect(self, out: Path, timeout: int = 60) -> dict:
        return self.q.run("collect", self.id, "--out", out, "--timeout", timeout, timeout=timeout + 15)

    def stop(self, timeout: int = 30, force: bool = False) -> dict:
        return self.q.run("stop", self.id, "--timeout", timeout, *(["--force"] if force else []),
                          timeout=timeout + 15)

    def inspect(self) -> dict:
        return self.q.run("session", "inspect", self.id)
