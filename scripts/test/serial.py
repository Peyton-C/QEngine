#!/usr/bin/env python3
"""Run one shell command on a guest's serial console (QEMU Unix socket).

  serial.py SOCKET ['command' [timeout_s]]

Logs in as root if a login prompt is showing, sends the command wrapped in
markers and prints what came back between them.
"""
import fcntl, os, socket, sys, time, re

path = os.path.realpath(sys.argv[1])
timeout = float(sys.argv[3]) if len(sys.argv) > 3 else 30
owner = open(path + ".lock", "a")
try:
    fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit("serial console busy")
if len(sys.argv) == 2:
    # Keep the same advisory lock across the interactive session. QEMU
    # queues a second connection, which could otherwise run stale input.
    os.set_inheritable(owner.fileno(), True)
    os.execlp("socat", "socat", "STDIO,raw,echo=0,escape=0x1d", "UNIX-CONNECT:" + path)
cmd = sys.argv[2]
s = socket.socket(socket.AF_UNIX)
s.settimeout(0.5)
s.connect(path)

def read(until=None, t=3.0):
    buf = b""; end = time.time() + t
    while time.time() < end:
        try:
            d = s.recv(65536)
            if not d: break
            buf += d
            if until and until in buf: break
        except socket.timeout:
            if until is None and buf: break
    return buf

s.sendall(b"\n"); out = read(t=2)
if b"login:" in out.splitlines()[-1] if out.strip() else False:
    s.sendall(b"root\n"); out = read(t=4)
    if b"assword" in out:
        s.sendall(b"\n"); read(t=3)
    # Engine OS sizes the terminal at login. Its cursor-position query
    # can swallow the first command while it waits for a reply.
    if b"\x1b[6n" in out and b"# " not in out:
        s.sendall(b"\x1b[24;80R")
    s.sendall(b"\n")
    if b"# " not in read(until=b"# ", t=8):
        sys.exit("no serial shell prompt")
tag = "QEM%dK" % int(time.time())
# The tag is split in the command line so the echo of the command itself never matches.
s.sendall(("echo %s''BEGIN; %s; echo %s''END $?\n" % (tag, cmd, tag)).encode())
out = read(until=(tag + "END").encode(), t=timeout) + read(t=0.6)
txt = out.decode("utf-8", "replace").replace("\r", "")
m = re.search(re.escape(tag) + r"BEGIN\n(.*?)" + re.escape(tag) + r"END (\d+)", txt, re.S)
if m:
    sys.stdout.write(m.group(1)); sys.exit(int(m.group(2)))
sys.stdout.write(txt); sys.exit(124)
