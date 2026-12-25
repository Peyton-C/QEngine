#!/bin/bash
# Boot an emulated inMusic device in QEMU. One command line, with the parts that vary
# resolved from the environment rather than by copying the file.
#
# Normally reached through scripts/qemu/run_instance.sh, which reads these values out
# of an instance's instance.env. Run it directly by setting them yourself.
#
#   DEVICE        engine | mpc | mpc-sample | drummodule | headrush  which shim stack the guest has, and so whether it
#                                   gets an audio card
#   DISPLAY_MODE  see display_modes.sh
#   ARCH          arm64 | armhf     machine type and device models, see arch_devices.sh
#
# Anything else the wrappers used to hardcode is an override with the same default:
# ROOTFS_IMG, DATA_IMG, SD_IMG (unset for no third drive), KERNEL_IMG, INITRD_IMG, SSH_PORT, VNC_DISPLAY, QEMU_BIN,
# ACCEL, CPU, MEM, SMP, RENDERNODE, KERNEL_EXTRA_ARGS, MONTERO_SESSION.
# QEMU_AUDIO=off omits the emulated sound card; guest loopback audio remains.
#
# Set by qengine for a session, and usable by hand:
#   LISTEN_ADDR    IPv4 address the SSH forward and QEMU VNC bind to. Unset keeps
#                  every interface, as before; a session uses 127.0.0.1.
#   HOSTFWD        extra forwards, space separated, as tcp:127.0.0.1:8086-:80
#   QMP_SOCKET     unix socket for a QMP monitor
#   QMP_EVENT_SOCKET  unix socket for a second QMP monitor. QEMU serves one
#                  client per monitor, so whoever follows events holds this one
#                  and leaves QMP_SOCKET free for commands
#   SERIAL_SOCKET  unix socket for the serial console, replacing SERIAL, with
#                  SERIAL_LOG as a file that records everything it carries
#   SNAPSHOT=1     write nothing back to the disks; QEMU keeps changes in $TMPDIR
#   LAYER_DIR      directory of qcow2 overlays to attach in place of the raw images:
#                  rootfs.qcow2, data.qcow2, and sd.qcow2 for a guest with an SD card.
#                  The images are then only read, as the overlays' backing files.
#                  ROOTFS_IMG still names the raw one, whose root UUID is read
#   EXTRA_DRIVES   raw images to attach for this run beside the instance's disks, space
#                  separated as SERIAL:rw:PATH or SERIAL:ro:PATH. SERIAL is the
#                  virtio serial the guest sees, qengine- and 12 hex digits. With
#                  LAYER_DIR a rw one is attached from drive-HEX.qcow2 there, and
#                  its image only read
#   LOADVM         tag of the VM state in those overlays to resume, for -loadvm
#   START_PAUSED=1 leave the CPUs stopped until a monitor says cont
#   GUEST_NETWORK  `isolated` leaves the guest only the forwards into it and
#                  HOST_SERVICES. Unset is QEMU's user network, which reaches
#                  whatever the host does
#   HOST_SERVICES  services of the host the guest may connect to at 10.0.2.100,
#                  space separated as GUEST_PORT:IPV4:PORT. Each connection runs
#   HOST_SERVICE_HELPER  as `HELPER __host-service IPV4 PORT`, a qengine
#   DIAG_LOG       file QEMU appends whatever the guest writes to the virtio-serial
#                  port org.qengine.diag. It needs no network, so a guest log sent
#                  there survives the shutdown that takes the network down first
#
# This replaced seven near-identical launcher scripts. They differed only in the two
# values above and in whether the display backend needed GL, and the copies had
# already drifted: two of them disagreed about which audio backend a VNC session uses.
#
# Audio, for the engine family: hda-output (playback-only), NOT hda-duplex. Engine
# marks the first device of each enumeration pass as its default, and the capture
# pass runs second — so when a capture PCM exists it becomes the default, gets
# assigned as the input device, and the playback slot is left null. Engine then
# drives capture only and never feeds playback, which shows up as a stuck XRUN and a
# frozen "Audio_probe" watchdog rather than any error. Playback-only removes the
# ambiguity. Requires alsashim.so preloaded into engine.service (see
# build_arm64_rootfs.sh) — without it Engine rejects the card on name alone.

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
QEMU_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BUILD_DIR="${BUILD_DIR:-$REPO_ROOT/build}"

