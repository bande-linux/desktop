# Compositor

`bande-compositor` is a layered compositor: Smithay
handles the kernel and the Wayland protocols, and everything that decides how frames look and
when they reach the screen is Bande's own.

## Layers

- **Kernel and protocol abstraction**: `smithay` handles DRM/KMS atomic modesetting, libinput
  devices, dma-buf import and export, and dispatch of the standard Wayland protocols.
- **Renderer**: Bande's own Vulkan renderer on `ash` (`crates/platform/render`). The choice over
  `wgpu` and Smithay's GLES renderer, and the performance targets, are recorded in
  [`../decisions/0001-rendering.md`](../decisions/0001-rendering.md). It draws rounded-corner
  clips, analytic shadows, rotation and a dual-filter Kawase blur. When the Vulkan device is a
  CPU (lavapipe in VMs and on machines without a usable GPU) the renderer reduces effects: a
  blur region becomes a flat scrim of the sheet colour at 72 % that does not depend on what
  lies beneath it, so moving something under the bar does not redraw the bar.
- **Motion**: a spring model ($\ddot{x} + 2\zeta\omega\dot{x} + \omega^2\Delta x = 0$) drives
  window snapping, minimizing to the taskbar and moving between workspaces.

## Implemented

- **Renderer.** `crates/platform/render` is one Vulkan 1.2 or later device with dynamic rendering
  and synchronization2 (from `VK_KHR_dynamic_rendering` and `VK_KHR_synchronization2` below 1.3, so
  hasvk's Haswell and Broadwell GPUs qualify); every device left out is logged with the reason. Each
  sampled image view (with its chroma plane or colour table) gets one descriptor set, made at its
  first draw and freed with the image; sets come from pools of 64, any pool with room, and a pool
  is destroyed once its last set is freed (with push descriptors, blurs and textures drawn after a
  blur sampled the wrong image on Intel Gen9 with anv; the cause is not traced). It implements Smithay's `Renderer`, `Frame`,
  `ImportMemWl`, `ImportDmaWl`, `Offscreen` and `Bind<Dmabuf>`. Both outputs compose the same Wayland surface
  elements through Smithay: the headless output with `OutputDamageTracker` into a persistent
  offscreen image (read back only for tests), the DRM output with `DrmCompositor`. Each surface
  keeps a texture for its lifetime and an import uploads only the buffer's damaged rows; the damage
  tracker repaints only damaged regions and skips what an opaque window covers. The output is laid
  out in points and drawn in pixels at its scale. All eight `wl_output` buffer transforms are drawn,
  combined with the output's transform; `SurfaceElement` corrects Smithay's source rectangle (with a
  `wp_viewport` crop) for the 90°/270° and flipped 90°/270° transforms and repaints a whole 90°/270°
  surface on damage, as Smithay maps their damage the wrong way round. The stack is kept at
  one height with up to 16 elements that draw nothing (`steady_places`), unless only one is shown or
  one above the lowest covers the display, as it may be scanned out: Smithay's damage tracker counts
  places from the top, with no way to say otherwise, and redraws every element whose place changes,
  so a menu or window shown on top would otherwise redraw the whole display. A blur keeps its levels
  and redraws only what a change beneath it reaches (`Change::Parts`): the changed parts of the
  layers below, and what an opaque window hid when they were copied, once it is seen. The levels of
  a blur redrawn in part are kept twice, down and up; the rest are redrawn whole. An element the
  renderer cannot draw is left out of the frame with one warning; only a lost device fails it. On a DRM
  device the compositor logs the chosen Vulkan device, its driver (name, driver ID, driver info) and
  the device extensions it enabled. When the Vulkan loader offers `VK_EXT_debug_utils`, its messages
  (and the validation layer's, when enabled with `VK_LOADER_LAYERS_ENABLE`) go to the log. Up to
  three submissions are in flight (`render/src/submit.rs`), each with its own command buffer, fence,
  staging memory and timestamps; the CPU waits only when all three are pending, or for work it reads
  back itself (snapshots, captures, copies on the CPU, uploads from client dma-bufs that no frame
  holds). An image, buffer or descriptor set dropped while a submission may use it is destroyed once
  that submission finishes. A frame hands the display a sync file of its submission
  (`VK_KHR_external_semaphore_fd`, the plane's `IN_FENCE_FD` on DRM); when the extension is missing,
  a sync file cannot be exported (the slot then gets a new semaphore), or no GPU time is known yet
  for that display, the frame is waited for, and on DRM the CPU waits before queueing
  whenever the plane cannot take the fence (`needs_sync`: no `IN_FENCE_FD`, older NVIDIA drivers,
  virtio-gpu without syncobj), so a buffer is never scanned out while it is drawn. Completion is
  taken to follow submission order on the one queue, as every driver's ring does. A submission the
  driver refuses drops every kept blur and has the renderer made again (not in its first ten
  seconds when memory ran out; a renewal that fails keeps the working renderer and is tried again
  ten seconds later), as its uploads are lost; a wait that fails counts as a lost device.
  Staging memory unused for two seconds is freed. The render elements of a frame, and with them the
  client buffers they hold, are kept until its submission finishes (`drawing.rs`, woken by the sync file), so no buffer goes
  back to a client while the GPU still reads it. The scheduler prices a frame at its CPU time plus
  the longest GPU time of the last four frames of its display (captures do not count), plus that of
  the frames of other displays the GPU has yet to finish, measured with timestamps masked to the
  queue's valid bits. Client fences are waited for before a commit applies (`sync.rs`: the dma-buf's implicit fences, or the `linux-drm-syncobj-v1` acquire point).
- **Window shape and depth.** Every window that is not full screen is clipped to its
  `xdg_surface` window geometry with 16 pt rounded corners (antialiased in the fragment shader)
  and casts a soft shadow drawn analytically (a Gaussian-blurred rounded box): the focused window's
  is larger and darker (blur 14 pt, 10 pt down, 42 %) than other windows' (7 pt, 4 pt, 22 %).
  The shadow is cut out under the window, so translucent windows do not show it through. All
  windows get this, including client-side decorated toolkits that draw their own shadow outside
  the geometry: clipping replaces it with ours, so every app looks alike. Full-screen windows
  have neither and keep direct scanout. A window's opaque region loses exactly the corner
  pixels its shape leaves uncovered, so damage below an opaque window is still skipped, and a
  shadow's element covers its blur reach, so moving or focusing a window damages its shadow.
  `bande-bench` damages a 64 × 64 patch inside the top window rather than at its corner, since the
  corner lets what lies below show through.
- **Title bars for other toolkits.** A window that binds `xdg-decoration` gets a server-side
  title bar unless it asks for client-side (Qt, foot, SDL and Electron ask for or accept server
  side; our toolkit draws its own and never binds it). GTK 3 and GTK 4 speak only KDE's
  `org_kde_kwin_server_decoration`, whose manager announces server-side as the default: GTK
  windows without a header bar ask for server-side and get our bar, windows with a header bar
  (libadwaita, `gtk_window_set_titlebar`) ask for client-side and keep their own, and a later
  switch is honoured. A mode requested before the surface becomes a toplevel is kept and
  applied when it does. The bar is `bande_graphics::TitleBar`, which `bande-toolkit-platform`
  draws its own with: 40 pt high, a pill on the side `window-buttons` names (the right by
  default, mirrored on the left) with minimize, maximize and close, the menu button (⋮) inside it
  when the window said where its menus are (`org_kde_kwin_appmenu`, or a
  GTK 3 or GTK 4 `GtkApplicationWindow` menu bar through `gtk_shell1`), a
  flush-left Manrope title, colours of the light or dark palette (followed from the portal's
  `color-scheme`) and active, inactive and hover states.
  It is rasterised on the CPU at its display's scale whenever its look changes (and stretched
  to fit while it is drawn on another display mid-drag or in a mirror) and becomes part
  of the window: inside its rounded clip and shadow, in the opening, closing and overview
  animations. The window's geometry includes the bar, so placement, maximizing and tiling size the
  app to what is left below it. Dragging the bar moves the window (with snapping), a double
  click maximizes, the buttons close, minimize and maximize (a press that slides off does nothing), and a band from the rounded outline to 8 pt outside resizes it with the matching
  cursor, the corner cut-outs included, and a corner resizes both ways for 32 pt along each edge
  and 16 pt out diagonally (`resize_zone` in `bande-graphics`, shared with the toolkit); nothing inside the outline resizes, so the bar's top pixel moves the window. A
  floating client-side window gets the same band and cut-outs (the cut-outs are inside its
  geometry, outside the rounded clip, where nothing of it shows) before its client sees any
  of them, and no press outside its geometry is delivered to it at all, however far its input
  region reaches: the clip leaves nothing of the window outside its geometry, so a client's
  own resize border over its clipped-away shadow margins never runs and the corner grabs at
  the curve the person sees, whatever the client's notion of its edges. Every resize band
  answers the pointer only; a touch never resizes a window. A left, right or bottom side against the usable area's limit has
  no room outside, so the compositor takes a 3 pt band inside it before any client
  (`walled_resize_zone`); a top side there has none, and a press on it moves the window. A
  window never opens with its title bar above the top of the screen.
- **Pointers.** Apps ask for a pointer by kind and the compositor draws it from
  Bande's own set, so none can be missing. Each pointer is one SVG in
  `crates/platform/compositor/data/cursors/` (24 × 24, its hotspot in `data-hotspot` on the root),
  drawn in Bande's own style: a slim black arrow with a white rim and a soft shadow,
  white hands with black outlines, an I-beam, slim two-way resize arrows, wall-bar one-way
  arrows, badges for menu, copy, alias, help and not allowed, a dark spinner. `cursor_set.rs`
  maps every `wp_cursor_shape_v1` kind to a drawing; the compositor embeds the SVGs and renders
  them with resvg at the exact pointer size and scale, once per kind and scale, and falls back
  to a tiny built-in arrow (logged) only if rendering fails. At package build time
  `bande-cursor-theme` renders the same sources into the Xcursor theme `Bande-Cursors` (CSS and
  X11 names, 24 to 128 px) for clients that load cursors themselves; the session exports it as
  `XCURSOR_THEME` and the portal as `cursor-theme`. While the pointer is on a frame zone of ours,
  or a move or resize holds a window (from our edges or `xdg_toplevel.move`/`resize`), the
  compositor's pointer wins over the client's: the arrow for a move, the edge's two-way arrow
  for a resize, or a one-way arrow against a wall bar when the window is at its
  minimum or maximum size and that edge can only move one way.
- **Controls over the Browser's own row.** A client-side window of `org.bande.Browser` keeps its
  tabs in its top row and has no title bar of ours; the compositor draws only the control well
  (`WindowControls` in `bande-graphics`) over the 78 pt of a 48 pt row at the side the window
  buttons setting names, in front of the client's surfaces and behind its popups, and takes the
  presses there with the same code as a title bar. Everything else in the row is the client's, so free tab-row space stays its own
  move request. Full screen removes the well. The rule is the app id plus client-side, so a build
  that asks for server-side gets a normal title bar, and any other Firefox is left alone.
- **dma-buf.** `linux-dmabuf-v1` serves every format and modifier the GPU can import from a dma-buf
  for sampling: `render/src/formats.rs` asks once per device, with
  `VK_EXT_image_drm_format_modifier` (any device but a CPU one), for each format's modifiers and
  keeps those that `vkGetPhysicalDeviceImageFormatProperties2` accepts as importable dma-buf images
  for the usage (sampled with linear filtering for textures; colour attachment, blending, sampling
  and transfers for render targets), with their memory plane count, largest size and whether the
  planes may be bound apart. At start-up each pair is proven once: a small image is allocated with
  the modifier (by Vulkan when the driver can export it, otherwise by GBM on the card), imported
  again through the same path as client buffers and given its views; all of them are then handed
  between the foreign queue and Bande's in one submission, and the time it took is logged. A pair
  the driver refuses is not offered, with one warning naming the device, the driver and the step
  that failed; a tiled pair that neither Vulkan nor GBM can allocate is left out too, and one that
  failed for a passing reason (memory, file descriptors, a lost device) is kept. Every version of
  the protocol only ever lists what imports, and a renderer started again on the same device keeps
  the proven set unless the proof itself lost the device; on another device it proves again. The
  formats are ARGB, XRGB, ABGR and XBGR in 8 and 10 bits per channel, NV12 and P010 for video
  (BT.709 limited range, converted in the `video` shader), each with its tiled and compressed
  modifiers; LINEAR ARGB8888, XRGB8888, ABGR8888 and NV12 always, also without the extension. Frames
  are drawn in the 8- and 10-bit formats (each format's pipelines are made with its first buffer);
  shadows, blurred backdrops, converted colours and 10-bit content shown in 8 bits are dithered by
  half a step with a pattern fixed to the pixel, and 8-bit content passes through unchanged. On a
  DRM device it is version 4 with feedback: the main device and tranches name the card's render node
  and a scanout tranche lists the primary plane's formats and modifiers that the GPU can also
  sample; headless it is version 3 with LINEAR only. A buffer is accepted with exactly the memory
  planes its modifier has (a compressed modifier has more than the format: Intel CCS one for the
  pixels and one for the compression data, AMD DCC up to three) and carries the DRM node so that
  `DrmCompositor` can scan it out. Such a buffer is imported once as a Vulkan image with its
  modifier and one explicit layout per memory plane (offset and stride, the stride required only for
  the format's own planes, as a clear-colour plane has none; size and pitches zero); planes in
  separate dma-bufs make a `DISJOINT` image with one memory per plane, refused when the modifier
  cannot be bound that way or a plane needs dedicated memory. Only a LINEAR plane is checked row by
  row against its buffer, as a tiled layout is the driver's. The image is sampled in place every
  frame, without a copy: a frame acquires it from the foreign queue in `GENERAL` before its first
  draw and releases it back in `GENERAL` when the frame ends. A buffer that still fails to import
  (from another GPU, or with a layout the driver refuses) fails alone: it stays accepted (a
  `create_immed` client is never disconnected for it), it is logged once and not tried again, the
  surface keeps showing its last buffer that worked, and when the buffer was tiled the surface's own
  feedback is changed to LINEAR only, so its client allocates buffers that import; other clients
  keep every format. A buffer that failed for a passing reason is tried again, and a restarted
  renderer gives the surfaces it switched to LINEAR the full feedback back. A LINEAR buffer that
  cannot be sampled that way (offset or stride not a multiple of 16, or a driver or lavapipe without
  the extension) is imported as a Vulkan buffer and its damaged rows copied into the surface's
  texture, so any stride works; that buffer is acquired from the foreign queue for the copy and
  released after it. A LINEAR plane whose stride is shorter than a row, or whose last row ends past
  the dma-buf, is refused. Uploads are submitted with the frame, or on their own when no frame is
  rendered (a covered window that keeps drawing, direct scanout), so pending staging memory cannot
  pile up. Explicit sync is `linux-drm-syncobj-v1`, offered when the DRM device supports syncobj
  eventfds.
- **DRM backend.** `bande-compositor` opens the first card with a connected connector (or
  `--drm-device`) through a libseat session and drives every connected connector on its own CRTC,
  each with its own `DrmCompositor`, frame clock and scheduler. The renderer runs on the Vulkan
  device whose `VK_EXT_physical_device_drm` primary or render node is that card, so the GPU that
  drives the display also composes and the dma-buf feedback names the right device; without a match
  it takes an integrated GPU before a discrete one. When the GPU can render into a tiled modifier of
  the primary plane, the frames are drawn straight into GBM scanout buffers (`GbmAllocator` with
  `RENDERING | SCANOUT`, the modifier chosen by GBM among those the plane and the GPU share),
  imported with the same per-memory-plane layouts as client buffers and handed between the GPU and
  the display through the foreign queue (a buffer's first frame starts from `UNDEFINED`, as it is
  drawn whole); with a colour profile each buffer has its own unconverted image that the frame is
  drawn into, and only the drawn regions are converted into the buffer. When such a buffer
  fails to be allocated, imported or drawn into (not for a lost device, exhausted memory, an
  interrupted wait, an inactive display or a swapchain without a free buffer), that output steps down
  for as long as it is connected: first to LINEAR GBM buffers, then to dumb buffers; another display
  starts again from tiled buffers. With LINEAR GBM or dumb buffers, or without a tiled modifier, the
  renderer binds the buffer as a dma-buf: each frame is rendered into its own image and its drawn
  regions copied out (the buffer acquired from and released to the foreign queue around the copy),
  by the GPU when the device is a real one that can import the buffer and the first frame read back
  through a mapping matches what the GPU copied (the buffer is marked first, so a copy that never
  lands is caught), otherwise (lavapipe and `kms_swrast`, or a refused import) through a mapping on
  the CPU; `--headless` keeps the offscreen output for CI and the bench. Only the first card with a
  connected display is driven; displays on a second GPU stay dark. udev change events probe the
  connectors again, so plugging a display in or out takes effect without restarting the session. A
  connector that goes away is held as lost for three seconds before it counts as gone, so a
  monitor's own hotplug pulse (many pulse it about 0.6 s after waking, which makes the kernel mark
  the link bad and costs a second mode-set) moves nothing; a display that comes back with another EDID of
  its own (HDR or deep colour switched in its menu) is asked for frames anew. A mode is tested with the driver before
  it is used. A refused mode falls back to the next that passes, nearest size first, without
  touching the saved settings; with none left the display waits for the next change event. The link
  is set good again in the frame path, after any pending flip. A display gets 10-bit
  tiled buffers when all of these hold (`output_format.rs`): the EDID states ten or more bits (base
  block or DisplayID; over HDMI its deep colour flags, within its character clock at that mode), the
  plane and the GPU share such a layout, a test commit in the mode takes the buffers, and
  `deep-colour` is not off for it (Settings ▸ Displays ▸ Deep color). Otherwise it gets 8 bits;
  the refresh rate is never lowered for depth. The choice is made again when the mode or the setting
  changes or the session comes back, on the live surface, so the CRTC stays on. Buffers that fail
  lose depth first, then tiling, then GPU rendering, for as long as the display is connected. A
  flip the kernel refuses is committed once whole, with a mode-set allowed and nothing but the frame
  on the planes; refused again, the display loses depth in that mode, or keeps the buffers it shows.
  Refusals are forgotten when the setting is switched or the session comes back. Every such change
  draws the display again by itself and counts as a stall until a frame shows. `max bpc` is what it
  was found at, or the frames' bits when that is more, and 8 while deep colour is off. Smithay's
  public commits carry no connector properties, so it is set by a blocking commit of its own, tested
  first as it is committed and only when the value differs: a mode-set, shared with a new mode of the
  same size and apart from one of another size; the value stays after the session, and a display
  that then refuses the depth gets it back. One display's depth is not lowered for another's sake. Above eight bits the kernel may still send
  fewer, which nothing but its debug files tells; frames are dithered to the buffer's depth, so a
  link that cuts 10 bits to 8 shows coarser shadows than 8-bit frames would. On GPUs without
  compressed 10-bit layouts (Intel gen9) scanout reads every pixel uncompressed, also when idle: at
  2560×1440 and 144 Hz 2.1 GB/s. An interlaced mode is left out when a progressive one has its size.
  A display is named by its EDID
  (maker from the PNP id, model and serial from the descriptors without control characters,
  falling back to the product code and
  serial number; two displays with the same name are told apart by their connector). A fullscreen
  opaque dma-buf window is put on the primary plane without composition. A display whose connector
  can change its refresh without a mode-set gets variable refresh while a full-screen window on its
  active workspace says its content is a game or video (`wp_content_type_v1`), unless
  `variable-refresh #false` is in its settings (Settings ▸ Displays ▸ Variable refresh
  rate); presentation feedback then reports the refresh as variable, with the mode's
  as the fastest. Tearing page flips are not offered: Smithay 0.7's `DrmCompositor` cannot ask for
  `DRM_MODE_PAGE_FLIP_ASYNC`.
- **Displays.** Every output lives in one logical coordinate space in points. Its mode, scale
  (fractional too), rotation and place come from `display` and `arrangement` in `config.kdl`
  (followed live through `org.bande.Config`): the arrangement remembered for exactly the
  connected set, else the largest remembered subset with the rest placed to the right; a
  display nobody configured gets its preferred mode at its highest refresh rate, the automatic
  scale for its pixel density and a place to the right of the others, top-aligned with the main
  display. The main display sits at the origin; it is the remembered one, else the one that was
  main before. Each output keeps its own layer surfaces (`wlr-layer-shell` surfaces without an
  output go to the main display, except the launcher, the screenshot palette, Quick Settings
  and confirmations, which open on the display with the pointer; the launcher and Quick Settings
  open again on the display of the bar pressed, for a shortcut of the keyboard focus, else the
  pointer; a trackpad pinch opens the launcher on the display with the pointer; Quick Settings
  opens on the display that asked while its volume or brightness pop-up shows on another
  display; and Quick Settings and the Notification Center are placed by that display's bar), its own lock surface and its
  own row of workspaces. A window belongs to one display (through its workspace) and is drawn
  only there, except while it is dragged across an edge; it is told the display through
  `wl_surface.enter`/`leave` and its scale through `wp_fractional_scale_v1`, so it redraws
  sharp when it moves to a display of another scale. The pointer moves across the displays at
  their own scales and never leaves them (it stops at an edge without a neighbour); a move
  redraws only the displays it leaves and enters (and their mirrors), where the damage is the
  cursor's, on the cursor plane when `DrmCompositor` can put it there; a new
  window opens on the display with the pointer, cascading only from its app's windows shown on
  that display, maximizing, full screen, tiling and snapping
  use the window's display, and dragging a window until the pointer crosses onto another
  display moves it there. `Shift+Super+Left/Right/Up/Down` move the focused window to the
  neighbouring display in that direction keeping its relative place (shrunk only when it does
  not fit), which it reaches with the opening spring; a window with our title bar keeps it
  across displays and the app is sized to what is left below it. When a display's scale or
  resolution changes the pointer keeps its relative place on it. The last display is parked, not removed: nothing moves, no frames are drawn, it counts as off and the display bus does not list it; the same display picks up where it was, and another one replaces it the way any display replaces a departed one. When a display goes away its shown
  workspace's windows join the main display's shown workspace and its other workspaces join the
  main display's row, each window keeping its relative place; when it returns, those windows
  and workspaces go back to it, at the place they had. Closing the lid sets the built-in panel
  aside the same way while another display is connected: its windows and the main role go to
  the others and its CRTC is turned off; opening the lid brings it and its windows back. With no
  other display the closed panel stays the only one and is turned off. The lid follows
  libinput's lid switch and logind's `LidClosed`, read at start and after waking (at once and
  again 2 s later), since libinput does not report a lid opened during sleep; a reading after
  waking never overrides a lid switch libinput reported since, and a key or click on a built-in
  keyboard or touchpad (I8042, I²C, SPI or RMI bus) while the lid counts as closed opens it. A display connected while every other one is off
  starts off and lights with the rest on the next input, so a monitor that drops its hot-plug
  signal in standby does not wake the others; opening the lid counts as activity. `wlr-output-management-v1` lists the
  displays (the head description is the display's name) and applies configurations from tools
  such as `wlr-randr`; Settings reads it. A display can mirror another (`mirror=` in the
  arrangement): it keeps no windows or workspaces of its own, the pointer does not enter it, and
  it shows its source drawn again at the scale that fits it, centred. A rotated display is laid
  out upright in points and the renderer turns every quad, clip and shadow into the framebuffer.
  The desktop surface and the taskbar are drawn on every
  display: the compositor tells the shell the displays that show their own picture, the main one
  first (`bande_shell_v1.displays`, on binding and whenever a display comes, goes,
  starts or stops mirroring or the main display changes), and the shell opens a desktop and a taskbar
  on each of them in its one process; on every display but the main one the desktop shows only
  the wallpaper and no icons, and the notifications stay on the main
  display. The lock
  screen asks for the password on the main display; while locked, every other display shows only
  its wallpaper.
- **Settings ▸ Displays.** An arrangement of the displays (shown when there are two or more)
  lets the user drag a display's rectangle; on release it snaps edge to edge beside the nearest
  display, aligning tops, bottoms or centres within 48 pt, and never onto another display; with
  the keyboard, Space picks a display and the arrows put it on that side of the main display.
  The main display carries a white bar along its top. Each display then offers Use as (Main
  display, Extended, Mirror), Scale (Default, then Larger Text to More Space, each
  shown as the size the desktop looks like at the native resolution), Resolution (up to four sizes
  of its native shape first, then every other mode below a separator in the same menu), Refresh rate,
  Rotation and Variable refresh rate. Night Light, for every display, follows them. Every change is written to
  `config.kdl` and applied live. A change of resolution, refresh rate, rotation or variable
  refresh is a trial: Settings asks "Keep these display settings?" in a dialog that takes the
  keyboard focus, with Keep and Revert. Revert is the default, taken by Enter and Escape alike, so
  keys pressed in front of a blank screen never keep its mode; unless Keep is chosen within
  15 s `bande-config` itself restores every display changed since the trial began, so closing
  or losing Settings, logging out or switching off during the countdown cannot keep a mode the
  display can't show. When a trial can't start, Settings closes the dialog, reverts and says why.

- **Colour.** Frames are shown as sent unless a display's settings in `config.kdl` name a
  `colour-profile` (Settings offers none yet): `"display"` builds a profile from the EDID's
  primaries, white point and gamma, unless the EDID says the default colour space is sRGB or its
  primaries are within 0.02 of sRGB's, and none when the primaries are implausible (red not the
  furthest right, green not the highest, blue not the lowest above zero, a white point at y = 0 or
  outside the primaries); `"srgb"` and `"none"` leave frames alone; `"display-p3"`;
  or the path of an ICC matrix-and-curve display profile. A profile that differs from sRGB
  converts frames: a shader decodes sRGB, applies the matrix to the display's primaries
  (relative, white kept, Bradford-adapted through D50) and encodes with the profile's own tone
  curves through a 4096-entry table of 10 bits, on the drawn regions only, from the buffer's unconverted
  image into the buffer, so no pixel is converted twice. The conversion belongs to the buffers bound
  while a display's frame is drawn (`VulkanRenderer::converting`), so captures, thumbnails and other
  displays stay sRGB; a display whose conversion changes in any way draws its buffers anew, one whose
  conversion fails shows colours as sent, and the first frame of a session on a converting display
  does not fade in over what the screen showed, as that may be converted already. While a display
  converts, nothing is scanned out directly or put on a plane. A CPU renderer does not convert.
- **HDR.** Off unless a display's settings say `hdr` (Settings ▸ Displays ▸ HDR, shown only for displays
  in `org.bande.Displays`' `Hdr`: the EDID states PQ and BT.2020 RGB and ten or more bits, the connector has
  `HDR_OUTPUT_METADATA` and a `Colorspace` with BT2020_RGB, and the plane and the GPU share a 10-bit tiled
  layout). It is a kind of buffer in the depth state machine: 10-bit tiled with the HDR signal first, then
  everything there is without it, so a refusal ends where the display was. The signal (metadata, colour
  space, `max bpc` and the mode) is set by one commit that also takes the frame off the planes, so nothing is
  shown in the wrong signal; a driver that wants its primary plane gets the display switched off around it
  instead. What another process left on the connector is never taken for Bande's: entering HDR writes
  everything, and without HDR it is taken back before the first frame. Bande takes its own back when HDR ends,
  when a key switches the virtual terminal (and draws HDR again only if that did not happen within half a
  second) and whenever the process leaves, also by an error; a display that was in HDR keeps no last frame. A
  switch from elsewhere (`chvt`, user switching) cannot be caught: seatd and logind take the device away
  before they tell, so a text console stays in HDR until Bande returns. Frames are drawn as
  ever into the buffer's unconverted image, in sRGB with ordinary white at 203 cd/m² (less on a
  display whose peak is lower), and the conversion pass encodes BT.2020 and PQ; while HDR content is drawn on the
  display that image is half-float, so light above white and colours outside sRGB survive. Night
  Light is part of that conversion instead of the gamma ramp, and planes, the cursor plane and direct
  scanout are not used. Captures, thumbnails and displays without HDR read HDR content tone-mapped
  (BT.2390) to ordinary white, and it is never put on a plane. While a display has HDR on, `wp_color_manager_v1` is offered with sRGB
  (gamma 2.2) and PQ in BT.2020, parametric and perceptual only, with each surface's preferred description following its display and
  a description taking effect with the next buffer; without one, nothing about a
  session differs: no global, pass, commit or property.
- **Frame pacing.** Each output has its own scheduler (`clock.rs`) and measured timing (`pacing.rs`); no rate is assumed beyond the mode's. The vblank grid is estimated from page-flip times alone: phase and period follow a slow filter, an error over an eighth of a refresh is an outlier, eight in a row or a long idle re-anchor it, and it owns the sequence number. A frame starts at its slot minus a budget and a commit lead. The budget is the 95th percentile of the last 64 renders or the longest of the last 4 if that is more (so a spike is forgotten in 4 frames while heavier content is priced at once), plus the 99th percentile of how late the timer woke us (1 ms until one is measured; a wake too late for its slot is measured too), plus a pad that grows when a commit comes too late for its slot and decays while none do. The commit lead is how long before its slot a commit must return, learned from which vblank each flip really landed on: it starts at 35 % of a refresh, again on the first real flip, comes down until the first miss, rises when a commit with time to spare still misses (some drivers move a commit that returns too close to the flip to the next refresh), and is lowered slowly afterwards to follow changes. A frame aims at the first slot its typical render and the lead still fit before, so renders longer than a refresh aim further ahead; a wake-up past the start time still goes if that holds, and otherwise takes the next such slot. When over 5 % of 128 frames miss, the pad rises. Without flips (headless) the lead stays at its start. If no frame can start within a second, the output falls back to classic timing and says so in the log. A timer wake dispatches every ready source first, so input right up to the latch counts, and no timer runs without a wanted frame or a frame callback. The default is still the classic rule (the longest of the last 16 frames plus 1 ms); the measured timing above runs only with `BANDE_FRAME_TIMING=learned` until it is measured again on real displays. Frame callbacks are taken when a frame is latched and go out once it is committed, so a client gets the time up to the next frame's start, not what is left after the flip. A client whose time from callback to the commit of its next buffer is known (its 95th percentile over at least 8 frames, `frame_callbacks.rs`; a commit without a buffer, such as one that only asks for the next callback, does not count) gets its callback that long plus 0.5 ms before the next frame starts, so it reads the latest input and its frame is shown at once; a client that misses the latch this way goes back to the early callback for a second. No timer exists unless a callback is waiting. `wp_presentation` feedback (estimated vblank time, refresh, sequence, `vsync`, on DRM also `hw_completion`) is sent at the page-flip event, or the vblank on headless; a superseded commit's feedback is discarded, and a render that overruns its vblank is presented at the next one.
- **Window motion.** Every window state change is animated by springs on x, y, width, height
  and opacity, sampled at the frame's vblank (`Compositor::animate_on`, called by each output's
  scheduler before it latches a frame). Animations are closed-form springs, so every display
  samples its own vblank, even one earlier than another display's last frame, and displays
  of different rates never repeat a frame. An animation stops once its remaining motion is
  invisible: within 0.25 physical pixel (1/512 for opacity) and slower than that per 20 ms.
  Opening grows from 96 % and fades in (`standard`); closing keeps the last frame's textures,
  and the app's buffers they were drawn from unreleased until the window is gone (a released
  buffer may already hold the app's next frame, or garbage while it tears down), and shrinks to 98 % while fading out (`fade`, settled within 170 ms), and the toolkit
  withdraws the window before it releases its GPU surface; minimizing scales
  into the app's taskbar icon, reported with `bande_shell_v1.set_icon_rect`, or toward the
  taskbar's centre (the bottom edge without a taskbar), drawn above the taskbar (`gentle`); restoring
  plays it back. Maximize and full screen (`standard`) start at the request and stretch
  the current buffer until the app commits its new size. Each operation only sets a new
  destination, so a second action mid-flight turns back from the current position and
  velocity. Input, focus and configure go to the destination at once; the input stack never
  contains a window that is only still animating. An animation that has never been sampled
  is drawn at its destination. Reduce Motion follows the Settings portal's
  `org.freedesktop.appearance` `reduced-motion` key (read once at session start, then on
  `SettingChanged`): windows and the snap preview keep their rectangles and fade with `fade`.
