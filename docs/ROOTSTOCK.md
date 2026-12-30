# Rootstock
QEngine prefers [Rootstock](https://github.com/steelbrain/rootstock) for arm64 guests on amd64 Linux. You need access to `/dev/kvm`, a steady host clock and a compatible CPU with AVX2. QEMU checks the host and monitor at launch. Armv7 still uses TCG on amd64.

## Setup
Install QEngine's [build dependencies](BUILDING.md) and the [Rootstock QEMU build dependencies](https://github.com/steelbrain/rootstock/blob/v0.1.0-beta.6/docs/qemu.md). Include the development packages for libslirp, SDL2, virglrenderer, EGL and PipeWire. Keep the system QEMU installed for TCG.

From the QEngine root, build the QEMU fork. Its source sits beside the build directory, as Meson refuses a source tree inside it.

```sh
mkdir -p build/rootstock
git clone --branch steelbrain/reims-vgpu-v11.2.0 https://github.com/steelbrain/qemu-reims-vgpu build/rootstock-qemu
git -C build/rootstock-qemu checkout c1e550be190bddbf69fcaed5217f54ed2223f513
(
    cd build/rootstock
    ../rootstock-qemu/configure --target-list=aarch64-softmmu --enable-rootstock --enable-slirp \
        --enable-sdl --enable-opengl --enable-virglrenderer --enable-pipewire --disable-docs
    ninja qemu-system-aarch64
)
```

Then take the monitor from the beta 6 release. An older monitor or QEMU fork refuses the generic kernel, so update both together.

```sh
curl -L https://github.com/steelbrain/rootstock/releases/download/v0.1.0-beta.6/rootstock-0.1.0-beta.6-x86_64.tar.gz |
    tar xzO rootstock-0.1.0-beta.6-x86_64/monitor/monitor.bin > build/rootstock/rootstock.bin
```

## Kernel
Rootstock boots the instance's own kernel. Ubuntu's, the default, uses 48 bits of virtual address space, which the monitor runs more slowly, and its boot time varies from run to run. For the fastest and steadiest boots, build Debian's 16 KiB kernel, which needs only 47.

```sh
scripts/build_scripts/get_kernel.sh --arch arm64 --distro debian-16k
```

Rootstock uses `build/vmlinuz-rootstock-arm64` and `build/initrd-rootstock-arm64` for every instance when both exist. Delete them to go back to each instance's kernel. Other accelerators never use them.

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

The cache can grow to several GiB. Stop the instance before deleting it.
