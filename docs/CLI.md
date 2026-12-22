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
| `instance remove NAME` | Deletes an instance and its disks, refused with `instance_busy` while a session, a build or `run_instance.sh` holds it, and with `instance_mounted` while anything is mounted in it |
| `inspect NAME` | An instance's configuration, its build's identity and the launch `run_instance.sh` would make, with the source of every value |
| `reserve NAME` | Reserves a session ID before anything starts and prints only the ID |
| `start NAME`, `start --session ID` | Starts a detached session, under a reservation's ID when given one |
| `session list`, `session inspect ID` | Sessions on this host, checked against the live processes and QMP |
| `wait ID --until STATE` | Waits for `running`, `qmp`, `exited`, `guest-access`, `service-active --unit U`, `app-running` or, for Engine alone, `engine-running`; a timeout ends only the wait |
| `access prepare ID`, `access probe ID` | Sets up SSH into the guest for this boot, or reports what access it gives now |
| `exec ID -- ARGV...` | Runs a command in the guest |
| `health ID` | Observes the VM, guest access, the application, the build's identity and, where the build has it, the health probe over a window |
| `screenshot ID PATH` | Saves the display as a PNG |
| `collect ID --out DIR` | Copies the session's diagnostics into a directory |
| `stop ID` | Powers the guest off, then quits QEMU if it does not; safe to repeat |
| `session prune [--remove]` | Marks sessions whose processes are gone as lost, removes expired reservations, and with `--remove` deletes finished ones |
| `build NAME --firmware PATH` | Builds or rebuilds an instance with `new_instance.sh` as a detached job and prints its ID |
| `build list`, `build inspect ID` | Builds on this host, with each one's phase, containers, loop devices and log |
| `build wait ID` | Waits for a build to end; the exit code follows its outcome |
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

Inspect runs QEMU's help queries to learn whether it serves virgl and which sound devices it has, as the launcher does. It does not run a QEMU binary that `instance.env` itself chooses through `QEMU_BIN` or `BUILD_DIR`; those answers are reported as unprobed. `--no-host-probe` skips the queries altogether.

## Sessions
`start` takes the instance's `.run.lock`, the lock `run_instance.sh` and builds take, and QEMU holds it until it exits. A second start of the same instance fails with `conflict` and names the running session. A start that cannot work, a missing disk, an unknown display mode or a required accelerator this host lacks, fails before anything is created or locked. So does a shell with `QEMU_EXTRA_ARGS` set, since those arguments could add a listener or a process the session cannot follow.

Every session listener is private. The SSH forward, QEMU VNC and any `--forward` bind to 127.0.0.1; QMP and the serial console are unix sockets in a directory only you can enter, under `$XDG_RUNTIME_DIR/qengine` or `/tmp/qengine-UID`. Records, logs and the serial log stay in `build/sessions/ID` after QEMU exits, or under `QENGINE_STATE_DIR`.

| Option | Effect |
| --- | --- |
| `--ephemeral` | QEMU `-snapshot`: nothing is written back to any disk |
| `--display MODE`, `--gl`, `--no-gl` | As `run_instance.sh` |
| `--audio-backend none` | Keeps the guest's sound card with no host audio device |
| `--forward tcp:8086:80` | Forwards a host port to the guest; `tcp::80` takes any free one |
| `--require-accel hvf` | Fails unless QEMU runs on that accelerator; it names the accelerator alone, so `tcg` is met by an `ACCEL` of `tcg,thread=multi` |
| `--timeout SECONDS` | How long `start` waits; the session continues past it |
| `--session ID` | Starts under a reservation from `reserve` |
| `--lease 15m` | Stops the VM that long after start, with or without a client |
| `--profile boot` | Launch settings for this run: `boot` keeps the guest's sound card with no host audio device, as `--audio-backend none`, and serves a display that would open a window over VNC instead, `sdl-gl` as `egl-vnc` and `sdl` or `cocoa` as `vnc`. An option given beside it wins. A build profile is refused, since it chooses what is in the guest |

The session record holds the resolved launch, the launch profile, the architecture, product and firmware, the instance's build profile, build ID and whether it has MONTERO, and the accelerator QEMU actually used. It also holds the runtime's identity, the QEngine version and revision that started the session as they were compiled into it, and the last check of the guest against its build, kept in the session and nowhere else. Every session passes its ID to the guest as `MONTERO_SESSION`, which MONTERO's probe puts on its channel name, so probes cannot reach another session's collector where sessions share a network namespace. A later client finds the session by ID and talks to QMP directly, so the starting terminal can close. Processes are recorded by PID and start time, and `stop` never signals a PID that now belongs to something else.

