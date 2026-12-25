# CLI
`qengine` inspects products, firmware and instances, builds instances and runs them as detached sessions. It reads the same registry and `instance.env` the shell scripts do, builds through `new_instance.sh` and starts QEMU through `run_instance.sh`, so the scripts stay the only place a rootfs is assembled and the only QEMU command line. It needs Rust to build. Inspection and sessions need nothing else at run time: no Python, SDL or GStreamer. `build` needs what `new_instance.sh` needs, Docker and Python 3 among it; see [Build](BUILDING.md#requirements).

## Build
```sh
cargo build --release
target/release/qengine inspect rmz2-5.0.4
```

The workspace builds `qengine-core` and `qengine-cli` on macOS and Linux. Run `qengine` from anywhere in a checkout, or point `--root` or `QENGINE_ROOT` at one.

## Commands
| Command | Does |
| --- | --- |
| `product list`, `product inspect CODE` | Registry rows: family, architecture, SoC, display count, booted releases, and the units and executables of its application |
| `firmware inspect PATH [--digest]` | Container header, the product codes it names, a release from the file name, what stays unknown until extraction |
| `instance list` | Every instance, its state and ports, and port collisions between them |
| `instance remove NAME [--remove-dependents]` | Deletes an instance and its disks, refused with `instance_busy` while a session, a build or `run_instance.sh` holds it, with `instance_mounted` while anything is mounted in it, and with `dependents_exist` while it has layers or snapshots, unless told to delete them too |
| `inspect NAME` | An instance's configuration, its build's identity and the launch `run_instance.sh` would make, with the source of every value |
| `inspect NAME --require-uninstrumented` | Fails unless the instance holds no [instrumentation](#instrumentation) |
| `host probe [HOST]` | This machine's CPU, memory and space, and which guests [start here](#host), or the same for [another host](#remote-hosts) |
| `push NAME --host HOST` | Copies an instance [to another host](#push) |
| `tunnel HOST:ID` | Opens a loopback port here for a remote session's [VNC, SSH or forward](#tunnels) |
| `reserve NAME` | Reserves a session ID before anything starts and prints only the ID |
| `start NAME`, `start --session ID` | Starts a detached session, under a reservation's ID when given one |
| `start NAME --layer LAYER`, `start NAME --from SNAPSHOT` | Starts one that writes to a [layer](#layers), or resumes a copy of a [snapshot](#restoring) |
| `layer list [INSTANCE]`, `layer inspect INSTANCE LAYER` | Layers, the space they take, the session using each and whether it can start |
| `start NAME --drive IMAGE` | Starts one with a raw disk image attached as a [drive](#drives) |
| `layer drop-drive INSTANCE LAYER SERIAL` | Forgets a drive and what guests on the layer wrote to it |
| `layer remove INSTANCE LAYER` | Deletes a layer, refused with `layer_busy` while a session is on it |
| `snapshot create ID SNAPSHOT` | Snapshots a running session's disks and memory |
| `snapshot list [INSTANCE]`, `snapshot inspect INSTANCE SNAPSHOT` | Snapshots, and whether one would resume here with the launch given |
| `snapshot remove INSTANCE SNAPSHOT` | Deletes a snapshot; sessions restored from it have their own copies |
| `session list`, `session inspect ID` | Sessions on this host, checked against the live processes and QMP |
| `wait ID --until STATE` | Waits for `running`, `qmp`, `exited`, `guest-access`, `service-active --unit U`, `app-running`, [`screen-stable`](#stable-screen) or, for Engine alone, `engine-running`; a timeout ends only the wait |
| `access prepare ID [--set-clock]`, `access probe ID` | Sets up SSH into the guest for this boot, and sets a restored guest's clock if asked, or reports what access it gives now |
| `exec ID -- ARGV...` | Runs a command in the guest |
| `health ID` | Observes the VM, guest access, the application, the build's identity and, where the build has it, the health probe over a window |
| `screenshot ID PATH` | Saves the display as a PNG |
| `input ID tap X Y`, `double-tap X Y`, `drag X1 Y1 X2 Y2` | Touches the display; see [Touch](#touch) |
| `input ID controls`, `input ID control NAME ACTION [VALUE]` | Lists the panel's controls, or uses one; see [Panel controls](#panel-controls) |
| `input ID midi press`, `midi cc`, `midi sysex` | Sends raw MIDI from the panel |
| `collect ID --out DIR` | Copies the session's diagnostics into a directory |
| `stop ID` | Powers the guest off, then quits QEMU if it does not; safe to repeat |
| `session prune [--remove [ID...]]` | Marks sessions whose processes are gone as lost, removes expired reservations and disk copies left behind, and with `--remove` deletes finished sessions. With IDs it deletes those alone, and refuses with `session_running` when one has not finished |
| `build NAME --firmware PATH` | Builds or rebuilds an instance with `new_instance.sh` as a detached job and prints its ID |
| `build list`, `build inspect ID` | Builds on this host, with each one's phase, containers, loop devices and log |
| `build wait ID` | Waits for a build to end and let go of the instance; the exit code follows its outcome |
| `build cancel ID` | Cancels a build and checks that nothing of it is left; safe to repeat |
| `build prune [--remove]` | Settles builds whose processes are gone, and with `--remove` deletes finished ones |

`inspect` takes `--display`, `--gl` and `--no-gl` as the launcher does. It resolves from the current shell's environment, since `run_instance.sh` would; `--ignore-env` resolves as if from a clean one. `--require-ready` fails unless the instance can launch here.

## Output
Pass `--json` for one JSON document on stdout per command, success or failure. Diagnostics go to stderr. Every document has `api_version`, `operation`, `id` and `status`, then `result` or `error`. Callers branch on `status` and `error.code`; messages may change. A document from [another host](#remote-hosts) also has `host`.

| Status | Exit code |
| --- | --- |
| `ok` | 0 |
| `internal_error` | 1 |
| `invalid_request` | 2 |
| `unsupported` | 3 |
| `conflict` | 4 |
| `guest_failure` | 5 |
| `transport_failure` | 6 |
| `timeout` | 7 |
| `cancelled` | 8 |

A command whose reader leaves, as with `| head`, still runs to its end and exits with its own code: a `start` nobody read has started, and `session list` shows it. Only `exec` without `--json` ends then, with `cancelled`, because the guest's command has nobody to write to. Output that could not be written for another reason, such as a full disk, is `output_failed`.

## Inspection
Inspection only reads. It never sources `instance.env`: it parses the assignments `new_instance.sh` writes and people edit, including `export`, quoting and `printf %q` escapes, and rejects anything whose value depends on running code, such as `$(...)`, `$VAR`, commands, redirections or an unquoted `~`, with its line and column. Keys that would change the launcher itself, such as `PATH`, `QEMU_DIR` or `OPTIND`, make the instance invalid.

It follows the launcher's rules for what reaches QEMU. A plain `MEM=2048` in `instance.env` does nothing unless the shell already has `MEM`; `export MEM=2048` always applies. Inspect lists such keys as ignored, along with keys the launcher does not read at all.

Inspect reports the build's identity from the instance's `build-info.json`, as the build wrote it: the build ID, firmware digest, product, architecture and release, and the QEngine version, revision and profile it was built with. It never boots the guest and never reads the revision from the checkout qengine runs from, so an instance keeps reporting its own build after qengine is rebuilt at another revision. An instance built before manifests reports `unknown`. See [Identity](BUILDING.md#identity).

Inspect reports under `snapshot_support` whether that launch can be snapshotted; see [Snapshots](#snapshots).

Inspect runs QEMU's help queries to learn whether it serves virgl and which sound devices it has, as the launcher does. It does not run a QEMU binary that `instance.env` itself chooses through `QEMU_BIN` or `BUILD_DIR`; those answers are reported as unprobed, while `start`, which is about to run that binary, asks it, and so does `snapshot inspect`. `--no-host-probe` skips the queries altogether.

### Instrumentation
`inspect NAME --require-uninstrumented` fails unless it can show that nothing of MONTERO's or of QEngine's health probes reaches the application. It checks the instance as it is now, not only as it was built, and adds the checks to the result as `uninstrumented`.

| Check | Looks at |
| --- | --- |
| `manifest` | `build-info.json` and `instance.env`: built without MONTERO, mods, health probes and the health collector |
| `kernel_arguments` | No `systemd.setenv` |
| `preload_owner` | QEngine sets the application's preload, not the firmware's own launcher |
| `rootfs_files`, `data_files` | MONTERO's library, mods, MPC's preloaded health probe, the health collector and `/etc/ld.so.preload`, on the rootfs, in the changes to `/etc` kept on the data disk, and in `/data/mods` |
| `rootfs_units`, `data_units` | Units, drop-ins and the environment files they read: anything that names MONTERO or a health probe, and any preloaded library that is not one of QEngine's shims. `preloaded` lists what is preloaded |

Each check is `clean`, `found` or `unknown`. If anything is found the command fails with `instance_instrumented`, and if anything is unknown with `instrumentation_unknown`, both with `verdict` and `checks` in the details. An instance built before `build-info.json` is unknown, and so is one that a session is writing, or whose filesystem needs its journal replayed: boot the guest and power it off.

It needs `debugfs`, from e2fsprogs, and opens the images read-only. It speaks for the instance's own images, not for its layers and snapshots, and it does not read the scripts a unit starts.

## Host
`qengine host probe` reports the CPU, memory, free space, `/dev/kvm`, whether logind ends your processes when you log out, and for each guest architecture and accelerator:

| Field | Says |
| --- | --- |
| `starts`, `reason` | Whether QEMU starts with the binary, machine and CPU the launcher would use. The probe starts it for a moment without running a guest |
| `application`, `application_reason` | `yes`, `no` or `unknown`: whether the guest's application can run on that CPU |
| `families` | The same answer for each device family |

The two differ on a CPU without LSE atomics, a Raspberry Pi 4's among them. An arm64 guest boots there under KVM, but Engine 5.x, MPC and Force Gen 2, and MPC Sample are built for CPUs that have them and do not run. Put `export ACCEL=tcg` in the instance's `instance.env` for such a guest.

On an arm64 host where QEMU or your user cannot use KVM, the guest runs under TCG, and `inspect` warns with `kvm_unavailable`. Pass `--require-accel kvm` to refuse that.

## Sessions
`start` takes the instance's `.run.lock`, the lock `run_instance.sh` and builds take, and QEMU holds it until it exits. A session that writes the instance's own images holds it alone: a second start fails with `conflict` and names the running session. Sessions started with `--ephemeral`, `--layer` or `--from` share it with each other, each on ports of its own; see [Sharing an instance](#sharing-an-instance). A start that cannot work, a missing disk, an unknown display mode or a required accelerator this host lacks, fails before anything is created or locked. So does a shell with `QEMU_EXTRA_ARGS` set, since those arguments could add a listener or a process the session cannot follow.

Every session listener is private. The SSH forward, QEMU VNC and any `--forward` bind to 127.0.0.1; QMP and the serial console are unix sockets in a directory only you can enter, under `$XDG_RUNTIME_DIR/qengine` or `/tmp/qengine-UID`. Records, logs and the serial log stay in `build/sessions/ID` after QEMU exits, or under `QENGINE_STATE_DIR`.

| Option | Effect |
| --- | --- |
| `--ephemeral` | QEMU `-snapshot`: nothing is written back to any disk. Not with `--layer`, `--from` or `--write-base` |
| `--layer LAYER` | Writes to a named layer, made if it is not there; see [Layers](#layers) |
| `--from SNAPSHOT` | Resumes a copy of a snapshot, with `--observe`, `--attempts` and `--set-clock`; see [Restoring](#restoring) |
| `--write-base` | Writes the instance's images although layers or snapshots [depend](#dependents) on them |
| `--drive IMAGE`, `--read-only-drive IMAGE` | Attaches a raw disk image for this run, four at most; see [Drives](#drives) |
| `--display MODE`, `--gl`, `--no-gl` | As `run_instance.sh` |
| `--audio-backend none` | Keeps the guest's sound card with no host audio device |
| `--forward tcp:8086:80` | Forwards a host port to the guest; `tcp::80` takes any free one |
| `--network isolated` | Cuts the guest off from the host and everything beyond it; see [Network](#network) |
| `--host-service tcp:80:127.0.0.1:8000` | Lets the guest reach a service of the host, with `--allow-remote-host-service` for one that is not on loopback; see [Host services](#host-services) |
| `--require-accel hvf` | Fails unless QEMU runs on that accelerator; it names the accelerator alone, so `tcg` is met by an `ACCEL` of `tcg,thread=multi` |
| `--timeout SECONDS` | How long `start` waits, 90 by default and longer for a restore; the session continues past it |
| `--session ID` | Starts under a reservation from `reserve` |
| `--lease 15m` | Stops the VM that long after start, with or without a client |
| `--profile boot` | Launch settings for this run: `boot` keeps the guest's sound card with no host audio device, as `--audio-backend none`, and serves a display that would open a window over VNC instead, `sdl-gl` as `egl-vnc` and `sdl` or `cocoa` as `vnc`. An option given beside it wins. A build profile is refused, since it chooses what is in the guest |

The session record holds the resolved launch, the launch profile, the architecture, product and firmware, the instance's build profile, build ID and whether it has MONTERO, and the accelerator QEMU actually used. It also holds the runtime's identity, the QEngine version and revision that started the session as they were compiled into it, and the last check of the guest against its build, kept in the session and nowhere else. Every session that boots its guest passes its ID to it as `MONTERO_SESSION`, which MONTERO's probe puts on its channel name, so probes cannot reach another session's collector where sessions share a network namespace. A later client finds the session by ID and talks to QMP directly, so the starting terminal can close. Processes are recorded by PID and start time, and `stop` never signals a PID that now belongs to something else.

## Layers
A layer is a named set of qcow2 overlays, one per writable disk, over the instance's own images. A session on one writes only there, so the images stay as they are and several layers of an instance can run at once.

```sh
session=$(qengine reserve mpc-g2)
qengine start --session "$session" --layer setup
qengine stop "$session"
qengine start mpc-g2 --layer setup
```

The first start creates the layer. The next one boots the guest cold from what reached its disks. inMusic's firmware ignores the power button, so run `sync` or `poweroff` in the guest before stopping a layer you mean to keep. A layer last run with `--network isolated` is isolated again unless you pass `--network default`.

| Form | Writes go to | After the session |
| --- | --- | --- |
| `start NAME` | The instance's own images | Kept |
| `--ephemeral` | QEMU's temporary overlays | Discarded |
| `--layer LAYER` | The named layer | Kept until `layer remove` |
| `--from SNAPSHOT` | A copy of the snapshot, resumed | Discarded |
| `--from SNAPSHOT --layer LAYER` | The same copy, as a new layer | Kept until `layer remove` |

Layers are in `build/layers/INSTANCE/NAME` and snapshots in `build/snapshots/INSTANCE/NAME`. A name takes up to 64 letters, digits, `.`, `_` and `-`, starts with a letter or digit, and is the instance's own: two instances can each have a `setup`. In JSON output the envelope's `id` is `INSTANCE/NAME`. `layer inspect` gives its `drives` with `drive_problems`, `size_bytes`, the space it takes, `in_use_by`, the session on it, and `usable` with `problems`. Both `remove` commands work after the instance is gone. A layer or snapshot that is a link is refused with `layer_unreadable` or `snapshot_unreadable`, a layer whose overlay is a link or shares its file with another name is refused with `overlay_corrupt`, and layers need a checkout whose path has no comma or space.

Layers and snapshots hold inMusic's firmware, and whatever the guest had on its disks and in memory: accounts, passwords and keys. QEngine makes them readable by you alone. Never put one where others can fetch it, a public CI cache included.

## Drives
`start --drive IMAGE` attaches a raw disk image for one run, as if you had plugged in a stick or card, and the guest's application lists it under its label. An image can hold a partition table or a bare filesystem. Make one and fill it like any other disk:

```sh
truncate -s 4G music.img
mkfs.exfat -L MUSIC music.img
sudo mount -o loop music.img /mnt && sudo cp -r ~/Music /mnt && sudo umount /mnt
qengine start prime4 --drive music.img
```

Where the guest's writes go follows the rest of the start:

| Start | Guest writes go to | Meanwhile the image is |
| --- | --- | --- |
| `--drive` alone | The image | Held by this session alone |
| `--drive` with `--layer` | An overlay in the layer, kept with it | Read, by any number of sessions |
| `--drive` with `--ephemeral` | Nowhere that lasts | Read, by any number of sessions |
| `--from` a snapshot that had drives | A copy of the snapshot's overlay | Read, by any number of sessions |
| `--read-only-drive`, with any of these | Nowhere: the guest has a read-only disk | Read, by any number of sessions |

The record's `drives` says for each what it is and where its writes go. The guest finds the disk at `guest_path`, `/dev/disk/by-id/virtio-SERIAL`. The serial comes from the image's path, so it is the same on every start until you move the image. An instance built before QEngine had drives does not offer them to its application, which `drive_warnings` reports as `drive_not_offered`; build it again with `--force`.

Engine writes its library to every drive and ejects one it cannot write, so give it `--drive` with `--layer` or `--ephemeral` rather than `--read-only-drive`. MPC lists any number of drives under Places, read-only ones too. MPC Sample has one card slot and shows one drive, under External in its browser, so attach a single writable one.

`stop --force` is a power cut for a drive as for the instance's disks. What the guest had synced is on the host's disk, in the image or the layer, since QEMU passes every flush on, and what it had only written may be missing. The guest's power button does not help, since inMusic's firmware ignores it, so run `sync` or `poweroff` in the guest first.

### Images QEngine refuses
Give a regular file on a local disk, in raw format and a whole number of 512-byte sectors long, at a path without spaces, commas, quotes, backslashes, wildcards or invisible characters. Links, block devices, an instance's own disks and anything under QEngine's layers, snapshots and sessions are refused, and so is an image a loop device has, which a mounted one is. Two disks with the same filesystem UUID or partition GUID are refused with `drive_id_conflict`, because the guest could mount one for the other, so give a copied image a new ID. Do not mount or change an image while a session has it.

### Layers and snapshots of a drive
A layer keeps what guests wrote to a drive for as long as the image under it is unchanged. Start the layer with the same `--drive` to go on with it, or without to leave the drive unplugged. A snapshot has the drives its guest had, and `--from` attaches them again, so `--drive` cannot be given with it.

An image that a layer or snapshot of any instance in this checkout lies on has [dependents](#dependents), and `--drive` alone is refused for it with `dependents_exist`. `--write-base` does not change that. Use `--layer` or `--ephemeral`, or give up what the layer holds with `layer drop-drive`, which is refused with `instance_busy` while a session writes the instance's own images. When such an image was changed or is gone, starting the layer with it or restoring the snapshot is refused with `drive_changed` or `drive_missing`. QEngine compares its size, its modification time and the start of the disk and of each partition, so restoring the old contents alone is not enough: keep a copy made with `cp -p`. QEngine does not see the layers of another checkout, so do not share an image between two unless both use `--layer` or `--ephemeral`.

## Sharing an instance
Sessions that leave the instance's images alone run side by side. A start waits for nothing: whatever it cannot share is refused with `instance_busy` or `layer_busy`, naming the sessions.

| Use | Instance |
| --- | --- |
| `start` with none of the options below, `build`, `new_instance.sh`, `instance remove`, `run_instance.sh` by hand | Alone |
| `start --ephemeral`, `--layer` or `--from` | Shared with others of this row, one session to a layer |

A session keeps the instance's SSH, VNC and Engine VNC ports when they are free. When another session of the instance has them, it gets free ones instead, so read `endpoints` from the record and never the ports in `instance.env`. `endpoints.allocated` lists the kinds that differ. That goes for a second `--ephemeral` start too, which earlier versions of `qengine` refused. A session alone on its instance is refused with `port_in_use` when anything else has one of them, and so is a port you name with `--forward`.

## Dependents
Layers and snapshots depend on the exact images they were made over. A write to those images makes all of them unusable for good, with `base_changed`, so QEngine refuses what would write them while any depend on them. The error is `dependents_exist`, with `details.layers` and `details.snapshots`.

| Command | To go ahead |
| --- | --- |
| `start` with none of `--ephemeral`, `--layer` and `--from` | `--write-base`, which leaves them unusable, or `--ephemeral` or `--layer`, which do not |
| `build` or `new_instance.sh`, when it would replace a disk, as with `--force` | `--remove-dependents`, which deletes them as the new disks go in; a build that fails or is cancelled first keeps them |
| `instance remove` | `--remove-dependents` |

`run_instance.sh` by hand warns, runs and leaves them unusable. Editing an image with `debugfs` does the same without a warning. `layer remove` cannot see a run by hand with `LAYER_DIR`, so stop that first. Those that are unusable already no longer stop a plain `start`, but still count for a rebuild or a removal. `build --dry-run` lists them under `dependents` and is not refused. An instance whose directory of layers or snapshots cannot be read is treated as having some: `start` and `instance remove` fail with `io_error` and `new_instance.sh` with `dependents_unreadable`, whatever the options. The same goes for a link that leads nowhere, such as one to a disk that is not mounted. A layer or snapshot of any instance may lie on a [drive](#drives), so one unreadable directory stops every `start` with `--drive` alone.

## Snapshots
A snapshot is a session's disks and memory at one moment. `start --from` resumes a copy of it, which skips the boot and whatever setup came before.

```sh
session=$(qengine reserve mpc-g2)
qengine start --session "$session" --layer setup --display vnc
qengine access prepare "$session"
qengine wait "$session" --until app-running
qengine snapshot create "$session" ready
qengine start mpc-g2 --from ready --observe 10 --attempts 3
```

`snapshot create` needs a session on a layer or itself restored, or it fails with `layer_needed`. It pauses the guest while QEMU writes its memory and the disks are copied, then lets it run on, also when the create fails. `--timeout`, 300 seconds by default, bounds it, and past that nothing is published. Until it ends, every guest command, input and another create fail with `session_busy`. A create during input fails with `input_busy`. A guest that was paused already stays paused.

Run `access prepare` first and let the application settle: `app-running` and a passing `health` can come a minute or two before it draws its interface and opens its audio, so take a `screenshot`. The snapshot then records a baseline: the application's process, threads and open audio streams, which `--observe` and `health` hold a restored guest to. One made too early has no streams in `baseline.pcms`, so its restores are not checked for losing them, and may hold a thread that ends once loading does, so every restore of it fails with that thread gone. Without access it is made with no baseline, and `baseline_problem` says why.

`inspect` reports under `snapshot_support` what the launch it resolved allows, with reasons, and `start` puts the same in its result. Layers work with every launch.

| Launch | Snapshots |
| --- | --- |
| A virgl display, `sdl-gl` or `egl-vnc` | Unsupported; start with `--display vnc` or `--no-gl` |
| virtio-sound, which Legacy Engine has, and armv7 on Debian's kernel | Unsupported |
| KVM with armv7 `JC11S` or `ACVA` | Supported |
| KVM with any other product | Untested, `product_untested_kvm` |
| TCG with Engine, MPC or MPC Sample | Supported |
| TCG with Force | Untested, `product_untested` |
| TCG with any other family | Untested, `family_untested` |
| HVF with arm64 `JP24` or `ACVG` | Supported |
| HVF with any other arm64 product | Untested, `product_untested_hvf` |

Unsupported is refused with `snapshot_unsupported`, by `create` before the guest is paused and by `start --from` before anything is copied. Untested runs. MPC has been tried idle, not while playing, which `notes` repeats. On the armv7 models MPC's audio watchdog can kill one of its threads after a restore, so pass `--observe` and `--attempts` there. Under TCG on x86_64, Engine on `JP24` keeps running after a restore, but its audio stream often underruns and is reopened, which `--observe` and `--require-stable-app` report as unstable. Leave them out there when the audio does not matter.

### Compatibility
A snapshot resumes only on the host and QEMU that made it. `start --from` compares the two launches before copying anything and refuses a difference with `snapshot_incompatible`, or `base_changed` where the instance's images are among them, each one in `details.mismatches`.

| Has to match | May differ |
| --- | --- |
| The host, the QEMU binary, version and package, and the machine type and its options | Ports, forwards and the [network](#network) |
| The instance's build, product and disks | `--audio-backend` |
| The kernel and initrd files, and the kernel command line | The lease and timeouts |
| The accelerator, CPU, CPU count, memory and every guest device | |
| The images of its [drives](#drives) | |

If you name no display, `--gl` or `--no-gl`, the restore takes the snapshot's, and an isolated snapshot is restored isolated. Nothing else is taken over: set `MEM`, `CPU` and the like as they were when it was made, which `details.launched_with` lists. Updating QEMU or refreshing the shared kernel with `get_kernel.sh` ends every snapshot made with the old one, while layers keep working.

`snapshot inspect INSTANCE NAME` makes the same comparison with the launch its own `--display`, `--gl`, `--no-gl`, `--network`, `--host-service`, `--no-host-service` and `--ignore-env` describe, so give it the options you would give `start`. It reports `usable`, `problems`, `mismatches`, and under `copy` the space a copy needs where session records are kept, with `insufficient_space` among the problems when it does not fit. `--require-usable` fails unless it would resume. `snapshot list` checks only the files and the base images, and says so with `checked: "cheap"`.

### Disk space
Creating a snapshot writes the guest's memory, up to all of its RAM, into the layer for as long as the create takes, and keeps a copy of the layer with it. A restore copies the whole snapshot again. On a filesystem with reflinks, such as Btrfs or XFS, the copies share their blocks and take almost nothing until the guest writes. Without them each is a full copy. A create or restore that would not fit is refused with `insufficient_space`, with `needed_bytes`, `available_bytes` and `path`, and restores and creates that run together each count what the others still have to write.

A copy without `--layer` goes when its session ends. If the host or the supervisor died first, the next `start`, `reserve`, `stop`, `session list`, `session prune`, layer or snapshot command deletes it.

## Restoring
`start --from SNAPSHOT` returns once the guest runs. `--observe SECONDS` makes it wait for more: QEngine prepares access, then checks that the snapshot's application lasts that long, and only then is the session `running`. `exec` works at once after that. Without `--observe`, run `access prepare` as after a boot, then `health`.

| Option | Effect |
| --- | --- |
| `--observe SECONDS` | Holds the application to the snapshot's baseline for that long. Refused with `baseline_missing` or `application_stopped` when there is nothing to compare, such as a snapshot made with the application stopped, and with `app_unsupported` for a family whose application QEngine does not know |
| `--attempts N` | Tries up to N times, 20 at most, 1 by default. More than 1 needs `--observe` |
| `--set-clock` | Sets the guest's clock from the host's, once access is prepared |

Each attempt starts from a fresh copy. QEngine retries only what can end differently, and records every attempt with its reason in `restore.attempts` and its logs in `build/sessions/ID/attempts/N`. The default wait of `start` grows with the window, the attempts and the copy, and a lease covers all of them. `--start-timeout`, 120 seconds by default, covers QEMU loading the state, so raise it where a large guest loads slowly.

| Attempt reason | Means | Retried |
| --- | --- | --- |
| `access_failed` | SSH could not be set up in the resumed guest | Yes |
| `app_unstable` | The application did not last the window | Yes |
| `copy_failed`, `insufficient_space` | The snapshot could not be copied | No |
| `port_in_use` | Another program took a port during the copy | No |
| `launch_failed`, `load_failed`, `accel_unavailable` | QEMU did not start, did not load the state, or runs on another accelerator than `--require-accel` names | No |
| `clock_not_set` | `--set-clock` failed after access worked | No |
| `manifest_mismatch` | The guest is not the instance's build | No |
| `drive_swapped` | QEMU opened another file than the drive that was checked | No |
| `cancelled`, `lease_expired` | The session was stopped, or its lease ran out | No |

When the last attempt fails, `start` fails with `restore_unstable` if that was `app_unstable` and `restore_failed` otherwise, with the attempt's reason as `details.reason`. A restore stopped or out of its lease before it runs is `cancelled` or `lease_expired`, with the status `cancelled`.

`--from` with `--layer` makes the layer, and refuses one that exists with `layer_exists`. A restore that never gets to running takes the layer with it. One whose supervisor died leaves it `incomplete`: `start --layer` alone refuses it with `layer_incomplete`, and the next `--from` into that name replaces it. For a power-cut test, stop such a session with `--force` and start the layer again without `--from`. The guest boots cold from what it had synced.

A restored guest still holds what the session it came from, its origin, put into it:

| Carried over | What QEngine does |
| --- | --- |
| The boot: `boot_id` and the guest's uptime | Marks the boot `inherited`, with its `origin_session`. Two restores have the same `boot_id`, so name a boot by session ID and `boot_id` together |
| SSH keys | `access prepare` stops the origin's sshd over the console and replaces the client and host keys, both made on the host. From then on the origin's key gets nothing |
| Random number state | Mixes in the host's randomness, which the guest takes up within a minute. Until then two copies can draw equal random numbers, so wait before making keys, tokens or IDs that have to differ |
| `MONTERO_SESSION` | Keeps the origin's ID, since it is on the running kernel's command line. The record has it as `channel`, and probes are checked against that |
| The journal, restart counts and quit history | Starts the session's journal at the snapshot's baseline, counts restarts from there and marks earlier exits `origin` without counting them |
| Health samples | Discards those from before the restore |
| The wall clock | Leaves it behind by the snapshot's age and reports that as `restore.clock.offset_ms`. The guest's timesyncd may step it minutes later if it reaches a server. Steps are listed in `restore.clock.steps` |

With `--identity KEY`, `access prepare` leaves the guest's own sshd running and takes away only the origin's. `--observe` always sets up QEngine's sshd, in place of the guest's own.

A guest that reboots after a restore is an ordinary boot from then on: a new `boot_id`, this session's own history and the ordinary health rules.

## Session record
`start`, `stop`, `wait` for a session's own states and `session inspect` return the session's record, and `session list` returns all of them. A record from any QEngine with `record_version` 1 can be read as follows. Fields and error codes may be added, so ignore those you do not know. Existing ones keep their names and meaning. `events`, messages, `launch`, `session_env` and `restore.phase` are for people and may change.

| Field | Holds |
| --- | --- |
| `id`, `instance`, `created_at`, `options` | What was asked for. A reserved session is created when it is reserved |
| `state` | `reserved`, `starting`, `running`, `stopping`, `exited`, `failed` or `lost`. `observed.effective_state` is the same, corrected by the live processes |
| `endpoints.ssh`, `endpoints.vnc`, `endpoints.engine_vnc`, `endpoints.forwards` | The addresses this session listens on |
| `summary`, `identity.instance_build`, `identity.runtime` | Architecture, product, firmware, build and the QEngine that started it |
| `accel_actual`, `qemu_version` | What QEMU reported |
| `access`, `lease`, `exit`, `failure.code`, `resets` | Guest access, the deadline, how it ended and the guest's resets |
| `boots`, `applications` | The guest boots and application processes seen |
| `journal_cut` | When the journal stream reached its limit, and its size then. Absent until that happens |
| `serial_cut` | When `serial.log` last reached its limit, and the bytes taken out of it in all. Absent until that happens |
| `start_request` | The request of the caller elsewhere that started it, with [`--host`](#remote-hosts) alone |
| `paths.dir` | The session's directory |

These came with layers and snapshots:

| Field | Holds | When absent or null |
| --- | --- | --- |
| `kind` | `boot` or `restore` | A boot |
| `started_at` | When `start` had settled the launch | Not started yet, or an older record: `created_at` |
| `disks` | `mode`, one of `base`, `ephemeral`, `layer` and `copy`, the `layer`, whether this start made it in `layer_created`, and its `files`, by role. `base` is the image under an overlay, and an ephemeral session's are `read_only`. Roles are an open list | Not started yet, or an older record: `ephemeral` if `options.ephemeral`, else `base` |
| `channel` | The guest's `MONTERO_SESSION` | `identity.montero_session`, then `id` |
| `restore` | The `snapshot`, `origin_session`, `resumed_at`, `rekeyed_at`, `verified_at`, `clock` and `attempts` | A boot |
| `boots[].inherited`, `applications[].inherited` | Whether the origin booted or started it | False |
| `boots[].origin_session` | The session that booted it | This session |
| `endpoints.allocated` | The kinds of port that are not the instance's own | None |
| `operation` | A snapshot being made from this session | None |
| `interrupted` | A snapshot that was not made and left its state in the session's disks: the session ended in the middle of it, or QEMU would not delete it. The next start of the layer, or the next `snapshot create`, clears that | None |
| `snapshots` | The `name` and time of each snapshot made from it | None |

These came with input and the network:

| Field | Holds | When absent or null |
| --- | --- | --- |
| `network` | The `mode`, `default` or `isolated`, whether it was `inherited` from a snapshot or layer, the `guest_address` and the `host_services`, each with its `guest` address and port, the host's, `loopback` and `listening_at_start` | The default network, no services |
| `input` | The input being sent now, with its owner's process, what it is and since when | None |
| `input_release` | Whether the session's supervisor releases what a killed client held | False: input is refused |

These came with drives:

| Field | Holds | When absent or null |
| --- | --- | --- |
| `drives` | For each its `serial`, `path`, `guest_path`, `size_bytes`, `read_only`, `partition_table`, `filesystems`, each with its `partition`, `filesystem`, `label`, `uuid` and `size_bytes` as they were at the start, and `writes`: `file`, `layer`, `copy`, `dropped` or `none` | None |
| `drive_warnings` | `drive_not_offered`, and `layer_drives_unplugged` for a layer started without a drive it has changes to, each with a message | None |

Tell a restore from a boot by `kind`, which stays `restore` for the whole session. While `resets` is 0 the guest still runs from the snapshot. Key what you store by `id` and `boots[].boot_id` together. `restore.rekeyed_at` is null until the guest has this session's keys, and `restore.verified_at` until its application has passed the baseline checks once.

An entry of `restore.attempts` has `number`, `result`, one of `running`, `ok`, `failed` and `stopped`, `reason.code`, `copy_method`, `copy_bytes`, `copy_ms`, `load_ms` and `evidence`, the directory of its logs. `boots`, `applications`, `access` and `resets` at the top of the record are the last attempt's, and earlier attempts keep their own in their entries.

`wait` fails with `session_ended` when the session ends first, with its `failure` in the details. These are the codes layers and snapshots add:

| Code | Status | When |
| --- | --- | --- |
| `invalid_name`, `layer_not_found`, `snapshot_not_found` | `invalid_request` | The name is not allowed, or nothing has it |
| `layer_exists`, `snapshot_exists` | `conflict` | The name is taken |
| `layer_busy`, `snapshot_busy` | `conflict` | A session is using it, named in `details.sessions`. A restore uses its snapshot until it has made its last copy |
| `session_busy` | `conflict` | A snapshot is being made from the session, in `details.operation` |
| `layer_needed` | `conflict` | The session is not on a layer or a copy |
| `session_ended` | `guest_failure` | The session was stopped or its guest died during a create |
| `launch_changed` | `conflict` | QEMU, its machine type or accelerator, or a kernel file is no longer what the session was started with, so a snapshot could not be matched to it |
| `session_unsupervised`, `guest_not_running` | `conflict` | A create found no supervisor to resume the guest, or a guest neither running nor paused |
| `layer_incomplete` | `conflict` | The restore that made the layer never finished |
| `base_changed` | `conflict` | The instance's images are not those the layer or snapshot was made over |
| `snapshot_incompatible` | `conflict` | The launch differs from the snapshot's, in `details.mismatches` |
| `baseline_missing`, `application_stopped` | `conflict` | `--observe` has nothing to compare |
| `snapshot_unusable` | `conflict` | `snapshot inspect --require-usable` found problems, listed in the details |
| `layer_unreadable`, `snapshot_unreadable`, `overlay_corrupt` | `conflict` | The metadata or an overlay is damaged; remove the entry |
| `insufficient_space` | `conflict` | A create or restore would not fit |
| `dependents_exist` | `conflict` | Layers or snapshots depend on the images |
| `snapshot_unsupported` | `unsupported` | The launch cannot be snapshotted, for the reasons in the details |
| `snapshot_timeout` | `timeout` | A create ran out of time; the guest runs on |
| `snapshot_failed` | `guest_failure` | QEMU or the copy failed; the guest runs on |
| `restore_failed`, `restore_unstable` | `guest_failure` | No attempt worked; `details.reason` has the last one's code |
| `manifest_mismatch` | `guest_failure` | `access prepare` found another build in a restored guest |
| `origin_access_kept`, `host_key_garbled`, `console_echo_on` | `guest_failure` | `access prepare` could not end the origin's access or replace its keys; run it again |
| `clock_not_set`, `clock_unread` | `guest_failure` | The guest's clock could not be set or read |
| `not_restored` | `invalid_request` | `access prepare --set-clock` on a guest that booted |
| `attempt_over` | `conflict` | The restore attempt a command was working on has ended |
| `qemu_img_missing`, `qemu_query_failed` | `unsupported` | No `qemu-img` beside QEMU or on `PATH`, or QEMU did not answer what a snapshot has to match |
| `invalid_memory` | `invalid_request` | `MEM` is not a size QEngine can read |
| `cancelled`, `lease_expired` | `cancelled` | A restore ended before it ran |
| `qemu_img_failed`, `machine_unknown` | `internal_error` | `qemu-img` failed on an overlay, or QEMU did not name its machine |

These are the codes input, screen waits and the network add:

| Code | Status | When |
| --- | --- | --- |
| `input_busy` | `conflict` | Another client is sending input, named in the details |
| `input_unsupervised` | `conflict` | An older QEngine started the session, so nothing would release a press whose client died |
| `guest_paused` | `conflict` | The guest is paused, or was when the time was up |
| `invalid_sysex` | `invalid_request` | The bytes are not one SysEx from `F0` to `F7` |
| `udp_host_service` | `unsupported` | Host services are TCP only |
| `point_outside_display`, `invalid_region` | `invalid_request` | A coordinate or region is not on the display, whose size is in the details, or `--ignore` leaves nothing to watch. `screen-stable` waits for a region that fits the size the display is started with, since a guest can be at 640x480 until its application draws, and fails with `screen_unstable` when the display is not that size at the end |
| `display_inactive` | `conflict` | The guest has not turned that display on, so there is nothing to touch: its application has not drawn yet, or it is one of JP22's second and third, which stay off until [forced on](BUILDING.md#display) |
| `display_required`, `invalid_head` | `invalid_request` | The guest has several displays and `--head` names none, or one it does not have |
| `head_unsupported` | `unsupported` | `--head` above 0 on a display that serves one head |
| `no_frames` | `unsupported` | `--observe` or `screen-stable` on a display QEngine cannot read, such as `sdl-gl` |
| `not_observed` | `timeout` | The input was sent and the region did not change; the details are the whole result |
| `input_timeout`, `input_cancelled` | `timeout`, `cancelled` | The input ran out of time, or its client was interrupted or the session stopped. A monitor or VNC server that did not answer meanwhile is `qmp_timeout` or `screenshot_timeout`, with the same details |
| `no_control_surface`, `unknown_control`, `unsupported_action` | `unsupported` | The product has no panel here, no control of that name, with the names it has in the details, or not that action on it |
| `surface_not_listening` | `guest_failure` | Nothing in the guest reads the panel's commands, so nothing was sent |
| `control_refused` | `guest_failure` | The panel could not deliver the control |
| `panel_would_stop` | `invalid_request` | The note that stops `ACVA3`'s panel, without `--allow-panel-stop` |
| `screen_unstable`, `screen_dark` | `timeout` | The screen kept changing, or was still and never lit enough |
| `invalid_host_service`, `duplicate_host_service` | `invalid_request` | `--host-service` is malformed or names something QEngine does not forward to, or a guest port is given twice |
| `host_service_not_loopback` | `invalid_request` | The service is not on 127.0.0.0/8, without `--allow-remote-host-service` |
| `host_service_required` | `conflict` | The snapshot had host services, on the guest ports in the details, and the restore says nothing about them |
| `host_service_unavailable` | `unsupported` | The session's runtime directory has a path QEMU's options cannot carry |
| `udp_forward_isolated` | `invalid_request` | A `udp` forward with `--network isolated` |
| `isolation_unconfirmed` | `guest_failure` | The QEMU that started does not have the isolated network alone, or not the host services asked for, or it cannot be told, so it was stopped. A `QEMU_BIN` wrapper has to `exec` QEMU |

These are the codes drives add:

| Code | Status | When |
| --- | --- | --- |
| `drive_missing`, `drive_not_a_file`, `drive_link` | `invalid_request` | Nothing is at the path, or no regular file, or a link. An image with a second name is a link too when the guest is to write to it |
| `drive_path`, `drive_format`, `drive_size`, `drive_filesystem` | `invalid_request` | The path has a character QEMU's options cannot carry, the image is not raw, its length is wrong, or it is on a network filesystem |
| `drive_is_instance_disk`, `drive_id_conflict` | `invalid_request` | The image is QEngine's own, or has an ID that another of the guest's disks has |
| `drive_not_writable` | `invalid_request` | You may not write the image, and `--drive` would |
| `drive_busy`, `drive_mounted` | `conflict` | A session has it, in `details.sessions`, or another program, or a loop device |
| `drive_changed` | `conflict` | The image is not what it was under a layer, a snapshot or the running session, in `details.mismatches` |
| `drive_in_layer` | `conflict` | The layer has changes to the image under another path, or `--read-only-drive` would hide them |
| `drive_not_found` | `invalid_request` | `layer drop-drive` names a drive the layer does not have |
| `drive_swapped` | `conflict`, `guest_failure` | The file at the path was replaced during the start. The guest did not run |

The `problems` of a layer or snapshot use the codes above and `layer_restoring`, `overlay_missing` and `overlay_changed`. The `reasons` and `notes` of `snapshot_support` are `virgl`, `virtio_sound`, `family_untested`, `product_untested`, `product_untested_hvf`, `product_untested_kvm`, `accel_untested`, `unplanned_arguments`, `mpc_under_load`, `mpc_gen1_restores` and `same_host`.

## Builds
`build` runs `new_instance.sh` with the options it would take by hand, `--device`, `--size`, `--product-code`, `--audio-card-name`, `--profile`, `--montero`, `--no-montero`, `--montero-auto`, `--mods`, `--overlay`, `--no-overlay`, `--preload-owner`, `--internal-drive`, `--no-internal-drive`, `--binwalk`, `--force` and `--remove-dependents`, under a supervisor in its own process session, as `start` runs `run_instance.sh`. It takes the instance's `.run.lock` first and passes it down, so a build of an instance that a session or another build is using fails with `conflict` and names it, and a session cannot start on an instance while it builds. A build that would replace a disk under layers or snapshots fails with `dependents_exist`; see [Dependents](#dependents). A firmware path that is not a file is refused before anything is created. `build` returns once `new_instance.sh` runs and prints the build's ID; `--wait` waits for the outcome instead. `build wait`, `--wait` and `build cancel` return once the build has let go of the instance too, so a `start` right after one works. If a finished build still holds the instance when the time runs out, waiting fails with `wait_timeout`, and `build cancel` says so in its steps.

The record, `build.log` and `supervisor.log` stay in `build/builds/ID` beside the build's own files, described in [Isolation](BUILDING.md#isolation). `build inspect` adds what the scripts recorded as they went: the phase, every container with its Docker ID, the pinned images, the privileged container's loop device and mount, and whether each has been released.

`build cancel` sends `new_instance.sh` SIGTERM, and it removes its own containers and loop devices and nothing else's. Once it has exited, after any build, the supervisor runs `cancel_build.sh` again and records the result as `cleanup`; `cancel` fails with `cleanup_incomplete` if anything of the build is left. A new instance the build created is removed if the build put nothing in it. An existing one keeps its files unless the build had begun replacing them, and then `inspect` reports it incomplete with `build_unfinished`, `run_instance.sh` refuses it, and the next build uses the settings the replaced rootfs was built with. If the supervisor has died, `cancel` and `prune` clean up themselves, killing only a builder that is still the recorded process.

| Outcome | `build wait` status | Code |
| --- | --- | --- |
| Succeeded | `ok` | |
| Failed | `guest_failure` | `build_failed`, with the log's last error as the message |
| Cancelled | `cancelled` | `build_cancelled` |
| Lost | `internal_error` | `build_lost` |

`build --dry-run` runs `new_instance.sh --dry-run` in the foreground and reports the build plan it resolved: the profile, the MONTERO override, whether MONTERO goes in, where each came from, the target's Qt and Engine release, the mods, the overlay and its digest, who owns Engine's preload, the [internal drive](../scripts/build_scripts/BUILD_MPC.md#internal-drive), the health probe and the Settings entry, each `effective` or why not, whether the rootfs would be rebuilt, and the layers and snapshots that depend on it. It locks and writes nothing. `build inspect` reports the plan the build followed, and `inspect` the one recorded in `instance.env`, in the same form; an instance from before profiles is reported with MONTERO alone. See [Profiles](BUILDING.md#profiles).

| Refused plan | Status | Code |
| --- | --- | --- |
| MONTERO asked for on a target without Qt 6 or a stated release | `unsupported` | `montero_unsupported` |
| `ci` where neither MONTERO nor MPC's health probe can go in | `unsupported` | `instrumentation_unavailable` |
| `ci-minimal` with MONTERO's override on | `invalid_request` | `ci_minimal_instrumented` |
| Engine's `ci` with MONTERO's override off | `invalid_request` | `ci_needs_montero` |
| `--mods` without `ci`, or a mod that does not exist | `invalid_request` | `mods_need_ci`, `unknown_mod` |
| `--mods` for MPC, Force or MPC Sample, which MONTERO does not load into | `unsupported` | `mods_unsupported` |
| `ci` asking for `qengine-settings` on a release it is not fitted to | `unsupported` | `settings_unsupported` |
| An overlay with something it may not replace | `invalid_request` | `overlay_refused` |
| `--preload-owner launcher` for a firmware without Engine | `unsupported` | `preload_owner_unsupported` |
| `--internal-drive` for a product without one, or on the other generation's firmware | `unsupported` | `internal_drive_unsupported` |
| A writable disk that is a link to a file that is not there | `invalid_request` | `disk_link_broken` |
| A change to a kept rootfs without `--force` | `conflict` | `rebuild_required` |

A build started with a plan `new_instance.sh` refuses fails before any container runs, with the same message.

A failed build keeps its workspace for a look. `build prune --remove` deletes it with the record, but never a build whose cleanup still finds something of it attached.

## Reservations and leases
`reserve` gives a caller a session ID before launch, so a test that is interrupted mid-start can still find, collect from and stop what it started. A reservation locks nothing and expires unused after `--ttl`, ten minutes by default; `start --session ID` takes it up. `stop` works on a reservation too, and a start after that is refused with `session_stopped`.

`start --lease 15m` hands the session's supervisor a deadline, which covers every attempt of a restore. When it passes, the supervisor stops the VM whether or not any client is still there, records `lease_expired` as the failure, keeps every log and releases the instance. A change to the host's clock after the start does not move the deadline. On Linux a supervisor that is killed takes the VM of a leased session with it, and the session is reported `lost`. Sessions without `--lease` run until stopped.

`stop` spends its timeout in steps: power-off for the first 60%, QMP `quit` until 80%, then SIGTERM and SIGKILL. Engine OS does not act on the virtual power button, so a graceful stop ends in `quit`. If QEMU survives all of it, `stop` times out and the session stays stopping; run it again. A QEMU that dies with nobody having asked leaves the session `failed` with `qemu_failed`; a guest that powers itself off leaves it `exited`. Use `--force` when the disks do not matter, or to cut the power on a layer. `stop` returns once the instance is free again, a snapshot being made of the session included, or says in `steps` what still holds it.

## Guest access
`access prepare` waits for a prompt on the serial console, typing nothing before it, logs in as root, then starts the guest's own sshd for this boot with a key made for the session. Engine OS ships sshd disabled and root limited to keys, so everything goes under `/run/qengine` and nothing is written to the rootfs. The guest generates its host key there and sends the public half back over the console, and the session pins it. If SSH already gets in, nothing is started. `--identity KEY` uses a key the guest already accepts and starts nothing, for testing the guest's own sshd. `access probe` reports whether SSH gets in and the console accepts a connection, starting nothing.

Where the guest already runs its own sshd, as Legacy firmware does, `access prepare` stops it for the boot first. Long commands go to the console in short pieces, because an armv7 guest under TCG drops the end of a long line. A reboot clears `/run`, so run `access prepare` again after one. The session keeps every boot it has seen by boot_id. A guest that reboots while access is being prepared is prepared in its new boot.

Where SSH does not get in and the guest has no default route, or isolated no address on QEMU's network, `access prepare` configures its wired interface over the console with QEMU's own guest address. It changes the running kernel alone, nothing on disk, and records the interface under `access.nic`. MPC Sample needs this: connman turns wired networking off each time the application starts. Access prepared before the application starts, or before it restarts, is lost, so run `access prepare` again.

After a restore, SSH answers with the origin session's keys. `access prepare` replaces them before it reports access, so run it there too, unless `--observe` already has. See [Restoring](#restoring).

`exec` runs its arguments in the guest, quoted for its shell. Without `--json` the guest's stdout and stderr pass straight through. With it they come back in the result. A guest command that exits non-zero is `guest_failure` with `guest_exit_nonzero` and its status, output and signal in the details; failing to reach the guest is `transport_failure`. The two never mix, even for a command that exits 255. `exec` returns when the command ends. A process it leaves in the background runs on, but its output from then on is lost, so send it to a file. `--timeout` abandons the command, which may keep running in the guest; the details say whether it had `started` and hold the end of its output.

## Network
A guest is on QEMU's user network. It reaches whatever the host does, and the host's own loopback services at `10.0.2.2`. `start --network isolated` takes all of that away:

| With `--network isolated` | |
| --- | --- |
| Still works | SSH, `exec` and everything over it, `--forward tcp:...`, Legacy Engine's VNC, the screen, input, the console and diagnostics |
| Still answered, by QEMU itself | Ping to `10.0.2.2`, DHCP, which gives an address and neither gateway nor DNS, and TFTP, which has no files to give. None of it leaves QEMU |
| Gone | The host, its loopback included, except the [host services](#host-services) you name, the LAN, the internet, name lookups and IPv6 |
| Refused | `--forward udp:...`, since the guest's answers would be dropped |

The guest runs nothing until its QEMU is seen to have that network and no other. Every rootfs has inMusic's telemetry hosts blocked with either network; isolation comes on top of that.

### Host services
`--host-service tcp:GUEST_PORT:HOST_ADDR:HOST_PORT`, repeatable, lets the guest connect to one TCP service of the host, on either network. The guest finds it at `10.0.2.100` and the guest port:

```sh
session=$(qengine reserve mpc-g2)
qengine start --session "$session" --network isolated --host-service tcp:8080:127.0.0.1:8000
qengine access prepare "$session"
qengine exec "$session" -- wget -q -T 10 -O - http://10.0.2.100:8080/
```

`HOST_ADDR` is an IPv4 address, not a name. One outside 127.0.0.0/8 needs `--allow-remote-host-service`. Anything in the guest can use the service, so give it one that holds nothing the guest should not have.

A service that is not running does not stop the start: `network.host_services` in the record has `listening_at_start`, and it can be started later. Until then the guest's connection opens and closes at once, so connecting alone does not show that the service is there. A session has at most 64 connections to its services at a time, and one whose service takes nothing of what the guest sent for ten minutes is closed.

### Layers and restores
Isolation carries over. Services never do, since the port on the host may be something else by then.

| Start | Network |
| --- | --- |
| `--from` or `--layer`, last isolated | Isolated, with `network.inherited`, unless you pass `--network default` |
| `--from` or `--layer`, last on the default network | The default one, unless you pass `--network isolated` |
| `--from` with the other network than the snapshot's | The one you pass. The guest's cable is pulled for two seconds as it resumes, so that it asks for a new address |
| `--from` a snapshot that had services | Refused with `host_service_required` until you pass `--host-service` for each of its guest ports, to any host port, or `--no-host-service` |
| `--layer` that had services | None, unless you pass them again |

Connections to a service that were open when the snapshot was made are gone in the restored guest. An older `qengine` refuses a snapshot that is isolated or has services, and an isolated layer. Do not use one to snapshot an isolated session: it does not write down that it was, and once the session's record is gone the snapshot is restored with a network.

## Health
`health --observe 10 --require-stable-app` samples the application's unit every second for ten seconds. It passes only if every sample saw the unit active and running, no restarts and the same application process in the unit's cgroup, by PID and start time, in the same boot. A launcher shell or helper in that cgroup never counts as the application. A lost sample fails the check. In a restored guest, no restarts means none since the snapshot, or since the first sample where it has no baseline, and `restored_app` has to pass as well until it has passed once; after that a test may restart the application.

The registry's `families.txt` says which unit and executable that is. `--unit` names another unit. Without it, `health`, `wait` and `collect` use the first of these the guest has loaded:

| Family | Units | Executables |
| --- | --- | --- |
| Engine | `engine.service`, `jp07.service` on early SC5000 | `/usr/Engine/Engine`, or a product-named one on Legacy, such as `/usr/Engine/JC11` or `/usr/JP07/JP07` |
| MPC and Force | `acvs.service`, `inmusic-mpc.service` on 2.x | `/usr/bin/MPC` |
| MPC Sample | `ac50.service` | `/usr/bin/MPC Sample` |
| HeadRush VX5 | `HV03.service` | `/usr/bin/HV03` |
| HeadRush on armv7, Alesis drum modules | Not recorded | Not recorded |

A family with nothing recorded fails `--require-stable-app` and `app-running` with `app_unsupported`. `--require-stable-engine` and `wait --until engine-running` are the same checks for Engine alone, refused elsewhere with `engine_only`.

| Observation | Source | Status |
| --- | --- | --- |
| `vm` | QMP | Whether QEMU reports the guest running |
| `guest_access` | SSH | Whether every sample reached the guest |
| `app_process` | systemd and the unit's cgroup | The stable-application check, with every sample |
| `engine_process` | systemd and the unit's cgroup | The same on Engine; unsupported elsewhere |
| `restored_app` | The snapshot's baseline | After a restore, whether the application is the same process, with no restart, no thread lost and its audio streams still open and moving. A guest found in another boot than the snapshot's fails it. A stream that restarts or stalls for one sample is reported and does not fail it; one that does not move between any two looks in the later half of the window does. `unavailable` without a baseline |
| `quit_history` | Journal | The application's exits logged in this boot, after a restore those since it. `unavailable` with `journal_incomplete` when the journal could not be read to its end |
| `build_identity` | The guest's manifest | `ok` when it is the instance's; `failed` for another build's (`stale_build_id`), the same build ID with other contents (`mismatch`) or none in the guest. On MPC, Force and MPC Sample also `failed` for a preloaded health probe that is not the build's, by digest or by the ID it sends |
| `mods` | MONTERO's log | `ok` when every mod the manifest lists was registered by the live Engine with its digest, or a build without MONTERO shows none in Engine's mappings; `failed` for another digest, a failed or unlisted registration; `unavailable` when it cannot be checked |
| `health_collector` | The collector | Whether it runs and keeps writing, and after a restore listens on the snapshot's channel |
| `ui_responsiveness` | The probe's heartbeat | `ok` while the live application's UI thread keeps sending: on Engine a QML timer, whose sequence has to advance across the window, on MPC, Force and MPC Sample the message loop each time it returns to its queue |
| `initialization` | The probe | `ok` when Engine's main view, its window, shown, and its deck properties are up. `unsupported` elsewhere |
| `visible_ui` | Screenshot | Not observed here; take one and classify it |
| `deck_activity`, `audio_output` | None yet | Unsupported |

`mods` is `unsupported` on any family but Engine. The probe's observations are `unsupported` on HeadRush and the Alesis drum modules, and in a build without a probe, ci-minimal and every build before manifests among them, and `disabled` where the profile wanted Engine's and MONTERO was turned off. `awaiting_first_sample` means the collector runs and has nothing from the live application yet: samples from a process that has since restarted are discarded, never reported for the new one. MPC sends its first once its UI thread is up, some 12 seconds after it starts on a fast host and over a minute in an armv7 guest under TCG, and `process_age_ms` says how long it has had. A collector that started after MPC, by `collector_age_ms`, has not seen what MPC sent before, so an MPC that hung earlier stays at `awaiting_first_sample`. `stale` means the last sample is older than `--stale-after`, three seconds by default and at least one, or on Engine that the sequence did not advance. MPC can keep its UI thread that long while it starts, loads or makes a project, or first draws a plugin's screen, so for one moment of `stale` ask again before calling it stalled. `shortened_sleeps` is how often nothing woke MPC's UI thread for half a second. It stays at or near 0, and one that keeps rising means MPC's timers have stopped, although the thread still answers and reads `ok`. After a restore the counts of a process from the snapshot are null, since they are the origin's too. A collector that has stopped or stopped writing leaves both `unavailable` with that reason, since a heartbeat gone quiet cannot tell a stalled UI from a stopped collector. `probe_not_loaded` is an MPC running without the library its build has. `application_not_observed` means the look at MPC's processes failed, as it can on a very busy host, and says nothing about MPC. Every age comes from the collector's clock in the guest; the host's clock is never compared with it. Reports carry counts and flags, never track names, paths or library contents.

`--require NAME`, repeatable, fails the request with `requirement_unmet` unless that observation is `ok`. Nothing required, a stable application included, is accepted from a guest whose manifest is not the session's build. Each observation carries its age. A stable process proves neither a responsive UI nor playback, and a responsive UI thread proves neither initialization, what is on the screen, nor playback.

## Screenshots and diagnostics
`screenshot` reads Legacy Engine's own VNC server where the instance has one, the frame from QEMU's VNC server under `egl-vnc`, and QMP `screendump` otherwise; `--method` picks one. It asks Legacy Engine's server for 32-bit pixels and takes its cursor, since on Qt 5.9 and 5.12 that server crashes Engine for a client that keeps its announced pixel format or leaves without the cursor. QEMU VNC shows only head 0, so take another head of a multi-head GPU with `--method qmp --head N`; a head the GPU lacks is refused, since QEMU 10.0 aborts on one. The result includes simple measures, the non-black fraction and the number of distinct colours sampled, for telling Engine's screen from a console.

`collect` writes into `--out`, within `--timeout`, whatever the session has, on any state from reserved to exited. It refuses a directory inside session storage and replaces files rather than writing through them:

| File | Holds |
| --- | --- |
| `session.json`, `launcher.log`, `supervisor.log` | The record and the host side of the run |
| `serial.log` | Everything on the console |
| `qmp-events.jsonl` | Every QMP event, with shutdowns and resets, followed for the whole session |
| `journal-stream.jsonl` | The guest journal as it streamed out, across reboots, kept after the VM |
| `journal.jsonl`, `journal.txt` | `journalctl -b 0` from the running guest |
| `quit-reasons.json` | The application's exits and restarts from the launcher and systemd, the current `/tmp/engine-quit-reason`, QMP shutdowns and QEMU's exit, with the build and the runtime they happened in |
| `identity.json` | The instance's manifest, the guest's checked against it, the mods the live Engine registered, the collector's snapshot, and the runtime's identity |
| `attempts/` | A restore's attempts, each with its logs and health report |
| `collect.json` | What was collected and what was missing, with why. A journal that did not arrive whole within the time is `truncated`, and `coverage.journal` in `quit-reasons.json` is `live_truncated` |

The journal streams once access is prepared, through a virtio-serial port QEMU writes straight to the session directory. A poweroff takes the guest's network down before the launcher's last lines reach any reader over SSH, and the port keeps them. On a guest without the port the supervisor follows the journal over SSH instead and can lose those lines. `access.journal` is `virtio` or `ssh` accordingly, or `none` with `--identity`, or if the guest did not say which in time; run `access prepare` again then. The stream ends at 512 MiB for as long as that QEMU runs, also across a guest reboot, and `journal_cut` in the record says when. The guest runs on, and its own journal still covers the boot under way. A supervisor that was killed no longer holds the stream to that size.

`serial.log` is held to 256 MiB the same way. At the limit QEngine keeps its first and last 32 MiB, with a line between them that says how much is gone, and records `serial_cut`.

The supervisor puts a session's logs on the disk every 5 seconds while QEMU runs. A host that loses its power may lose what came after the last time.

Quit reasons come from what the 5.3.0 launcher logs once Engine has exited, "Engine quit with reason: X", and from systemd's lines about the unit. Each exit names the Engine process it most likely ended and says what confirms it: `child_exit_seen` for a later Engine, a later start or stop of the unit or the end of the boot, `launcher_logged_after_exit` on a release whose launcher was reviewed to log only after the exit, 5.3.0 alone so far, `contradicted` when that process is still the live Engine, and otherwise `unconfirmed` or `unattributed`. `coverage.gaps` lists what the record cannot cover, a boot with no journal, a stream that ended at its limit, a launcher that logs no reasons, a release not reviewed. None of this needs MONTERO, so ci-minimal reports the same. `/tmp/engine-quit-reason` is reported as provisional, since a cancelled prompt can remove it while Engine stays up. A firmware whose launcher logs no reasons is marked unsupported; that includes every Legacy instance, whose unit runs Engine through QEngine's own wrapper, though systemd's lines about the unit still count. On systemd older than 235, which has no restart counter, health counts the unit's starts in this boot's journal instead.

The launcher's reasons are Engine's alone. For any other family the history is what systemd logged about the unit, with the process under `app_pid`, and `coverage` says so.

## Input
`input` touches a session's display and works its panel. One client sends at a time: a second gets `input_busy`, and so does `snapshot create`. QEngine sends nothing to a paused guest and fails with `guest_paused`.

Every press is released by the command that made it, also when it fails, times out or is interrupted. If the command is killed, the session's supervisor releases instead, and if the guest was paused in the middle, once it runs again. The details of a failure say whether something was `pressed` and `released`, with `release_by: "supervisor"` where that was left to it. A `control_refused` with `released: false` means that the application stopped taking the panel's messages after the press, so restart it before you go on. No command leaves a control held, so there is no shift with another button. A client stopped with SIGSTOP keeps a Legacy guest's touch down until it goes on or ends. Do not send input to a session from two versions of `qengine`, since an older one does not look for the other's.

### Touch
```sh
qengine input "$session" tap 640 640 --observe screen
qengine input "$session" drag 200 400 900 400 --duration 800
```

Coordinates are integers in the display's own pixels, from 0,0 at the top left, as in a screenshot. A point outside is refused before anything is sent. On a guest with several displays `--head N` is required, and so it is for `--observe` on a control and for `screen-stable`.

| Option | Default | Range |
| --- | --- | --- |
| `--hold MS`, how long a press lasts, and in a `drag` how long before it moves | 80 | 1 to 10000 |
| `--gap MS`, between the two of a `double-tap` | 80 | 1 to 2000 |
| `--duration MS`, the movement of a `drag` | 500 | 20 to 30000 |
| `--observe screen`, `--observe X,Y,W,H` | Not observed | |
| `--observe-timeout SECONDS` | 10 | |
| `--timeout SECONDS` | 30 | |

| Session | Touch goes through | `--observe` and `screen-stable` |
| --- | --- | --- |
| `vnc`, `none`, `sdl`, `cocoa` | QEMU's tablet | Yes |
| `egl-vnc` | QEMU's tablet | Yes, over QEMU's VNC, first head only |
| `sdl-gl` | QEMU's tablet | No, `no_frames`. Start with `--display vnc` or, for virgl, `egl-vnc` |
| Legacy Engine | Engine's own VNC server | Yes, over the same connection |

Legacy Engine's VNC server serves one client at a time, so close your viewer before sending input or waiting for the screen, and expect none to get in while a wait lasts.

### Results
Every input returns `sent`, `accepted` and `observed`, each `true`, `false` or `null`. `null` means QEngine cannot know, with the reason in `accepted_why` or `observed_why`, and is not an error.

| Field | `true` means | It does not mean |
| --- | --- | --- |
| `sent` | QEMU, Legacy Engine's VNC server or the panel's shim took every event | That the application got it |
| `accepted` | The panel's shim knew the control and handed it, release included, to a port the application has open. Always `null` for touch | That the application acted on it |
| `observed` | With `--observe`, the region changed after the input. `null` without it, and with `changing_before` where the region was changing already | That the input was the cause |

With `--observe`, a region that does not change in time is the error `not_observed`, with the whole result as its details. The input was sent all the same, so look before sending it again. Name a region that only your input changes: something that blinks slowly can pass for an answer. To know what a tap did, take a screenshot or ask the guest.

### Panel controls
`input ID controls` lists what the product has a name for, each with its actions and, under `checked`, the firmware versions it was seen to act on for this product, `null` where it never was. Controls and MIDI go through the panel's shim in the guest, so run `access prepare` first.

| Products | Named controls |
| --- | --- |
| Engine with two decks | `press` on `play-left`, `play-right`, `cue-left`, `cue-right`, `load-left` and `load-right` |
| `JP07`, `JP08`, `JP13`, `JP14` | `press` on `play` and `cue`. These load from the browser |
| `RMZ2`, `JP08`, `JP14` | Also `press` on `motor-left` and `motor-right`, or `motor` |
| MPC | `press` on `pad-1` to `pad-16`, `turn` on `dial`, `turn` and `touch` on `q1` to `q4` |
| `ACVA3` | Also `press` on its [buttons](../shims/mpcsurface/README.md#commands) |
| `ADA2`, `ADA2S` | `press` on `pad-1` to `pad-64` and the [buttons](../shims/mpcsurface/README.md#commands), `turn` on `dial`, `turn` and `touch` on `q1` to `q8` |
| `AC50` | `press` on `pad-1` to `pad-16` and the [buttons](../shims/mpcsurface/README.md#mpc-sample), `turn` on `dial`, `set` on `k1`, `k2`, `k3`, `volume` and `fader` |
| `HV03` | `press` on `ft1`, `ft2`, `preset`, `key`, `autotune`, `harmony`, `fx`, `select` and `phantom`, `turn` on `encoder-1` to `encoder-3`, `set` on `volume` |
| Legacy Engine, HeadRush on armv7, Alesis drum modules | None, `no_control_surface` |

```sh
qengine input "$session" control play-left press
qengine input "$session" control pad-1 press 120
qengine input "$session" control dial turn -3
```

| Action | `VALUE` |
| --- | --- |
| `press` | None, or a pad's velocity, 1 to 127, 100 by default |
| `turn` | Steps, -100 to 100 and not 0, negative for anticlockwise |
| `touch` | None |
| `set` | The position, 0 to 127, or 0 to 100 for `HV03`'s `volume` |

`--hold` is refused on Engine, whose panel times its own press. `HV03` always returns `accepted: null` with `shim_cannot_say`. So does an instance whose shims are too old to answer, until it is rebuilt.

### Raw MIDI
A control without a name can be sent as the panel's own MIDI. Channels count from 0 on every product, and the result says `raw: true`.

```sh
qengine input "$session" midi press 0 82
qengine input "$session" midi cc 0 100 1
qengine input "$session" midi sysex F0 7E 7F 06 01 F7
```

Notes and values are 0 to 127. A SysEx begins with `F0`, ends with `F7` and has at most 256 bytes. `HV03` takes `midi cc` alone. On `ACVA3`, note 88 on channel 0 makes MPC stop listening to its panel until `acvs.service` restarts, so `midi press 0 88` needs `--allow-panel-stop`.

## Stable screen
`wait ID --until screen-stable` returns once the display has not changed for a while. `app-running` comes before an application has drawn its interface, so wait for the screen before the first tap, and again after one that opens a page.

```sh
qengine wait "$session" --until screen-stable --period 5s --min-lit 0.02 --ignore 1100,0,180,40 --timeout 120
```

| Option | Effect |
| --- | --- |
| `--period 2s` | How long the screen has to be still, 0.1 to 600 seconds, 2 by default; `500ms` works too. Something that blinks more slowly than this passes for still |
| `--interval MS` | Between two frames, 50 to 10000, 500 by default. A change that comes and goes between two is missed. Each frame costs a Legacy guest, whose Engine draws and sends it itself: about 17% more CPU under TCG at 500 on SC5000 1.0.1, so give `2000` there |
| `--region X,Y,W,H` | Watches this part alone |
| `--ignore X,Y,W,H` | Leaves this part out, repeatable. A clock, a meter or a blinking cursor never stops, so without this the wait times out |
| `--min-lit FRACTION` | Also needs this share of the watched pixels lit, 0 to 1 |
| `--head N` | The display, on a guest with several |

A black screen or a console is as still as a finished page. The result has `lit_fraction`, and `dark` below 0.02. Engine's own pages are mostly black, so take the `--min-lit` you need from a `screenshot` of the page you wait for: its `nonblack_fraction` is the same measure.

So is a splash screen, and Engine's is brighter than the first page after it. To wait for a page, watch a part of it that is dark until then, such as the button you will tap: `--region 1050,48,170,56 --min-lit 0.9` is `Next` on `JP24` 5.4.0.

The result also has `still_ms`, `waited_ms`, `frames`, the display's size, the region watched and `changes`. `changing` lists up to eight areas that kept changing, most often first. A wait that times out fails with `screen_unstable` and the same details, so `changing` is where to look for what to ignore, or with `screen_dark` when the screen was still but not lit enough. Time the guest spends paused does not count as still.

## Remote hosts
Add `--host HOST` to run a command on another Linux machine over ssh, a Raspberry Pi for its KVM for example. The `qengine` there does the work and owns the locks, records, leases and processes; the one here carries the request over and brings the result and files back. Nothing listens on the host in between, and no daemon runs there.

```sh
scripts/remote/setup_host.sh pi1
qengine host probe pi1
qengine push jp07-test --host pi1
session=$(qengine reserve jp07-test --host pi1)
qengine start --session "$session" --lease 15m --require-accel kvm --ephemeral
qengine access prepare "$session"
qengine screenshot "$session" build/setup.png
qengine collect "$session" --out build/boot.1
qengine stop "$session"
```

`HOST` is an alias from your ssh config, or `[user@]name`, in letters, digits, `.`, `_` and `-`. Give a port, an IPv6 address or a jump host an alias. QEngine uses your ssh config, keys and known_hosts as they are and never answers a question for you, so connect to a new host once by hand and check its key. It does not forward your agent, X11 or any port. A connection master of yours is used where one is running. It needs OpenSSH 8.7 or later here.

### Setup
`setup_host.sh HOST...` builds the CLI in Docker as a static binary for the host's architecture and installs it with the launcher scripts and registry in `~/qengine-host`. The host needs QEMU, and neither Rust nor Docker. `qengine host probe` compares `install.json` there, which holds the revision, whether the checkout had changes and the binary's digest, with the binary that answers. Run the script again after an update here: a host whose API or protocol version differs is refused with `remote_cli_incompatible` before anything is copied or started. An update leaves the host's instances, layers, snapshots and sessions alone.

Set `QENGINE_REMOTE_ROOT` for both the script and `qengine` to install somewhere else, as `~/NAME` or `/PATH`. `~/qengine` belongs to the Pi chroot and the test scripts.

### References
A remote session is named `HOST:ID`. `reserve` prints that, `start` and `session list` show it, and every command that takes a session takes it without `--host`. The connection may go away at any time: a new shell finds its sessions with `qengine session list --host HOST`.

| Works on another host | Local alone |
| --- | --- |
| `inspect`, `instance`, `reserve`, `start`, `stop`, `wait`, `session`, `layer`, `snapshot`, `access`, `exec`, `health`, `screenshot`, `input`, `collect` | `version`, `product`, `firmware`, `build`, which refuse `--host` with `host_unsupported` |

Instances, layers and snapshots are named per host, and nothing moves a layer or snapshot between hosts. A remote command differs from a local one in this:

- `start` uses `--profile boot` unless you name a profile, since an ssh login has no display and no PipeWire.
- Launcher settings in your shell, such as `MEM`, are not passed on. The instance's own are.
- `--drive`, `--read-only-drive` and `--identity` name files on the host, by absolute path. `--host-service` names a service of the host the guest runs on, so `127.0.0.1` there is the host's loopback and not yours.
- `collect --out` and `screenshot` write here. The result has your path, and the host's as `host_path`. Other paths in a result are the host's.
- `start` is refused with `host_kills_sessions` where logind ends your processes at logout. Set `KillUserProcesses=no` there.

### Push
`push` copies the disks, kernel, its `.info`, initrd and `build-info.json`, and points the copy's `instance.env` at them; the source does not change. It locks the source, so stop a guest that writes to it first. Holes stay holes. Only what the host lacks is sent, 1 MiB at a time, each piece checked by SHA-256 and read back from the host's disk at the end. The instance appears, or changes, once everything is there. After an interruption run `push` again and it goes on from what arrived.

| Refused with | When |
| --- | --- |
| `source_busy`, `push_busy` | A guest or build writes to the instance here, or another push of it is under way |
| `instance_busy` | A session uses it on the host |
| `dependents_exist` | Layers or snapshots on the host were made over its images, and something would change |
| `data_changed_on_host` | The data disk, SD card or internal drive changed there since the last push, as any session that writes to the instance changes it. `--keep-data` keeps the host's and updates the rest, `--replace-data` overwrites it. A changed rootfs is always replaced |
| `disk_missing_on_host`, `path_taken_on_host`, `instance_env_unreadable` | The host's `instance.env` names a disk that is not there, a new image would replace a file that is not the one it names, or it cannot be read. Nothing is replaced that `push` has not compared |
| `insufficient_space` | The new files do not fit beside the old ones, which stay until the copy is whole |
| `instance_unsupported_on_host` | The host has no QEMU for the architecture, or the application cannot run there, as arm64 Engine cannot under KVM on a Pi 4 |

Kernels are shared between instances in `build/kernels`, by digest, and stay when an instance is removed.

### Tunnels
A guest's VNC and forwards listen on the host's loopback. `tunnel HOST:ID` listens on a free port of `127.0.0.1` here, prints it as `endpoint` and carries connections to the session until you stop it or the session ends:

```sh
qengine tunnel "$session"
qengine tunnel "$session" --to forward --guest-port 80 --port 8080
```

`--to` takes `vnc`, `ssh`, `engine-vnc` for Legacy Engine's own server, or `forward`. The key for the guest's SSH stays on the host, so use `exec` for commands. UDP forwards cannot be tunnelled.

### Lost connections
| Code | Means |
| --- | --- |
| `host_unreachable`, `host_auth_failed`, `host_key_refused` | ssh did not get in, and nothing was asked of the host |
| `remote_cli_missing`, `remote_cli_incompatible` | Run `setup_host.sh` |
| `host_connection_lost` | The connection ended during the command. `details.request` is `not_sent` or `may_have_run` |
| `transfer_incomplete` | Some collected files did not arrive. The host keeps them, and the next `collect` brings them under `earlier/`. A file only a newer `qengine` there knows of lands in `other/` |

These are all `transport_failure` or `unsupported`. A guest command's own exit status, 255 included, is in `details.exit_code` of `guest_exit_nonzero` as it is locally.

QEngine never sends a command twice. When `start` loses its connection it asks the host what became of the reservation and reports that with `reconciled: true`, or fails with `details.state`: `reserved` or `not_started`, which are safe to start again, or `unknown`. `exec`, `wait`, `health`, `input` and `screenshot` end on the host when you go away, a drag letting go first, though the guest's own command may run on. `start`, `stop`, `access prepare`, `collect` and the commands that make or remove something run to their end.

A session outlives the connection that started it. Give one that nobody may come back for a `--lease`, which the host enforces by itself. Its diagnostics stay there until `session prune --remove HOST:ID`. A host that restarted reports its sessions as `lost`, and their instances and layers are free again.

## Python
`python/` holds a client that runs `qengine` with argument arrays and `--json`, maps statuses and error codes to exceptions, and offers a session context manager that collects and stops even when the body raises. Pass `stop_force=True` where the disks do not matter, since a stop otherwise waits for a power-off inMusic's firmware never makes. `start --from` is `from_snapshot`, `drive` and `read_only_drive` take one image or a list, `Session.snapshot` makes a snapshot, and `RestoreFailed.reason` holds the last attempt's reason. `python/examples/first_slice.py` boots an instance of any family with an application recorded, checks it is stable and takes a screenshot:

```sh
uv run --project python python python/examples/first_slice.py api-boot-jp24 --accel hvf --out build/boot.1
```

`QEngine(host="pi@pi-engine.local")` works on another host over ssh. `push` copies an instance there, with `keep_data=True` or `replace_data=True` where its data disk has changed since, and `host_probe` says what the host can run. A session's `id` is then its reference, `HOST:ID`, and its collected files and screenshots land here, while `drive` and `read_only_drive` name files on the host. `run` never adds the host, `run_on_host` does.

The client never sends a command again. A connection that fails raises `TransportFailure` with a code such as `host_unreachable` or `host_connection_lost`, and `details` says whether the command may have run, so look at the session before repeating one. The session context manager still tries to collect and to stop, once each. With `--host`, `first_slice.py` checks that a `ci-minimal` build is uninstrumented, probes the host, pushes the instance and runs it there:

```sh
uv run --project python python python/examples/first_slice.py jc11s-5.4.0 --host pi@pi-engine.local --out build/boot.2
```

`python/examples/snapshots.py` boots once, snapshots the guest, runs two restores at once, cuts the power on a third and boots its layer again. It removes the layers and the snapshot when it ends:

```sh
uv run --project python python python/examples/snapshots.py acvg-3.11.0 --accel tcg --out build/snapshots.1
```

`Session.tap`, `double_tap`, `drag`, `control`, `midi_press`, `midi_cc` and `midi_sysex` send input and return its result as it is, so check `accepted` and `observed` for `None` as well as `False`. `wait_screen_stable` waits for the screen. `InputBusy`, `NotObserved`, `UnknownControl`, `ScreenUnstable` and `ScreenDark` are the errors with a class of their own. `python/examples/first_run.py` taps through an application's first pages, with a screenshot before and after each tap. This one presses NEXT on the welcome page of the MPC Live III on 3.11.0:

```sh
uv run --project python python python/examples/first_run.py acvg-3.11.0 --out build/first-run.1 --tap 640,640
```

`python/examples/host_service.py` starts an isolated guest with one host service, fetches a file from it and shows that another loopback port of the host is out of reach:

```sh
uv run --project python python python/examples/host_service.py acvg-3.11.0 --out build/host-service.1
```

## Launcher settings
`run_qemu.sh` takes these from the environment, for sessions and by hand:

| Variable | Effect |
| --- | --- |
| `LISTEN_ADDR` | Binds the SSH forward and QEMU VNC to this IPv4 address instead of every interface |
| `HOSTFWD` | Extra forwards, space separated, as `tcp:127.0.0.1:8086-:80` |
| `QMP_SOCKET` | Unix socket for a QMP monitor |
| `SERIAL_SOCKET`, `SERIAL_LOG` | Serial console on a unix socket, recorded to a file |
| `QMP_EVENT_SOCKET` | A second QMP monitor, so one client can follow events while others send commands |
| `SNAPSHOT=1` | Writes nothing back to the disks |
| `LAYER_DIR` | Opens `rootfs.qcow2`, `data.qcow2` and any `sd.qcow2` in this directory in place of the instance's images; not with `SNAPSHOT=1` |
| `EXTRA_DRIVES` | Drives for this run, space separated, as `SERIAL:rw:PATH` or `SERIAL:ro:PATH`, with a serial of `qengine-` and 12 hex digits. With `LAYER_DIR` a `rw` one is opened from `drive-HEX.qcow2` there |
| `LOADVM` | Resumes the state saved under this tag in `LAYER_DIR` |
| `START_PAUSED=1` | Starts the guest paused, until QMP `cont` |
| `DIAG_LOG` | A virtio-serial port named `org.qengine.diag`, whose output QEMU appends to this file |
| `MONTERO_SESSION` | Passed to the guest's service manager as `systemd.setenv=MONTERO_SESSION=...`, so Engine and the health collector start with it; letters, digits, `.`, `_` and `-`, at most 32 |
| `GUEST_NETWORK=isolated` | Cuts the guest off as `--network isolated` does |
| `HOST_SERVICES` | Host services, space separated, as `8080:127.0.0.1:8000`: the guest's port, then the host's IPv4 address and port |
| `HOST_SERVICE_HELPER` | Path of the `qengine` binary, which `HOST_SERVICES` needs; letters, digits, `.`, `_`, `-` and `/` only |

Paths must be absolute, without commas or whitespace. Set the last three in the environment, by hand only: an `instance.env` that assigns them is ignored, and a session takes them from its own options.

## Tests
`cargo test` runs the real `run_instance.sh` against a stub QEMU and checks that the argv it execs equals the one `inspect` resolved, for fixture instances and for any in `build/instances`. Session and guest tests start a stand-in QEMU that serves QMP with a small guest behind it, a console, sshd, the application's unit, a journal, a display and what input it is sent, so nothing boots. Layer and snapshot tests give it a stand-in `qemu-img` and image format, and a guest that runs qengine's scripts in a real shell behind its console and SSH. Build tests run a stand-in `new_instance.sh` with the real `build_job.sh` and `cancel_build.sh` against a fake `docker` that runs containers as host processes and keeps a loop-device table, so nothing is built. Identity tests run the real `new_instance.sh` with a stand-in extractor and builder, for the manifest's publication, and the collector's ordering and generation rules through its `replay` mode, built with the host's `cc`. Instrumentation tests read small ext4 images made with the host's `mke2fs`, and are skipped without it. Remote tests put a stand-in `ssh` between two checkouts on this machine and cut it at chosen bytes, so only a real host checks ssh itself. Outside the layer and restore tests the stand-in recognises qengine's probes by their shape, so only a real boot checks those scripts, and nothing but a real one checks QEMU saving and loading a guest. The Python client has its own tests: `uv run --project python python -m unittest discover -s python/tests`. Run `cargo fmt --check` and `cargo clippy --all-targets` too.
