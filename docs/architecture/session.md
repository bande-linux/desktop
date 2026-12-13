# Session services

A desktop needs a good deal of invisible infrastructure: clipboard, locking, notifications,
portals, power, authentication, audio, input methods. This document describes what Bande
provides and how. Behaviour decisions are in [behaviour.md](behaviour.md).

## Core services

```mermaid
graph LR
    subgraph "Session subsystems"
        T1_CLIP[Clipboard and selection<br/>wl_data_device, zwp_primary_selection, ext-data-control-v1]
        T1_LOCK[Screen lock and idle<br/>ext-session-lock-v1, ext-idle-notify-v1, idle-inhibit-v1]
        T1_NOTIF[Notification daemon<br/>org.freedesktop.Notifications with actions]
        T1_PORTAL[XDG portal backend<br/>xdg-desktop-portal-bande: Settings, FileChooser, Screenshot, ScreenCast, Wallpaper]
        T1_POLKIT[Polkit agent<br/>org.freedesktop.PolicyKit1 authentication agent]
        T1_AUDIO[Audio and media keys<br/>PipeWire, WirePlumber per-device memory, volume OSD]
        T1_POWER[Power management<br/>UPower battery, logind lid and sleep inhibitors]
        T1_INPUT[Input methods<br/>zwp_text_input_v3 and zwp_input_method_v2: Fcitx5, IBus]
        T1_LAUNCH[Launcher and search<br/>desktop entries, apps, files, settings]
        T1_A11Y[Accessibility<br/>AccessKit trees on AT-SPI2]
        T1_ENV[Session startup<br/>environment import, D-Bus activation]
    end
```

### Clipboard (`bande-clipboard`)

- The compositor offers `wl_data_device_manager` v3, `zwp_primary_selection_device_manager_v1`
  and `ext_data_control_manager_v1` on one seat; selections go to the keyboard-focused client
  only, and data control to `bande-clipboard` alone ([behaviour](behaviour.md)).
- The daemon takes over each new clipboard and primary selection once it has read it, so copied
  contents outlive the source app; a source silent for two seconds is skipped.
- It keeps a clipboard history (not the primary selection): the last 100 copies of seven days,
  at most 16 MiB each and 64 MiB in all, in `$XDG_STATE_HOME/bande/clipboard` (folder 0700,
  files 0600). Copies marked `x-kde-passwordManagerHint: secret` or
  `application/x-nspasteboard-concealed-type` are never kept. The launcher reads it through
  `org.bande.Clipboard` (`Items`, `Content`, `Paste`, `Remove`, `Clear`); Screen Sharing reads
  the newest text (`Text`), is told of a new copy by `Changed` (no contents) and copies a
  viewer's text with `CopyText`, which goes into the history like any copy; `Text` and
  `CopyText` answer only the main process of `bande-screen-sharing.service`.

### Screen lock and idle (`bande-lock`, `bande-power`)

- Locking is built on `ext-session-lock-v1`. If the lock screen crashes the session stays
  locked: the compositor draws a blank frame and a new locker may take over.
- **Idle** ([`config.kdl`](overview.md#configuration) `idle`; Settings ▸ Privacy & Security ▸ Lock
  screen for the screen saver and password, Settings ▸ Power ▸ When inactive for display off and sleep): the
  displays dim 10 s before the screen saver or the display turning off, whichever comes first
  (default 5 and 10 min). The screen saver is the lock screen resting (clock and date over the
  blurred wallpaper), so the saver hands over to the lock without a second surface. Input or
  waking fades in the picture, name and password field (see `behaviour.md`); a minute without
  input clears the field and rests again.
- "Require password after screen saver begins or display is turned off" (default immediately)
  is a grace period: until it passes, any input dismisses the saver. Locks from `Super+L`,
  logind, sleep and the power button always ask: `bande-power` requires the password on
  logind's `Lock` and on `PrepareForSleep` before it lets the computer sleep, even when the
  saver already rests within its grace period. Only the idle lock `bande-power` asks for gets
  one: a lock someone else asked logind for (`Super+L` included, also on a resting lock screen, where it ends the grace period) never does. The grace period
  is `org.bande.Power`'s `PasswordRequired` property, which ends at a fixed time on the boot
  clock however long an inhibitor holds the display awake. The lock screen asks on the first
  input and believes a "no" only when the name's owner (its process handle from
  `GetConnectionCredentials`) is the `MainPID` of `bande-power.service` in the user's service
  manager and answers within a second; any other answer, an error or a timeout requires the
  password for the rest of that lock. `bande-power` is not dumpable, so other processes of the
  user cannot trace it. This keeps out a process that takes the name or answers in its place;
  code of the user that rewrites their own services or `config.kdl` can still lengthen the
  grace period, so it adds no new trust.
- The computer sleeps with the display unless `suspend-after` is later or `"never"`, and only
  when logind's `CanSuspend` is `yes` (otherwise Sleep leaves the menus and the sleep row in
  Settings shows Never and says why). A virtual machine never sleeps when idle: a sleeping guest looks like a crash and
  loses its network, and Settings says so on the sleep row. Sleep never comes before the display turns off; Settings says so on a row
  whose choice is overridden.
- On a computer with a battery, every sleep Bande asks for (idle, the menus, the lock screen, the
  power button, the lid), plugged in or not, is logind's `SuspendThenHibernate` when
  `CanSuspendThenHibernate` is `yes` and the system would resume: the kernel knows a resume device
  (`/sys/power/resume`, set from `resume=` or the initramfs) and the command line has no
  `noresume`. Otherwise it is plain `Suspend`. `bande-power` ships
  `/usr/lib/systemd/sleep.conf.d/50-bande.conf` (`HibernateDelaySec=3h`,
  `HibernateOnACPower=no`), which only `SuspendThenHibernate` reads. It overrides
  `/etc/systemd/sleep.conf`, as every drop-in overrides the main file; an administrator changes it
  with a drop-in in `/etc/systemd/sleep.conf.d/` (a later name, or `50-bande.conf` there to mask
  it). On battery the computer hibernates after 3 hours asleep, or sooner when the battery,
  discharging, reaches 5 % (ACPI `_BTP` alarm or systemd-sleep's discharge estimate), so a laptop
  left in a bag for days keeps its charge. On the charger it stays suspended and wakes at once:
  systemd-sleep restarts the 3 hours at each check while on AC, so a laptop unplugged while asleep
  hibernates about 3 hours later. Where the firmware has no battery alarm,
  systemd-sleep wakes briefly to read the battery (about hourly, or from the discharge rate it
  learned). Settings ▸ Power ▸ When inactive says whether sleep can hibernate, or why not ("isn't
  set up" without a resume device), and when, from the effective `HibernateDelaySec=` and
  `HibernateOnACPower=` (the main file, then the drop-ins by name, `/etc` masking `/usr/lib`, read
  the way systemd does). Nothing in the session wakes a sleeping computer except an alarm or timer the user set in Clock; `mem_sleep` is the kernel's.
- **The lid**: closing it locks the session and the computer sleeps at once, unless Settings ▸
  Power keeps it running on power or a display is connected (logind's `Docked`), where it keeps
  running with the built-in panel off. `bande-power` holds logind's `handle-lid-switch` inhibitor
  while it keeps the computer running, and while sleep on the lid would hibernate later, which it
  then asks for itself on UPower's `LidIsClosed`. Otherwise logind's own lid handling sleeps
  (plain `Suspend`): `bande-power` lets go when the lid closes with a display connected or
  someone's `sleep` block inhibitor held, since logind's lid ignores those
  (`LidSwitchIgnoreInhibited=`), so playing audio or an app never keeps a closed laptop awake.
  When the administrator sets `HandleLidSwitch=` or `HandleLidSwitchExternalPower=` in
  `logind.conf` or its drop-ins, the lid is logind's alone, except Keep running. Letting go of the
  inhibitor with the lid closed (unplugging with Keep running, a display disconnected) needs no
  request: logind re-checks a closed lid on every pass of its event loop. A wake with the lid still
  closed (a charger, a USB device) sleeps again 30 s later, as logind's `HoldoffTimeoutSec=` does. When logind leaves the lid alone (an
  inhibitor, or `HandleLidSwitch=` or `HandleLidSwitchExternalPower=` set to `ignore`), the
  compositor locks the session on closing it unless the computer is `Docked`.
- **A sleep that fails** (the boot clock did not move past the monotonic one between
  `PrepareForSleep` true and false) posts a "The Computer Didn't Sleep" notification, replacing
  the last one. With the lid closed `bande-power` tries once more 30 s later, then leaves the lid
  to logind.
- **Keeping the display awake**: a playing video holds off dimming, display off and the lock,
  whichever path the player uses:

  | Path | Used by | Bande |
  |---|---|---|
  | `org.freedesktop.ScreenSaver.Inhibit` | Firefox, Chromium/Electron | `bande-power`, held until `UnInhibit` or the caller leaves the bus |
  | `org.freedesktop.portal.Inhibit`, idle flag | sandboxed apps | `xdg-desktop-portal-bande` forwards it to `org.freedesktop.ScreenSaver` |
  | logind `idle` block inhibitor (`systemd-inhibit --what=idle`) | scripts | `bande-power` follows logind's `BlockInhibited` |
  | `zwp_idle_inhibitor_v1` on a surface | Player, Glance, mpv, Chromium, Firefox | the compositor, while the surface's window is on screen (covered or not); not while minimized |

  `bande-power` holds one logind `idle` inhibitor per `ScreenSaver` request, so every one shows
  in `systemd-inhibit --list`. Behind a lock the user started, nothing holds the display awake:
  it turns off after a minute, as without a video. Idle time restarts when the last inhibitor ends, so a finished
  film does not lock the screen at once.
- **Keeping the computer awake** only holds back idle sleep; Sleep in a menu, the power button
  and the lid always work, so these are not logind `sleep` block inhibitors (those would turn
  an explicit Sleep into an administrator prompt). Any app's running PipeWire stream (not a
  paused one, the system's filters or Bande's event sounds), the portal's suspend flag
  (`org.bande.Power.KeepAwake`) and someone else's logind `sleep` inhibitor keep it awake;
  after the last one the computer sleeps after a full `suspend-after`. Audio alone keeps the
  computer but not the display awake; CPU load, builds and MPRIS keep nothing awake. On battery
  a stream holds sleep off for at most 30 minutes past the sleep time and not at all once UPower
  warns the battery is `Low`, since a game, a call app or a silent web page may keep one open.
- The power button: the compositor holds logind's `handle-power-key` inhibitor while its user
  session is active and logind's configuration leaves `HandlePowerKey=` unset, and on a press
  shorter than five seconds locks the session through logind and asks for `Suspend` when
  `CanSuspend` is `yes`.
- **Lock screen** (`crates/shell/lock`): date, time, the user's picture (AccountsService
  `IconFile`, or the initial on the accent colour) and name, and a secure field. PAM
  (`/etc/pam.d/bande-lock`) runs off the UI thread with a progress row after 200 ms; a rejected
  password clears and shakes the field. The compositor sets logind's `LockedHint`.
  Where the content does not fit, `LockView` takes the first of `ARRANGEMENTS` that does: the clock
  and picture shrink and move up, then the clock goes to the corner and the users beside the power
  buttons. Users that do not fit in the row come into it as they are focused or chosen.
