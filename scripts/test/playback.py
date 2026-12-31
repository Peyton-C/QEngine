#!/usr/bin/env -S uv run --script
# /// script
# dependencies = ["vncdotool", "mido", "numpy"]
# ///
"""Prime 4 G2, Engine 5.4.0, 1280x800. Prepare once, then run disposable checks."""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
from time import monotonic, sleep

import mido
from vncdotool import api

ROOT = Path(__file__).resolve().parents[2]
TEST = ROOT / "scripts/test"


def run(*args, **kwargs):
    return subprocess.run(args, cwd=ROOT, check=True, timeout=90, **kwargs)


def qmp(runtime, command):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(5)
        sock.connect(str(runtime / "qmp"))
        with sock.makefile() as stream:
            if "QMP" not in json.loads(stream.readline()):
                raise RuntimeError("missing QMP greeting")
            for op in ("qmp_capabilities", command):
                sock.sendall(json.dumps({"execute": op}).encode() + b"\n")
                while "event" in (reply := json.loads(stream.readline())):
                    pass
                if "return" not in reply:
                    raise RuntimeError(reply)
            return reply["return"]


def tap(screen, x, y, delay=1.5):
    screen.mouseMove(x, y)
    screen.mouseDown(1)
    sleep(0.18)
    screen.mouseUp(1)
    sleep(delay)


def ready(screen, out, prepare):
    # Check the tick inside the Wi-Fi checkbox on first boot. Later,
    # watch the selection move from the first row to the second.
    deadline = monotonic() + 160
    while monotonic() < deadline:
        screen.captureScreen(str(out / "screen.png"))
        frame = screen.screen
        if frame.size == (1280, 800):
            if prepare:
                if frame.getpixel((98, 730))[0] > 200:
                    tap(screen, 100, 722)
                    screen.captureScreen(str(out / "checked.png"))
                    if screen.screen.getpixel((98, 730))[0] < 150:
                        return
            elif frame.getpixel((900, 106))[0] > 35 and frame.getpixel((900, 160))[0] < 20:
                tap(screen, 800, 160)
                screen.captureScreen(str(out / "selected.png"))
                if (screen.screen.getpixel((900, 160))[0] > 35 and
                        screen.screen.getpixel((900, 106))[0] < 20):
                    return
        sleep(2)
    raise TimeoutError("no touch response")


def load(screen, y, deck_x):
    tap(screen, 800, y, 0.15)
    tap(screen, 800, y, 2)
    tap(screen, deck_x, 525, 4)


def lamps(midi, parser, channel, seconds):
    # JP24 5.4.0 sends a zero RGB reset before the new colour. While
    # paused it blinks, so a single bright update cannot prove playback.
    end = monotonic() + seconds
    while monotonic() < end:
        try:
            data = midi.recv(8192)
        except socket.timeout:
            continue
        if not data:
            raise ConnectionError("MIDI closed")
        parser.feed(data)
        for msg in parser:
            if (msg.type == "sysex" and len(msg.data) == 13 and
                    msg.data[:10] == (0, 2, 11, 127, 20, 3, 0, 5, channel, 1) and
                    any(msg.data[10:])):
                yield msg.data[10:]


def play(midi, channel, playing=True):
    parser = mido.Parser()
    list(lamps(midi, parser, channel, 0.25))
    midi.sendall(bytes([0x90 | channel, 1, 127]))
    sleep(0.12)
    midi.sendall(bytes([0x80 | channel, 1, 0]))
    events = list(lamps(midi, parser, channel, 1))
    settled = list(lamps(midi, parser, channel, 1))
    print(f"Channel {channel} {'Play' if playing else 'Pause'}: {events + settled}", flush=True)
    bright = (0, 17, 127)
    if playing and (not events or events[-1] != bright or any(rgb != bright for rgb in settled)):
        raise RuntimeError(f"Play lamp on channel {channel} did not settle")


