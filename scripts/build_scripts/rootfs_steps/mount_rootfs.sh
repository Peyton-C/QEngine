# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Attach the image to a loop device and mount it, and take both down again.
#
#   mount_rootfs <image path> <mount point> [mount options] [losetup arguments]
#   unmount_rootfs <mount point>
#
# Two builds can be in here at once, each in its own container but sharing the
# kernel's loop devices, which is the Docker VM's on macOS. So:
#
#   losetup -f only names the next free device; another container can attach it
#   before this one does, and losetup then fails. Retried with a fresh name.
#
#   The node may not exist in this container's /dev. losetup -f asks
#   /dev/loop-control, which answers with a number above anything present on a host
#   with many loops already taken (snap mounts hold dozens), and losetup then fails
#   with "No such file or directory". Created here; loop is major 7.
#
#   A container killed while it holds a plain losetup leaves the device attached
#   to the image for good. So once mounted, the device is detached at once, which
#   for a device in use sets autoclear: the kernel frees it when the mount goes,
#   by unmount_rootfs or by the container's mount namespace ending.
#
# The options and arguments are for a filesystem that is not the whole image or is
# only to be read: clean_override.sh gives a partition's offset and size, and for its
# first look ro,noload with losetup's -r.
#
# When the build's directory is mounted at /qengine-build, the device, its
# backing file's inode and device, and the mount are appended to its
# events.jsonl as they are made, so cancel_build.sh can tell this build's loop
# device from another's.

_rootfs_note() {
    [ -d /qengine-build ] || return 0
    _rn="{\"time\":\"$(date -u +%Y-%m-%dT%H:%M:%SZ)\",\"kind\":\"$1\""
    shift
    for _rkv in "$@"; do
        _rn="$_rn,\"${_rkv%%=*}\":\"${_rkv#*=}\""
    done
    printf '%s}\n' "$_rn" >> /qengine-build/events.jsonl
}

mount_rootfs() {
    _img="$1"
    _mnt="$2"
    _mnt_opts="${3:-}"
    _loop_args="${4:-}"
    ROOTFS_LOOP=""
    for _try in 1 2 3 4 5 6 7 8 9 10; do
        _loop="$(losetup -f)"
        [ -e "$_loop" ] || mknod "$_loop" b 7 "${_loop##*/loop}" 2>/dev/null || true
        # shellcheck disable=SC2086
        if losetup $_loop_args "$_loop" "$_img" 2>/dev/null; then
            ROOTFS_LOOP="$_loop"
            break
        fi
        sleep "0.$((RANDOM % 9 + 1))"
    done
    [ -n "$ROOTFS_LOOP" ] || { echo "ERROR: no free loop device for $_img." >&2; return 1; }
    # Read back from the kernel rather than assumed, so cancel_build.sh compares
    # like with like.
    # shellcheck disable=SC2046
    set -- $(losetup -n -O BACK-INO,BACK-MAJ:MIN,BACK-FILE "$ROOTFS_LOOP")
    ROOTFS_LOOP_ID="device=$ROOTFS_LOOP inode=$1 majmin=$2 backing=$3"
    # shellcheck disable=SC2086
    _rootfs_note loop $ROOTFS_LOOP_ID
    mkdir -p "$_mnt"
    # extents/64bit are ext4 features even though `file` labels this ext2
    # (no journal) — mount as ext4 so the kernel driver understands them.
    if ! mount -t ext4 ${_mnt_opts:+-o "$_mnt_opts"} "$ROOTFS_LOOP" "$_mnt"; then
        losetup -d "$ROOTFS_LOOP" || true
        # shellcheck disable=SC2086
        _rootfs_note loop_released $ROOTFS_LOOP_ID
        return 1
    fi
    _rootfs_note mount target="$_mnt" device="$ROOTFS_LOOP"
    losetup -d "$ROOTFS_LOOP"
}

unmount_rootfs() {
    _mnt="$1"
    mountpoint -q "$_mnt" || return 0
    sync
    umount "$_mnt"
    _rootfs_note mount_released target="$_mnt" device="$ROOTFS_LOOP"
    # Autoclear runs after the last close, asynchronously on recent kernels, and the
    # number may be reused by another build the moment it is free.
    # Left unrecorded if it never goes, so cancel_build.sh still looks for it.
    # shellcheck disable=SC2046
    for _i in $(seq 50); do
        set -- $(losetup -n -O BACK-INO,BACK-MAJ:MIN,BACK-FILE "$ROOTFS_LOOP" 2>/dev/null)
        if [ "device=$ROOTFS_LOOP inode=${1:-} majmin=${2:-} backing=${3:-}" != "$ROOTFS_LOOP_ID" ]; then
            # shellcheck disable=SC2086
            _rootfs_note loop_released $ROOTFS_LOOP_ID
            return 0
        fi
        sleep 0.1
    done
    echo "WARNING: $ROOTFS_LOOP is still attached to $_mnt's image after unmounting." >&2
}