- **`bande-power`** (`crates/services/power`) locks the session through logind before sleep,
  holding a `delay` inhibitor until `LockedHint` is set or 3 s pass (below logind's
  `InhibitDelayMaxSec` of 5); with every display off `LockedHint` comes once the lock screen has
  drawn, so the first frame on wake is the lock screen. Its idle state machine maps the compositor's
  `ext-idle-notify-v1` thresholds to dim, saver, password required, display off and suspend; it
  skips locking a locked session and turns the display off after 60 s on a lock it did not
  start or after waking. When the lock and the display turning off come together (no screen
  saver), the display turns off once `LockedHint` is set, at most 5 s later, so the lock is
  presented and sleep need not wait for it. A wake nobody unlocks (a wake alarm, a charger, a spurious wake)
  sleeps again after 2 minutes without input when idle sleep is on. Dimming lowers each display with real brightness control to a quarter of its level.
  On battery it switches to the `power-saver` mode when UPower warns the battery is `Low` (or
  always, with "Use Power Saver on battery") and back to the previous mode on power.
  Battery alerts follow UPower's `WarningLevel`: a "Low Battery" notification at `Low`, replaced
  by one that stays at `Critical` or `Action`, which says what UPower's `GetCriticalAction` will
  do (sleep, hibernate or shut down with unsaved work lost). The compositor follows `Lock` on the session's own
  logind path (from `GetSession("auto")`; logind never signals on `session/auto`).
- **Display brightness**: `bande-power` serves one model for all displays,
  `org.bande.Brightness` (`Displays`, `SetLevel`, `Refresh`), so Settings and Quick Settings
  never block on hardware. Brightness only changes a display's own light, never a software
  darkening, so a display without real control gets no bar. Internal panels (`eDP`, `LVDS`,
  `DSI`) use logind's `Session.SetBrightness`; monitors use VCP 0x10 over DDC/CI, natively on
  `/dev/i2c-N`, one worker thread each. Writes go out at most every 250 ms with the last level
  always sent, because a monitor's memory wears and its bus is slow. A monitor keeps its own
  level: it is read on connect, never written; a plugged-in monitor is asked again after 1, 3 and
  8 s, since many answer late. `bande-power` loads `i2c-dev` and gives the active session
  `uaccess` to the I2C adapters of PCI display controllers only, never other buses.

### XDG desktop portal backend (`xdg-desktop-portal-bande`)

The backend (`crates/services/portal`) lives in `/usr/libexec` and is D-Bus activated through
its user unit. `x-bande-portals.conf` (picked when `XDG_CURRENT_DESKTOP=X-Bande`) sends every
interface to Bande; no GTK or GNOME backend is used. Its dialogs are modes of
`bande-file-chooser`, one process per request, so the portal never links the toolkit; a
dialog that cannot start fails the request with response 2.

- **FileChooser**: the Bande Open and Save dialogs (open, save, save many, filters, choices,
  folders, cancellation). `bande-file-chooser` answers on standard output and exits 0 when
  chosen, 1 when cancelled. It has the Files sidebar, a path bar, a sortable list with
  type-to-jump, Save As with the name selected up to its extension, "Replace?", New Folder, Show
  Hidden Files (`Ctrl+H`), Recent (the files Files lists there, from `recently-used.xbel` and
  launcher usage, without Search's excluded folders), a search field (`Ctrl+F`) that finds names
  below the shown folder through the search index, or by walking it outside the home folder (in
  Save, activating a result opens its folder), and remembers the last folder per app in
  `$XDG_STATE_HOME/bande/file-chooser-folders`. It is attached to the asking window
  (`parent_window` through `zxdg_importer_v2`, which every `bande-app` window exports) and modal
  through `xdg_dialog_v1`.
- **Access**: the permission question behind Screenshot, Wallpaper, Camera, Location and
  Background (the frontend exports none of these without it): an alert with the frontend's
  texts, Don't Allow and Allow, and each choice as a checkbox or pop-up. Allow is response 0.
- **AppChooser**: Open With for OpenURI. The frontend opens the default app itself unless asked
  or there is a real choice; the dialog lists the candidates with a search field and returns the
  app id with an xdg-activation token. `UpdateChoices` reaches the open dialog on standard input.
- **Wallpaper**: a local picture is copied to `$XDG_DATA_HOME/backgrounds/` (a portal or download
  path may not last) and set as both the light and dark wallpaper; `set-on` is not told apart,
  since the lock screen shows the wallpaper. The preview the app asks for is the user's consent,
  so the frontend's own Access dialog is skipped.
- **Email**: builds a `mailto:` URI (with `attachment=` paths from the document portal) and opens
  the default mail app with the caller's activation token.
- **Inhibit**: the idle flag takes an `org.freedesktop.ScreenSaver` inhibitor from `bande-power`,
  the suspend flag `org.bande.Power.KeepAwake`; closing the request releases both. Logout and
  user switch are not inhibited (Log Out asks running apps to quit instead). Monitors report
  `screensaver-active` from `LockedHint`; there is no query-end.
- **Notification** (version 2): posts to `org.freedesktop.Notifications` with `desktop-entry`,
  urgency from the priority and markup reduced to text; a picture is kept in
  `$XDG_RUNTIME_DIR/xdg-desktop-portal-bande/pictures` while used. An `app.` action goes to the
  app's `org.freedesktop.Application.ActivateAction` with the activation token, any other is
  signalled as `ActionInvoked`.
- **Background**: `GetAppState` asks the compositor's `org.bande.Apps` for apps with a mapped
  window (keyed by Flatpak id) and passes on its changes; `NotifyBackground` allows, since a
  background app keeps its running dot in the Taskbar rather than a prompt. The frontend writes
  the autostart file itself, hence `xdg-desktop-portal (>= 1.20)`.
- **DynamicLauncher**: "Add this web app to Applications?" with the icon, an editable name and the
  address. `RequestInstallToken` trusts only the app stores the other backends trust (GNOME
  Software, AppCenter, Discover).
- **GlobalShortcuts** (version 2): only for calls from `xdg-desktop-portal`, and never for an app
  with no app id (one started outside an app scope). `BindShortcuts` takes at most 32 shortcuts
  with ids of up to 64 bytes and descriptions cut at 256 characters, and binds
  nothing until the user answers "Allow <app> to use keyboard shortcuts?", which lists each new
  shortcut with its description and proposed keys in a list that scrolls: the `preferred_trigger` when it holds Super or
  both Ctrl and Alt, is no system shortcut and nobody has it. Per shortcut the user keeps it,
  records other keys or unticks it; Don't Allow declines them all. Every answer is remembered, a
  declined shortcut as one without keys, so the app is asked only about shortcuts it has not
  asked for before. `ConfigureShortcuts` shows the same list for the app's shortcuts. Bindings
  are kept per app id in `$XDG_STATE_HOME/bande/global-shortcuts` (the portal and Settings change
  it holding `global-shortcuts.lock`), which the compositor follows:
  it takes a bound chord before the focused app (not while locked or while shortcuts are
  inhibited) and signals `org.bande.GlobalShortcuts.Activated` and `Deactivated` to the portal
  only, which emits them for the app's sessions. The portal follows the file too and emits
  `ShortcutsChanged` when an app's shortcuts change outside `BindShortcuts`. Settings ▸ Keyboard
  Shortcuts lists them under App Shortcuts, where the keys can be recorded again or turned off.
- **Account**: "Share your name and picture with <app>?"; Share returns the login, the
  AccountsService `RealName` (else the passwd name) and the picture as a `file://` URI.
- **Secret**: only for calls from `xdg-desktop-portal` itself, hands a sandboxed app the 64-byte
  key kept in the keyring under its `app_id`.
- **Print**: `PreparePrint` shows the Bande print dialog and remembers the choice under a token;
  `Print` with that token goes straight to `bande-printd`, without one it shows the dialog with
  the app's PDF as the preview.
- **Settings** (version 2): `org.freedesktop.appearance` from `org.bande.Config`: `color-scheme` 1
  for dark (the default, what clients assume until the portal answers) and 2 for light
  (Automatic is dark from sunset to sunrise at the time zone's main city, 19:00 to 07:00 when it
  is unknown), `accent-color` the exact Datum colour, `contrast`. `org.bande.appearance` carries
  `frame-tint`, `text-size` and `window-buttons` (`left` or `right`) for the toolkit and the
  compositor. `org.gnome.desktop.interface` serves the icon
  theme, fonts, cursor and animations, `org.gnome.desktop.sound` `event-sounds`, and
  `org.gnome.desktop.wm.preferences` `button-layout` from `window-buttons`
  (`:minimize,maximize,close`, or `close,maximize,minimize:` on the left), so GTK, libadwaita,
  Firefox and Qt put their window controls on the same side in Bande's order and move them when
  it changes.
- Not implemented: InputCapture, RemoteDesktop, Clipboard and Usb; Lockdown is
  the frontend's default (nothing locked down).

**Capture lives in the screenshot tool.** The portal has no Wayland connection: Screenshot and
ScreenCast forward to `org.bande.Screenshot`, served by `bande-screenshot`, which the compositor
starts as a shell client and so holds the trusted connection that sees the capture globals. That
service answers only the owner of the portal's bus name, and sandboxed apps cannot reach it past
the Flatpak bus proxy. Capture runs on its own event queue and thread, so it never waits for the
UI.

- **Screen sharing**: `SelectSources` shows every display and open window (other workspaces and
  minimized included) as live thumbnails, keyboard-driven and published to screen readers.
  `Start` opens one PipeWire `Video/Source` per source (shared memory, at most 60 frames per
  second and only on change), with the cursor embedded or hidden as asked. While anything is
  shared a screen symbol sits in the Taskbar; clicking it stops sharing and closes the app's
  session. `persist_mode` restore data skips the picker unless a restored window has closed.
- **Screenshot portal**: a non-interactive request takes the whole screen, asking "Allow <app>
  to take a screenshot?" when the frontend has not checked the permission store; an interactive
  one lets the user drag out an area. The PNG goes to `$XDG_CACHE_HOME/bande-screenshot`, not the
  Desktop: the app asked for it, not the user. `PickColor` shows a loupe with the hex value.
- **Screenshot tool**: `Shift+Print` saves one picture per display; `Shift+Super+S` drags out an
  area, with Space switching to a window (taken alone with its corners and a shadow). `Print`
  opens a palette (Entire Screen, Window, Area, Record Entire Screen, Record Area, Options for
  destination, timer and pointer), remembered in `$XDG_STATE_HOME/bande-screenshot/options`. Each
  capture floats as a thumbnail for five seconds that can be dragged into any app or clicked to
  open Markup. Clipboard captures are offered as `image/png` without a file.
- **Markup** (`bande-screenshot --markup <file>`): Crop, Arrow, Rectangle, Text, Highlight,
  Undo, Delete (to the Trash), Copy and Done, which writes the marks into the file. Marks are
  drawn on the picture's own pixels by the CPU renderer, so what is saved is what was shown.
- **Screen recording**: a private PipeWire stream into `gst-launch-1.0`, MP4 (H.264, from
  `gstreamer1.0-plugins-ugly`) or else WebM (VP8). A stop symbol sits in the Taskbar; stopping
  sends end of stream, so the file is finalised. Without GStreamer the palette says what to
  install. Quick Settings' Screen Recording tile asks the compositor for the palette with Record
  Entire Screen chosen (`bande_shell_v1.show_capture_options`, passed on as
  `bande_capture_v1.show_recording_options`); while recording, the tile is on, reading
  `org.bande.Screenshot`'s `Recording`, and stops the recording as Print does.

**Third-party toolkits** follow the appearance:

- libadwaita and GTK 4 read `color-scheme` and `accent-color` from the portal. libadwaita snaps
  the accent to its presets, so the portal writes `~/.config/gtk-4.0/bande.css` (Datum colours as
  libadwaita's variables, header bars drawn like Bande's title bar) and keeps
  `@import url("bande.css");` at the top of the user's `gtk.css`, leaving the rest alone. Its
  unconditional block is the current scheme; media-query blocks let GTK 4.20 and later switch
  live.
- GTK 3 reads the portal only with `GTK_USE_PORTAL=1`, which `bande-session` sets; it then takes
  `gtk-theme`, fonts, `enable-animations`, cursor and text size from the portal and sends its Open
  and Save dialogs to Bande's. A key the portal leaves out falls to GTK's default, not GSettings,
  so the portal serves them all. Adwaita for GTK 3 uses literal colours, so the portal writes the
  themes `Bande` and `Bande-dark` to `$XDG_DATA_HOME/themes`, importing GTK's Adwaita and adding
  the title bar and the accent; serving them as `gtk-theme` switches running GTK 3 apps live.
  Their `gtk-4.0/gtk.css` imports GTK's `Default`, so plain GTK 4 apps are unchanged.
- Qt follows dark mode and uses the portal dialogs through
  `QT_QPA_PLATFORMTHEME=xdgdesktopportal`, set by `bande-session`, once
  `qt6-xdgdesktopportal-platformtheme` is installed; `bande-desktop` does not pull it in, since
  it brings Qt Quick and GTK 3 to a system with no Qt app. Qt runs natively on Wayland through
  `qt6-wayland`, which Qt's packages recommend.

### Audio

- PipeWire and WirePlumber, with per-device volume memory and media keys with an on-screen
  level; `crates/libs/audio` is the client library, and the compositor forwards volume keys to
  the shell over `bande_shell_v1`.
- Device lists leave out a port that is unavailable (judged as WirePlumber's
  `haveAvailableRoutes`, followed live), so Headphones appear only while plugged in. Plugging in
  makes the jack the default once per session (`bande-sound`), and Bluetooth headphones become
  the default output each time they connect; unplugging or disconnecting falls back to the
  previous choice. Filter-chain streams are never listed as apps, and a `hide-parent` node hides
  its raw speaker. Settings ▸ Sound has a balance for stereo outputs, and lists the profiles of
  each card that has a choice (`EnumProfile`, set with `SPA_PARAM_Profile` and saved), so an HDMI
  or DisplayPort output can be switched on; Bluetooth shows High quality (A2DP) and Headset (HFP).
- The display and keyboard brightness keys work the same way, also while locked: 16 steps
  (quarter steps with Shift+Alt) on the display under the pointer or the `kbd_backlight` LED, in
  the volume HUD, which names the display when there are several.

### Accessibility

- Every toolkit widget produces an AccessKit node, published on AT-SPI2 for screen readers
  ([toolkit](toolkit.md)).

### Intent owners

- `bande-settings-intents` and `bande-system-intents` serve [intents](intents.md) (`org.bande.Intents.*`).
  Both are D-Bus activated user units outside every target and end after an idle minute.

### Keyring (`bande-secrets`)

- `crates/services/secrets` is the session's `org.freedesktop.secrets` (`plain` and
  `dh-ietf1024-sha256-aes128-cbc-pkcs7` sessions), idle in epoll. It runs only in a Bande
  session: started by the login socket or by `bande-session.target`, with no D-Bus activation
  file, so in another desktop that desktop's keyring (GNOME Keyring, KWallet) owns the name and
  is activated as before. The login socket is in `sockets.target` because PAM opens the session
  before `bande-session.target` starts. When the socket starts it and logind lists no session of
  the user whose `Desktop` is `bande` (`pam_systemd` registers the session first, as its
  pam-auth-update profile sorts before `libpam-bande-secrets`), it stays off the bus: it answers the
  waiting login messages, following a password change but unlocking nothing, and exits.
