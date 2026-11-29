# Performance

How to measure memory, CPU and wake-ups of the session, and where the numbers stand. The frame
time targets are in [`../decisions/0001-rendering.md`](../decisions/0001-rendering.md).

## How to measure

Measure when a change is about memory, CPU or wake-ups: before and after, with release builds of
both sides from the same worktree and its own target directory, on the same machine. Live
numbers are read from `/proc` only; nothing restarts the running session. The tools are in
`crates/testing/bench` and run on a headless compositor in a private session
(`PrivateSession`): their own session bus and a fresh temporary home with every XDG base
directory and runtime directory, as `ci/hermetic.sh` gives tests, so neither they nor the apps
they start reach the running session or the person's files, settings and saved windows. Only
`--live` lets a tool use the real home and session bus.

- **The whole session at idle:** `bande-idle --binaries <dir>` runs the compositor, the shell,
  the services and the apps found in `<dir>` with a private home folder and reports RSS and
  wake-ups per process with windows open, minimized, locked, and locked with the displays off.
- **One client's memory and CPU:** `bande-footprint` starts a client as a shell client on a
  2928×1818 output at 1.5×, lets it settle (`--settle <seconds>`), optionally moves the pointer
  over it, and prints RSS + swap, device memory, threads and CPU per pointer move. Device memory
  is the GPU driver's `drm-total-*` in `/proc/<pid>/fdinfo`, once per DRM client, plus
  lavapipe's `/memfd:allocation` mappings. For an exact number read `Anonymous` from
  `/proc/<pid>/smaps_rollup`. `BANDE_RENDERER=gpu` or `=cpu`
  picks the path.

  ```sh
  cargo build --release -p bande-bench -p bande-shell
  target/release/bande-footprint --hover 2864,70,2600,900 target/release/bande-shell
  ```
- **An app without windows:** `bande-background <binary>=<app id>[,background]…` starts each app
  on the same output with a private bus and home folder (first with `--background` when
  `,background` is given), opens its window, closes it with Close Window and reopens it
  (`--cycles`), and prints anonymous and resident memory and wake-ups in each state and the time
  until each window shows.
- **Frame times:** `bande-session-bench` runs the compositor in-process with the shell, Files and
  Terminal (`bande-terminal` in `target/release` or on `PATH`) and replays
  typical actions (pointer over Files, dragging a window, typing, scrolling, the launcher, the
  overview, a context menu, banners, resizing); it prints the CPU time to record and submit a frame
  (p50/p99), the GPU time of its submission from timestamps (p50/p99), CPU per frame and pixels
  repainted. `bande-toolkit-bench` measures the toolkit sample (`crates/testing/sample`).
- **Response to a control:** `bande-response <bande-settings> <bande-spell> <pane> <label>…` runs
  Settings on that pane with the spelling service and `org.bande.Config` on a 2560×1440 output at
  144 Hz, acts on each named switch or choice through AT-SPI, and prints the time to the first
  frame that shows the change, to the last change, to the accessible state and to the service's
  first signal.
- **Files at 100 000 items:** `bande-files-bench` drives `FilesView` in-process over a folder of
  100 000 files and prints UI-thread time per step.
- **Flips:** the simulator in `clock.rs`'s tests drives the same logic against a display with a commit cut-off in the gate.
- **Wake-ups by hand:** sum `voluntary_ctxt_switches` over `/proc/<pid>/task/*/status` twice
  and divide by the interval; the threads' `comm` shows which one wakes. `bande-idle` counts the
  same. Leave out `nonvoluntary_ctxt_switches`: they are preemptions of a running thread, and
  they grow with whatever else loads the machine.
- **Size:** `cargo build --profile dist -p <package>` (the packages' profile: fat LTO, one
  codegen unit, `panic = "abort"`, stripped); crate counts with
  `cargo tree -e normal -p <package> --prefix none | sort -u | wc -l`.

lavapipe draws on the CPU, so its GPU memory shows up as process memory; real GPU numbers
need a real GPU.

## Footprint