- **Snapping and tiling.** The edges are those of the usable area, the display minus the taskbar, so
  a drag against the taskbar snaps. Dragging a window until the pointer touches the left or right
  edge previews the half, within 64 pt of a corner the quarter, and against the top maximize; the
  translucent rounded preview grows from the pointer at once, except at an edge shared with another
  display, where the pointer must rest 250 ms so a window can still be dragged across. Releasing
  over a shown preview springs the window into it. `Super+Left/Right` tile halves, `Up/Down` on a
  half give its top or bottom quarter and on a quarter go back to the half, `Up` maximizes a free
  window and `Down` returns a maximized one. Halves, quarters, the preview, the offered other half
  and maximized windows are laid out in the placement area (`Screen`'s usable area inset by
  `Bar::window_gap`, the spacing of a floating taskbar): the gap is on every edge of every display,
  where the taskbar's own zone already holds it, and once between neighbours. It is 0 with an
  attached taskbar, at most a quarter of a very small area, and full screen has none. A change lays
  placed windows out again and leaves free ones alone. Gaps are whole points, so at a scale where
  the spacing is whole pixels every gap is exactly as wide, and an odd point left over goes to the
  right or lower window. A tile is only a shape: the window keeps its rounded corners, shadow and
  resize edges, and gets no xdg-shell tiled states, since clients drop their resize edges for those
  (GTK) and would have none to offer. `bande_app_v1.window_tiled` tells toolkit apps instead.
  Dragging the edge two neighbouring tiles share resizes both and keeps their gap, down to the
  neighbour's minimum size, and both stay tiled; resizing any other edge makes the window an
  ordinary window of that size. Dragging a tiled window away gives back its earlier size under the
  pointer; one that became ordinary keeps its size. Filling the other half fills what the tile next
  to it leaves free.