- In a Bande session it owns the name before anything else can ask for it: its PAM module
  answers only once the daemon has asked for the name, and runs before GNOME Keyring's
  (`pam-auth-update` orders profiles of one priority by name, descending: `systemd`,
  `libpam-bande-secrets`, `gnome-keyring`), so GNOME Keyring, started by its own PAM module, its
  socket, `graphical-session-pre.target` or D-Bus activation, finds the name taken, logs "another
  secret service is running" and waits in the queue. The daemon asks with `ReplaceExisting` and
  without `DoNotQueue` or `AllowReplacement`: nothing can take the name from it, and it takes the
  name from an owner that allows it. GNOME Keyring 51 does not, so when it already owns the name
  (started by hand or by an app before the session, or after Bande's keyring stopped), the daemon
  keeps running and serving login messages in the bus queue, logs it, posts one notification
  naming the program, or saying it is unknown, with what helps: quitting that program, or
  restarting the computer if it comes back. It takes the name when that program quits and never
  fails or restarts for it (`Type=exec`), so no crash report is made.
- It follows logind (`SessionNew`, `SessionRemoved`): when the user has no Bande session left
  that is not closing, it lets the name go, so another desktop's keyring can answer, and stays
  running; when a Bande session starts it asks for the name again, as at the start.
- It claims the name at once but opens its files only on first use, by an app, Settings or
  NetworkManager, which comes after PAM has finished, so after a module that unlocks the home
  folder (`pam_fscrypt`, `pam_ecryptfs`) whichever order the profiles have. Until then the login
  password from the PAM hook (or the old and new one of a password change, the first old one
  kept when the password changes again) is kept in memory that is never swapped out (`mlock`),
  and zeroed once used; the login password also when the last Bande session ends, a password
  change only once it is made or the daemon exits. A password change follows the keyring's files
  on disk at once, before their first use as well as after it, so the keyring that opens at the
  next sign-in takes the new password even if this service never opened the files. A list read before the files' keyrings and
  items are on the bus (`Collections`, `Items`) holds only what is: the login and session
  keyrings, without items; `PropertiesChanged` then sends the full lists.
- A restart would lock the login keyring and hand the name to a GNOME Keyring waiting in the
  queue, so the service and its socket refuse a manual stop (`RefuseManualStop=yes`), which also
  keeps `dh_installsystemduser`'s upgrade from restarting them: a new version runs once the
  user's service manager starts again, at the first sign-in after every session of the user has
  ended. Removing `bande-secrets` ends the keyring in every signed-in user's service manager
  (its `prerm` runs `systemctl --user --machine=<uid>@ kill bande-secrets.service`), and a
  GNOME Keyring waiting in the queue then gets the name.
- Keyrings are oo7's v1 files in `~/.local/share/bande/keyrings/v1/<name>.keyring` (written 0600
  through a temporary file): `login` (alias `default`), the in-memory `session`, and any an app
  creates. GNOME Keyring's files are not read.
- `libpam-bande-secrets` (pam-auth-update profile `libpam-bande-secrets`, beside GNOME Keyring's own):
  `auth` keeps the typed password, `session` hands it to the daemon over
  `/run/user/<uid>/bande-secrets/pam` only when PAM's `XDG_SESSION_DESKTOP` is `bande` or its
  `XDG_CURRENT_DESKTOP` names `X-Bande`, as every display manager sets them for `pam_systemd` (the
  module checks the socket is the user's, the daemon takes messages only from root; a failed
  send is logged through `pam_syslog`, never the password; a missing socket is no failure), and
  `password` re-encrypts the login keyring, wherever the password is changed (`passwd` at a
  console, over SSH, in another desktop), when the old password opens it and the user's systemd
  instance runs, which holds the socket. A change made without it (by root for another user, or
  with no user instance) leaves the keyring on the old password, and the next unlock offers to
  update it. The lock screen runs `auth` and `account` only, so it unlocks
  nothing; the login keyring stays unlocked while the screen is locked. When the login password
  does not open the keyring, the next unlock offers to update its password or start a new one
  (the old file is kept).
- It is NetworkManager's secret agent (`org.bande.Secrets`, answering only NetworkManager's bus
  name): agent-owned secrets live in the login keyring under libnm's attributes, and new Wi-Fi
  or 802.1X passwords are asked through the keyring prompt. Wi-Fi joined from Bande keeps its
  password system-wide; Enterprise (802.1X) passwords and private-key passwords set in Settings
  are agent-owned, so they stay in the keyring.
- Items record the app that saved them (`bande:creator`); another app sees them locked until the
  user confirms with the keyring password (`bande:allowed` remembers "Always Allow"). The saving
  app, unless it is a Flatpak, may name in `bande:shared` the programs that read and remove its
  item without a question; they never save into it, saving again names them anew, and nobody can
  change who owns the item. Prompts
  are `bande-secrets-prompt` processes, so the daemon never links the toolkit; the daemon is not
  dumpable.
- GnuPG's passphrases and smartcard PINs are asked by the same prompt: `pinentry-bande`
  (`crates/services/pinentry`, package `pinentry-bande`) speaks the Assuan pinentry protocol to
  `gpg-agent` (GETPIN with its texts and SETREPEAT for a new passphrase, CONFIRM, MESSAGE, OPTION,
  SETKEYINFO, cancel) and runs `bande-secrets-prompt --passphrase|--confirm|--message` for each
  question; neither keeps the passphrase longer than the answer (zeroed, not dumpable). It is the
  `pinentry` alternative at priority 95, above `pinentry-gnome3` (90) and `pinentry-qt` (80), and
  outside a Bande Wayland session (no `WAYLAND_DISPLAY`, or `XDG_CURRENT_DESKTOP` without
  `X-Bande`) it executes the first of `pinentry-gnome3`, `pinentry-qt`, `pinentry-gtk-2`,
  `pinentry-fltk`, `pinentry-curses` and `pinentry-tty` that is installed, so other desktops and
  terminals keep their own. It does not register `pinentry-x11`, which is for X11 pinentries.
- SSH asks the same prompt for a key's passphrase or a confirmation when it has no terminal (Git
  in an editor, `ssh-add` from a launcher): the same package ships `/usr/libexec/bande-ssh-askpass`
  as the `ssh-askpass` alternative at priority 40, above `ksshaskpass` (35) and
  `ssh-askpass-gnome` (30), which OpenSSH finds at `/usr/bin/ssh-askpass` with `WAYLAND_DISPLAY`
  set, so the session exports nothing. It runs `bande-secrets-prompt --passphrase`, or `--confirm`
  and `--message` for `SSH_ASKPASS_PROMPT=confirm` and `none` (a security key's touch, whose prompt
  closes when SSH ends the askpass), and prints the passphrase on standard output. Outside a Bande
  session it executes `ksshaskpass`, `gnome-ssh-askpass` or `lxqt-openssh-askpass`.
