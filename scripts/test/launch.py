#!/usr/bin/env -S uv run --script
"""Check launch policy without firmware, a running guest or host acceleration."""
import fcntl
import json
import os
from pathlib import Path
import platform
import subprocess
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[2]
CLI = Path(os.environ.get("QENGINE_CLI", ROOT / "build/cli/qengine")).resolve()


def failed_start(root, qemu, instance, env):
    # A real child holds the inherited lock, accepts QMP and ignores TERM.
    # On retry the same fixture completes the UUID and status handshake.
    qemu.write_text("""#!/usr/bin/env python3
import json, os, signal, socket, sys, time
from pathlib import Path
if "-qmp" not in sys.argv:
    print("virtio-sound-pci")
    sys.exit()
endpoint = sys.argv[sys.argv.index("-qmp") + 1].split(",")[0][5:]
uuid = sys.argv[sys.argv.index("-uuid") + 1]
Path("pid").write_text(str(os.getpid()))
sock = socket.socket(socket.AF_UNIX)
sock.bind(endpoint)
sock.listen()
if os.environ.get("STALL"):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    client, _ = sock.accept()
    time.sleep(30)
    sys.exit()
Path(endpoint).with_name("console.log").touch()
while True:
    client, _ = sock.accept()
    with client, client.makefile("r") as incoming:
        client.sendall(b'{"QMP":{}}\\n')
        for line in incoming:
            cmd = json.loads(line)["execute"]
            data = {"query-uuid": {"UUID":uuid}, "query-status":{"running":True,"status":"running"}}
            client.sendall((json.dumps({"return":data.get(cmd,{})})+"\\n").encode())
            if cmd == "quit":
                os.unlink(endpoint)
                sys.exit()
""")
    env = dict(env, MIDI_PORT="")
    start = [CLI, "--json", "start", "test", "--accel", "tcg"]
    with subprocess.Popen(["sleep", "30"]) as other:
        try:
            result = subprocess.run(start, env=env | {"STALL": "1"}, timeout=9, capture_output=True)
            assert result.returncode and json.loads(result.stdout)["error"] == "qmp_timeout", result
            pid = int((root / "pid").read_text())
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                pass
            else:
                raise AssertionError("unresponsive QEMU survived startup")
            with (instance / ".run.lock").open() as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            run = json.loads(subprocess.check_output(start, env=env, timeout=10))
            subprocess.run([CLI, "--json", "stop", run["id"]], env=env, check=True, timeout=15)
            assert other.poll() is None
        finally:
            if other.poll() is None:
                other.terminate()


def deploy_preflight(root):
    # Simulate a successful cross-host transfer of sources but a native CLI
    # whose dynamic loader fails. No disk should have reached rsync yet.
    scripts = root / "scripts/test"
    scripts.mkdir(parents=True)
    for name in ("common.sh", "deploy.sh", "instance_env.py"):
        (scripts / name).write_bytes((ROOT / "scripts/test" / name).read_bytes())
    (root / "build/instances/test/instance.env").write_text(
        "KERNEL_IMG=kernel\nINITRD_IMG=initrd\nSSH_PORT=2222\nVNC_DISPLAY=1\n")
    (root / "usb.img").write_bytes(b"tones")
    for name, body in {
        "ssh": 'shift; exec "$@"',
        "rsync": 'echo "$@" >> transfers',
        "cmake": 'mkdir -p build/cli; echo "#!/bin/sh" > build/cli/qengine; '
                 'echo "exit 78" >> build/cli/qengine; chmod +x build/cli/qengine',
        "qemu-system-aarch64": "exit 1",
    }.items():
        (root / name).write_text("#!/bin/sh\n" + body + "\n")
        (root / name).chmod(0o700)
    env = dict(PATH=f"{root}:{os.environ['PATH']}", QENGINE_REMOTE="stage",
               QENGINE_TEST_DIR=str(root), QENGINE_TEST_KEY=str(root / "usb.img"))
    command = ["bash", scripts / "deploy.sh", "fixture", "test"]
    lock = root / "build/instances/test/.run.lock"
    with lock.open("a") as busy:
        fcntl.flock(busy, fcntl.LOCK_EX | fcntl.LOCK_NB)
        result = subprocess.run(command, cwd=root, env=env, timeout=10, capture_output=True)
        assert result.returncode and b"Source instance is running" in result.stderr
        assert not (root / "transfers").exists()
    # check() left an interrupted build. Do not copy it to a fresh host.
    result = subprocess.run(command, cwd=root, env=env, timeout=10, capture_output=True)
    assert result.returncode and b"Incomplete source instance" in result.stderr
    assert not (root / "transfers").exists()
    (root / "build/instances/test/.build").unlink()
    result = subprocess.run(command, cwd=root, env=env, timeout=10)
    assert result.returncode == 78, result
    transfers = (root / "transfers").read_text().splitlines()
    assert len(transfers) == 1 and "CMakeLists.txt" in transfers[0], transfers

    # Reach the disk transfer, contend from a separate open and fail rsync.
    (root / "cmake").write_text((root / "cmake").read_text().replace("exit 78", "exit 0"))
    (root / "rsync").write_text("""#!/usr/bin/env python3
import fcntl, sys
if any(arg.startswith("--rsync-path=") for arg in sys.argv):
    with open("build/instances/test/.run.lock", "a") as contender:
        try:
            fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit(79)
        sys.exit("source unlocked during transfer")
""")
    result = subprocess.run(command, cwd=root, env=env, timeout=10)
    assert result.returncode == 79, result
    with lock.open("a") as retry:
        fcntl.flock(retry, fcntl.LOCK_EX | fcntl.LOCK_NB)


