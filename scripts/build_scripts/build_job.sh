# shellcheck shell=bash
# Sourced by new_instance.sh and every script it runs, not executed on its own.
#
# A build job: one ID, one private directory, and a record of every Docker
# container, image and loop device the build allocates, so two builds can run at
# once and one can be cancelled without touching the other.
#
#   build_job_init
#
# The first script of a build to call it starts the job; every script it runs
# finds QENGINE_BUILD_ID and QENGINE_BUILD_DIR in the environment and joins it.
# A job started here lives in /tmp/qengine-build-<ID>, or in
# $BUILD_JOB_PARENT/<ID> when that is set: new_instance.sh sets build/builds,
# beside the instances it builds, so the finished rootfs can be renamed into place. The qengine
# CLI starts the job itself and sets both variables before running
# new_instance.sh.
#
# Before this, every builder staged under fixed-prefix names in /tmp, compiled its
# shims into the shared shims/ tree, ran unnamed containers from a tag another
# build could repoint, and losetup'd inside a container that left the loop device
# attached if it was killed. Any two builds could tread on each other, and a
# cancelled one left work nobody could find.
#
# The directory holds:
#   id                 the build ID
#   work/              every temporary file and directory of the build (build_tmp)
#   containers/        a --cidfile per container, written by Docker on creation
#   events.jsonl       one JSON object per line: phases, images, containers, and
#                      the loop devices and mounts the privileged container makes
#                      (rootfs_steps/mount_rootfs.sh writes those)
#
# Containers are named qengine-<ID>-<step>.<suffix> and labelled
# org.qengine.build=<ID>, so cancel_build.sh can find every one of them whether
# or not the script that started it is still alive.
#
# Written for bash 3.2, which is /bin/bash on macOS.

_BUILD_JOB_DIR_SELF="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

_build_job_new_id() {
    # The alphabet session IDs use. Read a fixed amount rather than piping
    # /dev/urandom into head, which gets tr killed by SIGPIPE under pipefail.
    local _id=""
    while [ "${#_id}" -lt 10 ]; do
        _id="$_id$(head -c 256 /dev/urandom | LC_ALL=C tr -dc 'abcdefghijkmnpqrstuvwxyz23456789')"
    done
    printf '%s\n' "${_id:0:10}"
}

build_job_init() {
    if [ -n "${QENGINE_BUILD_ID:-}" ] && [ -n "${QENGINE_BUILD_DIR:-}" ]; then
        BUILD_JOB_OWNER=0
    else
        QENGINE_BUILD_ID="$(_build_job_new_id)"
        if [ -n "${BUILD_JOB_PARENT:-}" ]; then
            QENGINE_BUILD_DIR="$BUILD_JOB_PARENT/$QENGINE_BUILD_ID"
        else
            QENGINE_BUILD_DIR="/tmp/qengine-build-$QENGINE_BUILD_ID"
        fi
        # Read by the script that sourced this: it finishes the job it started.
        # shellcheck disable=SC2034
        BUILD_JOB_OWNER=1
    fi
    export QENGINE_BUILD_ID QENGINE_BUILD_DIR
    mkdir -p "$QENGINE_BUILD_DIR/work" "$QENGINE_BUILD_DIR/containers"
    [ -s "$QENGINE_BUILD_DIR/id" ] || printf '%s\n' "$QENGINE_BUILD_ID" > "$QENGINE_BUILD_DIR/id"
    # Made here, so a container appending to it cannot leave it owned by root.
    touch "$QENGINE_BUILD_DIR/events.jsonl"
}

# A temporary file, or directory with -d, inside the build's own directory. In
# place of mktemp under /tmp: nothing is shared with another build, and a failed
# build's files stay together where they can be looked at. The name is a prefix.
build_tmp() {
    if [ "$1" = -d ]; then
        mktemp -d "$QENGINE_BUILD_DIR/work/$2.XXXXXX"
    else
        mktemp "$QENGINE_BUILD_DIR/work/$1.XXXXXX"
    fi
}

_build_json() {
    local _s="$1"
    _s="${_s//\\/\\\\}"
    _s="${_s//\"/\\\"}"
    _s="${_s//$'\n'/\\n}"
    _s="${_s//$'\t'/\\t}"
    printf '"%s"' "$_s"
}