- Calendar and Contacts keep their account passwords under their app ids (`bande_keyring::Passwords`,
  attribute `account`). "Also use this account for …" leaves the password under
  `org.bande.AccountOffers` (attribute `offer`) with the server and user in
  `~/.local/share/bande/account-offers/`; the item names the other app in `bande:shared`, so it
  reads the password without a question when it adopts the account, saves it as its own and removes
  the offer. The password goes to the offered server, else to the HTTPS server the address's
  domain points to; when that is outside the domain, the app first asks "Sign in at …?". Removing the account first withdraws the offer.

### Updates during a session

The compositor and its private helpers are one build for the life of a session: the compositor
opens `bande-shell`, `bande-lock`, `bande-clipboard` and `bande-screenshot` at start and runs
them through `/proc/self/fd/N`, so a helper relaunched after an update is the build the session
began with (dpkg replaces by rename). A helper re-executing itself uses
`bande_xdg::own_executable()`, never the path.

Apps and services may be newer than the compositor, so the contracts only grow: `bande_app_v1`
and the other protocols add with `since` and clients check `version()`
(`ci/release/check-protocols.py` compares with the last release); `bande_shell_v1` is exempt,
since only held shell clients see it. `org.bande.*` interfaces only grow, and a client treats a
missing property as its default. `bande-audio` reconnects on its own, waiting on inotify for
PipeWire's socket.

### Session startup

- Before starting any shell client, the compositor exports `WAYLAND_DISPLAY`,
  `XDG_SESSION_TYPE`, `XDG_CURRENT_DESKTOP` and `XDG_MENU_PREFIX` to the user manager and D-Bus
  activation. `bande-shell` ships `bande-applications.menu` and a `desktop-directories` folder, without
  which packages that register themselves with `xdg-desktop-menu` get no entry in Search.
- `bande-session` sets `ELECTRON_OZONE_PLATFORM_HINT=auto`, `GTK_USE_PORTAL=1` and
  `QT_QPA_PLATFORMTHEME` (each unless already set), and takes the language and formats from
  `/etc/locale.conf` (or Debian's `/etc/default/locale` where there is none), then
  `~/.config/locale.conf`, into the user manager and D-Bus activation:
  bande-login and a lingering user manager keep what they had, so a choice in Settings would
  otherwise need a restart. The login window reads the same file through
  `bande-greeter-session`.
- Settings ▸ Language & Region writes only the person's file, asking for an administrator only
  when a chosen locale is not generated yet (`bande-locale-helper generate` under `pkexec`,
  `org.bande.locale-helper`). "Use at Login Screen and for New Users" copies the person's
  language and region to the system default through `bande-locale-helper locale`, since Debian
  forbids localed's `SetLocale` even to root; localed is only read. The helper accepts only UTF-8
  names from `/usr/share/i18n/SUPPORTED`, runs `locale-gen --keep-existing` before replacing
  `/etc/default/locale` atomically, and `/etc/locale.conf` too where it is a file of its own
  (it never creates one). It writes the login keyboard (codes checked against xkb's
  `evdev.lst`) to `/etc/default/keyboard`, then applies it to udev and the console.
- Per-app languages are `<app id>=<code>` lines in `$XDG_CONFIG_HOME/bande/app-languages`;
  `spawn_detached` sets `LANGUAGE` for that app and restores the session's value
  (`BANDE_SESSION_LANGUAGE`) for anything it launches.
- `graphical-session.target` starts PipeWire, WirePlumber, `bande-config`, `bande-power`,
  `bande-sound`, `bande-tray`, `bande-indexer`, `bande-automount` and `bande-polkit-agent`.
  `bande-notify`, `bande-spell` (exits after a minute idle) and the portal are D-Bus activated;
  the compositor starts `bande-clipboard`, `bande-shell` (one process for the desktop, bar,
  notifications, Quick Settings and launcher of every display) and `bande-screenshot`. The lock
  screen, greeter, screenshot tool and file chooser stay separate processes: the lock must hold
  the session when the shell crashes, the greeter runs before any session, the screenshot tool
  owns the trusted capture connection, and the portal starts a chooser per request.

### Polkit authentication agent (`bande-polkit`)

`bande-polkit-agent` (`crates/services/polkit`, a user unit wanted by `bande-session.target`)
registers an `org.freedesktop.PolicyKit1.AuthenticationAgent` for the user's logind session and
authenticates through polkit's socket-activated helper at `/run/polkit/agent-helper.socket`
(Debian's helper is not setuid, so an agent cannot run it itself). A helper that cannot start
or stops early is an error in the journal and a refusal to polkitd, never a silent cancel. Each
request is a Datum dialog on an overlay layer with exclusive keyboard focus, one at a time; a
wrong password shakes it and it stays open until the right password or Cancel. The password is
kept in zeroized buffers up to the helper's socket. Settings checks its actions without
interaction and leaves rows changeable when polkit answers with a challenge, so changing them
brings up the dialog.

## Desktop integration

- **System tray** (`bande-tray`): `org.kde.StatusNotifierWatcher` at `/StatusNotifierWatcher`,
  for items registered by bus name or by object path (libappindicator, Ayatana); items and hosts
  drop when their connection leaves the bus. The Taskbar is the host: it shows items that are not
  `Passive`, a click opens the item's `com.canonical.dbusmenu` menu (or `Activate` without one).
  Apps show their own item with `bande_app_menu::StatusItem`.
- **App menus**: an app owns its app id as bus name and exports `com.canonical.dbusmenu` at
  `/org/bande/MenuBar` (`crates/libs/app-menu`, driven by `bande-app`, [apps.md](apps.md)). The
  App menu of a window's menu button shows that tree, a third-party window's menu at the address
  given with `org_kde_kwin_appmenu`, or a GTK window's `org.gtk.Menus` menu bar given on
  `gtk_shell1` (`bande_status::gtkmenu`, with `org.gtk.Actions`). The shell asks only when the
  name has an owner, so it never D-Bus-activates an app. Items marked `x-bande-shell-action`
  (About, Hide, Hide Other Apps, Show All Apps) are performed by the shell through
  `bande_shell_v1`, since an app cannot hide itself.
- **Network and Bluetooth**: NetworkManager and BlueZ for Wi-Fi in Quick Settings and Settings,
  and pairing in Settings (`crates/libs/network`, `crates/libs/bluetooth`); the Taskbar's
  Bluetooth menu and Quick Settings turn Bluetooth on or off and connect, disconnect or forget
  paired devices. The shell and Settings register the pairing agent again whenever `org.bluez`
  gets an owner. While Settings ▸ Bluetooth is open the computer is discoverable, made so again
  when the adapter's `DiscoverableTimeout` ends it, and the page says so only while it is; a
  paired device that fails to connect from the Taskbar or Quick Settings posts why, and
  `bande-power` warns once at 15% and again at 5% when a connected device's `Battery1` runs low.
  - Saved connections activate whatever their security; new WPA Enterprise networks (PEAP, TTLS,
    TLS) and wired 802.1X need a CA certificate file or the system store with a server domain.
    Hidden networks offer every security type, WEP with a warning. Every wired device is listed,
    and IPv4 and IPv6 (automatic, manual, off) are set per connection.
  - A device NetworkManager leaves unmanaged (ifupdown, as the Debian installer sets up Wi-Fi,
    or systemd-networkd) counts as connected while the kernel gives it an address: its address,
    router and DNS come from rtnetlink, and a Wi-Fi device's network name, signal and security
    from nl80211 (the scan result the card is associated with and the station's signal), so
    nothing is sent. The Taskbar, Quick Settings and Settings show that network as connected and
    "Set up by the system", read again whenever NetworkManager signals and when a menu, tile or
    page showing it opens; it is never joined or scanned through NetworkManager. Its Wi-Fi switch
    is shown on and can't be changed (the Taskbar menu disables it, Quick Settings' tile opens the
    network menu, Settings hides it), since NetworkManager's radio switch doesn't reach it.
  - Bande never takes such a device over on its own. Only where the helper could carry it over
    (its stanza plans cleanly, or, while the files are readable only by root, `/run/network/ifstate`
    shows ifupdown brought it up; never for systemd-networkd), the Wi-Fi menu in the Taskbar and
    Quick Settings offers "Manage in Settings…" and Settings ▸ Wi-Fi (or the wired device's page)
    offers the same, confirming in one sentence
    before it asks for the administrator password. It runs `bande-network-helper manage` under
    `pkexec` (`org.bande.network-helper`, admin, kept for a few minutes): the helper keeps a copy
    of each file it changes next to it (hidden in `interfaces.d`, which `source` globs), takes
    the interface down with `ifdown`, comments out only that interface's lines (splitting a shared
    `auto` line) and adds an equivalent NetworkManager system connection with autoconnect (the
    Wi-Fi PSK in the root-only keyfile, as Debian's NetworkManager keeps it; the SSID, PSK,
    hidden flag and addressing from the stanza or the single `network` block of its `wpa-conf`
    file). It refuses, before changing anything, what it can't carry over safely (unknown
    options such as `post-up`, `wpa-roam`, mappings, bridges or VLANs on the interface, line
    continuations, sources outside `interfaces.d`, a running `dhcpcd.service`). It reports done
    only once NetworkManager has connected the interface (within 90 seconds); otherwise it deletes
    the connection it added, leaves the device unmanaged again, puts every file back and brings
    the interface up again. The UI says only whether it worked; the details go to the journal.
  - "Online" (`follow_online`, used by Software and Calendar) is NetworkManager's
    `CONNECTED_GLOBAL`, or a default route in the kernel through a device NetworkManager doesn't
    manage; nothing is sent to find out.
  - Hotspot: a shared `802-11-wireless` access-point connection (WPA2, CCMP). Airplane mode
    (`bande_network::{airplane_mode, set_airplane_mode, follow_airplane_mode}`) blocks every
    rfkill radio through `/dev/rfkill` and remembers in `$XDG_STATE_HOME/bande/airplane-radios`
    which were on, to turn just those back on.
  - Proxy (none or manual) is written to `~/.config/bande/proxy` (`http_proxy`, `https_proxy`,
    `no_proxy` and their upper-case forms) and set in the user manager's and the D-Bus activation
    environment. `bande-session` sets them from that file when a Bande session starts and unsets
    them when it ends, so the person's other desktops keep their own proxy. libproxy, so GLib
    apps and the portal's ProxyResolver, Qt and command-line tools all follow them; running apps
    pick them up at the next login. There is no PAC mode: libproxy takes a PAC address only from
    `http_proxy` as `pac+URL`, which every other program rejects, or from GSettings' and
    `kioslaverc`'s proxy keys, which it reads only when `XDG_CURRENT_DESKTOP` names their desktop.
  - Quick Settings' Airplane mode tile uses the same functions (the active seat reaches
    `/dev/rfkill` through `uaccess`), and its Power Saver tile switches power-profiles-daemon
    between `power-saver` and `balanced`.
- **Service outages**: the bar, Quick Settings and Settings tell a stopped service from missing
  hardware (`bande_bus::Reading`): a failed UPower, NetworkManager or BlueZ read counts as absent
  only when sysfs has no battery, Wi-Fi radio or Bluetooth adapter; otherwise the item stays
  with a short reason, and recovers when the service returns.
