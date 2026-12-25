"""Stands in for a booted QEMU and its guest in the CLI's session tests.

fake-qemu execs this for a launch, so it keeps QEMU's PID. It parses the options
a session passes, binds what QEMU would bind (the QMP and serial sockets, every
hostfwd listener and the VNC port) and serves QMP until told to quit, powered
down or signalled. Behind those it keeps a small guest: a serial console with a
root login, an sshd on the SSH forward once `access prepare` has started one,
the application's unit with its processes, a journal, the diagnostics port, a
screendump and an RFB server. The guest understands the probes qengine sends,
by their shape, not by running them; the real boot checks the scripts.

Environment:

  FAKE_QEMU_ARGV      file to write argv to, NUL-separated
  FAKE_QEMU_ENV       file to write TMPDIR and the lock state to
  FAKE_QEMU_ACCEL     what query-accelerators reports (default what -accel says),
                      or "none" for a QEMU before 10.1, which lacks the command
  FAKE_QEMU_QMP_DELAY seconds before the QMP socket appears
  FAKE_QEMU_POWERDOWN "ignore" to ignore system_powerdown, as Engine OS does
  FAKE_QEMU_FAIL      exit 1 at once, as QEMU does on a bad option
  FAKE_QEMU_VERSION   10.1.0 unless set, for fake-qemu and query-version
  FAKE_QEMU_MACHINE   what the alias virt stands for, virt-10.1 unless set
  FAKE_QEMU_SAVEVM    "error" to refuse savevm, "slow:N" to take N seconds,
                      "die" to exit in the middle of it, "no-copy" to leave
                      something where the overlay would be copied to
  FAKE_QEMU_DELVM     a file with how many more delvms are refused, its state left
  FAKE_QEMU_LOADVM    a file with how many more launches fail to load their state
  FAKE_QEMU_CHARDEV   a file with how many more chardev-changes are refused
  FAKE_QEMU_GUESTFWD  a directory to serve the guestfwd rules through: a file
                      named for each guest port, holding the loopback port to
                      connect to as the guest would
  FAKE_GUEST_REAL     run fake_guest.py as the guest, over the console and SSH:
                      a state file as it reads them, merged over the usual one.
                      What a snapshot holds of it goes in the overlay.
                      "restored" is what differs in a guest resumed from one, or
                      a list of that, one for each launch; a journal in there is
                      added to the snapshot's
  FAKE_GUEST_BOOT     seconds before the console answers, per boot
  FAKE_GUEST_DEAF     bytes typed before the console answers that leave it deaf
                      for good, as a full UART does; the prompt then shows on
                      time in the log but nothing typed is read
  FAKE_GUEST_SHUTDOWN seconds a reboot takes to reach the reset, with no getty
                      and no sshd any more, and the old prompt last in the log
  FAKE_GUEST_NOISE    where a kernel message lands in the console's answers about
                      the host key, one for each: begin or end, right after that
                      tag, status, before the status, or key, in the key
  FAKE_GUEST_STATE    JSON file read on every probe: n_restarts, engine (false
                      for the wrapper alone), engine_pid, engine_start, active,
                      unit (engine.service by default), procs ("PID START EXE"
                      each, in place of Engine's), starts_lost (a journal
                      without the unit's starts), unit_fails (no look at the
                      unit succeeds), identity_fails (nor one at the manifest
                      and the collector), nic ("down" for a guest that
                      brings no interface up itself), noisy (SSH answers only
                      while nobody is connected to the console, as when a full
                      console socket stops QEMU), diag_dropped (the diagnostics
                      port loses what it is sent once), diag_reboots (which
                      question about that port the guest reboots at instead of
                      answering), journal_hangs (the live
                      journal starts and never ends), journal_cut (journalctl is
                      killed before its last lines)
  FAKE_GUEST_NO_DIAG  the guest has no diagnostics port
  FAKE_INPUT          a directory for the screen, the input that arrives and the
                      panel's fifos; see fake_input.py
  FAKE_GUEST_SSH_OPEN the guest's own sshd accepts any key from the start

Guest commands besides the probes: `fake-engine-quit REASON` makes the launcher
log Engine quitting with REASON and act on Poweroff and Reboot; `fake-app-kill`
has systemd log the unit's process killed and take the interface down, as MPC
Sample does when its application starts; `reboot`,
`poweroff` and their systemctl forms; anything else runs in a host shell.
"""

import base64
import json
import os
import re
import shlex
import signal
import socket
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.realpath(__file__))
sys.path.insert(0, HERE)
import fake_input
import fake_qcow

argv = sys.argv[1:]


def as_qemu():
    """Join python3, -I and this file into one argv[0], in the memory /proc shows
    of this process. qengine holds a live QEMU's arguments to the planned ones."""
    try:
        with open("/proc/self/stat") as f:
            start = int(f.read().rpartition(")")[2].split()[45])
        with open("/proc/self/cmdline", "rb") as f:
            line = f.read()
        head = line[:-len(b"".join(a.encode() + b"\0" for a in argv))]
        with open("/proc/self/mem", "r+b", buffering=0) as f:
            f.seek(start)
            f.write(head[:-1].replace(b"\0", b" "))
    except OSError:
        pass


as_qemu()


def option(name):
    return [argv[i + 1] for i, a in enumerate(argv[:-1]) if a == name]


planned_accel = (option("-accel") or ["tcg"])[0].split(",")[0]


def fields(spec):
    out = {}
    for part in spec.split(","):
        key, _, value = part.partition("=")
        out[key] = value
    return out


