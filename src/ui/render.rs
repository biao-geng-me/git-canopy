//! Drawing. Pure functions of [`App`] state (plus scroll-offset bookkeeping).

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::copy;
use super::diff_view::Pane;
use super::inset::{self, Item, VLine};
use super::select;
use super::{App, Focus, InsetText, LayoutMode, RemoteState, WtFields, WtRef};
use crate::diff::FileDiff;
use crate::graph::{self, LabelKind, Row, RowKind};
use crate::herdr::{self, AgentState};
use crate::model::{Cleanup, Landed, Snapshot, WorktreeView};

pub const C_STAGED: Color = Color::Green;
pub const C_MODIFIED: Color = Color::Yellow;
pub const C_UNTRACKED: Color = Color::Magenta;
pub const C_CONFLICT: Color = Color::Red;
pub const C_DIM: Color = Color::DarkGray;
/// Remote branch labels: red, which no lane uses, so they never look like local branches (a gray
/// blended in with the dim age and parentheses around it).
const C_REMOTE: Color = Color::Red;
/// Commit hashes: a muted yellow (dark goldenrod), present but quieter than the subject.
const C_HASH: Color = Color::Indexed(136);
/// Overlapping changes between worktrees: a likely conflict, softer than the red of real ones.
pub const C_OVERLAP: Color = Color::LightRed;
const SEL_FOCUSED: Color = Color::Indexed(238);
const SEL_UNFOCUSED: Color = Color::Indexed(235);
/// The line under the mouse pointer: fainter than the selection.
const HOVER: Color = Color::Indexed(236);
/// Lines a mouse drag selected (and copied).
const SELECTION: Color = Color::Indexed(24);

pub fn draw(f: &mut Frame, app: &mut App) {
    let [main, rule, footer] =
        Layout::vertical([Constraint::Min(2), Constraint::Length(1), Constraint::Length(2)]).areas(f.area());
    // The footer gets the same plain rule as the panes above it.
    f.render_widget(
        Block::new().borders(Borders::TOP).border_style(border_style(false)),
        rule,
    );
    if app.diff.is_some() {
        draw_diff(f, app, main);
        draw_diff_footer(f, app, footer);
        if app.help {
            draw_help(f, app);
        }
        return;
    }
    // Stacked: graph on top, worktrees below, both full width. Narrow terminals always stack.
    let stacked = app.layout == LayoutMode::Stacked || main.width < NARROW;
    let (wt_area, graph_area) = if stacked {
        let want = app.wt.lines.len().max(1) as u16 + CHROME;
        let h = want.min(main.height / 2).max(2.min(main.height));
        let [top, bottom] = Layout::vertical([Constraint::Min(0), Constraint::Length(h)]).areas(main);
        (bottom, top)
    } else {
        let wt_width = worktree_panel_width(app, main.width);
        let [left, right] = Layout::horizontal([Constraint::Length(wt_width), Constraint::Min(10)]).areas(main);
        (left, right)
    };
    // An inset shell takes the lower half of the graph's space.
    let (graph_area, shell_area) = if app.shell.is_some() {
        let [top, bottom] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(graph_area);
        (top, bottom)
    } else {
        (graph_area, Rect::default())
    };
    app.areas.worktrees = wt_area;
    app.areas.graph = graph_area;
    app.areas.shell = shell_area;
    draw_worktrees(f, app, wt_area, stacked);
    draw_graph(f, app, graph_area);
    draw_shell(f, app, shell_area);
    draw_footer(f, app, footer);
    draw_path_candidates(f, app, footer);
    if let Some(c) = &app.confirm {
        draw_confirm(f, c);
    }
    if app.help {
        draw_help(f, app);
    }
}

fn border_style(focused: bool) -> Style {
    if focused {
        Style::new().fg(Color::Cyan)
    } else {
        Style::new().fg(C_DIM)
    }
}

/// A pane: a horizontal rule on top carrying the title, no side lines (they add clutter inside
/// tmux/herdr, which draw their own); one blank column on each side instead. See [`content`].
fn panel(title: Line<'static>, focused: bool) -> Block<'static> {
    // A short lead-in of rule before the title: `── graph ────…`.
    let mut spans = vec![Span::styled("──", border_style(focused))];
    spans.extend(title.spans);
    Block::new()
        .borders(Borders::TOP)
        .border_style(border_style(focused))
        .padding(Padding::horizontal(1))
        .title(Line::from(spans))
}

/// Rows a [`panel`] uses for its rule.
pub const CHROME: u16 = 1;

/// The content area of a [`panel`] drawn in `area` (for hit-testing and paging).
pub fn content(area: Rect) -> Rect {
    panel(Line::default(), false).inner(area)
}

/// Paint `lines` into `inner`, one per row, highlighting row `sel` across the full width, and
/// faintly the row `hover` (a screen row) under the mouse pointer.
fn paint_rows(
    f: &mut Frame,
    inner: Rect,
    lines: Vec<Line<'static>>,
    sel: Option<usize>,
    hover: Option<u16>,
    focused: bool,
) {
    for (i, line) in lines.into_iter().enumerate() {
        if i as u16 >= inner.height {
            break;
        }
        let row = Rect {
            y: inner.y + i as u16,
            height: 1,
            ..inner
        };
        let mut p = Paragraph::new(line);
        if sel == Some(i) {
            p = p.style(Style::new().bg(if focused { SEL_FOCUSED } else { SEL_UNFOCUSED }));
        } else if hover == Some(row.y) {
            p = p.style(Style::new().bg(HOVER));
        }
        f.render_widget(p, row);
    }
}

/// The screen row under the mouse pointer in panel `p` (see `App::hover`).
fn hover_row(app: &App, p: Focus) -> Option<u16> {
    app.hover.filter(|&(f, _)| f == p).map(|(_, y)| y)
}

// ---------------------------------------------------------------------------------------------
// Worktree panel

/// Pieces of one worktree row, before alignment.
struct WtRow {
    marker: Span<'static>,
    name: Span<'static>,
    /// herdr agent marker (empty when no agent works here).
    agent: Vec<Span<'static>>,
    counts: Vec<Span<'static>>,
    ab: Vec<Span<'static>>,
    /// `+412 -38` since forking from the base branch (wide rows only).
    size: Vec<Span<'static>>,
    /// `⚠ feat-x +1` (wide) or `⚠2`: worktrees that changed the same files.
    overlap: Vec<Span<'static>>,
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

pub fn marker(w: &WorktreeView) -> Span<'static> {
    let st = w.status.as_ref();
    if w.prunable.is_some() {
        Span::styled("✗", Style::new().fg(C_DIM))
    } else if w.bare {
        Span::styled("◇", Style::new().fg(C_DIM))
    } else if w.status_error.is_some() && st.is_none() {
        Span::styled("!", Style::new().fg(C_CONFLICT))
    } else if st.is_some_and(|s| s.unmerged > 0) || w.op.is_some() {
        Span::styled("⚠", Style::new().fg(C_CONFLICT))
    } else if w.is_dirty() {
        Span::styled("✎", Style::new().fg(C_MODIFIED))
    } else if st.is_some() {
        Span::styled("●", Style::new().fg(C_STAGED))
    } else {
        Span::styled("…", Style::new().fg(C_DIM))
    }
}

const CLEANUP_GLYPH: &str = "⌫";
/// `⌫` of a worktree without commits of its own: removable, but nothing says its work is done.
const C_UNUSED: Color = Color::Gray;
/// Nerd Font glyphs for untracked files and directories (`nf-fa-file`, `nf-fa-folder`).
const NF_FILE: char = '\u{f15b}';
const NF_FOLDER: char = '\u{f07b}';

/// `⌫` when a worktree could be cleaned up: green when its work is merged, gray when it has no
/// commits of its own, yellow when untracked files would be lost.
pub fn cleanup_span(c: Cleanup, w: &WorktreeView) -> Option<Span<'static>> {
    match c {
        Cleanup::Safe if w.landed == Some(Landed::Unused) => {
            Some(Span::styled(CLEANUP_GLYPH, Style::new().fg(C_UNUSED)))
        }
        Cleanup::Safe => Some(Span::styled(CLEANUP_GLYPH, Style::new().fg(Color::Green))),
        Cleanup::Untracked => Some(Span::styled(CLEANUP_GLYPH, Style::new().fg(C_MODIFIED))),
        Cleanup::No => None,
    }
}

/// Spaces after the worktree rows' marker column: two when a row shows `⌫`, which many fonts
/// draw wider than its cell.
fn marker_gap<'a>(mut markers: impl Iterator<Item = &'a Span<'static>>) -> usize {
    if markers.any(|m| m.content == CLEANUP_GLYPH) {
        2
    } else {
        1
    }
}

/// `+staged ~modified ?untracked !unmerged`, or a state word when there are no counts. New
/// directories are counted apart from untracked files (`?2/`, git doesn't list their contents);
/// with `icons` (`--nerd-font`) both get Nerd Font file/folder glyphs instead of `?`.
pub fn count_spans(w: &WorktreeView, icons: bool) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    if let Some(st) = &w.status {
        let files = st.untracked - st.untracked_dirs;
        let (file, dir) = if icons {
            (
                format!("{NF_FILE} {files}"),
                format!("{NF_FOLDER} {}", st.untracked_dirs),
            )
        } else {
            (format!("?{files}"), format!("?{}/", st.untracked_dirs))
        };
        for (n, text, color) in [
            (st.staged, format!("+{}", st.staged), C_STAGED),
            (st.modified, format!("~{}", st.modified), C_MODIFIED),
            (files, file, C_UNTRACKED),
            (st.untracked_dirs, dir, C_UNTRACKED),
            (st.unmerged, format!("!{}", st.unmerged), C_CONFLICT),
        ] {
            if n > 0 {
                if !out.is_empty() {
                    out.push(Span::raw(" "));
                }
                out.push(Span::styled(text, Style::new().fg(color)));
            }
        }
    }
    if out.is_empty() {
        let word = if w.prunable.is_some() {
            "prunable"
        } else if w.bare {
            "bare"
        } else if w.status.is_some() {
            "clean"
        } else if w.status_error.is_some() {
            "error"
        } else {
            ""
        };
        out.push(Span::styled(word, Style::new().fg(C_DIM)));
    }
    out
}

/// Ahead/behind: vs the base branch (`↑a ↓b`, or `merged` once its work is in base), and vs
/// upstream (`⇡a ⇣b`) when not in sync.
fn ab_spans(w: &WorktreeView, base: Option<&str>) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let is_base = base.is_some() && w.branch.as_deref() == base;
    if w.is_merged() {
        out.push(Span::styled("merged", Style::new().fg(Color::Green)));
    } else if !is_base && let Some((a, b)) = w.vs_base {
        if a > 0 {
            out.push(Span::styled(format!("↑{a}"), Style::new().fg(Color::Green)));
        }
        if b > 0 {
            out.push(Span::styled(format!("↓{b}"), Style::new().fg(Color::Red)));
        }
    }
    if let Some((a, b)) = w.status.as_ref().and_then(|s| s.upstream_ab)
        && (a, b) != (0, 0)
    {
        let mut s = String::new();
        if a > 0 {
            s.push_str(&format!("⇡{a}"));
        }
        if b > 0 {
            s.push_str(&format!("⇣{b}"));
        }
        out.push(Span::styled(s, Style::new().fg(Color::Blue)));
    }
    if let Some(op) = w.op {
        out.push(Span::styled(
            op.label(),
            Style::new().fg(C_CONFLICT).add_modifier(Modifier::BOLD),
        ));
    }
    let mut spaced = Vec::new();
    for (i, s) in out.into_iter().enumerate() {
        if i > 0 {
            spaced.push(Span::raw(" "));
        }
        spaced.push(s);
    }
    spaced
}

/// What a worktree changed since forking from the base branch: `+412 -38` (empty when nothing,
/// or when that is in base already).
fn size_spans(w: &WorktreeView) -> Vec<Span<'static>> {
    let Some(ch) = w.changes.as_ref().filter(|_| !w.is_merged()) else {
        return Vec::new();
    };
    let k = |n: u64| {
        if n >= 10_000 {
            format!("{}k", n / 1000)
        } else {
            n.to_string()
        }
    };
    let mut out = Vec::new();
    if ch.adds > 0 {
        out.push(Span::styled(format!("+{}", k(ch.adds)), Style::new().fg(Color::Green)));
    }
    if ch.dels > 0 {
        if !out.is_empty() {
            out.push(Span::raw(" "));
        }
        out.push(Span::styled(format!("-{}", k(ch.dels)), Style::new().fg(Color::Red)));
    }
    out
}