def check(root):
    instance = root / "build/instances/test"
    instance.mkdir(parents=True)
    image = instance / "test disk,1.img"
    subprocess.run(["mke2fs", "-q", "-F", "-t", "ext4", image, "8M"], check=True)
    data = instance / "data.img"
    data.write_bytes(b"disk")
    qemu = root / "qemu-system-aarch64"
    qemu.write_text("""#!/bin/sh
case "$*" in
  '-device help') echo "virtio-sound-pci $TEST_GPU" ;;
  '-display help') echo "sdl egl-headless" ;;
  '-machine virt -netdev help') echo user ;;
  *check=on) exit 0 ;;
  *) exit 1 ;;
esac
""")
    qemu.chmod(0o700)
    env = dict(PATH=os.environ["PATH"], QENGINE_ROOT=str(root), QEMU_BIN=str(qemu),
               MEM="2048", SMP="8", MIDI_PORT="6100")

    def run(*args, error=None, **overrides):
        result = subprocess.run([CLI, "--json", *args, "--dry-run"], env=env | overrides,
                                capture_output=True, text=True, timeout=10)
        doc = json.loads(result.stdout)
        if error:
            assert result.returncode and error in doc["error"], doc
        else:
            assert not result.returncode, doc
        return doc

    config = instance / "instance.env"
    base = f"ROOTFS_IMG='{image}'\nDATA_IMG={data}\nDISPLAY_MODE=egl-vnc\nSMP=3\nMEM=512\n"
    config.write_text(base + "ARCH=armhf\nENGINE_VNC_PORT=6001\nVNC_DISPLAY=2\n")
    named = ("run", "--name", "test")
    legacy = run(*named, "--accel", "tcg")
    args, settings = legacy["arguments"], legacy["settings"]
    assert settings["legacy"] == 6001 and settings["vnc"] == 5902 and "midi" not in settings
    assert settings["display"] == "vnc" and any(":6001-:5900" in a for a in args)
    assert args[args.index("-smp") + 1] == "3" and args[args.index("-m") + 1] == "2048"
    assert any("test disk,,1.img" in a for a in args)
    assert "host,aarch64=off" in run(*named, "--accel", "kvm")["arguments"]
    config.write_text(base + "ARCH=arm64\nPRODUCT_CODE=JP22\nGPU_MAX_OUTPUTS=3\nexport MEM=3072\n")
    gl = dict(TEST_GPU="virtio-gpu-gl-pci", ACCEL="tcg")
    for mode, expected in (("vnc", "egl-vnc"), ("sdl", "sdl-gl"), ("cocoa", "egl-vnc")):
        doc = run(*named, "--display", mode, "--gl", **gl)
        assert doc["settings"]["display"] == expected
        assert any(a.startswith("virtio-gpu-gl-pci,") for a in doc["arguments"])
    assert run(*named, "--no-gl", **gl)["settings"]["display"] == "vnc"
    for accel in ("kvm", "hvf"):
        args = run(*named, "--accel", accel)["arguments"]
        assert args[args.index("-cpu") + 1] == "host" and args[args.index("-accel") + 1] == accel
        assert args[args.index("-m") + 1] == "3072"
        assert sum(a.startswith("usb-tablet,") for a in args) == 3
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        args = run(*named, "--accel", "rootstock", ROOTSTOCK_MONITOR=str(data))["arguments"]
        gpu = json.loads(args[args.index("-device") + 1])
        assert gpu["max_outputs"] == len(gpu["outputs"]) == 3
        missing = str(root / "missing-monitor")
        run(*named, "--accel", "rootstock", ROOTSTOCK_MONITOR=missing, error="missing Rootstock")
        assert run(*named, ROOTSTOCK_MONITOR=missing)["settings"]["accelerator"] == "tcg"
    raw = run("run-raw", "--display", "none", ROOTFS_IMG=str(image), QEMU_NET="off")
    assert "-nic" in raw["arguments"] and "ssh" not in raw["settings"]
    run(*named, SSH_PORT="65536", error="invalid SSH_PORT")
    with (instance / ".run.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        run(*named, error="cannot lock")
    failed_start(root, qemu, instance, env)
    (instance / ".build").touch()
    run(*named, error="incomplete instance")


if __name__ == "__main__":
    with TemporaryDirectory(dir=ROOT / "build") as tmp:
        check(Path(tmp))
        deploy_preflight(Path(tmp))
    print("Launch checks passed")
