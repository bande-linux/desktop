# Datum: a design language for Bande

The running desktop is the reference render. [`datum/src/colors.py`](datum/src/colors.py) keeps the OKLCH and contrast maths behind the
tables below.

> **Datum**: a fixed reference point that everything else is measured from.
> **Quiet surfaces. One signal. Exact edges.**

Bande should feel like a well-made instrument, like a good radio or synthesizer. Surfaces are solid, warm and calm. Exactly one colour, the *signal*, marks what is selected, focused or live. Edges, radii and spacing follow a few strict rules that anyone can check with a ruler. Motion is smooth. The look is our own.

---

## 1. Principles

1. **Material is a choice, legibility is not.** Depth comes from *tone* (frame vs sheet), a lit edge and one shadow. Content always sits on an opaque sheet. What the frame and the bar are made of is the user's **style** (§4), independent of light and dark, and every style keeps the same text contrast.
2. **One signal.** Exactly one chromatic colour carries meaning at a time: the accent marks *selected, focused, active, live*. Everything else is warm greys. Semantic red, amber and green appear only for status. App icons are the only place several hues meet.
3. **Frame and sheet.** Every window is a *frame* (the chassis: title bar, toolbar, sidebar) holding an inset *sheet* (the content), whose radius is concentric with the window. You always see where the controls end and your work begins.
4. **Exact edges.** Radii come from one concentric rule, spacing from a 4 pt scale, and every hairline lands on a device pixel. Nothing is "about 7".
5. **Visible controls.** Glyphs on window controls are always visible. Control boundaries meet 3:1 in Increase Contrast and are never below 1.9:1 by default. A field always looks like a field.
6. **Labelled like an instrument.** Section labels are small tracked caps, numbers are tabular, and the clock and sizes line up. A square motif (the mark, the running indicator, the cursor in icons) is our dot-matrix: used sparingly.
7. **Precise motion.** The existing springs, critically damped, with movement along straight axes from a visible source. Bounce only when a gesture has momentum; shapes never distort in motion.

---

## 2. Geometry

### Radii: five values and one rule
| Token | pt | Used for |
|---|---|---|
| `radius.xs` | 4 | checkbox, tags, minimum for any concentric child |
| `radius.s` | 6 | buttons, fields, pop-ups, steppers, list and menu selection, tooltips |
| `radius.m` | 8 | the content sheet inside a window, segmented track, search field, sidebar groups |
| `radius.l` | 10 | menus, popovers, the hover label |
| `radius.xl` | 16 | windows, alerts, notifications, launcher, bar panels (Quick Settings, calendar) |
| `radius.full` | h/2 | **only** switch, slider track, badge, progress segments (1) |

**Concentric rule:** `inner = max(outer − inset, 4)`. Examples: window 16 − sheet inset 6 = sheet 10; menu 10 − item inset 4 = item 6; segmented track 8 − 2 = pill 6. A child that stands alone (a button in an alert, 16 from the edge) falls back to its fixed token (6). Corners are plain circular arcs: they read crisper and more technical and are cheap to draw.

The compositor's window corners are 16, on maximized and tiled windows too: a window is always rounded, with its shadow and lit edge, whichever style and however the Taskbar sits. Only true full screen, which has no window edges, is square.

### Hairlines
- One hairline width: 1 device pixel at integer scales, snapped to the pixel grid at fractional scales (`width = 1/scale` logical, rounded to whole device pixels ≥ 1).
- Allowed in three places only: table header underline and status-bar top, menu separators, and field outlines (`edge`, 1 pt).
- **Edges are lit, not outlined.** A window has no drawn border. It has a one device pixel black line just outside it (55 % dark, 10 % light), which separates it from whatever lies behind, and a **highlight** just inside it, 0.5 pt wide, white fading downward over 260 pt (16 → 5 % dark, 90 → 50 % light). Menus, panels, cards and the Taskbar carry the same highlight. With Increase Contrast the highlight becomes a 1 pt `edge` line.
- Never between sidebar rows or settings rows. Use spacing and tone. Never under the title bar: the frame/sheet step replaces it.

