#!/bin/bash
# get_kernel.sh — builds a distribution kernel and initrd for booting this
# project's targets under QEMU, with the modules it actually needs bundled in.
#
# Usage: get_kernel.sh --arch <arm64|armhf> [--distro <ubuntu|debian|debian-16k>] [--if-missing]
#   arm64 boots the RK3588 targets (RANE SYSTEM ONE / RMZ2), armhf the RK3288 ones
#   (Akai MPC, and the armv7 Engine OS devices).
#   Writes vmlinuz-generic-<arch> and initrd-generic-<arch> to the repo's build/,
#   and vmlinuz-generic-<arch>.info beside them saying which kernel that is.
#   Requires Docker.
#
#   --if-missing builds only when the pair is not there yet, as new_instance.sh
#   asks: two builds that both find it missing build it once.
#
#   --distro picks whose kernel: ubuntu (26.04, the default) or debian (trixie).
#   debian-16k selects Debian's arm64 kernel for Rootstock. The ordinary
#   4 KiB kernels use 48 bits of virtual address space, which the monitor
#   runs only since beta 6 and more slowly. JP24 5.4.0 reached its login in
#   6.4 s on this one every time, against 8 to 28 s on Ubuntu's. Keep it
#   separate so TCG can still boot the same instance without rebuilding
#   anything.
#   Ubuntu and plain Debian share paths across instances, so
#   whichever ran last is the kernel every instance of that architecture boots.
#
# Why Ubuntu is the default. Debian's armhf kernel (linux-image-armmp) builds no
# snd_hda_intel, which left 32-bit guests on virtio-sound, and QEMU's virtio-sound
# never resumes once a guest lets its ring run dry: Engine's stream froze at start
# on Prime GO 5.0.4 (JP11) in 5 of 7 tries under KVM, and died outright under TCG.
# Ubuntu's armhf kernel has snd_hda_intel, so both architectures can use the one
# card arm64's audio was confirmed against. It also ships snd-dummy and snd-aloop.
# Booted on 7.0.0-43 (26.04): Engine 4.3.0, 5.0.4 and 5.3.0 on armhf, 5.3.0 on
# arm64, MPC 2.11.7 and 3.10.0 Gen 1 and Gen 2, and MPC Sample 1.3.0. Legacy
# Engine, HeadRush and the drum module were not tried on it. Debian stays
# available for those, and as the way back if a firmware turns out to mind.
#
# Ubuntu's armhf kernel is built with NR_CPUS=4 (Debian's with 8), which is why
# host/launch.cpp gives a 32-bit guest four cores.
#
# This was two scripts, get_arm64_kernel.sh and get_armv7_kernel.sh, differing in 48
# lines of 360: the package name, the Docker platform, the output names, the container
# architecture assertion, and three extra modules the armhf kernel needs. Those are
# the six values below; everything else was the same text twice. The old names remain
# as wrappers, since BUILD_ARM64.md and BUILD_MPC.md tell readers to run them.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
# shellcheck source=build_job.sh
. "$(dirname "${BASH_SOURCE[0]}")/build_job.sh"
OUT_DIR="$REPO_ROOT/build"
mkdir -p "$OUT_DIR"

ARCH=""
DISTRO="ubuntu"
IF_MISSING=0
while [ $# -gt 0 ]; do
    case "$1" in
        --arch) ARCH="$2"; shift 2 ;;
        --distro) DISTRO="$2"; shift 2 ;;
        --if-missing) IF_MISSING=1; shift ;;
        *) echo "ERROR: unrecognized argument: $1" >&2; exit 1 ;;
    esac
done

