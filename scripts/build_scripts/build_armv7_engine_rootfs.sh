#!/bin/bash
# Automates extraction and modification of a stock *armv7 / RK3288* Engine OS rootfs
# for QEngine.
#
# Steps:
#   1. Extract the rootfs partition out of the firmware image (extract_rootfs.sh).
#   2. Grow the image and its filesystem to a runtime-usable size.
#   3. Block telemetry (docs/BLOCKING_TELEMETRY.md).
#   4. Build the dtshim/drmatomic/touchbridge/alsashim/quitshim shims for armhf.
#      Only dtshim is RK3288-specific; the rest compile from the shared sources
#      unmodified.
#   5. Copy those shims + fake-dt files into /root.
#   6. Wire touchbridge.service, midisurface.service (virtual control
#      surface) and QEngine's engine.service drop-in so
#      engine.service actually loads the shims and starts eglfs.
#   7. Blank the root password for passwordless serial-console login, and
#      disable the tty1 getty so stray keystrokes can't reach a hidden root
#      shell behind the fullscreen display.
#
# Nothing is staged into /usr/lib — this rootfs already ships everything the
# graphics stack needs, and step 6's environment is what points Qt and Mesa at it.
# See the note above the shim install for the two things that were staged while
# that was still being worked out, and why neither is needed.
#
# Not carried over from the arm64 build: controllermap, which exists to swap a
# real USB controller's assignment files in and hardcodes RMZ2's directory.
#
# Usage: build_armv7_engine_rootfs.sh [--firmware <path>] [--out <path>]
#                               [--size <bytes>] [--force]
#   --firmware  Firmware .img to extract from.
#   --out       Output rootfs image path. Default: build/rootfs_out.img
#   --size      Final image size in bytes. Default: 4294967296 (4GiB)
#   --force     Overwrite --out if it already exists.
#
# Environment:
#   PRODUCT_CODE  which of this image's device identities to spoof. Default JP07,
#                 or HG06 for a HeadRush image.
#   AUDIO_CARD_NAME  the sound card name alsashim presents, in place of the one
#                 detect_audio_card.sh works out.
#   MONTERO       1 to build MONTERO, the QML mod loader, with every mod under
#                 shims/montero/mods, install them in /root, and preload MONTERO
#                 into Engine. Off by default: it is the one shim that needs Qt to
#                 build, which costs this build its own container. Refused unless
#                 the rootfs has Qt 6 and says its Engine release (detect_guest.sh).
#   MONTERO_MODS_LIST, MONTERO_MODS_DIR, MONTERO_MODS_ONLY, OVERLAY_DIR,
#   REQUIRE_UNINSTRUMENTED, HEALTH_PROBES, PRELOAD_OWNER  as for build_arm64_rootfs.sh.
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
SHIM_ARCH="armhf"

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
# than assumed from the architecture: armv7 had no Mesa at all before 5.0.0, where
# GL came from a proprietary Mali blob, and 5.0.x ships 24.0.7 in the DRI layout
# while the same firmware version on arm64 ships 24.3.4 in the gallium one. See
# detect_mesa.sh.
# shellcheck source=detect_mesa.sh
. "$SCRIPT_DIR_SELF/detect_mesa.sh"
# The build's manifest; see build_info.sh.
# shellcheck source=build_info.sh
. "$SCRIPT_DIR_SELF/build_info.sh"
# Which ALSA card name this product's real hardware registers, which is the name
# alsashim has to spoof the emulated card as. Read off the rootfs for the same
# reason Mesa is: on RK3288 it is the ASoC card name of whichever devicetree
# compatible a driver in this image actually claims, and that is not always the
# product code -- JP08 comes up as "JP07". See detect_audio_card.sh.
# shellcheck source=detect_audio_card.sh
. "$SCRIPT_DIR_SELF/detect_audio_card.sh"
# What the firmware's Qt and Engine release allow. new_instance.sh has checked
# already; this is for the builder run by hand. armv7 Engine shipped Qt 5.15.2
# up to 4.3.4, which this builder takes on its modern path too.
# shellcheck source=detect_guest.sh
. "$SCRIPT_DIR_SELF/detect_guest.sh"

# The manifest's draft, begun before the firmware is read; see build_info.sh.
build_info_ensure_draft
extract_rootfs "$FIRMWARE_IMG" "$OUT_PATH"
if [ "${MONTERO:-0}" = 1 ]; then
    detect_guest "$OUT_PATH"
    [ "$MONTERO_CAPABLE" = 1 ] || {
        echo "ERROR: MONTERO cannot go into this rootfs: $MONTERO_UNAVAILABLE." >&2; exit 1; }
fi

# Early SC5000 and Prime 4 applications use their product codes as filenames.
# Keep it in this builder, but select its guest-ABI/VNC stack before building
# any of the modern preloads or trying the Qt 5.15 Mali replacement.
DEBUGFS="$(command -v debugfs || echo /opt/homebrew/opt/e2fsprogs/sbin/debugfs)"
LEGACY_ENGINE=0
# 1.x names the application, or from 1.6.0 a symlink to /usr/Engine/Engine,
# after the product: JP07 on SC5000, JC11 on Prime 4, NH08 on Mixstream Pro
# 2.0.1. The name alone does not decide it, as Prime GO 2.4.0 to 4.0.0 still
# ship a JP11 entry; glibc does. The EGLFS/Mesa path below builds its shims
# and Mesa on bookworm, which binds dlsym and pthread_* to their GLIBC_2.34
# versions, so it needs a guest with 2.34 or later (Prime GO 2.4.0 onward).
# Anything older is built against its own libc here instead. That takes in
# Mixstream Pro 2.3.x and SC LIVE 2 2.3.3, which pair Qt 5.15.2 with glibc
# 2.32. glibc 2.34 also stopped shipping libc-2.NN.so, so the versioned file
# alone marks an older libc. /usr/lib lists long enough that grep -q, quitting
# at the first match, gets tr killed by SIGPIPE and pipefail fails the test.
# Only /usr/Engine is required beside it, not a product-named entry: SC LIVE 2
# 2.3.3 ships just /usr/Engine/Engine, and on the EGLFS path the loader refuses
# every shim and Engine never starts.
if "$DEBUGFS" -R 'stat /usr/JP07/JP07' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:' || {
        "$DEBUGFS" -R 'stat /usr/Engine' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:' &&
        "$DEBUGFS" -R 'ls /usr/lib' "$OUT_PATH" 2>/dev/null |
            tr -s ' ' '\n' | grep -E '^libc-2\.([0-9]|[12][0-9]|3[0-3])\.so$' >/dev/null; }; then
    LEGACY_ENGINE=1
fi
# Legacy Engine runs from QEngine's own unit and launcher, and HeadRush has no Engine:
# there is no firmware launcher to leave the preload to.
if [ "${PRELOAD_OWNER:-qengine}" = launcher ] &&
   { [ "$LEGACY_ENGINE" = 1 ] || ! "$DEBUGFS" -R 'stat /usr/Engine/Engine' "$OUT_PATH" 2>/dev/null | grep 'Inode:' >/dev/null; }; then
    echo "ERROR: --preload-owner launcher needs a firmware whose own launcher starts Engine; this is Legacy Engine or not Engine." >&2
    exit 1
