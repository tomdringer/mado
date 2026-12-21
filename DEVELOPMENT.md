# Developing Mado

## The text-interaction contract (applies to every surface)

**Every pane, pixel plugin and sidebar plugin must let the user work with its text the way they would in any text editor.** This is a core part of Mado's UX. It is not optional polish: build it in from the first version of any new surface, and keep it working whenever a surface changes.

"Surface" means anything that shows text: terminal panes, the browser panel, the markdown preview, and every pixel or ANSI plugin (clipboard, file manager, news, timer, pomodoro, clock, world time, stats, AI, …).

### Required behaviour

| Capability | Requirement |
|---|---|
| Display | Text is rendered legibly in the theme font and colours. |
| Mouse select | Click and drag selects. Double-click selects a word. Triple-click selects a line. |
| Keyboard select | Shift+arrows extend the selection. Shift+Home/End and Mod+Shift+Left/Right select to the line start or end. Mod+A selects all. |
| Copy | Mod+C copies the selection to the system clipboard. |
| Cut | Mod+X copies and then deletes. **Editable text only.** |
| Paste | Mod+V inserts at the cursor. **Only where input is allowed.** |
| Line navigation | Home / Mod+Left go to the line start. End / Mod+Right go to the line end. |
| Word navigation | Alt+Left/Right move by word. Alt+Shift+Left/Right select by word. |
| Select line | Mod+L selects the current line, and so does triple-click. |
| Clear | Esc, or any unmodified key, clears the selection. A pending modifier chord must **not** clear it, because the user may be about to press Mod+C. |

`Mod` is **Cmd on macOS** and **Ctrl on Linux**.

### Exceptions

Some cells don't apply, for example paste into read-only output, cut in the markdown preview, or a surface with no text at all. These are decided case by case. Never drop a behaviour silently: write the exception down in the table below and agree it first.

| Surface | Exception | Reason | Agreed |
|---|---|---|---|
| Terminal (Linux) | Text chords are **Ctrl+Shift**+A/C/V/X/L. Bare Ctrl+A/E/L/X belong to the shell, and bare Ctrl+C copies only when something is selected (otherwise it sends ^C) | Shell line-editing owns the bare Ctrl chords, as in every Linux terminal | Yes (2026-12-02) |
| Terminal | Cut (Mod+X) does nothing and is swallowed | Terminal output is read-only | Yes (2026-12-02) |
| Terminal | Select all covers the visible screen, not the scrollback | Selection coordinates are viewport-relative | Yes (2026-12-02) |
| Markdown preview | No selection, copy or keyboard shortcuts in the preview itself | It's a read-only view of a file that can already be selected and copied in the editor pane | Yes (2026-12-05) |
| Pixel plugins | Text selection is only needed where the plugin shows text worth copying (currently the news plugin, MBR-170) | Most plugins show glanceable widgets, not text | Yes (2026-12-05) |
| Terminal (alt screen) | Shift+arrows, Shift+Home/End and Ctrl+Shift+Left/Right go to the app (nvim, helix) | Those apps manage their own selection | Yes (2026-12-02) |

### How each kind of surface meets the contract

- **Terminal panes:** Mado owns the selection (`src/keys.rs` → `classify_key`, `Selection` in `src/main.rs`). New shortcuts go into `classify_key` with unit tests.
- **Browser / webview:** the native webview handles editing itself. Make sure Mado forwards these chords to it and doesn't swallow them.
- **Pixel plugins:** these draw raw RGBA, so the host cannot see their text. Each plugin owns its selection model and handles the key and mouse events above. To copy, it either writes the clipboard itself or sends a `MACT` copy action to the host. Paste arrives as a `{"type":"paste"}` event.
- **ANSI plugins:** rendered through the terminal emulator, so they get the terminal behaviour for free. Check that it really works.

### Checklist before merging any change to a surface

- [ ] Every row of the table works, or its exception is recorded above
- [ ] Tested on Linux (Ctrl). macOS (Cmd) builds can't be signed or tested right now because there's no Apple Developer subscription, so keep the macOS key paths simple and behind `cfg(target_os = "macos")`
- [ ] Key handling is covered by unit tests where the code is pure (`keys.rs`, plugin event parsing)

## UI screenshots

Look at a UI change before you merge it:

- `cargo run --example ui_shot -- --theme amber --split grid` renders the real `MainWindow` offscreen to a PNG in `target/ui-shots/`, using fixture data. It needs no display. `--help` lists the states it can show (themes, splits, sidebars, bars, scale).
- `scripts/ui-shot-app.sh` screenshots the real running app with your own config (needs Omarchy).

The design rules (theme roles, type, spacing, states) are in [.claude/skills/mado-ui/SKILL.md](.claude/skills/mado-ui/SKILL.md).