if os.environ.get("FAKE_QEMU_ARGV"):
    with open(os.environ["FAKE_QEMU_ARGV"], "wb") as f:
        f.write(b"\0".join(a.encode() for a in [sys.argv[0]] + argv))
if os.environ.get("FAKE_QEMU_ENV"):
    with open(os.environ["FAKE_QEMU_ENV"], "w") as f:
        json.dump({"TMPDIR": os.environ.get("TMPDIR"), "pid": os.getpid()}, f)
if os.environ.get("FAKE_QEMU_FAIL"):
    print("qemu-system-aarch64: fake failure", file=sys.stderr)
    sys.exit(1)

version = os.environ.get("FAKE_QEMU_VERSION", "10.1.0")
machine = os.environ.get("FAKE_QEMU_MACHINE", "virt-10.1")
overlays = [f["file"] for f in map(fields, option("-drive")) if f.get("format") == "qcow2"]
resume = (option("-loadvm") or [None])[0]
vm = {"running": "-S" not in argv, "state": None}
if resume:
    # Every disk has to have it, and the first one the state.
    fails = os.environ.get("FAKE_QEMU_LOADVM")
    left = int(open(fails).read()) if fails and os.path.exists(fails) else 0
    if left:
        with open(fails, "w") as f:
            f.write(str(left - 1))
    found = [next((s for s in fake_qcow.read(o)["snapshots"] if s["name"] == resume), None) for o in overlays]
    if left or not found or None in found:
        print("qemu-system-aarch64: Error while loading VM state: fake failure", file=sys.stderr)
        sys.exit(1)
    vm["state"] = found[0]["state"]
if overlays:
    # What a guest leaves on its disk: every session that ran from it.
    disk = fake_qcow.read(overlays[0])
    disk["files"].setdefault("sessions", []).append(os.environ.get("QENGINE_SESSION"))
    fake_qcow.write(overlays[0], disk)

held = []
# The drives of this run are held open as QEMU holds them, for qengine to look
# at. FAKE_QEMU_DRIVES=forget opens none, and any other value is opened instead,
# as after a swap.
odd = os.environ.get("FAKE_QEMU_DRIVES")
for d in map(fields, option("-drive")):
    if not d["id"].startswith("extra") or odd == "forget":
        continue
    base = d["file"]
    if d["format"] == "qcow2":
        held.append(os.open(base, os.O_RDWR))
        base = fake_qcow.read(base)["backing"]
    writes = d["format"] == "raw" and d.get("readonly") != "on" and "-snapshot" not in argv
    held.append(os.open(odd or base, os.O_RDWR if writes else os.O_RDONLY))
lock = threading.RLock()
# QEMU runs one monitor command at a time, whoever sent it.
monitor = threading.Lock()
stop = threading.Event()
exit_code = [0]
qmp_clients = []


def finish(code, delay=0.0):
    def later():
        time.sleep(delay)
        exit_code[0] = code
        stop.set()
    threading.Thread(target=later, daemon=True).start()


def emit(event, data):
    msg = {"event": event, "data": data,
           "timestamp": {"seconds": int(time.time()), "microseconds": 0}}
    line = (json.dumps(msg) + "\r\n").encode()
    with lock:
        for c in list(qmp_clients):
            try:
                c.sendall(line)
            except OSError:
                qmp_clients.remove(c)