fi
# Evil 2.7 (Pedalboard, Gigboard, MX5) and Looperboard 2.0.5 are Buildroot 2021
# with glibc 2.32. As for
# MPC 2.x in build_mpc_rootfs.sh, shims built on bookworm bind dlsym and pthread_*
# to GLIBC_2.34 and the guest's loader refuses them, and so does the Mesa that
# build_mali_mesa.sh builds there. So what runs in the guest is built on bullseye,
# glibc 2.31, Mesa included.
HR_OLD_LIBC=0
if { "$DEBUGFS" -R 'stat /usr/Evil/Evil' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:' ||
     "$DEBUGFS" -R 'stat /usr/Looper/Looper' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:'; } &&
   "$DEBUGFS" -R 'ls /usr/lib' "$OUT_PATH" 2>/dev/null |
        tr -s ' ' '\n' | grep -E '^libc-2\.([0-9]|[12][0-9]|3[0-3])\.so$' >/dev/null; then
    HR_OLD_LIBC=1
    echo "--- guest glibc predates 2.34: linking shims and Mesa for it ---"
fi
if [ "$LEGACY_ENGINE" = 1 ]; then
    MESA_LAYOUT=none
    MESA_VERSION=""
    echo "--- legacy Engine runtime: software VNC, vendor GL retained ---"
else
    detect_mesa "$OUT_PATH"
fi
# Set even where it goes unused, because docker run below passes it under set -u.
# A name from the environment (new_instance.sh --audio-card-name) wins over
# detection, which detect_audio_card reports.
AUDIO_CARD_NAME="${AUDIO_CARD_NAME:-}"
if [ "$LEGACY_ENGINE" != 1 ]; then
    detect_audio_card "$OUT_PATH" "${PRODUCT_CODE:-JP07}" "$FIRMWARE_IMG"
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
STAGE_DIR="$(build_tmp -d build-armv7-engine-rootfs-stage)"

if [ "$LEGACY_ENGINE" = 1 ]; then
    [ "${MONTERO:-0}" != 1 ] || {
        echo "ERROR: MONTERO requires Qt 6; this JP07 firmware uses Qt 5." >&2; exit 1; }
    echo "--- building legacy shims against the guest runtime ---"
    "$SCRIPT_DIR_SELF/build_legacy_engine_shims.sh" "$OUT_PATH" "$STAGE_DIR"
    MONTERO=0
else
echo "--- building shims from source ---"
# `docker run --platform` does not re-pull: if the tag is already cached for a
# different architecture Docker reuses that image, so the platform actually used
# depends on pull order. build_image pulls for the platform and pins the result.
SHIM_IMAGE="$(build_image linux/arm/v7 debian:bookworm)"
# shellcheck disable=SC2016
build_docker_run shims --rm --platform linux/arm/v7 \
    -e SHIM_ARCH="$SHIM_ARCH" \
    -v "$SHIMS_DIR:/shims:ro" \
    -v "$SHIM_OUT:/built" \
    -v "$STAGE_DIR:/stage" \
    "$SHIM_IMAGE" bash -c '
        trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /built /stage 2>/dev/null || true" EXIT
        set -e
        # These shims are copied straight into an armv7 rootfs, so a
        # wrong-architecture container here would graft foreign binaries in. Fail loudly instead.
        case "$(uname -m)" in armv7l|armv8l|armhf) ;; *)
            echo "ERROR: shim container is $(uname -m), expected armv7l." >&2; exit 1 ;;
        esac
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        # libdrm-dev: drmatomic includes drm.h/drm_mode.h. No libgl1-mesa-dri:
        # unlike the RMZ2 rootfs this one already ships a complete Mesa, so
        # nothing foreign needs staging in. See the privileged container below.
        apt-get install -y -qq gcc libc6-dev libdrm-dev libasound2-dev libegl-dev libgles-dev >/dev/null 2>&1
        (cd /shims && find . -type d) | (cd /built && xargs mkdir -p)

        gcc -shared -fPIC -O2 -Wall \
            -o /built/dtshim/dtshim_$SHIM_ARCH.so /shims/dtshim/dtshim.c -DSOC_RK3288 -ldl -lpthread
        gcc -shared -fPIC -O2 -I/usr/include/libdrm \
            -o /built/drmatomic/drmatomic_$SHIM_ARCH.so /shims/drmatomic/drmatomic.c -ldl
        gcc -O2 -Wall \
            -o /built/touchbridge/touchbridge_$SHIM_ARCH /shims/touchbridge/touchbridge.c
        gcc -shared -fPIC -O2 -Wall \
            -o /built/alsashim/alsashim_$SHIM_ARCH.so /shims/alsashim/alsashim.c -ldl
        gcc -shared -fPIC -O2 -Wall \
            -o /built/quitshim/quitshim_$SHIM_ARCH.so /shims/quitshim/quitshim.c -ldl -lpthread
        gcc -O2 -Wall \
            -o /built/midisurface/midisurface_$SHIM_ARCH /shims/midisurface/midisurface.c -lasound
        gcc -O2 -Wall \
            -o /built/pcmhold/pcmhold_$SHIM_ARCH /shims/pcmhold/pcmhold.c -lasound
        gcc -shared -fPIC -O2 -Wall \
            -o /built/rk3288/maliwindow/maliwindow_$SHIM_ARCH.so \
            /shims/rk3288/maliwindow/maliwindow.c -ldl -lEGL -lGLESv2
        # -lpthread for its upstream relay thread. Only this builder compiles it:
        # it proxies the Engine Qt VNC server, and Qt dropped the VNC platform
        # plugin, so there is nothing for it to proxy on arm64 or on armv7 Engine
        # from 5.0.4 on. See docs/engine/DISPLAY.md.
        gcc -O2 -Wall \
            -o /built/rk3288/vnctouchbridge/vnctouchbridge_$SHIM_ARCH \
               /shims/rk3288/vnctouchbridge/vnctouchbridge.c -lpthread
        gcc -O2 -Wall \
            -o /built/healthcollector/healthcollector_$SHIM_ARCH /shims/healthcollector/healthcollector.c
    '

# MONTERO, the QML mod loader, only when asked for: see build_montero.sh. The
# Settings entry's fields come from the manifest's draft, so the mods are
# built with them and hashed after.
MONTERO="${MONTERO:-0}"
if [ "$MONTERO" = 1 ]; then
    "$SCRIPT_DIR_SELF/build_montero.sh" --arch "$SHIM_ARCH" --stage "$STAGE_DIR" \
        --mods "${MONTERO_MODS_LIST-all}" --display "$(build_info_display "$STAGE_DIR")"
fi

# The virgl driver, built to match what detect_mesa found and cached in build/ the
# way get_kernel.sh caches a kernel. Not taken from Debian's libgl1-mesa-dri: that
# package's driver is one megadriver holding every gallium driver, so it needs
# libLLVM and the AMD/nouveau libdrms, none of which this rootfs has -- and Mesa
# responds to the failed dlopen by falling back to swrast in total silence. Nor at a
# version of our choosing: a driver from another release is an ABI gamble against
# the loader the guest ships. See build_virgl_mesa.sh, and install_virgl_mesa.sh for
# what each layout does to the rootfs.
if [ "$MESA_LAYOUT" = none ]; then
    echo "--- no Mesa in this firmware, so there is no virgl driver to build ---"
