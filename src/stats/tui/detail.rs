//! Single-conversation interactive turn inspector (`agy-statusline stats <CONVERSATION_ID>`).

use std::cmp::Ordering;
use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{
    compute_header_hits, render_footer_bar, render_table_with_scrollbar, right_cell,
    sort_header_cell, token_breakdown_lines, ClickRegions, HeaderHits, Palette, SpanBar,
    TableChrome, TableHit,
};
use crate::agy::db::compute_median;
use crate::stats::metric::{
    format_pct, format_usd_short, SortDir, TurnSort, TurnSortField, UsageCounters,
};
use crate::stats::pricing::round_usd_6;
use crate::stats::render::{
    format_retry_compact, format_subagent_short_label, format_time_span, format_ttft_compact,
    format_turn_time,
};
use crate::stats::{
    mid_session_miss_flags, ConversationStatsReport, ConversationTurnStats, PeriodSummary,
    UsageDelta,
};
use crate::sys::fmt::{format_tokens_string as fmt_tok, truncate_to_width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RightTab {
    Models,
    Subagents,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailPane {
    Turns,
    Breakdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DetailAction {
    Continue,
    Refresh,
    OpenConversations,
    CopyId { id: String, is_subagent: bool },
    Back,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailClick {
    ToggleSortDir,
    CycleSortField,
    ToggleMisses,
    ClearModelFilter,
    ClearSubagentFilter,
    ClearAllFilters,
    ToggleRightTab,
    TogglePane,
    OpenConversations,
    CopyId,
    Refresh,
    Back,
    Quit,
}

struct DetailView {
    turn_indices: Vec<usize>,
    summary: PeriodSummary,
    median_tok_per_sec: Option<f64>,
    median_ttft_secs: Option<f64>,
    peak_context_tokens: Option<u64>,
    multi_day: bool,
    show_cost: bool,
    show_model_col: bool,
    subagent_short_labels: HashMap<String, String>,
}

fn turn_prompt_context(t: &ConversationTurnStats) -> u64 {
    t.input_tokens
        .saturating_add(t.cache_read_tokens)
        .saturating_add(t.cache_write_tokens)
}

/// Compares optional floats with `None` always placed last regardless of direction.
fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.total_cmp(&vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Compares optional strings with `None` always placed last regardless of direction.
fn cmp_opt_str(a: Option<&str>, b: Option<&str>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.cmp(vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_turns(ta: &ConversationTurnStats, tb: &ConversationTurnStats, sort: TurnSort) -> Ordering {
    let ord = match sort.field {
        TurnSortField::Turn => sort.dir.apply(ta.index.cmp(&tb.index)),
        TurnSortField::Time => cmp_opt_str(
            ta.timestamp_local.as_deref(),
            tb.timestamp_local.as_deref(),
            sort.dir,
        ),
        TurnSortField::Model => sort.dir.apply(
            ta.model
                .to_ascii_lowercase()
                .cmp(&tb.model.to_ascii_lowercase()),
        ),
        TurnSortField::Context => sort
            .dir
            .apply(turn_prompt_context(ta).cmp(&turn_prompt_context(tb))),
        TurnSortField::Input => sort.dir.apply(ta.input_tokens.cmp(&tb.input_tokens)),
        TurnSortField::Cache => {
            let ca = ta.cache_read_tokens.saturating_add(ta.cache_write_tokens);
            let cb = tb.cache_read_tokens.saturating_add(tb.cache_write_tokens);
            sort.dir.apply(ca.cmp(&cb))
        }
        TurnSortField::Output => sort.dir.apply(ta.output_tokens.cmp(&tb.output_tokens)),
        TurnSortField::CacheHit => cmp_opt_f64(ta.cache_hit_pct, tb.cache_hit_pct, sort.dir),
        TurnSortField::Speed => cmp_opt_f64(ta.tok_per_sec, tb.tok_per_sec, sort.dir),
        TurnSortField::Ttft => cmp_opt_f64(ta.ttft_secs, tb.ttft_secs, sort.dir),
        TurnSortField::Cost => cmp_opt_f64(ta.priced_usd, tb.priced_usd, sort.dir),
    };
    ord.then_with(|| ta.index.cmp(&tb.index))
}

pub(super) struct DetailScreen {
    report: ConversationStatsReport,
    sort: TurnSort,
    right_tab: RightTab,
    active_pane: DetailPane,
    misses_only: bool,
    model_filter: Option<String>,
    subagent_filter: Option<String>,
    turn_idx: usize,
    breakdown_idx: usize,
    status_msg: Option<String>,
    view: DetailView,
    turns_table: TableState,
    breakdown_table: TableState,
    header_hits: ClickRegions<DetailClick>,
    kpi_hits: ClickRegions<DetailClick>,
    footer_hits: ClickRegions<DetailClick>,
    turns_hit: TableHit,
    turns_header_hits: HeaderHits<TurnCol>,
    breakdown_hit: TableHit,
}

impl DetailScreen {
    pub(super) fn new(report: ConversationStatsReport, sort: TurnSort) -> Self {
        let right_tab = if report.models.len() <= 1 && !report.subagents.is_empty() {
            RightTab::Subagents
        } else {
            RightTab::Models
        };
        let mut screen = Self {
            view: DetailView {
                turn_indices: Vec::new(),
                summary: PeriodSummary::default(),
                median_tok_per_sec: None,
                median_ttft_secs: None,
                peak_context_tokens: None,
                multi_day: false,
                show_cost: false,
                show_model_col: false,
                subagent_short_labels: HashMap::new(),
            },
            report,
            sort,
            right_tab,
            active_pane: DetailPane::Turns,
            misses_only: false,
            model_filter: None,
            subagent_filter: None,
            turn_idx: 0,
            breakdown_idx: 0,
            status_msg: None,
            turns_table: TableState::default(),
            breakdown_table: TableState::default(),
            header_hits: ClickRegions::default(),
            kpi_hits: ClickRegions::default(),
            footer_hits: ClickRegions::default(),
            turns_hit: TableHit::default(),
            turns_header_hits: HeaderHits::default(),
            breakdown_hit: TableHit::default(),
        };
        screen.recompute_view();
        screen
    }

    pub(super) fn conversation_id(&self) -> &str {
        &self.report.conversation_id
    }

    pub(super) fn subagent_ids(&self) -> Vec<String> {
        self.report
            .subagents
            .iter()
            .map(|s| s.conversation_id.clone())
            .collect()
    }

    pub(super) fn sort(&self) -> TurnSort {
        self.sort
    }

    pub(super) fn set_status_msg(&mut self, msg: impl Into<String>) {
        self.status_msg = Some(msg.into());
    }

    /// Replaces the report from a live watch tick or manual refresh while preserving
    /// the selected turn (or following the tail in default `# ↑` mode when new turns arrive).
    pub(super) fn apply_live_report(&mut self, report: ConversationStatsReport) {
        let selected_turn_key = self.view.turn_indices.get(self.turn_idx).map(|&raw_idx| {
            let t = &self.report.turns[raw_idx];
            (t.conversation_id.clone(), t.index)
        });
        let was_at_tail_asc = self.sort == TurnSort::default()
            && !self.view.turn_indices.is_empty()
            && self.turn_idx + 1 == self.view.turn_indices.len();
        let old_turn_count = self.report.turns.len();
        let selected_model = (self.right_tab == RightTab::Models)
            .then(|| {
                self.report
                    .models
                    .get(self.breakdown_idx)
                    .map(|m| m.model.clone())
            })
            .flatten();
        let selected_sub = (self.right_tab == RightTab::Subagents)
            .then(|| {
                self.report
                    .subagents
                    .get(self.breakdown_idx)
                    .map(|s| s.conversation_id.clone())
            })
            .flatten();

        self.report = report;
        self.recompute_view();

        if was_at_tail_asc
            && self.report.turns.len() > old_turn_count
            && !self.view.turn_indices.is_empty()
        {
            self.turn_idx = self.view.turn_indices.len() - 1;
        } else if let Some((cid, idx)) = selected_turn_key {
            if let Some(pos) = self.view.turn_indices.iter().position(|&raw_idx| {
                let t = &self.report.turns[raw_idx];
                t.index == idx && t.conversation_id == cid
            }) {
                self.turn_idx = pos;
            }
        }

        if let Some(model) = selected_model {
            if let Some(pos) = self.report.models.iter().position(|m| m.model == model) {
                self.breakdown_idx = pos;
            }
        } else if let Some(sub_id) = selected_sub {
            if let Some(pos) = self
                .report
                .subagents
                .iter()
                .position(|s| s.conversation_id == sub_id)
            {
                self.breakdown_idx = pos;
            }
        }
    }

    fn cycle_sort_field(&mut self) {
        let fields: Vec<TurnSortField> = if !self.turns_header_hits.cols.is_empty() {
            self.turns_header_hits
                .cols
                .iter()
                .map(|c| c.col.sort_field())
                .collect()
        } else {
            let mut all = vec![
                TurnSortField::Turn,
                TurnSortField::Time,
                TurnSortField::Model,
                TurnSortField::Context,
                TurnSortField::Input,
                TurnSortField::Cache,
                TurnSortField::Output,
                TurnSortField::CacheHit,
                TurnSortField::Speed,
                TurnSortField::Ttft,
                TurnSortField::Cost,
            ];
            if !self.view.show_model_col {
                all.retain(|&f| f != TurnSortField::Model);
            }
            if !self.view.show_cost {
                all.retain(|&f| f != TurnSortField::Cost);
            }
            all
        };
        let next_field = fields
            .iter()
            .position(|&f| f == self.sort.field)
            .map_or(TurnSortField::Turn, |idx| fields[(idx + 1) % fields.len()]);
        self.sort = TurnSort {
            field: next_field,
            dir: next_field.default_dir(),
        };
        self.turn_idx = 0;
        self.recompute_view();
    }

    fn click_sort_field(&mut self, field: TurnSortField) {
        self.sort = self.sort.click(field);
        self.turn_idx = 0;
        self.recompute_view();
    }

    fn has_active_filters(&self) -> bool {
        self.misses_only || self.model_filter.is_some() || self.subagent_filter.is_some()
    }

    fn clear_filters(&mut self) {
        self.misses_only = false;
        self.model_filter = None;
        self.subagent_filter = None;
        self.turn_idx = 0;
        self.recompute_view();
    }

    fn toggle_right_tab(&mut self) {
        if !self.report.subagents.is_empty() {
            self.right_tab = match self.right_tab {
                RightTab::Models => RightTab::Subagents,
                RightTab::Subagents => RightTab::Models,
            };
            self.breakdown_idx = 0;
        }
    }

    fn toggle_active_pane(&mut self) {
        self.active_pane = match self.active_pane {
            DetailPane::Turns => DetailPane::Breakdown,
            DetailPane::Breakdown => DetailPane::Turns,
        };
    }

    fn breakdown_len(&self) -> usize {
        match self.right_tab {
            RightTab::Models => self.report.models.len(),
            RightTab::Subagents => self.report.subagents.len(),
        }
    }

    fn recompute_view(&mut self) {
        let miss_flags = mid_session_miss_flags(&self.report.turns);
        let mut turn_indices: Vec<usize> = self
            .report
            .turns
            .iter()
            .enumerate()
            .filter(|(idx, _)| !self.misses_only || miss_flags[*idx])
            .filter(|(_, t)| self.model_filter.as_deref().is_none_or(|m| t.model == m))
            .filter(|(_, t)| {
                self.subagent_filter
                    .as_deref()
                    .is_none_or(|id| t.conversation_id == id)
            })
            .map(|(idx, _)| idx)
            .collect();

        turn_indices
            .sort_by(|&a, &b| cmp_turns(&self.report.turns[a], &self.report.turns[b], self.sort));

        let mut summary = PeriodSummary::default();
        let mut speeds = Vec::new();
        let mut ttfts = Vec::new();
        let mut peak_ctx: Option<u64> = None;

        for &idx in &turn_indices {
            let t = &self.report.turns[idx];
            summary.record_usage(UsageDelta {
                input_tokens: t.input_tokens,
                cache_read_tokens: t.cache_read_tokens,
                cache_write_tokens: t.cache_write_tokens,
                output_tokens: t.output_tokens,
                thinking_tokens: t.thinking_tokens,
                total_tokens: t.total_tokens,
                cost_usd: t.priced_usd,
            });
            if let Some(spd) = t.tok_per_sec {
                speeds.push(spd);
            }
            if let Some(ttft) = t.ttft_secs {
                ttfts.push(ttft);
            }
            let ctx = turn_prompt_context(t);
            if ctx > 0 {
                peak_ctx = Some(peak_ctx.map_or(ctx, |p| p.max(ctx)));
            }
        }
        summary.priced_usd = round_usd_6(summary.priced_usd);

        let multi_day = match (
            self.report
                .first_turn_local
                .as_deref()
                .and_then(|s| s.get(..10)),
            self.report
                .last_turn_local
                .as_deref()
                .and_then(|s| s.get(..10)),
        ) {
            (Some(a), Some(b)) => a != b,
            _ => false,
        };

        let subagent_short_labels = self
            .report
            .subagents
            .iter()
            .map(|sub| {
                (
                    sub.conversation_id.clone(),
                    format_subagent_short_label(&sub.conversation_id, sub.agent_name.as_deref()),
                )
            })
            .collect();

        self.view = DetailView {
            turn_indices,
            summary,
            median_tok_per_sec: compute_median(&speeds),
            median_ttft_secs: compute_median(&ttfts),
            peak_context_tokens: peak_ctx,
            multi_day,
            show_cost: self.report.totals.priced_requests > 0,
            show_model_col: self.report.models.len() > 1 || !self.report.subagents.is_empty(),
            subagent_short_labels,
        };

        if self.view.turn_indices.is_empty() {
            self.turn_idx = 0;
        } else if self.turn_idx >= self.view.turn_indices.len() {
            self.turn_idx = self.view.turn_indices.len() - 1;
        }
        let bd_len = self.breakdown_len();
        if bd_len == 0 {
            self.breakdown_idx = 0;
        } else if self.breakdown_idx >= bd_len {
            self.breakdown_idx = bd_len - 1;
        }
    }

    fn toggle_breakdown_filter(&mut self) {
        match self.right_tab {
            RightTab::Models => {
                if let Some(m) = self.report.models.get(self.breakdown_idx) {
                    self.model_filter = (self.model_filter.as_deref() != Some(m.model.as_str()))
                        .then(|| m.model.clone());
                    self.turn_idx = 0;
                }
            }
            RightTab::Subagents => {
                if let Some(sub) = self.report.subagents.get(self.breakdown_idx) {
                    self.subagent_filter = (self.subagent_filter.as_deref()
                        != Some(sub.conversation_id.as_str()))
                    .then(|| sub.conversation_id.clone());
                    self.turn_idx = 0;
                }
            }
        }
        self.recompute_view();
    }

    fn copy_target(&self) -> (String, bool) {
        if self.active_pane == DetailPane::Breakdown && self.right_tab == RightTab::Subagents {
            if let Some(sub) = self.report.subagents.get(self.breakdown_idx) {
                return (sub.conversation_id.clone(), true);
            }
        }
        (self.report.conversation_id.clone(), false)
    }

    pub(super) fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        has_back: bool,
    ) -> DetailAction {
        self.status_msg = None;

        if modifiers.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')) {
            return DetailAction::Quit;
        }

        let page_size = self.turns_hit.data_rows.max(5);
        let active_len = match self.active_pane {
            DetailPane::Turns => self.view.turn_indices.len(),
            DetailPane::Breakdown => self.breakdown_len(),
        };
        let active_idx = match self.active_pane {
            DetailPane::Turns => &mut self.turn_idx,
            DetailPane::Breakdown => &mut self.breakdown_idx,
        };

        match code {
            KeyCode::Char('q') => return DetailAction::Quit,
            KeyCode::Char('b') if has_back => return DetailAction::Back,
            KeyCode::Char('c') => return DetailAction::OpenConversations,
            KeyCode::Char('y') => {
                let (id, is_subagent) = self.copy_target();
                return DetailAction::CopyId { id, is_subagent };
            }
            KeyCode::Char('r') => return DetailAction::Refresh,
            KeyCode::Esc => {
                if self.has_active_filters() {
                    self.clear_filters();
                } else {
                    return if has_back {
                        DetailAction::Back
                    } else {
                        DetailAction::Quit
                    };
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.toggle_active_pane(),
            KeyCode::Char('s') => self.cycle_sort_field(),
            KeyCode::Char('S') => {
                self.sort = self.sort.toggle_dir();
                self.turn_idx = 0;
                self.recompute_view();
            }
            KeyCode::Char('m') => {
                self.misses_only = !self.misses_only;
                self.turn_idx = 0;
                self.recompute_view();
            }
            KeyCode::Char('v') => self.toggle_right_tab(),
            KeyCode::Enter if self.active_pane == DetailPane::Breakdown => {
                self.toggle_breakdown_filter();
            }
            KeyCode::Up | KeyCode::Char('k') => *active_idx = active_idx.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') if active_len > 0 => {
                *active_idx = (*active_idx + 1).min(active_len - 1);
            }
            KeyCode::PageUp => *active_idx = active_idx.saturating_sub(page_size),
            KeyCode::PageDown if active_len > 0 => {
                *active_idx = (*active_idx + page_size).min(active_len - 1);
            }
            KeyCode::Home | KeyCode::Char('g') => *active_idx = 0,
            KeyCode::End | KeyCode::Char('G') if active_len > 0 => *active_idx = active_len - 1,
            _ => {}
        }
        DetailAction::Continue
    }

    fn apply_click(&mut self, click: DetailClick, has_back: bool) -> DetailAction {
        match click {
            DetailClick::ToggleSortDir => {
                self.sort = self.sort.toggle_dir();
                self.turn_idx = 0;
                self.recompute_view();
            }
            DetailClick::CycleSortField => self.cycle_sort_field(),
            DetailClick::ToggleMisses => {
                self.misses_only = !self.misses_only;
                self.turn_idx = 0;
                self.recompute_view();
            }
            DetailClick::ClearModelFilter => {
                self.model_filter = None;
                self.turn_idx = 0;
                self.recompute_view();
            }
            DetailClick::ClearSubagentFilter => {
                self.subagent_filter = None;
                self.turn_idx = 0;
                self.recompute_view();
            }
            DetailClick::ClearAllFilters => self.clear_filters(),
            DetailClick::ToggleRightTab => self.toggle_right_tab(),
            DetailClick::TogglePane => self.toggle_active_pane(),
            DetailClick::OpenConversations => return DetailAction::OpenConversations,
            DetailClick::CopyId => {
                let (id, is_subagent) = self.copy_target();
                return DetailAction::CopyId { id, is_subagent };
            }
            DetailClick::Refresh => return DetailAction::Refresh,
            DetailClick::Back if has_back => return DetailAction::Back,
            DetailClick::Back => {}
            DetailClick::Quit => return DetailAction::Quit,
        }
        DetailAction::Continue
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, has_back: bool) -> DetailAction {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.status_msg = None;
                if self.breakdown_hit.contains(pos) {
                    self.active_pane = DetailPane::Breakdown;
                    self.breakdown_idx = self.breakdown_idx.saturating_sub(1);
                } else {
                    self.active_pane = DetailPane::Turns;
                    self.turn_idx = self.turn_idx.saturating_sub(3);
                }
            }
            MouseEventKind::ScrollDown => {
                self.status_msg = None;
                if self.breakdown_hit.contains(pos) {
                    self.active_pane = DetailPane::Breakdown;
                    let len = self.breakdown_len();
                    if len > 0 {
                        self.breakdown_idx = (self.breakdown_idx + 1).min(len - 1);
                    }
                } else {
                    self.active_pane = DetailPane::Turns;
                    let len = self.view.turn_indices.len();
                    if len > 0 {
                        self.turn_idx = (self.turn_idx + 3).min(len - 1);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.header_hits.hit(pos) == Some(DetailClick::ToggleSortDir) {
                    self.status_msg = None;
                    self.cycle_sort_field();
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_msg = None;
                if let Some(click) = self
                    .header_hits
                    .hit(pos)
                    .or_else(|| self.kpi_hits.hit(pos))
                    .or_else(|| self.footer_hits.hit(pos))
                {
                    return self.apply_click(click, has_back);
                }
                if self.turns_hit.contains(pos) {
                    self.active_pane = DetailPane::Turns;
                    if let Some(col) = self.turns_header_hits.col_at(pos) {
                        self.click_sort_field(col.sort_field());
                    } else if let Some(target) = self.turns_hit.row_at(
                        pos,
                        self.turns_table.offset(),
                        self.view.turn_indices.len(),
                    ) {
                        self.turn_idx = target;
                    }
                } else if self.breakdown_hit.contains(pos) {
                    if mouse.row == self.breakdown_hit.pane.y && !self.report.subagents.is_empty() {
                        self.toggle_right_tab();
                    } else {
                        let was_active = self.active_pane == DetailPane::Breakdown;
                        self.active_pane = DetailPane::Breakdown;
                        if let Some(target) = self.breakdown_hit.row_at(
                            pos,
                            self.breakdown_table.offset(),
                            self.breakdown_len(),
                        ) {
                            if was_active && self.breakdown_idx == target {
                                self.toggle_breakdown_filter();
                            } else {
                                self.breakdown_idx = target;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        DetailAction::Continue
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, has_back: bool, pal: &Palette) {
        let area = frame.area();
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Min(8),
                Constraint::Length(1),
            ])
            .split(area);

        self.header_hits = self.draw_header(frame, root[0], pal);
        self.kpi_hits = self.draw_kpi_strip(frame, root[1], pal);

        let body = root[2];
        self.turns_hit = TableHit::default();
        self.turns_header_hits = HeaderHits::default();
        self.breakdown_hit = TableHit::default();

        if body.width >= 96 {
            let cols = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(64), Constraint::Percentage(36)])
                .split(body);
            self.turns_hit = self.draw_turns_pane(frame, cols[0], pal);

            let detail_h = if cols[1].height >= 20 { 11 } else { 10 };
            let right = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(detail_h), Constraint::Min(6)])
                .split(cols[1]);
            self.draw_turn_detail_pane(frame, right[0], pal);
            self.breakdown_hit = self.draw_breakdown_pane(frame, right[1], pal);
        } else if self.active_pane == DetailPane::Turns {
            self.turns_hit = self.draw_turns_pane(frame, body, pal);
        } else {
            let detail_h = if body.height >= 18 { 11 } else { 9 };
            let stacked = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(detail_h), Constraint::Min(6)])
                .split(body);
            self.draw_turn_detail_pane(frame, stacked[0], pal);
            self.breakdown_hit = self.draw_breakdown_pane(frame, stacked[1], pal);
        }

        self.footer_hits = self.draw_footer(frame, root[3], has_back, pal);
    }

    fn draw_header(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> ClickRegions<DetailClick> {
        let sep = pal.sep();
        let short_id: String = self.report.conversation_id.chars().take(8).collect();
        let model_tag = if self.report.models.len() == 1 {
            format!(" {sep} {}", self.report.models[0].model)
        } else {
            String::new()
        };
        let live_mark = if pal.ascii { "* Live" } else { "● Live" };
        let title = format!(
            " agy-statusline stats {sep} Conversation {short_id}{model_tag} {sep} {} {sep} {} {sep} {live_mark} ",
            self.report.source, self.report.timezone
        );

        let block = pal.pane_block(title, false);
        let inner = block.inner(area);
        let inner_w = usize::from(inner.width);
        let mut bar = SpanBar::new(inner);

        let mut controls: Vec<(String, Style, DetailClick)> = vec![(
            format!(" {} ", self.sort.label(pal.ascii)),
            pal.pill(true),
            DetailClick::ToggleSortDir,
        )];
        if self.misses_only {
            let style = if pal.no_color {
                Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::default()
                    .bg(Color::Red)
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            };
            controls.push((" Misses ".to_string(), style, DetailClick::ToggleMisses));
        }
        let badge_style = pal.filter_badge();
        let close = if pal.ascii { "x" } else { "×" };
        let ellipsis = pal.ellipsis();
        if let Some(model) = self.model_filter.as_deref() {
            controls.push((
                format!(" {close} {} ", truncate_to_width(model, 18, ellipsis)),
                badge_style,
                DetailClick::ClearModelFilter,
            ));
        }
        if let Some(sub_id) = self.subagent_filter.as_deref() {
            let label = self
                .view
                .subagent_short_labels
                .get(sub_id)
                .map_or(sub_id, String::as_str);
            controls.push((
                format!(" {close} {} ", truncate_to_width(label, 18, ellipsis)),
                badge_style,
                DetailClick::ClearSubagentFilter,
            ));
        }

        let controls_w: usize = controls
            .iter()
            .map(|(s, _, _)| s.width() + 1)
            .sum::<usize>()
            + 2;
        let conv_label = self
            .report
            .title
            .as_deref()
            .or(self.report.agent_name.as_deref())
            .unwrap_or(&self.report.conversation_id);
        let title_budget = inner_w.saturating_sub(controls_w + 2);
        if title_budget >= 8 {
            let _ = bar.push(
                format!(" {}", truncate_to_width(conv_label, title_budget, ellipsis)),
                pal.bold(Color::White),
            );
            let _ = bar.push(format!(" {sep} "), pal.dim());
        } else {
            let _ = bar.push(" ", Style::default());
        }

        for (idx, (text, style, action)) in controls.into_iter().enumerate() {
            if idx > 0 && !bar.push(" ", Style::default()) {
                break;
            }
            if !bar.push_click(text, style, action) {
                break;
            }
        }

        let (line, hits) = bar.finish();
        frame.render_widget(Paragraph::new(line).block(block), area);
        hits
    }

    fn draw_kpi_strip(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> ClickRegions<DetailClick> {
        let sep = pal.sep();
        let arrow = if pal.ascii { "->" } else { "→" };
        let filtered = self.has_active_filters();
        let title = if filtered {
            format!(
                " Summary (Filtered {}/{} turns) ",
                self.view.turn_indices.len(),
                self.report.turns.len()
            )
        } else if let Some(span) = format_time_span(
            self.report.first_turn_local.as_deref(),
            self.report.last_turn_local.as_deref(),
            self.report.duration_secs,
            arrow,
        ) {
            format!(" Summary {sep} {span} ")
        } else {
            " Summary ".to_string()
        };

        let block = pal.pane_block(title, false);
        let sep_str = format!(" {sep} ");
        let dim = pal.dim();
        let mut bar = SpanBar::new(block.inner(area));

        let s = &self.view.summary;
        let turns_val = if filtered {
            format!("{}/{}", s.requests, self.report.turns.len())
        } else {
            s.requests.to_string()
        };
        bar.push_sep_kv(
            &sep_str,
            dim,
            "Turns ",
            turns_val,
            pal.bold(Color::White),
            None,
        );
        bar.push_sep_kv(
            &sep_str,
            dim,
            "Total ",
            fmt_tok(s.total_tokens),
            pal.bold(Color::Cyan),
            None,
        );
        let hit_pct = s.cache_hit_pct();
        bar.push_sep_kv(
            &sep_str,
            dim,
            "Hit ",
            format_pct(hit_pct),
            pal.cache_hit_style(hit_pct).add_modifier(Modifier::BOLD),
            None,
        );
        if let Some(peak) = self.view.peak_context_tokens {
            bar.push_sep_kv(
                &sep_str,
                dim,
                "Peak ",
                fmt_tok(peak),
                pal.bold(Color::White),
                None,
            );
        }
        if self.view.show_cost && s.priced_requests > 0 {
            bar.push_sep_kv(
                &sep_str,
                dim,
                "Cost ",
                format_usd_short(s.priced_usd),
                pal.bold(Color::Green),
                None,
            );
        }
        let spd = self
            .view
            .median_tok_per_sec
            .map_or_else(|| "-".to_string(), |v| format!("{v:.0}t/s"));
        let ttft = self
            .view
            .median_ttft_secs
            .map_or_else(|| "-".to_string(), format_ttft_compact);
        bar.push_sep_kv(
            &sep_str,
            dim,
            "Med ",
            format!("{spd}/{ttft}"),
            pal.bold(Color::White),
            None,
        );

        if !filtered && self.report.mid_session_misses > 0 {
            let miss_val = if self.report.mid_session_miss_usd > 0.0 {
                format!(
                    "{} miss ({})",
                    self.report.mid_session_misses,
                    format_usd_short(self.report.mid_session_miss_usd)
                )
            } else {
                format!("{} miss", self.report.mid_session_misses)
            };
            bar.push_sep_kv(
                &sep_str,
                dim,
                "",
                miss_val,
                pal.bold(Color::Red),
                Some(DetailClick::ToggleMisses),
            );
        }
        if !filtered {
            let diag = &self.report.diagnostics.total;
            if diag.compaction_steps > 0 {
                bar.push_sep_kv(
                    &sep_str,
                    dim,
                    "",
                    format!("{} compact", diag.compaction_steps),
                    pal.bold(Color::Yellow),
                    None,
                );
            }
            if let Some(retries) = format_retry_compact(diag, pal.ascii) {
                let color = if diag.retries_429 > 0 {
                    Color::Red
                } else {
                    Color::Yellow
                };
                bar.push_sep_kv(&sep_str, dim, "", retries, pal.bold(color), None);
            }
            if diag.error_steps > 0 {
                bar.push_sep_kv(
                    &sep_str,
                    dim,
                    "",
                    format!("{} err", diag.error_steps),
                    pal.bold(Color::Red),
                    None,
                );
            }
        }

        let (line, hits) = bar.finish();
        frame.render_widget(Paragraph::new(line).block(block), area);
        hits
    }

    fn draw_turns_pane(&mut self, frame: &mut Frame<'_>, area: Rect, pal: &Palette) -> TableHit {
        let active = self.active_pane == DetailPane::Turns;
        let sep = pal.sep();
        let count_label = if self.has_active_filters() {
            format!(
                "{}/{}",
                self.view.turn_indices.len(),
                self.report.turns.len()
            )
        } else {
            self.view.turn_indices.len().to_string()
        };
        let title = format!(
            " 1. Turns ({count_label} {sep} {}) ",
            self.sort.label(pal.ascii)
        );

        if self.view.turn_indices.is_empty() {
            let msg = if self.has_active_filters() {
                "  No turns match active filters (press Esc to clear)."
            } else {
                "  No turns recorded in this conversation."
            };
            frame.render_widget(
                Paragraph::new(Line::styled(msg, pal.dim())).block(pal.pane_block(title, active)),
                area,
            );
            return TableHit {
                pane: area,
                ..Default::default()
            };
        }

        let inner_w = usize::from(area.width.saturating_sub(2));
        let has_footer = usize::from(area.height.saturating_sub(2)) >= 5;
        let cols = turn_columns(
            inner_w,
            self.view.show_model_col,
            self.view.show_cost,
            self.view.multi_day,
        );
        let widths: Vec<Constraint> = cols
            .iter()
            .map(|c| c.constraint(self.view.multi_day, self.sort.field == c.sort_field()))
            .collect();
        let header = Row::new(cols.iter().map(|c| c.header(self.sort, pal))).style(pal.dim());
        let chrome = TableChrome {
            highlight: true,
            header: true,
            footer: has_footer,
            border: true,
        };
        self.turns_header_hits = compute_header_hits(area, &cols, &widths, chrome, 2);

        let val_style = pal.bold(Color::Cyan);
        let summary_hit = self.view.summary.cache_hit_pct();
        let summary_cache = self
            .view
            .summary
            .cache_read_tokens
            .saturating_add(self.view.summary.cache_write_tokens);

        let footer_opt = has_footer.then(|| {
            let cells = cols.iter().map(|col| match col {
                TurnCol::Idx => right_cell("Tot", val_style),
                TurnCol::Time => {
                    Cell::from(format!("{}t", self.view.summary.requests)).style(val_style)
                }
                TurnCol::Model => Cell::from(""),
                TurnCol::Ctx => right_cell(
                    self.view
                        .peak_context_tokens
                        .map_or_else(|| "-".to_string(), fmt_tok),
                    val_style,
                ),
                TurnCol::Input => right_cell(fmt_tok(self.view.summary.input_tokens), val_style),
                TurnCol::Cache => right_cell(fmt_tok(summary_cache), val_style),
                TurnCol::Output => right_cell(fmt_tok(self.view.summary.output_tokens), val_style),
                TurnCol::Hit => right_cell(
                    format_pct(summary_hit),
                    pal.cache_hit_style(summary_hit)
                        .add_modifier(Modifier::BOLD),
                ),
                TurnCol::Speed => right_cell(
                    self.view
                        .median_tok_per_sec
                        .map_or_else(|| "-".to_string(), |s| format!("{s:.0}")),
                    val_style,
                ),
                TurnCol::Ttft => right_cell(
                    self.view
                        .median_ttft_secs
                        .map_or_else(|| "-".to_string(), format_ttft_compact),
                    val_style,
                ),
                TurnCol::Cost => right_cell(
                    if self.view.summary.priced_requests > 0 {
                        format_usd_short(self.view.summary.priced_usd)
                    } else {
                        "-".to_string()
                    },
                    pal.bold(Color::Green),
                ),
            });
            Row::new(cells).style(val_style)
        });

        let ellipsis = pal.ellipsis();
        let rows: Vec<Row<'static>> = self
            .view
            .turn_indices
            .iter()
            .map(|&idx| {
                let t = &self.report.turns[idx];
                let ctx = turn_prompt_context(t);
                let cache_tot = t.cache_read_tokens.saturating_add(t.cache_write_tokens);
                let cells = cols.iter().map(|col| match col {
                    TurnCol::Idx => right_cell(format!("#{}", t.index), pal.dim()),
                    TurnCol::Time => Cell::from(
                        format_turn_time(t.timestamp_local.as_deref(), self.view.multi_day)
                            .to_string(),
                    ),
                    TurnCol::Model => {
                        let raw = if t.is_subagent {
                            format!("sub:{}", t.model)
                        } else {
                            t.model.clone()
                        };
                        let style = if t.is_subagent {
                            pal.fg(Color::Magenta)
                        } else {
                            Style::default()
                        };
                        Cell::from(truncate_to_width(&raw, 18, ellipsis)).style(style)
                    }
                    TurnCol::Ctx => right_cell(fmt_tok(ctx), Style::default()),
                    TurnCol::Input => right_cell(fmt_tok(t.input_tokens), Style::default()),
                    TurnCol::Cache => right_cell(fmt_tok(cache_tot), Style::default()),
                    TurnCol::Output => right_cell(fmt_tok(t.output_tokens), Style::default()),
                    TurnCol::Hit => right_cell(
                        format_pct(t.cache_hit_pct),
                        pal.cache_hit_style(t.cache_hit_pct),
                    ),
                    TurnCol::Speed => right_cell(
                        t.tok_per_sec
                            .map_or_else(|| "-".to_string(), |s| format!("{s:.0}")),
                        if t.tok_per_sec.is_some() {
                            Style::default()
                        } else {
                            pal.dim()
                        },
                    ),
                    TurnCol::Ttft => right_cell(
                        t.ttft_secs
                            .map_or_else(|| "-".to_string(), format_ttft_compact),
                        ttft_style(t.ttft_secs, pal),
                    ),
                    TurnCol::Cost => right_cell(
                        t.priced_usd
                            .map_or_else(|| "-".to_string(), format_usd_short),
                        cost_style(t.priced_usd, pal),
                    ),
                });
                Row::new(cells)
            })
            .collect();

        let mut table = Table::new(rows, widths)
            .header(header)
            .block(pal.pane_block(title, active))
            .column_spacing(1)
            .row_highlight_style(pal.selected_row(active))
            .highlight_symbol(pal.highlight_symbol());
        if let Some(footer) = footer_opt {
            table = table.footer(footer);
        }

        render_table_with_scrollbar(
            frame,
            table,
            (area, area),
            &mut self.turns_table,
            self.turn_idx,
            self.view.turn_indices.len(),
            chrome,
        )
    }

    fn draw_turn_detail_pane(&self, frame: &mut Frame<'_>, area: Rect, pal: &Palette) {
        let Some(&raw_idx) = self.view.turn_indices.get(self.turn_idx) else {
            frame.render_widget(
                Paragraph::new(Line::styled("  Select a turn to inspect.", pal.dim()))
                    .block(pal.pane_block(" 2. Turn Detail ".to_string(), false)),
                area,
            );
            return;
        };

        let t = &self.report.turns[raw_idx];
        let sep = pal.sep();
        let title = format!(" 2. Turn #{} ", t.index);
        let ts = t.timestamp_local.as_deref().unwrap_or("-");
        let ctx = turn_prompt_context(t);
        let cost_str = t
            .priced_usd
            .map_or_else(|| "-".to_string(), format_usd_short);
        let spd_str = t
            .tok_per_sec
            .map_or_else(|| "-".to_string(), |s| format!("{s:.1} tok/s"));
        let ttft_str = t
            .ttft_secs
            .map_or_else(|| "-".to_string(), format_ttft_compact);

        let turn_summary = PeriodSummary {
            requests: 1,
            input_tokens: t.input_tokens,
            cache_read_tokens: t.cache_read_tokens,
            cache_write_tokens: t.cache_write_tokens,
            output_tokens: t.output_tokens,
            thinking_tokens: t.thinking_tokens,
            total_tokens: t.total_tokens,
            priced_usd: t.priced_usd.unwrap_or(0.0),
            priced_requests: u64::from(t.priced_usd.is_some()),
            unpriced_requests: u64::from(t.priced_usd.is_none()),
        };

        let owner_span = if t.is_subagent {
            let sub_tag = self
                .view
                .subagent_short_labels
                .get(&t.conversation_id)
                .cloned()
                .unwrap_or_else(|| t.conversation_id.chars().take(8).collect());
            Span::styled(format!("sub:{sub_tag}"), pal.bold(Color::Magenta))
        } else {
            Span::styled(t.model.clone(), pal.bold(Color::White))
        };

        let mut lines = vec![
            Line::from(vec![
                Span::raw(" "),
                Span::styled(ts.to_string(), pal.dim()),
                Span::styled(format!(" {sep} "), pal.dim()),
                Span::styled(cost_str, pal.bold(Color::Green)),
            ]),
            Line::from(vec![
                Span::raw(" "),
                owner_span,
                Span::styled(format!(" {sep} {spd_str} {sep} "), pal.dim()),
                Span::styled(ttft_str, ttft_style(t.ttft_secs, pal)),
            ]),
            Line::from(vec![
                Span::styled(" Ctx ", pal.dim()),
                Span::styled(fmt_tok(ctx), pal.bold(Color::Cyan)),
                Span::styled(format!(" {sep} Hit "), pal.dim()),
                Span::styled(
                    format_pct(t.cache_hit_pct),
                    pal.cache_hit_style(t.cache_hit_pct)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {sep} Tot "), pal.dim()),
                Span::styled(fmt_tok(t.total_tokens), pal.bold(Color::White)),
            ]),
        ];
        lines.extend(token_breakdown_lines(&turn_summary, area, pal));
        frame.render_widget(
            Paragraph::new(lines).block(pal.pane_block(title, false)),
            area,
        );
    }

    fn draw_breakdown_pane(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> TableHit {
        let active = self.active_pane == DetailPane::Breakdown;
        let has_subs = !self.report.subagents.is_empty();
        let title = match (self.right_tab, has_subs) {
            (RightTab::Models, true) => format!(" 3. Models ({}) (v) ", self.report.models.len()),
            (RightTab::Models, false) => format!(" 3. Models ({}) ", self.report.models.len()),
            (RightTab::Subagents, _) => {
                format!(" 3. Subagents ({}) (v) ", self.report.subagents.len())
            }
        };

        let item_count = self.breakdown_len();
        if item_count == 0 {
            frame.render_widget(
                Paragraph::new(Line::styled("  No entries recorded.", pal.dim()))
                    .block(pal.pane_block(title, active)),
                area,
            );
            return TableHit {
                pane: area,
                ..Default::default()
            };
        }

        let show_hit = usize::from(area.width.saturating_sub(2)) >= 34;
        let show_cost = self.report.totals.priced_requests > 0;
        let filter_glyph = if pal.ascii { "* " } else { "● " };

        let make_row = |label: String,
                        base_style: Style,
                        counters: &dyn UsageCounters,
                        is_filtered: bool|
         -> Row<'static> {
            let name = if is_filtered {
                format!("{filter_glyph}{label}")
            } else {
                label
            };
            let (val_str, val_dim) = if show_cost {
                if counters.priced_requests() > 0 {
                    (format_usd_short(counters.priced_usd()), false)
                } else {
                    ("-".to_string(), true)
                }
            } else {
                (fmt_tok(counters.total_tokens()), false)
            };
            let val_style = if val_dim {
                pal.dim()
            } else {
                pal.bold(if is_filtered {
                    Color::Yellow
                } else {
                    Color::Cyan
                })
            };
            let mut cells = vec![
                Cell::from(name).style(if is_filtered {
                    pal.bold(Color::Yellow)
                } else {
                    base_style
                }),
                right_cell(format!("{}t", counters.requests()), pal.dim()),
                right_cell(val_str, val_style),
            ];
            if show_hit {
                let hit = counters.cache_hit_pct();
                cells.push(right_cell(format_pct(hit), pal.cache_hit_style(hit)));
            }
            Row::new(cells)
        };

        let rows: Vec<Row<'static>> = match self.right_tab {
            RightTab::Models => self
                .report
                .models
                .iter()
                .map(|m| {
                    let is_filtered = self.model_filter.as_deref() == Some(m.model.as_str());
                    make_row(m.model.clone(), Style::default(), m, is_filtered)
                })
                .collect(),
            RightTab::Subagents => self
                .report
                .subagents
                .iter()
                .map(|sub| {
                    let is_filtered =
                        self.subagent_filter.as_deref() == Some(sub.conversation_id.as_str());
                    let label = format_subagent_short_label(
                        &sub.conversation_id,
                        sub.agent_name.as_deref(),
                    );
                    make_row(label, pal.fg(Color::Magenta), &sub.summary, is_filtered)
                })
                .collect(),
        };

        let widths = if show_hit {
            vec![
                Constraint::Min(10),
                Constraint::Length(4),
                Constraint::Length(7),
                Constraint::Length(6),
            ]
        } else {
            vec![
                Constraint::Min(10),
                Constraint::Length(4),
                Constraint::Length(7),
            ]
        };

        let table = Table::new(rows, widths)
            .block(pal.pane_block(title, active))
            .column_spacing(1)
            .row_highlight_style(pal.selected_row(active))
            .highlight_symbol(pal.highlight_symbol());

        render_table_with_scrollbar(
            frame,
            table,
            (area, area),
            &mut self.breakdown_table,
            self.breakdown_idx,
            item_count,
            TableChrome {
                highlight: active,
                header: false,
                footer: false,
                border: true,
            },
        )
    }

    fn draw_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        has_back: bool,
        pal: &Palette,
    ) -> ClickRegions<DetailClick> {
        render_footer_bar(
            frame,
            area,
            self.status_msg.as_deref(),
            pal,
            |bar, sep, dim| {
                if self.has_active_filters() {
                    let _ = bar.push_sep_click(
                        sep,
                        dim,
                        "Esc Clear",
                        dim,
                        DetailClick::ClearAllFilters,
                    );
                    let _ = bar.push_sep_click(
                        sep,
                        dim,
                        "c Convs",
                        dim,
                        DetailClick::OpenConversations,
                    );
                    let _ = bar.push_sep_click(sep, dim, "y Copy ID", dim, DetailClick::CopyId);
                    let _ =
                        bar.push_sep_click(sep, dim, "s/S Sort", dim, DetailClick::CycleSortField);
                    let _ =
                        bar.push_sep_click(sep, dim, "m Misses", dim, DetailClick::ToggleMisses);
                    let _ = bar.push_sep_click(sep, dim, "Tab Pane", dim, DetailClick::TogglePane);
                    let _ = bar.push_sep_click(sep, dim, "r Refresh", dim, DetailClick::Refresh);
                    if has_back {
                        let _ = bar.push_sep_click(sep, dim, "b Back", dim, DetailClick::Back);
                    }
                    let _ = bar.push_sep_click(sep, dim, "q Quit", dim, DetailClick::Quit);
                } else if area.width < 92 {
                    let _ = bar.push_sep_click(
                        sep,
                        dim,
                        "c Convs",
                        dim,
                        DetailClick::OpenConversations,
                    );
                    let _ = bar.push_sep_click(sep, dim, "y Copy ID", dim, DetailClick::CopyId);
                    let _ =
                        bar.push_sep_click(sep, dim, "s/S Sort", dim, DetailClick::CycleSortField);
                    let _ =
                        bar.push_sep_click(sep, dim, "m Misses", dim, DetailClick::ToggleMisses);
                    let _ = bar.push_sep_click(sep, dim, "Tab Pane", dim, DetailClick::TogglePane);
                    if has_back {
                        let _ = bar.push_sep_click(sep, dim, "b Back", dim, DetailClick::Back);
                    }
                    let _ = bar.push_sep_click(sep, dim, "q Quit", dim, DetailClick::Quit);
                } else {
                    let nav = if pal.ascii { "j/k" } else { "↑↓/jk" };
                    let _ = bar.push(format!("{nav} Select"), dim);
                    let _ = bar.push_sep_click(
                        sep,
                        dim,
                        "c Convs",
                        dim,
                        DetailClick::OpenConversations,
                    );
                    let _ = bar.push_sep_click(sep, dim, "y Copy ID", dim, DetailClick::CopyId);
                    let _ =
                        bar.push_sep_click(sep, dim, "s/S Sort", dim, DetailClick::CycleSortField);
                    let _ =
                        bar.push_sep_click(sep, dim, "m Misses", dim, DetailClick::ToggleMisses);
                    if !self.report.subagents.is_empty() {
                        let _ = bar.push_sep_click(
                            sep,
                            dim,
                            "v Models/Sub",
                            dim,
                            DetailClick::ToggleRightTab,
                        );
                    }
                    let _ = bar.push_sep_click(sep, dim, "Tab Pane", dim, DetailClick::TogglePane);
                    let _ = bar.push_sep_click(sep, dim, "r Refresh", dim, DetailClick::Refresh);
                    if has_back {
                        let _ = bar.push_sep_click(sep, dim, "b Back", dim, DetailClick::Back);
                    }
                    let _ = bar.push_sep_click(sep, dim, "q Quit", dim, DetailClick::Quit);
                }
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnCol {
    Idx,
    Time,
    Model,
    Ctx,
    Input,
    Cache,
    Output,
    Hit,
    Speed,
    Ttft,
    Cost,
}

impl TurnCol {
    const fn sort_field(self) -> TurnSortField {
        match self {
            Self::Idx => TurnSortField::Turn,
            Self::Time => TurnSortField::Time,
            Self::Model => TurnSortField::Model,
            Self::Ctx => TurnSortField::Context,
            Self::Input => TurnSortField::Input,
            Self::Cache => TurnSortField::Cache,
            Self::Output => TurnSortField::Output,
            Self::Hit => TurnSortField::CacheHit,
            Self::Speed => TurnSortField::Speed,
            Self::Ttft => TurnSortField::Ttft,
            Self::Cost => TurnSortField::Cost,
        }
    }

    const fn is_right_aligned(self) -> bool {
        !matches!(self, Self::Time | Self::Model)
    }

    fn constraint(self, multi_day: bool, active: bool) -> Constraint {
        match self {
            Self::Idx => Constraint::Length(4),
            Self::Time => Constraint::Length(if multi_day { 11 } else { 8 }),
            Self::Model => Constraint::Min(12),
            Self::Ctx | Self::Hit | Self::Ttft => Constraint::Length(6),
            Self::Input | Self::Cache => Constraint::Length(if active { 7 } else { 6 }),
            Self::Output => Constraint::Length(5),
            Self::Speed => Constraint::Length(if active { 7 } else { 5 }),
            Self::Cost => Constraint::Length(7),
        }
    }

    fn header(self, sort: TurnSort, pal: &Palette) -> Cell<'static> {
        let field = self.sort_field();
        sort_header_cell(
            field.header_label(),
            sort.field == field,
            sort.dir,
            self.is_right_aligned(),
            pal,
        )
    }
}

fn turn_columns(
    inner_w: usize,
    show_model: bool,
    show_cost: bool,
    multi_day: bool,
) -> Vec<TurnCol> {
    use TurnCol::*;
    let extra = usize::from(show_model) * 14 + usize::from(multi_day) * 3;
    let mut cols: Vec<TurnCol> = if inner_w >= 72 + extra {
        vec![
            Idx, Time, Model, Ctx, Input, Cache, Output, Hit, Speed, Ttft, Cost,
        ]
    } else if inner_w >= 58 + extra {
        vec![Idx, Time, Model, Ctx, Output, Hit, Speed, Ttft, Cost]
    } else if inner_w >= 46 + extra {
        vec![Idx, Time, Model, Ctx, Hit, Ttft, Cost]
    } else {
        vec![Idx, Time, Ctx, Hit, Cost]
    };
    if !show_model {
        cols.retain(|&c| c != Model);
    }
    if !show_cost {
        cols.retain(|&c| c != Cost);
    }
    cols
}

fn ttft_style(ttft: Option<f64>, pal: &Palette) -> Style {
    match ttft {
        Some(t) if t >= 60.0 => pal.fg(Color::Red),
        Some(t) if t >= 15.0 => pal.fg(Color::Yellow),
        Some(_) => Style::default(),
        None => pal.dim(),
    }
}

fn cost_style(cost: Option<f64>, pal: &Palette) -> Style {
    match cost {
        Some(c) if c >= 0.50 => pal.fg(Color::Yellow),
        Some(_) => Style::default(),
        None => pal.dim(),
    }
}

#[cfg(test)]
#[path = "detail_tests.rs"]
mod tests;
