#!/bin/bash
# build_virgl_mesa.sh — builds the Mesa component that lets a guest render through
# virgl on the host's GPU, instead of rasterizing every frame on an emulated CPU.
#
# Usage: build_virgl_mesa.sh --arch <arm64|armhf> --mesa-version <ver>
#                            --layout <gallium|dri> [--extra-drivers <list>]
#                            [--platforms wayland] [--force]
#   Caches its output in the repo's build/, keyed by version and architecture, and
#   reuses it on later runs the way get_kernel.sh caches a kernel. Requires Docker.
#
# --extra-drivers adds gallium drivers, for running the same rootfs on real
# hardware instead of under QEMU -- `--extra-drivers v3d,vc4` for a Raspberry Pi.
# virgl stays in, so the result still works in a guest; it is cached under its own
# name (libgallium-<ver>-<arch>+v3d+vc4.so, or virtio_gpu_dri-...) and the plain
# build is left alone. In the dri layout the result is one megadriver holding
# every driver, which goes into /usr/lib/dri under each driver's name, as the
# vendor's does (armv7 5.3.0).
#
# --platforms wayland, also for real hardware, builds the libEGL from the same tree
# as well and installs it beside the libgallium (libEGL-<ver>-<arch>+...+wayland.so):
# the vendor libEGL has no Wayland platform, so a Qt client under a compositor
# cannot get an EGL display from it. The two files go in together, since they come
# from one build. The libEGL needs libwayland-client and libwayland-server, which no
# vendor rootfs has; the Pi's stage carries them.
#
# The version and the layout describe the guest, so both are read off its rootfs by
# detect_mesa.sh and passed in. Neither can be inferred from --arch: the same
# firmware version ships different Mesa per SoC, and one architecture has shipped
# both layouts across its own firmware versions.
#
# What gets built differs by layout, because the two vendor Mesa builds load drivers
# by different mechanisms -- established by looking at what Engine actually maps:
#
#   dri      a DRI driver, virtio_gpu_dri.so, for a Mesa that dlopens
#            /usr/lib/dri/<name>_dri.so. Additive: the vendor megadriver stays.
#
#   gallium  a whole replacement libgallium-<ver>.so, for a shared-gallium Mesa
#            where every driver is compiled inside that one library and libEGL
#            calls into it directly through versioned symbols. There is no plug-in
#            slot, so a DRI driver dropped into /usr/lib/dri is never opened --
#            which is what the arm64 builder used to do, to no effect.
#
# The version has to match the guest either way, for different reasons. A DRI driver
# is loaded by the guest's libEGL across the DRI ABI, and the one this replaced was
# two releases behind the Mesa loading it. A replacement libgallium has to match
# exactly, because the symbol version node is named after the file itself.
#
# Why this is built rather than copied out of Debian, which is what the rootfs
# builders used to do:
#
# Debian ships one megadriver containing every gallium driver, and installs it
# under each driver's name. So its virtio_gpu_dri.so needs libLLVM (for llvmpipe
# and radeonsi), libdrm_radeon, libdrm_amdgpu, libdrm_nouveau, libsensors,
# libxcb-dri3 and libelf -- for hardware and code paths virgl never touches. A
# stripped vendor rootfs has none of them, so Mesa's loader dlopens the driver,
# the dlopen fails, and Mesa falls back to swrast *without a word in any log*: the
# kernel still reports "[drm] features: +virgl", Engine still commits a KMS
# modeset, and nothing mentions kms_swrast. It looks exactly like success. On a
# JP13 guest that was the difference between a slideshow and a usable UI, and it
# went unnoticed until frame times were measured -- every other signal said the
# driver was working.
#
# A virgl-only build has none of that: 11MB, and its dependencies are libglapi,
# libdrm, libexpat, libz, libstdc++, libm, libgcc_s and libc, all of which these
# rootfs images already carry.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT_DIR="$REPO_ROOT/build"
mkdir -p "$OUT_DIR"

ARCH=""
MESA_VER=""
LAYOUT=""
EXTRA_DRIVERS=""
PLATFORMS=""
FORCE=0
while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="$2"; shift 2 ;;
        --mesa-version) MESA_VER="$2"; shift 2 ;;
        --layout) LAYOUT="$2"; shift 2 ;;
        --extra-drivers) EXTRA_DRIVERS="$2"; shift 2 ;;
        --platforms) PLATFORMS="$2"; shift 2 ;;
        --force) FORCE=1; shift ;;
        *) echo "ERROR: unrecognized argument: $1" >&2; exit 1 ;;
    esac