### Spacing, density, grid
- Scale (pt): **2, 4, 8, 12, 16, 24, 32, 48** (`Spacing`, up to `XXXL`).
- Control heights: **28 regular** (buttons, fields, pop-ups, segmented), 22 small, 36 large (alert and sheet buttons on touch-friendly scale).
- Row heights: list and table 32 (selection 30 inset 1); sidebar 28 with 2 gaps (pitch 30); menu item 28; settings row 44.
- Title bar / unified toolbar ("header"): **48**. It holds the window controls, navigation, title and toolbar items in one row. Header-less utility windows use 36.
- Sheet inset from the frame: 6 on the right and bottom, 0 at the top (it meets the header), sidebar width + 0 on the left.
- Layout grid: 4 pt base and 8 pt rhythm. Text is flush left everywhere, including the window title, which sits after the navigation instead of being centred.

---

## 3. Colour

Defined in **OKLCH** and generated from a few inputs: a neutral hue per scheme (warm grey h = 80° in light, dusk slate h = 262° in dark), accent, and contrast. The values below are the generated defaults (sRGB hex).

### Neutrals
| Role | Light | Dark | Use |
|---|---|---|---|
| `chassis` | `#F1F0ED` (L .955) | `#282A2E` (L .285) | window frame, sidebar, title bar, Taskbar |
| `sheet` | `#FEFDFD` (L .995) | `#1E2124` (L .245) | content inside windows, Settings content, document background |
| `overlay` | `#FFFFFF` | `#33353A` (L .33) | menus, popovers, notifications, alert body |
| `well` | `#E2DFDB` (L .905) | `#3D4044` (L .37) | control fill (buttons, segmented track, window-control well, search), unfocused selection, sidebar selection |
| `hairline` | `#D4D0CB` | `#45484C` (L .40) | separators, sidebar selection with keyboard focus |
| `edge` | `#BAB7B2` | `#575B62` (L .47) | control outlines; raised chip in dark segmented |
| `ink` | `#201E1A` | `#E4E6EA` (L .925) | primary text and glyphs |
| `ink2` | `#5B5752` | `#B9BEC6` | secondary text, inactive glyphs |
| `ink3` | `#83807A` | `#8D9198` | labels, placeholders, disabled, timestamps |
| `deep` | `#201E1A` | `#161A21` (L .215) | dark text on light fills (Amber, Graphite, warning), the terminal's Midnight background |

Light keeps the warm hue (paper and stone). Dark is a lifted "dusk slate": hue 262, next to the Ultramarine accent, with chroma .008 so the tint is felt without reading as blue. In dark, content is recessed and what is raised is lighter: sheet < chassis < overlay < well < hairline < edge.

### Measured contrast (WCAG 2 ratio)
| Pair | Light | Dark |
|---|---|---|
| ink on sheet | 16.4 | 12.9 |
| ink on overlay | 16.6 | 9.8 |
| ink on chassis | 14.6 | 11.5 |
| ink2 on sheet | 7.1 | 8.7 |
| ink3 on sheet | 3.9 | 5.1 |
| ink2 on chassis | 6.3 | 7.7 |
| ink3 on chassis | 3.5 | 4.5 |
| accent fill vs sheet | 5.4 | 3.5 |
| accent fill vs chassis | | 3.1 |
| accent text tone vs overlay | | 4.47 |
| on-accent text on accent | 5.6 (white) | 4.7 (white) |

Targets: body text Lc ≥ 90 in light; in dark Lc 75–90, because APCA gives Lc 90 as the advisory maximum in dark mode, where halation, not lack of contrast, is the problem (a test fails if ink is brightened back to near white); secondary Lc ≥ 60 at 12–13 pt medium (met); `ink3` only for labels ≥ 10.5 pt semibold, placeholders and disabled (Lc ≥ 30 floor; dark `ink3` at Lc 39 is placeholder-only, and labels on dark use `ink2` when ≤ 11 pt in Increase Contrast). Non-text control boundaries: ≥ 1.9:1 default, ≥ 3:1 with Increase Contrast (`edge` darkens to L .62 light / lightens to L .58 dark). Add a test that computes these from the tokens and fails CI below target.