case "$ARCH" in
    arm64)
        KERNEL_PKG="linux-image-arm64"
        DOCKER_PLATFORM="linux/arm64"
        # Guest architectures QEMU/binfmt may report for this platform.
        EXPECTED_UNAME="aarch64|arm64"
        EXPECTED_NAME="aarch64"
        EXTRA_MODULES=()
        EXPECTED_ABSENT=""
        ;;
    armhf)
        KERNEL_PKG="linux-image-armmp"
        DOCKER_PLATFORM="linux/arm/v7"
        EXPECTED_UNAME="armv7l|armv8l|armhf"
        EXPECTED_NAME="armv7l"
        EXTRA_MODULES=(
            # /etc and /var are overlayfs mounts on these images; without this the
            # etc.mount/var.mount units fail and the boot cascades into failures.
            overlay
            # Built into the arm64 kernel but modules on armhf, so they have to be
            # named here: without virtio_blk the root device never appears and the
            # initramfs gives up with "ALERT! UUID=... does not exist".
            virtio_blk virtio_net
            # Kept, but no longer load-bearing. This was the only way to get a
            # pointer into a 32-bit guest back when that machine had no reachable
            # PCI and so no USB controllers; the launchers now run it with
            # highmem=off, which fixes PCI, and the pointer arrives over usb-tablet
            # through the usbhid above. Costs nothing and keeps the mmio input
            # devices usable from QEMU_EXTRA_ARGS.
            virtio_input
            # The sound card armhf gets, since armmp builds no snd_hda_intel; see
            # audio() in host/launch.cpp.
            virtio_snd
        )
        # Not built for armmp, so the check below expects them missing.
        EXPECTED_ABSENT="|snd_hda_intel|snd_intel_dspcfg"
        ;;
    *)
        echo "ERROR: --arch must be 'arm64' or 'armhf' (got '${ARCH:-}')." >&2
        exit 1 ;;
esac

# The arch block above holds Debian's values. Ubuntu names its kernel package the
# same on both architectures and builds every module in the list below, so there
# is nothing for the verification pass to expect missing.
case "$DISTRO" in
    ubuntu)
        IMAGE="ubuntu:26.04"
        KERNEL_PKG="linux-image-generic"
        EXPECTED_ABSENT=""
        ;;
    debian-16k)
        [ "$ARCH" = arm64 ] || { echo "ERROR: debian-16k requires arm64." >&2; exit 1; }
        IMAGE="debian:trixie"
        KERNEL_PKG="linux-image-arm64-16k"
        EXTRA_MODULES=(virtio_mmio virtio_blk virtio_net overlay)
        ;;
    debian)
        IMAGE="debian:trixie"
        ;;
    *)
        echo "ERROR: --distro must be ubuntu, debian or debian-16k (got '$DISTRO')." >&2
        exit 1 ;;
esac

VMLINUZ="vmlinuz-generic-$ARCH"
INITRD="initrd-generic-$ARCH"
if [ "$DISTRO" = debian-16k ]; then
    VMLINUZ=vmlinuz-rootstock-arm64
    INITRD=initrd-rootstock-arm64
fi

echo Getting Kernel...

# Every module this project has needed and previously had to manually
# decompress by hand at some point — see docs/engine/AUDIO_MIDI.md and
# docs/BUILDING.md, Kernel, for the module setup — plus the
# DRM/virtio-gpu stack, which mkinitramfs's own MODULES=most policy
# excludes by category the same way it excludes sound/bluetooth.
MODULES=(
    # HID (keyboard/tablet — usb-kbd/usb-tablet under QEMU)
    hid hid_generic usbhid
    # Required for touchbridge to provide the source device
    evdev uinput
    # FAT32/exFAT mount (USB flash drive with a real Engine Library).
    # fat is the shared core, vfat the long-filename driver; nls_cp437 is
    # the codepage vfat asks for by default at mount time, and its absence
    # fails the mount even when the driver itself is loaded.
    fat vfat exfat nls_cp437 nls_iso8859-1 nls_ascii
    # USB mass storage, so a drive handed to QEMU as usb-storage reaches the
    # guest as a disk. Both distributions build these, but neither puts them in
    # the initrd unasked, and the guest's /lib/modules is only what the initrd
    # carried: on the Debian armhf kernel a hot-plugged drive enumerated on USB
    # and never became /dev/sda (Prime 4 5.3.0, JC11).
    usb_storage uas sd_mod
    # Loop devices. HeadRush keeps its USB-visible storage in an exFAT image on
    # /data and losetups it to /dev/loop1 before Evil starts; without the module
    # there is no /dev/loop1, and runevil retries losetup forever.
    loop
    # USB-audio/MIDI class stack, in dependency order
    snd_hwdep mc snd_seq_device snd_seq snd_rawmidi snd_seq_midi_event
    snd_ump snd_usbmidi_lib snd_seq_midi snd_usb_audio
    # Onboard HDA, arm64 only in practice (EXPECTED_ABSENT above)
    snd snd_timer snd_pcm snd_hda_core snd_hda_codec snd_hda_codec_generic
    snd_intel_dspcfg snd_hda_intel
    # A software card with a name of our choosing, for an app that insists on
    # its own card: HeadRush Prime's Evil opens hw:HV01 at startup.
    snd_aloop
    # Bluetooth stack
    ecc ecdh_generic bluetooth btintel btrtl btmtk btbcm btusb
    # Display (virtio-gpu-pci under QEMU)
    virtio_gpu drm drm_kms_helper
)
MODULES+=("${EXTRA_MODULES[@]+"${EXTRA_MODULES[@]}"}")
# In the initrd, and so on every guest, but loaded only by whichever guest asks
# for one. snd-dummy is a card MPC's rootfs loads for itself; loaded everywhere
# it would also be a card to Engine, whose alsashim renames every card it sees.
# The container below builds it: Debian builds it for neither architecture, and
# Ubuntu's own copy lacks the qengine-ac50 model added there.
ON_DEMAND_MODULES=(snd_dummy)