- **Removable media** (`bande-automount`): every filesystem UDisks2 hints for automounting is
  mounted when it appears, but only while the session is active and unlocked; drives that appear
  while locked are mounted on unlock. A drive removed while mounted posts "Disk Not Ejected
  Properly". An encrypted volume asks for its passphrase in the `bande-secrets-prompt` dialog
  (again after a wrong one) and is mounted once unlocked; the dialog closes when the volume is
  unlocked elsewhere or removed, and cancelling it leaves a notification to unlock it later,
  withdrawn when the volume goes or is unlocked elsewhere.
  Without the prompt, a notification points to Disks. A volume that fails to mount posts why,
  offering a read-only mount for NTFS that the driver refused (blaming an unclean shutdown only
  when the error says so). A phone or camera whose FUSE tool (`go-mtpfs`, `gphotofs`) is missing
  names the package and offers to install it through PackageKit, then opens the device. A Thunderbolt or USB4 device that `boltd` holds back (not one stored with
  the `auto` or `iommu` policy) asks, while the session is unlocked, to be allowed once
  (`Authorize`) or always (`EnrollDevice` with the `auto` policy); a dismissed password dialog
  asks again. `bande-volumes` holds the one UDisks2 client that
  automount, Files, the desktop and Disks share. Eject unmounts every filesystem of the drive,
  locks its encrypted volumes, then calls `Drive.Eject` or else `PowerOff`; a failure is reported
  to the caller, not only logged. A drive whose SMART status turns failing posts one critical
  "A Disk Is Failing" notification; the drive ids already reported are kept in
  `$XDG_STATE_HOME/bande/failing-disks` until the drive reports healthy again.
- **Theme propagation**: GTK, Qt (above) and the pointer (`XCURSOR_THEME=Bande-Cursors`,
  `XCURSOR_SIZE`) follow the desktop's appearance.

## D-Bus integration

```mermaid
graph TD
    subgraph "D-Bus via zbus"
        direction TB
        subgraph "Standard services implemented by Bande"
            IMP1["org.freedesktop.Notifications (bande-notify)"]
            IMP2["org.freedesktop.impl.portal.* (xdg-desktop-portal-bande)"]
            IMP3["org.kde.StatusNotifierWatcher (bande-tray)"]
            IMP4["org.freedesktop.ScreenSaver (bande-power)"]
            IMP5["org.freedesktop.PolicyKit1.AuthenticationAgent (bande-polkit)"]
        end
        subgraph "System services consumed"
            CON1["org.freedesktop.login1 (seat, power, session)"]
            CON2["org.freedesktop.UPower (battery)"]
            CON3["org.freedesktop.NetworkManager (Wi-Fi, Ethernet)"]
            CON4["org.bluez (Bluetooth)"]
            CON5["org.freedesktop.UDisks2 (drives)"]
            CON6["org.freedesktop.PolicyKit1 (authentication)"]
            CON7["org.mpris.MediaPlayer2.* (media players)"]
        end
        subgraph "Project-owned interfaces (org.bande.*)"
            OWN1["org.bande.Config (bande-config)"]
            OWN2["org.bande.Notifications (bande-notify)"]
            OWN3["org.bande.Clipboard (bande-clipboard)"]
            OWN4["org.bande.Screenshot (bande-screenshot)"]
            OWN5["org.bande.Sound (bande-sound)"]
            OWN6["org.bande.Spell (bande-spell)"]
        end
    end
```

## Display manager and greeter

Bande's login manager is `bande-login` (`crates/services/login`), which keeps the privileged
part of login small and the UI unprivileged:

1. **The daemon**: `bande-login` runs as root on `seat0` (`bande-greeter.service`). For every
   session it starts a worker, itself again (`/proc/self/exe --worker`) with a socket for its
   standard input, so each session's PAM transaction lives in a process of its own that
   `pam_systemd` makes the session's leader. A worker authenticates, checks the account (changing
   an expired password with `pam_chauthtok`), refuses uid 0 and a login shell `/etc/shells` does
   not list (`nologin`, `false`), takes the person's groups (`getgrouplist`) before
   `pam_setcred` adds `pam_group`'s, establishes credentials, opens the session, reinitialises
   the credentials, keeps memory for the person's desktop while the session runs
   ([decision 0004](../decisions/0004-memory-pressure.md)), runs the session's processes as the person (`setsid`, the virtual terminal
   as controlling terminal, `PR_SET_PDEATHSIG`, every descriptor past standard error closed at
   `exec`), and closes the session and deletes the credentials when they end, also when signing
   in is called off after the password was accepted. People
   sign in through `/etc/pam.d/bande-greeter`, which follows Debian's `gdm-password`:
   `pam_nologin`, no uid 0, `pam_shells`, `common-auth`, `common-account`, `pam_loginuid`, `pam_keyinit`,
   `pam_limits`, `pam_env` (with `/etc/default/locale`), `common-session` (`pam_systemd`, and the
   keyring module through `pam-auth-update`) and `common-password`. The worker sets
   `XDG_SEAT=seat0`, `XDG_VTNR`, `XDG_SESSION_CLASS=user`, `XDG_SESSION_TYPE=wayland`,
   `XDG_SESSION_DESKTOP=bande` and `XDG_CURRENT_DESKTOP=X-Bande` before `pam_open_session`, and
   runs `/usr/bin/bande-session` through the person's login shell (`-bash -c 'exec …'`, so it
   reads `/etc/profile` and `~/.profile` or its own files). The session's output goes to the
   journal as the person's (`bande-session`, `_UID` theirs, in their session's scope), from a
   stream the child opens after taking their uid; when the journal cannot be reached the
   output is dropped and the worker logs why. `bande-greeter.service` stops with
   `KillMode=mixed`: `SIGTERM` reaches only the daemon, which lets go of every worker, and each
   worker (which catches `SIGTERM` and `SIGHUP` through a pipe, without blocking them for the
   programs it starts) ends its session within 10 s, closes it
   in PAM, deletes its credentials and gives its virtual terminal back to the console.
2. **The greeter**: `bande-greeter` runs as `_bande-greeter` (a system account from
   `debian/bande-greeter.sysusers`, home `/var/lib/bande-greeter/home`) in a session of class
   `greeter` (`/etc/pam.d/bande-greeter-session`, which admits only that account), inside
   `bande-compositor --greeter` on VT 1, and talks to `bande-login` over
   `/run/bande-login/greeter.sock` (`BANDE_LOGIN_SOCK`), which only that uid may open and whose
   peer `bande-login` checks again. People's wallpapers and account pictures are decoded in a
   confined process for each (`bande_lock::serve_picture_worker`: the program run again, with only
   computing left after it has read the file), as on the lock screen, so a picture someone made
   cannot reach the process that reads passwords or end it. It shows the lock screen's layout
   (`bande_lock::LockScreen`,
   announced as "Sign in") with battery, Wi-Fi or cable or Offline, input source, and Sleep,
   Restart and Shut Down. Logind's answers are asked again when the devices change or the screen
   wakes, so a dock that changes them is followed.
3. **The protocol**: length-prefixed JSON, one response for each request, in order (a request that
   arrives while an earlier one waits for PAM takes its place, so `cancel_session` never waits):
   `create_session`, `post_auth_message_response`, `start_session` and `cancel_session`
   (`bande_login::protocol`). Messages either way are refused above 64 KiB, each message to or
   from the login window must pass whole within a second (`Deadline`, on a non-blocking socket,
   so a login window that trickles bytes cannot hold the daemon), answers are zeroized, and `start_session` passes on
   only `BANDE_LOGIN_…` variables, so the login window cannot choose the session's class, seat or
   program. Which worker the login window talks to, and what happens when either goes away, is
   decided by `bande_login::manager`, which does no I/O.

**People.** The greeter lists AccountsService's `ListCachedUsers` (no `SystemAccount`, no locked
account, no `nologin` or `false` shell), or without it `/etc/passwd` uids 1000–59999, and always
offers "Other…", which asks for a user name, so LDAP, SSSD and systemd-homed accounts sign in too.
The list is a row of avatars and names (an AccessKit list box) that a click, a tap, Tab and Enter
or Up and Down choose from; with no one listed, the window asks for a name.

**The conversation.** The greeter and the lock screen share one model (`bande_lock::Prompt`,
`Refusal`, `Messages`, `Backoff`): the greeter starts `bande-login`'s `create_session` as soon as a person
is shown, and the lock screen its PAM transaction (`bande-lock`, on its own thread) when it
wakes, so a fingerprint module's "Place your finger…" comes first. Each prompt becomes the
field's placeholder, a visible prompt (a user name, a code) shows what is typed, and a password
typed before the first prompt answers it. PAM's info and error messages stay under the field,
the last three of them, each at most 400 characters. Escape cancels; while checking it lets go
of the conversation and starts a new one (`bande-login` ends the worker running the module at
once). PAM's codes become sentences (wrong password, expired password or account, not
allowed, too many attempts, unavailable); the raw text goes to the journal. An account PAM accepts
without asking or showing anything (no password) is signed in only once the person presses Return
or the field's button (`confirm`). A refusal after an answer starts a new conversation at once; one before any prompt (`pam_nologin`, a PAM that cannot
load) waits for the next answer, Escape or another person. After four wrong answers for the same
login name each further one waits 5 s, doubling to a minute, with a countdown under the field;
the login window keeps the count per name across switching people, and `bande-login` keeps its
own for each account, under the account's own name (`bande_pam::Backoff`), which also counts an
answer whose conversation was cancelled, cut off or crashed and refuses answers until the wait is
over, so a login window that does not wait guesses no faster. A typed name is logged only when it
is an account's. While a session is starting
the login window takes no input; while the field holds text or a power confirmation is open, Up
and Down do not switch people. At login
`bande-login` changes an expired password with `pam_chauthtok` through the same conversation (the
`password` stack of `bande-greeter`). The lock screen cannot change one, as it runs as the user
with no `password` stack: when `account` answers that the password has expired it unlocks the
session it already holds and a notification asks the person to choose a new one in Settings ▸
Users, which runs `passwd`.

**Keyboard.** The field shows Caps Lock and, with several layouts, the active one as a button
that switches to the next, as `Super+Space` does. The layouts and `XKBOPTIONS` are those in
`/etc/default/keyboard`; Settings ▸ Keyboard's "Use at Login Screen" writes the layouts through
`bande-locale-helper`.

**Accessibility.** The login window's compositor runs the screen reader and serves
`org.freedesktop.a11y.KeyboardMonitor` as the session does, and `_bande-greeter`'s user manager starts
PipeWire and WirePlumber, so Orca speaks before anyone signs in. Its defaults are
`/etc/bande/login.kdl` (the `accessibility` block), written by Settings ▸ Accessibility's "Use at
Login Screen" through `bande-locale-helper accessibility` and followed by the compositor; the
greeter draws with them and with the shown person's own contrast, text size, reduced motion and
transparency. A screen reader turned on at the login window (`Alt+Super+S`) is kept in
`$XDG_RUNTIME_DIR/bande-login-accessibility.kdl` and passed to the session as
`BANDE_LOGIN_ACCESSIBILITY`, which the session's compositor turns on and remembers; a person
who has never signed in also gets the login defaults that way.

