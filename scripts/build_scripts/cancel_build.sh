#!/bin/bash
# cancel_build.sh — remove what one build left behind, and only that build.
#
# Usage: cancel_build.sh <build dir>
#
# The build dir is the job directory build_job.sh made, build/builds/<ID> for a
# build new_instance.sh or qengine ran. Run it once nothing of the build is
# still running on the host: new_instance.sh does when it is interrupted, and the
# qengine CLI does after any build that did not succeed. Safe to run again, and
# on a build that left nothing.
#
#   containers  every container labelled org.qengine.build=<ID>, named
#               qengine-<ID>-*, or named in one of the build's cidfiles, is
#               removed with docker rm -f. Killing the privileged container ends
#               its mount namespace, which unmounts the rootfs it had mounted.
#   loops       each loop device the build attached and did not record as
#               released is detached, but only if it is still attached to the
#               same file: same inode, device and file name. Not the whole path:
#               once the container's mount namespace is gone the kernel shows the
#               path from the bind mount's source, /rootfs-<ID>.img rather than
#               /out/rootfs-<ID>.img.
#               mount_rootfs marks its loop for autoclear while mounted, so the
#               kernel normally frees it with the mount; this is for a container
#               killed between attaching and mounting. Loop devices belong to the
#               kernel, the Docker VM's on macOS, so this runs in a privileged
#               container from the image the build itself used.
#
# Prints one JSON line on stdout saying what it removed and what is left, and
# exits 0 only when nothing of the build is left.
set -euo pipefail

DIR="${1:?build dir required}"
DIR="$(cd "$DIR" && pwd)"
[ -s "$DIR/id" ] || { echo "ERROR: $DIR is not a build directory (no id file)." >&2; exit 2; }
QENGINE_BUILD_ID="$(cat "$DIR/id")"
QENGINE_BUILD_DIR="$DIR"
export QENGINE_BUILD_ID QENGINE_BUILD_DIR
case "$QENGINE_BUILD_ID" in
    *[!a-z0-9]*|'') echo "ERROR: $DIR/id does not hold a build ID." >&2; exit 2 ;;
esac
# shellcheck source=build_job.sh
. "$(dirname "${BASH_SOURCE[0]}")/build_job.sh"

report() {
    printf '{"build":"%s","ok":%s,"containers_removed":[%s],"containers_left":[%s],"loops_detached":[%s],"loops_freed":[%s],"loops_left":[%s],"mounts_released":%s,"error":%s}\n' \
        "$QENGINE_BUILD_ID" "$1" "$2" "$3" "$4" "$5" "$6" "$7" "$8"
}

json_list() {
    local out="" x
    for x in "$@"; do out="${out:+$out,}$(_build_json "$x")"; done
    printf '%s' "$out"
}

if ! docker info >/dev/null 2>&1; then
    echo "ERROR: Docker is not reachable, so this build's containers and loop devices cannot be checked." >&2
    report false "" "" "" "" "" false "$(_build_json docker_unreachable)"
    exit 2
fi

# One cleanup of a build at a time: new_instance.sh's own, the supervisor's and
# a `qengine build cancel` can overlap, and two passes over the same loop device
# could otherwise detach it after one had freed it and another build had taken
# its number.
exec 7>>"$DIR/cleanup.lock"
python3 -I -c 'import fcntl; fcntl.flock(7, fcntl.LOCK_EX)'