/// Other worktrees that changed the same files: `⚠ feat-x +1` when `wide`, else `⚠2`.
fn overlap_spans(w: &WorktreeView, wide: bool) -> Vec<Span<'static>> {
    let Some(first) = w.overlaps.first() else {
        return Vec::new();
    };
    let style = Style::new().fg(C_OVERLAP);
    let n = w.overlaps.len();
    if !wide {
        return vec![Span::styled(format!("⚠{n}"), style)];
    }
    let mut out = vec![Span::styled(format!("⚠ {}", truncate(&first.with, 20)), style)];
    if n > 1 {
        out.push(Span::styled(format!(" +{}", n - 1), Style::new().fg(C_DIM)));
    }
    out
}

/// Marker for the agents in a worktree: `◆ blocked`, `▶ working ×2`, … (glyph only when not
/// `wide`). Blocked is bold red: the agent needs the user.
pub fn agent_spans(act: herdr::Activity, wide: bool) -> Vec<Span<'static>> {
    let (glyph, style) = match act.state {
        AgentState::Blocked => ("◆", Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)),
        AgentState::Working => ("▶", Style::new().fg(Color::LightCyan)),
        AgentState::Done => ("✓", Style::new().fg(Color::Green)),
        AgentState::Idle => ("·", Style::new().fg(C_DIM)),
        AgentState::Unknown => ("?", Style::new().fg(C_DIM)),
    };
    let mut text = glyph.to_string();
    if wide {
        text.push(' ');
        text.push_str(act.state.word());
    }
    let mut spans = vec![Span::styled(text, style)];
    if act.count > 1 {
        spans.push(Span::styled(format!(" ×{}", act.count), Style::new().fg(C_DIM)));
    }
    spans
}

/// The worktree list's rows, parallel to `App::wt_rows` (`None` for repository headers).
fn wt_rows(app: &App, wide: bool) -> Vec<Option<WtRow>> {
    app.wt_rows
        .iter()
        .map(|&wr| {
            let WtRef::Tree(r, wi) = wr else { return None };
            let snap = &app.repos[r].snap;
            let w = snap.worktrees.get(wi)?;
            let base = snap.base.as_deref();
            // Named in the same color as its lane in the graph.
            let mut style = worktree_color(snap, w).map_or(Style::new(), lane_style);
            if w.is_current {
                style = style.add_modifier(Modifier::BOLD);
            }
            if w.prunable.is_some() || w.bare {
                style = style.fg(C_DIM);
            }
            Some(WtRow {
                marker: cleanup_span(app.cleanup_in(r, wi), w).unwrap_or_else(|| marker(w)),
                name: Span::styled(w.name.clone(), style),
                agent: app
                    .agent_activity_in(r, wi)
                    .map(|a| agent_spans(a, wide))
                    .unwrap_or_default(),
                counts: count_spans(w, app.nerd_font),
                ab: ab_spans(w, base),
                size: if wide { size_spans(w) } else { Vec::new() },
                overlap: overlap_spans(w, wide),
            })
        })
        .collect()
}

/// A repository's header row in the worktree list:
/// `▸ three-ux · base main · 4 worktrees  ◆1 ▶2 ✓1  ✎ 1  ⌫ 2`, enough to read while folded.
fn repo_header(app: &App, r: usize) -> Line<'static> {
    let repo = &app.repos[r];
    let snap = &repo.snap;
    let dim = Style::new().fg(C_DIM);
    let fold = if app.is_folded(r) { "▸ " } else { "▾ " };
    let mut spans = vec![
        Span::styled(fold, dim),
        Span::styled(app.header_label(r), Style::new().add_modifier(Modifier::BOLD)),
    ];
    if let Some(b) = &snap.base {
        spans.push(Span::styled(format!(" · base {b}"), dim));
    }
    let n = snap.worktrees.len();
    let warn = Style::new().fg(C_CONFLICT);
    let state = app.remote_of(r).map(|x| &x.state);
    if let Some(e) = &repo.error {
        spans.push(Span::styled(format!(" · ⚠ {}", first_line(e)), warn));
    } else if let Some(RemoteState::Down { .. }) = state {
        // The last snapshot stays, marked as such; the details line says why.
        spans.push(Span::styled(" · ⚠ disconnected, retrying", warn));
    } else if n == 0 && state == Some(&RemoteState::Connecting) {
        spans.push(Span::styled(" · connecting…", dim));
    }
    // Hosts that see the same repository and contribute their agents and edits.
    for m in &repo.mirrors {
        spans.push(Span::styled(format!(" · also on {}", m.host), dim));
        if matches!(app.remote_state(&m.host), Some(RemoteState::Down { .. })) {
            spans.push(Span::styled(" ⚠", warn));
        }
    }
    if repo.error.is_none() {
        spans.push(Span::styled(
            match n {
                0 if state.is_some() => String::new(),
                0 => " · loading…".to_string(),
                1 => " · 1 worktree".to_string(),
                n => format!(" · {n} worktrees"),
            },
            dim,
        ));
    }
    // Agents by state, most urgent first, in the worktree rows' glyphs and colors.
    let mut agents: Vec<Span<'static>> = Vec::new();
    for state in [
        AgentState::Blocked,
        AgentState::Working,
        AgentState::Done,
        AgentState::Idle,
    ] {
        let n = app.repo_agents_in_state(r, state);
        if n > 0 {
            let act = herdr::Activity { state, count: 1 };
            let glyph = agent_spans(act, false).remove(0);
            let sep = if agents.is_empty() { "  " } else { " " };
            agents.push(Span::raw(sep));
            agents.push(Span::styled(format!("{}{n}", glyph.content), glyph.style));
        }
    }
    spans.extend(agents);
    let dirty = snap.worktrees.iter().filter(|w| w.is_dirty()).count();
    if dirty > 0 {
        spans.push(Span::styled(format!("  ✎ {dirty}"), Style::new().fg(C_MODIFIED)));
    }
    let cleanable = (0..snap.worktrees.len())
        .filter(|&wi| app.cleanup_in(r, wi) != Cleanup::No)
        .count();
    if cleanable > 0 {
        spans.push(Span::styled(
            format!("  {CLEANUP_GLYPH} {cleanable}"),
            Style::new().fg(Color::Green),
        ));
    }
    Line::from(spans)
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or_default().to_string()
}

const NAME_MAX: usize = 28;
/// Below this width the panels are stacked vertically.
const NARROW: u16 = 72;

fn worktree_panel_width(app: &App, total: u16) -> u16 {
    let rows: Vec<WtRow> = wt_rows(app, false).into_iter().flatten().collect();
    let name = rows
        .iter()
        .map(|r| r.name.content.width())
        .max()
        .unwrap_or(4)
        .min(NAME_MAX);
    let counts = rows.iter().map(|r| spans_width(&r.counts)).max().unwrap_or(0);
    let ab = rows.iter().map(|r| spans_width(&r.ab)).max().unwrap_or(0);
    let agent = rows.iter().map(|r| spans_width(&r.agent)).max().unwrap_or(0);
    let overlap = rows.iter().map(|r| spans_width(&r.overlap)).max().unwrap_or(0);
    // side margins + marker + gaps
    let natural = 2
        + 1
        + marker_gap(rows.iter().map(|r| &r.marker))
        + name
        + 1
        + if agent > 0 { agent + 1 } else { 0 }
        + counts
        + if ab > 0 { 1 + ab } else { 0 }
        + if overlap > 0 { 1 + overlap } else { 0 }
        + 1;
    let max = total as usize * 45 / 100;
    natural.max(24).min(max) as u16
}

fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn pad(s: String, width: usize) -> String {
    let w = s.width();
    if w >= width { s } else { s + &" ".repeat(width - w) }
}

/// Column widths shared by all worktree rows.
struct WtCols {
    /// Spaces between the marker and the name.
    marker_gap: usize,
    name: usize,
    /// herdr agent marker column (0 when no worktree has an agent).
    agent: usize,
    counts: usize,
    ab: usize,
    /// Change size column (wide rows only).
    size: usize,
    /// Overlap marker column (0 when no worktree overlaps another).
    overlap: usize,
    /// "edited 3m" column (wide rows only).
    activity: usize,
    /// Path column (wide rows only).
    path: usize,
}

fn activity_text(w: &WorktreeView, now: i64) -> Option<String> {
    w.is_dirty().then_some(())?;
    Some(format!("edited {}", age(w.changed_at?, now)))
}

/// Keep the end of a path that does not fit: `…/wt/feat-auth`.
fn truncate_left(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out: Vec<char> = Vec::new();
    let mut w = 1;
    for c in s.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out.into_iter().rev().collect()
}

/// Deepest directory containing all `paths` (when there are at least two).
fn common_parent<'a>(paths: impl Iterator<Item = &'a std::path::Path>) -> Option<std::path::PathBuf> {
    let mut paths = paths.peekable();
    let first = paths.next()?;
    paths.peek()?;
    let mut common: std::path::PathBuf = first.parent()?.to_path_buf();
    for p in paths {
        while !p.starts_with(&common) {
            common = common.parent()?.to_path_buf();
        }
    }
    Some(common)
}

/// The columns `field` will take when appended after `before` (`None` when it's empty).
fn field_range(before: &[Span], field: &[Span]) -> Option<std::ops::Range<u16>> {
    let (at, w) = (spans_width(before) as u16, spans_width(field) as u16);
    (w > 0).then_some(at..at + w)
}

#[allow(clippy::too_many_arguments)]
fn wt_line(
    row: WtRow,
    w: &WorktreeView,
    shown_path: &str,
    cols: &WtCols,
    wide: bool,
    width: usize,
    now: i64,
) -> (Line<'static>, WtFields) {
    let dim = Style::new().fg(C_DIM);
    let mut fields = WtFields::default();
    let mut spans = vec![row.marker, Span::raw(" ".repeat(cols.marker_gap))];
    spans.push(Span::styled(
        pad(truncate(&row.name.content, cols.name), cols.name),
        row.name.style,
    ));
    spans.push(Span::raw(" "));
    if cols.agent > 0 {
        let aw = spans_width(&row.agent);
        fields.agent = field_range(&spans, &row.agent);
        spans.extend(row.agent);
        spans.push(Span::raw(" ".repeat(cols.agent - aw + 1)));
    }
    let cw = spans_width(&row.counts);
    spans.extend(row.counts);
    if cols.ab > 0 || cols.overlap > 0 || wide {
        spans.push(Span::raw(" ".repeat(cols.counts - cw + 1)));
        let aw = spans_width(&row.ab);
        spans.extend(row.ab);
        if wide {
            spans.push(Span::raw(" ".repeat(cols.ab - aw + 2)));
        } else if cols.overlap > 0 {
            spans.push(Span::raw(" ".repeat(cols.ab - aw + usize::from(cols.ab > 0))));
        }
    }
    if !wide {
        fields.overlap = field_range(&spans, &row.overlap);
        spans.extend(row.overlap);
        return (Line::from(spans), fields);
    }
    if cols.size > 0 {
        let sw = spans_width(&row.size);
        spans.extend(row.size);
        spans.push(Span::raw(" ".repeat(cols.size - sw + 2)));
    }
    if cols.overlap > 0 {
        let ow = spans_width(&row.overlap);
        fields.overlap = field_range(&spans, &row.overlap);
        spans.extend(row.overlap);
        spans.push(Span::raw(" ".repeat(cols.overlap - ow + 2)));
    }

    // Wide rows: last edit, HEAD commit (sha, age), path on the right.
    let activity = activity_text(w, now).unwrap_or_default();
    if cols.activity > 0 {
        spans.push(Span::styled(pad(activity, cols.activity), Style::new().fg(C_MODIFIED)));
        spans.push(Span::raw("  "));
    }
    let used = spans_width(&spans);
    let path = truncate_left(shown_path, cols.path);
    let room = width.saturating_sub(used + cols.path + 2);
    // HEAD commit: sha and age (its subject is in the graph).
    if let Some(h) = &w.head
        && room > 12
    {
        spans.push(Span::styled(h[..h.len().min(7)].to_string(), Style::new().fg(C_HASH)));
        let head_age = w.head_time.map(|t| age(t, now)).unwrap_or_default();
        spans.push(Span::styled(format!(" {head_age:>3}"), dim));
    }
    let used = spans_width(&spans);
    if cols.path > 0 && used + 2 + path.width() <= width {
        spans.push(Span::raw(" ".repeat(width - used - path.width())));
        fields.path = Some((width - path.width()) as u16..width as u16);
        spans.push(Span::styled(path, dim));
    }
    (Line::from(spans), fields)
}