**Dimmed items:** an item that is normally hidden, shown on request (a dotfile in Files and the file chooser), steps down one ink: its name in `ink2`, its details in `ink3` (`ink2` on an unfocused selection, so they stay readable on `well`), and its icon or thumbnail at `Palette::DIMMED_ALPHA` (50 %). On an accent selection the text is `on_accent` as usual and the icon stays dimmed. A minimized window shown among an app's windows in the overview is dimmed the same way: drawn at `Palette::DIMMED_ALPHA`, after the others, and named "(minimized)".

### The signal: accent strategy
- **Default accent: Ultramarine.** Light `#4859DD` (oklch .53 .20 272), dark `#7E96FB` (oklch .70 .15 272). It is a blue-violet that sits with the existing blue-violet wallpapers. It is chosen because selection must read as neutral "this one", and a warm signal would read as a warning.
- **Dark selections are mid-tone fills with white text.** Each accent has a dark *fill* tone, solved to luminance ≈ 0.175 so white text reaches ≥ 4.5:1 and the fill stays ≥ 3:1 on chassis and sheet; the brighter tone is the dark *text* tone (links, focus rings, carets, chart lines, ANSI colours). This halves the brightest area on a dark screen. Amber and Graphite keep a light fill with `deep` text, since white cannot reach 4.5:1 on them.
- **User accents** (8), all generated at matched lightness so each passes the same contrast tests:

| Name | Light | Dark text tone | Dark fill |
|---|---|---|---|
| Ultramarine (default) | `#4859DD` | `#7E96FB` | `#576CD4` |
| Teal | `#008384` | `#3FC0C0` | `#008282` |
| Moss | `#48823B` | `#80C271` | `#48823B` |
| Amber | `#BE7100` | `#F7AB5D` | `#E7963D` |
| Ember | `#D24100` | `#F77C56` | `#C94A1F` |
| Rose | `#C83065` | `#F47C9B` | `#C7436D` |
| Plum | `#9043A1` | `#C889D7` | `#9F58B0` |
| Graphite (monochrome) | `#302D28` | `#DADEE5` | `#CDD1D8` |

  `on_accent` is computed (white or `deep`, whichever has the higher contrast, ≥ 4.5:1). For Amber, light mode this yields ink text. An optional "accent from wallpaper" maps the wallpaper's dominant hue onto the nearest preset, so the theme never ends up with an untested colour.
- **Derived accent roles:** `accent` (fills; the dark fill tone in dark), `accent_text` (the text tone, for links, quiet buttons, carets, rings and chart lines), `on_accent`, `accent_soft` (the text tone mixed 84 % / 78 % toward sheet, for drag-over and find highlights), `focus` (= `accent_text`).
- **Semantic** (fixed, not affected by accent): danger `#D42F34` / `#F66D67` (dark text tone `danger_text`, dark fill `#CF4040` for buttons and badges); warning `#D98B09` / `#F7AC4D`; success `#2D8949` / `#62C37A`. Badges use danger. **Ember** is the only brand hue outside the accent: it is the "signal square" inside app icons and nowhere in the UI chrome.

---

## 4. Materials and depth

| Level | Surface | Shadow (light) | Shadow (dark) |
|---|---|---|---|
| 0 Desktop | wallpaper | none | none |
| 1 Frame | `chassis`, lit edge | key 0/.5/1 α .10 + ambient 0/6/12 α .14 (active); ambient halves when inactive | key 0/1/1.5 α .30 + ambient 0/8/14 α .42 |
| 1 Sheet | `sheet`, inset in the frame | none (tonal step only) | none (tonal step only, recessed) |
| 2 Overlay | `overlay` (menus, popovers, notifications), lighter than the window in dark, lit edge | 0/.5/.75 α .10 + 0/3/7 α .14 | 0/1/1 α .30 + 0/4/8 α .36 |
| 3 Modal | alert/sheet card above a **scrim**: parent dims with black at 18 % (light) / 40 % (dark) | as frame | as frame |

### Styles

Settings ▸ Appearance ▸ Style, `style` in `config.kdl`. The tokens live in `crates/toolkit/design/src/look.rs`, the single source for every window and the shell, and a change applies live.

