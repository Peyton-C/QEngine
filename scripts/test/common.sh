# shellcheck shell=bash
# Sourced by the test scripts. Paths come from where the checkout is, so the
# same scripts run on the Mac and on a test host that holds a copy of scripts/.
TEST_SCRIPTS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$TEST_SCRIPTS/../.." && pwd)"
# Captures, logs, screenshots and tone images. Under build/, so never tracked.
OUT="${QENGINE_TEST_DIR:-$ROOT/build/test}"
SERIAL_PORT="${SERIAL_PORT:-4575}"
MONITOR_PORT="${MONITOR_PORT:-4576}"
mkdir -p "$OUT"
# The key guest() logs in with, made on first use. sshd.sh puts its .pub in the
# guest under /run, and deploy.sh copies it to the test host with the images.
KEY="${QENGINE_TEST_KEY:-$OUT/guest_key}"
[ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N "" -C qengine-test -f "$KEY"

# guest PORT command... : run a command in the guest over its forwarded ssh port.
guest() {
    local p=$1; shift
    ssh -q -p "$p" -i "$KEY" -o IdentitiesOnly=yes -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o ConnectTimeout=8 root@localhost "$@"
}

# instance_var NAME VAR : read one setting from an instance's instance.env.
instance_var() {
    grep "^$2=" "$ROOT/build/instances/$1/instance.env" | cut -d= -f2-
}

# vnc HOST::PORT args... : vncdo, asking for 32-bit pixels. Qt's VNC server in
# Legacy Engine (Qt 5.9 and 5.12, Prime 4 1.3.3 and 1.4.1) segfaults when a
# client keeps the pixel format it announces: every time on the first capture
# after a cold boot, whatever the cursor settings. It also segfaults when a
# client that never took the cursor disconnects; vncdo takes it unless told
# --cursor server, and --nocursor only keeps it out of captures. Decoding the
# announced format is also what swapped red and blue.
vnc() {
    local srv=$1; shift
    uv run -q --with vncdotool vncdo --nocursor --pixel-format bgrx8888 -s "$srv" "$@"
}
