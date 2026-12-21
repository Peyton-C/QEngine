# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# QEngine's settings for the application's unit live in a drop-in of their own,
# /etc/systemd/system/<unit>.d/qengine.conf, beside anything the firmware ships,
# which is left as it is. The builders write its body; set_unit_preload adds the
# one LD_PRELOAD line, composed from the product's shims and any preload the
# firmware's own unit and drop-ins already set.
#
#   unit_dropin <rootfs> <unit>                 prints the drop-in's path
#   set_unit_preload <rootfs> <unit> <lib>...   writes LD_PRELOAD into it
#
# systemd reads every drop-in of a unit, from /etc, /run and /usr/lib alike, in
# order of file name, and for one variable the last Environment= wins. So the
# name is chosen to sort after override.conf, which `systemctl edit` writes, and
# after the drop-ins QEngine wrote before this one existed. That matters on
# RK3288, where /etc is an overlay on the data disk, which --force keeps: an
# override.conf written there in the guest, or kept from an older build, would
# otherwise bring its own preload back, MONTERO's among it, after a rebuild to a
# profile without it. A drop-in that sorts after this one and sets LD_PRELOAD
# would win instead, so the build refuses one, and anything else that could
# change the preload or MONTERO_MODS after QEngine sets them (guard_unit_env).
#
# The preload goes on this unit alone, so it reaches Engine's launcher and what
# that starts and nothing else on the system. /etc/ld.so.preload is refused
# (refuse_global_preload), for every Engine build including Legacy.
#
# A downstream firmware can take Engine's preload over from the unit. EngineX
# 5.4.0.4's engine.service drop-in says UnsetEnvironment=LD_PRELOAD, which
# systemd applies after every Environment= whatever the drop-ins' order, and
# its engine-ui-guard starts Engine with LD_PRELOAD set from its own variable;
# another of its drop-ins reads /data/enginex/ui-scale.env, which only exists
# at run time. The guard refuses both, as it should for a firmware QEngine's
# preload is meant to reach. PRELOAD_OWNER=launcher, from new_instance.sh
# --preload-owner launcher, says the firmware's launcher owns it: the guard
# then lets LD_PRELOAD and environment files absent from the image be, still
# guards MONTERO_MODS and QENGINE_PRELOAD, and set_unit_preload writes QEngine's list as QENGINE_PRELOAD
# too, for a launcher to compose with. Whether the shims reach Engine is then
# the caller's to arrange and to check in the running guest.

QENGINE_DROPIN=qengine.conf

unit_dropin() {
    printf '%s/etc/systemd/system/%s.d/%s\n' "$1" "$2" "$QENGINE_DROPIN"
}