### containers ################################################################
# Every query fails closed: a listing or inspect that errors counts as something
# still there, never as nothing left. ours() runs in a command substitution, so
# its failure is its status.
docker_error=""
ours() {
    local by_label by_name f
    by_label="$(docker ps -aq --filter "label=org.qengine.build=$QENGINE_BUILD_ID")" || return 1
    by_name="$(docker ps -aq --filter "name=^qengine-$QENGINE_BUILD_ID-")" || return 1
    {
        printf '%s\n%s\n' "$by_label" "$by_name"
        for f in "$DIR"/containers/*; do
            [ -s "$f" ] && head -c 64 "$f" && echo
        done
    } | grep -E '^[0-9a-f]{12,64}$' | cut -c1-12 | sort -u || true
}

# 0 when Docker knows the container, 1 when it says there is no such
# container, 2 when it cannot say.
known() {
    local out
    if out="$(docker inspect --format '{{.Id}}' "$1" 2>&1)"; then return 0; fi
    # "error: no such object" from Docker 29, "No such container" from older ones;
    # not "no such file or directory", which is a missing daemon socket.
    case "$out" in *[Nn]"o such object"*|*[Nn]"o such container"*) return 1 ;; esac
    docker_error=inspect
    return 2
}

removed=()
# A docker run killed mid-request can still have its container created a moment
# later, so look again until two passes find nothing.
empty=0
for _pass in 1 2 3 4 5 6; do
    live=()
    if ids="$(ours)"; then
        # The cidfiles name containers that --rm may already have removed;
        # only what Docker still knows counts.
        for id in $ids; do
            if known "$id"; then live+=("$id"); elif [ $? -eq 2 ]; then live+=("$id"); fi
        done
    else
        docker_error="ps"
        live=(unknown)
    fi
    if [ "${#live[@]}" -eq 0 ]; then
        empty=$((empty + 1))
        [ "$empty" -ge 2 ] && break
    else
        empty=0
        if [ "${live[0]}" != unknown ]; then
            docker rm -f "${live[@]}" >/dev/null 2>&1 || true
            removed+=("${live[@]}")
        fi
    fi
    sleep 1
done
left=()
if ids="$(ours)"; then
    for id in $ids; do
        if known "$id" || [ $? -eq 2 ]; then left+=("$id"); fi
    done
else
    docker_error="ps"
    left+=(unknown)
fi
# Removed then found again would be counted twice; only what went counts.
gone=()
for id in ${removed[@]+"${removed[@]}"}; do
    case " ${left[*]-} ${gone[*]-} " in *" $id "*) ;; *) gone+=("$id") ;; esac
done
removed=(${gone[@]+"${gone[@]}"})

### loop devices ##############################################################
# Attached and never recorded as released: "device inode maj:min backing".
loops="$(python3 -I - "$DIR/events.jsonl" <<'PY'
import json, sys
attached = {}
try:
    lines = open(sys.argv[1]).read().splitlines()
except FileNotFoundError:
    lines = []
for line in lines:
    try:
        e = json.loads(line)
    except ValueError:
        continue
    key = (e.get("device", ""), e.get("inode", ""), e.get("majmin", ""), e.get("backing", ""))
    if e.get("kind") == "loop":
        attached[key] = True
    elif e.get("kind") == "loop_released":
        attached.pop(key, None)
for (dev, ino, mm, back) in attached:
    if dev.startswith("/dev/loop") and dev[9:].isdigit() and " " not in back:
        print(dev, ino, mm, back)
PY
)"
# Whether the build reached its privileged container, the only one that
# attaches loop devices. One killed between losetup and recording the device
# left no record; it is found by its backing file instead, which new_instance.sh
# names rootfs-<ID>.img.
privileged=0
grep -q '"step":"rootfs"' "$DIR/events.jsonl" 2>/dev/null && privileged=1
mounts_released=true
detached=()
freed=()
loops_left=()
if [ -n "$loops" ] || [ "$privileged" = 1 ]; then
    # The image the privileged container ran, already here; any copy of the
    # host's bookworm-slim has losetup.
    image="$(python3 -I - "$DIR/events.jsonl" <<'PY'
import json, sys
found = ""
for line in open(sys.argv[1]).read().splitlines():
    try:
        e = json.loads(line)
    except ValueError:
        continue
    if e.get("kind") == "image" and e.get("ref", "").startswith("debian:bookworm-slim"):
        found = e.get("id", "")
print(found)
PY
)"
    platform="$(build_host_platform)"
    [ -n "$image" ] || image="$(build_image "$platform" debian:bookworm-slim)" || image=""
    # A device set to autoclear is never detached here: the kernel frees it
    # when its mount goes, which happened with the container, and once free its
    # number can be another build's. Only one without autoclear, which nothing
    # but this can free and which stays this build's until it does, is
    # detached. Named and labelled apart from the build's own containers, so the
    # pass above cannot remove it.
    out=""
    [ -z "$image" ] || out="$(docker run --rm --privileged ${platform:+--platform "$platform"} \
        --name "qengine-cleanup-$QENGINE_BUILD_ID-$$" --label "org.qengine.cleanup=$QENGINE_BUILD_ID" \
        -e LOOPS="$loops" -e BUILD="$QENGINE_BUILD_ID" "$image" bash -c '
        set -u
        # Unrecorded devices backed by this build'"'"'s rootfs-<ID>.img.
        for b in /sys/block/loop*/loop/backing_file; do
            [ -e "$b" ] || continue
            case "$(cat "$b" 2>/dev/null)" in
                */rootfs-"$BUILD".img)
                    d=/dev/${b#/sys/block/}; d=${d%%/loop/backing_file}
                    [ -e "$d" ] || mknod "$d" b 7 "${d#/dev/loop}" 2>/dev/null || true
                    set -- $(losetup -n -O BACK-INO,BACK-MAJ:MIN,BACK-FILE "$d" 2>/dev/null)
                    # Read again from losetup, and still this build'"'"'s file: the
                    # device may have been freed and taken between the two reads.
                    if [ $# -eq 3 ] && [ "${3##*/}" = "rootfs-$BUILD.img" ]; then
                        LOOPS="$LOOPS
$d $1 $2 $3"
                    elif [ -e "$b" ] && [ $# -ne 3 ]; then
                        echo "left $d"
                    fi ;;
            esac
        done
        # Once per device, the recorded line first.
        printf "%s\n" "$LOOPS" | awk "!seen[\$1]++" | while read -r dev ino mm back; do
            [ -n "$dev" ] || continue
            n="${dev#/dev/loop}"
            # Not attached at all: free.
            if [ ! -e "/sys/block/loop$n/loop/backing_file" ]; then echo "free $dev"; continue; fi
            [ -e "$dev" ] || mknod "$dev" b 7 "$n" 2>/dev/null || true
            # Prints "same", "other" or nothing when the query fails.
            state() {
                set -- $(losetup -n -O BACK-INO,BACK-MAJ:MIN,AUTOCLEAR,BACK-FILE "$dev" 2>/dev/null)
                if [ $# -ne 4 ]; then
                    [ -e "/sys/block/loop$n/loop/backing_file" ] || echo other
                    return
                fi
                if [ "$1" = "$ino" ] && [ "$2" = "$mm" ] && [ "${4##*/}" = "${back##*/}" ]; then
                    echo "same $3"
                else
                    echo other
                fi
            }
            s="$(state)"
            case "$s" in
                other) echo "free $dev"; continue ;;
                "same 0") losetup -d "$dev" 2>/dev/null || true; result=detached ;;
                "same 1") result=free ;;
                *) echo "left $dev"; continue ;;
            esac
            # Detaching, and autoclear, finish when the last user closes it.
            for _ in $(seq 50); do s="$(state)"; [ "$s" = other ] && break; sleep 0.2; done
            if [ "$s" = other ]; then echo "$result $dev"; else echo "left $dev"; fi
        done
        echo checked
    ')" || out=""
    # free: no longer attached to this build's file, which for a device the
    # kernel freed with the mount is the usual case.
    while read -r what dev; do
        case "$what" in
            detached) detached+=("$dev") ;;
            free) freed+=("$dev") ;;
            left) loops_left+=("$dev") ;;
        esac
    done <<EOF
