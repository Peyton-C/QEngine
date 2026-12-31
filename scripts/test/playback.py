#!/usr/bin/env -S uv run --script
# /// script
# dependencies = ["pillow", "numpy"]
# ///
"""Prime 4 G2, Engine 5.4.0, 1280x800. Prepare once, then run disposable checks."""
import argparse
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
from time import monotonic, sleep

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]
TEST = ROOT / "scripts/test"


def cli(*args):
    command = [os.environ.get("QENGINE_CLI", ROOT / "build/cli/qengine"), "--json", *map(str, args)]
    result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, timeout=100)
    reply = json.loads(result.stdout)
    if result.returncode:
        raise RuntimeError(reply)
    return reply


def capture(screen, path):
    cli("capture", screen, path.with_suffix(".ppm"))
    with Image.open(path.with_suffix(".ppm")) as frame:
        frame.save(path)
        return frame.convert("RGB")


def tap(screen, x, y, delay=1.5):
    cli("tap", screen, x, y)
    sleep(delay)


def select_row(driver, screen):
    subprocess.run([driver, "--selection", screen], cwd=ROOT, check=True, timeout=40)


def ready(screen, out, prepare):
    # Check the tick inside the Wi-Fi checkbox on first boot. Later,
    # watch the selection move from the first row to the second.
    deadline = monotonic() + 160
    while monotonic() < deadline:
        frame = capture(screen, out / "screen.png")
        if frame.size == (1280, 800):
            if prepare:
                if frame.getpixel((98, 730))[0] > 200:
                    tap(screen, 100, 722)
                    frame = capture(screen, out / "checked.png")
                    if frame.getpixel((98, 730))[0] < 150:
                        return
            elif frame.getpixel((900, 106))[0] > 35 and frame.getpixel((900, 160))[0] < 20:
                if driver := os.environ.get("QENGINE_PANEL_CHECK"):
                    select_row(driver, screen)
                else:
                    tap(screen, 800, 160)
                frame = capture(screen, out / "selected.png")
                if (frame.getpixel((900, 160))[0] > 35 and
                        frame.getpixel((900, 106))[0] < 20):
                    return
        sleep(2)
    raise TimeoutError("no touch response")


def load(screen, y, deck_x):
    tap(screen, 800, y, 0.15)
    tap(screen, 800, y, 2)
    tap(screen, deck_x, 525, 4)


def play(screen, deck, playing=True):
    if driver := os.environ.get("QENGINE_PANEL_CHECK"):
        subprocess.run([driver, "--play", screen, f"deck{deck}.play", "play" if playing else "pause"],
                       cwd=ROOT, check=True, timeout=30)
        return
    result = cli("press", screen, f"deck{deck}.play", 120)
    print(result, flush=True)
    if playing and not result["play_lamp"]:
        raise RuntimeError("Play lamp did not settle")


def guest(screen, command):
    result = cli("exec", screen, command)
    if result["exit"]:
        raise RuntimeError(result)
    return result["stdout"].strip()


def diagnostics(screen, out, display):
    # Only touch the disposable guest. Ask Engine's own Qt context for the
    # renderer, since QEMU accepting egl-headless does not prove acceleration.
    guest(screen, """set -e
mkdir -p /run/systemd/system/engine.service.d
printf '[Service]\nEnvironment=QSG_INFO=1\n' >/run/systemd/system/engine.service.d/99-renderer.conf
systemctl daemon-reload
systemctl stop --no-block engine
sleep 3
if [ "$(systemctl is-active engine)" = deactivating ]; then systemctl kill -s SIGKILL engine || true; fi
systemctl start engine""")
    deadline = monotonic() + 60
    while monotonic() < deadline:
        renderer = guest(screen, "journalctl -b -u engine | grep 'OpenGL VENDOR:.*RENDERER:' | tail -n 1")
        if renderer:
            break
        sleep(2)
    (out / "renderer.log").write_text(renderer + "\n")
    print(renderer or "Renderer unavailable", flush=True)
    if display == "egl-vnc" and ("virgl" not in renderer.lower() or
                                 any(sw in renderer.lower() for sw in ("llvmpipe", "softpipe"))):
        raise RuntimeError("virgl not confirmed")
    # Count the single-head guest's atomic commits, not network rectangles.
    # The kernel may omit tracing support. Never substitute host frame rates.
    guest(screen, """mount -t tracefs tracefs /sys/kernel/tracing 2>/dev/null || :
cd /sys/kernel/tracing || exit 0
echo 'p:qengine_flip drm_mode_atomic_ioctl' >>kprobe_events &&
echo 1 >events/kprobes/qengine_flip/enable || :""")