| Style | Frame and bar | Menus, panels | Added power |
|---|---|---|---|
| **Refined Solid** (default) | opaque `chassis` | opaque `overlay` | none, the most efficient |
| **Wallpaper-Lit** | `chassis` at 74 % over a blurred copy of the wallpaper, sampled at the surface's position; other windows never show through | opaque `overlay` | one small texture, made once per wallpaper |
| **Glass** | `chassis` at 68 % over live blur, three passes, saturated 1.35× | menus at 72 % `overlay`, Quick Settings and the notification list at 72 % `chassis`, over live blur; notification banners and the launcher card stay opaque | the blur is redone when what lies under it changes, never at idle |

- **The material is only ever behind the frame.** The sheet is opaque and declared so, which also spares the compositor drawing under it.
- **Readable over anything.** The backdrop's luminance is limited before the frame goes on it, to at most .16 in dark and at least .60 in light. That bound gives `ink` ≥ 7:1, `ink2` ≥ 4.5:1 and `ink3` ≥ 3:1 over any picture; a test in the design crate enumerates it.
- **Glass** draws the blur only where a frame shows: the sheet is declared opaque and so culled, which means content changing inside a window does not redo the blur behind that window's own frame. A window changing under another window's blur, or within 24 pt of it, does redo that blur for the whole of the other window.
- **Wallpaper-Lit** keeps a 480 pixel wide picture per display, blurred and saturated 1.35× once on a worker thread, and makes it again only when the wallpaper, the scheme or the display changes. Nothing redraws at idle.
- **Reduce Transparency and Increase Contrast** make every style solid.
- **Third-party windows.** GTK and Qt apps draw their own frames, and server-side title bars use opaque `chassis`, so those stay solid in every style.

**Blur** in the other styles exists only behind the overview and modal alerts (a 24 pt backdrop blur at 60 % mix, so the eye is pulled forward). "Tinted chassis" is a separate opt-in that mixes 6 % of the wallpaper's average colour into `chassis`.

**Inactive windows:** the header glyphs go to `ink3`, the window-control well loses its fill and becomes an outline, the selection turns from accent to `well`, the ambient shadow halves, and the sheet stays the same, so content stays readable.

---

## 5. Typography

**UI text: Inter** (already installed, `fonts-inter`, SIL OFL), with Inter 4's own features:
`cv05` (lowercase l with tail: disambiguates Il1 in file names), `cv08` (capital I with serifs), `ss07` and `ss08` (square punctuation and quotes: the square motif at the size of a full stop), and `tnum` wherever numbers are in columns (tables, clock, sizes, sliders).

**Display and voice: Manrope** (`fonts-manrope`, Debian main, SIL OFL; weights 200–800). It is a modern geometric grotesk with open apertures and a slightly wide stance. It is used from 15 pt up: window titles, page titles, alert headings and the lock screen. It is what makes a screenshot recognisable as Bande.

**Mono: JetBrains Mono** (`fonts-jetbrains-mono`, OFL; with `zero` slashed) replaces DejaVu Sans Mono in the terminal and code.

Considered and not chosen: Geist and Figtree (not packaged in Debian); IBM Plex (corporate in tone); Atkinson Hyperlegible (only Regular and Bold in Debian).

| Style | Face | Size / line | Weight | Notes |
|---|---|---|---|---|
| Display | Manrope | 28 / 34 | 700 | Settings hero, lock |
| Title | Manrope | 22 / 28 | 700 | page headings |
| Heading | Manrope | 17 / 22 | 700 | alerts, sheets, group titles |
| Window title | Manrope | 15 / 20 | 700 | flush-left in header |
| Body | Inter | 13 / 18 | 400 | default |
| Body strong | Inter | 13 / 18 | 600 | names, emphasis |
| Callout | Inter | 12 / 16 | 400 | status, secondary lines |
| Label | Inter | 10.5 / 14 | 600, CAPS, +0.07 em | section headers, column headers, notification app name |
| Mono | JetBrains Mono | 13 / 18 | 400 | terminal, code |
| Clock (bar) | Inter | 15 / 18 | 600 tnum | stacked HH / MM in the collapsed bar |

The lock-screen clock is Manrope 300 at 96 pt with `tnum`.

---

## 6. Window chrome

