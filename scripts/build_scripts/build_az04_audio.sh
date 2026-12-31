#!/bin/bash
# build_az04_audio.sh — builds the experimental az04-codec/az04-card ASoC
# kernel modules (see shims/rk3588/az04-audio/README.md), plus the three
# snd-soc-core
# dependency modules this project's trimmed initrd doesn't ship
# (get_kernel.sh's MODULES= list has no ASoC support at all).
#
# Build in a private container directory and publish all five modules together.
#
# Requires an *exact* kernel-version match against whatever
# get_kernel.sh most recently produced (CONFIG_MODVERSIONS means
# even a matching kernel release with different symbol CRCs won't load)
# — run this script around the same time as get_kernel.sh, from
# the same apt snapshot, to keep them in sync. Both pull from Debian
# trixie's linux-image-arm64/linux-headers-arm64 packages.
#
# Usage: build_az04_audio.sh
#   Writes build/az04-audio/. Requires Docker.
#
# These are diagnostic/experimental modules, not part of the normal
# boot path — see shims/rk3588/az04-audio/README.md to deploy them into an
# already-booted guest (mount rw, curl over the host's usermode-network
# gateway at 10.0.2.2, insmod in dependency order: snd-pcm-dmaengine,
# snd-compress, snd-soc-core, az04_codec, az04_card).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC_DIR="$REPO_ROOT/shims/rk3588/az04-audio"
OUT_DIR="$REPO_ROOT/build/az04-audio"

command -v docker >/dev/null 2>&1 || { echo "ERROR: 'docker' is required but not found on PATH." >&2; exit 1; }

for f in az04_codec.c az04_card.c Makefile; do
    [ -f "$SRC_DIR/$f" ] || { echo "ERROR: expected source file missing: $SRC_DIR/$f" >&2; exit 1; }
done

mkdir -p "$REPO_ROOT/build"
# shellcheck source=build_job.sh
. "$REPO_ROOT/scripts/build_scripts/build_job.sh"
build_job_init
trap 'build_job_finish $?' EXIT
STAGE="$(build_tmp -d az04)"

echo "Building az04-audio kernel modules..."

INNER_SCRIPT="$(build_tmp az04-inner)"


cat > "$INNER_SCRIPT" <<'DOCKER_SCRIPT'
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq linux-image-arm64 linux-headers-arm64 build-essential >/dev/null 2>&1

KVER=$(ls /lib/modules/)
echo "Kernel version: $KVER"

echo "--- building az04_codec.ko + az04_card.ko ---"
mkdir /tmp/az04
cd /tmp/az04
cp /src/Makefile /src/*.c .
make KDIR="/lib/modules/$KVER/build"

echo "--- copying dependency modules (not this project's code) ---"
SOC_DIR="/lib/modules/$KVER/kernel/sound/soc"
CORE_DIR="/lib/modules/$KVER/kernel/sound/core"
for pair in "$SOC_DIR/snd-soc-core.ko.xz:snd-soc-core.ko" \
            "$CORE_DIR/snd-pcm-dmaengine.ko.xz:snd-pcm-dmaengine.ko" \
            "$CORE_DIR/snd-compress.ko.xz:snd-compress.ko"; do
    src="${pair%%:*}"
    name="${pair##*:}"
    if [ ! -f "$src" ]; then
        echo "ERROR: expected vendor module missing: $src (Debian trixie's kernel package layout may have changed)" >&2
        exit 1
    fi
    xz -dc "$src" > "/out/$name"
done

cp az04_codec.ko az04_card.ko /out/

echo "--- verifying vermagic matches across all modules ---"
for ko in /out/az04_codec.ko /out/az04_card.ko /out/snd-soc-core.ko /out/snd-pcm-dmaengine.ko /out/snd-compress.ko; do
    vermagic=$(modinfo -F vermagic "$ko" | awk '{print $1}')
    echo "  $(basename "$ko"): $vermagic"
    if [ "$vermagic" != "$KVER" ]; then
        echo "ERROR: $ko vermagic ($vermagic) doesn't match kernel ($KVER)" >&2
        exit 1
    fi
done
DOCKER_SCRIPT

IMAGE="$(build_image linux/arm64 debian:trixie)"
build_docker_run az04 --rm --platform linux/arm64 \
    -v "$SRC_DIR:/src:ro" \
    -v "$STAGE:/out" \
    -v "$INNER_SCRIPT:/inner.sh:ro" \
    "$IMAGE" bash /inner.sh

for f in az04_codec.ko az04_card.ko snd-soc-core.ko snd-pcm-dmaengine.ko snd-compress.ko; do
    [ -s "$STAGE/$f" ] || { echo "FAILED: expected output missing or empty: $f" >&2; exit 1; }
done
build_publish_dir "$STAGE" "$OUT_DIR" 1 az04_card.ko
echo "Built modules in $OUT_DIR"
echo "Deployment into an already-booted guest: shims/rk3588/az04-audio/README.md"