# One build of an architecture's kernel at a time, whoever runs it: every
# instance of the architecture boots these two files. A second build waits here,
# and with --if-missing finds the first one's result and stops.
exec 8>>"$OUT_DIR/.kernel-$ARCH.lock"
python3 -I -c 'import fcntl; fcntl.flock(8, fcntl.LOCK_EX)'
if [ "$IF_MISSING" = 1 ] && [ -s "$OUT_DIR/$VMLINUZ" ] && [ -s "$OUT_DIR/$INITRD" ]; then
    echo "--- $VMLINUZ and $INITRD are there, keeping them ---"
    exit 0
fi

build_job_init
trap 'build_job_finish $?' EXIT
INNER_SCRIPT="$(build_tmp qengine-get-kernel-inner)"

# Written to a real file and mounted in, not piped via stdin
# (`docker run ... bash -s <<EOF`) — that pattern silently swallows the
# container's stdout under this host's Docker setup (reproducible: even a
# bare `echo` never showed up, despite the command exiting 0). Mounting
# and executing a real file behaves normally.
cat > "$INNER_SCRIPT" <<DOCKER_SCRIPT
set -euo pipefail
# A wrong-architecture container would silently produce a kernel of the other
# architecture under this one's name, which fails much later and confusingly at boot.
case "\$(uname -m)" in $EXPECTED_UNAME) ;; *)
    echo "ERROR: container is \$(uname -m), expected $EXPECTED_NAME." >&2; exit 1 ;;
esac
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq initramfs-tools $KERNEL_PKG >/dev/null

KVER=\$(ls /lib/modules/)
echo "Kernel version: \$KVER"

# snd-dummy, built out of tree from the release this kernel is cut from. MPC runs its card at 128-frame periods, 2.9 ms at 44.1 kHz, and
# snd-aloop moves in whole jiffies, 4 ms at HZ=250: MPC 3.10.0's streams on it
# overrun or stall within a tick or two. QEMU's hda only moves samples every
# 10 ms. MPC will not run on any other period size, and snd-dummy's hrtimer
# mode is the one card here that keeps that time.
echo "--- building snd-dummy ---"
apt-get install -y -qq gcc make curl linux-headers-"\$KVER" >/dev/null
mkdir -p /tmp/snd-dummy
# Debian's version is the stable release plus its own suffix, 6.12.116+deb13-armmp,
# and names a tag outright. Ubuntu's, 7.0.0-43-generic, counts its own uploads in
# the third field, so only the first two say which kernel it is.
case "\$KVER" in
    *+deb*) DUMMY_TAG="v\${KVER%%+*}" ;;
    *)      DUMMY_TAG="v\$(echo "\$KVER" | cut -d. -f1-2)" ;;
esac
curl -fsSL -o /tmp/snd-dummy/dummy.c \
    "https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/plain/sound/drivers/dummy.c?h=\$DUMMY_TAG"
# Plus one model of our own. snd-dummy's own card is U8/S16 stereo, which Gen 2
# MPC runs on, but MPC Sample 1.3.0 opens its card as four channels of S32_LE at
# 44.1 kHz (AK4558's two pairs) and gets nothing it can use from that. Loading
# with model=qengine-ac50 gives it that card, and leaves Gen 2's untouched.
cat > /tmp/snd-dummy/qengine_models.c <<'EOF'
static const struct dummy_model model_qengine_ac50 = {
	.name = "qengine-ac50",
	.formats = SNDRV_PCM_FMTBIT_S16_LE | SNDRV_PCM_FMTBIT_S32_LE,
	.channels_min = 1,
	.channels_max = 4,
	.rates = SNDRV_PCM_RATE_44100 | SNDRV_PCM_RATE_48000,
	.rate_min = 44100,
	.rate_max = 48000,
};

