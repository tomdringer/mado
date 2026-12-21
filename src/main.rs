mod browser;
mod clipboard;
mod config;
mod keys;
mod pane_tree;
mod pixel_plugin;
mod sidebar;
mod tasku;
mod text_select;
mod terminal;
mod theme;
mod workspace;


use pane_tree::PaneTree;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::collections::HashMap;

use config::Config;
use pane_tree::{FlatDividerData, NavDir, NodeId, SplitDir};
use pixel_plugin::PixelPlugin;
use sidebar::SidebarState;
use tasku::{detect as detect_tasku, status as tasku_status};
use terminal::TerminalRegistry;
use slint::{Image, Model, ModelRc, Timer, TimerMode, VecModel};

/// Encode raw RGBA pixel data as a base64-encoded PNG string.
fn encode_png_base64(width: u32, height: u32, rgba: &[u8]) -> Option<String> {
    let mut buf = Vec::new();
    {
        let mut enc = png::Encoder::new(std::io::Cursor::new(&mut buf), width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().ok()?;
        w.write_image_data(rgba).ok()?;
    }
    Some(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &buf))
}

// Special NodeIds for sidebar terminals — must not collide with pane IDs.
// Pane IDs are allocated sequentially from the PaneTree counter; u32::MAX
// is a safe sentinel. External plugin IDs count down from u32::MAX - 1.
const SIDEBAR_TASKU_ID: NodeId = u32::MAX;

/// Path to the file where `tasku list` writes the currently selected task ID
/// when running in Mado mode (MADO=1). Mado button handlers read this to
/// inject the task ID into commands like `tasku edit <id>`.
const TASKU_SEL_FILE: &str = "/tmp/tasku_mado_sel";

/// Path to the file where Mado writes the Tasku PTY column count so that
/// tasku can read the exact width without relying on unreliable ioctl methods.
const TASKU_COLS_FILE: &str = "/tmp/tasku_mado_cols";

/// Shared log file for diagnosing Tasku button / MadoList interactions.
/// Both Mado (Rust) and tasku (Ruby) append to this file.
const TASKU_LOG_FILE: &str = "/tmp/tasku_mado.log";

fn tasku_log(msg: &str) {
    use std::io::Write;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true).append(true).open(TASKU_LOG_FILE)
    {
        let _ = writeln!(f, "[{ts}] mado: {msg}");
    }
}

/// NodeId for LEFT external plugin at index `i`.
fn plugin_node_id(i: usize) -> NodeId { u32::MAX - 1 - i as u32 }

/// NodeId for RIGHT external plugin at index `i`.
fn right_plugin_node_id(i: usize) -> NodeId { u32::MAX / 2 - i as u32 }

/// NodeId for TOP external plugin at index `i`.
fn top_plugin_node_id(i: usize) -> NodeId { u32::MAX / 4 - i as u32 }

/// NodeId for TOP-RIGHT panel plugin at index `i`.
fn top_right_plugin_node_id(i: usize) -> NodeId { u32::MAX / 16 - i as u32 }

/// NodeId for BOTTOM-RIGHT panel plugin at index `i`.
fn bottom_right_plugin_node_id(i: usize) -> NodeId { u32::MAX / 32 - i as u32 }

/// Wrap a path in single quotes for safe shell injection, escaping any
/// embedded single quotes.
fn shlex_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// Default panel heights (match sidebar.slint initial values).
pub const DEFAULT_TASKU_PANEL_H:  f32 = 400.0;
pub const DEFAULT_PLUGIN_PANEL_H: f32 = 300.0;

// Space consumed by toolbar + margins (must match pane_view.slint).
// 5px top gap + 28px toolbar = 33px before terminal image.
// 5px left + 5px right = 10px narrower than pane width.
const PANE_TOP_INSET: f32 = 28.0;
const PANE_H_INSET:   f32 = 40.0;

/// Logical size of a pane's terminal area: the pane minus its toolbar and side
/// margins. Must match the terminal Image in ui/pane_view.slint (x: 20px,
/// y: 28px, width: parent.width - 40px, height: parent.height - 28px) and the
/// offsets in `px_to_cell`. Every spawn *and* resize of a pane uses this; a
/// mismatch makes Slint stretch the image and mouse selection lands on the
/// wrong row.
fn pane_term_size(pane_w: f32, pane_h: f32) -> (f32, f32) {
    ((pane_w - PANE_H_INSET).max(10.0), (pane_h - PANE_TOP_INSET).max(10.0))
}

// Fixed (non-terminal) height of the Tasku panel.
// Breakdown (matches sidebar.slint TaskuContent VerticalLayout):
//   padding-top:           8 px
//   4 button rows × 32 px: 128 px
//   3 inner gaps  ×  4 px:  12 px
//   grid → terminal gap:    6 px
//   padding-bottom:         8 px  (covered by resize strip)
//   ──────────────────────────
//   total fixed:           162 px
const TASKU_PANEL_FIXED_H: f32 = 162.0;

// Fixed height of external plugin panel: top+bottom padding (8 px each) + resize handle (8 px).
const PLUGIN_PANEL_FIXED_H: f32 = 16.0;

// Horizontal (top-bar) Tasku layout constants.
// Button column: 8px pad-L + 248px (3×80+2×4) + 6px spacing + 8px pad-R = 270px
// Terminal height: panel_h minus 8px top pad + 8px bot pad = panel_h - 16px
const TASKU_HORIZ_BTN_W: f32 = 270.0;
const TASKU_HORIZ_PAD_H: f32 = 16.0;

const TASKU_MAX_COLS: usize  = 500;
/// Multiply sidebar Tasku PTY width by this factor so more columns fit.
/// The PTY image is displayed with image-fit: fill, compressing it back
/// into the sidebar. Interactive commands (tasku add/edit) run in the same
/// boosted PTY — forms will be slightly compressed but fully functional.
const TASKU_SIDEBAR_COL_BOOST: f32 = 1.5;

// Runner (bottom bar) PTY node ID and layout constants.
// Button column: 8px pad + 60px btns + 6px spacing + 8px pad = 82px.
const RUNNER_ID:      NodeId = u32::MAX / 8;
const RUNNER_BTN_W:   f32   = 82.0;
const RUNNER_PAD_H:   f32   = 16.0;
const RUNNER_PANEL_H: f32   = 300.0;  // overlay height, kept fixed (matches main.slint 300px)

fn runner_size(overlay_w: f32) -> (f32, f32) {
    let term_w = (overlay_w - RUNNER_BTN_W).max(50.0).round();
    let term_h = (RUNNER_PANEL_H - RUNNER_PAD_H).max(50.0).round();
    (term_w, term_h)
}

/// PTY size for Tasku in the top bar overlay (horizontal layout).
/// `overlay_w` = full window width; `overlay_h` = window height minus the 52px header.
fn tasku_top_bar_size(overlay_w: f32, overlay_h: f32) -> (f32, f32) {
    let term_w = (overlay_w - TASKU_HORIZ_BTN_W).max(50.0).round();
    let term_h = (overlay_h - TASKU_HORIZ_PAD_H).max(50.0).round();
    (term_w, term_h)
}

/// Terminal rect height inside the Tasku panel.
fn tasku_terminal_h(panel_h: f32) -> f32 {
    (panel_h - TASKU_PANEL_FIXED_H).max(50.0)
}

/// Terminal rect height inside an external plugin panel.
fn plugin_terminal_h(panel_h: f32) -> f32 {
    (panel_h - PLUGIN_PANEL_FIXED_H).max(50.0)
}

