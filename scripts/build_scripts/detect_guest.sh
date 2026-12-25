# shellcheck shell=bash disable=SC2034 # the results are the caller's
# detect_guest.sh — sourced, never run. What a rootfs image holds that decides
# which of QEngine's own additions it can take: the Qt it ships and the Engine
# release. Read with debugfs, so it works on an image just extracted from the
# firmware and on an instance's rootfs.img alike, without mounting either.
#
#   detect_guest IMAGE
#
# Sets:
#   GUEST_QT             the Qt release the rootfs ships, e.g. 6.7.2; empty if none
#   ENGINE_RELEASE       the Engine release, e.g. 5.3.0; empty if it cannot be told
#   MONTERO_CAPABLE      1 if MONTERO's loader can go into this rootfs, else 0
#   MONTERO_UNAVAILABLE  why not, in a phrase; empty when capable
#
# MONTERO is C++ against Qt 6 and hooks Qt's resource registration in Engine
# itself (/usr/Engine/Engine), so it needs both. A builder that happens to be an
# Engine builder is not enough: armv7 Engine shipped Qt 5.15.2 until 4.3.4 on the
# same builder that serves 5.x, and a Qt 6 library preloaded into a Qt 5 Engine
# would load next to it and register into nothing. The release is required too,
# as the record of which target was verified; one the rootfs does not state is
# not taken on trust from the firmware's file name.
#
# The release comes from /usr/Engine/Scripts/publish_manifest.yml where the
# firmware ships one (5.x does), else from the version string Engine's binary
# carries beside its commit, "4.3.4.8e09db28ef" in Prime GO 4.3.4 and
# "1.4.1.9683dec" in Prime 4 1.4.1. More than one such string is ambiguous and
# leaves it empty.

#   detect_app_probe IMAGE
#
# Sets APP_PROBE_UNAVAILABLE, why shims/qengine-health cannot go into this rootfs, or
# empty when it can. It is built on bookworm, whose dlsym and pthread_* are
# GLIBC_2.34's, and MPC 2.x has 2.28 to 2.32. build_mpc_rootfs.sh tells an older libc
# the same way, by the libc-2.NN.so that 2.34 stopped shipping, and links the shims
# such a guest does get against its own.

_detect_guest_debugfs() {
    if [ -n "${DEBUGFS:-}" ]; then printf '%s\n' "$DEBUGFS"
    elif command -v debugfs >/dev/null 2>&1; then printf 'debugfs\n'
    else printf '/opt/homebrew/opt/e2fsprogs/sbin/debugfs\n'
    fi
}

detect_guest() {
    _dg_img="$1"
    _dg_fs="$(_detect_guest_debugfs)"
    GUEST_QT=""
    ENGINE_RELEASE=""
    MONTERO_CAPABLE=0
    MONTERO_UNAVAILABLE=""

    # The fully versioned name, libQt6Core.so.6.7.2, is the one that carries the
    # release; the shorter names are links to it. /usr/qt/lib on Buildroot
    # firmware, /usr/lib on Yocto. The highest wins if a rootfs has two.
    _dg_libs=""
    for _dg_dir in /usr/lib /usr/qt/lib /lib; do
        _dg_libs="$_dg_libs
$("$_dg_fs" -R "ls $_dg_dir" "$_dg_img" 2>/dev/null | tr -s ' ' '\n')"
    done
    GUEST_QT="$(printf '%s\n' "$_dg_libs" |
        sed -n 's/^libQt[56]Core\.so\.\([56]\.[0-9][0-9]*\.[0-9][0-9]*\)$/\1/p' |
        sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)"

    # Engine's binary, or on 1.x the product-named one that was Engine then:
    # /usr/Engine/JC11 on Prime 4, /usr/JP07/JP07 on early SC5000. Only the
    # first is one MONTERO knows how to hook; the others still give a release.
    _dg_engine=0
    _dg_app=""
    if "$_dg_fs" -R 'stat /usr/Engine/Engine' "$_dg_img" 2>/dev/null | grep -q 'Inode:'; then
        _dg_engine=1
        _dg_app=/usr/Engine/Engine
    elif "$_dg_fs" -R 'stat /usr/JP07/JP07' "$_dg_img" 2>/dev/null | grep -q 'Inode:'; then
        _dg_app=/usr/JP07/JP07
    else
        _dg_app="$("$_dg_fs" -R 'ls /usr/Engine' "$_dg_img" 2>/dev/null | tr -s ' ' '\n' |
            grep -E '^[A-Z]{2}[0-9]{2}$' | sort | sed -n 1p || true)"
        _dg_app="${_dg_app:+/usr/Engine/$_dg_app}"
    fi

    if [ -n "$_dg_app" ]; then
        ENGINE_RELEASE="$("$_dg_fs" -R 'cat /usr/Engine/Scripts/publish_manifest.yml' "$_dg_img" 2>/dev/null |
            awk '/^release:/ { r = 1; next } /^[^ ]/ { r = 0 }
                 r && $1 == "version:" { print $2; exit }')"
        case "$ENGINE_RELEASE" in [0-9]*.[0-9]*.[0-9]*) ;; *) ENGINE_RELEASE="" ;; esac
        if [ -z "$ENGINE_RELEASE" ]; then
            _dg_bin="$(mktemp "${QENGINE_BUILD_DIR:-${TMPDIR:-/tmp}}/${QENGINE_BUILD_DIR:+work/}qengine-engine-bin.XXXXXX")"
            "$_dg_fs" -R "dump $_dg_app $_dg_bin" "$_dg_img" >/dev/null 2>&1 || true
            # Non-printing bytes become line breaks, so the version string is a
            # whole line of its own and a longer string that contains one is not.
            _dg_found="$(LC_ALL=C tr -c '[:print:]' '[\n*]' < "$_dg_bin" |
                LC_ALL=C grep -x -E '[0-9]+\.[0-9]+\.[0-9]+\.[0-9a-f]{7,12}' | sort -u || true)"
            rm -f "$_dg_bin"
            if [ -n "$_dg_found" ] && [ "$(printf '%s\n' "$_dg_found" | wc -l | tr -d ' ')" = 1 ]; then
                ENGINE_RELEASE="${_dg_found%.*}"
            fi
        fi
    fi

    if [ -z "$GUEST_QT" ]; then
        MONTERO_UNAVAILABLE="no Qt found in this rootfs"
    elif [ "${GUEST_QT%%.*}" != 6 ]; then
        MONTERO_UNAVAILABLE="this rootfs has Qt $GUEST_QT and MONTERO needs Qt 6"
    elif [ "$_dg_engine" != 1 ]; then
        MONTERO_UNAVAILABLE="no /usr/Engine/Engine in this rootfs"
    elif [ -z "$ENGINE_RELEASE" ]; then
        MONTERO_UNAVAILABLE="the rootfs does not say which Engine release it is"
    else
        MONTERO_CAPABLE=1
    fi
}

detect_app_probe() {
    APP_PROBE_UNAVAILABLE=""
    _dg_old="$("$(_detect_guest_debugfs)" -R 'ls /usr/lib' "$1" 2>/dev/null | tr -s ' ' '\n' |
        sed -n 's/^libc-\(2\.[0-9][0-9]*\)\.so$/\1/p' | sed -n 1p)"
    case "$_dg_old" in
        2.[0-9]|2.[12][0-9]|2.3[0-3])
            APP_PROBE_UNAVAILABLE="this rootfs has glibc $_dg_old and the health probe needs 2.34" ;;
    esac
}
