# Test scripts
These scripts boot an instance headless, play test tones through Engine and check what came out. They are for audio first, but boot, sshd and tap work for any instance. They are not a test suite, as nothing replaces watching Engine run, but they make a run repeatable and its result a number.

Engine's audio is captured with QEMU's wav backend instead of played, so a run needs no speakers and works the same on the Mac and over ssh on a test host. A gap in the file is a gap Engine would have played. Captures, logs, screenshots, tone images and the guest key go to `build/test/`, or to `QENGINE_TEST_DIR` when it is set.

## Prime 4 G2 playback
Use a dedicated arm64 JP24 instance with Engine 5.4.0 on [Rootstock](../../docs/ROOTSTOCK.md). Build the [CLI](../../docs/CLI.md) and install uv, OpenSSH, sfdisk, dosfstools and mtools. Prepare fresh disks once.

```sh
scripts/build_scripts/new_instance.sh --name jp24-check --device engine --product-code JP24 --firmware /path/to/PRIME4G2-5.4.0-Update.img
scripts/test/make_tones.sh 3
scripts/test/playback.py jp24-check --prepare
```

Run `scripts/test/playback.py jp24-check` for each check. QEMU uses `-snapshot`. The driver selects a track by touch, loads both decks, checks their Play lamps and measures each deck alone for five seconds and both together for 60. Each run keeps its logs, screenshots and capture under `build/runs/<id>/`.

Set `QENGINE_PANEL_CHECK=$PWD/build/desktop/desktop/desktop-check` and `QENGINE_CLI=$PWD/build/desktop/qengine` to use the [Qt Quick desktop](../../docs/DESKTOP.md). The desktop presses Play, turns the jog during playback and waits for pitch to settle. It stays attached through the 60-second mix and moves the unloaded channel faders. Add `--display egl-vnc` to check virgl. The test fails on a display or renderer fallback.

The disposable guest restarts Engine with Qt renderer logging. `renderer.log` identifies the OpenGL renderer. `guest.json` counts DRM atomic submissions on single-screen JP24 when kernel tracing is available. `desktop.json` records VNC updates, Qt swaps, staging copies and bytes, process CPU time, resident memory and MIDI Play lamp latency. QEngine times the transition from a dim lamp to Play blue. `audio.log` holds the stereo checks.

`selection.json` measures VNC pointer dispatch to the Qt frame swap that shows the track selection move from row one to row two. Both row backgrounds must change. The check waits for the matching frame swap in the Qt event loop and reports a timeout after eight seconds. Offscreen swaps exclude physical display latency.

With the desktop check configured, run `scripts/test/playback.py jp24-check --display egl-vnc --latency` to measure eight pairs of idle and warm taps. QEngine resets the selection before each tap and waits five seconds before the idle samples. It checks that the guest keeps the QEMU USB Tablet awake and writes the USB power states and pointer-to-swap times to `selections.json`. Rebuild older instances with `--force` first.

`wavcheck.py --expect` checks both channels every 50 ms. Each tone must reach 1% of full scale and stay within 1 Hz. The other deck must stay below 0.5% during a solo. A peak error above 30% of the fitted signal's RMS fails the check.

Run the JP24 playback workflow manually on a trusted self-hosted Linux x64 runner labelled `rootstock` with KVM access. Set `QENGINE_ASSETS` on the runner to the absolute path of the prepared checkout's `build/` outside the Actions workspace.

## Device checks
Run `scripts/test/consumers.py CASE NAME --accel ACCEL` with the [CLI](../../docs/CLI.md) and a freshly built instance. Each case stops its disposable runs on exit.

