#!/bin/bash
# new_instance.sh — create a self-contained emulator instance, in the spirit of
# an Android AVD: one directory per emulated device, holding its own disks and
# its own configuration, so many devices can be built and run side by side
# without overwriting each other.
#
# Without this, every build writes build/rootfs_out.img and every launcher opens
# that same path on port 2225, so a second device silently clobbers the first and
# a second VM fails to bind (or worse, two QEMUs write one disk).
#
# Usage: new_instance.sh --name <name> --firmware <image>
#                        [--device <engine|mpc>] [--size <bytes>] [--force]
#                        [--remove-dependents]
#   --name      instance name, e.g. rmz2-5.0.4 or mpc-3.9.1
#   --device    which device family the firmware is for. Optional: when omitted it
#               is identified from the firmware itself, which costs one extra
#               extraction (a few seconds). Pass it to skip that, or to state the
#               intent explicitly — a wrong value is still caught either way.
#                 engine = Engine OS (RANE SYSTEM ONE and relatives)
#                 mpc    = Akai MPC and Force (Gen 2), Gen 1 or Gen 2
#                 drummodule = Alesis drum module (Prime Drum Module, LDMD)
#                 headrush = HeadRush Prime and relatives (Evil, HG06)
#               Passing --device does not skip the extraction: both families ship
#               on both architectures and need different builders or builds per
#               architecture, so the firmware still has to be looked at to tell which.
#   --firmware  path to the firmware .img to extract, or to a desktop updater
#               carrying one: the zipped Mac .app or the Windows .exe
#   --size      rootfs image size in bytes, passed through to the builder
#   --product-code  which device identity to spoof, e.g. JP14, RMZ2, ACV5. Passed to
#               the builder as PRODUCT_CODE and recorded in instance.env, so a later
#               --force rebuild keeps it instead of silently reverting to the
#               builder's default. Omit to keep what this instance already has, or
#               to take the builder's default on a new instance.
#   --audio-card-name  the sound card name Engine is shown, e.g. "JP07", in place of
#               the one detect_audio_card.sh works out. armv7 Engine only. Recorded
#               in instance.env and kept by --force until the product code changes.
#   --profile   minimal, desktop, ci or ci-minimal: what QEngine adds to the guest
#               beyond the shims every instance gets. See build_profile.sh for
#               the table. Recorded, so a --force rebuild keeps it. Without one,
#               the build is what it was before profiles.
#   --montero   build MONTERO (the QML mod loader) into the rootfs and preload it
#               into Engine, with the mods the profile takes: unprofiled, every
#               mod in shims/montero/mods. Engine with Qt 6 only, on either
#               architecture. Recorded as an override (MONTERO_OVERRIDE=on), so a
#               --force rebuild and a change of profile keep it; --no-montero
#               records off, and --montero-auto goes back to the profile's default.
#   --mods      a ci build's mods beside its qengine-health probe, by name,
#               separated by commas; empty for the probe alone. Recorded while
#               the profile stays ci.
#   --overlay   a directory copied into the rootfs as it is laid out, before
#               anything else of QEngine's; see rootfs_steps/apply_overlay.sh for
#               what it may not replace. Recorded with its digest, and taken
#               again by a --force rebuild; --no-overlay drops it.
#   --preload-owner  qengine (the default) or launcher. launcher is for a firmware
#               whose own launcher sets Engine's LD_PRELOAD itself, as EngineX's
#               engine-ui-guard does: the build then accepts that unit unsetting
#               LD_PRELOAD and reading environment files it does not hold, which
#               it otherwise refuses, and also writes QEngine's list as
#               QENGINE_PRELOAD. QEngine's shims reach Engine only through that
#               launcher then, which is the caller's to arrange, by an overlay.
#               Recorded, and taken again by --force; --preload-owner qengine
#               drops it.
#   --internal-drive  give the guest the internal drive its model has fitted, the
#               NVMe drive of MPC XL and Live III or the eMMC content partition of
#               MPC One, One+ and Key 37, as registry/drives.txt lists them; any
#               other product is refused. Its image, nvme.img or emmc_content.img,
#               is made only when the instance has none and never replaced, by
#               --force either: delete it by hand for a blank one. Recorded, and
#               kept by --force. --no-internal-drive takes the drive away again and
#               leaves the image, which a later --internal-drive uses.
#   --dry-run   print the resolved build plan, as instance.env would record it,
#               and build nothing. The firmware is extracted to look at when the
#               rootfs would be rebuilt; nothing is locked or written.
#   --binwalk   extract with binwalk instead of QEngine's readers, for a container
#               none of them knows or to check one against binwalk. Unverified,
#               and binwalk 3 cannot unpack plain FIT images while binwalk 2
#               builds a broken SYSTEM ONE 5.2.0 rootfs. Applies to this run
#               only, as it changes how the rootfs is found, not what it is.
#   --force     rebuild the rootfs even if this instance already has one
#   --remove-dependents  delete the instance's layers and snapshots when this
#               build replaces an image under them, as the new one goes in.
#               Without it such a build is refused.
#
# The kernel and initrd are deliberately *not* per-instance: they are generic
# distro kernels, identical for every instance of the same architecture. This script
# builds the one it needs (get_kernel.sh --arch) if it is missing.
#
# Each run is a build job with its own ID and directory, build/builds/<ID>; see
# build_job.sh. The rootfs and any new disk are built there and renamed into the
# instance only once complete, so the instance stays as it was until the end, and
# the instance's .run.lock is held throughout, so it cannot be rebuilt while it
# runs or rebuilt twice at once. Interrupted, it stops its own containers and
# loop devices and nothing else's (cancel_build.sh). A build that fails keeps its
# directory for a look; one that succeeds removes it. The qengine CLI runs this
# script for `qengine build`, starting the job itself.
#
# Every run resolves a build plan first (build_profile.sh): the profile, MONTERO
# and where each came from, and whatever the rootfs cannot take, from its Qt and
# Engine release (detect_guest.sh). A plan that asks for something unsupported
# is refused before anything is built. The plan is written to plan.env in the
# build's directory, and its settings to instance.env with the rest.
#
# Every build that makes a rootfs also makes a manifest, build-info.json
# (build_info.sh): which firmware, which QEngine revision, which profile and
# overrides, and what went into the guest. The builder puts it in the guest as
# /usr/share/qengine/build-info.json; this script checks that copy and moves the
# job's into the instance with the rootfs it describes. A run that keeps the
# rootfs keeps its manifest too, or its lack of one.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SCRIPT_DIR="$REPO_ROOT/scripts/build_scripts"

# The same extraction the rootfs builders use, so identifying a firmware's family
# before choosing between them does not mean a third copy of the logic.
# shellcheck source=extract_rootfs.sh
. "$SCRIPT_DIR/extract_rootfs.sh"
# shellcheck source=build_job.sh
. "$SCRIPT_DIR/build_job.sh"
# shellcheck source=build_info.sh
. "$SCRIPT_DIR/build_info.sh"
# shellcheck source=internal_drive.sh
. "$SCRIPT_DIR/internal_drive.sh"
INSTANCES_DIR="$REPO_ROOT/build/instances"

NAME=""
DEVICE=""
FIRMWARE=""
SIZE=""
FORCE=0
REMOVE_DEPENDENTS=0
PRODUCT_CODE_ARG=""
MONTERO_ARG=""
PROFILE_ARG=""
MODS_ARG=""
MODS_ARG_GIVEN=0
OVERLAY_ARG=""
NO_OVERLAY=0
PRELOAD_OWNER_ARG=""
INTERNAL_DRIVE_ARG=""
DRY_RUN=0
AUDIO_CARD_NAME_ARG=""
BINWALK="${BINWALK:-0}"


while [ $# -gt 0 ]; do
    case "$1" in
        --name) NAME="$2"; shift 2 ;;
        --device) DEVICE="$2"; shift 2 ;;
        --firmware) FIRMWARE="$2"; shift 2 ;;
        --size) SIZE="$2"; shift 2 ;;
        --product-code) PRODUCT_CODE_ARG="$2"; shift 2 ;;
        --audio-card-name) AUDIO_CARD_NAME_ARG="$2"; shift 2 ;;
        --profile) PROFILE_ARG="$2"; shift 2 ;;
        --montero) MONTERO_ARG=on; shift ;;
        --no-montero) MONTERO_ARG=off; shift ;;
        --montero-auto) MONTERO_ARG=auto; shift ;;
        --mods) MODS_ARG="$2"; MODS_ARG_GIVEN=1; shift 2 ;;
        --overlay) OVERLAY_ARG="$2"; shift 2 ;;
        --no-overlay) NO_OVERLAY=1; shift ;;
        --preload-owner) PRELOAD_OWNER_ARG="$2"; shift 2 ;;
        --internal-drive) INTERNAL_DRIVE_ARG=1; shift ;;
        --no-internal-drive) INTERNAL_DRIVE_ARG=0; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        --binwalk) BINWALK=1; shift ;;
        --force) FORCE=1; shift ;;
        --remove-dependents) REMOVE_DEPENDENTS=1; shift ;;
        *) echo "ERROR: unrecognized argument: $1" >&2; exit 1 ;;
    esac
