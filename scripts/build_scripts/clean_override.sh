#!/bin/bash
# Removes QEngine's old drop-in for MPC's unit from an RK3288 data disk that a
# rebuild kept, when nothing but QEngine wrote it, and names one that has more in it.
# rootfs_steps/drop_stale_override.sh says which file, why it matters after a rebuild
# and how it is told apart.
#
# Usage: clean_override.sh <data disk>
#
# new_instance.sh runs it once a new armhf MPC, Force or drum module rootfs is in the
# instance, by when nothing lies on the disk: writing to it makes layers and snapshots
# over it useless. The disk is mounted read-only first, without replaying its journal,
# so one with nothing to remove is left byte for byte as it was. Only then is it
# mounted for writing, which replays the journal and may bring a later edit with it,
# so the file is read again before it goes.
#
# Exits 0 when there was nothing to do or it was done, printing what it removed on
# stdout and a warning for what it left on stderr. Any other status means the disk
# could not be looked at or changed.
#
# Requires: docker.
set -euo pipefail

SCRIPT_DIR_SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

[ $# -eq 1 ] && [ -f "$1" ] || { echo "Usage: clean_override.sh <data disk>" >&2; exit 1; }
DISK_DIR="$(cd "$(dirname "$1")" && pwd)"
DISK_NAME="$(basename "$1")"

# shellcheck source=build_job.sh
. "$SCRIPT_DIR_SELF/build_job.sh"
build_job_init
trap 'build_job_finish $?' EXIT
HOST_PLATFORM="$(build_host_platform)"

INNER_SCRIPT="$(build_tmp clean-override-inner)"
cat > "$INNER_SCRIPT" <<'DOCKER_SCRIPT'
set -euo pipefail
IMG="/out/$DISK_NAME"
. /steps/mount_rootfs.sh
. /steps/drop_stale_override.sh

# make_disk.sh's az01-internal partition, by the PARTUUID data.mount asks for.
# partx reads the table out of the file, and counts in 512-byte sectors.
offset="" size=""
while read -r start sectors uuid; do
    if [ "${uuid,,}" = 931ad49d-ad59-0849-833a-9bf00af5b60e ]; then
        offset=$((start * 512)) size=$((sectors * 512))
    fi
done <<EOF
$(partx -g -r -o START,SECTORS,UUID "$IMG")
EOF
[ -n "$offset" ] || { echo "ERROR: $DISK_NAME has no az01-internal partition." >&2; exit 1; }
# The guest formats it on its first boot, so there is no filesystem before that.
type="$(blkid -p -O "$offset" -S "$size" -o value -s TYPE "$IMG" || true)"
[ -n "$type" ] || exit 0

# The guest made this filesystem, and it can say in it that an error is to panic the
# kernel that mounts it, which here is the host's.
guest_opts=nodev,nosuid,noexec
trap 'unmount_rootfs /mnt/data || true' EXIT
mount_rootfs "$IMG" /mnt/data "ro,noload,errors=continue,$guest_opts" "-r -o $offset --sizelimit $size"
found="$(drop_stale_override /mnt/data look)"
unmount_rootfs /mnt/data
case "$found" in
    *stale*)
        mount_rootfs "$IMG" /mnt/data "errors=remount-ro,$guest_opts" "-o $offset --sizelimit $size"
        found="$(drop_stale_override /mnt/data remove)"
        unmount_rootfs /mnt/data ;;
esac
printf '%s\n' "$found"
DOCKER_SCRIPT

IMAGE="$(build_image "$HOST_PLATFORM" debian:bookworm-slim)"
FOUND="$(build_docker_run clean-override --rm --privileged \
    ${HOST_PLATFORM:+--platform "$HOST_PLATFORM"} \
    -e DISK_NAME="$DISK_NAME" \
    -v "$DISK_DIR:/out" \
    -v "$SCRIPT_DIR_SELF/rootfs_steps:/steps:ro" \
    -v "$INNER_SCRIPT:/inner.sh:ro" \
    -v "$QENGINE_BUILD_DIR:/qengine-build" \
    "$IMAGE" bash /inner.sh)"

while read -r what unit; do
    file="/etc/systemd/system/$unit.d/override.conf"
    case "$what" in
        removed)
            echo "--- removed $file from $DISK_NAME, an older build's settings for the application ---" ;;
        foreign)
            cat >&2 <<WARNING
WARNING: $DISK_NAME keeps $file, which was edited in the guest
         and overrides this build's shims and settings with those of the build it was
         made from. It is left alone. If open-mpc's addin installer put its library
         in it, remove the file in the guest, restart it and install the addin again.
         Otherwise move your changes to a drop-in of their own and remove the file.
WARNING
            ;;
        needed)
            cat >&2 <<WARNING
WARNING: $DISK_NAME hides this build's own drop-in for $unit, removed in the
         guest, and keeps an older build's $file, which is left alone since the
         application has its shims from nothing else. Delete $DISK_NAME for a guest
         built only from this rootfs.
WARNING
            ;;
    esac
done <<EOF_FOUND
$FOUND
EOF_FOUND