# build_note <kind> [key=value]...: one line in events.jsonl. Short lines
# appended with O_APPEND do not interleave, so the containers can write too.
build_note() {
    local _line _kv
    _line="{\"time\":$(_build_json "$(date -u +%Y-%m-%dT%H:%M:%SZ)"),\"kind\":$(_build_json "$1")"
    shift
    for _kv in "$@"; do
        _line="$_line,$(_build_json "${_kv%%=*}"):$(_build_json "${_kv#*=}")"
    done
    printf '%s}\n' "$_line" >> "$QENGINE_BUILD_DIR/events.jsonl"
}

build_phase() {
    build_note phase name="$1"
    echo "=== build $QENGINE_BUILD_ID: $1"
}

_build_containerd_store() {
    if [ -z "${_BUILD_IMAGE_STORE:-}" ]; then
        if docker info --format '{{json .DriverStatus}}' 2>/dev/null | grep -q 'containerd.snapshotter'; then
            _BUILD_IMAGE_STORE=containerd
        else
            _BUILD_IMAGE_STORE=classic
        fi
    fi
    [ "$_BUILD_IMAGE_STORE" = containerd ]
}

# build_image <platform> <reference>: pull the reference for the platform and
# print the image ID to run it by, so a later pull of the same tag, by this build
# or another, cannot change what the build runs.
#
# The ID means different things in Docker's two image stores. In the containerd
# store, Docker Desktop's default, a tag names a multi-platform index whose
# platforms are stored side by side, and the ID is the index's digest: immutable,
# and `docker run --platform` picks the platform from it. In the classic store a
# tag names one platform's image, and a concurrent pull for another architecture
# repoints it, which is why builds used to run one architecture at a time. There
# the ID is that one image, so it is checked against the platform asked for and
# pulled again if another build's pull got in between.
# A pull reaches the registry even when the image is already here, so a
# registry that is briefly unreachable, or answers a request with a spurious
# 401, would fail a build that needed nothing new. Seen on a Fedora 44 host
# whose dockerd picked an IPv6 route that was down. It is tried three times.
_build_pull() {
    local _try
    for _try in 1 2 3; do
        docker pull -q ${1:+--platform "$1"} "$2" >/dev/null && return 0
        [ "$_try" = 3 ] || { echo "    docker pull ${1:+--platform $1 }$2 failed, trying again" >&2; sleep $((_try * 5)); }
    done
    echo "ERROR: docker pull ${1:+--platform $1 }$2 failed." >&2
    return 1
}

build_image() {
    local _platform _ref _want _image _attempt
    _platform="$1"
    _ref="$2"
    _want="${_platform#*/}"
    _want="${_want%%/*}"
    _image=""
    # Explicit returns: this runs in a command substitution, where bash 3.2 does
    # not apply set -e, and a failed pull must not fall back to whatever the tag
    # held before.
    for _attempt in 1 2 3 4 5; do
        _build_pull "$_platform" "$_ref" || return 1
        _image="$(docker image inspect --format '{{.Id}}' "$_ref")" || return 1
        if [ -z "$_platform" ] || _build_containerd_store; then
            break
        fi
        [ "$(docker image inspect --format '{{.Architecture}}' "$_image")" = "$_want" ] && break
        _image=""
        sleep "$_attempt"
    done
    if [ -z "$_image" ]; then
        echo "ERROR: could not pin $_ref for $_platform: the tag kept moving to another platform." >&2
        return 1
    fi
    build_note image platform="$_platform" ref="$_ref" id="$_image"
    printf '%s\n' "$_image"
}

# build_docker_run <step> [docker run arguments]...: docker run, with the
# container named and labelled for this build and its ID written to
# containers/<step>.<suffix> by Docker the moment it exists. The step is a short
# word saying what the container is for. QENGINE_HOST_UID and QENGINE_HOST_GID
# reach the container, which hands what it wrote into the build's directory back
# with them: rootful Docker on Linux would otherwise leave files there the
# user cannot remove.
build_docker_run() {
    local _step _cid _name _status
    _step="$1"
    shift
    _cid="$(mktemp "$QENGINE_BUILD_DIR/containers/$_step.XXXXXX")"
    # Docker refuses a --cidfile that already exists.
    rm -f "$_cid"
    _name="qengine-$QENGINE_BUILD_ID-${_cid##*/}"
    build_note container name="$_name" step="$_step" cidfile="$_cid"
    if docker run --name "$_name" \
        --label "org.qengine.build=$QENGINE_BUILD_ID" --label "org.qengine.step=$_step" \
        --cidfile "$_cid" -e "QENGINE_HOST_UID=$(id -u)" -e "QENGINE_HOST_GID=$(id -g)" "$@"; then
        _status=0
    else
        _status=$?
    fi
    build_note container_released name="$_name" status="$_status"
    return "$_status"
}

# The host's own platform, for containers that work on images rather than
# produce guest binaries. Empty where Docker has no name for it.
build_host_platform() {
    case "$(uname -m)" in
        x86_64|amd64)   printf 'linux/amd64\n' ;;
        aarch64|arm64)  printf 'linux/arm64\n' ;;
        *)              printf '\n' ;;
    esac
}