DEVICE="${DEVICE:-engine}"

# The guest's screen, WIDTHxHEIGHT. 1280x800 by default, HeadRush Prime included:
# its real panel is portrait, but qmlrotate turns Evil's UI back to landscape.
# SCREEN=800x1280 gives HeadRush the panel as it is, with the UI sideways.
# MPC Sample 1.3.0 and VX5 1.2.2 render fixed 320x240 and 160x128 UIs, and
# HeadRush Flex Prime an 800x480 one, which its instance.env sets as SCREEN.
# Match that mode so the framebuffer does not surround it with unused space.
case "$DEVICE:${ARCH:-arm64}" in
    mpc-sample:*) SCREEN="${SCREEN:-320x240}" ;;
    headrush:arm64) SCREEN="${SCREEN:-160x128}" ;;
    *) SCREEN="${SCREEN:-1280x800}" ;;
esac
SCREEN_W="${SCREEN%x*}" SCREEN_H="${SCREEN#*x}"

# Resolves QEMU_BIN plus the architecture-dependent machine, GPU, input and net
# devices from ARCH — and, for armhf, a lower default MEM than the one below, which
# that architecture's machine type requires. Kept in one file so the highmem
# reasoning behind all of it does not get copied and drift.
# shellcheck source=arch_devices.sh
. "$QEMU_DIR/arch_devices.sh"

# Resolves DISPLAY_ARGS, NEEDS_GL and the audio backend from DISPLAY_MODE, and
# downgrades a GL mode to its non-GL equivalent if this QEMU cannot serve it. Sourced
# after arch_devices.sh because that probe needs QEMU_BIN.
# shellcheck source=display_modes.sh
. "$QEMU_DIR/display_modes.sh"

# Defaults are the values the wrappers hardcoded, so running any of them directly
# behaves as it did before. Kernel and initrd live under BUILD_DIR because they are
# shared by every instance of an architecture; the disks are per-instance.
case "$ARCH" in
    arm64) _kern="vmlinuz-generic-arm64"; _init="initrd-generic-arm64" ;;
    armhf) _kern="vmlinuz-generic-armhf"; _init="initrd-generic-armhf" ;;
esac
case "$DEVICE:$ARCH" in
    engine:*)  _data="data_disk.img" ;;
    # Gen 2 MPC uses RK3588's data+factory layout, the same disk Engine does.
    mpc:arm64|mpc-sample:arm64|headrush:arm64) _data="data_disk.img" ;;
    mpc:*)     _data="emmc.img" ;;
    # The drum module is Gen 1 MPC's platform, and its data.mount asks for the same
    # PARTUUID.
    drummodule:*) _data="emmc.img" ;;
    # HeadRush is Engine 4.3.4's platform, with the same single az01-internal disk.
    headrush:*) _data="emmc.img" ;;
    *) echo "ERROR: unknown DEVICE '$DEVICE' (expected engine, mpc, mpc-sample, drummodule or headrush)." >&2; exit 1 ;;
esac

ROOTFS_IMG="${ROOTFS_IMG:-$BUILD_DIR/rootfs_out.img}"
DATA_IMG="${DATA_IMG:-$BUILD_DIR/$_data}"
KERNEL_IMG="${KERNEL_IMG:-$BUILD_DIR/$_kern}"
INITRD_IMG="${INITRD_IMG:-$BUILD_DIR/$_init}"
SSH_PORT="${SSH_PORT:-2225}"
# armhf has already set these, MEM to a value its machine type can address and
# SMP to the RK3288's four cores; ${MEM:-...} and ${SMP:-...} leave them in
# place, the same way ACCEL and CPU are left below.
MEM="${MEM:-4096}"
SMP="${SMP:-8}"