Under `bande-idle` on amd64 with an Intel GPU (installed dist binaries, 2928×1818 at 1.5×) the
compositor holds about 80 MB RSS, the shell 95 MB (release build; 75–80 MB PSS, 45 MB of it
anonymous), the screenshot tool 40 MB and every session service 4–11 MB, each asleep in `epoll`.
`bande_log::init` fixes the allocator's thresholds at 1 MiB, so larger blocks are returned as they
are freed (an unfixed threshold grows with them and keeps decoded pictures resident). Every process that draws with wgpu also holds GPU memory
(on an integrated GPU this is system memory): about 190–310 MiB each, which `bande-footprint`
shows as device memory. Hidden windows drop their renderer after 30 s, decoded wallpapers are freed
once uploaded (the other appearance's at once, redrawn from the cache when shown), and animations, sampling and timers run only while something on screen needs
them, so an idle process should not wake at all. A redraw whose scene is unchanged commits nothing,
so a D-Bus change that does not alter what is shown wakes only the client, never the
compositor; the status hub forwards Wi-Fi signal changes only when the shown level changes.
A redraw wakes its client once more, at the frame callback: when a commit asks for one, the
compositor holds the buffer it replaces and sends its `wl_buffer.release` in the same flush as
the frame callback and presentation feedback of the frame that shows the new buffer.

On the GPU an app's window costs two window-sized dma-bufs, its image atlas, Vello's depth
buffer and the device's 8–64 MiB allocation blocks: under `bande-footprint` on an Intel UHD 630,
Calculator holds about 26 MiB of GPU memory and Files and Settings about 50 MiB. A frame damages
only what changed, so pointing at Calculator's close button makes the compositor repaint about
1 200 pixels a frame. It also encodes only the items and glyphs that reach what changed, so a
small change costs the same CPU in a full window as in an empty one: Terminal with a spinner and a
line of streamed text (25 frames/s, headless compositor, two changed lines) takes about 1.6 ms of
CPU a frame.

Under `bande-session-bench` on that GPU, on two cores (`taskset -c 0,1`) of a loaded machine, a
frame of a menu that opens or closes takes the GPU at most 3.7 ms and repaints 0.22 Mpx on average,
the launcher at most 4.4 ms, the overview 7.2–7.8 ms at the median (up to 24 ms for the frames that draw
its whole blur), dragging a window 3.7 ms and pointing at a window 0.1 ms; recording and submitting
a frame takes the CPU 0.1–0.5 ms at the median. On lavapipe with two cores dragging a window takes about 19 ms a
frame, resizing 34 ms and the overview 70 ms. A banner's surface is only the banners' column, up
to the display edge they slide over, so its first picture uploads that column (about 5 MB on the
benchmark's display rather than 21 MB for all of it); the surface covers the display only while
Notifications shows, which closes when pressed beside it.

## Start-up

An app reads the installed fonts on a thread from its first instruction while it claims its
name on the session bus and connects to the compositor, draws its first frame on the CPU and
opens the Vulkan device on another thread, loading only the drivers of the machine's render
nodes. Launching an app that is already running forwards the request over D-Bus; the running
process opens the window with the fonts it already has. Under `bande-background` on the same
machine (loaded), Calculator's window shows about 90 ms after a first launch and 40–50 ms after
a relaunch, Files after 170 ms and 55–80 ms, Settings after 190–240 ms and 50–75 ms.

## What wakes when idle

Everything else waits on an event: Wayland, D-Bus signals with match rules narrowed to what is
shown (UPower only for its display device), inotify, pidfds for child processes, PipeWire and
eventfds. These are the only timers left; each runs only while its condition holds.

| What | When | Why |
| :--- | :--- | :--- |
| Compositor | every 10 s | systemd watchdog (`WatchdogSec=20s`) |
| The login window's compositor | every 10 s | re-arms `alarm(20)`, which ends a hung login window |
| Night light | at the next scheduled change | real-time deadline; clock and time zone changes are events |
| Night light fading | every 250 ms through the 60 s scheduled fade, every 50 ms through the 1.5 s fade when switched | 240 steps of at most about 25 K, too small to see |
| Bar clock, the lock screen's clock | at each minute boundary while drawn | the display unit; a clock waits for its frame before it arms the next minute, and the compositor sends no frame while locked (the bar) or with the displays off, so neither wakes then |
| The login window's clock; Calendar's today while on screen | at each minute boundary | the display unit |
| Countdowns (log out, screenshot timer), Now Playing | at each second boundary while shown | the display unit |
| Notifications | when an age label next changes, while open | the display unit (minutes, hours, midnight) |
| Banners, alarms, calendar alerts | at their deadline | real deadlines |
| System Monitor, the low memory window | every 2 s while a window is on screen | `/proc` has no change events |
| Settings' Sound pane, Quick Settings with an input device | 20 times a second while on screen | the input level meter |
| A spinner or an indeterminate progress bar | every frame while shown | the animation |
| Automatic appearance (portal) | at the next sunrise or sunset | real-time deadline |
| Stall watch (compositor) | once, 6 s after the event loop got busy | catches an event loop that does not come back |
| Disk space (automount) | every 10 min, with a minute of timer slack | free space has no kernel event; the slack lets the kernel fire it with another wake-up |
| Resource reports (`bande-reporter resources`, a system service) | every 10 min, with 5 minutes of timer slack, also at the login window | samples every unit's CPU, wake-ups and writes; nothing signals a runaway process |
| Software Update (`bande-update-check.timer`) | once 5 to 20 min after login, then daily | see [Updates](session.md#updates) |
| Server health (automount) | every 8 s while a server is connected | a server that stops answering sends nothing |
| Files | once a day | emptying old Trash items |
| Files, a server folder in the active window | every 10 s | servers send no change events; re-lists the folder and reads its free space off the UI thread |
| Glance and Player while playing with controls shown | twice a second | the position from the media engine |
| Mail | IDLE renewed every 25 min; full sync every 15 min; polling every 5 min only without IDLE | servers drop IDLE after 30 min and IDLE watches only the inbox |
| Calendar | CalDAV every 5 min, subscriptions hourly | CalDAV has no push |

Two system bus signals still wake an idle session. NetworkManager updates the joined access
point's `Strength` a few times a minute; the status hub redraws only when the shown bars change,
but each signal wakes four threads of the shell (zbus's `async-io` reactor and connection
executor, the device watcher and the device reader), about 0.3/s in all with the bar clock.
Settings reads `hostnamed`, `timedated` and `localed` when it starts; they exit 30 s later and
their `NameOwnerChanged` wakes Settings once (about 20 wake-ups). zbus cannot match a
well-known sender locally, so a `MessageIterator` whose rule names only a sender also receives
every other signal of its connection: give such a rule a path or an interface too, as Settings
does for BlueZ.

Installed amd64 dist binaries are 15–38 MB for each GUI program (`bande-shell` 38, Settings 34,
Files about 34, Mail 32, Viewer 31, the compositor about 25, Calculator 17) and 2–9 MB for each
service. Every GUI binary carries its own copy of
the toolkit, Vello, wgpu, Parley and zbus, including about 2.9 MB of ICU segmentation data for
Thai, Lao, Khmer, Burmese and CJK text. They stay separate binaries, linked with packed relative
relocations ([decision 0006](../decisions/0006-separate-gui-binaries.md)).