# build_publish_dir <staged dir> <cache dir> <force> <file>: move a finished
# build into a shared cache in build/, unless the cache already holds a
# complete one, which is one whose <file> exists and is not empty: when two
# builds fill the same cache at once the first to finish keeps its copy and the
# second drops its own, rather than replacing a directory the first may be
# copying from. The check is made here, as late as it can be. With force 1, as
# for --force, the cache is replaced regardless. Whatever was there is renamed
# aside before the new one is renamed in and only then removed, so a cancel
# partway leaves either the old cache or the new one, never half of either.
# From /tmp on another filesystem the new one is copied beside the cache first.
build_publish_dir() {
    if [ "$3" != 1 ] && [ -s "$2/$4" ]; then
        echo "--- $(basename "$2") was finished by another build meanwhile, keeping that one ---"
        rm -rf "$1"
        return 0
    fi
    python3 -I - "$1" "$2" <<'PY'
import errno, os, shutil, sys
src, dst = sys.argv[1], sys.argv[2]
new = "%s.new.%d" % (dst, os.getpid())
old = "%s.old.%d" % (dst, os.getpid())
try:
    os.rename(src, new)
except OSError as e:
    if e.errno != errno.EXDEV:
        raise
    shutil.copytree(src, new, symlinks=True)
    shutil.rmtree(src)
try:
    os.rename(dst, old)
except FileNotFoundError:
    pass
os.rename(new, dst)
shutil.rmtree(old, ignore_errors=True)
PY
}

# build_publish_file <staged file> <cache file>: the same for one file, which a
# rename simply replaces.
build_publish_file() {
    mv -f "$1" "$2.part.$$"
    mv -f "$2.part.$$" "$2"
}

# Whether descriptor $1 is open on file $2 and this process can hold an
# exclusive flock on it, now or already. flock(2) as run_instance.sh's
# `flock -n 9` and the qengine CLI take it, through Python since macOS has no
# flock command. The lock belongs to the open file, so it stays held after
# Python exits, for as long as the descriptor is open here or in a child.
_build_flock() {
    python3 -I -c '
import fcntl, os, sys, time
fd = int(sys.argv[1])
def check():
    try:
        a, b = os.fstat(fd), os.stat(sys.argv[2])
    except OSError:
        sys.exit(2)
    if (a.st_dev, a.st_ino) != (b.st_dev, b.st_ino):
        sys.exit(2)
check()
# Whoever asks whether a lock is held takes it for a moment to find out.
until = time.monotonic() + 0.3
while True:
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        break
    except OSError:
        if time.monotonic() >= until:
            sys.exit(1)
        time.sleep(0.02)
# The instance may have been removed, lock file and all, by whoever held it.
check()
' "$1" "$2"
}

