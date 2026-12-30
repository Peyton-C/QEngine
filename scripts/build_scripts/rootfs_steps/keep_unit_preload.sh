# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# keep_unit_preload <rootfs> <unit> <list>
#
# Puts QEngine's shims back when a mod replaces the unit's LD_PRELOAD. The MPC
# builder's own drop-in sorts first, so that a mod's gets its say. Some mods add
# to the list that is there, as open-mpc's addin installer does. Others set only
# their own library, as ones packaged with mpc-sample-sdk do from
# /run/systemd/system, and systemd then takes theirs alone: MPC Sample 1.4.0
# started with MiniMod and without dtshim, mpcsurface or alsashim.
#
# This installs a systemd generator, which runs at boot and at every
# daemon-reload, so also after a mod installs itself in a running guest. When
# the last LD_PRELOAD set for the unit lacks one of QEngine's libraries, it
# writes a drop-in that sorts last, with QEngine's list and then the mod's. When
# nothing is missing it writes nothing, so a mod that composes keeps its order.
#
# It reads the unit's own drop-ins, not service.d's or an EnvironmentFile. It
# cannot help where a launcher sets LD_PRELOAD itself on the way to the app, as
# MPC 3 CE's does: that happens after systemd is done.
keep_unit_preload() {
    _kp_gen="$1/usr/lib/systemd/system-generators/qengine-preload-generator"
    mkdir -p "${_kp_gen%/*}"
    {
        printf '#!/bin/sh\n# Written by QEngine, see rootfs_steps/keep_unit_preload.sh.\n'
        printf "UNIT='%s'\nOURS='%s'\n" "$2" "$3"
        cat <<'GENERATOR'
# A generator gets almost no environment, PATH included.
PATH=/usr/sbin:/usr/bin:/sbin:/bin
LC_ALL=C
export PATH LC_ALL
# Only the tests set a root.
R="${QENGINE_GENERATOR_ROOT:-}"
OUT="${3:-$1}"
[ -n "$OUT" ] || exit 0

# Each drop-in name once, /etc's copy hiding the others, in systemd's order.
names=$(for d in /etc /run /usr/lib /lib; do
            for f in "$R$d/systemd/system/$UNIT.d"/*.conf; do
                [ -e "$f" ] && echo "${f##*/}"
            done
        done | sort -u)

# The last assignment wins, and an empty Environment= clears what came before.
last=""
set -f
IFS='
'
for name in $names; do
    for d in /etc /run /usr/lib /lib; do
        f="$R$d/systemd/system/$UNIT.d/$name"
        [ -e "$f" ] || continue
        for line in $(sed -n 's/^[[:space:]]*Environment[[:space:]]*=[[:space:]]*/=/p' "$f"); do
            case "$line" in
                =) last="" ;;
                *LD_PRELOAD=*) last=${line##*LD_PRELOAD=}; last=${last%%[\"\' ]*} ;;
            esac
        done
        break
    done
done

IFS=:
missing=""
for lib in $OURS; do
    case ":$last:" in *":$lib:"*) ;; *) missing=1 ;; esac
done
[ -n "$missing" ] || exit 0
list="$OURS"
for lib in $last; do
    [ -n "$lib" ] || continue
    case ":$list:" in *":$lib:"*) ;; *) list="$list:$lib" ;; esac
done
mkdir -p "$OUT/$UNIT.d" || exit 0
printf '[Service]\nEnvironment=LD_PRELOAD=%s\n' "$list" > "$OUT/$UNIT.d/zz-qengine-preload.conf"
exit 0
GENERATOR
    } > "$_kp_gen"
    chmod 755 "$_kp_gen"
    echo "    $2 keeps its preload beside a mod's: $3"
}
