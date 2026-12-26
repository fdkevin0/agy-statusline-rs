//! Unified interactive `ratatui` + `crossterm` TUI for `agy-statusline stats` and `conversations`.
//!
//! Single terminal session & navigation stack (`Dashboard` <-> `Conversations` <-> `Detail`)
//! with shared styling, scrollable table/scrollbar/hit-test primitives, and token breakdown bar.

mod dashboard;
mod detail;
mod picker;

use std::cmp::Ordering;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyEventKind, MouseEventKind};
use notify::{RecursiveMode, Watcher};
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Cell, Paragraph, Row, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Table, TableState,
};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::metric::{format_pct, ConversationSort, SortDir, StatsMetric, TuiPrefs, TurnSort};
use super::pricing::{PricingCatalog, SyncMode};
use super::scan::{
    collect_conversation_stats_report, conversation_watch_fingerprint,
    conversations_list_fingerprint, list_conversations, ConversationWatchFingerprint,
};
use super::{
    ConversationListItem, ConversationStatsReport, ConversationsViewOptions, PeriodSummary,
};
use crate::sys::clipboard::{copy_to_clipboard, ClipboardOutcome};
use crate::sys::fmt::format_tokens_string as fmt_tok;
use crate::sys::terminal::enter_tui;
use crate::sys::time::TimeZoneSpec;

use dashboard::DashboardScreen;
use detail::DetailScreen;
use picker::PickerScreen;

/// Steps an index by `delta` clamped within `0..len` (returning `0` when `len == 0`).
pub(crate) fn step_idx(cur: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else if delta >= 0 {
        cur.saturating_add(delta as usize).min(len - 1)
    } else {
        cur.saturating_sub(delta.unsigned_abs())
    }
}

/// Builds a bordered `Block` with rounded (or plain ASCII) borders and an optional styled title.
pub(crate) fn styled_block(
    title: Option<(String, Style)>,
    border_style: Style,
    ascii: bool,
) -> Block<'static> {
    let border_type = if ascii {
        BorderType::Plain
    } else {
        BorderType::Rounded
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border_type)
        .border_style(border_style);
    match title {
        Some((t, style)) => block.title(Span::styled(t, style)),
        None => block,
    }
}

/// Clickable screen rectangle bound to a typed UI action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClickRegion<A> {
    pub(crate) rect: Rect,
    pub(crate) action: A,
}

/// Clickable screen rectangles derived directly from render geometry.
#[derive(Debug, Clone)]
pub(crate) struct ClickRegions<A>(Vec<ClickRegion<A>>);

impl<A> Default for ClickRegions<A> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<A> ClickRegions<A> {
    pub(crate) fn push(&mut self, rect: Rect, action: A) {
        if rect.width > 0 && rect.height > 0 {
            self.0.push(ClickRegion { rect, action });
        }
    }

    #[cfg(test)]
    pub(crate) fn find(&self, pred: impl Fn(&A) -> bool) -> Option<Rect> {
        self.0.iter().find(|r| pred(&r.action)).map(|r| r.rect)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, ClickRegion<A>> {
        self.0.iter()
    }
}

impl<A: Copy> ClickRegions<A> {
    pub(crate) fn hit(&self, pos: Position) -> Option<A> {
        self.0
            .iter()
            .find(|r| r.rect.contains(pos))
            .map(|r| r.action)
    }
}

/// Single-line horizontal span builder that records exact clickable `Rect`s as spans are laid out.
pub(crate) struct SpanBar<A> {
    area: Rect,
    used: u16,
    sep: String,
    dim: Style,
    spans: Vec<Span<'static>>,
    hits: ClickRegions<A>,
}

impl<A> SpanBar<A> {
    pub(crate) fn new(area: Rect) -> Self {
        Self::with_sep(area, String::new(), Style::default())
    }

    fn with_sep(area: Rect, sep: String, dim: Style) -> Self {
        Self {
            area,
            used: 0,
            sep,
            dim,
            spans: Vec::new(),
            hits: ClickRegions::default(),
        }
    }

    fn text_width(s: &str) -> u16 {
        u16::try_from(s.width()).unwrap_or(u16::MAX)
    }

    fn push_opt(&mut self, text: impl Into<String>, style: Style, action: Option<A>) -> bool {
        let text = text.into();
        let w = Self::text_width(&text);
        if self.area.height == 0 || self.used.saturating_add(w) > self.area.width {
            return false;
        }
        if let Some(act) = action {
            self.hits.push(
                Rect::new(self.area.x.saturating_add(self.used), self.area.y, w, 1),
                act,
            );
        }
        self.spans.push(Span::styled(text, style));
        self.used += w;
        true
    }

    fn push(&mut self, text: impl Into<String>, style: Style) -> bool {
        self.push_opt(text, style, None)
    }

    fn push_click(&mut self, text: impl Into<String>, style: Style, action: A) -> bool {
        self.push_opt(text, style, Some(action))
    }

    /// Always emits `text` and records a hit rectangle clipped to `self.area` when `action` is `Some`.
    pub(crate) fn push_clipped(
        &mut self,
        text: impl Into<String>,
        style: Style,
        action: Option<A>,
    ) {
        let text = text.into();
        let w = Self::text_width(&text);
        if let Some(act) = action.filter(|_| self.area.height > 0 && self.used < self.area.width) {
            let cw = w.min(self.area.width - self.used);
            self.hits.push(
                Rect::new(self.area.x.saturating_add(self.used), self.area.y, cw, 1),
                act,
            );
        }
        self.spans.push(Span::styled(text, style));
        self.used = self.used.saturating_add(w);
    }

    /// Appends `self.sep` (if non-empty) followed by a clickable control only when both fit.
    fn sep_click(&mut self, text: impl Into<String>, style: Style, action: A) -> bool {
        let text = text.into();
        let need_sep = !self.spans.is_empty();
        let sep_w = if need_sep {
            Self::text_width(&self.sep)
        } else {
            0
        };
        let w = Self::text_width(&text);
        if self.area.height == 0
            || self.used.saturating_add(sep_w).saturating_add(w) > self.area.width
        {
            return false;
        }
        if need_sep {
            self.spans.push(Span::styled(self.sep.clone(), self.dim));
            self.used += sep_w;
        }
        self.push_click(text, style, action)
    }

    /// Appends a leading `" "` (for the first item) or `self.sep` followed by `group` spans when
    /// it fits (the first item is always emitted), optionally recording a click region over `group`.
    fn sep_spans(&mut self, group: Vec<Span<'static>>, action: Option<A>) -> bool {
        let is_first = self.spans.is_empty();
        let prefix = if is_first { " " } else { self.sep.as_str() };
        let prefix_w = Self::text_width(prefix);
        let group_w: u16 = group
            .iter()
            .map(|s| Self::text_width(&s.content))
            .fold(0u16, u16::saturating_add);
        let total_w = prefix_w.saturating_add(group_w);
        if !is_first && self.used.saturating_add(total_w) > self.area.width {
            return false;
        }
        if let Some(act) = action.filter(|_| self.area.height > 0 && group_w > 0) {
            let x = self
                .area
                .x
                .saturating_add(self.used.saturating_add(prefix_w));
            self.hits.push(Rect::new(x, self.area.y, group_w, 1), act);
        }
        let pstyle = if is_first { Style::default() } else { self.dim };
        self.spans.push(Span::styled(prefix.to_string(), pstyle));
        self.spans.extend(group);
        self.used = self.used.saturating_add(total_w);
        true
    }

