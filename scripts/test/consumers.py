#!/usr/bin/env -S uv run --script
"""Device and downstream checks on disposable QEngine runs."""

import argparse
import json
import os
import struct
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLI = os.environ.get("QENGINE_CLI", ROOT / "build/cli/qengine")


def call(*args, **env):
    p = subprocess.run(
        [CLI, "--json", *args],
        cwd=ROOT,
        env=os.environ | env,
        stdout=subprocess.PIPE,
        check=False,
        timeout=300,
    )
    result = json.loads(p.stdout)
    if p.returncode or result.get("exit"):
        raise RuntimeError(args, result)
    return result


def guest(run, command):
    return call("exec", run, command)["stdout"].strip()


@contextmanager
def boot(args, *extra, **env):
    session = call("start", args.instance, "--accel", args.accel, *extra, **env)
    run = session["id"]
    print(session["directory"], flush=True)
    try:
        if not session["snapshot"] or session["accelerator"] != args.accel:
            raise RuntimeError(session)
        call("wait", run, "login", "240000")
        call("sshd", run)
        yield run
    finally:
        call("stop", run)


def services(run):
    # The suite replaces the two standalone units in newer releases.
    print(
        guest(
            run,
            r"""set -e
grep -q 'engine-ui-guard launch /usr/Engine/Engine -skipFirmwareUpdate' /usr/Engine/Scripts/engine
for unit in enginex-prepare stream-sync engine-guardian engine; do
    systemctl is-active "$unit"
done
if systemctl is-enabled rb-bridge 2>/dev/null | grep -qx enabled ||
   systemctl is-enabled enginex-deemixd 2>/dev/null | grep -qx enabled; then
    systemctl is-active rb-bridge
    systemctl is-active enginex-deemixd
else
    test -x /usr/local/bin/enginex-suite-exec
    if pidof rb-bridge enginex-deemixd; then exit 1; fi
    # EngineX OS 5.4.0.4 starts the queue on first download (5afb9bbb).
    if [ "$(cat /etc/enginex/version.txt)" != 5.4.0.4 ]; then
        curl -fsS --max-time 5 http://127.0.0.1:6595/healthz | grep -E '"ok":[[:space:]]*true'
    fi
fi
systemctl show engine -p After | grep -q enginex-prepare.service
journalctl -u engine --no-pager | grep -E 'engine-ui-hook:.*[1-9][0-9]* files'
test "$(curl --max-time 5 -sS -o /dev/null -w '%{http_code}' http://127.0.0.1:8080/v1/enginex/ui)" = 200
errors=$(journalctl --no-pager -p err -u enginex-prepare -u stream-sync -u engine-guardian -u engine -u rb-bridge -u enginex-deemixd)
if echo "$errors" | grep -Ev '^$|^-- No entries --$'; then exit 1; fi
failed=$(systemctl --failed --no-legend)
if [ -n "$failed" ]; then echo "$failed"; exit 1; fi
pid=$(pidof Engine)
test -n "$pid"
tr '\0' '\n' < /proc/$pid/environ | grep '^LD_PRELOAD=/etc/enginex/libengine-ui-hook.so:.*dtshim.so'
for lib in libengine-ui-hook dtshim drmatomic alsashim quitshim; do
    grep -q "/$lib.so" /proc/$pid/maps
done""",
        )
    )


def enginex(args):
    masks = " ".join(
        "systemd.mask=az0x-" + unit + ".service"
        for unit in ("info", "loadpin-trustpoints", "setup-hostname")
    )
    with boot(args, KERNEL_EXTRA_ARGS=masks) as run:
        deadline = time.monotonic() + 210
        while time.monotonic() < deadline:
            if guest(
                run,
                """if systemctl is-active -q engine && pidof Engine >/dev/null; then
    journalctl -u engine --no-pager | grep -m 1 'engine-ui-hook:.*files' || true
fi""",
            ):
                break
            time.sleep(3)
        services(run)