- **Drag and drop.** The compositor draws the drag icon a client passes to `start_drag` at the
  pointer, offset by the icon's attach offset, below the pointer. Holding Ctrl makes a
  drop a copy and Shift a move, when source and destination offer it; otherwise the
  destination's preferred action wins. The choice is made when the destination sets its
  actions; pressing or releasing Ctrl or Shift mid-drag sends the destination a motion at the
  same place, so a destination that sets its actions again on motion (ours and GTK do) gets the
  new action without the pointer moving. The icon is drawn on every display it overlaps, and
  the pointer shows what a drop would do: `copy` for a copy, `move` (the arrow in most themes)
  for a move, `no-drop` where nothing accepts. A drag whose source dies ends at once; when the
  surface under the drag dies the drag moves on to what is now under the pointer.
  A drop nobody accepts slides the icon back to where the drag began with `standard` (with
  Reduce Motion it fades where it was dropped), from the last drawn frame of the icon, so it
  survives the client destroying the icon.
- **Gestures.** The compositor claims four-finger pinches (thumb and three fingers) and
  forwards every other swipe, pinch and hold through `zwp_pointer_gestures_v1`. A spread pushes
  every window aside to a 24 pt sliver at the nearer side edge, tracking the fingers 1:1 (a
  scale change of 0.6 is the whole way, with the 0.55 rubber band beyond); on release the
  progress projects with `Decay::NORMAL` from a least-squares velocity over the last 100 ms,
  rounds to shown or hidden and settles with `momentum` above 2 pages/s, `standard` below and
  `fade` with Reduce Motion. While the desktop shows, windows take no input and the keyboard
  leaves the app; pinching back or activating any window brings them back and returns the
  keyboard. A four-finger pinch from the normal state opens the launcher. The compositor also
  claims three-finger swipes: once the fingers have moved 16 units the axis locks, and a
  horizontal swipe switches workspaces, a swipe up opens the overview and a swipe down shows
  the focused app's windows (below). Two- and four-finger swipes go to apps.
