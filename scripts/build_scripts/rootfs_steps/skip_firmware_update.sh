# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Makes Engine skip the control-surface firmware check by adding
# -skipFirmwareUpdate to its invocation in /usr/Engine/Scripts/engine.
#
#   skip_firmware_update [rootfs mount point]    (default /mnt/rootfs)
#
# Guest-facing and architecture-independent: it edits one shell script inside the
# mounted rootfs and knows nothing about shims, device codes or the CPU. That is
# what makes it shareable, where most of the builders' other steps are not --
# they differ by architecture, shim name or service name. Kept beside
# extract_rootfs.sh, and for the same reason: both builders needed it, so a copy
# in each would be a copy to keep in sync.
#
# Engine compares the revision bytes the control surface reports in its device
# inquiry against /usr/Engine/Firmware/<CODE> Controller/firmware.json on every
# boot, and on any difference quits with UpdateFirmware and hands off to
# /usr/Engine/FirmwareUpdater. Under emulation that hand-off can never finish:
# the surface is midisurface, a userspace MIDI client with no flashable MCU
# behind it, so the updater times out and engine.service restarts straight back
# into the same check. The guest never reaches the UI.
#
# Answering the check honestly was tried and abandoned -- midisurface used to
# read firmware.json and echo the version back, and no longer does. It is not
# one version but a tree of them: KnownDevices.vfsb declares sub-boards per
# product (JP08 and JP14 carry AdditionalDevices "<CODE> Motor,37,784"), and
# Engine reads each board's version from a different *offset into the same
# inquiry reply* -- byte 37 for the motor where the controller is byte 11 -- in
# one of two encodings chosen per product. Every board that still mismatched
# would then need the flash protocol answered as well, ack by ack. The flag is
# one word and covers all of it.
#
# It is a real QCommandLineOption, not a debug leftover: Engine tests it at the
# top of its per-device "does this need an update?" function and returns "no"
# before firmware.json is read, so the version path never reaches
# quitAndStartFirmwareUpdate(). Confirmed by reading Engine 2.4.0, 3.4.0, 4.3.4
# and 5.0.4; absent from 1.x, whose legacy builder path omits this step.
#
# Not covered: the separate DFU-mode path, which fires only when dfu-util -l
# lists a device. Nothing we present is a USB DFU device.
skip_firmware_update() {
    _rootfs="${1:-/mnt/rootfs}"
    _launcher="$_rootfs/usr/Engine/Scripts/engine"

    echo "--- making Engine skip control-surface firmware updates ---"
    [ -f "$_launcher" ] || {
        echo "ERROR: no /usr/Engine/Scripts/engine in this rootfs." >&2; return 1; }
    [ -f "$_launcher.stock" ] || cp -a "$_launcher" "$_launcher.stock"

    # Every line that runs Engine, as the stock launchers do or as a launcher
    # from an overlay might: the path at the start of the line, in either
    # quotes or none, after exec or not. Done is the flag as the first
    # argument; a comment or a later word that mentions it does not count.
    _q="[\"']?"
    _inv="^[[:space:]]*(exec[[:space:]]+)?$_q/usr/Engine/Engine${_q}([[:space:]]|\$)"
    _done="^[[:space:]]*(exec[[:space:]]+)?$_q/usr/Engine/Engine${_q}[[:space:]]+-skipFirmwareUpdate([[:space:]]|\$)"
    if ! grep -Eq "$_inv" "$_launcher"; then
        echo "ERROR: no line in $_launcher runs /usr/Engine/Engine;" >&2
        echo "       a launcher that starts Engine some other way needs this step taught it." >&2
        return 1
    fi
    # Idempotent: these builders get re-run against an already-built rootfs,
    # and a line that already passes the flag is left alone. Written beside
    # and moved over, keeping the script's mode.
    awk -v inv="$_inv" -v done="$_done" '
        $0 ~ inv && $0 !~ done {
            match($0, /^[[:space:]]*(exec[[:space:]]+)?["'"'"']?\/usr\/Engine\/Engine["'"'"']?/)
            $0 = substr($0, 1, RLENGTH) " -skipFirmwareUpdate" substr($0, RLENGTH + 1)
        }
        { print }' "$_launcher" > "$_launcher.new"
    cat "$_launcher.new" > "$_launcher"
    rm -f "$_launcher.new"
    if grep -E "$_inv" "$_launcher" | grep -Evq -- "$_done"; then
        echo "ERROR: could not insert -skipFirmwareUpdate into every Engine invocation in $_launcher." >&2
        return 1
    fi
}
