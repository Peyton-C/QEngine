# shellcheck shell=bash
# Sourced by the rootfs builders' privileged container, not executed on its own.
#
# Lets the guest find the internal drive new_instance.sh attaches, in place of the
# NVMe drive or eMMC partition the model has fitted.
#
#   install_internal_drive <rootfs mount point> <flag>
#   check_internal_drive <rootfs mount point> <flag>
#
# flag is the property under the devicetree's chosen/inmusic, as
# registry/drives.txt has it. The firmware asks for it in two ways. MPC reads it
# itself, through dtshim, which serves the file written here, and a guest without
# the file reads ENOENT as before. systemd asks too, in ConditionPathExists= and in
# a generator, and has no preload: the conditions are lifted by drop-ins, where an
# empty assignment clears the list, and the generator is run with dtshim by a
# wrapper of the same name in /etc, which systemd takes in place of /usr/lib's. The
# drum module's storage is done the same way in build_mpc_rootfs.sh.
#
# The partition GUIDs must match make_disk.sh's.
_DRIVE_NVME_GUID="5d2a1e5c-0a1b-4c2d-9e3f-51d0c0a1e5d2"
_DRIVE_NVME_LINK="platform-a40000000.pcie-pci-0000:01:00.0-nvme-1-part2"
_DRIVE_NVME_DEVICE='dev-disk-by\x2dpath-platform\x2da40000000.pcie\x2dpci\x2d0000:01:00.0\x2dnvme\x2d1\x2dpart2.device'
_DRIVE_EMMC_GUID="3857e64c-f4b9-5946-961b-3e20e0089aa1"
_DRIVE_EMMC_DEVICE='dev-disk-by\x2dpartuuid-3857e64c\x2df4b9\x2d5946\x2d961b\x2d3e20e0089aa1.device'
_DRIVE_EMMC_GENERATOR="acva-emmc-content-generator"

_drive_lift_condition() {
    mkdir -p "$1/etc/systemd/system/$2.d"
    printf '[Unit]\nConditionPathExists=\n' > "$1/etc/systemd/system/$2.d/qengine.conf"
}

# _drive_vendor_file <rootfs> <path> <text it has to hold>: older firmware has
# neither the unit nor the generator, and one that names another partition than the
# disk's would leave a drive nothing mounts, so either stops the build.
_drive_vendor_file() {
    [ -f "$1$2" ] || {
        echo "ERROR: this firmware has no $2, so it cannot mount an internal drive;" >&2
        echo "       build it with --no-internal-drive." >&2
        return 1; }
    grep -qF -- "$3" "$1$2" || {
        echo "ERROR: $2 in this firmware does not name $3, where QEngine's internal drive is." >&2
        return 1; }
}

install_internal_drive() {
    _rootfs="$1"
    _flag="$2"
    _units=/usr/lib/systemd/system

    echo "--- wiring the internal drive ($_flag) ---"
    case "$_flag" in
        nvme-fitted)
            _drive_vendor_file "$_rootfs" "$_units/nvme.mount" "What=/dev/disk/by-path/$_DRIVE_NVME_LINK" || return 1
            # The .device has the condition as well, and while it holds nvme.mount
            # does not wait for the disk (ACVG 3.11.0). synths.mount, its generator
            # and acvg-nvme-update.service stay as they are, skipped: they want the
            # factory content partition, which QEngine's drive does not have.
            _drive_lift_condition "$_rootfs" nvme.mount
            _drive_lift_condition "$_rootfs" "$_DRIVE_NVME_DEVICE"
            # virtio has no PCIe path to be found by, so the partition gets the name
            # the vendor's unit asks for.
            mkdir -p "$_rootfs/etc/udev/rules.d"
            cat > "$_rootfs/etc/udev/rules.d/90-qengine-internal-drive.rules" <<RULES
