# armv7 Engine OS
QEngine builds RK3288 Engine OS firmware for QEMU. Install Docker, QEMU, Python 3 and e2fsprogs, then point `--firmware` at an update image, a zipped image, or a desktop updater. QEngine detects the application layout and builds the matching runtime.

## Build
```sh
scripts/build_scripts/new_instance.sh --name sc5000-1.0.1 \
    --product-code JP07 --firmware SC5000-Prime-FW-Updater-1.0.1-Mac.zip
scripts/qemu/run_instance.sh --name sc5000-1.0.1
```

For current firmware, use the same commands with its image and instance name. Each instance owns its rootfs, data disk and host ports. QEngine shares the armhf kernel between instances and builds it on demand.

| Option | Effect |
| --- | --- |
| `--product-code JP07` | Selects the device identity; QEngine records it across `--force` rebuilds |
| `--force` | Rebuilds the rootfs and keeps the data disk |
| `--montero` | Builds MONTERO for Qt 6 Engine; refused on Qt 5, which armv7 Engine ships up to 4.3.4 |
| `--size BYTES` | Changes the rootfs size from its 4 GiB default |

## Legacy firmware
QEngine recognises `/usr/JP07/JP07`, or a product-named application under `/usr/Engine`, such as `JP07`, `JC16` or `NH08`, on glibc older than 2.34, and builds `dtshim` and `qmlrotate` against that firmware's libraries and Qt headers. Qt 5.15.2 firmware renders landscape and gets no `qmlrotate`, so it needs no headers. It installs a static VNC-to-touch bridge, selects software rendering, selects the device's landscape rotation and supplies four virtual CPUs. It keeps the vendor Mali stack and does not inject the newer `-skipFirmwareUpdate` option.

SC5000 1.0.x keeps its native Qt 5.5.1 runtime. QEngine builds a matching raster scenegraph plugin and adds `qt55vnc` to serve its offscreen display. OpenGL textures receive transparent raster placeholders, so shader-drawn waveforms and effects are unavailable. The first build downloads the pinned Qt sources; later builds reuse the matching artifacts.

Connect your VNC viewer to the `Engine VNC` address printed by `run_instance.sh`. The separate QEMU VNC address shows the guest console. A Qt 5.5 startup dialog can appear blank until a tap redraws it. On Qt 5.9 and 5.12, use a viewer that asks for 32-bit colour and the cursor: Qt's VNC server crashes Engine when a viewer keeps its announced pixel format or leaves without having taken the cursor. With vncdo, pass `--pixel-format bgrx8888`.

| Firmware | Product code | Application | Display and input |
| --- | --- | --- | --- |
| SC5000 1.0.1, 1.0.2, 1.0.3 | JP07 | `/usr/JP07/JP07` | Landscape UI and startup-notice taps after cold boot |
| SC5000 1.2.0 | JP07 | `/usr/JP07/JP07` | Landscape UI and touch taps |
| SC5000 1.2.2 | JP07 | `/usr/Engine/JP07` | Landscape UI and touch taps |
| SC5000 1.3.1 | JP07 | `/usr/Engine/JP07` | Landscape UI and touch taps |
| SC5000 1.4.0, 1.4.1 | JP07 | `/usr/Engine/JP07` | Landscape UI; startup notice dismissed and Source closed with single taps |
| SC5000 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JP07 | `/usr/Engine/JP07` | Landscape UI; startup notice dismissed and Source closed with single taps after cold boot |
| SC5000M 1.3.1, 1.3.2, 1.4.0, 1.4.1, 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JP08 | `/usr/Engine/JP08` | Landscape UI; startup notice dismissed and Source closed with single taps after cold boot; one 1.6.1 boot stalled before the UI appeared |
| SC6000 1.5.1, 1.5.2, 1.5.3, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JP13 | `/usr/Engine/JP13` | Landscape UI; startup notice dismissed and Source closed with single taps after cold boot; one 1.6.2 boot stalled before the UI appeared |
| SC6000M 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JP14 | `/usr/Engine/JP14` | Landscape UI; startup notice dismissed and Source closed with single taps after cold boot; one 1.5.2 boot stalled before the UI appeared |
| Prime 2 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JC16 | `/usr/Engine/JC16` | Landscape UI; startup notice dismissed and Source closed with single taps |
| Mixstream Pro 2.0.1, 2.1.0-2.1.2, 2.2.0-2.2.2, 2.3.0-2.3.2 | NH08 | `/usr/Engine/NH08` | Landscape UI with demo library; update notice dismissed with single taps after cold boot |
| Prime GO 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JP11 | `/usr/Engine/JP11` | Prime GO layout on a full battery; startup notice dismissed and Source closed with single taps |
| Prime 4 1.3.2, 1.3.3 | JC11 | `/usr/Engine/JC11` | Landscape UI; startup-notice touch verified, source browser stays open |
| Prime 4 1.4.1 | JC11 | `/usr/Engine/JC11` | Landscape UI; settings touch navigation worked once, but the shortcut did not reopen settings after a cold boot |
| Prime 4 1.4.0, 1.5.1, 1.5.2, 1.6.0, 1.6.1, 1.6.2, 2.0.0 | JC11 | `/usr/Engine/JC11` | Landscape UI; startup notice dismissed and Source closed with single taps |