done

# The version and the layout describe the guest, so they are read off the rootfs by
# detect_mesa.sh and passed in here rather than kept in a table. They have to match
# exactly, and for different reasons per layout, which the checks at the bottom
# enforce: in the gallium layout the version is part of the ABI, because libEGL
# resolves against a symbol version node named after the file; in the DRI layout it
# is a loader compatibility question, and the driver this script replaced was two
# releases behind the Mesa loading it.
[ -n "$MESA_VER" ] || {
    echo "ERROR: --mesa-version is required; get it from detect_mesa.sh." >&2; exit 1; }

# Only the toolchain is per-architecture. Everything else follows the layout.
case "$ARCH" in
    arm64) TRIPLE=aarch64-linux-gnu; CPU_FAMILY=aarch64; CPU=aarch64 ;;
    armhf) TRIPLE=arm-linux-gnueabihf; CPU_FAMILY=arm;     CPU=armv7 ;;
    *) echo "ERROR: --arch must be arm64 or armhf." >&2; exit 1 ;;
esac

case "$LAYOUT" in
    gallium)
        # The whole library is replaced, so it has to carry a software driver too:
        # softpipe stands in for the swrast the vendor build provided, for a guest
        # with no GL host. The hardware drivers the vendor also had -- panfrost,
        # lima, etnaviv, zink -- are deliberately left out, since they drive
        # silicon no emulated guest has and zink would pull in a Vulkan stack.
        # That is what makes this library right for emulation and wrong for a real
        # unit.
        GALLIUM_DRIVERS=virgl,softpipe
        ARTIFACT="libgallium-$MESA_VER.so"
        OUT="$OUT_DIR/libgallium-$MESA_VER-$ARCH.so"
        ;;
    dri)
        # Additive here: this driver is dropped in beside the vendor megadriver
        # under the name Mesa's loader derives from the kernel's device name, so
        # nothing already present changes and virgl alone is enough.
        GALLIUM_DRIVERS=virgl
        ARTIFACT=virtio_gpu_dri.so
        OUT="$OUT_DIR/virtio_gpu_dri-$MESA_VER-$ARCH.so"
        ;;
    *) echo "ERROR: --layout must be gallium or dri; see detect_mesa.sh." >&2; exit 1 ;;
esac

if [ -n "$EXTRA_DRIVERS" ]; then
    GALLIUM_DRIVERS="$GALLIUM_DRIVERS,$EXTRA_DRIVERS"
    OUT="${OUT%.so}+${EXTRA_DRIVERS//,/+}.so"
fi

case "$PLATFORMS" in
    "") ;;
    wayland)
        OUT="${OUT%.so}+wayland.so"
        EGL_OUT="$OUT_DIR/libEGL-$MESA_VER-$ARCH${EXTRA_DRIVERS:++${EXTRA_DRIVERS//,/+}}+wayland.so"
        ;;
    *) echo "ERROR: --platforms takes only wayland." >&2; exit 1 ;;
esac

if [ -s "$OUT" ] && { [ -z "$PLATFORMS" ] || [ -s "$EGL_OUT" ]; } && [ "$FORCE" -ne 1 ]; then
    echo "--- $(basename "$OUT") exists, keeping it (pass --force to rebuild) ---"
    exit 0
fi

# Cross-compiled on the host architecture rather than built in an emulated
# container: the compiler runs native and only its output is ARM, which is minutes
# instead of hours. `docker run --platform` does not re-pull, so a tag already
# cached for another architecture would be reused silently -- hence the explicit
# pull, and the assertion inside.
echo "--- building Mesa $MESA_VER ($LAYOUT layout, drivers: $GALLIUM_DRIVERS) for $ARCH ---"
docker pull -q --platform linux/amd64 debian:trixie >/dev/null

STAGE="$(mktemp -d /tmp/build-virgl-dri.XXXXXX)"
trap 'rm -rf "$STAGE"' EXIT