    fn kv(&mut self, label: &str, value: impl Into<String>, value_style: Style) -> bool {
        self.kv_click(label, value, value_style, None)
    }

    fn kv_click(
        &mut self,
        label: &str,
        value: impl Into<String>,
        value_style: Style,
        action: Option<A>,
    ) -> bool {
        let mut group = Vec::with_capacity(2);
        if !label.is_empty() {
            group.push(Span::styled(label.to_string(), self.dim));
        }
        group.push(Span::styled(value.into(), value_style));
        self.sep_spans(group, action)
    }

    fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(crate) fn finish(self) -> (Line<'static>, ClickRegions<A>) {
        (Line::from(self.spans), self.hits)
    }
}

/// Steps `current` forward or backward cyclically through `items`, falling back if absent.
pub(super) fn step_cycle<T: Copy + PartialEq>(
    items: &[T],
    current: T,
    dir: isize,
    fallback: T,
) -> T {
    if items.is_empty() {
        return fallback;
    }
    items
        .iter()
        .position(|&x| x == current)
        .map_or(fallback, |idx| {
            items[(idx as isize + dir).rem_euclid(items.len() as isize) as usize]
        })
}

/// Compares optional values with `None` always placed last regardless of direction.
pub(super) fn cmp_opt_by<T>(
    a: Option<T>,
    b: Option<T>,
    dir: SortDir,
    cmp: impl FnOnce(&T, &T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(cmp(&va, &vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub(super) fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, dir: SortDir) -> Ordering {
    cmp_opt_by(a, b, dir, f64::total_cmp)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScreenAction {
    Continue,
    Refresh,
    OpenConversations,
    OpenConversation(String),
    CopyId { id: String, is_subagent: bool },
    Back,
    Quit,
}

pub(super) struct Palette {
    pub(super) no_color: bool,
    pub(super) ascii: bool,
}

impl Palette {
    pub(super) const fn sym(&self, ascii: &'static str, unicode: &'static str) -> &'static str {
        if self.ascii {
            ascii
        } else {
            unicode
        }
    }

    pub(super) const fn sep(&self) -> &'static str {
        self.sym("|", "·")
    }

    pub(super) const fn ellipsis(&self) -> &'static str {
        self.sym("...", "…")
    }

    pub(super) fn fg(&self, fg: Color) -> Style {
        if self.no_color {
            Style::default()
        } else {
            Style::default().fg(fg)
        }
    }

    pub(super) fn bold(&self, fg: Color) -> Style {
        self.fg(fg).add_modifier(Modifier::BOLD)
    }

    pub(super) fn dim(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default().fg(Color::DarkGray)
        }
    }

    pub(super) fn badge(&self, bg: Color, fg: Color, no_color: Modifier) -> Style {
        if self.no_color {
            Style::default().add_modifier(no_color)
        } else {
            Style::default().bg(bg).fg(fg).add_modifier(Modifier::BOLD)
        }
    }

    /// Threshold style for cache hit percentages (`>=80%` green, `50–79%` yellow, `<50%` red).
    pub(super) fn cache_hit_style(&self, pct: Option<f64>) -> Style {
        let Some(p) = pct.filter(|p| p.is_finite()) else {
            return self.dim();
        };
        if self.no_color {
            return Style::default();
        }
        let color = if p >= 80.0 {
            Color::Green
        } else if p >= 50.0 {
            Color::Yellow
        } else {
            Color::Red
        };
        Style::default().fg(color)
    }

    pub(super) fn pill(&self, active: bool) -> Style {
        if active {
            self.badge(
                Color::Cyan,
                Color::Black,
                Modifier::REVERSED | Modifier::BOLD,
            )
        } else {
            self.fg(Color::Gray)
        }
    }

    pub(super) fn selected_row(&self, pane_active: bool) -> Style {
        if self.no_color {
            let m = if pane_active {
                Modifier::REVERSED
            } else {
                Modifier::UNDERLINED
            };
            return Style::default().add_modifier(m | Modifier::BOLD);
        }
        let base = Style::default()
            .bg(Color::Indexed(if pane_active { 238 } else { 236 }))
            .fg(Color::White);
        if pane_active {
            base.add_modifier(Modifier::BOLD)
        } else {
            base
        }
    }

    pub(super) fn heatmap(&self, level: usize, selected: bool) -> Style {
        if selected {
            return self.pill(true);
        }
        if self.no_color {
            return match level {
                0 => Style::default().add_modifier(Modifier::DIM),
                4 => Style::default().add_modifier(Modifier::BOLD),
                _ => Style::default(),
            };
        }
        match level {
            0 => Style::default().fg(Color::DarkGray),
            1 => Style::default().fg(Color::Indexed(29)),
            2 => Style::default().fg(Color::Indexed(36)),
            3 => Style::default().fg(Color::Indexed(42)),
            _ => Style::default()
                .fg(Color::Indexed(78))
                .add_modifier(Modifier::BOLD),
        }
    }

    pub(super) fn active_header(&self) -> Style {
        if self.no_color {
            Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            self.bold(Color::Cyan)
        }
    }

    pub(super) fn filter_badge(&self) -> Style {
        self.badge(Color::Yellow, Color::Black, Modifier::REVERSED)
    }

    pub(super) fn span_bar<A>(&self, area: Rect) -> SpanBar<A> {
        SpanBar::with_sep(area, format!(" {} ", self.sep()), self.dim())
    }

    pub(super) fn pane_block(&self, title: impl Into<String>, active: bool) -> Block<'static> {
        let border = if self.no_color {
            Style::default().add_modifier(if active {
                Modifier::BOLD
            } else {
                Modifier::DIM
            })
        } else {
            Style::default().fg(if active { Color::Cyan } else { Color::DarkGray })
        };
        let title_style = if self.no_color {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            self.bold(if active { Color::Cyan } else { Color::Gray })
        };
        styled_block(Some((title.into(), title_style)), border, self.ascii)
    }
}

pub(super) fn right_cell(text: impl Into<String>, style: Style) -> Cell<'static> {
    Cell::from(Text::from(text.into()).alignment(Alignment::Right)).style(style)
}

/// Builds a sortable table column header cell with active-column arrow and alignment.
pub(super) fn sort_header_cell(
    label: &str,
    active: bool,
    dir: SortDir,
    right_align: bool,
    pal: &Palette,
) -> Cell<'static> {
    let text = if active {
        format!("{label} {}", dir.arrow(pal.ascii))
    } else {
        label.to_string()
    };
    let style = if active {
        pal.active_header()
    } else {
        pal.dim()
    };
    if right_align {
        right_cell(text, style)
    } else {
        Cell::from(text).style(style)
    }
}

/// Renders either an active yellow status message or a clickable declarative single-line footer bar.
pub(super) fn render_footer_items<A: Copy>(
    frame: &mut Frame<'_>,
    area: Rect,
    status_msg: Option<&str>,
    pal: &Palette,
    prefix: Option<&str>,
    items: &[(bool, &str, A)],
) -> ClickRegions<A> {
    if let Some(msg) = status_msg {
        frame.render_widget(
            Paragraph::new(Line::styled(format!(" {msg}"), pal.bold(Color::Yellow))),
            area,
        );
        return ClickRegions::default();
    }
    let inset = Rect::new(
        area.x.saturating_add(1),
        area.y,
        area.width.saturating_sub(1),
        area.height,
    );
    let mut bar = pal.span_bar(inset);
    if let Some(p) = prefix {
        let _ = bar.push(p, pal.dim());
    }
    for &(show, label, act) in items {
        if show {
            let _ = bar.sep_click(label, pal.dim(), act);
        }
    }
    let (line, hits) = bar.finish();
    frame.render_widget(Paragraph::new(line), inset);
    hits
}

