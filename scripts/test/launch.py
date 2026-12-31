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
    (instance / ".build").touch()
    run(*named, error="incomplete instance")


if __name__ == "__main__":
    with TemporaryDirectory(dir=ROOT / "build") as tmp:
        check(Path(tmp))
    print("Launch checks passed")
