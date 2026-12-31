# QEngine CLI
Build the headless CLI with CMake 3.21, a C++17 compiler and Qt 6.4 or later with Core and Network. Run it from the checkout or set `QENGINE_ROOT` to its absolute path.

```sh
cmake -S . -B build/cli -DCMAKE_BUILD_TYPE=Release
cmake --build build/cli --parallel
q=build/cli/qengine
$q list
$q inspect jp24-check
id=$($q --json start jp24-check --accel rootstock | jq -r .id)
$q wait "$id" login 90000
$q sshd "$id"
$q exec "$id" 'systemctl is-active engine'
$q capture "$id" screen.ppm
$q stop "$id"
```

Use an [existing instance](../scripts/build_scripts/INSTANCES.md). QEngine starts QEMU detached with disposable disks, software VNC and fresh loopback ports. The CLI, desktop and foreground launchers share the same QEMU command builder. Use `$q run --name jp24-check --dry-run` to inspect the foreground command without starting a guest. A second process can use the run ID. `stop` quits QEMU immediately. On writable disks, shut down the guest first.

## Commands
Put `--json` before the command for one compact JSON result. Times are milliseconds. The guest commands need OpenSSH, Python 3 and the guest's serial login.

| Command | Result |
| --- | --- |
| `list`, `inspect NAME` | Instance, product, architecture, firmware filename, version when recognizable and display count |
| `start NAME [--accel ACCEL] [--display vnc\|egl-vnc] [--record] [--write\|--fixture PATH]` | Run ID, effective settings, ports and paths. `--record` captures audio to `capture.wav`. `--write` changes the instance disks. `--fixture` attaches a raw disk for one disposable run. |
| `build --name NAME [--firmware PATH] [--force]` | Create or rebuild an [instance](../scripts/build_scripts/INSTANCES.md). Build logs go to stderr. Ctrl-C cancels the active build. |
| `runs`, `status ID`, `stop ID` | List live runs, query one or stop it after checking its UUID over QMP |
| `wait ID CONDITION MS` | `running` checks QEMU, `login` the serial prompt and `guest` an SSH command. After `sshd`, `application` waits for two advancing MPC message loop samples. It returns `probe_unavailable` without a responsiveness probe. |
| `sshd ID` | Start guest SSH with a per-run key |
| `exec ID 'command'` | Guest stdout, stderr and exit status. Transport errors have a separate error field. |
| `put ID LOCAL /remote`, `get ID /remote LOCAL` | Copy one file |
| `capture ID FILE.ppm [HEAD]` | Capture a zero-based software head or the single VNC display for Legacy Engine and egl-vnc |
| `tap ID X Y [MS] [--head N]` | Tap in guest pixels. JP22 uses head 0 for Deck 1, 1 for the primary centre screen and 2 for Deck 2. VNC shows Deck 1. Use software VNC for per-head capture and taps. |
| `press ID CONTROL [MS]` | Press a mapped MIDI note from the product layout, such as JP24’s `deck1.play`, `deck2.cue` or `deck1.jog`. On MPC Live III, `play` returns the replayed CC button states and SysEx pad colours from before the press. Lamps alone cannot confirm audio. |

Press and tap durations run from 10 to 5000 ms. A competing writer gets `input_busy`. Legacy Engine accepts one viewer, so a competing CLI capture or tap gets `display_busy`. QEngine stores metadata, logs and the SSH key in `build/runs/<id>/`. Keep that directory private. See the [playback check](../scripts/test/README.md) for the two-deck run.

Rebuild older JP24 instances with `--force` to pick up the bridge that releases held notes when a client disconnects.
