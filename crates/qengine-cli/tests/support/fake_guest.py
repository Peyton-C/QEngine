"""A guest behind a serial console, for the tests of access after a restore.

Unlike fake_qmp.py, which knows qengine's probes by their shape, this runs them:
the console is a real shell on a pseudo-terminal, so the terminal echoes, or
does not, by the kernel's own rules, and a command over SSH runs in a real shell
too. The guest's files are a directory, ROOT. Every path of the guest's that a
script names is moved under it (localize), and PATH holds only ROOT/bin, with
stand-ins for systemd, the journal and the clock. The scripts end every sshd they
find and delete its files, so one that got through as it was would do that to
the machine the tests run on: whatever still names a path outside ROOT, or a
kill that is not the stand-in, is refused before a shell sees it, and the
stand-in kills nothing but the guest's own children.

  fake_guest.py serve ROOT SERIAL_SOCKET SERIAL_LOG SSH_PORT DIAG_LOG
  fake_guest.py sh|systemctl|systemd-run|journalctl|date|sshd|ip|sha256sum ARGS

GUEST_SHELL names another shell than /bin/sh, such as a guest's busybox ash
behind a script that starts it with qemu-user.

ROOT/state.json, read all the time:

  console     shell, login, or half: a shell with a line half typed
  origin_key  the public key the origin's sshd, a real child process, takes
  own_key     the same for the guest's own sshd
  sshd_fails  starting an sshd fails
  noise       kernel messages printed into the answers about the host key
  unit, pid, start, exe, state, n_restarts, threads [[TID, START, NAME]]
  pcms        {"card0/pcm0p/sub0": "RUNNING"}; "frozen" runs without moving
  uptime      seconds since boot at the start of the test
"""

import json
import os
import pty
import re
import select
import signal
import socket
import subprocess
import sys
import threading
import time

ME = os.path.abspath(__file__)
GUEST_PATHS = re.compile(
    r"(?<![\w}*+/])/(proc|run|sys|etc/ssh|dev/virtio-ports|dev/urandom|dev(?=/\$)|usr/sbin/sshd|"
    r"usr/share/qengine|usr/Engine/Scripts|root/healthcollector|tmp/montero\.log|tmp/engine-quit-reason)(?![\w-])")
TOOLS = ["cat", "sed", "cut", "grep", "tr", "tail", "mkdir", "rm", "cp", "sleep", "stty", "readlink", "basename",
         "dirname", "ssh-keygen", "true", "echo", "printf"]
OWN = ["sh", "guest-kill", "systemctl", "systemd-run", "journalctl", "date", "ip", "sha256sum"]


# What a script may name as it is. The shell is systemd-run's, which stands in
# too, and what it is given to run is part of the text that is checked.
HARMLESS = re.compile(r"/dev/(null|tty)\b|/bin/sh -c\b")
OUTSIDE = re.compile(r"(?<![\w}*+/])/(proc|run|sys|etc|dev|usr|root|tmp|var|home|bin|sbin|lib|boot|mnt|media)\b")
KILL = re.compile(r"(?<!systemctl )(?<!guest-)\bkill\b")


class Unsafe(Exception):
    pass


def localize(root, text):
    text = GUEST_PATHS.sub(lambda m: "%s/%s" % (root, m.group(1)), text)
    # The two ways qengine's scripts kill, both by a PID they have just read.
    text = text.replace("kill -9 $", "guest-kill $").replace('kill "$(cat sshd.pid)"', 'guest-kill "$(cat sshd.pid)"')
    left = HARMLESS.sub("", text.replace(root + "/", "ROOT/"))
    bad = OUTSIDE.search(left) or KILL.search(left)
    if bad:
        raise Unsafe("fake_guest.py: not run, for its %r: %s" % (bad.group(0), left))
    return text


def read_state(root):
    while True:
        try:
            with open(root + "/state.json") as f:
                return json.load(f)
        except ValueError:
            time.sleep(0.01)


def put(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path + ".new", "w") as f:
        f.write(text)
    os.replace(path + ".new", path)


def call(root, line):
    with open(root + "/calls.log", "a") as f:
        f.write(line + "\n")


# ---- the tools in ROOT/bin --------------------------------------------------