def check(out, seconds, *hz):
    # Require fresh samples for this phase, even if the backend stalls
    # with a valid earlier segment still at the end of the capture.
    wav = out / "capture.wav"
    start = wav.stat().st_size
    sleep(seconds + 2)
    if wav.stat().st_size - start < seconds * 44100 * 4:
        raise RuntimeError(f"short capture for {hz}")
    with (out / "audio.log").open("a") as log:
        run(sys.executable, TEST / "wavcheck.py", wav, "--last", str(seconds),
            "--expect", *map(str, hz), stdout=log, stderr=subprocess.STDOUT)


def scenario(screen, midi, out, prepare, port):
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
        run("bash", "-c", 'source scripts/test/common.sh; guest "$1" "systemctl stop engine && sync"', "guest", port)
        return

    load(screen, 106, 486)
    tap(screen, 40, 40, 3)
    load(screen, 160, 794)
    sleep(12)  # Let Engine finish analysing both files before measuring.
    screen.captureScreen(str(out / "loaded.png"))
    play(midi, 4)
    check(out, 5, 1000)
    play(midi, 4, playing=False)
    play(midi, 5)
    check(out, 5, 440)
    play(midi, 4)
    screen.captureScreen(str(out / "playing.png"))
    check(out, 60, 440, 1000)


def boot(args, runtime, out):
    env = dict(os.environ, QENGINE_RUNTIME=str(runtime),
               QEMU_EXTRA_ARGS="" if args.prepare else "-snapshot",
               AUDIODEV_BACKEND=f"wav,path={out}/capture.wav")
    command = [ROOT / "scripts/qemu/run_instance.sh", "--name", args.name,
               "--display", "vnc", "--no-gl", "--accel", "rootstock"]
    log = out / "qemu.log"
    with log.open("w") as output:
        proc = subprocess.Popen(command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL,
                                stdout=output, stderr=subprocess.STDOUT)
    try:
        deadline = monotonic() + 30
        while not (runtime / "qmp").exists():
            if proc.poll() is not None or monotonic() >= deadline:
                raise RuntimeError(f"launch failed, see {log}")
            sleep(0.1)
        if not qmp(runtime, "query-status")["running"]:
            raise RuntimeError("QEMU stopped")
        lines = log.read_text().splitlines()
        if not any(line.startswith("=== accelerator: rootstock,") for line in lines):
            raise RuntimeError("expected Rootstock")
        if "=== effective display: vnc" not in lines:
            raise RuntimeError("expected software VNC")
        # The launcher now holds the lock. Read only the numeric endpoints.
        config = ROOT / "build/instances" / args.name / "instance.env"
        ports = dict(line.split("=", 1) for line in config.read_text().splitlines() if "=" in line)
        if ports.get("PRODUCT_CODE") != "JP24" or "MIDI_PORT" not in ports:
            raise RuntimeError("expected a JP24 instance with midibridge")
        port = ports["SSH_PORT"]
        with socket.create_connection(("127.0.0.1", int(ports["MIDI_PORT"])), timeout=5) as midi:
            midi.settimeout(0.1)
            console = runtime / "console.log"
            deadline = monotonic() + 120
            while b"login:" not in console.read_bytes():
                if proc.poll() is not None or monotonic() >= deadline:
                    raise TimeoutError("serial login")
                sleep(1)
            run(TEST / "sshd.sh", env=env)
            run(TEST / "attach.sh", port, env=env)
            screen = api.connect(f'127.0.0.1::{5900 + int(ports["VNC_DISPLAY"])}', timeout=8)
            try:
                scenario(screen, midi, out, args.prepare, port)
            finally:
                screen.disconnect()
    finally:
        try:
            if proc.poll() is None and (runtime / "qmp").exists():
                qmp(runtime, "quit")
            proc.wait(timeout=10)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            if (runtime / "console.log").exists():
                shutil.copy(runtime / "console.log", out)
    if proc.returncode:
        raise RuntimeError(f"QEMU exited {proc.returncode}")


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
    out = Path(tempfile.mkdtemp(prefix="playback-", dir=ROOT / "build"))
    print(out, flush=True)
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="qengine-") as tmp:
        boot(args, Path(tmp), out)
    print("Prepared" if args.prepare else "Playback passed")
