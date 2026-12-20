# Sourced by the Engine builders' privileged container — not executed on its own.
#
# Copies one trusted overlay, a directory laid out like the rootfs, into it.
#
#   apply_overlay <rootfs> <overlay dir>
#
# new_instance.sh --overlay snapshots the directory into the build, checks its
# names (overlay.py) and records its digest in the build plan. This step runs
# after the rootfs is mounted and before skip_firmware_update, so an overlay
# that brings its own launcher script still gets the flag, and before the
# builders re-apply and check telemetry blocking, so an overlay cannot undo it.
#
# Refused, and then nothing is copied:
#   - anything that would replace or add an executable or library in the
#     application's tree (/usr/Engine, /usr/JP07, /usr/Evil, /usr/Looper) or
#     replace a link to one there: Engine itself is never changed;
#   - QML, compiled or not, and Qt resources (.qml, .qmlc, .jsc, .rcc, .qrc,
#     qmldir), anywhere: QML changes go through MONTERO's mods;
#   - QEngine's own files: /root/montero*, /usr/share/qengine and the
#     qengine.conf drop-ins, which the profile decides;
#   - a file where the rootfs has a directory, or the reverse, or two entries
#     that land on one path, as lib/x and usr/lib/x do where /lib is a link;
#   - a symbolic link where the builders write after this step: /etc/hosts,
#     nsswitch.conf and ld.so.preload, /etc/systemd, /etc/qengine, /root, the
#     application's tree, /usr/lib, /lib and /usr/qt;
#   - a name with | in it, which this step's own records use. The builders run as root outside
#     the guest, and a link there would take their writes, absolute targets out
#     of the rootfs altogether.
# Directories that are symbolic links in the rootfs are followed inside it, as
# the guest would, and the checks apply to where a file really lands. Every
# destination is worked out once, before anything is copied, and the copy goes
# there, so nothing the overlay adds can move a later entry. A file that
# replaces a link replaces the link, never what it points at. Everything
# copied is root's, files with the overlay's modes and new directories 755.
# Copying the same overlay again changes nothing more, so the step is safe to
# repeat.

_OVERLAY_APP_TREES="usr/Engine usr/JP07 usr/Evil usr/Looper"
_OVERLAY_NO_LINKS="etc/hosts etc/nsswitch.conf etc/ld.so.preload etc/systemd etc/qengine root usr/lib lib usr/qt $_OVERLAY_APP_TREES"

