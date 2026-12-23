"""The screen and the input of fake_qmp.py's guest, for the input tests.

Off unless FAKE_INPUT names a directory. The test and this share it:

  log          one JSON object a line for everything that arrived: `how` (qmp
               or rfb), `t` in ms, `events` as QMP gave them or `x`, `y`,
               `down` from an RFB client; RFB connections as `open` and
               `close`, frames as `frame`
  screen.json  width, height, `boxes` as [x, y, w, h, [r, g, b]] over grey,
               `touched`, boxes that appear once a press was released, `blink`,
               one box that is there every other `blink_ms`, `hang` for an
               RFB server that stops answering, `late`, seconds a frame
               takes once a press was released, `slow_ssh`, seconds a
               panel's script is there before anybody hears of it, and `no_ssh`
               for one whose connection fails
  fail.json    `on` press, move or release, `how` error, silent, pause or slow
               (2.5 s), `skip` how many go well first and `times` how many do
               not. `silent` runs the command and never answers it.

Unlike the rest of the stand-in, qmp.sock then serves one client after the
other, as QEMU does.
"""

import json
import os
import re
import select
import subprocess
import threading
import time

DIR = os.environ.get("FAKE_INPUT")
lock = threading.Lock()
BOOTED = time.time() - 100
released = [False]
down = [False]


def log(**what):
    what["t"] = time.time() * 1000
    with lock, open(os.path.join(DIR, "log"), "a") as f:
        f.write(json.dumps(what) + "\n")


def read(name):
    try:
        with open(os.path.join(DIR, name)) as f:
            return json.load(f)
    except (OSError, ValueError):
        return {}


def touch(is_down):
    if down[0] and not is_down:
        released[0] = True
    down[0] = is_down


def failing(kind):
    f = read("fail.json")
    if f.get("on") != kind:
        return None
    if f.get("skip", 0) > 0:
        f["skip"] -= 1
        how = None
    elif f.get("times", 1) > 0:
        f["times"] = f.get("times", 1) - 1
        how = f["how"]
    else:
        return None
    path = os.path.join(DIR, "fail.json")
    with open(path + ".new", "w") as out:
        json.dump(f, out)
    os.replace(path + ".new", path)
    return how


def send_event(args, running, pause):
    """input-send-event's answer, None for none."""
    error = {"error": {"class": "GenericError", "desc": "VM not running"}}
    buttons = [e["data"]["down"] for e in args["events"] if e["type"] == "btn"]
    kind = "move" if not buttons else "press" if buttons[0] else "release"
    how = failing(kind)
    if how == "pause":
        pause()
        running = False
    if how == "error" or not running:
        log(how="qmp", refused=kind)
        return error
    if how == "slow":
        time.sleep(2.5)
    log(how="qmp", **args)
    if buttons:
        touch(buttons[0])
    return None if how == "silent" else {"return": {}}


def frame():
    """(width, height, rgb) of the screen now."""
    s = read("screen.json")
    w, h = s.get("width", 320), s.get("height", 200)
    boxes = list(s.get("boxes", []))
    if released[0]:
        time.sleep(s.get("late", 0))
        boxes += s.get("touched", [])
    if "blink" in s and int(time.time() * 1000 / s.get("blink_ms", 200)) % 2:
        boxes.append(s["blink"])
    rows = [bytearray(bytes(s.get("back", [0x40, 0x40, 0x40])) * w) for _ in range(h)]
    for x, y, bw, bh, rgb in boxes:
        for row in rows[y:y + bh]:
            row[x * 3:(x + bw) * 3] = bytes(rgb) * bw
    return w, h, b"".join(map(bytes, rows))


def ppm():
    w, h, rgb = frame()
    log(how="qmp", frame=True)
    return b"P6\n%d %d\n255\n" % (w, h) + rgb


def surface(cmd, rf, conn):
    """A script for a panel's shim, run here with /run in DIR, or None. What it
    says goes out at once, and what the other side says goes in. False for one
    whose connection fails first."""
    if not DIR or "qengine-surface" not in cmd:
        return None
    if "ready=1" in cmd and read("screen.json").get("no_ssh"):
        return False
    c = re.sub(r"(?<![\w.])/run/", DIR + "/run/", cmd).replace("/proc/uptime", DIR + "/uptime")
    # What names anything else of a guest's is not run on the host.
    for path in re.findall(r"(?<![\w./}])/[\w.][^\s'\";)]*", c):
        if path != "/dev/null" and not path.startswith(DIR + "/"):
            log(how="shim", outside=path)
            return "", "a path outside the test's directory: " + path, 126

    def tell_time():
        with open(DIR + "/uptime.new", "w") as f:
            f.write("%.2f 1.00\n" % (time.time() - BOOTED))
        os.replace(DIR + "/uptime.new", DIR + "/uptime")
    tell_time()
    p = subprocess.Popen(["/bin/sh", "-c", c], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                         stderr=subprocess.DEVNULL)

    def pass_on():
        try:
            while True:
                d = rf.read1(4096)
                if not d:
                    break
                p.stdin.write(d)
                p.stdin.flush()
            p.stdin.close()
        except OSError:
            pass
    def keep_time():
        while p.poll() is None:
            with lock:
                tell_time()
            time.sleep(0.1)
    threading.Thread(target=pass_on, daemon=True).start()
    threading.Thread(target=keep_time, daemon=True).start()
    for line in p.stdout:
        if line == b"ready=1\n":
            # The time a page that opens by itself has to do so.
            time.sleep(read("screen.json").get("slow_ssh", 0))
        conn.sendall((json.dumps({"out": line.decode()}) + "\n").encode())
    return "", "", p.wait(60)


def bgrx(rgb):
    out = bytearray(len(rgb) // 3 * 4)
    out[0::4], out[1::4], out[2::4] = rgb[2::3], rgb[1::3], rgb[0::3]
    return bytes(out)


def serve_rfb(conn):
    """RFB 3.8 as vnctouchbridge in front of Legacy Engine: increments are
    answered when something changed, and a closed connection lets go."""
    log(how="rfb", open=True)
    held = False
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
        conn.sendall(bytes(4))
        recv(1)
        pf = bytes([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
        w, h, _ = frame()
        conn.sendall(w.to_bytes(2, "big") + h.to_bytes(2, "big") + pf + bytes(4))
        wanted, last = False, None
        while True:
            hang = read("screen.json").get("hang")
            if wanted and not hang:
                now = frame()
                if now != last:
                    last, wanted = now, False
                    conn.sendall(bytes([0, 0, 0, 1, 0, 0, 0, 0]) + now[0].to_bytes(2, "big")
                                 + now[1].to_bytes(2, "big") + bytes(4) + bgrx(now[2]))
            if not select.select([conn], [], [], 0.02)[0]:
                continue
            t = recv(1)[0]
            if t == 0:
                recv(19)
            elif t == 2:
                recv(4 * int.from_bytes(recv(3)[1:3], "big"))
            elif t == 3:
                if not recv(9)[0]:
                    last = None
                    log(how="rfb", frame=True)
                wanted = True
            elif t == 5:
                b = recv(5)
                held = bool(b[0])
                log(how="rfb", down=held, x=int.from_bytes(b[1:3], "big"), y=int.from_bytes(b[3:5], "big"))
                touch(held)
            else:
                return
    except OSError:
        pass
    finally:
        if held:
            touch(False)
        log(how="rfb", close=True, let_go=held)
        conn.close()