/// Exact horizontal click zone for a single table header column.
#[derive(Debug, Clone, Copy)]
pub(super) struct ColumnHit<C> {
    pub(super) col: C,
    pub(super) x0: u16,
    pub(super) x1: u16,
}

/// Row and column bounds for clicking table headers to change sort order.
#[derive(Debug, Clone)]
pub(super) struct HeaderHits<C> {
    pub(super) y: u16,
    pub(super) cols: Vec<ColumnHit<C>>,
}

impl<C> Default for HeaderHits<C> {
    fn default() -> Self {
        Self {
            y: u16::MAX,
            cols: Vec::new(),
        }
    }
}

impl<C: Copy> HeaderHits<C> {
    pub(super) fn col_at(&self, pos: Position) -> Option<C> {
        (pos.y == self.y).then(|| {
            self.cols
                .iter()
                .find(|c| pos.x >= c.x0 && pos.x < c.x1)
                .map(|c| c.col)
        })?
    }
}

/// Computes horizontal column header click zones matching `ratatui::widgets::Table` layout.
pub(super) fn compute_header_hits<C: Copy>(
    table_area: Rect,
    cols: &[C],
    widths: &[Constraint],
    bordered: bool,
) -> HeaderHits<C> {
    let border = u16::from(bordered);
    if cols.is_empty() || cols.len() != widths.len() || table_area.height <= border * 2 {
        return HeaderHits::default();
    }
    let inner_x = table_area.x.saturating_add(border);
    let inner_w = table_area.width.saturating_sub(border * 2);
    let sym_w = 2u16.min(inner_w);
    let header_y = table_area.y.saturating_add(border);
    let cols_area = Rect::new(
        inner_x.saturating_add(sym_w),
        header_y,
        inner_w.saturating_sub(sym_w),
        1,
    );
    let rects = Layout::horizontal(widths)
        .spacing(1)
        .flex(Flex::Start)
        .split(cols_area);
    HeaderHits {
        y: header_y,
        cols: cols
            .iter()
            .zip(rects.iter())
            .map(|(&col, r)| ColumnHit {
                col,
                x0: r.x,
                x1: r.right(),
            })
            .collect(),
    }
}

/// Shared hit-testing rectangle for any scrollable `ratatui::widgets::Table`.
#[derive(Default, Clone, Copy)]
pub(super) struct TableHit {
    pub(super) pane: Rect,
    pub(super) data_y0: u16,
    pub(super) data_rows: usize,
}

impl TableHit {
    pub(super) fn contains(&self, pos: Position) -> bool {
        self.pane.contains(pos)
    }

    pub(super) fn row_at(&self, pos: Position, offset: usize, len: usize) -> Option<usize> {
        if !self.pane.contains(pos) || pos.y < self.data_y0 {
            return None;
        }
        let rel = usize::from(pos.y - self.data_y0);
        (rel < self.data_rows && offset + rel < len).then_some(offset + rel)
    }
}

/// Renders an empty-state placeholder pane and returns a [`TableHit`] covering `area`.
pub(super) fn render_empty_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    title: Option<(String, bool)>,
    msg: &str,
    pal: &Palette,
) -> TableHit {
    let mut para = Paragraph::new(Line::styled(msg, pal.dim()));
    if let Some((t, active)) = title {
        para = para.block(pal.pane_block(t, active));
    }
    frame.render_widget(para, area);
    TableHit {
        pane: area,
        ..Default::default()
    }
}

/// Builder for rendering a styled scrollable table with automatic scrollbar and hit geometry.
pub(super) struct PaneTable {
    title: Option<String>,
    header: Option<Row<'static>>,
    footer: Option<Row<'static>>,
    rows: Vec<Row<'static>>,
    widths: Vec<Constraint>,
    active: bool,
    highlight: bool,
    selected: usize,
    virtualized: Option<(usize, usize, Rect)>,
}

impl PaneTable {
    pub(super) fn new(
        rows: Vec<Row<'static>>,
        widths: Vec<Constraint>,
        selected: usize,
        active: bool,
    ) -> Self {
        Self {
            title: None,
            header: None,
            footer: None,
            rows,
            widths,
            active,
            highlight: true,
            selected,
            virtualized: None,
        }
    }

    pub(super) fn titled(mut self, title: String) -> Self {
        self.title = Some(title);
        self
    }

    pub(super) fn header(mut self, row: Row<'static>) -> Self {
        self.header = Some(row);
        self
    }

    pub(super) fn footer(mut self, row: Option<Row<'static>>) -> Self {
        self.footer = row;
        self
    }

    pub(super) fn highlight(mut self, highlight: bool) -> Self {
        self.highlight = highlight;
        self
    }

    pub(super) fn virtualized(mut self, offset: usize, total: usize, sb_area: Rect) -> Self {
        self.virtualized = Some((offset, total, sb_area));
        self
    }

    pub(super) fn render(
        self,
        frame: &mut Frame<'_>,
        area: Rect,
        table_state: &mut TableState,
        pal: &Palette,
    ) -> TableHit {
        let (bordered, has_header, has_footer) = (
            self.title.is_some(),
            self.header.is_some(),
            self.footer.is_some(),
        );
        let (item_count, scrollbar_area, slice_offset) = match self.virtualized {
            Some((off, total, sb)) => (total, sb, Some(off)),
            None => (self.rows.len(), area, None),
        };
        let mut table = Table::new(self.rows, self.widths)
            .column_spacing(1)
            .row_highlight_style(pal.selected_row(self.active))
            .highlight_symbol(pal.sym("> ", "▸ "));
        if let Some(t) = self.title {
            table = table.block(pal.pane_block(t, self.active));
        }
        if let Some(h) = self.header {
            table = table.header(h);
        }
        if let Some(f) = self.footer {
            table = table.footer(f);
        }

        let border = u16::from(bordered);
        let chrome_v =
            usize::from(bordered) * 2 + usize::from(has_header) + usize::from(has_footer);
        let visible_rows = usize::from(area.height).saturating_sub(chrome_v);
        let top_pad = border + u16::from(has_header);

        if let Some(offset) = slice_offset {
            let local_sel = self
                .highlight
                .then(|| self.selected.checked_sub(offset))
                .flatten()
                .filter(|&rel| rel < visible_rows.max(1));
            *table_state.offset_mut() = 0;
            table_state.select(local_sel);
        } else {
            *table_state.offset_mut() = table_state.offset().min(self.selected);
            table_state.select(self.highlight.then_some(self.selected));
        }
        frame.render_stateful_widget(table, area, table_state);

        if item_count > visible_rows && scrollbar_area.height > top_pad {
            let mut sb = ScrollbarState::new(item_count).position(self.selected);
            let sb_rect = Rect::new(
                scrollbar_area.x,
                scrollbar_area.y.saturating_add(top_pad),
                scrollbar_area.width,
                scrollbar_area.height.saturating_sub(top_pad + border),
            );
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None),
                sb_rect,
                &mut sb,
            );
        }

        TableHit {
            pane: area,
            data_y0: area.y.saturating_add(top_pad),
            data_rows: visible_rows,
        }
    }
}