def mix(screen, out):
    driver = os.environ.get("QENGINE_PANEL_CHECK")
    panel = None
    try:
        if driver:
            panel = subprocess.Popen([driver, "--play", screen, "deck1.play", "mix"], cwd=ROOT)
            deadline = monotonic() + 30
            while not (out / "mix.ready").exists():
                if panel.poll() is not None or monotonic() > deadline:
                    raise RuntimeError("desktop failed to start mix")
                sleep(.1)
        else:
            play(screen, 1)
        counter = "awk '/qengine_flip/ {print $2}' /sys/kernel/tracing/kprobe_profile || :"
        before = guest(screen, counter)
        start = monotonic()
        check(out, 60, 440, 1000, panel=panel)
        after = guest(screen, counter)
        elapsed = monotonic() - start
        count = int(after) - int(before) if before and after else 0
        frames = {"guest_atomic_commits": count or None, "seconds": elapsed}
        (out / "guest.json").write_text(json.dumps(frames) + "\n")
        print(frames, flush=True)
        if panel:
            (out / "mix.done").touch()
            if panel.wait(timeout=10):
                raise RuntimeError("desktop lost input or stopped rendering")
    finally:
        if panel and panel.poll() is None:
            panel.kill()
            panel.wait()
    capture(screen, out / "playing.png")


def check(out, seconds, *hz, panel=None):
    # Require fresh samples for this phase, even if the backend stalls
    # with a valid earlier segment still at the end of the capture.
    wav = out / "capture.wav"
    start = wav.stat().st_size
    if panel:
        try:
            panel.wait(timeout=seconds + 2)
        except subprocess.TimeoutExpired:
            pass
        else:
            raise RuntimeError("desktop exited during mix")
    else:
        sleep(seconds + 2)
    if wav.stat().st_size - start < seconds * 44100 * 4:
        raise RuntimeError(f"short capture for {hz}")
    with (out / "audio.log").open("a") as log:
        subprocess.run([sys.executable, TEST / "wavcheck.py", wav, "--last", str(seconds),
                        "--expect", *map(str, hz)], stdout=log, stderr=subprocess.STDOUT,
                       check=True, timeout=30)


def scenario(screen, out, prepare):
    ready(screen, out, prepare)
    if prepare:
        tap(screen, 1130, 68, 4)  # Wi-Fi
        tap(screen, 1130, 68, 4)  # Profiles
        tap(screen, 640, 766, 4)  # Stems
        for _ in range(3):
            tap(screen, 640, 470)
        tap(screen, 40, 145)
        tap(screen, 250, 260, 4)
        tap(screen, 40, 560)
        ready(screen, out, False)
        cli("exec", screen, "systemctl stop engine && sync")
        return

    load(screen, 106, 486)
    tap(screen, 40, 40, 3)
    load(screen, 160, 794)
    sleep(12)  # Let Engine finish analysing both files before measuring.
    capture(screen, out / "loaded.png")
    play(screen, 1)
    check(out, 5, 1000)
    play(screen, 1, playing=False)
    play(screen, 2)
    check(out, 5, 440)
    mix(screen, out)


def latency(screen, out):
    ready(screen, out, False)
    samples = []
    for trial in range(16):
        # Reset to the first row. Five seconds exceeds JP24's two-second
        # autosuspend delay. Inspect the device without waking it.
        idle = trial % 2 == 0
        tap(screen, 800, 106, 5 if idle else .06)
        devices = guest(screen, """for d in /sys/bus/usb/devices/*; do
    [ -r "$d/product" ] || continue
    echo "$(cat "$d/product") $(cat "$d/idVendor"):$(cat "$d/idProduct") $(cat "$d/power/control") $(cat "$d/power/runtime_status")"
done""")
        if "QEMU USB Tablet 0627:0001 on active" not in devices.splitlines():
            raise RuntimeError(f"Expected an awake QEMU USB Tablet, found {devices}")
        select_row(os.environ["QENGINE_PANEL_CHECK"], screen)
        sample = json.loads((out / "selection.json").read_text())
        samples.append(dict(sample, trial=trial, idle=idle, devices=devices, run=screen))
        (out / "selections.json").write_text(json.dumps(samples, indent=2) + "\n")


def boot(args):
    run = cli("start", args.name, "--accel", "rootstock", "--display", args.display, "--record",
              *(["--write"] if args.prepare else []))
    session = run["id"]
    print(run["directory"], flush=True)
    try:
        if (run["accelerator"], run["display"], run["product"]) != ("rootstock", args.display, "JP24") or "midi" not in run:
            raise RuntimeError(run)
        cli("wait", session, "login", 90000)
        cli("sshd", session)
        cli("wait", session, "guest", 10000)
        if not args.prepare:
            diagnostics(session, Path(run["directory"]), args.display)
        fixture = Path(os.environ.get("QENGINE_TEST_DIR", ROOT / "build/test")) / "usb.img"
        cli("put", session, fixture, "/data/test.img")
        cli("exec", session, "losetup -Pf /data/test.img")
        sleep(5)
        if args.latency:
            latency(session, Path(run["directory"]))
        else:
            scenario(session, Path(run["directory"]), args.prepare)
    finally:
        cli("stop", session)


def interrupt(*_):
    raise InterruptedError("playback interrupted")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("name")
    parser.add_argument("--display", choices=["vnc", "egl-vnc"], default="vnc")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--latency", action="store_true", help="sample idle and warm tablet selections")
    mode.add_argument("--prepare", action="store_true", help="write first-run settings to fresh disks")
    args = parser.parse_args()
    if args.latency and not os.environ.get("QENGINE_PANEL_CHECK"):
        parser.error("--latency requires QENGINE_PANEL_CHECK")
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGALRM, interrupt)
    signal.alarm(480)
    boot(args)
    print("Tablet check passed" if args.latency else "Prepared" if args.prepare else "Playback passed")
