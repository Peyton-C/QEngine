# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Puts the build's manifest, build-info.json from build_info.py, in the guest
# as /usr/share/qengine/build-info.json, root's and readable by all, so a
# running guest says which build it is. The builders run it after everything
# else they install, as the manifest describes the finished rootfs.
#
#   write_build_info <rootfs> <build-info.json>
#
# /usr/share is on the rootfs on every target. RK3288 keeps overlays of /etc
# and /var on its writable disk, which --force keeps, and they could hide a
# rebuilt file there; nothing overlays /usr, so this path always comes from the
# rootfs the build made. Replaced whole, so it is safe to run twice; a link at
# either path, which an overlay cannot put there, is refused rather than followed.
write_build_info() {
    _wb_root="$1"
    _wb_src="$2"
    echo "--- writing build-info.json into /usr/share/qengine ---"
    [ -s "$_wb_src" ] || { echo "ERROR: no build-info.json at $_wb_src to write." >&2; return 1; }
    for _wb_p in usr/share/qengine usr/share/qengine/build-info.json; do
        if [ -L "$_wb_root/$_wb_p" ]; then
            echo "ERROR: /$_wb_p in the rootfs is a link; refusing to write through it." >&2
            return 1
        fi
    done
    mkdir -p "$_wb_root/usr/share/qengine"
    cp "$_wb_src" "$_wb_root/usr/share/qengine/.build-info.json.new"
    chmod 644 "$_wb_root/usr/share/qengine/.build-info.json.new"
    if [ "$(id -u)" = 0 ]; then
        chown 0:0 "$_wb_root/usr/share/qengine" "$_wb_root/usr/share/qengine/.build-info.json.new"
    fi
    mv -f "$_wb_root/usr/share/qengine/.build-info.json.new" "$_wb_root/usr/share/qengine/build-info.json"
}