/// Row data for a right-pane Models/Subagents breakdown table.
pub(super) struct BreakdownEntry {
    pub(super) label: String,
    pub(super) base_style: Style,
    pub(super) turns: Option<u64>,
    pub(super) value: String,
    pub(super) value_dim: bool,
    pub(super) cache_hit_pct: Option<f64>,
    pub(super) filtered: bool,
}

/// Renders a right-pane Models/Subagents breakdown table with optional turns and cache-hit columns.
pub(super) fn render_breakdown_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    (title, empty_msg): (String, &str),
    (entries, val_width, active, selected): (Vec<BreakdownEntry>, u16, bool, usize),
    table_state: &mut TableState,
    pal: &Palette,
) -> TableHit {
    if entries.is_empty() {
        return render_empty_pane(frame, area, Some((title, active)), empty_msg, pal);
    }
    let show_hit = usize::from(area.width.saturating_sub(2)) >= 34;
    let has_turns = entries[0].turns.is_some();
    let filter_glyph = pal.sym("* ", "● ");

    let rows = entries
        .into_iter()
        .map(|e| {
            let name = if e.filtered {
                format!("{filter_glyph}{}", e.label)
            } else {
                e.label
            };
            let val_style = if e.value_dim {
                pal.dim()
            } else {
                pal.bold(if e.filtered {
                    Color::Yellow
                } else {
                    Color::Cyan
                })
            };
            let mut cells = vec![Cell::from(name).style(if e.filtered {
                pal.bold(Color::Yellow)
            } else {
                e.base_style
            })];
            if let Some(t) = e.turns {
                cells.push(right_cell(format!("{t}t"), pal.dim()));
            }
            cells.push(right_cell(e.value, val_style));
            if show_hit {
                cells.push(right_cell(
                    format_pct(e.cache_hit_pct),
                    pal.cache_hit_style(e.cache_hit_pct),
                ));
            }
            Row::new(cells)
        })
        .collect();

    let mut widths = vec![Constraint::Min(10)];
    if has_turns {
        widths.push(Constraint::Length(4));
    }
    widths.push(Constraint::Length(val_width));
    if show_hit {
        widths.push(Constraint::Length(6));
    }

    PaneTable::new(rows, widths, selected, active)
        .titled(title)
        .highlight(active)
        .render(frame, area, table_state, pal)
}

/// Responsive split for primary table (left) + stacked detail/breakdown (right) screens.
pub(super) fn split_two_pane(
    area: Rect,
    left_pct: u16,
    left_focused: bool,
    wide_top: (u16, u16, u16),
    narrow_top: (u16, u16, u16),
    right_min: u16,
) -> (Option<Rect>, Option<(Rect, Rect)>) {
    let split_right = |rect: Rect, (thresh, tall, short): (u16, u16, u16)| {
        let top_h = if rect.height >= thresh { tall } else { short };
        let r =
            Layout::vertical([Constraint::Length(top_h), Constraint::Min(right_min)]).split(rect);
        (r[0], r[1])
    };
    if area.width >= 96 {
        let cols = Layout::horizontal([
            Constraint::Percentage(left_pct),
            Constraint::Percentage(100 - left_pct),
        ])
        .split(area);
        (Some(cols[0]), Some(split_right(cols[1], wide_top)))
    } else if left_focused {
        (Some(area), None)
    } else {
        (None, Some(split_right(area, narrow_top)))
    }
}

/// Builds the proportional token composition bar + `Input`/`CacheR`/`CacheW`/`Output`/`Think` lines.
pub(super) fn token_breakdown_lines(
    s: &PeriodSummary,
    area: Rect,
    pal: &Palette,
) -> Vec<Line<'static>> {
    let bar_w = usize::from(area.width.saturating_sub(4)).clamp(10, 42);
    let bar = if s.total_tokens == 0 || bar_w == 0 {
        Line::styled(format!(" {}", pal.sym(".", "·").repeat(bar_w)), pal.dim())
    } else {
        let total = s.total_tokens as f64;
        let non_zero: Vec<_> = [
            (s.input_tokens, Color::Blue, pal.sym("I", "█")),
            (s.cache_read_tokens, Color::Green, pal.sym("R", "█")),
            (s.cache_write_tokens, Color::Yellow, pal.sym("W", "█")),
            (s.output_tokens, Color::Magenta, pal.sym("O", "█")),
        ]
        .into_iter()
        .filter(|(v, _, _)| *v > 0)
        .collect();
        let (mut spans, mut used) = (vec![Span::raw(" ")], 0usize);
        for (idx, (val, color, glyph)) in non_zero.iter().enumerate() {
            let max_here = bar_w.saturating_sub(used + non_zero.len().saturating_sub(idx + 1));
            if max_here == 0 {
                continue;
            }
            let seg_w = if idx + 1 == non_zero.len() {
                bar_w.saturating_sub(used)
            } else {
                ((*val as f64 / total) * bar_w as f64).round().max(1.0) as usize
            }
            .min(max_here);
            used += seg_w;
            spans.push(Span::styled(glyph.repeat(seg_w), pal.fg(*color)));
        }
        Line::from(spans)
    };

    let pct_of = |part: u64, whole: u64| -> String {
        if whole == 0 {
            " 0.0%".into()
        } else {
            format!("{:5.1}%", (part as f64) * 100.0 / (whole as f64))
        }
    };
    let (swatch, branch) = (pal.sym("*", "■"), pal.sym("`-", "└"));
    let comp_row = |color: Color, label: &'static str, val: u64| -> Line<'static> {
        Line::from(vec![
            Span::styled(format!(" {swatch} "), pal.fg(color)),
            Span::styled(format!("{label:<8}"), pal.dim()),
            Span::styled(format!("{:>7}", fmt_tok(val)), pal.bold(Color::White)),
            Span::styled(format!(" ({})", pct_of(val, s.total_tokens)), pal.dim()),
        ])
    };

    let mut lines = vec![
        bar,
        comp_row(Color::Blue, "Input", s.input_tokens),
        comp_row(Color::Green, "CacheR", s.cache_read_tokens),
    ];
    if s.cache_write_tokens > 0 || area.height >= 10 {
        lines.push(comp_row(Color::Yellow, "CacheW", s.cache_write_tokens));
    }
    lines.push(comp_row(Color::Magenta, "Output", s.output_tokens));
    let think_w = if pal.ascii { 6 } else { 7 };
    lines.push(Line::from(vec![
        Span::styled(format!("   {branch} Think "), pal.dim()),
        Span::styled(
            format!("{:>think_w$}", fmt_tok(s.thinking_tokens)),
            pal.bold(Color::White),
        ),
        Span::styled(
            format!(
                " ({} out)",
                pct_of(s.thinking_tokens, s.output_tokens).trim()
            ),
            pal.dim(),
        ),
    ]));
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Dashboard,
    Conversations,
    Detail,
}

const LIVE_WATCH_INTERVAL: Duration = Duration::from_millis(500);
const FS_WATCH_DEBOUNCE: Duration = Duration::from_millis(250);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn is_relevant_conv_fs_event(event: &notify::Event) -> bool {
    event.paths.iter().any(|p| {
        p.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("db") || ext.eq_ignore_ascii_case("db-wal"))
    })
}

/// Non-blocking background OS filesystem watcher (`inotify` / `FSEvents` / `ReadDirectoryChangesW`)
/// for the Conversations picker so the UI thread never stalls on `stat` loops or cache reloads.
struct PickerWatcher {
    rx: mpsc::Receiver<Vec<ConversationListItem>>,
    _stop_tx: mpsc::Sender<()>,
}