/// An inset line's content (without indentation): message, file entry or diff line.
fn inset_spans(app: &App, f: Focus, r: usize, item: Item) -> Vec<Span<'static>> {
    let dim = Style::new().fg(C_DIM);
    let entry = app.row_doc(f, r);
    let file = |fi: usize| entry.and_then(|e| e.ok()).and_then(|d| d.files.get(fi));
    match item {
        Item::Loading => vec![Span::styled("loading…", dim)],
        Item::Error => {
            let msg = match entry.and_then(|e| e.doc.as_ref()) {
                Some(Err(e)) => e.lines().next().unwrap_or("").to_string(),
                _ => String::new(),
            };
            vec![Span::styled(msg, Style::new().fg(C_CONFLICT))]
        }
        Item::Empty => vec![Span::styled("no changes", dim)],
        Item::Subject(_) => vec![],
        Item::Message(i) => {
            let text = entry.and_then(|e| e.message.get(i)).cloned().unwrap_or_default();
            vec![Span::styled(text, dim.add_modifier(Modifier::ITALIC))]
        }
        Item::File(fi) => {
            let Some(file) = file(fi) else { return vec![] };
            let open = app
                .row_key(f, r)
                .is_some_and(|k| app.panel(f).exp.file_open(&k, &file.path));
            let mut spans = vec![
                Span::styled(if open { "▾ " } else { "▸ " }, dim),
                Span::styled(format!("{} ", file.status), Style::new().fg(status_color(file.status))),
                Span::raw(file.path.clone()),
                Span::raw("  "),
            ];
            spans.extend(add_del_spans(file.adds, file.dels));
            spans
        }
        Item::Diff(fi, li, k) => {
            let Some(line) = file(fi).and_then(|f| f.lines.get(li)) else {
                return vec![];
            };
            let mut spans = vec![Span::raw("  ")];
            let wrap = app
                .graph
                .texts
                .get(&r)
                .map(|t| t.diff)
                .filter(|_| app.inset_line_wraps(r, fi, li));
            spans.extend(diff_row(line, wrap, k));
            spans
        }
        Item::More(_, n) => vec![Span::styled(
            format!("  … {n} more lines · Enter for the full diff"),
            dim,
        )],
    }
}

/// What to show while there is no repository at all (`--herdr-repos` before herdr names one).
fn no_repo_msg(app: &App) -> Option<&'static str> {
    if !app.repos.is_empty() {
        return None;
    }
    Some(if app.herdr.is_some() {
        " no repository yet: waiting for a herdr agent to work in one"
    } else {
        " no repository yet: herdr not reachable"
    })
}

fn draw_worktrees(f: &mut Frame, app: &mut App, area: Rect, wide: bool) {
    let focused = app.focus == Focus::Worktrees && !app.shell_focus;
    let all = || app.repos.iter().flat_map(|r| r.snap.worktrees.iter());
    let n = all().count();
    let dirty = all().filter(|w| w.is_dirty()).count();
    let mut title = vec![Span::raw(" worktrees ")];
    if app.repos.len() > 1 {
        title.push(Span::styled(
            format!("{} repos · ", app.repos.len()),
            Style::new().fg(C_DIM),
        ));
    }
    if app.active_only {
        title.push(Span::styled("active only (f) · ", Style::new().fg(Color::Cyan)));
    }
    if n > 0 {
        title.push(Span::styled(format!("{n} "), Style::new().fg(C_DIM)));
        if dirty > 0 {
            title.push(Span::styled(format!("✎ {dirty} "), Style::new().fg(C_MODIFIED)));
        }
    }
    let block = panel(Line::from(title), focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if n == 0 {
        let msg = no_repo_msg(app).unwrap_or(" loading…");
        f.render_widget(Paragraph::new(Span::styled(msg, Style::new().fg(C_DIM))), inner);
        return;
    }

    let now = now_secs();
    let mut rows = wt_rows(app, wide);
    let width = inner.width as usize;
    let present: Vec<&WtRow> = rows.iter().flatten().collect();
    let rows_ref = &present;
    let counts = rows_ref.iter().map(|r| spans_width(&r.counts)).max().unwrap_or(0);
    let ab = rows_ref.iter().map(|r| spans_width(&r.ab)).max().unwrap_or(0);
    let name_natural = rows_ref.iter().map(|r| r.name.content.width()).max().unwrap_or(0);
    let size = rows_ref.iter().map(|r| spans_width(&r.size)).max().unwrap_or(0);
    let overlap = rows_ref.iter().map(|r| spans_width(&r.overlap)).max().unwrap_or(0);
    let gap = marker_gap(rows_ref.iter().map(|r| &r.marker));
    let fixed = 1
        + gap
        + 1
        + counts
        + if ab > 0 { 1 + ab } else { 0 }
        + if size > 0 { 2 + size } else { 0 }
        + if overlap > 0 { 2 + overlap } else { 0 };
    let activity = if wide {
        all()
            .filter_map(|w| activity_text(w, now))
            .map(|s| s.width())
            .max()
            .unwrap_or(0)
    } else {
        0
    };
    // Paths relative to the common parent of each repository's worktrees.
    let parents: Vec<Option<std::path::PathBuf>> = app
        .repos
        .iter()
        .map(|r| common_parent(r.snap.worktrees.iter().map(|w| w.path.as_path())))
        .collect();
    let shown_path = |r: usize, w: &WorktreeView| match &parents[r] {
        Some(b) => w
            .path
            .strip_prefix(b)
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        None => tilde(&w.path),
    };
    let path = if wide {
        let longest = app
            .repos
            .iter()
            .enumerate()
            .flat_map(|(r, repo)| repo.snap.worktrees.iter().map(move |w| (r, w)))
            .map(|(r, w)| shown_path(r, w).width())
            .max()
            .unwrap_or(0);
        longest.min(width / 4)
    } else {
        0
    };
    let agent = rows_ref.iter().map(|r| spans_width(&r.agent)).max().unwrap_or(0);
    let cols = WtCols {
        marker_gap: gap,
        name: name_natural
            .min(NAME_MAX)
            .min(width.saturating_sub(fixed + agent).max(6)),
        agent,
        counts,
        ab,
        size,
        overlap,
        activity,
        path,
    };

    let height = inner.height as usize;
    app.wt.pos.clamp(app.wt.lines.len());
    app.wt.pos.scroll_into_view(height);
    let visible: Vec<VLine> = app
        .wt
        .lines
        .iter()
        .skip(app.wt.pos.offset)
        .take(height)
        .copied()
        .collect();
    let mut fields = std::collections::HashMap::new();
    let lines: Vec<Line> = visible
        .into_iter()
        .map(|l| match l {
            VLine::Row(i) => match (rows.get_mut(i).and_then(Option::take), app.wt_at(i)) {
                (Some(row), Some((r, w))) => {
                    let (line, hit) = wt_line(row, w, &shown_path(r, w), &cols, wide, width, now);
                    fields.insert(i, hit);
                    line
                }
                _ => match app.wt_ref(i) {
                    Some(WtRef::Header(r)) => repo_header(app, r),
                    _ => Line::default(),
                },
            },
            VLine::Inset(r, item) => {
                let mut spans = vec![Span::raw("    ")];
                spans.extend(inset_spans(app, Focus::Worktrees, r, item));
                Line::from(spans)
            }
        })
        .collect();
    app.wt_fields = fields;
    let sel = app.wt.pos.sel.checked_sub(app.wt.pos.offset);
    paint_rows(f, inner, lines, sel, hover_row(app, Focus::Worktrees), true);
}

// ---------------------------------------------------------------------------------------------
// Graph panel

/// No red: that's for remote labels (and conflicts, blocked agents).
const LANE_COLORS: [Color; 6] = [
    Color::Blue,
    Color::Magenta,
    Color::Green,
    Color::Yellow,
    Color::Cyan,
    Color::Indexed(208), // orange
];

fn lane_style(color: u8) -> Style {
    if color == graph::NO_COLOR {
        Style::new()
    } else {
        Style::new().fg(LANE_COLORS[color as usize % LANE_COLORS.len()])
    }
}

/// Compact relative age: `45s`, `12m`, `3h`, `5d`, `7w`, `4mo`, `2y`.
pub fn age(then: i64, now: i64) -> String {
    let d = (now - then).max(0);
    match d {
        d if d < 60 => format!("{d}s"),
        d if d < 3600 => format!("{}m", d / 60),
        d if d < 86400 => format!("{}h", d / 3600),
        d if d < 86400 * 14 => format!("{}d", d / 86400),
        d if d < 86400 * 60 => format!("{}w", d / (86400 * 7)),
        d if d < 86400 * 365 => format!("{}mo", d / (86400 * 30)),
        d => format!("{}y", d / (86400 * 365)),
    }
}

pub use crate::model::now_secs;

/// `[name]` in the worktree's lane color.
fn worktree_label(name: &str, color: u8) -> Span<'static> {
    Span::styled(format!("[{name}]"), lane_style(color).add_modifier(Modifier::BOLD))
}

/// The lane color of a worktree in the graph (its uncommitted row or HEAD commit).
pub fn worktree_color(snap: &Snapshot, w: &WorktreeView) -> Option<u8> {
    let g = &snap.graph;
    let r = *g.worktree_row.get(&w.path)?;
    Some(g.rows.get(r)?.color).filter(|&c| c != graph::NO_COLOR)
}

fn cells_spans(cells: &[graph::Cell]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span> = Vec::new();
    // Group consecutive cells of the same color into one span.
    for cell in cells {
        let style = lane_style(cell.color);
        match spans.last_mut() {
            Some(last) if last.style == style => last.content.to_mut().push(cell.ch),
            _ => spans.push(Span::styled(cell.ch.to_string(), style)),
        }
    }
    spans
}

/// Below this panel width the graph leaves out the author column.
const AUTHOR_MIN_WIDTH: usize = 100;
const AUTHOR_MAX: usize = 18;

/// Columns available for the subject on a commit row whose prefix is `prefix` wide.
fn subject_room(prefix: usize, width: usize) -> usize {
    let author = if width >= AUTHOR_MIN_WIDTH { AUTHOR_MAX + 2 } else { 0 };
    width.saturating_sub(prefix + author)
}

/// Everything on a commit row before the subject: lanes, sha, age, labels.
fn commit_prefix(app: &App, row: &Row, ci: usize, now: i64) -> Vec<Span<'static>> {
    let g = &app.snap.graph;
    let c = &g.commits[ci];
    let dim = Style::new().fg(C_DIM);
    let mut spans = cells_spans(&row.cells);
    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        c.id[..c.id.len().min(7)].to_string(),
        Style::new().fg(C_HASH),
    ));
    spans.push(Span::styled(format!(" {:>3} ", age(c.time, now)), dim));
    let mut refs: Vec<Span> = Vec::new();
    for l in &g.labels[ci] {
        match l.kind {
            LabelKind::Worktree => {
                spans.push(worktree_label(&l.text, row.color));
                let wi = app
                    .snap
                    .worktrees
                    .iter()
                    .position(|w| w.name == l.text && w.prunable.is_none());
                if let Some(wi) = wi {
                    if let Some(act) = app.agent_activity(wi) {
                        spans.extend(agent_spans(act, false));
                    }
                    if let Some(c) = cleanup_span(app.cleanup(wi), &app.snap.worktrees[wi]) {
                        spans.extend([c, Span::raw(" ")]);
                    }
                }
                spans.push(Span::raw(" "));
            }
            kind => {
                // Branches take their lane's color; tags stay yellow.
                let (text, style) = match kind {
                    LabelKind::Branch => (l.text.clone(), lane_style(row.color)),
                    LabelKind::Remote => (l.text.clone(), Style::new().fg(C_REMOTE)),
                    _ => (format!("tag: {}", l.text), Style::new().fg(Color::Yellow)),
                };
                if !refs.is_empty() {
                    refs.push(Span::styled(", ", dim));
                }
                refs.push(Span::styled(text, style));
            }
        }
    }
    if !refs.is_empty() {
        spans.push(Span::styled("(", dim));
        spans.extend(refs);
        spans.push(Span::styled(") ", dim));
    }
    spans
}

