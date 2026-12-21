---
name: mado-ui
description: Mado's visual design system and screenshot loop. Use before adding, changing or restyling anything in ui/*.slint, or any Rust that sets UI colours, sizes or images (theme.rs, apply_theme, pixel plugins), and whenever asked to make Mado look better. Covers theme roles, type, spacing, radii, interaction states, how to render a screenshot and check it, and the known places the UI drifts from its own rules.
---

# Mado UI

Mado is a Slint 1.x app (`ui/main.slint` is the root, compiled by `build.rs`). It is dark, quiet and dense: chrome recedes and terminal text is the subject. A change is good when it looks like it was always there.

## The loop: look at every change

Don't judge a UI change from the markup. Render it and read the PNG with the Read tool.

1. **Offscreen render (default).** It draws the real `MainWindow` with Slint's software renderer and fixture data. It needs no display, takes about 2s after the first build, and always gives the same picture.
   ```sh
   cargo run -q --example ui_shot -- --theme slate --split h          # prints the PNG path
   cargo run -q --example ui_shot -- --help                            # all flags
   ```
   Flags: `--theme NAME`, `--size WxH`, `--scale F` (default 2), `--split none|h|v|grid`, `--focus N`, `--sidebar open|icons`, `--right`, `--top`, `--bottom`, `--help-overlay`, `--hover X,Y` (pointer at logical X,Y, to see hover states), `--out PATH`. Shots go to `target/ui-shots/` (git-ignored).
   Pane contents are fake text drawn with the bundled font. They aren't real terminal output.
2. **Real app (Omarchy only).** It runs the user's own build and config, with live terminals and plugins: `scripts/ui-shot-app.sh [out.png] [WxH] [seconds]`. Use it to confirm a change at the end, or for anything the fixtures don't cover, such as external pixel plugins, the browser panel, or the AI panel.

Before calling a visual change done, render it:
- in at least **three themes**: `slate` (the default look), a warm one (`amber` or `orange`) and a saturated one (`blue` or `fuchsia`). Colours hard-coded for slate show up as broken elsewhere.
- at `--scale 1` and `--scale 2`. Hairlines and 1px offsets differ.
- in each state it has: focused and unfocused pane, sidebar open and `icons`, bars shown.

When fixing something, render it before and after with the same flags and compare the two images. If the harness can't show a state (for example, pressed or keyboard focus), say so instead of claiming it looks right.

If a new `MainWindow` property needs fixture data to show up, add that data to `examples/ui_shot.rs` in the same change.

## Build from the kit

`ui/kit.slint` holds the shared components. Use them instead of hand-rolling a `TouchArea` + `Rectangle` + `Text`:

| Component | For | Key properties |
|---|---|---|
| `Button` | labelled command buttons (the Tasku grid) | `label`, `font-size`, `clicked` |
| `IconButton` | one-glyph buttons (runner controls, pane toolbar) | `icon`, `icon-size`, `icon-font`, `icon-weight`, `dimmed`, `strong` (on a toolbar strip), `destructive`, `clicked`, `has-hover` |
| `SectionTitle` | uppercase card and bar headers ("TASKU", "RUNNER") | inherits `Text`: set `text`, position it |

If you need a new variant, add a property to the kit component, not a copy in the caller. If you need a new kind of component, add it to the kit, list it here, and move any existing copies onto it.

## Colour: use theme roles, never raw hex

Every colour comes from the theme. `apply_theme` in `main.rs` (and its copy in `examples/ui_shot.rs`) sets the live **`AppTheme` global** (`ui/theme.slint`), which any component can read directly, so kit and new components use `AppTheme.text-primary` and so on. Older components still get `theme-*` properties passed down from `MainWindow`, which `apply_theme` also sets. Move them to `AppTheme` when you touch them.

