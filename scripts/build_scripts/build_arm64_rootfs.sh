#!/bin/bash
# Automates extraction and modification of a stock *arm64 / RK3588* Engine OS rootfs
# for QEngine.
#
# Steps:
#   1. Extract the rootfs partition out of the firmware image (extract_rootfs.sh).
#   2. Grow the image and its filesystem to a runtime-usable size.
#   3. Block telemetry (docs/BLOCKING_TELEMETRY.md).
#   4. Build alsashim (the only shim built here rather than committed
#      prebuilt — see the build step below).
#   5. Copy the dtshim/drmatomic/alsashim/teeshim/quitshim/touchbridge shims +
#      fake-dt files into /root.
#   6. Wire touchbridge.service, midisurface.service (virtual control
#      surface), controllermap.service (USB controller ->
#      assignment mapping), and QEngine's engine.service drop-in so
#      engine.service actually loads the shims and starts eglfs.
#   7. Blank the root password for passwordless serial-console login, and
#      disable the tty1 getty so stray keystrokes can't reach a hidden root
#      shell behind the fullscreen display.
#   8. Replace the vendor libgallium with one that has virgl in it, so GL goes to
#      the host's GPU rather than being rasterized on an emulated CPU
#
# Usage: build_arm64_rootfs.sh [--firmware <path>] [--out <path>]
#                               [--size <bytes>] [--force]
#   --firmware  Firmware .img to extract from.
#   --out       Output rootfs image path. Default: build/rootfs_out.img
#   --size      Final image size in bytes. Default: 4294967296 (4GiB)
#   --force     Overwrite --out if it already exists.
#
# Environment:
#   PRODUCT_CODE  which of this image's device identities to spoof. Default RMZ2.
#   MONTERO       1 to build MONTERO, the QML mod loader, with every mod under
#                 shims/montero/mods, install them in /root, and preload MONTERO
#                 into Engine. Off by default: it is the one shim that needs Qt to
#                 build, which costs this build its own container. Refused unless
#                 the rootfs has Qt 6 and says its Engine release (detect_guest.sh).
#   MONTERO_MODS_LIST  which mods, as build_montero.sh --mods takes them. Unset
#                 means every one; new_instance.sh sets it from the build profile.
#   MONTERO_MODS_DIR   where they go, /root/montero/mods unless set.
#   MONTERO_MODS_ONLY  1 to name that directory alone in Engine's MONTERO_MODS,
#                 as a ci build does, so no other mods are searched.
#   OVERLAY_DIR   a directory copied into the rootfs; see apply_overlay.sh.
#   REQUIRE_UNINSTRUMENTED  1 to fail unless the finished rootfs has nothing of
#                 MONTERO in it, for a ci-minimal build.
#   HEALTH_PROBES effective to install the health collector beside the
#                 qengine-health mod; anything else leaves it out. Run by hand,
#                 name qengine-health in MONTERO_MODS_LIST too, as "all" leaves
#                 QEngine's own mods out; the manifest check refuses a probe
#                 without its mod.
#   PRELOAD_OWNER launcher when the firmware's own launcher sets Engine's
#                 LD_PRELOAD; see unit_dropin.sh's guard_unit_env. qengine, the
#                 default, refuses a unit that could change QEngine's preload.
#
# Every build writes its manifest, build-info.json, into the job directory and
# the guest (build_info.sh); new_instance.sh begins it, and a run by hand
# begins its own.
#   BINWALK       1 to extract with binwalk instead of QEngine's readers. See
#                 extract_rootfs.sh.
#
# Requires: python3 (binwalk with BINWALK=1), qemu-img, docker.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SCRIPT_DIR_SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHIMS_DIR="$REPO_ROOT/shims"
# The builders mount the whole shims tree read-only, so a shim shared between
# them is reached at the same path in either: /shims/<name> for the shared ones,
# /shims/rk3288 or /shims/rk3588 for the two that are genuinely per-SoC. What
# they compile goes to the build's own directory, mounted at /built in the same
# layout, as <name>/<name>_$SHIM_ARCH: one source, one artifact per architecture,
# and never a file another build could be reading.
SHIM_ARCH="arm64"

