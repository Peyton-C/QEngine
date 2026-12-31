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


def check(out, seconds, *hz):
    # Require fresh samples for this phase, even if the backend stalls
    # with a valid earlier segment still at the end of the capture.
    wav = out / "capture.wav"
    start = wav.stat().st_size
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
    play(screen, 1)
    capture(screen, out / "playing.png")
    check(out, 60, 440, 1000)


def boot(args):
    run = cli("start", args.name, "--accel", "rootstock", "--record",
              *(["--write"] if args.prepare else []))
    session = run["id"]
    print(run["directory"], flush=True)
    try:
        if (run["accelerator"], run["display"], run["product"]) != ("rootstock", "vnc", "JP24") or "midi" not in run:
            raise RuntimeError(run)
        cli("wait", session, "login", 90000)
        cli("sshd", session)
        cli("wait", session, "guest", 10000)
        fixture = Path(os.environ.get("QENGINE_TEST_DIR", ROOT / "build/test")) / "usb.img"
        cli("put", session, fixture, "/data/test.img")
        cli("exec", session, "losetup -Pf /data/test.img")
        sleep(5)
        scenario(session, Path(run["directory"]), args.prepare)
    finally:
        cli("stop", session)


def interrupt(*_):
    raise InterruptedError("playback interrupted")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("name")
    parser.add_argument("--prepare", action="store_true", help="write first-run settings to fresh disks")
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, interrupt)
    signal.signal(signal.SIGALRM, interrupt)
    signal.alarm(480)
    boot(args)
    print("Prepared" if args.prepare else "Playback passed")
