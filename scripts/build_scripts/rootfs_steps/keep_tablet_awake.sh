# JP24 5.4.0 suspends the tablet after two idle seconds. Waking it delays
# the first tap. QEMU's keyboard and mouse share its USB IDs, so also match
# the product string on the USB device itself.
keep_tablet_awake() {
    local rules="${1:-/mnt/rootfs}/etc/udev/rules.d"
    mkdir -p "$rules"
    cat > "$rules/99-qengine-tablet.rules" <<'RULE'
ACTION=="add", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="0627", ATTR{idProduct}=="0001", ATTR{product}=="QEMU USB Tablet", ATTR{power/control}="on"
RULE
}
