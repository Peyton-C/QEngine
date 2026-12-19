"""Stands in for a booted QEMU in the CLI's session tests.

fake-qemu execs this for a launch, so it keeps QEMU's PID. It parses the options
a session passes, binds what QEMU would bind (the QMP and serial sockets, every
hostfwd listener and the VNC port) and serves QMP until told to quit, powered
down or signalled. Environment:

  FAKE_QEMU_ARGV      file to write argv to, NUL-separated
  FAKE_QEMU_ENV       file to write TMPDIR and the lock state to
  FAKE_QEMU_ACCEL     what query-accelerators reports (default tcg), or "none"
                      for a QEMU before 10.1, which lacks the command
  FAKE_QEMU_QMP_DELAY seconds before the QMP socket appears
  FAKE_QEMU_POWERDOWN "ignore" to ignore system_powerdown, as a guest that
                      never handles the button would
  FAKE_QEMU_FAIL      exit 1 at once, as QEMU does on a bad option
"""

import json
import os
import signal
import socket
import sys
import threading
import time

argv = sys.argv[1:]


def option(name):
    return [argv[i + 1] for i, a in enumerate(argv[:-1]) if a == name]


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

held = []


def listen_tcp(addr, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind((addr or "0.0.0.0", port))
    except OSError as e:
        print(f"qemu-system-aarch64: Could not set up host forwarding rule: {e}", file=sys.stderr)
        sys.exit(1)
    s.listen(4)
    held.append(s)


for netdev in option("-netdev"):
    for part in netdev.split(","):
        if part.startswith("hostfwd="):
            proto, rest = part[len("hostfwd="):].split(":", 1)
            host, _ = rest.split("-", 1)
            addr, port = host.rsplit(":", 1)
            if proto == "tcp":
                listen_tcp(addr, int(port))
            else:
                u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                u.bind((addr or "0.0.0.0", int(port)))
                held.append(u)
for vnc in option("-vnc"):
    addr, display = vnc.rsplit(":", 1)
    listen_tcp(addr, 5900 + int(display))

serial_log = None
for chardev in option("-chardev"):
    f = fields(chardev)
    u = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    u.bind(f["path"])
    u.listen(1)
    held.append(u)
    if f.get("logfile"):
        serial_log = f["logfile"]
        with open(serial_log, "a") as log:
            log.write("fake console: login:\n")

stop = threading.Event()
exit_code = [0]


def finish(code, delay=0.0):
    def later():
        time.sleep(delay)
        exit_code[0] = code
        stop.set()
    threading.Thread(target=later, daemon=True).start()


def serve(conn):
    rf = conn.makefile("r")
    def send(obj):
        conn.sendall((json.dumps(obj) + "\r\n").encode())
    send({"QMP": {"version": {"qemu": {"major": 10, "minor": 1, "micro": 0}, "package": "fake"}, "capabilities": []}})
    for line in rf:
        try:
            cmd = json.loads(line)
        except ValueError:
            send({"error": {"class": "GenericError", "desc": "bad JSON"}})
            continue
        name = cmd.get("execute")
        if name == "qmp_capabilities":
            send({"return": {}})
        elif name == "query-status":
            send({"return": {"status": "running", "running": True}})
        elif name == "query-accelerators" and os.environ.get("FAKE_QEMU_ACCEL") != "none":
            send({"return": {"enabled": os.environ.get("FAKE_QEMU_ACCEL", "tcg"), "present": ["tcg", "hvf", "kvm"]}})
        elif name == "system_powerdown":
            send({"return": {}})
            if os.environ.get("FAKE_QEMU_POWERDOWN") != "ignore":
                send({"event": "POWERDOWN", "timestamp": {"seconds": int(time.time()), "microseconds": 0}})
                finish(0, 0.3)
        elif name == "quit":
            send({"return": {}})
            finish(0)
        else:
            send({"error": {"class": "CommandNotFound", "desc": f"The command {name} has not been found"}})
    conn.close()


def qmp_server(path):
    time.sleep(float(os.environ.get("FAKE_QEMU_QMP_DELAY", "0")))
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.bind(path)
    s.listen(4)
    held.append(s)
    while True:
        conn, _ = s.accept()
        threading.Thread(target=serve, args=(conn,), daemon=True).start()


for qmp in option("-qmp"):
    path = qmp[len("unix:"):].split(",")[0]
    threading.Thread(target=qmp_server, args=(path,), daemon=True).start()

signal.signal(signal.SIGTERM, lambda *_: os._exit(143))
stop.wait()
os._exit(exit_code[0])
