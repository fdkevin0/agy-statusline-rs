//! Unified interactive `ratatui` + `crossterm` TUI for `agy-statusline stats` and `conversations`.
//!
//! Single terminal session & navigation stack (`Dashboard` <-> `Conversations` <-> `Detail`)
//! with shared styling, scrollable table/scrollbar/hit-test primitives, and token breakdown bar.

mod dashboard;
mod dashboard_state;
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
    Block, BorderType, Borders, Cell, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
    Table, TableState,
};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::metric::{ConversationSort, SortDir, StatsMetric, StatsTuiPrefs, TurnSort};
use super::pricing::{
    fetch_models_dev_via_curl, PricingCatalog, SyncMode, DEFAULT_PRICING_TTL_SECS,
};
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
use dashboard_state::StatsAction;
use detail::{DetailAction, DetailScreen};
use picker::{PickerAction, PickerScreen};

pub(super) struct Palette {
    pub(super) no_color: bool,
    pub(super) ascii: bool,
}

impl Palette {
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

    /// Threshold style for cache hit percentages (`>=80%` green, `50–79%` yellow, `<50%` red).
    pub(super) fn cache_hit_style(&self, pct: Option<f64>) -> Style {
        let Some(p) = pct.filter(|p| p.is_finite()) else {
            return self.dim();
        };
        if self.no_color {
            return Style::default();
        }
        if p >= 80.0 {
            Style::default().fg(Color::Green)
        } else if p >= 50.0 {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::Red)
        }
    }

    pub(super) fn pill(&self, active: bool) -> Style {
        if !active {
            return self.fg(Color::Gray);
        }
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default()
                .bg(Color::Cyan)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub(super) fn selected_row(&self, pane_active: bool) -> Style {
        if self.no_color {
            return Style::default().add_modifier(if pane_active {
                Modifier::REVERSED | Modifier::BOLD
            } else {
                Modifier::UNDERLINED | Modifier::BOLD
            });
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

    pub(super) fn sep(&self) -> &'static str {
        if self.ascii {
            "|"
        } else {
            "·"
        }
    }

    pub(super) fn ellipsis(&self) -> &'static str {
        if self.ascii {
            "..."
        } else {
            "…"
        }
    }

    pub(super) fn highlight_symbol(&self) -> &'static str {
        if self.ascii {
            "> "
        } else {
            "▸ "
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
        if self.no_color {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        }
    }

    pub(super) fn pane_block(&self, title: String, active: bool) -> Block<'static> {
        let border_style = if self.no_color {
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
            Style::default()
                .fg(if active { Color::Cyan } else { Color::Gray })
                .add_modifier(Modifier::BOLD)
        };
        Block::default()
            .borders(Borders::ALL)
            .border_type(if self.ascii {
                BorderType::Plain
            } else {
                BorderType::Rounded
            })
            .border_style(border_style)
            .title(Span::styled(title, title_style))
    }
}

/// Compares optional floats with `None` always placed last regardless of direction.
pub(super) fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.total_cmp(&vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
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

/// Renders either an active yellow status message or a clickable single-line footer bar.
pub(super) fn render_footer_bar<A>(
    frame: &mut Frame<'_>,
    area: Rect,
    status_msg: Option<&str>,
    pal: &Palette,
    build: impl FnOnce(&mut SpanBar<A>, &str, Style),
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
    let sep = format!(" {} ", pal.sep());
    let mut bar = SpanBar::new(inset);
    build(&mut bar, &sep, pal.dim());
    let (line, hits) = bar.finish();
    frame.render_widget(Paragraph::new(line), inset);
    hits
}

/// Clickable screen rectangle bound to a typed UI action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ClickRegion<A> {
    pub(super) rect: Rect,
    pub(super) action: A,
}

/// Clickable screen rectangles derived directly from render geometry.
#[derive(Debug, Clone)]
pub(super) struct ClickRegions<A>(Vec<ClickRegion<A>>);

impl<A> Default for ClickRegions<A> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<A> ClickRegions<A> {
    pub(super) fn push(&mut self, rect: Rect, action: A) {
        if rect.width > 0 && rect.height > 0 {
            self.0.push(ClickRegion { rect, action });
        }
    }

    #[cfg(test)]
    pub(super) fn find(&self, pred: impl Fn(&A) -> bool) -> Option<Rect> {
        self.0.iter().find(|r| pred(&r.action)).map(|r| r.rect)
    }
}

impl<A: Copy> ClickRegions<A> {
    pub(super) fn hit(&self, pos: Position) -> Option<A> {
        self.0
            .iter()
            .find(|r| r.rect.contains(pos))
            .map(|r| r.action)
    }
}

/// Single-line horizontal span builder that records exact clickable `Rect`s as spans are laid out.
pub(super) struct SpanBar<A> {
    area: Rect,
    used: u16,
    spans: Vec<Span<'static>>,
    hits: ClickRegions<A>,
}

impl<A> SpanBar<A> {
    pub(super) fn new(area: Rect) -> Self {
        Self {
            area,
            used: 0,
            spans: Vec::new(),
            hits: ClickRegions::default(),
        }
    }

