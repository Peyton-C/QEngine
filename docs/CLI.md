# CLI
`qengine` inspects products, firmware and instances, and runs instances as detached sessions. It reads the same registry and `instance.env` the shell scripts do and starts QEMU through `run_instance.sh`, so the scripts stay the only QEMU command line. It needs Rust to build and nothing else at run time: no Python, SDL or GStreamer.

## Build
```sh
cargo build --release
target/release/qengine inspect rmz2-5.0.4
```

The workspace builds `qengine-core` and `qengine-cli` on macOS and Linux. Run `qengine` from anywhere in a checkout, or point `--root` or `QENGINE_ROOT` at one.

## Commands
| Command | Does |
| --- | --- |
| `product list`, `product inspect CODE` | Registry rows: family, architecture, SoC, display count, booted releases |
| `firmware inspect PATH [--digest]` | Container header, the product codes it names, a release from the file name, what stays unknown until extraction |
| `instance list` | Every instance, its state and ports, and port collisions between them |
| `inspect NAME` | An instance's configuration and the launch `run_instance.sh` would make, with the source of every value |
| `start NAME` | Starts a detached session and prints its ID |
| `session list`, `session inspect ID` | Sessions on this host, checked against the live processes and QMP |
| `wait ID --until running\|qmp\|exited` | Waits for a state; a timeout ends only the wait |
| `stop ID` | Powers the guest off, then quits QEMU if it does not; safe to repeat |
| `session prune [--remove]` | Marks sessions whose processes are gone as lost, and with `--remove` deletes finished ones |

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

Inspect runs QEMU's help queries to learn whether it serves virgl and which sound devices it has, as the launcher does. It does not run a QEMU binary that `instance.env` itself chooses through `QEMU_BIN` or `BUILD_DIR`; those answers are reported as unprobed. `--no-host-probe` skips the queries altogether.

## Sessions
`start` takes the instance's `.run.lock`, the lock `run_instance.sh` takes on Linux, on macOS as well, and QEMU holds it until it exits. A second start of the same instance fails with `conflict` and names the running session. A start that cannot work, a missing disk, an unknown display mode or a required accelerator this host lacks, fails before anything is created or locked. So does a shell with `QEMU_EXTRA_ARGS` set, since those arguments could add a listener or a process the session cannot follow.

Every session listener is private. The SSH forward, QEMU VNC and any `--forward` bind to 127.0.0.1; QMP and the serial console are unix sockets in a directory only you can enter, under `$XDG_RUNTIME_DIR/qengine` or `/tmp/qengine-UID`. Records, logs and the serial log stay in `build/sessions/ID` after QEMU exits, or under `QENGINE_STATE_DIR`.

| Option | Effect |
| --- | --- |
| `--ephemeral` | QEMU `-snapshot`: nothing is written back to any disk |
| `--display MODE`, `--gl`, `--no-gl` | As `run_instance.sh` |
| `--audio-backend none` | Keeps the guest's sound card with no host audio device |
| `--forward tcp:8086:80` | Forwards a host port to the guest; `tcp::80` takes any free one |
| `--require-accel hvf` | Fails unless QEMU runs on that accelerator |
| `--timeout SECONDS` | How long `start` waits; the session continues past it |

The session record holds the resolved launch, the architecture, product and firmware, and the accelerator QEMU actually used. A later client finds the session by ID and talks to QMP directly, so the starting terminal can close. Processes are recorded by PID and start time, and `stop` never signals a PID that now belongs to something else.

`stop` spends its timeout in steps: power-off for the first 60%, QMP `quit` until 80%, then SIGTERM and SIGKILL. Engine OS does not act on the virtual power button, so a graceful stop ends in `quit`. If QEMU survives all of it, `stop` times out and the session stays stopping; run it again. Use `--force` when the disks do not matter.

## Launcher settings
`run_qemu.sh` takes these from the environment, for sessions and by hand:

| Variable | Effect |
| --- | --- |
| `LISTEN_ADDR` | Binds the SSH forward and QEMU VNC to this IPv4 address instead of every interface |
| `HOSTFWD` | Extra forwards, space separated, as `tcp:127.0.0.1:8086-:80` |
| `QMP_SOCKET` | Unix socket for a QMP monitor |
| `SERIAL_SOCKET`, `SERIAL_LOG` | Serial console on a unix socket, recorded to a file |
| `SNAPSHOT=1` | Writes nothing back to the disks |

Paths must be absolute, without commas or whitespace.

## Tests
`cargo test` runs the real `run_instance.sh` against a stub QEMU and checks that the argv it execs equals the one `inspect` resolved, for fixture instances and for any in `build/instances`. Session tests start a stand-in QEMU that serves QMP, so nothing boots. Run `cargo fmt --check` and `cargo clippy --all-targets` too.