**Idle.** After a minute the login window rests like the lock screen, putting away an unanswered
power question, and the key or click that wakes it does nothing else unless it types; after 10 minutes the
compositor turns the displays off, and on battery the greeter then sleeps when logind allows it.

**Several displays.** The login window is on the main display, which alone decides when the
first frame is shown; the others show the blurred wallpaper (`greeter-backdrop` layers).

**A session that fails.** When the compositor service fails, ends within 5 s, or a session is
still running, `bande-session` writes a keyword to `failed` in that person's login-window
folder (below); the greeter shows that person why their
last session ended, and the next session that starts removes the note.

**Between the login window and the desktop.** The login window stays on screen until the
desktop has drawn its first frame, then the desktop fades in over it:

1. Once the password is accepted, the login window's content fades out over the person's own
   wallpaper, and then it asks for the session (`start_session`).
2. The worker opens the session on a virtual terminal no one has open (`VT_OPENQRY`). Before
   bringing it to the front it empties that terminal's console, hides its cursor and paints its
   background in Datum's `deep`, sets it to graphics mode, and acknowledges every switch of it
   (`VT_PROCESS`) until the session's compositor takes it over through logind. Logind pauses the
   login window's devices and its compositor stops drawing without touching the display, so its
   last frame stays on screen; nothing sets a terminal on screen to text mode. The worker waits
   until logind calls the session active, then starts it.
3. The session's compositor starts in its own mode (no modeset when that is the mode on screen)
   and, before its first commit, imports each display's framebuffer, the login window's last
   frame, as a dma-buf through `DRM_IOCTL_MODE_GETFB2` and PRIME (it is tiled, with compression
   on Intel; only linear dumb buffers, as Plymouth's and the console's, are read through a
   mapping). It holds its frames until the wallpaper and the Taskbar can be drawn, then fades
   that frame out over the desktop with the `standard` spring (`fade` with Reduce Motion).
4. Once a frame with the desktop is on screen, the compositor creates
   `$XDG_RUNTIME_DIR/bande-desktop-shown` (the worker removed any older one and watches for it
   with inotify), `bande-login` answers `start_session` and ends the login window's session.

When the session ends before its first frame (`bande-session` failing, the compositor
crashing), or its compositor has hung (the worker ends it when, after the compositor opened its
Wayland socket, nothing new has appeared in the runtime directory for 30 s, or after 5 minutes
in all, so a slow first login or `~/.profile` is waited for), the worker brings VT 1 back and
`bande-login` answers `start_session` with an error and accepts a new `create_session`;
the login window, still running, comes back with its content and the reason `bande-session` left
for it (above). Whenever a session ends, the worker brings VT 1 to the front before it closes the session,
so logind never finds the session's terminal on screen without one and starts no `getty` there. The
kernel hung up every descriptor on that terminal when the session's leader exited, so the worker
opens it again first, to acknowledge the switch. It empties it again and paints it in `deep`, also
when the session had stopped its output (`tcflow`), without waiting for a terminal that does not
take it; the login window's too, where Plymouth put back the console's black when it quit after
boot.

The sessions are registered without a terminal (`PAM_TTY` is emptied before `pam_open_session`;
`XDG_VTNR` says which one they have), so `wall` and the message logind sends every terminal when
the computer restarts or shuts down are not written to a console behind the desktop and shown the
moment it ends. Restarting and shutting down go from the desktop over plain `deep`, the boot
screen's own background, to Plymouth, which has a terminal of its own (`tty63`). The terminals are
in text mode by then, so with `nosplash`, without Plymouth or when the shutdown is held up the
console's messages are on screen.

Logging out ends the session: logind gives the terminal back to the console, VT 1 shows only
`deep`, and `bande-login` starts the login window again on VT 1, set to
graphics mode before it comes to the front, which fades in from that colour. A compositor
leaving the screen closes its framebuffers with `DRM_IOCTL_MODE_CLOSEFB`, which leaves them on
their planes until something else is shown, so the login window imports what is on screen only
while Plymouth runs and otherwise starts from `deep`: it never reads a person's last frame. No
second person can sign in while a session runs: the login window comes back only once that
session has ended. Unlocking is one compositor: the last lock frame
fades out over the desktop, so input reaches the desktop at once. A session takes the first free
virtual terminal, usually VT 2, and `bande-login` keeps VT 1 open, so logind starts no `getty`
there (which would conflict with `bande-greeter.service`); `Ctrl+Alt+F3` and above reach a text
console at any time. When the login window ends three times in a row without anyone having signed
in or its having stayed on screen for a minute (its compositor marks its first frame with `shown`
in `/run/bande-greeter`), while no session runs, `bande-login` exits with status 69, which
`RestartPreventExitStatus=` makes final (waiting at most 15 s for workers that are still ending;
a login window that was never shown is started again after 2 s), and
`bande-console-fallback.service` quits Plymouth, gives VT 1 back to the console
(`bande-login --console`: text mode and automatic switching, whoever left it in graphics mode,
the keyboard in Unicode mode, then a reset), starts `getty@tty1` and brings the console
forward. Stopping
`bande-greeter.service` ends every session it started.

The boot screen (`bande-plymouth-theme`, which `bande-desktop` recommends) shows when GRUB starts
the kernel with `splash` and `loglevel=3`, which the package's
`/etc/default/grub.d/bande-splash.cfg` adds ([packaging.md](packaging.md)) and
the administrator may edit. It keeps playing until the login window is on screen and
hands over without a blank frame or console text. `bande-greeter.service` starts after
`plymouth-start.service` and conflicts with `plymouth-quit.service`, so the end of boot does not
quit it. The login window runs on VT 1, Plymouth's terminal, so nothing switches VT, and
`bande-login` leaves the mode of a terminal already on screen alone. While Plymouth runs
(`/run/plymouth/pid`) the login window is drawn behind it, so the indicator keeps moving through
the start of the compositor and the login window: the compositor opens the card only to read which
displays there are, their modes and what is on them (the kernel makes it master meanwhile when no
one is), closes it, asks logind whether the lid is closed,
starts Vulkan on the same device, starts `bande-greeter` and imports its first buffer
(`BehindBootScreen`). When the login window ends, fails, or draws nothing within 5 s, or the
card cannot be read, the compositor goes on as without this and takes the display. Then it sets
its terminal to graphics mode, so the kernel's console cannot draw once Plymouth lets go, and asks
for the display: only root may talk to Plymouth, so it creates `handover` in
`/run/bande-greeter` (a `_bande-greeter` folder from `debian/bande-greeter.tmpfiles`) and the root
`bande-greeter-handover.path` runs `plymouth deactivate`, which stops Plymouth drawing and gives
up the display with its last frame on screen, then makes the folder `handed-over` there (a
`mkdir`, which follows no link `_bande-greeter` could plant). The
compositor waits for that for at most 3 s and only then takes the seat and the display through
logind, whose own graphics mode Plymouth would otherwise reset. The theme has no end animation,
which would wait for the indicator's 2 s cycle; Plymouth hides the indicator when it stops.

Each display starts in the mode Plymouth left on it, on the same CRTC, when the connector lists
that mode, so the first frame needs no modeset; the person's remembered mode or the highest
refresh applies when their session's compositor starts. Before its first commit the login
window's compositor reads each display's framebuffer (`DRM_IOCTL_MODE_GETFB2`, mapped as a dumb
buffer), which is Plymouth's last frame, and once the login window can be drawn that frame fades
out over it with the `standard` spring (`fade` with Reduce Motion). When the framebuffer cannot
be read while Plymouth runs, the frame is the boot screen's own background and mark at
Plymouth's scale, drawn by `bande-splash`. The compositor holds its frames until the login
window's buffer is imported for its renderer, not merely attached, as the session's compositor
does for the wallpaper and the Taskbar (there at most 2.5 s).
While no login window has
appeared the compositor goes on holding its frames as long as the login window does anything: it
ends only when that has used no processor time, read no page and waited for no device for 30 s
(longer than D-Bus lets AccountsService take to start), or after 5 minutes in all. A compositor
that hangs, except while no display is connected, is ended by `alarm(20)`, and one that finds no
graphics card at all gives up after 30 s. Each way `bande-login` starts the login window again or,
the third time, brings the console. A login window that freezes after it was shown leaves the ping
that follows a key or click unanswered, and is ended and started again once it has also done
nothing for 30 s. When its display goes away it moves to another. Once a frame in which every
element was drawn and the login window was among them is on screen, the compositor creates
`shown`
there and the root `bande-greeter-splash.path` runs `plymouth quit --retain-splash`. Plymouth
is not dismissed onto a frame that left the login window out, except that at the next 2.5 s look after it appeared
the compositor creates `shown` anyway and logs which surfaces were not drawn, so boot always
finishes. When the handover does not come within 3 s (the unit failed or is missing), the
compositor logs it and takes the display anyway. The background is Datum's `deep`,
which is also the compositor's clear colour. On a system without Plymouth none of this runs.

**Ending the session.** Log Out stops `bande-compositor.service` in the user's manager, never
logind's `Session.Terminate`, which would leave the compositor holding the seat while `bande-login`
starts the login window and refuse the next login where the manager outlives the session. `BindsTo`
then stops `graphical-session.target` and everything `PartOf` it, including app scopes
(`TimeoutStopSec=5s`, so a hung app holds up neither a log out nor a shutdown). If something else
ends the login scope, `bande-session` traps the signal and stops the service. Restart and Shut
Down call logind's `Reboot` and `PowerOff`; the confirmation stays open until answered and shows
a refusal.

**Installation.** `bande-greeter` is a display manager of its own, the way Debian's display
managers are: it provides `x-display-manager`, shares the debconf question
`shared/default-x-display-manager` and ships `bande-greeter.service`, which runs `/usr/libexec/bande-login` with the login window on
VT 1 (where it conflicts with `getty@tty1`) and starts `bande-console-fallback.service` when the
login window keeps failing. The chosen display
manager is the daemon named in `/etc/X11/default-display-manager` (`/usr/bin/bande-greeter`
for the login window), and `/etc/systemd/system/display-manager.service` links to its unit;
every display manager's maintainer scripts keep the two in step with the debconf answer.

- Where no display manager is chosen yet, debconf offers the login window with every other
  installed display manager, the login window preselected, so a non-interactive install
  chooses it. Next to another display manager the existing choice is preselected, so a
  non-interactive install keeps it.
