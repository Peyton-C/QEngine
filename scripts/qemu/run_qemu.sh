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
# ACCEL, CPU, MEM, SMP, RENDERNODE, KERNEL_EXTRA_ARGS.
# QEMU_AUDIO=off omits the emulated sound card; guest loopback audio remains.
# QEMU_NET=off omits the NIC and port forwards. See docs/ROOTSTOCK.md for
# ROOTSTOCK_MONITOR and ROOTSTOCK_STORE.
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

ROOTFS_IMG="${ROOTFS_IMG:-$BUILD_DIR/rootfs_out.img}"
# shellcheck source=rootstock.sh
. "$QEMU_DIR/rootstock.sh"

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

echo "=== accelerator: $ACCEL"
echo "=== effective display: $DISPLAY_MODE"
echo "=== kernel   : $KERNEL_IMG"

# A third drive, for a family whose registry row in new_instance.sh names one: the
# drum module's internal SD card. Its order among the virtio drives does not matter,
# the guest finds every disk by UUID.
SD_ARGS=""
if [ -n "${SD_IMG:-}" ]; then
    SD_ARGS="-drive if=none,file=$SD_IMG,format=raw,id=sd -device virtio-blk-device,drive=sd"
fi

# Qt VNC in the legacy firmware is separate from QEMU's console framebuffer.
# Use the same NIC and per-instance port allocation as SSH, bound to localhost.
NETDEV="user,id=net0,hostfwd=tcp:127.0.0.1:${SSH_PORT}-:22"
if [ -n "${ENGINE_VNC_PORT:-}" ]; then
    case "$ENGINE_VNC_PORT" in
        *[!0-9]*|'') echo "ERROR: ENGINE_VNC_PORT must be a TCP port." >&2; exit 1 ;;
    esac
    [ "$ENGINE_VNC_PORT" -ge 1 ] && [ "$ENGINE_VNC_PORT" -le 65535 ] || {
        echo "ERROR: ENGINE_VNC_PORT must be between 1 and 65535." >&2; exit 1; }
    NETDEV="$NETDEV,hostfwd=tcp:127.0.0.1:${ENGINE_VNC_PORT}-:5900"
fi

NET_ARGS=(-netdev "$NETDEV" -device "$NET_DEV,netdev=net0")
if [ "${QEMU_NET:-on}" = off ]; then NET_ARGS=(-nic none); fi

# Engine plays on the card itself, MPC, MPC Sample and VX5 through alsashim's copy of what
# they play on snd-dummy (build_mpc_rootfs.sh). The other families have no use for one yet.
AUDIO_ARGS=""
# Keep card omission available for diagnosing guest audio startup.
case "$DEVICE:$ARCH" in engine:*|mpc:*|mpc-sample:*|headrush:arm64) _audio=1 ;; *) _audio=0 ;; esac
if [ "$_audio" = 1 ] && [ "${QEMU_AUDIO:-on}" != off ]; then
    AUDIO_ARGS="$(arch_audio_devices "$AUDIODEV_ID") -audiodev $AUDIODEV_BACKEND,id=$AUDIODEV_ID"
fi

midi=()
if [ -n "${MIDI_PORT:-}" ]; then
    if ! [[ $MIDI_PORT =~ ^[0-9]{1,5}$ ]] || (( 10#$MIDI_PORT < 1 || 10#$MIDI_PORT > 65535 )); then
        echo "ERROR: MIDI_PORT must be between 1 and 65535." >&2
        exit 1
    fi
    midi=(-device virtio-serial-pci
          -chardev "socket,id=midi,host=127.0.0.1,port=$MIDI_PORT,server=on,wait=off"
          -device "virtserialport,chardev=midi,name=org.qengine.midi")
fi

# Detached tests supply a fresh, short private directory. QEMU writes the
# serial log even while no console client is connected.
console=(-serial "$SERIAL")
if [ -n "${QENGINE_RUNTIME:-}" ]; then
    console=(-qmp "unix:$QENGINE_RUNTIME/qmp,server=on,wait=off"
             -chardev "socket,id=console,path=$QENGINE_RUNTIME/serial,server=on,wait=off,logfile=$QENGINE_RUNTIME/console.log"
             -serial chardev:console)
fi

# Return effective settings after accelerator and display resolution. The
# private QMP socket and UUID together identify this launch across clients.
if [ -n "${QENGINE_RUN_ID:-}" ]; then
    console+=(-uuid "$QENGINE_RUN_ID")
    {
        echo "accelerator=${ACCEL%%,*}"
        echo "display=$DISPLAY_MODE"
        echo "product=${PRODUCT_CODE:-}"
        echo "heads=${GPU_MAX_OUTPUTS:-1}"
        case "$DISPLAY_MODE" in vnc|egl-vnc) echo "vnc=$((5900 + VNC_DISPLAY))" ;; esac
        if [ "${QEMU_NET:-on}" != off ]; then
            echo "ssh=$SSH_PORT"
            echo "legacy=${ENGINE_VNC_PORT:-}"
        fi
        echo "midi=${MIDI_PORT:-}"
    } > "${QENGINE_RUNTIME:?}/settings" || exit 1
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
  -drive if=none,file="$ROOTFS_IMG",format=raw,id=hd \
  -device virtio-blk-device,drive=hd \
  -drive if=none,file="$DATA_IMG",format=raw,id=data \
  -device virtio-blk-device,drive=data \
  $SD_ARGS \
  "${NET_ARGS[@]}" \
  $DISPLAY_ARGS \
  "${console[@]}" \
  ${midi[@]+"${midi[@]}"} \
  $QEMU_EXTRA_ARGS \
  -append "root=UUID=$ROOT_UUID rw rootwait console=ttyAMA0${ARCH_KERNEL_ARGS:+ $ARCH_KERNEL_ARGS} $KERNEL_EXTRA_ARGS"
