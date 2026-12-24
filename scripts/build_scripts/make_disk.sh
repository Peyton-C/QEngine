#!/bin/bash
# Builds the writable disk a guest needs alongside its rootfs. Formatting is handled
# by the guest itself on first boot, so this only lays down the GPT partitions with the
# names and GUIDs the guest's own mount units look for.
#
# Usage: make_disk.sh --family <engine|mpc|internal-sd|drum-content|nvme-user|emmc-content>
#                     [output-path] [--force]
#
# The last four are the exceptions to the above: the Alesis drum modules' content
# storage and the internal drives some MPCs have, which no guest unit formats, so
# all are made with a filesystem on them. See the cases below.
#
# This was two scripts, make_data_disk.sh and make_emmc_disk.sh, differing in 24 lines
# of 216: the partition table and the wording around it. That table is now the
# PARTITIONS array below, one entry per partition, and the old names remain as
# wrappers since BUILD_ARM64.md and BUILD_MPC.md tell readers to run them.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

FAMILY=""
OUT_PATH=""
FORCE=0
while [ $# -gt 0 ]; do
    case "$1" in
        --family) FAMILY="$2"; shift 2 ;;
        --force) FORCE=1; shift ;;
        *) OUT_PATH="$1"; shift ;;
    esac
done

# One entry per partition: "<name>:<start>:<end>:<GUID>". The GUIDs come from the
# guest's own mount units in the extracted rootfs (see docs/BUILDING.md) and must
# match exactly, or systemd never finds the partition.
case "$FAMILY" in
    engine)
        # usr/lib/systemd/system/data.mount and factory.mount on RMZ2, and the same
        # PARTUUIDs on Gen 2 MPC.
        PARTITIONS=(
            "data:1MiB:2049MiB:d6a62570-4c37-4a42-ae77-8f45bcbfda65"
            "factory:2049MiB:100%:f2a055c0-1536-5020-a0c9-3944f89ba52b"
        )
        DEFAULT_NAME="data_disk.img"
        MKFS_SERVICES="az0x-data-mkfs/az0x-factory-mkfs services"
        ;;
    mpc)
        # A single /data partition, bind-mounted to /media/az01-internal.
        PARTITIONS=(
            "az01-internal:1MiB:100%:931ad49d-ad59-0849-833a-9bf00af5b60e"
        )
        DEFAULT_NAME="emmc.img"
        MKFS_SERVICES="az0x-data-mkfs service"
        ;;
    internal-sd)
        # Nothing on the drum module formats this card, so it is made as an ext4
        # filesystem with no partition table. The UUID is what the udev rule
        # build_mpc_rootfs.sh writes finds it by, and must match it. The empty bfd
        # directory is the lower layer the guest's sdcard-bfd.mount overlays, which
        # fails to mount without it.
        PARTITIONS=()
        DEFAULT_NAME="sdcard.img"
        FS_UUID="5d2a1e5c-0a1b-4c2d-9e3f-51d0c0a1e5d0"
        ;;
    drum-content)
        # The Core Drum Module's eMMC content partition, mounted read-only on /content
        # by the guest's content.mount, which names it by PARTUUID, and bound over
        # /sdcard. Its bfd directory is the lower layer of the /sdcard/bfd overlay,
        # which fails to mount without it; the 75 Core kits come from the rootfs's
        # own ldmf-content-update layer. The factory sample library is in no update
        # image, so the partition is otherwise empty and 1.5.2.3 boots regardless.
        PARTITIONS=(
            "content:1MiB:100%:4054a70b-cc6a-4ac8-9a97-2a716b05bbb4"
        )
        DEFAULT_NAME="content.img"
        MKFS_SERVICES=""
        ;;
    nvme-user)
        # The NVMe drive in MPC XL and Live III, whose second partition nvme.mount
        # mounts at /nvme. It is exFAT labelled "MPC User" on the hardware. The first
        # is factory content for /synths, which no update image carries, so the table
        # has a partition 2 alone rather than an empty one posing as that content.
        # nvme.mount names the drive by its PCIe path, which virtio cannot have: the
        # GUID is QEngine's own, for the udev rule rootfs_steps/install_internal_drive.sh
        # writes to find the partition by, and must match it.
        PARTITIONS=()
        PART_GUID="5d2a1e5c-0a1b-4c2d-9e3f-51d0c0a1e5d2"
        DEFAULT_NAME="nvme.img"
        MKFS_SERVICES=""
        ;;
    emmc-content)
        # The eMMC content partition of MPC One, One+ and Key 37, which the vendor's
        # acva-emmc-content-generator mounts at /storage by this PARTUUID. ext4,
        # because acvs-content-resize.service runs fsck.ext4 and resize2fs on it and
        # nothing in the guest formats it.
        PARTITIONS=(
            "acvs-content:1MiB:100%:3857e64c-f4b9-5946-961b-3e20e0089aa1"
        )
        DEFAULT_NAME="emmc_content.img"
        MKFS_SERVICES=""
        ;;
    *)
        echo "ERROR: --family must be 'engine', 'mpc', 'internal-sd', 'drum-content', 'nvme-user' or 'emmc-content' (got '${FAMILY:-}')." >&2
        exit 1 ;;