- `dpkg-reconfigure bande-greeter` (or any display manager's package) switches.
- Removing `bande-greeter` while it is chosen asks at critical priority for another installed
  display manager and links it; with none left, the link goes and the computer starts to
  the text console. Only these scripts touch the link: `deb-systemd-helper`, whose purge
  removes an alias whatever it points to, never manages `bande-greeter.service`.

A switch takes effect at the next start, or at once with `systemctl restart
display-manager.service`, which ends the sessions it started.

**Wallpaper at login.** The login window shows the wallpaper of the person it offers, starting
with whoever signed in last (`$XDG_STATE_HOME/bande-greeter/last-user` in the login window's
home, `/var/lib/bande-greeter/home`). Homes are 0700, so each person has a folder the login window reads,
`/var/lib/bande-greeter/users/<uid>`, owned by them, group `_bande-greeter`, mode 2750: systemd makes it
(`bande-greeter-share@<uid>.service`, a `StateDirectory=` that `user@.service` wants through a
drop-in) whenever their user manager starts, and the folder above it is root's, so no one can
create or replace another person's files or list theirs. `bande-config` copies the dark picture
(at most 64 MiB) to `picture` there, a different light one to `picture.light`, and the
appearance, wallpaper fit and vision settings to `look` whenever they change, so the login
window shows the variant and fit the desktop fades in with; setgid makes each 0640 copy readable
by its owner and the login window alone. The greeter opens each file without following links,
uses it only if it is a regular file owned by that uid within the size limit, and decodes it
through `/proc/self/fd`, so the file it checked is the file it shows; anything else falls back to the default.

## Crash handling and supervision

Every failure is meant to end in a working desktop without a reboot, each stage only taking down
what the one before could not save:

- **An app hangs**: Force Quit marks it Not Responding after a 2 s `xdg_wm_base` ping and kills
  its whole scope, after `SIGQUIT` so its stack is kept ([behaviour](behaviour.md)).
- **The shell crashes or hangs**: the compositor restarts the shell clients and the clipboard
  daemon, at most once every 10 s; the session and its apps stay, and notifications live in
  `bande-notify`. A hung shell shows in Force Quit as "Taskbar & Desktop (Not Responding)" with
  Relaunch; at 2 s without an answer its keyboard-exclusive surfaces lose the keyboard, and at
  5 s the compositor kills `bande-shell` (never the lock screen, screenshots or a session dialog) through its pidfd (after `SIGQUIT`) for the supervisor to restart. The session stays locked if the lock screen dies, and a lock screen silent for 10 s
  while locked is killed and restarted. When the shell has stopped three times in a row within a
  minute of starting, the compositor keeps restarting it but says "The taskbar and desktop keep
  stopping. Press Ctrl+Alt+Esc to log out." and opens Force Quit (again on unlocking while the
  message stands), which reads the message to screen readers and whose Log Out… button asks once
  and then ends the session by the compositor exiting, with no shell needed.
- **Frames stop reaching the display**: a failed frame is retried four times a second (one log
  line per distinct error) and a page flip missing for a second is written off. After 3 s without
  a frame on every display the compositor makes a new renderer and resets each display's DRM
  state; after 15 s it exits. Either is put off, for at most two minutes, while one of its threads
  waits for a device: making a renderer reads the driver's files, which a disk too busy to show
  frames cannot give in time. Time in which the event loop did not run counts as 5 s at most, so
  a display kept waiting is always tried again before the compositor exits. The login window, with no work to lose, asks logind to restart a
  computer up for over 5 minutes when it cannot reach the display for 15 s.
- **The compositor crashes or hangs**: `bande-compositor.service` has `WatchdogSec=20s`, pinged
  from the event loop and, while that is late, by a thread of its own only as long as a thread of the
  compositor waits for a device or its first thread is kept in a driver's call (at most two
  minutes), so a busy disk, or a driver reading swapped pictures back from it, does not end the
  session, and `TimeoutAbortSec=10s`; the session ends, `bande-login` shows the login window and
  the next session offers the open apps again. The login window's compositor arms
  `alarm(20)` every 10 s. `Ctrl+Alt+F1`…`F12` switch virtual terminals through logind while the
  compositor runs.
- **The GPU is lost, hangs or runs out of memory** (`VK_ERROR_DEVICE_LOST`, a fence unsignalled
  after 5 s, `VK_ERROR_OUT_OF_DEVICE_MEMORY`): the backend abandons the device, creates a new one
  and uploads and repaints everything; apps keep running. Without a new device the compositor
  exits.
- **Memory runs out**: the low-memory window, systemd-oomd on `app.slice` and the notification of
  a closed app ([decision 0004](../decisions/0004-memory-pressure.md)). The compositor sits at
  `OOMScoreAdjust=100` with oomd `avoid` and `OOMPolicy=continue`; the session clients it starts,
  apps and services sit at 200, so a kernel OOM kill takes one of them and the compositor starts a
  killed shell again; the session bus, PipeWire, WirePlumber and the portal get oomd `avoid` from
  `bande-session` at start. Memory is kept for the desktop on every level above it while a Bande
  session runs (`bande-login`, below), and `app.slice` is slowed before memory runs out.
- **Session services crash**: every Bande user service has `Restart=on-failure` with systemd's
  start limit, runs in `session.slice`, and is D-Bus activated again on the next call after that.
- **Too many processes**: each app scope gets the default `TasksMax` (15 % of the kernel's limit)
  and `app.slice` 25 % (set by `bande-session` at start, with the oomd limit), under logind's 33 %
  for the user, so a fork bomb leaves room for the session.
- **The processor is busy** (a big build): `bande-session` gives `app.slice` half the CPU weight
  of `session.slice`, and the compositor asks `rtkit` to raise its drawing and input thread to
  nice −11 (`MakeThreadHighPriority`), keeping the normal priority when rtkit is missing or
  refuses, so the pointer and animations stay smooth. That thread also asks the scheduler for
  short 0.1 ms slices (`sched_setattr`, with or without rtkit), so it runs soon after it wakes among
  busy programs, and is set to reset on fork (`SCHED_RESET_ON_FORK`), so every thread and client
  started from it begins at the normal priority; without that it is not raised at all. It is not real-time: the
  kernel kills a real-time thread that computes for 200 ms without sleeping, which a mode change
  or a driver compiling shaders can take. Each app and each Terminal tab has its own scope, so the
  focused app gets an equal share however many programs another one runs.
- **The disk is full**: configuration and state are written to a staging file and renamed
  (`bande_xdg::replace_file`), so a failed write leaves the old file whole.
- **After a crash**: the compositor keeps the open apps in `$XDG_STATE_HOME/bande/running` and
  writes them to `bande/reopen` when the session ends cleanly: when the confirmed Log Out, Restart
  or Shut Down asks the apps to quit, on logind's `PrepareForShutdown` (held back by a delay
  inhibitor, so `systemctl reboot` and a power button left to logind count too), when it is asked
  to stop (`SIGTERM` or `SIGINT`: `bande-session` stopping the service at log out, or a root
  `shutdown` that bypasses logind) and when it logs out from Force Quit. On a stop it writes the
  list and the last window places before it exits; app scopes are ordered
  `Before=bande-compositor.service`, so it still sees every app, and an app that loses the display
  keeps its saved windows. A session
  that leaves `running` without `reopen` (a panic, a crash signal, the watchdog or `SIGKILL`)
  crashed: the next login moves the list to `bande/crashed` and asks "Reopen your apps?" once;
  the next start discards an unanswered question, so it never repeats. A cancelled ending (Cancel
  in the dialog, or `PrepareForShutdown(false)`) removes `reopen` again and resumes saving the
  window places, so a later crash still asks.
- **The record**: every failure of a Bande program leaves one report, kept on the computer unless
  sending is on ([fault reports](fault-reports.md)). Core dumps go to `systemd-coredump`
  (`bande-crash-reports` depends on it), whose own `user.conf.d` and `system.conf.d` drop-ins
  raise `DefaultLimitCORE` to infinity. Programs that hold passwords (`bande-lock`, `bande-greeter`, `bande-polkit`,
  `bande-secrets`, `bande-clipboard`) are not dumpable, so only their panic text is recorded.
  Symbols are in [packaging](packaging.md).

## Sharing

Settings ▸ Sharing works with Debian's own Samba and SSH setup and never rewrites it.
`bande-sharing-helper` runs under `pkexec` (`org.bande.sharing-helper`):

- **File sharing** is `smbd` enabled and running with Debian's `/etc/samba/smb.conf`; turning it
  off disables `smbd`. `nmbd` is left as the administrator set it. Installing Samba from Sharing
  masks `smbd` and `nmbd` first, so the package's own scripts cannot start them, then disables
  them; nothing listens until the person turns sharing on, which unmasks both. If the install
  fails, the masks are lifted again.
- **Folders** are Samba usershares (`net usershare`, which Debian's build enables in
  `/var/lib/samba/usershares`, mode 1770 for `sambashare`): the helper runs `net` as the person,
  with their own primary group and `sambashare` added, so their account is not changed. Listing
  their own shares is `org.bande.sharing-helper.list`, allowed without a password in an active
  session. When `testparm` reports `usershare max shares` as 0, the pane says so and offers no
  folders. The sharing password is the person's Samba password (`smbpasswd -a`).
- **Remote login** enables or disables `ssh.service`.

**Screen Sharing** (`crates/services/screen-sharing`, package `bande-screen-sharing`) lets VNC
viewers on other computers see and control the screen over RFB (RFC 6143). It is on while the
user unit `bande-screen-sharing.service` is enabled (Settings ▸ Sharing; the package never
enables it), and listens on port 5900 only then. The unit is ready once the certificate exists
and the port is open (it takes `org.bande.ScreenSharing.Server`), so Settings shows the
fingerprint as soon as sharing is on. The protocol code, both sides, is `bande-rfb`
(`crates/libs/rfb`):

- **Who may connect.** Only peers on the network of a real LAN link of this computer (or the
  computer itself); others are dropped before a byte is read. A LAN link is up and running, not
  loopback or point-to-point, and by what the kernel says of it (`/sys/class/net/<link>`) an
  Ethernet or Wi-Fi card (`type` 1, a `device`, no `tun_flags`), a bond, team or VLAN whose
  `lower_` links lead to one, or a bridge with such a link among its ports (`brif`), so tunnels,
  VPNs, container and virtual machine links do not count whatever they are named; its prefix is at least /8 for IPv4 and /64 for IPv6, with no
  Teredo or 6to4 address (`network.rs`). Viewers already connected stay when the computer moves to another network.
  Nothing changes the firewall and nothing asks the router to forward the port. A password of
  at least 8 characters, kept in the keyring and read when the service starts (Settings restarts
  it after a change), is required: switching sharing on without one opens a sheet that asks for
  it (Show password, Cancel or Turn On), which saves it and starts the unit. Settings checks that
  the unit is enabled and active, and otherwise turns it off again; any failure (a short
  password, a locked or missing keyring, a unit that did not start, with the `journalctl`
  command to read why) stays next to the switch until the next change. Viewers are offered VeNCrypt
  only, X509Plain over TLS 1.2 or 1.3 with the whole password, with a self-signed certificate
  made for this computer on first start (`$XDG_DATA_HOME/bande/screen-sharing`, its fingerprint
  shown in Settings). X509Vnc and plain VNC authentication (RFB 3.3 and viewers without
  VeNCrypt), which check only 8 characters, only after **Allow older viewers**. Limits are per
  address, so one device cannot keep others out: one handshake at a time from an address
  (sixteen in all), and five wrong passwords within ten minutes refusing that address further
  tries, each slowed by a second. Guessing from many addresses is slowed for everyone: after ten
  failures in all within ten minutes, handshakes get turns one delay apart, the delay doubling
  with every failure up to sixteen seconds; nobody holds a lock while waiting, and a turn more
  than twenty seconds off is refused at once ("Try again in a minute") instead of queued. A
  refused viewer is told why, in the form of the RFB version it speaks; a seat is taken before the person at the computer is asked, four
  viewers at once; a handshake has a minute, every client message is bounded
  (`bande_rfb::protocol`) and a viewer holds at most 64 keys.