## Builds
`build` runs `new_instance.sh` with the options it would take by hand, `--device`, `--size`, `--product-code`, `--audio-card-name`, `--profile`, `--montero`, `--no-montero`, `--montero-auto`, `--mods`, `--overlay`, `--no-overlay`, `--preload-owner`, `--binwalk` and `--force`, under a supervisor in its own process session, as `start` runs `run_instance.sh`. It takes the instance's `.run.lock` first and passes it down, so a build of an instance that a session or another build is using fails with `conflict` and names it, and a session cannot start on an instance while it builds. A firmware path that is not a file is refused before anything is created. `build` returns once `new_instance.sh` runs and prints the build's ID; `--wait` waits for the outcome instead.

The record, `build.log` and `supervisor.log` stay in `build/builds/ID` beside the build's own files, described in [Isolation](BUILDING.md#isolation). `build inspect` adds what the scripts recorded as they went: the phase, every container with its Docker ID, the pinned images, the privileged container's loop device and mount, and whether each has been released.

`build cancel` sends `new_instance.sh` SIGTERM, and it removes its own containers and loop devices and nothing else's. Once it has exited, after any build, the supervisor runs `cancel_build.sh` again and records the result as `cleanup`; `cancel` fails with `cleanup_incomplete` if anything of the build is left. A new instance the build created is removed if the build put nothing in it. An existing one keeps its files unless the build had begun replacing them, and then `inspect` reports it incomplete with `build_unfinished`, `run_instance.sh` refuses it, and the next build uses the settings the replaced rootfs was built with. If the supervisor has died, `cancel` and `prune` clean up themselves, killing only a builder that is still the recorded process.

| Outcome | `build wait` status | Code |
| --- | --- | --- |
| Succeeded | `ok` | |
| Failed | `guest_failure` | `build_failed`, with the log's last error as the message |
| Cancelled | `cancelled` | `build_cancelled` |
| Lost | `internal_error` | `build_lost` |