OUT_PATH="$REPO_ROOT/build/rootfs_out.img"
SIZE=4294967296
FORCE=0
# Defaulted so that omitting --firmware reaches the check below instead of
# dying with `FIRMWARE_IMG: unbound variable` under `set -u`.
FIRMWARE_IMG=""

while [ $# -gt 0 ]; do
    case "$1" in
        --firmware) FIRMWARE_IMG="$2"; shift 2 ;;
        --out) OUT_PATH="$2"; shift 2 ;;
        --size) SIZE="$2"; shift 2 ;;
        --force) FORCE=1; shift ;;
        *) echo "ERROR: unrecognized argument: $1" >&2; exit 1 ;;
    esac
done

if [ ! -f "$FIRMWARE_IMG" ]; then
    echo "ERROR: Valid firmware image required: $FIRMWARE_IMG" >&2
    exit 1
fi

if [ -e "$OUT_PATH" ] && [ "$FORCE" -ne 1 ]; then
    echo "ERROR: $OUT_PATH already exists — refusing to overwrite (pass --force to replace it)." >&2
    exit 1
fi

EXTRACTOR=python3; [ "${BINWALK:-0}" = 1 ] && EXTRACTOR=binwalk
for bin in "$EXTRACTOR" qemu-img docker file; do
    command -v "$bin" >/dev/null 2>&1 || { echo "ERROR: '$bin' is required but not found on PATH." >&2; exit 1; }
done

OUT_DIR="$(cd "$(dirname "$OUT_PATH")" && pwd)"
OUT_NAME="$(basename "$OUT_PATH")"
mkdir -p "$OUT_DIR"

# Every temporary file, compiled shim and container of this build belongs to one
# build job; see build_job.sh. new_instance.sh starts the job and this joins it.
# shellcheck source=build_job.sh
. "$SCRIPT_DIR_SELF/build_job.sh"
build_job_init
trap 'build_job_finish $?' EXIT
SHIM_OUT="$(build_tmp -d "shims-$SHIM_ARCH")"

# Pin the host-architecture containers explicitly. Docker caches images under a
# bare tag regardless of the platform they were pulled for, so once anything has
# pulled debian:bookworm-slim for arm64 (this script's own shim container does,
# and so does the documented binfmt check), a later `docker run` with no
# --platform silently reuses the arm64 image and runs emulated. That made the
# privileged container's architecture depend on pull order rather than on intent.
HOST_PLATFORM="$(build_host_platform)"

### 1. Extract the rootfs partition #########################################

# Shared with the other rootfs builder and with new_instance.sh, which needs the
# same extraction to identify a firmware's device family before it can choose
# between us. It sets EXTRACTED_ROOTFS_SIZE and cleans up its own scratch dir.
# shellcheck source=extract_rootfs.sh
. "$SCRIPT_DIR_SELF/extract_rootfs.sh"
# Which Mesa this firmware ships, and in which layout. Read off the rootfs rather
# than assumed from the architecture: both follow the firmware, and arm64 has
# shipped each of the two layouts -- 4.5.0/4.6.0 in the DRI one, 5.0.x in the
# gallium one. See detect_mesa.sh.
# shellcheck source=detect_mesa.sh
. "$SCRIPT_DIR_SELF/detect_mesa.sh"

# What the firmware's Qt and Engine release allow. new_instance.sh has checked
# already; this is for the builder run by hand.
# shellcheck source=detect_guest.sh
. "$SCRIPT_DIR_SELF/detect_guest.sh"
# shellcheck source=build_info.sh
. "$SCRIPT_DIR_SELF/build_info.sh"

# The manifest's draft, begun before the firmware is read; see build_info.sh.
build_info_ensure_draft
extract_rootfs "$FIRMWARE_IMG" "$OUT_PATH"
detect_mesa "$OUT_PATH"
if [ "${MONTERO:-0}" = 1 ]; then
    detect_guest "$OUT_PATH"
    [ "$MONTERO_CAPABLE" = 1 ] || {
        echo "ERROR: MONTERO cannot go into this rootfs: $MONTERO_UNAVAILABLE." >&2; exit 1; }
fi

### 2. Grow the image and filesystem #########################################

echo "--- resizing image to $SIZE bytes ---"
qemu-img resize -f raw "$OUT_PATH" "$SIZE"

