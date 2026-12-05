// ── Terminal emulation via libghostty-vt ──────────────────────────────────────
//
// `Term` wraps Ghostty's VT core (`libghostty_vt::Terminal`): escape-sequence
// parsing, screen state, scrollback, wrapping, insert mode, alt screen, etc.
// It replaces Mado's former home-made emulator (terminal_state.rs).
//
// libghostty-vt types are !Send, so a `Term` lives on the main thread inside
// its `PtySession`; the PTY reader thread only forwards raw bytes over a
// channel (see pty_session.rs).
//
// Ghostty knows nothing about two Mado-specific behaviours, so a small vte
// scanner runs alongside it:
//   • OSC 9001 ; <path>  — a plugin asks Mado to open a file in the main pane
//   • the first full-screen erase (ED 2/3) on the primary screen — marks the
//     shell theme's background colour, which the renderer draws transparent
//     (the "glassy" panes)

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use libghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use libghostty_vt::screen::{CellWide, Screen};
use libghostty_vt::style::RgbColor;
use libghostty_vt::terminal::{Mode, Options, Point, PointCoordinate, ScrollViewport};
use libghostty_vt::Terminal;

pub const DEFAULT_FG: RgbColor = RgbColor { r: 0xCC, g: 0xCC, b: 0xCC };
pub const DEFAULT_BG: RgbColor = RgbColor { r: 0x1E, g: 0x20, b: 0x30 };

/// Lines of scrollback kept per pane.
const MAX_SCROLLBACK: usize = 3000;

/// The PTY writer, shared between user input and Ghostty's replies to
/// terminal queries (cursor position reports, device attributes, …).
pub type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

pub struct Term {
    pub terminal: Terminal<'static, 'static>,
    pub render_state: RenderState<'static>,
    pub row_it: RowIterator<'static>,
    pub cell_it: CellIterator<'static>,
    scanner: vte::Parser,
    side: SideChannel,
    /// Shell theme background, drawn transparent. Set by the renderer from
    /// the screen right after the first full-screen erase.
    pub theme_bg: Option<[u8; 3]>,
}

/// State collected by the vte side scanner.
#[derive(Default)]
struct SideChannel {
    pending_open_file: Option<String>,
    saw_full_erase: bool,
}

impl vte::Perform for SideChannel {
    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        if params.len() >= 2 && params[0] == b"9001" {
            if let Ok(path) = std::str::from_utf8(params[1]) {
                let path = path.trim();
                if !path.is_empty() {
                    self.pending_open_file = Some(path.to_string());
                }
            }
        }
    }

    fn csi_dispatch(&mut self, params: &vte::Params, intermediates: &[u8], _ignore: bool, action: char) {
        if action == 'J' && intermediates.is_empty() {
            let mode = params.iter().next().and_then(|p| p.first().copied()).unwrap_or(0);
            if mode == 2 || mode == 3 {
                self.saw_full_erase = true;
            }
        }
    }
}

impl Term {
    /// Create a terminal. `writer` receives Ghostty's replies to queries;
    /// `bell` is set whenever the program rings the bell.
    pub fn new(cols: usize, rows: usize, writer: Option<SharedWriter>, bell: Arc<AtomicBool>) -> Self {
        let mut terminal = Terminal::new(Options {
            cols: cols.max(1) as u16,
            rows: rows.max(1) as u16,
            max_scrollback: MAX_SCROLLBACK,
        }).expect("libghostty: Terminal::new failed");
        let _ = terminal.set_default_fg_color(Some(DEFAULT_FG));
        let _ = terminal.set_default_bg_color(Some(DEFAULT_BG));
        let _ = terminal.on_bell(move |_| bell.store(true, Ordering::Relaxed));
        if let Some(writer) = writer {
            let _ = terminal.on_pty_write(move |_, data| {
                if let Ok(mut w) = writer.lock() {
                    let _ = w.write_all(data);
                    let _ = w.flush();
                }
            });
        }
        Term {
            terminal,
            render_state: RenderState::new().expect("libghostty: RenderState::new failed"),
            row_it: RowIterator::new().expect("libghostty: RowIterator::new failed"),
            cell_it: CellIterator::new().expect("libghostty: CellIterator::new failed"),
            scanner: vte::Parser::new(),
            side: SideChannel::default(),
            theme_bg: None,
        }
    }

    /// Feed program output (or injected bytes) into the terminal.
    pub fn write(&mut self, data: &[u8]) {
        for &b in data {
            self.scanner.advance(&mut self.side, b);
        }
        self.terminal.vt_write(data);
    }