/// Column where inset content starts under graph row `row`.
fn inset_col(row: &Row) -> usize {
    row.cells.len().max(row.below.len()) + 2
}

/// Wrapped subject and message of graph row `r` for a panel `width` wide (`None` before the
/// first render, when the width is unknown).
pub(super) fn inset_text(app: &App, r: usize, width: usize) -> Option<InsetText> {
    if width == 0 {
        return None;
    }
    let g = &app.snap.graph;
    let row = g.rows.get(r)?;
    // Continuation lines of the subject start at the same column as the message body.
    let body = width.saturating_sub(inset_col(row));
    let subject = match row.kind {
        RowKind::Commit(ci) => {
            let room = subject_room(spans_width(&commit_prefix(app, row, ci, now_secs())), width);
            inset::wrap(&g.commits[ci].subject, room, body)
        }
        RowKind::Uncommitted(_) => Vec::new(),
    };
    let message = app
        .row_doc(Focus::Graph, r)
        .filter(|e| e.doc.is_some())
        .map(|e| e.message.iter().flat_map(|l| inset::wrap(l, body, body)).collect());
    // A diff line is drawn after two spaces.
    let diff = body.saturating_sub(2);
    Some(InsetText { subject, message, diff })
}

fn graph_line(app: &App, r: usize, now: i64, width: usize) -> Line<'static> {
    let g = &app.snap.graph;
    let row = &g.rows[r];
    match row.kind {
        RowKind::Commit(ci) => {
            let c = &g.commits[ci];
            let mut spans = commit_prefix(app, row, ci, now);
            // An open row wraps its subject onto continuation lines; otherwise it is truncated.
            let subject = match app.graph.texts.get(&r).and_then(|t| t.subject.first()) {
                Some(first) => first.clone(),
                None if width >= AUTHOR_MIN_WIDTH => truncate(&c.subject, subject_room(spans_width(&spans), width)),
                None => c.subject.clone(),
            };
            if width >= AUTHOR_MIN_WIDTH {
                // Subject, then the author right-aligned.
                let author = truncate(&c.author, AUTHOR_MAX);
                let gap = width.saturating_sub(spans_width(&spans) + subject.width() + author.width());
                spans.push(Span::raw(subject));
                spans.push(Span::raw(" ".repeat(gap)));
                spans.push(Span::styled(author, Style::new().fg(C_DIM)));
            } else {
                spans.push(Span::raw(subject));
            }
            Line::from(spans)
        }
        RowKind::Uncommitted(wi) => {
            let mut spans = cells_spans(&row.cells);
            spans.push(Span::raw(" "));
            if let Some(w) = app.snap.worktrees.get(wi) {
                spans.push(worktree_label(&w.name, row.color));
                if let Some(act) = app.agent_activity(wi) {
                    spans.extend(agent_spans(act, false));
                }
                if let Some(c) = cleanup_span(app.cleanup(wi), w) {
                    spans.extend([c, Span::raw(" ")]);
                }
                spans.push(Span::raw(" "));
                spans.extend(count_spans(w, app.nerd_font));
                // Trailing space in the same style: the italic d's top overhangs into the next
                // cell, which terminals clip or draw in that cell's style.
                spans.push(Span::styled(
                    " uncommitted ",
                    Style::new().fg(Color::Red).add_modifier(Modifier::ITALIC),
                ));
            }
            Line::from(spans)
        }
    }
}

fn draw_graph(f: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == Focus::Graph && !app.shell_focus;
    let mut title = vec![Span::raw(" graph ")];
    if app.headers() {
        let name = app.repo_label(app.active);
        title.push(Span::styled(
            format!("{name} "),
            Style::new().add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(b) = &app.snap.base {
        title.push(Span::styled(format!("· base {b} "), Style::new().fg(C_DIM)));
    }
    // The filter asked for; "…" until a graph with it arrives.
    let wanted = app.repos.get(app.active).map(|r| r.filter.clone()).unwrap_or_default();
    if !wanted.is_empty() {
        let pending = if app.snap.graph.filter == wanted { "" } else { " …" };
        title.push(Span::styled(
            format!("· only {}{pending} ", wanted.join(" ")),
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
        title.push(Span::styled("F: all ", Style::new().fg(C_DIM)));
    }
    let block = panel(Line::from(title), focused);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let height = inner.height as usize;
    let g = app.snap.graph.clone();
    if g.rows.is_empty() {
        let msg = if let Some(msg) = no_repo_msg(app) {
            msg
        } else if app.snap.statuses_loaded && g.commits.is_empty() && app.snap.error.is_none() {
            " no commits yet"
        } else {
            " loading…"
        };
        f.render_widget(Paragraph::new(Span::styled(msg, Style::new().fg(C_DIM))), inner);
        return;
    }

    app.set_wrap_width(inner.width as usize);
    let len = app.graph.lines.len();
    if let Some(path) = app.graph_jump.take()
        && let Some(&row) = g.worktree_row.get(&path)
        && let Some(idx) = inset::index_of_row(&app.graph.lines, row)
    {
        let pos = &mut app.graph.pos;
        pos.sel = idx;
        pos.follow = false;
        // Only scroll when the row is not comfortably visible; then put it a third from the top.
        let margin = (height / 4).min(3);
        if idx < pos.offset + margin || idx + margin >= pos.offset + height {
            pos.offset = idx.saturating_sub(height / 3);
        }
        pos.offset = pos.offset.min(len.saturating_sub(height));
    }
    app.graph.pos.clamp(len);
    app.graph.pos.scroll_into_view(height);

    let now = now_secs();
    let width = inner.width as usize;
    let visible: Vec<VLine> = app
        .graph
        .lines
        .iter()
        .skip(app.graph.pos.offset)
        .take(height)
        .copied()
        .collect();
    let mut lines: Vec<Line> = visible.into_iter().map(|l| graph_vline(app, l, now, width)).collect();
    if g.truncated && lines.len() < height {
        lines.push(Line::from(Span::styled(
            format!(" … older history not loaded yet ({} commits shown)", g.commits.len()),
            Style::new().fg(C_DIM),
        )));
    }
    let sel = app.graph.pos.sel.checked_sub(app.graph.pos.offset);
    let off = app.graph.pos.offset;
    paint_rows(f, inner, lines, sel, hover_row(app, Focus::Graph), true);
    // A drag's selection.
    if let Some(s) = app.graph_selection {
        for y in 0..height.min(app.graph.lines.len().saturating_sub(off)) {
            if let (Some(cols), Some(text)) = (s.cols((off + y, 0)), graph_row_text(app, off + y)) {
                select::paint(f.buffer_mut(), inner, inner.y + y as u16, &text, cols, SELECTION);
            }
        }
    }
}

/// Graph line `l` as drawn in a panel `width` wide.
fn graph_vline(app: &App, l: VLine, now: i64, width: usize) -> Line<'static> {
    match l {
        VLine::Row(r) => graph_line(app, r, now, width),
        VLine::Inset(r, item) => {
            // Keep drawing the lanes that pass by, then the inset content.
            let row = &app.snap.graph.rows[r];
            let text = app.graph.texts.get(&r);
            let content = match (item, text) {
                (Item::Subject(k), Some(t)) => {
                    let line = t.subject.get(k).cloned().unwrap_or_default();
                    vec![Span::raw(line)]
                }
                (Item::Message(i), Some(InsetText { message: Some(m), .. })) => {
                    let line = m.get(i).cloned().unwrap_or_default();
                    let style = Style::new().fg(C_DIM).add_modifier(Modifier::ITALIC);
                    vec![Span::styled(line, style)]
                }
                _ => inset_spans(app, Focus::Graph, r, item),
            };
            let mut spans = cells_spans(&row.below);
            spans.push(Span::raw(" ".repeat(inset_col(row).saturating_sub(row.below.len()))));
            spans.extend(content);
            Line::from(spans)
        }
    }
}

/// Graph line `i` as drawn, without its lanes, for selecting text: rows of a wrapped diff line
/// also without their blank +/- column, joining the line's first row.
pub(super) fn graph_row_text(app: &App, i: usize) -> Option<select::RowText> {
    let l = *app.graph.lines.get(i)?;
    let row = app.snap.graph.rows.get(l.row())?;
    let width = content(app.areas.graph).width as usize;
    let (x0, joins) = match l {
        VLine::Row(_) => (row.cells.len() + 1, false),
        // Diff lines are indented two columns (`inset_spans`).
        VLine::Inset(_, Item::Diff(_, _, k)) => (inset_col(row) + 2 + usize::from(k > 0), k > 0),
        VLine::Inset(..) => (inset_col(row), false),
    };
    let line = graph_vline(app, l, now_secs(), width);
    let s: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    Some(select::RowText {
        text: select::slice_cols(&s, x0, None).to_string(),
        x0: x0 as isize,
        joins,
    })
}

// ---------------------------------------------------------------------------------------------
// Footer and help

pub fn tilde(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s,
    }
}

/// Footer details of a repository header: where it is, and what its worktrees are up to.
fn repo_details(app: &App, r: usize) -> Line<'static> {
    let repo = &app.repos[r];
    let snap = &repo.snap;
    let dim = Style::new().fg(C_DIM);
    let warn = Style::new().fg(C_CONFLICT);
    let host = repo.host.remote().map(|h| format!("{h}:")).unwrap_or_default();
    if let Some(e) = &repo.error {
        return Line::from(vec![
            Span::raw(format!("{host}{} ", repo.common_dir.display())),
            Span::styled(first_line(e), warn),
        ]);
    }
    let mut spans = vec![Span::raw(format!("{host}{}", tilde(&repo.common_dir)))];
    match app.remote_of(r).map(|x| &x.state) {
        Some(RemoteState::Down { reason, retry }) => {
            let secs = retry.saturating_duration_since(std::time::Instant::now()).as_secs();
            spans.push(Span::styled("  ·  ", dim));
            spans.push(Span::styled(format!("{} (retry in {secs}s)", first_line(reason)), warn));
            return Line::from(spans);
        }
        Some(RemoteState::Connecting) => {
            spans.push(Span::styled("  ·  connecting…", dim));
            return Line::from(spans);
        }
        Some(RemoteState::Up(version)) => {
            spans.push(Span::styled(format!("  ·  canopy {version}"), dim));
        }
        None => {}
    }
    for m in &repo.mirrors {
        spans.push(Span::styled("  ·  ", dim));
        match app.remote_state(&m.host) {
            Some(RemoteState::Down { reason, .. }) => {
                spans.push(Span::styled(format!("{}: {}", m.host, first_line(reason)), warn));
            }
            _ => spans.push(Span::styled(
                format!("also watched from {} (its edits, its agents)", m.host),
                dim,
            )),
        }
    }
    if let Some(b) = &snap.base {
        spans.push(Span::styled("  ·  ", dim));
        spans.push(Span::raw(format!("base {b}")));
    }
    let watched = snap.worktrees.iter().filter(|w| w.watched).count();
    let trees = snap.worktrees.iter().filter(|w| w.has_worktree()).count();
    spans.push(Span::styled("  ·  ", dim));
    spans.push(Span::styled(format!("{watched}/{trees} watched"), dim));
    Line::from(spans)
}

fn worktree_details(app: &App, wi: usize) -> Option<Line<'static>> {
    let w = app.snap.worktrees.get(wi)?;
    let dim = Style::new().fg(C_DIM);
    let mut spans = vec![Span::raw(tilde(&w.path))];
    let sep = || Span::styled("  ·  ", dim);
    if let Some(h) = &w.head {
        spans.push(sep());
        spans.push(Span::styled(h[..h.len().min(8)].to_string(), Style::new().fg(C_HASH)));
    }
    match (&w.branch, w.status.as_ref().and_then(|s| s.upstream.clone())) {
        (Some(b), Some(up)) => {
            spans.push(sep());
            spans.push(Span::raw(format!("{b} → {up}")));
        }
        (None, _) if !w.bare => {
            spans.push(sep());
            spans.push(Span::styled("detached", dim));
        }
        _ => {}
    }
    if let Some(ch) = &w.changes
        && !ch.files.is_empty()
    {
        spans.push(sep());
        let n = ch.files.len();
        spans.push(Span::raw(format!("{n} file{} ", if n == 1 { "" } else { "s" })));
        spans.extend(add_del_spans(ch.adds as usize, ch.dels as usize));
        spans.push(Span::styled(" since fork", dim));
    }
    if !w.overlaps.is_empty() {
        // `⚠ feat-x: src/a.rs, src/b.rs +2 · main: README.md`
        spans.push(sep());
        let style = Style::new().fg(C_OVERLAP);
        spans.push(Span::styled("⚠ ", style));
        for (i, o) in w.overlaps.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" · ", dim));
            }
            spans.push(Span::styled(format!("{}: ", o.with), style));
            let shown: Vec<&str> = o.files.iter().take(3).map(String::as_str).collect();
            spans.push(Span::raw(shown.join(", ")));
            if o.files.len() > 3 {
                spans.push(Span::styled(format!(" +{}", o.files.len() - 3), dim));
            }
        }
    }
    let base = app.snap.base.as_deref().unwrap_or("base");
    let into = w.merged_into.as_deref().unwrap_or(base);
    let landed = match w.landed {
        Some(Landed::Merged) => Some(format!("merged into {into}")),
        Some(Landed::Applied) => Some(format!("in {base} (squashed or rebased)")),
        Some(Landed::Unused) => Some("no commits of its own".to_string()),
        None => None,
    };
    if let Some(text) = landed {
        spans.push(sep());
        let style = if w.is_merged() {
            Style::new().fg(Color::Green)
        } else {
            dim
        };
        spans.push(Span::styled(text, style));
    }
    match app.cleanup(wi) {
        Cleanup::Safe if w.landed == Some(Landed::Unused) => spans.push(Span::styled(
            ", nothing to lose: Backspace removes it",
            Style::new().fg(C_UNUSED),
        )),
        Cleanup::Safe => spans.push(Span::styled(
            ", safe to clean up (Backspace)",
            Style::new().fg(Color::Green),
        )),
        Cleanup::Untracked => spans.push(Span::styled(
            ", cleaning up would lose untracked files",
            Style::new().fg(C_MODIFIED),
        )),
        Cleanup::No => {}
    }
    if app.cleanup(wi) != Cleanup::No && app.herdr_unseen(app.active, w) {
        spans.push(Span::styled(
            ", but no herdr here has its workspace: pick it in the popup",
            Style::new().fg(C_MODIFIED),
        ));
    }
    if app.snap.watching && !w.watched && w.has_worktree() {
        spans.push(sep());
        spans.push(Span::styled("not watched: polled", dim));
    }
    if let Some(r) = &w.locked {
        spans.push(sep());
        let r = if r.is_empty() { String::new() } else { format!(": {r}") };
        spans.push(Span::styled(format!("locked{r}"), Style::new().fg(C_MODIFIED)));
    }
    if let Some(e) = &w.status_error {
        spans.push(sep());
        spans.push(Span::styled(
            e.lines().next().unwrap_or("").to_string(),
            Style::new().fg(C_CONFLICT),
        ));
    }
    Some(Line::from(spans))
}

