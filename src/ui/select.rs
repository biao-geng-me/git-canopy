//! Mouse drag selection of text, like a terminal's: from the point the button went down to the
//! point under it, both included. Rows are drawn after a prefix that is never selected (graph
//! lanes, a wrapped row's blank +/- column), and rows of one wrapped line join back into it.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use unicode_width::UnicodeWidthChar;

/// A row of selectable text, ordered top to bottom: a graph line is `(i, 0)`, row `k` of
/// diff line `li` is `(li, k)`.
pub type Key = (usize, usize);

/// A column past the end of any row: where a drag past the bottom edge points.
pub const END: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Point {
    pub key: Key,
    /// Display column in the row's text.
    pub col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Point,
    pub head: Point,
}

impl Selection {
    pub fn bounds(&self) -> (Point, Point) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    /// The selected display columns of row `key`: from, and up to (exclusive; `None`: the
    /// selection goes on past the row's end).
    pub fn cols(&self, key: Key) -> Option<(usize, Option<usize>)> {
        let (lo, hi) = self.bounds();
        if key < lo.key || key > hi.key {
            return None;
        }
        let from = if key == lo.key { lo.col } else { 0 };
        Some((from, (key == hi.key).then(|| hi.col.saturating_add(1))))
    }
}

/// One row as drawn.
pub struct RowText {
    pub text: String,
    /// Where `text` starts, in columns from the content area's left edge (negative: panned).
    pub x0: isize,
    /// It continues the previous row's line (a wrapped row).
    pub joins: bool,
}

impl RowText {
    /// The column of `text` at `x` columns from the content area's left edge.
    pub fn col_at(&self, x: u16) -> usize {
        (x as isize - self.x0).max(0) as usize
    }
}

/// Display columns `from..to` of `s` (`None`: to the end); a wide character is in when it
/// starts inside.
pub fn slice_cols(s: &str, from: usize, to: Option<usize>) -> &str {
    let to = to.unwrap_or(usize::MAX);
    let (mut start, mut end) = (s.len(), s.len());
    let mut w = 0;
    for (i, c) in s.char_indices() {
        if w >= from && start == s.len() {
            start = i;
        }
        if w >= to {
            end = i;
            break;
        }
        w += c.width().unwrap_or(0);
    }
    &s[start.min(end)..end]
}

/// The selected text: rows from the first selected to the last (`next` gives the row after
/// one), each its selected columns, rows of one line joined, lines separated by newlines.
pub fn text(sel: &Selection, mut row: impl FnMut(Key) -> Option<RowText>, next: impl Fn(Key) -> Key) -> String {
    let (lo, hi) = sel.bounds();
    let mut out = String::new();
    let (mut key, mut first) = (lo.key, true);
    loop {
        if let (Some(r), Some((from, to))) = (row(key), sel.cols(key)) {
            if !first && !r.joins {
                out.push('\n');
            }
            out.push_str(slice_cols(&r.text, from, to));
            first = false;
        }
        if key >= hi.key {
            return out;
        }
        key = next(key);
    }
}

/// Paint the selected columns `cols` of `row`, drawn on screen row `y` of `area`, with
/// background `bg`: to the area's edge when the selection goes on past the row.
pub fn paint(buf: &mut Buffer, area: Rect, y: u16, row: &RowText, cols: (usize, Option<usize>), bg: Color) {
    let width = row.text.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
    let (from, to) = cols;
    let to = to.map_or(area.width as isize, |t| row.x0 + t.min(width.max(from + 1)) as isize);
    let from = row.x0 + from as isize;
    for x in from.max(0)..to.min(area.width as isize) {
        if let Some(cell) = buf.cell_mut((area.x + x as u16, y)) {
            cell.set_bg(bg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: usize, k: usize, col: usize) -> Point {
        Point { key: (line, k), col }
    }

    #[test]
    fn slices_display_columns() {
        assert_eq!(slice_cols("hello world", 2, Some(7)), "llo w");
        assert_eq!(slice_cols("hello", 3, None), "lo");
        assert_eq!(slice_cols("hello", 9, None), "");
        assert_eq!(slice_cols("a日本b", 1, Some(3)), "日");
    }

    #[test]
    fn copies_what_is_selected() {
        // Line 0 one row, line 1 wrapped into two rows ("+the quick " / "brown fox").
        let rows = |k: Key| -> Option<RowText> {
            let (text, joins) = match k {
                (0, 0) => ("-old line", false),
                (1, 0) => ("+the quick ", false),
                (1, 1) => ("brown fox", true),
                _ => return None,
            };
            Some(RowText {
                text: text.into(),
                x0: 0,
                joins,
            })
        };
        let next = |(li, k): Key| if li == 1 && k == 0 { (1, 1) } else { (li + 1, 0) };
        // Backwards: from "fox"'s x to "old"'s o.
        let sel = Selection {
            anchor: p(1, 1, 8),
            head: p(0, 0, 1),
        };
        assert_eq!(text(&sel, rows, next), "old line\n+the quick brown fox");
        let within = Selection {
            anchor: p(1, 0, 5),
            head: p(1, 1, 4),
        };
        assert_eq!(text(&within, rows, next), "quick brown");
        assert_eq!(within.cols((0, 0)), None);
        assert_eq!(within.cols((1, 0)), Some((5, None)));
    }
}
