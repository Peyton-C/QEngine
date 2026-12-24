# shellcheck shell=bash
# Sourced by new_instance.sh and build_mpc_rootfs.sh, not executed on its own.
#
# Reads registry/drives.txt: which products have an internal drive, and what a
# build that adds it needs to know. Both scripts ask, new_instance.sh to refuse a
# product without one before anything is extracted, and the builder because it can
# be run by hand and is what writes the flag the guest believes.
#
#   internal_drive_lookup <product code> [arch]
#       sets DRIVE_ARCH, DRIVE_FLAG, DRIVE_MOUNT, DRIVE_LAYOUT and DRIVE_IMAGE from
#       the product's row. 1 when it has none, or has one on another architecture
#       only, 2 with a message when the file is not what its header says.
#   internal_drive_refusal <product code> [arch]
#       prints why the product cannot have one.
#   internal_drive_images
#       prints every image name in the registry, one a line.
#
# Written for bash 3.2, which is /bin/bash on macOS.

_INTERNAL_DRIVE_TXT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/registry/drives.txt"

_internal_drive_rows() { grep -v -e '^#' -e '^$' "$_INTERNAL_DRIVE_TXT"; }

# Every row is checked at every use, not only the one asked for: a mistyped code
# would otherwise read as a product without a drive.
_internal_drive_check() {
    _internal_drive_rows | awk -F'|' '
        function bad(why) { printf "ERROR: registry/drives.txt: %s: %s\n", why, $0; failed = 1 }
        NF != 7 { bad("not 7 fields"); next }
        $2 != "arm64" && $2 != "armhf" { bad("arch is arm64 or armhf") }
        $3 !~ /^[a-z][a-z-]*$/ { bad("not a flag") }
        $4 !~ /^\/[a-z]+$/ { bad("not a mount point") }
        $5 !~ /^[a-z][a-z-]*$/ { bad("not a disk layout") }
        $6 !~ /^[a-z][a-z_]*\.img$/ { bad("not an image name") }
        $7 == "" { bad("nothing in checked, which is - for nowhere") }
        images[$6]++ { bad("another row has this image") }
        {
            n = split($1, code, ",")
            if (n == 0) bad("no products")
            for (i = 1; i <= n; i++) {
                if (code[i] !~ /^[A-Z][A-Z][A-Z0-9][A-Z0-9]*$/) bad("not a product code")
                if (seen[code[i]]++) bad(code[i] " is on another row too")
            }
        }
        END { exit failed }' >&2
}

internal_drive_lookup() {
    DRIVE_ARCH="" DRIVE_FLAG="" DRIVE_MOUNT="" DRIVE_LAYOUT="" DRIVE_IMAGE=""
    _internal_drive_check || return 2
    while IFS='|' read -r _codes _arch _flag _mount _layout _image _; do
        case ",$_codes," in *",$1,"*) ;; *) continue ;; esac
        [ -z "${2:-}" ] || [ "$2" = "$_arch" ] || continue
        # shellcheck disable=SC2034 # read by the scripts that source this
        DRIVE_ARCH="$_arch" DRIVE_FLAG="$_flag" DRIVE_MOUNT="$_mount" \
            DRIVE_LAYOUT="$_layout" DRIVE_IMAGE="$_image"
        return 0
    done <<ROWS
$(_internal_drive_rows)
ROWS
    return 1
}

internal_drive_images() { _internal_drive_rows | cut -d'|' -f6; }

internal_drive_refusal() {
    _with="$(_internal_drive_rows | awk -F'|' '{ gsub(",", ", ", $1); printf "%s%s on %s", (NR > 1 ? "; " : ""), $1, $2 }')"
    case "$1" in
        ADA2S|ACVA3|ACVR2)
            _why="$1 has no internal drive: it keeps its content in an image on /data or on the eMMC" ;;
        ACV5|ACV5S|ACV8|ACVB|ACVM)
            _why="$1 has no internal drive but a card bay; attach an image of yours with \`qengine start --drive\`" ;;
        *)
            # With an architecture given, the row may be there for the other one.
            if [ -n "${2:-}" ] && internal_drive_lookup "$1"; then
                _why="$1 has its internal drive on $DRIVE_ARCH firmware only, and this is $2"
            else
                _why="$1 has no internal drive"
            fi ;;
    esac
    printf '%s. Products with one: %s.\n' "$_why" "$_with"
}