/// Read the task ID written by `tasku list` in Mado mode.
/// Returns an empty string if the file is missing, empty, or non-numeric.
fn read_tasku_sel() -> String {
    std::fs::read_to_string(TASKU_SEL_FILE)
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Build the PTY command string for a Tasku top-bar button press.
///
/// * `label`   — the button label (e.g. "List", "Edit", "Delete")
/// * `pf`      — project-filter suffix already formatted as `" --project \"NAME\""`
///               or `""` when no project is active; used by all list commands
///               including the post-edit/delete/add refresh
/// * `sel_id`  — the currently-selected task ID (from TASKU_SEL_FILE),
///               required for Edit and Delete; ignored by all other commands
///
/// Returns `None` for unknown labels or when Edit/Delete have no selection.
fn tasku_button_command(label: &str, pf: &str, sf: &str, sel_id: &str) -> Option<String> {
    match label {
        // Interactive commands: interrupt MadoList with Ctrl+C so the shell
        // can run the interactive program, then restart the list via semicolon.
        // `sf` is the currently active status/view filter — return to the same
        // view the user was on before adding or editing.
        "Edit" => {
            if sel_id.is_empty() { return None; }
            Some(format!("\x03tasku edit {sel_id} -i; tasku list{sf}{pf}\n"))
        }
        "Delete" => {
            if sel_id.is_empty() { return None; }
            Some(format!("\x03tasku delete {sel_id} -f; tasku list{sf}{pf}\n"))
        }
        "Add" => Some(format!("\x03tasku add -i; tasku list{sf}{pf}\n")),

        // Filter / display commands: use the STX inline-exec protocol (\x02).
        // MadoList reads the command string and calls exec() itself, so we
        // never rely on the shell picking up buffered PTY input after exit.
        "List"        => Some(format!("\x02tasku list{pf}\n")),
        "List all"    => Some("\x02tasku list\n".to_string()),
        "Today"       => Some(format!("\x02tasku list --today{pf}\n")),
        "Tmrw"        => Some(format!("\x02tasku list --tomorrow{pf}\n")),
        "Overdue"     => Some(format!("\x02tasku list --overdue{pf}\n")),
        "Backlog"     => Some(format!("\x02tasku list --status backlog{pf}\n")),
        "Todo"        => Some(format!("\x02tasku list --status todo{pf}\n")),
        "In Progress" => Some(format!("\x02tasku list --status in_progress{pf}\n")),
        "Done"        => Some(format!("\x02tasku list --status done{pf}\n")),
        "Cancelled"   => Some(format!("\x02tasku list --status cancelled{pf}\n")),
        "Archived"    => Some(format!("\x02tasku list --status archived{pf}\n")),

        // SQL: tell MadoList to show a query prompt internally.
        "SQL" => Some("\x02SQL\n".to_string()),

        _ => None,
    }
}

slint::include_modules!();

use i_slint_backend_winit::WinitWindowAccessor;

// ── Selection state ───────────────────────────────────────────────────────────

#[derive(Clone)]
struct Selection {
    pane_id: NodeId,
    /// Where the mouse was pressed (col, display_row).
    anchor: (usize, usize),
    /// Current drag end (col, display_row).
    head: (usize, usize),
}

impl Selection {
    /// Return a normalized ((start_col, start_row), (end_col, end_row)) where
    /// start is always above-or-equal to end in display space.
    fn normalized(&self) -> ((usize, usize), (usize, usize)) {
        let (ac, ar) = self.anchor;
        let (hc, hr) = self.head;
        if ar < hr || (ar == hr && ac <= hc) {
            ((ac, ar), (hc, hr))
        } else {
            ((hc, hr), (ac, ar))
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

// ── Selection helpers shared by every terminal-backed surface ─────────────────
// (panes, runner, Tasku sidebar, top-right ANSI plugin). See DEVELOPMENT.md →
// "The text-interaction contract".

/// Selection covering every visible cell of `id`.
fn select_all_visible(reg: &TerminalRegistry, id: NodeId) -> Option<Selection> {
    let (_, _, cols, rows, _) = reg.cursor_info(id)?;
    Some(Selection { pane_id: id, anchor: (0, 0), head: (cols.saturating_sub(1), rows.saturating_sub(1)) })
}

/// Selection covering display row `row` of `id`, edge to edge.
fn select_row(reg: &TerminalRegistry, id: NodeId, row: usize) -> Option<Selection> {
    let (_, _, cols, _, _) = reg.cursor_info(id)?;
    Some(Selection { pane_id: id, anchor: (0, row), head: (cols.saturating_sub(1), row) })
}

/// Selection started by a press with `clicks` = 1 (caret), 2 (word) or 3 (line).
fn click_selection(reg: &TerminalRegistry, id: NodeId, cell: (usize, usize), clicks: u8) -> Selection {
    match clicks {
        2 => {
            let row = reg.display_row_chars(id, cell.1);
            let (c0, c1) = text_select::word_bounds(&row, cell.0);
            Selection { pane_id: id, anchor: (c0, cell.1), head: (c1, cell.1) }
        }
        3 => select_row(reg, id, cell.1)
            .unwrap_or(Selection { pane_id: id, anchor: cell, head: cell }),
        _ => Selection { pane_id: id, anchor: cell, head: cell },
    }
}

/// Handle the select-all / select-line actions for any terminal-backed
/// surface. Returns `true` if `action` was one of them.
fn apply_select_action(
    action: &keys::KeyAction,
    reg: &TerminalRegistry,
    selection: &RefCell<Option<Selection>>,
    id: NodeId,
) -> bool {
    let new_sel = match action {
        keys::KeyAction::SelectAll => select_all_visible(reg, id),
        keys::KeyAction::SelectLine => reg.cursor_info(id).and_then(|(_, row, ..)| select_row(reg, id, row)),
        _ => return false,
    };
    if let Some(sel) = new_sel {
        let norm = sel.normalized();
        *selection.borrow_mut() = Some(sel);
        copy_on_select(reg, id, norm);
        reg.mark_dirty(id);
    }
    true
}

/// Convert a pane-local logical-pixel position to a (col, row) cell coordinate.
fn px_to_cell(x: f32, y: f32, reg: &TerminalRegistry) -> (usize, usize) {
    // Terminal image starts at (20px, 28px) inside the pane — matches pane_view.slint.
    const IMG_X: f32 = PANE_H_INSET / 2.0;
    const IMG_Y: f32 = PANE_TOP_INSET;
    let col = (((x - IMG_X).max(0.0) * reg.scale) / reg.font.cell_w as f32) as usize;
    let row = (((y - IMG_Y).max(0.0) * reg.scale) / reg.font.cell_h as f32) as usize;
    (col, row)
}

fn runner_px_to_cell(x: f32, y: f32, reg: &TerminalRegistry) -> (usize, usize) {
    // Runner terminal image fills its rectangle with no offset.
    let col = ((x.max(0.0) * reg.scale) / reg.font.cell_w as f32) as usize;
    let row = ((y.max(0.0) * reg.scale) / reg.font.cell_h as f32) as usize;
    (col, row)
}

// ── Drag state ───────────────────────────────────────────────────────────────

#[derive(Clone)]
struct DragState {
    split_id: u32,
    start_ratio: f32,
    start_x: f32,
    start_y: f32,
    split_size: f32,
    is_vertical: bool,
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Returns `true` when macOS natural scrolling is ON (swipescrolldirection = 1).
/// With natural scrolling OFF (traditional/inverted), Slint still receives the
/// raw CGEvent delta which uses the natural direction, so we must flip the sign.
fn macos_natural_scroll() -> bool {
    std::process::Command::new("defaults")
        .args(["read", "-g", "com.apple.swipescrolldirection"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim() == "1")
        .unwrap_or(true) // default: treat as natural if unreadable
}

fn rgb([r, g, b]: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}

fn rgba([r, g, b]: [u8; 3], a: u8) -> slint::Color {
    slint::Color::from_argb_u8(a, r, g, b)
}

fn fire_notification(title: &str, message: &str) {
    // Linux: freedesktop notifications via libnotify's notify-send (mako,
    // dunst, GNOME, KDE…). Arguments are passed directly, no shell involved.
    #[cfg(not(target_os = "macos"))]
    {
        let _ = std::process::Command::new("notify-send")
            .args(["--app-name=Mado", title, message])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display notification {} with title {} sound name \"Ping\"",
            serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(title).unwrap_or_else(|_| "\"Mado\"".into()),
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .spawn();
    }
}

/// Message shown when a workspace is opened for a project with no `path`
/// in projects.toml, so new panes fall back to $HOME.
fn missing_project_path_message(code: &str) -> (String, String) {
    (
        format!("No folder set for {code}"),
        format!("New panes will open in your home folder. Run `mado projects` and set `path` under [{code}]."),
    )
}

fn apply_theme(ui: &MainWindow, t: &theme::Theme, transparent_panes: bool) {
    // Sidebar and chrome are solid; terminal panes are glassy (~47% opacity) unless
    // transparent_panes is false, in which case they use a solid background.
    ui.set_theme_window_bg(rgb(t.window_bg));
    // macOS title-bar fix is applied in on_window_resized (first fire only),
    // because with_winit_window/window_handle() returns None before the event loop.
    ui.set_theme_terminal_area_bg(rgb(t.terminal_area_bg));
    ui.set_theme_pane_bg(if transparent_panes { rgba(t.pane_bg, 120) } else { rgb(t.pane_bg) });
    ui.set_theme_pane_toolbar(rgb(t.pane_toolbar));
    ui.set_theme_focus_border(rgb(t.focus_border));
    ui.set_theme_active_dot(rgb(t.active_dot));
    ui.set_theme_card_bg(rgb(t.card_bg));
    ui.set_theme_card_border(rgb(t.card_border));
    ui.set_theme_divider_active(rgb(t.divider_active));
    ui.set_theme_divider_inactive(rgb(t.divider_inactive));
    ui.set_theme_text_primary(rgb(t.text_primary));
    ui.set_theme_text_muted(rgb(t.text_muted));

    // The same colours on the AppTheme global, which kit components read.
    let g = ui.global::<AppTheme>();
    g.set_window_bg(rgb(t.window_bg));
    g.set_terminal_area_bg(rgb(t.terminal_area_bg));
    g.set_pane_bg(if transparent_panes { rgba(t.pane_bg, 120) } else { rgb(t.pane_bg) });
    g.set_pane_toolbar(rgb(t.pane_toolbar));
    g.set_focus_border(rgb(t.focus_border));
    g.set_active_dot(rgb(t.active_dot));
    g.set_card_bg(rgb(t.card_bg));
    g.set_card_border(rgb(t.card_border));
    g.set_divider_active(rgb(t.divider_active));
    g.set_divider_inactive(rgb(t.divider_inactive));
    g.set_text_primary(rgb(t.text_primary));
    g.set_text_muted(rgb(t.text_muted));
}

fn color_from_u32(argb: u32) -> slint::Color {
    let a = ((argb >> 24) & 0xFF) as u8;
    let r = ((argb >> 16) & 0xFF) as u8;
    let g = ((argb >> 8)  & 0xFF) as u8;
    let b = (argb & 0xFF) as u8;
    slint::Color::from_argb_u8(a, r, g, b)
}

fn make_panes(
    tree: &PaneTree,
    w: f32,
    h: f32,
    images: &HashMap<NodeId, Image>,
    focused_id: Option<NodeId>,
) -> Vec<FlatPane> {
    tree.flatten(w, h).into_iter().map(|p| FlatPane {
        id: p.id as i32,
        x: p.x,
        y: p.y,
        width: p.width,
        height: p.height,
        bg_color: color_from_u32(p.color),
        is_closable: p.is_closable,
        terminal_image: images.get(&p.id).cloned().unwrap_or_default(),
        is_focused: focused_id == Some(p.id),
        title: Default::default(), // populated shortly after by push_titles
    }).collect()
}

/// Update only the title field on each pane row, minimising Slint model churn.
fn push_titles(
    pane_model: &VecModel<FlatPane>,
    titles: &HashMap<NodeId, String>,
) {
    for row in 0..pane_model.row_count() {
        if let Some(mut pane) = pane_model.row_data(row) {
            let id = pane.id as NodeId;
            let new_title: slint::SharedString =
                titles.get(&id).map(|s| s.as_str()).unwrap_or("").into();
            if pane.title != new_title {
                pane.title = new_title;
                pane_model.set_row_data(row, pane);
            }
        }
    }
}

fn make_dividers(dividers: &[FlatDividerData], active_id: Option<u32>) -> Vec<FlatDivider> {
    dividers.iter().map(|d| FlatDivider {
        split_id: d.split_id as i32,
        is_vertical: d.dir == SplitDir::Vertical,
        x: d.x,
        y: d.y,
        width: d.width,
        height: d.height,
        active: active_id == Some(d.split_id),
    }).collect()
}

fn hit_test(x: f32, y: f32, dividers: &[FlatDividerData]) -> Option<usize> {
    dividers.iter().position(|d| {
        x >= d.x && x <= d.x + d.width && y >= d.y && y <= d.y + d.height
    })
}

/// Full layout + image push — used when pane geometry changes (split, close, resize).
///
/// Uses `set_row_data` (not `set_vec`) whenever the pane count is unchanged, so
/// existing PaneView component instances are reused. `set_vec` recreates every
/// component, causing `init =>` to fire and `scope.focus()` to steal keyboard
/// focus away from the sidebar. `set_row_data` avoids that entirely.
fn full_push(
    ui: &MainWindow,
    tree: &PaneTree,
    dividers_cache: &RefCell<Vec<FlatDividerData>>,
    pane_model: &VecModel<FlatPane>,
    div_model: &VecModel<FlatDivider>,
    images: &HashMap<NodeId, Image>,
    focused_id: Option<NodeId>,
    active_div: Option<u32>,
) {
    let w = ui.get_window_w();
    let h = ui.get_window_h();

    let new_panes = make_panes(tree, w, h, images, focused_id);
    if new_panes.len() != pane_model.row_count() {
        // Count changed (split / close) — must replace the whole model.
        pane_model.set_vec(new_panes);
    } else {
        // Count unchanged — update each row in place so PaneView instances
        // (and their FocusScopes) are never recreated.
        for (row, pane) in new_panes.into_iter().enumerate() {
            pane_model.set_row_data(row, pane);
        }
    }

    let dividers = tree.flatten_dividers(w, h);
    *dividers_cache.borrow_mut() = dividers.clone();
    div_model.set_vec(make_dividers(&dividers, active_div));
}

/// Image-only update — uses set_row_data so PaneView component instances (and their
/// FocusScopes) are never recreated. Only touches rows for panes in `dirty_ids` or
/// whose focus state changed, leaving all other rows completely untouched.
fn push_images(
    pane_model: &VecModel<FlatPane>,
    images: &HashMap<NodeId, Image>,
    focused_id: Option<NodeId>,
    dirty_ids: Option<&[NodeId]>, // None = update focus state on all rows
) {
    for row in 0..pane_model.row_count() {
        if let Some(mut pane) = pane_model.row_data(row) {
            let id = pane.id as NodeId;
            let new_focused = focused_id == Some(id);
            let image_dirty = dirty_ids.map_or(false, |ids| ids.contains(&id));
            let focus_changed = pane.is_focused != new_focused;

            if image_dirty || focus_changed {
                if image_dirty {
                    pane.terminal_image = images.get(&id).cloned().unwrap_or_default();
                }
                pane.is_focused = new_focused;
                pane_model.set_row_data(row, pane);
            }
        }
    }
}

fn do_zoom(
    ui: &MainWindow,
    new_size: f32,
    font_size: &RefCell<f32>,
    registry: &RefCell<TerminalRegistry>,
    tree: &RefCell<PaneTree>,
    pane_model: &VecModel<FlatPane>,
    images: &RefCell<HashMap<NodeId, Image>>,
    focused_id: &RefCell<Option<NodeId>>,
) {
    *font_size.borrow_mut() = new_size;
    let mut reg = registry.borrow_mut();
    reg.set_font_size(new_size);
    let w = ui.get_window_w();
    let h = ui.get_window_h();
    let panes = tree.borrow().flatten(w, h);
    for p in &panes {
        reg.resize(p.id, pane_term_size(p.width, p.height).0, pane_term_size(p.width, p.height).1);
    }
    drop(reg);
    // Clear stale images rendered at the old font size. Use set_row_data (not
    // set_vec) so PaneView component instances survive — FocusScope keeps focus.
    images.borrow_mut().clear();
    push_images(pane_model, &images.borrow(), *focused_id.borrow(), None);
}

// ── First-launch welcome ──────────────────────────────────────────────────────

/// Write ~/.config/mado/starship.toml with theme colours and point STARSHIP_CONFIG at it.
/// Reads the user's existing ~/.config/starship.toml, strips its palette block, injects a
/// Mado-themed palette with the same colour role names, so format/segments are unchanged.
fn apply_starship_theme(t: &theme::Theme) {
    let home = match std::env::var("HOME") { Ok(h) => h, Err(_) => return };
    let dir      = std::path::PathBuf::from(&home).join(".config").join("mado");
    let out_path = dir.join("starship.toml");
    let _ = std::fs::create_dir_all(&dir);

    // Read the user's config (fall back to empty string — Starship will use defaults).
    let user_path = std::path::PathBuf::from(&home).join(".config").join("starship.toml");
    let source = std::fs::read_to_string(&user_path).unwrap_or_default();

    // Discover the active palette name (single or double quoted).
    let palette_name = source.lines()
        .find(|l| l.trim_start().starts_with("palette") && l.contains('='))
        .and_then(|l| {
            let after = l.splitn(2, '=').nth(1)?.trim();
            let q = after.chars().next()?;
            if q == '\'' || q == '"' {
                after[1..].split(q).next().map(str::to_string)
            } else { None }
        })
        .unwrap_or_default();

    let hex = |c: [u8; 3]| format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
    let sp = &t.starship;

    // Strip existing palette declaration + block from user config.
    let mut out = String::new();
    let mut skip = false;
    let old_block_header = if palette_name.is_empty() {
        String::new()
    } else {
        format!("[palettes.{}]", palette_name)
    };

    for line in source.lines() {
        let trimmed = line.trim();
        // Skip the "palette = '...'" line (we inject our own at the top).
        if trimmed.starts_with("palette") && trimmed.contains('=')
            && !trimmed.starts_with("[palettes")
        {
            continue;
        }
        // Start skipping when we hit the old palette block.
        if !old_block_header.is_empty() && trimmed == old_block_header {
            skip = true;
            continue;
        }
        // Stop skipping at the next top-level section.
        if skip && trimmed.starts_with('[') {
            skip = false;
        }
        if !skip {
            out.push_str(line);
            out.push('\n');
        }
    }

    // palette = 'mado' must appear before any module config so Starship finds it.
    // [palettes.mado] goes at the END so its keys don't absorb the user's config.
    let palette_block = format!(
        "\n# Managed by Mado — edit your theme to change colours\n\
         # Disable: set theme_starship = false in ~/.config/mado/config.toml\n\
         [palettes.mado]\n\
         color_fg0    = '{fg0}'   # text on every segment\n\
         color_bg1    = '{bg1}'   # time segment (darkest)\n\
         color_bg3    = '{bg3}'   # docker/conda segment\n\
         color_blue   = '{blue}'  # language segment\n\
         color_aqua   = '{aqua}'  # git segment\n\
         color_yellow = '{yellow}'# directory segment\n\
         color_orange = '{orange}'# os/user segment (brightest)\n\
         color_green  = '{green}' # success prompt\n\
         color_red    = '#CC241D' # error prompt (kept semantic)\n\
         color_purple = '{purple}'# vim replace mode\n",
        fg0    = hex(sp.color_fg0),
        bg1    = hex(sp.color_bg1),
        bg3    = hex(sp.color_bg3),
        blue   = hex(sp.color_blue),
        aqua   = hex(sp.color_aqua),
        yellow = hex(sp.color_yellow),
        orange = hex(sp.color_orange),
        green  = hex(sp.color_green),
        purple = hex(sp.color_purple),
    );

    let final_toml = format!("palette = 'mado'\n{out}{palette_block}");

    match std::fs::write(&out_path, &final_toml) {
        Ok(_) => {
            eprintln!("mado: starship theme written to {}", out_path.display());
            // Safe: single-threaded at this point (called before any threads are spawned).
            unsafe { std::env::set_var("STARSHIP_CONFIG", &out_path); }
        }
        Err(e) => eprintln!("mado: failed to write starship theme: {e}"),
    }
}

/// The editor to open config files with: `editor` from config.toml, else
/// `$VISUAL`, else `$EDITOR`, else `vi`. Blank values are skipped.
fn editor_command(configured: &str) -> String {
    [configured.to_string(),
     std::env::var("VISUAL").unwrap_or_default(),
     std::env::var("EDITOR").unwrap_or_default()]
        .into_iter()
        .map(|e| e.trim().to_string())
        .find(|e| !e.is_empty())
        .unwrap_or_else(|| "vi".into())
}

/// Open `path` in `editor` and wait for it to close. The editor is run
/// through `sh`, as git does, so values with arguments or quoting work
/// (e.g. Omarchy's `EDITOR="omarchy-launch-editor --inline"`).
fn launch_editor(editor: &str, path: &std::path::Path) -> std::io::Result<std::process::ExitStatus> {
    editor_shell_command(editor, path).status()
}

fn editor_shell_command(editor: &str, path: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(format!("{editor} \"$@\"")).arg("sh").arg(path);
    cmd
}

#[cfg(test)]
mod editor_tests {
    use super::*;

    #[test]
    fn editor_with_arguments_gets_them_plus_the_file() {
        let out = editor_shell_command("printf '%s|'", std::path::Path::new("/tmp/a b.toml"))
            .output().expect("sh runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "/tmp/a b.toml|");
        let out = editor_shell_command("printf '%s|' --inline", std::path::Path::new("/x"))
            .output().expect("sh runs");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "--inline|/x|");
    }

    #[test]
    fn configured_editor_wins_and_blank_is_skipped() {
        assert_eq!(editor_command("  hx  "), "hx");
        assert_ne!(editor_command("   "), "");
    }
}

/// Build the welcome banner as raw bytes ready to inject into a TerminalState.
/// `cols` is the terminal width so the block can be centred.
fn welcome_banner(cols: usize, t: &theme::Theme) -> Vec<u8> {
    let [br, bg, bb] = t.welcome_border;
    let [mr, mg, mb] = t.welcome_muted;
    let [dr, dg, db] = t.welcome_dim;
    let red   = format!("\x1b[38;2;{br};{bg};{bb}m");
    let muted = format!("\x1b[38;2;{mr};{mg};{mb}m");
    let dim   = format!("\x1b[38;2;{dr};{dg};{db}m");
    let red   = red.as_str();
    let muted = muted.as_str();
    let dim   = dim.as_str();
    let reset = "\x1b[0m";

    // Logo lines are exactly 36 visible chars wide.
    // Box layout: ║ + space + 36 content + space + ║ = 40 total.
    const CONTENT_W: usize = 36;
    const BOX_W:     usize = CONTENT_W + 4; // 2 border + 2 padding chars
    let pad = " ".repeat((cols.saturating_sub(BOX_W)) / 2);

    // Helper: pad a content line to CONTENT_W then close with the right border.
    // Total per row: ║(1) + sp(1) + content + padding + sp(1) + ║(1) = BOX_W.
    let row = |line: &str, visible_len: usize| -> String {
        let spaces = CONTENT_W.saturating_sub(visible_len);
        format!("{pad}{red}║{reset} {line}{} {red}║{reset}\r\n",
                " ".repeat(spaces))
    };

    let inner  = BOX_W - 2; // space between the two border chars
    let top    = format!("{pad}{red}╔{}╗{reset}\r\n", "═".repeat(inner));
    let spacer = format!("{pad}{red}║{}║{reset}\r\n", " ".repeat(inner));
    // Trailing \r\n moves cursor to the line below the banner so zsh's PROMPT_SP
    // doesn't print a stray "%". Safe here because the banner is at the top —
    // there's nothing above it to scroll off the viewport.
    let bot    = format!("{pad}{red}╚{}╝{reset}\r\n", "═".repeat(inner));

    // Logo lines (each exactly 37 visible chars — trailing space makes 38).
    let logo = [
        "███╗   ███╗ █████╗ ██████╗  ██████╗ ",
        "████╗ ████║██╔══██╗██╔══██╗██╔═══██╗",
        "██╔████╔██║███████║██║  ██║██║   ██║",
        "██║╚██╔╝██║██╔══██║██║  ██║██║   ██║",
        "██║ ╚═╝ ██║██║  ██║██████╔╝╚██████╔╝",
        "╚═╝     ╚═╝╚═╝  ╚═╝╚═════╝  ╚═════╝ ",
    ];
    let logo_rows: String = logo.iter()
        .map(|l| row(&format!("{red}{l}{reset}"), l.chars().count()))
        .collect();

    let subtitle_text = "terminal multiplexer";
    let subtitle_pad  = (CONTENT_W.saturating_sub(subtitle_text.len())) / 2;
    let subtitle = row(
        &format!("{}{muted}{subtitle_text}{reset}", " ".repeat(subtitle_pad)),
        subtitle_pad + subtitle_text.len(),
    );

    let h1t = "mado config";
    let h1d = "open your config file";
    let h2t = "mado projects";
    let h2d = "manage project paths";
    let hint1 = row(&format!("{muted}{h1t}{reset}  {dim}{h1d}{reset}"),
                    h1t.len() + 2 + h1d.len());
    let hint2 = row(&format!("{muted}{h2t}{reset}  {dim}{h2d}{reset}"),
                    h2t.len() + 2 + h2d.len());

    let s = format!("{top}{spacer}{logo_rows}{spacer}{subtitle}{spacer}{hint1}{hint2}{spacer}{bot}");
    s.into_bytes()
}

// ── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    // Handle CLI subcommands before launching the UI.
    // macOS injects a `-psn_XXXXXXXX` Process Serial Number arg when launching
    // binaries inside .app bundles — strip it so subcommand matching works.
    let mut args: Vec<String> = std::env::args()
        .filter(|a| !a.starts_with("-psn_"))
        .collect();
    // `mado plugins …` is an easy slip for `mado plugin …`.
    if args.get(1).map(|s| s.as_str()) == Some("plugins") {
        args[1] = "plugin".into();
    }
    if args.get(1).map(|s| s.as_str()) == Some("projects") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        let projects_path = std::path::PathBuf::from(&home)
            .join(".config/mado/projects.toml");
        if !projects_path.exists() {
            if let Some(parent) = projects_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let defaults = workspace::projects_template(&[]);
            let _ = std::fs::write(&projects_path, defaults);
        }
        let cfg = config::Config::load();
        let editor = editor_command(&cfg.editor);
        launch_editor(&editor, std::path::Path::new(&projects_path))
            .unwrap_or_else(|e| {
                eprintln!("mado: could not launch editor '{editor}': {e}");
                std::process::ExitStatus::default()
            });
        return;
    }
    if args.get(1).map(|s| s.as_str()) == Some("config") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());

        // `mado config projects` → open ~/.config/mado/projects.toml
        // `mado config <plugin-id>` → open ~/.config/mado/plugins/<id>.toml
        // `mado config` → open ~/.config/mado/config.toml
        let config_path = match args.get(2).map(|s| s.as_str()) {
            Some("projects") => std::path::PathBuf::from(&home)
                .join(".config/mado/projects.toml"),
            Some(plugin_id) => std::path::PathBuf::from(&home)
                .join(".config/mado/plugins")
                .join(format!("{plugin_id}.toml")),
            None => std::path::PathBuf::from(&home)
                .join(".config/mado/config.toml"),
        };

        // Create the file with commented defaults if it doesn't exist yet
        // (only for the main config; plugin configs are created empty).
        if !config_path.exists() && args.get(2).is_none() {
            if let Some(parent) = config_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let defaults = concat!(
                "# Mado configuration\n",
                "# font_size    = 18.0\n",
                "# font_family  = \"\"     # empty = bundled Hack Nerd Font Mono\n",
                "# shell        = \"\"     # empty = $SHELL → /bin/sh\n",
                "# sidebar_width = 300.0\n",
                "# theme        = \"gray\"\n",
                "# editor       = \"\"     # e.g. \"nvim\", \"nano\" — overrides $VISUAL/$EDITOR\n",
                "# theme_starship = false  # true = Mado themes your Starship prompt to match\n",
                "# transparent_panes = true  # false = solid pane backgrounds (no glassy effect)\n",
                "\n",
                "# Disable built-in sidebar panels:\n",
                "# disable_tasku      = false\n",
                "# disable_priorities = false\n",
                "# disable_workspaces = false\n",
                "# disable_ai         = false  # built-in Claude panel (top-right)\n",
                "# disable_browser    = false  # built-in browser panel\n",
                "\n",
                "# External sidebar plugins:\n",
                "# [[plugins]]\n",
                "# id      = \"clock\"       # label shown in the sidebar\n",
                "# command = \"mado-clock\"  # binary on $PATH or absolute path\n",
                "# kind    = \"pixel\"       # \"pixel\" (native UI) or \"terminal\" (ANSI text in a PTY)\n",
                "#                          # default \"terminal\"; plugins such as mado-clock support both\n",
                "\n",
                "# AI assistant panel (top-right). Mado ships with a Claude plugin.\n",
                "# To use a different provider, swap the command for any AI CLI:\n",
                "#   Claude:  command = \"mado-claude\"   (built-in, needs ANTHROPIC_API_KEY)\n",
                "#   Gemini:  command = \"mado-ai\"        (opens a shell — run `gemini`)\n",
                "#   OpenAI:  command = \"mado-ai\"        (opens a shell — run `sgpt` etc.)\n",
                "# [[plugins]]\n",
                "# id       = \"ai\"\n",
                "# command  = \"mado-claude\"\n",
                "# kind     = \"pixel\"\n",
                "# icon     = \"\\uF086\"\n",
                "# position = \"top-right\"\n",
            );
            let _ = std::fs::write(&config_path, defaults);
        }

        let cfg = Config::load();
        let editor = editor_command(&cfg.editor);

        launch_editor(&editor, std::path::Path::new(&config_path))
            .unwrap_or_else(|e| {
                eprintln!("mado: could not launch editor '{editor}': {e}");
                std::process::exit(1);
            });
        return;
    }

    if args.get(1).map(|s| s.as_str()) == Some("projects") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        let projects_path = std::path::PathBuf::from(&home)
            .join(".config")
            .join("mado")
            .join("projects.toml");

        if !projects_path.exists() {
            if let Some(parent) = projects_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let defaults = concat!(
                "# Mado project config\n",
                "#\n",
                "# Set a default project to activate on launch (optional):\n",
                "# default = \"MDO\"\n",
                "#\n",
                "# Each section maps a Tasku project code to its settings.\n",
                "# All fields except [CODE] are optional.\n",
                "#\n",
                "# [MDO]\n",
                "# path    = \"/Users/you/Sites/mado\"   # root directory for new panes\n",
                "# icon    = \"terminal\"                 # workspace tile icon (see presets below)\n",
                "# task    = \"cargo run\"                # command for the bottom-bar runner\n",
                "# project = \"Mado\"                     # override: match a Tasku project by name\n",
                "#\n",
                "# Icon presets:\n",
                "#   terminal  \u{f489}    web      \u{f484}    plugin   \u{f1e6}\n",
                "#   api       \u{eb11}    mobile   \u{f10b}    design   \u{f53f}\n",
                "#   data      \u{f1c0}    docs     \u{f02d}    tool     \u{f0ad}\n",
                "#   cloud     \u{f0c2}\n",
                "#\n",
                "# You can also paste any Nerd Font glyph directly as the icon value.\n",
            );
            let _ = std::fs::write(&projects_path, defaults);
        }

        let cfg = Config::load();
        let editor = editor_command(&cfg.editor);

        launch_editor(&editor, std::path::Path::new(&projects_path))
            .unwrap_or_else(|e| {
                eprintln!("mado: could not launch editor '{editor}': {e}");
                std::process::exit(1);
            });
        return;
    }

    // ── mado plugin <install|add|remove|list> ───────────────────────────────
    if args.get(1).map(|s| s.as_str()) == Some("plugin") {
        match args.get(2).map(|s| s.as_str()) {
            Some("install") => {
                let usage = "usage: mado plugin install <name|org/repo> [--kind pixel|terminal]";
                let (name, kind) = parse_install_args(&args[3..]).unwrap_or_else(|e| {
                    if !e.is_empty() { eprintln!("mado: {e}"); }
                    eprintln!("{usage}");
                    std::process::exit(1);
                });
                plugin_install(&name, kind.as_deref());
            }
            Some("add") => {
                let id = match args.get(3) {
                    Some(s) => s.as_str(),
                    None => { eprintln!("usage: mado plugin add <id> <command>"); std::process::exit(1); }
                };
                let command = match args.get(4) {
                    Some(s) => s.as_str(),
                    None => { eprintln!("usage: mado plugin add <id> <command>"); std::process::exit(1); }
                };
                if args.len() > 5 {
                    eprintln!("usage: mado plugin add <id> <command>");
                    eprintln!("      too many arguments — quote names or commands that contain spaces");
                    std::process::exit(1);
                }
                plugin_add(id, command);
            }
            Some("remove") => {
                let id = match args.get(3) {
                    Some(s) => s.as_str(),
                    None => { eprintln!("usage: mado plugin remove <id>"); std::process::exit(1); }
                };
                plugin_remove(id);
            }
            Some("list") => {
                plugin_list();
            }
            Some("update") => {
                let name = match args.get(3) {
                    Some(s) => s.as_str(),
                    None => { eprintln!("usage: mado plugin update <name|org/repo>"); std::process::exit(1); }
                };
                plugin_update(name);
            }
            _ => {
                eprintln!("usage: mado plugin <install|add|remove|list|update>");
                std::process::exit(1);
            }
        }
        return;
    }

    // Any other word is a mistyped subcommand, not a request for a second
    // window. Leading-dash args are left alone: macOS can pass its own at launch.
    if let Some(cmd) = args.get(1).filter(|a| !a.starts_with('-') || is_help_flag(a)) {
        if cmd == "help" || is_help_flag(cmd) {
            print!("{USAGE}");
            return;
        }
        eprintln!("mado: unknown command '{cmd}'\n");
        eprint!("{USAGE}");
        std::process::exit(1);
    }

    // Configure the winit backend. On macOS, set blur at window-creation time —
    // calling set_blur() post-creation is too late on some macOS versions.
    {
        #[cfg(target_os = "macos")]
        let backend = i_slint_backend_winit::Backend::builder()
            .with_window_attributes_hook(|attrs| attrs.with_blur(true))
            .build()
            .unwrap();
        #[cfg(not(target_os = "macos"))]
        let backend = i_slint_backend_winit::Backend::builder()
            .build()
            .unwrap();
        slint::platform::set_platform(Box::new(backend)).unwrap();
        // Wayland/X11 docks match the window to mado.desktop by this id; without
        // it the dock shows a generic icon.
        #[cfg(target_os = "linux")]
        let _ = slint::set_xdg_app_id("mado");
    }

    let ui = MainWindow::new().unwrap();

    // Make the window resizable. The ObjC window setup (FSCVM, title bar cover)
    // must happen inside an event-loop callback because window_handle() returns
    // Err before the event loop starts. See on_window_resized below.
    ui.window().with_winit_window(move |w| { w.set_resizable(true); });

    // Load config first — font size, shell, theme, etc.
    let config = Config::load();
    let loaded_theme = Rc::new(RefCell::new(theme::Theme::load(&config.theme)));
    apply_theme(&ui, &loaded_theme.borrow(), config.transparent_panes);
    #[cfg(target_os = "macos")]
    ui.set_window_transparent(true);
    if config.theme_starship {
        apply_starship_theme(&loaded_theme.borrow());
    }
    let default_font_size = config.font_size;
    let shell = config.resolved_shell();

    // Device pixel ratio for HiDPI-correct rendering. Slint only reports the
    // real value once the window exists, so before `ui.run()` this is usually
    // 1.0; the window-resized handler corrects it before anything is spawned
    // and again whenever it changes (e.g. dragging onto a Retina display).
    // Leaked so every callback can share it for the life of the app.
    let scale: &'static Cell<f32> = Box::leak(Box::new(Cell::new(ui.window().scale_factor())));
    eprintln!("mado: display scale factor = {} (before window shown)", scale.get());

    // Scroll direction: macOS passes raw CGEvent deltas regardless of the
    // "natural scrolling" system preference, so we must apply the flip ourselves.
    let natural_scroll = macos_natural_scroll();
    let scroll_dir: f32 = if natural_scroll { 1.0 } else { -1.0 };
    eprintln!("mado: natural scrolling = {natural_scroll}, scroll_dir = {scroll_dir}");

    // Per-pane scroll accumulator for smooth sub-row scrolling.
    let scroll_acc: Rc<RefCell<HashMap<NodeId, f32>>> =
        Rc::new(RefCell::new(HashMap::new()));

    let tree = Rc::new(RefCell::new(PaneTree::new()));
    let registry = Rc::new(RefCell::new(TerminalRegistry::new(default_font_size, scale.get(), shell, config.font_family.clone())));
    registry.borrow().font.prewarm();

    // ── Sidebar + Tasku detection ────────────────────────────────────────────
    let tasku_install = detect_tasku();
    let tasku_status_str = tasku_status(&tasku_install).to_string();
    let tasku_path = tasku_install.map(|t| t.path.to_string_lossy().into_owned());
    if let Some(ref p) = tasku_path {
        println!("mado: tasku found at {p} (status: {tasku_status_str})");
    } else {
        println!("mado: tasku not found");
    }

    let all_plugins = config.plugins_with_builtins(find_bundled_bin);
    let left_ext_plugins: Vec<_> = all_plugins.iter()
        .filter(|p| p.position.is_empty() || p.position == "left")
        .cloned().collect();
    let right_ext_plugins: Vec<_> = all_plugins.iter()
        .filter(|p| p.position == "right")
        .cloned().collect();
    let top_ext_plugins: Vec<_> = all_plugins.iter()
        .filter(|p| p.position == "top")
        .cloned().collect();
    let num_left_ext = left_ext_plugins.len();
    let num_right_ext = right_ext_plugins.len();
    let num_top_ext = top_ext_plugins.len();
    let top_right_plugin: Option<config::PluginConfig> = all_plugins.iter()
        .find(|p| p.position == "top-right")
        .cloned();
    let bottom_right_plugin: Option<config::PluginConfig> = all_plugins.iter()
        .find(|p| p.position == "bottom-right")
        .cloned();
    let browser_plugin: Option<config::PluginConfig> = all_plugins.iter()
        .find(|p| p.position == "browser")
        .cloned();

    let sidebar = Rc::new(RefCell::new(SidebarState::new(
        config.sidebar_width,
        config.right_sidebar_width,
        config.top_bar_height,
        tasku_path,
        left_ext_plugins,
        right_ext_plugins.clone(),
        top_ext_plugins.clone(),
        config.disable_tasku,
        config.disable_priorities,
        config.disable_workspaces,
        config.tasku_position.clone(),
    )));
    {
        let saved_order = workspace::load_plugin_order();
        if !saved_order.is_empty() {
            sidebar.borrow_mut().apply_order(&saved_order);
        }
    }
    ui.set_sidebar_width(config.sidebar_width);
    ui.set_right_sidebar_width(config.right_sidebar_width);
    ui.set_top_bar_height(config.top_bar_height);

    // ── Task runner ──────────────────────────────────────────────────────────
    let runner_tasks: Rc<RefCell<std::collections::HashMap<String, String>>> =
        Rc::new(RefCell::new(workspace::load_runner_tasks()));
    let deploy_commands: Rc<RefCell<std::collections::HashMap<String, String>>> =
        Rc::new(RefCell::new(workspace::load_deploy_commands()));
    let browser_urls: Rc<RefCell<std::collections::HashMap<String, String>>> =
        Rc::new(RefCell::new(workspace::load_browser_urls()));
    let runner_is_running: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // None = idle, Some(true) = deploy running, Some(false) = task running
    let runner_command: Rc<std::cell::Cell<Option<bool>>> = Rc::new(std::cell::Cell::new(None));

    // ── Workspace + priority projects ────────────────────────────────────────
    // Fetch projects once at startup.  Build:
    //   • code_to_name  – used by Tasku commands for --project filtering
    //   • ws_model      – WorkspaceProject tiles in the Workspaces panel
    //   • prio_model    – PriorityProject rows in the Priorities panel,
    //                     ordered by the saved priority order (disk) with any
    //                     new projects appended at the end.
    let fetched: Vec<workspace::FetchedProject> = {
        let s = sidebar.borrow();
        match &s.tasku_path {
            Some(p) => workspace::fetch_projects(p),
            None    => vec![],
        }
    };

    // Remove workspace files for projects no longer in Tasku.
    {
        let valid_codes: Vec<String> = fetched.iter().map(|fp| fp.code.clone()).collect();
        workspace::prune_stale_workspaces(&valid_codes);
    }

    let code_to_name: Rc<HashMap<String, String>> = Rc::new(
        fetched.iter().map(|fp| (fp.code.clone(), fp.name.clone())).collect()
    );

    // First launch: create projects.toml with a section per Tasku project.
    workspace::ensure_projects_file(&fetched);

    // Project root paths from ~/.config/mado/projects.toml
    let project_paths: Rc<RefCell<HashMap<String, String>>> = Rc::new(RefCell::new(workspace::load_project_paths()));

    // Optional default project to activate on launch (projects.toml `default` key)
    let default_project: Option<String> = workspace::load_default_project();

    // Per-project icons from projects.toml `icon` field
    let project_icons: HashMap<String, String> = workspace::load_project_icons();

    // Projects with `show = false` in projects.toml — hidden from sidebar panels
    let hidden_projects = workspace::load_hidden_projects();

    // Workspace tiles (code + colour + icon)
    let ws_model: Rc<VecModel<WorkspaceProject>> = {
        let ws_projects: Vec<WorkspaceProject> = fetched.iter()
            .filter(|fp| !hidden_projects.contains(&fp.code) && !hidden_projects.contains(&fp.name))
            .map(|fp| {
                let icon = project_icons.get(&fp.code)
                    .or_else(|| project_icons.get(&fp.name))
                    .cloned()
                    .unwrap_or_default();
                WorkspaceProject {
                    code:       fp.code.clone().into(),
                    color:      fp.color,
                    text_color: fp.text_color,
                    icon:       icon.into(),
                }
            }).collect();
        Rc::new(VecModel::<WorkspaceProject>::from(ws_projects))
    };
    ui.set_ws_projects(ModelRc::new(Rc::clone(&ws_model)));
    ui.set_tasku_status(tasku_status_str.into());

    // Priority list — apply saved order, append unknown projects at the end
    let prio_model: Rc<VecModel<PriorityProject>> = {
        let saved_order = workspace::load_priority_order();
        let mut remaining: Vec<&workspace::FetchedProject> = fetched.iter()
            .filter(|fp| !hidden_projects.contains(&fp.code) && !hidden_projects.contains(&fp.name))
            .collect();
        let mut ordered: Vec<&workspace::FetchedProject> = Vec::new();
        for code in &saved_order {
            if let Some(pos) = remaining.iter().position(|fp| &fp.code == code) {
                ordered.push(remaining.remove(pos));
            }
        }
        ordered.extend(remaining);

        let items: Vec<PriorityProject> = ordered.into_iter().map(|fp| PriorityProject {
            name:  fp.name.clone().into(),
            code:  fp.code.clone().into(),
            color: fp.color,
        }).collect();
        Rc::new(VecModel::<PriorityProject>::from(items))
    };
    ui.set_priority_projects(ModelRc::new(Rc::clone(&prio_model)));

    // Push initial plugin list to Slint
    {
        let items: Vec<PluginItem> = sidebar.borrow().ordered_items().into_iter().map(
            |(id, title, subtitle, icon, plugin_index)| PluginItem {
                id:           id.into(),
                title:        title.into(),
                subtitle:     subtitle.into(),
                icon:         icon.into(),
                plugin_index,
            }
        ).collect();
        let plugin_model = Rc::new(VecModel::<PluginItem>::from(items));
        ui.set_plugins(ModelRc::new(Rc::clone(&plugin_model)));
    }

    // Push initial left sidebar plugin list
    {
        let right_items: Vec<PluginItem> = sidebar.borrow().right_items().into_iter().map(
            |(id, title, subtitle, icon, plugin_index)| PluginItem {
                id:           id.into(),
                title:        title.into(),
                subtitle:     subtitle.into(),
                icon:         icon.into(),
                plugin_index,
            }
        ).collect();
        ui.set_right_plugins(ModelRc::new(Rc::new(VecModel::from(right_items))));
    }

    // Determine show-right-sidebar (right sidebar auto-shows when plugins exist).
    // Top and bottom bars intentionally start hidden regardless of config so that
    // the first Cmd+T / Cmd+B press always shows them (predictable first-use UX).
    let has_top_plugins = {
        let s = sidebar.borrow();
        !s.top_items().is_empty()
    };
    let has_right_plugins = {
        let s = sidebar.borrow();
        !s.right_items().is_empty()
    };
    ui.set_show_right_sidebar(has_right_plugins);
    ui.set_show_top_bar(config.should_show_top_bar(has_top_plugins));
    ui.set_show_bottom_bar(config.should_show_bottom_bar());

    // Push top bar plugin list
    {
        let top_items: Vec<PluginItem> = sidebar.borrow().top_items().into_iter().map(
            |(id, title, subtitle, icon, plugin_index)| PluginItem {
                id:           id.into(),
                title:        title.into(),
                subtitle:     subtitle.into(),
                icon:         icon.into(),
                plugin_index,
            }
        ).collect();
        ui.set_top_plugins(ModelRc::new(Rc::new(VecModel::from(top_items))));
    }

    // ── External plugin state models (left sidebar) ──────────────────────────
    let plugin_expanded_model: Rc<VecModel<bool>> =
        Rc::new(VecModel::from(vec![false; num_left_ext]));
    let (saved_left_h, saved_right_h) = workspace::load_panel_heights();
    let plugin_panel_h_model: Rc<VecModel<f32>> = Rc::new(VecModel::from(
        (0..num_left_ext).map(|i| {
            saved_left_h.get(i).copied().unwrap_or(DEFAULT_PLUGIN_PANEL_H)
        }).collect::<Vec<_>>()
    ));
    let plugin_images_model: Rc<VecModel<Image>> =
        Rc::new(VecModel::from(vec![Image::default(); num_left_ext]));
    let plugin_pixel_model: Rc<VecModel<bool>> = Rc::new(VecModel::from(
        sidebar.borrow().left_ext_plugins.iter().map(|p| p.kind == "pixel").collect::<Vec<_>>()
    ));

    ui.set_plugin_expanded(ModelRc::new(Rc::clone(&plugin_expanded_model)));
    ui.set_plugin_panel_h(ModelRc::new(Rc::clone(&plugin_panel_h_model)));
    ui.set_plugin_images(ModelRc::new(Rc::clone(&plugin_images_model)));
    ui.set_plugin_pixel(ModelRc::new(Rc::clone(&plugin_pixel_model)));

    // ── External plugin state models (right sidebar) ─────────────────────────
    let right_plugin_expanded_model: Rc<VecModel<bool>> =
        Rc::new(VecModel::from(vec![false; num_right_ext]));
    let right_plugin_panel_h_model: Rc<VecModel<f32>> = Rc::new(VecModel::from(
        (0..num_right_ext).map(|i| {
            saved_right_h.get(i).copied().unwrap_or(DEFAULT_PLUGIN_PANEL_H)
        }).collect::<Vec<_>>()
    ));
    let right_plugin_images_model: Rc<VecModel<Image>> =
        Rc::new(VecModel::from(vec![Image::default(); num_right_ext]));
    let right_plugin_pixel_model: Rc<VecModel<bool>> = Rc::new(VecModel::from(
        right_ext_plugins.iter().map(|p| p.kind == "pixel").collect::<Vec<_>>()
    ));

    ui.set_right_plugin_expanded(ModelRc::new(Rc::clone(&right_plugin_expanded_model)));
    ui.set_right_plugin_panel_h(ModelRc::new(Rc::clone(&right_plugin_panel_h_model)));
    ui.set_right_plugin_images(ModelRc::new(Rc::clone(&right_plugin_images_model)));
    ui.set_right_plugin_pixel(ModelRc::new(Rc::clone(&right_plugin_pixel_model)));

    // ── External plugin state models (top bar) ───────────────────────────────
    let top_plugin_images_model: Rc<VecModel<Image>> =
        Rc::new(VecModel::from(vec![Image::default(); num_top_ext]));
    let top_plugin_pixel_model: Rc<VecModel<bool>> = Rc::new(VecModel::from(
        top_ext_plugins.iter().map(|p| p.kind == "pixel").collect::<Vec<_>>()
    ));

    ui.set_top_plugin_images(ModelRc::new(Rc::clone(&top_plugin_images_model)));
    ui.set_top_plugin_pixel(ModelRc::new(Rc::clone(&top_plugin_pixel_model)));

    // ── Top-right / bottom-right / browser panel plugin UI setup ────────────
    let top_right_panel_w = if top_right_plugin.is_some() { config.top_right_panel_width } else { 0.0 };
    let bottom_right_panel_w = if bottom_right_plugin.is_some() { config.bottom_right_panel_width } else { 0.0 };
    let browser_panel_w = if browser_plugin.is_some() { config.browser_panel_width } else { 0.0 };
    ui.set_top_right_panel_width(top_right_panel_w);
    ui.set_bottom_right_panel_width(bottom_right_panel_w);
    ui.set_browser_panel_width(browser_panel_w);
    ui.set_md_panel_width(config.browser_panel_width);
    if let Some(ref p) = top_right_plugin {
        ui.set_top_right_plugin_icon(p.icon.as_str().into());
        ui.set_top_right_plugin_title(p.id.to_uppercase().as_str().into());
    }
    if let Some(ref p) = bottom_right_plugin {
        ui.set_bottom_right_plugin_icon(p.icon.as_str().into());
        ui.set_bottom_right_plugin_title(p.id.as_str().into());
    }

    // index → PixelPlugin for plugins with kind = "pixel" (left sidebar)
    let pixel_plugins: Rc<RefCell<std::collections::HashMap<usize, PixelPlugin>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    // index → PixelPlugin for right sidebar pixel plugins
    let right_pixel_plugins: Rc<RefCell<std::collections::HashMap<usize, PixelPlugin>>> =
        Rc::new(RefCell::new(std::collections::HashMap::new()));
    // PixelPlugin for the top-right panel when kind = "pixel"
    let top_right_pixel: Rc<RefCell<Option<PixelPlugin>>> = Rc::new(RefCell::new(None));
    // Pending clipboard paste result for top-right pixel plugin
    let top_right_paste_result: Rc<RefCell<Option<Arc<std::sync::Mutex<Option<Vec<u8>>>>>>> =
        Rc::new(RefCell::new(None));
    // PixelPlugin for the markdown preview panel.
    let md_pixel: Rc<RefCell<Option<PixelPlugin>>> = Rc::new(RefCell::new(None));
    // Width of the md preview panel (matches browser_panel_width default).
    let md_panel_width: f32 = config.browser_panel_width;
    // Background md-file detection result: background thread writes here, timer reads.
    // Contains (focused_node_id, Option<absolute_path>).
    let md_file_result: Arc<std::sync::Mutex<Option<(NodeId, Option<String>)>>> =
        Arc::new(std::sync::Mutex::new(None));
    // Last md file path known on the main thread; used to send to the plugin.
    let current_md_path: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    // Previous focused NodeId — used to clear the md button instantly on focus change.
    let md_prev_focused: Rc<std::cell::Cell<Option<NodeId>>> =
        Rc::new(std::cell::Cell::new(None));
    // Previous md panel open state — used to send file to plugin on first open.
    let md_prev_panel_open: Rc<std::cell::Cell<bool>> =
        Rc::new(std::cell::Cell::new(false));

    // Native browser panel (WKWebView embedded in NSWindow).
    let native_browser: Rc<RefCell<Option<browser::NativeBrowser>>> =
        Rc::new(RefCell::new(None));

    let pane_model = Rc::new(VecModel::<FlatPane>::from(vec![]));
    let div_model  = Rc::new(VecModel::<FlatDivider>::from(vec![]));
    ui.set_panes(ModelRc::new(Rc::clone(&pane_model)));
    ui.set_dividers(ModelRc::new(Rc::clone(&div_model)));

    let dividers_cache: Rc<RefCell<Vec<FlatDividerData>>> = Rc::new(RefCell::new(vec![]));
    let drag: Rc<RefCell<Option<DragState>>> = Rc::new(RefCell::new(None));

    // Image cache — id → most recent slint::Image (at physical pixel resolution)
    let images: Rc<RefCell<HashMap<NodeId, Image>>> = Rc::new(RefCell::new(HashMap::new()));
    let focused_id: Rc<RefCell<Option<NodeId>>> = Rc::new(RefCell::new(None));
    // Live pane titles — id → foreground process name or CWD basename.
    // Polled every ~1 s by the render timer and pushed to the pane model.
    let pane_titles: Rc<RefCell<HashMap<NodeId, String>>> = Rc::new(RefCell::new(HashMap::new()));
    let font_size: Rc<RefCell<f32>> = Rc::new(RefCell::new(default_font_size));

    // ── Active workspace tracking ────────────────────────────────────────────
    let active_project: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    // ── Text selection (for copy/paste) ──────────────────────────────────────
    let selection: Rc<RefCell<Option<Selection>>> = Rc::new(RefCell::new(None));
    // Double/triple-click detection, shared by every terminal-backed surface.
    let clicks: Rc<RefCell<text_select::ClickCounter>> = Rc::new(RefCell::new(Default::default()));

    // Keyboard-driven selection anchor. Set when Shift+Arrow starts; cleared
    // with the selection. The Selection's head tracks the moving end.
    let kbd_anchor: Rc<RefCell<Option<(usize, usize)>>> = Rc::new(RefCell::new(None));

    // ── Float plugin state ────────────────────────────────────────────────────
    let float_plugin: Rc<RefCell<Option<(usize, bool)>>> = // (index, is_right)
        Rc::new(RefCell::new(None));

    // Initial terminal is spawned lazily inside on_window_resized so we have
    // real PTY dimensions and can prepend the welcome banner before the shell prompt.
    let initial_spawned: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // One-shot flag: apply macOS title-bar fix (FSCVM + cover view) on first
    // on_window_resized, which is the earliest point window_handle() is valid.
    let titlebar_setup_done: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // Stores the cover NSView pointer (as usize) so on_window_resized can
    // hide it in fullscreen and show it in windowed mode.
    let titlebar_cover_ptr: Rc<std::cell::Cell<usize>> = Rc::new(std::cell::Cell::new(0));
    // Tracks whether the top-bar tasku overlay is currently open.
    // Used by on_window_resized to re-run tasku list after a resize.
    let tasku_open: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(false));
    // The currently active Tasku view filter (e.g. " --status todo", " --today").
    // Updated whenever the user clicks a filter button; used by Add/Edit/Delete
    // to return to the same view after the interactive command exits.
    let tasku_active_filter: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    // True until the user types anything in the root pane. While true, window
    // resize events re-center the welcome banner to match the new column count.
    let banner_active: Rc<std::cell::Cell<bool>> = Rc::new(std::cell::Cell::new(true));
    *focused_id.borrow_mut() = Some(tree.borrow().root);

    // Shared pending paste: key handler reads the clipboard on a background thread,
    // timer drains the result via try_lock. Avoids blocking the UI thread.
    let pending_paste: Rc<RefCell<Option<(NodeId, Arc<std::sync::Mutex<Option<Vec<u8>>>>)>>> =
        Rc::new(RefCell::new(None));

    // Background title poll result: background thread writes here, timer reads.
    let title_poll_result: Arc<std::sync::Mutex<Option<HashMap<NodeId, String>>>> =
        Arc::new(std::sync::Mutex::new(None));

    // ── Config hot-reload ────────────────────────────────────────────────────
    // Watches ~/.config/mado/ for changes to config.toml and projects.toml.
    // Watching the directory (not individual files) is required because most
    // editors write atomically: they write a temp file then rename it into
    // place, which removes the original inode. A file-specific watcher stops
    // firing after the first atomic save. A directory watcher sees all events
    // regardless of how the file was written.
    let (reload_tx, reload_rx) = std::sync::mpsc::channel::<()>();
    let (config_reload_tx, config_reload_rx) = std::sync::mpsc::channel::<()>();
    {
        use notify::{RecommendedWatcher, Watcher, RecursiveMode, EventKind};
        let cfg_dir = workspace::config_dir();
        let tx_projects = reload_tx;
        let tx_config   = config_reload_tx;
        match RecommendedWatcher::new(
            move |res: notify::Result<notify::Event>| {
                if let Ok(ev) = res {
                    if !matches!(ev.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                        return;
                    }
                    for path in &ev.paths {
                        match path.file_name().and_then(|n| n.to_str()) {
                            Some("projects.toml") => { let _ = tx_projects.send(()); }
                            Some("config.toml")   => { let _ = tx_config.send(()); }
                            _ => {}
                        }
                    }
                }
            },
            notify::Config::default(),
        ) {
            Ok(mut w) => {
                if let Err(e) = w.watch(&cfg_dir, RecursiveMode::NonRecursive) {
                    eprintln!("mado: config dir watcher error: {e}");
                }
                std::mem::forget(w);
            }
            Err(e) => eprintln!("mado: config dir watcher error: {e}"),
        }
    }

    // ── 60fps render timer ──────────────────────────────────────────────────
    // Uses set_row_data so PaneView instances (and their FocusScopes) are never
    // recreated — keyboard focus survives across frame updates.
    // Sidebar terminals are routed separately via their own set_*_terminal_image calls.
    {
        let registry = Rc::clone(&registry);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let selection = Rc::clone(&selection);
        let plugin_images_model = Rc::clone(&plugin_images_model);
        let right_plugin_images_model = Rc::clone(&right_plugin_images_model);
        let _top_plugin_images_model = Rc::clone(&top_plugin_images_model);
        let top_right_plugin_timer = top_right_plugin.clone();
        let bottom_right_plugin_timer = bottom_right_plugin.clone();
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let float_plugin = Rc::clone(&float_plugin);
        let pending_paste = Rc::clone(&pending_paste);
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let pane_titles_timer = Rc::clone(&pane_titles);
        let title_tick = Rc::new(std::cell::Cell::new(0u32));
        let top_right_paste_result = Rc::clone(&top_right_paste_result);
        let title_poll_result_timer = Arc::clone(&title_poll_result);
        let ui_weak = ui.as_weak();
        let reload_rx_timer = reload_rx;
        let config_reload_rx_timer = config_reload_rx;
        let project_paths_timer = Rc::clone(&project_paths);
        let runner_tasks_timer = Rc::clone(&runner_tasks);
        let deploy_commands_timer = Rc::clone(&deploy_commands);
        let browser_urls_timer = Rc::clone(&browser_urls);
        let active_project_timer = Rc::clone(&active_project);
        let code_to_name_timer = Rc::clone(&code_to_name);
        let tree_timer = Rc::clone(&tree);
        let div_model_timer = Rc::clone(&div_model);
        let dividers_cache_timer = Rc::clone(&dividers_cache);
        let font_size_timer = Rc::clone(&font_size);
        let loaded_theme_timer = Rc::clone(&loaded_theme);
        let runner_command_timer    = Rc::clone(&runner_command);
        let runner_is_running_timer = Rc::clone(&runner_is_running);
        let native_browser_timer    = Rc::clone(&native_browser);
        let md_pixel_timer          = Rc::clone(&md_pixel);
        let md_file_result_timer    = Arc::clone(&md_file_result);
        let current_md_path_timer   = Rc::clone(&current_md_path);
        let md_prev_focused_timer   = Rc::clone(&md_prev_focused);
        let md_prev_panel_open_timer = Rc::clone(&md_prev_panel_open);
        let tasku_top_bar_tick = Rc::new(std::cell::Cell::new(0u32));
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, std::time::Duration::from_millis(16), move || {
            // ── Display scale change (e.g. window moved to another monitor) ─
            // The window-resized handler does the actual work; re-run it.
            if let Some(ui) = ui_weak.upgrade() {
                if (ui.window().scale_factor() - scale.get()).abs() > 0.01 {
                    ui.invoke_window_resized(ui.get_window_w(), ui.get_window_h());
                }
            }

            // ── projects.toml hot-reload ─────────────────────────────────
            if reload_rx_timer.try_recv().is_ok() {
                // Drain any queued signals (debounce multiple save events)
                while reload_rx_timer.try_recv().is_ok() {}
                *project_paths_timer.borrow_mut() = workspace::load_project_paths();
                *runner_tasks_timer.borrow_mut()  = workspace::load_runner_tasks();
                *deploy_commands_timer.borrow_mut() = workspace::load_deploy_commands();
                *browser_urls_timer.borrow_mut() = workspace::load_browser_urls();
                if let (Some(ui), Some(code)) = (
                    ui_weak.upgrade(),
                    active_project_timer.borrow().clone(),
                ) {
                    let proj_name = code_to_name_timer.get(&code).map(|s| s.as_str());
                    let cmd = {
                        let tasks = runner_tasks_timer.borrow();
                        tasks.get(&code)
                            .or_else(|| proj_name.and_then(|n| tasks.get(n)))
                            .cloned()
                            .unwrap_or_default()
                    };
                    ui.set_runner_current_command(cmd.into());
                    let has_deploy = {
                        let deploys = deploy_commands_timer.borrow();
                        deploys.contains_key(&code)
                            || proj_name.map(|n| deploys.contains_key(n)).unwrap_or(false)
                    };
                    ui.set_runner_has_deploy(has_deploy);
                    let has_browser_url = {
                        let urls = browser_urls_timer.borrow();
                        urls.contains_key(&code)
                            || proj_name.map(|n| urls.contains_key(n)).unwrap_or(false)
                    };
                    ui.set_show_browser_globe(has_browser_url);
                    // Refresh workspace and priority panels (icons, new entries)
                    ui.invoke_workspace_refresh();
                }
            }

            // ── config.toml hot-reload ────────────────────────────────────
            // Reloads live-applicable settings. Plugins, shell, and tasku
            // position still require a restart.
            if config_reload_rx_timer.try_recv().is_ok() {
                while config_reload_rx_timer.try_recv().is_ok() {}
                let new_cfg = config::Config::load();
                if let Some(ui) = ui_weak.upgrade() {
                    // Theme
                    let new_theme = theme::Theme::load(&new_cfg.theme);
                    if new_cfg.theme_starship {
                        apply_starship_theme(&new_theme);
                    }
                    apply_theme(&ui, &new_theme, new_cfg.transparent_panes);
                    *loaded_theme_timer.borrow_mut() = new_theme;
                    // Sidebar / panel dimensions
                    ui.set_sidebar_width(new_cfg.sidebar_width);
                    ui.set_right_sidebar_width(new_cfg.right_sidebar_width);
                    ui.set_top_bar_height(new_cfg.top_bar_height);
                    ui.set_top_right_panel_width(new_cfg.top_right_panel_width);
                    ui.set_bottom_right_panel_width(new_cfg.bottom_right_panel_width);
                    ui.set_browser_panel_width(new_cfg.browser_panel_width);
                    ui.set_show_bottom_bar(new_cfg.show_bottom_bar);
                    // Font size
                    let new_fs = new_cfg.font_size;
                    if (new_fs - *font_size_timer.borrow()).abs() > 0.01 {
                        do_zoom(
                            &ui, new_fs,
                            &font_size_timer,
                            &registry,
                            &tree_timer,
                            &pane_model,
                            &images,
                            &focused_id,
                        );
                    }
                }
            }

            // ── Off-screen browser frames (Linux) ─────────────────────────
            #[cfg(not(target_os = "macos"))]
            if let Some(buf) = native_browser_timer.borrow().as_ref().and_then(|nb| nb.take_frame()) {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_browser_image(Image::from_rgba8(buf));
                }
            }

            // ── Runner exit detection ─────────────────────────────────────
            // Fire a notification when a task or deploy finishes naturally.
            // Skipped if runner_command is None (user stopped it manually).
            if let Some(is_deploy) = runner_command_timer.get() {
                let exited = registry.borrow().sessions.get(&RUNNER_ID)
                    .map(|s| s.exited.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(false);
                if exited {
                    let success = registry.borrow().sessions.get(&RUNNER_ID)
                        .map(|s| s.exit_success.load(std::sync::atomic::Ordering::Relaxed))
                        .unwrap_or(false);
                    let msg = if is_deploy {
                        if success { "Deploy succeeded" } else { "Deploy failed" }
                    } else {
                        if success { "Task finished" } else { "Task exited with errors" }
                    };
                    fire_notification("Mado", msg);
                    runner_command_timer.set(None);
                    runner_is_running_timer.set(false);
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_runner_is_running(false);
                    }
                }
            }

            let sel = {
                let s = selection.borrow();
                s.as_ref().map(|s| (s.pane_id, s.normalized()))
            };
            // Drain async paste (background thread reads the clipboard, stores result here).
            {
                let paste_ready: Option<(NodeId, Vec<u8>)> = {
                    let guard = pending_paste.borrow();
                    if let Some((paste_id, result)) = guard.as_ref() {
                        if let Ok(mut lock) = result.try_lock() {
                            lock.take().map(|data| (*paste_id, data))
                        } else { None }
                    } else { None }
                };
                if let Some((paste_id, mut data)) = paste_ready {
                    if data.ends_with(b"\r\n") { data.truncate(data.len() - 2); }
                    else if data.ends_with(b"\n") { data.truncate(data.len() - 1); }
                    if !data.is_empty() {
                        registry.borrow_mut().paste(paste_id, &data);
                    }
                    *pending_paste.borrow_mut() = None;
                }
            }

            // Play a sound for any pane that rang the bell while not focused.
            {
                let focused = *focused_id.borrow();
                let bells = registry.borrow_mut().drain_bells();
                for bell_id in bells {
                    if focused != Some(bell_id) {
                        let _ = std::process::Command::new("afplay")
                            .arg("/System/Library/Sounds/Glass.aiff")
                            .spawn();
                    }
                }
            }

            // Throttle the Tasku top-bar render to ~20 fps (every 3rd tick).
            // At 2× Retina the terminal buffer is ~5–16 MB; rendering every tick
            // at 60 fps burns 30–90% CPU. We skip render (but still consume dirty)
            // atomically inside drain_dirty to eliminate the PTY-thread race.
            //
            // Exception: bypass throttle for 500 ms after any write_key call so
            // interactive use (j/k navigation, 'a' add task, etc.) feels instant.
            let skip_render = {
                let tick = tasku_top_bar_tick.get().wrapping_add(1);
                tasku_top_bar_tick.set(tick);
                let should_throttle = tick % 3 != 0;
                if should_throttle {
                    // Check if the user typed something recently.
                    let recently_active = registry.borrow().sessions
                        .get(&SIDEBAR_TASKU_ID)
                        .map(|s| {
                            let last = s.last_input_ms.load(std::sync::atomic::Ordering::Relaxed);
                            if last == 0 { return false; }
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis() as u64;
                            now_ms.saturating_sub(last) < 500
                        })
                        .unwrap_or(false);
                    if recently_active { None } else { Some(SIDEBAR_TASKU_ID) }
                } else {
                    None
                }
            };

            let dirty_bufs = registry.borrow_mut().drain_dirty(sel, skip_render);

            let mut tasku_buf:       Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> = None;
            let mut runner_buf:      Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> = None;
            let mut top_right_buf:   Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> = None;
            let mut bottom_right_buf:Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> = None;
            let mut md_buf:          Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> = None;
            // plugin_index → pixel buffer for left external plugins
            let mut plugin_bufs: Vec<(usize, slint::SharedPixelBuffer<slint::Rgba8Pixel>)> = Vec::new();
            // plugin_index → pixel buffer for right external plugins
            let mut right_plugin_bufs: Vec<(usize, slint::SharedPixelBuffer<slint::Rgba8Pixel>)> = Vec::new();
            let mut pane_dirty_ids: Vec<NodeId> = Vec::new();
            let mut imgs = images.borrow_mut();

            for (id, buf) in dirty_bufs {
                if id == SIDEBAR_TASKU_ID {
                    tasku_buf = Some(buf);
                } else if id == RUNNER_ID {
                    runner_buf = Some(buf);
                } else if id < SIDEBAR_TASKU_ID && id > u32::MAX - 1 - num_left_ext as u32 {
                    // Left external plugin NodeId: u32::MAX - 1 - i
                    let i = (u32::MAX - 1 - id) as usize;
                    if i < num_left_ext {
                        plugin_bufs.push((i, buf));
                    }
                } else if num_right_ext > 0
                    && id <= u32::MAX / 2
                    && id >= u32::MAX / 2 - (num_right_ext as u32).saturating_sub(1)
                {
                    // Right external plugin NodeId: u32::MAX / 2 - i
                    let i = (u32::MAX / 2 - id) as usize;
                    if i < num_right_ext {
                        right_plugin_bufs.push((i, buf));
                    }
                } else if top_right_plugin_timer.is_some() && id == top_right_plugin_node_id(0) {
                    top_right_buf = Some(buf);
                } else if bottom_right_plugin_timer.is_some() && id == bottom_right_plugin_node_id(0) {
                    bottom_right_buf = Some(buf);
                } else {
                    pane_dirty_ids.push(id);
                    imgs.insert(id, Image::from_rgba8(buf));
                }
            }

            // Drain dirty pixel plugins + check for paste actions
            {
                let mut pp = pixel_plugins.borrow_mut();
                for (i, plugin) in pp.iter_mut() {
                    if plugin.dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Ok(guard) = plugin.image.lock() {
                            if let Some(ref buf) = *guard {
                                plugin_bufs.push((*i, buf.clone()));
                            }
                        }
                    }
                    if plugin.paste_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Some(paste_id) = *focused_id.borrow() {
                            let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                                Arc::new(std::sync::Mutex::new(None));
                            let result2 = Arc::clone(&result);
                            std::thread::spawn(move || {
                                if let Some(out) = clipboard::get_text() {
                                    *result2.lock().unwrap() = Some(out);
                                }
                            });
                            *pending_paste.borrow_mut() = Some((paste_id, result));
                        }
                    }
                    if let Ok(mut g) = plugin.notify_pending.lock() {
                        if let Some((title, msg)) = g.take() {
                            fire_notification(&title, &msg);
                        }
                    }
                    if let Ok(mut g) = plugin.navigate_pending.lock() {
                        if let Some((url, select)) = g.take() {
                            if let Some(ui) = ui_weak.upgrade() {
                                open_in_browser(&ui, native_browser_timer.borrow().as_ref(),
                                                &url, select.then_some((0, *i as i32)));
                            }
                        }
                    }
                    if plugin.browser_back_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_show_browser_panel(false);
                        }
                    }
                }
            }

            // Drain dirty right sidebar pixel plugins
            {
                let mut pp = right_pixel_plugins.borrow_mut();
                for (i, plugin) in pp.iter_mut() {
                    if plugin.dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Ok(guard) = plugin.image.lock() {
                            if let Some(ref buf) = *guard {
                                right_plugin_bufs.push((*i, buf.clone()));
                            }
                        }
                    }
                    if let Ok(mut g) = plugin.notify_pending.lock() {
                        if let Some((title, msg)) = g.take() {
                            fire_notification(&title, &msg);
                        }
                    }
                    if let Ok(mut g) = plugin.navigate_pending.lock() {
                        if let Some((url, select)) = g.take() {
                            if let Some(ui) = ui_weak.upgrade() {
                                open_in_browser(&ui, native_browser_timer.borrow().as_ref(),
                                                &url, select.then_some((1, *i as i32)));
                            }
                        }
                    }
                    if plugin.browser_back_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_show_browser_panel(false);
                        }
                    }
                }
            }

            // Drain dirty top-right pixel plugin
            {
                let mut trp = top_right_pixel.borrow_mut();
                if let Some(pp) = trp.as_mut() {
                    if pp.dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Ok(guard) = pp.image.lock() {
                            if let Some(ref buf) = *guard {
                                top_right_buf = Some(buf.clone());
                            }
                        }
                    }
                    if let Ok(mut g) = pp.notify_pending.lock() {
                        if let Some((title, msg)) = g.take() {
                            fire_notification(&title, &msg);
                        }
                    }
                    if let Ok(mut g) = pp.navigate_pending.lock() {
                        if let Some((url, select)) = g.take() {
                            if let Some(ui) = ui_weak.upgrade() {
                                open_in_browser(&ui, native_browser_timer.borrow().as_ref(),
                                                &url, select.then_some((-1, -1)));
                            }
                        }
                    }
                    if pp.browser_back_pending.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Some(nb) = native_browser_timer.borrow().as_ref() {
                            nb.go_back();
                        }
                    }
                }
            }
            // Drain top-right pixel plugin paste
            {
                let paste = top_right_paste_result.borrow();
                if let Some(arc) = paste.as_ref() {
                    let mut locked = arc.lock().unwrap();
                    if let Some(bytes) = locked.take() {
                        drop(locked);
                        drop(paste);
                        if let Ok(text) = String::from_utf8(bytes) {
                            if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                                pp.send_paste(&text);
                            }
                        }
                        *top_right_paste_result.borrow_mut() = None;
                    }
                }
            }
            // Drain dirty md preview pixel plugin
            {
                let mut mdp = md_pixel_timer.borrow_mut();
                if let Some(pp) = mdp.as_mut() {
                    if pp.dirty.swap(false, std::sync::atomic::Ordering::Relaxed) {
                        if let Ok(guard) = pp.image.lock() {
                            if let Some(ref buf) = *guard {
                                md_buf = Some(buf.clone());
                            }
                        }
                    }
                }
            }

            // ── Markdown preview: detect focused pane changes and consume background poll results ──
            {
                let focused = *focused_id.borrow();
                let prev = md_prev_focused_timer.get();

                // When the focused pane changes, clear the button immediately.
                // The background poll (~1 s) will restore it if the new pane has a .md file.
                if focused != prev {
                    md_prev_focused_timer.set(focused);
                    *current_md_path_timer.borrow_mut() = None;
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_show_md_button(false);
                        ui.set_show_md_panel(false);
                    }
                }

                // Consume background md-file detection result.
                if let Ok(mut guard) = md_file_result_timer.try_lock() {
                    if let Some((poll_id, md_path)) = guard.take() {
                        eprintln!("[md] poll result: pane={poll_id}, path={md_path:?}");
                        // Only apply if focus hasn't changed since the poll was started.
                        if focused == Some(poll_id) {
                            let is_md = md_path.is_some();
                            *current_md_path_timer.borrow_mut() = md_path;
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_show_md_button(is_md);
                                if !is_md {
                                    ui.set_show_md_panel(false);
                                }
                            }
                        }
                    }
                }

                // When the panel transitions from closed to open, send the current path
                // immediately (don't wait for the next background poll cycle).
                if let Some(ui) = ui_weak.upgrade() {
                    let panel_open = ui.get_show_md_panel();
                    let was_open = md_prev_panel_open_timer.get();
                    md_prev_panel_open_timer.set(panel_open);
                    if panel_open && !was_open {
                        let path_snapshot = current_md_path_timer.borrow().clone();
                        eprintln!("[md] panel opened: current_path={path_snapshot:?}, plugin_alive={}",
                            md_pixel_timer.borrow().is_some());
                        if let Some(path) = path_snapshot.as_ref() {
                            if let Some(pp) = md_pixel_timer.borrow_mut().as_mut() {
                                let msg = format!("{{\"type\":\"file\",\"path\":{}}}",
                                    serde_json::to_string(path).unwrap_or_default());
                                eprintln!("[md] sending to plugin: {msg}");
                                pp.send_event(&msg);
                            }
                        }
                    }
                }
            }

            // Flush pre-typed inject commands (internal timeout check, runs every tick).
            registry.borrow_mut().flush_injects();

            // Check sidebar terminal plugins for OSC 9001 open-file requests.
            // When a plugin writes ESC]9001;<path>BEL, split the focused pane
            // and open the file in the new pane with $EDITOR.
            {
                let all_plugin_ids: Vec<NodeId> = (0..num_left_ext)
                    .map(plugin_node_id)
                    .chain((0..num_right_ext).map(right_plugin_node_id))
                    .collect();
                let open_path = {
                    let reg = registry.borrow();
                    all_plugin_ids.iter().find_map(|&id| reg.take_open_file(id))
                };
                if let Some(path) = open_path {
                    if let Some(focused) = *focused_id.borrow() {
                        if let Some(ui) = ui_weak.upgrade() {
                            let result = tree_timer.borrow_mut()
                                .split(focused, SplitDir::Horizontal);
                            if let Some((relocated_id, new_id)) = result {
                                let w = ui.get_window_w();
                                let h = ui.get_window_h();
                                let panes = tree_timer.borrow().flatten(w, h);
                                let mut reg = registry.borrow_mut();
                                let source_cwd = reg.get_cwd(focused);
                                if let Some(sess) = reg.sessions.remove(&focused) {
                                    reg.sessions.insert(relocated_id, sess);
                                }
                                if let Some(p) = panes.iter().find(|p| p.id == new_id) {
                                    let (tw, th) = pane_term_size(p.width, p.height);
                        reg.spawn(new_id, tw, th, source_cwd.as_deref());
                                }
                                if let Some(p) = panes.iter().find(|p| p.id == relocated_id) {
                                    let (tw, th) = pane_term_size(p.width, p.height); reg.resize(relocated_id, tw, th);
                                }
                                let editor = std::env::var("VISUAL")
                                    .or_else(|_| std::env::var("EDITOR"))
                                    .unwrap_or_else(|_| "vi".into());
                                reg.queue_inject(new_id, format!("{} {}\n", editor, shlex_quote(&path)));
                                drop(reg);

                                if let Some(img) = imgs.remove(&focused) {
                                    imgs.insert(relocated_id, img);
                                }

                                *focused_id.borrow_mut() = Some(new_id);
                                let snapshot = imgs.clone();
                                drop(imgs);
                                full_push(&ui, &tree_timer.borrow(), &dividers_cache_timer,
                                          &pane_model, &div_model_timer,
                                          &snapshot, *focused_id.borrow(), None);
                                imgs = images.borrow_mut();
                            }
                        }
                    }
                }
            }

            // Apply title results from the most recent background poll.
            if let Ok(mut guard) = title_poll_result_timer.try_lock() {
                if let Some(new_titles) = guard.take() {
                    let mut titles = pane_titles_timer.borrow_mut();
                    let mut changed = false;
                    for (id, t) in &new_titles {
                        if titles.get(id).map(|s| s.as_str()).unwrap_or("") != t.as_str() {
                            titles.insert(*id, t.clone());
                            changed = true;
                        }
                    }
                    drop(titles);
                    if changed {
                        push_titles(&pane_model, &pane_titles_timer.borrow());
                    }
                }
            }

            // Kick off a background title poll every ~1 s (~60 ticks at 60 fps).
            // pgrep + ps are blocking — must not run on the UI thread.
            let tc = title_tick.get();
            title_tick.set(tc.wrapping_add(1));
            if tc % 60 == 0 {
                let inputs = registry.borrow().collect_title_inputs();
                let result = Arc::clone(&title_poll_result_timer);
                // Also kick off md-file detection for the focused pane.
                let focused_for_md = *focused_id.borrow();
                let (md_pid, md_cwd) = focused_for_md
                    .map(|fid| {
                        let reg = registry.borrow();
                        (reg.get_pid(fid), reg.get_cwd(fid))
                    })
                    .unwrap_or((None, None));
                let md_result = Arc::clone(&md_file_result_timer);
                std::thread::spawn(move || {
                    use crate::terminal::registry::{compute_pane_title, get_foreground_md_file};
                    let map: HashMap<NodeId, String> = inputs.into_iter()
                        .map(|(id, pid, cwd)| (id, compute_pane_title(pid, cwd)))
                        .collect();
                    *result.lock().unwrap() = Some(map);
                    if let Some(fid) = focused_for_md {
                        let md_path = get_foreground_md_file(md_pid, md_cwd);
                        *md_result.lock().unwrap() = Some((fid, md_path));
                    }
                });
            }

            // Focus is restored to Slint once in on_browser_visible_changed and
            // in NativeBrowser::new — we do NOT restore it on every render tick
            // because doing so immediately steals focus back from WKWebView
            // whenever the user clicks the nav-bar URL input or page content.

            if pane_dirty_ids.is_empty() && tasku_buf.is_none() && runner_buf.is_none()
                && plugin_bufs.is_empty() && right_plugin_bufs.is_empty()
                && top_right_buf.is_none() && bottom_right_buf.is_none()
                && md_buf.is_none()
            {
                return;
            }

            if !pane_dirty_ids.is_empty() {
                push_images(&pane_model, &imgs, *focused_id.borrow(), Some(&pane_dirty_ids));
            }

            if tasku_buf.is_some() || runner_buf.is_some()
                || !plugin_bufs.is_empty() || !right_plugin_bufs.is_empty()
                || top_right_buf.is_some() || bottom_right_buf.is_some()
                || md_buf.is_some()
            {
                if let Some(ui) = ui_weak.upgrade() {
                    if let Some(buf) = tasku_buf {
                        ui.set_tasku_terminal_image(Image::from_rgba8(buf));
                    }
                    if let Some(buf) = runner_buf {
                        ui.set_runner_terminal_image(Image::from_rgba8(buf));
                    }
                    if let Some(buf) = top_right_buf {
                        ui.set_top_right_plugin_image(Image::from_rgba8(buf));
                    }
                    if let Some(buf) = bottom_right_buf {
                        ui.set_bottom_right_plugin_image(Image::from_rgba8(buf));
                    }
                    if let Some(buf) = md_buf {
                        ui.set_md_plugin_image(Image::from_rgba8(buf));
                    }
                    for (i, buf) in plugin_bufs {
                        let img = Image::from_rgba8(buf);
                        // Also route to float overlay if this plugin is floated
                        if float_plugin.borrow().as_ref() == Some(&(i, false)) {
                            ui.set_float_plugin_image(img.clone());
                        }
                        plugin_images_model.set_row_data(i, img);
                    }
                    for (i, buf) in right_plugin_bufs {
                        let img = Image::from_rgba8(buf);
                        if float_plugin.borrow().as_ref() == Some(&(i, true)) {
                            ui.set_float_plugin_image(img.clone());
                        }
                        right_plugin_images_model.set_row_data(i, img);
                    }
                }
            }
        });
        std::mem::forget(timer);
    }

    // ── Overlay: press ──────────────────────────────────────────────────────
    ui.on_overlay_press({
        let drag = Rc::clone(&drag);
        let dividers_cache = Rc::clone(&dividers_cache);
        let div_model = Rc::clone(&div_model);
        let ui_weak = ui.as_weak();
        move |x, y| {
            let dividers = dividers_cache.borrow();
            if let Some(idx) = hit_test(x, y, &dividers) {
                let d = &dividers[idx];
                *drag.borrow_mut() = Some(DragState {
                    split_id: d.split_id,
                    start_ratio: d.current_ratio,
                    start_x: x,
                    start_y: y,
                    split_size: d.split_size,
                    is_vertical: d.dir == SplitDir::Vertical,
                });
                let active_dividers = make_dividers(&dividers, Some(d.split_id));
                div_model.set_vec(active_dividers);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_is_dragging(true);
                    ui.set_near_v_div(d.dir == SplitDir::Vertical);
                    ui.set_near_h_div(d.dir == SplitDir::Horizontal);
                }
            }
        }
    });

    // ── Overlay: move ───────────────────────────────────────────────────────
    ui.on_overlay_move({
        let drag = Rc::clone(&drag);
        let tree = Rc::clone(&tree);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let registry = Rc::clone(&registry);
        let ui_weak = ui.as_weak();
        move |x, y| {
            let state = drag.borrow().clone();
            if let Some(state) = state {
                let delta = if state.is_vertical { y - state.start_y } else { x - state.start_x };
                let new_ratio = state.start_ratio + delta / state.split_size;
                tree.borrow_mut().set_ratio(state.split_id, new_ratio);
                if let Some(ui) = ui_weak.upgrade() {
                    let w = ui.get_window_w();
                    let h = ui.get_window_h();
                    let panes = tree.borrow().flatten(w, h);
                    let mut reg = registry.borrow_mut();
                    for p in &panes {
                        reg.resize(p.id, pane_term_size(p.width, p.height).0, pane_term_size(p.width, p.height).1);
                    }
                    drop(reg);
                    full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                              &images.borrow(), *focused_id.borrow(), Some(state.split_id));
                }
            }
        }
    });

    // ── Overlay: release ────────────────────────────────────────────────────
    ui.on_overlay_release({
        let drag = Rc::clone(&drag);
        let dividers_cache = Rc::clone(&dividers_cache);
        let div_model = Rc::clone(&div_model);
        let ui_weak = ui.as_weak();
        move || {
            *drag.borrow_mut() = None;
            let dividers = dividers_cache.borrow();
            div_model.set_vec(make_dividers(&dividers, None));
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_is_dragging(false);
                ui.set_near_h_div(false);
                ui.set_near_v_div(false);
            }
        }
    });

    // ── Overlay: hover ──────────────────────────────────────────────────────
    ui.on_overlay_hover({
        let dividers_cache = Rc::clone(&dividers_cache);
        let ui_weak = ui.as_weak();
        move |x, y| {
            if let Some(ui) = ui_weak.upgrade() {
                let dividers = dividers_cache.borrow();
                match hit_test(x, y, &dividers) {
                    Some(idx) => {
                        let d = &dividers[idx];
                        ui.set_near_h_div(d.dir == SplitDir::Horizontal);
                        ui.set_near_v_div(d.dir == SplitDir::Vertical);
                    }
                    None => {
                        ui.set_near_h_div(false);
                        ui.set_near_v_div(false);
                    }
                }
            }
        }
    });

    // ── Split ───────────────────────────────────────────────────────────────
    ui.on_split_pane({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move |id, horizontal| {
            let dir = if horizontal { SplitDir::Horizontal } else { SplitDir::Vertical };
            let result = tree.borrow_mut().split(id as u32, dir);
            if let Some(ui) = ui_weak.upgrade() {
                if let Some((relocated_id, new_id)) = result {
                    let w = ui.get_window_w();
                    let h = ui.get_window_h();
                    let panes = tree.borrow().flatten(w, h);

                    let mut reg = registry.borrow_mut();
                    // Inherit cwd from the pane being split
                    let source_cwd = reg.get_cwd(id as NodeId);
                    if let Some(sess) = reg.sessions.remove(&(id as NodeId)) {
                        reg.sessions.insert(relocated_id, sess);
                    }
                    let new_pane = panes.iter().find(|p| p.id == new_id);
                    if let Some(p) = new_pane {
                        let (tw, th) = pane_term_size(p.width, p.height);
                        reg.spawn(new_id, tw, th, source_cwd.as_deref());
                    }
                    let relocated_pane = panes.iter().find(|p| p.id == relocated_id);
                    if let Some(p) = relocated_pane {
                        let (tw, th) = pane_term_size(p.width, p.height); reg.resize(relocated_id, tw, th);
                    }
                    drop(reg);

                    let mut imgs = images.borrow_mut();
                    if let Some(img) = imgs.remove(&(id as NodeId)) {
                        imgs.insert(relocated_id, img);
                    }
                    drop(imgs);

                    *focused_id.borrow_mut() = Some(new_id);
                }
                full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                          &images.borrow(), *focused_id.borrow(), None);
            }
        }
    });

    // ── Close ───────────────────────────────────────────────────────────────
    ui.on_close_pane({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move |id| {
            // Never close the last pane — always keep at least one open.
            if tree.borrow().leaf_ids().len() <= 1 { return; }

            registry.borrow_mut().remove(id as NodeId);
            images.borrow_mut().remove(&(id as NodeId));
            let remap = tree.borrow_mut().close(id as u32);

            // When a leaf sibling is promoted into the parent slot its node ID
            // changes.  Remap the images and PTY session to the new key so the
            // surviving pane keeps its content.
            let new_focus = if let Some((old_id, new_id)) = remap {
                // Extract first so the RefMut is dropped before the next borrow.
                let img = images.borrow_mut().remove(&old_id);
                if let Some(img) = img {
                    images.borrow_mut().insert(new_id, img);
                }
                registry.borrow_mut().remap_id(old_id, new_id);
                Some(new_id)
            } else {
                tree.borrow().leaf_ids().first().copied()
            };
            *focused_id.borrow_mut() = new_focus;

            if let Some(ui) = ui_weak.upgrade() {
                // Resize every surviving pane's PTY to its new geometry.
                // Without this the terminal renders at the old (split) size and
                // the image gets stretched, making text appear giant.
                let w = ui.get_window_w();
                let h = ui.get_window_h();
                let panes = tree.borrow().flatten(w, h);
                let mut reg = registry.borrow_mut();
                for p in &panes {
                    let (tw, th) = pane_term_size(p.width, p.height); reg.resize(p.id, tw, th);
                }
                drop(reg);

                full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                          &images.borrow(), *focused_id.borrow(), None);
            }
        }
    });

    // ── Key input ───────────────────────────────────────────────────────────
    ui.on_pane_key_input({
        let registry = Rc::clone(&registry);
        let focused_id = Rc::clone(&focused_id);
        let font_size = Rc::clone(&font_size);
        let tree = Rc::clone(&tree);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        let selection = Rc::clone(&selection);
        let kbd_anchor = Rc::clone(&kbd_anchor);
        let pending_paste = Rc::clone(&pending_paste);
        let banner_active = Rc::clone(&banner_active);
        let ui_weak = ui.as_weak();
        move |id, text, ctrl, meta, alt, shift| {
            if *focused_id.borrow() != Some(id as NodeId) { return; }

            let t = text.as_str();
            let has_sel = {
                let sel = selection.borrow();
                sel.as_ref().map_or(false, |s| !s.is_empty() && s.pane_id == id as NodeId)
            };

            // Clear active selection on regular keystrokes (before acting on the key).
            if keys::should_clear_selection(t, ctrl, meta, shift) {
                *kbd_anchor.borrow_mut() = None;
                let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                *selection.borrow_mut() = None;
                if let Some(sid) = prev_id {
                    registry.borrow().mark_dirty(sid);
                }
            }

            match keys::classify_key(t, ctrl, meta, alt, shift, has_sel) {
                keys::KeyAction::CopySelection => {
                    let norm = {
                        let sel = selection.borrow();
                        sel.as_ref().unwrap().normalized()
                    };
                    let copied = registry.borrow().get_selection_text(id as NodeId, norm);
                    if !copied.is_empty() {
                        clipboard::set_text(&copied);
                    }
                    let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                    *selection.borrow_mut() = None;
                    if let Some(sid) = prev_id {
                        registry.borrow().mark_dirty(sid);
                    }
                }
                keys::KeyAction::Nothing => {}
                keys::KeyAction::Paste => {
                    let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                        Arc::new(std::sync::Mutex::new(None));
                    let result2 = Arc::clone(&result);
                    std::thread::spawn(move || {
                        if let Some(out) = clipboard::get_text() {
                            *result2.lock().unwrap() = Some(out);
                        }
                    });
                    *pending_paste.borrow_mut() = Some((id as NodeId, result));
                }
                keys::KeyAction::ZoomIn => {
                    let new_size = (*font_size.borrow() + 1.0).min(40.0);
                    if let Some(ui) = ui_weak.upgrade() {
                        do_zoom(&ui, new_size, &font_size, &registry, &tree,
                                &pane_model, &images, &focused_id);
                    }
                }
                keys::KeyAction::ZoomOut => {
                    let new_size = (*font_size.borrow() - 1.0).max(7.0);
                    if let Some(ui) = ui_weak.upgrade() {
                        do_zoom(&ui, new_size, &font_size, &registry, &tree,
                                &pane_model, &images, &focused_id);
                    }
                }
                keys::KeyAction::ZoomReset => {
                    if let Some(ui) = ui_weak.upgrade() {
                        do_zoom(&ui, default_font_size, &font_size, &registry, &tree,
                                &pane_model, &images, &focused_id);
                    }
                }
                keys::KeyAction::ArrowSeq(seq) => {
                    registry.borrow_mut().write_key(id as NodeId, &seq);
                }
                keys::KeyAction::ShiftArrow { dcol, drow, seq } => {
                    let info = registry.borrow().cursor_info(id as NodeId);
                    if let Some((cur_col, cur_row, cols, rows, in_alt)) = info {
                        if in_alt {
                            // Alt screen (nvim/helix): let the app handle selection.
                            registry.borrow_mut().write_key(id as NodeId, &seq);
                        } else {
                            // Normal shell: drive Mado's own selection.
                            let anchor = {
                                let mut a = kbd_anchor.borrow_mut();
                                if a.is_none() {
                                    *a = Some((cur_col, cur_row));
                                }
                                a.unwrap()
                            };
                            // The selection head tracks the moving end.
                            let prev_head = selection.borrow()
                                .as_ref()
                                .filter(|s| s.pane_id == id as NodeId)
                                .map(|s| s.head)
                                .unwrap_or((cur_col, cur_row));
                            let new_col = (prev_head.0 as i32 + dcol as i32)
                                .clamp(0, cols as i32 - 1) as usize;
                            let new_row = (prev_head.1 as i32 + drow as i32)
                                .clamp(0, rows as i32 - 1) as usize;
                            *selection.borrow_mut() = Some(Selection {
                                pane_id: id as NodeId,
                                anchor,
                                head: (new_col, new_row),
                            });
                            registry.borrow().mark_dirty(id as NodeId);
                        }
                    }
                }
                keys::KeyAction::SelectToLineEdge { to_end, seq } => {
                    let info = registry.borrow().cursor_info(id as NodeId);
                    if let Some((_, _, _, _, true)) = info {
                        // Alt screen (nvim/helix): let the app handle selection.
                        registry.borrow_mut().write_key(id as NodeId, &seq);
                    } else if let Some((cur_col, cur_row, cols, _rows, _in_alt)) = info {
                        let anchor = {
                            let mut a = kbd_anchor.borrow_mut();
                            if a.is_none() { *a = Some((cur_col, cur_row)); }
                            a.unwrap()
                        };
                        let head_col = if to_end { cols.saturating_sub(1) } else { 0 };
                        *selection.borrow_mut() = Some(Selection {
                            pane_id: id as NodeId,
                            anchor,
                            head: (head_col, cur_row),
                        });
                        registry.borrow().mark_dirty(id as NodeId);
                    }
                }
                action @ (keys::KeyAction::SelectAll | keys::KeyAction::SelectLine) => {
                    *kbd_anchor.borrow_mut() = None;
                    apply_select_action(&action, &registry.borrow(), &selection, id as NodeId);
                }
                keys::KeyAction::ModifierOnly => {}
                keys::KeyAction::Forward(bytes) => {
                    banner_active.set(false);
                    registry.borrow_mut().write_key(id as NodeId, &bytes);
                }
            }
        }
    });

    // ── Focus request ───────────────────────────────────────────────────────
    ui.on_pane_focus_request({
        let focused_id = Rc::clone(&focused_id);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        move |id| {
            *focused_id.borrow_mut() = Some(id as NodeId);
            push_images(&pane_model, &images.borrow(), Some(id as NodeId), None);
        }
    });

    // ── Directional focus (keyboard shortcuts) ───────────────────────────────
    ui.on_pane_focus_neighbor({
        let tree       = Rc::clone(&tree);
        let focused_id = Rc::clone(&focused_id);
        let pane_model = Rc::clone(&pane_model);
        let images     = Rc::clone(&images);
        let ui_weak    = ui.as_weak();
        move |id, dir| {
            let nav = match dir {
                0 => NavDir::Left,
                1 => NavDir::Right,
                2 => NavDir::Up,
                _ => NavDir::Down,
            };
            if let Some(ui) = ui_weak.upgrade() {
                let w = ui.get_window_w();
                let h = ui.get_window_h();
                if let Some(neighbor) = tree.borrow().neighbor(id as NodeId, nav, w, h) {
                    *focused_id.borrow_mut() = Some(neighbor);
                    push_images(&pane_model, &images.borrow(), Some(neighbor), None);
                } else if dir == 1 && ui.get_show_browser_panel() {
                    // Rightmost pane → the browser panel sits to its right.
                    select_browser(&ui, -1, -1);
                }
            }
        }
    });

    // ── Pane scroll ──────────────────────────────────────────────────────────
    ui.on_pane_scroll({
        let registry  = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        move |id, delta| {
            let id = id as NodeId;
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(id).or_insert(0.0);
            *entry += delta * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(id, rows);
            }
        }
    });

    // ── Mouse selection ──────────────────────────────────────────────────────
    ui.on_pane_mouse_pressed({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        let clicks = Rc::clone(&clicks);
        move |pane_id, x, y| {
            let id = pane_id as NodeId;
            let reg = registry.borrow();
            let cell = px_to_cell(x, y, &reg);
            let n = clicks.borrow_mut().press(std::time::Instant::now(), id as u64, cell);
            *selection.borrow_mut() = Some(click_selection(&reg, id, cell, n));
            drop(reg);
            registry.borrow().mark_dirty(id);
        }
    });

    ui.on_pane_mouse_moved({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move |pane_id, x, y| {
            let id = pane_id as NodeId;
            let mut sel = selection.borrow_mut();
            if let Some(ref mut s) = *sel {
                if s.pane_id == id {
                    s.head = px_to_cell(x, y, &registry.borrow());
                    drop(sel);
                    registry.borrow().mark_dirty(id);
                }
            }
        }
    });

    ui.on_pane_mouse_released({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move |pane_id| {
            let id = pane_id as NodeId;
            let mut sel = selection.borrow_mut();
            let mut drag_end = None;
            if let Some(ref s) = *sel {
                if s.pane_id == id && s.is_empty() {
                    // Plain click — no drag, clear the zero-width selection.
                    *sel = None;
                    drop(sel);
                    registry.borrow().mark_dirty(id);
                    return;
                }
                if s.pane_id == id {
                    drag_end = Some(s.normalized());
                }
            }
            drop(sel);
            if let Some(norm) = drag_end {
                copy_on_select(&registry.borrow(), id, norm);
            }
        }
    });

    // ── Window resize + initial spawn ────────────────────────────────────────
    ui.on_window_resized({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let initial_spawned = Rc::clone(&initial_spawned);
        let titlebar_setup_done = Rc::clone(&titlebar_setup_done);
        let titlebar_cover_ptr = Rc::clone(&titlebar_cover_ptr);
        let banner_active = Rc::clone(&banner_active);
        let loaded_theme = Rc::clone(&loaded_theme);
        let active_project_resize = Rc::clone(&active_project);
        let code_to_name_resize = Rc::clone(&code_to_name);
        let tasku_active_filter_resize = Rc::clone(&tasku_active_filter);
        let top_right_plugin_resize = top_right_plugin.clone();
        let bottom_right_plugin_resize = bottom_right_plugin.clone();
        let top_right_pixel_resize = Rc::clone(&top_right_pixel);
        let md_pixel_resize = Rc::clone(&md_pixel);
        let browser_plugin_resize = browser_plugin.clone();
        let native_browser_resize = Rc::clone(&native_browser);
        let tasku_open_resize = Rc::clone(&tasku_open);
        let ui_weak = ui.as_weak();
        let default_project = default_project.clone();
        let last_size: Rc<RefCell<(f32, f32)>> = Rc::new(RefCell::new((0.0, 0.0)));
        move |w, h| {
            // ── Display scale ────────────────────────────────────────────────
            // Pick up the real scale factor (first resize after the window
            // appears) or a change (window moved to another display): rebuild
            // the font and force the full re-layout below, even though the
            // logical size may not have changed.
            let new_scale = ui_weak.upgrade()
                .map(|ui| ui.window().scale_factor())
                .unwrap_or(scale.get());
            if (new_scale - scale.get()).abs() > 0.01 {
                eprintln!("mado: display scale factor = {new_scale}");
                scale.set(new_scale);
                registry.borrow_mut().set_scale(new_scale);
                if let Some(nb) = native_browser_resize.borrow().as_ref() {
                    nb.set_scale(new_scale);
                }
                *last_size.borrow_mut() = (0.0, 0.0);
                images.borrow_mut().clear();
                if initial_spawned.get() {
                    // Sidebar panels are sized by their own handlers; run them
                    // once this handler has released its borrows.
                    let ui_weak = ui_weak.clone();
                    let sidebar = Rc::clone(&sidebar);
                    Timer::single_shot(std::time::Duration::from_millis(0), move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            let (left_w, right_w) = {
                                let s = sidebar.borrow();
                                (s.width, s.right_width)
                            };
                            ui.invoke_sidebar_width_changed(left_w);
                            ui.invoke_right_sidebar_width_changed(right_w);
                        }
                    });
                }
            }

            // ── One-time macOS title-bar setup ───────────────────────────────
            // window_handle() is only valid once the event loop is running.
            // This is the earliest safe point to run ObjC window modifications.
            #[cfg(target_os = "macos")]
            if !titlebar_setup_done.get() {
                if let Some(ui_tb) = ui_weak.upgrade() {
                    let did_setup = ui_tb.window().with_winit_window(|win| {
                        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                        if let Ok(handle) = win.window_handle() {
                            if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                                use objc2::encode::{Encode, Encoding, RefEncode};
                                use objc2::runtime::{AnyClass, AnyObject};

                                #[repr(C)] #[derive(Copy,Clone)]
                                struct P { x: f64, y: f64 }
                                unsafe impl Encode for P { const ENCODING: Encoding = Encoding::Struct("CGPoint",&[f64::ENCODING,f64::ENCODING]); }
                                unsafe impl RefEncode for P { const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING); }
                                #[repr(C)] #[derive(Copy,Clone)]
                                struct Sz { width: f64, height: f64 }
                                unsafe impl Encode for Sz { const ENCODING: Encoding = Encoding::Struct("CGSize",&[f64::ENCODING,f64::ENCODING]); }
                                unsafe impl RefEncode for Sz { const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING); }
                                #[repr(C)] #[derive(Copy,Clone)]
                                struct Rect { origin: P, size: Sz }
                                unsafe impl Encode for Rect { const ENCODING: Encoding = Encoding::Struct("CGRect",&[P::ENCODING,Sz::ENCODING]); }
                                unsafe impl RefEncode for Rect { const ENCODING_REF: Encoding = Encoding::Pointer(&Self::ENCODING); }

                                unsafe {
                                    let ns_view = h.ns_view.as_ptr() as *mut AnyObject;
                                    let ns_window: *mut AnyObject =
                                        objc2::msg_send![ns_view, window];

                                    // Hide the window title text (keep traffic lights).
                                    // NSWindowTitleVisibility = NSInteger → isize; Hidden = 1
                                    let _: () = objc2::msg_send![ns_window, setTitleVisibility: 1isize];

                                    // Measure title bar height via close button container.
                                    let close_btn: *mut AnyObject = objc2::msg_send![ns_window, standardWindowButton: 0usize];
                                    let title_h: f64 = if !close_btn.is_null() {
                                        let container: *mut AnyObject = objc2::msg_send![close_btn, superview];
                                        if !container.is_null() {
                                            let f: Rect = objc2::msg_send![container, frame];
                                            if f.size.height > 4.0 { f.size.height } else { 28.0 }
                                        } else { 28.0 }
                                    } else { 28.0 };

                                    // Place the cover in NSThemeFrame (the parent of Slint's
                                    // contentView) at the title bar zone. This blocks CGS blur
                                    // for the full title bar width without requiring FSCVM or
                                    // touching Slint's layout at all.
                                    let frame_view: *mut AnyObject = objc2::msg_send![ns_view, superview];
                                    if frame_view.is_null() { return; }

                                    let tf_bounds: Rect = objc2::msg_send![frame_view, bounds];
                                    let tf_flipped: bool = objc2::msg_send![frame_view, isFlipped];

                                    // In non-flipped AppKit coords y=0 is bottom; title bar is at top.
                                    let cover_y = if tf_flipped { 0.0 } else { tf_bounds.size.height - title_h };

                                    let cover_frame = Rect {
                                        origin: P  { x: 0.0, y: cover_y },
                                        size:   Sz { width: tf_bounds.size.width, height: title_h },
                                    };

                                    let vcls = AnyClass::get("NSView").expect("NSView");
                                    let v: *mut AnyObject = objc2::msg_send![vcls, alloc];
                                    let cover: *mut AnyObject = objc2::msg_send![v, initWithFrame: cover_frame];
                                    if cover.is_null() {
                                        eprintln!("mado: titlebar cover initWithFrame returned nil");
                                        return;
                                    }
                                    let _: () = objc2::msg_send![cover, setWantsLayer: true];
                                    // NSViewWidthSizable | NSViewMinYMargin (non-flipped: pin to top)
                                    // NSViewWidthSizable | NSViewMaxYMargin (flipped: pin to top)
                                    let mask: usize = if tf_flipped {
                                        (1 << 1) | (1 << 5)
                                    } else {
                                        (1 << 1) | (1 << 3)
                                    };
                                    let _: () = objc2::msg_send![cover, setAutoresizingMask: mask];
                                    // Insert the cover just above Slint's content view, not
                                    // above everything — this keeps it below the native title-bar
                                    // controls (_NSTitlebarContainerView / traffic lights) so they
                                    // are never accidentally obscured.
                                    let _: () = objc2::msg_send![frame_view, addSubview: cover positioned: 1isize relativeTo: ns_view];
                                    titlebar_cover_ptr.set(cover as usize);

                                    // 4. Paint the layer with card_bg.
                                    // CGColorRef has ObjC encoding ^{CGColor=}. Declare a proper
                                    // opaque type so msg_send! passes the right type code.
                                    // We bypass NSColor.CGColor (which returns '@' not '^{CGColor=}')
                                    // and call CGColorCreateSRGB directly from CoreGraphics.
                                    #[repr(C)]
                                    struct CGColorOpaque([u8; 0]);
                                    unsafe impl Encode for CGColorOpaque {
                                        const ENCODING: Encoding =
                                            Encoding::Struct("CGColor", &[]);
                                    }
                                    unsafe impl RefEncode for CGColorOpaque {
                                        const ENCODING_REF: Encoding =
                                            Encoding::Pointer(&Self::ENCODING);
                                    }
                                    unsafe extern "C" {
                                        fn CGColorCreateSRGB(r: f64, g: f64, b: f64, a: f64)
                                            -> *mut CGColorOpaque;
                                        fn CFRelease(cf: *const std::ffi::c_void);
                                    }

                                    let [r, g, b] = loaded_theme.borrow().card_bg;
                                    let layer: *mut AnyObject = objc2::msg_send![cover, layer];
                                    if !layer.is_null() {
                                        let cg = CGColorCreateSRGB(
                                            r as f64 / 255.0,
                                            g as f64 / 255.0,
                                            b as f64 / 255.0,
                                            1.0_f64,
                                        );
                                        if !cg.is_null() {
                                            let _: () = objc2::msg_send![layer, setBackgroundColor: cg];
                                            CFRelease(cg as *const _);
                                        }
                                    }
                                }
                            }
                        }
                    });
                    if did_setup.is_some() {
                        titlebar_setup_done.set(true);
                    }
                }
            }

            // Linux: remove system title bar on first resize (earliest safe point).
            #[cfg(not(target_os = "macos"))]
            if !titlebar_setup_done.get() {
                if let Some(ui_tb) = ui_weak.upgrade() {
                    ui_tb.window().with_winit_window(|w| { w.set_decorations(false); });
                    titlebar_setup_done.set(true);
                }
            }

            // Hide the title-bar cover in fullscreen (NSThemeFrame fills the screen,
            // so the cover would sit over the TopBar). Show it again in windowed mode.
            #[cfg(target_os = "macos")]
            {
                let cover_raw = titlebar_cover_ptr.get();
                if cover_raw != 0 {
                    if let Some(ui_tc) = ui_weak.upgrade() {
                        ui_tc.window().with_winit_window(|win| {
                            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                            if let Ok(handle) = win.window_handle() {
                                if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                                    use objc2::runtime::AnyObject;
                                    unsafe {
                                        let ns_view = h.ns_view.as_ptr() as *mut AnyObject;
                                        let ns_window: *mut AnyObject =
                                            objc2::msg_send![ns_view, window];
                                        let style: usize =
                                            objc2::msg_send![ns_window, styleMask];
                                        // NSWindowStyleMaskFullScreen = 1 << 14
                                        let is_fullscreen = (style & (1 << 14)) != 0;
                                        let cover = cover_raw as *mut AnyObject;
                                        let _: () = objc2::msg_send![cover, setHidden: is_fullscreen];
                                    }
                                }
                            }
                        });
                    }
                }
            }

            let (lw, lh) = *last_size.borrow();
            if (w - lw).abs() > 0.5 || (h - lh).abs() > 0.5 {
                *last_size.borrow_mut() = (w, h);
                let panes = tree.borrow().flatten(w, h);
                let mut reg = registry.borrow_mut();

                // Tasku top-bar sizing: overlay covers full window width and the
                // height below the 52px header (= terminal-area h, since the
                // VerticalLayout places them sequentially).
                let (tasku_pos, tasku_found) = {
                    let s = sidebar.borrow();
                    (s.tasku_position.clone(), s.tasku_path.is_some())
                };
                let tasku_in_top = tasku_pos == "top" && tasku_found;
                // overlay_w = full window width from Slint (accounts for icon-only sidebars).
                let overlay_w = ui_weak.upgrade()
                    .map(|ui| ui.get_overlay_total_w())
                    .unwrap_or(w + 300.0);
                // overlay_h = terminal-area height (window height minus 52px header)
                let overlay_h = h - 36.0;

                if !initial_spawned.get() && w > 50.0 && h > 50.0 {
                    initial_spawned.set(true);
                    if let Some(ref code) = default_project {
                        // Activate the default project instead of showing the welcome banner.
                        // Deferred via a 0ms timer so the registry borrow above is released first.
                        let code = code.clone();
                        let ui_weak2 = ui_weak.clone();
                        Timer::single_shot(std::time::Duration::from_millis(0), move || {
                            if let Some(ui) = ui_weak2.upgrade() {
                                ui.invoke_workspace_selected(code.into());
                            }
                        });
                    } else {
                        let root_id = tree.borrow().root;
                        if let Some(p) = panes.iter().find(|p| p.id == root_id) {
                            let (pane_w, pane_h) = pane_term_size(p.width, p.height);
                            let cols   = reg.logical_to_cols(pane_w);
                            let banner = welcome_banner(cols, &loaded_theme.borrow());
                            reg.spawn_with_banner(root_id, pane_w, pane_h, None, &banner);
                        }
                    }
                    if tasku_in_top {
                        let (term_w, term_h) = tasku_top_bar_size(overlay_w, overlay_h);
                        let term_w = term_w.min(reg.max_logical_w(TASKU_MAX_COLS));
                        reg.spawn(SIDEBAR_TASKU_ID, term_w, term_h, None);
                        let tasku_cols = reg.cols(SIDEBAR_TASKU_ID);
                        eprintln!("mado: tasku PTY spawned — overlay_w={overlay_w} term_w={term_w} cols={tasku_cols}");
                        let _ = std::fs::write(TASKU_COLS_FILE, tasku_cols.to_string());
                        reg.write_key(SIDEBAR_TASKU_ID,
                            format!("export MADO=1; export TASKU_SEL_FILE={TASKU_SEL_FILE}\n").as_bytes());
                        // Do NOT run tasku list here — the window may not yet be at its
                        // final size (e.g. fullscreen startup). tasku list is deferred to
                        // the first time the user opens the overlay (on_tasku_toggled).
                    }
                    // Spawn top-right panel plugin
                    if let Some(ref plugin) = top_right_plugin_resize {
                        let mut parts = plugin.command.split_whitespace();
                        let program = parts.next().unwrap_or("").to_string();
                        let args: Vec<String> = parts.map(|s| s.to_string()).collect();
                        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                        if plugin.kind == "pixel" {
                            let phys_w = ((top_right_panel_w - PANE_H_INSET as f32).max(10.0) * reg.scale) as u32;
                            let phys_h = ((h - 36.0).max(50.0) * reg.scale) as u32;
                            let fs_str = reg.font_size.to_string();
                            let sc_str = reg.scale.to_string();
                            if let Some(pp) = PixelPlugin::spawn(&program, &args_ref, phys_w, phys_h,
                                &[("MADO_FONT_SIZE", &fs_str), ("MADO_SCALE", &sc_str)]) {
                                *top_right_pixel_resize.borrow_mut() = Some(pp);
                            } else {
                                eprintln!("mado: failed to spawn top-right pixel plugin '{}'", plugin.id);
                            }
                        } else {
                            let plugin_id = plugin.id.clone();
                            reg.spawn_cmd(top_right_plugin_node_id(0), (top_right_panel_w - PANE_H_INSET as f32).max(10.0), h.max(50.0),
                                          &program, &args_ref, None,
                                          &[("MADO_PLUGIN_ID", &plugin_id)]);
                        }
                    }
                    // Spawn bottom-right panel plugin
                    if let Some(ref plugin) = bottom_right_plugin_resize {
                        let mut parts = plugin.command.split_whitespace();
                        let program = parts.next().unwrap_or("").to_string();
                        let args: Vec<String> = parts.map(|s| s.to_string()).collect();
                        let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                        let plugin_id = plugin.id.clone();
                        reg.spawn_cmd(bottom_right_plugin_node_id(0), bottom_right_panel_w, (h - 36.0).max(50.0),
                                      &program, &args_ref, None,
                                      &[("MADO_PLUGIN_ID", &plugin_id)]);
                    }
                    // Spawn markdown preview pixel plugin (hidden until toggled)
                    if md_pixel_resize.borrow().is_none() {
                        let phys_w = (md_panel_width * reg.scale) as u32;
                        let phys_h = ((h - 36.0).max(50.0) * reg.scale) as u32;
                        let md_bin = plugins_dir().join("mado-mdpreview");
                        let md_bin_str = md_bin.to_string_lossy().into_owned();
                        if let Some(pp) = PixelPlugin::spawn(
                            &md_bin_str, &[], phys_w, phys_h, &[],
                        ) {
                            *md_pixel_resize.borrow_mut() = Some(pp);
                        } else {
                            eprintln!("mado: failed to spawn mado-mdpreview — install it to ~/.config/mado/plugins/");
                        }
                    }

                    // Create native browser (hidden; shown on first toggle)
                    if browser_plugin_resize.is_some() {
                        // Linux: off-screen WebKitGTK helper drawn into the panel.
                        #[cfg(not(target_os = "macos"))]
                        {
                            let initial_url = browser_plugin_resize.as_ref()
                                .map(|p| p.command.as_str())
                                .filter(|s| s.starts_with("http"))
                                .unwrap_or(browser::DEFAULT_BROWSER_URL)
                                .to_string();
                            if let Some(nb) = browser::NativeBrowser::spawn(
                                &initial_url, browser_panel_w as f64, h as f64, reg.scale,
                            ) {
                                *native_browser_resize.borrow_mut() = Some(nb);
                            }
                        }
                        // macOS: WKWebView overlaid on the panel.
                        #[cfg(target_os = "macos")]
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.window().with_winit_window(|win| {
                                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                                if let Ok(handle) = win.window_handle() {
                                    if let RawWindowHandle::AppKit(appkit_h) = handle.as_raw() {
                                        let ns_view = appkit_h.ns_view.as_ptr()
                                            as *mut objc2::runtime::AnyObject;
                                        // Start with a placeholder frame; real frame is set
                                        // the first time the panel becomes visible.
                                        // NativeBrowser::new no longer pre-loads a URL —
                                        // load_url is called via MACT navigate actions only.
                                        if let Some(nb) = browser::NativeBrowser::new(
                                            ns_view, 0.0, 0.0,
                                            browser_panel_w as f64, h as f64,
                                        ) {
                                            *native_browser_resize.borrow_mut() = Some(nb);
                                        }
                                    }
                                }
                            });
                        }
                    }
                } else {
                    for p in &panes {
                        reg.resize(p.id, pane_term_size(p.width, p.height).0, pane_term_size(p.width, p.height).1);
                    }
                    // Re-center the welcome banner when the window is resized before
                    // the user has typed anything (e.g. going fullscreen on launch).
                    if banner_active.get() {
                        let root_id = tree.borrow().root;
                        if let Some(p) = panes.iter().find(|p| p.id == root_id) {
                            let pane_w = (p.width - PANE_H_INSET).max(10.0);
                            let cols   = reg.logical_to_cols(pane_w);
                            let banner = welcome_banner(cols, &loaded_theme.borrow());
                            reg.reinject_banner(root_id, &banner);
                        }
                    }
                    if tasku_in_top {
                        let (term_w, term_h) = tasku_top_bar_size(overlay_w, overlay_h);
                        let term_w = term_w.min(reg.max_logical_w(TASKU_MAX_COLS));
                        reg.resize(SIDEBAR_TASKU_ID, term_w, term_h);
                        let tasku_cols = reg.cols(SIDEBAR_TASKU_ID);
                        eprintln!("mado: tasku PTY resized — overlay_w={overlay_w} term_w={term_w} cols={tasku_cols}");
                        let _ = std::fs::write(TASKU_COLS_FILE, tasku_cols.to_string());
                        // If the panel is already open, re-run tasku list at the new width.
                        if tasku_open_resize.get() {
                            let pf = active_project_resize.borrow().as_ref()
                                .and_then(|code| code_to_name_resize.get(code))
                                .map(|name| format!(" --project \"{name}\""))
                                .unwrap_or_default();
                            let sf = tasku_active_filter_resize.borrow().clone();
                            reg.write_key(SIDEBAR_TASKU_ID,
                                format!("\x03tasku list{sf}{pf}\n").as_bytes());
                        }
                    }
                    // Resize top-right panel plugin
                    if let Some(ref plugin) = top_right_plugin_resize {
                        if plugin.kind == "pixel" {
                            let phys_w = ((top_right_panel_w - PANE_H_INSET as f32).max(10.0) * reg.scale) as u32;
                            let phys_h = ((h - 36.0).max(50.0) * reg.scale) as u32;
                            if let Some(pp) = top_right_pixel_resize.borrow_mut().as_mut() {
                                pp.send_resize(phys_w, phys_h);
                            }
                        } else {
                            reg.resize(top_right_plugin_node_id(0), (top_right_panel_w - PANE_H_INSET as f32).max(10.0), (h - 36.0).max(50.0));
                        }
                    }
                    // Resize bottom-right panel plugin
                    if bottom_right_plugin_resize.is_some() {
                        reg.resize(bottom_right_plugin_node_id(0), bottom_right_panel_w, (h - 36.0).max(50.0));
                    }
                    // Resize md preview plugin
                    {
                        let phys_w = (md_panel_width * reg.scale) as u32;
                        let phys_h = ((h - 36.0).max(50.0) * reg.scale) as u32;
                        if let Some(pp) = md_pixel_resize.borrow_mut().as_mut() {
                            pp.send_resize(phys_w, phys_h);
                        }
                    }

                    // Update native browser WKWebView frame on window resize
                    if let Some(nb) = native_browser_resize.borrow().as_ref() {
                        if let Some(ui) = ui_weak.upgrade() {
                            let x = ui.get_browser_panel_logical_x() as f64;
                            let y = ui.get_bottom_bar_logical_h() as f64;
                            nb.update_frame(x, y, browser_panel_w as f64, h as f64);
                        }
                    }
                }

                drop(reg);
                if let Some(ui) = ui_weak.upgrade() {
                    full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                              &images.borrow(), *focused_id.borrow(), None);
                }
            }
        }
    });

    // ── Zoom ─────────────────────────────────────────────────────────────────
    ui.on_zoom_in({
        let font_size = Rc::clone(&font_size);
        let registry = Rc::clone(&registry);
        let tree = Rc::clone(&tree);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move || {
            let new_size = (*font_size.borrow() + 1.0).min(40.0);
            if let Some(ui) = ui_weak.upgrade() {
                do_zoom(&ui, new_size, &font_size, &registry, &tree, &pane_model, &images, &focused_id);
            }
        }
    });

    ui.on_zoom_out({
        let font_size = Rc::clone(&font_size);
        let registry = Rc::clone(&registry);
        let tree = Rc::clone(&tree);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move || {
            let new_size = (*font_size.borrow() - 1.0).max(7.0);
            if let Some(ui) = ui_weak.upgrade() {
                do_zoom(&ui, new_size, &font_size, &registry, &tree, &pane_model, &images, &focused_id);
            }
        }
    });

    ui.on_zoom_reset({
        let font_size = Rc::clone(&font_size);
        let registry = Rc::clone(&registry);
        let tree = Rc::clone(&tree);
        let pane_model = Rc::clone(&pane_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                do_zoom(&ui, default_font_size, &font_size, &registry, &tree, &pane_model, &images, &focused_id);
            }
        }
    });

    // ── Menu bar callbacks ───────────────────────────────────────────────────
    ui.on_menu_quit(|| { slint::quit_event_loop().ok(); });

    ui.on_menu_toggle_sidebar({
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_sidebar_icon_only(!ui.get_sidebar_icon_only());
            }
        }
    });

    ui.on_menu_new_pane({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move || {
            let id = match *focused_id.borrow() {
                Some(id) => id,
                None => return,
            };
            let result = tree.borrow_mut().split(id as u32, SplitDir::Horizontal);
            if let Some(ui) = ui_weak.upgrade() {
                if let Some((relocated_id, new_id)) = result {
                    let w = ui.get_window_w();
                    let h = ui.get_window_h();
                    let panes = tree.borrow().flatten(w, h);

                    let mut reg = registry.borrow_mut();
                    let source_cwd = reg.get_cwd(id);
                    if let Some(sess) = reg.sessions.remove(&id) {
                        reg.sessions.insert(relocated_id, sess);
                    }
                    if let Some(p) = panes.iter().find(|p| p.id == new_id) {
                        let (tw, th) = pane_term_size(p.width, p.height);
                        reg.spawn(new_id, tw, th, source_cwd.as_deref());
                    }
                    if let Some(p) = panes.iter().find(|p| p.id == relocated_id) {
                        let (tw, th) = pane_term_size(p.width, p.height); reg.resize(relocated_id, tw, th);
                    }
                    drop(reg);

                    let mut imgs = images.borrow_mut();
                    if let Some(img) = imgs.remove(&id) {
                        imgs.insert(relocated_id, img);
                    }
                    drop(imgs);

                    *focused_id.borrow_mut() = Some(new_id);
                }
                full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                          &images.borrow(), *focused_id.borrow(), None);
            }
        }
    });

    ui.on_menu_close_pane({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let dividers_cache = Rc::clone(&dividers_cache);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let ui_weak = ui.as_weak();
        move || {
            // Never close the last pane — always keep at least one open.
            if tree.borrow().leaf_ids().len() <= 1 { return; }

            let id = match *focused_id.borrow() {
                Some(id) => id,
                None => return,
            };
            registry.borrow_mut().remove(id);
            images.borrow_mut().remove(&id);
            let remap = tree.borrow_mut().close(id as u32);

            let new_focus = if let Some((old_id, new_id)) = remap {
                let img = images.borrow_mut().remove(&old_id);
                if let Some(img) = img {
                    images.borrow_mut().insert(new_id, img);
                }
                registry.borrow_mut().remap_id(old_id, new_id);
                Some(new_id)
            } else {
                tree.borrow().leaf_ids().first().copied()
            };
            *focused_id.borrow_mut() = new_focus;

            if let Some(ui) = ui_weak.upgrade() {
                let w = ui.get_window_w();
                let h = ui.get_window_h();
                let panes = tree.borrow().flatten(w, h);
                let mut reg = registry.borrow_mut();
                for p in &panes {
                    let (tw, th) = pane_term_size(p.width, p.height); reg.resize(p.id, tw, th);
                }
                drop(reg);
                full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                          &images.borrow(), *focused_id.borrow(), None);
            }
        }
    });

    ui.on_menu_copy({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        let focused_id = Rc::clone(&focused_id);
        move || {
            let id = match *focused_id.borrow() {
                Some(id) => id,
                None => return,
            };
            let norm = {
                let sel = selection.borrow();
                match sel.as_ref() {
                    Some(s) if s.pane_id == id && !s.is_empty() => s.normalized(),
                    _ => return,
                }
            };
            let text = registry.borrow().get_selection_text(id, norm);
            if !text.is_empty() {
                clipboard::set_text(&text);
            }
            *selection.borrow_mut() = None;
            registry.borrow().mark_dirty(id);
        }
    });

    ui.on_menu_paste({
        let focused_id = Rc::clone(&focused_id);
        let pending_paste = Rc::clone(&pending_paste);
        move || {
            let id = match *focused_id.borrow() {
                Some(id) => id,
                None => return,
            };
            let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                Arc::new(std::sync::Mutex::new(None));
            let result2 = Arc::clone(&result);
            std::thread::spawn(move || {
                if let Some(out) = clipboard::get_text() {
                    *result2.lock().unwrap() = Some(out);
                }
            });
            *pending_paste.borrow_mut() = Some((id, result));
        }
    });

    ui.on_menu_toggle_right_sidebar({
        let ui_weak = ui.as_weak();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_right_sidebar_icon_only(!ui.get_right_sidebar_icon_only());
            }
        }
    });

    // ── Plugin reorder ──────────────────────────────────────────────────────
    ui.on_plugin_reordered({
        let sidebar = Rc::clone(&sidebar);
        let ui_weak = ui.as_weak();
        move |from, to| {
            sidebar.borrow_mut().reorder(from as usize, to as usize);
            workspace::save_plugin_order(&sidebar.borrow().plugin_order);
            // Rebuild and push the updated plugin list
            if let Some(ui) = ui_weak.upgrade() {
                let items: Vec<PluginItem> = sidebar.borrow().ordered_items().into_iter().map(
                    |(id, title, subtitle, icon, plugin_index)| PluginItem {
                        id:           id.into(),
                        title:        title.into(),
                        subtitle:     subtitle.into(),
                        icon:         icon.into(),
                        plugin_index,
                    }
                ).collect();
                let plugin_model = Rc::new(VecModel::<PluginItem>::from(items));
                ui.set_plugins(ModelRc::new(Rc::clone(&plugin_model)));
            }
        }
    });

    // ── Priority reorder ─────────────────────────────────────────────────────
    ui.on_priority_reordered({
        let prio_model = Rc::clone(&prio_model);
        move |from, to| {
            let from = from as usize;
            let to   = to   as usize;
            let len  = prio_model.row_count();
            if from >= len { return; }

            // Insert-before semantics: adjust target when moving forward
            let effective_to = if to > from { to - 1 } else { to };
            if effective_to >= len || from == effective_to { return; }

            // Remove the item from its old position and reinsert
            if let Some(item) = prio_model.row_data(from) {
                prio_model.remove(from);
                prio_model.insert(effective_to, item);
            }

            // Persist the new order
            let codes: Vec<String> = (0..prio_model.row_count())
                .filter_map(|i| prio_model.row_data(i).map(|p| p.code.to_string()))
                .collect();
            workspace::save_priority_order(&codes);
        }
    });

    // ── Sidebar width persistence ────────────────────────────────────────────
    ui.on_sidebar_width_changed({
        let sidebar = Rc::clone(&sidebar);
        let registry = Rc::clone(&registry);
        let plugin_expanded_model = Rc::clone(&plugin_expanded_model);
        let plugin_panel_h_model = Rc::clone(&plugin_panel_h_model);
        let pixel_plugins = Rc::clone(&pixel_plugins);
        move |new_width| {
            let (tasku_h, tasku_pos) = {
                let mut s = sidebar.borrow_mut();
                s.width = new_width;
                (s.tasku_panel_h, s.tasku_position.clone())
            };
            let sidebar_w = (new_width - 24.0).max(50.0);
            let tasku_sidebar_w = ((new_width - 17.0).max(50.0) * TASKU_SIDEBAR_COL_BOOST).round();
            let mut reg = registry.borrow_mut();
            // Only resize tasku here if it lives in the left sidebar
            if tasku_pos == "left" || tasku_pos.is_empty() {
                reg.resize(SIDEBAR_TASKU_ID, tasku_sidebar_w, tasku_terminal_h(tasku_h));
            }
            // Resize any open left external plugins
            let mut pp = pixel_plugins.borrow_mut();
            for i in 0..num_left_ext {
                if plugin_expanded_model.row_data(i).unwrap_or(false) {
                    let h = plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
                    if let Some(plugin) = pp.get_mut(&i) {
                        plugin.send_resize(
                            (sidebar_w * scale.get()) as u32,
                            (h * scale.get()) as u32,
                        );
                    } else {
                        reg.resize(plugin_node_id(i), sidebar_w, plugin_terminal_h(h));
                    }
                }
            }
        }
    });

    // ── Tasku panel expand/collapse ──────────────────────────────────────────
    ui.on_tasku_toggled({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let active_project = Rc::clone(&active_project);
        let code_to_name = Rc::clone(&code_to_name);
        let tasku_open_toggle = Rc::clone(&tasku_open);
        let tasku_active_filter_toggle = Rc::clone(&tasku_active_filter);
        move |expanded| {
            // Track open state for all positions so on_workspace_selected can
            // refresh the filter when the user switches projects.
            tasku_open_toggle.set(expanded);
            // Reset to the default (no status filter) on each open so the
            // panel always starts fresh showing the project's default view.
            if expanded {
                *tasku_active_filter_toggle.borrow_mut() = String::new();
            }
            let tasku_pos = sidebar.borrow().tasku_position.clone();
            if tasku_pos == "top" {
                if expanded {
                    // Defer tasku list by 500ms so the window finishes any
                    // resize animation before we read the PTY column count.
                    // This avoids the startup race where the panel opens while
                    // the window is still animating to fullscreen at 84 cols.
                    let registry2 = Rc::clone(&registry);
                    let active_project2 = Rc::clone(&active_project);
                    let code_to_name2 = Rc::clone(&code_to_name);
                    Timer::single_shot(std::time::Duration::from_millis(500), move || {
                        let cols = registry2.borrow().cols(SIDEBAR_TASKU_ID);
                        let _ = std::fs::write(TASKU_COLS_FILE, cols.to_string());
                        let pf = active_project2.borrow().as_ref()
                            .and_then(|code| code_to_name2.get(code))
                            .map(|name| format!(" --project \"{name}\""))
                            .unwrap_or_default();
                        // Send Ctrl+C to interrupt any running MadoList, then
                        // wait 200 ms for it to clean up before writing the new
                        // command.  Sending both in one write risks the new command
                        // being discarded by Ruby's terminal restore (TCSAFLUSH).
                        registry2.borrow_mut().write_key(SIDEBAR_TASKU_ID, b"\x03");
                        let registry3 = Rc::clone(&registry2);
                        let cmd = format!("tasku list{pf}\n");
                        tasku_log(&format!("panel open (top, deferred): cmd={:?}", cmd));
                        Timer::single_shot(std::time::Duration::from_millis(50), move || {
                            registry3.borrow_mut().write_key(SIDEBAR_TASKU_ID, cmd.as_bytes());
                        });
                    });
                }
                return;
            }
            let mut reg = registry.borrow_mut();
            if expanded {
                let (tasku_w, panel_h) = {
                    let s = sidebar.borrow();
                    (((s.width - 17.0).max(50.0) * TASKU_SIDEBAR_COL_BOOST).round(), s.tasku_panel_h)
                };
                reg.spawn(SIDEBAR_TASKU_ID, tasku_w, tasku_terminal_h(panel_h), None);
                let cols = reg.cols(SIDEBAR_TASKU_ID);
                let _ = std::fs::write(TASKU_COLS_FILE, cols.to_string());
                reg.write_key(SIDEBAR_TASKU_ID,
                    format!("export MADO=1; export TASKU_SEL_FILE={TASKU_SEL_FILE}\n").as_bytes());
                let pf = active_project.borrow().as_ref()
                    .and_then(|code| code_to_name.get(code))
                    .map(|name| format!(" --project \"{name}\""))
                    .unwrap_or_default();
                let cmd = format!("tasku list{pf}\n");
                tasku_log(&format!("panel open (sidebar): cmd={:?}", cmd));
                reg.write_key(SIDEBAR_TASKU_ID, cmd.as_bytes());
            } else {
                reg.remove(SIDEBAR_TASKU_ID);
            }
        }
    });

    // ── Tasku mouse selection ────────────────────────────────────────────────
    ui.on_tasku_mouse_press({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        let clicks = Rc::clone(&clicks);
        move |x, y| {
            let reg = registry.borrow();
            let cell = runner_px_to_cell(x, y, &reg);
            let n = clicks.borrow_mut().press(std::time::Instant::now(), SIDEBAR_TASKU_ID as u64, cell);
            *selection.borrow_mut() = Some(click_selection(&reg, SIDEBAR_TASKU_ID, cell, n));
            drop(reg);
            registry.borrow().mark_dirty(SIDEBAR_TASKU_ID);
        }
    });

    ui.on_tasku_mouse_move({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move |x, y| {
            let mut sel = selection.borrow_mut();
            if let Some(ref mut s) = *sel {
                if s.pane_id == SIDEBAR_TASKU_ID {
                    s.head = runner_px_to_cell(x, y, &registry.borrow());
                    drop(sel);
                    registry.borrow().mark_dirty(SIDEBAR_TASKU_ID);
                }
            }
        }
    });

    ui.on_tasku_mouse_release({
        let registry = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move || {
            let mut sel = selection.borrow_mut();
            let mut drag_end = None;
            if let Some(ref s) = *sel {
                if s.pane_id == SIDEBAR_TASKU_ID && s.is_empty() {
                    *sel = None;
                    drop(sel);
                    registry.borrow().mark_dirty(SIDEBAR_TASKU_ID);
                    return;
                }
                if s.pane_id == SIDEBAR_TASKU_ID {
                    drag_end = Some(s.normalized());
                }
            }
            drop(sel);
            if let Some(norm) = drag_end {
                copy_on_select(&registry.borrow(), SIDEBAR_TASKU_ID, norm);
            }
        }
    });

    // ── Tasku button commands ────────────────────────────────────────────────
    ui.on_tasku_command({
        let registry = Rc::clone(&registry);
        let active_project = Rc::clone(&active_project);
        let code_to_name = Rc::clone(&code_to_name);
        let tasku_active_filter = Rc::clone(&tasku_active_filter);
        move |label| {
            // Resolve active project code → full name for --project flag.
            let pf = active_project.borrow().as_ref()
                .and_then(|code| code_to_name.get(code))
                .map(|name| format!(" --project \"{name}\""))
                .unwrap_or_default();

            // When a filter button is pressed, record the new active filter so
            // that Add/Edit/Delete can return to the same view afterwards.
            let new_filter: Option<&str> = match label.as_str() {
                "List"        => Some(""),
                "List all"    => Some(""),
                "Today"       => Some(" --today"),
                "Tmrw"        => Some(" --tomorrow"),
                "Overdue"     => Some(" --overdue"),
                "Backlog"     => Some(" --status backlog"),
                "Todo"        => Some(" --status todo"),
                "In Progress" => Some(" --status in_progress"),
                "Done"        => Some(" --status done"),
                "Cancelled"   => Some(" --status cancelled"),
                "Archived"    => Some(" --status archived"),
                _ => None,  // Add / Edit / Delete / SQL don't change the filter
            };
            if let Some(f) = new_filter {
                tasku_log(&format!("filter update: {:?} → {:?}", tasku_active_filter.borrow().as_str(), f));
                *tasku_active_filter.borrow_mut() = f.to_string();
            }
            let sf = tasku_active_filter.borrow().clone();
            tasku_log(&format!("on_tasku_command: label={:?} pf={:?} sf={:?}", label.as_str(), pf, sf));

            // Commands that need the selected task ID: read from the selection
            // file written by `tasku list` in Mado mode.
            let sel_id = match label.as_str() {
                "Edit" | "Delete" => read_tasku_sel(),
                _ => String::new(),
            };
            match tasku_button_command(label.as_str(), &pf, &sf, &sel_id) {
                Some(cmd) => {
                    tasku_log(&format!(
                        "button={:?} pf={:?} sf={:?} sel={:?} cmd={:?}",
                        label.as_str(), pf, sf, sel_id, cmd
                    ));
                    registry.borrow_mut().write_key(SIDEBAR_TASKU_ID, cmd.as_bytes());
                }
                None => {
                    tasku_log(&format!(
                        "button={:?} → no command (sel empty or unknown label)",
                        label.as_str()
                    ));
                }
            }
        }
    });

    // ── Tasku key input ──────────────────────────────────────────────────────
    ui.on_tasku_key_input({
        let registry      = Rc::clone(&registry);
        let selection     = Rc::clone(&selection);
        let pending_paste = Rc::clone(&pending_paste);
        move |text, ctrl, meta, _alt, shift| {
            let t = text.as_str();
            let has_sel = {
                let sel = selection.borrow();
                sel.as_ref().map_or(false, |s| !s.is_empty() && s.pane_id == SIDEBAR_TASKU_ID)
            };

            // Mirror the pane handler: clear selection on plain keystrokes but
            // preserve it while a modifier chord is in progress (e.g. Cmd+C).
            if keys::should_clear_selection(t, ctrl, meta, shift) {
                let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                *selection.borrow_mut() = None;
                if let Some(sid) = prev_id {
                    registry.borrow().mark_dirty(sid);
                }
            }

            match keys::classify_key(t, ctrl, meta, false, shift, has_sel) {
                keys::KeyAction::CopySelection => {
                    let norm = {
                        let sel = selection.borrow();
                        sel.as_ref().unwrap().normalized()
                    };
                    let copied = registry.borrow().get_selection_text(SIDEBAR_TASKU_ID, norm);
                    if !copied.is_empty() {
                        clipboard::set_text(&copied);
                    }
                    let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                    *selection.borrow_mut() = None;
                    if let Some(sid) = prev_id {
                        registry.borrow().mark_dirty(sid);
                    }
                }
                keys::KeyAction::Nothing => {}
                keys::KeyAction::Paste => {
                    let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                        Arc::new(std::sync::Mutex::new(None));
                    let result2 = Arc::clone(&result);
                    std::thread::spawn(move || {
                        if let Some(out) = clipboard::get_text() {
                            *result2.lock().unwrap() = Some(out);
                        }
                    });
                    *pending_paste.borrow_mut() = Some((SIDEBAR_TASKU_ID, result));
                }
                action @ (keys::KeyAction::SelectAll | keys::KeyAction::SelectLine) => {
                    apply_select_action(&action, &registry.borrow(), &selection, SIDEBAR_TASKU_ID);
                }
                keys::KeyAction::Forward(bytes) => {
                    if !bytes.is_empty() {
                        registry.borrow_mut().write_key(SIDEBAR_TASKU_ID, &bytes);
                    }
                }
                _ => {
                    // Zoom, arrow sequences, etc. are not applicable in the Tasku panel.
                    let bytes = keys::key_text_to_bytes(&text);
                    if !bytes.is_empty() {
                        registry.borrow_mut().write_key(SIDEBAR_TASKU_ID, &bytes);
                    }
                }
            }
        }
    });

    // ── Workspace refresh ────────────────────────────────────────────────────
    ui.on_workspace_refresh({
        let sidebar     = Rc::clone(&sidebar);
        let ws_model    = Rc::clone(&ws_model);
        let prio_model  = Rc::clone(&prio_model);
        move || {
            let fetched: Vec<workspace::FetchedProject> = {
                let s = sidebar.borrow();
                match &s.tasku_path {
                    Some(p) => workspace::fetch_projects(p),
                    None    => return,
                }
            };

            // Remove workspace files for projects no longer in Tasku.
            {
                let valid_codes: Vec<String> = fetched.iter().map(|fp| fp.code.clone()).collect();
                workspace::prune_stale_workspaces(&valid_codes);
            }

            // Repopulate workspace tiles
            let refreshed_icons  = workspace::load_project_icons();
            let refreshed_hidden = workspace::load_hidden_projects();
            while ws_model.row_count() > 0 { ws_model.remove(ws_model.row_count() - 1); }
            for fp in fetched.iter()
                .filter(|fp| !refreshed_hidden.contains(&fp.code) && !refreshed_hidden.contains(&fp.name))
            {
                let icon = refreshed_icons.get(&fp.code)
                    .or_else(|| refreshed_icons.get(&fp.name))
                    .cloned()
                    .unwrap_or_default();
                ws_model.push(WorkspaceProject {
                    code:       fp.code.clone().into(),
                    color:      fp.color,
                    text_color: fp.text_color,
                    icon:       icon.into(),
                });
            }

            // Repopulate priority list, preserving saved order
            let saved_order = workspace::load_priority_order();
            let mut remaining: Vec<&workspace::FetchedProject> = fetched.iter()
                .filter(|fp| !refreshed_hidden.contains(&fp.code) && !refreshed_hidden.contains(&fp.name))
                .collect();
            let mut ordered:   Vec<&workspace::FetchedProject> = Vec::new();
            for code in &saved_order {
                if let Some(pos) = remaining.iter().position(|fp| &fp.code == code) {
                    ordered.push(remaining.remove(pos));
                }
            }
            ordered.extend(remaining);

            while prio_model.row_count() > 0 { prio_model.remove(prio_model.row_count() - 1); }
            for fp in ordered {
                prio_model.push(PriorityProject {
                    name:  fp.name.clone().into(),
                    code:  fp.code.clone().into(),
                    color: fp.color,
                });
            }
        }
    });

    // ── Workspace selection ──────────────────────────────────────────────────
    ui.on_workspace_selected({
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let pane_model = Rc::clone(&pane_model);
        let div_model = Rc::clone(&div_model);
        let dividers_cache = Rc::clone(&dividers_cache);
        let sidebar_ws = Rc::clone(&sidebar);
        let images = Rc::clone(&images);
        let focused_id = Rc::clone(&focused_id);
        let active_project = Rc::clone(&active_project);
        let code_to_name = Rc::clone(&code_to_name);
        let project_paths = Rc::clone(&project_paths);
        let runner_tasks = Rc::clone(&runner_tasks);
        let deploy_commands = Rc::clone(&deploy_commands);
        let browser_urls = Rc::clone(&browser_urls);
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let right_pixel_plugins_ws = Rc::clone(&right_pixel_plugins);
        let pixel_plugins_ws = Rc::clone(&pixel_plugins);
        let tasku_open_ws = Rc::clone(&tasku_open);
        let tasku_active_filter_ws = Rc::clone(&tasku_active_filter);
        let pane_titles_ws = Rc::clone(&pane_titles);
        let runner_is_running_ws = Rc::clone(&runner_is_running);
        let runner_command_ws = Rc::clone(&runner_command);
        // Projects already warned about a missing path this session.
        let warned_no_path: RefCell<std::collections::HashSet<String>> = RefCell::new(Default::default());
        let ui_weak = ui.as_weak();
        move |code| {
            let code = code.to_string();

            // 1. Save layout to disk and park sessions for the current project.
            //    If no project was active yet (first selection), just tear down
            //    the initial terminal since it isn't associated with any project.
            {
                let current = active_project.borrow().clone();
                let leaf_ids = tree.borrow().leaf_ids();
                if let Some(ref proj) = current {
                    let cwds = registry.borrow().collect_cwds(&leaf_ids);
                    let snapshots = registry.borrow().collect_snapshots(&leaf_ids);
                    let last_commands = registry.borrow().collect_last_commands(&leaf_ids);
                    let saved_tree = tree.borrow().to_saved(&cwds, &snapshots, &last_commands);
                    workspace::save_workspace(proj, &workspace::SavedWorkspace {
                        project: proj.clone(),
                        tree: saved_tree,
                    });
                    registry.borrow_mut().park_project(proj, &leaf_ids);
                } else {
                    let mut reg = registry.borrow_mut();
                    for id in leaf_ids {
                        reg.remove(id);
                    }
                }
            }
            images.borrow_mut().clear();
            pane_titles_ws.borrow_mut().clear();

            // 2. Load saved layout or create a fresh single-pane workspace.
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
            let project_root = {
                let paths = project_paths.borrow();
                let found = paths.get(&code)
                    .or_else(|| code_to_name.get(&code).and_then(|n| paths.get(n.as_str())))
                    .cloned();
                if found.is_none() && warned_no_path.borrow_mut().insert(code.clone()) {
                    let (title, msg) = missing_project_path_message(&code);
                    eprintln!("mado: {title}. {msg}");
                    fire_notification(&title, &msg);
                }
                found.unwrap_or_else(|| home.clone())
            };

            let (new_tree, mut pane_cwds, pane_snapshots, pane_last_cmds) = match workspace::load_workspace(&code) {
                Some(saved) => PaneTree::from_saved(&saved.tree),
                None => {
                    let t = PaneTree::new();
                    let root_id = t.root;
                    (t, [(root_id, project_root.clone())].into(), HashMap::new(), HashMap::new())
                }
            };

            // For fresh spawns (after restart, parked sessions not available),
            // always start in the project root when one is configured. Parked
            // sessions are restored live and never use this CWD. Only fall back
            // to the saved CWD when the saved path is already inside the project.
            for cwd in pane_cwds.values_mut() {
                if project_root != home
                    && !cwd.starts_with(&project_root)
                {
                    *cwd = project_root.clone();
                } else if cwd == "/" {
                    *cwd = project_root.clone();
                }
            }

            *tree.borrow_mut() = new_tree;
            let first_leaf = tree.borrow().leaf_ids().into_iter().next();
            *focused_id.borrow_mut() = first_leaf;

            // 3. Restore parked sessions (keeping terminals alive across switches)
            //    or spawn fresh ones if this project hasn't been visited before.
            if let Some(ui) = ui_weak.upgrade() {
                let w = ui.get_window_w();
                let h = ui.get_window_h();
                let panes = tree.borrow().flatten(w, h);
                {
                    let pane_tuples: Vec<(NodeId, f32, f32)> =
                        panes.iter().map(|p| (p.id, p.width, p.height)).collect();
                    registry.borrow_mut()
                        .restore_or_spawn_project(&code, &pane_tuples, &pane_cwds, &pane_snapshots, &pane_last_cmds);
                }
                full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
                          &images.borrow(), *focused_id.borrow(), None);

                // Route keyboard focus to the first pane now that the layout is live.
                ui.set_pane_refocus_counter(ui.get_pane_refocus_counter() + 1);

                // Seed titles from saved CWD basenames so they appear immediately
                // on restore (the poll timer fills in live process names after ~1 s).
                {
                    let mut titles = pane_titles_ws.borrow_mut();
                    for (id, cwd) in &pane_cwds {
                        if !titles.contains_key(id) {
                            let base = std::path::Path::new(cwd)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("")
                                .to_string();
                            if !base.is_empty() {
                                titles.insert(*id, base);
                            }
                        }
                    }
                }
                push_titles(&pane_model, &pane_titles_ws.borrow());

                // 4. Update active project and reflect in UI
                *active_project.borrow_mut() = Some(code.clone());
                ui.set_active_project(code.clone().into());

                // 4c. Tell the Claude AI plugin to cd to the project root
                if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                    pp.send_chdir(&project_root);
                }

                // 4d. Notify all right-sidebar plugins of the workspace change
                for pp in right_pixel_plugins_ws.borrow_mut().values_mut() {
                    pp.send_workspace(&code);
                }

                // 4e. Tell left-sidebar pixel plugins (e.g. file manager) to cd to the project root
                for pp in pixel_plugins_ws.borrow_mut().values_mut() {
                    pp.send_chdir(&project_root);
                }

                // 4b. Update runner command for the new workspace and clear stale output
                let proj_name = code_to_name.get(&code).map(|s| s.as_str());
                let cmd = {
                    let tasks = runner_tasks.borrow();
                    tasks.get(&code)
                        .or_else(|| proj_name.and_then(|n| tasks.get(n)))
                        .cloned()
                        .unwrap_or_default()
                };
                ui.set_runner_current_command(cmd.into());
                let has_deploy = {
                    let deploys = deploy_commands.borrow();
                    deploys.contains_key(&code)
                        || proj_name.map(|n| deploys.contains_key(n)).unwrap_or(false)
                };
                ui.set_runner_has_deploy(has_deploy);
                let has_browser_url = {
                    let urls = browser_urls.borrow();
                    urls.contains_key(&code)
                        || proj_name.map(|n| urls.contains_key(n)).unwrap_or(false)
                };
                ui.set_show_browser_globe(has_browser_url);
                // Kill any running task and clear the terminal so the previous
                // project's output doesn't bleed into the new workspace.
                {
                    let mut reg = registry.borrow_mut();
                    if reg.sessions.contains_key(&RUNNER_ID) {
                        reg.write_key(RUNNER_ID, &[3]); // Ctrl+C
                        reg.sessions.remove(&RUNNER_ID);
                    }
                }
                runner_is_running_ws.set(false);
                runner_command_ws.set(None);
                ui.set_runner_is_running(false);
                ui.set_runner_terminal_image(Default::default());

                // 5. Refresh Tasku panel with the new project filter.
                //    For the top-bar overlay: guard on tasku_open to avoid
                //    running tasku list with a stale TASKU_COLS_FILE before
                //    the user has opened the panel for the first time.
                //    For sidebar positions: session existence implies the panel
                //    is expanded (it's spawned on expand, removed on collapse),
                //    so session-exists is sufficient — tasku_open may never be
                //    set if the panel was already expanded at startup.
                let tasku_session_exists = registry.borrow().sessions.contains_key(&SIDEBAR_TASKU_ID);
                let tasku_is_top = sidebar_ws.borrow().tasku_position == "top";
                if tasku_session_exists && (!tasku_is_top || tasku_open_ws.get()) {
                    let name = code_to_name.get(&code).cloned().unwrap_or_else(|| code.clone());
                    // Kill any running MadoList first, then send the new list
                    // command after a short delay.  Ruby's terminal restore on
                    // MadoList exit uses TCSAFLUSH which discards buffered input,
                    // so sending both bytes in one write loses the new command.
                    // Reset to the default view when switching projects.
                    *tasku_active_filter_ws.borrow_mut() = String::new();
                    registry.borrow_mut().write_key(SIDEBAR_TASKU_ID, b"\x03");
                    if let Some(ui) = ui_weak.upgrade() {
                        let registry_ws2 = Rc::clone(&registry);
                        let cmd = format!("tasku list --project \"{name}\"\n");
                        tasku_log(&format!("workspace switch: cmd={:?}", cmd));
                        let t = slint::Timer::default();
                        t.start(slint::TimerMode::SingleShot,
                            std::time::Duration::from_millis(50),
                            move || {
                                registry_ws2.borrow_mut().write_key(SIDEBAR_TASKU_ID, cmd.as_bytes());
                                let _ = &ui; // keep ui alive
                            });
                    }
                }
            }
        }
    });

    // ── Runner: play ─────────────────────────────────────────────────────────
    ui.on_runner_play({
        let registry          = Rc::clone(&registry);
        let active_project    = Rc::clone(&active_project);
        let runner_tasks      = Rc::clone(&runner_tasks);
        let project_paths     = Rc::clone(&project_paths);
        let code_to_name      = Rc::clone(&code_to_name);
        let runner_is_running = Rc::clone(&runner_is_running);
        let runner_command    = Rc::clone(&runner_command);
        let ui_weak           = ui.as_weak();
        move || {
            let code = active_project.borrow().clone().unwrap_or_default();
            // Look up by code, fall back to project name for entries that use `project =`
            let name = code_to_name.get(&code).map(|s| s.as_str());
            let cmd = {
                let tasks = runner_tasks.borrow();
                tasks.get(&code)
                    .or_else(|| name.and_then(|n| tasks.get(n)))
                    .cloned()
                    .unwrap_or_default()
            };
            if cmd.is_empty() { return; }
            let cwd_owned = {
                let paths = project_paths.borrow();
                paths.get(&code)
                    .or_else(|| name.and_then(|n| paths.get(n)))
                    .cloned()
            };
            let cwd = cwd_owned.as_deref();
            let overlay_w = ui_weak.upgrade()
                .map(|ui| ui.get_overlay_total_w())
                .unwrap_or(1200.0);
            let (term_w, term_h) = runner_size(overlay_w);
            // Run via the user's login shell so version managers (rbenv, asdf,
            // nvm) and homebrew shims all resolve correctly.
            let shell = registry.borrow().shell.clone();
            registry.borrow_mut().spawn_cmd(
                RUNNER_ID, term_w, term_h,
                &shell, &["-ilc", &cmd], cwd, &[],
            );
            runner_is_running.set(true);
            runner_command.set(Some(false)); // task
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_runner_is_running(true);
            }
        }
    });

    // ── Runner: stop ─────────────────────────────────────────────────────────
    ui.on_runner_stop({
        let registry          = Rc::clone(&registry);
        let runner_is_running = Rc::clone(&runner_is_running);
        let runner_command    = Rc::clone(&runner_command);
        let ui_weak           = ui.as_weak();
        move || {
            registry.borrow_mut().write_key(RUNNER_ID, &[3]); // Ctrl+C
            runner_is_running.set(false);
            runner_command.set(None); // user stopped — no notification
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_runner_is_running(false);
            }
        }
    });

    // ── Runner: restart ───────────────────────────────────────────────────────
    ui.on_runner_restart({
        let registry          = Rc::clone(&registry);
        let active_project    = Rc::clone(&active_project);
        let runner_tasks      = Rc::clone(&runner_tasks);
        let project_paths     = Rc::clone(&project_paths);
        let code_to_name      = Rc::clone(&code_to_name);
        let runner_is_running = Rc::clone(&runner_is_running);
        let runner_command    = Rc::clone(&runner_command);
        let ui_weak           = ui.as_weak();
        move || {
            // Kill existing session if running
            registry.borrow_mut().write_key(RUNNER_ID, &[3]);
            registry.borrow_mut().sessions.remove(&RUNNER_ID);

            let code = active_project.borrow().clone().unwrap_or_default();
            let name = code_to_name.get(&code).map(|s| s.as_str());
            let cmd = {
                let tasks = runner_tasks.borrow();
                tasks.get(&code)
                    .or_else(|| name.and_then(|n| tasks.get(n)))
                    .cloned()
                    .unwrap_or_default()
            };
            if cmd.is_empty() {
                runner_is_running.set(false);
                if let Some(ui) = ui_weak.upgrade() { ui.set_runner_is_running(false); }
                return;
            }
            let cwd_owned = {
                let paths = project_paths.borrow();
                paths.get(&code)
                    .or_else(|| name.and_then(|n| paths.get(n)))
                    .cloned()
            };
            let cwd = cwd_owned.as_deref();
            let overlay_w = ui_weak.upgrade()
                .map(|ui| ui.get_overlay_total_w())
                .unwrap_or(1200.0);
            let (term_w, term_h) = runner_size(overlay_w);
            let shell = registry.borrow().shell.clone();
            registry.borrow_mut().spawn_cmd(
                RUNNER_ID, term_w, term_h,
                &shell, &["-ilc", &cmd], cwd, &[],
            );
            runner_is_running.set(true);
            runner_command.set(Some(false)); // task
            if let Some(ui) = ui_weak.upgrade() { ui.set_runner_is_running(true); }
        }
    });

    // ── Runner: deploy ───────────────────────────────────────────────────────
    ui.on_runner_deploy({
        let registry          = Rc::clone(&registry);
        let active_project    = Rc::clone(&active_project);
        let deploy_commands   = Rc::clone(&deploy_commands);
        let project_paths     = Rc::clone(&project_paths);
        let code_to_name      = Rc::clone(&code_to_name);
        let runner_is_running = Rc::clone(&runner_is_running);
        let runner_command    = Rc::clone(&runner_command);
        let ui_weak           = ui.as_weak();
        move || {
            // Kill any currently running task first
            registry.borrow_mut().write_key(RUNNER_ID, &[3]);
            registry.borrow_mut().sessions.remove(&RUNNER_ID);

            let code = active_project.borrow().clone().unwrap_or_default();
            let name = code_to_name.get(&code).map(|s| s.as_str());
            let cmd = {
                let deploys = deploy_commands.borrow();
                deploys.get(&code)
                    .or_else(|| name.and_then(|n| deploys.get(n)))
                    .cloned()
                    .unwrap_or_default()
            };
            if cmd.is_empty() { return; }
            let cwd_owned = {
                let paths = project_paths.borrow();
                paths.get(&code)
                    .or_else(|| name.and_then(|n| paths.get(n)))
                    .cloned()
            };
            let cwd = cwd_owned.as_deref();
            let overlay_w = ui_weak.upgrade()
                .map(|ui| ui.get_overlay_total_w())
                .unwrap_or(1200.0);
            let (term_w, term_h) = runner_size(overlay_w);
            let shell = registry.borrow().shell.clone();
            registry.borrow_mut().spawn_cmd(
                RUNNER_ID, term_w, term_h,
                &shell, &["-ilc", &cmd], cwd, &[],
            );
            runner_is_running.set(true);
            runner_command.set(Some(true)); // deploy
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_runner_is_running(true);
            }
        }
    });

    // ── Runner: key input ────────────────────────────────────────────────────
    ui.on_runner_key_input({
        let registry  = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        let pending_paste = Rc::clone(&pending_paste);
        move |text, ctrl, meta, alt, shift| {
            let t = text.as_str();
            let has_sel = selection.borrow().as_ref()
                .map_or(false, |s| s.pane_id == RUNNER_ID && !s.is_empty());
            match keys::classify_key(t, ctrl, meta, alt, shift, has_sel) {
                action @ (keys::KeyAction::SelectAll | keys::KeyAction::SelectLine) => {
                    apply_select_action(&action, &registry.borrow(), &selection, RUNNER_ID);
                    return;
                }
                // Ctrl+Shift+C with nothing selected, Ctrl+Shift+X: never reach the PTY.
                keys::KeyAction::Nothing => return,
                keys::KeyAction::Paste => {
                    let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                        Arc::new(std::sync::Mutex::new(None));
                    let result2 = Arc::clone(&result);
                    std::thread::spawn(move || {
                        if let Some(out) = clipboard::get_text() {
                            *result2.lock().unwrap() = Some(out);
                        }
                    });
                    *pending_paste.borrow_mut() = Some((RUNNER_ID, result));
                    return;
                }
                _ => {}
            }
            // Cmd+C, Ctrl+C or Ctrl+Shift+C with a selection → copy, don't send ^C
            if (meta || ctrl) && t.eq_ignore_ascii_case("c") {
                let sel = selection.borrow();
                if let Some(ref s) = *sel {
                    if s.pane_id == RUNNER_ID && !s.is_empty() {
                        let norm = s.normalized();
                        drop(sel);
                        let text = registry.borrow().get_selection_text(RUNNER_ID, norm);
                        if !text.is_empty() {
                            clipboard::set_text(&text);
                        }
                        *selection.borrow_mut() = None;
                        registry.borrow().mark_dirty(RUNNER_ID);
                        return;
                    }
                }
            }
            let zoom_mod = ctrl || meta;
            if zoom_mod && (t == "=" || t == "+" || t == "-" || t == "0") { return; }
            let bytes = keys::key_text_to_bytes(&text);
            registry.borrow_mut().write_key(RUNNER_ID, &bytes);
        }
    });

    // ── Runner: scroll ────────────────────────────────────────────────────────
    ui.on_runner_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        move |delta_px| {
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(RUNNER_ID).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(RUNNER_ID, rows);
            }
        }
    });

    // ── Runner: panel resize ──────────────────────────────────────────────────
    ui.on_runner_panel_height_changed({
        let registry = Rc::clone(&registry);
        let ui_weak  = ui.as_weak();
        move |new_h| {
            let overlay_w = ui_weak.upgrade()
                .map(|ui| ui.get_overlay_total_w())
                .unwrap_or(1200.0);
            let (term_w, term_h) = {
                let btn_w  = RUNNER_BTN_W;
                let pad_h  = RUNNER_PAD_H;
                let term_w = (overlay_w - btn_w).max(50.0).round();
                let term_h = (new_h      - pad_h).max(50.0).round();
                (term_w, term_h)
            };
            if registry.borrow().sessions.contains_key(&RUNNER_ID) {
                registry.borrow_mut().resize(RUNNER_ID, term_w, term_h);
            }
        }
    });

    // ── Runner mouse selection ────────────────────────────────────────────────
    ui.on_runner_mouse_pressed({
        let registry  = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        let clicks    = Rc::clone(&clicks);
        move |x, y| {
            let reg = registry.borrow();
            let cell = runner_px_to_cell(x, y, &reg);
            let n = clicks.borrow_mut().press(std::time::Instant::now(), RUNNER_ID as u64, cell);
            *selection.borrow_mut() = Some(click_selection(&reg, RUNNER_ID, cell, n));
            drop(reg);
            registry.borrow().mark_dirty(RUNNER_ID);
        }
    });

    ui.on_runner_mouse_moved({
        let registry  = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move |x, y| {
            let mut sel = selection.borrow_mut();
            if let Some(ref mut s) = *sel {
                if s.pane_id == RUNNER_ID {
                    s.head = runner_px_to_cell(x, y, &registry.borrow());
                    drop(sel);
                    registry.borrow().mark_dirty(RUNNER_ID);
                }
            }
        }
    });

    ui.on_runner_mouse_released({
        let registry  = Rc::clone(&registry);
        let selection = Rc::clone(&selection);
        move || {
            let mut sel = selection.borrow_mut();
            let mut drag_end = None;
            if let Some(ref s) = *sel {
                if s.pane_id == RUNNER_ID && s.is_empty() {
                    *sel = None;
                    drop(sel);
                    registry.borrow().mark_dirty(RUNNER_ID);
                    return;
                }
                if s.pane_id == RUNNER_ID {
                    drag_end = Some(s.normalized());
                }
            }
            drop(sel);
            if let Some(norm) = drag_end {
                copy_on_select(&registry.borrow(), RUNNER_ID, norm);
            }
        }
    });

    // ── Tasku panel height (drag-to-resize, left sidebar case) ───────────────
    ui.on_tasku_panel_height_changed({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        move |new_h| {
            let (sidebar_w, tasku_pos) = {
                let mut s = sidebar.borrow_mut();
                s.tasku_panel_h = new_h;
                (((s.width - 17.0).max(50.0) * TASKU_SIDEBAR_COL_BOOST).round(), s.tasku_position.clone())
            };
            // Only applies when tasku is in left sidebar
            if tasku_pos == "left" || tasku_pos.is_empty() {
                registry.borrow_mut().resize(
                    SIDEBAR_TASKU_ID,
                    sidebar_w,
                    tasku_terminal_h(new_h),
                );
            }
        }
    });

    // ── Top bar height changed (tasku resize in top bar) ─────────────────────
    ui.on_top_bar_height_changed({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let ui_weak = ui.as_weak();
        move |new_bar_h| {
            // The Tasku overlay covers the full window width, not just the pane
            // area — use overlay_total_w (same source as the initial spawn).
            let overlay_w = {
                let mut s = sidebar.borrow_mut();
                s.top_bar_h = new_bar_h;
                ui_weak.upgrade()
                    .map(|ui| ui.get_overlay_total_w())
                    .unwrap_or(1200.0)
            };
            let (term_w, term_h) = tasku_top_bar_size(overlay_w, new_bar_h);
            let reg = registry.borrow();
            let term_w = term_w.min(reg.max_logical_w(TASKU_MAX_COLS));
            drop(reg);
            registry.borrow_mut().resize(SIDEBAR_TASKU_ID, term_w, term_h);
        }
    });

    // ── Tasku terminal scroll wheel ──────────────────────────────────────────
    ui.on_tasku_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        move |delta_px| {
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(SIDEBAR_TASKU_ID).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(SIDEBAR_TASKU_ID, rows);
            }
        }
    });

    // ── External plugin panel expand/collapse (left sidebar) ─────────────────
    ui.on_plugin_toggled({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let plugin_expanded_model = Rc::clone(&plugin_expanded_model);
        let plugin_panel_h_model = Rc::clone(&plugin_panel_h_model);
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let active_project = Rc::clone(&active_project);
        let project_paths = Rc::clone(&project_paths);
        let ui_weak = ui.as_weak();
        move |idx| {
            let idx = idx as usize;
            if idx >= num_left_ext { return; }
            let current = plugin_expanded_model.row_data(idx).unwrap_or(false);
            let now_expanded = !current;
            plugin_expanded_model.set_row_data(idx, now_expanded);

            let sidebar_w = (sidebar.borrow().width - 24.0).max(50.0);
            let panel_h = plugin_panel_h_model.row_data(idx).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
            let (command, kind, plugin_id) = {
                let s = sidebar.borrow();
                let p = s.left_ext_plugins.get(idx);
                (
                    p.map(|p| p.command.clone()).unwrap_or_default(),
                    p.map(|p| p.kind.clone()).unwrap_or_default(),
                    p.map(|p| p.id.clone()).unwrap_or_default(),
                )
            };
            let mut parts = command.split_whitespace();
            let program = parts.next().unwrap_or("").to_string();
            let args: Vec<String> = parts.map(|s| s.to_string()).collect();
            let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

            let mut reg = registry.borrow_mut();
            if now_expanded {
                if kind == "pixel" {
                    let phys_w = (sidebar_w * scale.get()) as u32;
                    let phys_h = (panel_h * scale.get()) as u32;
                    let project_root = {
                        let paths = project_paths.borrow();
                        let proj = active_project.borrow();
                        proj.as_deref()
                            .and_then(|code| paths.get(code))
                            .cloned()
                            .unwrap_or_default()
                    };
                    let sc_str = scale.get().to_string();
                    let mut env_vec: Vec<(&str, &str)> = vec![("MADO_SCALE", &sc_str)];
                    if !project_root.is_empty() {
                        env_vec.push(("MADO_PROJECT_PATH", &project_root));
                    }
                    if let Some(plugin) = PixelPlugin::spawn(&program, &args_ref, phys_w, phys_h, &env_vec) {
                        pixel_plugins.borrow_mut().insert(idx, plugin);
                    } else {
                        eprintln!("mado: failed to spawn pixel plugin '{plugin_id}'");
                    }
                } else {
                    reg.spawn_cmd(plugin_node_id(idx), sidebar_w, plugin_terminal_h(panel_h),
                                  &program, &args_ref, None,
                                  &[("MADO_PLUGIN_ID", &plugin_id)]);
                }
            } else if kind == "pixel" {
                pixel_plugins.borrow_mut().remove(&idx);
            } else {
                reg.remove(plugin_node_id(idx));
            }
            drop(reg);

            // Update any-expanded and total-h for the viewport
            let any = (0..num_left_ext)
                .any(|i| plugin_expanded_model.row_data(i).unwrap_or(false));
            let total: f32 = (0..num_left_ext)
                .map(|i| if plugin_expanded_model.row_data(i).unwrap_or(false) {
                    plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H)
                } else { 0.0 })
                .sum();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_plugin_any_expanded(any);
                ui.set_external_plugins_total_h(total);
            }
        }
    });

    // ── External plugin panel height (drag-to-resize, left sidebar) ──────────
    ui.on_plugin_panel_height_changed({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let plugin_expanded_model = Rc::clone(&plugin_expanded_model);
        let plugin_panel_h_model = Rc::clone(&plugin_panel_h_model);
        let right_plugin_panel_h_model = Rc::clone(&right_plugin_panel_h_model);
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let ui_weak = ui.as_weak();
        move |idx, new_h| {
            let idx = idx as usize;
            if idx >= num_left_ext { return; }
            plugin_panel_h_model.set_row_data(idx, new_h);
            let sidebar_w = (sidebar.borrow().width - 24.0).max(50.0);
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                plugin.send_resize((sidebar_w * scale.get()) as u32, (new_h * scale.get()) as u32);
            } else {
                registry.borrow_mut().resize(plugin_node_id(idx), sidebar_w, plugin_terminal_h(new_h));
            }
            // Update viewport total height
            let total: f32 = (0..num_left_ext)
                .map(|i| if plugin_expanded_model.row_data(i).unwrap_or(false) {
                    plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H)
                } else { 0.0 })
                .sum();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_external_plugins_total_h(total);
            }
            // Persist heights
            let left_h: Vec<f32> = (0..num_left_ext)
                .map(|i| plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H))
                .collect();
            let right_h: Vec<f32> = (0..num_right_ext)
                .map(|i| right_plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H))
                .collect();
            workspace::save_panel_heights(&left_h, &right_h);
        }
    });

    // ── External plugin key input (left sidebar) ──────────────────────────────
    ui.on_plugin_key_input({
        let registry = Rc::clone(&registry);
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let ui_weak = ui.as_weak();
        move |idx, text, ctrl, meta, alt, shift| {
            let idx = idx as usize;
            if idx >= num_left_ext { return; }
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                if keys::is_modifier_only(text.as_str()) { return; }
                if let Some(ui) = ui_weak.upgrade() {
                    if handle_plugin_global_shortcut(&ui, text.as_str(), ctrl, meta, shift) { return; }
                }
                plugin.send_key(text.as_str(), ctrl, meta, alt, shift);
            } else {
                let zoom_mod = ctrl || meta;
                let t = text.as_str();
                if zoom_mod && (t == "=" || t == "+" || t == "-" || t == "0") { return; }
                let bytes = keys::key_text_to_bytes(&text);
                registry.borrow_mut().write_key(plugin_node_id(idx), &bytes);
            }
        }
    });

    // ── External plugin scroll wheel (left sidebar) ───────────────────────────
    ui.on_plugin_scroll({
        let registry      = Rc::clone(&registry);
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let scroll_acc    = Rc::clone(&scroll_acc);
        move |idx, delta_px| {
            let idx = idx as usize;
            if idx >= num_left_ext { return; }
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                plugin.send_scroll(delta_px * scroll_dir);
            } else {
                let cell_h = {
                    let reg = registry.borrow();
                    reg.font.cell_h as f32 / reg.scale
                };
                if cell_h <= 0.0 { return; }
                let node = plugin_node_id(idx);
                let mut acc = scroll_acc.borrow_mut();
                let entry = acc.entry(node).or_insert(0.0);
                *entry += -delta_px * scroll_dir;
                let rows = (*entry / cell_h) as i32;
                if rows != 0 {
                    *entry -= rows as f32 * cell_h;
                    registry.borrow_mut().scroll(node, rows);
                }
            }
        }
    });

    // ── External plugin click ────────────────────────────────────────────────
    ui.on_plugin_click({
        let pixel_plugins = Rc::clone(&pixel_plugins);
        let registry = Rc::clone(&registry);
        move |idx, x, y| {
            let idx = idx as usize;
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                let scale = registry.borrow().scale;
                plugin.send_click(x * scale, y * scale);
                // Paste is handled in the render timer by watching paste_pending.
            }
        }
    });

    // ── External plugin focus ────────────────────────────────────────────────
    ui.on_plugin_focus_changed({
        let pixel_plugins = Rc::clone(&pixel_plugins);
        move |idx, focused| {
            let idx = idx as usize;
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                plugin.send_focus(focused);
            }
        }
    });

    // ── Right sidebar width persistence ──────────────────────────────────────
    ui.on_right_sidebar_width_changed({
        let sidebar = Rc::clone(&sidebar);
        let registry = Rc::clone(&registry);
        let right_plugin_expanded_model = Rc::clone(&right_plugin_expanded_model);
        let right_plugin_panel_h_model = Rc::clone(&right_plugin_panel_h_model);
        move |new_width| {
            sidebar.borrow_mut().right_width = new_width;
            let sidebar_w = (new_width - 24.0).max(50.0);
            let mut reg = registry.borrow_mut();
            for i in 0..num_right_ext {
                if right_plugin_expanded_model.row_data(i).unwrap_or(false) {
                    let h = right_plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
                    reg.resize(right_plugin_node_id(i), sidebar_w, plugin_terminal_h(h));
                }
            }
        }
    });

    // ── Right sidebar plugin expand/collapse ──────────────────────────────────
    ui.on_right_plugin_toggled({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let right_plugin_expanded_model = Rc::clone(&right_plugin_expanded_model);
        let right_plugin_panel_h_model = Rc::clone(&right_plugin_panel_h_model);
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let active_project_rpt = Rc::clone(&active_project);
        let ui_weak = ui.as_weak();
        move |idx| {
            let idx = idx as usize;
            if idx >= num_right_ext { return; }
            let current = right_plugin_expanded_model.row_data(idx).unwrap_or(false);
            let now_expanded = !current;
            right_plugin_expanded_model.set_row_data(idx, now_expanded);

            let sidebar_w = (sidebar.borrow().right_width - 24.0).max(50.0);
            let panel_h = right_plugin_panel_h_model.row_data(idx).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
            let (command, kind, plugin_id) = {
                let s = sidebar.borrow();
                let p = s.right_ext_plugins.get(idx);
                (
                    p.map(|p| p.command.clone()).unwrap_or_default(),
                    p.map(|p| p.kind.clone()).unwrap_or_default(),
                    p.map(|p| p.id.clone()).unwrap_or_default(),
                )
            };
            let mut parts = command.split_whitespace();
            let program = parts.next().unwrap_or("").to_string();
            let args: Vec<String> = parts.map(|s| s.to_string()).collect();
            let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();

            let mut reg = registry.borrow_mut();
            if now_expanded {
                if kind == "pixel" {
                    let phys_w = (sidebar_w * scale.get()) as u32;
                    let phys_h = (panel_h * scale.get()) as u32;
                    let ws_code = active_project_rpt.borrow().clone().unwrap_or_default();
                    if let Some(plugin) = PixelPlugin::spawn(&program, &args_ref, phys_w, phys_h,
                                                             &[("MADO_WORKSPACE", &ws_code)]) {
                        right_pixel_plugins.borrow_mut().insert(idx, plugin);
                    } else {
                        eprintln!("mado: failed to spawn pixel plugin '{plugin_id}'");
                    }
                } else {
                    reg.spawn_cmd(right_plugin_node_id(idx), sidebar_w, plugin_terminal_h(panel_h),
                                  &program, &args_ref, None,
                                  &[("MADO_PLUGIN_ID", &plugin_id)]);
                }
            } else if kind == "pixel" {
                right_pixel_plugins.borrow_mut().remove(&idx);
            } else {
                reg.remove(right_plugin_node_id(idx));
            }
            drop(reg);

            let any = (0..num_right_ext)
                .any(|i| right_plugin_expanded_model.row_data(i).unwrap_or(false));
            let total: f32 = (0..num_right_ext)
                .map(|i| if right_plugin_expanded_model.row_data(i).unwrap_or(false) {
                    right_plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H)
                } else { 0.0 })
                .sum();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_right_plugin_any_expanded(any);
                ui.set_right_external_plugins_total_h(total);
            }
        }
    });

    // ── Right sidebar plugin height ───────────────────────────────────────────
    ui.on_right_plugin_panel_height_changed({
        let registry = Rc::clone(&registry);
        let sidebar = Rc::clone(&sidebar);
        let right_plugin_expanded_model = Rc::clone(&right_plugin_expanded_model);
        let plugin_panel_h_model = Rc::clone(&plugin_panel_h_model);
        let right_plugin_panel_h_model = Rc::clone(&right_plugin_panel_h_model);
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let ui_weak = ui.as_weak();
        move |idx, new_h| {
            let idx = idx as usize;
            if idx >= num_right_ext { return; }
            right_plugin_panel_h_model.set_row_data(idx, new_h);
            let sidebar_w = (sidebar.borrow().right_width - 24.0).max(50.0);
            if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                plugin.send_resize((sidebar_w * scale.get()) as u32, (new_h * scale.get()) as u32);
            } else {
                registry.borrow_mut().resize(right_plugin_node_id(idx), sidebar_w, plugin_terminal_h(new_h));
            }
            let total: f32 = (0..num_right_ext)
                .map(|i| if right_plugin_expanded_model.row_data(i).unwrap_or(false) {
                    right_plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H)
                } else { 0.0 })
                .sum();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_right_external_plugins_total_h(total);
            }
            // Persist heights
            let left_h: Vec<f32> = (0..num_left_ext)
                .map(|i| plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H))
                .collect();
            let right_h: Vec<f32> = (0..num_right_ext)
                .map(|i| right_plugin_panel_h_model.row_data(i).unwrap_or(DEFAULT_PLUGIN_PANEL_H))
                .collect();
            workspace::save_panel_heights(&left_h, &right_h);
        }
    });

    // ── Right sidebar plugin key input ────────────────────────────────────────
    ui.on_right_plugin_key_input({
        let registry = Rc::clone(&registry);
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let ui_weak = ui.as_weak();
        move |idx, text, ctrl, meta, alt, shift| {
            let idx = idx as usize;
            if idx >= num_right_ext { return; }
            if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                if keys::is_modifier_only(text.as_str()) { return; }
                if let Some(ui) = ui_weak.upgrade() {
                    if handle_plugin_global_shortcut(&ui, text.as_str(), ctrl, meta, shift) { return; }
                }
                plugin.send_key(text.as_str(), ctrl, meta, alt, shift);
            } else {
                let zoom_mod = ctrl || meta;
                let t = text.as_str();
                if zoom_mod && (t == "=" || t == "+" || t == "-" || t == "0") { return; }
                let bytes = keys::key_text_to_bytes(&text);
                registry.borrow_mut().write_key(right_plugin_node_id(idx), &bytes);
            }
        }
    });

    // ── Right sidebar plugin scroll ───────────────────────────────────────────
    ui.on_right_plugin_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        move |idx, delta_px| {
            let idx = idx as usize;
            if idx >= num_right_ext { return; }
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let node = right_plugin_node_id(idx);
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(node).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(node, rows);
            }
        }
    });

    // ── Right sidebar plugin click ────────────────────────────────────────────
    ui.on_right_plugin_click({
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let registry = Rc::clone(&registry);
        move |idx, x, y| {
            let idx = idx as usize;
            if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                let scale = registry.borrow().scale;
                plugin.send_click(x * scale, y * scale);
            }
        }
    });

    // ── Right sidebar plugin focus ────────────────────────────────────────────
    ui.on_right_plugin_focus_changed({
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        move |idx, focused| {
            let idx = idx as usize;
            if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                plugin.send_focus(focused);
            }
        }
    });

    // ── Plugin float overlay ──────────────────────────────────────────────────
    ui.on_plugin_float({
        let pixel_plugins  = Rc::clone(&pixel_plugins);
        let float_plugin   = Rc::clone(&float_plugin);
        let ui_weak        = ui.as_weak();
        move |idx| {
            let idx = idx as usize;
            if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                let ui = ui_weak.upgrade().unwrap();
                let max_logical = (ui.get_window_w() - 80.0).min(ui.get_window_h() - 80.0).min(800.0);
                let size = (max_logical * scale.get()).round() as u32;
                plugin.send_resize(size, size);
                *float_plugin.borrow_mut() = Some((idx, false));
            }
        }
    });

    ui.on_right_plugin_float({
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let float_plugin        = Rc::clone(&float_plugin);
        let ui_weak             = ui.as_weak();
        move |idx| {
            let idx = idx as usize;
            if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                let ui = ui_weak.upgrade().unwrap();
                let max_logical = (ui.get_window_w() - 80.0).min(ui.get_window_h() - 80.0).min(800.0);
                let size = (max_logical * scale.get()).round() as u32;
                plugin.send_resize(size, size);
                *float_plugin.borrow_mut() = Some((idx, true));
            }
        }
    });

    ui.on_plugin_float_dismissed({
        let pixel_plugins       = Rc::clone(&pixel_plugins);
        let right_pixel_plugins = Rc::clone(&right_pixel_plugins);
        let float_plugin        = Rc::clone(&float_plugin);
        let plugin_panel_h_model       = Rc::clone(&plugin_panel_h_model);
        let right_plugin_panel_h_model = Rc::clone(&right_plugin_panel_h_model);
        let sidebar  = Rc::clone(&sidebar);
        let ui_weak  = ui.as_weak();
        move || {
            let entry = float_plugin.borrow().clone();
            if let Some((idx, is_right)) = entry {
                if is_right {
                    let sidebar_w = (sidebar.borrow().right_width - 24.0).max(50.0);
                    let h = right_plugin_panel_h_model.row_data(idx).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
                    if let Some(plugin) = right_pixel_plugins.borrow_mut().get_mut(&idx) {
                        let phys_w = (sidebar_w * scale.get()) as u32;
                        let phys_h = (h * scale.get()) as u32;
                        plugin.send_resize(phys_w, phys_h);
                    }
                } else {
                    let sidebar_w = (sidebar.borrow().width - 24.0).max(50.0);
                    let h = plugin_panel_h_model.row_data(idx).unwrap_or(DEFAULT_PLUGIN_PANEL_H);
                    if let Some(plugin) = pixel_plugins.borrow_mut().get_mut(&idx) {
                        let phys_w = (sidebar_w * scale.get()) as u32;
                        let phys_h = (h * scale.get()) as u32;
                        plugin.send_resize(phys_w, phys_h);
                    }
                }
                *float_plugin.borrow_mut() = None;
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_float_plugin_image(Default::default());
                }
            }
        }
    });

    // ── Top bar plugin callbacks ──────────────────────────────────────────────
    ui.on_top_plugin_key_input({
        let registry = Rc::clone(&registry);
        move |idx, text, ctrl, meta, _alt, _shift| {
            let idx = idx as usize;
            if idx >= num_top_ext { return; }
            let zoom_mod = ctrl || meta;
            let t = text.as_str();
            if zoom_mod && (t == "=" || t == "+" || t == "-" || t == "0") { return; }
            let bytes = keys::key_text_to_bytes(&text);
            registry.borrow_mut().write_key(top_plugin_node_id(idx), &bytes);
        }
    });

    ui.on_top_plugin_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        move |idx, delta_px| {
            let idx = idx as usize;
            if idx >= num_top_ext { return; }
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let node = top_plugin_node_id(idx);
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(node).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(node, rows);
            }
        }
    });

    ui.on_top_plugin_click({
        move |_idx, _x, _y| { }
    });

    ui.on_top_plugin_focus_changed({
        move |_idx, _focused| { }
    });

    // ── Top-right panel plugin callbacks ──────────────────────────────────────
    ui.on_top_right_plugin_focus_changed({
        let top_right_pixel = Rc::clone(&top_right_pixel);
        move |focused| {
            if let Some(plugin) = top_right_pixel.borrow_mut().as_mut() {
                plugin.send_focus(focused);
            }
        }
    });

    ui.on_top_right_plugin_key_input({
        let registry      = Rc::clone(&registry);
        let selection     = Rc::clone(&selection);
        let pending_paste = Rc::clone(&pending_paste);
        let has_top_right = top_right_plugin.is_some();
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let top_right_paste_result = Rc::clone(&top_right_paste_result);
        let ui_weak = ui.as_weak();
        move |text, ctrl, meta, alt, shift| {
            // Route to pixel plugin if present
            if top_right_pixel.borrow().is_some() {
                let t = text.as_str();
                if keys::is_modifier_only(t) { return; }
                if let Some(ui) = ui_weak.upgrade() {
                    if handle_plugin_global_shortcut(&ui, t, ctrl, meta, shift) { return; }
                }
                let is_paste = (meta || ctrl) && t == "v";
                if is_paste {
                    // Try clipboard image first (synchronous — fast)
                    let mut sent_image = false;
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        if let Ok(img) = cb.get_image() {
                            if let Some(b64) = encode_png_base64(
                                img.width as u32, img.height as u32, &img.bytes)
                            {
                                if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                                    pp.send_paste_image(&b64, "image/png");
                                    sent_image = true;
                                }
                            }
                        }
                    }
                    if !sent_image {
                        // Fall back to text paste
                        let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                            Arc::new(std::sync::Mutex::new(None));
                        let result2 = Arc::clone(&result);
                        std::thread::spawn(move || {
                            if let Some(out) = clipboard::get_text() {
                                *result2.lock().unwrap() = Some(out);
                            }
                        });
                        *top_right_paste_result.borrow_mut() = Some(result);
                    }
                } else {
                    // Cmd+C, Cmd+X and all other keys: pass through to plugin
                    if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                        pp.send_key(text.as_str(), ctrl, meta, alt, shift);
                    }
                }
                return;
            }
            if !has_top_right { return; }
            let node = top_right_plugin_node_id(0);
            let t = text.as_str();
            let has_sel = {
                let sel = selection.borrow();
                sel.as_ref().map_or(false, |s| !s.is_empty() && s.pane_id == node)
            };
            if keys::should_clear_selection(t, ctrl, meta, false) {
                let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                *selection.borrow_mut() = None;
                if let Some(sid) = prev_id {
                    registry.borrow().mark_dirty(sid);
                }
            }
            match keys::classify_key(t, ctrl, meta, alt, shift, has_sel) {
                keys::KeyAction::CopySelection => {
                    let norm = {
                        let sel = selection.borrow();
                        sel.as_ref().unwrap().normalized()
                    };
                    let copied = registry.borrow().get_selection_text(node, norm);
                    if !copied.is_empty() {
                        clipboard::set_text(&copied);
                    }
                    let prev_id = selection.borrow().as_ref().map(|s| s.pane_id);
                    *selection.borrow_mut() = None;
                    if let Some(sid) = prev_id {
                        registry.borrow().mark_dirty(sid);
                    }
                }
                keys::KeyAction::Nothing => {}
                keys::KeyAction::Paste => {
                    let result: Arc<std::sync::Mutex<Option<Vec<u8>>>> =
                        Arc::new(std::sync::Mutex::new(None));
                    let result2 = Arc::clone(&result);
                    std::thread::spawn(move || {
                        if let Some(out) = clipboard::get_text() {
                            *result2.lock().unwrap() = Some(out);
                        }
                    });
                    *pending_paste.borrow_mut() = Some((node, result));
                }
                action @ (keys::KeyAction::SelectAll | keys::KeyAction::SelectLine) => {
                    apply_select_action(&action, &registry.borrow(), &selection, node);
                }
                keys::KeyAction::ZoomIn | keys::KeyAction::ZoomOut
                | keys::KeyAction::ZoomReset => {}
                keys::KeyAction::Forward(bytes) => {
                    if !bytes.is_empty() {
                        registry.borrow_mut().write_key(node, &bytes);
                    }
                }
                _ => {
                    let bytes = keys::key_text_to_bytes(&text);
                    if !bytes.is_empty() {
                        registry.borrow_mut().write_key(node, &bytes);
                    }
                }
            }
        }
    });

    ui.on_top_right_plugin_mouse_press({
        let registry      = Rc::clone(&registry);
        let selection     = Rc::clone(&selection);
        let clicks        = Rc::clone(&clicks);
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let has_top_right = top_right_plugin.is_some();
        move |x, y| {
            // Pixel plugin: forward as physical coordinates
            if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                let scale = registry.borrow().scale;
                pp.send_mouse_press(x * scale, y * scale);
                return;
            }
            if !has_top_right { return; }
            let node = top_right_plugin_node_id(0);
            let reg = registry.borrow();
            let cell = runner_px_to_cell(x, y, &reg);
            let n = clicks.borrow_mut().press(std::time::Instant::now(), node as u64, cell);
            *selection.borrow_mut() = Some(click_selection(&reg, node, cell, n));
            drop(reg);
            registry.borrow().mark_dirty(node);
        }
    });

    ui.on_top_right_plugin_mouse_move({
        let registry      = Rc::clone(&registry);
        let selection     = Rc::clone(&selection);
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let has_top_right = top_right_plugin.is_some();
        move |x, y| {
            // Pixel plugin: forward as physical coordinates
            if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                let scale = registry.borrow().scale;
                pp.send_mouse_move(x * scale, y * scale);
                return;
            }
            if !has_top_right { return; }
            let node = top_right_plugin_node_id(0);
            let mut sel = selection.borrow_mut();
            if let Some(s) = sel.as_mut() {
                if s.pane_id == node {
                    s.head = runner_px_to_cell(x, y, &registry.borrow());
                    registry.borrow().mark_dirty(node);
                }
            }
        }
    });

    ui.on_top_right_plugin_mouse_release({
        let registry      = Rc::clone(&registry);
        let selection     = Rc::clone(&selection);
        let top_right_pixel = Rc::clone(&top_right_pixel);
        let has_top_right = top_right_plugin.is_some();
        move || {
            // Pixel plugin: forward release
            if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                pp.send_mouse_release();
                return;
            }
            if !has_top_right { return; }
            let node = top_right_plugin_node_id(0);
            let mut sel = selection.borrow_mut();
            if let Some(s) = sel.as_ref() {
                if s.pane_id == node && s.is_empty() {
                    *sel = None;
                    registry.borrow().mark_dirty(node);
                }
            }
        }
    });

    ui.on_top_right_plugin_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        let has_top_right = top_right_plugin.is_some();
        let top_right_pixel = Rc::clone(&top_right_pixel);
        move |delta_px| {
            if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                pp.send_scroll(delta_px);
                return;
            }
            if !has_top_right { return; }
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let node = top_right_plugin_node_id(0);
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(node).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(node, rows);
            }
        }
    });

    // ── Top-right panel resize ────────────────────────────────────────────────
    ui.on_top_right_panel_width_changed({
        let registry = Rc::clone(&registry);
        let ui_weak  = ui.as_weak();
        let top_right_pixel = Rc::clone(&top_right_pixel);
        move |new_w| {
            // Resize the terminal session to the new panel width.
            if let Some(ui) = ui_weak.upgrade() {
                let h = ui.get_window_h();
                let pane_w = (new_w - PANE_H_INSET as f32).max(10.0);
                let pane_h = (h - 36.0).max(50.0);
                if let Some(pp) = top_right_pixel.borrow_mut().as_mut() {
                    let scale = registry.borrow().scale;
                    pp.send_resize((pane_w * scale) as u32, (pane_h * scale) as u32);
                    return;
                }
                registry.borrow_mut().resize(top_right_plugin_node_id(0), pane_w, pane_h);
            }
        }
    });

    // ── Native browser panel callbacks ────────────────────────────────────────
    ui.on_browser_panel_width_changed({
        let native_browser = Rc::clone(&native_browser);
        let ui_weak = ui.as_weak();
        move |new_w| {
            if let Some(nb) = native_browser.borrow().as_ref() {
                if let Some(ui) = ui_weak.upgrade() {
                    let x = ui.get_browser_panel_logical_x() as f64;
                    let y = ui.get_bottom_bar_logical_h() as f64;
                    let h = ui.get_window_h() as f64;
                    nb.update_frame(x, y, new_w as f64, h);
                }
            }
        }
    });

    ui.on_browser_visible_changed({
        let native_browser = Rc::clone(&native_browser);
        let ui_weak = ui.as_weak();
        move |visible| {
            if let Some(nb) = native_browser.borrow().as_ref() {
                nb.set_visible(visible);
                if visible {
                    // Update frame now that the Slint layout has recalculated with
                    // the browser panel occupying its correct space.
                    if let Some(ui) = ui_weak.upgrade() {
                        let x = ui.get_browser_panel_logical_x() as f64;
                        let y = ui.get_bottom_bar_logical_h() as f64;
                        let h = ui.get_window_h() as f64;
                        let w = ui.get_browser_panel_width() as f64;
                        nb.update_frame(x, y, w, h);
                    }
                    // Load the default URL the first time the panel is opened.
                    if !nb.has_loaded.get() {
                        nb.load_url(browser::DEFAULT_BROWSER_URL);
                    }
                    // WKWebView steals first responder when shown — give it back to
                    // Slint so Mado keyboard shortcuts keep working over the browser.
                    nb.restore_first_responder();
                }
            }
        }
    });

    // ── Off-screen browser input (Linux) ──────────────────────────────────────
    #[cfg(not(target_os = "macos"))]
    {
        ui.set_browser_offscreen(browser_plugin.is_some());
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_mouse_release(move || {
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.mouse_release(); }
        });
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_mouse_press(move |x, y| {
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.mouse_press(x, y); }
        });
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_mouse_move(move |x, y| {
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.mouse_move(x, y); }
        });
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_scroll(move |delta| {
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.scroll(delta); }
        });
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_focus_changed(move |focused| {
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.set_focused(focused); }
        });
        let nb_ref = Rc::clone(&native_browser);
        ui.on_browser_key_input(move |text, ctrl, meta, alt, shift| {
            if keys::is_modifier_only(text.as_str()) { return; }
            if let Some(nb) = nb_ref.borrow().as_ref() { nb.key(text.as_str(), ctrl, meta, alt, shift); }
        });
    }
    ui.on_browser_globe_clicked({
        let native_browser = Rc::clone(&native_browser);
        let browser_urls   = Rc::clone(&browser_urls);
        let active_project = Rc::clone(&active_project);
        let code_to_name   = code_to_name.clone();
        let ui_weak        = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            // Toggle off if already visible
            if ui.get_show_browser_panel() {
                ui.set_show_browser_panel(false);
                return;
            }
            // Look up the URL for the active project
            let url = active_project.borrow().as_ref().and_then(|code| {
                let urls = browser_urls.borrow();
                let proj_name = code_to_name.get(code).map(|s| s.as_str());
                urls.get(code)
                    .or_else(|| proj_name.and_then(|n| urls.get(n)))
                    .cloned()
            });
            if let Some(url) = url {
                if let Some(nb) = native_browser.borrow().as_ref() {
                    nb.load_url(&url);
                }
                ui.set_show_browser_panel(true);
            }
        }
    });

    // ── Markdown preview panel callbacks ─────────────────────────────────────
    ui.on_md_plugin_scroll({
        let md_pixel = Rc::clone(&md_pixel);
        move |delta| {
            if let Some(pp) = md_pixel.borrow_mut().as_mut() {
                pp.send_scroll(delta);
            }
        }
    });

    // Spawn the md preview plugin the first time the panel is opened.
    ui.on_md_panel_width_changed({
        let md_pixel = Rc::clone(&md_pixel);
        let registry = Rc::clone(&registry);
        let ui_weak  = ui.as_weak();
        move |_new_w| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let w = (ui.get_md_panel_width() as f32).max(10.0);
            let h = (ui.get_window_h() - 36.0).max(50.0);
            let scale = registry.borrow().scale;
            if let Some(pp) = md_pixel.borrow_mut().as_mut() {
                pp.send_resize((w * scale) as u32, (h * scale) as u32);
            }
        }
    });

    // ── Bottom-right panel plugin callbacks ───────────────────────────────────
    ui.on_bottom_right_plugin_key_input({
        let registry = Rc::clone(&registry);
        let has_bottom_right = bottom_right_plugin.is_some();
        move |text, ctrl, meta, _alt, _shift| {
            if !has_bottom_right { return; }
            let zoom_mod = ctrl || meta;
            let t = text.as_str();
            if zoom_mod && (t == "=" || t == "+" || t == "-" || t == "0") { return; }
            let bytes = keys::key_text_to_bytes(&text);
            registry.borrow_mut().write_key(bottom_right_plugin_node_id(0), &bytes);
        }
    });

    ui.on_bottom_right_plugin_scroll({
        let registry   = Rc::clone(&registry);
        let scroll_acc = Rc::clone(&scroll_acc);
        let has_bottom_right = bottom_right_plugin.is_some();
        move |delta_px| {
            if !has_bottom_right { return; }
            let cell_h = {
                let reg = registry.borrow();
                reg.font.cell_h as f32 / reg.scale
            };
            if cell_h <= 0.0 { return; }
            let node = bottom_right_plugin_node_id(0);
            let mut acc = scroll_acc.borrow_mut();
            let entry = acc.entry(node).or_insert(0.0);
            *entry += -delta_px * scroll_dir;
            let rows = (*entry / cell_h) as i32;
            if rows != 0 {
                *entry -= rows as f32 * cell_h;
                registry.borrow_mut().scroll(node, rows);
            }
        }
    });

    ui.on_sidebar_escaped({
        let ui_weak = ui.as_weak();
        move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            ui.set_pane_refocus_counter(ui.get_pane_refocus_counter() + 1);
        }
    });

    // ── Initial render ───────────────────────────────────────────────────────
    full_push(&ui, &tree.borrow(), &dividers_cache, &pane_model, &div_model,
              &images.borrow(), *focused_id.borrow(), None);

    // Re-request keyboard focus after the event loop starts — the window is
    // visible by then so the OS honours the focus call.
    // Uses a dedicated force-focus-id property rather than toggling is-focused,
    // since Slint batches property updates and the toggle would be a no-op.
    {
        let ui_weak = ui.as_weak();
        let startup_focus = Timer::default();
        startup_focus.start(
            TimerMode::SingleShot,
            std::time::Duration::from_millis(100),
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };

                // Bring the window to the front and make it the key window so
                // that macOS routes keyboard events here without needing a click.
                // Mirrors gpui's activate_window(): setActivationPolicy → activate
                // → makeKeyAndOrderFront.
                #[cfg(target_os = "macos")]
                ui.window().with_winit_window(|w| {
                    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    if let Ok(handle) = w.window_handle() {
                        if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                            unsafe {
                                use objc2::runtime::{AnyClass, AnyObject};
                                let ns_view = h.ns_view.as_ptr() as *mut AnyObject;
                                let ns_window: *mut AnyObject =
                                    objc2::msg_send![ns_view, window];
                                if let Some(app_cls) = AnyClass::get("NSApplication") {
                                    let app: *mut AnyObject =
                                        objc2::msg_send![app_cls, sharedApplication];
                                    let _: () = objc2::msg_send![
                                        app, activateIgnoringOtherApps: true
                                    ];
                                }
                                let nil: *mut AnyObject = std::ptr::null_mut();
                                let _: () = objc2::msg_send![
                                    ns_window, makeKeyAndOrderFront: nil
                                ];
                            }
                        }
                    }
                });

                ui.set_pane_refocus_counter(ui.get_pane_refocus_counter() + 1);
            },
        );
        std::mem::forget(startup_focus);
    }

    // ── Save workspace on quit ───────────────────────────────────────────────
    // Persist the active project's layout + CWDs so the next session can
    // restore the directories the user was in without needing a workspace switch.
    {
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let active_project = Rc::clone(&active_project);
        ui.window().on_close_requested(move || {
            if let Some(ref proj) = *active_project.borrow() {
                let leaf_ids = tree.borrow().leaf_ids();
                let cwds = registry.borrow().collect_cwds(&leaf_ids);
                let snapshots = registry.borrow().collect_snapshots(&leaf_ids);
                let last_commands = registry.borrow().collect_last_commands(&leaf_ids);
                let saved_tree = tree.borrow().to_saved(&cwds, &snapshots, &last_commands);
                workspace::save_workspace(proj, &workspace::SavedWorkspace {
                    project: proj.clone(),
                    tree: saved_tree,
                });
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    // ── Auto-save workspace every 30 s ──────────────────────────────────────
    // The on_close_requested callback only fires on clean quit (red X button).
    // Force-quit (pkill, SIGTERM) bypasses it entirely. This timer ensures the
    // workspace is saved frequently so very little work is ever lost regardless
    // of how Mado exits.
    let _autosave_timer = {
        let tree = Rc::clone(&tree);
        let registry = Rc::clone(&registry);
        let active_project = Rc::clone(&active_project);
        let t = Timer::default();
        t.start(
            TimerMode::Repeated,
            std::time::Duration::from_secs(30),
            move || {
                if let Some(ref proj) = *active_project.borrow() {
                    let leaf_ids = tree.borrow().leaf_ids();
                    let cwds = registry.borrow().collect_cwds(&leaf_ids);
                    let snapshots = registry.borrow().collect_snapshots(&leaf_ids);
                    let last_commands = registry.borrow().collect_last_commands(&leaf_ids);
                    let saved_tree = tree.borrow().to_saved(&cwds, &snapshots, &last_commands);
                    workspace::save_workspace(proj, &workspace::SavedWorkspace {
                        project: proj.clone(),
                        tree: saved_tree,
                    });
                }
            },
        );
        t
    };

    // ── Fullscreen transparency recovery ─────────────────────────────────────
    // macOS resets the Metal layer's isOpaque flag and CGS blur radius during
    // the fullscreen transition animation.  Poll the style mask; when we
    // detect the transition has completed, re-stamp both so transparency and
    // blur survive fullscreen.
    let _fullscreen_timer = {
        let ui_weak = ui.as_weak();
        let mut prev_fullscreen = false;
        let t = Timer::default();
        t.start(
            TimerMode::Repeated,
            std::time::Duration::from_millis(200),
            move || {
                let Some(ui) = ui_weak.upgrade() else { return };

                let is_fullscreen = ui
                    .window()
                    .with_winit_window(|w| {
                        #[cfg(target_os = "macos")]
                        {
                            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                            if let Ok(handle) = w.window_handle() {
                                if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                                    unsafe {
                                        use objc2::runtime::AnyObject;
                                        let ns_view =
                                            h.ns_view.as_ptr() as *mut AnyObject;
                                        let ns_window: *mut AnyObject =
                                            objc2::msg_send![ns_view, window];
                                        const FS_MASK: u64 = 1 << 14;
                                        let mask: u64 =
                                            objc2::msg_send![ns_window, styleMask];
                                        return (mask & FS_MASK) != 0;
                                    }
                                }
                            }
                        }
                        false
                    })
                    .unwrap_or(false);

                if is_fullscreen == prev_fullscreen {
                    return;
                }
                prev_fullscreen = is_fullscreen;

                // Re-apply immediately (catches the style-mask change),
                // then again after the animation finishes (~1.5 s).
                #[cfg(target_os = "macos")]
                let ui2 = ui.as_weak();
                #[cfg(target_os = "macos")]
                Timer::single_shot(std::time::Duration::from_millis(1500), move || {
                    let Some(ui) = ui2.upgrade() else { return };
                    ui.window().with_winit_window(|w| { w.set_blur(true); });
                });

                ui.window().with_winit_window(|w| {
                    #[cfg(target_os = "macos")]
                    w.set_blur(true);

                    #[cfg(target_os = "macos")]
                    {
                        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                        if let Ok(handle) = w.window_handle() {
                            if let RawWindowHandle::AppKit(h) = handle.as_raw() {
                                unsafe {
                                    use objc2::runtime::AnyObject;
                                    let ns_view =
                                        h.ns_view.as_ptr() as *mut AnyObject;
                                    let ns_window: *mut AnyObject =
                                        objc2::msg_send![ns_view, window];

                                    // Re-apply window non-opaque flag.
                                    let _: () = objc2::msg_send![
                                        ns_window, setOpaque: false
                                    ];

                                    // Re-apply Metal layer non-opaque so
                                    // transparent Slint pixels pass through.
                                    let layer: *mut AnyObject =
                                        objc2::msg_send![ns_view, layer];
                                    if !layer.is_null() {
                                        let _: () = objc2::msg_send![
                                            layer, setOpaque: false
                                        ];
                                    }
                                }
                            }
                        }
                    }
                });
            },
        );
        t
    };

    ui.run().unwrap();
}

// ── Plugin CLI helpers ───────────────────────────────────────────────────────

const REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/tomdringer/mado-plugins/main/registry.json";

fn plugin_config_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home).join(".config").join("mado").join("config.toml")
}