docker run --rm --platform linux/amd64 \
    -e TRIPLE="$TRIPLE" -e DEBARCH="$ARCH" -e MESA_VER="$MESA_VER" \
    -e CPU_FAMILY="$CPU_FAMILY" -e CPU="$CPU" \
    -e GALLIUM_DRIVERS="$GALLIUM_DRIVERS" -e ARTIFACT="$ARTIFACT" \
    -e PLATFORMS="$PLATFORMS" \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" -v "$STAGE:/out" \
    debian:trixie bash -euo pipefail -c '
        # Root writes /out, which on Linux leaves files the host user cannot move
        # or delete. Docker Desktop maps ownership, so macOS never shows it.
        trap "chown -R $HOST_UID:$HOST_GID /out 2>/dev/null || true" EXIT
        case "$(uname -m)" in x86_64|amd64) ;; *)
            echo "ERROR: builder is $(uname -m); a cross build needs a native host." >&2
            exit 1 ;;
        esac
        export DEBIAN_FRONTEND=noninteractive
        dpkg --add-architecture "$DEBARCH"
        apt-get update -qq
        # build-essential is not redundant with the cross toolchain: Mesa generates
        # and runs tools during the build, and those must run on the builder.
        apt-get install -y -qq --no-install-recommends \
            build-essential crossbuild-essential-$DEBARCH \
            meson ninja-build pkg-config python3 python3-mako python3-yaml \
            flex bison xz-utils ca-certificates curl \
            libdrm-dev:$DEBARCH libexpat1-dev:$DEBARCH zlib1g-dev:$DEBARCH >/dev/null
        # wayland-scanner runs on the builder, the library on the target.
        [ -z "$PLATFORMS" ] || apt-get install -y -qq --no-install-recommends \
            libwayland-bin wayland-protocols libwayland-dev:$DEBARCH \
            libwayland-egl-backend-dev:$DEBARCH >/dev/null

        curl -fsSL "https://archive.mesa3d.org/mesa-$MESA_VER.tar.xz" -o /mesa.tar.xz
        mkdir /src && tar xf /mesa.tar.xz -C /src --strip-components=1
        cd /src

        # Meson machine files reject double-quoted values, and this script cannot
        # contain single quotes (it is itself single-quoted), so the quotes are
        # substituted afterwards.
        cat > /cross.txt <<EOF
[binaries]
c = "$TRIPLE-gcc"
cpp = "$TRIPLE-g++"
ar = "$TRIPLE-ar"
strip = "$TRIPLE-strip"
pkg-config = "pkg-config"
[host_machine]
system = "linux"
cpu_family = "$CPU_FAMILY"
cpu = "$CPU"
endian = "little"
EOF
        sed -i "s/\"/\x27/g" /cross.txt
        export PKG_CONFIG_LIBDIR="/usr/lib/$TRIPLE/pkgconfig:/usr/share/pkgconfig"
        export PKG_CONFIG_SYSROOT_DIR=/

        # virgl alone, and llvm off: llvm is what llvmpipe and radeonsi need, and
        # dragging it in is the whole problem this script exists to avoid.
        #
        # egl and gbm stay enabled even though the guest supplies its own. In Mesa
        # 24 the gallium DRI target is only built when a DRI-based API asks for it,
        # so disabling them to keep the build small produces a tree with no
        # *_dri.so in it at all. Their other outputs are simply not copied out.
        # /usr and lib, as the vendor builds are. The libEGL bakes in where it
        # looks for drivers, and with the meson default of /usr/local a dri-layout libEGL
        # (armv7 5.3.0 under Wayland) found none and failed EGL_NOT_INITIALIZED.
        meson setup build --cross-file /cross.txt \
            -Dbuildtype=release -Dprefix=/usr -Dlibdir=lib \
            -Dgallium-drivers="$GALLIUM_DRIVERS" \
            -Dvulkan-drivers= \
            -Dplatforms="$PLATFORMS" \
            -Dglx=disabled \
            -Degl=enabled \
            -Dgbm=enabled \
            -Dopengl=true \
            -Dgles1=disabled \
            -Dgles2=enabled \
            -Dllvm=disabled \
            -Dshared-llvm=disabled \
            -Dvideo-codecs= \
            -Dgallium-vdpau=disabled \
            -Dgallium-va=disabled \
            -Dlmsensors=disabled \
            -Dbuild-tests=false \
            -Dvalgrind=disabled \
            -Dlibunwind=disabled > /out/meson.log 2>&1 || {
                echo "ERROR: meson setup failed" >&2; tail -30 /out/meson.log >&2; exit 1; }

        ninja -C build > /out/ninja.log 2>&1 || {
            echo "ERROR: mesa build failed" >&2; tail -30 /out/ninja.log >&2; exit 1; }

        # awk, not head: head would exit at the first line and leave find killed
        # by SIGPIPE, which under pipefail fails the assignment and aborts.
        D=$(find build -name "$ARTIFACT" | awk 'NR==1')
        [ -n "$D" ] || { echo "ERROR: no $ARTIFACT was produced." >&2; find build -name "*.so" | head -n 10 >&2; exit 1; }
        cp "$D" "/out/$ARTIFACT"
        if [ -n "$PLATFORMS" ]; then
            cp build/src/egl/libEGL.so.1.0.0 /out/libEGL.so.1
            # The rootfs has none; these are the ones this libEGL was built against.
            mkdir -p /out/wayland
            cp -L /usr/lib/$TRIPLE/libwayland-client.so.0 /usr/lib/$TRIPLE/libwayland-server.so.0 \
                /usr/lib/$TRIPLE/libwayland-cursor.so.0 /usr/lib/$TRIPLE/libwayland-egl.so.1 /out/wayland/
        fi
    '