class Guest:
    """The guest's state for the current boot."""

    def __init__(self):
        self.boot_n = 0
        self.diag = None
        for chardev in option("-chardev"):
            f = fields(chardev)
            if f.get("id") == "diag" and not os.environ.get("FAKE_GUEST_NO_DIAG"):
                self.diag = f["path"]
        self.diag_open = True
        self.diag_dropped = False
        self.diag_asked = 0
        self.going_down = False
        self.new_boot()

    def new_boot(self):
        self.boot_n += 1
        self.boot = "%08x-0000-4000-8000-%012x" % (os.getpid(), self.boot_n)
        self.booted_at = time.time()
        self.logged_in = False
        self.sshd = bool(os.environ.get("FAKE_GUEST_SSH_OPEN"))
        self.authorized = None
        self.journal_unit = False
        self.journal = []
        self.engine_pid = 420 + self.boot_n
        self.quit_file = None
        self.nic_up = self.state().get("nic") != "down"
        self.log("systemd", "1", "Started Engine.", unit_msg=True)
        self.log("runengine", "400", "Setting up prerequisites...")

    def ready(self):
        return time.time() - self.booted_at >= float(os.environ.get("FAKE_GUEST_BOOT", "0"))

    def log(self, ident, pid, message, unit_msg=False):
        n = len(self.journal)
        e = {
            "__CURSOR": "s=fake;b=%s;i=%x" % (self.boot.replace("-", ""), n),
            "__REALTIME_TIMESTAMP": str(int(time.time() * 1e6)),
            "__MONOTONIC_TIMESTAMP": str(int((time.time() - self.booted_at) * 1e6) + 2_000_000 + n),
            "_BOOT_ID": self.boot.replace("-", ""),
            "_PID": pid,
            "SYSLOG_IDENTIFIER": ident,
            "MESSAGE": message,
        }
        if unit_msg:
            e["UNIT"] = self.unit()
        else:
            e["_SYSTEMD_UNIT"] = self.unit()
        self.journal.append(e)
        if self.journal_unit:
            self.to_diag([e])

    def to_diag(self, entries):
        if self.diag and self.diag_open:
            with open(self.diag, "a") as f:
                f.write("".join(json.dumps(e) + "\n" for e in entries))

    def state(self):
        path = os.environ.get("FAKE_GUEST_STATE")
        try:
            with open(path) as f:
                return json.load(f)
        except (TypeError, OSError, ValueError):
            return {}

    def unit(self):
        return self.state().get("unit", "engine.service")

    def unit_probe(self, cmd):
        st = self.state()
        asked = re.match(r"u='?([^'\n]+)", cmd).group(1)
        if asked != self.unit():
            return "boot_id=%s\nuptime=9.00\nLoadState=not-found\nActiveState=inactive\nSubState=dead\nprocs_complete=1\n" % self.boot
        active = st.get("active", True)
        out = [
            "boot_id=" + self.boot,
            "uptime=%.2f" % (time.time() - self.booted_at + 2),
            "LoadState=loaded",
            "ActiveState=" + ("active" if active else "inactive"),
            "SubState=" + ("running" if active else "dead"),
            # systemd before 235 has no NRestarts at all.
            *([] if st.get("no_nrestarts") else ["NRestarts=%d" % st.get("n_restarts", 0)]),
            "MainPID=400",
            "ControlGroup=/system.slice/" + asked,
            # A unit that is not running has no cgroup.
            "cgroup_procs=" + ("/sys/fs/cgroup/system.slice/%s/cgroup.procs" % asked if active else ""),
            "proc=400 280 /usr/bin/busybox.nosuid",
        ]
        if "procs" in st:
            out += ["proc=" + p for p in st["procs"]] if active else []
        elif active and st.get("engine", True):
            out.append("proc=%d %d /usr/Engine/Engine" % (
                st.get("engine_pid", self.engine_pid), st.get("engine_start", 284)))
        if active:
            out.append("procs_complete=%d" % (0 if st.get("procs_incomplete") else 1))
        return "\n".join(out) + "\n"

    def identity(self, cmd=""):
        """The identity probe: the guest's manifest, MONTERO's log and the
        health collector, from the state file. "guest_manifest" is a path or
        null for none; "montero_log" lines may hold {pid} and {start} for the
        live Engine; "collector" is absent, {"stopped": true}, or how old its
        last write and last sample are, with "seq": "advancing" for a timer
        that keeps sending, and "app": true for the one with --app. "library" is
        the digest of the preloaded probe, or null for none."""
        st = self.state()
        pid = st.get("engine_pid", self.engine_pid)
        start = st.get("engine_start", 284)
        out = ["boot_id=" + self.boot]
        m = st.get("guest_manifest")
        if m:
            with open(m) as f:
                out += ["manifest_begin", f.read(), "", "manifest_end"]
        else:
            out.append("manifest=missing")
        log = st.get("montero_log")
        if log is None:
            out.append("montero_log=missing")
        else:
            out.append("montero_log=present")
            out += ["montero_line=" + l.format(pid=pid, start=start) for l in log]
        c = st.get("collector")
        now = int(time.monotonic() * 1e9)
        if c is None:
            out.append("collector=absent")
        else:
            out.append("collector=installed")
            if c.get("stopped"):
                snap = {"v": 1, "now_mono_ns": now, "error": "missing", "state": None}
            else:
                g = c.get("generation", "live")
                gen = None
                if g:
                    seq = c.get("seq", "advancing")
                    if seq == "advancing":
                        seq = 1 + int((time.time() - self.booted_at) * 2)
                    gen = {
                        "pid": pid if g == "live" else g["pid"],
                        "start_ticks": start if g == "live" else g["start"],
                        "gen": "ab12", "first_seq": 1, "last_seq": seq,
                        "first_rx_mono_ns": now - 60_000_000_000,
                        "last_rx_mono_ns": now - c.get("last_rx_age_ms", 100) * 1_000_000,
                        "accepted": seq, "gaps": 0, "missed": 0,
                        "init": c.get("init", {"root": 1, "window": 1, "visible": 1, "planck": 1, "decks": 4}),
                    }
                snap = {"v": 1, "now_mono_ns": now, "error": None, "state": {
                    "v": 1,
                    "collector": {"pid": 300, "start_ticks": 200, "boot_id": self.boot, "channel": "@montero/qengine/health",
                                  "unit": "engine.service", "started_mono_ns": now - 120_000_000_000,
                                  "written_mono_ns": now - c.get("written_age_ms", 100) * 1_000_000},
                    "received": 10, "generations": 1, "rejected": {}, "generation": gen}}
                if c.get("app"):
                    snap["state"]["collector"].update({"probe": "app", "resumed_mono_ns": 0})
                    if gen:
                        del gen["init"]
                        gen.update({"build": c.get("build", "b1"), "slices": 0,
                                    "last_sent_mono_ns": gen["last_rx_mono_ns"]})
            out.append("snapshot=" + json.dumps(snap))
            out.append("collector_unit=ActiveState=active SubState=running MainPID=300 NRestarts=0 ")
        asked = re.search(r"/proc/(\d+)/maps", cmd)
        if "library=" in cmd:
            out.append("library=" + (st.get("library") or "missing"))
            if asked:
                out.append("maps_library=%d" % (4 if st.get("library") else 0))
        if asked:
            if "maps_montero" in st:
                out.append("maps_montero=%d" % st["maps_montero"])
            # The application re-check: still that process, unless the state says
            # it has gone since the unit probe.
            live = {p.split(" ")[0]: p.split(" ", 1)[1] for p in
                    st.get("procs", ["%d %d /usr/Engine/Engine" % (pid, start)])}
            if asked.group(1) in live and not st.get("engine_gone_since_probe"):
                out.append("engine_check=" + live[asked.group(1)])
        return "\n".join(out) + "\n"

    def engine_quit(self, reason):
        self.quit_file = reason
        self.log("runengine", "400", "[I] Clean Exit")
        self.log("runengine", "400", "Engine quit with reason: " + reason)
        if reason == "Poweroff":
            self.log("runengine", "400", "Powering off.")
            self.poweroff(0.3)
        elif reason == "Reboot":
            self.log("runengine", "400", "Rebooting.")
            self.reboot(0.3)
        else:
            self.log("runengine", "400", 'WARNING: Unknown quit reason "%s"' % reason)

    def poweroff(self, delay):
        def later():
            time.sleep(delay)
            emit("SHUTDOWN", {"guest": True, "reason": "guest-shutdown"})
            finish(0, 0.1)
        threading.Thread(target=later, daemon=True).start()

    def reboot(self, delay):
        def later():
            global typed_early
            time.sleep(delay)
            with lock:
                self.going_down = True
                self.sshd = False
            time.sleep(float(os.environ.get("FAKE_GUEST_SHUTDOWN", "0")))
            with lock:
                self.going_down = False
                typed_early = 0
                emit("RESET", {"guest": True, "reason": "guest-reset"})
                self.new_boot()
            if serial_log:
                console_says("[    0.000000] Booting Linux on physical CPU 0x0\n")
                # Long enough for the reset to be on record, as any boot is.
                time.sleep(1)
                while not self.ready():
                    console_says("[    1.000000] a driver\n")
                    time.sleep(0.3)
                console_says("localhost login: ")
        threading.Thread(target=later, daemon=True).start()

    def run(self, cmd):
        """A guest command line: (stdout, stderr, status)."""
        c = cmd.strip()
        if c.startswith("for u in ") and "LoadState=loaded" in c:
            listed = c[len("for u in "):].split(";")[0].split()
            return (self.unit() + "\n" if self.unit() in listed else ""), "", 0
        if "manifest_begin" in c:
            if self.state().get("identity_fails"):
                return "", "out of time\n", 1
            return self.identity(c), "", 0
        if c.startswith("u=") and "/tmp/engine-quit-reason" not in c:
            if self.state().get("unit_fails"):
                return "", "out of time\n", 1
            return self.unit_probe(c), "", 0
        if c.endswith("/proc/net/route") and c.startswith("grep"):
            return "", "", 0 if self.nic_up else 1
        if "nic=configured" in c:
            if self.nic_up:
                return "nic=route\n", "", 0
            self.nic_up = True
            return "nic=configured enp0s5\n", "", 10
        if c == "fake-app-kill":
            u = self.unit()
            self.log("systemd", "1", u + ": Main process exited, code=killed, status=9/KILL", unit_msg=True)
            self.log("systemd", "1", u + ": Scheduled restart job, restart counter is at 1.", unit_msg=True)
            self.log("systemd", "1", "Started the application.", unit_msg=True)
            self.nic_up = self.state().get("nic") != "down"
            return "", "", 0
        if c == "cat /proc/sys/kernel/random/boot_id":
            return self.boot + "\n", "", 0
        if "org.qengine.diag" in c:
            if self.diag:
                if not self.journal_unit:
                    self.journal_unit = True
                    self.to_diag(self.journal)
                return "journal=virtio\n", "", 0
            return "journal=ssh\n", "", 0
        if c.startswith("{ journalctl -b 0 _PID=1 UNIT="):
            # The filter behind it is sed's, and runs.
            entries = [e for e in self.journal if e.get("UNIT") or "_SYSTEMD_UNIT=" in c]
            text = "".join(json.dumps(e) + "\n" for e in entries)
            p = subprocess.run(["/bin/sh", "-c", "journalctl() { cat; }; " + c], input=text, capture_output=True, text=True)
            out = p.stdout
            if self.state().get("journal_cut"):
                out = out[:len(out) // 2]
            return out, p.stderr, p.returncode
        if c.startswith("journalctl -b 0 _PID=1 UNIT="):
            if self.state().get("starts_lost"):
                return "", "", 0
            return "".join(e["MESSAGE"] + "\n" for e in self.journal if e.get("UNIT")), "", 0
        if c.startswith("journalctl -b 0") or "exec journalctl -b 0" in c:
            entries = self.journal
            asked = re.search(r'\[ "\$b" = (\S+) \] \|\| exit 0;', c)
            if asked and asked.group(1) != self.boot.replace("-", ""):
                return "", "", 0
            m = re.search(r"--after-cursor=('?)([^' ]+)\1", c)
            if m:
                cur = m.group(2)
                idx = [i for i, e in enumerate(entries) if e["__CURSOR"] == cur]
                if idx and cur.split(";")[1] == "b=" + self.boot.replace("-", ""):
                    entries = entries[idx[0] + 1:]
            return "".join(json.dumps(e) + "\n" for e in entries), "", 0
        if "/tmp/engine-quit-reason" in c:
            out = "boot_id=%s\n" % self.boot
            if self.quit_file is None:
                out += "quit_file=missing\n"
            else:
                out += "quit_file=present\nquit_hex=%s\n" % self.quit_file.encode().hex()
            return out + "launcher=logs_quit_reasons\n", "", 0
        m = re.match(r"fake-engine-quit\s+(\S*)", c)
        if m:
            self.engine_quit(m.group(1))
            return "", "", 0
        if c in ("reboot", "systemctl reboot"):
            self.reboot(0.2)
            return "", "", 0
        if c in ("poweroff", "systemctl poweroff"):
            self.poweroff(0.2)
            return "", "", 0
        p = subprocess.run(["/bin/sh", "-c", c], capture_output=True, timeout=60)
        return p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace"), p.returncode


guest = Guest()

WRAPPED = re.compile(
    r"^printf '%s\\n' (\S+) >&2\n\( (.*)\n\)\nrc=\$\?\nprintf '\\n%s %s\\n' (\S+) \"\$rc\" >&2\nexit \"\$rc\"$",
    re.S)


def serve_ssh(conn):
    """The fake sshd: one JSON request a connection from tests/support/ssh."""
    try:
        rf = conn.makefile("rb")
        line = rf.readline()
        with lock:
            up = guest.sshd and guest.ready() and guest.nic_up
            if console_clients and guest.state().get("noisy"):
                up = False
            authorized = guest.authorized
        if not up:
            conn.close()
            return
        req = json.loads(line)
        key = req.get("key", "").split()[:2]
        if not os.environ.get("FAKE_GUEST_SSH_OPEN") and (authorized is None or key != authorized.split()[:2]):
            conn.sendall((json.dumps({"auth": False}) + "\n").encode())
            conn.close()
            return
        m = WRAPPED.match(req["command"])
        if m:
            start, cmd, end = m.group(1), m.group(2), m.group(3)
            if cmd == "journalctl -b 0 -o json --no-pager" and guest.state().get("journal_hangs"):
                with lock:
                    text = guest.run(cmd)[0]
                conn.sendall((json.dumps({"out": text[:-20]}) + "\n").encode())
                time.sleep(600)
            if "org.qengine.diag" in cmd:
                guest.diag_asked += 1
                if guest.state().get("diag_reboots") == guest.diag_asked:
                    guest.reboot(0)
                    conn.close()
                    return
            # Not with the lock held: it waits for its shim.
            ran = fake_input.surface(cmd, rf, conn)
            if ran is False:
                return
            if not ran:
                with lock:
                    ran = guest.run(cmd)
            out, err, rc = ran
            if "org.qengine.diag" in cmd and guest.state().get("diag_dropped") and not guest.diag_dropped:
                guest.diag_dropped = True
                conn.close()
                return
            err = "%s\n%s\n%s %d\n" % (start, err, end, rc)
        else:
            with lock:
                out, err, rc = guest.run(req["command"])
        conn.sendall((json.dumps({"auth": True, "stdout": out, "stderr": err, "code": rc}) + "\n").encode())
    except (OSError, ValueError):
        pass
    finally:
        conn.close()


def accept_loop(sock, handler):
    while True:
        try:
            conn, _ = sock.accept()
        except OSError:
            return
        threading.Thread(target=handler, args=(conn,), daemon=True).start()


def listen_tcp(addr, port, handler=None):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    # As QEMU does. Without it a closed connection keeps the port from the next
    # test to use it for a minute.
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        s.bind((addr or "0.0.0.0", port))
    except OSError as e:
        print(f"qemu-system-aarch64: Could not set up host forwarding rule: {e}", file=sys.stderr)
        sys.exit(1)
    s.listen(8)
    held.append(s)
    if handler:
        threading.Thread(target=accept_loop, args=(s, handler), daemon=True).start()


FRAME = [(0x10, 0x20, 0x30), (0xff, 0xff, 0xff), (0xc0, 0x10, 0x10), (0x00, 0x00, 0x00),
         (0x10, 0xc0, 0x10), (0x10, 0x10, 0xc0), (0x80, 0x80, 0x80), (0xff, 0x80, 0x00)]


def serve_rfb(conn):
    """RFB 3.8, no authentication, a 4x2 frame in raw encoding."""
    if fake_input.DIR:
        return fake_input.serve_rfb(conn)
    try:
        def recv(n):
            b = b""
            while len(b) < n:
                d = conn.recv(n - len(b))
                if not d:
                    raise OSError("closed")
                b += d
            return b
        conn.sendall(b"RFB 003.008\n")
        recv(12)
        conn.sendall(bytes([1, 1]))
        recv(1)
        conn.sendall((0).to_bytes(4, "big"))
        recv(1)
        pf = bytes([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
        name = b"fake"
        conn.sendall((4).to_bytes(2, "big") + (2).to_bytes(2, "big") + pf + len(name).to_bytes(4, "big") + name)
        cursor = False
        while True:
            t = recv(1)[0]
            if t == 0:
                recv(19)
            elif t == 2:
                n = int.from_bytes(recv(3)[1:3], "big")
                encs = [int.from_bytes(recv(4), "big", signed=True) for _ in range(n)]
                cursor = -239 in encs
            elif t == 3:
                recv(9)
                # As Legacy Engine's Qt VNC server would crash at disconnect,
                # a client that did not take the cursor gets no frame at all.
                if not cursor:
                    return
                body = bytes([0, 0]) + (2).to_bytes(2, "big")
                # A 2x2 cursor first: pixels, then a one-byte mask row each.
                body += (1).to_bytes(2, "big") * 2 + (2).to_bytes(2, "big") * 2
                body += (-239).to_bytes(4, "big", signed=True) + bytes(2 * 2 * 4) + bytes([0xc0, 0xc0])
                body += (0).to_bytes(2, "big") * 2 + (4).to_bytes(2, "big") + (2).to_bytes(2, "big")
                body += (0).to_bytes(4, "big")
                body += b"".join(bytes([b, g, r, 0]) for r, g, b in FRAME)
                conn.sendall(body)
            else:
                return
    except OSError:
        pass
    finally:
        conn.close()


def die_with_parent():
    """So a QEMU killed by a test takes its guest along. Linux alone has this."""
    try:
        import ctypes
        ctypes.CDLL(None).prctl(1, signal.SIGKILL)
    except (OSError, AttributeError):
        pass


class RealGuest:
    """fake_guest.py in a directory of its own, paused and resumed with the VM."""

    KEPT = ["state.json", "journal.jsonl", "clock"]

    def __init__(self, port):
        self.root = os.path.join(os.environ["TMPDIR"], "guest-%d" % os.getpid())
        os.makedirs(self.root)
        serial = next(f for f in map(fields, option("-chardev")) if f.get("logfile"))
        diag = next((f["path"] for f in map(fields, option("-chardev")) if f.get("id") == "diag"), "-")
        with open(os.environ["FAKE_GUEST_REAL"]) as f:
            state = json.load(f)
        if vm["state"]:
            for name, data in vm["state"].items():
                with open(os.path.join(self.root, name), "wb") as f:
                    f.write(base64.b64decode(data))
            with open(self.root + "/state.json") as f:
                restored = state.get("restored", {})
                if isinstance(restored, list):
                    # One for each launch, the last for any more.
                    state["restored"] = restored[1:] or restored
                    with open(os.environ["FAKE_GUEST_REAL"], "w") as g:
                        json.dump(state, g)
                    restored = restored[0]
                state = {**json.load(f), **restored}
                if "journal" in state:
                    with open(self.root + "/journal.jsonl", "a") as g:
                        g.write("".join(json.dumps(e) + "\n" for e in state.pop("journal")))
        else:
            with open(self.root + "/journal.jsonl", "w") as f:
                f.write("".join(json.dumps(e) + "\n" for e in state.pop("journal")))
            with open(serial["logfile"], "a") as f:
                f.write("localhost login: ")
        with open(self.root + "/state.json", "w") as f:
            json.dump(state, f)
        if diag != "-":
            open(diag, "a").close()
        if os.path.exists(serial["path"]):
            # As QEMU does, or an earlier attempt's would pass for this one's.
            os.unlink(serial["path"])
        self.p = subprocess.Popen([sys.executable, "-I", HERE + "/fake_guest.py", "serve", self.root, serial["path"],
                                   serial["logfile"], str(port), diag], start_new_session=True, preexec_fn=die_with_parent)
        if not vm["running"]:
            # Up to its sockets first, which QEMU would have open while paused.
            while not os.path.exists(serial["path"]):
                time.sleep(0.02)
            self.run(False)

    def run(self, on):
        os.killpg(self.p.pid, signal.SIGCONT if on else signal.SIGSTOP)

    def save(self):
        out = {}
        for name in self.KEPT:
            with open(os.path.join(self.root, name), "rb") as f:
                out[name] = f.read()
        state = json.loads(out["state.json"])
        state["console"] = "shell"
        with open(self.root + "/proc/uptime") as f:
            state["uptime"] = float(f.read().split()[0])
        keys = self.root + "/run/qengine/authorized_keys"
        if os.path.exists(keys):
            with open(keys) as f:
                state["origin_key"] = f.read().strip()
        out["state.json"] = json.dumps(state).encode()
        return {k: base64.b64encode(v).decode() for k, v in out.items()}

    def end_diag(self):
        port = self.root + "/dev/virtio-ports/org.qengine.diag"
        os.symlink("/dev/null", port + ".new")
        os.rename(port + ".new", port)

    def end(self):
        os.killpg(self.p.pid, signal.SIGKILL)


real = None


def set_running(on):
    if vm["running"] != on:
        vm["running"] = on
        if real:
            real.run(on)
        emit("RESUME" if on else "STOP", {})


def savevm(tag):
    """QEMU's own order: the state goes into the disks, then the call returns."""
    how, _, arg = os.environ.get("FAKE_QEMU_SAVEVM", "").partition(":")
    if how == "error":
        return "Error: fake savevm failure"
    if how == "die":
        os._exit(1)
    if how == "slow":
        time.sleep(float(arg))
    if how == "no-copy":
        layer = os.path.dirname(overlays[0])
        instance = os.path.basename(os.path.dirname(layer))
        snapshots = os.path.join(layer, "../../../snapshots", instance)
        for new in os.listdir(snapshots):
            if new.startswith(".new-"):
                os.makedirs(os.path.join(snapshots, new, "rootfs.qcow2/in-the-way"))
    state = real.save() if real else {}
    for i, o in enumerate(overlays):
        disk = fake_qcow.read(o)
        disk["snapshots"].append({"name": tag, "vm_state_size": 0 if i else 1 << 20, "state": state if i == 0 else None})
        fake_qcow.write(o, disk)
    return ""


def delvm(tag):
    refuse = os.environ.get("FAKE_QEMU_DELVM")
    if refuse and int(open(refuse).read()) > 0:
        left = int(open(refuse).read()) - 1
        with open(refuse, "w") as f:
            f.write(str(left))
        return "Error: Could not delete snapshot: No space left on device"
    found = False
    for o in overlays:
        disk = fake_qcow.read(o)
        keep = [s for s in disk["snapshots"] if s["name"] != tag]
        if len(keep) != len(disk["snapshots"]):
            found = True
            disk["snapshots"] = keep
            fake_qcow.write(o, disk)
    return "" if found else "Error: Snapshot '%s' not found" % tag


def chardev_change(args):
    """What takes the diagnostics port's output from now on: nothing."""
    refuse = os.environ.get("FAKE_QEMU_CHARDEV")
    left = int(open(refuse).read()) if refuse else 0
    if left or args != {"id": "diag", "backend": {"type": "null", "data": {}}}:
        if left:
            with open(refuse, "w") as f:
                f.write(str(left - 1))
        return {"error": {"class": "GenericError", "desc": "fake chardev-change failure"}}
    with lock:
        guest.diag_open = False
    if real:
        real.end_diag()
    return {"return": {}}


for netdev in option("-netdev"):
    for part in netdev.split(","):
        if part.startswith("hostfwd="):
            proto, rest = part[len("hostfwd="):].split(":", 1)
            host, guest_side = rest.split("-", 1)
            addr, port = host.rsplit(":", 1)
            if proto == "tcp":
                # Guest port 5900 is Legacy Engine's own VNC server.
                if guest_side.endswith(":22") and os.environ.get("FAKE_GUEST_REAL"):
                    real = RealGuest(int(port))
                    continue
                handler = serve_ssh if guest_side.endswith(":22") else serve_rfb if guest_side.endswith(":5900") else None
                listen_tcp(addr, int(port), handler)
            else:
                u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                u.bind((addr or "0.0.0.0", int(port)))
                held.append(u)


def serve_guestfwd(command):
    """A connection of the guest's to a -cmd rule. As under libslirp the helper
    has one TCP socket for fds 0 to 2, nothing else of QEMU's, and a session of
    its own. Here that socket's other end is the test's."""
    def run(conn):
        p = subprocess.Popen(shlex.split(command), stdin=conn, stdout=conn, stderr=conn, start_new_session=True)
        conn.close()
        p.wait()
    return run


for netdev in option("-netdev") if os.environ.get("FAKE_QEMU_GUESTFWD") else []:
    for rule in re.findall(r",guestfwd=tcp:10\.0\.2\.100:(\d+)-cmd:([^,]+)", netdev):
        listen_tcp("127.0.0.1", 0, serve_guestfwd(rule[1]))
        at = os.path.join(os.environ["FAKE_QEMU_GUESTFWD"], rule[0])
        with open(at + ".new", "w") as f:
            f.write(str(held[-1].getsockname()[1]))
        os.rename(at + ".new", at)
for vnc in option("-vnc"):
    addr, display = vnc.rsplit(":", 1)
    listen_tcp(addr, 5900 + int(display), serve_rfb)

serial_log = None


def console_out(conn, text):
    data = text.replace("\n", "\r\n").encode()
    if serial_log:
        with open(serial_log, "ab") as log:
            log.write(data)
    conn.sendall(data)


console_conns = set()


def console_says(text):
    """What the guest prints by itself, to the log and to whoever is there."""
    data = text.replace("\n", "\r\n").encode()
    with lock:
        with open(serial_log, "ab") as log:
            log.write(data)
        for c in list(console_conns):
            try:
                c.sendall(data)
            except OSError:
                pass


console_files = {}
noise = [n for n in os.environ.get("FAKE_GUEST_NOISE", "").split(",") if n]
PRINTK = "[   64.512345] audit: type=1334\n"

MARKED = re.compile(r"^echo (\S+)''BEGIN; (.*); echo \1''END \$\?$", re.S)


typed_early = 0
console_clients = 0


def serve_console(conn):
    """A serial console that echoes, asks for a login and runs marked commands."""
    global typed_early, console_clients
    deaf_after = int(os.environ.get("FAKE_GUEST_DEAF", "0"))
    buf = b""
    with lock:
        console_clients += 1
        console_conns.add(conn)
    try:
        while True:
            d = conn.recv(4096)
            if not d:
                return
            if guest.going_down:
                continue
            if deaf_after:
                if not guest.ready():
                    typed_early += len(d)
                if typed_early > deaf_after:
                    continue
            buf += d
            while b"\n" in buf:
                raw, buf = buf.split(b"\n", 1)
                line = raw.decode(errors="replace").rstrip("\r")
                with lock:
                    if not guest.ready():
                        continue
                    if not guest.logged_in:
                        if line == "root":
                            guest.logged_in = True
                            console_out(conn, "root\nPassword: ")
                        else:
                            console_out(conn, line + "\nlocalhost login: ")
                        continue
                    if line == "":
                        console_out(conn, "\nroot@localhost:~# ")
                        continue
                    console_out(conn, line + "\n")
                    m = MARKED.match(line)
                    if not m:
                        console_out(conn, "root@localhost:~# ")
                        continue
                    tag, cmd = m.group(1), m.group(2)
                    piece = re.match(r"printf '%s' (.*) >> (/run/qengine-cmd-\S+)$", cmd, re.S)
                    script = re.match(r"sh (/run/qengine-cmd-\S+); rc=\$\?; rm -f \1; \(exit \$rc\)$", cmd)
                    if piece:
                        # Long commands arrive in pieces, shell-quoted.
                        text = subprocess.run(["/bin/sh", "-c", "printf '%s' " + piece.group(1)],
                                              capture_output=True, text=True).stdout
                        console_files[piece.group(2)] = console_files.get(piece.group(2), "") + text
                        console_out(conn, "%sBEGIN\n%sEND 0\nroot@localhost:~# " % (tag, tag))
                        continue
                    if script:
                        cmd = console_files.pop(script.group(1), "")
                    if "qengine-hostkey" in cmd:
                        k = re.search(r"printf '%s\\n' '?(ssh-[a-z0-9-]+ [A-Za-z0-9+/=]+[^'>]*)'? > authorized_keys", cmd)
                        guest.authorized = k.group(1).strip() if k else None
                        guest.sshd = guest.authorized is not None
                        out, rc = "qengine-hostkey ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFAKEFAKEFAKEFAKE root@localhost\n", 0
                        where = noise.pop(0) if noise else None
                        if where == "key":
                            out = out.replace("FAKE", "FAKE" + PRINTK, 1)
                        if where in ("begin", "end", "status"):
                            console_out(conn, "%sBEGIN%s\n%s%sEND %s0%s\nroot@localhost:~# " % (
                                tag, PRINTK if where == "begin" else "", out, tag,
                                PRINTK if where == "status" else "", PRINTK if where == "end" else ""))
                            continue
                    elif cmd == "true":
                        out, rc = "", 0
                    else:
                        o, e, rc = guest.run(cmd)
                        out = o + e
                    console_out(conn, "%sBEGIN\n%s%sEND %d\nroot@localhost:~# " % (tag, out, tag, rc))
    except OSError:
        pass
    finally:
        with lock:
            console_clients -= 1
            console_conns.discard(conn)
        conn.close()


for chardev in option("-chardev"):
    f = fields(chardev)
    if f.get("id") == "diag" or real:
        continue
    u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    u.bind(f["path"])
    u.listen(1)
    held.append(u)
    if f.get("logfile"):
        serial_log = f["logfile"]
        with open(serial_log, "a") as log:
            if not os.environ.get("FAKE_GUEST_DEAF"):
                log.write("fake console: login:\n")
            else:
                log.write("[    0.000000] Booting Linux on physical CPU 0x0\n")

        def prompt():
            while not guest.ready():
                time.sleep(0.1)
            with open(serial_log, "a") as log:
                log.write("localhost login: ")
        if os.environ.get("FAKE_GUEST_DEAF"):
            threading.Thread(target=prompt, daemon=True).start()
    threading.Thread(target=accept_loop, args=(u, serve_console), daemon=True).start()


def serve(conn):
    rf = conn.makefile("r")

    def send(obj):
        with lock:
            conn.sendall((json.dumps(obj) + "\r\n").encode())
    send({"QMP": {"version": {"qemu": dict(zip(("major", "minor", "micro"), map(int, version.split(".")))), "package": "fake"}, "capabilities": []}})
    for line in rf:
        try:
            cmd = json.loads(line)
        except ValueError:
            send({"error": {"class": "GenericError", "desc": "bad JSON"}})
            continue
        name = cmd.get("execute")
        args = cmd.get("arguments") or {}
        if name == "qmp_capabilities":
            send({"return": {}})
            with lock:
                qmp_clients.append(conn)
        elif name == "query-status":
            send({"return": {"status": "running" if vm["running"] else "paused", "running": vm["running"]}})
        elif name == "query-version":
            send({"return": {"qemu": dict(zip(("major", "minor", "micro"), map(int, version.split(".")))), "package": "fake"}})
        elif name == "qom-get" and args.get("property") == "type":
            send({"return": machine + "-machine"})
        elif name in ("stop", "cont"):
            with monitor:
                set_running(name == "cont")
            send({"return": {}})
        elif name == "human-monitor-command":
            word, _, tag = args["command-line"].partition(" ")
            with monitor:
                if word == "savevm":
                    was = vm["running"]
                    set_running(False)
                    said = savevm(tag)
                    set_running(was)
                elif word == "info":
                    said = " ".join(s["name"] for o in overlays for s in fake_qcow.read(o)["snapshots"])
                else:
                    said = delvm(tag) if word == "delvm" else "unknown command: '%s'" % word
            send({"return": said and said + "\r\n"})
        elif name == "query-accelerators" and os.environ.get("FAKE_QEMU_ACCEL") != "none":
            send({"return": {"enabled": os.environ.get("FAKE_QEMU_ACCEL", planned_accel), "present": ["tcg", "hvf", "kvm"]}})
        elif name == "screendump":
            with open(args["filename"], "wb") as f:
                f.write(fake_input.ppm() if fake_input.DIR else
                        b"P6\n4 2\n255\n" + b"".join(bytes(px) for px in FRAME))
            send({"return": {}})
        elif name == "chardev-change":
            send(chardev_change(args))
            emit("FAKE_CHARDEV", {})
        elif name == "set_link":
            send({"return": {}})
            emit("FAKE_LINK", {"name": args["name"], "up": args["up"], "running": vm["running"]})
        elif name == "input-send-event" and fake_input.DIR:
            answer = fake_input.send_event(args, vm["running"], lambda: set_running(False))
            if answer:
                send(answer)
        elif name == "system_powerdown":
            send({"return": {}})
            emit("POWERDOWN", {})
            if os.environ.get("FAKE_QEMU_POWERDOWN") != "ignore":
                emit("SHUTDOWN", {"guest": True, "reason": "guest-shutdown"})
                finish(0, 0.3)
        elif name == "quit":
            send({"return": {}})
            emit("SHUTDOWN", {"guest": False, "reason": "host-qmp-quit"})
            finish(0)
        else:
            send({"error": {"class": "CommandNotFound", "desc": f"The command {name} has not been found"}})
    with lock:
        if conn in qmp_clients:
            qmp_clients.remove(conn)
    conn.close()


def qmp_server(path):
    time.sleep(float(os.environ.get("FAKE_QEMU_QMP_DELAY", "0")))
    if os.path.exists(path):
        os.unlink(path)
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(path)
    s.listen(4)
    held.append(s)
    while fake_input.DIR and path.endswith("/qmp.sock"):
        # One after the other, as QEMU does.
        try:
            serve(s.accept()[0])
        except OSError:
            pass
    accept_loop(s, serve)


for qmp in option("-qmp"):
    path = qmp[len("unix:"):].split(",")[0]
    threading.Thread(target=qmp_server, args=(path,), daemon=True).start()



def leave(code):
    if real:
        real.end()
    os._exit(code)


signal.signal(signal.SIGTERM, lambda *_: leave(143))
stop.wait()
leave(exit_code[0])