`build --dry-run` runs `new_instance.sh --dry-run` in the foreground and reports the build plan it resolved: the profile, the MONTERO override, whether MONTERO goes in, where each came from, the target's Qt and Engine release, the mods, the overlay and its digest, who owns Engine's preload, the health probe and the Settings entry, each `effective` or why not, and whether the rootfs would be rebuilt. It locks and writes nothing. `build inspect` reports the plan the build followed, and `inspect` the one recorded in `instance.env`, in the same form; an instance from before profiles is reported with MONTERO alone. See [Profiles](BUILDING.md#profiles).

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

`start --lease 15m` hands the session's supervisor a deadline. When it passes, the supervisor stops the VM whether or not any client is still there, records `lease_expired` as the failure, keeps every log and releases the instance. Sessions without `--lease` run until stopped.

`stop` spends its timeout in steps: power-off for the first 60%, QMP `quit` until 80%, then SIGTERM and SIGKILL. Engine OS does not act on the virtual power button, so a graceful stop ends in `quit`. If QEMU survives all of it, `stop` times out and the session stays stopping; run it again. Use `--force` when the disks do not matter.

## Guest access
`access prepare` waits for a prompt on the serial console, typing nothing before it, logs in as root, then starts the guest's own sshd for this boot with a key made for the session. Engine OS ships sshd disabled and root limited to keys, so everything goes under `/run/qengine` and nothing is written to the rootfs. The guest generates its host key there and sends the public half back over the console, and the session pins it. If SSH already gets in, nothing is started. `--identity KEY` uses a key the guest already accepts and starts nothing, for testing the guest's own sshd. `access probe` reports whether SSH gets in and the console accepts a connection, starting nothing.

Where the guest already runs its own sshd, as Legacy firmware does, `access prepare` stops it for the boot first. Long commands go to the console in short pieces, because an armv7 guest under TCG drops the end of a long line. A reboot clears `/run`, so run `access prepare` again after one. The session keeps every boot it has seen by boot_id.

Where SSH does not get in and the guest has no default route, `access prepare` configures its wired interface over the console with QEMU's own guest address. It changes the running kernel alone, nothing on disk, and records the interface under `access.nic`. MPC Sample needs this: connman turns wired networking off each time the application starts. Access prepared before the application starts, or before it restarts, is lost, so run `access prepare` again.

`exec` runs its arguments in the guest, quoted for its shell. Without `--json` the guest's stdout and stderr pass straight through. With it they come back in the result. A guest command that exits non-zero is `guest_failure` with `guest_exit_nonzero` and its status, output and signal in the details; failing to reach the guest is `transport_failure`. The two never mix, even for a command that exits 255. `--timeout` abandons the command, which may keep running in the guest.

## Health
`health --observe 10 --require-stable-app` samples the application's unit every second for ten seconds. It passes only if every sample saw the unit active and running, no restarts and the same application process in the unit's cgroup, by PID and start time, in the same boot. A launcher shell or helper in that cgroup never counts as the application. A lost sample fails the check.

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
| `quit_history` | Journal | The application's exits logged in this boot |
| `build_identity` | The guest's manifest | `ok` when it is the instance's; `failed` for another build's (`stale_build_id`), the same build ID with other contents (`mismatch`) or none in the guest |
| `mods` | MONTERO's log | `ok` when every mod the manifest lists was registered by the live Engine with its digest, or a build without MONTERO shows none in Engine's mappings; `failed` for another digest, a failed or unlisted registration; `unavailable` when it cannot be checked |
| `health_collector` | The collector | Whether it runs and keeps writing |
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
| `collect.json` | What was collected and what was missing, with why |

The journal streams once access is prepared, through a virtio-serial port QEMU writes straight to the session directory. A poweroff takes the guest's network down before the launcher's last lines reach any reader over SSH, and the port keeps them. On a guest without the port the supervisor follows the journal over SSH instead and can lose those lines.

Quit reasons come from what the 5.3.0 launcher logs once Engine has exited, "Engine quit with reason: X", and from systemd's lines about the unit. Each exit names the Engine process it most likely ended and says what confirms it: `child_exit_seen` for a later Engine, a later start or stop of the unit or the end of the boot, `launcher_logged_after_exit` on a release whose launcher was reviewed to log only after the exit, 5.3.0 alone so far, `contradicted` when that process is still the live Engine, and otherwise `unconfirmed` or `unattributed`. `coverage.gaps` lists what the record cannot cover, a boot with no journal, a launcher that logs no reasons, a release not reviewed. None of this needs MONTERO, so ci-minimal reports the same. `/tmp/engine-quit-reason` is reported as provisional, since a cancelled prompt can remove it while Engine stays up. A firmware whose launcher logs no reasons is marked unsupported; that includes every Legacy instance, whose unit runs Engine through QEngine's own wrapper, though systemd's lines about the unit still count. On systemd older than 235, which has no restart counter, health counts the unit's starts in this boot's journal instead.

The launcher's reasons are Engine's alone. For any other family the history is what systemd logged about the unit, with the process under `app_pid`, and `coverage` says so.

## Python
`python/` holds a client that runs `qengine` with argument arrays and `--json`, maps statuses and error codes to exceptions, and offers a session context manager that collects and stops even when the body raises. `python/examples/first_slice.py` boots an instance of any family with an application recorded, checks it is stable and takes a screenshot:

```sh
uv run --project python python python/examples/first_slice.py api-boot-jp24 --accel hvf --out build/boot.1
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
| `DIAG_LOG` | A virtio-serial port named `org.qengine.diag`, whose output QEMU appends to this file |
| `MONTERO_SESSION` | Passed to the guest's service manager as `systemd.setenv=MONTERO_SESSION=...`, so Engine and the health collector start with it; letters, digits, `.`, `_` and `-`, at most 32 |

Paths must be absolute, without commas or whitespace.

## Tests
`cargo test` runs the real `run_instance.sh` against a stub QEMU and checks that the argv it execs equals the one `inspect` resolved, for fixture instances and for any in `build/instances`. Session and guest tests start a stand-in QEMU that serves QMP with a small guest behind it, a console, sshd, the application's unit, a journal and a display, so nothing boots. Build tests run a stand-in `new_instance.sh` with the real `build_job.sh` and `cancel_build.sh` against a fake `docker` that runs containers as host processes and keeps a loop-device table, so nothing is built. Identity tests run the real `new_instance.sh` with a stand-in extractor and builder, for the manifest's publication, and the collector's ordering and generation rules through its `replay` mode, built with the host's `cc`. The stand-in recognises qengine's probes by their shape, so only a real boot checks the scripts the guest runs. The Python client has its own tests: `uv run --project python python -m unittest discover -s python/tests`. Run `cargo fmt --check` and `cargo clippy --all-targets` too.
