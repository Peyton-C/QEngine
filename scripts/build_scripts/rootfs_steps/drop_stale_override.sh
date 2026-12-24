# shellcheck shell=bash
# Sourced by clean_override.sh's privileged container, not executed on its own.
#
# Finds, in a kept RK3288 data disk, the drop-in QEngine wrote for MPC's unit before
# it was called 10-qengine.conf, and removes it when it holds nothing else's.
#
#   drop_stale_override <data mount point> look|remove
#
# On RK3288 /etc is an overlay whose upper layer is /data/system/etc/overlay, on the
# disk --force keeps. An override.conf edited in the guest has a copy there, which
# hides nothing of the new rootfs but sorts after its 10-qengine.conf, so the build's
# LD_PRELOAD and settings lose to those of the build that wrote the copy.
#
# Prints a line for each it finds, "stale UNIT" for one that is only QEngine's,
# "foreign UNIT" for any other, "needed UNIT" for one that is all the unit has of
# QEngine's and "removed UNIT" for one it removed. A copy counts
# as QEngine's when every line is literally one build_mpc_rootfs.sh has written in
# such a file on armhf, and the lines are listed here alone. They are not patterns:
# ALSASHIM_BUFFER_SCALE=4 or a library added to LD_PRELOAD is somebody's change,
# which a rebuild does not throw away. A missing line is no change, since
# 10-qengine.conf has them all and a drop-in takes nothing back by leaving it out.
_stale_override_lines() {
    cat <<'LINES'

[Service]
[Unit]
Environment=LD_PRELOAD=/root/dtshim.so
Environment=LD_PRELOAD=/root/dtshim.so:/root/mpcsurface.so
Environment=LD_PRELOAD=/root/dtshim.so:/root/mpcsurface.so:/root/alsashim.so
Environment=ALSASHIM_AS=off ALSASHIM_NOPLUG=1 ALSASHIM_BUFFER_SCALE=1 ALSASHIM_MIDI_CARD=-1
Environment=ALSASHIM_CUE_PCM=plughw:Intel ALSASHIM_CUE_CHANNEL=1
Environment=ALSASHIM_CUE_PCM=plughw:SoundCard ALSASHIM_CUE_CHANNEL=1
Environment=ALSASHIM_CUE_PCM=plughw:SoundCard ALSASHIM_CUE_CHANNEL=1 ALSASHIM_MAIN_PCM=default
Environment=ALSASHIM_CUE_PCM=plughw:0 ALSASHIM_CUE_CHANNEL=1
Environment=ALSASHIM_CUE_PCM=plughw:0 ALSASHIM_CUE_CHANNEL=1 ALSASHIM_MAIN_PCM=default
Wants=qengine-mpc-audio.service
After=qengine-mpc-audio.service
LINES
}

# The units build_mpc_rootfs.sh starts an armhf application from: MPC 3.x and Force,
# MPC 2.x, and the drum module. An instance rebuilt from 2.x to 3.x has the old one's.
_STALE_OVERRIDE_UNITS="acvs.service inmusic-mpc.service alesis-drummodule.service"

# Whether the guest removed the directory and made it again, which hides what the
# rootfs has in it. tar reads the attribute, as the container has no getfattr. Its
# output is read to the end: grep -q would end tar with SIGPIPE under pipefail.
_overlay_opaque() {
    tar --xattrs --xattrs-include=trusted.overlay.opaque --no-recursion -cf - -C "$1" . 2>/dev/null |
        grep -a 'trusted\.overlay\.opaque=y' >/dev/null
}

drop_stale_override() {
    _data="$1"
    for _unit in $_STALE_OVERRIDE_UNITS; do
        # The guest wrote these directories and this runs as root outside it, so no
        # link is followed on the way to a file that may be removed.
        _dir="$_data" _hidden=0
        for _part in system etc overlay systemd system "$_unit.d"; do
            _dir="$_dir/$_part"
            if [ -L "$_dir" ] || [ ! -d "$_dir" ]; then _dir=""; break; fi
            if _overlay_opaque "$_dir"; then _hidden=1; fi
        done
        [ -n "$_dir" ] || continue
        # A deletion in an overlay is a character device, and is what is wanted.
        # An empty file sets nothing.
        _file="$_dir/override.conf"
        if [ -L "$_file" ] || [ ! -f "$_file" ] || [ ! -s "$_file" ]; then continue; fi

        # Not `if grep`: a grep that failed would read as a file with no other line.
        _other=0
        grep -qvxF -f <(_stale_override_lines) "$_file" || _other=$?
        case "$_other" in
            0) echo "foreign $_unit"; continue ;;
            1) ;;
            *) echo "ERROR: could not read $_file." >&2; return 1 ;;
        esac
        # Where the guest removed the rootfs's drop-in, this file is all the unit has
        # of QEngine's sound and shims.
        if [ "$_hidden" = 1 ] || [ -c "$_dir/10-qengine.conf" ]; then echo "needed $_unit"; continue; fi
        if [ "$2" = remove ]; then
            rm -f "$_file"
            echo "removed $_unit"
        else
            echo "stale $_unit"
        fi
    done
}