- **Workspaces.** Each display has its own row of workspaces; swipes and switching shortcuts act on the display with the pointer, the overview opens on every display with that display's windows and strip (a window dropped on another display moves there), and shell clients learn the row of the display with the focused window. A window opens on the active one
  (a window of another app opened while a full-screen workspace is active opens on that
  workspace's home). Workspaces are made on demand: moving a window past the last one adds
  one, and so does going full screen, which gives the window a workspace of its own right
  of its home; leaving full screen takes the window home and the full-screen
  workspace goes away. An empty workspace goes away once the view has settled elsewhere,
  except the home of a full-screen workspace and the last ordinary one. Switching slides
  the whole row with `standard`: windows move with it while the wallpaper stays, and the
  keyboard goes to the frontmost window there. A three-finger horizontal swipe tracks the
  fingers 1:1 (350 units per workspace, rubber band past either end) and settles like the
  show-desktop pinch, with `momentum` above 2 workspaces/s; a new swipe during the settle
  takes over from where the row is. Keyboard (Super is the system key and Ctrl belongs to
  apps, so `Ctrl+Left/Right` alone is not taken): `Ctrl+Super+Left/Right` switch to the
  neighbour, and `Shift+Ctrl+Super+Left/Right` take the focused window along. A window being dragged by its title
  bar comes along to whichever workspace the user switches to. A switch started while the
  row is still moving keeps its velocity. `bande_app_v1.move_to_workspace`
  moves a window from its menu without following it: it slides off the screen and the
  keyboard goes to the next window. Focusing a window anywhere (the taskbar's activate app or
  window, Alt+Tab, an activation token) shows its workspace first. Shell clients learn the
  row through `bande_shell_v1`: `workspaces(count, active)`, sent on binding and on
  every change. With Reduce Motion a switch crossfades the two workspaces in place.
- **Overview.** `Super+W` or a three-finger swipe up (300 units for the whole way, tracked
  1:1 and released like the other swipes) open it; `Super+W` again, `Escape`, a click on empty
  space or a swipe down close it. There are no hot corners. Every
  window of the active workspace flies from where it is to a layout without overlap (rows by original height, left to right by
  original position, one common scale, never enlarged) under the workspace strip, and back
  when the overview closes, with `standard`; the drawing is the window's own live buffer
  scaled, never a copy. The strip slides down from the top: one live thumbnail per workspace
  (wallpaper and windows, scaled from the same textures), the active one ringed, and a "+"
  that adds a workspace. The selected window (the focused window at first, then the one under
  the pointer or reached with the arrow keys) is ringed and shows its title below it, drawn
  with `bande-graphics` once per title. A click on a window or `Return` focuses it, a click
  on a thumbnail switches there and closes the overview, and dragging a window by 4 pt
  lifts it under the pointer: dropped on a thumbnail it moves to that workspace, on the "+"
  to a new one, elsewhere it springs back. Typing filters by title or app id (the others dim
  to 25 % and cannot be selected), `Backspace` edits and the first `Escape` clears the
  filter. Keys never reach the app while the overview is open, except Super shortcuts, so
  `Ctrl+Super+Left/Right` and a horizontal swipe move between workspaces inside it, each
  workspace with its own layout. Empty workspaces are kept until the overview closes. App
  windows show only one app's windows from every workspace without the strip, its minimized
  windows in a row below the others, dimmed like other items shown on request, and named "(minimized)" in the title and to the
  screen reader; choosing one restores it:
  a three-finger swipe down for the focused app, and
  `bande_shell_v1.show_windows(app_id)` (an empty app id opens the plain overview) for
  the taskbar. With Reduce Motion the windows stay where they are and fade out while the
  overview fades in.
- **Switcher, window memory and the other half.** `switcher/` holds the Alt+Tab
  session (behaviour.md has the rules): a dwell of 150 ms counted in vblank time, then
  a card laid out once per change (a row of tiles, shrunk uniformly to fit the display) whose
  frame and selection well are `FillElement`s driven by `Motion` on the `quick` spring, the
  icons and name painted on the CPU with `bande-graphics` into memory buffers at the output
  scale, and window thumbnails drawn from the windows' own textures as in the overview. App
  names and icons come from desktop entries through `bande-xdg`, cached, and reread at most
  every 30 s while an app is unknown. `access.rs` publishes the compositor's own UI through AccessKit, each as its own
  window, with actions coming back through one channel: the switcher card (a list box whose
  selected option has the focus) only while it shows; the window and Tile menus (the
  toolkit's menu nodes, focus on the highlighted item); the overview (a list of windows and a
  tab list of workspaces); the free-half panel (a list of windows); and the title bar or
  Browser control well of the focused window (title-bar buttons that click, without taking the
  screen reader's focus).
  `recall.rs` keeps the window memory file (written by its own thread, the latest state winning and flushed at exit, so a slow disk never holds a frame), `assist.rs` the free-half panel, which reuses the
  overview's `arrange` and the switcher's thumbnails.
- **Force Quit** (`force_quit/`): the compositor's own window, so it opens when the shell or
  the focused app hangs; [behaviour](behaviour.md) has the rules. Apps are killed through a
  pidfd taken at connection, and through `cgroup.kill` when they run in their own scope. The
  shell is listed as "Taskbar & Desktop" with Relaunch, which kills it for the supervisor to
  start again; a shell client that leaves a ping unanswered loses any keyboard-exclusive layer
  focus at 2 s, and `bande-shell` itself is relaunched the same way at 5 s (the lock screen,
  screenshots and session dialogs only lose the keyboard).
- **Not responding.** Whenever the user interacts with a window, and for every app when Force
  Quit opens, the compositor pings the app through `xdg_wm_base.ping` (at most once a second),
  and shell clients, whose surfaces are not toplevels, through `bande_shell_v1.ping`. The loop
  flushes its clients before every sleep, so a ping never waits for other traffic, and a client
  the compositor started over a socket pair is known by its child's pid, not the socket's.
  An app that has not answered after 2 s is not responding: its windows are veiled in a soft
  grey (24 %), the pointer over them is the `wait` cursor, and shell clients get
  `bande_shell_v1.app_responding(pid, app_id, 0)` so the taskbar can mark it; the compositor's
  own Force Quit window (`force_quit/`) marks it in its list. The answer, or the app's exit,
  lifts the veil and sends `responding 1`.
- **Springs.** `crates/libs/spring` is the closed-form solution for under-, critically and
  overdamped springs, parameterised by angular frequency $\omega$ and damping ratio $\zeta$. A
  trajectory depends only on elapsed time, never on frame rate, and retargeting keeps position
  and velocity continuous.
- **Session.** The compositor starts the shell clients and the clipboard daemon on socket pairs
  and restarts them (see [behaviour](behaviour.md)); `bande-compositor --greeter` runs only
  the greeter ([session](session.md#display-manager-and-greeter)).

## Popups

Each placement states where it wants to be and how it may yield, through the `xdg_positioner`
rules, and the compositor solves it. A menu at the pointer opens below and to the right and flips
up or left; a menu below a rect flips above; a submenu opens to the right of its item, overlapping
its menu by 2 pt, and flips only left (it slides rather than flipping up, so the item stays beside
it). What still does not fit slides along the edge, and a menu taller than the room is shortened
to no fewer than three rows and gets a 20 pt chevron band at each end with more items: resting on
one scrolls at 300 pt/s, and the wheel and keyboard navigation scroll too. The room is the display
holding the anchor minus the bars' exclusive zones. This holds for popups of windows, nested
popups and layer surfaces; a layer popup is placed again once the layer adopts it, since its
parent is known only after `xdg_surface.get_popup`.

## Tab tear-off

An app that tears tabs off (`Window::set_detachable_tabs`) starts a drag and drop with
`Window::start_window_drag` and attaches a new window holding the tab with
`Window::attach_to_drag` (`xdg_toplevel_drag_v1`). The compositor moves the attached window with
the pointer, leaves it out of the drop-target search and maps it under the pointer at the grabbed
point. Released where no window takes it, the drag reports a drop (`dnd_drop_performed` before
`cancelled`) and the window stays; Escape cancels and the app puts the tab back. A drag and drop
is used rather than `xdg_toplevel.move`, because a move hides the pointer from every client until
release, so no other window could offer to take the tab and Escape could not be told from a drop.
Header tabs are marked with `Header::tabs`; free space in rows below the header moves the window
once the app names it with `Window::set_move_areas`.

## Night Light

`night-light { on schedule from to warmth }` in `config.kdl`: the sun times come from the time
zone's main city in `zone.tab` through `bande-datetime`'s `daylight`, or `schedule "custom"` with
`from` and `to`. `warmth` 0–100 runs from 5000 K to 2700 K. Each CRTC's `GAMMA_LUT` is
filled with the `GAMMA_LUT_SIZE` entries it asks for, from a white point normalised to 6500 K; a
driver with only legacy gamma gets a ramp, and one with only a `CTM` a matrix. Without a tint
there is no table at all (some drivers round to 8 bits with a legacy-size one): nothing is set on a
display that has none, and a table, matrix or ramp another process left is taken away. Scheduled changes fade over a
minute, switching fades in 1.5 s and a new warmth applies at once; it wakes every 50 ms only while
fading. A display that can do none of these is left alone with one log line; a tint
the display was too busy for is tried again up to five times, after 250 ms and then twice the wait each time, and the tint is looked at
again after a session switch or wake once the first frame has flipped.

## Sleep and wake

1. *Before sleep.* `bande-power` holds a logind `delay` inhibitor for sleep. On
   `PrepareForSleep(true)` it locks the session unless locked; the compositor starts `bande-lock`
   and sets `LockedHint` only once a frame of the lock screen is presented on every display that
   is on; with every display off (a closed lid, the display turned off) once the lock screen has
   drawn on each, so its frame is the first one shown on wake.
   `bande-power` waits for that change, at most 3 s, then releases the inhibitor, so a lock screen
   that never draws leaves the displays blank rather than holding sleep back. Input devices are
   suspended, so keys held into sleep are released.
2. *On wake.* `bande-power` takes a new inhibitor. The compositor resets every display's DRM state
   for a full commit, rescans connectors (a different display on the same port is set up afresh),
   restarts each frame scheduler so a lost page flip cannot stall it, reopens input devices and
   counts the wake as activity. A frame a display refuses is dropped and logged.
3. *Clocks.* Frame, animation and idle timing use monotonic time, which stops during sleep. Wall
   clocks wake on `CLOCK_REALTIME` timers with `TFD_TIMER_CANCEL_ON_SET`, which fire on resume;
   notification expiry runs on `CLOCK_BOOTTIME`.

The power button: while its user session is the active one (logind's `Active`), the compositor
holds logind's `handle-power-key` block inhibitor, so logind leaves the key to it, and on a press
released within five seconds, seen through libinput, it locks its own session through logind
and, where `CanSuspend` is `yes`, suspends. It drops the inhibitor whenever the session is not
active, so the login window, the text console and other desktops keep Debian's behaviour, and it
takes none when an administrator has set `HandlePowerKey=` in `logind.conf` or a
`logind.conf.d` drop-in, which then decides. Where the computer cannot sleep, the displays turn
off after a minute on the locked screen.

When every display is off and one lights up, the compositor drops key presses and their releases
before the accessibility key filters and the screen reader's monitor see them, until a frame has
been presented, and lets keys through at once when the wake fails (no display lit, a modeset
error, a lost GPU, a renderer restart, frame recovery). It keeps no timer of its own.

## Who may do what

A client is a **session client** (started on a socket pair with a role: `Shell`, `LockScreen`,
`ClipboardDaemon`, `Screenshot`, `Approval`), **sandboxed** (arrived through a `wp_security_context_v1` listener, named by its
app id) or a **program** (`/proc/<pid>/exe`, believed only if it sits under `/usr`, is root-owned and
not writable by others, is the same inode in the compositor's mount namespace, and is no
interpreter). Anything else cannot be granted. Sandboxed clients never see layer shell, output
management, output power, the idle notifier or the security context manager.

Reading keys (`zwp_input_method_v2`) and typing (`zwp_virtual_keyboard_v1`) need the person's consent. `/var/lib/bande/consent/<uid>` lists it, one `read-keys|type-keys
program|sandboxed <name>` a line; only `bande-consent` writes it, through polkit with the password
each time, so no program can grant itself. Without consent `get_input_method` answers `unavailable`
and `create_virtual_keyboard` the protocol's `unauthorized`. The first refusal records the identity
in `$XDG_STATE_HOME/bande/consent-asked` and sends a notification that opens Privacy & Security; there
the person turns it on, effective at the program's next start. Turning it off disconnects the program
at once (the compositor follows the directory with inotify).

A consented input method gets keys only while a text field is active and not one with the `password`
or `pin` purpose: otherwise the compositor drops its grab before delivering the key, and conforming
input methods grab again on the next `activate`. Toolkit password fields never enable text input.

While locked: keyboard grabs are dropped, virtual keyboards reach nothing, input methods cannot
commit text, and their candidate popups are not shown.

**The approval prompt** (`Approval`, [intents](intents.md#the-prompt)) is started on demand, one per
question, with the question's channel inherited and the asking program's verified path as
arguments; its program is held open from session start. `bande_approval_v1` is offered only to
verified programs and takes questions only from those an intents manifest names (read again when
the manifest folder changes), at most 32 waiting from each. They wait in order, taking turns between
programs; the one shown ends when its prompt exits or its owner destroys it or disconnects, and a
withdrawn question ends its prompt. Its layer surface is drawn above every other surface, the compositor's own included, on
the display that has the keyboard, and hidden while locked. It holds the keyboard over any other exclusive layer, and
while it is shown the compositor works as while locked: grabs are dropped and popup grabs refused,
virtual keyboards type nothing, input methods neither see keys nor write, EIS senders only watch,
and only the shortcuts allowed on the lock screen run; the overview, switcher, window menus, Force
Quit and the free-half panel close and do not open. No other client's cursor image or drag icon is
drawn over it. Only the person's own devices reach it; the tests press through the headless backend.
`org.freedesktop.a11y.KeyboardMonitor` answers only the screen reader the compositor started (its
process and the owner of `org.gnome.Orca.KeyboardMonitor`), so no other program sees or takes the
keys typed into the prompt or the lock screen.

This is a real boundary for sandboxed clients. For an unsandboxed program running as the same user
it only raises the bar: such a program can change the person's shell startup files and be inside the
next session.

## Wayland protocol matrix

Status is what `crates/platform/compositor` serves on `main`.

| Protocol | Purpose | Status |
| :--- | :--- | :--- |
| `wl_compositor` / `wl_subcompositor` | Core surfaces and hierarchy | implemented |
| `wl_shm` | Shared-memory buffers | implemented |
| `wl_seat` (`pointer`, `keyboard`, `touch`) | Input | implemented; a touchscreen or pen maps to its own display, turned with it: the one udev names in `WL_OUTPUT`, else the built-in panel (eDP, LVDS, DSI), else the main display; a finger on a client surface goes to it as `wl_touch` (a move or resize asked with that touch's serial becomes ours), and a finger on our title bars and frame zones, menus, overview, switcher or free-half panel, or while a popup holds the grab, works as the left button; a swipe up from the display's bottom edge opens the overview, except while locked or at the login window, where the overview never opens |
| `zwp_tablet_manager_v2` | Pen tablets and styluses | implemented: a client that bound it gets the pen on its surfaces (pressure, tilt, buttons); elsewhere, and for every other client, the pen moves the pointer, its tip is the left button and a barrel button the right; while the tip is down the pen stays with the surface or button it touched |
| `linux-dmabuf-v1` | Zero-copy GPU buffer import | implemented (see above) |
| `linux-drm-syncobj-v1` | Explicit sync | implemented where the device supports syncobj eventfds |
| `xdg_wm_base` | Application windows and popups | implemented; `wm_capabilities` lists maximize, fullscreen, minimize and the window menu; `set_fullscreen` moves the window to the output it names; a minimized or hidden window, a window on a workspace out of view once the workspaces settle, and every window while the session is locked, get the `suspended` state |
| `wlr-layer-shell-unstable-v1` | Taskbar, notifications, overlays | implemented |
| `wp_fractional_scale_v1` / `wp_viewporter` | HiDPI and fractional scaling | implemented |
| `wp_presentation` | Presentation timing, VSync | implemented |
| `wp_fifo_v1` | FIFO presentation without frame callbacks (Mesa WSI, SDL, Proton) | implemented: a barrier is lifted when the frame that latched it is presented, a hidden window's at the next presentation of its display; a commit waiting on a barrier asks only for a frame of its own display |
| `wp_commit_timing_v1` | Commits that wait for a presentation time | implemented: released at the start of the first frame shown at or after the time; a waiting commit wakes its display one refresh before the time (at most 5 s ahead, then it waits again) |
| `wp_content_type_v1` | Game, video or photo content | implemented; game and video in full screen turn on variable refresh |
| `wp_single_pixel_buffer_v1` | One-colour buffers (backgrounds, letterboxing) | implemented, drawn as a solid fill |
| `wp_alpha_modifier_v1` | Surface opacity set by the client | implemented |
| `xdg_system_bell_v1` | The terminal bell | implemented: it plays the alert sound through `bande-sound`, so the screen flashes when Settings ▸ Accessibility asks for that, and an unfocused window's app asks for attention in the taskbar |
| `wp_tearing_control_v1` | Tearing page flips for games | not served: needs async page flips in Smithay's `DrmCompositor` |
| `xdg_toplevel_icon_v1` | A window's own icon | not served: the taskbar shows the app's desktop entry icon, and `bande_shell_v1` has no way to pass a client icon |
| `wp_drm_lease_v1` | Lease a VR headset's connector | not served |
| `ext-session-lock-v1` | Screen locking | implemented, `bande-lock` only |
| `wl_data_device_manager` | Clipboard and drag and drop | implemented |
| `zwp_primary_selection_v1` | Middle-click paste | implemented |
| `ext-data-control-v1` | Clipboard daemon access | implemented, trusted connection only |
| `ext-idle-notify-v1` / `idle-inhibit-v1` | Idle transitions, video playback | implemented |
| `xdg_activation_v1` | Focus-stealing prevention | implemented |
| `ext-foreign-toplevel-list-v1` | Window list for the taskbar | implemented, shell clients only |
| `zwp_text_input_v3` / `input_method_v2` / `virtual_keyboard_v1` | Input methods (CJK) | implemented; reading and typing keys need consent (see below) |
| `wp_security_context_v1` | Names sandboxed clients; each is refused every privileged protocol below | implemented, not offered to sandboxed clients |
| `zxdg_exporter_v2` / `zxdg_importer_v2` | Attach another process's dialog to its app window (portal dialogs) | implemented |
| `zxdg_decoration_manager_v1` | Decoration negotiation (server-side unless the client asks for client-side) | implemented |
| `org_kde_kwin_appmenu_manager` | Where a third-party window's dbusmenu lives, for the menu button in our title bar | implemented |
| `gtk_shell1` / `gtk_surface1` | Version 1 with only the `global_menu_bar` capability: a GTK 3 or GTK 4 `GtkApplicationWindow` stops drawing its menu bar and gives its `org.gtk.Menus` menu bar, `org.gtk.Actions` paths and unique bus name with `set_dbus_properties`, which becomes the window's menu address; windows without a menu bar send none and are unchanged. Version 1 keeps GTK's own edge constraints and title-bar gestures | implemented |
| `org_kde_kwin_server_decoration_manager` | Decoration negotiation for GTK 3 and GTK 4 (default server-side, client-side for header-bar windows) | implemented |
| `zxdg_output_manager_v1` | Each display's logical position and size, and its name, for clients that place or scale by output | implemented (v3) |
| `wlr-output-management-v1` | Display arrangement and hotplug configuration | implemented (v4; enabled heads only, no custom modes) |
| `ext-image-capture-source-v1` / `ext-image-copy-capture-v1` | Screen capture for screenshots and the portal | implemented, shell clients only: output and toplevel sources (a window alone, title bar and rounded corners kept, shadow left out, transparent around it, from any workspace and while minimized), shm buffers and LINEAR ARGB8888 dmabufs (copied by the GPU, offered when the renderer knows its render node); a session's first frame is rendered at once and later frames wait for the screen to change; a resized window announces its new size before failing the frame; window frames are withheld while the session is locked; cursor sessions are not implemented |
| `bande_capture_v1` (own, `bande-capture-v1.xml`) | Window frames on the current workspace for the screenshot tool's window mode, `show_options` on Print, `show_recording_options` for Quick Settings, `connect_input` (version 3) for Screen Sharing: the compositor serves EIS (libei, through `reis`) on the socket, one sender seat with an absolute pointer (a region per display), buttons, scrolling and `ei_text` keysyms, which it types with the key of the active layout that makes them; a viewer's held keys and buttons are released when it leaves | implemented, shell clients only |
| `wp_cursor_shape_v1` | Cursor shapes, drawn from Bande's own set | implemented |
| `zwp_pointer_constraints_v1` / `relative_pointer` | Pointer lock for games | implemented |
| `zwp_pointer_gestures_v1` | Trackpad gestures | implemented, v3: swipes, pinches and holds the compositor does not claim go to the client under the pointer |
| `zwp_keyboard_shortcuts_inhibit_v1` | Keyboard passthrough for VMs and remote desktop | implemented |
| `wp_color_management_v1` | HDR video and games | parametric sRGB and PQ/BT.2020 descriptions, perceptual intent; offered only while a display has HDR on |
| `zwlr_output_power_management_v1` | Display power for idle and lock | implemented |
| `bande_approval_v1` (own, `bande-approval-v1.xml`) | Owners of intents ask the person to allow one plan through the approval prompt | implemented, verified programs that a manifest names |
| `bande_shell_v1` (own) | Launcher, screenshots, active app, volume keys, Quick Settings, taskbar icon rectangles, apps that stopped responding; for the taskbar: hide, quit and force quit an app, attention requests, rounded blur for shell surfaces, `show_app_menu` to open an app's menus below a window's menu button, `active_menus` (version 4) with the focused window's menu address, `open_terminal` (version 5) for `Ctrl+Alt+T`, `dismiss_on_press_outside` and `move_layer` (version 7, places remembered per display in `$XDG_STATE_HOME/bande/layer-places`) for the launcher; `show_launcher` and `toggle_panel` naming the pressed bar, so the launcher and panels open on that display (version 10); workspaces, the workspace of each window and `show_windows` for the overview and an app's windows | implemented, shell clients only |
| `bande_app_v1` (own, in `bande-shell-v1.xml`) | App-level requests: `quit_requested` on the bar's or the taskbar's Quit instead of closing every window; `place_window` and `move_to_workspace` for the window menu; `offer_placements` (version 8) for the Tile menu on a toolkit window's maximize control; `keep_running` (version 2) so an app outlives its last window; `end_session` (version 3) opens the Bande menu's Log Out / Restart confirmation for Software Update; `set_menu_button`, `show_menus` and `menus_open` (version 4) for a window's menu button; `kept_on_top` (version 11) when the compositor's window menu changes Keep on Top | implemented, every client |
| `ext-background-effect-v1` | The backdrop of window frames, the Taskbar and menus: the [style](../design/datum.md#styles) decides what fills it (`material.rs` for the wallpaper copy) | implemented: dual-filter Kawase blur (3 passes) clipped to the window's rounded shape, below the window's own shadow, redrawn when anything beneath it changes; a blur whose whole shape lies under opaque content is left out; opaque regions above any other blur give up a border as wide as the blur's reach (except along the display's edges), so the damage tracker draws what a visible blurred pixel samples; each blur keeps one chain of levels per display (and one for its captures), freed after two seconds without being composed, and while what lies beneath and covers it is unchanged (a hash) the kept result is composited again; a blur without such a result gets a new commit, so all of it is redrawn and it never samples pixels of a finished frame; a flat scrim on a CPU renderer |