elif [ "$MESA_LAYOUT" = mali ]; then
    # 4.3.4 and earlier: a whole Mesa in place of the Mali blob, and the Qt eglfs
    # integration that can drive it, since this Qt was built with only the blob's.
    # See build_mali_mesa.sh and build_qt5_eglfs_kms.sh.
    if [ "$HR_OLD_LIBC" = 1 ]; then
        "$SCRIPT_DIR_SELF/build_mali_mesa.sh" --base bullseye
        cp -a "$REPO_ROOT/build/mesa-$MESA_VERSION-armhf-mali+bullseye" "$STAGE_DIR/mesa-mali"
    else
        "$SCRIPT_DIR_SELF/build_mali_mesa.sh"
        cp -a "$REPO_ROOT/build/mesa-$MESA_VERSION-armhf-mali" "$STAGE_DIR/mesa-mali"
    fi
    # Looper X 1.0.2 and Evil 2.7 (Pedalboard, Gigboard, MX5) link Qt statically,
    # including eglfs_mali and eglfs_emu, and ship no /usr/qt. A dynamic Qt plugin
    # cannot replace a built-in integration, so they get Mesa alone and maliwindow.
    if ! "$DEBUGFS" -R 'stat /usr/qt/lib/libQt5Core.so.5.15.2' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:' &&
       { "$DEBUGFS" -R 'stat /usr/Looper/Looper' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:' ||
         "$DEBUGFS" -R 'stat /usr/Evil/Evil' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:'; }; then
        touch "$STAGE_DIR/mesa-only"
    else
    # The plugin is checked against this rootfs's own Qt, read out of the image
    # the way detect_mesa.sh reads it.
    DEBUGFS=""
    for c in debugfs /sbin/debugfs /usr/sbin/debugfs /opt/homebrew/opt/e2fsprogs/sbin/debugfs; do
        if command -v "$c" >/dev/null 2>&1; then DEBUGFS="$c"; break; fi
    done
    mkdir "$STAGE_DIR/vendor-qt"
    for so in libQt5Core libQt5Gui libQt5EglFSDeviceIntegration; do
        "$DEBUGFS" -R "dump /usr/qt/lib/$so.so.5.15.2 $STAGE_DIR/vendor-qt/$so.so.5.15.2" \
            "$OUT_PATH" >/dev/null 2>&1
        [ -s "$STAGE_DIR/vendor-qt/$so.so.5.15.2" ] || {
            echo "ERROR: no /usr/qt/lib/$so.so.5.15.2 in this rootfs; only Qt 5.15.2" >&2
            echo "       has an eglfs_kms build here." >&2; exit 1; }
    done
    # Engine's Qt has qreal as double, HeadRush's as float; QWindow::setOpacity's
    # mangled name says which.
    READELF="$(command -v readelf || echo /opt/homebrew/opt/binutils/bin/readelf)"
    QREAL=double
    if "$READELF" --dyn-syms -W "$STAGE_DIR/vendor-qt/libQt5Gui.so.5.15.2" |
            grep '_ZN7QWindow10setOpacityEf' >/dev/null; then
        QREAL=float
    fi
    "$SCRIPT_DIR_SELF/build_qt5_eglfs_kms.sh" --qreal "$QREAL" --check-against "$STAGE_DIR/vendor-qt"
    rm -rf "$STAGE_DIR/vendor-qt"
    QT_KMS="$REPO_ROOT/build/qt5-eglfs-kms-5.15.2-armhf"
    [ "$QREAL" = double ] || QT_KMS="$QT_KMS-qreal-$QREAL"
    cp -a "$QT_KMS" "$STAGE_DIR/qt5-eglfs-kms"

    # HeadRush only: qmlrotate, which links Qt and so needs Debian's Qt5 headers,
    # an install every Engine build would otherwise pay for. It uses no API that
    # passes a qreal, so Debian's qreal-double headers suit HeadRush's float Qt.
    if "$DEBUGFS" -R 'stat /usr/Evil/Evil' "$OUT_PATH" 2>/dev/null | grep -q 'Inode:'; then
        echo "--- building qmlrotate ---"
        # shellcheck disable=SC2016
        build_docker_run qmlrotate --rm --platform linux/arm/v7 \
            -v "$SHIMS_DIR:/shims:ro" -v "$STAGE_DIR:/stage" \
            "$SHIM_IMAGE" bash -c '
                trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /stage 2>/dev/null || true" EXIT
                set -e
                export DEBIAN_FRONTEND=noninteractive
                apt-get update -qq
                apt-get install -y -qq --no-install-recommends g++ pkg-config qtbase5-dev >/dev/null 2>&1
                g++ -shared -fPIC -O2 -Wall -std=c++17 -o /stage/qmlrotate.so \
                    /shims/qmlrotate/qmlrotate.cpp $(pkg-config --cflags --libs Qt5Gui)'
        [ -s "$STAGE_DIR/qmlrotate.so" ] || {
            echo "ERROR: qmlrotate did not build." >&2; exit 1; }
    fi
    fi # dynamically linked Qt

    # Evil 2.7 and Looperboard: rebuild what runs in the guest on bullseye, whose
    # glibc 2.31 is older than the guest's 2.32, over the bookworm builds above.
    # maliwindow links the bullseye Mesa just staged, midisurface stands in for
    # Evil's panel (see the evil.service section), and pcmhold holds Looper's
    # loopback.
    if [ "$HR_OLD_LIBC" = 1 ]; then
        BULLSEYE_IMAGE="$(build_image linux/arm/v7 debian:bullseye)"
        # shellcheck disable=SC2016
        build_docker_run shims-bullseye --rm --platform linux/arm/v7 -e SHIM_ARCH="$SHIM_ARCH" \
            -v "$SHIMS_DIR:/shims:ro" -v "$SHIM_OUT:/built" -v "$STAGE_DIR:/stage" \
            "$BULLSEYE_IMAGE" bash -c '
                trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /built /stage 2>/dev/null || true" EXIT
                set -e
                export DEBIAN_FRONTEND=noninteractive
                # See build_mali_mesa.sh: bullseye-security now lives on the archive.
                sed -i "s|deb.debian.org/debian-security|archive.debian.org/debian-security|" /etc/apt/sources.list
                apt-get update -qq
                apt-get install -y -qq gcc libc6-dev libasound2-dev libegl-dev libgles-dev >/dev/null 2>&1
                M=/stage/mesa-mali
                gcc -shared -fPIC -O2 -Wall -DSOC_RK3288 \
                    -o /built/dtshim/dtshim_$SHIM_ARCH.so /shims/dtshim/dtshim.c -ldl -lpthread
                gcc -shared -fPIC -O2 -Wall -Wl,-rpath-link,$M \
                    -o /built/rk3288/maliwindow/maliwindow_$SHIM_ARCH.so \
                    /shims/rk3288/maliwindow/maliwindow.c -ldl $M/libEGL.so.1 $M/libGLESv2.so.2
                gcc -O2 -Wall \
                    -o /built/touchbridge/touchbridge_$SHIM_ARCH /shims/touchbridge/touchbridge.c
                gcc -O2 -Wall \
                    -o /built/midisurface/midisurface_$SHIM_ARCH /shims/midisurface/midisurface.c -lasound
                gcc -O2 -Wall \
                    -o /built/pcmhold/pcmhold_$SHIM_ARCH /shims/pcmhold/pcmhold.c -lasound'
    fi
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
    cp -a "$VIRGL_BUILT" "$STAGE_DIR/$VIRGL_ARTIFACT"
fi

# Each shim is named for the architecture it was built for rather than for a
# device.
for artifact in alsashim/alsashim_$SHIM_ARCH.so \
                quitshim/quitshim_$SHIM_ARCH.so \
                drmatomic/drmatomic_$SHIM_ARCH.so \
                touchbridge/touchbridge_$SHIM_ARCH \
                rk3288/vnctouchbridge/vnctouchbridge_$SHIM_ARCH \
                midisurface/midisurface_$SHIM_ARCH \
                pcmhold/pcmhold_$SHIM_ARCH \
                rk3288/maliwindow/maliwindow_$SHIM_ARCH.so \
                healthcollector/healthcollector_$SHIM_ARCH \
                dtshim/dtshim_$SHIM_ARCH.so; do
    [ -s "$SHIM_OUT/$artifact" ] || {
        echo "ERROR: shim build produced no $artifact" >&2; exit 1; }
done

fi # modern shim and graphics stack

MONTERO="${MONTERO:-0}"
MONTERO_MODS_DIR="${MONTERO_MODS_DIR:-/root/montero/mods}"
MONTERO_MODS_ONLY="${MONTERO_MODS_ONLY:-0}"
# The collector comes with the health probe, which needs MONTERO, so only the
# modern stack above ever builds one.
COLLECTOR=0
if [ "${HEALTH_PROBES:-}" = effective ] && [ "$MONTERO" = 1 ]; then COLLECTOR=1; fi
# The manifest, final once the mods are: what goes into the guest below.
build_info_finalize "$OUT_PATH" "$STAGE_DIR" "$MONTERO_MODS_DIR" "$COLLECTOR"
OVERLAY_DIR="${OVERLAY_DIR:-}"
[ -z "$OVERLAY_DIR" ] || [ -d "$OVERLAY_DIR" ] || {
    echo "ERROR: OVERLAY_DIR $OVERLAY_DIR is not a directory." >&2; exit 1; }

### 3-5. e2fsck/resize2fs + telemetry block + shims + engine.service, via a
### privileged container with real loop-device support #######################

# BSD mktemp needs the Xs at the end; a suffix makes concurrent macOS builds
# compete for a literal filename instead of getting independent scripts.
INNER_SCRIPT="$(build_tmp build-armv7-engine-rootfs-inner)"

cat > "$INNER_SCRIPT" <<'DOCKER_SCRIPT'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq e2fsprogs util-linux >/dev/null 2>&1
# NOTE: this container intentionally runs the *host* architecture, not armhf —
# e2fsck/resize2fs on a multi-GB image is far slower under qemu-user emulation.
# So it must never be the source of anything that ends up inside the guest
# rootfs. Nothing here is: the shims come from the armhf container above, and the
# DRI driver is a copy of one the rootfs already ships.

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
if [ ! -e /mnt/rootfs/lib/ld-linux-armhf.so.3 ]; then
    echo "ERROR: this firmware's rootfs is not 32-bit ARM (no /lib/ld-linux-armhf.so.3)." >&2
    echo "       This builds armv7/RK3288 Engine OS firmware only." >&2
    exit 1
fi
# Engine, or HeadRush's Evil, which shares Engine 4.3.4's platform: the same
# Buildroot base, Mali blob, Qt 5.15.2, data disk and overlays. Told apart by the
# rootfs, as build_mpc_rootfs.sh tells MPC from the drum module.
if [ -d /mnt/rootfs/usr/Engine ]; then
    APP_UNIT=engine.service; DEFAULT_CODE=JP07
    if [ "$LEGACY_ENGINE" = 1 ]; then
        DEFAULT_CODE="$(find /mnt/rootfs/usr/Engine -maxdepth 1 -name '[A-Z][A-Z][0-9][0-9]' \
            -printf '%f\n' | sort | sed -n 1p)"
        DEFAULT_CODE="${DEFAULT_CODE:-JP07}"
    fi
elif [ -x /mnt/rootfs/usr/JP07/JP07 ]; then
    APP_UNIT=jp07.service; DEFAULT_CODE=JP07
elif [ -x /mnt/rootfs/usr/Evil/Evil ] || [ -x /mnt/rootfs/usr/Looper/Looper ]; then
    # Evil and Looper are built per product and never read the code (Prime's
    # Evil, run as HG12, still reports HG06), so default to the one the image's
    # own devicetree names: HG08 for Looper X, HG03 for Looperboard.
    if [ -x /mnt/rootfs/usr/Evil/Evil ]; then
        APP_UNIT=evil.service; DEFAULT_CODE=HG06
    else
        APP_UNIT=looper.service; DEFAULT_CODE=HG08
    fi
    _dt_code="$(find /mnt/rootfs/boot -maxdepth 1 -name 'rk3288-az0?-*.dtb' -printf '%f\n' |
        sed -n 's/^rk3288-az0.-\([a-z]\{2\}[0-9]\{2\}\)\.dtb$/\1/p' | sed -n 1p | tr a-z A-Z)"
    DEFAULT_CODE="${_dt_code:-$DEFAULT_CODE}"
