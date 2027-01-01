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

QEngine hides side panels that have only sockets and labels. Turn off Hide side panels without controls in Settings to show them.

Settings lists the emulation backends your host can use for armv7 and arm64 separately. Automatic follows the CLI. OpenGL acceleration uses virgl when available and defaults to on. Emulation, host audio and graphics changes take effect when you start or restart a guest.

QEngine also remembers jog sensitivity, macOS haptics, the sidebar, inspector and screen-only view.

## Controls
Scroll over a fader or knob to adjust it. QEngine remembers the positions you set for each running guest when you switch instances. Pitch faders and bipolar knobs snap to the centre. On the Prime 4 G2, push an FX paddle up to lock it, back to centre to release it or down for a momentary effect.

Hold Cue with the mouse and drag onto Play on the same deck to keep playing when you let go. Turn off Slide from Cue to Play and across pad zones in Settings to keep a mouse press on its original control.

Right-click a button or pad to hold it while you use other controls. An amber outline marks each hold. Right-click again to release one or press Escape to release them all. QEngine also releases them when you switch guests or views, give up control or the window loses focus. Turn off Right-click to latch buttons and pads in Settings to disable this.

The Prime 4 G2, MPC Live III and MPC XL show four colours per pad. In split mode, drag within a pad to play each quarter you enter. In single-note mode the pad stays held. The Prime 4 G2 also sends the pointer position in XY mode. Rebuild older instances for split pad input or if pad colours or main meter readings are missing after you reconnect.

## Touch
On the Prime 4 G2 panel, each finger holds one control until you lift it. You can use the mouse, turn a knob and tap the LCD together. Losing focus, switching views or releasing input ends all gestures.

Wayland supplies touchscreen contacts through Qt Quick. On macOS 27 or later, build with matching Qt GuiPrivate headers for direct touch through AppKit, including Sidecar. Indirect trackpad gestures keep their usual behaviour.

Rebuild older JP24 instances for multitouch inside the LCD. The first pointer still works over VNC. The [guest bridge](engine/DISPLAY.md#touch) handles additional fingers on the same touchscreen.

## Sessions
Start boots a disposable guest. Restart discards the session's disk changes. Stop quits QEMU immediately. Closing the window leaves the guest running. Use the [CLI](CLI.md) to list or stop detached runs.

QEngine takes control when it connects to a guest if the input is free. Turn off Take control when connecting in Settings to start as a viewer. Release input before sending a CLI press or tap. Switching instances releases input automatically. Legacy Engine accepts only one viewer, so switch away before capturing through the CLI.

USB attaches a raw disk image read-only. Console shows recent serial output. With control, press Enter to send a line to the guest. Close Console to free the serial port for other tools. Inspector shows ports, VNC updates and MIDI traffic. Use `--log-input` to log pointer events to stderr.

| Shortcut | Action |
| --- | --- |
| Ctrl+I | Take or release input |
| Ctrl+Shift+S | Switch between the panel and the LCD |
| Ctrl+Tab | Next instance |
| F11 | Toggle fullscreen. Move to the top edge to show the toolbar. |
| Escape | Release latched buttons and pads, or leave fullscreen if none are held |

## Checks
Add `-DQENGINE_DESKTOP_TESTS=ON` when configuring with Qt Test installed. Start two disposable guests through the CLI, with a prepared JP24 first. Run `build/desktop/desktop/desktop-check FIRST SECOND` with their instance names. The check replays mouse and touch input through the window, including two faders, Shift and a pad, jog and crossfader, knob and LCD, cancellation, focus loss and instance switching. It writes screenshots under `build/`. On a headless Linux host set `QT_QPA_PLATFORM=offscreen` and `QT_QUICK_BACKEND=software`.

Run `build/desktop/desktop/desktop-check --library /path/to/JP24-update.img` from a separate checkout with an empty library and the usual build and boot prerequisites. It creates a temporary Prime 4 G2 instance, checks layout previews, boots before and after failed and cancelled rebuilds, enables MONTERO and removes the instance. Run `build/desktop/desktop/desktop-check --preferences` to check that settings survive a restart. The checks use their own settings.

Run `build/desktop/desktop/desktop-check --rfb` to check pointer order and release against an idle VNC server, including a partial update and a dropped connection.

Run `build/desktop/desktop/desktop-check --layouts` to check the panels, paddle lock, wheel input, centre detents, pad colours and screen-only fallback. It saves Prime 4 G2, MPC Live III and RANE SYSTEM ONE previews at two window sizes under `build/`, including the turned platter.

Run `build/desktop/desktop/desktop-check --decks NAME` on a freshly booted disposable Prime 4, Prime 4+ or Prime 4 G2 with different layer colours to check both deck selectors and jog rings.

Use `--switch FIRST SECOND` with two Prime 4 G2 instances to check mixer positions across switches. Start the first as a disposable guest and play a steady tone on deck 1 to check the channel and main meters too. The second can be stopped.

With a disposable JP24 or ACVG guest ready, run `build/desktop/desktop/desktop-check --feedback NAME` to check all 64 pad lights and send a blank line to the serial console.

Run `build/desktop/desktop/desktop-check --slides NAME` on a disposable JP24, ACVG or ACVC guest to drag across all four pad zones. On JP24 it also slides from Cue to Play on deck 1.

Start disposable ACVG, NH08S and JP24 guests with MIDI enabled. Run `build/desktop/desktop/desktop-check --ownership ACVG_NAME NH08S_NAME JP24_NAME` from the checkout. It checks LCD input, competing CLI taps and switching guests while a test QMP connection stalls.

Run the [touch check](../scripts/test/README.md#device-checks) first to confirm that Engine’s touchscreen receives two contacts. With a track loaded and the waveform visible on a disposable JP24 guest, release input and run `build/desktop/desktop/desktop-check --pinch NAME`. The beat markers should move closer together.

See the [playback check](../scripts/test/README.md) to measure audio through the panel.
