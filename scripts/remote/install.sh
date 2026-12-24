#!/bin/sh
# The host's half of setup_host.sh, sent along with the runtime and run in the root it is
# installed in, with the name of the directory everything was unpacked to.
#
# Files are renamed into place one at a time, so a session that runs meanwhile keeps the
# script or binary it has open. build/ is not looked at. setup_host.sh holds .setup.lock
# around this, from before anything arrived. A session that is starting holds it shared.
set -eu
umask 077
new="$1"

fail() {
    echo "ERROR: $1" >&2
    rm -rf "$new"
    exit 1
}

# Left by a setup that was cut off. Nobody else is at it, with the lock held.
for d in .setup.??????; do
    [ "$d" = "$new" ] || rm -rf "$d"
done

(cd "$new" && sha256sum -c --quiet SUMS) || fail "what arrived is damaged; run setup again"
"$new/bin/qengine" --version >/dev/null || fail "the binary does not run on this host"

# From here to the end the runtime counts as unfinished.
: > .installing
rm -f install.json
sync
while read -r _ f; do
    mkdir -p "$(dirname "$f")"
    mv -f "$new/$f" "$f"
done < "$new/SUMS"
# What an earlier version installed and this one has no more.
if [ -f .installed ]; then
    while read -r _ f; do
        case "$f" in
            bin/*|scripts/*) ;;
            *) continue ;;
        esac
        awk -v f="$f" '$2 == f { found = 1 } END { exit !found }' "$new/SUMS" || rm -f "$f"
    done < .installed
fi
mv -f "$new/SUMS" .installed
sync
mv -f "$new/install.json" install.json
rm -f .installing
rm -rf "$new"
sync
echo "installed $(bin/qengine --version) in $(pwd)"
