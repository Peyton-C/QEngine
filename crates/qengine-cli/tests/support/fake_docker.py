"""Stands in for the docker CLI in the build tests.

Implements the calls build_job.sh and cancel_build.sh make, against a state
directory instead of a daemon. A container is a host process started in its own
session, so killing the client that ran it leaves it running, as killing a real
`docker run` client leaves its container running. A small loop-device table
stands in for the kernel's, shared by every build in the test, as the Docker
VM's is.

`docker run ... IMAGE fake-privileged SECONDS` plays the privileged rootfs
container: it attaches a loop device to the build's rootfs, mounts it and
records both in the build's events.jsonl (the directory mounted at
/qengine-build), as mount_rootfs.sh does, waits, then unmounts and releases.
Removed with `rm -f` while mounted, its loop is freed, as autoclear frees a real
one; with FAKE_LOOP_AUTOCLEAR=0 it stays attached, as a loop killed between
losetup and mount does, for cancel_build.sh's own container to detach.

The cleanup container cancel_build.sh runs, labelled org.qengine.cleanup, is
answered from the same table.

Environment:
  FAKE_DOCKER_STATE   the state directory (required)
  FAKE_DOCKER_DOWN    every call fails, as with no daemon
  FAKE_LOOP_AUTOCLEAR 0 to leave a killed container's loop attached
"""

import fcntl
import hashlib
import json
import os
import signal
import subprocess
import sys
import time

STATE = os.environ["FAKE_DOCKER_STATE"]
CONTAINERS = os.path.join(STATE, "containers")
LOOPS = os.path.join(STATE, "loops.json")
os.makedirs(CONTAINERS, exist_ok=True)


class Table:
    """The loop table under an exclusive lock."""

    def __enter__(self):
        self.lock = open(os.path.join(STATE, "loops.lock"), "w")
        fcntl.flock(self.lock, fcntl.LOCK_EX)
        try:
            self.loops = json.load(open(LOOPS))
        except (FileNotFoundError, ValueError):
            self.loops = []
        return self

    def __exit__(self, *exc):
        with open(LOOPS + ".tmp", "w") as f:
            json.dump(self.loops, f)
        os.rename(LOOPS + ".tmp", LOOPS)
        self.lock.close()


