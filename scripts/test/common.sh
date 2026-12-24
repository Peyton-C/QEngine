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

# vnc_tunnel HOST PORT : forward a free loopback port here to PORT on HOST's
# loopback, set TUNNEL_PORT to it, and return once ssh listens. It takes the
# script's EXIT trap, which closes the tunnel however the script ends.
#
# ssh says itself when it listens, through LocalCommand, which it runs after it
# has bound the forward. Connecting to find out would reach the guest, and
# Legacy Engine's VNC server crashes on a client that leaves without having taken
# the cursor (see vnc below). A port found in use could be another process's.
#
# ControlPath=none because a master of the user's would hold the forward itself,
# and keep it after this ssh is gone.
TUNNEL_PORT=; TUNNEL_PID=; TUNNEL_DIR=
vnc_tunnel() {
    local host=$1 port=$2 waited=0
    case "$host" in
        "" | -*) echo "ERROR: '$host' is not an ssh destination." >&2; return 1 ;;
    esac
    trap close_tunnel EXIT
    TUNNEL_DIR=$(mktemp -d "${TMPDIR:-/tmp}/qengine-tunnel.XXXXXX") || return 1
    TUNNEL_PORT=$(python3 -c 'import socket
s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])') || return 1
    ssh -N -o ExitOnForwardFailure=yes -o ClearAllForwardings=no \
        -o ControlMaster=no -o ControlPath=none \
        -o PermitLocalCommand=yes -o "LocalCommand=touch '$TUNNEL_DIR/listening'" \
        -L "127.0.0.1:$TUNNEL_PORT:127.0.0.1:$port" -- "$host" < /dev/null &
    TUNNEL_PID=$!
    while [ ! -e "$TUNNEL_DIR/listening" ]; do
        if ! kill -0 "$TUNNEL_PID" 2> /dev/null; then
            # Its own LocalForward lines for the host count too, and cannot be left
            # out of an ssh that has a -L.
            echo "ERROR: ssh to $host ended before the VNC tunnel was up. A LocalForward for it in your ssh config whose port is in use does that." >&2; return 1
        fi
        if [ "$waited" -ge 300 ]; then
            echo "ERROR: no VNC tunnel to $host after 60 s." >&2; return 1
        fi
        waited=$((waited + 1)); sleep 0.2
    done
}
close_tunnel() {
    if [ -n "$TUNNEL_PID" ]; then
        kill "$TUNNEL_PID" 2> /dev/null || true
        wait "$TUNNEL_PID" 2> /dev/null || true
        TUNNEL_PID=
    fi
    [ -z "$TUNNEL_DIR" ] || rm -rf "$TUNNEL_DIR"
    TUNNEL_DIR=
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