/// Locate a binary that ships with Mado (e.g. `mado-claude`): next to the
/// running `mado` (cargo run / tarball / .app), then the packaged plugin dir,
/// then $PATH.
fn find_bundled_bin(name: &str) -> Option<String> {
    let beside_exe = std::env::current_exe().ok()
        .and_then(|exe| exe.parent().map(|d| d.join(name)));
    let candidates = beside_exe.into_iter()
        .chain(std::iter::once(std::path::PathBuf::from("/usr/lib/mado/plugins").join(name)))
        .chain(std::iter::once(plugins_dir().join(name)));
    for c in candidates {
        if c.is_file() { return Some(c.to_string_lossy().into_owned()); }
    }
    command_exists(name).then(|| name.to_string())
}

fn plugins_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    std::path::PathBuf::from(home).join(".config").join("mado").join("plugins")
}

fn platform_triple() -> &'static str {
    #[cfg(all(target_os = "macos",   target_arch = "aarch64"))] return "aarch64-apple-darwin";
    #[cfg(all(target_os = "macos",   target_arch = "x86_64"))]  return "x86_64-apple-darwin";
    #[cfg(all(target_os = "linux",   target_arch = "aarch64"))] return "aarch64-unknown-linux-gnu";
    #[cfg(all(target_os = "linux",   target_arch = "x86_64"))]  return "x86_64-unknown-linux-gnu";
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]  return "x86_64-pc-windows-msvc";
    #[allow(unreachable_code)]
    "unknown"
}