| Role | Use it for |
|---|---|
| `window-bg` | window, sidebars, bars |
| `terminal-area-bg` | behind panes, sunken wells (runner output) |
| `pane-bg` | pane body (semi-transparent when `transparent_panes`) |
| `pane-toolbar` | the pane title strip |
| `card-bg` / `card-border` | sidebar plugin cards, raised surfaces |
| `text-primary` | content and labels |
| `text-muted` | secondary text, subtitles, inactive labels, placeholder text |
| `focus-border` | focus rings, accent, links, the active divider; one accent per screen |
| `active-dot` | the "live" indicator (green in every theme) |
| `divider-active` / `-inactive` | split dividers |

Themes are Tailwind palettes (`themes/*.toml`, steps 50–950). If you need a new role, add it to the `[ui]` table of **every** theme file, to `ThemeUi`/`Theme` in `theme.rs`, to `AppTheme`, and to `apply_theme` in both `main.rs` and `examples/ui_shot.rs`. Don't approximate a role with a hex literal.

**Neutral overlays** are white at a fixed alpha, so they work on any theme. They live on `AppTheme`: `fill` / `fill-hover` (rest and hover), `fill-strong` / `fill-strong-hover` (on a toolbar strip), and `danger-fill` / `danger-text` (destructive hover only). Text on overlays is `AppTheme.text-primary.with-alpha(…)`, not white.

## Type

- UI labels: `"SF Pro Text"`. **It isn't installed on most Linux machines**, so Slint falls back to the system sans. Check Linux shots for that fallback; don't assume SF metrics.
- Monospace, paths, icons: `"Hack Nerd Font Mono"` (bundled via `import` in `main.slint`, so it's always available). Icons are Nerd Font codepoints like `\u{F0AE}`, never images.
- Sizes in use: **11px** (the workhorse: section titles, toolbar text), 10px (fine print), 13–15px (body and controls), 18–22px (rare headings). Stay on these. Don't add 12.5px.
- Section titles are UPPERCASE, `font-weight: 600–700`, `letter-spacing: 1.2px`, `text-muted` or `text-primary`.

## Shape and spacing

- Radii: **4px** controls and cards (the default), 8px panels and overlays, 3px small chips, 12px only for pills.
- Heights: 32px controls and card headers, 36px rows, 20px small buttons, 28px pane toolbar.
- Spacing steps: 4, 6, 8, 10, 20px. Panel padding is 8px; overlay padding is 20px.
- Borders are 1px `card-border`. Focus is 1–2px `focus-border`. Use no shadows: depth comes from the `window-bg` → `card-bg` → `terminal-area-bg` steps.

## Interaction and the text contract

- Every clickable thing gets `has-hover` feedback (an overlay step up) and a pointer or resize cursor where it fits.
- Keyboard focus must be visible: use `focus-border`, never colour alone on text.
- **Every surface must meet the text-interaction contract** in `DEVELOPMENT.md` (select, copy, cut, paste, line, word and line-edge movement). A restyle must not break selection highlight contrast. Check the selection colour in the three themes.
- Mado has no `animate` blocks yet. If you add motion, keep it to 120–180ms `ease-out` on opacity or size, and the harness renders the end state only.

## Known drift: fix these when you touch them

These break the rules above. They're a good place to start when asked to "make it nicer":
- `pane_view.slint`: the split and close tooltips use fixed slate `#1e293b` / `#334155` (should be `card-bg` / `card-border`).
- `help_overlay.slint`: its section label is `#475569` with different letter-spacing; it could become a `SectionTitle`.
- `sidebar.slint:927`: collapsed-plugin dot `#2a2a3a` (and `#22c55e` instead of `active-dot`).
- Fixed colours that may be deliberate, so ask before changing them: `sidebar.slint:722` `#080A12` (an embedded terminal well; perhaps `terminal-area-bg`?) and `main.slint:738` `#f8f9fa` (the markdown panel's light page).
- `sidebar.slint:407`: `rgba(255,255,255,…)` text instead of `text-muted`.
- Font sizes: 14 distinct values; 12px and 16px are only used once or twice, so check whether they should join the scale.