    /// True once per terminal, after the first full-screen erase on the
    /// primary screen; the renderer then samples the theme background.
    pub fn wants_theme_bg_sample(&self) -> bool {
        self.theme_bg.is_none() && self.side.saw_full_erase && !self.in_alt_screen()
    }

    pub fn resize(&mut self, cols: usize, rows: usize, cell_w: usize, cell_h: usize) {
        let _ = self.terminal.resize(cols.max(1) as u16, rows.max(1) as u16, cell_w as u32, cell_h as u32);
    }

    pub fn cols(&self) -> usize { self.terminal.cols().map_or(1, |c| c as usize) }
    pub fn rows(&self) -> usize { self.terminal.rows().map_or(1, |r| r as usize) }

    /// Cursor (col, row) on the active screen.
    pub fn cursor(&self) -> (usize, usize) {
        (
            self.terminal.cursor_x().map_or(0, |x| x as usize),
            self.terminal.cursor_y().map_or(0, |y| y as usize),
        )
    }

    /// True while a full-screen app (nvim, helix, less…) uses the alt screen.
    pub fn in_alt_screen(&self) -> bool {
        matches!(self.terminal.active_screen(), Ok(Screen::Alternate))
    }

    /// True when the running program asked for bracketed paste (mode 2004).
    pub fn bracketed_paste(&self) -> bool {
        self.terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false)
    }

    /// Working directory reported by the shell via OSC 7, as a plain path.
    pub fn cwd(&self) -> Option<String> {
        let pwd = self.terminal.pwd().ok()?;
        let path = match pwd.strip_prefix("file://") {
            // "hostname/absolute/path" → "/absolute/path"
            Some(rest) => rest.find('/').map(|i| &rest[i..]).unwrap_or(rest),
            None => pwd,
        };
        (!path.is_empty()).then(|| path.to_string())
    }

    /// Consume a pending OSC 9001 open-file request.
    pub fn take_open_file(&mut self) -> Option<String> {
        self.side.pending_open_file.take()
    }

    /// Scroll the view by `delta_rows`: positive = toward older output.
    pub fn scroll_view(&mut self, delta_rows: i32) {
        self.terminal.scroll_viewport(ScrollViewport::Delta(-(delta_rows as isize)));
    }

    /// Jump back to the live (bottom) view.
    pub fn scroll_to_bottom(&mut self) {
        self.terminal.scroll_viewport(ScrollViewport::Bottom);
    }

    /// Characters of one row of the current view (row 0 = top of the pane),
    /// one per column. Blank cells and wide-character spacers are ' '.
    pub fn row_chars(&self, row: usize) -> Vec<char> {
        let cols = self.cols();
        (0..cols).map(|x| {
            let point = Point::Viewport(PointCoordinate { x: x as u16, y: row as u32 });
            self.terminal.grid_ref(point).ok()
                .and_then(|g| g.cell().ok())
                .and_then(|c| {
                    if matches!(c.wide(), Ok(CellWide::SpacerTail | CellWide::SpacerHead)) {
                        return None;
                    }
                    c.codepoint().ok().and_then(char::from_u32)
                })
                .filter(|&ch| ch != '\0')
                .unwrap_or(' ')
        }).collect()
    }

    /// The screen and scrollback as VT bytes (colours preserved), keeping at
    /// most the last `max_lines` lines. Used to restore a pane's history
    /// when a workspace is reopened. `None` while in the alt screen.
    pub fn snapshot_vt(&self, max_lines: usize) -> Option<Vec<u8>> {
        if self.in_alt_screen() { return None; }
        let opts = FormatterOptions::new().with_format(Format::Vt).with_trim(true);
        let mut f = Formatter::new(&self.terminal, opts).ok()?;
        let bytes = f.format_alloc(None).ok()?;
        let bytes: &[u8] = &bytes;
        // Keep the tail: find the start of the last `max_lines` lines.
        let mut start = 0;
        let mut seen = 0;
        for (i, &b) in bytes.iter().enumerate().rev() {
            if b == b'\n' {
                seen += 1;
                if seen > max_lines { start = i + 1; break; }
            }
        }
        Some(bytes[start..].to_vec())
    }

    /// Write `history` into the terminal, then scroll it all above the view
    /// so the visible screen starts clean and the user can scroll up to it.
    pub fn restore_history(&mut self, history: &[u8]) {
        if history.is_empty() { return; }
        // Bypass the side scanner: restored content must not count as the
        // shell's first full-screen erase.
        self.terminal.vt_write(history);
        let push = "\r\n".repeat(self.rows());
        self.terminal.vt_write(push.as_bytes());
        self.terminal.vt_write(b"\x1b[0m\x1b[H");
    }

    /// Clear the visible screen (not scrollback) and draw `banner` from the
    /// top-left. Used to re-centre the welcome banner after a resize.
    pub fn redraw_banner(&mut self, banner: &[u8]) {
        self.terminal.vt_write(b"\x1b[0m\x1b[H\x1b[2J");
        self.terminal.vt_write(banner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(cols: usize, rows: usize) -> Term {
        Term::new(cols, rows, None, Arc::new(AtomicBool::new(false)))
    }

    fn row(t: &Term, r: usize) -> String {
        t.row_chars(r).into_iter().collect::<String>().trim_end().to_string()
    }

    #[test]
    fn prints_text_and_moves_cursor() {
        let mut t = term(20, 3);
        t.write(b"hello");
        assert_eq!(row(&t, 0), "hello");
        assert_eq!(t.cursor(), (5, 0));
    }

    #[test]
    fn wraps_long_lines() {
        let mut t = term(5, 3);
        t.write(b"abcdefgh");
        assert_eq!(row(&t, 0), "abcde");
        assert_eq!(row(&t, 1), "fgh");
    }

    // Regression for MDO-185: bash inserts mid-line with ICH and IRM.
    #[test]
    fn ich_inserts_blanks_and_shifts_line_right() {
        let mut t = term(10, 2);
        t.write(b"abcdef\x1b[1;3H\x1b[2@");
        assert_eq!(row(&t, 0), "ab  cdef");
        assert_eq!(t.cursor().0, 2);
    }

    #[test]
    fn insert_mode_typing_mid_line_inserts_instead_of_overwriting() {
        let mut t = term(20, 1);
        t.write(b"echo hllo\x1b[1;7H\x1b[4hX\x1b[4l");
        assert_eq!(row(&t, 0), "echo hXllo");
        t.write(b"Y");
        assert_eq!(row(&t, 0), "echo hXYlo");
    }

    #[test]
    fn osc7_reports_cwd_as_plain_path() {
        let mut t = term(20, 2);
        t.write(b"\x1b]7;file://myhost/home/tom/Projects\x07");
        assert_eq!(t.cwd().as_deref(), Some("/home/tom/Projects"));
    }

    #[test]
    fn osc9001_requests_open_file_once() {
        let mut t = term(20, 2);
        t.write(b"\x1b]9001;/tmp/notes.md\x07");
        assert_eq!(t.take_open_file().as_deref(), Some("/tmp/notes.md"));
        assert_eq!(t.take_open_file(), None);
    }

    #[test]
    fn alt_screen_is_detected() {
        let mut t = term(20, 2);
        assert!(!t.in_alt_screen());
        t.write(b"\x1b[?1049h");
        assert!(t.in_alt_screen());
        t.write(b"\x1b[?1049l");
        assert!(!t.in_alt_screen());
    }

    #[test]
    fn bracketed_paste_mode_is_tracked() {
        let mut t = term(20, 2);
        assert!(!t.bracketed_paste());
        t.write(b"\x1b[?2004h");
        assert!(t.bracketed_paste());
    }

    #[test]
    fn scrolling_the_view_shows_older_lines() {
        let mut t = term(10, 2);
        t.write(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(row(&t, 0), "three");
        t.scroll_view(2);
        assert_eq!(row(&t, 0), "one");
        t.scroll_to_bottom();
        assert_eq!(row(&t, 0), "three");
    }

    #[test]
    fn full_erase_requests_theme_bg_sample_once() {
        let mut t = term(10, 2);
        assert!(!t.wants_theme_bg_sample());
        t.write(b"\x1b[48;2;1;2;3m\x1b[2J");
        assert!(t.wants_theme_bg_sample());
        t.theme_bg = Some([1, 2, 3]);
        assert!(!t.wants_theme_bg_sample());
    }

    #[test]
    fn restored_history_is_scrolled_above_a_clean_screen() {
        let mut t = term(10, 3);
        t.restore_history(b"old line\r\n");
        assert_eq!(row(&t, 0), "");
        t.scroll_view(10);
        assert!((0..3).any(|r| row(&t, r) == "old line"));
    }

    #[test]
    fn snapshot_keeps_text() {
        let mut t = term(20, 3);
        t.write(b"\x1b[31mred\x1b[0m plain");
        let snap = t.snapshot_vt(100).expect("snapshot");
        let s = String::from_utf8_lossy(&snap);
        assert!(s.contains("red") && s.contains("plain"), "snapshot was {s:?}");
    }
}