/// Fetch a URL and return the body as a string. Uses curl, which is available
/// on macOS, all major Linux distros, and Windows 10+.
fn curl_get(url: &str) -> Result<String, String> {
    let out = std::process::Command::new("curl")
        .args(["-sL", "--fail",
               "-H", "User-Agent: mado",
               "-H", "Accept: application/vnd.github+json",
               url])
        .output()
        .map_err(|e| format!("curl not available: {e}"))?;
    if !out.status.success() {
        return Err(format!("request failed (HTTP error) for {url}"));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

/// Handle global Mado shortcuts (Cmd+[/]/T/B//) when a plugin panel has Slint
/// focus instead of a terminal pane.  Returns `true` if the shortcut was
/// consumed (caller must NOT forward to the plugin).
fn handle_plugin_global_shortcut(ui: &MainWindow, text: &str, ctrl: bool, meta: bool, shift: bool) -> bool {
    if !(meta || ctrl) { return false; }
    match text {
        "[" => {
            ui.set_sidebar_icon_only(false);
            ui.set_left_sb_kb_counter(ui.get_left_sb_kb_counter() + 1);
            true
        }
        "]" => {
            ui.set_right_sidebar_icon_only(false);
            ui.set_right_sb_kb_counter(ui.get_right_sb_kb_counter() + 1);
            true
        }
        "t" if !shift => {
            let new = !ui.get_show_top_bar();
            ui.set_show_top_bar(new);
            if new { ui.set_top_bar_expanded(true); }
            ui.set_pane_refocus_counter(ui.get_pane_refocus_counter() + 1);
            true
        }
        "b" if !shift => {
            let new = !ui.get_show_bottom_bar();
            ui.set_show_bottom_bar(new);
            if new { ui.set_bottom_bar_expanded(true); }
            ui.set_pane_refocus_counter(ui.get_pane_refocus_counter() + 1);
            true
        }
        "/" => {
            ui.set_show_help(!ui.get_show_help());
            true
        }
        _ => false,
    }
}

/// Compute SHA256 digest of a file.
fn sha256_file(path: &std::path::Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    
    // Use the shasum command available on macOS and Linux, or certutil on Windows
    #[cfg(not(target_os = "windows"))]
    {
        let output = std::process::Command::new("shasum")
            .args(["-a", "256"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(&bytes);
                }
                child.wait_with_output()
            })
            .map_err(|e| format!("shasum not available: {e}"))?;
        
        if !output.status.success() {
            return Err("shasum failed".to_string());
        }
        
        let hash = String::from_utf8_lossy(&output.stdout);
        Ok(hash.split_whitespace().next().unwrap_or("").to_lowercase())
    }
    
    #[cfg(target_os = "windows")]
    {
        let output = std::process::Command::new("certutil")
            .args(["-hashfile", path.to_str().unwrap_or(""), "SHA256"])
            .output()
            .map_err(|e| format!("certutil not available: {e}"))?;
        
        if !output.status.success() {
            return Err("certutil failed".to_string());
        }
        
        let hash = String::from_utf8_lossy(&output.stdout);
        // certutil output has the hash on the second line
        Ok(hash.lines().nth(1).unwrap_or("").trim().to_lowercase())
    }
}

/// Download a URL to a file on disk.
/// Downloads to a temp file beside `dest`, then renames it into place. Writing
/// over an existing executable in place makes macOS kill it on launch (its
/// cached code signature no longer matches), and fails on Linux while running.
/// If `expected_sha256` is provided, verifies the downloaded file's checksum.
fn curl_download(url: &str, dest: &std::path::Path, expected_sha256: Option<&str>) -> Result<(), String> {
    let tmp = dest.with_extension("download");
    let status = std::process::Command::new("curl")
        .args(["-sL", "--fail",
               "-H", "User-Agent: mado",
               "-o", tmp.to_str().unwrap_or(""),
               url])
        .status()
        .map_err(|e| format!("curl not available: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("download failed from {url}"));
    }
    
    // Verify checksum if provided
    if let Some(expected) = expected_sha256 {
        let actual = sha256_file(&tmp).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e
        })?;
        
        let expected_normalized = expected.trim().to_lowercase();
        if actual != expected_normalized {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "checksum mismatch: expected {}, got {}",
                expected_normalized, actual
            ));
        }
    }
    
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("could not replace {}: {e}", dest.display())
    })
}