def reconnect(run):
    # AC50 takes wired networking down when the app starts.
    time.sleep(7)
    call("sshd", run)
    call("wait", run, "application", "30000")


def sample(args):
    with tempfile.TemporaryDirectory(dir=ROOT / "build") as tmp:
        card = Path(tmp) / "sd.img"
        with card.open("wb") as f:
            f.truncate(256 << 20)
        subprocess.run(["mkfs.exfat", "-L", "MPCSD", card], check=True)
        with boot(args, "--fixture", card) as run:
            reconnect(run)
            call("put", run, args.fx.resolve(), "/tmp/fx.zip")
            guest(
                run,
                r"""set -e
cd /tmp
unzip -qo fx.zip
mkdir -p /run/udev/rules.d
echo 'SUBSYSTEM=="block", ENV{ID_SERIAL}=="qengine-fixture", ENV{EDISKSD_IGNORE}="0"' >/run/udev/rules.d/95-fixture.rules
udevadm control --reload
udevadm trigger --action=change /dev/disk/by-id/virtio-qengine-fixture
udevadm settle
systemctl restart ac50""",
            )
            reconnect(run)
            guest(
                run,
                "set -e; grep ' /media/MPCSD .*noexec' /proc/mounts; mkdir -p /media/MPCSD/Synths; systemctl restart ac50",
            )
            reconnect(run)
            before = guest(run, "pidof 'MPC Sample'")
            # The installer restarts the app. Save its own exit status across the disconnect.
            guest(
                run,
                """cd /tmp/Emu-FX-1.0.0 || exit 1
nohup sh -c 'sh install.sh -y >/tmp/install.log 2>&1; echo $? >/tmp/install.status' </dev/null >/dev/null 2>&1 &""",
            )
            reconnect(run)
            if guest(run, "pidof 'MPC Sample'") == before:
                raise RuntimeError("installer did not restart MPC Sample")
            print(
                guest(
                    run,
                    r"""set -e
cat /tmp/install.log
test "$(cat /tmp/install.status)" = 0
grep -q 'using /media/MPCSD/Synths' /tmp/install.log
grep -q noexec /tmp/install.log
folder='/media/MPCSD/Synths/acme - VST - Emu FX'
settings='/data/Settings/MPC Sample/MPC Sample.settings'
test -s "$folder/emu_fx.so"
test -d "$folder/Plugin Skins"
test "$(grep -Fc "$folder/emu_fx.so" "$settings")" = 1
grep -q 'uid="456d4658"' "$settings"
ls "$settings".bak-emu_fx-*""",
                )
            )
    with boot(args) as run:
        reconnect(run)
        guest(
            run,
            """set -e
test ! -e /dev/disk/by-id/virtio-qengine-fixture
test ! -e /media/MPCSD
test ! -e /tmp/fx.zip
! grep -qs emu_fx.so '/data/Settings/MPC Sample/MPC Sample.settings'""",
        )


def live(args):
    with boot(args) as run:
        call("wait", run, "application", "90000")
        lamps = call("press", run, "play")
        if not lamps["released"] or not lamps["buttons"] or not lamps["pads"]:
            raise RuntimeError(lamps)
        if not set(lamps["buttons"].values()) <= {"off", "dim", "lit"} or any(
            len(rgb) != 3 or not all(0 <= c <= 127 for c in rgb)
            for rgb in lamps["pads"].values()
        ):
            raise RuntimeError(lamps)
        pid = int(guest(run, "cut -d' ' -f1 /run/qengine-mpc.beat"))
        guest(run, f"kill -STOP {pid}")
        try:
            try:
                call("wait", run, "application", "2000")
            except RuntimeError as error:
                if error.args[1].get("error") not in ("timeout", "guest_timeout"):
                    raise
            else:
                raise RuntimeError("stalled MPC reported ready")
        finally:
            guest(run, f"kill -CONT {pid}")
        call("wait", run, "application", "10000")


