# QEngine desktop
Build with CMake 3.21, a C++17 compiler and Qt 6.5 or later with Quick, Quick Controls, Quick Dialogs and Concurrent. Qt 6.6 or later with matching GuiPrivate headers lets the scene graph upload just the changed rectangle. The software renderer and builds without those headers upload the full frame.

```sh
cmake -S . -B build/desktop -DCMAKE_BUILD_TYPE=Release -DQENGINE_DESKTOP=ON
cmake --build build/desktop --parallel
build/desktop/desktop/qengine-desktop
```

Run from the checkout or set `QENGINE_ROOT` to its absolute path. Select an [instance](../scripts/build_scripts/INSTANCES.md) or pass `--instance NAME`. QEngine matches the product code to a panel or variant in `layouts/`. Devices without a layout show the guest screen alone.

## Library
Choose New Device, pick the product and its update image, then name the instance. Advanced options include the root filesystem size, MONTERO for Engine and an audio card override for armv7 Engine. QEngine shows the build log as it runs. Cancel build stops the current job.

Right-click an instance to start or stop it, open its folder or copy its SSH command. Stop it before editing, rebuilding or removing it. Edit rebuilds with the new settings. Rebuild uses the saved settings. For a custom root filesystem size, use Edit and enter the size again. Both keep the data disks. Remove permanently deletes the instance folder and its disks after confirmation.

Choose Preview layout to browse panels and their finishes without firmware. You can turn a platter or move a fader in preview. Select an instance to return to its display. A drawn control sends input only when the layout maps it and the guest provides MIDI. Screen mode keeps the device bezel around the LCD.

QEngine saves the accelerator, host audio, GL over VNC, jog sensitivity and macOS haptics. The first three take effect on the next start. Automatic uses the same accelerator selection as the CLI. QEngine also remembers the sidebar, inspector and screen-only view.

## Touch
On the Prime 4 G2 panel, each finger holds one control until you lift it. You can use the mouse, turn a knob and tap the LCD together. Losing focus, switching views or releasing input ends all gestures.

Wayland supplies touchscreen contacts through Qt Quick. On macOS 27 or later, build with matching Qt GuiPrivate headers for direct touch through AppKit, including Sidecar. Indirect trackpad gestures keep their usual behaviour.

Rebuild older JP24 instances for multitouch inside the LCD. The first pointer still works over VNC. The [guest bridge](engine/DISPLAY.md#touch) handles additional fingers on the same touchscreen.

## Sessions
Start boots a disposable guest. Restart discards the session's disk changes. Stop quits QEMU immediately. Closing the window leaves the guest running. Use the [CLI](CLI.md) to list or stop detached runs.

Selecting a running instance attaches a viewer. Take control before using the LCD, panel or USB menu. Release input before sending a CLI press or tap. Switching instances releases input automatically. Legacy Engine accepts only one viewer, so switch away before capturing through the CLI.

USB attaches a raw disk image read-only. Console shows recent serial output. Inspector shows ports, VNC updates and MIDI traffic. Use `--log-input` to log pointer events to stderr.

| Shortcut | Action |
| --- | --- |
| Ctrl+I | Take or release input |
| Ctrl+Shift+S | Switch between the panel and the LCD |
| Ctrl+Tab | Next instance |
| F11 | Toggle fullscreen. Move to the top edge to show the toolbar. |
| Escape | Leave fullscreen |

## Checks
Add `-DQENGINE_DESKTOP_TESTS=ON` when configuring with Qt Test installed. Start two disposable guests through the CLI, with a prepared JP24 first. Run `build/desktop/desktop/desktop-check FIRST SECOND` with their instance names. The check replays mouse and touch input through the window, including two faders, Shift and a pad, jog and crossfader, knob and LCD, cancellation, focus loss and instance switching. It writes screenshots under `build/`. On a headless Linux host set `QT_QPA_PLATFORM=offscreen` and `QT_QUICK_BACKEND=software`.

Run `build/desktop/desktop/desktop-check --library /path/to/JP24-update.img` from a separate checkout with an empty library and the usual build and boot prerequisites. It creates a temporary Prime 4 G2 instance, checks layout previews, boots before and after failed and cancelled rebuilds, enables MONTERO and removes the instance. Run `build/desktop/desktop/desktop-check --preferences` to check that settings survive a restart. The checks use their own settings.

Run `build/desktop/desktop/desktop-check --rfb` to check pointer order and release against an idle VNC server, including a partial update and a dropped connection.

Run `build/desktop/desktop/desktop-check --layouts` to render each panel and variant and check the screen-only fallback. It saves Prime 4 G2, MPC Live III and RANE SYSTEM ONE previews at two window sizes under `build/`, including the turned platter.

Start disposable ACVG, NH08S and JP24 guests with MIDI enabled. Run `build/desktop/desktop/desktop-check --ownership ACVG_NAME NH08S_NAME JP24_NAME` from the checkout. It checks LCD input, competing CLI taps and switching guests while a test QMP connection stalls.

Run the [touch check](../scripts/test/README.md#device-checks) first to confirm that Engine’s touchscreen receives two contacts. With a track loaded and the waveform visible on a disposable JP24 guest, release input and run `build/desktop/desktop/desktop-check --pinch NAME`. The beat markers should move closer together.

See the [playback check](../scripts/test/README.md) to measure audio through the panel.