**Header (48 pt, `chassis`)**: from the left, 12 pt in: back/forward (when relevant), the **title flush left** in Manrope 15/700, toolbar items, search (`well`, radius 8), a 16 gap, then the menu button and the window controls on the right. With the window buttons on the left (Settings ▸ Appearance ▸ Window buttons) the controls lead, mirrored, and everything else starts 16 pt after them and ends 12 pt from the right edge. No separator line: the sheet's top edge is the division.

**Window controls (right, ours)**: one **well**, a 66×24 pill with radius 12 (`well` fill) 12 pt from the right edge, holding three neutral glyphs on a 21 pt pitch, from the left minimize, maximize, close, so close is at the far right as in GTK, Qt and Firefox. The menu button (⋮), a 24×24 well, sits 6 pt left of it. On the left the layout mirrors: close at the far left, then maximize, minimize and the menu button.
- **Minimize**: an 8 pt bar.
- **Maximize**: two opposing corner brackets (expand). It changes to inward brackets while maximized or full screen, so the glyph tells the state.
- **Close**: an × with 7 pt arms and a 1.5 stroke, round caps.
- **Rest**: glyphs `ink2`, **always visible** (honest, and discoverable on first use).
- **Hover over the well**: all glyphs go to `ink`. The hovered *close* gets a 16 pt danger disc with a white ×. Maximize and minimize get no colour (one signal: only the destructive action turns red).
- **Press**: a disc of `ink` at 12 % behind the glyph, plus the `quick` spring.
- **Inactive window**: the well becomes a 1 pt `hairline` outline and the glyphs go to `ink3`.
- **Alt held**: maximize shows a "+" (full screen) instead of brackets, following DESIGN §1's progressive disclosure.
- The hit target is the full 24×21 cell; close's cell reaches the window's right edge, so the top-right screen corner closes a maximized window when windows have no gap (Fitts).

**Sidebar**: on `chassis` (part of the frame). It uses tracked labels ("PLACES"), 16 pt line symbols in `ink2`, a 28 pt row and a tone-only selection with radius 6: `well` in the active window, `hairline` while the sidebar has the keyboard, and `well` halfway to `chassis` in an inactive window. The selected symbol turns `ink`; sidebar rows get no accent and no focus ring. Content selection (on the sheet) is accent-filled, so "where I am" (grey) and "what I picked" (signal) are never confused.

**Sheet**: content on `sheet`, radius 8, inset 6.

**Focus**: a 2 pt `focus` ring at a 1 pt gap, with radius = control radius + 3 (concentric outward). Text fields swap their outline to accent 1.5 pt and add the ring at 35 % opacity. It shows only while the keyboard is in use, as CSS `:focus-visible`: a key press without Ctrl, Alt or Super shows it, a pointer press hides it, and focus itself stays put, so Tab continues from the control last clicked. A field shows its accent outline whenever it has the caret.

**Clickable rows**: a row that acts on click (a Settings row with ›, a disclosure header) gets an `ink` wash on hover, 5 %, and 10 % while pressed, in the row's own shape; no border.

**Server-side decorations** for third-party apps draw the same header, at 40 pt instead of 48 because there is no toolbar, from the same `title_bar.rs`.

---

## 7. Controls