impl PickerWatcher {
    fn start(
        roots: Vec<(&'static str, PathBuf)>,
        tz: TimeZoneSpec,
        cache_dir: Option<PathBuf>,
        pricing: PricingCatalog,
    ) -> Self {
        let (update_tx, update_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        std::thread::spawn(move || {
            let (fs_tx, fs_rx) = mpsc::channel::<()>();
            let mut watcher =
                notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    if res.is_ok_and(|evt| is_relevant_conv_fs_event(&evt)) {
                        let _ = fs_tx.send(());
                    }
                })
                .ok();

            let mut watched_any = false;
            if let Some(w) = watcher.as_mut() {
                for (_, root) in &roots {
                    let conv_dir = root.join("conversations");
                    for dir in [root.as_path(), conv_dir.as_path()] {
                        watched_any |=
                            dir.is_dir() && w.watch(dir, RecursiveMode::NonRecursive).is_ok();
                    }
                }
            }

            let stopped = || matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
            let send_refresh = || {
                update_tx
                    .send(list_conversations(
                        &roots,
                        &tz,
                        cache_dir.as_deref(),
                        &pricing,
                    ))
                    .is_ok()
            };

            if watched_any {
                while !stopped() {
                    match fs_rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(()) => {
                            let deadline = Instant::now() + FS_WATCH_DEBOUNCE;
                            while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                                if fs_rx.recv_timeout(rem).is_err() {
                                    break;
                                }
                            }
                            if stopped() || !send_refresh() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            } else {
                let mut last_fp = conversations_list_fingerprint(&roots);
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stop_rx.recv_timeout(FALLBACK_POLL_INTERVAL)
                {
                    let fp = conversations_list_fingerprint(&roots);
                    if fp != last_fp {
                        if !send_refresh() {
                            break;
                        }
                        last_fp = fp;
                    }
                }
            }
        });

        Self {
            rx: update_rx,
            _stop_tx: stop_tx,
        }
    }

    fn try_recv_latest(&self) -> Option<Vec<ConversationListItem>> {
        let mut latest = None;
        while let Ok(items) = self.rx.try_recv() {
            latest = Some(items);
        }
        latest
    }
}

fn is_noop_event(evt: &Event) -> bool {
    match evt {
        Event::Key(key) => key.kind != KeyEventKind::Press,
        Event::Mouse(mouse) => matches!(
            mouse.kind,
            MouseEventKind::Moved | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
        ),
        Event::FocusGained | Event::FocusLost => true,
        _ => false,
    }
}

fn ensure_pricing_in<'a>(
    slot: &'a mut Option<PricingCatalog>,
    cache_dir: Option<&Path>,
) -> &'a PricingCatalog {
    let now = crate::sys::time::unix_now_secs();
    slot.get_or_insert_with(|| {
        PricingCatalog::load_effective_in(cache_dir, SyncMode::BlockingIfStale, now)
    })
}

fn update_pref<T: Copy + PartialEq>(slot: &mut T, next: Option<T>) -> Option<T> {
    let v = next.filter(|&v| v != *slot)?;
    *slot = v;
    Some(v)
}

type PrefsChangeCallback =
    Box<dyn FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>)>;