fn graph_details(app: &App) -> Option<Line<'static>> {
    let g = &app.snap.graph;
    let row = app.graph.lines.get(app.graph.pos.sel)?.row();
    match g.rows.get(row)?.kind {
        RowKind::Uncommitted(wi) => worktree_details(app, wi),
        RowKind::Commit(ci) => {
            let c = &g.commits[ci];
            let dim = Style::new().fg(C_DIM);
            let mut spans = vec![
                Span::styled(c.id[..c.id.len().min(10)].to_string(), Style::new().fg(C_HASH)),
                Span::styled("  ·  ", dim),
                Span::raw(c.author.clone()),
                Span::styled("  ·  ", dim),
                Span::raw(format!("{} ({} ago)", local_date(c.time), age(c.time, now_secs()))),
            ];
            if c.parents.len() > 1 {
                spans.push(Span::styled(format!("  ·  merge of {}", c.parents.len()), dim));
            }
            Some(Line::from(spans))
        }
    }
}

/// `herdr: 3 agents, 1 blocked · ` for the agents working in this repo's worktrees (empty when
/// herdr isn't connected).
fn herdr_summary(app: &App) -> Vec<Span<'static>> {
    if !app.any_herdr() {
        return Vec::new();
    }
    let dim = Style::new().fg(C_DIM);
    let acts: Vec<herdr::Activity> = app
        .repos
        .iter()
        .enumerate()
        .flat_map(|(r, repo)| (0..repo.snap.worktrees.len()).map(move |wi| (r, wi)))
        .filter_map(|(r, wi)| app.agent_activity_in(r, wi))
        .collect();
    let total: usize = acts.iter().map(|a| a.count).sum();
    let blocked = app.agents_in_state(AgentState::Blocked);
    let mut spans = vec![Span::styled(
        match total {
            0 => "herdr: no agents".to_string(),
            1 => "herdr: 1 agent".to_string(),
            n => format!("herdr: {n} agents"),
        },
        dim,
    )];
    if blocked > 0 {
        spans.push(Span::styled(", ", dim));
        spans.push(Span::styled(
            format!("{blocked} blocked"),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(" · ", dim));
    spans
}

/// `⚠ gh-b-001 down · ` for remote hosts that aren't connected (their header rows say why; a
/// host with nothing found yet has none).
fn hosts_down(app: &App) -> Vec<Span<'static>> {
    let down: Vec<&str> = app
        .remotes
        .iter()
        .filter(|x| matches!(x.state, RemoteState::Down { .. }))
        .map(|x| x.host.as_str())
        .collect();
    if down.is_empty() {
        return Vec::new();
    }
    vec![
        Span::styled(format!("⚠ {} down", down.join(", ")), Style::new().fg(C_CONFLICT)),
        Span::styled(" · ", Style::new().fg(C_DIM)),
    ]
}

/// Footer summary of how the view stays fresh: `watching 8/9 · poll 60s`, `no poll`, ….
fn refresh_mode(app: &App) -> String {
    let all = || app.repos.iter().flat_map(|r| r.snap.worktrees.iter());
    let trees = all().filter(|w| w.has_worktree()).count();
    let watched = all().filter(|w| w.watched).count();
    let watch = if !app.repos.iter().any(|r| r.snap.watching) {
        String::new()
    } else if watched > 0 {
        format!("watching {watched}/{trees} · ")
    } else {
        "watching git · ".into()
    };
    let poll = if app.repos.iter().any(|r| r.snap.polling) {
        format!("poll {}", secs(app.interval_ms))
    } else {
        "no poll (r)".into()
    };
    format!("{watch}{poll} ")
}

/// `60s`, `1.5s`: an interval without a pointless `.0`.
fn secs(ms: u128) -> String {
    if ms.is_multiple_of(1000) {
        format!("{}s", ms / 1000)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

/// `YYYY-MM-DD HH:MM EDT` in the local timezone (`TZ`, else `/etc/localtime`, via libc), or
/// [`utc_date`] when libc can't convert.
pub fn local_date(t: i64) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tt = t as libc::time_t;
    if unsafe { libc::localtime_r(&tt, &mut tm) }.is_null() {
        return utc_date(t);
    }
    let zone = if tm.tm_zone.is_null() {
        String::new()
    } else {
        unsafe { std::ffi::CStr::from_ptr(tm.tm_zone) }
            .to_string_lossy()
            .into_owned()
    };
    let zone = if zone.is_empty() {
        let off = tm.tm_gmtoff / 60;
        format!(
            "{}{:02}{:02}",
            if off < 0 { '-' } else { '+' },
            off.abs() / 60,
            off.abs() % 60
        )
    } else {
        zone
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02} {zone}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// `YYYY-MM-DD HH:MM UTC` from unix seconds (civil-from-days, no timezone database needed).
pub fn utc_date(t: i64) -> String {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

/// Style for one line of `git show` / `git diff` output.
fn diff_line_style(line: &str) -> Style {
    let b = line.as_bytes();
    if line.starts_with("diff --git ") || line.starts_with("diff --cc ") {
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else if line.starts_with("── ") {
        // A side's heading in the overlaps view.
        Style::new().fg(C_OVERLAP).add_modifier(Modifier::BOLD)
    } else if line.starts_with("commit ") {
        Style::new().fg(Color::Yellow)
    } else if line == "---" {
        Style::new().fg(C_DIM)
    } else if line.starts_with("+++ ") || line.starts_with("--- ") {
        Style::new().add_modifier(Modifier::BOLD)
    } else if line.starts_with("@@") {
        Style::new().fg(Color::Cyan)
    } else if b.first() == Some(&b'+') {
        Style::new().fg(Color::Green)
    } else if b.first() == Some(&b'-') {
        Style::new().fg(Color::Red)
    } else if [
        "index ",
        "new file",
        "deleted file",
        "similarity ",
        "rename ",
        "old mode",
        "new mode",
        "Binary ",
    ]
    .iter()
    .any(|p| line.starts_with(p))
    {
        Style::new().fg(C_DIM)
    } else if line.starts_with("Untracked files") {
        Style::new().fg(C_UNTRACKED).add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    }
}

/// Diffstat lines (` path | 12 +++--`) get colored plus/minus bars.
fn stat_line(line: &str) -> Option<Line<'static>> {
    let (path, rest) = line.rsplit_once(" | ")?;
    if !line.starts_with(' ') {
        return None;
    }
    let bar_start = rest.find(['+', '-'])?;
    let (num, bar) = rest.split_at(bar_start);
    if !bar.chars().all(|c| c == '+' || c == '-') {
        return None;
    }
    let plus = bar.chars().filter(|&c| c == '+').count();
    Some(Line::from(vec![
        Span::raw(format!("{path} | {num}")),
        Span::styled("+".repeat(plus), Style::new().fg(Color::Green)),
        Span::styled("-".repeat(bar.len() - plus), Style::new().fg(Color::Red)),
    ]))
}

/// Drop the first `cols` display columns of `s`.
/// Row `k` of a diff line wrapped to `width` columns (`None`: the whole line): the first row
/// as is, continuation rows behind a blank +/- column, in the line's color.
fn diff_row(line: &str, width: Option<usize>, k: usize) -> Vec<Span<'static>> {
    let style = diff_line_style(line);
    let Some(w) = width else {
        return vec![Span::styled(line.to_string(), style)];
    };
    let Some(range) = inset::wrap_ranges(line, w).into_iter().nth(k) else {
        return vec![];
    };
    let text = line[range].to_string();
    if k == 0 {
        vec![Span::styled(text, style)]
    } else {
        vec![Span::raw(" "), Span::styled(text, style)]
    }
}

fn skip_cols(s: &str, cols: usize) -> &str {
    if cols == 0 {
        return s;
    }
    let mut w = 0;
    for (i, c) in s.char_indices() {
        if w >= cols {
            return &s[i..];
        }
        w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
    }
    ""
}

fn status_color(status: char) -> Color {
    match status {
        'A' => Color::Green,
        'D' => Color::Red,
        'R' | 'C' => Color::Blue,
        'U' => C_CONFLICT,
        '?' => C_UNTRACKED,
        _ => Color::Yellow,
    }
}

/// `+12 -3` with colors (zero sides omitted).
fn add_del_spans(adds: usize, dels: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    if adds > 0 {
        out.push(Span::styled(format!("+{adds}"), Style::new().fg(Color::Green)));
    }
    if dels > 0 {
        if !out.is_empty() {
            out.push(Span::raw(" "));
        }
        out.push(Span::styled(format!("-{dels}"), Style::new().fg(Color::Red)));
    }
    out
}

/// The file list as a table (the overlaps view): status, path, then one `+a -d` column per side.
struct FileTable {
    path: usize,
    cols: Vec<usize>,
}

impl FileTable {
    /// Paths get what the side columns leave, at least this much (cut from the left; the full
    /// path is in the diff pane's title).
    const MIN_PATH: usize = 16;
    const MAX_HEADER: usize = 24;
    /// Status letter and its padding before the path.
    const LEAD: usize = 4;

    fn new(columns: &[String], files: &[FileDiff], width: usize) -> Self {
        let cols: Vec<usize> = columns
            .iter()
            .enumerate()
            .map(|(k, name)| {
                let cells = files
                    .iter()
                    .map(|f| spans_width(&Self::cell(f.cells.get(k).copied().flatten())));
                cells.fold(name.width().min(Self::MAX_HEADER), usize::max)
            })
            .collect();
        let used = Self::LEAD + cols.iter().map(|w| w + 2).sum::<usize>();
        let longest = files.iter().map(|f| f.path.width()).max().unwrap_or(0).max(4);
        let path = longest.min(width.saturating_sub(used).max(Self::MIN_PATH));
        FileTable { path, cols }
    }

    /// `+a -d`; `·` where that side didn't touch the file, `±0` where it no longer differs (or
    /// only binary content changed).
    fn cell(c: Option<(usize, usize)>) -> Vec<Span<'static>> {
        let dim = Style::new().fg(C_DIM);
        match c {
            None => vec![Span::styled("·", dim)],
            Some((0, 0)) => vec![Span::styled("±0", dim)],
            Some((a, d)) => add_del_spans(a, d),
        }
    }

    fn header(&self, columns: &[String]) -> Line<'static> {
        let dim = Style::new().fg(C_DIM);
        let mut spans = vec![
            Span::raw(" ".repeat(Self::LEAD)),
            Span::styled(pad("file".into(), self.path), dim),
        ];
        for (k, (name, w)) in columns.iter().zip(&self.cols).enumerate() {
            // This worktree first, then the sides it overlaps with.
            let style = match k {
                0 => Style::new().add_modifier(Modifier::BOLD),
                _ => Style::new().fg(C_OVERLAP).add_modifier(Modifier::BOLD),
            };
            spans.push(Span::raw("  "));
            spans.push(Span::styled(pad(truncate(name, *w), *w), style));
        }
        Line::from(spans)
    }

    fn row(&self, file: &FileDiff) -> Line<'static> {
        let mut spans = vec![
            Span::styled(format!(" {} ", file.status), Style::new().fg(status_color(file.status))),
            Span::raw(" "),
            Span::raw(pad(truncate_left(&file.path, self.path), self.path)),
        ];
        for (k, w) in self.cols.iter().enumerate() {
            let cell = Self::cell(file.cells.get(k).copied().flatten());
            let cw = spans_width(&cell);
            spans.push(Span::raw("  "));
            spans.extend(cell);
            spans.push(Span::raw(" ".repeat(w.saturating_sub(cw))));
        }
        Line::from(spans)
    }
}