else
    echo "ERROR: no Engine, Evil or Looper application in this rootfs." >&2
    exit 1
fi
PRODUCT_CODE="${PRODUCT_CODE:-$DEFAULT_CODE}"
echo "--- app unit $APP_UNIT, product code $PRODUCT_CODE ---"

block_telemetry /mnt/rootfs
blank_root_password /mnt/rootfs
hide_internal_disks /mnt/rootfs
# Before skip_firmware_update and the Legacy unit, so a launcher the overlay
# brings gets the flag too, and before telemetry blocking is applied again and
# checked below.
if [ -n "$OVERLAY" ]; then apply_overlay /mnt/rootfs /overlay; fi
if [ "$LEGACY_ENGINE" = 1 ]; then
    # -skipFirmwareUpdate does not exist in 1.x. Do not inject it into the old
    # launchers or install contemporary ALSA/MIDI/EGLFS preloads into this libc.
    # Signed legacy firmware, SC LIVE 2 2.3.3, runs the eFuse check too.
    write_fake_dt /mnt/rootfs "$PRODUCT_CODE" "" rk3288
    install_legacy_engine /mnt/rootfs /stage
    # Its preload is in QEngine's own unit file; nothing may change it after.
    # Strict whatever --preload-owner says: Legacy's launcher is QEngine's.
    PRELOAD_OWNER=qengine guard_unit_env /mnt/rootfs "$APP_UNIT"