/// Quit the running Mado app and relaunch it so a freshly installed/updated
/// plugin takes effect without the user having to do anything manually.
///
/// On macOS we derive the Mado.app path from the current executable (which
/// lives at `Mado.app/Contents/MacOS/mado`), spawn a tiny background shell
/// that waits briefly, kills the running process, then reopens the bundle.
/// The sleep before `pkill` gives the current process time to exit cleanly
/// first; the sleep after `pkill` avoids a race where `open` finds the old
/// process still alive and just re-focuses it.
///
/// On Linux there is no `open` equivalent, so we just print the old message.
/// Show `url` in the browser panel. With `select = Some((side, plugin))` the
/// panel also takes keyboard focus in its "selected" state (offscreen browser
/// only); ← from there re-enters that sidebar plugin (side 0 = left, 1 = right,
/// -1 = none, go back to the panes).
fn open_in_browser(ui: &MainWindow, nb: Option<&browser::NativeBrowser>,
                   url: &str, select: Option<(i32, i32)>) {
    if let Some(nb) = nb { nb.load_url(url); }
    ui.set_show_browser_panel(true);
    if let Some((side, plugin)) = select {
        select_browser(ui, side, plugin);
    }
}

/// Move keyboard focus to the browser panel in its "selected" state.
fn select_browser(ui: &MainWindow, return_side: i32, return_plugin: i32) {
    if !ui.get_browser_offscreen() { return; }
    ui.set_browser_return_side(return_side);
    ui.set_browser_return_plugin(return_plugin);
    ui.set_browser_focus_request(ui.get_browser_focus_request() + 1);
}