def heads(args):
    with boot(args) as run, tempfile.TemporaryDirectory() as tmp:
        config = json.loads(
            guest(
                run, "cat /usr/Engine/ScreenConfiguration/JP22/ScreenConfiguration.json"
            )
        )
        if [o["virtualIndex"] for o in config["outputs"] if o.get("primary")] != [1]:
            raise RuntimeError(config)
        deadline = time.monotonic() + 100
        frames = set()
        while len(frames) < 3 and time.monotonic() < deadline:
            frames.clear()
            time.sleep(3)
            for n in range(3):
                frame = Path(tmp) / f"{n}.ppm"
                call("capture", run, frame, str(n))
                data = frame.read_bytes()
                if data.startswith(b"P6\n1280 800\n255\n") and len(set(data[16:])) > 16:
                    frames.add(data)
        if len(frames) != 3:
            raise RuntimeError("expected three distinct active displays")
        for n in range(3):
            guest(
                run,
                """set -e
for i in 0 1 2; do
    nohup cat /dev/input/qengine-touch$i > /run/head$i 2>/dev/null </dev/null &
    echo $! >/run/reader$i
done
sleep 0.2""",
            )
            call("tap", run, "333", "333", "--head", str(n))
            counts = guest(
                run,
                """sleep 0.3
for i in 0 1 2; do kill $(cat /run/reader$i); wc -c </run/head$i; done""",
            )
            if [int(c) > 0 for c in counts.split()] != [i == n for i in range(3)]:
                raise RuntimeError(n, counts)


def touch(args):
    # JP24 is arm64. Read the same protocol B event stream as Engine,
    # including the tracking IDs, not just the desktop's pointer state.
    driver = os.environ.get(
        "QENGINE_PANEL_CHECK", ROOT / "build/desktop/desktop/desktop-check"
    )
    with boot(args) as run, tempfile.TemporaryDirectory() as tmp:
        deadline = time.monotonic() + 90
        while not guest(
            run,
            """node=$(readlink -f /dev/input/qengine-touch0)
ls -l /proc/$(pidof Engine)/fd 2>/dev/null | grep -F " -> $node" || true""",
        ):
            if time.monotonic() >= deadline:
                raise TimeoutError("Engine has not opened the touchscreen")
            time.sleep(1)
        guest(
            run,
            """nohup cat /dev/input/qengine-touch0 >/run/contacts 2>/dev/null </dev/null &
echo $! >/run/reader""",
        )
        subprocess.run(
            [driver, "--lcd", args.instance], cwd=ROOT, timeout=45, check=True
        )
        guest(run, "kill $(cat /run/reader)")
        events = Path(tmp) / "contacts"
        call("get", run, "/run/contacts", events)
        slot = 0
        changes = []
        for _, _, kind, code, value in struct.iter_unpack(
            "<qqHHi", events.read_bytes()
        ):
            if kind == 3 and code == 47:  # ABS_MT_SLOT
                slot = value
            elif kind == 3 and code == 57:  # ABS_MT_TRACKING_ID
                changes.append((slot, value))
            elif kind == 1 and code == 330:  # BTN_TOUCH
                changes.append(("down", value))
        if changes != [(0, 1), ("down", 1), (1, 2), (1, -1), (0, -1), ("down", 0)]:
            raise RuntimeError(changes)


if __name__ == "__main__":
    cases = {
        "enginex": enginex,
        "sample": sample,
        "live": live,
        "heads": heads,
        "touch": touch,
    }
    parser = argparse.ArgumentParser()
    parser.add_argument("case", choices=cases)
    parser.add_argument("instance")
    parser.add_argument("--accel", required=True)
    parser.add_argument("--fx", type=Path)
    options = parser.parse_args()
    if options.case == "sample" and not options.fx:
        parser.error("sample requires --fx pointing to the Emu FX 1.0.0 aarch64 ZIP")
    cases[options.case](options)
    print("Passed", options.case)