else
# Engine's control-surface firmware check; Evil has no such flag to pass.
if [ "$APP_UNIT" = engine.service ]; then skip_firmware_update /mnt/rootfs; fi

install_virgl_mesa "$MESA_LAYOUT" "$MESA_VERSION" /mnt/rootfs /stage

#
# Nor is anything staged at Engine's hardcoded Mali eglfs-integration path,
# /usr/lib/qt6/plugins/egldeviceintegrations/libqeglfs-mali-integration.so, which
# Engine access()es and which is wrong even on real hardware (the real plugins live
# in /usr/lib/plugins/egldeviceintegrations, no qt6 segment). Satisfying it was
# tried, and Engine renders with the path absent: the failure it was suspected of
# causing was really Qt picking no device integration at all, which
# QT_QPA_EGLFS_INTEGRATION now settles.

echo "--- inserting shims into /root ---"
cp -a /built/dtshim/dtshim_$SHIM_ARCH.so /mnt/rootfs/root/dtshim.so
cp -a /built/drmatomic/drmatomic_$SHIM_ARCH.so /mnt/rootfs/root/drmatomic.so
cp -a /built/touchbridge/touchbridge_$SHIM_ARCH /mnt/rootfs/root/touchbridge
cp -a /built/alsashim/alsashim_$SHIM_ARCH.so /mnt/rootfs/root/alsashim.so
cp -a /built/quitshim/quitshim_$SHIM_ARCH.so /mnt/rootfs/root/quitshim.so
# A service rather than a preload: it is a MIDI device Engine binds, not a
# library Engine loads. It reads /root/fake-dt/inmusic,product-code itself to
# decide which device to answer Engine's inquiry as, so one binary and one unit
# serve every product this image can be built as.
cp -a /built/midisurface/midisurface_$SHIM_ARCH /mnt/rootfs/root/midisurface
# Not wired to a unit: it is started by hand from the prime4/primego launcher
# scripts in scripts/vm, which invoke /root/vnctouchbridge by that name. Installed
# unconditionally because it is 14KB and those scripts cannot work without it --
# until now they expected a copy nothing in the build produced.
cp -a /built/rk3288/vnctouchbridge/vnctouchbridge_$SHIM_ARCH /mnt/rootfs/root/vnctouchbridge
chmod 755 /mnt/rootfs/root/dtshim.so \
          /mnt/rootfs/root/drmatomic.so \
          /mnt/rootfs/root/touchbridge \
          /mnt/rootfs/root/alsashim.so \
          /mnt/rootfs/root/quitshim.so \
          /mnt/rootfs/root/midisurface \
          /mnt/rootfs/root/vnctouchbridge

# The devicetree properties dtshim.c remaps. These are the real RK3288 paths;
# only the values are ours. Every one of them must exist, because the shim remaps
# unconditionally and a missing target turns a working read into ENOENT.
#
# PRODUCT_CODE selects which device this pretends to be.
write_fake_dt /mnt/rootfs "$PRODUCT_CODE" "" rk3288

echo "--- wiring touchbridge.service + $APP_UNIT override ---"
# The same unit either builder installs, each from its own SoC directory: the
# binary is shared but the invocation is not -- RK3588 passes --head N and has a
# templated unit per display, RK3288 is single-head and passes a resolution.
cp -a /shims/rk3288/touchbridge/touchbridge.service /mnt/rootfs/etc/systemd/system/touchbridge.service
ln -sf ../touchbridge.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/touchbridge.service

# The virtual control surface. The same unit both builders install: it names
# no device and passes no client name, because the binary works out which
# product to be from the guest's own product code. Engine only: it answers
# Engine's KnownDevices inquiry, which Evil does not send.
if [ "$APP_UNIT" = engine.service ]; then
    cp -a /shims/midisurface/midisurface.service /mnt/rootfs/etc/systemd/system/midisurface.service
    ln -sf ../midisurface.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/midisurface.service
fi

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
# unit_dropin.sh. Its LD_PRELOAD is composed once, at the end, from PRELOAD.
OVERRIDE="$(unit_dropin /mnt/rootfs "$APP_UNIT")"
mkdir -p "$(dirname "$OVERRIDE")"
if [ "$APP_UNIT" = evil.service ] || [ "$APP_UNIT" = looper.service ]; then
    # Evil and Looper open their own card by name and segfault a few seconds after
    # startup when there is none. The card is built into each image, not chosen by
    # product code: Prime 5.2.0 and Core 4.1.1 open hw:HV01, Flex Prime 5.2.0
    # hw:HG04 (its devicetree's inmusic,hg04-audio), Looper X 1.0.2 hw:HG08. So it
    # is read from the app, whatever code the instance is built as.
    case "$APP_UNIT" in
        evil.service) _app=/mnt/rootfs/usr/Evil/Evil; HR_CARD=HV01 ;;
        *) _app=/mnt/rootfs/usr/Looper/Looper; HR_CARD=HG08 ;;
    esac
    _cards="$(grep -ao 'hw:[A-Z][A-Z][0-9][0-9]' "$_app" | sort -u | cut -c4-)"
    if [ "$(printf '%s\n' "$_cards" | grep -c .)" = 1 ]; then
        HR_CARD="$_cards"
    else
        echo "WARNING: no single card name in $_app ($_cards), using $HR_CARD." >&2
    fi
    echo "--- app opens hw:$HR_CARD ---"

    if [ "$APP_UNIT" = evil.service ]; then
        # Evil gets snd-dummy's qengine-hg model, built by get_kernel.sh: 8 out and
        # 2 in at 96000 Hz, the real card's shape, kept on hrtimers. Flex Prime
        # 5.2.0 runs 48-frame periods in a 144-frame ring, 1.5 ms, which snd-aloop's
        # 4 ms jiffies cannot serve: its reads and writes fail with EIO and Evil
        # exits 42 every half minute with a black screen. Playback is discarded
        # and capture is silent, as on the loopback.
        cat > /mnt/rootfs/etc/systemd/system/qengine-headrush-audio.service <<EOF
[Unit]
Description=Stand a dummy sound card in for $HR_CARD, the card Evil opens
After=systemd-udevd.service
Before=evil.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/sbin/modprobe snd-dummy model=qengine-hg id=$HR_CARD
ExecStart=/bin/grep -qF "[$HR_CARD" /proc/asound/cards

[Install]
WantedBy=multi-user.target
EOF
    else
        # Looper stays on the kernel's loopback card, the path Looper X 1.0.2 was
        # checked on. get_kernel.sh loads it from the initrd, too early for a
        # modprobe.d id= option on the rootfs to reach it, so its id is renamed
        # through sysfs before Looper starts. $$ is systemd's escape for a literal $.
        #
        # A loopback offers 32 channels each way, and the app takes them all and
        # then segfaults overrunning buffers sized for the real card's 8 playback
        # and 2 capture channels. pcmhold pins the loopback to that shape; see
        # pcmhold.c.
        cp -a /built/pcmhold/pcmhold_$SHIM_ARCH /mnt/rootfs/root/pcmhold
        chmod 755 /mnt/rootfs/root/pcmhold
        cat > /mnt/rootfs/etc/systemd/system/qengine-headrush-audio.service <<EOF