const USAGE: &str = "\
usage: mado                            open Mado
       mado config [plugin-id]         edit config.toml, or a plugin's config
       mado projects                   edit projects.toml
       mado plugin list                list installed plugins
       mado plugin install <name> [--kind pixel|terminal]
                                       install a plugin from its GitHub release
       mado plugin update <name>       update an installed plugin
       mado plugin add <id> <command>  register a local plugin
       mado plugin remove <id>         unregister a plugin
       mado help                       show this help
";

fn is_help_flag(arg: &str) -> bool {
    matches!(arg, "-h" | "--help")
}

fn restart_mado() {
    #[cfg(target_os = "macos")]
    {
        // Walk up from current exe looking for a .app bundle (works whether
        // running inside Mado.app or as a standalone CLI symlink).
        let app_path = std::env::current_exe().ok().and_then(|exe| {
            let mut path = exe.as_path();
            loop {
                if path.extension().map_or(false, |e| e == "app") {
                    return Some(path.to_path_buf());
                }
                match path.parent() {
                    Some(p) => path = p,
                    None    => break,
                }
            }
            None
        }).or_else(|| {
            // CLI binary not inside an .app — check standard install locations.
            let home = std::env::var("HOME").unwrap_or_default();
            [
                "/Applications/Mado.app".to_string(),
                format!("{home}/Applications/Mado.app"),
            ]
            .into_iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.exists())
        });

        if let Some(app) = app_path {
            let app_str = app.to_string_lossy();
            let script = format!(
                "sleep 0.4 && osascript -e 'tell application \"Mado\" to quit' 2>/dev/null; \
                 sleep 0.5 && pkill -9 -x mado 2>/dev/null; \
                 sleep 0.2 && open '{app_str}'"
            );
            let _ = std::process::Command::new("sh")
                .args(["-c", &script])
                .spawn();
            println!("restarting Mado…");
        } else {
            println!("restart Mado to activate");
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("restart Mado to activate");
    }
}