/* HeadRush's Evil, as the 8-out/2-in S32_LE I2S card its devicetrees give it, at
 * the 96000 Hz it runs. Evil takes every channel a card offers and overruns its
 * buffers past the real count, so each direction is pinned. Flex Prime 5.2.0 runs
 * 48-frame periods, 0.5 ms, which snd-aloop's 4 ms jiffies cannot serve. */
static int qengine_hg_playback(struct snd_pcm_runtime *runtime)
{
	return snd_pcm_hw_constraint_minmax(runtime, SNDRV_PCM_HW_PARAM_CHANNELS, 8, 8);
}

static int qengine_hg_capture(struct snd_pcm_runtime *runtime)
{
	return snd_pcm_hw_constraint_minmax(runtime, SNDRV_PCM_HW_PARAM_CHANNELS, 2, 2);
}

static const struct dummy_model model_qengine_hg = {
	.name = "qengine-hg",
	.playback_constraints = qengine_hg_playback,
	.capture_constraints = qengine_hg_capture,
	.formats = SNDRV_PCM_FMTBIT_S32_LE,
	.channels_min = 2,
	.channels_max = 8,
	.rates = SNDRV_PCM_RATE_96000,
	.rate_min = 96000,
	.rate_max = 96000,
};

EOF
awk -v models=/tmp/snd-dummy/qengine_models.c '
    index(\$0, "static const struct dummy_model *dummy_models[] = {") == 1 {
        while ((getline line < models) > 0) print line
        print; print "\t&model_qengine_ac50,"; print "\t&model_qengine_hg,"; next
    }
    { print }' /tmp/snd-dummy/dummy.c > /tmp/snd-dummy/dummy.c.new
mv /tmp/snd-dummy/dummy.c.new /tmp/snd-dummy/dummy.c
grep -q '&model_qengine_hg,' /tmp/snd-dummy/dummy.c || {
    echo "ERROR: could not add the qengine models to this dummy.c." >&2; exit 1; }
printf 'obj-m := snd-dummy.o\nsnd-dummy-y := dummy.o\n' > /tmp/snd-dummy/Kbuild
make -s -C /usr/src/linux-headers-"\$KVER" M=/tmp/snd-dummy modules
install -D -m 644 /tmp/snd-dummy/snd-dummy.ko /lib/modules/"\$KVER"/updates/snd-dummy.ko
depmod "\$KVER"

# copymods relocates the initrd's own /lib/modules/<kver> into a tmpfs on
# the real root at boot — Ubuntu-cloud-specific (Scott Moser/Canonical),
# Debian doesn't ship it, so inject the same script content here.
mkdir -p /etc/initramfs-tools/scripts/init-bottom
cat > /etc/initramfs-tools/scripts/init-bottom/copymods <<'EOF'
#!/bin/sh
prereqs() {
	local o="/scripts/init-bottom/overlayroot"  p=""
	for p in "\$DESTDIR/" ""; do
		[ -e "\$p\$o" ] && echo "overlayroot" && return 0
	done
}
[ "\$1" != "prereqs" ] || { prereqs; exit; }
. /scripts/functions
set -f
PATH=/usr/sbin:/usr/bin:/sbin:/bin
cmdline=""
myopts=""
if [ -f /proc/cmdline ]; then
	read cmdline < /proc/cmdline
	for tok in \$cmdline; do
		[ "\${tok#copymods=}" != "\$tok" ] || continue
		myopts="\${tok#copymods=}"
	done
fi
myver=\$(uname -r)
if [ ! -d "/lib/modules/\$myver" ]; then
	log_warning_msg "Something odd, no /lib/modules/\$myver in initramfs."
	exit 0
fi
[ -d "\$rootmnt/lib/modules" ] || mkdir -p "\$rootmnt/lib/modules" ||
	{ log_warning_msg "No /lib/modules in target. cannot help."; exit 0; }
if [ -d "\$rootmnt/lib/modules/\$myver" ]; then
	if [ "\${myopts#*force}" = "\$myopts" ]; then
		exit 0
	else
		log_warning_msg "copying over existing modules! due to copymods=force"
	fi
