// ── Text selection helpers ────────────────────────────────────────────────────
//
// Pure, UI-free pieces of the text-interaction contract (DEVELOPMENT.md):
// word boundaries for double-click, and click-count tracking for
// double/triple-click. No Slint, no registry — fully unit-testable.

use std::time::{Duration, Instant};

/// Max gap between presses that still counts as a multi-click.
pub const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(400);

/// Characters treated as part of a word (in addition to alphanumerics), so
/// double-clicking a path, URL or flag selects all of it.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~' | ':' | '@' | '+' | '=' | '%' | '?' | '&' | '#')
}

/// Inclusive (start, end) column range of the word under `col`.
/// On whitespace or punctuation, selects just that one cell.
pub fn word_bounds(row: &[char], col: usize) -> (usize, usize) {
    if row.is_empty() { return (0, 0); }
    let col = col.min(row.len() - 1);
    if !is_word_char(row[col]) { return (col, col); }
    let mut start = col;
    while start > 0 && is_word_char(row[start - 1]) { start -= 1; }
    let mut end = col;
    while end + 1 < row.len() && is_word_char(row[end + 1]) { end += 1; }
    (start, end)
}

/// Tracks consecutive presses so a pane can tell single, double and triple
/// clicks apart. Slint's TouchArea does not report a click count itself.
#[derive(Default)]
pub struct ClickCounter {
    last: Option<(Instant, u64, (usize, usize), u8)>,
}

impl ClickCounter {
    /// Register a press on `pane` at `cell`; returns 1, 2 or 3 (cycles 3 → 1).
    pub fn press(&mut self, now: Instant, pane: u64, cell: (usize, usize)) -> u8 {
        let count = match self.last {
            Some((t, p, c, n))
                if p == pane && c.1 == cell.1
                    && now.duration_since(t) <= MULTI_CLICK_INTERVAL => if n >= 3 { 1 } else { n + 1 },
            _ => 1,
        };
        self.last = Some((now, pane, cell, count));
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> { s.chars().collect() }

    #[test]
    fn word_in_middle() {
        assert_eq!(word_bounds(&chars("git commit -m"), 6), (4, 9));
    }

    #[test]
    fn path_is_one_word() {
        assert_eq!(word_bounds(&chars("cd ~/Projects/mado now"), 8), (3, 17));
    }

    #[test]
    fn whitespace_selects_single_cell() {
        assert_eq!(word_bounds(&chars("a  b"), 1), (1, 1));
    }

    #[test]
    fn col_past_end_is_clamped() {
        assert_eq!(word_bounds(&chars("abc"), 10), (0, 2));
    }

    #[test]
    fn empty_row() {
        assert_eq!(word_bounds(&[], 3), (0, 0));
    }

    #[test]
    fn click_counts_cycle_single_double_triple() {
        let mut c = ClickCounter::default();
        let t = Instant::now();
        assert_eq!(c.press(t, 1, (2, 0)), 1);
        assert_eq!(c.press(t + Duration::from_millis(100), 1, (2, 0)), 2);
        assert_eq!(c.press(t + Duration::from_millis(200), 1, (3, 0)), 3);
        assert_eq!(c.press(t + Duration::from_millis(300), 1, (3, 0)), 1);
    }

    #[test]
    fn slow_click_resets() {
        let mut c = ClickCounter::default();
        let t = Instant::now();
        c.press(t, 1, (0, 0));
        assert_eq!(c.press(t + Duration::from_millis(900), 1, (0, 0)), 1);
    }

    #[test]
    fn different_row_or_pane_resets() {
        let mut c = ClickCounter::default();
        let t = Instant::now();
        c.press(t, 1, (0, 0));
        assert_eq!(c.press(t, 1, (0, 1)), 1);
        assert_eq!(c.press(t, 2, (0, 1)), 1);
    }
}