/// Resolve a short name ("clock") to an org/repo ("mado-plugins/mado-clock")
/// via the registry. If `name` already contains '/' it is returned as-is.
fn resolve_repo(name: &str) -> Result<String, String> {
    if name.contains('/') {
        return Ok(name.to_string());
    }
    let json = curl_get(REGISTRY_URL)?;
    let registry: serde_json::Value = serde_json::from_str(&json)
        .map_err(|e| format!("invalid registry JSON: {e}"))?;
    lookup_registry(&registry, name)
}

/// Normalise a user-typed plugin name to registry-key form, so "World Time",
/// "world_time" and "mado-world-time" all find "world-time".
fn normalize_plugin_name(name: &str) -> String {
    let key = name.trim().to_lowercase().replace([' ', '_'], "-");
    key.strip_prefix("mado-").map(str::to_string).unwrap_or(key)
}

fn lookup_registry(registry: &serde_json::Value, name: &str) -> Result<String, String> {
    let key = normalize_plugin_name(name);
    if let Some(repo) = registry.get(&key).and_then(|v| v.as_str()) {
        return Ok(repo.to_string());
    }
    let mut available: Vec<&str> = registry.as_object()
        .map(|m| m.keys().map(String::as_str).collect())
        .unwrap_or_default();
    available.sort_unstable();
    Err(format!("'{name}' not found in mado-plugins registry\n      available: {}",
                available.join(", ")))
}