### 2b. Build the shims ######################################################
# The shim binaries are .gitignored (*.so, plus the shared shims' per-arch
# outputs by name), so
# a fresh clone has sources only — this step is what makes the install step
# below work at all rather than silently depending on artifacts a previous
# session happened to leave in the working tree. Building them here also
# means an edited .c can never be shadowed by a stale .so.
#
# debian:bookworm for glibc 2.36, comfortably older than the guest's 2.39
# (older is the safe direction) — see docs/BUILDING.md, "Toolchain". One container for all
# of them, since the apt-get dominates the cost.
STAGE_DIR="$(build_tmp -d build-arm64-rootfs-stage)"

echo "--- building shims from source ---"
# `docker run --platform` does not re-pull: if the tag is already cached for a
# different architecture Docker reuses that image, so the platform actually used
# depends on pull order. build_image pulls for the platform and pins the result.
SHIM_IMAGE="$(build_image linux/arm64 debian:bookworm)"
# shellcheck disable=SC2016
build_docker_run shims --rm --platform linux/arm64 \
    -e SHIM_ARCH="$SHIM_ARCH" \
    -v "$SHIMS_DIR:/shims:ro" \
    -v "$SHIM_OUT:/built" \
    -v "$STAGE_DIR:/stage" \
    "$SHIM_IMAGE" bash -c '
        trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /built /stage 2>/dev/null || true" EXIT
        set -e
        # These shims and the staged DRI driver are copied straight into an arm64 rootfs, so a
        # wrong-architecture container here would graft foreign binaries in. Fail loudly instead.
        case "$(uname -m)" in aarch64|arm64) ;; *)
            echo "ERROR: shim container is $(uname -m), expected aarch64." >&2; exit 1 ;;
        esac
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        # libdrm-dev: drmatomic includes drm.h/drm_mode.h.
        # libasound2-dev: midisurface links libasound directly (alsashim does
        # not — it declares what it needs and resolves via dlsym).
        apt-get install -y -qq gcc libc6-dev libdrm-dev libasound2-dev >/dev/null 2>&1
        (cd /shims && find . -type d) | (cd /built && xargs mkdir -p)

        gcc -shared -fPIC -O2 -Wall \
            -o /built/dtshim/dtshim_$SHIM_ARCH.so /shims/dtshim/dtshim.c -DSOC_RK3588 -ldl -lpthread
        gcc -shared -fPIC -O2 -I/usr/include/libdrm \
            -o /built/drmatomic/drmatomic_$SHIM_ARCH.so /shims/drmatomic/drmatomic.c -ldl
        gcc -O2 -Wall \
            -o /built/touchbridge/touchbridge_$SHIM_ARCH /shims/touchbridge/touchbridge.c
        gcc -shared -fPIC -O2 -Wall \
            -o /built/alsashim/alsashim_$SHIM_ARCH.so /shims/alsashim/alsashim.c -ldl
        gcc -shared -fPIC -O2 -Wall \
            -o /built/quitshim/quitshim_$SHIM_ARCH.so /shims/quitshim/quitshim.c -ldl -lpthread
        gcc -shared -fPIC -O2 -Wall \
            -o /built/teeshim/teeshim_$SHIM_ARCH.so /shims/teeshim/teeshim.c
        gcc -O2 -Wall \
            -o /built/midisurface/midisurface_$SHIM_ARCH /shims/midisurface/midisurface.c -lasound
        gcc -O2 -Wall \
            -o /built/healthcollector/healthcollector_$SHIM_ARCH /shims/healthcollector/healthcollector.c
    '

# MONTERO, the QML mod loader, only when asked for: see build_montero.sh.
MONTERO="${MONTERO:-0}"
MONTERO_MODS_LIST="${MONTERO_MODS_LIST-all}"
MONTERO_MODS_DIR="${MONTERO_MODS_DIR:-/root/montero/mods}"
MONTERO_MODS_ONLY="${MONTERO_MODS_ONLY:-0}"
HEALTH_PROBES="${HEALTH_PROBES:-not_requested}"
# The collector comes with the probe, which needs MONTERO.
COLLECTOR=0
if [ "$HEALTH_PROBES" = effective ] && [ "$MONTERO" = 1 ]; then COLLECTOR=1; fi
if [ "$MONTERO" = 1 ]; then
    # The Settings entry's fields come from the manifest's draft, so the mods
    # are built with them and hashed after.
    "$SCRIPT_DIR_SELF/build_montero.sh" --arch "$SHIM_ARCH" --stage "$STAGE_DIR" \
        --mods "$MONTERO_MODS_LIST" --display "$(build_info_display "$STAGE_DIR")"