esac

[ -n "$OUT_PATH" ] || OUT_PATH="$REPO_ROOT/build/$DEFAULT_NAME"

if [ -e "$OUT_PATH" ] && [ "$FORCE" -ne 1 ]; then
    echo "ERROR: $OUT_PATH already exists — refusing to overwrite (pass --force to replace it)." >&2
    exit 1
fi

OUT_DIR="$(cd "$(dirname "$OUT_PATH")" && pwd)"
OUT_NAME="$(basename "$OUT_PATH")"
mkdir -p "$OUT_DIR"

# Nothing here is architecture-specific (parted/sgdisk on an image file), so run
# natively. Pinned explicitly because Docker caches images under a bare tag
# regardless of the platform they were pulled for: once something has pulled
# debian:bookworm-slim for arm64, a bare `docker run` reuses that and runs the
# whole thing emulated for no reason.
# shellcheck source=build_job.sh
. "$(dirname "${BASH_SOURCE[0]}")/build_job.sh"
build_job_init
trap 'build_job_finish $?' EXIT
HOST_PLATFORM="$(build_host_platform)"

if [ "$FAMILY" = internal-sd ]; then
    # mke2fs writes into a plain file and needs no loop device, so the host's own
    # e2fsprogs does, the keg-only brew one on macOS as new_instance.sh finds it.
    MKE2FS="$(command -v mke2fs || echo /opt/homebrew/opt/e2fsprogs/sbin/mke2fs)"
    [ -x "$MKE2FS" ] || { echo "ERROR: mke2fs is required (package e2fsprogs)." >&2; exit 1; }
    _root="$(build_tmp -d sdcard-root)"
    mkdir "$_root/bfd"
    rm -f "$OUT_PATH"
    "$MKE2FS" -q -t ext4 -U "$FS_UUID" -L internal-sd -d "$_root" "$OUT_PATH" 8G
    rm -rf "$_root"
    echo "Built: $OUT_PATH (ext4, UUID $FS_UUID)"
    exit 0
fi

# Build the parted and sgdisk invocations from the table. Generated out here rather
# than looped inside the container script so the container still runs a flat list of
# commands under `set -e`, exactly as it did when the two partition layouts were
# written out by hand.
PARTED_LINES=""
SGDISK_ARGS=""
PART_DESC=""
_n=0
for _part in ${PARTITIONS[@]+"${PARTITIONS[@]}"}; do
    _n=$((_n + 1))
    IFS=':' read -r _name _start _end _guid <<EOF
$_part
EOF
    PARTED_LINES="${PARTED_LINES}parted -s \"\$IMG\" mkpart $_name ext4 $_start $_end 2> >(grep -v udevadm >&2 || true)
"
    SGDISK_ARGS="$SGDISK_ARGS --partition-guid=$_n:$_guid"
    PART_DESC="${PART_DESC:+$PART_DESC, }$_name ($_start-$_end)"
done

# parted numbers partitions from 1 and cannot be told otherwise, so a table that
# starts at 2 is sgdisk's alone. 0700 is Microsoft basic data, as exFAT has.
if [ "$FAMILY" = nvme-user ]; then
    SGDISK_ARGS=" --new=2:2048:0 --typecode=2:0700 --change-name=2:'MPC User' --partition-guid=2:$PART_GUID"
    PART_DESC="partition 2, MPC User (1MiB-100%)"
fi

