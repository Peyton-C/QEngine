# Build
QEngine extracts an inMusic update, builds the shims and graphics libraries its application needs, and creates an instance ready to boot. Each instance owns its rootfs, writable disks and configuration. QEngine shares a kernel and initrd between instances of the same architecture.

## Requirements
Run commands from the repository root. Start Docker before building; the builders mount and modify the rootfs inside privileged Linux containers.

| Tool | Use |
| --- | --- |
| Docker with support for the target architecture | Compiles shims, builds libraries and prepares filesystems |
| Python 3 | Reads firmware containers and desktop updaters |
| QEMU, including `qemu-img` | Resizes images and runs the guest |
| e2fsprogs, including `debugfs` and `dumpe2fs` | Inspects the rootfs and reads its UUID |
| `file` | Checks extracted and built images |

`qemu-system-aarch64` can run both arm64 and armv7 guests. QEngine falls back to `qemu-system-arm` for armv7 when needed; `QEMU_BIN` selects a particular binary. On an arm64 Linux host whose cores run AArch32, such as a Raspberry Pi 4, armv7 guests use KVM when you can open `/dev/kvm`, so add yourself to the `kvm` group; otherwise they fall back to TCG. On macOS, add Homebrew's keg-only e2fsprogs tools to `PATH`:

```sh
export PATH="$(brew --prefix e2fsprogs)/sbin:$PATH"
```

## Instance
Point `--firmware` at an update image, a zipped image, a Mac updater zip or a Windows updater executable. QEngine detects the family and architecture from the extracted rootfs.

```sh
scripts/build_scripts/new_instance.sh --name rmz2-5.0.4 \
    --firmware /path/to/SYSTEMONE-5.0.4-Update.img
scripts/qemu/run_instance.sh --name rmz2-5.0.4
```

The launcher prints the serial, SSH and VNC connection details. Log in as `root` without a password on the serial console. Legacy Engine instances have a separate `Engine VNC` address for the application; their QEMU VNC address shows the console.