# A unit file's or drop-in's settings one a line as Key=Value, as systemd
# reads them: continuation lines joined, comments dropped, no space around =.
_unit_directives() {
    awk '{ line = cont ? line $0 : $0
           if (line ~ /\\$/) { sub(/\\$/, " ", line); cont = 1; next }
           cont = 0
           if (line ~ /^[ \t]*[#;]/) next
           if (match(line, /^[ \t]*[A-Za-z]+[ \t]*=/)) {
               k = substr(line, 1, RLENGTH); gsub(/[ \t=]/, "", k)
               v = substr(line, RLENGTH + 1); sub(/^[ \t]+/, "", v)
               print k "=" v } }' "$1" 2>/dev/null || true
}

# The LD_PRELOAD value in a unit file or drop-in, the last one if it sets it
# more than once; nothing if it does not, or there is no such file.
_unit_file_preload() {
    _unit_directives "$1" | { grep '^Environment=' || true; } |
        { grep -o 'LD_PRELOAD=[^" ]*' || true; } | tail -n 1 | sed 's/^LD_PRELOAD=//'
}

# The unit file and its drop-ins, as systemd reads them: the unit file, then
# each drop-in name once, /etc's copy hiding the others, sorted by name, and
# the drop-ins every service takes, from service.d, as "typewide". /run is
# empty in an image.
_unit_files() {
    for _uf_dir in /lib/systemd/system /usr/lib/systemd/system /etc/systemd/system; do
        [ ! -f "$1$_uf_dir/$2" ] || printf 'unit %s\n' "$1$_uf_dir/$2"
    done
    for _uf_name in $(for _uf_dir in /lib/systemd/system /usr/lib/systemd/system /etc/systemd/system; do
                          ls "$1$_uf_dir/$2.d" 2>/dev/null
                      done | { grep '\.conf$' || true; } | LC_ALL=C sort -u); do
        for _uf_dir in /etc/systemd/system /usr/lib/systemd/system /lib/systemd/system; do
            _uf_f="$1$_uf_dir/$2.d/$_uf_name"
            [ -f "$_uf_f" ] && break
        done
        printf '%s %s\n' "$_uf_name" "$_uf_f"
    done
    case "$2" in
        *.service)
            for _uf_dir in /lib/systemd/system /usr/lib/systemd/system /etc/systemd/system; do
                for _uf_f in "$1$_uf_dir"/service.d/*.conf; do
                    [ ! -f "$_uf_f" ] || printf 'typewide %s\n' "$_uf_f"
                done
            done ;;
    esac
}

# The variables QEngine sets for the app and nothing else may change once set.
QENGINE_UNIT_VARS="LD_PRELOAD MONTERO_MODS"

# guard_unit_env <rootfs> <unit> [<drop-in name>]
#
# Fails if anything could change QENGINE_UNIT_VARS after QEngine sets them in
# the named drop-in, or in the unit file itself when none is named, as the
# Legacy unit does: an Environment= that sets them, or an empty one, which
# clears every assignment before it, in a drop-in that sorts later or in a
# drop-in for every service; any UnsetEnvironment= of them; or an
# EnvironmentFile=, which systemd applies over every Environment=, that sets
# them or that the image does not hold, so its contents cannot be known.
guard_unit_env() {
    _ge_root="$1" _ge_unit="$2" _ge_owner="${3:-}"
    _ge_bad=""
    _ge_vars="$QENGINE_UNIT_VARS"
    _ge_launcher=0
    if [ "${PRELOAD_OWNER:-qengine}" = launcher ]; then
        _ge_launcher=1
        # The list handed to the launcher is QEngine's, as LD_PRELOAD is otherwise.
        _ge_vars="MONTERO_MODS QENGINE_PRELOAD"
    fi
    while read -r _ge_name _ge_file; do
        [ -n "$_ge_file" ] || continue
        [ "$_ge_name" != "$_ge_owner" ] || continue
        _ge_d="$(_unit_directives "$_ge_file")"
        _ge_late=1
        if [ "$_ge_name" = unit ]; then
            _ge_late=0
        elif [ "$_ge_name" != typewide ] && [ -n "$_ge_owner" ] &&
             [ "$(printf '%s\n%s\n' "$_ge_name" "$_ge_owner" | LC_ALL=C sort | tail -n 1)" != "$_ge_name" ]; then
            _ge_late=0
        fi
        if [ "$_ge_late" = 1 ] && printf '%s\n' "$_ge_d" | grep -qx 'Environment='; then
            _ge_bad="$_ge_bad ${_ge_file#"$_ge_root"} clears the environment;"
        fi
        if [ "$_ge_launcher" = 1 ] &&
           printf '%s\n' "$_ge_d" | grep -E '^(Environment|UnsetEnvironment)=' | grep -q -w LD_PRELOAD; then
            echo "    ${_ge_file#"$_ge_root"} changes LD_PRELOAD, left to the firmware's launcher"
        fi
        for _ge_var in $_ge_vars; do
            if [ "$_ge_late" = 1 ] &&
               printf '%s\n' "$_ge_d" | grep '^Environment=' | grep -q "$_ge_var="; then
                _ge_bad="$_ge_bad ${_ge_file#"$_ge_root"} sets $_ge_var;"
            fi
            if printf '%s\n' "$_ge_d" | grep '^UnsetEnvironment=' | grep -q -w "$_ge_var"; then
                _ge_bad="$_ge_bad ${_ge_file#"$_ge_root"} unsets $_ge_var;"
            fi
        done
        # shellcheck disable=SC2013 # EnvironmentFile= takes paths separated by spaces
        for _ge_env in $(printf '%s\n' "$_ge_d" | sed -n 's/^EnvironmentFile=//p'); do
            _ge_env="${_ge_env#-}"
            if [ ! -f "$_ge_root$_ge_env" ] || [ -L "$_ge_root$_ge_env" ]; then
                # Only a file absent from the image is left to run time, and
                # what it sets then, MONTERO_MODS included, cannot be checked
                # here. A link is refused either way.
                if [ "$_ge_launcher" = 1 ] && [ ! -L "$_ge_root$_ge_env" ] && [ ! -e "$_ge_root$_ge_env" ]; then
                    echo "    ${_ge_file#"$_ge_root"} reads $_ge_env, which the image does not hold, left to the firmware's launcher"
                else
                    _ge_bad="$_ge_bad ${_ge_file#"$_ge_root"} reads $_ge_env, which the image does not hold as a file;"
                fi
                continue
            fi
            for _ge_var in $_ge_vars; do
                if grep -q -E "^[[:space:]]*(export[[:space:]]+)?${_ge_var}[[:space:]]*=" "$_ge_root$_ge_env"; then
                    _ge_bad="$_ge_bad $_ge_env, read by ${_ge_file#"$_ge_root"}, sets $_ge_var;"
                fi
            done
        done
    done <<EOF
$(_unit_files "$_ge_root" "$_ge_unit")
EOF
    if [ -n "$_ge_bad" ]; then
        echo "ERROR: $_ge_unit's environment could change after QEngine sets it:$_ge_bad" >&2
        echo "       Fold those settings into QEngine's instead." >&2
        return 1
    fi
}

# The preload is set per unit, never for every process.
refuse_global_preload() {
    if [ -e "$1/etc/ld.so.preload" ] || [ -L "$1/etc/ld.so.preload" ]; then
        echo "ERROR: /etc/ld.so.preload would preload into every process; QEngine preloads per unit." >&2
        return 1
    fi
}

set_unit_preload() {
    _sp_root="$1"
    _sp_unit="$2"
    shift 2
    _sp_dropin="$(unit_dropin "$_sp_root" "$_sp_unit")"
    [ -f "$_sp_dropin" ] || {
        echo "ERROR: $_sp_dropin has not been written." >&2; return 1; }
    guard_unit_env "$_sp_root" "$_sp_unit" "$QENGINE_DROPIN"

    # What the unit's preload would be without QEngine's: the last assignment
    # in the order systemd reads them.
    _sp_theirs=""
    while read -r _sp_name _sp_f; do
        [ -n "$_sp_f" ] && [ "$_sp_name" != "$QENGINE_DROPIN" ] || continue
        _sp_v="$(_unit_file_preload "$_sp_f")"
        [ -z "$_sp_v" ] || _sp_theirs="$_sp_v"
    done <<EOF
$(_unit_files "$_sp_root" "$_sp_unit")
EOF

    # The product's shims first, in the order given, then what the firmware
    # preloads, less anything of QEngine's: every QEngine library is in /root,
    # and one still named elsewhere is a leftover, MONTERO's included.
    # MONTERO goes last of all, after the firmware's too: it only adds
    # resources and QML, and has no reason to be ahead of anything.
    _sp_list=""
    _sp_montero=""
    for _sp_lib in "$@"; do
        case "$_sp_lib" in
            /root/montero.so) _sp_montero="$_sp_lib" ;;
            *) _sp_list="${_sp_list:+$_sp_list:}$_sp_lib" ;;
        esac
    done
    _sp_old_ifs="$IFS"
    IFS=:
    for _sp_lib in $_sp_theirs; do
        case "$_sp_lib" in ''|/root/*) continue ;; esac
        case ":$_sp_list:" in *":$_sp_lib:"*) continue ;; esac
        _sp_list="$_sp_list:$_sp_lib"
    done
    IFS="$_sp_old_ifs"
    _sp_list="$_sp_list${_sp_montero:+:$_sp_montero}"

    # Once, so the step can run twice over the same image.
    grep -v -E '^Environment="?(LD_PRELOAD|QENGINE_PRELOAD)=' "$_sp_dropin" > "$_sp_dropin.new" || true
    mv -f "$_sp_dropin.new" "$_sp_dropin"
    # In the [Service] section, which the builders write last.
    printf 'Environment=LD_PRELOAD=%s\n' "$_sp_list" >> "$_sp_dropin"
    echo "    $_sp_unit preload: $_sp_list"
    if [ "${PRELOAD_OWNER:-qengine}" = launcher ]; then
        printf 'Environment=QENGINE_PRELOAD=%s\n' "$_sp_list" >> "$_sp_dropin"
        echo "    $_sp_unit preload left to the firmware's launcher, as QENGINE_PRELOAD"
    fi
}