fn draw_diff(f: &mut Frame, app: &mut App, area: Rect) {
    // Files that other worktrees changed too (for a worktree's diff): file → their names. The
    // overlaps view itself names the other side on each entry instead.
    let overlapping: std::collections::HashMap<String, Vec<String>> = app
        .diff
        .as_ref()
        .filter(|d| !matches!(d.target, crate::diff::Target::Overlaps { .. }))
        .and_then(|d| d.target.worktree())
        .and_then(|p| app.diff_worktree(p))
        .map(|w| {
            let mut m: std::collections::HashMap<String, Vec<String>> = Default::default();
            for o in &w.overlaps {
                for file in &o.files {
                    m.entry(file.clone()).or_default().push(o.with.clone());
                }
            }
            m
        })
        .unwrap_or_default();
    let Some(d) = app.diff.as_mut() else { return };
    let dim = Style::new().fg(C_DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let title = Line::from(vec![
        Span::raw(" "),
        Span::styled(d.title.clone(), bold),
        Span::raw(" "),
    ]);

    // File list on top (only when there are files), the selected entry's diff below.
    let body_area = if d.has_files() {
        let header = d.header_rows();
        let want = (d.entries() + header) as u16 + CHROME;
        let h = want
            .min((area.height * 2 / 5).max(5))
            .min(area.height.saturating_sub(3));
        let [list, body] = Layout::vertical([Constraint::Length(h), Constraint::Min(0)]).areas(area);
        d.list_area = list;

        let (adds, dels) = d.files().iter().fold((0, 0), |(a, r), f| (a + f.adds, r + f.dels));
        let n = d.files().len();
        let mut summary = vec![Span::styled(
            format!(" {n} file{} ", if n == 1 { "" } else { "s" }),
            dim,
        )];
        summary.extend(add_del_spans(adds, dels));
        summary.push(Span::raw(" "));
        let block = panel(title.clone(), d.pane == Pane::Files).title_top(Line::from(summary).right_aligned());
        let inner = block.inner(list);
        f.render_widget(block, list);
        let [head_area, inner] = Layout::vertical([Constraint::Length(header as u16), Constraint::Min(0)]).areas(inner);

        let rows = inner.height as usize;
        if d.sel < d.list_offset {
            d.list_offset = d.sel;
        } else if rows > 0 && d.sel >= d.list_offset + rows {
            d.list_offset = d.sel + 1 - rows;
        }
        let overview_label = if d.is_commit() {
            "commit message & stats"
        } else {
            "summary"
        };
        let width = inner.width as usize;
        // Counts form a column right after the longest path (not pinned to the far edge).
        let counts_w = d
            .files()
            .iter()
            .map(|f| spans_width(&add_del_spans(f.adds, f.dels)))
            .max()
            .unwrap_or(0);
        let longest = d.files().iter().map(|f| f.path.width()).max().unwrap_or(0);
        let path_w = longest.min(width.saturating_sub(4 + counts_w + 2));
        let table = (header > 0).then(|| FileTable::new(d.columns(), d.files(), width));
        if let Some(t) = &table {
            f.render_widget(Paragraph::new(t.header(d.columns())), head_area);
        }
        let lines: Vec<Line> = (d.list_offset..d.entries())
            .take(rows)
            .map(|i| match i.checked_sub(1).map(|fi| &d.files()[fi]) {
                None => Line::from(vec![Span::styled(" ≡ ", dim), Span::styled(overview_label, dim)]),
                Some(file) if table.is_some() => table.as_ref().unwrap().row(file),
                Some(file) => {
                    let counts = add_del_spans(file.adds, file.dels);
                    let path = pad(truncate(&file.path, path_w), path_w);
                    let mut spans = vec![
                        Span::styled(format!(" {} ", file.status), Style::new().fg(status_color(file.status))),
                        Span::raw(" "),
                        Span::raw(path),
                        Span::raw("  "),
                    ];
                    let cw = spans_width(&counts);
                    spans.extend(counts);
                    let also = overlapping.get(&file.path).or_else(|| {
                        // An untracked directory in the overlap stands for the files under it.
                        overlapping
                            .iter()
                            .find(|(k, _)| k.ends_with('/') && file.path.starts_with(k.as_str()))
                            .map(|(_, v)| v)
                    });
                    if let Some(names) = also {
                        spans.push(Span::raw(" ".repeat(counts_w - cw + 2)));
                        spans.push(Span::styled(
                            format!("⚠ also in {}", names.join(", ")),
                            Style::new().fg(C_OVERLAP),
                        ));
                    }
                    Line::from(spans)
                }
            })
            .collect();
        let sel = d.sel.checked_sub(d.list_offset);
        paint_rows(f, inner, lines, sel, d.hover, d.pane == Pane::Files);
        body
    } else {
        d.list_area = Rect::default();
        area
    };
    d.body_area = body_area;
    if d.place {
        d.place_cursor();
    }

    let height = content(body_area).height as usize;
    let body = d.body();
    let label: Vec<Span> = match d.selected_file() {
        _ if !d.has_files() => title.spans.clone(),
        Some(file) => vec![
            Span::raw(" "),
            Span::styled(file.status.to_string(), Style::new().fg(status_color(file.status))),
            Span::raw(" "),
            Span::styled(file.path.clone(), bold),
            Span::raw(" "),
        ],
        None => vec![
            Span::raw(" "),
            Span::styled(if d.is_commit() { "commit" } else { "summary" }, bold),
            Span::raw(" "),
        ],
    };
    // The rows on screen: (line, row of that line), from the scroll position down.
    let width = d.wrap_width();
    let wraps = |li: usize| width.filter(|_| d.line_wraps(li));
    let mut shown: Vec<(usize, usize)> = Vec::with_capacity(height);
    let mut sub = d.sub;
    for li in d.scroll..body.len() {
        let rows = d.rows(li);
        shown.extend((sub.min(rows - 1)..rows).map(|k| (li, k)).take(height - shown.len()));
        sub = 0;
        if shown.len() == height {
            break;
        }
    }
    let at_end = shown
        .last()
        .is_none_or(|&(li, k)| li + 1 >= body.len() && k + 1 >= d.rows(li));
    let position = if d.scroll > 0 || d.sub > 0 || !at_end {
        let end = shown.last().map_or(d.scroll, |&(li, _)| li) + 1;
        format!(" {}–{} of {} ", d.scroll + 1, end, body.len())
    } else {
        String::new()
    };
    let focused = d.pane == Pane::Body || !d.has_files();
    let block = panel(Line::from(label), focused).title_top(Line::styled(position, dim).right_aligned());
    let inner = block.inner(body_area);
    f.render_widget(block, body_area);
    let lines: Vec<Line> = match &d.doc {
        None => vec![Line::styled(" loading…", dim)],
        Some(Err(e)) => e
            .lines()
            .map(|l| Line::styled(format!(" {l}"), Style::new().fg(C_CONFLICT)))
            .collect(),
        Some(Ok(_)) => shown
            .iter()
            .map(|&(li, k)| {
                let l = &body[li];
                match wraps(li) {
                    Some(w) if d.rows(li) > 1 => Line::from(diff_row(l, Some(w), k)),
                    // Wrapping lines don't pan (the ones that fit have nothing to pan to).
                    w => {
                        let visible = skip_cols(l, if w.is_some() { 0 } else { d.hscroll });
                        stat_line(visible).unwrap_or_else(|| Line::styled(visible.to_string(), diff_line_style(l)))
                    }
                }
            })
            .collect(),
    };
    // The cursor line (all its rows), then a drag's selection over it.
    let loaded = matches!(d.doc, Some(Ok(_)));
    for (i, line) in lines.into_iter().enumerate().take(inner.height as usize) {
        let row = Rect {
            y: inner.y + i as u16,
            height: 1,
            ..inner
        };
        let mut p = Paragraph::new(line);
        let at = shown.get(i).filter(|_| loaded);
        if at.is_some_and(|&(li, _)| li == d.cur) {
            p = p.style(Style::new().bg(if focused { SEL_FOCUSED } else { SEL_UNFOCUSED }));
        }
        f.render_widget(p, row);
        if let (Some(&(li, k)), Some(sel)) = (at, d.selection)
            && let (Some(cols), Some(text)) = (sel.cols((li, k)), d.row_text(li, k))
        {
            select::paint(f.buffer_mut(), inner, row.y, &text, cols, SELECTION);
        }
    }
    d.shown = shown;
}

fn draw_diff_footer(f: &mut Frame, app: &App, area: Rect) {
    let [details, hints] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let Some(d) = &app.diff else { return };
    let mut msg = match &d.target {
        crate::diff::Target::Commit { id, .. } => id.clone(),
        t => t.worktree().map(tilde).unwrap_or_default(),
    };
    if d.hscroll > 0 && !d.wrap {
        msg.push_str(&format!("  ·  scrolled right {} columns", d.hscroll));
    }
    let details_line = match &app.notice {
        Some(n) => Span::styled(format!(" {n}"), Style::new().fg(C_MODIFIED)),
        None => Span::styled(format!(" {msg}"), Style::new().fg(C_DIM)),
    };
    f.render_widget(Paragraph::new(details_line), details);
    if app.copy_pending {
        f.render_widget(Paragraph::new(copy_hints(app)), hints);
        return;
    }

    let key = |k: &'static str| Span::styled(k, Style::new().fg(Color::Cyan));
    let text = |t: &'static str| Span::styled(t, Style::new().fg(C_DIM));
    let mut spans = vec![Span::raw(" ")];
    if d.pane == Pane::Files && d.has_files() {
        spans.extend([key("↑↓"), text(" file  "), key("Enter/Tab"), text(" into diff  ")]);
    } else {
        spans.extend([key("↑↓"), text(" move  ")]);
        if d.has_files() {
            spans.extend([key("n/p"), text(" file  "), key("Tab"), text(" file list  ")]);
        }
    }
    spans.extend([key("PgUp/PgDn"), text(" page  ")]);
    if !d.wrap || !d.flipped.is_empty() {
        spans.extend([key("←→"), text(" pan  ")]);
    }
    spans.extend([
        key("z/Z"),
        text(if d.wrap {
            " unwrap line/all  "
        } else {
            " wrap line/all  "
        }),
        key("r"),
        text(" reload  "),
        key("y"),
        text(" copy  "),
        key("q"),
        text(" back"),
    ]);
    f.render_widget(Paragraph::new(Line::from(spans)), hints);
}

/// The inset shell: its screen, drawn cell by cell, and the cursor while it has the keys.
fn draw_shell(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(shell) = app.shell.as_mut() else { return };
    let focused = app.shell_focus;
    let dim = Style::new().fg(C_DIM);
    let hint = match (focused, shell.label.as_str()) {
        (true, "shell") => " Ctrl-] back to canopy · exit to close ".to_string(),
        (true, label) => format!(" Ctrl-] back to canopy · quit {label} to close "),
        (false, _) => " click or Tab to type ".to_string(),
    };
    // `── shell · feat-auth ~/…/wt/feat-auth ──── hint`, the path shortened to fit.
    let name = app
        .repos
        .iter()
        .flat_map(|r| r.snap.worktrees.iter())
        .find(|w| w.path == shell.term.path)
        .map(|w| w.name.clone());
    let mut title = vec![Span::raw(format!(" {} ", shell.label))];
    if let Some(n) = &name {
        title.push(Span::styled("· ", dim));
        title.push(Span::styled(format!("{n} "), Style::new().add_modifier(Modifier::BOLD)));
    }
    let room = (area.width as usize).saturating_sub(spans_width(&title) + hint.width() + 6);
    if room >= 8 {
        title.push(Span::styled(
            format!("{} ", truncate_left(&tilde(&shell.term.path), room)),
            dim,
        ));
    }
    let title = Line::from(title);
    let block = panel(title, focused).title_top(Line::styled(hint, dim).right_aligned());
    let inner = block.inner(area);
    f.render_widget(block, area);
    shell.term.resize(inner.height, inner.width);
    let parser = shell.term.screen();
    let screen = parser.screen();
    let buf = f.buffer_mut();
    for row in 0..inner.height {
        for col in 0..inner.width {
            let Some(cell) = screen.cell(row, col) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::new()
                .fg(term_color(cell.fgcolor()))
                .bg(term_color(cell.bgcolor()));
            for (on, m) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    style = style.add_modifier(m);
                }
            }
            let text = if cell.has_contents() { cell.contents() } else { " " };
            buf[(inner.x + col, inner.y + row)].set_symbol(text).set_style(style);
        }
    }
    if focused && !screen.hide_cursor() && screen.scrollback() == 0 {
        let (row, col) = screen.cursor_position();
        if row < inner.height && col < inner.width {
            f.set_cursor_position((inner.x + col, inner.y + row));
        }
    }
}

