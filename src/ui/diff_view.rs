//! The diff view: a file list on top (overview + one entry per file), the selected entry's diff
//! below. State and input handling only; drawing lives in `render`.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use super::select::{self, Point, RowText, Selection};
use crate::diff::{self, DiffDoc, FileDiff};
use crate::git::status::Status;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Files,
    Body,
}

/// What the app should do after the view handled an input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Close,
    Reload,
    /// `Z`: every line wraps now (or none); the app keeps the setting for the graph and later views.
    Wrap(bool),
    /// A mouse drag selected text (`DiffView::selected_text`): copy it.
    Copy,
    Help,
    Quit,
}

/// Where to land after a (re)load.
struct Restore {
    /// The entry: a file's path, or `None` for the overview.
    file: Option<String>,
    cur: usize,
    /// The scroll position to keep, or `None` to place the cursor a third down the page.
    scroll: Option<(usize, usize)>,
}

pub struct DiffView {
    pub id: u64,
    pub title: String,
    pub target: diff::Target,
    /// The id of the repository that answers for `target` (`ui::Repo::id`).
    pub repo: u64,
    /// For worktree diffs: the (status, last edit) the diff was loaded for; reloaded when it changes.
    pub stamp: Option<(Option<Status>, Option<i64>)>,
    /// `None` while loading.
    pub doc: Option<Result<DiffDoc, String>>,
    /// Selected entry: 0 is the overview, `i` is `files[i - 1]`.
    pub sel: usize,
    pub list_offset: usize,
    /// The first line shown, and which of its rows when it wraps (`sub`).
    pub scroll: usize,
    pub sub: usize,
    /// The body line under the cursor.
    pub cur: usize,
    /// Text a mouse drag selected, shown until the next key or click.
    pub selection: Option<Selection>,
    /// A drag is in progress (`moved`: it left the cell it started on).
    drag: Option<bool>,
    pub hscroll: usize,
    /// Long lines wrap to the pane's width (`Z`); else they are cut and `hscroll` pans.
    pub wrap: bool,
    /// Lines that do the opposite of `wrap` (`z`), by entry (path, `None` = overview) and line.
    pub flipped: std::collections::HashSet<(Option<String>, usize)>,
    /// Put the cursor a third down the page at the next render (it needs the page height).
    pub place: bool,
    pub pane: Pane,
    /// Regions from the last render, for paging and mouse hit-testing.
    pub list_area: Rect,
    pub body_area: Rect,
    /// The (line, row) on each body screen row at the last render.
    pub shown: Vec<(usize, usize)>,
    /// The screen row of the file list entry under the mouse pointer (cleared by a key).
    pub hover: Option<u16>,
    restore: Option<Restore>,
}

impl DiffView {
    pub fn new(id: u64, title: String, target: diff::Target, stamp: Option<(Option<Status>, Option<i64>)>) -> Self {
        DiffView {
            id,
            title,
            target,
            repo: 0,
            stamp,
            doc: None,
            sel: 0,
            list_offset: 0,
            scroll: 0,
            sub: 0,
            cur: 0,
            selection: None,
            drag: None,
            hscroll: 0,
            wrap: true,
            flipped: Default::default(),
            place: false,
            pane: Pane::Files,
            list_area: Rect::default(),
            body_area: Rect::default(),
            shown: Vec::new(),
            hover: None,
            restore: None,
        }
    }

    pub fn files(&self) -> &[FileDiff] {
        match &self.doc {
            Some(Ok(d)) => &d.files,
            _ => &[],
        }
    }

    /// Column headers when the file list is a table (see `DiffDoc::columns`).
    pub fn columns(&self) -> &[String] {
        match &self.doc {
            Some(Ok(d)) => &d.columns,
            _ => &[],
        }
    }

    /// Rows above the entries in the file list: the table's header.
    pub fn header_rows(&self) -> usize {
        usize::from(self.has_files() && !self.columns().is_empty())
    }

    pub fn entries(&self) -> usize {
        1 + self.files().len()
    }

    pub fn has_files(&self) -> bool {
        !self.files().is_empty()
    }

    pub fn selected_file(&self) -> Option<&FileDiff> {
        self.sel.checked_sub(1).and_then(|i| self.files().get(i))
    }