    pub(super) fn push(&mut self, text: impl Into<String>, style: Style) -> bool {
        let text = text.into();
        let w = u16::try_from(text.width()).unwrap_or(u16::MAX);
        if self.area.height == 0 || self.used.saturating_add(w) > self.area.width {
            return false;
        }
        self.spans.push(Span::styled(text, style));
        self.used += w;
        true
    }

    pub(super) fn push_click(&mut self, text: impl Into<String>, style: Style, action: A) -> bool {
        let text = text.into();
        let w = u16::try_from(text.width()).unwrap_or(u16::MAX);
        if self.area.height == 0 || self.used.saturating_add(w) > self.area.width {
            return false;
        }
        let rect = Rect::new(self.area.x.saturating_add(self.used), self.area.y, w, 1);
        self.hits.push(rect, action);
        self.spans.push(Span::styled(text, style));
        self.used += w;
        true
    }

    /// Appends an optional separator followed by a clickable control only when both fit.
    pub(super) fn push_sep_click(
        &mut self,
        sep: &str,
        sep_style: Style,
        text: impl Into<String>,
        style: Style,
        action: A,
    ) -> bool {
        let text = text.into();
        let need_sep = !self.spans.is_empty();
        let sep_w = if need_sep {
            u16::try_from(sep.width()).unwrap_or(u16::MAX)
        } else {
            0
        };
        let w = u16::try_from(text.width()).unwrap_or(u16::MAX);
        if self.area.height == 0
            || self.used.saturating_add(sep_w).saturating_add(w) > self.area.width
        {
            return false;
        }
        if need_sep {
            self.spans.push(Span::styled(sep.to_string(), sep_style));
            self.used += sep_w;
        }
        let rect = Rect::new(self.area.x.saturating_add(self.used), self.area.y, w, 1);
        self.hits.push(rect, action);
        self.spans.push(Span::styled(text, style));
        self.used += w;
        true
    }

    /// Appends a leading `" "` (for the first item) or `sep` followed by `group` spans when
    /// it fits (the first item is always emitted), optionally recording a click region over `group`.
    pub(super) fn push_sep_spans(
        &mut self,
        sep: &str,
        sep_style: Style,
        group: Vec<Span<'static>>,
        action: Option<A>,
    ) -> bool {
        let is_first = self.spans.is_empty();
        let prefix = if is_first { " " } else { sep };
        let prefix_w = u16::try_from(prefix.width()).unwrap_or(u16::MAX);
        let group_w: u16 = group
            .iter()
            .map(|s| u16::try_from(s.content.width()).unwrap_or(u16::MAX))
            .fold(0u16, u16::saturating_add);
        let total_w = prefix_w.saturating_add(group_w);
        if !is_first && self.used.saturating_add(total_w) > self.area.width {
            return false;
        }
        if let Some(act) = action {
            if self.area.height > 0 && group_w > 0 {
                let x = self
                    .area
                    .x
                    .saturating_add(self.used.saturating_add(prefix_w));
                self.hits.push(Rect::new(x, self.area.y, group_w, 1), act);
            }
        }
        self.spans.push(Span::styled(
            prefix.to_string(),
            if is_first {
                Style::default()
            } else {
                sep_style
            },
        ));
        self.spans.extend(group);
        self.used = self.used.saturating_add(total_w);
        true
    }

    pub(super) fn push_sep_kv(
        &mut self,
        sep: &str,
        dim_style: Style,
        label: &str,
        value: String,
        value_style: Style,
        action: Option<A>,
    ) -> bool {
        let mut group = Vec::with_capacity(2);
        if !label.is_empty() {
            group.push(Span::styled(label.to_string(), dim_style));
        }
        group.push(Span::styled(value, value_style));
        self.push_sep_spans(sep, dim_style, group, action)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(super) fn finish(self) -> (Line<'static>, ClickRegions<A>) {
        (Line::from(self.spans), self.hits)
    }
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
        if pos.y != self.y {
            return None;
        }
        self.cols
            .iter()
            .find(|c| pos.x >= c.x0 && pos.x < c.x1)
            .map(|c| c.col)
    }
}

/// Computes horizontal column header click zones matching `ratatui::widgets::Table` layout.
pub(super) fn compute_header_hits<C: Copy>(
    table_area: Rect,
    cols: &[C],
    widths: &[Constraint],
    chrome: TableChrome,
    highlight_symbol_width: u16,
) -> HeaderHits<C> {
    if !chrome.header || cols.is_empty() || cols.len() != widths.len() {
        return HeaderHits::default();
    }
    let border = u16::from(chrome.border);
    if table_area.height <= border * 2 {
        return HeaderHits::default();
    }
    let inner_x = table_area.x.saturating_add(border);
    let inner_w = table_area.width.saturating_sub(border * 2);
    let sym_w = if chrome.highlight {
        highlight_symbol_width.min(inner_w)
    } else {
        0
    };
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
    let hits = cols
        .iter()
        .zip(rects.iter())
        .map(|(&col, r)| ColumnHit {
            col,
            x0: r.x,
            x1: r.right(),
        })
        .collect();
    HeaderHits {
        y: header_y,
        cols: hits,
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

    /// Maps a terminal row inside the table body to an item index using `TableState::offset()`.
    pub(super) fn row_at(&self, pos: Position, offset: usize, len: usize) -> Option<usize> {
        if !self.pane.contains(pos) || pos.y < self.data_y0 {
            return None;
        }
        let rel = usize::from(pos.y - self.data_y0);
        if rel >= self.data_rows {
            return None;
        }
        let target = offset + rel;
        (target < len).then_some(target)
    }
}

/// Structural chrome flags for [`render_table_with_scrollbar`].
#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat rendering chrome option flags for render_table_with_scrollbar"
)]
pub(super) struct TableChrome {
    pub(super) highlight: bool,
    pub(super) header: bool,
    pub(super) footer: bool,
    pub(super) border: bool,
}