fi
# The manifest, final once the mods are: what goes into the guest below.
build_info_finalize "$OUT_PATH" "$STAGE_DIR" "$MONTERO_MODS_DIR" "$COLLECTOR"
OVERLAY_DIR="${OVERLAY_DIR:-}"
[ -z "$OVERLAY_DIR" ] || [ -d "$OVERLAY_DIR" ] || {
    echo "ERROR: OVERLAY_DIR $OVERLAY_DIR is not a directory." >&2; exit 1; }

# The GL driver this guest actually loads, built to match what detect_mesa found.
# A mismatched version is not a degradation but a break: in the gallium layout
# libEGL resolves against a symbol version node named after the file. See
# build_virgl_mesa.sh for the two layouts, and install_virgl_mesa.sh for what each
# one does to the rootfs.
if [ "$MESA_LAYOUT" = none ]; then
    echo "--- no Mesa in this firmware, so there is no virgl driver to build ---"
else
    "$SCRIPT_DIR_SELF/build_virgl_mesa.sh" --arch "$SHIM_ARCH" \
        --mesa-version "$MESA_VERSION" --layout "$MESA_LAYOUT"
    case "$MESA_LAYOUT" in
        gallium) VIRGL_ARTIFACT="libgallium-$MESA_VERSION.so"
                 VIRGL_BUILT="$REPO_ROOT/build/libgallium-$MESA_VERSION-$SHIM_ARCH.so" ;;
        dri)     VIRGL_ARTIFACT="virtio_gpu_dri.so"
                 VIRGL_BUILT="$REPO_ROOT/build/virtio_gpu_dri-$MESA_VERSION-$SHIM_ARCH.so" ;;
    esac
    [ -s "$VIRGL_BUILT" ] || {
        echo "ERROR: no $(basename "$VIRGL_BUILT") in build/." >&2
        exit 1
    }
    # Staged under the name the guest will use, so the install step needs to know
    # only the layout and version, not where the file came from.
    cp -a "$VIRGL_BUILT" "$STAGE_DIR/$VIRGL_ARTIFACT"
fi

# Each shim is named for the architecture it was built for rather than for a
# device.
for artifact in alsashim/alsashim_$SHIM_ARCH.so \
                quitshim/quitshim_$SHIM_ARCH.so \
                drmatomic/drmatomic_$SHIM_ARCH.so \
                touchbridge/touchbridge_$SHIM_ARCH \
                midisurface/midisurface_$SHIM_ARCH \
                teeshim/teeshim_$SHIM_ARCH.so \
                healthcollector/healthcollector_$SHIM_ARCH \
                dtshim/dtshim_$SHIM_ARCH.so; do
    [ -s "$SHIM_OUT/$artifact" ] || {
        echo "ERROR: shim build produced no $artifact" >&2; exit 1; }
done

### 3-5. e2fsck/resize2fs + telemetry block + shims + engine.service, via a
### privileged container with real loop-device support #######################

INNER_SCRIPT="$(build_tmp build-arm64-rootfs-inner)"

cat > "$INNER_SCRIPT" <<'DOCKER_SCRIPT'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq e2fsprogs util-linux >/dev/null 2>&1
# NOTE: this container intentionally runs the *host* architecture, not arm64 —
# e2fsck/resize2fs on a multi-GB image is far slower under qemu-user emulation.
# So it must never be the source of anything that ends up inside the guest
# rootfs. The one such file, the replacement libgallium, is cross-built for arm64
# by build_virgl_mesa.sh and reaches this container through /stage instead.

IMG="/out/$OUT_NAME"

# The shims as root's, as they were when built. Their container hands the
# build's copy back to the invoking user, and the cp -a calls below would carry
# that owner into the guest.
cp -a /built-host /built
chown -R 0:0 /built

