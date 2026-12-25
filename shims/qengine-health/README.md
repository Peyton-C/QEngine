# qengine-health
`qengine-health` sends a heartbeat from the UI thread of MPC, Force and MPC Sample to QEngine's collector, `healthcollector`, which `qengine health` reads. The `ci` and `desktop` [profiles](../../docs/BUILDING.md#profiles) preload it. Engine's probe of the same name is a MONTERO mod, in `shims/montero/mods`.

## Heartbeat
These applications are built on JUCE, whose UI runs on the main thread: one loop waits in `poll` on a message queue, an eventfd, and handles what comes. The library hooks `poll` and `eventfd`. It takes the first eventfd the main thread makes while JUCE has it named `JUCE Message Thread` as the queue, and sends a heartbeat, at most four a second, each time that thread goes to wait on it. A thread that is busy, stuck or waiting on something else sends nothing.

The loop may sleep for as long as nothing happens, so the library cuts a sleep on the queue longer than 500 ms into 500 ms pieces and beats between them. The application sees one `poll`, with its own timeout. MPC's timers wake the loop more often than that by themselves, and `shortened_sleeps` in the health report counts the times they did not. One that keeps rising is an application whose timers have stopped: its UI thread answers, and nothing asks it to do anything.

A heartbeat shows that the UI thread reached its queue. It does not show that the screen was drawn, that a touch was handled well, or that audio plays. A dialog or a menu runs its own loop on the same queue and beats as well.

It sends the process's PID and start time, a random generation, the build's ID, a sequence number, the time on `CLOCK_MONOTONIC` and the count of shortened sleeps, and nothing of what the application holds.

## In the application
| Case | What the library does |
| --- | --- |
| Any other process with the preload: the launcher, `crashpad_handler`, a fork, an MPC started by MPC or by a shell of its | Passes the calls on and sends nothing |
| An MPC whose parents have all exited | Takes it for the application. The collector keeps to the first while that lives |
| A thread other than the UI's | Goes straight to the next `poll` |
| No collector, or one that does not keep up | Drops the heartbeat. The gap shows in the sequence |
| The application out of file descriptors | Drops the heartbeat, which reads as a stale UI |
| A JUCE that names its thread or makes its queue otherwise | Sends nothing, and health stays at `awaiting_first_sample` |
| A message queue closed and made again in the same process | Sends nothing more, which reads as a stale UI |

It exports its two hooks alone, finds the next ones through libc's own `dlsym`, and makes its own system calls directly, so it can stand before or after another preloaded library, an OpenMPC addin included.

## Build
`build_mpc_rootfs.sh` compiles it with the application's executable and the build's ID, and refuses one that exports more than its hooks or needs a glibc after 2.34. MPC 2.x has an older glibc and goes without the probe. MPC 3.9.1, 3.10.0 and 3.11.0 and MPC Sample 1.3.0 and 1.4.0 have the loop described here.