- **Asking.** With **Ask before someone connects** (the default) a viewer that knows the password
  waits on a notification with Allow and Deny for 30 seconds; no answer is Deny. Without it, a
  notification says who connected.
- **The screen.** Once a viewer is let in, the service calls the screenshot tool's
  `StartViewerStream`, which only the main process of `bande-screen-sharing.service` may call
  (checked through the bus's process handle of the caller against the unit's `MainPID`): the first
  display as a PipeWire stream with the pointer drawn in, and a socket on which the compositor
  serves EIS (`bande_capture_v1.connect_input`, for the screenshot tool's connection only). Each
  viewer's held keys and buttons are let go when it leaves, and the compositor lets go of what
  the EIS connection held when it closes, which it does when the stream ends; viewers sharing
  the connection press and let go of a key or button together. Viewers never press the power,
  sleep or wake keys. While the session is locked viewers only watch: the compositor drops their
  pointer, clicks and keys (letting go of what they held), so they can neither unlock nor use
  the lock screen's power buttons, and viewers that asked for the DesktopName pseudo-encoding see
  the screen named "<computer> (locked)", in their next requested update. While anyone views, the Taskbar shows the screen
  symbol ("Someone is viewing your screen"); clicking it ends the stream and disconnects every
  viewer. The stream stops when the last viewer leaves or the service goes away.
- **RFB.** Raw and ZRLE (zlib, solid, palette and raw tiles), DesktopSize when the display
  changes size, any true-colour pixel format; only changed 64×64 tiles are sent, when the viewer
  asks. RFB keysyms are typed through `ei_text`; buttons 4 to 7 scroll.
- **Clipboard.** While someone views, text crosses in both directions: over the extended
  clipboard pseudo-encoding (UTF-8, zlib, notify, request and provide) when the viewer has it,
  else as Latin-1. Text a viewer sent is not sent back to it. While the session is locked
  (logind's `LockedHint`, or when it cannot be read) no text crosses either way.
- **Signals.** The Allow answer, the end of the stream and the clipboard's `Changed` count only
  from the current owner of `org.freedesktop.Notifications`, `org.bande.Screenshot` and
  `org.bande.Clipboard`. Other programs of the same user that are not sandboxed are out of
  scope: they can already read the screen and type.
- **Found nearby.** While on, `_rfb._tcp` is announced through Avahi when it is installed
  (`bande_discovery::nearby::announce`); without it Settings offers to install it and shows the
  addresses to type.

**The Screen Sharing app** (`crates/apps/screen-viewer`, `org.bande.ScreenSharing`, package
`bande-screen-viewer`) views other computers. It lists the `_rfb._tcp` computers Avahi finds and
takes typed addresses (`vnc://host:port`, `host:port`, `[address]:port`, a port below 100 being
a display number); it is the default for `vnc://`, and Files ▸ Network lists the same computers
(`bande-automount` browses `_rfb._tcp` too) and opens them here. Each window is one connection,
run on its own thread:

- **Security.** VeNCrypt (X509Plain, else X509Vnc) whenever the server offers it. The server's
  certificate is trusted on first use: its SHA-256 fingerprint is shown to compare with the one
  in Settings ▸ Sharing there and remembered in `$XDG_DATA_HOME/bande/screen-sharing/known-computers`;
  a different one later is a warning whose safe choice is Cancel, and the kept password is then
  asked for again. A known computer that offers no encryption any more is refused before
  anything is sent and gets the same kind of warning. Any other server that offers only plain
  VNC authentication or none is used only after "This connection isn’t encrypted", and the
  window title then says "(not encrypted)". Nothing secret is sent before the certificate is
  trusted, and a kept password only ever over TLS. Passwords are kept in the keyring
  (`org.bande.ScreenSharing`, by `host:port`) once they worked over TLS, and asked again with
  the server's reason when refused. View ▸ Share Clipboard turns copied text off for a window,
  and keys held when the window stops getting keys are let go.
- **Viewing.** Raw, ZRLE (every tile type) and DesktopSize in 32-bit true colour, painted into
  shared memory shown as an external surface, scaled to the window or at actual size (View
  menu). A click passes keys and the pointer on (Ctrl+Alt releases them); keys go as the keysyms
  this computer's layout makes, a key's release with its press's keysym. Copied text crosses in
  both directions as on the server.

## Backups

Scheduled, versioned backups with `restic` (`crates/services/backup`). `bande-backupd` is a
system service (`org.bande.Backup`), root because a whole-computer backup reads every file; it
runs `restic` with `--json`, started by a timer, a udev rule (a new disk, mains power) or D-Bus,
and exits after a minute idle. `bande-backup-alerts` runs only when there is something to say:
the service writes its problem to `/run/bande-backup-alert`, a user path unit starts the program,
and it posts one notification per problem.

A repository is `BandeBackups/<machine-id>` on any drive but the startup one, an SMB or NFS
share, or a restic rest server; Settings can erase a blank or foreign disk to make one. Two keys
open it: a random one in `/var/lib/bande-backup/key` that runs the backups, and the person's
password, for restoring when the machine is gone. The disk is mounted under `/run/bande-backup`
only during work; NFS mounts as version 4, or version 3 with `nolock`, so neither needs this
computer's `rpcbind`, which stays as `nfs-common` sets it up. Files browses `restic mount` read-only under `/run/bande-backup-browse`, with
the old owner and mode enforced by the kernel, and restores by copying as the person. Without
mounting, `Versions` lists the backups of files the caller owned then (`restic find` of plain
absolute paths), and `Restore` writes one of them into a pipe the caller passed (`restic dump`),
so the caller writes the file itself. Both take restic's shared lock, so neither reads beside a
prune. `Stop` ends a run and keeps the disk as the place backups go.

## Updates

Packages come from Bande's signed APT repository ([packaging](packaging.md)).

Settings ▸ Software Update has one choice, Automatic updates (`software-updates`): Off (the
default), Notify or Install automatically. **Nothing is fetched by itself** while it is Off; the
daily timer and an opened pane then show the last check, and Check Now always fetches. Notify
checks and announces what is available. `update-check-every` sets
the interval (When available, Every day, 7 or 31 days); security updates follow it. Each check
leaves its outcome in `$XDG_STATE_HOME/bande/software-badge`, so Settings starts PackageKit only
when the pane opens or a check is due.

The daily check is `bande-update-check.timer`: 5 minutes after login plus up to 15 random, so it
never competes with the session starting, then at midnight (with the same random delay) while
the session runs. It does not catch up a missed day at login. Its service hands one
`bande-settings --check-updates` to a transient unit in `background.slice` at nice 10 with idle
I/O, which checks for updates and translations on two threads and stays only while its
notification waits for an answer, so a check is never skipped because an old one is still open.

**Classes.** Software Update (`bande-packages`, through PackageKit) classifies each update:

- **Offline** (installed at the next restart): `libc6`, `systemd`, `libsystemd0`, `udev`,
  `dbus*`, the running kernel's own packages (an upgrade replaces them in place), security
  updates to `bande-greeter` or `libpam*`, and anything PackageKit says needs a system restart.
- **Boot** (installed now, "Restart to finish updating"): other kernels, `firmware-*`,
  `initramfs-tools` and bootloaders.
- **Live**: everything else. Update Now simulates the live set first; if it would pull in an
  offline package, everything goes offline. Otherwise it installs with `UpdatePackages`, asking
  through the polkit agent unless polkit grants `system-update` (PackageKit grants it to active
  sudo members).

After installing, Settings restarts the user's `session.slice` services that map a deleted
`/usr` or `/opt` file (`TryRestartUnit`); if the compositor, the session bus, the keyring or the
login scope are affected it asks to log out, and lists apps to quit and reopen. The daily user timer does
the same after an apt run from Terminal. A restart is always the user's choice, asked through
`bande_app_v1.end_session` so every app is asked to quit first; a pending one is remembered with
the boot id in `$XDG_STATE_HOME/bande/restart-pending` (or `/run/reboot-required`) and the timer
reminds about it. An interrupted dpkg shows "Finish Installing" (`RepairSystem`). While dpkg
runs, packagekitd holds a logind `shutdown:idle` inhibitor (not sleep).

**Flatpak** is dormant by default: no Bande package depends on or recommends `flatpak`, and a
missing `flatpak` command means no Flatpak apps. Once the user installs it and adds a remote to
their own installation, Software shows that remote's apps (Bande adds no remote) and Software
Update lists and installs `flatpak update --user` first, without a password or a restart. Software reads the remotes' cached summaries and asks the
remotes only when `bande_packages::schedule::check_due` says the automatic check is due. The
Taskbar and Search watch the `applications` folders on `XDG_DATA_DIRS`, so a first Flatpak app
appears without logging out.

**Firmware** (BIOS/UEFI, drives, docks and other devices) comes through fwupd
(`org.freedesktop.fwupd`), which `bande-settings` only suggests, because Debian's fwupd enables
its own daily `fwupd-refresh.timer`. Without it Software Update shows one line, "Firmware updates
for this computer and its devices", whose Install… installs `fwupd` through PackageKit and says
that fwupd then checks for firmware once a day by itself; a check follows the install. Settings is the fwupd client (`crates/apps/settings/src/software/firmware.rs`): only
a check that refreshes the package lists (Check Now, or a check the person switched on) downloads
new metadata, for each enabled download remote in fwupd's own configuration (LVFS by default),
skipping a remote whose `.jcat` signature is unchanged, and hands it to fwupd with
`UpdateMetadata`; a remote that fails is logged and the others still refresh. fwupd's configuration and its own `fwupd-refresh.timer` are left as Debian
ships them. Each updatable device with a newer release is listed before the packages with its
name, version from → to and the release notes. Update Now installs packages first, then each
firmware: refused while fwupd reports a device problem (battery too low, mains needed, lid
closed, update pending, busy), otherwise the cabinet is downloaded, checked against the release's
SHA-256 and passed to `Install` with interactive authorisation, so fwupd asks through polkit
(`update-internal`, kept for the following devices). Progress follows fwupd's `Percentage`.
Cancelling the password dialog stops quietly and lists the updates again; a device that fails
stops the rest, and the pane shows what did install and what waits for a restart beside the
failure. A device that installs during the restart (UEFI capsules: `needs-reboot`, then update
state `needs-reboot`) joins the restart flow as "Restart to install", with a note to keep the
computer plugged in; one that installs while the computer is off (`needs-shutdown`) asks to shut
down instead ("Shut Down Now"), which also covers any restart, and its note says when offline
packages install on the next start too. A reopened pane, Check Now and Try Again find them again
through fwupd's update state and keep the restart or shut-down row while anything waits for it. After the restart the outcome of each (`GetHistory`, `GetResults`)
is shown once, together with the PackageKit offline results, then cleared with `ClearResults`. Firmware is never
installed by automatic updates; the notification counts it as waiting. fwupd's errors map to
messages that say what to do.

**Install automatically** (`software-updates "install"`): the daily run downloads everything
in the background, waits for five minutes of idle (`ext-idle-notify-v1`, which honours
inhibitors), checks again and installs the live and Flatpak updates when polkit allows them
without a password. Boot and offline updates, and live ones that need a password, are never
installed by themselves: a notification says how many are ready and how many need a restart.