    /// Lines of the selected entry.
    pub fn body(&self) -> &[String] {
        match (&self.doc, self.selected_file()) {
            (_, Some(f)) => &f.lines,
            (Some(Ok(d)), None) => &d.overview,
            _ => &[],
        }
    }

    pub fn is_commit(&self) -> bool {
        matches!(self.target, diff::Target::Commit { .. })
    }

    /// Row `k` of body line `li` as drawn: a wrapped row's slice of the line (continuation
    /// rows behind a blank +/- column), else the whole line, panned by `hscroll`.
    pub fn row_text(&self, li: usize, k: usize) -> Option<RowText> {
        let line = self.body().get(li)?;
        match self.wrap_width() {
            Some(w) if self.line_wraps(li) && self.rows(li) > 1 => {
                let range = super::inset::wrap_ranges(line, w).into_iter().nth(k)?;
                Some(RowText {
                    text: line[range].to_string(),
                    x0: isize::from(k > 0),
                    joins: k > 0,
                })
            }
            // Wrapping lines don't pan (the ones that fit have nothing to pan to).
            _ => (k == 0).then(|| RowText {
                text: line.clone(),
                x0: if self.line_wraps(li) {
                    0
                } else {
                    -(self.hscroll as isize)
                },
                joins: false,
            }),
        }
    }

    /// The row after row `k` of line `li`.
    fn next_row(&self, (li, k): select::Key) -> select::Key {
        if k + 1 < self.rows(li) {
            (li, k + 1)
        } else {
            (li + 1, 0)
        }
    }