def tool(name, args):
    root = os.environ["GUEST_ROOT"]
    real = os.environ["GUEST_SHELL"]
    units = root + "/units/"
    if name == "sh":
        if args[0] == "-c":
            os.execv(real, [real, "-c", localize(root, args[1])] + args[2:])
        with open(args[0]) as f:
            text = localize(root, f.read())
        os.execv(real, [real, "-c", text] + args)
    if name == "guest-kill":
        for p in args:
            if p in open(root + "/children").read().split():
                os.kill(int(p), signal.SIGKILL)
        return 0
    if name == "systemctl":
        words = [a for a in args if not a.startswith("-") and a != "KILL"]
        verb, names = words[0], words[1:]
        if verb == "show":
            keys = [args[i + 1] for i, a in enumerate(args) if a == "-p"]
            unit = args[1]
            st = read_state(root)
            values = {"LoadState": "not-found", "ActiveState": "inactive", "SubState": "dead"}
            if unit == st.get("unit"):
                values = {"LoadState": "loaded", "ActiveState": "active", "SubState": "running", "MainPID": 400,
                          "NRestarts": st.get("n_restarts", 0), "ControlGroup": "/system.slice/" + unit}
                if st.get("old_systemd"):
                    del values["NRestarts"]
            for k in keys:
                if k in values:
                    print("%s=%s" % (k, values[k]))
            return 0
        call(root, "systemctl " + " ".join(args))
        rc = 0
        for n in names:
            n = n.removesuffix(".service")
            if verb == "is-active":
                rc |= not os.path.exists(units + n)
            elif verb in ("stop", "kill") and os.path.exists(units + n):
                if n == "qengine-sshd":
                    for p in open(units + n).read().split():
                        os.kill(int(p), signal.SIGKILL)
                os.remove(units + n)
        return rc
    if name == "systemd-run":
        call(root, "systemd-run " + " ".join(args))
        unit = next(a for a in args if a.startswith("--unit=")).split("=")[1]
        i = next(i for i, a in enumerate(args) if a.startswith("/") or "/usr/sbin/sshd" in a)
        if unit == "qengine-sshd" and read_state(root).get("sshd_fails"):
            return 1
        put(units + unit, "")
        if unit == "qengine-journal":
            # QEMU appends whatever the port is given to the host's file.
            text = localize(root, args[i + 2]).replace("exec > ", "exec >> ").replace("-f > ", "-f >> ")
            subprocess.run([real, "-c", text], check=True)
        return 0
    if name == "sshd":
        if read_state(root).get("sshd_fails"):
            return 1
        call(root, "sshd " + " ".join(args))
        put(units + "qengine-sshd", "")
        return 0
    if name == "journalctl":
        with open(root + "/journal.jsonl") as f:
            entries = [json.loads(l) for l in f if l.strip()]
        for a in args:
            if a.startswith("--after-cursor="):
                at = [e["__CURSOR"] for e in entries].index(a.split("=", 1)[1])
                entries = entries[at + 1:]
        if "_PID=1" in args:
            entries = [e for e in entries if e.get("_PID") == "1"]
        if args[:2] == ["-n", "1"]:
            entries = entries[-1:]
        for e in entries:
            print(json.dumps(e) if "json" in args else e["MESSAGE"])
        if "--show-cursor" in args and entries:
            print("-- cursor: " + entries[-1]["__CURSOR"])
        return 0
    if name == "date":
        path = root + "/clock"
        ahead = float(open(path).read())
        if args[0] == "-s":
            put(path, repr(int(args[1][1:]) - time.time()))
        else:
            print(int(time.time() + ahead))
        return 0
    if name == "ip":
        call(root, "ip " + " ".join(args))
        if args[:2] == ["route", "add"]:
            put(root + "/proc/net/route", ROUTES + "enp0s5\t00000000\t0202000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n")
        return 0
    if name == "sha256sum":
        import hashlib
        print(hashlib.sha256(sys.stdin.buffer.read()).hexdigest() + "  -")
        return 0
    return 127


ROUTES = "Iface\tDestination\tGateway\n"


# ---- the guest --------------------------------------------------------------

