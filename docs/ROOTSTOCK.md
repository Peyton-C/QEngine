# Rootstock
QEngine prefers [Rootstock](https://github.com/steelbrain/rootstock) for arm64 guests on amd64 Linux. You need access to `/dev/kvm`, a steady host clock and a compatible CPU with AVX2. QEMU checks the host and monitor at launch. Armv7 still uses TCG on amd64.

## Setup
Install QEngine's [build dependencies](BUILDING.md) and the [Rootstock QEMU build dependencies](https://github.com/steelbrain/rootstock/blob/7bdc44ed07dcb01cb990bd48c8432b12ab04d81e/docs/qemu.md). Include the development packages for libslirp, SDL2, virglrenderer, EGL and PipeWire. Keep the system QEMU installed for TCG.

From the QEngine root, build the QEMU fork and a separate kernel. The ordinary Ubuntu kernel requests 48 bits of virtual address space, one more than Rootstock accepts. Debian's 16 KiB kernel boots with QEngine's initramfs and finds the rootfs by UUID.

```sh
mkdir -p build/rootstock
git clone --branch steelbrain/reims-vgpu-v11.2.0 https://github.com/steelbrain/qemu-reims-vgpu build/rootstock/src
git -C build/rootstock/src checkout e6526f92eeb8cac9c63cb0b63fe97f28c14f71cd
(
    cd build/rootstock
    src/configure --target-list=aarch64-softmmu --enable-rootstock --enable-slirp \
        --enable-sdl --enable-opengl --enable-virglrenderer --enable-pipewire --disable-docs
    ninja
)
scripts/build_scripts/get_kernel.sh --arch arm64 --distro debian-16k
```

Copy the x86_64 release's `monitor/monitor.bin` to `build/rootstock/rootstock.bin`. To build the tested beta 5 monitor with rustup, run these commands instead.

```sh
git clone https://github.com/steelbrain/rootstock build/rootstock-monitor
(
    cd build/rootstock-monitor
    git checkout 7bdc44ed07dcb01cb990bd48c8432b12ab04d81e
    cargo build --profile dist -p monitor --target x86_64-unknown-none
    cargo run -p run-vm --example flat target/x86_64-unknown-none/dist/monitor ../rootstock/rootstock.bin
)
```

## Launch
Use an existing [instance](../scripts/build_scripts/INSTANCES.md). Automatic selection falls back to TCG if the probe fails. An explicit request stops instead.

```sh
scripts/qemu/run_instance.sh --name jp24-5.4.0
scripts/qemu/run_instance.sh --name jp24-5.4.0 --accel rootstock
scripts/qemu/run_instance.sh --name jp24-5.4.0 --accel tcg
```

| Setting | Default |
| --- | --- |
| `QEMU_BIN` | `build/rootstock/qemu-system-aarch64`, then `qemu-system-aarch64` on PATH for the probe |
| `ROOTSTOCK_MONITOR` | `build/rootstock/rootstock.bin` |
| `ROOTSTOCK_STORE` | `rootstock.store` beside the rootfs, one translation cache per instance |
| `SMP`, `MEM` | Four vCPUs and 3072 MiB under Rootstock |
| `QEMU_NET=off` | Omits the NIC, SSH and guest VNC forwarding for QEMU builds without libslirp |

Rootstock uses `build/vmlinuz-rootstock-arm64` and `build/initrd-rootstock-arm64` together. Other accelerators keep the instance's kernel and initrd. The cache can grow to several GiB. Stop the instance before deleting it.
