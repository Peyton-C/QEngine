# Sourced before arch_devices.sh so a failed probe leaves normal QEMU discovery
# alone. The monitor checks the CPU, KVM access, clock and ABI together. A CPU
# feature list alone misses hosts on which Rootstock cannot safely run.
rootstock_probe() {
    local dir="$BUILD_DIR/rootstock" bin monitor store kernel initrd
    monitor="${ROOTSTOCK_MONITOR:-$dir/rootstock.bin}"
    kernel="$BUILD_DIR/vmlinuz-rootstock-arm64"
    initrd="$BUILD_DIR/initrd-rootstock-arm64"
    [[ -f "$monitor" && -r "$monitor" && -s "$monitor" ]] || { echo "missing or unreadable $monitor"; return 1; }
    bin="${QEMU_BIN:-$dir/qemu-system-aarch64}"
    if [[ -z ${QEMU_BIN:-} && ! -x $bin ]]; then bin=qemu-system-aarch64; fi
    if [[ ${QEMU_NET:-on} != off ]] && ! "$bin" -machine virt -netdev help 2>&1 | grep -x user >/dev/null; then
        echo "$bin lacks user networking. Build with --enable-slirp or set QEMU_NET=off."
        return 1
    fi
    "$bin" -machine none -nodefaults -display none \
        -accel "rootstock,monitor=${monitor//,/,,},check=on" || return 1
    # Rootstock locks the store. Keep it beside the disks so unrelated
    # instances can run concurrently, including direct run_qemu.sh launches.
    store="${ROOTSTOCK_STORE:-$(dirname "$ROOTFS_IMG")/rootstock.store}"
    QEMU_BIN="$bin"
    # Since beta 6 the monitor also runs the generic kernels, whose 48 bits of
    # address it refused before. Debian's 16 KiB kernel is still faster, so it
    # is used wherever it was built. See docs/ROOTSTOCK.md.
    if [[ -s "$kernel" && -s "$initrd" ]]; then
        # Read by run_qemu.sh after sourcing this file.
        # shellcheck disable=SC2034
        KERNEL_IMG="$kernel"
        # shellcheck disable=SC2034
        INITRD_IMG="$initrd"
    fi
    ACCEL="rootstock,monitor=${monitor//,/,,},store=${store//,/,,}"
    SMP="${SMP:-4}"
    MEM="${MEM:-3072}"
}

case "${ACCEL:-}" in
    rootstock) ;;
    rootstock,*) echo "ERROR: use ACCEL=rootstock and ROOTSTOCK_MONITOR or ROOTSTOCK_STORE." >&2; exit 1 ;;
    '') [[ -n ${ROOTSTOCK_MONITOR:-} || -e $BUILD_DIR/rootstock/rootstock.bin ]] || return 0 ;;
    *) return 0 ;;
esac
if [[ "$(uname -s):$(uname -m):${ARCH:-arm64}" != Linux:x86_64:arm64 ]]; then
    [[ ${ACCEL:-} == rootstock ]] || return 0
    echo "ERROR: Rootstock requires an arm64 guest on x86_64 Linux." >&2
    exit 1
fi
if ! rootstock_probe >&2; then
    if [[ ${ACCEL:-} == rootstock ]]; then
        echo "ERROR: Rootstock unavailable. See docs/ROOTSTOCK.md." >&2
        exit 1
    fi
    echo "WARNING: Rootstock unavailable, using the normal accelerator." >&2
fi