def alive(pid):
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    try:
        # A zombie is not running; the client reaps it.
        with open(f"/proc/{pid}/stat") as f:
            return f.read().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        out = subprocess.run(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout
        return bool(out.strip()) and not out.strip().startswith("Z")


def containers():
    out = []
    for name in sorted(os.listdir(CONTAINERS)):
        try:
            c = json.load(open(os.path.join(CONTAINERS, name)))
        except (ValueError, FileNotFoundError):
            continue
        if alive(c["pid"]):
            out.append(c)
        else:
            # --rm: gone once its process is.
            try:
                os.unlink(os.path.join(CONTAINERS, name))
            except FileNotFoundError:
                pass
    return out


def find(ref):
    for c in containers():
        if c["id"].startswith(ref) or c["name"] == ref:
            return c
    return None


def remove(c):
    try:
        os.killpg(c["pid"], signal.SIGKILL)
    except OSError:
        pass
    with Table() as t:
        keep = []
        for l in t.loops:
            if l["owner"] == c["id"] and l["autoclear"]:
                continue
            if l["owner"] == c["id"]:
                l["owner"] = ""
            keep.append(l)
        t.loops = keep
    try:
        os.unlink(os.path.join(CONTAINERS, c["id"]))
    except FileNotFoundError:
        pass


def note(events, kind, **kw):
    with open(events, "a") as f:
        f.write(json.dumps(dict(time="t", kind=kind, **kw)) + "\n")


def privileged(cid, events, seconds, backing):
    """The body of a fake privileged container."""
    with Table() as t:
        used = {l["device"] for l in t.loops}
        n = next(i for i in range(256) if f"/dev/loop{i}" not in used)
        loop = dict(device=f"/dev/loop{n}", inode=str(1000 + n + int(time.time() * 1000) % 100000),
                    majmin="0:44", backing=backing, owner=cid,
                    autoclear=os.environ.get("FAKE_LOOP_AUTOCLEAR", "1") != "0")
        t.loops.append(loop)
    ident = {k: loop[k] for k in ("device", "inode", "majmin", "backing")}
    note(events, "loop", **ident)
    note(events, "mount", target="/mnt/rootfs", device=loop["device"])
    time.sleep(float(seconds))
    note(events, "mount_released", target="/mnt/rootfs", device=loop["device"])
    with Table() as t:
        t.loops = [l for l in t.loops if l["device"] != loop["device"] or l["owner"] != cid]
    note(events, "loop_released", **ident)


def sweep(spec, build):
    """cancel_build.sh's cleanup container: detach what is still this build's
    and not set to autoclear, find unrecorded devices by the build's file name,
    and say it got to the end."""
    with Table() as t:
        wanted = [line.split() for line in spec.splitlines() if len(line.split()) == 4]
        for l in t.loops:
            if l["backing"].endswith(f"/rootfs-{build}.img"):
                wanted.append([l["device"], l["inode"], l["majmin"], l["backing"]])
        done = set()
        for dev, ino, mm, back in wanted:
            if dev in done:
                continue
            done.add(dev)
            match = [l for l in t.loops if l["device"] == dev and l["inode"] == ino and l["majmin"] == mm
                     and l["backing"].rsplit("/", 1)[-1] == back.rsplit("/", 1)[-1]]
            if not match:
                print("free", dev)
            elif match[0]["autoclear"]:
                print("left", dev)
            else:
                t.loops = [l for l in t.loops if l not in match]
                print("detached", dev)
    print("checked")


def run(args):
    opts = dict(name=None, labels={}, cidfile=None, detach=False, env={}, volumes={})
    i = 0
    flags_with_value = {"--platform", "-e", "-v", "--name", "--label", "--cidfile"}
    while i < len(args) and args[i].startswith("-"):
        a = args[i]
        if a in flags_with_value:
            v = args[i + 1]
            i += 2
            if a == "--name":
                opts["name"] = v
            elif a == "--label":
                k, _, val = v.partition("=")
                opts["labels"][k] = val
            elif a == "--cidfile":
                opts["cidfile"] = v
            elif a == "-e":
                k, _, val = v.partition("=")
                opts["env"][k] = val
            elif a == "-v":
                host, _, rest = v.partition(":")
                opts["volumes"][rest.split(":")[0]] = host
        else:
            if a == "-d":
                opts["detach"] = True
            i += 1
    image, cmd = args[i], args[i + 1:]
    cid = hashlib.sha256(f"{opts['name']}{time.time()}{os.getpid()}".encode()).hexdigest()
    if "org.qengine.cleanup" in opts["labels"]:
        sweep(opts["env"].get("LOOPS", ""), opts["env"].get("BUILD", ""))
        return 0
    if cmd and cmd[0] == "fake-privileged":
        events = os.path.join(opts["volumes"]["/qengine-build"], "events.jsonl")
        body = [sys.executable, "-I", os.path.abspath(__file__), "__privileged", cid, events, cmd[1], cmd[2]]
    else:
        body = cmd
    if opts["cidfile"] and os.path.exists(opts["cidfile"]):
        print("docker: Container ID file found", file=sys.stderr)
        return 125
    p = subprocess.Popen(body, start_new_session=True, env={**os.environ, **opts["env"]})
    rec = dict(id=cid, name=opts["name"] or cid[:12], labels=opts["labels"], pid=p.pid, image=image)
    with open(os.path.join(CONTAINERS, cid + ".tmp"), "w") as f:
        json.dump(rec, f)
    os.rename(os.path.join(CONTAINERS, cid + ".tmp"), os.path.join(CONTAINERS, cid))
    if opts["cidfile"]:
        with open(opts["cidfile"], "w") as f:
            f.write(cid)
    if opts["detach"]:
        print(cid)
        return 0
    code = p.wait()
    try:
        os.unlink(os.path.join(CONTAINERS, cid))
    except FileNotFoundError:
        pass
    return code if code >= 0 else 128 - code


def ps(args):
    filters = [args[i + 1] for i, a in enumerate(args[:-1]) if a == "--filter"]
    fmt = next((args[i + 1] for i, a in enumerate(args[:-1]) if a == "--format"), None)
    for c in containers():
        ok = True
        for f in filters:
            k, _, v = f.partition("=")
            if k == "label":
                lk, _, lv = v.partition("=")
                ok &= c["labels"].get(lk) == lv
            elif k == "name":
                ok &= c["name"].startswith(v.lstrip("^"))
        if ok:
            print(c["name"] if fmt == "{{.Names}}" else c["id"][:12])
    return 0


def main(argv):
    if argv and argv[0] == "__privileged":
        privileged(*argv[1:])
        return 0
    if os.environ.get("FAKE_DOCKER_DOWN"):
        print("Cannot connect to the Docker daemon", file=sys.stderr)
        return 1
    cmd, rest = argv[0], argv[1:]
    if cmd == "info":
        print('[["driver-type","io.containerd.snapshotter.v1"]]')
        return 0
    if cmd == "pull":
        return 0
    if cmd == "image" and rest[:1] == ["inspect"]:
        ref = rest[-1]
        print("sha256:" + hashlib.sha256(ref.encode()).hexdigest() if not ref.startswith("sha256:") else ref)
        return 0
    if cmd == "run":
        return run(rest)
    if cmd == "ps":
        return ps(rest)
    if cmd == "inspect":
        c = find(rest[-1])
        if not c:
            print(f"error: no such object: {rest[-1]}", file=sys.stderr)
            return 1
        print(c["id"])
        return 0
    if cmd == "rm":
        for ref in [a for a in rest if not a.startswith("-")]:
            c = find(ref)
            if c:
                remove(c)
        return 0
    print(f"fake docker: unsupported {argv}", file=sys.stderr)
    return 2


sys.exit(main(sys.argv[1:]))
