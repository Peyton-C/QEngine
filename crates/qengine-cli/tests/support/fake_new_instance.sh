#!/bin/bash
# Stands in for new_instance.sh in the CLI's build tests. It takes the same
# options, starts or joins the build job and takes the instance lock with the
# real build_job.sh, handles INT and TERM as new_instance.sh does, and runs two
# containers through the fake docker: a short one for the shims and the
# privileged rootfs one, which attaches and mounts a loop device. The first word
# of the firmware file says how it goes:
#
#   ok [SECONDS]   the privileged container holds its mount SECONDS (0.2), then
#                  the instance is written and renamed into place
#   fail-extract   fails before any container, as an unreadable image does
#   fail-rootfs    fails once the privileged container is done
#
# Its arguments are saved as args in the job directory.
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
# shellcheck source=/dev/null
. "$SCRIPT_DIR/build_job.sh"

ARGS=("$@")
NAME=""
FIRMWARE=""
while [ $# -gt 0 ]; do
    case "$1" in
        --name) NAME="$2"; shift 2 ;;
        --firmware) FIRMWARE="$2"; shift 2 ;;
        --force|--montero|--no-montero|--binwalk|--remove-dependents) shift ;;
        --internal-drive|--no-internal-drive) shift ;;
        *) shift 2 ;;
    esac
done
[ -f "$FIRMWARE" ] || { echo "ERROR: firmware image not found: $FIRMWARE" >&2; exit 1; }

INSTANCE_DIR="$REPO_ROOT/build/instances/$NAME"
mkdir -p "$INSTANCE_DIR"
build_lock_instance "$INSTANCE_DIR"
# Read by build_job_init.
# shellcheck disable=SC2034
BUILD_JOB_PARENT="$REPO_ROOT/build/builds"
build_job_init
WORK="$QENGINE_BUILD_DIR/work"
printf '%s\n' "${ARGS[@]}" > "$QENGINE_BUILD_DIR/args"
finish() {
    if [ "$1" -eq 0 ] || [ "${BUILD_JOB_CLEAN:-}" = 1 ]; then rm -rf "$WORK"; fi
}
trap 'finish $?' EXIT
trap 'build_job_cancel 130' INT
trap 'build_job_cancel 143' TERM

read -r HOW SECONDS_HELD _ < "$FIRMWARE" || true
build_phase probe
if [ "$HOW" = fail-extract ]; then
    echo "ERROR: $FIRMWARE is not a firmware container QEngine reads." >&2
    exit 1
fi
build_phase rootfs
printf 'rootfs %s\n' "$QENGINE_BUILD_ID" > "$WORK/rootfs-$QENGINE_BUILD_ID.img"
IMAGE="$(build_image linux/arm64 debian:bookworm)"
build_run build_docker_run shims --rm --platform linux/arm64 "$IMAGE" sleep 0.1
build_phase rootfs-privileged
IMAGE="$(build_image linux/arm64 debian:bookworm-slim)"
build_run build_docker_run rootfs --rm --privileged -v "$QENGINE_BUILD_DIR:/qengine-build" \
    "$IMAGE" fake-privileged "${SECONDS_HELD:-0.2}" "/out/rootfs-$QENGINE_BUILD_ID.img"
if [ "$HOW" = fail-rootfs ]; then
    echo "ERROR: no MPC application in this rootfs." >&2
    exit 1
fi

build_phase commit
trap '' INT TERM
printf 'BUILD_ID=%s\n' "$QENGINE_BUILD_ID" > "$INSTANCE_DIR/.build"
mv -f "$WORK/rootfs-$QENGINE_BUILD_ID.img" "$INSTANCE_DIR/rootfs.img"
touch "$INSTANCE_DIR/.rootfs.complete"
[ -e "$INSTANCE_DIR/data_disk.img" ] || printf 'disk\n' > "$INSTANCE_DIR/data_disk.img"
[ -e "$INSTANCE_DIR/instance.env" ] || printf 'INSTANCE_NAME=%s\nDEVICE=engine\nARCH=arm64\n' "$NAME" > "$INSTANCE_DIR/instance.env"
rm -f "$INSTANCE_DIR/.build"
build_phase "done"
