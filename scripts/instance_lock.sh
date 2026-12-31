# shellcheck shell=bash
# Builders keep fd 9 through exec. host/launch.cpp holds the same lock through
# QEMU exit, including for -snapshot.
# macOS has flock(2) but no flock command. Python locks the same open file
# description, so the lock outlives the helper.
lock_instance() {
    exec 9>>"$1/.run.lock"
    if command -v flock >/dev/null; then
        flock -n 9 && return 0
    elif command -v python3 >/dev/null; then
        python3 -I -c '
import fcntl
try:
    fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    raise SystemExit(1)
' && return 0
    else
        echo "ERROR: instance locking requires flock or python3." >&2
        exit 1
    fi
    echo "ERROR: cannot lock $1, already running or building." >&2
    exit 1
}