class Guest:
    def __init__(self, root, serial, log, port, diag):
        self.root, self.log, self.diag = root, log, diag
        st = read_state(root)
        os.makedirs(root + "/bin")
        os.makedirs(root + "/units")
        put(root + "/children", "")
        os.makedirs(root + "/run")
        self.shell = os.environ.get("GUEST_SHELL", "/bin/sh")
        for t in TOOLS:
            for d in ("/bin/", "/usr/bin/"):
                if os.path.exists(d + t) and not os.path.lexists(root + "/bin/" + t):
                    os.symlink(d + t, root + "/bin/" + t)
        self.stand_in("usr/sbin/sshd", "sshd")
        for t in OWN:
            if not (t == "systemd-run" and st.get("no_systemd_run")):
                self.stand_in("bin/" + t, t)
        self.env = {"PATH": root + "/bin", "GUEST_ROOT": root, "GUEST_SHELL": self.shell, "PS1": "root@localhost:~# ",
                    "TERM": "dumb", "HOME": root}
        put(root + "/proc/sys/kernel/random/boot_id", st["boot_id"] + "\n")
        put(root + "/proc/net/route", ROUTES + ("" if st.get("nic") == "down" else "enp0s5\t00000000\t0202000A\t0003\n"))
        if st.get("nic") == "down":
            os.makedirs(root + "/sys/class/net/enp0s5/device")
            os.symlink("/drivers/virtio_net", root + "/sys/class/net/enp0s5/device/driver")
        put(root + "/dev/urandom", "")
        if diag != "-":
            os.makedirs(root + "/dev/virtio-ports")
            os.symlink(diag, root + "/dev/virtio-ports/org.qengine.diag")
            put(root + "/units/qengine-journal", "")
        if not os.path.exists(root + "/clock"):
            put(root + "/clock", "0")
        self.booted = time.time() - st.get("uptime", 100)
        self.ptr = 1000
        # The origin's sshd and one of its connections, and the guest's own.
        if st.get("origin_key"):
            put(root + "/run/qengine/authorized_keys", st["origin_key"] + "\n")
            put(root + "/run/qengine/host_key", "the origin's\n")
            pids = [self.process("/usr/sbin/sshd", "/usr/sbin/sshd\0-D\0-h\0/run/qengine/host_key\0"),
                    self.process("/usr/libexec/sshd-session", "sshd-session: root@notty\0")]
            put(root + "/units/qengine-sshd", " ".join(map(str, pids)) if not st.get("no_systemd_run") else "")
        if st.get("own_key"):
            self.process("/usr/sbin/sshd", "sshd: /usr/sbin/sshd -D [listener] 0 of 10-100 startups\0")
        self.render(st)
        threading.Thread(target=self.live, daemon=True).start()
        s = socket.socket()
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", port))
        s.listen(8)
        threading.Thread(target=self.accept_ssh, args=(s,), daemon=True).start()
        u = socket.socket(socket.AF_UNIX)
        u.bind(serial)
        u.listen(1)
        self.console(u, st.get("console", "shell"))

    def stand_in(self, where, name):
        path = "%s/%s" % (self.root, where)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write('#!/bin/sh\nexec %s -I %s %s "$@"\n' % (sys.executable, ME, name))
        os.chmod(path, 0o755)

    def process(self, exe, cmdline):
        """A child of ours that the guest sees under its own name."""
        p = subprocess.Popen(["/bin/sleep", "600"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
        threading.Thread(target=self.reap, args=(p, exe), daemon=True).start()
        with open(self.root + "/children", "a") as f:
            f.write("%d\n" % p.pid)
        d = "%s/proc/%d" % (self.root, p.pid)
        os.makedirs(d)
        os.symlink(exe, d + "/exe")
        put(d + "/cmdline", cmdline)
        return p.pid

    def reap(self, p, exe):
        p.wait()
        call(self.root, "died %s %d" % (exe, -p.returncode))

    def render(self, st):
        """The application's unit and process from the state."""
        if "pid" not in st:
            return
        root, pid = self.root, st["pid"]
        stat = "%d (%s) %s 1 " + "0 " * 17 + "%d 0 0\n"
        put("%s/sys/fs/cgroup/system.slice/%s/cgroup.procs" % (root, st["unit"]), "%d\n" % pid)
        d = "%s/proc/%d" % (root, pid)
        os.makedirs(d, exist_ok=True)
        if not os.path.lexists(d + "/exe"):
            os.symlink(st["exe"], d + "/exe")
        put(d + "/stat", stat % (pid, "main", st.get("state", "S"), st["start"]))
        want = {str(pid): (st["start"], "main")}
        want.update({str(t): (s, n) for t, s, n in st.get("threads", [])})
        os.makedirs(d + "/task", exist_ok=True)
        for t in os.listdir(d + "/task"):
            if t not in want:
                os.remove("%s/task/%s/stat" % (d, t))
                os.rmdir("%s/task/%s" % (d, t))
        for t, (start, name) in want.items():
            put("%s/task/%s/stat" % (d, t), stat % (int(t), name, st.get("state", "S"), start))

    def live(self):
        """What moves by itself: uptime, and the streams that run."""
        seen = None
        while True:
            put(self.root + "/proc/uptime", "%.2f 1.00\n" % (time.time() - self.booted))
            st = read_state(self.root)
            if st != seen:
                self.render(st)
                seen = st
            self.ptr += 480
            for name, state in st.get("pcms", {}).items():
                text = "closed\n"
                if state != "closed":
                    text = ("state: %s\nowner_pid   : 645\ntrigger_time: %s\ntstamp      : 0.0\ndelay       : 1\n"
                            "avail       : 1\navail_max   : 1\n-----\nhw_ptr      : %d\nappl_ptr    : 9\n") % (
                        "RUNNING" if state == "frozen" else state, st.get("trigger", "61.5"),
                        7 if state == "frozen" else self.ptr)
                put("%s/proc/asound/%s/status" % (self.root, name), text)
            time.sleep(0.02)

    # -- SSH --

    def accept_ssh(self, s):
        while True:
            conn, _ = s.accept()
            threading.Thread(target=self.ssh, args=(conn,), daemon=True).start()

    def ssh(self, conn):
        with conn:
            line = conn.makefile("rb").readline()
            if not line:
                return
            req, st = json.loads(line), read_state(self.root)
            if "00000000" not in open(self.root + "/proc/net/route").read():
                return
            key = req["key"].split()[:2]
            reply = {"auth": False}
            here = self.root + "/run/qengine/"
            if os.path.exists(self.root + "/units/qengine-sshd") and os.path.exists(here + "authorized_keys"):
                reply["auth"] = key == open(here + "authorized_keys").read().split()[:2]
                got = subprocess.run(["ssh-keygen", "-y", "-P", "", "-f", here + "host_key"], capture_output=True,
                                     text=True)
                reply["host_key"] = got.stdout.strip() if got.returncode == 0 else "none"
            elif st.get("own_key"):
                reply["auth"] = key == st["own_key"].split()[:2]
            if reply["auth"]:
                p = subprocess.run([self.shell, "-c", localize(self.root, req["command"])], capture_output=True,
                                   text=True, env=self.env, timeout=60)
                # grep names the files it read.
                reply.update(stdout=p.stdout.replace(self.root, ""), stderr=p.stderr, code=p.returncode)
            conn.sendall((json.dumps(reply) + "\n").encode())

    # -- the console --

    def out(self, data):
        with open(self.log, "ab") as f:
            f.write(data)
        if self.client:
            try:
                self.client.sendall(data)
            except OSError:
                pass

    def start_shell(self):
        pid, self.tty = pty.fork()
        if pid == 0:
            os.chdir(self.root)
            os.execve(self.shell, [self.shell, "-i"], self.env)

    def console(self, server, mode):
        self.client = None
        self.tty = None
        line = b""
        deaf_until = 0
        asked = False
        typed = open(self.root + "/typed", "ab", buffering=0)
        noise = read_state(self.root).get("noise", 0)
        if mode != "login":
            self.start_shell()
            # At its prompt, as a resumed guest is: a Ctrl-C any sooner ends it.
            select.select([self.tty], [], [], 20)
            if mode == "half":
                time.sleep(0.5)
                os.write(self.tty, b"echo half a li")
        while True:
            watch = [server] + [x for x in (self.client, self.tty) if x is not None]
            ready, _, _ = select.select(watch, [], [])
            if server in ready:
                conn, _ = server.accept()
                self.client = conn
                continue
            if self.tty in ready:
                data = os.read(self.tty, 4096)
                if noise and re.search(rb"QE\w+-3-", data):
                    noise -= 1
                    data = re.sub(rb"-3-", b"[  192.1] a kernel message\r\n-3-", data, count=1)
                self.out(data)
            if self.client in ready:
                try:
                    data = self.client.recv(4096)
                except ConnectionResetError:
                    # qengine closed with some of the output unread.
                    data = b""
                if not data:
                    self.client.close()
                    self.client = None
                    line = b""
                    continue
                typed.write(data)
                for b in data:
                    c = bytes([b])
                    if self.tty is None:
                        # busybox getty: Ctrl-C ends it, and init starts another.
                        if c == b"\x03":
                            deaf_until = time.time() + 1.5
                        elif time.time() < deaf_until:
                            pass
                        elif c == b"\n" and asked:
                            self.start_shell()
                        elif c == b"\n" and line == b"root":
                            self.out(b"root\r\nPassword: ")
                            asked = True
                        elif c == b"\n":
                            self.out(line + b"\r\nlocalhost login: ")
                        line = b"" if c in b"\n\x03\x15" else line + c
                        continue
                    line += c
                    if c == b"\n" or c in b"\x03\x15":
                        # Every line, whatever the terminal's modes are: a
                        # shell's line editor turns the echo off too.
                        os.write(self.tty, localize(self.root, line.decode()).encode())
                        line = b""


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        Guest(sys.argv[2], sys.argv[3], sys.argv[4], int(sys.argv[5]), sys.argv[6])
    else:
        try:
            sys.exit(tool(sys.argv[1], sys.argv[2:]))
        except Unsafe as e:
            sys.exit(str(e))
