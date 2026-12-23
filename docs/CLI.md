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
| `reserve NAME` | Reserves a session ID before anything starts and prints only the ID |
| `start NAME`, `start --session ID` | Starts a detached session, under a reservation's ID when given one |
| `start NAME --layer LAYER`, `start NAME --from SNAPSHOT` | Starts one that writes to a [layer](#layers), or resumes a copy of a [snapshot](#restoring) |
| `layer list [INSTANCE]`, `layer inspect INSTANCE LAYER` | Layers, the space they take, the session using each and whether it can start |
| `layer remove INSTANCE LAYER` | Deletes a layer, refused with `layer_busy` while a session is on it |
| `snapshot create ID SNAPSHOT` | Snapshots a running session's disks and memory |
| `snapshot list [INSTANCE]`, `snapshot inspect INSTANCE SNAPSHOT` | Snapshots, and whether one would resume here with the launch given |
| `snapshot remove INSTANCE SNAPSHOT` | Deletes a snapshot; sessions restored from it have their own copies |
| `session list`, `session inspect ID` | Sessions on this host, checked against the live processes and QMP |
| `wait ID --until STATE` | Waits for `running`, `qmp`, `exited`, `guest-access`, `service-active --unit U`, `app-running` or, for Engine alone, `engine-running`; a timeout ends only the wait |
| `access prepare ID [--set-clock]`, `access probe ID` | Sets up SSH into the guest for this boot, and sets a restored guest's clock if asked, or reports what access it gives now |
| `exec ID -- ARGV...` | Runs a command in the guest |
| `health ID` | Observes the VM, guest access, the application, the build's identity and, where the build has it, the health probe over a window |
| `screenshot ID PATH` | Saves the display as a PNG |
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
Pass `--json` for one JSON document on stdout per command, success or failure. Diagnostics go to stderr. Every document has `api_version`, `operation`, `id` and `status`, then `result` or `error`. Callers branch on `status` and `error.code`; messages may change.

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

## Inspection
Inspection only reads. It never sources `instance.env`: it parses the assignments `new_instance.sh` writes and people edit, including `export`, quoting and `printf %q` escapes, and rejects anything whose value depends on running code, such as `$(...)`, `$VAR`, commands, redirections or an unquoted `~`, with its line and column. Keys that would change the launcher itself, such as `PATH`, `QEMU_DIR` or `OPTIND`, make the instance invalid.

It follows the launcher's rules for what reaches QEMU. A plain `MEM=2048` in `instance.env` does nothing unless the shell already has `MEM`; `export MEM=2048` always applies. Inspect lists such keys as ignored, along with keys the launcher does not read at all.

Inspect reports the build's identity from the instance's `build-info.json`, as the build wrote it: the build ID, firmware digest, product, architecture and release, and the QEngine version, revision and profile it was built with. It never boots the guest and never reads the revision from the checkout qengine runs from, so an instance keeps reporting its own build after qengine is rebuilt at another revision. An instance built before manifests reports `unknown`. See [Identity](BUILDING.md#identity).

Inspect reports under `snapshot_support` whether that launch can be snapshotted; see [Snapshots](#snapshots).

Inspect runs QEMU's help queries to learn whether it serves virgl and which sound devices it has, as the launcher does. It does not run a QEMU binary that `instance.env` itself chooses through `QEMU_BIN` or `BUILD_DIR`; those answers are reported as unprobed, while `start`, which is about to run that binary, asks it, and so does `snapshot inspect`. `--no-host-probe` skips the queries altogether.

## Sessions
`start` takes the instance's `.run.lock`, the lock `run_instance.sh` and builds take, and QEMU holds it until it exits. A session that writes the instance's own images holds it alone: a second start fails with `conflict` and names the running session. Sessions started with `--ephemeral`, `--layer` or `--from` share it with each other, each on ports of its own; see [Sharing an instance](#sharing-an-instance). A start that cannot work, a missing disk, an unknown display mode or a required accelerator this host lacks, fails before anything is created or locked. So does a shell with `QEMU_EXTRA_ARGS` set, since those arguments could add a listener or a process the session cannot follow.

Every session listener is private. The SSH forward, QEMU VNC and any `--forward` bind to 127.0.0.1; QMP and the serial console are unix sockets in a directory only you can enter, under `$XDG_RUNTIME_DIR/qengine` or `/tmp/qengine-UID`. Records, logs and the serial log stay in `build/sessions/ID` after QEMU exits, or under `QENGINE_STATE_DIR`.

| Option | Effect |
| --- | --- |
| `--ephemeral` | QEMU `-snapshot`: nothing is written back to any disk. Not with `--layer`, `--from` or `--write-base` |
| `--layer LAYER` | Writes to a named layer, made if it is not there; see [Layers](#layers) |
| `--from SNAPSHOT` | Resumes a copy of a snapshot, with `--observe`, `--attempts` and `--set-clock`; see [Restoring](#restoring) |
| `--write-base` | Writes the instance's images although layers or snapshots [depend](#dependents) on them |
| `--display MODE`, `--gl`, `--no-gl` | As `run_instance.sh` |
| `--audio-backend none` | Keeps the guest's sound card with no host audio device |
| `--forward tcp:8086:80` | Forwards a host port to the guest; `tcp::80` takes any free one |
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

The first start creates the layer. The next one boots the guest cold from what reached its disks. inMusic's firmware ignores the power button, so run `sync` or `poweroff` in the guest before stopping a layer you mean to keep.

| Form | Writes go to | After the session |
| --- | --- | --- |
| `start NAME` | The instance's own images | Kept |
| `--ephemeral` | QEMU's temporary overlays | Discarded |
| `--layer LAYER` | The named layer | Kept until `layer remove` |
| `--from SNAPSHOT` | A copy of the snapshot, resumed | Discarded |
| `--from SNAPSHOT --layer LAYER` | The same copy, as a new layer | Kept until `layer remove` |

Layers are in `build/layers/INSTANCE/NAME` and snapshots in `build/snapshots/INSTANCE/NAME`. A name takes up to 64 letters, digits, `.`, `_` and `-`, starts with a letter or digit, and is the instance's own: two instances can each have a `setup`. In JSON output the envelope's `id` is `INSTANCE/NAME`. `layer inspect` gives `size_bytes`, the space it takes, `in_use_by`, the session on it, and `usable` with `problems`. Both `remove` commands work after the instance is gone. A layer or snapshot that is a link is refused with `layer_unreadable` or `snapshot_unreadable`, a layer whose overlay is a link or shares its file with another name is refused with `overlay_corrupt`, and layers need a checkout whose path has no comma or space.

Layers and snapshots hold inMusic's firmware, and whatever the guest had on its disks and in memory: accounts, passwords and keys. QEngine makes them readable by you alone. Never put one where others can fetch it, a public CI cache included.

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

`run_instance.sh` by hand warns, runs and leaves them unusable. Editing an image with `debugfs` does the same without a warning. `layer remove` cannot see a run by hand with `LAYER_DIR`, so stop that first. Those that are unusable already no longer stop a plain `start`, but still count for a rebuild or a removal. `build --dry-run` lists them under `dependents` and is not refused. An instance whose directory of layers or snapshots cannot be read is treated as having some: `start` and `instance remove` fail with `io_error` and `new_instance.sh` with `dependents_unreadable`, whatever the options.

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

`snapshot create` needs a session on a layer or itself restored, or it fails with `layer_needed`. It pauses the guest while QEMU writes its memory and the disks are copied, then lets it run on, also when the create fails. `--timeout`, 300 seconds by default, bounds it, and past that nothing is published. Until it ends, every guest command and another create fail with `session_busy`. A guest that was paused already stays paused.

Run `access prepare` first and let the application settle: `app-running` and a passing `health` can come a minute or two before it draws its interface and opens its audio, so take a `screenshot`. The snapshot then records a baseline: the application's process, threads and open audio streams, which `--observe` and `health` hold a restored guest to. One made too early has no streams in `baseline.pcms`, so its restores are not checked for losing them, and may hold a thread that ends once loading does, so every restore of it fails with that thread gone. Without access it is made with no baseline, and `baseline_problem` says why.

`inspect` reports under `snapshot_support` what the launch it resolved allows, with reasons, and `start` puts the same in its result. Layers work with every launch.

| Launch | Snapshots |
| --- | --- |
| A virgl display, `sdl-gl` or `egl-vnc` | Unsupported; start with `--display vnc` or `--no-gl` |
| virtio-sound, which Legacy Engine has, and armv7 on Debian's kernel | Unsupported |
| KVM | Unsupported |
| TCG with Engine, MPC or MPC Sample | Supported |
| TCG with Force | Untested, `product_untested` |
| TCG with any other family | Untested, `family_untested` |
| HVF with arm64 `JP24` or `ACVG` | Supported |
| HVF with any other arm64 product | Untested, `product_untested_hvf` |

Unsupported is refused with `snapshot_unsupported`, by `create` before the guest is paused and by `start --from` before anything is copied. Untested runs. MPC has been tried idle, not while playing, which `notes` repeats. On the armv7 models MPC's audio watchdog can kill one of its threads after a restore, so pass `--observe` and `--attempts` there.

### Compatibility
A snapshot resumes only on the host and QEMU that made it. `start --from` compares the two launches before copying anything and refuses a difference with `snapshot_incompatible`, or `base_changed` where the instance's images are among them, each one in `details.mismatches`.

| Has to match | May differ |
| --- | --- |
| The host, the QEMU binary, version and package, and the machine type and its options | Ports and forwards |
| The instance's build, product and disks | `--audio-backend` |
| The kernel and initrd files, and the kernel command line | The lease and timeouts |
| The accelerator, CPU, CPU count, memory and every guest device | |

If you name no display, `--gl` or `--no-gl`, the restore takes the snapshot's. Nothing else is taken over: set `MEM`, `CPU` and the like as they were when it was made, which `details.launched_with` lists. Updating QEMU or refreshing the shared kernel with `get_kernel.sh` ends every snapshot made with the old one, while layers keep working.

`snapshot inspect INSTANCE NAME` makes the same comparison with the launch its own `--display`, `--gl`, `--no-gl` and `--ignore-env` describe, so give it the options you would give `start`. It reports `usable`, `problems`, `mismatches`, and under `copy` the space a copy needs where session records are kept, with `insufficient_space` among the problems when it does not fit. `--require-usable` fails unless it would resume. `snapshot list` checks only the files and the base images, and says so with `checked: "cheap"`.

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
| `launch_changed` | `conflict` | QEMU or a kernel file is no longer the one the session was started with, so a snapshot could not be matched to it |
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

The `problems` of a layer or snapshot use the codes above and `layer_restoring`, `overlay_missing` and `overlay_changed`. The `reasons` and `notes` of `snapshot_support` are `virgl`, `virtio_sound`, `kvm`, `family_untested`, `product_untested`, `product_untested_hvf`, `accel_untested`, `unplanned_arguments`, `mpc_under_load`, `mpc_gen1_restores` and `same_host`.

## Builds
`build` runs `new_instance.sh` with the options it would take by hand, `--device`, `--size`, `--product-code`, `--audio-card-name`, `--profile`, `--montero`, `--no-montero`, `--montero-auto`, `--mods`, `--overlay`, `--no-overlay`, `--preload-owner`, `--binwalk`, `--force` and `--remove-dependents`, under a supervisor in its own process session, as `start` runs `run_instance.sh`. It takes the instance's `.run.lock` first and passes it down, so a build of an instance that a session or another build is using fails with `conflict` and names it, and a session cannot start on an instance while it builds. A build that would replace a disk under layers or snapshots fails with `dependents_exist`; see [Dependents](#dependents). A firmware path that is not a file is refused before anything is created. `build` returns once `new_instance.sh` runs and prints the build's ID; `--wait` waits for the outcome instead. `build wait`, `--wait` and `build cancel` return once the build has let go of the instance too, so a `start` right after one works. If a finished build still holds the instance when the time runs out, waiting fails with `wait_timeout`, and `build cancel` says so in its steps.

The record, `build.log` and `supervisor.log` stay in `build/builds/ID` beside the build's own files, described in [Isolation](BUILDING.md#isolation). `build inspect` adds what the scripts recorded as they went: the phase, every container with its Docker ID, the pinned images, the privileged container's loop device and mount, and whether each has been released.

`build cancel` sends `new_instance.sh` SIGTERM, and it removes its own containers and loop devices and nothing else's. Once it has exited, after any build, the supervisor runs `cancel_build.sh` again and records the result as `cleanup`; `cancel` fails with `cleanup_incomplete` if anything of the build is left. A new instance the build created is removed if the build put nothing in it. An existing one keeps its files unless the build had begun replacing them, and then `inspect` reports it incomplete with `build_unfinished`, `run_instance.sh` refuses it, and the next build uses the settings the replaced rootfs was built with. If the supervisor has died, `cancel` and `prune` clean up themselves, killing only a builder that is still the recorded process.

| Outcome | `build wait` status | Code |
| --- | --- | --- |
| Succeeded | `ok` | |
| Failed | `guest_failure` | `build_failed`, with the log's last error as the message |
| Cancelled | `cancelled` | `build_cancelled` |
| Lost | `internal_error` | `build_lost` |

`build --dry-run` runs `new_instance.sh --dry-run` in the foreground and reports the build plan it resolved: the profile, the MONTERO override, whether MONTERO goes in, where each came from, the target's Qt and Engine release, the mods, the overlay and its digest, who owns Engine's preload, the health probe and the Settings entry, each `effective` or why not, whether the rootfs would be rebuilt, and the layers and snapshots that depend on it. It locks and writes nothing. `build inspect` reports the plan the build followed, and `inspect` the one recorded in `instance.env`, in the same form; an instance from before profiles is reported with MONTERO alone. See [Profiles](BUILDING.md#profiles).

| Refused plan | Status | Code |
| --- | --- | --- |
| MONTERO asked for on a target without Qt 6 or a stated release | `unsupported` | `montero_unsupported` |
| `ci` where MONTERO cannot go in | `unsupported` | `instrumentation_unavailable` |
| `ci-minimal` with MONTERO's override on | `invalid_request` | `ci_minimal_instrumented` |
| `ci` with MONTERO's override off | `invalid_request` | `ci_needs_montero` |
| `--mods` without `ci`, or a mod that does not exist | `invalid_request` | `mods_need_ci`, `unknown_mod` |
| `ci` asking for `qengine-settings` on a release it is not fitted to | `unsupported` | `settings_unsupported` |
| An overlay with something it may not replace | `invalid_request` | `overlay_refused` |
| `--preload-owner launcher` for a firmware without Engine | `unsupported` | `preload_owner_unsupported` |
| A change to a kept rootfs without `--force` | `conflict` | `rebuild_required` |

A build started with a plan `new_instance.sh` refuses fails before any container runs, with the same message.

A failed build keeps its workspace for a look. `build prune --remove` deletes it with the record, but never a build whose cleanup still finds something of it attached.

## Reservations and leases
`reserve` gives a caller a session ID before launch, so a test that is interrupted mid-start can still find, collect from and stop what it started. A reservation locks nothing and expires unused after `--ttl`, ten minutes by default; `start --session ID` takes it up. `stop` works on a reservation too, and a start after that is refused with `session_stopped`.

`start --lease 15m` hands the session's supervisor a deadline, which covers every attempt of a restore. When it passes, the supervisor stops the VM whether or not any client is still there, records `lease_expired` as the failure, keeps every log and releases the instance. Sessions without `--lease` run until stopped.

`stop` spends its timeout in steps: power-off for the first 60%, QMP `quit` until 80%, then SIGTERM and SIGKILL. Engine OS does not act on the virtual power button, so a graceful stop ends in `quit`. If QEMU survives all of it, `stop` times out and the session stays stopping; run it again. Use `--force` when the disks do not matter, or to cut the power on a layer. `stop` returns once the instance is free again, a snapshot being made of the session included, or says in `steps` what still holds it.

## Guest access
`access prepare` waits for a prompt on the serial console, typing nothing before it, logs in as root, then starts the guest's own sshd for this boot with a key made for the session. Engine OS ships sshd disabled and root limited to keys, so everything goes under `/run/qengine` and nothing is written to the rootfs. The guest generates its host key there and sends the public half back over the console, and the session pins it. If SSH already gets in, nothing is started. `--identity KEY` uses a key the guest already accepts and starts nothing, for testing the guest's own sshd. `access probe` reports whether SSH gets in and the console accepts a connection, starting nothing.

Where the guest already runs its own sshd, as Legacy firmware does, `access prepare` stops it for the boot first. Long commands go to the console in short pieces, because an armv7 guest under TCG drops the end of a long line. A reboot clears `/run`, so run `access prepare` again after one. The session keeps every boot it has seen by boot_id.

Where SSH does not get in and the guest has no default route, `access prepare` configures its wired interface over the console with QEMU's own guest address. It changes the running kernel alone, nothing on disk, and records the interface under `access.nic`. MPC Sample needs this: connman turns wired networking off each time the application starts. Access prepared before the application starts, or before it restarts, is lost, so run `access prepare` again.

After a restore, SSH answers with the origin session's keys. `access prepare` replaces them before it reports access, so run it there too, unless `--observe` already has. See [Restoring](#restoring).

`exec` runs its arguments in the guest, quoted for its shell. Without `--json` the guest's stdout and stderr pass straight through. With it they come back in the result. A guest command that exits non-zero is `guest_failure` with `guest_exit_nonzero` and its status, output and signal in the details; failing to reach the guest is `transport_failure`. The two never mix, even for a command that exits 255. `--timeout` abandons the command, which may keep running in the guest.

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
| `quit_history` | Journal | The application's exits logged in this boot, after a restore those since it |
| `build_identity` | The guest's manifest | `ok` when it is the instance's; `failed` for another build's (`stale_build_id`), the same build ID with other contents (`mismatch`) or none in the guest |
| `mods` | MONTERO's log | `ok` when every mod the manifest lists was registered by the live Engine with its digest, or a build without MONTERO shows none in Engine's mappings; `failed` for another digest, a failed or unlisted registration; `unavailable` when it cannot be checked |
| `health_collector` | The collector | Whether it runs and keeps writing, and after a restore listens on the snapshot's channel |
| `ui_responsiveness` | The probe's heartbeat | `ok` while the live Engine's QML timer keeps sending and the sequence advances across the window |
| `initialization` | The probe | `ok` when Engine's main view, its window, shown, and its deck properties are up |
| `visible_ui` | Screenshot | Not observed here; take one and classify it |
| `deck_activity`, `audio_output` | None yet | Unsupported |

`mods` and the probe's observations are `unsupported` on any family but Engine. The probe's are too in a build without it, ci-minimal and every build before manifests among them, and `disabled` where the profile wanted it and MONTERO was turned off. `awaiting_first_sample` means the collector runs and has nothing from the live Engine yet: samples from an Engine that has since restarted are discarded, never reported for the new one. `stale` means the last sample is older than `--stale-after`, three seconds by default and at least one, or the sequence did not advance. A collector that has stopped or stopped writing leaves both `unavailable` with that reason, since a heartbeat gone quiet cannot tell a stalled UI from a stopped collector. Every age comes from the collector's clock in the guest; the host's clock is never compared with it. Reports carry counts and flags, never track names, paths or library contents.

`--require NAME`, repeatable, fails the request with `requirement_unmet` unless that observation is `ok`. Nothing required, a stable application included, is accepted from a guest whose manifest is not the session's build. Each observation carries its age. A stable process proves neither a responsive UI nor playback, and a responsive timer proves neither initialization nor playback.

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
| `collect.json` | What was collected and what was missing, with why |

The journal streams once access is prepared, through a virtio-serial port QEMU writes straight to the session directory. A poweroff takes the guest's network down before the launcher's last lines reach any reader over SSH, and the port keeps them. On a guest without the port the supervisor follows the journal over SSH instead and can lose those lines.

Quit reasons come from what the 5.3.0 launcher logs once Engine has exited, "Engine quit with reason: X", and from systemd's lines about the unit. Each exit names the Engine process it most likely ended and says what confirms it: `child_exit_seen` for a later Engine, a later start or stop of the unit or the end of the boot, `launcher_logged_after_exit` on a release whose launcher was reviewed to log only after the exit, 5.3.0 alone so far, `contradicted` when that process is still the live Engine, and otherwise `unconfirmed` or `unattributed`. `coverage.gaps` lists what the record cannot cover, a boot with no journal, a launcher that logs no reasons, a release not reviewed. None of this needs MONTERO, so ci-minimal reports the same. `/tmp/engine-quit-reason` is reported as provisional, since a cancelled prompt can remove it while Engine stays up. A firmware whose launcher logs no reasons is marked unsupported; that includes every Legacy instance, whose unit runs Engine through QEngine's own wrapper, though systemd's lines about the unit still count. On systemd older than 235, which has no restart counter, health counts the unit's starts in this boot's journal instead.

The launcher's reasons are Engine's alone. For any other family the history is what systemd logged about the unit, with the process under `app_pid`, and `coverage` says so.

## Python
`python/` holds a client that runs `qengine` with argument arrays and `--json`, maps statuses and error codes to exceptions, and offers a session context manager that collects and stops even when the body raises. Pass `stop_force=True` where the disks do not matter, since a stop otherwise waits for a power-off inMusic's firmware never makes. `start --from` is `from_snapshot`, `Session.snapshot` makes a snapshot, and `RestoreFailed.reason` holds the last attempt's reason. `python/examples/first_slice.py` boots an instance of any family with an application recorded, checks it is stable and takes a screenshot:

```sh
uv run --project python python python/examples/first_slice.py api-boot-jp24 --accel hvf --out build/boot.1
```

`python/examples/snapshots.py` boots once, snapshots the guest, runs two restores at once, cuts the power on a third and boots its layer again. It removes the layers and the snapshot when it ends:

```sh
uv run --project python python python/examples/snapshots.py acvg-3.11.0 --accel tcg --out build/snapshots.1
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
| `LOADVM` | Resumes the state saved under this tag in `LAYER_DIR` |
| `START_PAUSED=1` | Starts the guest paused, until QMP `cont` |
| `DIAG_LOG` | A virtio-serial port named `org.qengine.diag`, whose output QEMU appends to this file |
| `MONTERO_SESSION` | Passed to the guest's service manager as `systemd.setenv=MONTERO_SESSION=...`, so Engine and the health collector start with it; letters, digits, `.`, `_` and `-`, at most 32 |

Paths must be absolute, without commas or whitespace.

## Tests
`cargo test` runs the real `run_instance.sh` against a stub QEMU and checks that the argv it execs equals the one `inspect` resolved, for fixture instances and for any in `build/instances`. Session and guest tests start a stand-in QEMU that serves QMP with a small guest behind it, a console, sshd, the application's unit, a journal and a display, so nothing boots. Layer and snapshot tests give it a stand-in `qemu-img` and image format, and a guest that runs qengine's scripts in a real shell behind its console and SSH. Build tests run a stand-in `new_instance.sh` with the real `build_job.sh` and `cancel_build.sh` against a fake `docker` that runs containers as host processes and keeps a loop-device table, so nothing is built. Identity tests run the real `new_instance.sh` with a stand-in extractor and builder, for the manifest's publication, and the collector's ordering and generation rules through its `replay` mode, built with the host's `cc`. Outside the layer and restore tests the stand-in recognises qengine's probes by their shape, so only a real boot checks those scripts, and nothing but a real one checks QEMU saving and loading a guest. The Python client has its own tests: `uv run --project python python -m unittest discover -s python/tests`. Run `cargo fmt --check` and `cargo clippy --all-targets` too.