[Unit]
Description=Stand the loopback sound card in for $HR_CARD, the card Looper opens
Before=looper.service

[Service]
Type=simple
ExecStart=/root/pcmhold $HR_CARD 8 2
# Looper must not open the card before pcmhold has pinned it.
ExecStartPost=/bin/sleep 1
Restart=on-failure
ExecStartPre=/bin/sh -c 'for c in /sys/class/sound/card*; do [ "\$\$(cat \$\$c/id)" = Loopback ] && printf $HR_CARD > \$\$c/id; done; grep -q "\\\\[$HR_CARD" /proc/asound/cards'

[Install]
WantedBy=multi-user.target
EOF
    fi
    ln -sf ../qengine-headrush-audio.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/qengine-headrush-audio.service

    # Evil 2.7 waits on LOADING ("setAppLoaded() rerceived but midi still in
    # progress") until its panel answers over MIDI. The panel is an ALSA
    # sequencer port whose name picks the assignment files: HG04 Control Surface
    # MIDI 1 on MX5, M-Audio Pass Through on Gigboard and Pedalboard. Its
    # <port>_Device.qml polls the footswitch board with F0 00 01 05 00 <product>
    # 41 00 00 F7, and on MX5 gives up after 2 s, on the others never. It then
    # sends the universal identity request and reads the panel's firmware version
    # from bytes 11-14 and a serial from 20-35. midisurface plays the panel under
    # that name, with both answers. The version is the one the image bundles in
    # firmware.json, under Firmware on MX5 and Scripts on Gigboard and Pedalboard:
    # "10.065" reads as bytes 1 0 . 0 65. Given any other, Evil puts the panel in
    # DFU mode to flash it and restarts. 5.x does not wait, and is left without.
    #
    # Looperboard 2.0.5 waits the same way, with product 17 on M-Audio Pass
    # Through, from C++ rather than QML; its Device.qml keeps the old QML version
    # commented out, which still names the port and product, so it is read alike.
    _appdir=/mnt/rootfs/usr/Evil
    [ "$APP_UNIT" = evil.service ] || _appdir=/mnt/rootfs/usr/Looper
    if [ "$HR_OLD_LIBC" = 1 ]; then
        _dev="$(grep -l 'sendSysEx("F0 00 01 05 00 [0-9A-F][0-9A-F] 41 ' "$_appdir"/Assignments/*_Device.qml | sed -n 1p)"
        if [ -n "$_dev" ]; then
            _port="$(basename "$_dev" _Device.qml | tr _ ' ')"
            _prod="$(grep -o 'sendSysEx("F0 00 01 05 00 [0-9A-F][0-9A-F] 41 ' "$_dev" | sed -n 1p | cut -d' ' -f6)"
            _ver="$(cat "$_appdir"/Firmware/firmware.json "$_appdir"/Scripts/firmware.json 2>/dev/null |
                sed -n 's/.*"version" *: *"\([0-9]*\)\.\([0-9]*\)".*/\1 \2/p' | sed -n 1p || true)"
            # shellcheck disable=SC2086 # two words, the version's halves
            set -- ${_ver:-1 000}
            _v="$(printf '%02X %02X %02X %02X' "${1%"${1#?}"}" "${1#?}" "${2%"${2#?}"}" "$((10#${2#?}))")"
            _id="F0 7E 7F 06 02 00 01 05 00 $_prod 00 $_v 00 00 00 00 00"
            _id="$_id 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 01 F7"
            _fs="F0 00 01 05 00 $_prod 41 00 03 00 00 00 F7"
            echo "--- panel \"$_port\", product $_prod, firmware ${_ver:-none} ---"
            cp -a /built/midisurface/midisurface_$SHIM_ARCH /mnt/rootfs/root/midisurface
            cat > /mnt/rootfs/etc/systemd/system/qengine-headrush-panel.service <<EOF
[Unit]
Description=Stand in for $_port, the panel the app waits for
Before=$APP_UNIT
DefaultDependencies=no
After=systemd-udevd.service

[Service]
Type=simple
Environment="MIDISURFACE_ID_RESPONSE=$_id"
# Driveable by hand like Engine's surface: echo 'sysex F0 ...' > /run/midisurface.fifo
ExecStartPre=/bin/sh -c '[ -p /run/midisurface.fifo ] || mkfifo /run/midisurface.fifo'
ExecStart=/bin/sh -c 'exec 3<>/run/midisurface.fifo; exec /root/midisurface "$_port" --reply "F0 00 01 05 00 $_prod 41=$_fs" < /run/midisurface.fifo'
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
            ln -sf ../qengine-headrush-panel.service \
                /mnt/rootfs/etc/systemd/system/multi-user.target.wants/qengine-headrush-panel.service
        fi
    fi

    # Evil turns its UI -90 degrees for HG06's portrait panel; qmlrotate turns it
    # back for QEngine's landscape screen. See qmlrotate.cpp.
    #
    # The 4-inch units are built for a smaller panel: Flex Prime's and MX5's Evil
    # take the 800x480 layout turned +90 (hg04Transform), whatever product code
    # they run as, and Prime's image run as HG12 keeps Prime's 1280x800. So it goes
    # by the image, through its devicetree, and the screen size is left in
    # /etc/qengine/screen for new_instance.sh to record as SCREEN.
    HR_ROTATE=90 HR_PANEL=800x1280
    rm -f /mnt/rootfs/etc/qengine/screen
    if [ "$APP_UNIT" = evil.service ] &&
       { [ -f /mnt/rootfs/boot/rk3288-az05-hg12.dtb ] || [ -f /mnt/rootfs/boot/rk3288-az05-hg04.dtb ]; }; then
        HR_ROTATE=-90 HR_PANEL=480x800
        mkdir -p /mnt/rootfs/etc/qengine
        echo 800x480 > /mnt/rootfs/etc/qengine/screen
    fi

    # dtshim for the product code, serial and pcb-rev Evil reads, and drmatomic for
    # virtio-gpu as below, and qmlrotate. Not alsashim or quitshim: both are
    # written around Engine's audio and Engine's quit. The preload reaches every
    # process runevil starts, from /bin/sh on, and qmlrotate links Qt, so
    # /usr/qt/lib has to be on the path from the unit, not only from Evil's own
    # script, which sets it later.
    if [ ! -f /stage/mesa-only ]; then
        cp -a /stage/qmlrotate.so /mnt/rootfs/root/qmlrotate.so
        # Root's, whoever owned the staged copy.
        chown 0:0 /mnt/rootfs/root/qmlrotate.so
        chmod 755 /mnt/rootfs/root/qmlrotate.so
        PRELOAD="/root/dtshim.so /root/drmatomic.so /root/qmlrotate.so"
        cat > "$OVERRIDE" <<EOF
[Unit]
After=touchbridge.service qengine-headrush-audio.service
Requires=touchbridge.service qengine-headrush-audio.service

[Service]
Environment=LD_LIBRARY_PATH=/usr/qt/lib
Environment=QMLROTATE=$HR_ROTATE
Environment=QMLROTATE_SWAP=1
EOF
    else
        # Qt linked into the app, which qmlrotate cannot reach. maliwindow renders
        # Qt's Mali window into a Mesa pbuffer and turns each frame into the
        # landscape framebuffer instead, and Qt's own evdev handler turns touch to
        # match; see maliwindow.c. Qt is told the portrait panel's size.
        cp -a /built/rk3288/maliwindow/maliwindow_$SHIM_ARCH.so /mnt/rootfs/root/maliwindow.so
        case "$HR_ROTATE" in
            90) _mali=90 _touch=270 ;;
            *)  _mali=270 _touch=90 ;;
        esac
        PRELOAD="/root/dtshim.so /root/maliwindow.so"
        cat > "$OVERRIDE" <<EOF