# The console. Default multiplexes the QEMU monitor onto stdio, which is what you
# want interactively. Point it at a socket instead (SERIAL=unix:/path,server,nowait)
# to drive the guest console from a script while QEMU runs detached.
SERIAL="${SERIAL:-mon:stdio}"
# Anything else to hand QEMU, word-split. For one-off debugging (a second -serial, a
# -monitor socket, -snapshot) without editing this file.
QEMU_EXTRA_ARGS="${QEMU_EXTRA_ARGS:-}"
KERNEL_EXTRA_ARGS="${KERNEL_EXTRA_ARGS:-}"
# A session's prefix for MONTERO's channels, so two sessions' probes cannot
# reach each other's collector where they share a network namespace, as chroots
# on one host do. Given to the guest's service manager on the kernel command
# line, from which Engine and the health collector inherit it.
MONTERO_SESSION="${MONTERO_SESSION:-}"
if [ -n "$MONTERO_SESSION" ]; then
    if ! [[ "$MONTERO_SESSION" =~ ^[A-Za-z0-9._-]{1,32}$ ]]; then
        echo "ERROR: MONTERO_SESSION must be 1 to 32 letters, digits, '.', '_' or '-', got '$MONTERO_SESSION'." >&2
        exit 1
    fi
    KERNEL_EXTRA_ARGS="${KERNEL_EXTRA_ARGS:+$KERNEL_EXTRA_ARGS }systemd.setenv=MONTERO_SESSION=$MONTERO_SESSION"
fi

