use slint::SharedPixelBuffer;

use libghostty_vt::render::Dirty;

use super::font::FontRaster;
use super::ghostty_term::Term;

/// Returns true if `(col, row)` falls within a normalized selection.
fn in_selection(col: usize, row: usize, ((c0, r0), (c1, r1)): ((usize, usize), (usize, usize))) -> bool {
    if row < r0 || row > r1 { return false; }
    if r0 == r1 { col >= c0 && col <= c1 }
    else if row == r0 { col >= c0 }
    else if row == r1 { col <= c1 }
    else { true }
}

/// Blend `fg` 40% toward `bg` — how faint (dim) text is drawn.
fn faint(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    let mix = |f: u8, b: u8| ((f as u16 * 4 + b as u16 * 6) / 10) as u8;
    [mix(fg[0], bg[0]), mix(fg[1], bg[1]), mix(fg[2], bg[2])]
}

/// Render the terminal's current view into a pixel buffer.
///
/// `selection` is Mado's own selection, a normalized
/// `((start_col, start_row), (end_col, end_row))` in view coordinates
/// (row 0 = top of the pane). The terminal's default background and the
/// detected shell-theme background are drawn transparent so the Slint pane
/// background shows through.
pub fn render_terminal(
    term: &mut Term,
    font: &FontRaster,
    selection: Option<((usize, usize), (usize, usize))>,
    phys_w: usize,
    phys_h: usize,
) -> Option<SharedPixelBuffer<slint::Rgba8Pixel>> {
    let sample_theme_bg = term.wants_theme_bg_sample();
    let theme_bg = term.theme_bg;
    let mut sampled_bg: Option<[u8; 3]> = None;

    let Term { terminal, render_state, row_it, cell_it, .. } = term;
    let snapshot = render_state.update(terminal).ok()?;

    let colors = snapshot.colors().ok()?;
    let def_fg = [colors.foreground.r, colors.foreground.g, colors.foreground.b];
    let def_bg = [colors.background.r, colors.background.g, colors.background.b];

    let cols = snapshot.cols().ok()? as usize;
    let rows = snapshot.rows().ok()? as usize;
    let (cw, ch) = (font.cell_w, font.cell_h);

    // Use the exact physical pane size so Slint doesn't rescale the image
    // (which blurs it); any strip beyond the cell area stays transparent.
    let w = phys_w.max(cols * cw);
    let h = phys_h.max(rows * ch);
    if w == 0 || h == 0 {
        let _ = snapshot.set_dirty(Dirty::Clean);
        return None;
    }

    // Cursor is only reported while it is inside the current view.
    let cursor = if snapshot.cursor_visible().unwrap_or(false) {
        snapshot.cursor_viewport().ok().flatten().map(|p| (p.x as usize, p.y as usize))
    } else {
        None
    };

    let mut buf = vec![0u8; w * h * 4];
    let mut text = String::with_capacity(8);

    let mut row_iter = row_it.update(&snapshot).ok()?;
    let mut row_y = 0usize;
    while let Some(row) = row_iter.next() {
        if row_y >= rows { break; }
        let Ok(mut cell_iter) = cell_it.update(row) else { row_y += 1; continue };
        let mut col = 0usize;
        while let Some(cell) = cell_iter.next() {
            if col >= cols { break; }

            let glyph = if cell.graphemes_len().unwrap_or(0) > 0 {
                text.clear();
                if cell.graphemes_utf8(&mut text).is_ok() { text.chars().next().unwrap_or(' ') } else { ' ' }
            } else {
                ' '
            };

            let raw_fg = cell.fg_color().ok().flatten().map_or(def_fg, |c| [c.r, c.g, c.b]);
            let raw_bg = cell.bg_color().ok().flatten().map_or(def_bg, |c| [c.r, c.g, c.b]);
            if sample_theme_bg && row_y == rows - 1 && col == cols - 1 {
                sampled_bg = Some(raw_bg);
            }

            let (bold, is_faint, inverse) = if cell.has_styling().unwrap_or(false) {
                cell.style().map_or((false, false, false), |s| (s.bold, s.faint, s.inverse))
            } else {
                (false, false, false)
            };

            let is_selected = selection.map_or(false, |s| in_selection(col, row_y, s));
            let is_cursor = cursor == Some((col, row_y));

            let (mut fg, bg) = if is_cursor || inverse {
                (raw_bg, raw_fg)
            } else if is_selected {
                ([0xFF, 0xFF, 0xFF], [0x26, 0x4F, 0x78]) // classic selection highlight
            } else {
                (raw_fg, raw_bg)
            };
            if is_faint && !is_cursor && !is_selected {
                fg = faint(fg, bg);
            }

            let transparent = !is_cursor && !is_selected
                && (bg == def_bg || Some(bg) == theme_bg || Some(bg) == sampled_bg);
            let fg4 = [fg[0], fg[1], fg[2], 0xFF];
            let bg4 = [bg[0], bg[1], bg[2], if transparent { 0 } else { 0xFF }];

            let (dst_x, dst_y) = (col * cw, row_y * ch);
            font.render_char_into(&mut buf, glyph, fg4, bg4, dst_x, dst_y, w);
            if bold && glyph != ' ' && dst_x + cw < w {
                // Fake bold: overdraw the glyph 1px to the right.
                font.render_char_into(&mut buf, glyph, fg4, bg4, dst_x + 1, dst_y, w);
            }
            col += 1;
        }
        row_y += 1;
    }
    let _ = snapshot.set_dirty(Dirty::Clean);
    drop(row_iter);

    if sampled_bg.is_some() {
        term.theme_bg = sampled_bg;
    }

    let mut pixel_buf = SharedPixelBuffer::<slint::Rgba8Pixel>::new(w as u32, h as u32);
    pixel_buf.make_mut_bytes().copy_from_slice(&buf);
    Some(pixel_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_spans_rows() {
        let sel = ((3, 1), (2, 3));
        assert!(!in_selection(2, 1, sel));
        assert!(in_selection(3, 1, sel));
        assert!(in_selection(0, 2, sel));
        assert!(in_selection(2, 3, sel));
        assert!(!in_selection(3, 3, sel));
    }

    #[test]
    fn faint_blends_toward_background() {
        assert_eq!(faint([200, 200, 200], [0, 0, 0]), [80, 80, 80]);
    }
}
