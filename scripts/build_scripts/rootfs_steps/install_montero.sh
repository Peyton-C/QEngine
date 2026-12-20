# install_montero — put MONTERO and the mods build_montero.sh staged into an
# Engine rootfs.
#
#   install_montero <rootfs> <shim arch> <stage dir> [<mods dir>]
#
# Only files: the loader goes in as /root/montero.so and the builder puts it on
# Engine's preload with set_unit_preload (unit_dropin.sh), last in the list,
# since MONTERO only adds resources and QML and has no reason to be ahead of the
# shims that make Engine start at all. Its log is /tmp/montero.log in the guest.
#
# The mods go in /root/montero/mods by default, the first place MONTERO looks,
# rather than /data/mods: /data is the data disk's mount point, so anything
# written under it here would be hidden at boot. /data/mods still works for mods
# added by hand. A ci build passes its own directory, which the unit names alone
# in MONTERO_MODS; /root/montero/mods is then left empty, so nothing else of
# QEngine's is there to be picked up if that variable is ever lost. Whatever the
# stage holds goes in, which may be nothing: the loader alone.
install_montero() {
    _root="$1"
    _arch="$2"
    _stage="$3"
    _mods="${4:-/root/montero/mods}"

    echo "--- inserting MONTERO and its mods into $_mods ---"
    cp -a "$_stage/montero_$_arch.so" "$_root/root/montero.so"
    chmod 755 "$_root/root/montero.so"
    # Replaced whole, so the step can run twice over the same image and a mod
    # dropped from the build does not linger.
    rm -rf "$_root/root/montero" "${_root:?}$_mods"
    mkdir -p "$_root/root/montero/mods" "$_root$_mods"
    if [ -d "$_stage/montero-mods" ]; then
        cp -a "$_stage/montero-mods/." "$_root$_mods/"
    fi
    # Root's, whoever owned the staged copies. Only root can give files away,
    # which the privileged container is; the fast tests run this as themselves.
    if [ "$(id -u)" = 0 ]; then
        chown -R 0:0 "$_root/root/montero.so" "$_root/root/montero" "$_root$_mods"
    fi
}
