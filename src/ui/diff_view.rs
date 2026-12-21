//! The diff view: a file list on top (overview + one entry per file), the selected entry's diff
//! below. State and input handling only; drawing lives in `render`.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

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
    /// `z`: lines wrap now (or not); the app keeps the setting for the graph and later views.
    Wrap(bool),
    Help,
    Quit,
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
    pub hscroll: usize,
    /// Long lines wrap to the pane's width; else they are cut and `hscroll` pans.
    pub wrap: bool,
    pub pane: Pane,
    /// Regions from the last render, for paging and mouse hit-testing.
    pub list_area: Rect,
    pub body_area: Rect,
    /// The screen row of the file list entry under the mouse pointer (cleared by a key).
    pub hover: Option<u16>,
    /// On reload: the entry to keep selected (path, or `None` for the overview) and its scroll.
    restore: Option<(Option<String>, usize)>,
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
            hscroll: 0,
            wrap: true,
            pane: Pane::Files,
            list_area: Rect::default(),
            body_area: Rect::default(),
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

    /// Land on `file` (`None` = overview) scrolled to line `scroll` once loaded, with the diff focused.
    pub fn focus_on(&mut self, file: Option<String>, scroll: usize) {
        self.restore = Some((file, scroll));
        self.sub = 0;
        self.pane = Pane::Body;
    }

    /// Mark the view as reloading under a new request id, remembering the current position.
    pub fn begin_reload(&mut self, id: u64) {
        self.id = id;
        let key = self.selected_file().map(|f| f.path.clone());
        self.restore = Some((key, self.scroll));
    }

    pub fn loaded(&mut self, result: Result<DiffDoc, String>) {
        self.doc = Some(result);
        match self.restore.take() {
            Some((key, scroll)) => {
                let found = match &key {
                    None => Some(0),
                    Some(p) => self.files().iter().position(|f| &f.path == p).map(|i| i + 1),
                };
                match found {
                    Some(i) => {
                        self.sel = i;
                        self.scroll = scroll;
                    }
                    None => {
                        self.sel = self.sel.min(self.entries() - 1);
                        self.scroll = 0;
                        self.sub = 0;
                    }
                }
            }
            None => {
                // Start on the first file; the overview is one step up.
                self.sel = usize::from(self.has_files());
                self.scroll = 0;
                self.sub = 0;
            }
        }
        if !self.has_files() {
            self.pane = Pane::Body;
        }
        self.scroll_by(0);
    }

    fn select(&mut self, i: usize) {
        let i = i.min(self.entries() - 1);
        if i != self.sel {
            self.sel = i;
            self.scroll = 0;
            self.sub = 0;
            self.hscroll = 0;
        }
    }

    fn select_by(&mut self, delta: isize) {
        let max = self.entries() as isize - 1;
        self.select((self.sel as isize).saturating_add(delta).clamp(0, max) as usize);
    }

    fn page(&self) -> isize {
        (super::render::content(self.body_area).height as isize).max(1)
    }

    /// The width lines wrap to, if they wrap.
    pub fn wrap_width(&self) -> Option<usize> {
        let w = super::render::content(self.body_area).width as usize;
        (self.wrap && w >= super::inset::MIN_WRAP).then_some(w)
    }

    /// Screen rows line `li` of the body takes.
    fn rows(&self, li: usize) -> usize {
        match (self.wrap_width(), self.body().get(li)) {
            (Some(w), Some(l)) => super::inset::wrap_ranges(l, w).len(),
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

    fn pan(&mut self, delta: isize) {
        if !self.wrap {
            self.hscroll = (self.hscroll as isize + delta).clamp(0, 10_000) as usize;
        }
    }

    fn toggle_wrap(&mut self) -> Action {
        self.wrap = !self.wrap;
        self.sub = 0;
        self.hscroll = 0;
        self.scroll_by(0);
        Action::Wrap(self.wrap)
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.page();
        let in_list = self.pane == Pane::Files && self.has_files();
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Char('q') | KeyCode::Backspace => return Action::Close,
            KeyCode::Esc if self.pane == Pane::Body && self.has_files() => self.pane = Pane::Files,
            KeyCode::Esc => return Action::Close,
            KeyCode::Char('?') => return Action::Help,
            KeyCode::Char('r') => return Action::Reload,
            KeyCode::Char('z') => return self.toggle_wrap(),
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
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Enter => self.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => self.scroll_by(-1),
            KeyCode::Home | KeyCode::Char('g') => self.scroll_by(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => self.scroll_by(isize::MAX),
            KeyCode::Char('n') | KeyCode::Char(']') => self.select_by(1),
            KeyCode::Char('p') | KeyCode::Char('N') | KeyCode::Char('[') => self.select_by(-1),
            KeyCode::Char('d') if ctrl => self.scroll_by(page / 2),
            KeyCode::Char('u') if ctrl => self.scroll_by(-page / 2),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => self.scroll_by(page),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll_by(-page),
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

    pub fn on_mouse(&mut self, m: MouseEvent) -> Action {
        let pos = Position::new(m.column, m.row);
        self.hover = self.hover_at(pos);
        let over_list = self.has_files() && self.list_area.contains(pos);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) if over_list => {
                self.pane = Pane::Files;
                let a = super::render::content(self.list_area);
                let row = (m.row.saturating_sub(a.y) as usize).checked_sub(self.header_rows());
                if let Some(row) = row.filter(|_| a.contains(pos)) {
                    self.select(self.list_offset + row);
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.body_area.contains(pos) => self.pane = Pane::Body,
            MouseEventKind::ScrollDown if over_list => self.select_by(1),
            MouseEventKind::ScrollUp if over_list => self.select_by(-1),
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::ScrollUp => self.scroll_by(-3),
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
        assert_eq!((v.sel, v.scroll), (1, 1));
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!(v.scroll, 40);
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
            v.on_key(key(KeyCode::Char('j')));
        }
        assert_eq!(seen, [(0, 0), (1, 0), (1, 1), (1, 2), (2, 0)]);
        v.on_key(key(KeyCode::Char('k')));
        v.on_key(key(KeyCode::Char('k')));
        assert_eq!((v.scroll, v.sub), (1, 2));
        // 52 rows, 10 per page: the last page starts 42 rows down, line 40.
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!((v.scroll, v.sub), (40, 0));
        v.on_key(key(KeyCode::Char('g')));
        assert_eq!((v.scroll, v.sub), (0, 0));

        // Without wrapping a line is one row, and ← → pan.
        v.on_key(key(KeyCode::Char('j')));
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.on_key(key(KeyCode::Char('z'))), Action::Wrap(false));
        assert_eq!((v.scroll, v.sub), (1, 0));
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!((v.scroll, v.sub), (2, 0));
        v.on_key(key(KeyCode::Right));
        assert_eq!(v.hscroll, 8);
        assert_eq!(v.on_key(key(KeyCode::Char('z'))), Action::Wrap(true));
        assert_eq!(v.hscroll, 0);
        v.on_key(key(KeyCode::Right));
        assert_eq!(v.hscroll, 0, "no panning while wrapping");
    }
}