| Build option | Effect |
| --- | --- |
| `--name NAME` | Creates or reuses `build/instances/NAME/` |
| `--firmware PATH` | Supplies the firmware, required on every invocation |
| `--device FAMILY` | Selects a family explicitly; QEngine checks it against the rootfs |
| `--product-code CODE` | Selects the product identity and records it for later rebuilds |
| `--profile PROFILE` | Selects what QEngine adds to the guest, `minimal`, `desktop`, `ci` or `ci-minimal`; see [Profiles](#profiles) |
| `--montero` / `--no-montero` | Builds MONTERO into Qt 6 Engine, or leaves it out, whatever the profile says; records the override |
| `--montero-auto` | Drops a recorded MONTERO override, so the profile decides |
| `--mods NAMES` | An Engine `ci` build's mods beside its probe, comma separated; empty for the probe alone |
| `--overlay DIR` / `--no-overlay` | Copies a directory into the rootfs and records it, or drops a recorded one; see [Overlay](#overlay) |
| `--preload-owner OWNER` | `qengine`, the default, or `launcher` for a firmware whose own launcher sets Engine's `LD_PRELOAD`; see [Rootfs](#rootfs) |
| `--internal-drive` / `--no-internal-drive` | Gives MPC the internal drive its model has fitted, or takes it away again; see [Internal drive](../scripts/build_scripts/BUILD_MPC.md#internal-drive) |
| `--size BYTES` | Sets the rootfs image size, normally 4294967296 bytes, or 4 GiB |
| `--force` | Rebuilds the rootfs and keeps the writable disks |
| `--remove-dependents` | Deletes the instance's layers and snapshots when the build replaces a disk under them; without it such a build is refused |
| `--binwalk` | Uses unverified binwalk extraction for this invocation |
| `--dry-run` | Prints the resolved build plan and builds nothing |

Use a new instance name for another device or firmware version. Use `--force` to apply changed shims, firmware or build options to an existing instance. Without it, QEngine keeps a completed rootfs. `new_instance.sh` refuses an instance that a session, `run_instance.sh` or another build is using, and one whose disks it would replace under [layers or snapshots](CLI.md#dependents). A `--force` rebuild needs room for a second rootfs until it replaces the first.

`new_instance.sh` rewrites `instance.env` when it runs. It carries forward the recorded product code, profile, MONTERO override, mods, overlay, preload owner and internal drive, but custom launch settings should be saved and reapplied after a rebuild. Pass `--size` again when rebuilding a non-default image size. A run without `--force` that would change what a kept rootfs holds, its profile, MONTERO, mods, overlay, preload owner or internal drive, is refused with `rebuild_required`, as is one that would give a profile, MONTERO, an overlay, an internal drive or `--preload-owner launcher` to a kept rootfs no `instance.env` describes.

## Profiles
A profile chooses what QEngine adds to the guest beyond the shims every instance gets. Without one, a build is what it was before profiles: MONTERO off unless `--montero` asks for it, and then with every mod in `shims/montero/mods` but QEngine's own `qengine-*` mods.

| Profile | MONTERO | Mods with MONTERO | Probes | Settings entry |
| --- | --- | --- | --- | --- |
| `minimal` | Off | None, the loader alone | None | No |
| `desktop` | On | Every mod, in `/root/montero/mods` | UI heartbeat and initialization | Yes |
| `ci` | On, required | `qengine-health` and those named with `--mods`, in `/usr/share/qengine/montero-mods`, which `MONTERO_MODS` names alone | Desktop's; device state is not built yet | With `--mods qengine-settings` |
| `ci-minimal` | Off, refused | None | None; the uninstrumented reference | No |

Engine's probe is the `qengine-health` mod with its collector in the guest, `healthcollector`; [Health](CLI.md#health) covers what it reports. It goes wherever MONTERO can. The Settings entry, `qengine-settings`, adds a QEngine section to the end of Engine's About page, showing QEngine's version, revision, build profile, build date and build ID beside Engine's own version. It finds its place in Engine's Settings at run time, so it goes only into a release it has been fitted to, 5.3.0 today: desktop leaves it out elsewhere with a warning, and a ci build that asks for it there is refused with `settings_unsupported`. Turning MONTERO off turns both off. `ci` always carries its probe. `minimal --montero` has the loader and no QEngine mods, though MONTERO still searches `/data/mods` there, so it is not isolated as `ci` is.

MPC, Force and MPC Sample take no MONTERO, and the table differs for them: `desktop` and `ci` preload a [library](../shims/qengine-health/README.md) into the application, which reports the UI's heartbeat alone, with the same collector. Neither has mods, and `--mods` is refused. Turning MONTERO off changes nothing there. MPC 2.x, whose glibc is too old, goes without the probe on `desktop` with a warning and is refused as `ci`, as HeadRush and the Alesis drum modules are. `registry/probes.txt` says which families have which probe. An MPC built as `desktop` before there was a probe has none, and `new_instance.sh` asks for `--force` when run on it again, which adds it.

`--montero` and `--no-montero` record an override, `MONTERO_OVERRIDE`, which a profile change keeps; the profile's own default goes with it. `new_instance.sh` reads the Qt and Engine release the rootfs ships before enabling MONTERO, and builds it only into Engine with Qt 6 whose release the rootfs states. A profile that wants MONTERO on another target builds without it and says why, an explicit `--montero` there is refused, and a `ci` build of Engine is refused, since its instrumentation cannot go in. `ci-minimal` refuses an override of on, and the finished rootfs is checked for MONTERO, its mods, the health probe and any unit naming them.

An instance built before profiles records only `MONTERO`. A plain rebuild keeps it as it is. The first time you select a profile, `MONTERO=1` becomes the override on and `MONTERO=0` becomes auto, with a warning, since an earlier `--no-montero` looks the same as the old default; pass `--no-montero` with the profile to keep it off.

`--dry-run` prints the plan: the profile, the override, MONTERO and where each came from, the target's Qt and Engine release, the mods and the overlay, and anything left out with the reason. It locks and writes nothing, and extracts the firmware only when the rootfs would be rebuilt. The plan is kept as `plan.env` in the build's directory and its settings in `instance.env`.

The profile is fixed at build time. `qengine start --profile` chooses launch settings only, so a `desktop` build can run headless under `boot`.

## Identity
Every build that makes a rootfs writes a manifest, `build-info.json`, beside `instance.env` and as `/usr/share/qengine/build-info.json` in the guest, the same bytes in both. It records the build's ID, the firmware image's SHA-256, product code, architecture, release and Qt, the QEngine version, the Git revision the build ran from and whether that checkout had changes, the UTC build time, the profile, the explicit overrides, and what went into the guest: MONTERO, each mod with the SHA-256 of its files, the probe, with the SHA-256 of the library on MPC, the collector and the Settings entry.

`new_instance.sh` begins the manifest once the plan is resolved and before the builder runs, with the build ID the job already has. The builder generates the Settings entry's display fields from it, builds the mods, hashes them and finishes the manifest, then writes the guest copy last. `new_instance.sh` checks that the rootfs holds the same manifest and the mods and library it lists, by digest, and moves the manifest into the instance with the rootfs it describes, never half-written. A `--force` rebuild gets a new build ID. A run that keeps the rootfs keeps its manifest, and an instance built before manifests has none, which `qengine inspect` reports as unknown. The revision is read when the build runs and never later from whatever is checked out.

`/usr/share` is on the rootfs on every target, so the guest's copy is always the rebuilt rootfs's, on RK3288 too, where the kept writable disk overlays only `/etc` and `/var`. An overlay may not write under `/usr/share/qengine`. A builder run by hand writes a manifest of its own, without the profile.

## Overlay
`--overlay DIR` copies a directory, laid out like the rootfs, into it as files owned by root. `new_instance.sh` checks it and takes a copy before building, and records its path and a digest of its contents; a `--force` rebuild takes the directory again as it is then. The builders apply it after mounting the rootfs and before `-skipFirmwareUpdate` is added to Engine's launcher, so a launcher script from the overlay gets the flag, then apply telemetry blocking again and check it. An overlay that points a telemetry host elsewhere fails the build.

An overlay may not replace or add an executable or library under `/usr/Engine` or the other application directories, QML or Qt resources anywhere, `/root/montero` or `/usr/share/qengine`, or QEngine's own `qengine.conf` drop-ins. It may not put a link where the builders write after it, `/etc/hosts`, `/etc/systemd`, `/root`, `/usr/lib`, `/usr/qt` and the application's tree among them, since the builders run as root outside the guest and would follow it, nor have a name with `|` in it. Directory links in the rootfs are followed as the guest would follow them, every destination is worked out before anything is copied, and two entries that land on one file, as `lib/x` and `usr/lib/x` do where `/lib` is a link, are refused. A file meant for a link replaces the link. A refused overlay copies nothing. Overlays go into Engine images only.

`-skipFirmwareUpdate` goes in as the first argument on every line of the launcher that runs `/usr/Engine/Engine`, at its start, in either quotes or none, after `exec` or not, or handed to a wrapper script as `/path/to/script word... /usr/Engine/Engine`, as EngineX's launcher does. A wrapper must be a script in the rootfs, not a link or a binary. A launcher that runs Engine any other way fails the build.

On RK3288 the writable disk also holds `/etc`'s overlay, which `--force` keeps. Files the guest wrote there hide the rebuilt rootfs's, `/etc/hosts` and the unit's drop-ins included, and no build step reads that disk, so a profiled build of such an instance warns. Delete `emmc.img` for a guest built only from the new rootfs.

## Isolation
Builds of different instances can run at once, on any mix of architectures, and one can be cancelled without touching the others. Each run of `new_instance.sh` is a build job with an ID and a directory, `build/builds/<ID>`. Everything the build makes goes under the job's `work/`: extracted firmware, compiled shims, staging and the rootfs itself. No builder writes into `shims/` or a fixed path under `/tmp`. Every container is named `qengine-<ID>-<step>.<suffix>` and labelled `org.qengine.build=<ID>`, and runs from an image pinned by ID as the build pulls it. The scripts record the build's phases, images, containers, and the privileged container's loop device and mount in the job's `events.jsonl` as they make them.

`new_instance.sh` holds the instance's `.run.lock` for the whole build, the lock `qengine` sessions and `run_instance.sh` take. It moves the rootfs and any new disk into the instance only once they pass its checks, then replaces `instance.env`, so until the end the instance stays as it was. An instance holding `.build` was interrupted while its files were being replaced: `run_instance.sh` refuses it, and the next run of `new_instance.sh` builds it with the settings recorded in `.build`, those of the rootfs already moved in.

Interrupt `new_instance.sh`, with Ctrl-C or SIGTERM, and it kills its own processes, removes its own containers and detaches its own loop devices, then runs `cancel_build.sh` to check that nothing of it is left. A loop device is detached only while it still belongs to that build's image and was never set to free itself; one the kernel frees with its mount is left to the kernel, since its number may be another build's a moment later. A build that succeeds or is cancelled cleanly removes its directory. One that fails keeps it, with every file it made, for a look; delete it when done. If a build was killed outright, `scripts/build_scripts/cancel_build.sh build/builds/<ID>` removes what it left.

| Path in `build/builds/<ID>` | Holds |
| --- | --- |
| `events.jsonl` | Phases, pinned images, containers, loop devices and mounts, one JSON object a line |
| `containers/` | The ID of each container, written by Docker as it starts |
| `work/` | Everything the build makes before it moves into the instance |
| `build.json`, `build.log` | The record and log of a build run by [qengine build](CLI.md#builds) |

The caches in `build/` are shared: the virgl and Mali Mesa builds, the Qt plugins and the kernels. Two builds that fill the same cache at once both build it and the first to finish is kept. Two builds that need the same missing kernel take turns.

## Targets
| Family | Architecture | Guide |
| --- | --- | --- |
| `engine` | arm64, RK3588 | [arm64 Engine](../scripts/build_scripts/BUILD_ARM64.md) |
| `engine` | armv7, RK3288 | [armv7 Engine](../scripts/build_scripts/BUILD_ARMV7_ENGINE.md) |
| `mpc` | armv7 or arm64 | [MPC and Force](../scripts/build_scripts/BUILD_MPC.md) |
| `mpc-sample` | arm64, RK3566 | [MPC Sample](../scripts/build_scripts/BUILD_MPC_SAMPLE.md) |
| `drummodule` | armv7, RK3288 | [Alesis drum modules](../scripts/build_scripts/BUILD_ALESIS.md) |
| `headrush` | armv7 or arm64 | [HeadRush](../scripts/build_scripts/BUILD_HEADRUSH.md) |

The [README](../README.md) lists booted firmware versions and feature support. For Engine OS runtime differences, read [modern](engine/MODERN.md), [classic](engine/CLASSIC.md) or [legacy](engine/LEGACY.md). The [Pi guide](../scripts/pi/README.md) covers staging an arm64 Engine instance for a chroot.

## Extraction
QEngine reads the firmware container directly and checks its embedded rootfs digest before writing the image. Digest checks detect damaged content; they do not authenticate the firmware's signature.

| Container | Reader |
| --- | --- |
| Plain FIT | `extract_fit_rootfs.py` |
| `AZ01` | `extract_az01_rootfs.py` |
| `AZ0x` | `extract_az0x_rootfs.py` |
| Desktop updater | `extract_updater.py`, followed by the matching container reader |

The readers live in [scripts/build_scripts/](../scripts/build_scripts/). Use `--binwalk` only for a container QEngine cannot read or to compare extraction results. That path does not verify the rootfs. Binwalk 3 cannot unpack plain FIT firmware, and binwalk 2 produces a broken rootfs from SYSTEM ONE 5.2.0. QEngine does not record this extraction override in `instance.env`.

## Rootfs
The family registry in `new_instance.sh` selects a builder from rootfs markers and the dynamic loader's architecture. `ld-linux-aarch64.so.1` selects arm64; `ld-linux-armhf.so.3` selects armhf. The firmware filename and product code do not determine the architecture.

The builder grows the raw image with `qemu-img`, checks the filesystem with `e2fsck`, and grows it with `resize2fs`. It compiles shims from source, installs the matching graphics libraries, and configures the application service and hardware stand-ins. Every builder runs the shared telemetry-blocking step. The firmware's application binary stays unmodified.

The Engine builders put QEngine's settings for the application's unit in a drop-in of its own, `/etc/systemd/system/engine.service.d/qengine.conf`, and leave any drop-in the firmware ships. Its `LD_PRELOAD` is the one Engine gets: the product's shims, then anything the firmware's unit preloads, then MONTERO, last, when the build has it. The name sorts after `override.conf`, so an older or hand-written `override.conf`, which RK3288's `/etc` overlay can keep across `--force`, cannot bring its preload back. A drop-in that sorts later, or one in `service.d` for every service, that sets `LD_PRELOAD` or `MONTERO_MODS` or clears the environment with an empty `Environment=`, an `UnsetEnvironment=` of either, or an `EnvironmentFile=` that sets them or is not in the image fails the build, as does `/etc/ld.so.preload` on any Engine build; the preload is never global. Legacy Engine's unit is QEngine's own and carries its preload itself, and the same checks apply to its drop-ins.

MPC, Force, MPC Sample and the other products `build_mpc_rootfs.sh` builds use `10-qengine.conf` instead, which sorts first so that a mod's own drop-in takes effect. A mod should add to the unit's `LD_PRELOAD`. If one replaces it, `qengine-preload-generator` puts QEngine's shims back ahead of the mod's library at boot and at each `daemon-reload`. A launcher that sets `LD_PRELOAD` itself, as MPC 3 CE's does, still drops the shims.

QEngine once called that drop-in `override.conf`. On RK3288, a guest that edited it has a copy in the data disk's `/etc` overlay, which `--force` keeps and which overrides the new one. After building a new rootfs for an MPC, Force or drum module there, `new_instance.sh` removes such a copy when it holds only lines QEngine wrote. It keeps any other and warns, and the build's own settings do not apply until you remove the file and install the mod or change it holds again.

A downstream firmware can take Engine's preload over from the unit, as EngineX does by unsetting `LD_PRELOAD` and having its own launcher set it. Pass `--preload-owner launcher` to build one, for Engine images whose own launcher starts Engine, not Legacy Engine or HeadRush: the checks then leave `LD_PRELOAD` and environment files read only at run time to the firmware, still guard `MONTERO_MODS` and `QENGINE_PRELOAD`, and `qengine.conf` carries QEngine's list as `QENGINE_PRELOAD` as well, for the launcher to add. Whether the shims reach Engine is then up to the firmware, so check the running process. The setting is recorded and survives `--force`, and changing it rebuilds the rootfs.

Shared steps live in [rootfs_steps/](../scripts/build_scripts/rootfs_steps/). Builders source them inside the privileged container; they are safe to apply again to the same image. See [Identity](engine/IDENTITY.md), [Display and input](engine/DISPLAY.md) and [Audio and MIDI](engine/AUDIO_MIDI.md) for Engine's shim mechanisms.

`new_instance.sh` writes `.rootfs.complete` when it moves a finished rootfs into the instance. If a build fails, rerun the same command; an image without that marker is rebuilt. The rootfs and disks move in before the kernel is prepared, so a kernel failure leaves a completed rootfs the next run keeps.

## Toolchain
Build userspace tools for the guest's architecture and against a glibc no newer than the guest's. The contemporary shim builders use Debian bookworm; legacy Engine shims link against the extracted firmware's own libraries. Qt-linked plugins also need matching Qt headers and libraries. Follow the target builder rather than copying libraries from the host.

Engine firmware older than glibc 2.34 takes the legacy software-rendering path, including some Qt 5.15.2 releases. That path keeps the native Qt runtime. The [armv7 guide](../scripts/build_scripts/BUILD_ARMV7_ENGINE.md) covers `LEGACY_QT_HEADERS` when firmware omits its headers.

Kernel modules need the running kernel's exact build and symbol versions, independently of userspace glibc compatibility. The [experimental AZ04 audio guide](../shims/rk3588/az04-audio/README.md) covers those modules; they are not part of normal Engine playback.

## Disks
`make_disk.sh` creates the writable disks with the partition names and GUIDs the firmware's mount units expect. Normal data partitions are formatted by the guest on first boot. QEngine formats the drum module's disks and MPC's internal drives itself.

| Layout | Instance file | Contents |
| --- | --- | --- |
| `engine` | `data_disk.img` | `/data` and `/factory`, for RK3588 Engine, Gen 2 MPC, MPC Sample and VX5 |
| `mpc` | `emmc.img` | `az01-internal`, for RK3288 targets, including Engine |
| `internal-sd` | `sdcard.img` | Internal SD storage for the Prime Drum Module |
| `drum-content` | `content.img` | eMMC content partition for the Core Drum Module |
| `nvme-user` | `nvme.img` | exFAT user partition of the NVMe drive in MPC XL and MPC Live III, with `--internal-drive` |
| `emmc-content` | `emmc_content.img` | ext4 content partition of MPC One, MPC One+ and MPC Key 37, with `--internal-drive` |

Disk-layout names describe platform conventions. Armv7 Engine uses the `mpc` layout. On RK3288, the writable disk also backs `/etc` and `/var` overlays; on RK3588, `/etc` lives on the rootfs. See [Storage](engine/STORAGE.md).

Writable disks survive `--force`, including settings and any overlay files that hide rebuilt rootfs content. Back them up before resetting guest state. Keep each instance's disks together, and never let two guests write the same images. To run an instance several times at once, use `qengine` sessions with `--ephemeral`, [`--layer`](CLI.md#layers) or `--from`, which leave its images alone. Anything else that writes the images, a guest or a filesystem tool, makes the instance's layers and snapshots unusable.

Raw images are sparse. Use `du -h build/instances/*/rootfs.img` to see allocated storage; `ls -lh` reports virtual capacity. Preserve holes when copying with `rsync --sparse`.

## Kernel
`get_kernel.sh` prepares a generic distribution kernel and initrd for QEMU's `virt` machine, from Ubuntu 26.04 unless you pass `--distro debian`. The initrd includes the storage, input, graphics and audio modules QEngine needs, and makes its modules available in the guest. A vendor Rockchip kernel targets hardware QEMU does not emulate and is not a substitute.

| Architecture | Shared files in `build/` | QEMU machine |
| --- | --- | --- |
| arm64 | `vmlinuz-generic-arm64`, `initrd-generic-arm64` | `virt,highmem=on` |
| armhf | `vmlinuz-generic-armhf`, `initrd-generic-armhf` | `virt,highmem=off` |

QEngine builds missing kernel files on demand. To refresh one architecture's pair, run `scripts/build_scripts/get_kernel.sh --arch arm64` or `--arch armhf`. Existing instances reference those shared paths.

| `--distro` | Kernel | Use |
| --- | --- | --- |
| `ubuntu` | Ubuntu 26.04, 7.0 | The default. Has the HDA sound driver on both architectures |
| `debian` | Debian 13, 6.12 | The earlier kernel. Its armv7 build has no HDA driver |

Both write the same files, so the last one built is the kernel every instance of that architecture boots. [Snapshots](CLI.md#compatibility) made with the kernel it replaces no longer resume. `vmlinuz-generic-<arch>.info` beside the kernel records which it is. Ubuntu's kernel was booted with Modern and Classic Engine and with MPC; Legacy Engine, HeadRush and the Alesis drum module were not tried on it, so build Debian's if one of those fails to start.

Armv7 needs `highmem=off` for its PCI devices, accepts at most 3072 MiB of RAM and defaults to four cores, as the RK3288 has. Its default accelerator is TCG unless an arm64 Linux host and QEMU support AArch32 guests under KVM. Apple Silicon cannot accelerate armv7 guests. Arm64 uses HVF or KVM where available, otherwise TCG.

## Display
```sh
scripts/qemu/run_instance.sh --name rmz2-5.0.4 --display egl-vnc
scripts/qemu/run_instance.sh --name rmz2-5.0.4 --no-gl
```

| Mode | Output | Rendering |
| --- | --- | --- |
| `sdl-gl` | Local window | Host GPU through virgl |
| `egl-vnc` | VNC | Host GPU through virgl |
| `sdl` | Local window | Guest software renderer |
| `cocoa` | macOS window | Guest software renderer |
| `vnc` | VNC | Guest software renderer |
| `none` | No graphical output | No display backend |

`--display` changes one run. `--gl` and `--no-gl` select the GL or software member of the SDL/VNC pair. Edit `DISPLAY_MODE` in `instance.env` to keep a choice. Legacy Engine uses software rendering and its own VNC server regardless of QEMU's console display.

Virgl needs both the guest Mesa driver and a QEMU built with virglrenderer and OpenGL. If QEMU lacks the required device or display backend, the launcher prints a warning and falls back to software rendering. On Linux, use a QEMU build with `virtio-gpu-gl-pci` and `egl-headless` or SDL OpenGL support. Debian ships those as modules, so install `qemu-system-modules-opengl` and `libegl1` alongside `qemu-system-arm`; a Raspberry Pi 4 serves `egl-vnc` this way on its V3D. On macOS, follow [macOS virgl](MACOS_VIRGL.md).

For JP22, `new_instance.sh` records `GPU_MAX_OUTPUTS=3` in `instance.env`, from the display count in `registry/products.txt`. Engine creates three windows and aborts if they share one EGLFS screen. QEngine supplies one connector and tablet per head; the rootfs configures matching screen names and touch-device links. Changing the screen JSON to one output does not reduce Engine's window count. Multi-head operation has only been tried on arm64. Headless, under `vnc` or `egl-vnc` or in a `qengine` session, heads 2 and 3 have no viewer and stay disconnected, and Engine abort-loops the same way; force them on with `KERNEL_EXTRA_ARGS="video=Virtual-2:1280x800@60e video=Virtual-3:1280x800@60e"` in the environment. The primary screen is head 1; `qengine screenshot ID PATH --method qmp --head 1` saves it.

## Changes
Use `new_instance.sh --force` to rebuild after editing a shim or builder. For manual image work, stop the guest before using `debugfs` or other filesystem tools. To install a diagnostic file while the guest runs, transfer it through the guest instead; [Remote access](REMOTE_ACCESS.md) covers that workflow. Remount `/` writable if the destination requires it.

Direct rootfs builders accept `--firmware`, `--out`, `--size` and `--force`, but do not assemble a complete instance. Their default output is the shared `build/rootfs_out.img`. Use explicit output paths and prepare the matching kernel and data disk if you run them by hand. Run on their own, they keep their work in `/tmp/qengine-build-<ID>`, removed when they succeed.

After booting, check the application itself, then the input or playback behavior you changed. A serial login or rendered frame does not establish those features. Record the architecture, product code, firmware version and interaction tried.

## Stopping
Run `poweroff` in the guest and wait for QEMU to exit before rebuilding or copying its disks. Stop any temporary services started for the session. Confirm that no session guests remain with `pgrep -fl qemu-system`.

[INSTANCES.md](../scripts/build_scripts/INSTANCES.md) lists launch settings and instance management. [Telemetry](BLOCKING_TELEMETRY.md) owns the blocking policy; add endpoints only to [block_telemetry.sh](../scripts/build_scripts/rootfs_steps/block_telemetry.sh).
