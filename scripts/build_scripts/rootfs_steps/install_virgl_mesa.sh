# shellcheck shell=bash
# Sourced by the rootfs builders' privileged container — not executed on its own.
#
# Puts a virgl-capable Mesa into the mounted rootfs, in whichever of the two driver
# layouts that rootfs uses.
#
#   install_virgl_mesa <layout> <version> [rootfs mount point] [stage dir]
#                                          (default /mnt/rootfs)  (default /stage)
#
# Both builders needed this and each had its own copy, written against the layout
# its own guest happened to use -- which is exactly the assumption detect_mesa.sh
# exists to remove, since a guest's layout follows its firmware and not its
# architecture. One step, taking the layout as an argument, cannot drift that way.
#
# What each layout needs is genuinely different, not just differently named:
#
#   dri      Additive. /usr/lib/dri holds several dozen *_dri.so hardlinks to one
#            megadriver that has no virgl in it. virtio_gpu_dri.so is the name
#            Mesa's loader derives from the kernel's device name and nothing
#            already present uses it, so the file is simply dropped in and every
#            existing driver still works.
#   gallium  Destructive, and unavoidably so. Every driver is compiled inside
#            /usr/lib/libgallium-<ver>.so and libEGL links that file directly,
#            resolving against a symbol version node named after it. There is no
#            plug-in slot -- no /usr/lib/dri, no gallium-pipe directory -- so
#            adding virgl means replacing the library. The vendor file is kept
#            alongside as .vendor, because the replacement drops the hardware
#            drivers and so is right for emulation and wrong for a real unit.
#   mali     Replaces the blob. armv7 firmware through 4.3.4 has no Mesa and gets
#            GL from libmali.so.14.0, which every Qt library names directly, so
#            build_mali_mesa.sh's whole Mesa goes into /usr/lib, its stand-in takes
#            the blob's name, and the blob is kept as .vendor. The libEGL.so,
#            libGLESv2.so and libGLESv1_CM.so symlinks pointed at the blob too, and
#            are repointed at Mesa. Qt's eglfs_kms integration goes in with it,
#            since this Qt was built with only the blob's.
#   none     Nothing to do: no Mesa and no Mali blob either.
#
# Without virgl in whichever library the guest actually loads, GL is rasterized on
# an emulated CPU, and the difference in frame time is two orders of magnitude.
install_virgl_mesa() {
    _layout="$1"
    _version="$2"
    _rootfs="${3:-/mnt/rootfs}"
    _stage="${4:-/stage}"

    case "$_layout" in
    none)
        echo "--- no Mesa in this rootfs, so no virgl to install ---"
        return 0
        ;;
    mali)
        echo "--- replacing libmali with Mesa $_version ---"
        _m="$_stage/mesa-mali"
        [ -s "$_m/libmali.so.14.0" ] || {
            echo "ERROR: no Mesa for a libmali rootfs staged at $_m." >&2; return 1; }
        _lib="$_rootfs/usr/lib"
        [ -e "$_lib/libmali.so.14.0" ] || {
            echo "ERROR: this rootfs has no /usr/lib/libmali.so.14.0 to replace." >&2
            return 1; }
        # Idempotent, as for gallium: the backup stays the vendor blob.
        [ -e "$_lib/libmali.so.14.0.vendor" ] ||
            mv "$_lib/libmali.so.14.0" "$_lib/libmali.so.14.0.vendor"
        # The versioned files and their soname links, as Mesa installed them, plus
        # the stand-in. Cached trees can have regular files in place of
        # soname links. Replace the dangling links to the old Mali blob.
        cp -a --remove-destination "$_m"/lib*.so.* "$_lib/"
        mkdir -p "$_lib/dri"
        cp -af "$_m"/dri/*_dri.so "$_lib/dri/"
        # The development names, which the blob's package pointed at itself. Nothing
        # at runtime opens them, but a dlopen("libEGL.so") would otherwise still
        # reach the blob.
        ln -sf libEGL.so.1 "$_lib/libEGL.so"
        ln -sf libGLESv2.so.2 "$_lib/libGLESv2.so"
        ln -sf libGLESv1_CM.so.1 "$_lib/libGLESv1_CM.so"
        chown -h 0:0 "$_lib"/libmali.so.14.0 "$_lib"/libEGL.so* "$_lib"/libGLES* \
            "$_lib"/libgbm.so* "$_lib"/libglapi.so* "$_lib"/dri/*_dri.so

        # And the Qt integration that drives it, from build_qt5_eglfs_kms.sh. This
        # Qt has only the blob's, so Mesa alone would never be drawn to. Under
        # /usr/qt, which is Qt's prefix; Engine's runengine puts /usr/qt/lib on
        # LD_LIBRARY_PATH.
        # Looper X links its Qt integrations statically and has no Qt DSOs.
        [ ! -f "$_stage/mesa-only" ] || return 0
        _k="$_stage/qt5-eglfs-kms"
        [ -s "$_k/plugins/egldeviceintegrations/libqeglfs-kms-integration.so" ] || {
            echo "ERROR: no eglfs_kms plugin staged at $_k." >&2; return 1; }
        cp -af "$_k"/lib/libQt5EglFsKmsSupport.so.5* "$_rootfs/usr/qt/lib/"
        cp -af "$_k"/plugins/egldeviceintegrations/libqeglfs-kms-integration.so \
            "$_rootfs/usr/qt/plugins/egldeviceintegrations/"
        chown -h 0:0 "$_rootfs"/usr/qt/lib/libQt5EglFsKmsSupport.so.5* \
            "$_rootfs"/usr/qt/plugins/egldeviceintegrations/libqeglfs-kms-integration.so
        ;;
    dri)
        echo "--- installing a virgl-capable DRI driver alongside the vendor Mesa ---"
        [ -s "$_stage/virtio_gpu_dri.so" ] || {
            echo "ERROR: no virtio_gpu_dri.so staged for this rootfs." >&2; return 1; }
        mkdir -p "$_rootfs/usr/lib/dri"
        cp -a "$_stage/virtio_gpu_dri.so" "$_rootfs/usr/lib/dri/virtio_gpu_dri.so"
        chown 0:0 "$_rootfs/usr/lib/dri/virtio_gpu_dri.so"
        ;;
    gallium)
        echo "--- installing a virgl-capable libgallium over the vendor one ---"
        _so="libgallium-$_version.so"
        [ -s "$_stage/$_so" ] || {
            echo "ERROR: no $_so staged for this rootfs." >&2; return 1; }
        # The version has to match what libEGL resolves against, so a rootfs that
        # does not have this exact file is a detection or staging mismatch rather
        # than something to install over.
        [ -e "$_rootfs/usr/lib/$_so" ] || {
            echo "ERROR: this rootfs has no /usr/lib/$_so to replace." >&2
            echo "       detect_mesa.sh and the staged library disagree." >&2
            return 1; }
        # Idempotent: these builders get re-run against an already-built rootfs,
        # and the backup must stay the vendor file rather than becoming a copy of
        # the previous run's replacement.
        [ -e "$_rootfs/usr/lib/$_so.vendor" ] ||
            cp -a "$_rootfs/usr/lib/$_so" "$_rootfs/usr/lib/$_so.vendor"
        cp -a "$_stage/$_so" "$_rootfs/usr/lib/$_so"
        # cp -a carried the building user's uid in from the host; every other file
        # in /usr/lib is root's.
        chown 0:0 "$_rootfs/usr/lib/$_so"
        ;;
    *)
        echo "ERROR: unknown Mesa layout '$_layout'." >&2
        return 1
        ;;
    esac
}