Pass the product code the application is named after, such as `JP08` for SC5000M or `JC16` for Prime 2. From 1.6.0 every device runs the same `Engine` binary and takes its identity from the devicetree, so any image of 1.6.0 or later builds as any of these codes. Build Prime GO as `JP11`; the fake battery keeps it up. Prime 4 1.3.x's Qt 5.9 runtime needs a 270-degree correction, and Qt 5.12 already renders in landscape. Earlier SC5000 firmware needs the 90-degree correction.

Firmware 1.5.2 and later omit Qt development headers. Extract the headers from an SC5000 1.4.1 instance, then set `LEGACY_QT_HEADERS` when building either version. QEngine checks the Qt minor version and links against the target firmware's libraries.

```sh
mkdir -p build/qt512-headers
debugfs -R 'rdump /usr/qt/include build/qt512-headers' build/instances/sc5000-1.4.1/rootfs.img
LEGACY_QT_HEADERS="$PWD/build/qt512-headers/include" \
    scripts/build_scripts/new_instance.sh --name sc5000-1.5.2 \
    --product-code JP07 --firmware SC5000-1.5.2-Update.img.zip
```

On macOS, use `/opt/homebrew/opt/e2fsprogs/sbin/debugfs` if `debugfs` is outside your `PATH`.

QEngine builds `alsashim` against the guest libraries for every product on the Qt 5.12.6 runtime, 1.5.1 to 2.0.0. It converts PCM formats and rates, exposes four playback channels, hides loopback capture and runs at buffer scale 4. At Engine's own 512-frame ring the 1.5.x builds, Prime 2 and Prime 4 included, never start their audio threads and stop before drawing. This configuration is automatic; `QEMU_AUDIO=off` is not required.

| Legacy `instance.env` setting | Default |
| --- | --- |
| `ENGINE_VNC_PORT` | A host port derived from the instance name, forwarded to the touch bridge on guest port 5900 |
| `SMP` | `4`, required by Engine's CPU-affinity setup |
| `DISPLAY_MODE` | `vnc`, for the guest console |

Colored icons use shaders that the software renderer cannot draw. Loopback audio underruns, playback and MIDI binding remain unverified, and touch testing covers single taps. Dismiss missing-controller notices with Ignore; tap the hardware warning to continue on 1.0.1. This path does not provide a virtual control surface. Other products and firmware versions on this path are untried. `Ctrl+,` opens the settings menu in the tested 1.2.0 and 1.2.2 guests; its binding exists but was not verified on 1.3.1.

## Later firmware
Later Engine builds use EGLFS/KMS and Mesa with virgl in a GL display mode. QEngine replaces the Mali stack on Qt 5.15.2 firmware and adds the matching virgl driver on firmware that already ships Mesa. The shims and Mesa it installs are built on bookworm and need glibc 2.34 or later, so Mixstream Pro 2.3.x and SC LIVE 2 2.3.3, which pair Qt 5.15.2 with glibc 2.32, take the legacy path instead. Use `--no-gl` to rasterize on the guest CPU. HeadRush uses this builder too; see [BUILD_HEADRUSH.md](BUILD_HEADRUSH.md).

QEngine installs `touchbridge`, `midisurface`, the devicetree shim and QEngine's drop-in for the application's unit. The data disk uses the single `az01-internal` partition, the same layout as Gen 1 MPC. Direct use of `build_armv7_engine_rootfs.sh` defaults to the shared `build/rootfs_out.img`; use instances to keep devices apart.

Three units fail at boot without affecting Engine: `az0x-info`, which reads the devicetree without `dtshim`, `az0x-loadpin-trustpoints`, for a kernel security module the guest does not run, and `xmos-update`, which looks for the Prime 4 audio interface. Engine may also report "Incompatible Format" at start for one of QEngine's disks, such as the SC6000's `az01-data`; tap Ok.

See [INSTANCES.md](INSTANCES.md) for instance settings and [Engine OS](../../docs/engine/README.md) for the runtime mechanisms.
