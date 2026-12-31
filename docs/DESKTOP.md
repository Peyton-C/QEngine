# QEngine desktop
Build with CMake 3.21, a C++17 compiler and Qt 6.5 or later with Quick, Quick Controls, Quick Dialogs and Concurrent. Qt 6.6 or later with matching GuiPrivate headers lets the scene graph upload just the changed rectangle. The software renderer and builds without those headers upload the full frame.

```sh
cmake -S . -B build/desktop -DCMAKE_BUILD_TYPE=Release -DQENGINE_DESKTOP=ON
cmake --build build/desktop --parallel
build/desktop/desktop/qengine-desktop
```

Run from the checkout or set `QENGINE_ROOT` to its absolute path. Select an [instance](../scripts/build_scripts/INSTANCES.md) or pass `--instance NAME`. The desktop previews the Prime 4 G2 panel before boot. Other products show their VNC screen.

## Sessions
Start boots a disposable guest. Inspector lets you change host audio and GL for the next start. Restart discards the session's disk changes. Stop quits QEMU immediately. Closing the window leaves the guest running. Use the [CLI](CLI.md) to list or stop detached runs.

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
Add `-DQENGINE_DESKTOP_TESTS=ON` when configuring with Qt Test installed. Start two disposable guests through the CLI, with a prepared JP24 first. Run `build/desktop/desktop/desktop-check FIRST SECOND` with their instance names. The check taps the LCD, presses Play and Cue, drags pitch and switches instances during a jog drag. It writes screenshots under `build/`. On a headless Linux host set `QT_QPA_PLATFORM=offscreen` and `QT_QUICK_BACKEND=software`.

See the [playback check](../scripts/test/README.md) to measure audio through the panel.