[Unit]
After=touchbridge.service qengine-headrush-audio.service
Requires=touchbridge.service qengine-headrush-audio.service

[Service]
Environment=QT_QPA_EGLFS_WIDTH=${HR_PANEL%x*}
Environment=QT_QPA_EGLFS_HEIGHT=${HR_PANEL#*x}
Environment=MALIWINDOW_ROTATE=$_mali
Environment=QT_QPA_EVDEV_TOUCHSCREEN_PARAMETERS=rotate=$_touch
EOF
    fi
else
    # quitshim: turns the SIGTERM that every stop, restart and poweroff sends
    # Engine into Engine's own clean quit. Qt's eglfs handler would otherwise
    # _exit(1) on the spot, leaving whatever Engine had open on the data disk
    # mid-write. Also stands in for the firmware's splash service, which Engine
    # aborts without on its way out. TimeoutStopSec=30 in the stock unit is the
    # SIGKILL fallback.
    PRELOAD="/root/dtshim.so /root/drmatomic.so /root/alsashim.so /root/quitshim.so"
    cat > "$OVERRIDE" <<'EOF'
[Unit]
After=touchbridge.service midisurface.service
Requires=touchbridge.service
Wants=midisurface.service

[Service]
EOF
fi
# The display, the same for either app.
cat >> "$OVERRIDE" <<'EOF'
Environment=QT_QPA_PLATFORM=eglfs
Environment=QT_QPA_EGLFS_KMS_ATOMIC=0
# Pin the EGL device integration. Left to itself Qt logs "Using base device
# integration" — it enumerates eglfs_kms and eglfs_emu, then picks neither —
# and the base integration has no native window to give EGL, so every config
# query fails EGL_BAD_CONFIG and eglCreateWindowSurface fails EGL_BAD_NATIVE_WINDOW
# ("Could not create the egl surface: error = 0x300b", then an ABRT restart loop).
# Naming eglfs_kms outright skips whatever probe is failing here.
Environment=QT_QPA_EGLFS_INTEGRATION=eglfs_kms
# eglfs_kms is the GBM variant, so EGL has to be on the gbm platform for it;
# the vendor Mesa is built with "surfaceless" as its compiled-in default.
Environment=EGL_PLATFORM=gbm
# virtio_gpu, so GL goes to the host's GPU through virgl rather than being
# rasterized on an emulated CPU. Two things had to land first: the machine gained
# working PCI when it moved to highmem=off, which is what lets virtio-gpu-gl-pci
# attach, and the staged armhf virtio_gpu_dri.so above is the driver Mesa needs to
# use it -- the vendor megadriver has no virgl in it.
#
# Named explicitly for the same reason kms_swrast was: Mesa's loader probes by the
# kernel's device name, and being definite makes the failure obvious if the driver
# ever goes missing. To go back to software, set this to kms_swrast -- still present
# in the image -- and use a non-GL display mode.
Environment=MESA_LOADER_DRIVER_OVERRIDE=virtio_gpu
EOF
if [ "$APP_UNIT" = looper.service ]; then
    cat >> "$OVERRIDE" <<'EOF'
# HG08 1.0.2 starts dozens of realtime DSP threads at 96000 Hz. Under TCG
# they starve USB input processing; silent-loopback UI runs need normal scheduling.
CapabilityBoundingSet=~CAP_SYS_NICE
LimitRTPRIO=0
EOF
fi
if [ -f /stage/mesa-only ] && { [ "$APP_UNIT" = looper.service ] || [ "$APP_UNIT" = evil.service ]; }; then
    cat >> "$OVERRIDE" <<'EOF'
Environment=QT_QPA_EGLFS_INTEGRATION=eglfs_mali
# touchbridge already supplies the tablet as touch. Qt's raw mouse path would
# also deliver each click, with coordinates for the unrotated portrait panel.
# A path that does not exist, so Qt opens no mouse: given /dev/null, it reads
# EOF in a loop, and Evil 2.7 logged that until journald suppressed everything.
Environment=QT_QPA_EVDEV_MOUSE_PARAMETERS=/dev/qengine-no-mouse
Environment=EGL_PLATFORM=surfaceless
Environment=LIBGL_ALWAYS_SOFTWARE=1
Environment=MESA_LOADER_DRIVER_OVERRIDE=swrast
EOF
fi

if [ "$MONTERO" = 1 ]; then
    install_montero /mnt/rootfs "$SHIM_ARCH" /stage "$MONTERO_MODS_DIR"
    PRELOAD="$PRELOAD /root/montero.so"
    # A ci build's mods, and no others: not /root/montero/mods or /data/mods.
    if [ "$MONTERO_MODS_ONLY" = 1 ]; then
        echo "Environment=MONTERO_MODS=$MONTERO_MODS_DIR" >> "$OVERRIDE"
    fi
fi
# The collector for qengine-health, started before Engine so its first
# datagrams are heard.
if [ "$COLLECTOR" = 1 ]; then
    echo "--- installing the health collector ---"
    cp -a /built/healthcollector/healthcollector_$SHIM_ARCH /mnt/rootfs/root/healthcollector
    chmod 755 /mnt/rootfs/root/healthcollector
    cp /shims/healthcollector/qengine-health.service /mnt/rootfs/etc/systemd/system/qengine-health.service
    mkdir -p /mnt/rootfs/etc/systemd/system/multi-user.target.wants
    ln -sf ../qengine-health.service /mnt/rootfs/etc/systemd/system/multi-user.target.wants/qengine-health.service
fi

# The audio half, appended separately because it is the one part of this unit
# that varies with the firmware: AUDIO_CARD_NAME is detected per product and so
# has to be expanded here, while everything above is fixed text written by a
# quoted heredoc.
#
# alsashim was already preloaded above for the MIDI card-number gate; these two
# variables are what additionally get the emulated sound card accepted as an
# audio device.
#
# ALSASHIM_AS: Engine's ALSADeviceEnumerator rejects any card whose name is not
# in its compiled-in per-product allowlist, before it looks at the card's PCM
# devices at all -- so QEMU's "HDA Intel" is skipped on its name alone and Engine
# ends up with no audio device to select. The shim reports the name the real
# hardware's ASoC driver registers instead. Left unset it would default to RMZ2,
# which is the RK3588 product's name and in no RK3288 product's list.
# ALSASHIM_CARD: restrict that spoof to card 0, QEMU's emulated card, so a USB
# controller plugged in later keeps its own name.
#
# The card must be attached playback-only (hda-output, or virtio-sound-pci with
# streams=1 on a kernel without hda, never hda-duplex or streams=2): Engine takes
# the first device of each enumeration pass as its default and the capture pass
# runs second, so a capture PCM wins the default, the playback slot is left null,
# and playback never runs. arch_audio_devices in scripts/qemu/arch_devices.sh
# picks the card from what the guest's kernel can drive, so the rootfs does not
# depend on which it is: both are card 0.
#
# The shim also rewrites hw:N to plughw:N so ALSA converts between the format
# Engine asks for and the S16_LE/2ch the emulated card offers, and deepens the
# PCM ring (ALSASHIM_BUFFER_SCALE, default 8) so that a 5.8ms buffer is not being
# serviced by QEMU's 10ms audio timer. Both are on by default; see
# shims/alsashim/alsashim.c and docs/engine/AUDIO_MIDI.md.
# ALSASHIM_BUFFER_SCALE: how much deeper than Engine's own request the PCM ring
# is made. 8 is the only value on this guest yet observed to produce sound.
#
# The numbers here are NOT arm64's. RMZ2's Engine asks for a 256-frame ring of
# 128-frame periods (5.8ms / 2.9ms); this one asks for 1024 frames of 512-frame
# periods -- 23.2ms of ring, 11.6ms per period -- so each step of the scale is
# worth four times as much wall clock, and 8 here means 185.8ms in 16 periods.
#
# What was measured, at 512-frame periods throughout:
#
#   scale 1 (23.2ms)   Audio_probe frozen, Engine acts as though it has no
#                      audio device and will not load a track
#   scale 4 (92.9ms)   XRUN before the first buffer is even refilled:
#                      hw_ptr == appl_ptr == 4096, i.e. Engine wrote exactly one
#                      ring and then nothing, ever
#   scale 8 (185.8ms)  plays, but Engine's playhead visibly snaps backwards
#   scale 32 (743ms)   the same, much worse
#
# Note what the scale-4 pointers say: this is not Engine failing to keep up with
# a steady stream. It stalls once -- at track load, from inside TCG, since a
# 32-bit guest gets no hardware acceleration on Apple Silicon -- and never comes
# back, because once the PCM is in XRUN state every snd_pcm_writei returns -EPIPE
# and Engine calls no snd_pcm_prepare. So the depth is not really buying
# throughput; it is buying enough slack to never hit that one fatal stall.
#
# Which is why the depth also costs what it does. Engine never measures the
# latency it got -- it imports snd_pcm_avail and snd_pcm_writei and no
# snd_pcm_delay or snd_pcm_status -- so it advances its playhead by what it has
# written and then corrects to where audio actually is, and that correction is a
# backwards jump the size of the ring's fill level.
#
# ALSASHIM_XRUN_FREE_RUN is the way out of that trade, if it works: it makes
# playback free-running so a stall is a gap rather than a permanent stop, which
# should let the scale come back down to 1 or 2 and take the playhead error with
# it. Untested on this guest -- try it against the numbers above:
#
#   Environment=ALSASHIM_XRUN_FREE_RUN=1
#   Environment=ALSASHIM_BUFFER_SCALE=1
#
# Both are service environment variables, so a drop-in and `systemctl restart
# engine` is the whole loop; /proc/asound/card0/pcm0p/sub0/status reports the
# state and the XRUN count, and hw_params beside it the ring actually granted.
# Quoted whole: the XMOS interface on JC11 is "PRIME 4 Audio", and systemd
# splits an unquoted Environment= value at its spaces.
if [ "$APP_UNIT" = engine.service ]; then
    cat >> "$OVERRIDE" <<EOF
Environment="ALSASHIM_AS=$AUDIO_CARD_NAME"
Environment=ALSASHIM_CARD=0
Environment=ALSASHIM_BUFFER_SCALE=8
EOF
    # SC LIVE 4 takes its mic and aux as one stereo input it splits itself, and
    # on 5.1.0 and 5.3.0 starts its audio as though that input is always there:
    # against the playback-only card above it dereferences the missing input and
    # segfaults a second after opening the card. ALSA's null PCM stands in as the
    # input, read as fast as Engine asks, so the output keeps the time.
    if [ "$PRODUCT_CODE" = JP21 ]; then
        echo 'Environment=ALSASHIM_CAPTURE_PCM=null' >> "$OVERRIDE"
    fi
    # The SC players give Layer B its own output pair, channels 3/4, which the
    # stereo card above drops: measured silent on SC6000 5.0.4 and 5.3.0. The
    # shim adds it into 1/2 so both layers are heard.
    case "$PRODUCT_CODE" in
        JP07|JP08|JP13|JP14) echo 'Environment=ALSASHIM_LAYER_MIX=1' >> "$OVERRIDE" ;;
    esac