fn term_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Rows of path candidates shown at once under the `/` prompt.
const CANDIDATES_SHOWN: usize = 10;

/// The `/` prompt's path candidates: a popup standing on the prompt line, under the word
/// being completed.
fn draw_path_candidates(f: &mut Frame, app: &App, footer: Rect) {
    let Some(p) = &app.filter_input else { return };
    if p.cands.is_empty() || footer.height < 2 {
        return;
    }
    let screen = f.area();
    let rows = p.cands.len().min(CANDIDATES_SHOWN);
    let bottom = footer.y + footer.height - 1; // the prompt line
    let h = (rows as u16 + 2).min(bottom.saturating_sub(screen.y));
    if h < 3 {
        return;
    }
    let widest = p.cands.iter().map(|c| c.width()).max().unwrap_or(0);
    let w = (widest as u16 + 4).min(screen.width);
    let typed = p.text.len() - p.word().len();
    let col = footer.x + " graph of: ".len() as u16 + p.text[..typed].width() as u16;
    let x = col.saturating_sub(2).min(screen.right().saturating_sub(w));
    let area = Rect::new(x, bottom - h, w, h);
    let shown = (h - 2) as usize;
    let top = p.pick.map_or(0, |i| (i + 1).saturating_sub(shown));
    let lines: Vec<Line> = p
        .cands
        .iter()
        .enumerate()
        .skip(top)
        .take(shown)
        .map(|(i, c)| {
            let (dir, name) = match c.trim_end_matches('/').rfind('/') {
                Some(j) => c.split_at(j + 1),
                None => ("", c.as_str()),
            };
            let name_style = if c.ends_with('/') {
                Style::new().fg(Color::Blue)
            } else {
                Style::new()
            };
            let line = Line::from(vec![
                Span::styled(dir, Style::new().fg(C_DIM)),
                Span::styled(name, name_style),
            ]);
            if p.pick == Some(i) {
                line.style(Style::new().bg(SEL_FOCUSED))
            } else {
                line
            }
        })
        .collect();
    let mut block = Block::bordered()
        .border_style(Style::new().fg(C_DIM))
        .padding(Padding::horizontal(1));
    if p.cands.len() > shown {
        let more = if p.cands.len() >= crate::ui::complete::MAX {
            "+"
        } else {
            ""
        };
        let pos = p.pick.map_or(String::new(), |i| format!("{} of ", i + 1));
        block = block.title_bottom(
            Line::styled(format!(" {pos}{}{more} ", p.cands.len()), Style::new().fg(C_DIM)).right_aligned(),
        );
    }
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let [details, hints] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let key = |k: &'static str| Span::styled(k, Style::new().fg(Color::Cyan));
    let text = |t: &'static str| Span::styled(t, Style::new().fg(C_DIM));
    if let Some(n) = &app.notice {
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {n}"), Style::new().fg(C_MODIFIED))),
            details,
        );
    }
    if app.copy_pending {
        f.render_widget(Paragraph::new(copy_hints(app)), hints);
        return;
    }
    if let Some(input) = &app.filter_input {
        let line = Line::from(vec![
            Span::styled(" graph of: ", Style::new().fg(Color::Cyan)),
            Span::raw(input.text.clone()),
            Span::styled("█", Style::new().fg(Color::Cyan)),
            Span::styled(
                "   paths from the repo root, space-separated; Tab completes, ↑↓ pick, Enter applies (empty: all), Esc cancels",
                Style::new().fg(C_DIM),
            ),
        ]);
        f.render_widget(Paragraph::new(line), hints);
        return;
    }
    if app.shell_focus {
        let label = app.shell.as_ref().map_or("shell", |s| s.label.as_str());
        let mut spans = vec![Span::raw(" "), key("Ctrl-]"), text(" back to canopy  ")];
        if label == "shell" {
            spans.extend([key("exit"), text(" close the shell  "), text("keys go to the shell")]);
        } else {
            spans.push(Span::styled(
                format!("quit {label} to close it  keys go to {label}"),
                Style::new().fg(C_DIM),
            ));
        }
        let line = Line::from(spans);
        f.render_widget(Paragraph::new(line), hints);
        return;
    }
    let line = match app.focus {
        Focus::Worktrees => app
            .wt
            .lines
            .get(app.wt.pos.sel)
            .and_then(|l| match app.wt_ref(l.row())? {
                WtRef::Tree(_, wi) => worktree_details(app, wi),
                WtRef::Header(r) => Some(repo_details(app, r)),
            }),
        Focus::Graph => graph_details(app),
    };
    if app.notice.is_some() {
        // Shown above instead of the details.
    } else if let Some(e) = &app.snap.error {
        let msg = format!(" {}", e.lines().next().unwrap_or(""));
        f.render_widget(Paragraph::new(Span::styled(msg, Style::new().fg(C_CONFLICT))), details);
    } else if let Some(mut line) = line {
        line.spans.insert(0, Span::raw(" "));
        f.render_widget(Paragraph::new(line), details);
    }

    // `o` only where it does something: on a worktree that overlaps with another.
    let overlaps = app
        .focused_wi()
        .and_then(|wi| app.snap.worktrees.get(wi))
        .is_some_and(|w| !w.overlaps.is_empty());
    let mut o_hint = if overlaps {
        vec![key("o"), text(" overlaps  ")]
    } else {
        Vec::new()
    };
    // `n` only while an agent waits for the user.
    if app.agents_in_state(AgentState::Blocked) > 0 {
        o_hint.extend([key("n"), text(" next blocked  ")]);
    }
    let left = Line::from(
        vec![
            Span::raw(" "),
            key("↑↓"),
            text(" move  "),
            key("Space"),
            text(" expand  "),
            key("Enter"),
            text(" full diff  "),
            key("b"),
            text(" vs base  "),
        ]
        .into_iter()
        .chain(o_hint)
        .chain([
            key("t"),
            text(" git TUI  "),
            key("Tab"),
            text(" panel  "),
            key("v"),
            text(" layout  "),
            key("y"),
            text(" copy  "),
            key("?"),
            text(" help  "),
            key("q"),
            text(" quit"),
        ])
        .collect::<Vec<_>>(),
    );
    let left_width = left.width();
    f.render_widget(Paragraph::new(left), hints);
    let mut right = hosts_down(app);
    right.extend(herdr_summary(app));
    right.push(Span::styled(refresh_mode(app), Style::new().fg(C_DIM)));
    if left_width + spans_width(&right) < hints.width as usize {
        f.render_widget(Paragraph::new(Line::from(right).right_aligned()), hints);
    }
}

/// The footer while a `y` chord is pending: what each second key would copy here.
fn copy_hints(app: &App) -> Line<'static> {
    let ctx = app.copy_ctx();
    let key = |k: String| Span::styled(k, Style::new().fg(Color::Cyan));
    let text = |t: String| Span::styled(t, Style::new().fg(C_DIM));
    let mut spans = vec![Span::styled(" copy ", Style::new().add_modifier(Modifier::BOLD))];
    if let Some(d) = ctx.default {
        spans.extend([key("y".into()), text(format!(" {}  ", d.label()))]);
    }
    for (c, field) in copy::FIELDS {
        if ctx.has(field) {
            spans.extend([key(c.to_string()), text(format!(" {}  ", field.label()))]);
        }
    }
    spans.extend([key("Esc".into()), text(" cancel".into())]);
    Line::from(spans)
}

const HELP: &[(&str, &str)] = &[
    ("↑ ↓  j k", "move (through expanded lines too)"),
    ("PgUp PgDn  ^u ^d", "page / half page"),
    ("g G  Home End", "first / last"),
    ("Space  click", "expand / collapse row or file"),
    ("→ l  ← h", "expand / collapse"),
    ("Esc", "fold back to the row (again: fold all)"),
    ("Enter  dbl-click", "full diff view"),
    ("Tab", "switch panel"),
    ("v", "stacked / side-by-side layout"),
    ("z  Z", "wrap / cut the diff line under the cursor / all"),
    ("drag", "select text and copy it (no lanes, unwrapped)"),
    ("a  dbl-click agent", "jump to the worktree's agent in herdr"),
    ("n", "next worktree whose agent is blocked (else done)"),
    ("f", "only active worktrees (changes, busy or done agents)"),
    (
        "Space → ←  on a repo",
        "fold / unfold its worktrees (quiet repos start folded)",
    ),
    ("s  dbl-click path", "shell in the worktree (pane below, or inset)"),
    ("t", "git TUI in the worktree (lazygit, gitui, tig)"),
    ("b", "diff vs base: all changes since the fork"),
    ("o  dbl-click ⚠", "overlaps: both sides' changes to shared files"),
    ("/", "graph of some paths only (empty: everything)"),
    ("F", "graph of the file under the cursor (elsewhere: all)"),
    (
        "Backspace",
        "clean up: choose checkout, workspace, branch, remote branch",
    ),
    (
        "Backspace ×2",
        "delete what can go without the popup (checks still run)",
    ),
    ("Ctrl-]", "leave the inset shell (exit closes it)"),
    ("y y", "copy the sha / path / file under the cursor"),
    ("y h  y s", "copy sha / short sha"),
    ("y b  y m  y M", "copy branch / subject / message"),
    ("y p  y f  y d", "copy worktree path / file path / diff"),
    ("r", "refresh now"),
    ("?", "toggle this help"),
    ("q  Ctrl-C", "quit"),
    ("", ""),
    ("in diff view:", ""),
    ("↑ ↓  j k", "pick file / move in the diff"),
    ("Tab  Enter  Esc", "file list ⇄ diff"),
    ("n p  ] [", "next / previous file"),
    ("PgUp PgDn  Space", "scroll diff"),
    ("z  Z", "wrap / cut the cursor line / all lines"),
    ("← →  h l", "scroll cut lines sideways"),
    ("drag", "select text and copy it"),
    ("F", "graph of this file"),
    ("r", "reload"),
    ("q", "back"),
];