done

[ -n "$NAME" ] || { echo "ERROR: --name is required." >&2; exit 1; }
[ -n "$FIRMWARE" ] || { echo "ERROR: --firmware <image> is required." >&2; exit 1; }
[ -f "$FIRMWARE" ] || { echo "ERROR: firmware image not found: $FIRMWARE" >&2; exit 1; }
case "$NAME" in
    */*|"") echo "ERROR: --name must not be empty or contain a slash." >&2; exit 1 ;;
esac
if [ -n "$OVERLAY_ARG" ]; then
    [ "$NO_OVERLAY" = 0 ] || { echo "ERROR: --overlay and --no-overlay together." >&2; exit 1; }
    [ -d "$OVERLAY_ARG" ] || { echo "ERROR: --overlay $OVERLAY_ARG is not a directory." >&2; exit 1; }
    OVERLAY_ARG="$(cd "$OVERLAY_ARG" && pwd)"
fi
case "$PRELOAD_OWNER_ARG" in
    ''|qengine|launcher) ;;
    *) echo "ERROR: --preload-owner is qengine or launcher (got '$PRELOAD_OWNER_ARG')." >&2; exit 1 ;;
esac
# Read by extract_rootfs, both for the probe below and inside the builder.
export BINWALK

# A dry run prints the plan on what was stdout and everything else on stderr,
# and leaves the instance alone: no lock, no directory, nothing written.
if [ "$DRY_RUN" = 1 ]; then
    exec 3>&1 1>&2
fi

INSTANCE_DIR="$INSTANCES_DIR/$NAME"
INSTANCE_CREATED=0
if [ "$DRY_RUN" != 1 ]; then
    [ -d "$INSTANCE_DIR" ] || INSTANCE_CREATED=1
    mkdir -p "$INSTANCE_DIR"
    build_lock_instance "$INSTANCE_DIR"
fi

# Where this instance's recorded build settings are read from: instance.env, or
# .build when a build stopped after replacing the rootfs and before replacing
# instance.env. Then .build holds what that rootfs was built with, and
# instance.env what the one before it was.
RECORDED="$INSTANCE_DIR/instance.env"
if grep -q '^BUILD_ID=' "$INSTANCE_DIR/.build" 2>/dev/null; then
    RECORDED="$INSTANCE_DIR/.build"
fi

# One recorded setting, as run_instance.sh would read it: sourced, in a
# subshell, since a value such as a path with spaces is written quoted. Empty
# when unset or when there is no record, never this script's own value or the
# environment's: the variable is unset before the file is read.
recorded() {
    [ -f "$RECORDED" ] || return 0
    # shellcheck source=/dev/null
    (unset "$1"; . "$RECORDED" >/dev/null 2>&1; eval "printf '%s' \"\${$1:-}\"")
}

BUILD_JOB_PARENT="$REPO_ROOT/build/builds"
# A dry run never joins a build it inherits: it would remove that build's
# workspace when it ends. It starts one of its own, removed when it ends.
if [ "$DRY_RUN" = 1 ]; then
    unset QENGINE_BUILD_ID QENGINE_BUILD_DIR QENGINE_BUILD_LOCK_FD
fi
build_job_init
WORK="$QENGINE_BUILD_DIR/work"
echo "=== build $QENGINE_BUILD_ID in $QENGINE_BUILD_DIR"

# What a run leaves: on success, no build directory (the CLI keeps its record and
# log); otherwise the directory with everything the builder made, except after a
# cancel that cancel_build.sh found fully cleaned up. A workspace something may
# still be attached to is never removed. An instance directory this run created
# and never put anything in goes too, so a failed first build leaves no instance.
finish_build() {
    _status="$1"
    trap '' INT TERM
    # A workspace that cannot be removed is left with a word, never turned into
    # a failed build.
    set +e
    if [ "$DRY_RUN" = 1 ]; then
        rm -rf "$WORK"
        [ "$BUILD_JOB_OWNER" != 1 ] || rm -rf "$QENGINE_BUILD_DIR"
        return
    fi
    if [ "$_status" -eq 0 ]; then
        build_note phase name=done
        rm -rf "$WORK" || echo "WARNING: could not remove $WORK." >&2
        [ "$BUILD_JOB_OWNER" != 1 ] || rm -rf "$QENGINE_BUILD_DIR"
    elif [ "${BUILD_JOB_CLEAN:-}" = 1 ]; then
        rm -rf "$WORK" || echo "WARNING: could not remove $WORK." >&2
        [ "$BUILD_JOB_OWNER" != 1 ] || rm -rf "$QENGINE_BUILD_DIR"
        echo "--- build $QENGINE_BUILD_ID cancelled; nothing of it is left running ---" >&2
    else
        [ -n "${BUILD_JOB_CLEAN:-}" ] || build_note phase name=failed status="$_status"
        echo "--- build $QENGINE_BUILD_ID did not finish; its files are in $QENGINE_BUILD_DIR ---" >&2
    fi
    rm -f "$INSTANCE_DIR/.instance.env.$QENGINE_BUILD_ID" "$INSTANCE_DIR/.build-info.json.$QENGINE_BUILD_ID"
    if [ "$_status" -ne 0 ] && [ "$INSTANCE_CREATED" = 1 ] &&
       [ -z "$(find "$INSTANCE_DIR" -mindepth 1 ! -name .run.lock -print -quit)" ]; then
        rm -rf "$INSTANCE_DIR"
    fi
}
trap 'finish_build $?' EXIT
if [ "$DRY_RUN" = 1 ]; then
    # Nothing to cancel: a dry run starts no container.
    trap 'exit 130' INT
    trap 'exit 143' TERM
else
    trap 'build_job_cancel 130' INT
    trap 'build_job_cancel 143' TERM
fi

# The display backend depends on the host OS, not on the device. Recorded in
# instance.env rather than resolved at boot so it stays visible and editable there:
# switching an instance to VNC is a one-word edit, or --display for a single run.
# The accelerator and audio backend follow the host at boot and need no key here.
#
# GL by default on Linux, because rendering on the host GPU is worth two orders of
# magnitude of frame time. Recording sdl-gl is safe even for an instance that will run
# somewhere without GL: display_modes.sh probes the QEMU binary at boot and drops to
# plain sdl with a warning, and --no-gl forces that for a single run.
#
# macOS reaches GL through egl-vnc rather than cocoa: virgl renders off-screen and
# the result is served over VNC, because cocoa's own GL path mis-scales on a Retina
# display. That needs the QEMU built by build_virgl_qemu_macos.sh, so it is recorded
# only when that binary is actually there -- an instance created on a machine
# without it records cocoa and still opens a native window, rather than defaulting
# into a VNC session with nothing to show for it. Either way this is one word to
# edit in instance.env afterwards, or --display for a single run.
case "$(uname -s)" in
    Darwin) if [ -x "$REPO_ROOT/build/qemu-virgl/prefix/bin/qemu-system-aarch64" ]; then
                DISPLAY_MODE="egl-vnc"
            else
                DISPLAY_MODE="cocoa"
            fi ;;
    *)      DISPLAY_MODE="sdl-gl" ;;
esac

# Device family registry, one row per family/architecture combination, kept in
# registry/families.txt so the qengine CLI reads the same rows; the file header
# documents the columns. The markers are paths that must ALL exist in the built
# rootfs for the row to match, so a family that needs more than one piece of
# evidence just lists more. Rows are tried in order, which lets a future family
# whose markers are a superset of another's be listed first and win. Adding a
# device family or a new architecture for one means adding a row; none of the
# logic below changes.
#
# The markers are what the family actually is, not a guess from the filename or the
# product code: /usr/Engine is the Engine install tree, /usr/bin/MPC is the MPC
# application binary itself. They do not distinguish the architecture — the same
# Engine tree ships on both — so arch comes from the dynamic loader instead
# (detect_arch below).
#
# Architecture is part of the key because two things genuinely differ along it and
# not along the family. Engine OS on armv7 needs its own rootfs builder (a different
# shim stack: no alsashim/midisurface/controllermap, and RK3288 devicetree paths),
# and it wants the single-partition 'mpc' disk layout rather than the RK3588
# data+factory pair, because its data.mount asks for PARTUUID
# 931ad49d-ad59-0849-833a-9bf00af5b60e. Disk layout tracks the platform generation,
# not the application: Gen 2 MPC's data.mount and factory.mount ask for exactly the
# PARTUUIDs RMZ2's do, so it takes the 'engine' layout.
#
# One builder can serve several rows. build_mpc_rootfs.sh covers both MPC generations,
# told which by ARCH, exported below from the row, and the Alesis drum module, whose
# app is MPC's codebase on the same RK3288 platform and whose /data asks for the same
# PARTUUID Gen 1 MPC's does. It tells the two apps apart from the rootfs itself.
#
# The extra disk is a third drive some families need beside /data, as
# <make_disk.sh family>:<image name>, or - for none. Only the drum module has one, its
# internal SD card. It is kept across --force like /data, and recorded in instance.env
# as SD_IMG for run_qemu.sh to attach.
#
# The last two columns are the application's units and executables. The units are the
# CLI's alone; the executable is also what MPC's health probe is built for. The last
# name in every read below takes whatever columns follow the ones it needs.
#
# The QEMU command line is not per-row: run_qemu.sh takes the family and the arch
# from instance.env.
REGISTRY_DIR="$SCRIPT_DIR/registry"
DEVICE_FAMILIES="$(grep -v -e '^#' -e '^$' "$REGISTRY_DIR/families.txt")"

family_names() { printf '%s\n' "$DEVICE_FAMILIES" | cut -d'|' -f1 | sort -u | tr '\n' ' '; }

# Every row for a family, one per line. Empty output means the family is not known.
# One row means its architecture is implied and no probe extraction is needed to
# pick a builder; more than one means the firmware has to be looked at.
family_rows() {
    # An `if` rather than `cond && cmd`: the loop's exit status is its last
    # iteration's, so a non-matching final row would fail the pipeline and, under
    # `set -e` with pipefail, abort the script silently.
    printf '%s\n' "$DEVICE_FAMILIES" | while IFS='|' read -r fam rest; do
        if [ "$fam" = "$1" ]; then printf '%s|%s\n' "$fam" "$rest"; fi
    done
}

# The one row for a family/arch pair. Empty output means the combination has no row.
family_row() {
    family_rows "$1" | while IFS='|' read -r fam arch rest; do
        if [ "$arch" = "$2" ]; then printf '%s|%s|%s\n' "$fam" "$arch" "$rest"; fi
    done
}

# Identify a built rootfs by its markers, printing the family name. Empty output
# means nothing matched, i.e. a device family with no row yet.
detect_family() {
    printf '%s\n' "$DEVICE_FAMILIES" | while IFS='|' read -r fam _ markers _; do
        [ -n "$fam" ] || continue
        matched=1
        for marker in $markers; do
            # A comma separates alternative paths for the same marker. Engine
            # 1.2.0 installs under /usr/JP07; later firmware uses /usr/Engine.
            marker_matched=0
            for alternative in ${marker//,/ }; do
                if "$DEBUGFS" -R "stat $alternative" "$1" 2>/dev/null | grep -q 'Inode:'; then
                    marker_matched=1
                    break
                fi
            done
            [ "$marker_matched" -eq 1 ] || { matched=0; break; }
        done
        if [ "$matched" -eq 1 ]; then printf '%s\n' "$fam"; break; fi
    done
}

# The architecture of a rootfs image, from the dynamic loader's name — which is
# architecture-specific and unambiguous, unlike the product code or the container
# format (the AZ0x set spans both). Empty output means neither loader is there.
detect_arch() {
    if "$DEBUGFS" -R "stat /lib/ld-linux-aarch64.so.1" "$1" 2>/dev/null | grep -q 'Inode:'; then
        printf 'arm64\n'
    elif "$DEBUGFS" -R "stat /lib/ld-linux-armhf.so.3" "$1" 2>/dev/null | grep -q 'Inode:'; then
        printf 'armhf\n'
    fi
}

# brew keeps e2fsprogs keg-only, so dumpe2fs is off PATH on a stock macOS setup.
# Same fallback the macOS launchers already use, so this does not become the one
# step that needs PATH surgery first.
if command -v dumpe2fs >/dev/null 2>&1; then
    DUMPE2FS="dumpe2fs"; DEBUGFS="debugfs"
elif [ -x /opt/homebrew/opt/e2fsprogs/sbin/dumpe2fs ]; then
    DUMPE2FS="/opt/homebrew/opt/e2fsprogs/sbin/dumpe2fs"
    DEBUGFS="/opt/homebrew/opt/e2fsprogs/sbin/debugfs"
else
    echo "ERROR: 'dumpe2fs' is required (package e2fsprogs) but not found on PATH." >&2
    echo "On macOS: brew install e2fsprogs, then add its keg-only sbin to PATH." >&2
    exit 1
fi

# --device is optional. It narrows the rootfs builder down to a family, and that
# much can be read from the firmware instead — the builders are what perform the
# extraction, so identifying the family first means extracting once up front.
#
# Order of preference: what was asked for, then what this instance was built as
# before (free — its rootfs is already on disk), then the firmware itself.
if [ -z "$DEVICE" ] && [ -f "$RECORDED" ]; then
    DEVICE="$(sed -n 's/^DEVICE=//p' "$RECORDED")"
    [ -n "$DEVICE" ] && echo "--- reusing this instance's recorded device family: $DEVICE ---"
fi

### refusals ##################################################################
PLAN_FILE="$QENGINE_BUILD_DIR/plan.env"
# Everything the plan decided, as instance.env records it, with where each
# value came from and anything it refused. Values are quoted for the shell and
# read as data by the qengine CLI.
write_plan() {
    {
        echo "# Build plan for $NAME, from new_instance.sh; build $QENGINE_BUILD_ID."
        for _k in BUILD_PROFILE BUILD_PROFILE_SOURCE MONTERO_OVERRIDE MONTERO_OVERRIDE_SOURCE \
                  MONTERO_REQUESTED MONTERO_SOURCE MONTERO MONTERO_UNAVAILABLE GUEST_QT \
                  ENGINE_RELEASE INSTALLED_MODS MONTERO_MODS_DIR MONTERO_MODS_ONLY CI_MODS \
                  HEALTH_PROBES HEALTH_PROBES_REASON SETTINGS_ENTRY SETTINGS_ENTRY_REASON \
                  OVERLAY OVERLAY_DIGEST PRELOAD_OWNER INTERNAL_DRIVE KEEP_ROOTFS DEPENDENT_LAYERS DEPENDENT_SNAPSHOTS \
                  PLAN_ERROR_CODE PLAN_ERROR; do
            # The reason MONTERO is out of this build, not every reason it
            # could not go into this rootfs.
            if [ "$_k" = MONTERO_UNAVAILABLE ]; then
                _v="${MONTERO_UNAVAILABLE_REASON:-}"
            else
                eval "_v=\"\${$_k:-}\""
            fi
            # shellcheck disable=SC2154 # set by the eval
            printf '%s=%s\n' "$_k" "$(printf '%q' "$_v")"
        done
        _n=0
        while IFS= read -r _w; do
            [ -n "$_w" ] || continue
            _n=$((_n + 1))
            printf 'PLAN_WARNING_%s=%s\n' "$_n" "$(printf '%q' "$_w")"
        done <<EOF
${PLAN_WARNINGS:-}
EOF
    } > "$PLAN_FILE"
    [ "$DRY_RUN" != 1 ] || cat "$PLAN_FILE" >&3
}
reject_plan() {
    echo "ERROR: $PLAN_ERROR" >&2
    write_plan
    exit 1
}

### dependents ################################################################
# Layers and snapshots are qcow2 overlays on this instance's images and hold only
# what differs from them, so over any other image they are garbage. A build that
# replaces an image under one is refused unless it was told to delete them. That
# is asked before anything is extracted, and once more for the writable disks
# when the family's names for them are known. The instance's lock, held here,
# keeps new ones from being made meanwhile: every session that could holds it
# shared. A name with a dot first is one still being made or already removed.
# A link counts, wherever it leads, as it does for the CLI. A directory that is
# there and cannot be listed may hold any number of them, and a glob over it
# finds none, so that is kept for the guard to refuse.
dependent_names() {
    for _d in "$REPO_ROOT/build/$1/$NAME"/*; do
        [ ! -d "$_d" ] && [ ! -L "$_d" ] || printf '%s ' "$(basename "$_d")"
    done
}
DEPENDENT_LAYERS="$(dependent_names layers)"
DEPENDENT_LAYERS="${DEPENDENT_LAYERS% }"
DEPENDENT_SNAPSHOTS="$(dependent_names snapshots)"
DEPENDENT_SNAPSHOTS="${DEPENDENT_SNAPSHOTS% }"
DEPENDENTS_UNREAD=""
for _d in "$REPO_ROOT/build"/{layers,snapshots}{,"/$NAME"}; do
    # A link to a disk that is not mounted hides them just the same.
    if { [ -L "$_d" ] && [ ! -e "$_d" ]; } || { [ -e "$_d" ] && { [ ! -r "$_d" ] || [ ! -x "$_d" ]; }; }; then
        DEPENDENTS_UNREAD="$_d"
    fi
done
# dependents_guard <disk this build makes>
dependents_guard() {
    if [ -n "$DEPENDENTS_UNREAD" ]; then
        PLAN_ERROR_CODE=dependents_unreadable
        PLAN_ERROR="$DEPENDENTS_UNREAD cannot be listed, and what is in it may lie on the $1 this build replaces."
        reject_plan
    fi
    [ -n "$DEPENDENT_LAYERS$DEPENDENT_SNAPSHOTS" ] || return 0
    [ "$REMOVE_DEPENDENTS" != 1 ] && [ "$DRY_RUN" != 1 ] || return 0
    PLAN_ERROR_CODE=dependents_exist
    PLAN_ERROR="$NAME has ${DEPENDENT_LAYERS:+layers ($DEPENDENT_LAYERS)}${DEPENDENT_LAYERS:+${DEPENDENT_SNAPSHOTS:+ and }}${DEPENDENT_SNAPSHOTS:+snapshots ($DEPENDENT_SNAPSHOTS)}, which a new $1 makes useless; pass --remove-dependents to delete them."
    reject_plan
}

### identity ##################################################################
# The product code has to survive a rebuild. It is a build-time property baked into
# the rootfs, so without recording it a --force rebuild of an instance created as
# JP14 would quietly come back as the builder's JP07 default -- a working guest
# claiming to be the wrong device, which is exactly the kind of thing that is noticed
# three debugging steps later.
if [ -n "$PRODUCT_CODE_ARG" ]; then
    PRODUCT_CODE="$PRODUCT_CODE_ARG"
    PRODUCT_CODE_SOURCE=argument
elif [ -f "$RECORDED" ]; then
    PRODUCT_CODE="$(sed -n 's/^PRODUCT_CODE=//p' "$RECORDED")"
    PRODUCT_CODE_SOURCE=instance
else
    PRODUCT_CODE=""
    PRODUCT_CODE_SOURCE=builder_default
fi
[ -n "$PRODUCT_CODE" ] || PRODUCT_CODE_SOURCE=builder_default
# Exported rather than passed as a flag: that is the interface all three builders
# already have, and it keeps this script out of the business of knowing which
# defaults belong to which family.
if [ -n "$PRODUCT_CODE" ]; then export PRODUCT_CODE; fi

# The internal drive, as asked for now or recorded: 1, 0, or empty while neither
# was ever given. A code without one is refused here, before the firmware is
# extracted, and the default a missing code stands for once the family is known.
INTERNAL_DRIVE="${INTERNAL_DRIVE_ARG:-$(recorded INTERNAL_DRIVE)}"
# check_internal_drive_product <product code> [arch]
check_internal_drive_product() {
    [ "$INTERNAL_DRIVE" = 1 ] || return 0
    _drive_status=0
    internal_drive_lookup "$@" || _drive_status=$?
    [ "$_drive_status" != 0 ] || return 0
    [ "$_drive_status" = 1 ] || exit 1
    PLAN_ERROR_CODE=internal_drive_unsupported
    PLAN_ERROR="$(internal_drive_refusal "$@")"
    [ -n "$INTERNAL_DRIVE_ARG" ] ||
        PLAN_ERROR="$PLAN_ERROR This instance is recorded with one; pass --no-internal-drive to build it without."
    reject_plan
}
[ -z "$PRODUCT_CODE" ] || check_internal_drive_product "$PRODUCT_CODE"

# A probe extraction of the firmware, made at most once and only if something below
# actually has to look inside it. Three things might: identifying the family when
# --device was not given, picking between a family's architectures, and the build
# plan's look at Qt and the Engine release. Any can come first, and none should
# pay for the others. A run that keeps the instance's rootfs looks at that
# instead, since it is what the instance will be.
ROOTFS_IMG="$INSTANCE_DIR/rootfs.img"
# The builders create and resize the image before installing the shim stack, so a
# build that aborts partway leaves a valid-looking but incomplete ext4 image.
# Existence alone therefore does not mean "built" — this marker is written only
# after the builder exits successfully, and an unmarked image is rebuilt rather
# than trusted. Without this, a failed build yields an instance that boots to a
# login prompt with none of the shims, which looks like a working instance.
STAMP="$INSTANCE_DIR/.rootfs.complete"
KEEP_ROOTFS=0
if [ -e "$ROOTFS_IMG" ] && [ -e "$STAMP" ] && [ "$FORCE" -ne 1 ]; then
    KEEP_ROOTFS=1
else
    dependents_guard rootfs
fi
PROBE_IMG=""
ensure_probe() {
    [ -n "$PROBE_IMG" ] && return 0
    if [ "$KEEP_ROOTFS" = 1 ]; then
        PROBE_IMG="$ROOTFS_IMG"
        return 0
    fi
    build_phase probe
    echo "--- extracting $FIRMWARE to identify it ---"
    PROBE_IMG="$(build_tmp qengine-probe)"
    build_run extract_rootfs "$FIRMWARE" "$PROBE_IMG" >/dev/null
}

if [ -z "$DEVICE" ]; then
    ensure_probe
    DEVICE="$(detect_family "$PROBE_IMG")"
    [ -n "$DEVICE" ] || {
        echo "ERROR: $FIRMWARE matches no known device family." >&2
        echo "       Looked for the markers of: $(family_names)" >&2
        echo "       If this is a new family, add a row to DEVICE_FAMILIES in this script." >&2
        exit 1; }
    echo "--- identified as $DEVICE ---"
fi

DEVICE_ROWS="$(family_rows "$DEVICE")"
[ -n "$DEVICE_ROWS" ] || {
    echo "ERROR: --device must be one of: $(family_names)(got '$DEVICE')." >&2
    exit 1; }

# Which row, when a family has more than one architecture. A family with a single
# row needs no extraction to answer this, which is what keeps --device's promise of
# skipping one: only an ambiguous family pays.
if [ "$(printf '%s\n' "$DEVICE_ROWS" | wc -l)" -eq 1 ]; then
    DEVICE_ROW="$DEVICE_ROWS"
else
    ensure_probe
    FIRMWARE_ARCH="$(detect_arch "$PROBE_IMG")"
    [ -n "$FIRMWARE_ARCH" ] || {
        echo "ERROR: could not tell the architecture of $FIRMWARE -- no known dynamic loader." >&2
        exit 1; }
    echo "--- firmware is $FIRMWARE_ARCH ---"
    DEVICE_ROW="$(family_row "$DEVICE" "$FIRMWARE_ARCH")"
    [ -n "$DEVICE_ROW" ] || {
        echo "ERROR: $DEVICE on $FIRMWARE_ARCH has no row in DEVICE_FAMILIES, so there is no" >&2
        echo "       rootfs builder for it. Add one if this combination is now supported." >&2
        exit 1; }
fi

IFS='|' read -r _ ROW_ARCH DEVICE_MARKERS ROOTFS_BUILDER DISK_LAYOUT DATA_NAME EXTRA_DISK DEFAULT_CODE _ ROW_EXES <<EOF
$DEVICE_ROW
EOF
HEALTH_PROBE_KIND="$(sed -n "s/^$DEVICE|//p" "$REGISTRY_DIR/probes.txt")"

DATA_IMG="$INSTANCE_DIR/$DATA_NAME"

echo "=== instance : $NAME"
echo "=== device   : $DEVICE"
echo "=== firmware : $FIRMWARE"
echo "=== directory: $INSTANCE_DIR"
echo ""

### rootfs ####################################################################
# Built in the job's directory, under a name with the build ID in it: that is
# the path the privileged container's loop device shows, so cancel_build.sh can
# tell it from another build's.
WORK_ROOTFS="$WORK/rootfs-$QENGINE_BUILD_ID.img"
ROOTFS_ARGS=(--firmware "$FIRMWARE" --out "$WORK_ROOTFS")
[ -n "$SIZE" ] && ROOTFS_ARGS+=(--size "$SIZE")

# The drum module row's extra disk is LDMD's SD card. LDMF has none and keeps its
# content on an eMMC partition instead, which this disk stands in for.
if [ "$DEVICE" = drummodule ] && [ "${PRODUCT_CODE:-}" = LDMF ]; then
    EXTRA_DISK="drum-content:content.img"
fi

# An internal drive takes the same place, which no family with a row in drives.txt
# has anything in. The firmware has to be MPC's, whatever code it is given.
if [ "$INTERNAL_DRIVE" = 1 ]; then
    if [ "$DEVICE" != mpc ]; then
        PLAN_ERROR_CODE=internal_drive_unsupported
        PLAN_ERROR="--internal-drive is for MPC firmware, and this is $DEVICE."
        reject_plan
    fi
    check_internal_drive_product "${PRODUCT_CODE:-$DEFAULT_CODE}" "$ROW_ARCH"
    EXTRA_DISK="$DRIVE_LAYOUT:$DRIVE_IMAGE"
fi

# A writable disk is made again only where it is missing, deleted by hand as
# INSTANCES.md says, and is then as new to a layer as another rootfs.
#
# disk_wanted <image>: whether it has to be made. A link that leads nowhere is a
# disk kept on a drive that is not mounted now. A new one in its place would boot
# a guest that has lost everything, so it ends the build.
disk_wanted() {
    if [ -L "$1" ] && [ ! -e "$1" ]; then
        PLAN_ERROR_CODE=disk_link_broken
        PLAN_ERROR="$1 is a link to $(readlink "$1"), which is not there. Mount what holds it, or remove the link for a blank disk."
        reject_plan
    fi
    [ ! -e "$1" ]
}
if disk_wanted "$DATA_IMG"; then dependents_guard "$DATA_NAME"; fi
if [ "$EXTRA_DISK" != - ] && disk_wanted "$INSTANCE_DIR/${EXTRA_DISK#*:}"; then
    dependents_guard "${EXTRA_DISK#*:}"
fi

# The row's architecture, for a builder that serves more than one. The single-arch
# builders ignore it and guard their own.
export ARCH="$ROW_ARCH"

# The sound card name alsashim presents, normally detected by the armv7 builder
# (detect_audio_card.sh). Kept across --force like the product code, but only while
# the product code stays the same: a name chosen for one product is wrong for the
# next, and a changed code should go back to detection.
if [ -n "$AUDIO_CARD_NAME_ARG" ]; then
    AUDIO_CARD_NAME="$AUDIO_CARD_NAME_ARG"
elif [ -f "$RECORDED" ] &&
     { [ -z "$PRODUCT_CODE_ARG" ] ||
       [ "$PRODUCT_CODE_ARG" = "$(sed -n 's/^PRODUCT_CODE=//p' "$RECORDED")" ]; }; then
    # Sourced, as run_instance.sh reads it, because the value is written quoted:
    # "PRIME 4 Audio" has spaces.
    AUDIO_CARD_NAME="$(recorded AUDIO_CARD_NAME)"
else
    AUDIO_CARD_NAME=""
fi
if [ -n "$AUDIO_CARD_NAME" ]; then
    [ "$ROOTFS_BUILDER" = build_armv7_engine_rootfs.sh ] || {
        echo "ERROR: --audio-card-name applies to armv7 Engine, and this firmware" >&2
        echo "       builds with $ROOTFS_BUILDER." >&2
        exit 1; }
    export AUDIO_CARD_NAME
fi

### build plan ################################################################
# The profile, MONTERO and its mods, and the overlay, resolved before anything
# is built; see build_profile.sh for the rules, which are kept there alone.
# shellcheck source=build_profile.sh
. "$SCRIPT_DIR/build_profile.sh"
# shellcheck source=detect_guest.sh
. "$SCRIPT_DIR/detect_guest.sh"

ARG_PROFILE="$PROFILE_ARG"
ARG_MONTERO="$MONTERO_ARG"
ARG_MODS="$MODS_ARG"
ARG_MODS_GIVEN="$MODS_ARG_GIVEN"
REC_EXISTS=0
[ ! -f "$RECORDED" ] || REC_EXISTS=1
REC_PROFILE="$(recorded BUILD_PROFILE)"
REC_OVERRIDE="$(recorded MONTERO_OVERRIDE)"
REC_MONTERO="$(recorded MONTERO)"
REC_CI_MODS="$(recorded CI_MODS)"
MODS_ROOT="$REPO_ROOT/shims/montero/mods"
case "$ROOTFS_BUILDER" in
    build_arm64_rootfs.sh|build_armv7_engine_rootfs.sh) ENGINE_BUILDER=1 ;;
    *) ENGINE_BUILDER=0 ;;
esac

GUEST_QT=""
ENGINE_RELEASE=""
MONTERO_CAPABLE=0
MONTERO_UNAVAILABLE=""
APP_PROBE_UNAVAILABLE=""
OVERLAY=""
OVERLAY_DIGEST=""
resolve_build_profile || reject_plan
# The rootfs is looked at only when the answer matters: a profile reports what
# its target can take, and MONTERO asked for at all has to be checked. An
# unprofiled build without MONTERO stays as it was, extraction and all.
if [ "$ENGINE_BUILDER" = 1 ] &&
   { [ "$MONTERO_REQUESTED" = 1 ] || [ -n "$BUILD_PROFILE" ] || [ "$DRY_RUN" = 1 ]; }; then
    ensure_probe
    detect_guest "$PROBE_IMG"
fi
if [ "$HEALTH_PROBE_KIND" = app ]; then
    case "$BUILD_PROFILE" in desktop|ci) ensure_probe; detect_app_probe "$PROBE_IMG" ;; esac
fi
[ -z "$PROBE_IMG" ] || [ "$PROBE_IMG" = "$ROOTFS_IMG" ] || rm -f "$PROBE_IMG"
finish_build_plan || reject_plan

# The overlay: the one given, none with --no-overlay, else the one recorded.
if [ -n "$OVERLAY_ARG" ]; then
    OVERLAY="$OVERLAY_ARG"
elif [ "$NO_OVERLAY" = 0 ]; then
    OVERLAY="$(recorded OVERLAY)"
fi
OVERLAY_DIR=""
if [ -n "$OVERLAY" ]; then
    if [ "$ENGINE_BUILDER" != 1 ]; then
        PLAN_ERROR_CODE=overlay_unsupported
        PLAN_ERROR="an overlay goes into Engine rootfs images, and this firmware builds with $ROOTFS_BUILDER."
        reject_plan
    fi
    if [ ! -d "$OVERLAY" ]; then
        PLAN_ERROR_CODE=overlay_missing
        PLAN_ERROR="the overlay $OVERLAY is not a directory; pass --overlay again or --no-overlay."
        reject_plan
    fi
    # Checked and taken as it is now, so the digest is of what goes in.
    _overlay_args=("$OVERLAY")
    if [ "$KEEP_ROOTFS" != 1 ] && [ "$DRY_RUN" != 1 ]; then
        OVERLAY_DIR="$WORK/overlay"
        _overlay_args+=(--snapshot "$OVERLAY_DIR")
    fi
    _overlay_err="$(build_tmp overlay-check)"
    if ! OVERLAY_DIGEST="$(python3 -I "$SCRIPT_DIR/overlay.py" "${_overlay_args[@]}" 2>"$_overlay_err")"; then
        grep -v '^ERROR' "$_overlay_err" >&2 || true
        PLAN_ERROR_CODE=overlay_refused
        PLAN_ERROR="the overlay $OVERLAY was refused: $(sed -n 's/^ERROR: the overlay was refused: //p; s/^ERROR: //p' "$_overlay_err" | sed -n 1p)"
        reject_plan
    fi
fi

# Who sets Engine's LD_PRELOAD: QEngine's drop-in, or the firmware's own
# launcher (see --preload-owner above). The one given, else the one recorded.
PRELOAD_OWNER="${PRELOAD_OWNER_ARG:-$(recorded PRELOAD_OWNER)}"
PRELOAD_OWNER="${PRELOAD_OWNER:-qengine}"
if [ "$PRELOAD_OWNER" = launcher ]; then
    if [ "$ENGINE_BUILDER" != 1 ] || [ "$DEVICE" != engine ]; then
        PLAN_ERROR_CODE=preload_owner_unsupported
        PLAN_ERROR="--preload-owner launcher is for Engine rootfs images, and this firmware is $DEVICE, built with $ROOTFS_BUILDER."
        reject_plan
    fi
    _plan_warn "Engine's LD_PRELOAD is the firmware launcher's to set: QEngine's shims$([ "$MONTERO" != 1 ] || echo " and MONTERO") reach Engine only if the launcher is given them, which QEngine does not check at build time."
fi

# A kept rootfs has what it was built with. Settings that would put something
# else in it need it rebuilt, rather than an instance.env that says otherwise.
if [ "$KEEP_ROOTFS" = 1 ] && [ "$REC_EXISTS" != 1 ] &&
   { [ -n "$BUILD_PROFILE" ] || [ "$MONTERO" = 1 ] || [ -n "$OVERLAY" ] ||
     [ "$PRELOAD_OWNER" = launcher ] || [ "$INTERNAL_DRIVE" = 1 ]; }; then
    # Nothing says what the kept rootfs was built with, so it cannot be
    # labelled with a profile, MONTERO, an overlay or a drive it may not have.
    # shellcheck disable=SC2034 # written into the plan by write_plan
    PLAN_ERROR_CODE=rebuild_required
    PLAN_ERROR="the instance's rootfs is kept and no instance.env says what it was built with; pass --force to rebuild it."
    reject_plan
fi
if [ "$KEEP_ROOTFS" = 1 ] && [ "$REC_EXISTS" = 1 ]; then
    _changed=""
    [ "$BUILD_PROFILE" = "$REC_PROFILE" ] || _changed="$_changed, profile"
    [ "$MONTERO" = "${REC_MONTERO:-0}" ] || _changed="$_changed, MONTERO"
    if grep -q '^INSTALLED_MODS=' "$RECORDED" &&
       [ "$INSTALLED_MODS" != "$(recorded INSTALLED_MODS)" ]; then
        _changed="$_changed, mods"
    fi
    # An MPC built as desktop before there was a probe for it has none, and one from
    # before health probes were recorded says nothing of them.
    if [ "$HEALTH_PROBE_KIND" = app ] && [ "$HEALTH_PROBES" != "$(recorded HEALTH_PROBES)" ] &&
       { [ "$HEALTH_PROBES" = effective ] || grep -q '^HEALTH_PROBES=' "$RECORDED"; }; then
        _changed="$_changed, health probe"
    fi
    [ "$OVERLAY_DIGEST" = "$(recorded OVERLAY_DIGEST)" ] || _changed="$_changed, overlay"
    _rec_owner="$(recorded PRELOAD_OWNER)"
    [ "$PRELOAD_OWNER" = "${_rec_owner:-qengine}" ] || _changed="$_changed, preload owner"
    _rec_drive="$(recorded INTERNAL_DRIVE)"
    [ "${INTERNAL_DRIVE:-0}" = "${_rec_drive:-0}" ] || _changed="$_changed, internal drive"
    if [ -n "$_changed" ]; then
        # shellcheck disable=SC2034 # written into the plan by write_plan
        PLAN_ERROR_CODE=rebuild_required
        PLAN_ERROR="this changes what the instance's kept rootfs holds (${_changed#, }); pass --force to rebuild it."
        reject_plan
    fi
fi

# On RK3288 the writable disk is also /etc's overlay, and --force keeps it:
# whatever the guest wrote there hides the rebuilt rootfs's file of the same
# name, /etc/hosts and the unit's drop-ins included, and nothing here reads it.
if [ "$DISK_LAYOUT" = mpc ] && [ "$DEVICE" = engine ] && [ -e "$DATA_IMG" ] &&
   { [ -n "$BUILD_PROFILE" ] || [ -n "$OVERLAY" ]; }; then
    _plan_warn "$DATA_NAME is kept, and on RK3288 it holds /etc's overlay, which can hide the rebuilt /etc/hosts and unit drop-ins and is not checked. Delete it for a guest built only from this rootfs."
fi

write_plan
for _w in ${PLAN_WARNINGS:+"$PLAN_WARNINGS"}; do
    printf '%s\n' "$_w" | sed 's/^/WARNING: /' >&2
done
echo "=== profile  : ${BUILD_PROFILE:-none}, MONTERO $MONTERO (${MONTERO_SOURCE}${MONTERO_UNAVAILABLE_REASON:+; unavailable: $MONTERO_UNAVAILABLE_REASON})"
if [ "$DRY_RUN" = 1 ]; then
    exit 0
fi

# Exported for the builders, which read these from the environment.
export MONTERO MONTERO_MODS_DIR MONTERO_MODS_ONLY OVERLAY_DIR HEALTH_PROBES PRELOAD_OWNER INTERNAL_DRIVE
export HEALTH_PROBE_KIND
# The application the app probe goes into and its collector accepts, whole.
[ "$HEALTH_PROBE_KIND" != app ] || export APP_EXE="$ROW_EXES"
if [ "$MONTERO" = 1 ]; then export MONTERO_MODS_LIST; fi
REQUIRE_UNINSTRUMENTED=0
[ "$BUILD_PROFILE" != ci-minimal ] || REQUIRE_UNINSTRUMENTED=1
export REQUIRE_UNINSTRUMENTED

# Written before the first file of the instance is replaced and removed once
# instance.env is, so an instance a build stopped partway through committing says
# which build it was, inspect reports it incomplete, and the next run builds with
# the settings the replaced rootfs has, which instance.env does not hold yet.
MARKER="$INSTANCE_DIR/.build"
MARKER_WRITTEN=0

BUILT_ROOTFS=""
if [ "$KEEP_ROOTFS" = 1 ]; then
    echo "--- rootfs.img exists, keeping it (pass --force to rebuild) ---"
    CANDIDATE_ROOTFS="$ROOTFS_IMG"
else
    if [ -e "$ROOTFS_IMG" ] && [ ! -e "$STAMP" ]; then
        echo "--- rootfs.img is present but incomplete (a previous build failed) — rebuilding ---"
    fi
    # The manifest's draft, begun before the builder so the build ID, revision
    # and time are fixed before anything of the guest is made; the builder
    # finishes it. A product code nobody chose is the builder's default, which
    # some builders work out from the rootfs, so it is left unrecorded rather
    # than guessed.
    build_phase identity
    build_info_begin "$FIRMWARE" \
        BUILDER="$ROOTFS_BUILDER" DEVICE="$DEVICE" ARCH="$ROW_ARCH" \
        PRODUCT_CODE="$PRODUCT_CODE" PRODUCT_CODE_SOURCE="$PRODUCT_CODE_SOURCE" \
        AUDIO_CARD_NAME="$AUDIO_CARD_NAME" \
        BUILD_PROFILE="$BUILD_PROFILE" BUILD_PROFILE_SOURCE="$BUILD_PROFILE_SOURCE" \
        MONTERO="$MONTERO" MONTERO_SOURCE="$MONTERO_SOURCE" \
        MONTERO_OVERRIDE="$MONTERO_OVERRIDE" MONTERO_OVERRIDE_SOURCE="$MONTERO_OVERRIDE_SOURCE" \
        MONTERO_UNAVAILABLE="$MONTERO_UNAVAILABLE_REASON" \
        GUEST_QT="$GUEST_QT" ENGINE_RELEASE="$ENGINE_RELEASE" \
        INSTALLED_MODS="$INSTALLED_MODS" MONTERO_MODS_DIR="$MONTERO_MODS_DIR" \
        MONTERO_MODS_ONLY="$MONTERO_MODS_ONLY" CI_MODS="$CI_MODS" CI_MODS_GIVEN="$ARG_MODS_GIVEN" \
        HEALTH_PROBES="$HEALTH_PROBES" HEALTH_PROBES_REASON="$HEALTH_PROBES_REASON" \
        HEALTH_PROBE_KIND="$HEALTH_PROBE_KIND" \
        SETTINGS_ENTRY="$SETTINGS_ENTRY" SETTINGS_ENTRY_REASON="$SETTINGS_ENTRY_REASON" \
        OVERLAY_DIGEST="$OVERLAY_DIGEST" PRELOAD_OWNER="$PRELOAD_OWNER" \
        INTERNAL_DRIVE="$INTERNAL_DRIVE"
    build_phase rootfs
    build_run "$SCRIPT_DIR/$ROOTFS_BUILDER" "${ROOTFS_ARGS[@]}"
    BUILT_ROOTFS="$WORK_ROOTFS"
    CANDIDATE_ROOTFS="$WORK_ROOTFS"
    build_info_check "$WORK_ROOTFS" "$DEBUGFS"
fi

# The plan's settings as instance.env and .build record them, after MONTERO.
# Only once there is something beyond MONTERO to say: an unprofiled build
# without an override or overlay records what it did before profiles.
plan_settings() {
    if [ -z "$BUILD_PROFILE" ] && [ "$RECORD_OVERRIDE" != 1 ] && [ -z "$OVERLAY" ] &&
       [ "$PRELOAD_OWNER" != launcher ]; then
        return 0
    fi
    printf 'BUILD_PROFILE=%s\n' "$BUILD_PROFILE"
    [ "$RECORD_OVERRIDE" != 1 ] || printf 'MONTERO_OVERRIDE=%s\n' "$MONTERO_OVERRIDE"
    printf 'MONTERO_REQUESTED=%s\n' "$MONTERO_REQUESTED"
    printf 'MONTERO_SOURCE=%s\n' "$MONTERO_SOURCE"
    printf 'MONTERO_UNAVAILABLE=%s\n' "$(printf '%q' "$MONTERO_UNAVAILABLE_REASON")"
    printf 'GUEST_QT=%s\nENGINE_RELEASE=%s\n' "$GUEST_QT" "$ENGINE_RELEASE"
    printf 'INSTALLED_MODS=%s\n' "$(printf '%q' "$INSTALLED_MODS")"
    printf 'MONTERO_MODS_DIR=%s\n' "$MONTERO_MODS_DIR"
    printf 'HEALTH_PROBES=%s\nSETTINGS_ENTRY=%s\n' "$HEALTH_PROBES" "$SETTINGS_ENTRY"
    [ "$BUILD_PROFILE" != ci ] || printf 'CI_MODS=%s\n' "$(printf '%q' "$CI_MODS")"
    printf 'OVERLAY=%s\nOVERLAY_DIGEST=%s\n' "$(printf '%q' "$OVERLAY")" "$OVERLAY_DIGEST"
    [ "$PRELOAD_OWNER" != launcher ] || printf 'PRELOAD_OWNER=launcher\n'
}

# What the rootfs is about drives, recorded for every build. INTERNAL_DRIVE only
# once either option was given. DRIVES_OFFERED says its udev rule lets the
# application see a drive attached for one run (rootfs_steps/hide_internal_disks.sh),
# so a kept rootfs has it only if it was recorded for it: running this script over an
# older one does not change the rule in it.
DRIVES_OFFERED="$(recorded DRIVES_OFFERED)"
[ -z "$BUILT_ROOTFS" ] || DRIVES_OFFERED=1
drive_settings() {
    [ -z "$INTERNAL_DRIVE" ] || printf 'INTERNAL_DRIVE=%s\n' "$INTERNAL_DRIVE"
    [ -z "$DRIVES_OFFERED" ] || printf 'DRIVES_OFFERED=%s\n' "$DRIVES_OFFERED"
}

# Renames into the instance happen with INT and TERM held back, so a cancel
# arriving meanwhile takes effect between them rather than halfway through one.
CANCEL_PENDING=""
commit() {
    trap 'CANCEL_PENDING=130' INT
    trap 'CANCEL_PENDING=143' TERM
    if [ "$MARKER_WRITTEN" = 0 ]; then
        {
            printf 'BUILD_ID=%s\nDEVICE=%s\nPRODUCT_CODE=%s\nMONTERO=%s\nAUDIO_CARD_NAME=%s\n' \
                "$QENGINE_BUILD_ID" "$DEVICE" "$PRODUCT_CODE" "$MONTERO" "$(printf '%q' "$AUDIO_CARD_NAME")"
            plan_settings
            drive_settings
        } > "$MARKER.$QENGINE_BUILD_ID"
        mv -f "$MARKER.$QENGINE_BUILD_ID" "$MARKER"
        MARKER_WRITTEN=1
    fi
    "$@"
    trap 'build_job_cancel 130' INT
    trap 'build_job_cancel 143' TERM
    [ -z "$CANCEL_PENDING" ] || build_job_cancel "$CANCEL_PENDING"
}

### device family #############################################################
# Confirm the firmware really is the family that was asked for, now that there is a
# filesystem to look at. --device still has to be given up front, because it selects
# the builder that performs the extraction, but it no longer has to be trusted after
# the fact.
#
# This catches a mismatch the architecture guards cannot. Those compare the rootfs
# against their own builder's architecture, so engine-vs-mpc confusion is only caught
# while the two families happen to differ in architecture. An arm64 MPC image built
# as --device engine passes them and gets the entire Engine shim stack installed into
# an MPC rootfs, producing an instance that boots and can never work.
DETECTED_FAMILY="$(detect_family "$CANDIDATE_ROOTFS")"
if [ -z "$DETECTED_FAMILY" ]; then
    echo "ERROR: $CANDIDATE_ROOTFS matches no known device family." >&2
    echo "       Looked for the markers of: $(family_names)" >&2
    echo "       If this is a new family, add a row to DEVICE_FAMILIES in this script." >&2
    exit 1
elif [ "$DETECTED_FAMILY" != "$DEVICE" ]; then
    echo "ERROR: --device $DEVICE was asked for, but this rootfs identifies as $DETECTED_FAMILY" >&2
    echo "       (looked for $DEVICE_MARKERS and did not find it)." >&2
    echo "       It has been built with the wrong shim stack; rebuild with" >&2
    echo "       --device $DETECTED_FAMILY --force." >&2
    exit 1
fi
echo "--- rootfs is $DETECTED_FAMILY ---"

### data disk #################################################################
# Never rebuilt by --force: this is where the guest's own state lives, and its
# partition GUIDs are fixed by the guest's mount units, so there is nothing
# version-specific to regenerate. Delete it by hand for a factory-fresh guest.
NEW_DATA=""
if ! disk_wanted "$DATA_IMG"; then
    echo "--- $DATA_NAME exists, keeping it (delete it by hand for a clean /data) ---"
else
    build_phase data-disk
    NEW_DATA="$WORK/$DATA_NAME"
    build_run "$SCRIPT_DIR/make_disk.sh" --family "$DISK_LAYOUT" "$NEW_DATA"
fi

# Kept the same way as /data, since it holds what the guest writes.
SD_IMG=""
NEW_SD=""
if [ "$EXTRA_DISK" != - ]; then
    SD_IMG="$INSTANCE_DIR/${EXTRA_DISK#*:}"
    if ! disk_wanted "$SD_IMG"; then
        echo "--- $(basename "$SD_IMG") exists, keeping it (delete it by hand for a blank one) ---"
    else
        NEW_SD="$WORK/${EXTRA_DISK#*:}"
        build_run "$SCRIPT_DIR/make_disk.sh" --family "${EXTRA_DISK%%:*}" "$NEW_SD"
    fi
fi
# An image of an internal drive this build does not attach, after
# --no-internal-drive or as the other generation, is the user's to delete.
if [ -n "$INTERNAL_DRIVE" ]; then
    for _image in $(internal_drive_images); do
        if [ -e "$INSTANCE_DIR/$_image" ] && [ "$INSTANCE_DIR/$_image" != "$SD_IMG" ]; then
            echo "--- $_image is left in the instance and not attached (delete it by hand if you do not want it back) ---"
        fi
    done
fi

### kernel ####################################################################
# The kernel has to match the rootfs's architecture, and that is not implied by
# --device: Engine OS ships on both RK3288 (armv7) and RK3588 (arm64), and so does
# MPC. Nor is it implied by the container format -- the AZ0x set spans both. So it
# is read off the built filesystem instead of guessed from a product-code table:
# the dynamic loader's name is architecture-specific and unambiguous.
#
# Probing after the rootfs build rather than before is what makes this work at all:
# the kernel is not needed until boot, so by the time it is chosen the filesystem
# that decides it already exists.
ARCH="$(detect_arch "$CANDIDATE_ROOTFS")"
if [ -z "$ARCH" ]; then
    echo "ERROR: could not tell the architecture of $CANDIDATE_ROOTFS -- no known dynamic loader." >&2
    exit 1
elif [ "$ARCH" != "$ROW_ARCH" ]; then
    # The builders each guard their own architecture, so reaching here means one of
    # them accepted a rootfs it should have rejected, or a registry row names the
    # wrong builder. Either way the shim stack is now wrong for this rootfs.
    echo "ERROR: built with the $ROW_ARCH row ($ROOTFS_BUILDER) but $CANDIDATE_ROOTFS is $ARCH." >&2
    exit 1
fi

# The rootfs has passed every check, so it and any new disk go into the instance
# now, ahead of the kernel: a kernel that fails to build leaves an instance whose
# rootfs is complete and kept by the next run, as before.
# Whatever got the name of a new disk since it was looked for is not this build's to
# replace. Asked before anything of the instance is touched.
check_new_disks() {
    if { [ -z "$NEW_DATA" ] || disk_wanted "$DATA_IMG"; } &&
       { [ -z "$NEW_SD" ] || disk_wanted "$SD_IMG"; }; then
        return 0
    fi
    echo "ERROR: a disk of $NAME appeared while it was being built; run this again to keep it." >&2
    exit 1
}
DEPENDENTS_GONE=()
commit_disks() {
    # Aside by a rename each, so they go in the same moment as the image under
    # them and a build that failed before this cost nothing. One that is killed
    # here leaves dot names, which qengine clears away.
    if [ -n "$BUILT_ROOTFS$NEW_DATA$NEW_SD" ]; then
        for _d in "$REPO_ROOT/build/layers/$NAME"/*/ "$REPO_ROOT/build/snapshots/$NAME"/*/; do
            [ -d "$_d" ] || continue
            _gone="$(dirname "$_d")/.gone-$QENGINE_BUILD_ID-$(basename "$_d")"
            # `qengine layer remove` takes no instance lock and may get there first.
            if mv "${_d%/}" "$_gone" 2>/dev/null; then
                DEPENDENTS_GONE+=("$_gone")
            elif [ -d "$_d" ]; then
                echo "WARNING: could not remove $_d; it is unusable now." >&2
            fi
        done
    fi
    if [ -n "$BUILT_ROOTFS" ]; then
        # The old manifest goes with the old stamp, and the new one goes in
        # with the rootfs it describes, before the stamp: a stamped rootfs
        # never sits beside another build's manifest. Copied in beside its
        # place first, so the rename that publishes it is within the instance.
        cp "$(build_info_file)" "$INSTANCE_DIR/.build-info.json.$QENGINE_BUILD_ID"
        rm -f "$STAMP" "$INSTANCE_DIR/build-info.json"
        mv -f "$BUILT_ROOTFS" "$ROOTFS_IMG"
        mv -f "$INSTANCE_DIR/.build-info.json.$QENGINE_BUILD_ID" "$INSTANCE_DIR/build-info.json"
        touch "$STAMP"
    fi
    [ -z "$NEW_DATA" ] || mv -n "$NEW_DATA" "$DATA_IMG"
    [ -z "$NEW_SD" ] || mv -n "$NEW_SD" "$SD_IMG"
}
build_phase commit
check_new_disks
# The stamp goes before .build records the new settings, so a build killed in
# between leaves the old rootfs without its stamp, which the next run rebuilds,
# never a stamped rootfs beside settings that are not its own.
[ -z "$BUILT_ROOTFS" ] || rm -f "$STAMP"
commit commit_disks
for _d in ${DEPENDENTS_GONE[@]+"${DEPENDENTS_GONE[@]}"}; do
    echo "--- removing ${_d#"$REPO_ROOT/"}, made over the images this build replaced ---"
    rm -rf "$_d" || echo "WARNING: could not remove $_d." >&2
done

# A guest's copy of QEngine's old drop-in outlives the rootfs it came with in the
# data disk of an RK3288 MPC or drum module, and overrides the new one's; see
# clean_override.sh. Now, when the new rootfs is in and the layers over the disk
# have gone. The instance is complete without it, so it cannot fail the build. A build
# stopped before it got here left its marker, and the next one does it instead, unless
# something has been made over the disk since.
CLEAN_OVERRIDE="$BUILT_ROOTFS"
if [ "$RECORDED" = "$MARKER" ] && [ -z "$BUILT_ROOTFS" ]; then
    CLEAN_OVERRIDE=1
    for _d in "$REPO_ROOT/build/layers/$NAME"/*/ "$REPO_ROOT/build/snapshots/$NAME"/*/; do
        [ ! -d "$_d" ] || CLEAN_OVERRIDE=""
    done
fi
if [ -n "$CLEAN_OVERRIDE" ] && [ -z "$NEW_DATA" ] &&
   [ "$ROOTFS_BUILDER" = build_mpc_rootfs.sh ] && [ "$ROW_ARCH" = armhf ]; then
    build_run "$SCRIPT_DIR/clean_override.sh" "$DATA_IMG" ||
        echo "WARNING: $DATA_NAME was not checked for an older build's override.conf in /etc/systemd/system, which would override this build's settings for the application." >&2
fi

KERNEL_IMG="$REPO_ROOT/build/vmlinuz-generic-$ARCH"
INITRD_IMG="$REPO_ROOT/build/initrd-generic-$ARCH"

echo "--- rootfs is $ARCH ---"

# Built on demand rather than left as an instruction to follow: it is shared by
# every instance of this architecture, so this happens once and is a no-op after.
# Two builds of one architecture can both find it missing; get_kernel.sh
# --if-missing makes the second wait for the first and then find it there.
if [ ! -s "$KERNEL_IMG" ] || [ ! -s "$INITRD_IMG" ]; then
    build_phase kernel
    echo "--- no $ARCH kernel yet, building it (once per architecture) ---"
    build_run "$SCRIPT_DIR/get_kernel.sh" --arch "$ARCH" --if-missing
    [ -s "$KERNEL_IMG" ] && [ -s "$INITRD_IMG" ] || {
        echo "ERROR: get_kernel.sh --arch $ARCH did not produce $KERNEL_IMG and $INITRD_IMG." >&2
        exit 1; }
else
    echo "--- reusing the existing $ARCH kernel ---"
fi

# run_qemu.sh takes its machine type and device models from ARCH, so either
# architecture boots. Only an untried combination is worth a word, flagged as
# unproven rather than implying it is broken; every row today has been booted. armv7
# Engine reaches a rendered UI but has no audio or control surface yet — see the note
# at the top of build_armv7_engine_rootfs.sh. arm64 MPC (3.10.0 Gen 2, as ACVA3)
# reaches a rendered UI with touch and, like Gen 1, no audio device.
# MPC Sample (1.3.0, AC50, arm64) reaches the trim UI without audio or a control surface.
# HeadRush Prime (5.2.0, HG06, armhf) renders with silent loopback audio. VX5
# (1.2.2, HV03, arm64) has host audio and its panel and MIDI through vx5surface.
case "$DEVICE:$ARCH" in
    engine:arm64|engine:armhf|mpc:arm64|mpc:armhf|mpc-sample:arm64|drummodule:armhf|headrush:arm64|headrush:armhf) ;;
    *) echo "NOTE: $DEVICE on $ARCH is an untried combination. A command line will be"
       echo "      built for it, but nothing here has booted one yet." ;;
esac

### instance.env ##############################################################
# The root filesystem UUID is a property of this particular extraction, so it is
# read off the built image rather than hardcoded — it differs between firmware
# versions, which is why a hardcoded one only ever booted a single build.
ROOT_UUID="$("$DUMPE2FS" -h "$ROOTFS_IMG" 2>/dev/null | awk -F': *' '/Filesystem UUID/{print $2}')"
[ -n "$ROOT_UUID" ] || { echo "ERROR: could not read a filesystem UUID from $ROOTFS_IMG" >&2; exit 1; }

# Host ports are derived from the instance name so two instances never collide,
# deterministically and without a registry file. Override in instance.env if a
# port is already taken on the host.
OFFSET=$(( $(printf '%s' "$NAME" | cksum | cut -d' ' -f1) % 90 + 1 ))

# A legacy rootfs serves Engine through its own Qt VNC server and touchscreen
# bridge; QEMU's display is only the guest console. Record its host port beside
# the other per-instance settings, so it never needs a second launcher.
ENGINE_VNC_PORT=""
if "$DEBUGFS" -R 'stat /etc/qengine/legacy-engine' "$ROOTFS_IMG" 2>/dev/null | grep -q 'Inode:'; then
    ENGINE_VNC_PORT=$((6000 + OFFSET))
    DISPLAY_MODE=vnc
fi

# run_instance.sh sources this file, so a value that can hold spaces is written
# quoted. Only the firmware path can: every HeadRush updater's name has them
# ("HeadRush Prime 5.2.0 Firmware Updater - Mac.zip"), and the rest are paths
# QEngine itself chooses.
# Written beside it and renamed over it, so an instance never has half a file.
ENV_NEXT="$INSTANCE_DIR/.instance.env.$QENGINE_BUILD_ID"
PLAN_SETTINGS="$(plan_settings; drive_settings)"
cat > "$ENV_NEXT" <<EOF
# Generated by new_instance.sh — read by scripts/qemu/run_instance.sh.
# Edit freely; nothing regenerates this file unless you delete it.
INSTANCE_NAME=$NAME
DEVICE=$DEVICE
FIRMWARE_IMG=$(printf '%q' "$FIRMWARE")
DISPLAY_MODE=$DISPLAY_MODE
ROOTFS_IMG=$ROOTFS_IMG
DATA_IMG=$DATA_IMG
SD_IMG=$SD_IMG
ROOT_UUID=$ROOT_UUID
ARCH=$ARCH
PRODUCT_CODE=$PRODUCT_CODE
MONTERO=$MONTERO${PLAN_SETTINGS:+
$PLAN_SETTINGS}
AUDIO_CARD_NAME=$(printf '%q' "$AUDIO_CARD_NAME")
KERNEL_IMG=$KERNEL_IMG
INITRD_IMG=$INITRD_IMG
SSH_PORT=$(( 2200 + OFFSET ))
VNC_DISPLAY=$OFFSET
EOF
if [ -n "$ENGINE_VNC_PORT" ]; then
    printf 'ENGINE_VNC_PORT=%s\nSMP=4\n' "$ENGINE_VNC_PORT" >> "$ENV_NEXT"
fi
# A product with more than one screen gets as many outputs, from the product
# registry, rather than relying on the key being added by hand after every
# rebuild: Engine on JP22 creates three windows and aborts if they share one
# EGLFS screen.
DISPLAYS="$(awk -F'|' -v code="$PRODUCT_CODE" \
    'code != "" && $1 == code { print $6; exit }' "$REGISTRY_DIR/products.txt")"
case "$DISPLAYS" in
    ''|*[!0-9]*|1) ;;
    *) printf 'GPU_MAX_OUTPUTS=%s\n' "$DISPLAYS" >> "$ENV_NEXT" ;;
esac
# A builder that knows the app's screen better than run_qemu.sh's per-family
# default leaves it in the rootfs, as the armv7 builder does for Flex Prime.
SCREEN_SIZE="$("$DEBUGFS" -R 'cat /etc/qengine/screen' "$ROOTFS_IMG" 2>/dev/null | tr -d '[:space:]')"
case "$SCREEN_SIZE" in
    [0-9]*x[0-9]*) printf 'SCREEN=%s\n' "$SCREEN_SIZE" >> "$ENV_NEXT" ;;
esac
commit_env() {
    mv -f "$ENV_NEXT" "$INSTANCE_DIR/instance.env"
    rm -f "$MARKER"
}
commit commit_env

echo ""
echo "Created instance $NAME"
sed 's/^/  /' "$INSTANCE_DIR/instance.env" | grep -v '^  #'
echo ""
echo "Boot it with:"
echo "  scripts/qemu/run_instance.sh --name $NAME"
