#!/bin/bash
# build_montero.sh — build MONTERO, the QML mod loader, and every mod under
# shims/montero/mods, for one guest architecture. Called by the Engine rootfs
# builders when MONTERO=1; rootfs_steps/install_montero.sh installs the result.
#
# Usage: build_montero.sh --arch <arm64|armhf> --stage <dir> [--mods <names>]
#                         [--display <file>]
#   --arch   the guest architecture to build for
#   --mods   which mods to build, by directory name, separated by spaces or
#            commas; "all", the default, is every one but QEngine's own
#            qengine-* mods, and an empty list none, for the loader alone. A
#            profiled build passes the ones its plan installs.
#   --display  the display fields build_info.py display wrote for this build,
#            copied into each mod as qengine-display.js before rcc packs it.
#            Only a mod whose .qrc lists that file takes it, qengine-settings
#            today, and that one cannot be built without it.
#   --stage  the builder's staging directory. The mods are written under
#            <stage>/montero-mods/<mod>/*.rcc, as MONTERO looks for them, and
#            the loader as <stage>/montero_<arch>.so, named like the other
#            shared shims. Nothing is written into shims/, which another build
#            may be reading.
#
# A container of its own because MONTERO is C++ against Qt rather than C against
# libc: the Qt headers and tools cost more to install than every other shim
# together, so a build that does not want it does not pay for them.
#
# Built against bookworm's Qt 6.4, older than any Qt 6 Engine OS ships (5.3.0 has
# 6.7.2). Qt 6 keeps binary compatibility across minor releases in that
# direction, as glibc does. An .rcc is a plain resource bundle read at runtime,
# so the Qt version that built it does not matter.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=build_job.sh
. "$(dirname "${BASH_SOURCE[0]}")/build_job.sh"
ARCH=""
STAGE=""
MODS=all
DISPLAY_FILE=""

while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="$2"; shift 2 ;;
        --stage) STAGE="$2"; shift 2 ;;
        --mods) MODS="$(printf '%s' "$2" | tr ',' ' ')"; shift 2 ;;
        --display) DISPLAY_FILE="$2"; shift 2 ;;
        *) echo "ERROR: unrecognized argument: $1" >&2; exit 1 ;;
    esac
done

case "$ARCH" in
    arm64) PLATFORM=linux/arm64;  EXPECT='aarch64|arm64' ;;
    armhf) PLATFORM=linux/arm/v7; EXPECT='armv7l|armv8l' ;;
    *) echo "ERROR: --arch must be arm64 or armhf." >&2; exit 1 ;;
esac
[ -d "$STAGE" ] || { echo "ERROR: --stage must be an existing directory." >&2; exit 1; }
if [ -n "$DISPLAY_FILE" ]; then
    [ -s "$DISPLAY_FILE" ] || { echo "ERROR: --display $DISPLAY_FILE is empty or missing." >&2; exit 1; }
    # Inside the stage, which the container mounts, under the name the mods use.
    [ "$DISPLAY_FILE" -ef "$STAGE/qengine-display.js" ] || cp "$DISPLAY_FILE" "$STAGE/qengine-display.js"
fi
if [ "$MODS" != all ]; then
    for mod in $MODS; do
        ls "$REPO_ROOT/shims/montero/mods/$mod/"*.qrc >/dev/null 2>&1 || {
            echo "ERROR: no mod named $mod in shims/montero/mods." >&2; exit 1; }
    done
fi

build_job_init
trap 'build_job_finish $?' EXIT

echo "--- building MONTERO and its mods for $ARCH ---"
IMAGE="$(build_image "$PLATFORM" debian:bookworm)"
# shellcheck disable=SC2016
build_docker_run montero --rm --platform "$PLATFORM" \
    -e SHIM_ARCH="$ARCH" \
    -e EXPECT="$EXPECT" \
    -e MODS="$MODS" \
    -v "$REPO_ROOT/shims:/shims:ro" \
    -v "$STAGE:/stage" \
    "$IMAGE" bash -c '
        trap "chown -R $QENGINE_HOST_UID:$QENGINE_HOST_GID /stage 2>/dev/null || true" EXIT
        set -e
        # Copied straight into the guest rootfs, so a wrong-architecture
        # container would graft foreign binaries in. Fail loudly instead.
        if ! printf "%s" "$(uname -m)" | grep -qxE "$EXPECT"; then
            echo "ERROR: MONTERO container is $(uname -m), expected $EXPECT." >&2; exit 1
        fi
        export DEBIAN_FRONTEND=noninteractive
        apt-get update -qq
        apt-get install -y -qq g++ pkg-config qt6-base-dev qt6-declarative-dev >/dev/null 2>&1
        QT_LIBEXEC="$(pkg-config --variable=libexecdir Qt6Core)"
        QT_MODULES="Qt6Core Qt6Qml Qt6Quick"

        # montero.cpp includes its own moc output, for the Montero singleton.
        mkdir -p /tmp/moc
        "$QT_LIBEXEC/moc" /shims/montero/montero.cpp -o /tmp/moc/montero.moc
        g++ -shared -fPIC -O2 -Wall -std=c++17 -I/tmp/moc $(pkg-config --cflags $QT_MODULES) \
            -o /stage/montero_$SHIM_ARCH.so /shims/montero/montero.cpp \
            $(pkg-config --libs $QT_MODULES) -ldl

        rm -rf /stage/montero-mods /tmp/mods
        mkdir -p /stage/montero-mods /tmp/mods
        for qrc in /shims/montero/mods/*/*.qrc; do
            [ -e "$qrc" ] || continue
            mod="$(basename "$(dirname "$qrc")")"
            case " $MODS " in
                " all ") case "$mod" in qengine-*) continue ;; esac ;;
                *" $mod "*) ;;
                *) continue ;;
            esac
            # Packed from a copy, so the display fields can sit beside the
            # mod'"'"'s own files without being written into shims/.
            [ -d "/tmp/mods/$mod" ] || cp -a "$(dirname "$qrc")" "/tmp/mods/$mod"
            [ ! -e /stage/qengine-display.js ] || cp /stage/qengine-display.js "/tmp/mods/$mod/qengine-display.js"
            mkdir -p "/stage/montero-mods/$mod"
            "$QT_LIBEXEC/rcc" -binary "/tmp/mods/$mod/$(basename "$qrc")" \
                -o "/stage/montero-mods/$mod/$(basename "$qrc" .qrc).rcc"
            echo "    mod: $mod/$(basename "$qrc" .qrc).rcc"
        done
    '

[ -s "$STAGE/montero_$ARCH.so" ] || {
    echo "ERROR: MONTERO build produced no montero_$ARCH.so" >&2; exit 1; }
