#!/bin/bash
# sshd.sh : start sshd in the booted guest from its serial console, so the other
# scripts can reach it with guest().
#
# Engine OS ships sshd disabled and root without a password login over ssh, so
# the key goes to /run, as docs/REMOTE_ACCESS.md describes, and nothing is
# written into the rootfs.
set -eu
source "$(dirname "$0")/common.sh"
pub=$(cat "$KEY.pub")
# MPC Sample 1.4 turns the wired interface off at application startup.
# Only re-enable the QEMU user network when the caller requests guest SSH.
network=""
if [ "${QENGINE_PRODUCT:-}" = AC50 ]; then
    # shellcheck disable=SC2016 # Expanded by the guest shell.
    network='for n in /sys/class/net/en* /sys/class/net/eth*; do [ -e "$n" ] || continue; ip link set "${n##*/}" up; ip addr replace 10.0.2.15/24 dev "${n##*/}"; break; done; '
fi
runtime=${QENGINE_RUNTIME:-"$OUT/${1:?pass an instance name}.run"}
runtime=$(cd "$runtime" && pwd -P)
# Classic rootfs (4.3.x) ship no host keys, so one is made under /run when
# /etc/ssh has none.
python3 "$TEST_SCRIPTS/serial.py" "$runtime/serial" "${network}echo '$pub' > /run/qengine_authorized_keys; hk=; ls /etc/ssh/ssh_host_*_key >/dev/null 2>&1 || { [ -f /run/qengine_hostkey ] || ssh-keygen -q -t ed25519 -N '' -f /run/qengine_hostkey; hk='-h /run/qengine_hostkey'; }; systemctl stop sshd 2>/dev/null; mkdir -p /run/sshd; /usr/sbin/sshd \$hk -o AuthorizedKeysFile=/run/qengine_authorized_keys && echo sshd started" 30