fi
mount -t tmpfs copymods "\$rootmnt/lib/modules" ||
	{ log_failure_msg "failed mount of tmpfs"; exit 0; }
mv "/lib/modules/\$myver" "\$rootmnt/lib/modules" ||
	{ log_failure_msg "failed to copy modules to target root"; exit 0; }
ln -s "\$rootmnt/lib/modules/\$myver" "/lib/modules/\$myver" ||
	{ log_failure_msg "failed to link to modules"; exit 0; }
EOF
chmod +x /etc/initramfs-tools/scripts/init-bottom/copymods

sed -i 's/^MODULES=.*/MODULES=most/' /etc/initramfs-tools/initramfs.conf

# MODULES=most still excludes whole categories (sound, bluetooth, most of
# drm) by design — force these specific ones in regardless. One name per
# line: /etc/initramfs-tools/modules requires it, and a plain unquoted
# \${MODULES[@]} here would collapse the whole array onto a single
# space-joined line instead (confirmed directly — that silently dropped
# every module that wasn't already pulled in some other way, since
# initramfs-tools then read the whole line as one bogus module name).
printf '%s\n' ${MODULES[@]} >> /etc/initramfs-tools/modules
cat > /etc/initramfs-tools/hooks/qengine-on-demand <<'EOF'
#!/bin/sh
[ "\$1" != prereqs ] || exit 0
. /usr/share/initramfs-tools/hook-functions
manual_add_modules ${ON_DEMAND_MODULES[@]}
EOF
chmod +x /etc/initramfs-tools/hooks/qengine-on-demand

echo "--- building initrd ---"
mkinitramfs -o /tmp/$INITRD "\$KVER"

echo "--- verifying target modules made it in ---"
mkdir -p /tmp/verify
unmkinitramfs /tmp/$INITRD /tmp/verify >/dev/null 2>&1
MISSING=""
for name in ${MODULES[@]} ${ON_DEMAND_MODULES[@]}; do
    # ecc: compiled directly into this kernel (modules.builtin), not a
    #   loadable .ko at all — already active, expected to "fail" here.
    # snd_ump: genuinely absent from this kernel build. Universal MIDI
    #   Packet / MIDI 2.0 support, not needed for the MC6000MK2's classic
    #   USB MIDI 1.0 class-compliant interface (snd_seq_midi/
    #   snd_usbmidi_lib handle that fine without it) — expected too.
    # Anything EXPECTED_ABSENT added is a module this architecture's kernel
    # genuinely does not build, and is expected here for the same reason.
    case "\$name" in
        ecc|snd_ump$EXPECTED_ABSENT) continue ;;
    esac
    pattern=\$(echo "\$name" | sed 's/[_-]/[-_]/g')
    # Compiled into the kernel, so there is no file to find and nothing missing.
    # Ubuntu builds in a good deal that Debian leaves as modules: evdev, loop,
    # vfat, and on arm64 virtio_blk and drm.
    if grep -Eq "/\${pattern}\.ko\$" /lib/modules/"\$KVER"/modules.builtin; then continue; fi
    # .xz is Debian's module compression, .zst Ubuntu's.
    if ! find /tmp/verify -regextype posix-extended -regex ".*/\${pattern}\.ko(\.xz|\.zst)?" | grep -q .; then
        MISSING="\$MISSING \$name"
    fi
done
if [ -n "\$MISSING" ]; then
    echo "WARNING: these modules didn't make it into the built initrd:\$MISSING" >&2
fi

# Written under other names and renamed over the real ones at the end, so a
# build stopped partway never leaves a truncated kernel another build would take.
cp /tmp/$INITRD /out/.$INITRD.part
cp /boot/vmlinuz-"\$KVER" /tmp/$VMLINUZ

# QEMU's -kernel wants a plain arm64 Image, which carries "ARMd" at offset 56.
# Debian's vmlinuz is one. Ubuntu 26.04's arm64 vmlinuz is not: it is an EFI stub
# holding dozens of devicetrees and, in a PE section named .linux, the kernel as
# an EFI zboot image, which is a second small EFI program around a zstd stream.
# Handed to -kernel as it comes, the guest sits at PC 0x200 with a silent console.
# So peel both layers. Each is checked for rather than assumed, so a release that
# drops one of them still comes out right. armhf's vmlinuz is an ordinary zImage.
if [ "$ARCH" = arm64 ] &&
   [ "\$(dd if=/tmp/$VMLINUZ bs=1 skip=56 count=4 2>/dev/null)" != ARMd ]; then
    echo "--- unwrapping the EFI kernel image ---"
    apt-get install -y -qq python3-minimal zstd >/dev/null 2>&1
    python3 - /tmp/$VMLINUZ <<'PYEOF_INNER'