$out
EOF
    if [ -z "$out" ] && [ -n "$loops" ]; then
        # The check itself failed; nothing can be said about the loops.
        while read -r dev _; do loops_left+=("$dev"); done <<EOF
$loops
EOF
    fi
    # Without the helper's last line nothing can be said of unrecorded devices.
    case "$out" in *checked) ;; *) docker_error="${docker_error:-run (loop check)}" ;; esac
fi
# Mounts live in the privileged container's mount namespace and end with it.
[ "${#left[@]}" -eq 0 ] || mounts_released=false

# Recorded with the same fields the attach was, so inspect pairs them.
for d in ${detached[@]+"${detached[@]}"} ${freed[@]+"${freed[@]}"}; do
    while read -r dev ino mm back; do
        [ "$dev" = "$d" ] || continue
        build_note loop_released device="$dev" inode="$ino" majmin="$mm" backing="$back" by=cancel_build
    done <<EOF
$loops
EOF
done
ok=true
if [ "${#left[@]}" -gt 0 ] || [ "${#loops_left[@]}" -gt 0 ] || [ -n "$docker_error" ]; then ok=false; fi
build_note cleanup ok="$ok" containers_removed="${#removed[@]}" containers_left="${#left[@]}" \
    loops_detached="${#detached[@]}" loops_freed="${#freed[@]}" loops_left="${#loops_left[@]}"
report "$ok" "$(json_list ${removed[@]+"${removed[@]}"})" "$(json_list ${left[@]+"${left[@]}"})" \
    "$(json_list ${detached[@]+"${detached[@]}"})" "$(json_list ${freed[@]+"${freed[@]}"})" \
    "$(json_list ${loops_left[@]+"${loops_left[@]}"})" "$mounts_released" \
    "$([ -n "$docker_error" ] && _build_json "docker $docker_error failed" || echo null)"
[ "$ok" = true ]