fi

# The one preload the app gets, composed once for this product: the shims, then
# anything the firmware's own unit preloads, then MONTERO when the build has it.
# shellcheck disable=SC2086 # one library a word
set_unit_preload /mnt/rootfs "$APP_UNIT" $PRELOAD

fi # modern rootfs installation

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
    -e LEGACY_ENGINE="$LEGACY_ENGINE" \
    -e HR_OLD_LIBC="$HR_OLD_LIBC" \
    -e PRODUCT_CODE="${PRODUCT_CODE:-}" \
    -e MONTERO="$MONTERO" \
    -e MONTERO_MODS_DIR="$MONTERO_MODS_DIR" \
    -e MONTERO_MODS_ONLY="$MONTERO_MODS_ONLY" \
    -e OVERLAY="${OVERLAY_DIR:+1}" \
    -e REQUIRE_UNINSTRUMENTED="${REQUIRE_UNINSTRUMENTED:-0}" \
    -e PRELOAD_OWNER="${PRELOAD_OWNER:-qengine}" \
    -e COLLECTOR="$COLLECTOR" \
    -e MESA_LAYOUT="$MESA_LAYOUT" \
    -e MESA_VERSION="$MESA_VERSION" \
    -e AUDIO_CARD_NAME="$AUDIO_CARD_NAME" \
    ${OVERLAY_DIR:+-v "$OVERLAY_DIR:/overlay:ro"} \
    -v "$OUT_DIR:/out" \
    -v "$SHIMS_DIR:/shims:ro" \
    -v "$SHIM_OUT:/built-host:ro" \
    -v "$STAGE_DIR:/stage:ro" \
    -v "$SCRIPT_DIR_SELF/rootfs_steps:/steps:ro" \
    -v "$REPO_ROOT/scripts/vm:/vm:ro" \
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
echo "Still needed to boot: kernel+initrd (get_kernel.sh --arch armhf) and a"
# Not --family engine: this rootfs's data.mount wants PARTUUID
# 931ad49d-ad59-0849-833a-9bf00af5b60e, the single az01-internal partition, which is
# the same layout the MPC images use. The disk layout tracks the platform generation,
# not the application.
echo "/data disk (make_disk.sh --family mpc) — see docs/BUILDING.md, Disks."