| Control | Spec |
|---|---|
| Primary button | accent fill, `on_accent` 13/600, radius 6, 28 high, no gradient, no outline; press mixes 15 % black |
| Secondary button | `well` fill, `ink` 13/500; hover mixes 8 % ink |
| Quiet button | text in `accent` 600, fill appears on hover only |
| Destructive | danger fill, white (light) or `chassis` (dark) text; only for the actual destructive verb |
| Text field | `overlay` (light) / `well` (dark) fill, 1 pt `edge` outline, radius 6; focus = accent outline + ring; caret 1.5 pt accent |
| Search field | `well` fill, no outline, radius 8, magnifier in `ink3` |
| Switch | 36×20 pill; on = accent, off = `edge`; white 15 pt knob with the small shadow |
| Checkbox | 16 pt, radius 4; off = 1.5 pt `ink3` outline; on = accent with a **square-capped** check |
| Radio | 16 pt circle; on = accent with a **5 pt square** centre (the square motif), not a dot |
| Segmented | `well` track radius 8, raised chip radius 6 (`overlay` in light, `edge` in dark) with the small shadow; selected label 600 `ink` |
| Pop-up | `well` fill, single down-chevron (not the ⌃⌄ pair) |
| Stepper | one 96 pt `well` capsule: − value + (value in tnum) |
| Slider | 4 pt track (`well`), accent fill, and a **fader knob**: a 7×20 rounded bar, white with an edge. It reads as an instrument fader, not a ball. Optional tick marks 1.5×4 `ink3` |
| Progress | **segmented**: 24 cells of 2 gap, radius 1, accent on `well`. Indeterminate = a 4-cell block gliding (the `standard` spring) |
| Menus | `overlay`, radius 10, 4 inset, 28 rows, highlight = accent radius 6; as wide as their fixed entries, 140 to 320 pt (scaled with the text size; wider only to keep 100 pt of label beside a long shortcut column), never wider for what an app names: a longer label ends in an ellipsis and shows whole in a tooltip after the tooltip delay, and the screen reader reads it whole; shortcut column right-aligned in `ink3`, written as words in the order Shift, Ctrl, Alt, Super ("Shift+Ctrl+N", "Alt+Super+8"; no modifier symbols); submenus open on the `quick` spring; a menu never leaves the screen: it flips, then slides, then shortens to scroll between 20 pt bands with a single `ink2` chevron (behaviour: `docs/architecture/behaviour.md`, Popup placement) |
| Alerts | card radius 16: the body on `overlay` with a 36 pt app disc, a Manrope 17 heading and body in `ink2`; a **footer tray** on `chassis` holding the buttons (default right, cancel left of it, an alternative such as "Don't Quit" as a quiet button on the far left). App-modal alerts are centred over the window with a scrim; document-modal alerts drop from under the header |
| Empty state | `EmptyState` in `bande-widgets`, and `EmptyText` for views that paint their own content: a Title Case title naming what is missing ("No Contacts") in Heading, one sentence in `ink2` saying how to get it, ending in a full stop, both centred and at most 360 pt wide; the buttons that do it start at the middle of the view, the text ends 16 pt above them, and without buttons the text is centred |
| Tooltip | `ink` fill with `chassis` text (inverted), radius 6, 12/500; no arrow |
| Notifications | `overlay`, radius 16, app disc 18 + LABEL-style app name + time, title 13.5/600, body 13 `ink2`; actions appear as quiet buttons on hover |
| Badges | danger capsule, 11/700 white, min 18 pt |

---

## 8. Iconography

**App icons** are rounded squares, as in the bar mockup the owner picked: on a 48 grid a 44 pt
body with circular-arc corners of radius 10, a rich but clean colour field (a
subtle vertical gradient is allowed) and a detailed, well-crafted symbol with depth through tone,
not gloss. Third-party icons are shown unmodified.

**File icons: "Sheet + label."** A 30×40 white sheet, radius 3, with a hairline edge and **no dog-ear**, a content hint on top (text lines, picture, zipper) and a **coloured label band** at the bottom with the extension in JetBrains Mono 700 (PDF red, PNG moss, TXT warm grey, ZIP amber, audio plum, video rose, code teal, unknown `ink3`). Thumbnails replace the hint area for images and PDFs, and the label band stays.

**Folders**: a stone body (`#D9D3CA`) with an **accent tab**, so folders follow the user's accent while the folder itself stays neutral. Special folders have an engraved `ink2` symbol on the body (download arrow, picture, music, home).

**Symbols** (sidebar, menus, bar status, tray, Trash, view modes): a 16/18 pt grid, drawn with the detail and weight of the bar glyphs and filled where it helps legibility, recoloured with the text colour; accent only when selected. They are an SVG set in `data/icons/Bande/symbolic`.

**The theme** (`data/icons/Bande`) is generated by `python3 data/icons/src/generate.py`, which draws the label bands from the JetBrains Mono Bold outlines in `data/icons/src/glyphs.json` (written from `fonts-jetbrains-mono` by `data/icons/src/mono.py`, so a new font upload changes nothing until it is run) and also writes our apps' hicolor icons. Every icon in those directories comes from the generator, never edited by hand: CI's lint runs `generate.py --check`. The paper in the icons is the palette's light `sheet` colour, so a palette change means regenerating them. Symbolic icons are 16 pt, 1.6 strokes converted to single-colour fills (`#201E1A`, with `opacity` for unlit parts and `class="warning"`/`"error"` for low battery), so GTK, Qt and our toolkit can recolour them with the text colour. The accent tab of folders comes from hidden sibling themes `Bande-<Accent>` (`Inherits=Bande`) that hold only the recoloured folders: the session selects the icon theme `Bande-Teal` and so on for a non-default accent.