# The steps the rootfs builders share, so a change to one lands in all of them.
# Each file in rootfs_steps/ defines one function and explains what it is for. The
# calls below read as the sequence they are.
for _step in /steps/*.sh; do . "$_step"; done

resize_filesystem "$IMG"

echo "--- mounting via loop device ---"
# See mount_rootfs.sh: concurrent builds share the kernel's loop devices, and the
# device is set to free itself even if this container is killed.
trap 'unmount_rootfs /mnt/rootfs || true' EXIT
mount_rootfs "$IMG" /mnt/rootfs

# Guard against firmware from the wrong device family. Otherwise this build
# completes happily and the guest panics ~45s into boot with an opaque
# "request_module: modprobe binfmt-464c" as run-init fails to exec an /sbin/init of
# the wrong architecture. The dynamic loader's filename is architecture-specific,
# so its presence is an unambiguous check.
if [ ! -e /mnt/rootfs/lib/ld-linux-aarch64.so.1 ]; then
    echo "ERROR: this firmware's rootfs is not arm64 (no /lib/ld-linux-aarch64.so.1)." >&2
    echo "       This builds arm64/RK3588 Engine OS firmware only." >&2
    exit 1
fi
if [ ! -d /mnt/rootfs/usr/Engine ]; then
    echo "ERROR: no /usr/Engine in this rootfs, so it is not an Engine OS image." >&2
    exit 1
fi

block_telemetry /mnt/rootfs
blank_root_password /mnt/rootfs
hide_internal_disks /mnt/rootfs
# Before skip_firmware_update, so a launcher the overlay brings gets the flag
# too, and before telemetry blocking is applied again and checked below.
if [ -n "$OVERLAY" ]; then apply_overlay /mnt/rootfs /overlay; fi
skip_firmware_update /mnt/rootfs

install_virgl_mesa "$MESA_LAYOUT" "$MESA_VERSION" /mnt/rootfs /stage

echo "--- inserting shims into /root ---"
cp -a /built/dtshim/dtshim_$SHIM_ARCH.so /mnt/rootfs/root/dtshim.so
cp -a /built/drmatomic/drmatomic_$SHIM_ARCH.so /mnt/rootfs/root/drmatomic.so
cp -a /built/touchbridge/touchbridge_$SHIM_ARCH /mnt/rootfs/root/touchbridge
cp -a /built/alsashim/alsashim_$SHIM_ARCH.so /mnt/rootfs/root/alsashim.so
cp -a /built/quitshim/quitshim_$SHIM_ARCH.so /mnt/rootfs/root/quitshim.so
# Started as a service (below) rather than preloaded into engine.service: it
# is a MIDI device Engine binds, not a library Engine loads.
cp -a /built/midisurface/midisurface_$SHIM_ARCH /mnt/rootfs/root/midisurface
chmod 755 /mnt/rootfs/root/dtshim.so \
          /mnt/rootfs/root/drmatomic.so \
          /mnt/rootfs/root/touchbridge \
          /mnt/rootfs/root/alsashim.so \
          /mnt/rootfs/root/quitshim.so \
          /mnt/rootfs/root/midisurface

# PRODUCT_CODE selects which device this pretends to be.
write_fake_dt /mnt/rootfs "${PRODUCT_CODE:-RMZ2}"

# Only this build installs teeshim: it bypasses a TEE check that only Engine
# 5.1.0+ on RK3588 makes, and there is no armv7 counterpart.
cp -a /built/teeshim/teeshim_$SHIM_ARCH.so /mnt/rootfs/root/teeshim.so
chmod 755 /mnt/rootfs/root/teeshim.so

echo "--- installing controllermap (USB controller -> assignment mapping) ---"
mkdir -p /mnt/rootfs/root/controllermap/mappings
cp -a /shims/rk3588/controllermap/controllermap.sh /mnt/rootfs/root/controllermap/controllermap.sh
cp -a /shims/rk3588/controllermap/manifest /mnt/rootfs/root/controllermap/manifest
if [ -d /shims/rk3588/controllermap/mappings ]; then
    cp -a /shims/rk3588/controllermap/mappings/. /mnt/rootfs/root/controllermap/mappings/
fi
chmod 755 /mnt/rootfs/root/controllermap/controllermap.sh

echo "--- wiring touchbridge.service + engine.service drop-in ---"
# The same unit either builder installs, each from its own SoC directory: the
# binary is shared but the invocation is not -- RK3588 passes --head N and has a
# templated unit per display, RK3288 is single-head and passes a resolution.
cp -a /shims/rk3588/touchbridge/touchbridge.service /mnt/rootfs/etc/systemd/system/touchbridge.service
ln -sf ../touchbridge.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/touchbridge.service

# Per-head touch, for the multi-display product.
#
# One bridge per head: QEMU gives each head its own usb-tablet (GPU_MAX_OUTPUTS
# on the launcher), and each instance turns its own tablet into a touchscreen and
# publishes /dev/input/qengine-touchN for that output's touchDevice to resolve.
# Head 0 is the non-templated unit above; 1 and 2 are instantiated here.
#
# Enabled unconditionally because the head count is a runtime property the build
# cannot see. An instance whose head does not exist waits for its tablet, reports
# that this guest has fewer displays, and exits 0 — so on a single-screen guest
# they settle inactive instead of restart-looping.
cp -a /shims/rk3588/touchbridge/touchbridge@.service /mnt/rootfs/etc/systemd/system/touchbridge@.service
ln -sf ../touchbridge@.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/touchbridge@1.service
ln -sf ../touchbridge@.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/touchbridge@2.service

echo "--- pointing JP22's screen configuration at what the guest actually has ---"
# Only the output *names* and the touch devices are wrong for emulation; the
# three-display layout itself is real and now genuinely served (GPU_MAX_OUTPUTS=3).
#
#   name        stock eDP1/DSI2/DSI1 match no connector here, and Qt falls back to
#               defaults for an unmatched output — which is why touch went nowhere
#               and why the stock file could not bind anything. Qt names virtio-gpu
#               connectors Virtual1..VirtualN (its own naming, note: no dash, unlike
#               sysfs's card0-Virtual-1).
#   mode        QEMU applies xres/yres to scanout 0 only, leaving heads 1 and 2 at
#               an 800x600 default; asking for the mode explicitly squares them up.
#   touchDevice the stock platform-*.i2c-event paths do not exist. Engine resolves
#               each of these as a symlink and substitutes the target, so they must
#               be symlinks — which is what touchbridge publishes.
#
# rotation is left exactly as shipped: dtshim already serves all three of those
# devicetree paths.
JP22_SCREEN_CFG=/mnt/rootfs/usr/Engine/ScreenConfiguration/JP22/ScreenConfiguration.json
if [ -f "$JP22_SCREEN_CFG" ]; then
    [ -f "$JP22_SCREEN_CFG.stock" ] || cp -a "$JP22_SCREEN_CFG" "$JP22_SCREEN_CFG.stock"
    cat > "$JP22_SCREEN_CFG" <<'EOF'
{
    "hwcursor": false,
    "outputs": [
        {
            "name": "Virtual1",
            "mode": "1280x800",
            "touchDevice": "/dev/input/qengine-touch0",
            "rotation": "/sys/firmware/devicetree/base/edp-panel/rotation",
            "virtualIndex": 0
        },
        {
            "name": "Virtual2",
            "mode": "1280x800",
            "touchDevice": "/dev/input/qengine-touch1",
            "rotation": "/sys/firmware/devicetree/base/dsi@fde30000/panel@0/rotation",
            "primary": true,
            "virtualIndex": 1
        },
        {
            "name": "Virtual3",
            "mode": "1280x800",
            "touchDevice": "/dev/input/qengine-touch2",
            "rotation": "/sys/firmware/devicetree/base/dsi@fde20000/panel@0/rotation",
            "virtualIndex": 2
        }
    ]
}
EOF
else
    echo "    (this firmware ships no JP22 screen configuration — skipping)"
fi

# Control surface + mapping selection. Ordering matters and is declared in the
# units themselves: controllermap picks the assignment file, then the surface
# comes up, then Engine binds it. Both must precede engine.service because
# Engine reads assignments and enumerates MIDI only during its own startup.
cp -a /shims/midisurface/midisurface.service /mnt/rootfs/etc/systemd/system/midisurface.service
cp -a /shims/rk3588/controllermap/controllermap.service /mnt/rootfs/etc/systemd/system/controllermap.service
ln -sf ../midisurface.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/midisurface.service
ln -sf ../controllermap.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/controllermap.service

echo "--- disabling the tty1 getty (Application's display) ---"
# Engine renders fullscreen via eglfs/KMS on the same VT the console getty
# lives on, and the getty keeps reading the keyboard underneath it. Every
# keystroke therefore goes to *both* the app and a root login shell you cannot
# see.
#
# Removing the enablement symlink disables it; masking getty@tty1 and
# autovt@tty1 (autovt@ is an alias of getty@, which logind spawns on VT
# allocation) stops anything bringing it back.
#
# The *serial* getty is deliberately left alone — serial-getty@ttyAMA0 is a
# different template and remains the way in on -serial stdio.
rm -f /mnt/rootfs/etc/systemd/system/getty.target.wants/getty@tty1.service
ln -sf /dev/null /mnt/rootfs/etc/systemd/system/getty@tty1.service
ln -sf /dev/null /mnt/rootfs/etc/systemd/system/autovt@tty1.service

# QEngine's own drop-in, beside anything the firmware ships for the unit; see
# unit_dropin.sh. Engine must start after the control surface exists, or it
# will never bind it (its MIDI enumerator only scans during startup).
DROPIN="$(unit_dropin /mnt/rootfs engine.service)"
mkdir -p "$(dirname "$DROPIN")"
cat > "$DROPIN" <<'EOF'
[Unit]
After=touchbridge.service midisurface.service controllermap.service
Requires=touchbridge.service
Wants=midisurface.service

[Service]
Environment=QT_QPA_PLATFORM=eglfs
Environment=QT_QPA_EGLFS_KMS_ATOMIC=0
# Select virgl, and put EGL on a platform that can reach it. Having the driver in
# the library is not enough: left to choose, Mesa lands on the software path, which
# is what this guest did until now. The armv7 builder sets the same pair.
Environment=MESA_LOADER_DRIVER_OVERRIDE=virtio_gpu
Environment=EGL_PLATFORM=gbm
# The shims set_unit_preload puts on LD_PRELOAD below:
# quitshim: turns the SIGTERM that every stop, restart and poweroff sends Engine
# into Engine's own clean quit. Qt's eglfs handler would otherwise _exit(1) on
# the spot, leaving whatever Engine had open on the data disk mid-write. Also
# stands in for the firmware's splash service, which Engine aborts without on
# its way out. TimeoutStopSec=30 in the stock unit is the SIGKILL fallback.
# teeshim: answers the OP-TEE attestation Engine 5.1.0 runs before starting its
# GUI. QEMU has no TrustZone secure world, so the real call fails and Engine
# quits into /usr/bin/test-app-launcher instead of ever showing Engine. Harmless
# on 5.0.4, which makes no TEE calls at all. See the shim source for the full
# check and TEESHIM_DEBUG for per-call logging.
# alsashim: gets an emulated sound card past Engine's compiled-in card-name
# allowlist and routes its PCM opens through ALSA's format-converting plug
# layer. Card 0 is QEMU's emulated HDA controller; attach it playback-only
# (-device hda-output, not hda-duplex) or Engine picks the capture device as
# its default and never drives playback at all. See docs/engine/AUDIO_MIDI.md.
Environment=ALSASHIM_CARD=0
# It also deepens the PCM ring, which is what makes playback clean rather than
# merely present: Engine asks for 256 frames (5.8ms) at 44100Hz, shorter than
# the 10ms timer QEMU's audio subsystem services the emulated card on, so the
# card reads ring content Engine hasn't refilled. ALSASHIM_BUFFER_SCALE
# multiplies the ring depth only (the 128-frame period, i.e. Engine's callback
# rate, is untouched); the built-in default is 8 -> 2048 frames / 46ms. Raise
# it if playback still glitches, lower it to trade headroom back for latency,
# or set 1 to leave Engine's own buffering alone entirely.
#Environment=ALSASHIM_BUFFER_SCALE=8
EOF
# The card name each product's allowlist accepts is its own product code, so the
# card has to claim the code this rootfs spoofs. alsashim's own default is RMZ2,
# which a JP24 rootfs rejects: Engine skips the card and has no audio device.
# Outside the quoted heredoc above so PRODUCT_CODE expands. chroot-engine.sh
# does the same on the Pi.
echo "Environment=ALSASHIM_AS=$PRODUCT_CODE" >> "$DROPIN"

# The one preload Engine gets, composed once for this product: the shims, then
# anything the firmware's own unit preloads, then MONTERO when the build has it.
PRELOAD="/root/dtshim.so /root/drmatomic.so /root/alsashim.so /root/teeshim.so /root/quitshim.so"
if [ "$MONTERO" = 1 ]; then
    install_montero /mnt/rootfs "$SHIM_ARCH" /stage "$MONTERO_MODS_DIR"
    PRELOAD="$PRELOAD /root/montero.so"
    # A ci build's mods, and no others: not /root/montero/mods or /data/mods.
    if [ "$MONTERO_MODS_ONLY" = 1 ]; then
        echo "Environment=MONTERO_MODS=$MONTERO_MODS_DIR" >> "$DROPIN"
    fi
fi
# shellcheck disable=SC2086 # one library a word
set_unit_preload /mnt/rootfs engine.service $PRELOAD

# The collector for qengine-health, started before Engine so its first
# datagrams are heard. Only with the probe: ci-minimal's check refuses it.
if [ "$COLLECTOR" = 1 ]; then
    echo "--- installing the health collector ---"
    cp -a /built/healthcollector/healthcollector_$SHIM_ARCH /mnt/rootfs/root/healthcollector
    chmod 755 /mnt/rootfs/root/healthcollector
    cp /shims/healthcollector/qengine-health.service /mnt/rootfs/etc/systemd/system/qengine-health.service
    ln -sf ../qengine-health.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/qengine-health.service
fi
write_build_info /mnt/rootfs /qengine-build/build-info.json

# Last, after everything an overlay or a profile put in.
block_telemetry /mnt/rootfs
verify_telemetry_blocked /mnt/rootfs
refuse_global_preload /mnt/rootfs
if [ "$REQUIRE_UNINSTRUMENTED" = 1 ]; then check_uninstrumented /mnt/rootfs; fi

unmount_rootfs /mnt/rootfs
trap - EXIT

verify_rootfs "$IMG"
DOCKER_SCRIPT

echo "--- running e2fsck/resize2fs/shim-install in a privileged container ---"
ROOTFS_IMAGE="$(build_image "$HOST_PLATFORM" debian:bookworm-slim)"
build_phase rootfs-privileged
# shellcheck disable=SC2016
build_docker_run rootfs --rm --privileged \
    ${HOST_PLATFORM:+--platform "$HOST_PLATFORM"} \
    -e OUT_NAME="$OUT_NAME" \
    -e SHIM_ARCH="$SHIM_ARCH" \
    -e PRODUCT_CODE="${PRODUCT_CODE:-RMZ2}" \
    -e MONTERO="$MONTERO" \
    -e MONTERO_MODS_DIR="$MONTERO_MODS_DIR" \
    -e MONTERO_MODS_ONLY="$MONTERO_MODS_ONLY" \
    -e OVERLAY="${OVERLAY_DIR:+1}" \
    -e REQUIRE_UNINSTRUMENTED="${REQUIRE_UNINSTRUMENTED:-0}" \
    -e PRELOAD_OWNER="${PRELOAD_OWNER:-qengine}" \
    -e COLLECTOR="$COLLECTOR" \
    -e MESA_LAYOUT="$MESA_LAYOUT" \
    -e MESA_VERSION="$MESA_VERSION" \
    ${OVERLAY_DIR:+-v "$OVERLAY_DIR:/overlay:ro"} \
    -v "$OUT_DIR:/out" \
    -v "$SHIMS_DIR:/shims:ro" \
    -v "$SHIM_OUT:/built-host:ro" \
    -v "$SCRIPT_DIR_SELF/rootfs_steps:/steps:ro" \
    -v "$STAGE_DIR:/stage:ro" \
    -v "$INNER_SCRIPT:/inner.sh:ro" \
    -v "$QENGINE_BUILD_DIR:/qengine-build" \
    "$ROOTFS_IMAGE" bash /inner.sh

if [ ! -s "$OUT_PATH" ]; then
    echo "FAILED: expected output file is missing from $OUT_PATH." >&2
    exit 1
fi

echo ""
echo "Built: $OUT_PATH"
echo ""
file "$OUT_PATH"
echo ""
echo "Still needed to boot: kernel+initrd (get_kernel.sh --arch arm64) and a"
echo "/data+/factory disk (make_disk.sh --family engine) — see docs/BUILDING.md, Disks."