/// The cleanup popup: every item that could be deleted, chosen or not, and why some can't be.
fn draw_confirm(f: &mut Frame, c: &crate::ui::Confirm) {
    use crate::cleanup::What;
    let plan = &c.plan;
    let area = f.area();
    let w = area.width.min(96);
    let inner = w.saturating_sub(4) as usize;
    let dim = Style::new().fg(C_DIM);
    let warn = Style::new().fg(C_MODIFIED);
    let key = Style::new().fg(Color::Cyan);
    let mut lines = vec![
        Line::from(vec![
            Span::raw(" Clean up "),
            Span::styled(plan.name.clone(), Style::new().add_modifier(Modifier::BOLD)),
        ]),
        Line::raw(""),
    ];
    let mut cursor_line = 0;
    for (i, item) in plan.items.iter().enumerate() {
        let on = c.chosen.get(i).copied().unwrap_or(false);
        let blocked = plan.blocked(i);
        let mark = match (on, blocked.is_some()) {
            (true, _) => "[x]",
            (false, false) => "[ ]",
            (false, true) => " - ",
        };
        let what = match &item.what {
            What::Workspace(ws) => {
                let panes = if ws.panes == 1 {
                    "1 pane".to_string()
                } else {
                    format!("{} panes", ws.panes)
                };
                format!("herdr workspace {} ({panes})", ws.label)
            }
            What::Checkout { path, .. } => format!("checkout {}", tilde(path)),
            What::Branch(b) => format!("branch {b}"),
            What::Remote(u) => format!("remote branch {}", u.short()),
        };
        let at = item
            .sha
            .as_deref()
            .map(|s| format!(" at {}", &s[..s.len().min(7)]))
            .unwrap_or_default();
        let selected = i == c.cursor;
        let row_style = if selected {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        let text_style = if blocked.is_some() { dim } else { Style::new() };
        if selected {
            cursor_line = lines.len();
        }
        let label = truncate_left(&what, inner.saturating_sub(6 + at.len()));
        lines.push(Line::from(vec![
            Span::styled(format!(" {mark} "), row_style),
            Span::styled(label, text_style),
            Span::styled(at, dim),
        ]));
        let detail = |text: String, style: Style| Line::styled(truncate(&format!("       {text}"), inner), style);
        match blocked {
            Some(b) => lines.push(detail(b, dim)),
            None => {
                if let Some(w) = &item.warning {
                    lines.push(detail(w.clone(), warn));
                }
                let kept: Vec<&str> = item
                    .keepers
                    .iter()
                    .filter(|k| !matches!(&item.what, What::Checkout { .. }) || !k.starts_with("refs/heads/"))
                    .map(|k| crate::git::refs::short(k))
                    .take(3)
                    .collect();
                match &item.what {
                    What::Branch(_) | What::Remote(_) if !kept.is_empty() => {
                        lines.push(detail(format!("its commits are in {}", kept.join(", ")), dim));
                    }
                    _ => {}
                }
            }
        }
        if let What::Checkout {
            ignored,
            ignored_total,
            stray_agents,
            ..
        } = &item.what
        {
            if *ignored_total > 0 {
                let more = ignored_total.saturating_sub(ignored.len());
                let mut list = ignored.join(", ");
                if more > 0 {
                    list.push_str(&format!(" +{more}"));
                }
                lines.push(detail(format!("with ignored files: {list}"), warn));
            }
            for a in stray_agents {
                lines.push(detail(format!("! agent {a} stays open in a deleted directory"), warn));
            }
        }
    }
    lines.push(Line::raw(""));
    if let Some(why) = &c.refused {
        lines.push(Line::styled(truncate(&format!(" {why}"), inner), warn));
    }
    lines.push(Line::from(vec![
        Span::styled(" Space", key),
        Span::raw(" choose  "),
        Span::styled("a", key),
        Span::raw(" all  "),
        Span::styled("Enter", key),
        Span::styled("/", dim),
        Span::styled("⌫", key),
        Span::raw(" delete chosen  "),
        Span::styled("Esc", key),
        Span::raw(" cancel"),
    ]));
    let h = (lines.len() as u16 + 4).min(area.height);
    // Keep the cursor's line in view when the popup is taller than the screen.
    let room = h.saturating_sub(4) as usize;
    let scroll = cursor_line.saturating_sub(room.saturating_sub(2)) as u16;
    let rect = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(C_MODIFIED))
        .title(" clean up ")
        .padding(Padding::new(1, 1, 1, 1));
    f.render_widget(Paragraph::new(lines).block(block).scroll((scroll, 0)), rect);
}

/// Width of the key column in the help popup: the longest key and two spaces.
fn help_key_width() -> usize {
    HELP.iter().map(|(k, _)| k.width()).max().unwrap_or(0) + 2
}

/// How the help popup is laid out in a screen of `width` × `height`: `HELP` flowed into columns
/// (each a range of `HELP`, a blank line never starting one), as few as fit the height, as many as
/// fit the width; the popup scrolls when even those don't fit.
#[derive(Debug, PartialEq)]
struct HelpLayout {
    cols: Vec<std::ops::Range<usize>>,
    /// Lines in the tallest column.
    rows: usize,
    /// Popup size, frame included.
    width: u16,
    height: u16,
    /// A blank line above and below the entries.
    padded: bool,
}

fn help_layout(width: u16, height: u16) -> HelpLayout {
    let flow = |k: usize| {
        let per = HELP.len().div_ceil(k);
        let mut cols = Vec::new();
        let mut i = 0;
        while i < HELP.len() {
            while i < HELP.len() && HELP[i].0.is_empty() {
                i += 1;
            }
            let end = (i + per).min(HELP.len());
            if i < end {
                cols.push(i..end);
            }
            i = end;
        }
        let rows = cols.iter().map(|c| c.len()).max().unwrap_or(0);
        // " key  description" per column, a space between columns, the frame.
        let w: usize = cols
            .iter()
            .map(|c| 1 + help_key_width() + HELP[c.clone()].iter().map(|(_, d)| d.width()).max().unwrap_or(0) + 1)
            .sum::<usize>()
            + 2;
        (cols, rows, w)
    };
    let mut best = None;
    for k in 1..=4 {
        let (cols, rows, w) = flow(k);
        if w > width as usize && k > 1 {
            break;
        }
        let fits = rows + 2 <= height as usize;
        best = Some((cols, rows, w));
        if fits {
            break;
        }
    }
    let (cols, rows, w) = best.expect("at least one column");
    let padded = rows + 4 <= height as usize;
    HelpLayout {
        width: (w as u16).min(width),
        height: ((rows + 2 + if padded { 2 } else { 0 }) as u16).min(height),
        cols,
        rows,
        padded,
    }
}

fn draw_help(f: &mut Frame, app: &mut App) {
    let area = f.area();
    let l = help_layout(area.width, area.height);
    let rect = Rect {
        x: area.x + (area.width - l.width) / 2,
        y: area.y + (area.height - l.height) / 2,
        width: l.width,
        height: l.height,
    };
    let visible = (l.height as usize).saturating_sub(if l.padded { 4 } else { 2 });
    app.help_scroll = app.help_scroll.min(l.rows.saturating_sub(visible));
    let kw = help_key_width();
    let widths: Vec<usize> = l
        .cols
        .iter()
        .map(|c| HELP[c.clone()].iter().map(|(_, d)| d.width()).max().unwrap_or(0))
        .collect();
    let lines: Vec<Line> = (0..l.rows)
        .skip(app.help_scroll)
        .take(visible)
        .map(|r| {
            let mut spans = Vec::new();
            for (c, w) in l.cols.iter().zip(&widths) {
                let (k, d) = HELP
                    .get(c.start + r)
                    .filter(|_| c.start + r < c.end)
                    .copied()
                    .unwrap_or(("", ""));
                spans.push(Span::styled(format!(" {k:<kw$}"), Style::new().fg(Color::Cyan)));
                spans.push(Span::raw(format!("{d:<w$} ")));
            }
            Line::from(spans)
        })
        .collect();
    let below = l.rows - app.help_scroll - lines.len();
    let more = match (app.help_scroll > 0, below > 0) {
        (_, true) => format!(" ↓ {below} more "),
        (true, false) => " ↑ ".to_string(),
        _ => String::new(),
    };
    f.render_widget(Clear, rect);
    // A popup over other content keeps a full frame. The build goes on it, so it's never cut off.
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border_style(true))
        .title(" keys ")
        .title_bottom(
            Line::styled(format!(" canopy {} ", env!("CANOPY_BUILD")), Style::new().fg(C_DIM)).right_aligned(),
        )
        .padding(Padding::vertical(l.padded as u16));
    if !more.is_empty() {
        block = block.title_bottom(Line::styled(more, Style::new().fg(Color::Cyan)).left_aligned());
    }
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_fits_or_scrolls() {
        let all =
            |l: &HelpLayout| (0..HELP.len()).all(|i| HELP[i].0.is_empty() || l.cols.iter().any(|c| c.contains(&i)));
        // Tall enough: one padded column.
        let l = help_layout(200, 60);
        assert_eq!((l.cols.len(), l.padded, l.rows), (1, true, HELP.len()));
        // Short but wide: columns, everything shown.
        let l = help_layout(200, 24);
        assert!(l.cols.len() > 1 && l.rows + 2 <= 24, "{l:?}");
        assert!(all(&l));
        assert!(l.cols.iter().all(|c| !HELP[c.start].0.is_empty()));
        // Short and narrow: one column that scrolls.
        let l = help_layout(80, 24);
        assert_eq!((l.cols.len(), l.height, l.padded), (1, 24, false));
    }

    #[test]
    fn dates_and_ages() {
        assert_eq!(utc_date(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_date(1700003600), "2023-11-14 23:13 UTC");
        assert_eq!(utc_date(951782400), "2000-02-29 00:00 UTC");
        // Whatever the machine's timezone: date, time, then a zone name or offset.
        let local = local_date(1700003600);
        assert_eq!(local.as_bytes()[10], b' ', "{local}");
        assert!(local.starts_with("2023-11-1") && local.len() > 17, "{local}");
        assert_eq!(age(100, 100), "0s");
        assert_eq!(age(0, 7200), "2h");
        assert_eq!(age(0, 86400 * 3), "3d");
        assert_eq!(age(0, 86400 * 400), "1y");
    }

    #[test]
    fn common_parents() {
        use std::path::Path;
        let ps = [
            Path::new("/x/fx/repo"),
            Path::new("/x/fx/wt/a"),
            Path::new("/x/fx/wt/b"),
        ];
        assert_eq!(common_parent(ps.into_iter()).unwrap(), Path::new("/x/fx"));
        let nested = [Path::new("/r"), Path::new("/r/.claude/worktrees/a")];
        assert_eq!(common_parent(nested.into_iter()).unwrap(), Path::new("/"));
        assert_eq!(common_parent([Path::new("/only")].into_iter()), None);
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}

#[cfg(test)]
mod diff_render_tests {
    use super::*;

    #[test]
    fn stat_lines() {
        let l = stat_line(" src/a.rs | 12 +++--").unwrap();
        assert_eq!(l.spans[1].content, "+++");
        assert_eq!(l.spans[2].content, "--");
        assert!(stat_line("+added | line").is_none());
        assert!(stat_line(" a | Bin 0 -> 12 bytes").is_none());
    }

    #[test]
    fn column_skipping() {
        assert_eq!(skip_cols("abcdef", 2), "cdef");
        assert_eq!(skip_cols("ab", 5), "");
        assert_eq!(skip_cols("日本語", 2), "本語");
    }
}