[ -s "$STAGE/$ARTIFACT" ] || {
    echo "ERROR: the build produced no $ARTIFACT." >&2; exit 1; }

# Assert what a working result must look like. The failure mode this script exists
# to prevent is silent -- Mesa falls back to software with nothing logged -- so a
# broken artifact is indistinguishable from a working one once it is in a guest.
# grep reads its whole input on purpose here and below. Under `set -o pipefail`
# a `grep -q` exits at the first match, the command feeding it dies of SIGPIPE,
# and the pipeline reports failure -- so a match looks like a miss, and an
# inverted test like the NEEDED one below looks like a pass.

# on macOS brew doesn't add readelf to the PATH
if [ -z "${READELF:-}" ]; then
    for _candidate in readelf \
                      /opt/homebrew/opt/binutils/bin/readelf; do
        command -v "$_candidate" >/dev/null 2>&1 && { READELF="$_candidate"; break; }
    done
fi
[ -n "${READELF:-}" ] || {
    echo "ERROR: readelf not found." >&2
    exit 1; }

if ! strings -n 4 "$STAGE/$ARTIFACT" | grep -w virgl >/dev/null; then
    echo "ERROR: no virgl in the result; it would render in software." >&2
    exit 1
fi
case "$LAYOUT" in
dri)
    if ! nm -D --defined-only "$STAGE/$ARTIFACT" 2>/dev/null |
            grep '__driDriverGetExtensions_virtio_gpu' >/dev/null; then
        echo "ERROR: no __driDriverGetExtensions_virtio_gpu, so the loader skips it." >&2
        exit 1
    fi
    # Any of these means a failed dlopen in a stripped rootfs, hence silent swrast.
    if $READELF -d "$STAGE/$ARTIFACT" | grep NEEDED |
            grep -E 'libLLVM|libdrm_(radeon|amdgpu|nouveau)|libsensors|libxcb|libelf' >/dev/null; then
        echo "ERROR: it needs libraries a vendor rootfs does not have:" >&2
        $READELF -d "$STAGE/$ARTIFACT" | grep NEEDED | sed 's/^/       /' >&2
        exit 1
    fi
    ;;
gallium)
    # The guest's libEGL resolves against this file by soname and by a symbol
    # version node named after it, so a mismatch breaks GL outright.
    if ! $READELF -d "$STAGE/$ARTIFACT" | grep -i "soname.*$ARTIFACT" >/dev/null; then
        echo "ERROR: soname does not match $ARTIFACT; the guest would not load it." >&2
        exit 1
    fi
    for sym in dri_create_drawable driCreateContextAttribs dri2_from_dma_bufs; do
        nm -D --defined-only "$STAGE/$ARTIFACT" | awk '{print $3}' |
            sed 's/@.*//' | grep -x "$sym" >/dev/null || {
                echo "ERROR: missing $sym, which the guest libEGL imports." >&2
                exit 1; }
    done
    ;;
esac

if [ -n "$PLATFORMS" ]; then
    $READELF -d "$STAGE/libEGL.so.1" | grep NEEDED | grep libwayland-client >/dev/null || {
        echo "ERROR: the libEGL has no Wayland platform." >&2; exit 1; }
    mv "$STAGE/libEGL.so.1" "$EGL_OUT"
    rm -rf "$OUT_DIR/wayland-$ARCH" && mv "$STAGE/wayland" "$OUT_DIR/wayland-$ARCH"
    echo "Built: $EGL_OUT, and $OUT_DIR/wayland-$ARCH/"
fi
mv "$STAGE/$ARTIFACT" "$OUT"
echo ""
echo "Built: $OUT ($(du -h "$OUT" | cut -f1))"
$READELF -d "$OUT" | grep NEEDED | grep -oE '\[[^]]+\]' | tr -d '[]' |
    tr '\n' ' ' | sed 's/^/  needs: /'
echo ""