struct StatsApp {
    roots: Vec<(&'static str, PathBuf)>,
    daemon_dirs: Vec<PathBuf>,
    cache_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
    tz: TimeZoneSpec,
    timezone: String,
    prefs: TuiPrefs,
    on_prefs_change: Option<PrefsChangeCallback>,
    pricing: Option<PricingCatalog>,
    screen: Screen,
    history: Vec<Screen>,
    dashboard: Option<DashboardScreen>,
    picker: Option<PickerScreen>,
    detail: Option<DetailScreen>,
    last_watch_check: Instant,
    detail_watch_fp: Option<ConversationWatchFingerprint>,
    picker_watcher: Option<PickerWatcher>,
}

impl StatsApp {
    fn new<F>(
        roots: Vec<(&'static str, PathBuf)>,
        opts: &super::StatsOptions<'_>,
        tz: TimeZoneSpec,
        prefs: TuiPrefs,
        on_prefs_change: F,
        origin: Screen,
    ) -> Self
    where
        F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
    {
        let timezone = tz.format_offset_at(i64::try_from(opts.now_unix_secs).unwrap_or(i64::MAX));
        Self {
            roots,
            daemon_dirs: opts.daemon_dirs.to_vec(),
            cache_dir: opts.cache_dir.map(Path::to_path_buf),
            current_dir: std::env::current_dir().ok(),
            tz,
            timezone,
            prefs: TuiPrefs {
                metric: opts.metric,
                ..prefs
            },
            on_prefs_change: Some(Box::new(on_prefs_change)),
            pricing: None,
            screen: origin,
            history: Vec::new(),
            dashboard: None,
            picker: None,
            detail: None,
            last_watch_check: Instant::now(),
            detail_watch_fp: None,
            picker_watcher: None,
        }
    }

    fn active_metric(&self) -> StatsMetric {
        self.dashboard
            .as_ref()
            .map_or(self.prefs.metric, DashboardScreen::active_metric)
    }

    fn sync_prefs(&mut self) {
        let m = update_pref(
            &mut self.prefs.metric,
            self.dashboard.as_ref().map(DashboardScreen::active_metric),
        );
        let ts = update_pref(
            &mut self.prefs.turn_sort,
            self.detail.as_ref().map(DetailScreen::sort),
        );
        let cs = update_pref(
            &mut self.prefs.conv_sort,
            self.picker.as_ref().map(PickerScreen::sort),
        );
        if m.is_some() || ts.is_some() || cs.is_some() {
            if let Some(cb) = self.on_prefs_change.as_mut() {
                cb(m, ts, cs);
            }
        }
    }

    fn refresh_detail_watch_fp(&mut self) {
        self.detail_watch_fp = self.detail.as_ref().map(|d| {
            conversation_watch_fingerprint(&self.roots, d.conversation_id(), &d.subagent_ids())
        });
    }

    fn poll_live_watch(&mut self) -> bool {
        match self.screen {
            Screen::Conversations => {
                let Some(refreshed) = self
                    .picker_watcher
                    .as_ref()
                    .and_then(PickerWatcher::try_recv_latest)
                else {
                    return false;
                };
                if let Some(p) = self.picker.as_mut() {
                    p.refresh_items_live(refreshed);
                }
                true
            }
            Screen::Detail => {
                if self.last_watch_check.elapsed() < LIVE_WATCH_INTERVAL {
                    return false;
                }
                self.last_watch_check = Instant::now();
                let Some(d) = self.detail.as_ref() else {
                    return false;
                };
                let (conv_id, sub_ids) = (d.conversation_id().to_string(), d.subagent_ids());
                let fp = conversation_watch_fingerprint(&self.roots, &conv_id, &sub_ids);
                if self.detail_watch_fp.as_ref() == Some(&fp) {
                    return false;
                }
                let Ok((updated, _)) = self.load_conversation_report(&conv_id) else {
                    return false;
                };
                let subagents_changed = self.detail.as_mut().is_some_and(|d| {
                    d.apply_live_report(updated);
                    d.subagent_ids() != sub_ids
                });
                if subagents_changed {
                    self.refresh_detail_watch_fp();
                } else {
                    self.detail_watch_fp = Some(fp);
                }
                true
            }
            Screen::Dashboard => false,
        }
    }

    fn back_screen(&self) -> Option<Screen> {
        self.history.last().copied()
    }

    fn transition_to(&mut self, target: Screen) {
        let changed = self.screen != target;
        self.screen = target;
        match target {
            Screen::Conversations => {
                if let (Some(p), Some(d)) = (self.picker.as_mut(), self.detail.as_ref()) {
                    p.set_active_id(Some(d.conversation_id()));
                }
                if self.picker_watcher.is_none() && !self.roots.is_empty() {
                    let pricing =
                        ensure_pricing_in(&mut self.pricing, self.cache_dir.as_deref()).clone();
                    self.picker_watcher = Some(PickerWatcher::start(
                        self.roots.clone(),
                        self.tz.clone(),
                        self.cache_dir.clone(),
                        pricing,
                    ));
                }
            }
            Screen::Detail => {
                self.picker_watcher = None;
                if changed || self.detail_watch_fp.is_none() {
                    self.refresh_detail_watch_fp();
                }
            }
            Screen::Dashboard => self.picker_watcher = None,
        }
        self.last_watch_check = Instant::now();
    }

    fn list_conversations_now(&mut self) -> Vec<ConversationListItem> {
        let pricing = ensure_pricing_in(&mut self.pricing, self.cache_dir.as_deref());
        list_conversations(&self.roots, &self.tz, self.cache_dir.as_deref(), pricing)
    }

    fn load_conversation_report(
        &mut self,
        conv_id: &str,
    ) -> io::Result<(ConversationStatsReport, Duration)> {
        let start = Instant::now();
        let metric = self.active_metric();
        let pricing = ensure_pricing_in(&mut self.pricing, self.cache_dir.as_deref());
        let report = collect_conversation_stats_report(
            &self.roots,
            conv_id,
            crate::sys::time::unix_now_secs(),
            &self.tz,
            pricing,
            metric,
        )?;
        Ok((report, start.elapsed()))
    }

    fn open_conversations(&mut self) {
        let active_id = self
            .detail
            .as_ref()
            .map(|d| d.conversation_id().to_string());
        let items = self.list_conversations_now();
        if let Some(p) = self.picker.as_mut() {
            p.replace_items(items, active_id.as_deref());
        } else {
            let view = ConversationsViewOptions {
                current_dir: self.current_dir.as_deref(),
                ..Default::default()
            };
            self.picker = Some(PickerScreen::new(
                items,
                active_id.as_deref(),
                &view,
                self.prefs.conv_sort,
            ));
        }
        if self.screen != Screen::Conversations {
            if self.history.last() == Some(&Screen::Conversations) {
                self.history.pop();
            } else {
                self.history.push(self.screen);
            }
        }
        self.transition_to(Screen::Conversations);
    }

    fn open_conversation(&mut self, conv_id: &str) {
        match self.load_conversation_report(conv_id) {
            Ok((report, elapsed)) => {
                let short_id: String = report.conversation_id.chars().take(8).collect();
                let msg = format!(
                    "Loaded {short_id} ({} turns) in {:.0}ms",
                    report.turns.len(),
                    elapsed.as_secs_f64() * 1_000.0
                );
                if let Some(p) = self.picker.as_mut() {
                    p.set_active_id(Some(&report.conversation_id));
                }
                let mut detail = DetailScreen::new(report, self.prefs.turn_sort);
                detail.set_status_msg(msg);
                if self.screen != Screen::Detail {
                    self.history.push(self.screen);
                }
                self.detail = Some(detail);
                self.detail_watch_fp = None;
                self.transition_to(Screen::Detail);
            }
            Err(err) => {
                if let Some(p) = self.picker.as_mut() {
                    p.set_status_msg(format!("Failed to load conversation: {err}"));
                }
            }
        }
    }

    fn pop_or_quit(&mut self) -> bool {
        let Some(prev) = self.history.pop() else {
            return true;
        };
        self.transition_to(prev);
        false
    }

    fn refresh_active_screen(&mut self) {
        match self.screen {
            Screen::Dashboard => {
                if let Some(d) = self.dashboard.as_mut() {
                    d.trigger_refresh(&self.roots, &self.daemon_dirs, self.cache_dir.as_deref());
                }
            }
            Screen::Conversations => {
                let start = Instant::now();
                let refreshed = self.list_conversations_now();
                let count = refreshed.len();
                if let Some(p) = self.picker.as_mut() {
                    let active = p.active_id().map(str::to_string);
                    p.replace_items(refreshed, active.as_deref());
                    p.set_status_msg(format!(
                        "Reloaded {count} conversations in {:.0}ms",
                        start.elapsed().as_secs_f64() * 1_000.0
                    ));
                }
                self.last_watch_check = Instant::now();
            }
            Screen::Detail => {
                let Some(conv_id) = self
                    .detail
                    .as_ref()
                    .map(|d| d.conversation_id().to_string())
                else {
                    return;
                };
                match self.load_conversation_report(&conv_id) {
                    Ok((updated, elapsed)) => {
                        let turns = updated.turns.len();
                        if let Some(d) = self.detail.as_mut() {
                            d.apply_live_report(updated);
                            d.set_status_msg(format!(
                                "Refreshed {turns} turns in {:.0}ms",
                                elapsed.as_secs_f64() * 1_000.0
                            ));
                        }
                        self.refresh_detail_watch_fp();
                        self.last_watch_check = Instant::now();
                    }
                    Err(err) => {
                        if let Some(d) = self.detail.as_mut() {
                            d.set_status_msg(format!("Refresh failed: {err}"));
                        }
                    }
                }
            }
        }
    }

    fn handle_event(&mut self, evt: &Event, term_h: u16, has_back: bool) -> bool {
        let action = match (self.screen, evt) {
            (Screen::Dashboard, Event::Key(k)) if k.kind == KeyEventKind::Press => {
                self.dashboard.as_mut().map_or(ScreenAction::Quit, |d| {
                    d.handle_key(k.code, k.modifiers, term_h)
                })
            }
            (Screen::Dashboard, Event::Mouse(m)) => self
                .dashboard
                .as_mut()
                .map_or(ScreenAction::Continue, |d| d.handle_mouse(*m, term_h)),
            (Screen::Conversations, Event::Key(k)) if k.kind == KeyEventKind::Press => self
                .picker
                .as_mut()
                .map_or(ScreenAction::Back, |p| p.handle_key(*k)),
            (Screen::Conversations, Event::Mouse(m)) => self
                .picker
                .as_mut()
                .map_or(ScreenAction::Continue, |p| p.handle_mouse(*m, has_back)),
            (Screen::Detail, Event::Key(k)) if k.kind == KeyEventKind::Press => {
                self.detail.as_mut().map_or(ScreenAction::Quit, |d| {
                    d.handle_key(k.code, k.modifiers, has_back)
                })
            }
            (Screen::Detail, Event::Mouse(m)) => self
                .detail
                .as_mut()
                .map_or(ScreenAction::Continue, |d| d.handle_mouse(*m, has_back)),
            _ => ScreenAction::Continue,
        };
        self.sync_prefs();

        match action {
            ScreenAction::Continue => {}
            ScreenAction::Quit => return true,
            ScreenAction::Back => return self.pop_or_quit(),
            ScreenAction::OpenConversations => self.open_conversations(),
            ScreenAction::OpenConversation(conv_id) => self.open_conversation(&conv_id),
            ScreenAction::CopyId { id, is_subagent } => {
                let msg = format_copy_status(
                    &id,
                    is_subagent,
                    copy_to_clipboard(&id, &mut io::stdout().lock()),
                );
                if self.screen == Screen::Conversations {
                    if let Some(p) = self.picker.as_mut() {
                        p.set_status_msg(msg);
                    }
                } else if self.screen == Screen::Detail {
                    if let Some(d) = self.detail.as_mut() {
                        d.set_status_msg(msg);
                    }
                }
            }
            ScreenAction::Refresh => self.refresh_active_screen(),
        }
        false
    }

    fn run(mut self, pal: &Palette) -> io::Result<TuiPrefs> {
        let (guard, mut terminal) = enter_tui()?;
        self.transition_to(self.screen);
        let (mut dirty, mut was_scanning) = (true, false);

        'main: loop {
            let scanning = self
                .dashboard
                .as_mut()
                .is_some_and(DashboardScreen::poll_scan);
            dirty |= scanning || was_scanning || self.poll_live_watch();
            was_scanning = scanning;
            let has_back = self.back_screen().is_some();

            if dirty {
                terminal.draw(|frame| match self.screen {
                    Screen::Dashboard => {
                        if let Some(d) = self.dashboard.as_mut() {
                            d.draw(frame, pal);
                        }
                    }
                    Screen::Conversations => {
                        if let Some(p) = self.picker.as_mut() {
                            p.draw(frame, frame.area(), &self.timezone, has_back, pal);
                        }
                    }
                    Screen::Detail => {
                        if let Some(d) = self.detail.as_mut() {
                            d.draw(frame, has_back, pal);
                        }
                    }
                })?;
                dirty = false;
            }

            let poll_wait = if scanning {
                Some(Duration::from_millis(50))
            } else if self.screen == Screen::Conversations {
                Some(Duration::from_millis(100))
            } else if self.screen == Screen::Detail {
                Some(
                    LIVE_WATCH_INTERVAL
                        .saturating_sub(self.last_watch_check.elapsed())
                        .max(Duration::from_millis(20)),
                )
            } else {
                None
            };
            if poll_wait.is_some_and(|w| !event::poll(w).unwrap_or(false)) {
                continue;
            }

            let prev_screen = self.screen;
            let mut evt = event::read()?;
            loop {
                if !is_noop_event(&evt) {
                    let is_scroll = matches!(
                        evt,
                        Event::Mouse(m) if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
                    );
                    let term_h = terminal.size().map_or(30, |s| s.height);
                    let cur_has_back = self.back_screen().is_some();
                    if self.handle_event(&evt, term_h, cur_has_back) {
                        break 'main;
                    }
                    dirty = true;
                    if self.screen != prev_screen || !is_scroll {
                        break;
                    }
                }
                if !event::poll(Duration::ZERO)? {
                    break;
                }
                evt = event::read()?;
            }
        }

        drop(terminal);
        drop(guard);
        self.prefs.metric = self.active_metric();
        Ok(self.prefs)
    }
}

fn format_copy_status(id: &str, is_subagent: bool, outcome: ClipboardOutcome) -> String {
    if !outcome.any_succeeded() {
        return "Failed to copy conversation ID".to_string();
    }
    let kind = if is_subagent { "subagent " } else { "" };
    let suffix = if outcome.native_backend.is_none() {
        " (OSC 52)"
    } else {
        ""
    };
    format!("Copied {kind}{id}{suffix}")
}

fn launch_tui<F>(
    tty_msg: &'static str,
    roots: Vec<(&'static str, PathBuf)>,
    opts: &super::StatsOptions<'_>,
    prefs: TuiPrefs,
    on_prefs_change: F,
    origin: Screen,
    setup: impl FnOnce(&mut StatsApp, &TimeZoneSpec) -> io::Result<()>,
) -> io::Result<TuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, tty_msg));
    }
    let tz = TimeZoneSpec::local();
    let mut app = StatsApp::new(roots, opts, tz.clone(), prefs, on_prefs_change, origin);
    setup(&mut app, &tz)?;
    let pal = Palette {
        no_color: opts.no_color,
        ascii: opts.ascii,
    };
    app.run(&pal)
}