# Written by QEngine: the internal drive, under the name nvme.mount has for it.
SUBSYSTEM=="block", ENV{ID_PART_ENTRY_UUID}=="$_DRIVE_NVME_GUID", SYMLINK+="disk/by-path/$_DRIVE_NVME_LINK"
RULES
            ;;
        acvs-emmc-content)
            _gen="/usr/lib/systemd/system-generators/$_DRIVE_EMMC_GENERATOR"
            _drive_vendor_file "$_rootfs" "$_gen" "PARTUUID=$_DRIVE_EMMC_GUID" || return 1
            mkdir -p "$_rootfs/etc/systemd/system-generators"
            printf '#!/bin/sh\nLD_PRELOAD=/root/dtshim.so exec %s "$@"\n' "$_gen" \
                > "$_rootfs/etc/systemd/system-generators/$_DRIVE_EMMC_GENERATOR"
            chmod 755 "$_rootfs/etc/systemd/system-generators/$_DRIVE_EMMC_GENERATOR"
            # media-acvs\x2dcontent.mount shows /storage to MPC, and in 3.11.0 only
            # asks for that directory, which the rootfs has, so it is lifted only if
            # it asks for the flag.
            for _unit in "$_DRIVE_EMMC_DEVICE" acvs-content-resize.service 'media-acvs\x2dcontent.mount'; do
                ! grep -qs "^ConditionPathExists=.*inmusic,$_flag" "$_rootfs$_units/$_unit" ||
                    _drive_lift_condition "$_rootfs" "$_unit"
            done
            ;;
        *)
            echo "ERROR: install_internal_drive knows no flag '$_flag'." >&2
            return 1 ;;
    esac
    # Last, so a rootfs refused above does not tell MPC of a drive it cannot mount.
    mkdir -p "$_rootfs/root/fake-dt/chosen"
    : > "$_rootfs/root/fake-dt/chosen/inmusic,$_flag"
}

# _drive_shell <rootfs>: the program behind the rootfs's /bin/sh. Its links are
# followed here since an absolute one would lead out of the rootfs, and running
# anything of the firmware's to ask is not worth it: this container is privileged.
_drive_shell() {
    _path=/bin/sh
    for _ in 1 2 3 4 5 6 7 8; do
        _dir="$(dirname "$_path")"
        if [ -L "$1$_dir" ]; then
            _to="$(readlink "$1$_dir")"
            case "$_to" in /*) ;; *) _to="$(dirname "$_dir")/$_to" ;; esac
            _path="$_to/$(basename "$_path")"
        elif [ -L "$1$_path" ]; then
            _to="$(readlink "$1$_path")"
            case "$_to" in /*) _path="$_to" ;; *) _path="$_dir/$_to" ;; esac
        else
            break
        fi
    done
    case "$_path" in *..*) return 1 ;; esac
    [ -f "$1$_path" ] && printf '%s\n' "$1$_path"
}

# Whether the wrapped generator will find the flag and write a unit for QEngine's
# partition. That it is in place says little: it looks for the flag with the shell's
# `test -e`, and dtshim answers a stat only through the call that shell was built
# with. 3.11.0's busybox uses __stat64_time64, which dtshim remaps; one with a 32-bit
# time_t would use stat64, which it leaves alone but for the eFuse and power supply
# paths, and would find no flag and mount nothing without a word.
check_internal_drive() {
    _rootfs="$1"
    _flag="$2"
    [ "$_flag" = acvs-emmc-content ] || return 0
    _vendor="$_rootfs/usr/lib/systemd/system-generators/$_DRIVE_EMMC_GENERATOR"
    _shim="$_rootfs/root/dtshim.so"

    _why=""
    if ! grep -qF "chosen/inmusic,$_flag" "$_vendor"; then
        _why="the generator does not ask for $_flag"
    elif ! head -n 1 "$_vendor" | grep -qxE '#! ?/bin/sh( .*)?'; then
        _why="the generator is not a /bin/sh script"
    elif ! grep -qF storage.mount "$_vendor"; then
        _why="the generator writes no storage.mount"
    elif ! grep -qaF "/root/fake-dt/chosen/inmusic,$_flag" "$_shim"; then
        _why="dtshim.so does not serve $_flag"
    elif ! _sh="$(_drive_shell "$_rootfs")" || ! grep -qaF __stat64_time64 "$_sh" ||
         ! grep -qaF __stat64_time64 "$_shim"; then
        _why="the firmware's shell looks for files with a call dtshim.so does not answer"
    fi
    [ -z "$_why" ] || {
        echo "ERROR: $_DRIVE_EMMC_GENERATOR would mount no internal drive: $_why." >&2
        echo "       See shims/dtshim/dtshim.c, or build with --no-internal-drive." >&2
        return 1; }
    echo "--- $_DRIVE_EMMC_GENERATOR finds $_flag through dtshim ---"
}