# Where a rootfs-relative path lands once the symbolic links among its
# directories are followed inside the rootfs, printed relative to it with no
# leading slash. With "follow", the last component is followed too.
_overlay_resolve() {
    _or_root="$1"
    _or_rest="$2"
    _or_follow="${3:-}"
    _or_out=""
    _or_hops=0
    while [ -n "$_or_rest" ]; do
        case "$_or_rest" in
            */*) _or_part="${_or_rest%%/*}"; _or_rest="${_or_rest#*/}" ;;
            *)   _or_part="$_or_rest"; _or_rest="" ;;
        esac
        case "$_or_part" in
            ''|.) continue ;;
            ..) case "$_or_out" in */*) _or_out="${_or_out%/*}" ;; *) _or_out="" ;; esac
                continue ;;
        esac
        _or_path="$_or_root/${_or_out:+$_or_out/}$_or_part"
        if [ -L "$_or_path" ] && { [ -n "$_or_rest" ] || [ -n "$_or_follow" ]; }; then
            _or_hops=$((_or_hops + 1))
            [ "$_or_hops" -le 40 ] || return 1
            _or_target="$(readlink "$_or_path")"
            case "$_or_target" in /*) _or_out="" ;; esac
            _or_rest="${_or_target#/}${_or_rest:+/$_or_rest}"
            continue
        fi
        _or_out="${_or_out:+$_or_out/}$_or_part"
    done
    printf '%s\n' "$_or_out"
}

# Root's, as the rest of the rootfs. Only root can give files away, which the
# privileged container is; the fast tests run these steps as themselves.
_overlay_own() {
    [ "$(id -u)" != 0 ] || chown -h 0:0 "$1"
}

_overlay_is_elf() {
    [ -f "$1" ] && [ "$(head -c 4 "$1" | od -An -tx1 | tr -d ' \n')" = 7f454c46 ]
}

_overlay_in_app_tree() {
    for _oa in $_OVERLAY_APP_TREES; do
        case "$1" in "$_oa"|"$_oa"/*) return 0 ;; esac
    done
    return 1
}

# Why the overlay entry REL (type TYPE: f, d or l) may not go in, or nothing.
_overlay_refusal() {
    _rf_root="$1" _rf_src="$2" _rf_rel="$3" _rf_type="$4"
    _rf_name="${_rf_rel##*/}"
    case "$_rf_rel" in
        *'|'*) echo "has | in its name"; return ;;
    esac
    case "$_rf_name" in
        *.qml|*.qmlc|*.jsc|*.rcc|*.qrc|qmldir)
            echo "QML and Qt resources change through MONTERO's mods"; return ;;
    esac
    # A directory is followed to the end, so one the rootfs has as a link,
    # absolute or not, is the place its target names in the rootfs.
    _rf_follow=""
    [ "$_rf_type" != d ] || _rf_follow=follow
    _rf_dest="$(_overlay_resolve "$_rf_root" "$_rf_rel" "$_rf_follow")" || {
        echo "too many symbolic links on the way"; return; }
    case "$_rf_dest" in
        *'|'*) echo "lands on a path with | in it"; return ;;
    esac
    case "$_rf_dest" in
        ''|proc|proc/*|sys|sys/*|dev|dev/*|run|run/*)
            echo "lands on /$_rf_dest, which the guest mounts over"; return ;;
        root/montero|root/montero/*|root/montero*.so|usr/share/qengine|usr/share/qengine/*|*.service.d/qengine.conf|\
        root/healthcollector|*/qengine-health.service|*/qengine-health.service.d|*/qengine-health.service.d/*)
            echo "lands on /$_rf_dest, which is QEngine's own and follows the build profile"; return ;;
    esac
    _rf_path="$_rf_root/$_rf_dest"
    if [ "$_rf_type" = d ]; then
        if [ -e "$_rf_path" ] && [ ! -d "$_rf_path" ]; then
            echo "is a directory where the rootfs has a file at /$_rf_dest"
        fi
        return
    fi
    if [ -d "$_rf_path" ] && [ ! -L "$_rf_path" ]; then
        echo "is a file where the rootfs has a directory at /$_rf_dest"; return
    fi
    if [ "$_rf_type" = l ]; then
        for _rf_p in $_OVERLAY_NO_LINKS; do
            case "$_rf_dest" in "$_rf_p"|"$_rf_p"/*)
                echo "is a link at /$_rf_dest, where the build writes after the overlay"; return ;;
            esac
        done
    fi
    if _overlay_in_app_tree "$_rf_dest"; then
        if [ "$_rf_type" = f ] && _overlay_is_elf "$_rf_src"; then
            echo "would add an executable or library to the application at /$_rf_dest"; return
        fi
        if [ -e "$_rf_path" ] || [ -L "$_rf_path" ]; then
            _rf_final="$(_overlay_resolve "$_rf_root" "$_rf_dest" follow)" || {
                echo "too many symbolic links on the way"; return; }
            if _overlay_is_elf "$_rf_path" || _overlay_is_elf "$_rf_root/$_rf_final"; then
                echo "would replace the application's executable or library /$_rf_dest"; return
            fi
        fi
    fi
}

apply_overlay() {
    _ov_root="$1"
    _ov_src="$2"
    echo "--- applying the overlay ---"
    [ -d "$_ov_src" ] || { echo "ERROR: overlay $_ov_src is not a directory." >&2; return 1; }

    _ov_list="$(cd "$_ov_src" && find . -mindepth 1 \( -type d -o -type f -o -type l \) -print | sed 's|^\./||' | LC_ALL=C sort)"
    _ov_other="$(cd "$_ov_src" && find . -mindepth 1 ! -type d ! -type f ! -type l -print)"
    if [ -n "$_ov_other" ]; then
        echo "ERROR: the overlay holds something that is not a file, directory or link: $_ov_other" >&2
        return 1
    fi

    # Every entry is checked, and its destination worked out, before anything
    # is copied: one line each of type, destination and path in the overlay.
    _ov_refused=""
    _ov_plan=""
    while IFS= read -r _ov_rel; do
        [ -n "$_ov_rel" ] || continue
        if [ -L "$_ov_src/$_ov_rel" ]; then _ov_type=l
        elif [ -d "$_ov_src/$_ov_rel" ]; then _ov_type=d
        else _ov_type=f
        fi
        _ov_why="$(_overlay_refusal "$_ov_root" "$_ov_src/$_ov_rel" "$_ov_rel" "$_ov_type")"
        if [ -n "$_ov_why" ]; then
            _ov_refused="${_ov_refused:+$_ov_refused
}/$_ov_rel $_ov_why"
            continue
        fi
        _ov_plan="${_ov_plan:+$_ov_plan
}$_ov_type|$(_overlay_resolve "$_ov_root" "$_ov_rel" "$([ "$_ov_type" != d ] || echo follow)")|$_ov_rel"
    done <<EOF
$_ov_list
EOF
    # Two entries on one destination, or a file or link on the way to another.
    _ov_clash="$(printf '%s\n' "$_ov_plan" | awk -F'|' 'NF == 3 {
            if (($2 in seen) && ($1 != "d" || type[$2] != "d")) print "/" $3 " lands on /" $2 " as /" seen[$2] " does"
            seen[$2] = $3; type[$2] = $1; n++; dest[n] = $2; rel[n] = $3 }
        END { for (i = 1; i <= n; i++) {
            d = dest[i]
            while (sub(/\/[^\/]*$/, "", d))
                if ((d in type) && type[d] != "d") { print "/" rel[i] " lands under /" d ", which the overlay makes a file or link"; break } } }')"
    [ -z "$_ov_clash" ] || _ov_refused="${_ov_refused:+$_ov_refused
}$_ov_clash"
    # Every reason, then one line saying so with the first of them, which is
    # the line a build's failure is reported by.
    if [ -n "$_ov_refused" ]; then
        printf '%s\n' "$_ov_refused" | sed 's/^/    /' >&2
        echo "ERROR: the overlay was refused and nothing of it was copied: $(printf '%s\n' "$_ov_refused" | sed -n 1p)" >&2
        return 1
    fi

    # Parents before children, as sorted, each to the destination it was
    # checked at.
    _ov_count=0
    while IFS='|' read -r _ov_type _ov_to _ov_rel; do
        [ -n "$_ov_rel" ] || continue
        _ov_dest="$_ov_root/$_ov_to"
        if [ "$_ov_type" = d ]; then
            if [ ! -d "$_ov_dest" ]; then
                mkdir -p "$_ov_dest"
                chmod 755 "$_ov_dest"
                _overlay_own "$_ov_dest"
            fi
            continue
        fi
        rm -f "$_ov_dest"
        cp -P -p "$_ov_src/$_ov_rel" "$_ov_dest"
        _overlay_own "$_ov_dest"
        _ov_count=$((_ov_count + 1))
        echo "    /$_ov_rel"
    done <<EOF
$_ov_plan
EOF
    echo "    $_ov_count file(s) from the overlay"
}
