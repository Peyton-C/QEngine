# Instances
QEngine keeps each emulated device in `build/instances/<name>/`, with its own rootfs, writable disks, ports and configuration. Kernels and initrds are shared per architecture. Use separate instances to run different devices or firmware versions side by side.

## Create
Run from the repository root with Docker running:

```sh
scripts/build_scripts/new_instance.sh --name rmz2-5.0.4 \
    --product-code RMZ2 --firmware /path/to/SYSTEMONE-5.0.4-Update.img
```

`--firmware` accepts an update image or desktop updater. QEngine detects the family and architecture, builds the rootfs, creates missing writable disks and prepares the matching kernel. See [Build](../../docs/BUILDING.md) for requirements and extraction details.

| Option | Effect |
| --- | --- |
| `--name NAME` | Selects the instance directory |
| `--firmware PATH` | Supplies firmware, required on every invocation |
| `--device FAMILY` | Selects `engine`, `mpc`, `mpc-sample`, `drummodule` or `headrush`; QEngine checks the rootfs matches |
| `--product-code CODE` | Selects the identity built into the rootfs |
| `--profile PROFILE` | Selects `minimal`, `desktop`, `ci` or `ci-minimal`; see [Profiles](../../docs/BUILDING.md#profiles) |
| `--montero` / `--no-montero` / `--montero-auto` | Overrides the profile's MONTERO choice, or drops the override |
| `--mods NAMES` | A `ci` build's mods |
| `--overlay DIR` / `--no-overlay` | Copies a directory into the rootfs, or drops a recorded one |
| `--internal-drive` / `--no-internal-drive` | Gives MPC the internal drive its model has fitted, or takes it away; see [Internal drive](BUILD_MPC.md#internal-drive) |
| `--dry-run` | Prints the resolved build plan and builds nothing |
| `--size BYTES` | Sets rootfs capacity, normally 4 GiB |
| `--force` | Rebuilds the rootfs while keeping writable disks |
| `--remove-dependents` | Deletes the instance's layers and snapshots when the build replaces a disk under them |
| `--binwalk` | Uses unverified extraction for this invocation |

Use a new name for another device or firmware version. Builds of different instances can run at once; see [Isolation](../../docs/BUILDING.md#isolation).

## Run
```sh
scripts/qemu/run_instance.sh --list
scripts/qemu/run_instance.sh --name rmz2-5.0.4
scripts/qemu/run_instance.sh --name rmz2-5.0.4 --display egl-vnc
scripts/qemu/run_instance.sh --name rmz2-5.0.4 --no-gl
```

The launcher reads `instance.env` and starts QEMU. It prints the serial-console setup, SSH forwarding and applicable VNC addresses. Log in as `root` without a password on the serial console. The forwarded SSH port reaches guest port 22 when the guest runs an SSH server.

Different names can produce the same port allocation. If a port is occupied, change `SSH_PORT`, `VNC_DISPLAY` or `ENGINE_VNC_PORT` in that instance's configuration. QEMU VNC listens on TCP port `5900 + VNC_DISPLAY`. For one run, pass `--ssh-port PORT`, `--vnc-display N` or `--engine-vnc-port PORT`, which win over the configuration.

Legacy Engine serves its interface at the separate `Engine VNC` address. QEMU VNC shows its console. See the [legacy guide](../../docs/engine/LEGACY.md) for viewer requirements and input limits.

## Display
| Mode | Output | Rendering |
| --- | --- | --- |
| `sdl-gl` | Local window | Host GPU through virgl |
| `egl-vnc` | VNC | Host GPU through virgl |
| `sdl` | Local window | Guest software renderer |
| `cocoa` | macOS window | Guest software renderer |
| `vnc` | VNC | Guest software renderer |
| `none` | No graphical output | No display backend |

`--display MODE` overrides the recorded mode for one run. `--gl` promotes SDL to `sdl-gl`, or VNC and Cocoa to `egl-vnc`. `--no-gl` selects the software mode; from `egl-vnc`, it selects `vnc`. These flags compose with `--display`.

New instances record `sdl-gl` on Linux. On macOS, they record `egl-vnc` when QEngine's local virgl QEMU build exists, otherwise `cocoa`. Legacy instances record `vnc` for their console and keep their own software-rendered application display.

If QEMU lacks the requested GL backend, the launcher warns and falls back to software rendering. See [macOS virgl](../../docs/MACOS_VIRGL.md) for the macOS build, and [Display and input](../../docs/engine/DISPLAY.md) for Engine's guest graphics stack.

## Configuration
Edit `build/instances/<name>/instance.env` to keep launch settings between runs. The file uses shell assignments; quote paths containing spaces.

| Key | Meaning |
| --- | --- |
| `INSTANCE_NAME` | Recorded instance name; launch selection uses `--name` |
| `DEVICE` | Firmware family |
| `FIRMWARE_IMG` | Recorded source firmware path |
| `ARCH` | Detected architecture, `arm64` or `armhf` |
| `PRODUCT_CODE` | Requested build identity; blank uses the builder's default |
| `MONTERO` | Whether the rootfs has MONTERO, 1 or 0 |
| `BUILD_PROFILE` | The build profile, empty for none |
| `MONTERO_OVERRIDE` | `on`, `off` or `auto`, kept across a profile change |
| `MONTERO_SOURCE` | What decided `MONTERO`: `override`, `profile` or `builder` |
| `MONTERO_UNAVAILABLE` | Why MONTERO was left out of a build that wanted it |
| `GUEST_QT`, `ENGINE_RELEASE` | The Qt and Engine release read from the rootfs |
| `INSTALLED_MODS`, `MONTERO_MODS_DIR` | The QEngine mods in the rootfs and where |
| `HEALTH_PROBES`, `SETTINGS_ENTRY` | The health probe and the Settings entry: `effective`, `disabled`, `unsupported` or `not_requested` |
| `CI_MODS` | The mods a `ci` build asked for |
| `OVERLAY`, `OVERLAY_DIGEST` | The overlay directory and a digest of what went in |
| `ROOTFS_IMG` | Application rootfs image |
| `DATA_IMG` | Writable data disk |
| `SD_IMG` | Extra disk, a drum module's `sdcard.img` or `content.img` or MPC's internal drive, empty without one |
| `INTERNAL_DRIVE` | Whether the rootfs has MPC's internal drive, 1 or 0; absent until either option is given |
| `DRIVES_OFFERED` | 1 when the rootfs lets the application see a drive attached for one run |
| `ROOT_UUID` | Recorded filesystem UUID; the launcher rereads it from the image |
| `KERNEL_IMG`, `INITRD_IMG` | Shared kernel and initrd paths |
| `DISPLAY_MODE` | Persistent display choice |
| `SSH_PORT` | Host TCP port forwarded to guest port 22 |
| `VNC_DISPLAY` | QEMU VNC display number |
| `ENGINE_VNC_PORT` | Legacy Engine's host port forwarded to its VNC touch bridge |
| `SMP` | CPU count; the launcher defaults to 4 for armv7 and 8 for arm64, and legacy instances record 4 |
| `GPU_MAX_OUTPUTS` | Display count; `new_instance.sh` records 3 for JP22 from the product registry |

Changing `PRODUCT_CODE`, `MONTERO` or the build plan's keys in this file does not modify an existing rootfs. Rebuild with the corresponding options. Only builds with a profile, a MONTERO override or an overlay record the keys from `BUILD_PROFILE` to `OVERLAY_DIGEST`. `DEVICE` and `ARCH` must agree with the built firmware; use another instance for a different target.

Pass other QEMU overrides through the environment:

```sh
MEM=2048 QEMU_AUDIO=off scripts/qemu/run_instance.sh --name rmz2-5.0.4
```

| Override | Effect |
| --- | --- |
| `QEMU_BIN` | Selects the QEMU executable |
| `ACCEL`, `CPU` | Overrides automatic accelerator and CPU selection |
| `MEM` | RAM in MiB, default 4096 on arm64 or 2048 on armhf; armhf accepts at most 3072 |
| `QEMU_AUDIO=off` | Omits the emulated output card; guest dummy or loopback cards remain |
| `AUDIODEV_BACKEND` | Overrides the host audio backend and its options |
| `RENDERNODE` | Selects the Linux render node for `egl-vnc` |
| `SCREEN` | Guest display size as `WIDTHxHEIGHT`; the default follows the family |
| `SERIAL` | Serial/monitor backend, default `mon:stdio` |
| `KERNEL_EXTRA_ARGS` | Additional kernel command-line arguments |
| `QEMU_EXTRA_ARGS` | Additional QEMU arguments, split on whitespace |
| `LISTEN_ADDR`, `HOSTFWD`, `QMP_SOCKET`, `SERIAL_SOCKET`, `SERIAL_LOG`, `SNAPSHOT`, `LAYER_DIR`, `LOADVM`, `START_PAUSED` | Loopback listeners, extra forwards, QMP and serial sockets, temporary disks, layers and saved states, as a `qengine` session sets them; see [CLI](../../docs/CLI.md#launcher-settings) |

For a persistent override from this second table, use an exported assignment such as `export MEM=2048` in `instance.env`. Plain assignments for these keys are not forwarded by `run_instance.sh`. Recorded keys such as `SMP` take precedence over an incoming environment value.

## Rebuild
Stop the guest, then rerun creation with `--force`:

```sh
scripts/build_scripts/new_instance.sh --name rmz2-5.0.4 \
    --firmware /path/to/SYSTEMONE-5.0.4-Update.img --force
```

QEngine keeps the recorded product code, profile, MONTERO override, mods, overlay and internal drive unless you override them. It keeps `data_disk.img`, `emmc.img`, `sdcard.img`, `content.img`, `nvme.img` and `emmc_content.img`, so guest settings and writable overlays survive. Pass `--size` again if you need a non-default rootfs size.

An instance with [layers or snapshots](../../docs/CLI.md#dependents) is not rebuilt until you pass `--remove-dependents`, since they cannot be used over another rootfs. They go only as the new disks go in, so a build that fails first keeps them.

Every creation run rewrites `instance.env`, even when it reuses a completed rootfs. Save custom ports, display settings and other overrides before running it, then reapply them. Without `--force`, changed firmware or build options do not replace an existing completed rootfs. A build that fails or is cancelled leaves the instance as it was, unless it stopped while replacing files, which `.build` marks; rerun it.

## Files
| Path | Contents |
| --- | --- |
| `build/instances/<name>/rootfs.img` | Built rootfs |
| `build/instances/<name>/data_disk.img` | Data/factory disk on newer platforms |
| `build/instances/<name>/emmc.img` | Single-partition data disk on RK3288 platforms |
| `build/instances/<name>/sdcard.img` | Prime Drum Module's internal SD |
| `build/instances/<name>/content.img` | Core Drum Module's content partition |
| `build/instances/<name>/nvme.img`, `emmc_content.img` | MPC's internal drive, by generation |
| `build/instances/<name>/instance.env` | Instance configuration |
| `build/instances/<name>/build-info.json` | The build's manifest, the same as the guest's `/usr/share/qengine/build-info.json`; see [Identity](../../docs/BUILDING.md#identity) |
| `build/instances/<name>/.rootfs.complete` | Successful rootfs-build marker |
| `build/instances/<name>/.build` | ID of a build that stopped while replacing files |
| `build/layers/<name>/`, `build/snapshots/<name>/` | The instance's [layers and snapshots](../../docs/CLI.md#layers), which hold firmware and whatever the guest stored |
| `build/builds/<ID>/` | A build's record, log and, after a failure, its files |
| `build/vmlinuz-generic-<arch>`, `build/initrd-generic-<arch>` | Kernel and initrd shared by architecture |

Back up writable disks before resetting guest state. With the guest stopped, removing its data, SD or internal drive image lets the next creation run make a blank replacement. Copy sparse images with `rsync --sparse`; check allocated storage with `du -h`.

`qengine instance remove NAME` deletes an instance with its disks, and refuses while a session, a build or `run_instance.sh` is using it, or while it has layers or snapshots, unless you pass `--remove-dependents`. Build records and finished sessions that name it go with `build prune --remove` and `session prune --remove`.

## Stopping
Run `poweroff` in the guest and wait for QEMU to exit before rebuilding or copying images. A session started with [`qengine start`](../../docs/CLI.md#sessions) stops with `qengine stop`. Never let two guests write the same disks. `run_instance.sh` runs an instance once; `qengine` runs it [several times at once](../../docs/CLI.md#sharing-an-instance), each session with its own writes and ports. `run_instance.sh` writes the instance's own images, so it warns when layers or snapshots would be left unusable. The launcher takes an instance lock with `flock`, or through Python where there is no `flock` command, as on macOS; without either, QEMU's image locking is the remaining guard. `new_instance.sh` and `qengine` take the same lock. The launcher refuses an instance holding `.build`.

For feature support, use the [device tables](../../README.md). Target-specific instructions live in [arm64 Engine](BUILD_ARM64.md), [armv7 Engine](BUILD_ARMV7_ENGINE.md), [MPC](BUILD_MPC.md), [MPC Sample](BUILD_MPC_SAMPLE.md), [Alesis](BUILD_ALESIS.md) and [HeadRush](BUILD_HEADRUSH.md).