    /// The text a drag selected: diff lines raw, wrapped rows joined back.
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        Some(select::text(
            &sel,
            |(li, k)| self.row_text(li, k),
            |key| self.next_row(key),
        ))
    }

    /// Land on line `line` of `file` (`None` = overview) once loaded, with the diff focused and
    /// the cursor a third down the page.
    pub fn focus_on(&mut self, file: Option<String>, line: usize) {
        self.restore = Some(Restore {
            file,
            cur: line,
            scroll: None,
        });
        self.pane = Pane::Body;
    }

    /// Mark the view as reloading under a new request id, remembering the current position.
    pub fn begin_reload(&mut self, id: u64) {
        self.id = id;
        self.restore = Some(Restore {
            file: self.selected_file().map(|f| f.path.clone()),
            cur: self.cur,
            scroll: Some((self.scroll, self.sub)),
        });
    }

    pub fn loaded(&mut self, result: Result<DiffDoc, String>) {
        self.doc = Some(result);
        self.selection = None;
        match self.restore.take() {
            Some(r) => {
                let found = match &r.file {
                    None => Some(0),
                    Some(p) => self.files().iter().position(|f| &f.path == p).map(|i| i + 1),
                };
                match found {
                    Some(i) => {
                        self.sel = i;
                        self.cur = r.cur;
                        match r.scroll {
                            Some((scroll, sub)) => (self.scroll, self.sub) = (scroll, sub),
                            None => self.place = true,
                        }
                    }
                    None => {
                        self.sel = self.sel.min(self.entries() - 1);
                        (self.scroll, self.sub, self.cur) = (0, 0, 0);
                    }
                }
            }
            None => {
                // Start on the first file; the overview is one step up.
                self.sel = usize::from(self.has_files());
                (self.scroll, self.sub, self.cur) = (0, 0, 0);
            }
        }
        if !self.has_files() {
            self.pane = Pane::Body;
        }
        self.cur = self.cur.min(self.body().len().saturating_sub(1));
        self.scroll_by(0);
    }

    fn select(&mut self, i: usize) {
        let i = i.min(self.entries() - 1);
        if i != self.sel {
            self.sel = i;
            (self.scroll, self.sub, self.cur) = (0, 0, 0);
            self.hscroll = 0;
            self.selection = None;
        }
    }

    fn select_by(&mut self, delta: isize) {
        let max = self.entries() as isize - 1;
        self.select((self.sel as isize).saturating_add(delta).clamp(0, max) as usize);
    }

    fn page(&self) -> isize {
        (super::render::content(self.body_area).height as isize).max(1)
    }

    /// The width lines wrap to when they wrap (`None`: too narrow to wrap anything).
    pub fn wrap_width(&self) -> Option<usize> {
        let w = super::render::content(self.body_area).width as usize;
        (w >= super::inset::MIN_WRAP).then_some(w)
    }

    fn entry_key(&self) -> Option<String> {
        self.selected_file().map(|f| f.path.clone())
    }

    /// Whether body line `li` wraps: the view's setting, unless `z` flipped it.
    pub fn line_wraps(&self, li: usize) -> bool {
        self.wrap != self.flipped.contains(&(self.entry_key(), li))
    }

    /// Screen rows line `li` of the body takes.
    pub fn rows(&self, li: usize) -> usize {
        match (self.wrap_width(), self.body().get(li)) {
            (Some(w), Some(l)) if self.line_wraps(li) => super::inset::wrap_ranges(l, w).len(),
            _ => 1,
        }
    }

    /// The last scroll position that still fills the page: (line, row of that line).
    fn max_pos(&self) -> (usize, usize) {
        let mut need = self.page() as usize;
        for li in (0..self.body().len()).rev() {
            let rows = self.rows(li);
            if rows >= need {
                return (li, rows - need);
            }
            need -= rows;
        }
        (0, 0)
    }

    /// Scroll by `delta` screen rows (wrapped lines count each of their rows).
    fn scroll_by(&mut self, delta: isize) {
        let n = self.body().len();
        let mut li = self.scroll.min(n.saturating_sub(1));
        let mut sub = self.sub.min(self.rows(li) - 1);
        let mut left = delta.unsigned_abs();
        if delta > 0 {
            while left > 0 && li < n {
                let rest = self.rows(li) - 1 - sub;
                if left <= rest {
                    sub += left;
                    break;
                }
                left -= rest + 1;
                li += 1;
                sub = 0;
            }
        } else {
            while left > 0 {
                if left <= sub {
                    sub -= left;
                    break;
                }
                left -= sub + 1;
                if li == 0 {
                    sub = 0;
                    break;
                }
                li -= 1;
                sub = self.rows(li) - 1;
            }
        }
        (self.scroll, self.sub) = (li, sub).min(self.max_pos());
    }

    /// The first and last body lines with a row on screen.
    fn visible(&self) -> (usize, usize) {
        let n = self.body().len();
        let mut left = self.page() as usize;
        let mut li = self.scroll;
        let mut sub = self.sub;
        while li + 1 < n {
            let rows = self.rows(li) - sub.min(self.rows(li) - 1);
            if rows >= left {
                break;
            }
            left -= rows;
            li += 1;
            sub = 0;
        }
        (self.scroll, li.min(n.saturating_sub(1)))
    }

    /// Scroll just enough to show the cursor line (its start, if it's taller than the page).
    fn show_cursor(&mut self) {
        if (self.cur, 0) < (self.scroll, self.sub) {
            (self.scroll, self.sub) = (self.cur, 0);
            return;
        }
        let page = self.page() as usize;
        let mut rows = self.rows(self.scroll) - self.sub.min(self.rows(self.scroll) - 1);
        for li in self.scroll + 1..=self.cur {
            rows += self.rows(li);
        }
        if rows > page {
            if self.rows(self.cur) >= page {
                (self.scroll, self.sub) = (self.cur, 0);
            } else {
                self.scroll_by((rows - page) as isize);
            }
        }
    }

    /// Put the cursor line a third down the page (after landing from the graph).
    pub fn place_cursor(&mut self) {
        self.place = false;
        (self.scroll, self.sub) = (self.cur, 0);
        self.scroll_by(-(self.page() / 3));
    }

    fn move_cursor(&mut self, delta: isize) {
        let max = self.body().len().saturating_sub(1) as isize;
        self.cur = (self.cur as isize).saturating_add(delta).clamp(0, max) as usize;
        self.show_cursor();
    }

    /// Scroll by `delta` rows, taking the cursor along when it would leave the page; with
    /// `to_end`, at the top or bottom already, the cursor goes to the first or last line.
    fn page_by(&mut self, delta: isize, to_end: bool) {
        let before = (self.scroll, self.sub);
        self.scroll_by(delta);
        if (self.scroll, self.sub) == before && to_end {
            let last = self.body().len().saturating_sub(1);
            self.cur = if delta > 0 { last } else { 0 };
        } else {
            let (first, last) = self.visible();
            self.cur = self.cur.clamp(first, last);
        }
    }

    fn pan(&mut self, delta: isize) {
        self.hscroll = (self.hscroll as isize + delta).clamp(0, 10_000) as usize;
    }

    /// `z`: wrap the cursor line, or cut it, against the view's setting.
    fn flip_line(&mut self) {
        let key = (self.entry_key(), self.cur);
        if !self.flipped.remove(&key) {
            self.flipped.insert(key);
        }
        self.show_cursor();
        self.scroll_by(0);
    }

    /// `Z`: every line wraps, or none (per-line flips are forgotten).
    fn toggle_wrap(&mut self) -> Action {
        self.wrap = !self.wrap;
        self.flipped.clear();
        self.sub = 0;
        self.hscroll = 0;
        self.show_cursor();
        self.scroll_by(0);
        Action::Wrap(self.wrap)
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.page();
        let in_list = self.pane == Pane::Files && self.has_files();
        self.selection = None;
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Char('q') | KeyCode::Backspace => return Action::Close,
            KeyCode::Esc if self.pane == Pane::Body && self.has_files() => self.pane = Pane::Files,
            KeyCode::Esc => return Action::Close,
            KeyCode::Char('?') => return Action::Help,
            KeyCode::Char('r') => return Action::Reload,
            KeyCode::Char('z') => self.flip_line(),
            KeyCode::Char('Z') => return self.toggle_wrap(),
            KeyCode::Tab | KeyCode::BackTab if self.has_files() => {
                self.pane = if self.pane == Pane::Files {
                    Pane::Body
                } else {
                    Pane::Files
                };
            }
            KeyCode::Enter if in_list => self.pane = Pane::Body,
            KeyCode::Down | KeyCode::Char('j') if in_list => self.select_by(1),
            KeyCode::Up | KeyCode::Char('k') if in_list => self.select_by(-1),
            KeyCode::Home | KeyCode::Char('g') if in_list => self.select(0),
            KeyCode::End | KeyCode::Char('G') if in_list => self.select(usize::MAX),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => self.move_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Home | KeyCode::Char('g') => self.move_cursor(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.move_cursor(isize::MAX),
            KeyCode::Char('n') | KeyCode::Char(']') => self.select_by(1),
            KeyCode::Char('p') | KeyCode::Char('N') | KeyCode::Char('[') => self.select_by(-1),
            KeyCode::Char('d') if ctrl => self.page_by(page / 2, true),
            KeyCode::Char('u') if ctrl => self.page_by(-page / 2, true),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => self.page_by(page, true),
            KeyCode::PageUp | KeyCode::Char('b') => self.page_by(-page, true),
            KeyCode::Right | KeyCode::Char('l') => self.pan(8),
            KeyCode::Left | KeyCode::Char('h') => self.pan(-8),
            _ => {}
        }
        Action::None
    }

    /// The screen row of the file list entry at `pos`, if any.
    pub fn hover_at(&self, pos: Position) -> Option<u16> {
        let a = super::render::content(self.list_area);
        let first = a.y + self.header_rows() as u16;
        let entries = self.entries().saturating_sub(self.list_offset) as u16;
        (self.has_files() && a.contains(pos) && pos.y >= first && pos.y < first + entries).then_some(pos.y)
    }

    /// The point of the body at screen position (`x`, `y`) (rows past the end: the end of the
    /// last row shown; above or below the body: `None`).
    fn point_at(&self, x: u16, y: u16) -> Option<Point> {
        let a = super::render::content(self.body_area);
        if y < a.y || y >= a.y + a.height {
            return None;
        }
        let i = (y - a.y) as usize;
        let past = i >= self.shown.len();
        let &(li, k) = self.shown.get(i).or(self.shown.last())?;
        let col = match self.row_text(li, k) {
            Some(r) if !past => r.col_at(x.saturating_sub(a.x)),
            _ => select::END,
        };
        Some(Point { key: (li, k), col })
    }

    pub fn on_mouse(&mut self, m: MouseEvent) -> Action {
        let pos = Position::new(m.column, m.row);
        self.hover = self.hover_at(pos);
        let over_list = self.has_files() && self.list_area.contains(pos);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if over_list => {
                self.pane = Pane::Files;
                self.selection = None;
                let a = super::render::content(self.list_area);
                let row = (m.row.saturating_sub(a.y) as usize).checked_sub(self.header_rows());
                if let Some(row) = row.filter(|_| a.contains(pos)) {
                    self.select(self.list_offset + row);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.body_area.contains(pos) => {
                self.pane = Pane::Body;
                self.selection = None;
                if let Some(p) = self.point_at(m.column, m.row) {
                    self.cur = p.key.0;
                    self.selection = Some(Selection { anchor: p, head: p });
                    self.drag = Some(false);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => {
                // Past the top or bottom of the body: scroll a row and extend to the edge.
                let a = super::render::content(self.body_area);
                let p = if m.row < a.y {
                    self.scroll_by(-1);
                    Some(Point {
                        key: (self.scroll, self.sub),
                        col: 0,
                    })
                } else if m.row >= a.y + a.height {
                    self.scroll_by(1);
                    let li = self.visible().1;
                    Some(Point {
                        key: (li, self.rows(li) - 1),
                        col: select::END,
                    })
                } else {
                    self.point_at(m.column, m.row)
                };
                if let (Some(p), Some(sel)) = (p, self.selection.as_mut())
                    && p != sel.head
                {
                    sel.head = p;
                    self.cur = p.key.0;
                    self.drag = Some(true);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.drag.is_some() => {
                if self.drag.take() == Some(true) && self.selection.is_some() {
                    return Action::Copy;
                }
                self.selection = None;
            }
            MouseEventKind::ScrollDown if over_list => self.select_by(1),
            MouseEventKind::ScrollUp if over_list => self.select_by(-1),
            MouseEventKind::ScrollDown => self.page_by(3, false),
            MouseEventKind::ScrollUp => self.page_by(-3, false),
            MouseEventKind::ScrollRight => self.pan(8),
            MouseEventKind::ScrollLeft => self.pan(-8),
            _ => {}
        }
        Action::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, n: usize) -> FileDiff {
        FileDiff {
            path: path.into(),
            status: 'M',
            adds: n,
            dels: 0,
            lines: (0..n).map(|i| format!("+{i}")).collect(),
            cells: Vec::new(),
        }
    }

    fn view() -> DiffView {
        let mut v = DiffView::new(
            1,
            "t".into(),
            diff::Target::Commit {
                dir: "/".into(),
                id: "x".into(),
            },
            None,
        );
        v.body_area = Rect::new(0, 0, 80, 11); // 10 body rows under the title rule
        v.loaded(Ok(DiffDoc {
            columns: Vec::new(),
            overview: vec!["commit x".into()],
            files: vec![file("a", 50), file("b", 3)],
        }));
        v
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    #[test]
    fn starts_on_first_file_and_navigates() {
        let mut v = view();
        assert_eq!(v.selected_file().unwrap().path, "a");
        v.on_key(key(KeyCode::Char('k')));
        assert_eq!(v.sel, 0, "overview");
        assert_eq!(v.body(), ["commit x"]);
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!(v.selected_file().unwrap().path, "b");
        // Body pane: j scrolls instead of changing file.
        v.on_key(key(KeyCode::Char('p')));
        v.on_key(key(KeyCode::Enter));
        assert_eq!(v.pane, Pane::Body);
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!((v.sel, v.cur, v.scroll), (1, 1, 0));
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!((v.cur, v.scroll), (49, 40));
        assert_eq!(v.on_key(key(KeyCode::Esc)), Action::None);
        assert_eq!(v.pane, Pane::Files);
        assert_eq!(v.on_key(key(KeyCode::Esc)), Action::Close);
    }

    #[test]
    fn reload_keeps_file_and_scroll() {
        let mut v = view();
        v.pane = Pane::Body;
        v.scroll_by(7);
        v.begin_reload(2);
        v.loaded(Ok(DiffDoc {
            columns: Vec::new(),
            overview: vec![],
            files: vec![file("new", 1), file("a", 60)],
        }));
        assert_eq!(v.selected_file().unwrap().path, "a");
        assert_eq!(v.scroll, 7);
        // The selected file disappeared: clamp, back to the top.
        v.begin_reload(3);
        v.loaded(Ok(DiffDoc {
            columns: Vec::new(),
            overview: vec!["No uncommitted changes.".into()],
            files: vec![],
        }));
        assert_eq!((v.sel, v.scroll), (0, 0));
        assert_eq!(v.pane, Pane::Body);
    }

    #[test]
    fn wrapped_lines_scroll_by_rows() {
        let mut v = view();
        let w = super::super::render::content(v.body_area).width as usize;
        // Line 1 takes three rows: a full first row and two continuation rows.
        let long = format!("+{}", "x".repeat(w - 1 + (w - 1) * 2));
        if let Some(Ok(doc)) = &mut v.doc {
            doc.files[0].lines[1] = long;
        }
        v.on_key(key(KeyCode::Enter));
        let mut seen = Vec::new();
        for _ in 0..5 {
            seen.push((v.scroll, v.sub));
            v.scroll_by(1);
        }
        assert_eq!(seen, [(0, 0), (1, 0), (1, 1), (1, 2), (2, 0)]);
        // 52 rows, 10 per page: the last page starts 42 rows down, line 40.
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!((v.cur, v.scroll, v.sub), (49, 40, 0));
        v.on_key(key(KeyCode::Char('g')));
        assert_eq!((v.cur, v.scroll, v.sub), (0, 0, 0));
        // Lines 0..=9 take 12 rows: the cursor on line 9 scrolls two rows.
        for _ in 0..9 {
            v.on_key(key(KeyCode::Char('j')));
        }
        assert_eq!((v.cur, v.scroll, v.sub), (9, 1, 1));

        // z cuts the cursor line only; Z flips everything and forgets the flips.
        v.on_key(key(KeyCode::Char('g')));
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.rows(1), 3);
        assert_eq!(v.on_key(key(KeyCode::Char('z'))), Action::None);
        assert_eq!(v.rows(1), 1);
        v.on_key(key(KeyCode::Right));
        assert_eq!(v.hscroll, 8, "cut lines pan");
        assert_eq!(v.on_key(key(KeyCode::Char('Z'))), Action::Wrap(false));
        assert_eq!((v.rows(1), v.hscroll), (1, 0));
        v.on_key(key(KeyCode::Char('z')));
        assert_eq!(v.rows(1), 3, "wrapped against the setting");
        assert_eq!(v.on_key(key(KeyCode::Char('Z'))), Action::Wrap(true));
        assert!(v.flipped.is_empty());
    }

    #[test]
    fn lands_on_a_line_and_drags_to_copy() {
        let mut v = view();
        v.focus_on(Some("a".into()), 30);
        v.loaded(Ok(DiffDoc {
            columns: Vec::new(),
            overview: vec![],
            files: vec![file("a", 50)],
        }));
        assert!(v.place);
        v.place_cursor();
        assert_eq!((v.cur, v.scroll), (30, 27), "a third down a 10-row page");

        // Body rows are screen rows 1..=10 (under the title rule), text from column 0.
        v.shown = (27..37).map(|li| (li, 0)).collect();
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let down = MouseEventKind::Down(MouseButton::Left);
        let drag = MouseEventKind::Drag(MouseButton::Left);
        let up = MouseEventKind::Up(MouseButton::Left);
        // A click only moves the cursor.
        assert_eq!(v.on_mouse(mouse(down, 5, 2)), Action::None);
        assert_eq!(v.on_mouse(mouse(up, 5, 2)), Action::None);
        assert_eq!((v.cur, v.selection), (28, None));
        // A drag selects from the point it started to the one under it, both included, and
        // copies on release; any key clears the selection.
        let x = super::super::render::content(v.body_area).x + 1;
        v.on_mouse(mouse(down, x, 5));
        v.on_mouse(mouse(drag, x, 3));
        assert_eq!(v.cur, 29);
        assert_eq!(v.on_mouse(mouse(up, x, 3)), Action::Copy);
        assert_eq!(v.selected_text().as_deref(), Some("29\n+30\n+3"));
        assert!(v.selection.is_some(), "stays shown");
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.selection, None);
    }
}