# build_lock_instance <instance dir>: hold the instance's .run.lock for the rest
# of the build, the lock run_instance.sh and qengine sessions take, so an
# instance is never rebuilt while it runs or rebuilt twice at once. The qengine
# CLI takes it before starting new_instance.sh and passes the descriptor down as
# QENGINE_BUILD_LOCK_FD; a build run by hand opens it on descriptor 9.
build_lock_instance() {
    local _lock
    _lock="$1/.run.lock"
    if [ -n "${QENGINE_BUILD_LOCK_FD:-}" ]; then
        case "$QENGINE_BUILD_LOCK_FD" in
            *[!0-9]*|'') echo "ERROR: QENGINE_BUILD_LOCK_FD is not a descriptor." >&2; return 1 ;;
        esac
        if ! _build_flock "$QENGINE_BUILD_LOCK_FD" "$_lock"; then
            echo "ERROR: QENGINE_BUILD_LOCK_FD does not hold $_lock." >&2
            return 1
        fi
        return 0
    fi
    exec 9>>"$_lock"
    if ! _build_flock 9 "$_lock"; then
        echo "ERROR: $(basename "$1") is in use: a session, run_instance.sh or another build holds $_lock." >&2
        return 1
    fi
}

# Every process below $1, deepest first. ps rather than pgrep -P, which differs
# between macOS and procps in what it prints for no match.
_build_descendants() {
    local _kids _k
    _kids="$(ps -A -o pid= -o ppid= | awk -v p="$1" '$2 == p { print $1 }')"
    for _k in $_kids; do
        _build_descendants "$_k"
        printf '%s\n' "$_k"
    done
}

# build_run <command> [args]...: run a command in the background and wait for
# it. Bash runs a trap only once the foreground command returns, and a builder
# waiting on `docker run` may not return for minutes, so anything long runs this
# way to let a cancel act at once. Its status is the command's.
build_run() {
    "$@" &
    _BUILD_CHILD=$!
    wait "$_BUILD_CHILD"
}

# build_job_cancel <exit status>: the INT and TERM handler of the script that
# owns the build's process tree, new_instance.sh. Stops that tree, removes the
# build's running containers, kills the tree, then has cancel_build.sh look
# again for this build's containers and loop devices, and nothing else's. Exits
# with the status given, 130 or 143 by convention. A later signal is ignored, so
# a second Ctrl-C cannot interrupt the cleanup.
#
# The containers go before the tree dies and before cancel_build.sh's own
# checks: a privileged container holds the rootfs mounted for only a second or
# two, and the point of cancelling is that it stops there. Stopping the tree
# first keeps a builder from starting another container meanwhile; one whose
# request was already on its way is caught by cancel_build.sh.
build_job_cancel() {
    local _pass _p _tree _ids
    trap '' INT TERM
    # Nothing here may end the handler early: a failed note on a full disk
    # would otherwise leave the tree stopped and the containers running.
    set +e
    echo "--- cancelling build $QENGINE_BUILD_ID ---" >&2
    build_note phase name=cancelling
    _tree="$(_build_descendants $$)"
    for _p in $_tree; do kill -STOP "$_p" 2>/dev/null || true; done
    _ids="$(docker ps -q --filter "label=org.qengine.build=$QENGINE_BUILD_ID" 2>/dev/null || true)"
    if [ -n "$_ids" ]; then
        # shellcheck disable=SC2086
        docker rm -f $_ids >/dev/null 2>&1 || true
        build_note cancel_removed containers="$(printf '%s' "$_ids" | tr '\n' ' ')"
    fi
    # Twice, for anything a dying parent started between the two looks.
    for _pass in 1 2; do
        for _p in $(_build_descendants $$); do
            kill -KILL "$_p" 2>/dev/null || true
        done
    done
    wait 2>/dev/null || true
    # Read by the caller's EXIT trap, which keeps the workspace when something
    # of the build may still be attached to it.
    # shellcheck disable=SC2034
    if "$_BUILD_JOB_DIR_SELF/cancel_build.sh" "$QENGINE_BUILD_DIR" >&2; then
        BUILD_JOB_CLEAN=1
    else
        BUILD_JOB_CLEAN=0
    fi
    build_note phase name=cancelled
    exit "$1"
}

# build_job_finish <exit status>: the EXIT handler of a script that may have
# started the build itself, a builder run by hand. Its files go if it
# succeeded and stay, with a word saying where, if it did not. A script that
# joined someone else's build leaves that to them.
build_job_finish() {
    [ "${BUILD_JOB_OWNER:-0}" = 1 ] || return 0
    if [ "$1" -eq 0 ]; then
        rm -rf "$QENGINE_BUILD_DIR"
    else
        echo "--- build $QENGINE_BUILD_ID failed; its files are in $QENGINE_BUILD_DIR ---" >&2
    fi
}