import struct, subprocess, sys
path = sys.argv[1]
data = open(path, "rb").read()
if data[56:60] != b"ARMd" and data[4:8] != b"zimg":
    # A PE file: find the section table and take .linux.
    pe = struct.unpack_from("<I", data, 0x3c)[0]
    count = struct.unpack_from("<H", data, pe + 6)[0]
    table = pe + 24 + struct.unpack_from("<H", data, pe + 20)[0]
    for i in range(count):
        entry = table + 40 * i
        if data[entry:entry + 8].split(bytes(1))[0] == b".linux":
            vsize, _, rsize, roff = struct.unpack_from("<IIII", data, entry + 8)
            data = data[roff:roff + min(vsize, rsize)]
            break
    else:
        sys.exit("no .linux section in this kernel image")
if data[4:8] == b"zimg":
    # EFI zboot: payload offset and size at 8 and 12, the compression's name at 24.
    off, size = struct.unpack_from("<II", data, 8)
    kind = data[24:32].split(bytes(1))[0].decode()
    tool = {"zstd": ["zstd", "-dc"], "gzip": ["gzip", "-dc"]}.get(kind)
    if tool is None:
        sys.exit("kernel is compressed with " + kind + ", which this does not unpack")
    data = subprocess.run(tool, input=data[off:off + size], stdout=subprocess.PIPE, check=True).stdout
if data[56:60] != b"ARMd":
    sys.exit("what was unwrapped is still not an arm64 Image")
open(path, "wb").write(data)
PYEOF_INNER
fi
cp /tmp/$VMLINUZ /out/.$VMLINUZ.part
chmod 644 /out/.$VMLINUZ.part /out/.$INITRD.part

# Which kernel these two files are. Both distributions write the same names, and
# what a guest can be given depends on which it is: KERNEL_HDA says whether this
# kernel can drive QEMU's ich9-intel-hda.
if find /tmp/verify -name 'snd-hda-intel.ko*' | grep -q .; then HDA=1; else HDA=0; fi
cat > /out/.$VMLINUZ.info.part <<EOF
KERNEL_DISTRO=$DISTRO
KERNEL_IMAGE=$IMAGE
KERNEL_VERSION=\$KVER
KERNEL_HDA=\$HDA
EOF
if [ ! -s /out/.$INITRD.part ] || [ ! -s /out/.$VMLINUZ.part ]; then
    echo "ERROR: output file(s) missing or empty" >&2
    exit 1
fi
# The old kernel goes first and the new one comes last, so a build stopped
# between the renames leaves no kernel, which the next build rebuilds, rather
# than an old kernel beside a new initrd.
rm -f /out/$VMLINUZ
mv -f /out/.$VMLINUZ.info.part /out/$VMLINUZ.info
mv -f /out/.$INITRD.part /out/$INITRD
mv -f /out/.$VMLINUZ.part /out/$VMLINUZ
echo "--- done: kernel \$KVER ---"
DOCKER_SCRIPT

# `docker run --platform` does not re-pull: if the tag is already cached for a
# different architecture Docker reuses that image, so the platform actually used
# depends on pull order. build_image pulls for the platform and pins the result.
IMAGE_ID="$(build_image "$DOCKER_PLATFORM" "$IMAGE")"
build_docker_run kernel --rm --platform "$DOCKER_PLATFORM" \
    -v "$OUT_DIR:/out" \
    -v "$INNER_SCRIPT:/inner.sh:ro" \
    "$IMAGE_ID" bash /inner.sh

if [ ! -s "$OUT_DIR/$INITRD" ] || [ ! -s "$OUT_DIR/$VMLINUZ" ]; then
    echo "FAILED: expected output files are missing from $OUT_DIR" >&2
    exit 1
fi

echo ""
echo "Built: $OUT_DIR/$VMLINUZ  ($DISTRO)"
echo "       $OUT_DIR/$INITRD"