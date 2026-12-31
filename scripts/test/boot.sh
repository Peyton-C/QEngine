#!/bin/bash
# boot.sh NAME [LABEL] : start a detached guest and publish its sockets
# only once QEMU owns them. A rejected launch must leave the live run alone.
set -eu
source "$(dirname "$0")/common.sh"
name=$1
wav="$OUT/${2:-$1}.wav"
run=$(mktemp -d /tmp/qengine.XXXXXXXX)
cd "$ROOT"
QENGINE_RUNTIME="$run" AUDIODEV_BACKEND="wav,path=$wav" \
    nohup scripts/qemu/run_instance.sh --name "$name" --display vnc --no-gl \
    > "$run/qemu.log" 2>&1 < /dev/null &
pid=$!
# QEMU feature probes and dumpe2fs can take over ten seconds on a Pi 400.
for ((i=0; i<600; i++)); do
    kill -0 "$pid" 2>/dev/null || break
    if [ -S "$run/qmp" ] && [ -S "$run/serial" ]; then
        ln -sfn "$run" "$OUT/$name.run"
        cat "$run/qemu.log"
        echo "capture: $wav"
        echo "console and QMP: $run"
        exit 0
    fi
    sleep 0.1
done
kill "$pid" 2>/dev/null || true
cat "$run/qemu.log" >&2
rm -rf "$run"
exit 1