/// Extract SHA256 checksum for a specific asset from release metadata.
/// Looks for:
/// 1. A matching `.sha256` file (e.g., `mado-clock-x86_64-apple-darwin.sha256`)
/// 2. A `SHA256SUMS` or `checksums.txt` file containing the asset name
/// Returns None if no checksum is found (caller must decide whether to proceed).
fn extract_checksum(release: &serde_json::Value, asset_name: &str) -> Option<String> {
    let empty = vec![];
    let assets = release["assets"].as_array().unwrap_or(&empty);
    
    // Try 1: Look for asset_name.sha256
    let sha256_name = format!("{}.sha256", asset_name);
    if let Some(sha_asset) = assets.iter().find(|a| {
        a["name"].as_str().map_or(false, |n| n == sha256_name)
    }) {
        if let Some(url) = sha_asset["browser_download_url"].as_str() {
            if let Ok(content) = curl_get(url) {
                // The .sha256 file typically contains just the hash, possibly with filename
                let hash = content.split_whitespace().next()?.trim();
                if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Some(hash.to_string());
                }
            }
        }
    }
    
    // Try 2: Look for SHA256SUMS or checksums.txt
    for checksum_file in ["SHA256SUMS", "checksums.txt", "CHECKSUMS", "sha256sums.txt"] {
        if let Some(sums_asset) = assets.iter().find(|a| {
            a["name"].as_str().map_or(false, |n| n == checksum_file)
        }) {
            if let Some(url) = sums_asset["browser_download_url"].as_str() {
                if let Ok(content) = curl_get(url) {
                    // Parse lines like "hash  filename" or "hash *filename"
                    for line in content.lines() {
                        let parts: Vec<&str> = line.split_whitespace().collect();
                        if parts.len() >= 2 {
                            let hash = parts[0];
                            let filename = parts[1].trim_start_matches('*');
                            if filename == asset_name && hash.len() == 64 
                                && hash.chars().all(|c| c.is_ascii_hexdigit()) {
                                return Some(hash.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    
    None
}

/// Parse `<name> [--kind pixel|terminal]` (also `--kind=terminal`).
/// Err("") means plain usage error.
fn parse_install_args(args: &[String]) -> Result<(String, Option<String>), String> {
    let mut name: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let value = if a == "--kind" {
            i += 1;
            Some(args.get(i).ok_or("--kind needs a value: pixel or terminal")?.clone())
        } else {
            a.strip_prefix("--kind=").map(str::to_string)
        };
        if let Some(v) = value {
            let v = v.trim().to_lowercase();
            if !config::PLUGIN_KINDS.contains(&v.as_str()) {
                return Err(format!("unknown kind '{v}' — use pixel or terminal"));
            }
            kind = Some(v);
        } else if a.starts_with('-') {
            return Err(format!("unknown option '{a}'"));
        } else if name.is_none() {
            name = Some(a.clone());
        } else {
            return Err(String::new());
        }
        i += 1;
    }
    name.map(|n| (n, kind)).ok_or_else(String::new)
}

/// Kinds a plugin supports, from its mado-plugin.json: `kinds` if present,
/// else its single `kind`, else terminal. The first entry is the default.
fn manifest_kinds(manifest: &serde_json::Value) -> Vec<String> {
    let norm = |s: &str| {
        let s = s.trim().to_lowercase();
        if s.is_empty() { "terminal".to_string() } else { s }
    };
    let mut kinds: Vec<String> = manifest["kinds"].as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).map(norm).collect())
        .unwrap_or_default();
    let default = norm(manifest["kind"].as_str().unwrap_or(""));
    // `kind` is the default: put it first.
    kinds.retain(|k| *k != default);
    kinds.insert(0, default);
    kinds
}

/// The kind to register: the one asked for (if the plugin supports it), else
/// the plugin's default.
fn choose_kind(manifest: &serde_json::Value, requested: Option<&str>) -> Result<String, String> {
    let kinds = manifest_kinds(manifest);
    match requested {
        None => Ok(kinds[0].clone()),
        Some(k) if kinds.iter().any(|s| s == k) => Ok(k.to_string()),
        Some(k) => Err(format!("this plugin doesn't support kind '{k}' (supports: {})", kinds.join(", "))),
    }
}

fn plugin_install(name: &str, requested_kind: Option<&str>) {
    // 1. Resolve to org/repo
    print!("resolving '{name}'... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let repo = resolve_repo(name).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        std::process::exit(1);
    });

    // Derive the plugin id (short name) and the repo binary name.
    // Short name: last segment after '/' if user passed org/repo directly, else the original name.
    let id = if name.contains('/') {
        name.split('/').last().unwrap_or(name)
            .trim_start_matches("mado-")  // strip conventional "mado-" prefix
    } else {
        name
    };
    // Repo binary name is the repo part of org/repo, e.g. "mado-clock"
    let repo_bin = repo.split('/').last().unwrap_or(id);

    println!("found {repo}");

    // Read mado-plugin.json first, so a bad --kind fails before downloading.
    let meta_url = format!("https://raw.githubusercontent.com/{repo}/HEAD/mado-plugin.json");
    let manifest: serde_json::Value = curl_get(&meta_url)
        .ok()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or(serde_json::Value::Null);
    let kind = choose_kind(&manifest, requested_kind).unwrap_or_else(|e| {
        eprintln!("mado: {e}");
        std::process::exit(1);
    });
    let icon = manifest["icon"].as_str().unwrap_or("").to_string();

    // 2. Fetch latest GitHub release
    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    print!("fetching latest release... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let json = curl_get(&api_url).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        eprintln!("      {repo} may not have a published GitHub release yet");
        std::process::exit(1);
    });
    let release: serde_json::Value = serde_json::from_str(&json).unwrap_or_else(|e| {
        eprintln!("\nmado: invalid release JSON: {e}");
        std::process::exit(1);
    });
    let tag = release["tag_name"].as_str().unwrap_or("unknown");
    println!("{tag}");

    // 3. Find the asset matching the current platform
    let triple = platform_triple();
    let asset_suffix = if cfg!(target_os = "windows") {
        format!("{repo_bin}-{triple}.exe")
    } else {
        format!("{repo_bin}-{triple}")
    };

    let empty = vec![];
    let assets = release["assets"].as_array().unwrap_or(&empty);
    let download_url = assets.iter()
        .find(|a| a["name"].as_str().map_or(false, |n| n == asset_suffix))
        .and_then(|a| a["browser_download_url"].as_str())
        .unwrap_or_else(|| {
            eprintln!("mado: no binary for {triple} in {repo} {tag}");
            eprintln!("      expected asset name: {asset_suffix}");
            std::process::exit(1);
        });

    // 4. Extract and verify checksum
    let checksum = extract_checksum(&release, &asset_suffix);
    if checksum.is_none() {
        eprintln!("warning: no checksum found for {asset_suffix} — proceeding without verification");
        eprintln!("         this is insecure; plugin maintainers should publish SHA256 checksums");
    }

    // 5. Download to plugins dir
    let dir = plugins_dir();
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| {
        eprintln!("mado: cannot create plugins dir: {e}");
        std::process::exit(1);
    });
    let bin_name = if cfg!(target_os = "windows") { format!("{id}.exe") } else { id.to_string() };
    let dest = dir.join(&bin_name);

    print!("downloading {asset_suffix}... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    curl_download(download_url, &dest, checksum.as_deref()).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        std::process::exit(1);
    });
    println!("done");

    // 6. Make executable on Unix
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&dest) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&dest, perms);
        }
    }

    // 5b. Codesign on macOS so the binary can be spawned by the signed app
    #[cfg(target_os = "macos")]
    {
        print!("signing... ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let status = std::process::Command::new("codesign")
            .args(["--force", "--sign", "Developer ID Application: Tom Dringer (FAG2987V9S)"])
            .arg(&dest)
            .status();
        match status {
            Ok(s) if s.success() => println!("done"),
            Ok(s) => eprintln!("warning: codesign exited with {s} — plugin may be blocked by macOS"),
            Err(e) => eprintln!("warning: codesign failed: {e} — plugin may be blocked by macOS"),
        }
    }

    // 7. Register in config (id + absolute path as command + kind + icon)
    let command = dest.to_string_lossy();
    plugin_register(id, &command, &kind, &icon);

    let others: Vec<String> = manifest_kinds(&manifest).into_iter().filter(|k| *k != kind).collect();
    println!("installed '{id}' ({kind})");
    if !others.is_empty() {
        println!("      also supports: {} — change `kind` in config.toml to switch", others.join(", "));
    }
    restart_mado();
}

/// `mado plugin update <name>` — download the latest release binary for an
/// already-registered plugin, overwriting the existing binary in place.
/// Does not touch the config (the plugin is already registered).
fn plugin_update(name: &str) {
    // Resolve id the same way install does
    let id = if name.contains('/') {
        name.split('/').last().unwrap_or(name)
            .trim_start_matches("mado-")
    } else {
        name
    };

    // Ensure the plugin is actually registered
    let cfg = Config::load();
    let plugin = cfg.plugins.iter().find(|p| p.id == id).unwrap_or_else(|| {
        eprintln!("mado: plugin '{id}' not installed — use 'mado plugin install {id}' first");
        std::process::exit(1);
    });

    print!("resolving '{id}'... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let repo = resolve_repo(name).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        std::process::exit(1);
    });
    let repo_bin = repo.split('/').last().unwrap_or(id);
    println!("found {repo}");

    let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
    print!("fetching latest release... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let json = curl_get(&api_url).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        eprintln!("      {repo} may not have a published GitHub release yet");
        std::process::exit(1);
    });
    let release: serde_json::Value = serde_json::from_str(&json).unwrap_or_else(|e| {
        eprintln!("\nmado: invalid release JSON: {e}");
        std::process::exit(1);
    });
    let tag = release["tag_name"].as_str().unwrap_or("unknown");
    println!("{tag}");

    let triple = platform_triple();
    let asset_suffix = if cfg!(target_os = "windows") {
        format!("{repo_bin}-{triple}.exe")
    } else {
        format!("{repo_bin}-{triple}")
    };

    let empty = vec![];
    let assets = release["assets"].as_array().unwrap_or(&empty);
    let download_url = assets.iter()
        .find(|a| a["name"].as_str().map_or(false, |n| n == asset_suffix))
        .and_then(|a| a["browser_download_url"].as_str())
        .unwrap_or_else(|| {
            eprintln!("mado: no binary for {triple} in {repo} {tag}");
            eprintln!("      expected asset name: {asset_suffix}");
            std::process::exit(1);
        });

    // Extract and verify checksum
    let checksum = extract_checksum(&release, &asset_suffix);
    if checksum.is_none() {
        eprintln!("warning: no checksum found for {asset_suffix} — proceeding without verification");
        eprintln!("         this is insecure; plugin maintainers should publish SHA256 checksums");
    }

    let dest = std::path::Path::new(&plugin.command);
    print!("downloading {asset_suffix}... ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    curl_download(download_url, dest, checksum.as_deref()).unwrap_or_else(|e| {
        eprintln!("\nmado: {e}");
        std::process::exit(1);
    });
    println!("done");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(dest) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(dest, perms);
        }
    }

    #[cfg(target_os = "macos")]
    {
        print!("signing... ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let status = std::process::Command::new("codesign")
            .args(["--force", "--sign", "Developer ID Application: Tom Dringer (FAG2987V9S)"])
            .arg(dest)
            .status();
        match status {
            Ok(s) if s.success() => println!("done"),
            Ok(s) => eprintln!("warning: codesign exited with {s} — plugin may be blocked by macOS"),
            Err(e) => eprintln!("warning: codesign failed: {e} — plugin may be blocked by macOS"),
        }
    }

    println!("updated '{id}' to {tag}");
    restart_mado();
}

/// Low-level: append a [[plugins]] entry to config.toml.
/// Called by both plugin_install and plugin_add.
fn plugin_register(id: &str, command: &str, kind: &str, icon: &str) {
    if id.is_empty() || id.contains('"') || id.contains('\n') {
        eprintln!("mado: invalid plugin id '{id}'");
        std::process::exit(1);
    }

    let path = plugin_config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Check for duplicate
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let cfg: Config = toml::from_str(&existing).unwrap_or_default();
    if cfg.plugins.iter().any(|p| p.id == id) {
        eprintln!("mado: plugin '{id}' is already registered");
        std::process::exit(1);
    }

    let kind_line = if config::PLUGIN_KINDS.contains(&kind) { format!("kind    = \"{kind}\"\n") } else { String::new() };
    let icon_line = if !icon.is_empty() { format!("icon    = \"{icon}\"\n") } else { String::new() };
    let block = format!("\n[[plugins]]\nid      = \"{id}\"\ncommand = \"{command}\"\n{kind_line}{icon_line}");
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true).append(true).open(&path)
        .unwrap_or_else(|e| { eprintln!("mado: cannot open config: {e}"); std::process::exit(1); });
    file.write_all(block.as_bytes())
        .unwrap_or_else(|e| { eprintln!("mado: cannot write config: {e}"); std::process::exit(1); });
}

/// `mado plugin add <id> <command>` — register any binary directly.
fn plugin_add(id: &str, command: &str) {
    if command.is_empty() || command.contains('"') || command.contains('\n') {
        eprintln!("mado: invalid command '{command}'");
        std::process::exit(1);
    }
    if !command_exists(command) {
        eprintln!("mado: command '{command}' not found — give an absolute path or a binary on $PATH");
        eprintln!("      to install a plugin from the registry, use: mado plugin install <name>");
        std::process::exit(1);
    }
    plugin_register(id, command, "", "");
    println!("registered plugin '{id}' — restart Mado to activate");
}

/// True if the program part of `command` (its first word) is an existing file
/// path or a binary found on $PATH.
fn command_exists(command: &str) -> bool {
    let Some(program) = command.split_whitespace().next() else { return false };
    if program.contains('/') {
        return std::path::Path::new(program).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

fn plugin_remove(id: &str) {
    let path = plugin_config_path();
    let content = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        eprintln!("mado: no config file found");
        std::process::exit(1);
    });

    let cfg: Config = toml::from_str(&content).unwrap_or_default();
    let plugin = cfg.plugins.iter().find(|p| p.id == id).unwrap_or_else(|| {
        eprintln!("mado: plugin '{id}' not found");
        std::process::exit(1);
    });

    // Delete the binary if it lives inside the managed plugins dir
    let managed = plugins_dir();
    let cmd_path = std::path::Path::new(&plugin.command);
    if cmd_path.starts_with(&managed) && cmd_path.exists() {
        let _ = std::fs::remove_file(cmd_path);
    }

    let new_content = remove_plugin_block(&content, id);
    std::fs::write(&path, &new_content)
        .unwrap_or_else(|e| { eprintln!("mado: cannot write config: {e}"); std::process::exit(1); });

    println!("removed plugin '{id}' — restart Mado to deactivate");
}

fn plugin_list() {
    let cfg = Config::load();
    if cfg.plugins.is_empty() {
        println!("no plugins installed");
        return;
    }
    for p in &cfg.plugins {
        let kind = if p.kind.is_empty() { "terminal" } else { p.kind.as_str() };
        println!("{:<20} {:<9} {}", p.id, kind, p.command);
    }
}

/// Remove the `[[plugins]]` block whose `id` field matches `target_id`.
/// Preserves all other content and comments exactly.
fn remove_plugin_block(content: &str, target_id: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let had_trailing_newline = content.ends_with('\n');
    let mut result: Vec<&str> = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        if lines[i].trim() == "[[plugins]]" {
            // Collect indices of this block: from [[plugins]] up to (not including) the next section header
            let mut block: Vec<usize> = vec![i];
            let mut j = i + 1;
            while j < lines.len() {
                if lines[j].trim().starts_with('[') { break; }
                block.push(j);
                j += 1;
            }
            // Check if this block contains `id = "target_id"`
            let needle = format!("\"{}\"", target_id);
            let is_target = block.iter().any(|&k| {
                let t = lines[k].trim();
                t.starts_with("id") && t.contains(needle.as_str())
            });
            if !is_target {
                for &k in &block {
                    result.push(lines[k]);
                }
            }
            i = j;
            continue;
        }
        result.push(lines[i]);
        i += 1;
    }

    let mut s = result.join("\n");
    if had_trailing_newline || s.ends_with('\n') {
        if !s.ends_with('\n') { s.push('\n'); }
    }
    // Collapse more than two consecutive blank lines
    while s.contains("\n\n\n\n") {
        s = s.replace("\n\n\n\n", "\n\n\n");
    }
    s
}

/// Finishing a mouse drag puts the selected text on the clipboard, like most
/// terminals. The selection stays highlighted until the next keystroke or click.
fn copy_on_select(registry: &TerminalRegistry, id: NodeId, norm: ((usize, usize), (usize, usize))) {
    let text = registry.get_selection_text(id, norm);
    if !text.is_empty() {
        clipboard::set_text(&text);
    }
}

#[cfg(test)]
mod plugin_cli_tests {
    use super::{choose_kind, command_exists, lookup_registry, manifest_kinds, normalize_plugin_name, parse_install_args};

    fn strs(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn install_args_take_an_optional_kind() {
        assert_eq!(parse_install_args(&strs(&["clock"])), Ok(("clock".into(), None)));
        assert_eq!(parse_install_args(&strs(&["clock", "--kind", "Terminal"])),
                   Ok(("clock".into(), Some("terminal".into()))));
        assert_eq!(parse_install_args(&strs(&["--kind=pixel", "clock"])),
                   Ok(("clock".into(), Some("pixel".into()))));
        assert!(parse_install_args(&strs(&["clock", "--kind", "ansi"])).unwrap_err().contains("unknown kind"));
        assert!(parse_install_args(&strs(&["clock", "--kind"])).is_err());
        assert!(parse_install_args(&strs(&[])).is_err());
        assert!(parse_install_args(&strs(&["a", "b"])).is_err());
    }

    #[test]
    fn manifest_kinds_put_the_default_first() {
        let both = serde_json::json!({"kind": "pixel", "kinds": ["terminal", "pixel"]});
        assert_eq!(manifest_kinds(&both), ["pixel", "terminal"]);
        assert_eq!(manifest_kinds(&serde_json::json!({"kind": "pixel"})), ["pixel"]);
        assert_eq!(manifest_kinds(&serde_json::Value::Null), ["terminal"]);
    }

    #[test]
    fn choose_kind_checks_the_plugin_supports_it() {
        let both = serde_json::json!({"kind": "pixel", "kinds": ["pixel", "terminal"]});
        let pixel_only = serde_json::json!({"kind": "pixel"});
        assert_eq!(choose_kind(&both, None).unwrap(), "pixel");
        assert_eq!(choose_kind(&both, Some("terminal")).unwrap(), "terminal");
        assert!(choose_kind(&pixel_only, Some("terminal")).unwrap_err().contains("supports: pixel"));
    }

    fn registry() -> serde_json::Value {
        serde_json::json!({
            "clock":      "tomdringer/mado-clock",
            "world-time": "tomdringer/mado-world-time",
        })
    }

    #[test]
    fn normalize_handles_case_spaces_underscores_and_prefix() {
        assert_eq!(normalize_plugin_name("World Time"), "world-time");
        assert_eq!(normalize_plugin_name("world_time"), "world-time");
        assert_eq!(normalize_plugin_name(" mado-world-time "), "world-time");
        assert_eq!(normalize_plugin_name("clock"), "clock");
    }

    #[test]
    fn lookup_finds_loosely_typed_names() {
        assert_eq!(lookup_registry(&registry(), "World Time").unwrap(), "tomdringer/mado-world-time");
        assert_eq!(lookup_registry(&registry(), "CLOCK").unwrap(), "tomdringer/mado-clock");
    }

    #[test]
    fn lookup_miss_lists_available_names_sorted() {
        let err = lookup_registry(&registry(), "Mado Browser").unwrap_err();
        assert!(err.contains("'Mado Browser' not found"));
        assert!(err.contains("available: clock, world-time"));
    }

    #[test]
    fn command_exists_checks_path_and_first_word_only() {
        assert!(command_exists("sh"));
        assert!(command_exists("/bin/sh -c true"));
        assert!(!command_exists("Time"));
        assert!(!command_exists("/no/such/binary"));
        assert!(!command_exists("   "));
    }
}

#[cfg(test)]
mod pane_geometry_tests {
    use super::*;

    #[test]
    fn pane_term_size_matches_slint_image_area() {
        // ui/pane_view.slint: Image { width: parent.width - 40px; height: parent.height - 28px }
        assert_eq!(pane_term_size(800.0, 600.0), (760.0, 572.0));
    }
}

#[cfg(test)]
mod project_path_message_tests {
    use super::*;

    #[test]
    fn message_names_the_project_and_the_fix() {
        let (title, msg) = missing_project_path_message("MDO");
        assert_eq!(title, "No folder set for MDO");
        assert!(msg.contains("mado projects"));
        assert!(msg.contains("[MDO]"));
    }
}

#[cfg(test)]
mod tasku_button_tests {
    use super::tasku_button_command;

    // ── helpers ───────────────────────────────────────────────────────────────

    /// Buttons whose command is `\x02tasku <subcmd>{pf}\n` — inline-exec
    /// protocol, project filter appended before the newline.
    const FILTERED_BUTTONS: &[(&str, &str)] = &[
        ("List",        "\x02tasku list"),
        ("Today",       "\x02tasku list --today"),
        ("Tmrw",        "\x02tasku list --tomorrow"),
        ("Overdue",     "\x02tasku list --overdue"),
        ("Backlog",     "\x02tasku list --status backlog"),
        ("Todo",        "\x02tasku list --status todo"),
        ("In Progress", "\x02tasku list --status in_progress"),
        ("Done",        "\x02tasku list --status done"),
        ("Cancelled",   "\x02tasku list --status cancelled"),
        ("Archived",    "\x02tasku list --status archived"),
    ];

    // ── list / filter buttons ────────────────────────────────────────────────

    #[test]
    fn list_no_project() {
        let cmd = tasku_button_command("List", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list\n");
    }

    #[test]
    fn list_with_project() {
        let cmd = tasku_button_command("List", " --project \"Mado Browser\"", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --project \"Mado Browser\"\n");
    }

    #[test]
    fn list_all_ignores_project_filter() {
        // "List all" always shows every task regardless of active project.
        let with    = tasku_button_command("List all", " --project Mado", "", "").unwrap();
        let without = tasku_button_command("List all", "", "", "").unwrap();
        assert_eq!(with, without);
        assert_eq!(with, "\x02tasku list\n");
    }

    #[test]
    fn today_no_project() {
        let cmd = tasku_button_command("Today", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --today\n");
    }

    #[test]
    fn today_with_project() {
        let cmd = tasku_button_command("Today", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --today --project Mado\n");
    }

    #[test]
    fn tmrw_no_project() {
        let cmd = tasku_button_command("Tmrw", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --tomorrow\n");
    }

    #[test]
    fn tmrw_with_project() {
        let cmd = tasku_button_command("Tmrw", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --tomorrow --project Mado\n");
    }

    #[test]
    fn overdue_no_project() {
        let cmd = tasku_button_command("Overdue", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --overdue\n");
    }

    #[test]
    fn overdue_with_project() {
        let cmd = tasku_button_command("Overdue", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --overdue --project Mado\n");
    }

    #[test]
    fn todo_no_project() {
        let cmd = tasku_button_command("Todo", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status todo\n");
    }

    #[test]
    fn todo_with_project() {
        let cmd = tasku_button_command("Todo", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status todo --project Mado\n");
    }

    #[test]
    fn in_progress_no_project() {
        let cmd = tasku_button_command("In Progress", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status in_progress\n");
    }

    #[test]
    fn in_progress_with_project() {
        let cmd = tasku_button_command("In Progress", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status in_progress --project Mado\n");
    }

    #[test]
    fn backlog_no_project() {
        let cmd = tasku_button_command("Backlog", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status backlog\n");
    }

    #[test]
    fn cancelled_no_project() {
        let cmd = tasku_button_command("Cancelled", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status cancelled\n");
    }

    #[test]
    fn archived_no_project() {
        let cmd = tasku_button_command("Archived", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status archived\n");
    }

    #[test]
    fn done_no_project() {
        let cmd = tasku_button_command("Done", "", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status done\n");
    }

    #[test]
    fn done_with_project() {
        let cmd = tasku_button_command("Done", " --project Mado", "", "").unwrap();
        assert_eq!(cmd, "\x02tasku list --status done --project Mado\n");
    }

    // ── Add/Edit/Delete return to the active status filter ───────────────────

    #[test]
    fn add_returns_to_active_filter() {
        // No filter (e.g. "List" view)
        let cmd = tasku_button_command("Add", "", "", "").unwrap();
        assert_eq!(cmd, "\x03tasku add -i; tasku list\n");
        // Todo filter
        let cmd = tasku_button_command("Add", "", " --status todo", "").unwrap();
        assert_eq!(cmd, "\x03tasku add -i; tasku list --status todo\n");
        // Done filter with project
        let cmd = tasku_button_command("Add", " --project \"Mado\"", " --status done", "").unwrap();
        assert_eq!(cmd, "\x03tasku add -i; tasku list --status done --project \"Mado\"\n");
    }

    #[test]
    fn edit_returns_to_active_filter() {
        let cmd = tasku_button_command("Edit", " --project \"Mado\"", " --status todo", "42").unwrap();
        assert_eq!(cmd, "\x03tasku edit 42 -i; tasku list --status todo --project \"Mado\"\n");
        let cmd = tasku_button_command("Edit", "", " --today", "42").unwrap();
        assert_eq!(cmd, "\x03tasku edit 42 -i; tasku list --today\n");
    }

    #[test]
    fn delete_returns_to_active_filter() {
        let cmd = tasku_button_command("Delete", " --project \"Mado\"", " --status done", "42").unwrap();
        assert_eq!(cmd, "\x03tasku delete 42 -f; tasku list --status done --project \"Mado\"\n");
    }

    // ── project filter is ignored by Add / Edit / Delete / SQL ───────────────

    #[test]
    fn add_respects_project_filter() {
        let with    = tasku_button_command("Add", " --project \"Mado\"", "", "").unwrap();
        let without = tasku_button_command("Add", "", "", "").unwrap();
        assert_eq!(with,    "\x03tasku add -i; tasku list --project \"Mado\"\n");
        assert_eq!(without, "\x03tasku add -i; tasku list\n");
    }

    #[test]
    fn sql_ignores_project_filter() {
        let with    = tasku_button_command("SQL", " --project Mado", "", "").unwrap();
        let without = tasku_button_command("SQL", "", "", "").unwrap();
        assert_eq!(with, without);
        // SQL uses the inline-exec protocol to open a query prompt in MadoList.
        assert_eq!(with, "\x02SQL\n");
    }

    #[test]
    fn edit_respects_project_filter() {
        let with    = tasku_button_command("Edit", " --project \"Mado\"", "", "42").unwrap();
        let without = tasku_button_command("Edit", "", "", "42").unwrap();
        assert_eq!(with,    "\x03tasku edit 42 -i; tasku list --project \"Mado\"\n");
        assert_eq!(without, "\x03tasku edit 42 -i; tasku list\n");
    }

    #[test]
    fn delete_respects_project_filter() {
        let with    = tasku_button_command("Delete", " --project \"Mado\"", "", "42").unwrap();
        let without = tasku_button_command("Delete", "", "", "42").unwrap();
        assert_eq!(with,    "\x03tasku delete 42 -f; tasku list --project \"Mado\"\n");
        assert_eq!(without, "\x03tasku delete 42 -f; tasku list\n");
    }

    // ── Edit / Delete require a selected task ID ─────────────────────────────

    #[test]
    fn edit_with_selection() {
        let cmd = tasku_button_command("Edit", "", "", "42").unwrap();
        assert_eq!(cmd, "\x03tasku edit 42 -i; tasku list\n");
    }

    #[test]
    fn edit_without_selection_returns_none() {
        assert!(tasku_button_command("Edit", "", "", "").is_none());
    }

    #[test]
    fn delete_with_selection() {
        let cmd = tasku_button_command("Delete", "", "", "42").unwrap();
        assert_eq!(cmd, "\x03tasku delete 42 -f; tasku list\n");
    }

    #[test]
    fn delete_without_selection_returns_none() {
        assert!(tasku_button_command("Delete", "", "", "").is_none());
    }

    // ── interactive commands start with Ctrl-C; filter commands use STX ────────

    #[test]
    fn interactive_commands_start_with_ctrl_c() {
        // Add / Edit / Delete interrupt MadoList and hand off to the shell.
        for (label, pf, sf, sel) in [("Add", "", "", ""), ("Edit", "", "", "1"), ("Delete", "", "", "1")] {
            let cmd = tasku_button_command(label, pf, sf, sel)
                .unwrap_or_else(|| panic!("{label} returned None"));
            assert!(cmd.starts_with('\x03'), "{label}: expected \\x03 prefix, got {cmd:?}");
        }
    }

    #[test]
    fn filter_commands_start_with_stx() {
        // Filter / display commands use the STX inline-exec protocol.
        let filter_cases = [
            ("List",        "",  "",  ""),
            ("List all",    "",  "",  ""),
            ("Today",       "",  "",  ""),
            ("Tmrw",        "",  "",  ""),
            ("Overdue",     "",  "",  ""),
            ("Backlog",     "",  "",  ""),
            ("Todo",        "",  "",  ""),
            ("In Progress", "",  "",  ""),
            ("Done",        "",  "",  ""),
            ("Cancelled",   "",  "",  ""),
            ("Archived",    "",  "",  ""),
            ("SQL",         "",  "",  ""),
        ];
        for (label, pf, sf, sel) in filter_cases {
            let cmd = tasku_button_command(label, pf, sf, sel)
                .unwrap_or_else(|| panic!("{label} returned None"));
            assert!(cmd.starts_with('\x02'), "{label}: expected \\x02 prefix, got {cmd:?}");
        }
    }

    // ── all commands end with a newline ───────────────────────────────────────

    #[test]
    fn all_commands_end_with_newline() {
        let cases = [
            ("Add",         "",  "",  ""),
            ("List",        "",  "",  ""),
            ("List all",    "",  "",  ""),
            ("Today",       "",  "",  ""),
            ("Tmrw",        "",  "",  ""),
            ("Overdue",     "",  "",  ""),
            ("Backlog",     "",  "",  ""),
            ("Todo",        "",  "",  ""),
            ("In Progress", "",  "",  ""),
            ("Done",        "",  "",  ""),
            ("Cancelled",   "",  "",  ""),
            ("Archived",    "",  "",  ""),
            ("SQL",         "",  "",  ""),
            ("Edit",        "",  "",  "1"),
            ("Delete",      "",  "",  "1"),
        ];
        for (label, pf, sf, sel) in cases {
            let cmd = tasku_button_command(label, pf, sf, sel)
                .unwrap_or_else(|| panic!("{label} returned None"));
            assert!(
                cmd.ends_with('\n'),
                "{label}: expected trailing newline, got {cmd:?}"
            );
        }
    }

    // ── unknown label returns None ────────────────────────────────────────────

    #[test]
    fn unknown_label_returns_none() {
        assert!(tasku_button_command("Foo", "", "", "").is_none());
        assert!(tasku_button_command("", "", "", "").is_none());
    }

    // ── project filter is appended at the right position ─────────────────────

    #[test]
    fn project_filter_position_for_all_filtered_buttons() {
        let pf = " --project MyApp";
        for (label, prefix) in FILTERED_BUTTONS {
            let cmd = tasku_button_command(label, pf, "", "").unwrap();
            let expected = format!("{prefix}{pf}\n");
            assert_eq!(cmd, expected, "button: {label}");
        }
    }
}