# A path inside a QEMU option. QEMU reads ',' as the next option unless doubled
# and these lines word-split, so both are refused rather than escaped.
_option_path() {
    case "$2" in
        /*) ;;
        *) echo "ERROR: $1 must be an absolute path, got '$2'." >&2; exit 1 ;;
    esac
    case "$2" in
        *,*|*[[:space:]]*) echo "ERROR: $1 must not contain commas or whitespace: '$2'." >&2; exit 1 ;;
    esac
}
_ipv4='[0-9]{1,3}(\.[0-9]{1,3}){3}'
LISTEN_ADDR="${LISTEN_ADDR:-}"
if [ -n "$LISTEN_ADDR" ] && ! [[ "$LISTEN_ADDR" =~ ^$_ipv4$ ]]; then
    echo "ERROR: LISTEN_ADDR must be an IPv4 address, got '$LISTEN_ADDR'." >&2
    exit 1
fi
SESSION_ARGS=""
if [ -n "${QMP_SOCKET:-}" ]; then
    _option_path QMP_SOCKET "$QMP_SOCKET"
    SESSION_ARGS="-qmp unix:$QMP_SOCKET,server=on,wait=off"
fi
if [ -n "${QMP_EVENT_SOCKET:-}" ]; then
    _option_path QMP_EVENT_SOCKET "$QMP_EVENT_SOCKET"
    SESSION_ARGS="$SESSION_ARGS -qmp unix:$QMP_EVENT_SOCKET,server=on,wait=off"
fi
if [ -n "${SERIAL_SOCKET:-}" ]; then
    _option_path SERIAL_SOCKET "$SERIAL_SOCKET"
    _chardev="socket,id=serial0,path=$SERIAL_SOCKET,server=on,wait=off"
    if [ -n "${SERIAL_LOG:-}" ]; then
        _option_path SERIAL_LOG "$SERIAL_LOG"
        # Appended to, so that whoever cuts a log that has grown too long can:
        # QEMU would otherwise write on at its old place in the file. It is
        # emptied below for this run.
        _chardev="$_chardev,logfile=$SERIAL_LOG,logappend=on"
    fi
    SESSION_ARGS="$SESSION_ARGS -chardev $_chardev"
    SERIAL="chardev:serial0"
fi
if [ "${SNAPSHOT:-}" = 1 ]; then
    SESSION_ARGS="$SESSION_ARGS -snapshot"
fi
# EXTRA_DRIVES, checked before LAYER_DIR's overlays are looked for. In a function
# for the sake of its locale, as _guest_network is.
DRIVE_SERIALS=() DRIVE_MODES=() DRIVE_PATHS=() DRIVE_ROLES=()
_extra_drives() {
    local LC_ALL=C
    local _entry _serial _mode _path _seen=" "
    # What the argument splits on is checked first, so that no entry is taken for
    # a file name pattern and none is split anywhere but between two.
    case "$EXTRA_DRIVES" in
        *[[:cntrl:]]*|*[*?[\\\'\"]*) echo "ERROR: EXTRA_DRIVES must be plain SERIAL:MODE:PATH entries, got '$EXTRA_DRIVES'." >&2; exit 1 ;;
    esac
    for _entry in $EXTRA_DRIVES; do
        _serial="${_entry%%:*}" _path="${_entry#*:}"
        _mode="${_path%%:*}" _path="${_path#*:}"
        if ! [[ "$_serial" =~ ^qengine-[0-9a-f]{12}$ ]]; then
            echo "ERROR: EXTRA_DRIVES serial '$_serial' is not qengine- and 12 hex digits." >&2; exit 1
        fi
        case "$_mode" in rw|ro) ;; *)
            echo "ERROR: EXTRA_DRIVES mode '$_mode' is not rw or ro." >&2; exit 1 ;;
        esac
        _option_path EXTRA_DRIVES "$_path"
        if [ ! -f "$_path" ]; then
            echo "ERROR: EXTRA_DRIVES names no image file at '$_path'." >&2; exit 1
        fi
        case "$_seen" in *" $_serial "*)
            echo "ERROR: EXTRA_DRIVES gives serial $_serial twice." >&2; exit 1 ;;
        esac
        _seen="$_seen$_serial "
        DRIVE_SERIALS+=("$_serial") DRIVE_MODES+=("$_mode") DRIVE_PATHS+=("$_path")
        [ "$_mode" = ro ] || DRIVE_ROLES+=("drive-${_serial#qengine-}")
    done
    if [ "${#DRIVE_SERIALS[@]}" -gt 4 ]; then
        echo "ERROR: EXTRA_DRIVES holds ${#DRIVE_SERIALS[@]} drives, and 4 is the most." >&2; exit 1
    fi
}
if [ -n "${EXTRA_DRIVES:-}" ]; then
    _extra_drives
fi
LAYER_DIR="${LAYER_DIR:-}"
if [ -n "$LAYER_DIR" ]; then
    _option_path LAYER_DIR "$LAYER_DIR"
    # Under -snapshot the overlays would be left as they are, and a layer whose
    # writes vanish is never what was meant.
    if [ "${SNAPSHOT:-}" = 1 ]; then
        echo "ERROR: LAYER_DIR and SNAPSHOT=1 exclude each other: one keeps what the guest writes, the other drops it." >&2
        exit 1
    fi
    # All or none: a layer's disk beside another's raw image would be two moments
    # of one device, and the raw one would be written.
    for _role in rootfs data ${SD_IMG:+sd} "${DRIVE_ROLES[@]}"; do
        _overlay="$LAYER_DIR/$_role.qcow2"
        if [ ! -f "$_overlay" ] || [ ! -s "$_overlay" ]; then
            echo "ERROR: LAYER_DIR has no overlay for the $_role disk, or an empty one: $_overlay" >&2
            exit 1
        fi
    done
fi
if [ -n "${LOADVM:-}" ]; then
    if ! [[ "$LOADVM" =~ ^[A-Za-z0-9._-]{1,64}$ ]]; then
        echo "ERROR: LOADVM must be 1 to 64 letters, digits, '.', '_' or '-', got '$LOADVM'." >&2
        exit 1
    fi
    # Raw images cannot hold VM state, so QEMU would only fail later.
    if [ -z "$LAYER_DIR" ]; then
        echo "ERROR: LOADVM needs LAYER_DIR; only an overlay holds a VM's state." >&2
        exit 1
    fi
    SESSION_ARGS="$SESSION_ARGS -loadvm $LOADVM"
fi
case "${START_PAUSED:-}" in
    '') ;;
    1) SESSION_ARGS="$SESSION_ARGS -S" ;;
    *) echo "ERROR: START_PAUSED must be 1 or unset, got '$START_PAUSED'." >&2; exit 1 ;;
esac
if [ -n "${DIAG_LOG:-}" ]; then
    _option_path DIAG_LOG "$DIAG_LOG"
    SESSION_ARGS="$SESSION_ARGS -device virtio-serial-device -chardev file,id=diag,path=$DIAG_LOG,append=on"
    SESSION_ARGS="$SESSION_ARGS -device virtserialport,chardev=diag,name=org.qengine.diag"
fi

if [ "$NEEDS_GL" -eq 1 ]; then
    [ -n "$GPU_GL_DEV" ] || {
        echo "ERROR: DISPLAY_MODE=$DISPLAY_MODE needs virgl, which ARCH=$ARCH does" >&2
        echo "       not offer a GPU for. Use a non-GL display mode." >&2
        exit 1; }
    GPU="$GPU_GL_DEV"
else
    GPU="$GPU_DEV"
fi

# dumpe2fs is an admin tool, so it is routinely off PATH: brew does not add
# e2fsprogs at all, and on Linux it lives in /sbin, which a non-interactive shell
# does not inherit -- so this resolved fine in a terminal and failed over ssh,
# which is exactly how the emulator gets launched on a remote build host.
DUMPE2FS=""
for _candidate in dumpe2fs /sbin/dumpe2fs /usr/sbin/dumpe2fs \
                  /opt/homebrew/opt/e2fsprogs/sbin/dumpe2fs; do
    if command -v "$_candidate" >/dev/null 2>&1; then DUMPE2FS="$_candidate"; break; fi
done
[ -n "$DUMPE2FS" ] || { echo "ERROR: dumpe2fs not found (install e2fsprogs)." >&2; exit 1; }

# Read the UUID off the image rather than hardcoding it: it is a property of the
# particular extraction, so it changes with every firmware version.
ROOT_UUID="$($DUMPE2FS -h "$ROOTFS_IMG" 2>/dev/null | awk -F': *' '/Filesystem UUID/{print $2}')"
[ -n "$ROOT_UUID" ] || { echo "ERROR: could not read a filesystem UUID from $ROOTFS_IMG" >&2; exit 1; }

# -accel kvm/hvf needs a host of the guest's own architecture, and `-cpu host` is
# accelerator-only, so an x86_64 host can use neither for an ARM guest. arch_devices.sh
# has already pinned TCG for a 32-bit guest, and ${ACCEL:-...} leaves that in place.
# The CPU follows the accelerator in use, which with ACCEL set is not the host's own:
# TCG refuses `-cpu host`.
_host_cpu=host
case "$(uname -s):$(uname -m)" in
    Darwin:arm64)              ACCEL="${ACCEL:-hvf}" ;;
    Linux:aarch64|Linux:arm64)
        # Not in a container, a VM without nested virtualization, or for a user
        # /dev/kvm is closed to.
        if [ -z "${ACCEL:-}" ]; then
            if _kvm_ok; then ACCEL=kvm; else ACCEL=tcg; _say_tcg; fi
        fi ;;
    *)                         ACCEL="${ACCEL:-tcg}"; _host_cpu="$ARCH_CPU_DEFAULT" ;;
esac
case "$ACCEL" in
    kvm|kvm,*|hvf|hvf,*) CPU="${CPU:-$_host_cpu}" ;;
    *)                   CPU="${CPU:-$ARCH_CPU_DEFAULT}" ;;
esac

# The -drive option for one disk: its raw image, or its overlay in LAYER_DIR.
# discard=unmap because delvm frees a VM state's clusters by discarding them, and
# without it the overlay keeps their space for good.
#   $1 = role, the overlay's name   $2 = drive id   $3 = raw image
_drive() {
    if [ -n "$LAYER_DIR" ]; then
        printf 'if=none,file=%s/%s.qcow2,format=qcow2,discard=unmap,id=%s' "$LAYER_DIR" "$1" "$2"
    else
        printf 'if=none,file=%s,format=raw,id=%s' "$3" "$2"
    fi
}

# A third drive, for a family whose registry row in new_instance.sh names one: the
# drum module's internal SD card. Its order among the virtio drives does not matter,
# the guest finds every disk by UUID.
SD_ARGS=""
if [ -n "${SD_IMG:-}" ]; then
    SD_ARGS="-drive $(_drive sd sd "$SD_IMG") -device virtio-blk-device,drive=sd"
fi

# The drives of this run, after the instance's own. An array, unlike the words
# around it, so with none of them there is not even an empty argument.
DRIVE_ARGS=()
for _i in "${!DRIVE_SERIALS[@]}"; do
    if [ "${DRIVE_MODES[$_i]}" = ro ]; then
        # The image itself, also on a layer: nothing is ever written.
        _drive_opt="if=none,file=${DRIVE_PATHS[$_i]},format=raw,readonly=on,id=extra$_i"
    else
        _drive_opt="$(_drive "drive-${DRIVE_SERIALS[$_i]#qengine-}" "extra$_i" "${DRIVE_PATHS[$_i]}")"
    fi
    DRIVE_ARGS+=(-drive "$_drive_opt" -device "virtio-blk-device,drive=extra$_i,serial=${DRIVE_SERIALS[$_i]}")
done

# GUEST_NETWORK and HOST_SERVICES as pieces of the netdev option. What reaches it
# is digits, dots and a plain path, so nothing else can ride in. In a function for
# the sake of its locale: under en_US.UTF-8 [0-9] takes other scripts' digits too.
#
# ipv6=off belongs to restrict=on: libslirp 4.9.1 looks for a guestfwd by the IPv4
# member of an address even when the address is IPv6, so with one a guest that
# connects to fec0:0:a00:264::5 gets out to any IPv6 address on that port.
NET_RESTRICT=""
NET_SERVICES=""
_guest_network() {
    local LC_ALL=C
    local _octet='(0|[1-9][0-9]{0,2})' _port='([1-9][0-9]{0,4})' _seen=" " _svc _part
    case "${GUEST_NETWORK:-}" in
        '') ;;
        isolated) NET_RESTRICT=",restrict=on,ipv6=off" ;;
        *) echo "ERROR: GUEST_NETWORK must be isolated or unset, got '$GUEST_NETWORK'." >&2; exit 1 ;;
    esac
    # Before the list is split, so that a space is all that splits it and no
    # entry is taken for a file name pattern.
    case "${HOST_SERVICES:-}" in
        *[!0-9.:\ ]*) echo "ERROR: HOST_SERVICES must be GUEST_PORT:IPV4:PORT entries, got '$HOST_SERVICES'." >&2; exit 1 ;;
    esac
    for _svc in ${HOST_SERVICES:-}; do
        if ! [[ "$_svc" =~ ^$_port:$_octet\.$_octet\.$_octet\.$_octet:$_port$ ]]; then
            echo "ERROR: HOST_SERVICES entry '$_svc' is not GUEST_PORT:IPV4:PORT." >&2
            exit 1
        fi
        for _part in "${BASH_REMATCH[@]:2:4}"; do
            [ "$_part" -le 255 ] || {
                echo "ERROR: HOST_SERVICES entry '$_svc' has no IPv4 address." >&2; exit 1; }
        done
        if [ "${BASH_REMATCH[1]}" -gt 65535 ] || [ "${BASH_REMATCH[6]}" -gt 65535 ]; then
            echo "ERROR: HOST_SERVICES entry '$_svc' has a port above 65535." >&2
            exit 1
        fi
        case "$_seen" in
            *" ${BASH_REMATCH[1]} "*)
                echo "ERROR: HOST_SERVICES gives guest port ${BASH_REMATCH[1]} twice." >&2; exit 1 ;;
        esac
        _seen="$_seen${BASH_REMATCH[1]} "
        _part="${_svc#*:}"
        NET_SERVICES="$NET_SERVICES,guestfwd=tcp:10.0.2.100:${_svc%%:*}-cmd:${HOST_SERVICE_HELPER:-} __host-service ${_part%:*} ${_part#*:}"
    done
    # libslirp splits the command as a shell would, and QEMU the option at commas.
    if [ -n "$NET_SERVICES" ] && ! [[ "${HOST_SERVICE_HELPER:-}" =~ ^/[A-Za-z0-9/._-]+$ ]]; then
        echo "ERROR: HOST_SERVICES needs HOST_SERVICE_HELPER, an absolute path of letters, digits, '/', '.', '_' and '-', got '${HOST_SERVICE_HELPER:-}'." >&2
        exit 1
    fi
}
if [ -n "${GUEST_NETWORK:-}${HOST_SERVICES:-}" ]; then
    _guest_network
fi
if [ -n "$NET_SERVICES" ]; then
    # A helper with a half-closed connection does not notice QEMU's death by its
    # sockets, so it watches this process, which exec below makes QEMU.
    export QENGINE_QEMU_PID=$$
fi

# It goes into the same option as what is checked above.
_tcp_port() {
    local LC_ALL=C
    case "$1" in *[!0-9]*|'') return 1 ;; esac
    [ "$1" -ge 1 ] 2>/dev/null && [ "$1" -le 65535 ]
}
_tcp_port "$SSH_PORT" || {
    echo "ERROR: SSH_PORT must be a TCP port between 1 and 65535, got '$SSH_PORT'." >&2; exit 1; }

# Qt VNC in the legacy firmware is separate from QEMU's console framebuffer.
# Use the same NIC and per-instance port allocation as SSH, bound to localhost.
NETDEV="user,id=net0$NET_RESTRICT,hostfwd=tcp:${LISTEN_ADDR}:${SSH_PORT}-:22"
if [ -n "${ENGINE_VNC_PORT:-}" ]; then
    _tcp_port "$ENGINE_VNC_PORT" || {
        echo "ERROR: ENGINE_VNC_PORT must be a TCP port between 1 and 65535, got '$ENGINE_VNC_PORT'." >&2; exit 1; }
    NETDEV="$NETDEV,hostfwd=tcp:127.0.0.1:${ENGINE_VNC_PORT}-:5900"
fi
# Further forwards, checked to the shape QEMU's hostfwd takes so nothing else can
# ride into the netdev option.
for _fwd in ${HOSTFWD:-}; do
    if ! [[ "$_fwd" =~ ^(tcp|udp):($_ipv4)?:[0-9]{1,5}-($_ipv4)?:[0-9]{1,5}$ ]]; then
        echo "ERROR: HOSTFWD entry '$_fwd' is not proto:addr:port-addr:port." >&2
        exit 1
    fi
    # restrict drops every UDP packet the guest sends, so nothing would answer.
    case "$NET_RESTRICT:$_fwd" in
        ,*:udp:*) echo "ERROR: HOSTFWD entry '$_fwd' is udp, which GUEST_NETWORK=isolated cannot carry." >&2; exit 1 ;;
    esac
    NETDEV="$NETDEV,hostfwd=$_fwd"
done
NETDEV="$NETDEV$NET_SERVICES"

# Engine plays on the card itself, MPC, MPC Sample and VX5 through alsashim's copy of what
# they play on snd-dummy (build_mpc_rootfs.sh). The other families have no use for one yet.
AUDIO_ARGS=""
# Keep card omission available for diagnosing guest audio startup.
case "$DEVICE:$ARCH" in engine:*|mpc:*|mpc-sample:*|headrush:arm64) _audio=1 ;; *) _audio=0 ;; esac
if [ "$_audio" = 1 ] && [ "${QEMU_AUDIO:-on}" != off ]; then
    AUDIO_ARGS="$(arch_audio_devices "$AUDIODEV_ID") -audiodev $AUDIODEV_BACKEND,id=$AUDIODEV_ID"
fi

if [ -n "${SERIAL_SOCKET:-}" ] && [ -n "${SERIAL_LOG:-}" ]; then
    # A path nothing can be written to is for QEMU to report.
    { : > "$SERIAL_LOG"; } 2>/dev/null
fi

# Unquoted on purpose: these hold multiple arguments and must word-split.
# shellcheck disable=SC2086
exec "$QEMU_BIN" \
  -machine "$MACHINE" -accel "$ACCEL" \
  -cpu "$CPU" -m "$MEM" -smp "$SMP" \
  -device "$GPU" \
  $INPUT_DEVS \
  $AUDIO_ARGS \
  -kernel "$KERNEL_IMG" \
  -initrd "$INITRD_IMG" \
  -drive "$(_drive rootfs hd "$ROOTFS_IMG")" \
  -device virtio-blk-device,drive=hd \
  -drive "$(_drive data data "$DATA_IMG")" \
  -device virtio-blk-device,drive=data \
  $SD_ARGS \
  "${DRIVE_ARGS[@]}" \
  -netdev "$NETDEV" -device "$NET_DEV",netdev=net0 \
  $DISPLAY_ARGS \
  $SESSION_ARGS \
  -serial "$SERIAL" \
  $QEMU_EXTRA_ARGS \
  -append "root=UUID=$ROOT_UUID rw rootwait console=ttyAMA0${ARCH_KERNEL_ARGS:+ $ARCH_KERNEL_ARGS} $KERNEL_EXTRA_ARGS"
