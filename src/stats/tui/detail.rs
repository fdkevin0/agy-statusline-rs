//! Single-conversation interactive turn inspector (`agy-statusline stats <CONVERSATION_ID>`).

use std::cmp::Ordering;
use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, TableState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{
    cmp_opt_by, cmp_opt_f64, compute_header_hits, render_breakdown_pane, render_empty_pane,
    render_footer_items, right_cell, sort_header_cell, split_two_pane, step_cycle, step_idx,
    token_breakdown_lines, BreakdownEntry, ClickRegions, HeaderHits, Palette, PaneTable,
    ScreenAction, SpanBar, TableHit,
};
use crate::agy::db::compute_median;
use crate::stats::metric::{format_pct, format_usd_short, TurnSort, TurnSortField, UsageCounters};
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RightTab {
    #[default]
    Models,
    Subagents,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DetailPane {
    #[default]
    Turns,
    Breakdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailCmd {
    ToggleSortDir,
    CycleSortField,
    ToggleMisses,
    ClearModelFilter,
    ClearSubagentFilter,
    ClearAllFilters,
    ToggleRightTab,
    TogglePane,
    ToggleBreakdownFilter,
    MoveActive(isize),
    JumpHome,
    JumpEnd,
    Esc,
    OpenConversations,
    CopyId,
    Refresh,
    Back,
    Quit,
}

#[derive(Default)]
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

fn cmp_turns(ta: &ConversationTurnStats, tb: &ConversationTurnStats, sort: TurnSort) -> Ordering {
    let ord = match sort.field {
        TurnSortField::Turn => sort.dir.apply(ta.index.cmp(&tb.index)),
        TurnSortField::Time => cmp_opt_by(
            ta.timestamp_local.as_deref(),
            tb.timestamp_local.as_deref(),
            sort.dir,
            Ord::cmp,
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
        TurnSortField::Cache => sort.dir.apply(
            ta.cache_read_tokens
                .saturating_add(ta.cache_write_tokens)
                .cmp(&tb.cache_read_tokens.saturating_add(tb.cache_write_tokens)),
        ),
        TurnSortField::Output => sort.dir.apply(ta.output_tokens.cmp(&tb.output_tokens)),
        TurnSortField::CacheHit => cmp_opt_f64(ta.cache_hit_pct, tb.cache_hit_pct, sort.dir),
        TurnSortField::Speed => cmp_opt_f64(ta.tok_per_sec, tb.tok_per_sec, sort.dir),
        TurnSortField::Ttft => cmp_opt_f64(ta.ttft_secs, tb.ttft_secs, sort.dir),
        TurnSortField::Cost => cmp_opt_f64(ta.priced_usd, tb.priced_usd, sort.dir),
    };
    ord.then_with(|| ta.index.cmp(&tb.index))
}

#[derive(Default)]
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
    header_hits: ClickRegions<DetailCmd>,
    kpi_hits: ClickRegions<DetailCmd>,
    footer_hits: ClickRegions<DetailCmd>,
    turns_hit: TableHit,
    turns_header_hits: HeaderHits<TurnSortField>,
    last_turns_inner_w: Option<usize>,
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
            report,
            sort,
            right_tab,
            ..Default::default()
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

    fn reset_turns(&mut self) {
        self.turn_idx = 0;
        self.recompute_view();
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
        let selected_bd = match self.right_tab {
            RightTab::Models => self
                .report
                .models
                .get(self.breakdown_idx)
                .map(|m| m.model.clone()),
            RightTab::Subagents => self
                .report
                .subagents
                .get(self.breakdown_idx)
                .map(|s| s.conversation_id.clone()),
        };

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
        if let Some(key) = selected_bd {
            let pos = match self.right_tab {
                RightTab::Models => self.report.models.iter().position(|m| m.model == key),
                RightTab::Subagents => self
                    .report
                    .subagents
                    .iter()
                    .position(|s| s.conversation_id == key),
            };
            if let Some(pos) = pos {
                self.breakdown_idx = pos;
            }
        }
    }

    fn visible_turn_columns(&self, inner_w: usize) -> Vec<TurnSortField> {
        turn_columns(
            inner_w,
            self.view.show_model_col,
            self.view.show_cost,
            self.view.multi_day,
        )
    }

    fn click_sort_field(&mut self, field: TurnSortField) {
        self.sort = self.sort.click(field);
        self.reset_turns();
    }

    fn has_active_filters(&self) -> bool {
        self.misses_only || self.model_filter.is_some() || self.subagent_filter.is_some()
    }

    fn breakdown_len(&self) -> usize {
        match self.right_tab {
            RightTab::Models => self.report.models.len(),
            RightTab::Subagents => self.report.subagents.len(),
        }
    }

    fn active_list_len(&self) -> usize {
        match self.active_pane {
            DetailPane::Turns => self.view.turn_indices.len(),
            DetailPane::Breakdown => self.breakdown_len(),
        }
    }

    fn active_idx_mut(&mut self) -> &mut usize {
        match self.active_pane {
            DetailPane::Turns => &mut self.turn_idx,
            DetailPane::Breakdown => &mut self.breakdown_idx,
        }
    }

    fn recompute_view(&mut self) {
        let miss_flags = mid_session_miss_flags(&self.report.turns);
        let mut turn_indices: Vec<usize> = self
            .report
            .turns
            .iter()
            .enumerate()
            .filter(|(idx, t)| {
                (!self.misses_only || miss_flags[*idx])
                    && self.model_filter.as_deref().is_none_or(|m| t.model == m)
                    && self
                        .subagent_filter
                        .as_deref()
                        .is_none_or(|id| t.conversation_id == id)
            })
            .map(|(idx, _)| idx)
            .collect();
        turn_indices
            .sort_by(|&a, &b| cmp_turns(&self.report.turns[a], &self.report.turns[b], self.sort));

        let (mut summary, mut speeds, mut ttfts, mut peak_ctx) = (
            PeriodSummary::default(),
            Vec::new(),
            Vec::new(),
            None::<u64>,
        );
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
            speeds.extend(t.tok_per_sec);
            ttfts.extend(t.ttft_secs);
            let ctx = turn_prompt_context(t);
            if ctx > 0 {
                peak_ctx = Some(peak_ctx.map_or(ctx, |p| p.max(ctx)));
            }
        }
        summary.priced_usd = round_usd_6(summary.priced_usd);

        let multi_day = matches!(
            (
                self.report.first_turn_local.as_deref().and_then(|v| v.get(..10)),
                self.report.last_turn_local.as_deref().and_then(|v| v.get(..10)),
            ),
            (Some(a), Some(b)) if a != b
        );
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
        self.turn_idx = self
            .turn_idx
            .min(self.view.turn_indices.len().saturating_sub(1));
        self.breakdown_idx = self
            .breakdown_idx
            .min(self.breakdown_len().saturating_sub(1));
    }

    fn apply_cmd(&mut self, cmd: DetailCmd, has_back: bool) -> ScreenAction {
        match cmd {
            DetailCmd::ToggleSortDir => {
                self.sort = self.sort.toggle_dir();
                self.reset_turns();
            }
            DetailCmd::CycleSortField => {
                let fields =
                    self.visible_turn_columns(self.last_turns_inner_w.unwrap_or(usize::MAX));
                let next_field = step_cycle(&fields, self.sort.field, 1, TurnSortField::Turn);
                self.sort = TurnSort {
                    field: next_field,
                    dir: next_field.default_dir(),
                };
                self.reset_turns();
            }
            DetailCmd::ToggleMisses => {
                self.misses_only = !self.misses_only;
                self.reset_turns();
            }
            DetailCmd::ClearModelFilter => {
                self.model_filter = None;
                self.reset_turns();
            }
            DetailCmd::ClearSubagentFilter => {
                self.subagent_filter = None;
                self.reset_turns();
            }
            DetailCmd::ClearAllFilters => {
                (self.misses_only, self.model_filter, self.subagent_filter) = (false, None, None);
                self.reset_turns();
            }
            DetailCmd::ToggleRightTab if !self.report.subagents.is_empty() => {
                self.right_tab = match self.right_tab {
                    RightTab::Models => RightTab::Subagents,
                    RightTab::Subagents => RightTab::Models,
                };
                self.breakdown_idx = 0;
            }
            DetailCmd::TogglePane => {
                self.active_pane = match self.active_pane {
                    DetailPane::Turns => DetailPane::Breakdown,
                    DetailPane::Breakdown => DetailPane::Turns,
                };
            }
            DetailCmd::ToggleBreakdownFilter => {
                let (slot, target) = match self.right_tab {
                    RightTab::Models => (
                        &mut self.model_filter,
                        self.report
                            .models
                            .get(self.breakdown_idx)
                            .map(|m| m.model.as_str()),
                    ),
                    RightTab::Subagents => (
                        &mut self.subagent_filter,
                        self.report
                            .subagents
                            .get(self.breakdown_idx)
                            .map(|s| s.conversation_id.as_str()),
                    ),
                };
                if let Some(val) = target {
                    *slot = (slot.as_deref() != Some(val)).then(|| val.to_string());
                    self.turn_idx = 0;
                }
                self.recompute_view();
            }
            DetailCmd::MoveActive(delta) => {
                let len = self.active_list_len();
                let idx = self.active_idx_mut();
                *idx = step_idx(*idx, delta, len);
            }
            DetailCmd::JumpHome => *self.active_idx_mut() = 0,
            DetailCmd::JumpEnd => *self.active_idx_mut() = self.active_list_len().saturating_sub(1),
            DetailCmd::Esc => {
                if self.has_active_filters() {
                    return self.apply_cmd(DetailCmd::ClearAllFilters, has_back);
                }
                return if has_back {
                    ScreenAction::Back
                } else {
                    ScreenAction::Quit
                };
            }
            DetailCmd::OpenConversations => return ScreenAction::OpenConversations,
            DetailCmd::CopyId => {
                let sub = (self.active_pane == DetailPane::Breakdown
                    && self.right_tab == RightTab::Subagents)
                    .then(|| self.report.subagents.get(self.breakdown_idx))
                    .flatten();
                let (id, is_subagent) = sub.map_or_else(
                    || (self.report.conversation_id.clone(), false),
                    |s| (s.conversation_id.clone(), true),
                );
                return ScreenAction::CopyId { id, is_subagent };
            }
            DetailCmd::Refresh => return ScreenAction::Refresh,
            DetailCmd::Back if has_back => return ScreenAction::Back,
            DetailCmd::ToggleRightTab | DetailCmd::Back => {}
            DetailCmd::Quit => return ScreenAction::Quit,
        }
        ScreenAction::Continue
    }

    pub(super) fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        has_back: bool,
    ) -> ScreenAction {
        self.status_msg = None;
        if modifiers.contains(KeyModifiers::CONTROL) && matches!(code, KeyCode::Char('c' | 'C')) {
            return ScreenAction::Quit;
        }
        let page = self.turns_hit.data_rows.max(5) as isize;
        let cmd = match code {
            KeyCode::Char('q') => DetailCmd::Quit,
            KeyCode::Char('b') if has_back => DetailCmd::Back,
            KeyCode::Char('c') => DetailCmd::OpenConversations,
            KeyCode::Char('y') => DetailCmd::CopyId,
            KeyCode::Char('r') => DetailCmd::Refresh,
            KeyCode::Esc => DetailCmd::Esc,
            KeyCode::Tab | KeyCode::BackTab => DetailCmd::TogglePane,
            KeyCode::Char('s') => DetailCmd::CycleSortField,
            KeyCode::Char('S') => DetailCmd::ToggleSortDir,
            KeyCode::Char('m') => DetailCmd::ToggleMisses,
            KeyCode::Char('v') => DetailCmd::ToggleRightTab,
            KeyCode::Enter if self.active_pane == DetailPane::Breakdown => {
                DetailCmd::ToggleBreakdownFilter
            }
            KeyCode::Up | KeyCode::Char('k') => DetailCmd::MoveActive(-1),
            KeyCode::Down | KeyCode::Char('j') => DetailCmd::MoveActive(1),
            KeyCode::PageUp => DetailCmd::MoveActive(-page),
            KeyCode::PageDown => DetailCmd::MoveActive(page),
            KeyCode::Home | KeyCode::Char('g') => DetailCmd::JumpHome,
            KeyCode::End | KeyCode::Char('G') => DetailCmd::JumpEnd,
            _ => return ScreenAction::Continue,
        };
        self.apply_cmd(cmd, has_back)
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, has_back: bool) -> ScreenAction {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.status_msg = None;
                let dir = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    -1
                } else {
                    1
                };
                if self.breakdown_hit.contains(pos) {
                    self.active_pane = DetailPane::Breakdown;
                    self.breakdown_idx = step_idx(self.breakdown_idx, dir, self.breakdown_len());
                } else {
                    self.active_pane = DetailPane::Turns;
                    self.turn_idx = step_idx(self.turn_idx, dir * 3, self.view.turn_indices.len());
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.header_hits.hit(pos) == Some(DetailCmd::ToggleSortDir) {
                    self.status_msg = None;
                    return self.apply_cmd(DetailCmd::CycleSortField, has_back);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_msg = None;
                if let Some(cmd) = self
                    .header_hits
                    .hit(pos)
                    .or_else(|| self.kpi_hits.hit(pos))
                    .or_else(|| self.footer_hits.hit(pos))
                {
                    return self.apply_cmd(cmd, has_back);
                }
                if self.turns_hit.contains(pos) {
                    self.active_pane = DetailPane::Turns;
                    if let Some(col) = self.turns_header_hits.col_at(pos) {
                        self.click_sort_field(col);
                    } else if let Some(target) = self.turns_hit.row_at(
                        pos,
                        self.turns_table.offset(),
                        self.view.turn_indices.len(),
                    ) {
                        self.turn_idx = target;
                    }
                } else if self.breakdown_hit.contains(pos) {
                    if mouse.row == self.breakdown_hit.pane.y && !self.report.subagents.is_empty() {
                        return self.apply_cmd(DetailCmd::ToggleRightTab, has_back);
                    }
                    let was_active = self.active_pane == DetailPane::Breakdown;
                    self.active_pane = DetailPane::Breakdown;
                    if let Some(target) = self.breakdown_hit.row_at(
                        pos,
                        self.breakdown_table.offset(),
                        self.breakdown_len(),
                    ) {
                        if was_active && self.breakdown_idx == target {
                            return self.apply_cmd(DetailCmd::ToggleBreakdownFilter, has_back);
                        }
                        self.breakdown_idx = target;
                    }
                }
            }
            _ => {}
        }
        ScreenAction::Continue
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, has_back: bool, pal: &Palette) {
        let root = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(frame.area());

        self.header_hits = self.draw_header(frame, root[0], pal);
        self.kpi_hits = self.draw_kpi_strip(frame, root[1], pal);
        (self.turns_hit, self.turns_header_hits, self.breakdown_hit) = (
            TableHit::default(),
            HeaderHits::default(),
            TableHit::default(),
        );

        let (left_area, right_areas) = split_two_pane(
            root[2],
            64,
            self.active_pane == DetailPane::Turns,
            (20, 11, 10),
            (18, 11, 9),
            6,
        );
        if let Some(left) = left_area {
            self.turns_hit = self.draw_turns_pane(frame, left, pal);
        }
        if let Some((detail_area, bd_area)) = right_areas {
            self.draw_turn_detail_pane(frame, detail_area, pal);
            self.breakdown_hit = self.draw_breakdown_pane(frame, bd_area, pal);
        }

        self.footer_hits = self.draw_footer(frame, root[3], has_back, pal);
    }

    fn draw_header(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> ClickRegions<DetailCmd> {
        let sep = pal.sep();
        let short_id: String = self.report.conversation_id.chars().take(8).collect();
        let model_tag = if self.report.models.len() == 1 {
            format!(" {sep} {}", self.report.models[0].model)
        } else {
            String::new()
        };
        let title = format!(
            " agy-statusline stats {sep} Conversation {short_id}{model_tag} {sep} {} {sep} {} {sep} {} ",
            self.report.source,
            self.report.timezone,
            pal.sym("* Live", "● Live"),
        );

        let block = pal.pane_block(title, false);
        let inner = block.inner(area);
        let mut bar = SpanBar::new(inner);

        let mut controls = vec![(
            format!(" {} ", self.sort.label(pal.ascii)),
            pal.pill(true),
            DetailCmd::ToggleSortDir,
        )];
        if self.misses_only {
            controls.push((
                " Misses ".to_string(),
                pal.badge(
                    Color::Red,
                    Color::White,
                    Modifier::REVERSED | Modifier::BOLD,
                ),
                DetailCmd::ToggleMisses,
            ));
        }
        let (close, ellipsis) = (pal.sym("x", "×"), pal.ellipsis());
        if let Some(model) = self.model_filter.as_deref() {
            controls.push((
                format!(" {close} {} ", truncate_to_width(model, 18, ellipsis)),
                pal.filter_badge(),
                DetailCmd::ClearModelFilter,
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
                pal.filter_badge(),
                DetailCmd::ClearSubagentFilter,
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
        let title_budget = usize::from(inner.width).saturating_sub(controls_w + 2);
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
            if (idx > 0 && !bar.push(" ", Style::default())) || !bar.push_click(text, style, action)
            {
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
    ) -> ClickRegions<DetailCmd> {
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
            pal.sym("->", "→"),
        ) {
            format!(" Summary {} {span} ", pal.sep())
        } else {
            " Summary ".to_string()
        };

        let block = pal.pane_block(title, false);
        let mut bar = pal.span_bar(block.inner(area));
        let s = &self.view.summary;
        let turns_val = if filtered {
            format!("{}/{}", s.requests, self.report.turns.len())
        } else {
            s.requests.to_string()
        };
        bar.kv("Turns ", turns_val, pal.bold(Color::White));
        bar.kv("Total ", fmt_tok(s.total_tokens), pal.bold(Color::Cyan));
        let hit_pct = s.cache_hit_pct();
        bar.kv(
            "Hit ",
            format_pct(hit_pct),
            pal.cache_hit_style(hit_pct).add_modifier(Modifier::BOLD),
        );
        if let Some(peak) = self.view.peak_context_tokens {
            bar.kv("Peak ", fmt_tok(peak), pal.bold(Color::White));
        }
        if self.view.show_cost && s.priced_requests > 0 {
            bar.kv(
                "Cost ",
                format_usd_short(s.priced_usd),
                pal.bold(Color::Green),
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
        bar.kv("Med ", format!("{spd}/{ttft}"), pal.bold(Color::White));

        if !filtered {
            if self.report.mid_session_misses > 0 {
                let usd = if self.report.mid_session_miss_usd > 0.0 {
                    format!(" ({})", format_usd_short(self.report.mid_session_miss_usd))
                } else {
                    String::new()
                };
                bar.kv_click(
                    "",
                    format!("{} miss{usd}", self.report.mid_session_misses),
                    pal.bold(Color::Red),
                    Some(DetailCmd::ToggleMisses),
                );
            }
            let diag = &self.report.diagnostics.total;
            if diag.compaction_steps > 0 {
                bar.kv(
                    "",
                    format!("{} compact", diag.compaction_steps),
                    pal.bold(Color::Yellow),
                );
            }
            if let Some(retries) = format_retry_compact(diag, pal.ascii) {
                let color = if diag.retries_429 > 0 {
                    Color::Red
                } else {
                    Color::Yellow
                };
                bar.kv("", retries, pal.bold(color));
            }
            if diag.error_steps > 0 {
                bar.kv(
                    "",
                    format!("{} err", diag.error_steps),
                    pal.bold(Color::Red),
                );
            }
        }

        let (line, hits) = bar.finish();
        frame.render_widget(Paragraph::new(line).block(block), area);
        hits
    }

    fn draw_turns_pane(&mut self, frame: &mut Frame<'_>, area: Rect, pal: &Palette) -> TableHit {
        let active = self.active_pane == DetailPane::Turns;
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
            " 1. Turns ({count_label} {} {}) ",
            pal.sep(),
            self.sort.label(pal.ascii)
        );

        if self.view.turn_indices.is_empty() {
            let msg = if self.has_active_filters() {
                "  No turns match active filters (press Esc to clear)."
            } else {
                "  No turns recorded in this conversation."
            };
            return render_empty_pane(frame, area, Some((title, active)), msg, pal);
        }

        let inner_w = usize::from(area.width.saturating_sub(2));
        self.last_turns_inner_w = Some(inner_w);
        let has_footer = usize::from(area.height.saturating_sub(2)) >= 5;
        let cols = self.visible_turn_columns(inner_w);
        let specs: Vec<_> = cols
            .iter()
            .map(|&c| turn_col_spec(c, self.view.multi_day, self.sort.field == c))
            .collect();
        let widths: Vec<Constraint> = specs.iter().map(|s| s.0).collect();
        let header = Row::new(cols.iter().zip(specs.iter()).map(|(&c, &(_, right))| {
            sort_header_cell(
                c.header_label(),
                self.sort.field == c,
                self.sort.dir,
                right,
                pal,
            )
        }))
        .style(pal.dim());
        self.turns_header_hits = compute_header_hits(area, &cols, &widths, true);

        let val_style = pal.bold(Color::Cyan);
        let s = &self.view.summary;
        let summary_hit = s.cache_hit_pct();
        let summary_cache = s.cache_read_tokens.saturating_add(s.cache_write_tokens);
        let footer = has_footer.then(|| {
            let cells = cols.iter().map(|col| match col {
                TurnSortField::Turn => right_cell("Tot", val_style),
                TurnSortField::Time => Cell::from(format!("{}t", s.requests)).style(val_style),
                TurnSortField::Model => Cell::from(""),
                TurnSortField::Context => right_cell(
                    self.view
                        .peak_context_tokens
                        .map_or_else(|| "-".into(), fmt_tok),
                    val_style,
                ),
                TurnSortField::Input => right_cell(fmt_tok(s.input_tokens), val_style),
                TurnSortField::Cache => right_cell(fmt_tok(summary_cache), val_style),
                TurnSortField::Output => right_cell(fmt_tok(s.output_tokens), val_style),
                TurnSortField::CacheHit => right_cell(
                    format_pct(summary_hit),
                    pal.cache_hit_style(summary_hit)
                        .add_modifier(Modifier::BOLD),
                ),
                TurnSortField::Speed => right_cell(
                    self.view
                        .median_tok_per_sec
                        .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                    val_style,
                ),
                TurnSortField::Ttft => right_cell(
                    self.view
                        .median_ttft_secs
                        .map_or_else(|| "-".into(), format_ttft_compact),
                    val_style,
                ),
                TurnSortField::Cost => right_cell(
                    if s.priced_requests > 0 {
                        format_usd_short(s.priced_usd)
                    } else {
                        "-".into()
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
                let cache_tot = t.cache_read_tokens.saturating_add(t.cache_write_tokens);
                let cells = cols.iter().map(|col| match col {
                    TurnSortField::Turn => right_cell(format!("#{}", t.index), pal.dim()),
                    TurnSortField::Time => Cell::from(
                        format_turn_time(t.timestamp_local.as_deref(), self.view.multi_day)
                            .to_string(),
                    ),
                    TurnSortField::Model => {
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
                    TurnSortField::Context => {
                        right_cell(fmt_tok(turn_prompt_context(t)), Style::default())
                    }
                    TurnSortField::Input => right_cell(fmt_tok(t.input_tokens), Style::default()),
                    TurnSortField::Cache => right_cell(fmt_tok(cache_tot), Style::default()),
                    TurnSortField::Output => right_cell(fmt_tok(t.output_tokens), Style::default()),
                    TurnSortField::CacheHit => right_cell(
                        format_pct(t.cache_hit_pct),
                        pal.cache_hit_style(t.cache_hit_pct),
                    ),
                    TurnSortField::Speed => right_cell(
                        t.tok_per_sec
                            .map_or_else(|| "-".into(), |v| format!("{v:.0}")),
                        if t.tok_per_sec.is_some() {
                            Style::default()
                        } else {
                            pal.dim()
                        },
                    ),
                    TurnSortField::Ttft => right_cell(
                        t.ttft_secs.map_or_else(|| "-".into(), format_ttft_compact),
                        ttft_style(t.ttft_secs, pal),
                    ),
                    TurnSortField::Cost => right_cell(
                        t.priced_usd.map_or_else(|| "-".into(), format_usd_short),
                        cost_style(t.priced_usd, pal),
                    ),
                });
                Row::new(cells)
            })
            .collect();

        PaneTable::new(rows, widths, self.turn_idx, active)
            .titled(title)
            .header(header)
            .footer(footer)
            .render(frame, area, &mut self.turns_table, pal)
    }

    fn draw_turn_detail_pane(&self, frame: &mut Frame<'_>, area: Rect, pal: &Palette) {
        let Some(&raw_idx) = self.view.turn_indices.get(self.turn_idx) else {
            let _ = render_empty_pane(
                frame,
                area,
                Some((" 2. Turn Detail ".to_string(), false)),
                "  Select a turn to inspect.",
                pal,
            );
            return;
        };

        let (t, sep) = (&self.report.turns[raw_idx], pal.sep());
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
                Span::styled(
                    format!(" {} {sep} ", t.timestamp_local.as_deref().unwrap_or("-")),
                    pal.dim(),
                ),
                Span::styled(
                    t.priced_usd.map_or_else(|| "-".into(), format_usd_short),
                    pal.bold(Color::Green),
                ),
            ]),
            Line::from(vec![
                Span::raw(" "),
                owner_span,
                Span::styled(
                    format!(
                        " {sep} {} {sep} ",
                        t.tok_per_sec
                            .map_or_else(|| "-".into(), |s| format!("{s:.1} tok/s"))
                    ),
                    pal.dim(),
                ),
                Span::styled(
                    t.ttft_secs.map_or_else(|| "-".into(), format_ttft_compact),
                    ttft_style(t.ttft_secs, pal),
                ),
            ]),
            Line::from(vec![
                Span::styled(" Ctx ", pal.dim()),
                Span::styled(fmt_tok(turn_prompt_context(t)), pal.bold(Color::Cyan)),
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
            Paragraph::new(lines).block(pal.pane_block(format!(" 2. Turn #{} ", t.index), false)),
            area,
        );
    }

    fn draw_breakdown_pane(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> TableHit {
        let has_subs = !self.report.subagents.is_empty();
        let title = match self.right_tab {
            RightTab::Models => {
                let hint = if has_subs { " (v)" } else { "" };
                format!(" 3. Models ({}){hint} ", self.report.models.len())
            }
            RightTab::Subagents => format!(" 3. Subagents ({}) (v) ", self.report.subagents.len()),
        };

        let show_cost = self.report.totals.priced_requests > 0;
        let make_entry =
            |label: String, base_style: Style, c: &dyn UsageCounters, filtered: bool| {
                let (value, value_dim) = if show_cost {
                    if c.priced_turns() > 0 {
                        (format_usd_short(c.priced_usd()), false)
                    } else {
                        ("-".into(), true)
                    }
                } else {
                    (fmt_tok(c.total_tokens()), false)
                };
                BreakdownEntry {
                    label,
                    base_style,
                    turns: Some(c.turns()),
                    value,
                    value_dim,
                    cache_hit_pct: c.cache_hit_pct(),
                    filtered,
                }
            };

        let entries = match self.right_tab {
            RightTab::Models => self
                .report
                .models
                .iter()
                .map(|m| {
                    make_entry(
                        m.model.clone(),
                        Style::default(),
                        m,
                        self.model_filter.as_deref() == Some(m.model.as_str()),
                    )
                })
                .collect(),
            RightTab::Subagents => self
                .report
                .subagents
                .iter()
                .map(|sub| {
                    let label = format_subagent_short_label(
                        &sub.conversation_id,
                        sub.agent_name.as_deref(),
                    );
                    make_entry(
                        label,
                        pal.fg(Color::Magenta),
                        &sub.summary,
                        self.subagent_filter.as_deref() == Some(sub.conversation_id.as_str()),
                    )
                })
                .collect(),
        };

        render_breakdown_pane(
            frame,
            area,
            (title, "  No entries recorded."),
            (
                entries,
                7,
                self.active_pane == DetailPane::Breakdown,
                self.breakdown_idx,
            ),
            &mut self.breakdown_table,
            pal,
        )
    }

    fn draw_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        has_back: bool,
        pal: &Palette,
    ) -> ClickRegions<DetailCmd> {
        use DetailCmd as C;
        let filtered = self.has_active_filters();
        let wide = !filtered && area.width >= 92;
        let prefix = wide.then_some(pal.sym("j/k Select", "↑↓/jk Select"));
        let items = [
            (filtered, "Esc Clear", C::ClearAllFilters),
            (true, "c Convs", C::OpenConversations),
            (true, "y Copy ID", C::CopyId),
            (true, "s/S Sort", C::CycleSortField),
            (true, "m Misses", C::ToggleMisses),
            (
                wide && !self.report.subagents.is_empty(),
                "v Models/Sub",
                C::ToggleRightTab,
            ),
            (true, "Tab Pane", C::TogglePane),
            (filtered || wide, "r Refresh", C::Refresh),
            (has_back, "b Back", C::Back),
            (true, "q Quit", C::Quit),
        ];
        render_footer_items(frame, area, self.status_msg.as_deref(), pal, prefix, &items)
    }
}

fn turn_col_spec(col: TurnSortField, multi_day: bool, active: bool) -> (Constraint, bool) {
    let right = !matches!(col, TurnSortField::Time | TurnSortField::Model);
    let constraint = match col {
        TurnSortField::Turn => Constraint::Length(4),
        TurnSortField::Time => Constraint::Length(if multi_day { 11 } else { 8 }),
        TurnSortField::Model => Constraint::Min(12),
        TurnSortField::Context | TurnSortField::CacheHit | TurnSortField::Ttft => {
            Constraint::Length(6)
        }
        TurnSortField::Input | TurnSortField::Cache => {
            Constraint::Length(if active { 7 } else { 6 })
        }
        TurnSortField::Output => Constraint::Length(5),
        TurnSortField::Speed => Constraint::Length(if active { 7 } else { 5 }),
        TurnSortField::Cost => Constraint::Length(7),
    };
    (constraint, right)
}

fn turn_columns(
    inner_w: usize,
    show_model: bool,
    show_cost: bool,
    multi_day: bool,
) -> Vec<TurnSortField> {
    use TurnSortField::*;
    let extra = usize::from(show_model) * 14 + usize::from(multi_day) * 3;
    let base: &[TurnSortField] = if inner_w >= 72 + extra {
        &[
            Turn, Time, Model, Context, Input, Cache, Output, CacheHit, Speed, Ttft, Cost,
        ]
    } else if inner_w >= 58 + extra {
        &[
            Turn, Time, Model, Context, Output, CacheHit, Speed, Ttft, Cost,
        ]
    } else if inner_w >= 46 + extra {
        &[Turn, Time, Model, Context, CacheHit, Ttft, Cost]
    } else {
        &[Turn, Time, Context, CacheHit, Cost]
    };
    base.iter()
        .copied()
        .filter(|&c| (show_model || c != Model) && (show_cost || c != Cost))
        .collect()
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