/// Launches the interactive `agy-statusline stats` TUI dashboard and returns the final preferences.
pub fn run_stats_tui<F>(
    roots: Vec<(&'static str, PathBuf)>,
    opts: &super::StatsOptions<'_>,
    prefs: TuiPrefs,
    on_prefs_change: F,
) -> io::Result<TuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    launch_tui(
        "interactive stats requires a TTY (use --plain or --json)",
        roots,
        opts,
        prefs,
        on_prefs_change,
        Screen::Dashboard,
        |app, _| {
            app.dashboard = Some(DashboardScreen::new(
                &app.roots,
                opts.daemon_dirs,
                opts.cache_dir,
                opts.days,
                opts.metric,
                opts.now_unix_secs,
            ));
            Ok(())
        },
    )
}

/// Launches the interactive single-conversation stats TUI (`agy-statusline stats <CONVERSATION_ID>`).
pub fn run_conversation_stats_tui<F>(
    roots: &[(&'static str, PathBuf)],
    conversation_query: &str,
    opts: &super::StatsOptions<'_>,
    prefs: TuiPrefs,
    on_prefs_change: F,
) -> io::Result<TuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    launch_tui(
        "interactive stats requires a TTY (use --plain, --all, or --json)",
        roots.to_vec(),
        opts,
        prefs,
        on_prefs_change,
        Screen::Detail,
        |app, tz| {
            // Load synchronously before entering alternate screen so invalid/missing IDs
            // return a clean stderr error without flashing the terminal.
            let pricing = PricingCatalog::load_effective_in(
                opts.cache_dir,
                SyncMode::BlockingIfStale,
                opts.now_unix_secs,
            );
            let report = collect_conversation_stats_report(
                &app.roots,
                conversation_query,
                opts.now_unix_secs,
                tz,
                &pricing,
                opts.metric,
            )?;
            let detail = DetailScreen::new(report, prefs.turn_sort);
            app.detail_watch_fp = Some(conversation_watch_fingerprint(
                &app.roots,
                detail.conversation_id(),
                &detail.subagent_ids(),
            ));
            app.pricing = Some(pricing);
            app.detail = Some(detail);
            Ok(())
        },
    )
}

/// Launches the full-screen historical conversation picker TUI (`agy-statusline conversations`).
pub fn run_conversations_tui<F>(
    roots: &[(&'static str, PathBuf)],
    view: &ConversationsViewOptions<'_>,
    opts: &super::StatsOptions<'_>,
    prefs: TuiPrefs,
    on_prefs_change: F,
) -> io::Result<TuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    launch_tui(
        "interactive conversations requires a TTY (use --plain or --json)",
        roots.to_vec(),
        opts,
        prefs,
        on_prefs_change,
        Screen::Conversations,
        |app, tz| {
            let pricing = PricingCatalog::load_effective_in(
                opts.cache_dir,
                SyncMode::BlockingIfStale,
                opts.now_unix_secs,
            );
            let items = list_conversations(&app.roots, tz, opts.cache_dir, &pricing);
            app.current_dir = view.current_dir.map(Path::to_path_buf);
            app.pricing = Some(pricing);
            app.picker = Some(PickerScreen::new(items, None, view, prefs.conv_sort));
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use crossterm::event::{KeyCode, KeyModifiers};

    use super::*;
    use crate::agy::protobuf::{encode_gen_blob, encode_step_meta_blob, GenBlobSpec};
    use crate::stats::metric::{ConversationSortField, SortDir, TurnSortField};
    use crate::stats::test_util::{buf_text, gen_spec, key, test_term, ConvDbBuilder, PLAIN_PAL};

    fn test_app(origin: Screen, root: PathBuf) -> StatsApp {
        StatsApp {
            roots: vec![("cli", root)],
            daemon_dirs: Vec::new(),
            cache_dir: None,
            current_dir: None,
            tz: TimeZoneSpec::utc(),
            timezone: "UTC".to_string(),
            prefs: TuiPrefs::default(),
            on_prefs_change: None,
            pricing: Some(PricingCatalog::default()),
            screen: origin,
            history: Vec::new(),
            dashboard: None,
            picker: None,
            detail: None,
            last_watch_check: Instant::now(),
            detail_watch_fp: None,
            picker_watcher: None,
        }
    }

    fn trigger_live_watch(app: &mut StatsApp) {
        app.last_watch_check = Instant::now()
            .checked_sub(LIVE_WATCH_INTERVAL + Duration::from_millis(10))
            .expect("monotonic clock elapsed past LIVE_WATCH_INTERVAL");
        app.poll_live_watch();
    }

    #[test]
    fn navigation_stack_handles_all_three_entries_and_detail_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cli");
        let id_a = "11111111-1111-4111-8111-111111111111";
        ConvDbBuilder::open_in(&root, id_a);

        // Entry 1: Dashboard -> Conversations -> Detail -> back -> back -> quit.
        let mut app = test_app(Screen::Dashboard, root.clone());
        assert_eq!(app.back_screen(), None);
        app.open_conversations();
        assert_eq!(
            (app.screen, app.back_screen()),
            (Screen::Conversations, Some(Screen::Dashboard))
        );
        app.open_conversation(id_a);
        assert_eq!(
            (app.screen, app.back_screen()),
            (Screen::Detail, Some(Screen::Conversations))
        );
        assert!(!app.pop_or_quit());
        assert_eq!(app.screen, Screen::Conversations);
        assert!(!app.pop_or_quit());
        assert_eq!(app.screen, Screen::Dashboard);
        assert!(app.pop_or_quit());

        // Entry 2: Conversations -> Detail -> back -> quit.
        let mut conv = test_app(Screen::Conversations, root.clone());
        assert_eq!(conv.back_screen(), None);
        conv.open_conversation(id_a);
        assert_eq!(
            (conv.screen, conv.back_screen()),
            (Screen::Detail, Some(Screen::Conversations))
        );
        assert!(!conv.pop_or_quit());
        assert_eq!(conv.screen, Screen::Conversations);
        assert!(conv.pop_or_quit());

        // Entry 3 (H4 regression): Detail -> Conversations -> open -> back -> back -> Detail -> quit.
        let mut det = test_app(Screen::Detail, root);
        assert_eq!(det.back_screen(), None);
        det.open_conversations();
        assert_eq!(
            (det.screen, det.back_screen()),
            (Screen::Conversations, Some(Screen::Detail))
        );
        det.open_conversation(id_a);
        assert_eq!(
            (det.screen, det.back_screen()),
            (Screen::Detail, Some(Screen::Conversations))
        );
        assert!(!det.pop_or_quit());
        assert_eq!(
            (det.screen, det.back_screen()),
            (Screen::Conversations, Some(Screen::Detail))
        );
        assert!(!det.pop_or_quit());
        assert_eq!(det.screen, Screen::Detail);
        assert!(det.pop_or_quit());

        // Pressing `c` on Detail after opening from Conversations collapses back without ping-pong.
        det.open_conversations();
        det.open_conversation(id_a);
        det.open_conversations();
        assert_eq!(det.screen, Screen::Conversations);
        assert!(!det.pop_or_quit());
        assert_eq!(det.screen, Screen::Detail);
        assert!(det.pop_or_quit());
    }

    #[test]
    fn live_watch_reloads_new_turns_and_persists_remembered_sort_across_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cli");
        let id_a = "11111111-1111-4111-8111-111111111111";
        let id_b = "22222222-2222-4222-8222-222222222222";

        let conn_a = ConvDbBuilder::open_in(&root, id_a)
            .wal()
            .step(1, 1_795_500_000)
            .gen(
                1,
                GenBlobSpec {
                    thinking_tok: 100,
                    dur_secs: 5,
                    ttft_nanos: 800_000_000,
                    model_cost: Some(0.10),
                    ..gen_spec(1, 1526, "model-alpha", "Model Alpha", (1_000, 4_000, 500))
                },
            )
            .into_conn();

        let saved = Rc::new(RefCell::new(Vec::new()));
        let saved_cb = Rc::clone(&saved);
        let mut app = test_app(Screen::Conversations, root.clone());
        app.on_prefs_change = Some(Box::new(move |m, ts, cs| {
            saved_cb.borrow_mut().push((m, ts, cs));
        }));

        // Open Conversations list -> open A -> change sort -> saved & remembered.
        app.open_conversations();
        app.open_conversation(id_a);
        assert_eq!(app.detail.as_ref().unwrap().sort(), TurnSort::default());

        app.detail
            .as_mut()
            .unwrap()
            .handle_key(KeyCode::Char('S'), KeyModifiers::NONE, true);
        app.sync_prefs();
        let expected_turn_sort = TurnSort {
            field: TurnSortField::Turn,
            dir: SortDir::Desc,
        };
        assert_eq!(app.prefs.turn_sort, expected_turn_sort);
        assert_eq!(
            saved.borrow().last(),
            Some(&(None, Some(expected_turn_sort), None))
        );

        // Write a second turn to A in WAL mode and trigger live watch.
        conn_a
            .execute(
                "INSERT INTO steps (idx, step_type, metadata) VALUES (2, 0, ?1)",
                [encode_step_meta_blob(1_795_500_060)],
            )
            .unwrap();
        conn_a
            .execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
                [encode_gen_blob(GenBlobSpec {
                    thinking_tok: 120,
                    dur_secs: 6,
                    ttft_nanos: 900_000_000,
                    model_cost: Some(0.20),
                    ..gen_spec(2, 1526, "model-alpha", "Model Alpha", (2_000, 8_000, 600))
                })],
            )
            .unwrap();
        trigger_live_watch(&mut app);

        let mut term = test_term(120, 32);
        term.draw(|f| app.detail.as_mut().unwrap().draw(f, true, &PLAIN_PAL))
            .unwrap();
        let detail_buf = buf_text(term.backend().buffer());
        assert!(detail_buf.contains("1. Turns (2 · # ↓)"), "{detail_buf}");

        // Back to Conversations, add B on disk, live watch picks it up and inherits `turn_sort`.
        assert!(!app.pop_or_quit());
        assert_eq!(app.screen, Screen::Conversations);
        ConvDbBuilder::open_in(&root, id_b);
        trigger_live_watch(&mut app);
        app.open_conversation(id_b);
        assert_eq!(app.detail.as_ref().unwrap().sort(), expected_turn_sort);

        // Changing picker sort triggers persistence callback for `conv_sort`.
        assert!(!app.pop_or_quit());
        app.picker
            .as_mut()
            .unwrap()
            .handle_key(key(KeyCode::Char('S')));
        app.sync_prefs();
        assert_eq!(
            saved.borrow().last(),
            Some(&(
                None,
                None,
                Some(ConversationSort {
                    field: ConversationSortField::Modified,
                    dir: SortDir::Asc
                }),
            ))
        );
    }
}