| Case | Instance | Check |
| --- | --- | --- |
| `touch` | JP24, 5.4.0 | Build the [desktop checks](../../docs/DESKTOP.md#checks). Verify two simultaneous tracking IDs and independent releases on the touchscreen Engine has open. |
| `heads` | JP22, 5.3.0 | Three distinct scanouts, centre primary and one matching touch device per tap |
| `live` | MPC Live III, 3.11.0 | Play, button and pad feedback, stopped and resumed message loop |
| `sample` | MPC Sample, 1.4.0 | Pass `--fx PATH` to the Emu FX 1.0.0 aarch64 ZIP and install exfatprogs on the host. Checks installation and restart with a temporary SD card, then a clean boot. |
| `enginex` | JP07, EngineX OS 5.4.0.4 | Tier 2 services, guard launcher and UI hook first in Engine’s preload list. The runner masks the hardware info, LoadPin and hostname units for this boot. It checks the stream-sync API. This version starts the download queue on first use, so the boot check omits port 6595. |

## Build checks
Run `scripts/test/build.py` with the [CLI](../../docs/CLI.md) and e2fsprogs. It checks rebuilds and saved settings on temporary ext4 images without Docker or firmware.

## Session checks
Run `scripts/test/launch.py` with the [CLI](../../docs/CLI.md) and e2fsprogs to check QEMU arguments, display fallback and locking without firmware. The accelerator checks use a stand-in for QEMU.

Run `scripts/test/cli_sessions.py jp24-check NAME` with a second arm64 instance on Rootstock. Both runs use disposable disks. The check covers stale metadata, capture bounds, competing input and recovery after a writer exits. Set `QENGINE_CLI` to use a binary outside `build/cli/`.

## Scripts
| Script | What it does |
| --- | --- |
| `make_tones.sh [MINUTES]` | Writes `usb.img`, a FAT32 stick with a 1000 Hz and a 440 Hz tone, 5 minutes each by default. Linux and macOS. |
| `boot.sh NAME [LABEL]` | Boots an instance in the background with software rendering, private serial and QMP sockets under `$OUT/NAME.run/`, audio captured to `LABEL.wav` |
| `sshd.sh NAME` | Starts sshd in the booted guest from its serial console, with the key under `/run` |
| `attach.sh PORT [IMAGE]` | Copies a tone image into the guest and attaches it as a loop device, which Engine sees as a USB stick, then prints the sound cards and alsashim settings |
| `setenv.sh PORT [VAR=value ...]` | Restarts Engine with extra environment from a drop-in under `/run`. With no variables it clears them. |
| `tap.sh HOST::PORT OUT.png [X Y ...]` | Taps each point over VNC, holding each tap, then saves a screenshot |
| `trial.sh [-H HOST] NAME SECONDS [VAR=value ...]` | Loads the first track on decks 1 and 2 by touch, plays both and checks the capture |
| `deploy.sh HOST NAME` | Copies an instance, its kernel, these scripts, the key and `usb.img` to a test host, then boots it and runs `sshd.sh` and `attach.sh` there |
| `wavcheck.py FILE [--tone] [--last SECONDS] [--expect HZ ...]` | Reports gaps, and with `--tone` the pitch per second and any discontinuities |
| `serial.py SOCKET ['command' [TIMEOUT]]` | Runs one command or opens the console with socat. Press Ctrl+] to detach. |
| `common.sh` | Paths, ports and the `guest`, `vnc` and `instance_var` helpers, sourced by the rest |
| `fake/check.sh [-H HOST] [NAME ...]` | Runs a stand-in for Engine against the shims inside instances, a few seconds each. See [fake](fake/README.md). |

## A run on the Mac
```
scripts/test/make_tones.sh
scripts/test/boot.sh prime4-5.3.0
scripts/test/sshd.sh prime4-5.3.0          # once the console is up, about a minute
scripts/test/attach.sh <ssh port>
scripts/test/trial.sh prime4-5.3.0 60
```

Pass `QEMU_EXTRA_ARGS=-snapshot` to `boot.sh` to leave the instance's disks untouched. Run `scripts/test/serial.py build/test/prime4-5.3.0.run/serial poweroff` to shut down. QEMU logs to `console.log` beside the socket even while the console is free.

On the Mac, arm64 runs under HVF and armv7 under TCG, as Apple Silicon has no AArch32. To hear CoreAudio instead of checking a file, start the instance with `run_instance.sh` and leave `AUDIODEV_BACKEND` unset.

## A run on a test host
Install Bash, rsync, OpenSSH, Python 3, e2fsprogs, QEMU with `qemu-system-aarch64`, CMake 3.21 or later, Make or Ninja, a C++17 compiler and Qt 6.4 or later with Core and Network development files on the host. `deploy.sh` builds and runs the native CLI there before copying disks.

Use a dedicated directory on the host. `deploy.sh` replaces the staged sources, layouts, keys and images under `~/qengine` or `QENGINE_REMOTE`. Stop the source and destination guests before deploying. `deploy.sh` locks the source through the disk transfer. The receiver stages a complete copy under the destination lock. Leave enough space for both sets of disks. If publication stops partway through, QEngine blocks launch until you repeat the deployment. Finish any interrupted local build on the host before deploying. QEMU discards guest writes on exit. A successful deployment checks both tone files over guest SSH.

Run `uv run scripts/test/check_deploy.py` with a built CLI and e2fsprogs to check locking, path relocation and recovery with temporary disks.
```
scripts/test/make_tones.sh
export QENGINE_REMOTE=qengine-test
scripts/test/deploy.sh user@host prime4-5.3.0
scripts/test/trial.sh -H user@host prime4-5.3.0 60
```

With `-H`, `trial.sh` forwards VNC through SSH and checks the capture on the host. Set `QENGINE_TUNNEL_PORT` if local port 15901 is busy.

## Things to know
- Engine ignores touch for about 90 to 110 s after it starts or restarts. `trial.sh` waits that out after `setenv.sh`, and nowhere else.
- `trial.sh` taps Modern Engine's 1280x800 layout and expects the library to show the stick's files. Dismiss first-run screens, update notices and "Incompatible Format" dialogs first. JP24 raises one of those for each of its own non-FAT disks and one for the stick's whole-disk device, so tap Ok until the library is clear.
- A wav capture at 44.1 kHz shows a 1000 Hz tone as 1000 Hz and a 44-sample period. A steady 999 or 1001 is zero-crossing rounding, while a 0.2% shift, such as 998, is a real rate error.
- Legacy Engine's Qt VNC server crashes Engine when a client keeps the pixel format the server announces, or disconnects without having taken the cursor. `vnc` in `common.sh` asks vncdo for `bgrx8888`, which also keeps red and blue the right way round. vncdo takes the cursor by default; `--nocursor` only keeps it out of captures. QEngine's `qt55vnc` on SC5000 1.0.x has neither problem.