/// Renders a stateful table (full or virtualized via `slice_offset`), clamps stale scroll
/// offsets, attaches a right-border scrollbar when `item_count > visible_rows`, and returns its
/// mouse [`TableHit`] geometry.
#[expect(
    clippy::too_many_arguments,
    reason = "shared TUI table + scrollbar renderer taking frame, table, areas, state, selection, and chrome"
)]
pub(super) fn render_table_with_scrollbar(
    frame: &mut Frame<'_>,
    table: Table<'_>,
    areas: (Rect, Rect),
    table_state: &mut TableState,
    selected_idx: usize,
    item_count: usize,
    slice_offset: Option<usize>,
    chrome: TableChrome,
) -> TableHit {
    let (table_area, scrollbar_area) = areas;
    let border_top = u16::from(chrome.border);
    let chrome_v =
        usize::from(chrome.border) * 2 + usize::from(chrome.header) + usize::from(chrome.footer);
    let visible_rows = usize::from(table_area.height).saturating_sub(chrome_v);
    let data_y0 = table_area
        .y
        .saturating_add(border_top + u16::from(chrome.header));

    if let Some(offset) = slice_offset {
        let local_sel = chrome
            .highlight
            .then(|| selected_idx.checked_sub(offset))
            .flatten()
            .filter(|&rel| rel < visible_rows.max(1));
        *table_state.offset_mut() = 0;
        table_state.select(local_sel);
    } else {
        *table_state.offset_mut() = table_state.offset().min(selected_idx);
        table_state.select(chrome.highlight.then_some(selected_idx));
    }
    frame.render_stateful_widget(table, table_area, table_state);

    if item_count > visible_rows && scrollbar_area.height > border_top + u16::from(chrome.header) {
        let mut sb = ScrollbarState::new(item_count).position(selected_idx);
        let top_pad = border_top + u16::from(chrome.header);
        let bottom_pad = u16::from(chrome.border);
        let sb_rect = Rect::new(
            scrollbar_area.x,
            scrollbar_area.y.saturating_add(top_pad),
            scrollbar_area.width,
            scrollbar_area.height.saturating_sub(top_pad + bottom_pad),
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
        pane: table_area,
        data_y0,
        data_rows: visible_rows,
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
        let empty = if pal.ascii { "." } else { "·" }.repeat(bar_w);
        Line::styled(format!(" {empty}"), pal.dim())
    } else {
        let total = s.total_tokens as f64;
        let parts = [
            (
                s.input_tokens,
                Color::Blue,
                if pal.ascii { "I" } else { "█" },
            ),
            (
                s.cache_read_tokens,
                Color::Green,
                if pal.ascii { "R" } else { "█" },
            ),
            (
                s.cache_write_tokens,
                Color::Yellow,
                if pal.ascii { "W" } else { "█" },
            ),
            (
                s.output_tokens,
                Color::Magenta,
                if pal.ascii { "O" } else { "█" },
            ),
        ];
        let non_zero: Vec<_> = parts.into_iter().filter(|(v, _, _)| *v > 0).collect();
        let mut spans = vec![Span::raw(" ")];
        let mut used = 0usize;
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
            " 0.0%".to_string()
        } else {
            format!("{:5.1}%", (part as f64) * 100.0 / (whole as f64))
        }
    };
    let swatch = if pal.ascii { "*" } else { "■" };
    let branch = if pal.ascii { "`-" } else { "└" };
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

/// Interval between lightweight metadata-only live watch checks on Detail screen.
const LIVE_WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// Debounce window for OS filesystem watcher events on Conversations screen.
const FS_WATCH_DEBOUNCE: Duration = Duration::from_millis(250);
/// Fallback background polling interval if OS filesystem watching is unavailable.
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
                    if let Ok(evt) = res {
                        if is_relevant_conv_fs_event(&evt) {
                            let _ = fs_tx.send(());
                        }
                    }
                })
                .ok();

            let mut watched_any = false;
            if let Some(w) = watcher.as_mut() {
                for (_, root) in &roots {
                    if root.is_dir() && w.watch(root, RecursiveMode::NonRecursive).is_ok() {
                        watched_any = true;
                    }
                    let conv_dir = root.join("conversations");
                    if conv_dir.is_dir() && w.watch(&conv_dir, RecursiveMode::NonRecursive).is_ok()
                    {
                        watched_any = true;
                    }
                }
            }

            if watched_any {
                loop {
                    match fs_rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(()) => {
                            // Trailing debounce to coalesce streaming WAL write bursts.
                            let deadline = Instant::now() + FS_WATCH_DEBOUNCE;
                            while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                                if fs_rx.recv_timeout(rem).is_err() {
                                    break;
                                }
                            }
                            if matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                                break;
                            }
                            let refreshed =
                                list_conversations(&roots, &tz, cache_dir.as_deref(), &pricing);
                            if update_tx.send(refreshed).is_err() {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                                break;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            } else {
                // Graceful fallback if OS watcher cannot be initialized (e.g. inotify limit).
                let mut last_fp = conversations_list_fingerprint(&roots);
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    stop_rx.recv_timeout(FALLBACK_POLL_INTERVAL)
                {
                    let fp = conversations_list_fingerprint(&roots);
                    if fp != last_fp {
                        let refreshed =
                            list_conversations(&roots, &tz, cache_dir.as_deref(), &pricing);
                        if update_tx.send(refreshed).is_err() {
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

type PrefsChangeCallback =
    Box<dyn FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>)>;

struct StatsApp {
    roots: Vec<(&'static str, PathBuf)>,
    daemon_dirs: Vec<PathBuf>,
    cache_dir: Option<PathBuf>,
    current_dir: Option<PathBuf>,
    tz: TimeZoneSpec,
    timezone: String,
    prefs: StatsTuiPrefs,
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

fn ensure_pricing_in<'a>(
    slot: &'a mut Option<PricingCatalog>,
    cache_dir: Option<&Path>,
) -> &'a PricingCatalog {
    let now = crate::sys::time::unix_now_secs();
    slot.get_or_insert_with(|| {
        PricingCatalog::load_effective_with(
            cache_dir,
            SyncMode::BlockingIfStale,
            now,
            DEFAULT_PRICING_TTL_SECS,
            fetch_models_dev_via_curl,
        )
    })
}

impl StatsApp {
    fn new<F>(
        roots: Vec<(&'static str, PathBuf)>,
        opts: &super::StatsOptions<'_>,
        tz: TimeZoneSpec,
        prefs: StatsTuiPrefs,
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
            prefs: StatsTuiPrefs {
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

    fn for_dashboard<F>(
        roots: Vec<(&'static str, PathBuf)>,
        opts: &super::StatsOptions<'_>,
        tz: TimeZoneSpec,
        prefs: StatsTuiPrefs,
        on_prefs_change: F,
        dashboard: DashboardScreen,
    ) -> Self
    where
        F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
    {
        let mut app = Self::new(roots, opts, tz, prefs, on_prefs_change, Screen::Dashboard);
        app.dashboard = Some(dashboard);
        app
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor forwarding TUI screen state"
    )]
    fn for_detail<F>(
        roots: Vec<(&'static str, PathBuf)>,
        opts: &super::StatsOptions<'_>,
        tz: TimeZoneSpec,
        prefs: StatsTuiPrefs,
        on_prefs_change: F,
        pricing: PricingCatalog,
        detail: DetailScreen,
        detail_watch_fp: ConversationWatchFingerprint,
    ) -> Self
    where
        F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
    {
        let mut app = Self::new(roots, opts, tz, prefs, on_prefs_change, Screen::Detail);
        app.pricing = Some(pricing);
        app.detail = Some(detail);
        app.detail_watch_fp = Some(detail_watch_fp);
        app
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor forwarding TUI screen state"
    )]
    fn for_conversations<F>(
        roots: Vec<(&'static str, PathBuf)>,
        opts: &super::StatsOptions<'_>,
        tz: TimeZoneSpec,
        prefs: StatsTuiPrefs,
        on_prefs_change: F,
        current_dir: Option<PathBuf>,
        pricing: PricingCatalog,
        picker: PickerScreen,
    ) -> Self
    where
        F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
    {
        let mut app = Self::new(
            roots,
            opts,
            tz,
            prefs,
            on_prefs_change,
            Screen::Conversations,
        );
        app.current_dir = current_dir;
        app.pricing = Some(pricing);
        app.picker = Some(picker);
        app
    }

    fn ensure_picker_watcher(&mut self) {
        if self.picker_watcher.is_none() && !self.roots.is_empty() {
            let pricing = self.ensure_pricing().clone();
            self.picker_watcher = Some(PickerWatcher::start(
                self.roots.clone(),
                self.tz.clone(),
                self.cache_dir.clone(),
                pricing,
            ));
        }
    }

    fn stop_picker_watcher(&mut self) {
        self.picker_watcher = None;
    }

    fn active_metric(&self) -> StatsMetric {
        self.dashboard
            .as_ref()
            .map_or(self.prefs.metric, DashboardScreen::active_metric)
    }

    fn sync_prefs(&mut self) {
        let mut changed_metric = None;
        let mut changed_turn_sort = None;
        let mut changed_conv_sort = None;

        if let Some(d) = self.dashboard.as_ref() {
            let m = d.active_metric();
            if m != self.prefs.metric {
                self.prefs.metric = m;
                changed_metric = Some(m);
            }
        }
        if let Some(d) = self.detail.as_ref() {
            let ts = d.sort();
            if ts != self.prefs.turn_sort {
                self.prefs.turn_sort = ts;
                changed_turn_sort = Some(ts);
            }
        }
        if let Some(p) = self.picker.as_ref() {
            let cs = p.sort();
            if cs != self.prefs.conv_sort {
                self.prefs.conv_sort = cs;
                changed_conv_sort = Some(cs);
            }
        }
        if (changed_metric.is_some() || changed_turn_sort.is_some() || changed_conv_sort.is_some())
            && self.on_prefs_change.is_some()
        {
            if let Some(cb) = self.on_prefs_change.as_mut() {
                cb(changed_metric, changed_turn_sort, changed_conv_sort);
            }
        }
    }

    fn refresh_detail_watch_fp(&mut self) {
        self.detail_watch_fp = self.detail.as_ref().map(|d| {
            let subs = d.subagent_ids();
            conversation_watch_fingerprint(&self.roots, d.conversation_id(), &subs)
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
                let Some((conv_id, sub_ids)) = self
                    .detail
                    .as_ref()
                    .map(|d| (d.conversation_id().to_string(), d.subagent_ids()))
                else {
                    return false;
                };
                let fp = conversation_watch_fingerprint(&self.roots, &conv_id, &sub_ids);
                if self.detail_watch_fp.as_ref() == Some(&fp) {
                    return false;
                }
                if let Ok((updated, _)) = self.load_conversation_report(&conv_id) {
                    let mut subagents_changed = false;
                    if let Some(d) = self.detail.as_mut() {
                        d.apply_live_report(updated);
                        subagents_changed = d.subagent_ids() != sub_ids;
                    }
                    // Store pre-read `fp` when subagent set is unchanged so a mid-read commit is
                    // caught on the next tick; only re-fingerprint when new subagents appear.
                    if subagents_changed {
                        self.refresh_detail_watch_fp();
                    } else {
                        self.detail_watch_fp = Some(fp);
                    }
                    return true;
                }
                false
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
                self.ensure_picker_watcher();
            }
            Screen::Detail => {
                self.stop_picker_watcher();
                if changed || self.detail_watch_fp.is_none() {
                    self.refresh_detail_watch_fp();
                }
            }
            Screen::Dashboard => {
                self.stop_picker_watcher();
            }
        }
        self.last_watch_check = Instant::now();
    }

    fn ensure_pricing(&mut self) -> &PricingCatalog {
        ensure_pricing_in(&mut self.pricing, self.cache_dir.as_deref())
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
        let now = crate::sys::time::unix_now_secs();
        let metric = self.active_metric();
        let pricing = ensure_pricing_in(&mut self.pricing, self.cache_dir.as_deref());
        let report = collect_conversation_stats_report(
            &self.roots,
            conv_id,
            now,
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

    fn handle_event(&mut self, evt: &Event, term_h: u16, has_back: bool) -> bool {
        match self.screen {
            Screen::Dashboard => {
                let action = match *evt {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        self.dashboard.as_mut().map_or(StatsAction::Quit, |d| {
                            d.handle_key(key.code, key.modifiers, term_h)
                        })
                    }
                    Event::Mouse(mouse) => self
                        .dashboard
                        .as_mut()
                        .map_or(StatsAction::Continue, |d| d.handle_mouse(mouse, term_h)),
                    _ => StatsAction::Continue,
                };
                self.sync_prefs();
                match action {
                    StatsAction::Quit => return true,
                    StatsAction::OpenConversations => self.open_conversations(),
                    StatsAction::Refresh => {
                        if let Some(d) = self.dashboard.as_mut() {
                            d.trigger_refresh(
                                &self.roots,
                                &self.daemon_dirs,
                                self.cache_dir.as_deref(),
                            );
                        }
                    }
                    StatsAction::Continue => {}
                }
            }
            Screen::Conversations => {
                let action = match *evt {
                    Event::Key(key) if key.kind == KeyEventKind::Press => self
                        .picker
                        .as_mut()
                        .map_or(PickerAction::Back, |p| p.handle_key(key)),
                    Event::Mouse(mouse) => self
                        .picker
                        .as_mut()
                        .map_or(PickerAction::Continue, |p| p.handle_mouse(mouse, has_back)),
                    _ => PickerAction::Continue,
                };
                self.sync_prefs();
                match action {
                    PickerAction::Continue => {}
                    PickerAction::Quit => return true,
                    PickerAction::Back => {
                        if self.pop_or_quit() {
                            return true;
                        }
                    }
                    PickerAction::Reload => {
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
                    PickerAction::CopyId(conv_id) => {
                        let outcome = copy_to_clipboard(&conv_id, &mut io::stdout().lock());
                        if let Some(p) = self.picker.as_mut() {
                            p.set_status_msg(format_copy_status(&conv_id, false, outcome));
                        }
                    }
                    PickerAction::Select(conv_id) => self.open_conversation(&conv_id),
                }
            }
            Screen::Detail => {
                let action = match *evt {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        self.detail.as_mut().map_or(DetailAction::Quit, |d| {
                            d.handle_key(key.code, key.modifiers, has_back)
                        })
                    }
                    Event::Mouse(mouse) => self
                        .detail
                        .as_mut()
                        .map_or(DetailAction::Continue, |d| d.handle_mouse(mouse, has_back)),
                    _ => DetailAction::Continue,
                };
                self.sync_prefs();
                match action {
                    DetailAction::Continue => {}
                    DetailAction::Quit => return true,
                    DetailAction::Back => {
                        if self.pop_or_quit() {
                            return true;
                        }
                    }
                    DetailAction::OpenConversations => self.open_conversations(),
                    DetailAction::CopyId { id, is_subagent } => {
                        let outcome = copy_to_clipboard(&id, &mut io::stdout().lock());
                        if let Some(d) = self.detail.as_mut() {
                            d.set_status_msg(format_copy_status(&id, is_subagent, outcome));
                        }
                    }
                    DetailAction::Refresh => {
                        if let Some(conv_id) = self
                            .detail
                            .as_ref()
                            .map(|d| d.conversation_id().to_string())
                        {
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
            }
        }
        false
    }

    fn run(mut self, pal: &Palette) -> io::Result<StatsTuiPrefs> {
        let (guard, mut terminal) = enter_tui()?;
        self.transition_to(self.screen);
        let mut dirty = true;
        let mut was_scanning = false;

        'main: loop {
            let scanning = self
                .dashboard
                .as_mut()
                .is_some_and(DashboardScreen::poll_scan);
            if scanning || was_scanning {
                dirty = true;
            }
            was_scanning = scanning;
            if self.poll_live_watch() {
                dirty = true;
            }
            let has_back = self.back_screen().is_some();

            if dirty {
                terminal.draw(|frame| match self.screen {
                    Screen::Dashboard => {
                        if let Some(dash) = self.dashboard.as_mut() {
                            dash.draw(frame, pal);
                        }
                    }
                    Screen::Conversations => {
                        if let Some(picker) = self.picker.as_mut() {
                            picker.draw(frame, frame.area(), &self.timezone, has_back, pal);
                        }
                    }
                    Screen::Detail => {
                        if let Some(detail) = self.detail.as_mut() {
                            detail.draw(frame, has_back, pal);
                        }
                    }
                })?;
                dirty = false;
            }

            // Poll during background dashboard scans or active live-watch screens;
            // block at 0% CPU when Dashboard is idle.
            if scanning {
                if !event::poll(Duration::from_millis(50))? {
                    continue;
                }
            } else if self.screen == Screen::Conversations {
                // Background OS FS watcher delivers updates via channel; short poll wakes
                // promptly without running any filesystem syscalls on the UI thread.
                if !event::poll(Duration::from_millis(100))? {
                    continue;
                }
            } else if self.screen == Screen::Detail {
                let wait = LIVE_WATCH_INTERVAL
                    .saturating_sub(self.last_watch_check.elapsed())
                    .max(Duration::from_millis(20));
                if !event::poll(wait)? {
                    continue;
                }
            }

            // Read first event; drain no-op events and coalesce rapid scroll-wheel bursts
            // on the same screen into a single frame, while always rendering screen transitions.
            let prev_screen = self.screen;
            let mut evt = event::read()?;
            loop {
                if !is_noop_event(&evt) {
                    let is_scroll = matches!(
                        evt,
                        Event::Mouse(m)
                            if matches!(
                                m.kind,
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            )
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
    if outcome.native_backend.is_none() {
        format!("Copied {kind}{id} (OSC 52)")
    } else {
        format!("Copied {kind}{id}")
    }
}

fn require_tty(msg: &'static str) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, msg));
    }
    Ok(())
}

/// Launches the interactive `agy-statusline stats` TUI dashboard and returns the final preferences.
pub fn run_stats_tui<F>(
    roots: Vec<(&'static str, PathBuf)>,
    opts: &super::StatsOptions<'_>,
    prefs: StatsTuiPrefs,
    on_prefs_change: F,
) -> io::Result<StatsTuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    require_tty("interactive stats requires a TTY (use --plain or --json)")?;
    let tz = TimeZoneSpec::local();
    let dashboard = DashboardScreen::new(
        &roots,
        opts.daemon_dirs,
        opts.cache_dir,
        opts.days,
        opts.metric,
        opts.now_unix_secs,
    );
    let pal = Palette {
        no_color: opts.no_color,
        ascii: opts.ascii,
    };
    StatsApp::for_dashboard(roots, opts, tz, prefs, on_prefs_change, dashboard).run(&pal)
}

/// Launches the interactive single-conversation stats TUI (`agy-statusline stats <CONVERSATION_ID>`).
pub fn run_conversation_stats_tui<F>(
    roots: &[(&'static str, PathBuf)],
    conversation_query: &str,
    opts: &super::StatsOptions<'_>,
    prefs: StatsTuiPrefs,
    on_prefs_change: F,
) -> io::Result<StatsTuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    require_tty("interactive stats requires a TTY (use --plain, --all, or --json)")?;
    // Load synchronously before entering alternate screen so invalid/missing IDs
    // return a clean stderr error without flashing the terminal.
    let pricing = PricingCatalog::load_effective_with(
        opts.cache_dir,
        SyncMode::BlockingIfStale,
        opts.now_unix_secs,
        DEFAULT_PRICING_TTL_SECS,
        fetch_models_dev_via_curl,
    );
    let tz = TimeZoneSpec::local();
    let report = collect_conversation_stats_report(
        roots,
        conversation_query,
        opts.now_unix_secs,
        &tz,
        &pricing,
        opts.metric,
    )?;
    let detail = DetailScreen::new(report, prefs.turn_sort);
    let sub_ids = detail.subagent_ids();
    let detail_fp = conversation_watch_fingerprint(roots, detail.conversation_id(), &sub_ids);
    let pal = Palette {
        no_color: opts.no_color,
        ascii: opts.ascii,
    };
    StatsApp::for_detail(
        roots.to_vec(),
        opts,
        tz,
        prefs,
        on_prefs_change,
        pricing,
        detail,
        detail_fp,
    )
    .run(&pal)
}

/// Launches the full-screen historical conversation picker TUI (`agy-statusline conversations`).
pub fn run_conversations_tui<F>(
    roots: &[(&'static str, PathBuf)],
    view: &ConversationsViewOptions<'_>,
    opts: &super::StatsOptions<'_>,
    prefs: StatsTuiPrefs,
    on_prefs_change: F,
) -> io::Result<StatsTuiPrefs>
where
    F: FnMut(Option<StatsMetric>, Option<TurnSort>, Option<ConversationSort>) + 'static,
{
    require_tty("interactive conversations requires a TTY (use --plain or --json)")?;
    let pricing = PricingCatalog::load_effective_with(
        opts.cache_dir,
        SyncMode::BlockingIfStale,
        opts.now_unix_secs,
        DEFAULT_PRICING_TTL_SECS,
        fetch_models_dev_via_curl,
    );
    let tz = TimeZoneSpec::local();
    let items = list_conversations(roots, &tz, opts.cache_dir, &pricing);
    let pal = Palette {
        no_color: opts.no_color,
        ascii: opts.ascii,
    };
    let picker = PickerScreen::new(items, None, view, prefs.conv_sort);
    StatsApp::for_conversations(
        roots.to_vec(),
        opts,
        tz,
        prefs,
        on_prefs_change,
        view.current_dir.map(Path::to_path_buf),
        pricing,
        picker,
    )
    .run(&pal)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::rc::Rc;

    use crossterm::event::{KeyCode, KeyModifiers};
    use rusqlite::Connection;

    use super::*;
    use crate::agy::protobuf::encode_step_meta_blob;
    use crate::stats::metric::{ConversationSortField, SortDir, TurnSortField};
    use crate::stats::test_helpers::build_gen_blob;

    fn test_app(origin: Screen) -> StatsApp {
        StatsApp {
            roots: Vec::new(),
            daemon_dirs: Vec::new(),
            cache_dir: None,
            current_dir: None,
            tz: TimeZoneSpec::utc(),
            timezone: "UTC".to_string(),
            prefs: StatsTuiPrefs::default(),
            on_prefs_change: None,
            pricing: Some(PricingCatalog::load_effective_with(
                None,
                SyncMode::Offline,
                1_795_500_100,
                DEFAULT_PRICING_TTL_SECS,
                |_| unreachable!(),
            )),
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

    #[test]
    fn navigation_stack_handles_all_three_entries_and_detail_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cli");
        let conv_dir = root.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let id_a = "11111111-1111-4111-8111-111111111111";
        let conn = Connection::open(conv_dir.join(format!("{id_a}.db"))).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        drop(conn);

        // Entry 1: Dashboard -> Conversations -> Detail -> back -> back -> quit.
        let mut app = test_app(Screen::Dashboard);
        app.roots = vec![("cli", root.clone())];
        assert_eq!(app.back_screen(), None, "Dashboard origin has no back");
        app.open_conversations();
        assert_eq!(app.screen, Screen::Conversations, "opened picker");
        assert_eq!(
            app.back_screen(),
            Some(Screen::Dashboard),
            "picker returns to Dashboard"
        );
        app.open_conversation(id_a);
        assert_eq!(app.screen, Screen::Detail, "opened conversation detail");
        assert_eq!(
            app.back_screen(),
            Some(Screen::Conversations),
            "detail returns to Conversations"
        );
        assert!(!app.pop_or_quit(), "first back pops to Conversations");
        assert_eq!(app.screen, Screen::Conversations, "back on Conversations");
        assert!(!app.pop_or_quit(), "second back pops to Dashboard");
        assert_eq!(app.screen, Screen::Dashboard, "back on Dashboard");
        assert!(app.pop_or_quit(), "back at root quits");

        // Entry 2: Conversations -> Detail -> back -> quit.
        let mut conv = test_app(Screen::Conversations);
        conv.roots = vec![("cli", root.clone())];
        assert_eq!(conv.back_screen(), None, "Conversations origin has no back");
        conv.open_conversation(id_a);
        assert_eq!(conv.screen, Screen::Detail, "opened detail from picker");
        assert_eq!(
            conv.back_screen(),
            Some(Screen::Conversations),
            "detail returns to picker"
        );
        assert!(!conv.pop_or_quit(), "first back pops to Conversations");
        assert_eq!(conv.screen, Screen::Conversations, "back on Conversations");
        assert!(conv.pop_or_quit(), "second back quits");

        // Entry 3 (H4 regression): Detail -> Conversations -> open -> back -> back -> Detail -> quit.
        let mut det = test_app(Screen::Detail);
        det.roots = vec![("cli", root)];
        assert_eq!(det.back_screen(), None, "Detail origin has no back");
        det.open_conversations();
        assert_eq!(
            det.screen,
            Screen::Conversations,
            "opened picker from Detail"
        );
        assert_eq!(
            det.back_screen(),
            Some(Screen::Detail),
            "picker remembers Detail origin"
        );
        det.open_conversation(id_a);
        assert_eq!(det.screen, Screen::Detail, "opened selected conversation");
        assert_eq!(
            det.back_screen(),
            Some(Screen::Conversations),
            "selected Detail returns to Conversations"
        );
        assert!(!det.pop_or_quit(), "first back pops to Conversations");
        assert_eq!(det.screen, Screen::Conversations, "back on Conversations");
        assert_eq!(
            det.back_screen(),
            Some(Screen::Detail),
            "Conversations still returns to original Detail instead of quitting"
        );
        assert!(!det.pop_or_quit(), "second back pops to Detail");
        assert_eq!(det.screen, Screen::Detail, "returned to Detail");
        assert!(det.pop_or_quit(), "third back quits from origin");

        // Pressing `c` on Detail after opening from Conversations collapses back without ping-pong.
        det.open_conversations();
        det.open_conversation(id_a);
        det.open_conversations();
        assert_eq!(
            det.screen,
            Screen::Conversations,
            "collapsed back to picker"
        );
        assert!(!det.pop_or_quit(), "back returns to Detail origin");
        assert_eq!(det.screen, Screen::Detail, "back at Detail origin");
        assert!(det.pop_or_quit(), "origin quits cleanly without ping-pong");
    }

    #[test]
    fn live_watch_reloads_new_turns_and_persists_remembered_sort_across_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cli");
        let conv_dir = root.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let id_a = "11111111-1111-4111-8111-111111111111";
        let id_b = "22222222-2222-4222-8222-222222222222";
        let db_a = conv_dir.join(format!("{id_a}.db"));
        let conn_a = Connection::open(&db_a).unwrap();
        conn_a
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
                 CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        conn_a
            .execute(
                "INSERT INTO steps (idx, metadata) VALUES (1, ?1)",
                [encode_step_meta_blob(1_795_500_000)],
            )
            .unwrap();
        conn_a
            .execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
                [build_gen_blob(
                    Some(1),
                    1526,
                    "model-alpha",
                    "Model Alpha",
                    1_000,
                    4_000,
                    500,
                    100,
                    5,
                    800,
                    Some(0.10),
                )],
            )
            .unwrap();

        let saved = Rc::new(RefCell::new(Vec::new()));
        let saved_cb = Rc::clone(&saved);

        let mut app = test_app(Screen::Conversations);
        app.roots = vec![("cli", root)];
        app.pricing = Some(PricingCatalog::load_effective_with(
            None,
            SyncMode::Offline,
            1_795_500_100,
            DEFAULT_PRICING_TTL_SECS,
            |_| unreachable!(),
        ));
        app.on_prefs_change = Some(Box::new(move |m, ts, cs| {
            saved_cb.borrow_mut().push((m, ts, cs));
        }));

        // Open Conversations list -> open conversation A -> change sort -> saved & remembered.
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

        // Write a second turn to conversation A (in WAL mode) and trigger live watch check.
        conn_a
            .execute(
                "INSERT INTO steps (idx, metadata) VALUES (2, ?1)",
                [encode_step_meta_blob(1_795_500_060)],
            )
            .unwrap();
        conn_a
            .execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
                [build_gen_blob(
                    Some(2),
                    1526,
                    "model-alpha",
                    "Model Alpha",
                    2_000,
                    8_000,
                    600,
                    120,
                    6,
                    900,
                    Some(0.20),
                )],
            )
            .unwrap();
        app.last_watch_check = Instant::now()
            .checked_sub(LIVE_WATCH_INTERVAL + Duration::from_millis(10))
            .expect("monotonic clock elapsed past LIVE_WATCH_INTERVAL");
        app.poll_live_watch();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| {
                app.detail.as_mut().unwrap().draw(
                    frame,
                    true,
                    &Palette {
                        no_color: true,
                        ascii: false,
                    },
                );
            })
            .unwrap();
        let detail_buf: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(detail_buf.contains("1. Turns (2 · # ↓)"), "{detail_buf}");

        // Back to Conversations, add conversation B on disk, live watch picks it up automatically.
        assert!(!app.pop_or_quit());
        assert_eq!(app.screen, Screen::Conversations);
        let conn_b = Connection::open(conv_dir.join(format!("{id_b}.db"))).unwrap();
        conn_b
            .execute_batch(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
                 CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        drop(conn_b);
        app.last_watch_check = Instant::now()
            .checked_sub(LIVE_WATCH_INTERVAL + Duration::from_millis(10))
            .expect("monotonic clock elapsed past LIVE_WATCH_INTERVAL");
        app.poll_live_watch();

        // Opening conversation B inherits the remembered `turn_sort` (`# ↓`).
        app.open_conversation(id_b);
        assert_eq!(app.detail.as_ref().unwrap().sort(), expected_turn_sort);

        // Changing picker sort triggers persistence callback for `conv_sort`.
        assert!(!app.pop_or_quit());
        app.picker
            .as_mut()
            .unwrap()
            .handle_key(crossterm::event::KeyEvent::new(
                KeyCode::Char('S'),
                KeyModifiers::NONE,
            ));
        app.sync_prefs();
        assert_eq!(
            saved.borrow().last(),
            Some(&(
                None,
                None,
                Some(ConversationSort {
                    field: ConversationSortField::Modified,
                    dir: SortDir::Asc,
                }),
            ))
        );
    }
}