# These are formatted here, since nothing in the guest does it.
FORMAT_LINES=""
PACKAGES="parted gdisk e2fsprogs"
# Single-quoted on purpose: these lines run in the container, not here.
# shellcheck disable=SC2016
_extent='_start=$(sgdisk -i "$PART" "$IMG" | awk "/First sector/{print \$3}")
_end=$(sgdisk -i "$PART" "$IMG" | awk "/Last sector/{print \$3}")
'
case "$FAMILY" in
    drum-content|emmc-content)
        # mke2fs writes the filesystem at the partition's offset, with what is in
        # /tmp/content in it, drum-content's empty bfd directory.
        if [ "$FAMILY" = drum-content ]; then _label=content _dir=/tmp/content/bfd
        else _label=acvs-content _dir=/tmp/content; fi
        # shellcheck disable=SC2016
        FORMAT_LINES='echo "--- formatting the content partition ext4 ---"
PART=1
mkdir -p '"$_dir"'
'"$_extent"'mke2fs -q -t ext4 -L '"$_label"' -d /tmp/content -E offset=$((_start * 512)) "$IMG" $(( (_end - _start + 1) / 2 ))k
' ;;
    nvme-user)
        # mkfs.exfat has no offset option, and a loop device would need a privileged
        # container. So the filesystem is made in a file of the partition's size and
        # copied to its place, with the holes left as holes in both.
        PACKAGES="$PACKAGES exfatprogs"
        # shellcheck disable=SC2016
        FORMAT_LINES='echo "--- formatting partition 2 exFAT, labelled MPC User ---"
PART=2
'"$_extent"'truncate -s $(( (_end - _start + 1) * 512 )) /tmp/exfat.img
mkfs.exfat -L "MPC User" /tmp/exfat.img >/dev/null
dd if=/tmp/exfat.img of="$IMG" bs=1M seek=$((_start * 512)) oflag=seek_bytes conv=sparse,notrunc status=none
rm -f /tmp/exfat.img
' ;;
esac

INNER_SCRIPT="$(build_tmp make-disk-inner)"

# Written to a real file and mounted in, not piped via stdin — the other
# scripts in this directory found that pattern silently swallows the
# container's stdout under this host's Docker setup.
cat > "$INNER_SCRIPT" <<DOCKER_SCRIPT
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq $PACKAGES >/dev/null 2>&1

IMG=/out/$OUT_NAME
truncate -s 4G "\$IMG"

echo "--- partitioning: GPT, $PART_DESC ---"
# This minimal container has no udev daemon, so parted's post-change
# "udevadm settle" probe logs a harmless "udevadm: not found" each time —
# filtered here since it's noise, not an error (parted's own exit code
# still fails the script via set -e if something actually goes wrong).
parted -s "\$IMG" mklabel gpt 2> >(grep -v udevadm >&2 || true)
${PARTED_LINES}
echo "--- setting partition GUIDs to match the guest's mount units ---"
sgdisk$SGDISK_ARGS "\$IMG" >/dev/null
${FORMAT_LINES}
echo "--- resulting partition table ---"
sgdisk -p "\$IMG"

if [ ! -s "\$IMG" ]; then
    echo "ERROR: output file missing or empty — something failed silently above." >&2
    exit 1
fi

# The image is created in here, so it lands owned by the container's root. QEMU
# opens its disks read-write, so leaving it root-owned makes the VM fail to
# start with "Could not open ...: Permission denied". Hand it back to the user
# who invoked the script.
if [ -n "\${HOST_UID:-}" ] && [ -n "\${HOST_GID:-}" ]; then
    chown "\$HOST_UID:\$HOST_GID" "\$IMG"
fi
DOCKER_SCRIPT

echo "Building $OUT_PATH ..."

IMAGE="$(build_image "$HOST_PLATFORM" debian:bookworm-slim)"
build_docker_run make-disk --rm \
    ${HOST_PLATFORM:+--platform "$HOST_PLATFORM"} \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    -v "$OUT_DIR:/out" \
    -v "$INNER_SCRIPT:/inner.sh:ro" \
    "$IMAGE" bash /inner.sh

if [ ! -s "$OUT_PATH" ]; then
    echo "FAILED: expected output file is missing from $OUT_PATH — see output above for where the container script stopped." >&2
    exit 1
fi

echo ""
echo "Built: $OUT_PATH"
echo ""
if [ -n "$MKFS_SERVICES" ]; then
    echo "The partitions are left unformatted on purpose — the guest's"
    echo "$MKFS_SERVICES mkfs.ext4 them on first boot."
fi
echo "Use this as the data disk when launching QEMU; see docs/BUILDING.md, Disks."
