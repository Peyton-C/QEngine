# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# The last step of a ci-minimal build, the uninstrumented reference: checks
# the finished rootfs rather than trusting the profile's name, so nothing of
# MONTERO reaches it by an overlay, a leftover or a mistake upstream.
#
#   check_uninstrumented <rootfs>
#
# Fails if the rootfs holds MONTERO's library, any QEngine mods directory,
# the health collector or its unit, the health probe preloaded into MPC, or if any
# unit or drop-in names MONTERO or that probe in its environment. Engine's probe is
# a MONTERO mod, so this covers it too. The
# build's manifest, /usr/share/qengine/build-info.json, is data every build
# has and is not instrumentation.
check_uninstrumented() {
    _cu_root="$1"
    _cu_found=""
    echo "--- checking that this ci-minimal rootfs is uninstrumented ---"
    for _cu_path in root/montero.so root/montero usr/share/qengine/montero-mods \
                    root/healthcollector root/qengine-health.so etc/systemd/system/qengine-health.service \
                    etc/systemd/system/multi-user.target.wants/qengine-health.service; do
        if [ -e "$_cu_root/$_cu_path" ] || [ -L "$_cu_root/$_cu_path" ]; then
            _cu_found="$_cu_found /$_cu_path"
        fi
    done
    _cu_libs="$({ find "$_cu_root/root" "$_cu_root/usr" "$_cu_root/etc" -xdev \
            \( -name 'montero*.so' -o -name 'qengine-health*.so' \) 2>/dev/null || true; } |
        sed "s|^$_cu_root||" | { grep -v -x -e /root/montero.so -e /root/qengine-health.so || true; })"
    [ -z "$_cu_libs" ] || _cu_found="$_cu_found $(printf '%s' "$_cu_libs" | tr '\n' ' ')"
    _cu_units="$(grep -l -E '^[[:space:]]*Environment=.*(montero|MONTERO|qengine-health)' \
        "$_cu_root"/etc/systemd/system/*.service \
        "$_cu_root"/etc/systemd/system/*.service.d/*.conf \
        "$_cu_root"/lib/systemd/system/*.service \
        "$_cu_root"/usr/lib/systemd/system/*.service.d/*.conf 2>/dev/null | sed "s|^$_cu_root||" || true)"
    [ -z "$_cu_units" ] || _cu_found="$_cu_found $(printf '%s' "$_cu_units" | tr '\n' ' ')"
    if [ -s "$_cu_root/etc/ld.so.preload" ]; then
        _cu_found="$_cu_found /etc/ld.so.preload"
    fi
    if [ -n "$_cu_found" ]; then
        echo "ERROR: this ci-minimal rootfs is instrumented:$_cu_found" >&2
        return 1
    fi
    echo "    no MONTERO, mods, collector, health probe or global preload"
}
