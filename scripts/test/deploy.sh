#!/bin/bash
# deploy.sh HOST NAME : build the matching headless CLI on the test host,
# then copy an instance, boot it, start guest SSH and attach the tone image.
# Stop the guest before refreshing its disks.
set -eu
source "$(dirname "$0")/common.sh"
host=$1; name=$2; remote="${QENGINE_REMOTE:-qengine}"
[[ $remote =~ ^[a-zA-Z0-9_./-]+$ && $remote != -* && $name =~ ^[a-zA-Z0-9_][a-zA-Z0-9_.-]*$ ]] ||
    { echo "Invalid remote directory or instance name" >&2; exit 1; }
# flock belongs to the open file description. Bash keeps fd 9 open after
# Python exits, including while rsync reads the source disks.
exec 9>>"$ROOT/build/instances/$name/.run.lock"
python3 - <<'PYTHON'
import fcntl
import sys
try:
    fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError:
    sys.exit("Source instance is running, building or being deployed")
PYTHON
[ ! -e "$ROOT/build/instances/$name/.build" ] || { echo "Incomplete source instance" >&2; exit 1; }
kernel=$(instance_var "$name" KERNEL_IMG); initrd=$(instance_var "$name" INITRD_IMG)
port=$(instance_var "$name" SSH_PORT); display=$(instance_var "$name" VNC_DISPLAY)
[[ $port =~ ^[0-9]+$ && $display =~ ^[0-9]+$ ]] ||
    { echo "Invalid SSH port or VNC display" >&2; exit 1; }
[ -s "$OUT/usb.img" ] || { echo "Run scripts/test/make_tones.sh first" >&2; exit 1; }

# Keep host architecture and Qt dependencies out of the disk transfer.
# Running the CLI here also catches a missing runtime library before copying.
ssh "$host" bash -s -- "$remote" "$name" <<'REMOTE'
set -eu
PATH=$PATH:/usr/sbin:/sbin:/opt/homebrew/opt/e2fsprogs/sbin
for tool in rsync cmake c++ python3 ssh scp ssh-keygen dumpe2fs qemu-system-aarch64; do
    command -v "$tool" >/dev/null || { echo "Missing test host prerequisite: $tool" >&2; exit 1; }
done
mkdir -p "$1/build/instances" "$1/build/test"
REMOTE
rsync -a "$ROOT/CMakeLists.txt" "$ROOT/host" "$ROOT/layouts" "$ROOT/scripts" "$host:$remote/"
ssh "$host" bash -s -- "$remote" <<'REMOTE'
set -eu
cd "$1"
cmake -S . -B build/cli -DQENGINE_DESKTOP=OFF
cmake --build build/cli --parallel 2 --target qengine
QENGINE_ROOT=$PWD build/cli/qengine --json list >/dev/null
REMOTE

rsync -a "$kernel" "$kernel.info" "$initrd" "$host:$remote/build/"
# Hex keeps the local prefix a single remote shell word even with spaces.
prefix=$(printf %s "$ROOT" | od -An -tx1 -v | tr -d ' \n')
rsync --rsync-path="python3 $remote/scripts/test/receive.py $prefix" \
    -a --sparse -z --exclude='.run.lock' --exclude='rootstock.store' --exclude='*/' \
    "$ROOT/build/instances/$name/" "$host:$remote/build/instances/$name/"
exec 9>&-
rsync -a "$KEY" "$KEY.pub" "$host:$remote/build/test/"
rsync -a --sparse "$OUT/usb.img" "$host:$remote/build/test/"

ssh "$host" bash -s -- "$remote" "$name" "$port" <<'REMOTE'
set -eu
cd "$1"
QEMU_EXTRA_ARGS=-snapshot scripts/test/boot.sh "$2"
for ((i=0; i<180; ++i)); do
    grep -q 'login:' "build/test/$2.run/console.log" && break
    sleep 1
done
scripts/test/sshd.sh "$2" </dev/null
scripts/test/attach.sh "$3" </dev/null
source scripts/test/common.sh
guest "$3" 'for i in $(seq 1 30); do
    if [ -s "/media/QTEST/Tone 1000 Hz.wav" ] && [ -s "/media/QTEST/Tone 440 Hz.wav" ]; then exit 0; fi
    sleep 1
done
echo "Missing test tones on QTEST" >&2; exit 1' </dev/null
echo "Verified both tones on QTEST"
REMOTE
echo "guest ssh port $port, forward VNC with ssh -N -L 5901:127.0.0.1:$((5900 + display)) $host"
