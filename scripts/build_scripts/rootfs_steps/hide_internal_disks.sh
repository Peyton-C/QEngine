# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Keeps Engine OS's disk service, edisksd, from offering the guest's own virtio
# disks to the app as media drives.
#
#   hide_internal_disks [rootfs mount point] [card]    (default /mnt/rootfs)
#
# edisksd mounts nothing on its own. It publishes every block device udev knows,
# with the udev property EDISKSD_IGNORE as the HintIgnore D-Bus property, and the
# app skips a device carrying it. Engine OS sets it on the device's eMMC in
# /usr/lib/udev/rules.d/90-edisks-<platform>.rules, matched by the SoC's MMC
# controller path (DEVPATH=="*/platform/ff0f0000.dwmmc/*" on RK3288). Under QEMU
# the rootfs and /data are virtio disks, that rule never matches, and Engine puts
# up "Incompatible Format" for each ext4 partition at startup (JP24 5.3.0 shows one
# per partition of rootfs.img and data_disk.img).
#
# Every virtio disk is the device's internal storage, so all of them are marked,
# the way scripts/pi/chroot-up.sh marks the Pi's own SD card. USB sticks attached
# by scripts/test/attach.sh are loop devices and stay visible. The drum module's
# internal SD card is the exception: on the device it sits on ff0c0000.dwmmc,
# which Engine OS does not ignore, so it stays a drive here too, found by the UUID
# make_disk.sh formats it with. So is a drive `qengine start --drive` attaches for
# one run, which is the user's and not the device's: its serial is "qengine-" and a
# digest of the image's path, and no disk of the instance's own has a serial. The
# internal drive an MPC build can have stays ignored, as MPC lists it by its
# devicetree flag.
#
# "card" is for MPC Sample, whose browser has an External page for its card slot
# and nothing else. It takes a drive for the card by edisksd's Media, which edisksd
# reads from ID_DRIVE_FLASH_SD, and a virtio disk has none, so 1.4.0 mounted the
# drive and never showed it. It shows one card, so a second drive can hide the
# first. MPC and Engine list a drive of any kind.
#
# Hiding the disks from udev altogether, by clearing their ID_FS_* properties, also
# stops the dialog, but the guest's own mount units find /data by those properties.
hide_internal_disks() {
    _rootfs="${1:-/mnt/rootfs}"

    echo "--- hiding the guest's virtio disks from edisksd ---"
    mkdir -p "$_rootfs/etc/udev/rules.d"
    # Written whole each time, so a second run leaves the same file.
    cat > "$_rootfs/etc/udev/rules.d/90-qengine-edisks.rules" <<'EOF'
# Written by QEngine: the virtio disks are this device's internal storage, except
# those attached for one run, whose serial starts with qengine-.
SUBSYSTEM=="block", KERNEL=="vd*", ENV{ID_FS_UUID}!="5d2a1e5c-0a1b-4c2d-9e3f-51d0c0a1e5d0", ENV{ID_SERIAL}!="qengine-*", ENV{EDISKSD_IGNORE}="1"
EOF
    [ "${2:-}" = card ] || return 0
    cat >> "$_rootfs/etc/udev/rules.d/90-qengine-edisks.rules" <<'EOF'
# MPC Sample shows a drive only when it is an SD card.
SUBSYSTEM=="block", KERNEL=="vd*", ENV{ID_SERIAL}=="qengine-*", ENV{ID_DRIVE_FLASH_SD}="1"
EOF
}