---

## 9. Motion signature

The presets are `bande-spring`'s (`QUICK`, `STANDARD`, `GENTLE`, `FADE`, `INTERACTIVE`, `MOMENTUM`, `BOUNCY`, `SHAKE`). Datum adds **how** things move, Material 3-style: *spatial* springs for position and size, *effects* springs (`fade`) for colour and opacity, never mixed.

- **Axis-true:** objects travel in straight lines from their source. Minimize slides and scales into its exact bar slot along one straight path (`gentle`), keeping its shape. Restore reverses it.
- **Open / close:** the window scales 0.96 → 1 and fades in from the bar icon's side (`standard`); close is 1 → 0.98 + fade (`fade`), so the window is gone within 170 ms of the app letting it go.
- **The selection block glides:** in lists, menus, segmented controls and the sidebar, the highlight *moves* to the new row (`quick`) rather than blinking. This is the most visible "Datum" motion.
- **The signal square blinks only once:** running and launch feedback pulses the square indicator (opacity 1 → .35 → 1 on `fade`) until the first window maps; icons never move.
- **The fader knob** follows 1:1 and settles on detents with `interactive`.
- **Bounce** (`momentum`, 0.6 % overshoot) only after a flick. `bouncy` is reserved for the attention pulse of a bar icon.
- Reduce Motion: every spatial spring becomes `fade`, per the existing rule.

## 10. Sound and haptics (brief)

A dry, short, *wooden-percussive* palette: soft-attack mallet and click tones under 150 ms, all pitched within D major pentatonic so overlapping sounds never clash, mastered to about −20 LUFS. Alert is two notes (A4→D5); trash is a soft paper rustle plus a low tick; screenshot is a mechanical shutter click; volume tick is a single 5 ms woodblock; plug-in rises a fifth, unplug falls a fifth. There are no chimes and no glassy pads, the sonic equivalent of solid material. Haptics on trackpads that support them: one light tick on slider detents and on snapping a window to a tile.

## 11. The shell: the Taskbar

The Taskbar is an edge-anchored bar, 64 pt at the default icon size, plus its margins when floating, on the left holding: the mark, the app menu block, apps, Trash, workspaces, a status cluster and the clock. Datum fits it directly:
- Bar surface = the same tone, material (§4), radius (`radius.xl`), lit edge and shadow as a window frame, so bar and windows read as one family. In every style it floats by default: 7 pt from the screen on all sides, and 7 pt from maximized and tiled windows, which is 2 × 7 pt added to the space it reserves; those windows keep the same gap from the screen and each other. The 7 pt on the screen side counts as part of it for the pointer, so a throw to the screen edge still lands on it. Settings ▸ Taskbar turns floating off (`bar { floating #false }`): it then attaches to its screen edge, keeps 8 pt from the ends and rounds its inner corners, and reserves only its own thickness. "Tinted chassis" applies here too.
- **Active app = a `focus` frame** around its icon: 4 pt outside it, a 1.5 pt `focus` line over a `focus` plate at 14 % (22 % hovered, 30 % pressed), radius concentric with the icon. It is the one `focus` shape on the bar and glides to the next active app on `quick` (a cross-fade under Reduce Motion). **Other running apps = a 3×3 `ink2` square** on the screen-edge side (the square motif).
- The app-menu block and the status cluster are `well` groups with radius 8 (concentric with 16 panels).
- The clock is Inter 15/600 tnum stacked "14 / 32".
- The mark is a "B" knocked out of a rounded square in `ink`, stroked at the weight of the bar glyphs.
- Bar pop-overs (Quick Settings, calendar, notifications) are `overlay` panels with radius 16 that slide out from the bar along its normal axis (`standard`).
- Horizontal placement uses the same rules with the square on the bottom edge.
