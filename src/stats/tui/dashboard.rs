//! Global usage dashboard screen (`agy-statusline stats`).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use jiff::civil::Date;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, Paragraph, Row, TableState};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::{
    compute_header_hits, render_breakdown_pane, render_empty_pane, render_footer_items, right_cell,
    sort_header_cell, split_two_pane, step_cycle, step_idx, token_breakdown_lines, BreakdownEntry,
    ClickRegions, HeaderHits, Palette, PaneTable, ScreenAction, SpanBar, TableHit,
};
use crate::agy::quota::view::{classify_credit_severity, QuotaSeverity};
use crate::stats::metric::{
    format_grouped_u64, format_pct, format_usd_short, heatmap_level_f64, MetricValue, SortDir,
    StatsMetric, UsageCounters,
};
use crate::stats::query::{
    DailySort, HeatmapWeek, ModelScope, RangePreset, SourceFilter, StatsDataset, StatsQuery,
    StatsView, WEEKDAY_NAMES,
};
use crate::stats::render::{
    build_month_header, format_diagnostics_compact, format_quota_source_age,
    format_quota_window_brief, ASCII_HEATMAP, UNICODE_HEATMAP,
};
use crate::stats::{
    CreditSeverity, ModelStats, PeriodSummary, QuotaWindowReport, ScanDiagnostics, StatsQuotaReport,
};
use crate::sys::fmt::{format_tokens_string as fmt_tok, sanitize_inline_text, truncate_to_width};

const UNICODE_BAR_EIGHTHS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum StatsPane {
    #[default]
    Daily,
    Models,
}

impl StatsPane {
    const fn toggle(self) -> Self {
        match self {
            Self::Daily => Self::Models,
            Self::Models => Self::Daily,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashboardCmd {
    Metric(StatsMetric),
    StepMetric(isize),
    Range(RangePreset),
    CycleRange(isize),
    CycleSource,
    ClearModelFilter,
    OpenConversations,
    CycleSort,
    ToggleModelScope,
    ToggleFillEmpty,
    ToggleHeatmap,
    TogglePane,
    MoveActive(isize),
    JumpHome,
    JumpEnd,
    Activate,
    Esc,
    Refresh,
    Quit,
}

#[derive(Debug, Clone)]
struct HeatmapCellHit {
    rect: Rect,
    date: String,
    has_activity: bool,
}

#[derive(Default)]
struct DashboardHitMap {
    controls: ClickRegions<DashboardCmd>,
    heatmap: Vec<HeatmapCellHit>,
    daily: TableHit,
    daily_headers: HeaderHits<DailyCol>,
    models: TableHit,
    footer: ClickRegions<DashboardCmd>,
}

#[derive(Default)]
pub(super) struct DashboardScreen {
    query: StatsQuery,
    range_options: Vec<RangePreset>,
    active_pane: StatsPane,
    daily_idx: usize,
    selected_date: Option<String>,
    model_idx: usize,
    /// `None` = auto based on terminal height (`>= 32`), `Some(v)` = manual override via `g`.
    show_heatmap: Option<bool>,
    status_msg: Option<String>,
    loading: bool,
    view_dirty: bool,
    dataset: Option<StatsDataset>,
    view: Option<StatsView>,
    daily_table: TableState,
    models_table: TableState,
    hit_map: DashboardHitMap,
    pending_scan: Option<mpsc::Receiver<(StatsDataset, Duration)>>,
}

fn spawn_dataset_scan(
    roots: Vec<(&'static str, PathBuf)>,
    daemon_dirs: Vec<PathBuf>,
    cache_dir: Option<PathBuf>,
    now_unix_secs: u64,
    force_quota_refresh: bool,
) -> mpsc::Receiver<(StatsDataset, Duration)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let start = Instant::now();
        let ds = StatsDataset::collect(
            &roots,
            &daemon_dirs,
            cache_dir.as_deref(),
            now_unix_secs,
            force_quota_refresh,
        );
        let _ = tx.send((ds, start.elapsed()));
    });
    rx
}

impl DashboardScreen {
    fn init(initial_days: Option<u32>, initial_metric: StatsMetric) -> Self {
        let range = initial_days
            .filter(|&d| d > 0)
            .map_or(RangePreset::All, RangePreset::Days);
        Self {
            query: StatsQuery {
                range,
                metric: initial_metric,
                ..Default::default()
            },
            range_options: RangePreset::options_with_custom(initial_days),
            loading: true,
            view_dirty: true,
            ..Default::default()
        }
    }

    pub(super) fn new(
        roots: &[(&'static str, PathBuf)],
        daemon_dirs: &[PathBuf],
        cache_dir: Option<&Path>,
        days: Option<u32>,
        metric: StatsMetric,
        now_unix_secs: u64,
    ) -> Self {
        let mut screen = Self::init(days, metric);
        screen.pending_scan = Some(spawn_dataset_scan(
            roots.to_vec(),
            daemon_dirs.to_vec(),
            cache_dir.map(Path::to_path_buf),
            now_unix_secs,
            false,
        ));
        screen
    }

    pub(super) fn active_metric(&self) -> StatsMetric {
        self.query.metric
    }

    fn is_heatmap_visible(&self, terminal_height: u16) -> bool {
        self.show_heatmap.unwrap_or(terminal_height >= 32)
    }

    fn active_models<'a>(&self, view: &'a StatsView) -> &'a [ModelStats] {
        match self.query.model_scope {
            ModelScope::SelectedDay => view
                .selected_day
                .as_ref()
                .map_or(&[][..], |d| d.models.as_slice()),
            ModelScope::Window => view.window_models.as_slice(),
        }
    }

    fn mark_query_dirty(&mut self) {
        self.view_dirty = true;
        self.status_msg = None;
    }

    fn sync_with_view(&mut self, view: &StatsView) {
        if let Some(day) = view.selected_day.as_ref() {
            self.daily_idx = view
                .daily_rows
                .iter()
                .position(|r| r.date == day.date)
                .unwrap_or(0);
            self.selected_date = Some(day.date.clone());
        } else {
            self.daily_idx = 0;
            self.selected_date = None;
        }
        self.model_idx = self
            .model_idx
            .min(self.active_models(view).len().saturating_sub(1));
        self.view_dirty = false;
    }

    /// Polls any in-flight background scan and recomputes the view if dirty.
    pub(super) fn poll_scan(&mut self) -> bool {
        if let Some(rx) = self.pending_scan.as_ref() {
            match rx.try_recv() {
                Ok((ds, elapsed)) => {
                    let is_refresh = self.dataset.is_some();
                    let (turns, dbs) = (ds.turn_count(), ds.sqlite.db_files);
                    self.dataset = Some(ds);
                    self.status_msg = is_refresh.then(|| {
                        format!(
                            "Refreshed {turns} turns across {dbs} DBs in {:.2}s",
                            elapsed.as_secs_f64()
                        )
                    });
                    self.loading = false;
                    self.view_dirty = true;
                    self.pending_scan = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.loading = false;
                    self.status_msg = Some("Background scan interrupted.".to_string());
                    self.pending_scan = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if self.view_dirty {
            if let Some(ds) = self.dataset.as_ref() {
                let computed = ds.compute_view(&self.query, self.selected_date.as_deref());
                self.sync_with_view(&computed);
                self.view = Some(computed);
            }
        }
        self.pending_scan.is_some()
    }

    pub(super) fn trigger_refresh(
        &mut self,
        roots: &[(&'static str, PathBuf)],
        daemon_dirs: &[PathBuf],
        cache_dir: Option<&Path>,
    ) {
        if self.pending_scan.is_none() {
            self.loading = true;
            self.status_msg = Some("Refreshing local AGY usage...".to_string());
            self.pending_scan = Some(spawn_dataset_scan(
                roots.to_vec(),
                daemon_dirs.to_vec(),
                cache_dir.map(Path::to_path_buf),
                crate::sys::time::unix_now_secs(),
                true,
            ));
        }
    }

    fn select_daily_row(&mut self, idx: usize) {
        let Some(v) = self.view.as_ref().filter(|v| !v.daily_rows.is_empty()) else {
            return;
        };
        let clamped = idx.min(v.daily_rows.len() - 1);
        let date = &v.daily_rows[clamped].date;
        self.active_pane = StatsPane::Daily;
        let changed = self.daily_idx != clamped || self.selected_date.as_deref() != Some(date);
        self.daily_idx = clamped;
        self.selected_date = Some(date.clone());
        if changed {
            self.model_idx = 0;
            self.view_dirty = true;
        }
    }

    fn move_daily(&mut self, delta: isize) {
        let len = self.view.as_ref().map_or(0, |v| v.daily_rows.len());
        if len > 0 {
            self.select_daily_row(step_idx(self.daily_idx, delta, len));
        }
    }

    fn move_model(&mut self, delta: isize) {
        let len = self
            .view
            .as_ref()
            .map_or(0, |v| self.active_models(v).len());
        if len > 0 {
            self.active_pane = StatsPane::Models;
            self.model_idx = step_idx(self.model_idx, delta, len);
        }
    }

    fn toggle_model_filter(&mut self, idx: usize) {
        let Some(name) = self
            .view
            .as_ref()
            .and_then(|v| self.active_models(v).get(idx))
            .map(|m| m.model.clone())
        else {
            return;
        };
        self.active_pane = StatsPane::Models;
        self.model_idx = idx;
        self.query.model_filter =
            (self.query.model_filter.as_deref() != Some(name.as_str())).then_some(name);
        self.mark_query_dirty();
    }

    fn select_range(&mut self, range: RangePreset) {
        if self.query.range != range {
            self.query.range = range;
            self.daily_idx = 0;
            self.mark_query_dirty();
        }
    }

    fn select_heatmap_date(&mut self, date: &str, has_activity: bool) {
        if let Some(idx) = self
            .view
            .as_ref()
            .and_then(|v| v.daily_rows.iter().position(|r| r.date == date))
        {
            self.select_daily_row(idx);
        } else if has_activity && self.query.range != RangePreset::All {
            self.query.range = RangePreset::All;
            self.active_pane = StatsPane::Daily;
            self.selected_date = Some(date.to_string());
            self.model_idx = 0;
            self.mark_query_dirty();
        }
    }

    fn click_daily_header(&mut self, col: DailyCol) {
        let cur = self.query.sort;
        let next = match col {
            DailyCol::Date if cur == DailySort::DateDesc => DailySort::DateAsc,
            DailyCol::CacheHit if cur != DailySort::CacheHitAsc => DailySort::CacheHitAsc,
            DailyCol::Metric if cur != DailySort::MetricDesc => DailySort::MetricDesc,
            DailyCol::Date | DailyCol::CacheHit | DailyCol::Metric => DailySort::DateDesc,
            _ => return,
        };
        if self.query.sort != next {
            self.query.sort = next;
            self.mark_query_dirty();
        }
    }

    fn apply_cmd(&mut self, cmd: DashboardCmd, term_h: u16) -> ScreenAction {
        match cmd {
            DashboardCmd::Metric(_) | DashboardCmd::StepMetric(_) => {
                let next = match cmd {
                    DashboardCmd::Metric(m) => m,
                    DashboardCmd::StepMetric(dir) => self.query.metric.step(dir),
                    _ => unreachable!(),
                };
                if self.query.metric != next {
                    self.query.metric = next;
                    self.mark_query_dirty();
                }
            }
            DashboardCmd::Range(r) => self.select_range(r),
            DashboardCmd::CycleRange(dir) => {
                let next = step_cycle(&self.range_options, self.query.range, dir, self.query.range);
                self.select_range(next);
            }
            DashboardCmd::CycleSource => {
                self.query.source_filter = self.query.source_filter.next();
                self.mark_query_dirty();
            }
            DashboardCmd::ClearModelFilter => {
                if self.query.model_filter.take().is_some() {
                    self.mark_query_dirty();
                }
            }
            DashboardCmd::CycleSort => {
                self.query.sort = self.query.sort.next();
                self.mark_query_dirty();
            }
            DashboardCmd::ToggleModelScope => {
                self.query.model_scope = self.query.model_scope.toggle();
                self.model_idx = 0;
                self.status_msg = None;
            }
            DashboardCmd::ToggleFillEmpty => {
                self.query.fill_empty_days = !self.query.fill_empty_days;
                self.mark_query_dirty();
            }
            DashboardCmd::ToggleHeatmap => {
                self.show_heatmap = Some(!self.is_heatmap_visible(term_h));
            }
            DashboardCmd::TogglePane => self.active_pane = self.active_pane.toggle(),
            DashboardCmd::MoveActive(delta) => match self.active_pane {
                StatsPane::Daily => self.move_daily(delta),
                StatsPane::Models => self.move_model(delta),
            },
            DashboardCmd::JumpHome => match self.active_pane {
                StatsPane::Daily => self.select_daily_row(0),
                StatsPane::Models => self.model_idx = 0,
            },
            DashboardCmd::JumpEnd => match self.active_pane {
                StatsPane::Daily => {
                    let len = self.view.as_ref().map_or(0, |v| v.daily_rows.len());
                    if len > 0 {
                        self.select_daily_row(len - 1);
                    }
                }
                StatsPane::Models => {
                    let len = self
                        .view
                        .as_ref()
                        .map_or(0, |v| self.active_models(v).len());
                    self.model_idx = len.saturating_sub(1);
                }
            },
            DashboardCmd::Activate if self.view.is_some() => match self.active_pane {
                StatsPane::Models => self.toggle_model_filter(self.model_idx),
                StatsPane::Daily => self.active_pane = StatsPane::Models,
            },
            DashboardCmd::Activate => {}
            DashboardCmd::Esc => {
                if self.query.model_filter.take().is_some() {
                    self.mark_query_dirty();
                } else {
                    return ScreenAction::Quit;
                }
            }
            DashboardCmd::OpenConversations => return ScreenAction::OpenConversations,
            DashboardCmd::Refresh => return ScreenAction::Refresh,
            DashboardCmd::Quit => return ScreenAction::Quit,
        }
        ScreenAction::Continue
    }

    pub(super) fn handle_key(
        &mut self,
        code: KeyCode,
        mods: KeyModifiers,
        term_h: u16,
    ) -> ScreenAction {
        if matches!(code, KeyCode::Char('c' | 'C') if mods.contains(KeyModifiers::CONTROL)) {
            return ScreenAction::Quit;
        }
        let page = self.hit_map.daily.data_rows.max(5) as isize;
        let cmd = match code {
            KeyCode::Char('q') => DashboardCmd::Quit,
            KeyCode::Esc => DashboardCmd::Esc,
            KeyCode::Char('r') => DashboardCmd::Refresh,
            KeyCode::Char('c') => DashboardCmd::OpenConversations,
            KeyCode::Char(c @ '1'..='5') => {
                let Some(&m) = StatsMetric::ALL.get((c as u8 - b'1') as usize) else {
                    return ScreenAction::Continue;
                };
                DashboardCmd::Metric(m)
            }
            KeyCode::Char('[') => DashboardCmd::StepMetric(-1),
            KeyCode::Char(']') => DashboardCmd::StepMetric(1),
            KeyCode::Char('t') => DashboardCmd::CycleRange(1),
            KeyCode::Char('T') => DashboardCmd::CycleRange(-1),
            KeyCode::Char('s') => DashboardCmd::CycleSort,
            KeyCode::Char('v') => DashboardCmd::ToggleModelScope,
            KeyCode::Char('f') => DashboardCmd::CycleSource,
            KeyCode::Char('z') => DashboardCmd::ToggleFillEmpty,
            KeyCode::Char('g') => DashboardCmd::ToggleHeatmap,
            KeyCode::Tab | KeyCode::BackTab => DashboardCmd::TogglePane,
            KeyCode::Up | KeyCode::Char('k') => DashboardCmd::MoveActive(-1),
            KeyCode::Down | KeyCode::Char('j') => DashboardCmd::MoveActive(1),
            KeyCode::PageUp => DashboardCmd::MoveActive(-page),
            KeyCode::PageDown => DashboardCmd::MoveActive(page),
            KeyCode::Home => DashboardCmd::JumpHome,
            KeyCode::End => DashboardCmd::JumpEnd,
            KeyCode::Enter => DashboardCmd::Activate,
            _ => return ScreenAction::Continue,
        };
        self.apply_cmd(cmd, term_h)
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, term_h: u16) -> ScreenAction {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.status_msg = None;
                let dir = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    -1
                } else {
                    1
                };
                if self.hit_map.models.contains(pos) {
                    self.move_model(dir);
                } else {
                    self.move_daily(dir * 3);
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if self.hit_map.controls.hit(pos) == Some(DashboardCmd::CycleRange(1)) {
                    return self.apply_cmd(DashboardCmd::CycleRange(-1), term_h);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_msg = None;
                if let Some(cmd) = self
                    .hit_map
                    .controls
                    .hit(pos)
                    .or_else(|| self.hit_map.footer.hit(pos))
                {
                    return self.apply_cmd(cmd, term_h);
                }
                if self.view.is_none() {
                    return ScreenAction::Continue;
                }
                if let Some(cell) = self
                    .hit_map
                    .heatmap
                    .iter()
                    .find(|c| c.rect.contains(pos))
                    .cloned()
                {
                    self.select_heatmap_date(&cell.date, cell.has_activity);
                } else if self.hit_map.daily.contains(pos) {
                    self.active_pane = StatsPane::Daily;
                    if mouse.row == self.hit_map.daily.pane.y {
                        return self.apply_cmd(DashboardCmd::CycleSort, term_h);
                    } else if let Some(col) = self.hit_map.daily_headers.col_at(pos) {
                        self.click_daily_header(col);
                    } else if let Some(target) = self.hit_map.daily.row_at(
                        pos,
                        self.daily_table.offset(),
                        self.view.as_ref().map_or(0, |v| v.daily_rows.len()),
                    ) {
                        self.select_daily_row(target);
                    }
                } else if self.hit_map.models.contains(pos) {
                    if mouse.row == self.hit_map.models.pane.y {
                        return self.apply_cmd(DashboardCmd::ToggleModelScope, term_h);
                    }
                    let was_active = self.active_pane == StatsPane::Models;
                    self.active_pane = StatsPane::Models;
                    let len = self
                        .view
                        .as_ref()
                        .map_or(0, |v| self.active_models(v).len());
                    if let Some(idx) =
                        self.hit_map
                            .models
                            .row_at(pos, self.models_table.offset(), len)
                    {
                        if was_active && self.model_idx == idx {
                            self.toggle_model_filter(idx);
                        } else {
                            self.model_idx = idx;
                        }
                    }
                }
            }
            _ => {}
        }
        ScreenAction::Continue
    }

    pub(super) fn draw(&mut self, frame: &mut Frame<'_>, pal: &Palette) {
        let area = frame.area();
        let show_heatmap = self.is_heatmap_visible(area.height) && area.width >= 96;
        let quota_opt = self
            .dataset
            .as_ref()
            .and_then(StatsDataset::quota)
            .filter(|q| q.has_visible_content());
        let quota_h: u16 = if quota_opt.is_some() && area.height >= 20 {
            if area.height >= 26 {
                3
            } else {
                1
            }
        } else {
            0
        };
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Length(quota_h),
            Constraint::Length(if show_heatmap { 11 } else { 3 }),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(area);

        let mut hit_map = DashboardHitMap {
            controls: self.draw_control_bar(frame, chunks[0], pal),
            ..Default::default()
        };
        if let Some(q) = quota_opt.filter(|_| quota_h > 0) {
            draw_quota_strip(frame, chunks[1], q, pal);
        }

        let diag = self
            .dataset
            .as_ref()
            .map_or_else(ScanDiagnostics::default, |d| d.diagnostics);
        if let Some(v) = self.view.as_ref() {
            if show_heatmap {
                let top =
                    Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                        .split(chunks[2]);
                self.draw_summary_card(frame, top[0], v, &diag, pal);
                hit_map.heatmap = self.draw_heatmap_pane(frame, top[1], v, pal);
            } else {
                self.draw_compact_summary(frame, chunks[2], v, &diag, pal);
            }

            let (left_area, right_areas) = split_two_pane(
                chunks[3],
                62,
                self.active_pane == StatsPane::Daily,
                (19, 11, 9),
                (16, 9, 7),
                5,
            );
            if let Some(left) = left_area {
                let (daily, daily_headers) = draw_daily_pane(
                    frame,
                    left,
                    self.active_pane == StatsPane::Daily,
                    &self.query,
                    self.daily_idx,
                    &mut self.daily_table,
                    v,
                    pal,
                );
                (hit_map.daily, hit_map.daily_headers) = (daily, daily_headers);
            }
            if let Some((detail_area, models_area)) = right_areas {
                draw_day_detail_pane(frame, detail_area, v, pal);
                let metric = self.query.metric;
                let entries = self
                    .active_models(v)
                    .iter()
                    .map(|m| BreakdownEntry {
                        label: m.model.clone(),
                        base_style: Style::default(),
                        turns: None,
                        value: metric.format_display(metric.extract(m), true),
                        value_dim: false,
                        cache_hit_pct: m.cache_hit_pct(),
                        filtered: self.query.model_filter.as_deref() == Some(m.model.as_str()),
                    })
                    .collect();
                hit_map.models = render_breakdown_pane(
                    frame,
                    models_area,
                    (
                        format!(" 3. Models [{}] (v) ", self.query.model_scope.label()),
                        "  No models recorded.",
                    ),
                    (
                        entries,
                        10,
                        self.active_pane == StatsPane::Models,
                        self.model_idx,
                    ),
                    &mut self.models_table,
                    pal,
                );
            }
        } else {
            let msg = if self.loading {
                "Scanning local AGY conversation databases & pricing cache..."
            } else {
                "No local AGY usage data found."
            };
            frame.render_widget(
                Paragraph::new(Line::styled(format!("  {msg}"), pal.bold(Color::Yellow)))
                    .block(pal.pane_block(" Loading ", true)),
                chunks[3],
            );
        }

        hit_map.footer = self.draw_footer_bar(frame, chunks[4], pal);
        self.hit_map = hit_map;
    }

    fn draw_control_bar(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> ClickRegions<DashboardCmd> {
        let sep = pal.sep();
        let title = match self.dataset.as_ref() {
            Some(ds) => format!(
                " agy-statusline stats {sep} Local {} ({}) {}",
                ds.today_local,
                ds.timezone,
                if self.loading { "[refreshing...] " } else { "" }
            ),
            None => " agy-statusline stats ".to_string(),
        };

        let block = pal.pane_block(title, false);
        let compact = area.width < 100;
        let mut bar = SpanBar::new(block.inner(area));

        bar.push(if compact { " " } else { " Metric: " }, pal.dim());
        for (idx, &preset) in StatsMetric::ALL.iter().enumerate() {
            let label = if compact {
                format!("{}:{}", idx + 1, preset.compact_label())
            } else {
                format!(" {}:{} ", idx + 1, preset.label())
            };
            if !bar.push_click(
                label,
                pal.pill(self.query.metric == preset),
                DashboardCmd::Metric(preset),
            ) {
                break;
            }
            let _ = bar.push(" ", Style::default());
        }

        if bar.push(format!(" {sep} "), pal.dim()) {
            if compact {
                let _ = bar.push_click(
                    format!("[{}]", self.query.range.label()),
                    pal.pill(true),
                    DashboardCmd::CycleRange(1),
                );
            } else {
                for &range in &self.range_options {
                    let active = self.query.range == range;
                    let text = if active {
                        format!("[{}]", range.label())
                    } else {
                        range.label()
                    };
                    if !bar.push_click(text, pal.pill(active), DashboardCmd::Range(range)) {
                        break;
                    }
                    let _ = bar.push(" ", Style::default());
                }
            }
        }

        if self
            .dataset
            .as_ref()
            .is_some_and(|d| d.has_cli && d.has_desktop)
            || self.query.source_filter != SourceFilter::All
        {
            let style = if self.query.source_filter == SourceFilter::All {
                pal.pill(false)
            } else {
                pal.bold(Color::Yellow)
            };
            let _ = bar.push_click(
                format!(" Src:{} ", self.query.source_filter.label()),
                style,
                DashboardCmd::CycleSource,
            );
        }

        if let Some(model) = self.query.model_filter.as_deref() {
            let _ = bar.push_click(
                format!(
                    " {} {} ",
                    pal.sym("x", "×"),
                    truncate_to_width(model, 18, pal.ellipsis())
                ),
                pal.filter_badge(),
                DashboardCmd::ClearModelFilter,
            );
        }

        let (line, hits) = bar.finish();
        frame.render_widget(Paragraph::new(line).block(block), area);
        hits
    }

    fn draw_summary_card(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        view: &StatsView,
        diag: &ScanDiagnostics,
        pal: &Palette,
    ) {
        let (metric, sep) = (self.query.metric, pal.sep());
        let title = format!(
            " Summary ({} {sep} {}) ",
            self.query.range.label(),
            metric.label()
        );
        let peak_str = view.peak_day.as_ref().map_or_else(
            || "-".to_string(),
            |(d, wd, val)| {
                format!(
                    "{} ({} {wd})",
                    metric.format_display(*val, true),
                    short_month_day(d)
                )
            },
        );
        let spd = view
            .median_tok_per_sec
            .map_or_else(|| "-".to_string(), |s| format!("{s:.1} tok/s"));
        let ttft = view
            .median_ttft_secs
            .map_or_else(|| "-".to_string(), |t| format!("{t:.2}s"));
        let cost = if view.summary.priced_requests > 0 {
            format_usd_short(view.summary.priced_usd)
        } else {
            "-".to_string()
        };
        let hit_pct = view.summary.cache_hit_pct();
        let kv = |k: &'static str, v: String, color: Color| {
            Line::from(vec![
                Span::styled(format!("  {k:<11} "), pal.dim()),
                Span::styled(v, pal.bold(color)),
            ])
        };

        let mut lines = vec![
            kv(
                "Total",
                metric.format_display(view.total_value, false),
                Color::Cyan,
            ),
            kv(
                "Daily Avg",
                format!(
                    "{} / active day",
                    metric.format_average(view.total_value, view.active_days)
                ),
                Color::Green,
            ),
            kv("Peak Day", peak_str, Color::Yellow),
            kv(
                "Active Days",
                format!("{} / {}d", view.active_days, view.span_days),
                Color::White,
            ),
            Line::from(vec![
                Span::styled(format!("  {:<11} ", "Turns / Hit"), pal.dim()),
                Span::styled(
                    format!("{} turns {sep} ", format_grouped_u64(view.summary.requests)),
                    pal.bold(Color::White),
                ),
                Span::styled(
                    format!("{} cache", format_pct(hit_pct)),
                    pal.cache_hit_style(hit_pct).add_modifier(Modifier::BOLD),
                ),
            ]),
            kv("Est. Cost", cost, Color::Green),
            kv("Speed/TTFT", format!("{spd} {sep} {ttft}"), Color::White),
        ];

        if let Some(model) = self.query.model_filter.as_deref() {
            lines.push(kv("Model", model.to_string(), Color::Yellow));
        } else if metric == StatsMetric::Cost && view.summary.unpriced_requests > 0 {
            lines.push(Line::styled(
                format!(
                    "  Note: {} unpriced turns excluded",
                    view.summary.unpriced_requests
                ),
                pal.dim(),
            ));
        }
        if let Some(diag_str) = format_diagnostics_compact(diag, pal.ascii) {
            lines.push(kv("Diag", diag_str, diag_color(diag)));
        }

        frame.render_widget(
            Paragraph::new(lines).block(pal.pane_block(title, false)),
            area,
        );
    }

    fn draw_compact_summary(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        view: &StatsView,
        diag: &ScanDiagnostics,
        pal: &Palette,
    ) {
        let metric = self.query.metric;
        let peak_str = view.peak_day.as_ref().map_or_else(
            || "-".to_string(),
            |(d, _, val)| {
                format!(
                    "{} ({})",
                    metric.format_display(*val, true),
                    short_month_day(d)
                )
            },
        );
        let hit_pct = view.summary.cache_hit_pct();
        let block = pal.pane_block(
            format!(
                " Summary ({} {} {}) ",
                self.query.range.label(),
                pal.sep(),
                metric.label()
            ),
            false,
        );
        let mut bar: SpanBar<()> = pal.span_bar(block.inner(area));
        bar.kv(
            "Total ",
            metric.format_display(view.total_value, true),
            pal.bold(Color::Cyan),
        );
        bar.kv(
            "Avg ",
            format!(
                "{}/d",
                metric.format_average(view.total_value, view.active_days)
            ),
            pal.bold(Color::Green),
        );
        bar.kv("Peak ", peak_str, pal.bold(Color::Yellow));
        bar.kv(
            "Hit ",
            format_pct(hit_pct),
            pal.cache_hit_style(hit_pct).add_modifier(Modifier::BOLD),
        );
        bar.kv(
            "Active ",
            format!("{}/{}d", view.active_days, view.span_days),
            pal.bold(Color::White),
        );
        if let Some(diag_str) = format_diagnostics_compact(diag, pal.ascii) {
            bar.kv("Diag ", diag_str, pal.bold(diag_color(diag)));
        }
        let (line, _) = bar.finish();
        frame.render_widget(Paragraph::new(line).block(block), area);
    }

    fn draw_heatmap_pane(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        view: &StatsView,
        pal: &Palette,
    ) -> Vec<HeatmapCellHit> {
        let (metric, sep) = (self.query.metric, pal.sep());
        let block = pal.pane_block(format!(" Activity (20w {sep} {}) ", metric.label()), false);
        let inner = block.inner(area);

        let max_weeks =
            (usize::from(inner.width).saturating_sub(6) / 3).min(view.heatmap_weeks.len());
        let visible_weeks: &[HeatmapWeek] =
            &view.heatmap_weeks[view.heatmap_weeks.len().saturating_sub(max_weeks)..];
        let glyphs = if pal.ascii {
            &ASCII_HEATMAP
        } else {
            &UNICODE_HEATMAP
        };
        let peak_mag = view
            .heatmap_peak
            .as_ref()
            .map_or(0.0, |(_, _, v)| v.magnitude());
        let peak_note = view.heatmap_peak.as_ref().map_or_else(
            || "no activity".to_string(),
            |(d, wd, val)| format!("peak {} on {d} ({wd})", metric.format_display(*val, true)),
        );

        let mut hdr_spans = vec![
            Span::styled(format!("  {peak_note} {sep} "), pal.fg(Color::White)),
            Span::styled("Less ", pal.dim()),
        ];
        for (lvl, glyph) in glyphs.iter().enumerate() {
            hdr_spans.extend([
                Span::styled(*glyph, pal.heatmap(lvl, false)),
                Span::raw(" "),
            ]);
        }
        hdr_spans.push(Span::styled("More", pal.dim()));

        let week_dates: Vec<Option<Date>> = visible_weeks
            .iter()
            .map(|w| w.week_start.parse().ok())
            .collect();
        let mut lines = Vec::with_capacity(9);
        lines.push(Line::from(hdr_spans));
        lines.push(Line::styled(
            format!("       {}", build_month_header(&week_dates)),
            pal.dim(),
        ));

        let mut cell_hits = Vec::new();
        for (wd_idx, wd_name) in WEEKDAY_NAMES.iter().enumerate() {
            let prefix = format!("  {wd_name}  ");
            let mut cur_x = inner.x.saturating_add(prefix.width() as u16);
            let row_y = inner.y.saturating_add(2 + wd_idx as u16);
            let mut row_spans = vec![Span::styled(prefix, pal.dim())];
            for (w_idx, week) in visible_weeks.iter().enumerate() {
                if let Some((date, val)) = &week.daily[wd_idx] {
                    let lvl = heatmap_level_f64(val.magnitude(), peak_mag);
                    let glyph = glyphs[lvl];
                    let gw = glyph.width() as u16;
                    if row_y < inner.bottom() && cur_x.saturating_add(gw) <= inner.right() {
                        cell_hits.push(HeatmapCellHit {
                            rect: Rect::new(cur_x, row_y, gw, 1),
                            date: date.clone(),
                            has_activity: val.is_positive(),
                        });
                    }
                    cur_x = cur_x.saturating_add(gw);
                    row_spans.push(Span::styled(
                        glyph,
                        pal.heatmap(lvl, self.selected_date.as_deref() == Some(date.as_str())),
                    ));
                } else {
                    cur_x = cur_x.saturating_add(2);
                    row_spans.push(Span::raw("  "));
                }
                if w_idx + 1 < visible_weeks.len() {
                    cur_x = cur_x.saturating_add(1);
                    row_spans.push(Span::raw(" "));
                }
            }
            lines.push(Line::from(row_spans));
        }

        frame.render_widget(Paragraph::new(lines).block(block), area);
        cell_hits
    }

    fn draw_footer_bar(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        pal: &Palette,
    ) -> ClickRegions<DashboardCmd> {
        use DashboardCmd as C;
        let filtered = self.query.model_filter.as_deref();
        let wide = filtered.is_none() && area.width >= 92;
        let has_both_src = self
            .dataset
            .as_ref()
            .is_some_and(|d| d.has_cli && d.has_desktop);
        let prefix = filtered.map(|m| format!("Filtered: {m}"));
        let items = [
            (filtered.is_some(), "Esc Clear", C::ClearModelFilter),
            (true, "1-5 Metric", C::StepMetric(1)),
            (true, "t Range", C::CycleRange(1)),
            (true, "c Convs", C::OpenConversations),
            (true, "s Sort", C::CycleSort),
            (wide, "v Day/Win", C::ToggleModelScope),
            (wide, "z Gaps", C::ToggleFillEmpty),
            (wide, "g Heatmap", C::ToggleHeatmap),
            (wide && has_both_src, "f Src", C::CycleSource),
            (filtered.is_none(), "Tab Pane", C::TogglePane),
            (filtered.is_some() || wide, "r Refresh", C::Refresh),
            (true, "q Quit", C::Quit),
        ];
        render_footer_items(
            frame,
            area,
            self.status_msg.as_deref(),
            pal,
            prefix.as_deref(),
            &items,
        )
    }
}

const fn diag_color(diag: &ScanDiagnostics) -> Color {
    if diag.retries_429 > 0 || diag.error_steps > 0 {
        Color::Red
    } else {
        Color::Yellow
    }
}

const fn credit_color(sev: CreditSeverity) -> Color {
    match sev {
        CreditSeverity::Critical => Color::Red,
        CreditSeverity::Low => Color::Yellow,
        CreditSeverity::Ok => Color::Green,
    }
}

fn render_hbar(value: f64, max: f64, width: usize, ascii: bool) -> String {
    if width == 0 || !value.is_finite() || !max.is_finite() || value <= 0.0 || max <= 0.0 {
        return String::new();
    }
    let ratio = (value / max).clamp(0.0, 1.0);
    if ascii {
        return "#".repeat(((ratio * width as f64).round() as usize).clamp(1, width));
    }
    let eighths = ((ratio * width as f64 * 8.0).round() as usize).clamp(1, width * 8);
    let mut s = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        s.push(UNICODE_BAR_EIGHTHS[eighths % 8]);
    }
    s
}

fn short_month_day(date: &str) -> &str {
    date.get(5..).unwrap_or(date)
}

fn quota_win_style(win: &QuotaWindowReport, pal: &Palette) -> Style {
    match win.severity() {
        QuotaSeverity::Critical => pal.bold(Color::Red),
        QuotaSeverity::Exhausting => pal.bold(Color::Yellow),
        QuotaSeverity::Warn => pal.fg(Color::Yellow),
        QuotaSeverity::Ok => pal.fg(Color::Green),
    }
}

fn draw_quota_strip(frame: &mut Frame<'_>, area: Rect, q: &StatsQuotaReport, pal: &Palette) {
    let sep_spaced = format!(" {} ", pal.sep());
    let clean_tier = q
        .plan_tier
        .as_deref()
        .map(sanitize_inline_text)
        .filter(|s| !s.is_empty());
    let mut header_meta = Vec::new();
    if let Some(ref tier) = clean_tier {
        header_meta.push(tier.clone());
    }
    if let Some(credits) = q.ai_credits {
        header_meta.push(format!("AI credits {credits}"));
    }
    header_meta.push(format_quota_source_age(q));

    let bordered = area.height >= 3;
    let block = bordered.then(|| {
        pal.pane_block(
            format!(" Quota ({}) ", header_meta.join(&sep_spaced)),
            false,
        )
    });
    let mut bar: SpanBar<()> = pal.span_bar(block.as_ref().map_or(area, |b| b.inner(area)));

    if !bordered {
        let mut head = vec![Span::styled("Quota ", pal.bold(Color::Cyan))];
        if let Some(ref tier) = clean_tier {
            head.push(Span::styled(format!("{tier} "), pal.bold(Color::White)));
        }
        if let Some(credits) = q.ai_credits {
            head.push(Span::styled(
                format!("cr:{credits} "),
                pal.bold(credit_color(classify_credit_severity(credits))),
            ));
        }
        head.push(Span::styled(
            format!("[{}]", format_quota_source_age(q)),
            pal.dim(),
        ));
        bar.sep_spans(head, None);
    }

    for pool in &q.pools {
        let mut group = vec![Span::styled(
            format!("{} ", pool.name),
            pal.bold(Color::White),
        )];
        for (win_opt, is_long) in [(&pool.short_window, false), (&pool.long_window, true)] {
            if let Some(win) = win_opt {
                if group.len() > 1 {
                    group.push(Span::styled(", ", pal.dim()));
                }
                group.push(Span::styled(
                    format_quota_window_brief(&pool.name, win, is_long),
                    quota_win_style(win, pal),
                ));
            }
        }
        if group.len() > 1 {
            bar.sep_spans(group, None);
        }
    }

    for credit in q.extra_credits() {
        let style = if credit.severity == CreditSeverity::Critical {
            pal.bold(Color::Red)
        } else {
            pal.fg(credit_color(credit.severity))
        };
        bar.sep_spans(
            vec![
                Span::styled(format!("{} ", credit.label), pal.dim()),
                Span::styled(credit.remaining_amount.to_string(), style),
            ],
            None,
        );
    }

    if bar.is_empty() {
        let _ = bar.push(
            format!(" {}", header_meta.join(&sep_spaced)),
            pal.fg(Color::White),
        );
    }

    let (line, _) = bar.finish();
    let mut para = Paragraph::new(line);
    if let Some(b) = block {
        para = para.block(b);
    }
    frame.render_widget(para, area);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DailyCol {
    Date,
    Wd,
    Turns,
    Input,
    Cache,
    Output,
    CacheHit,
    Metric,
    Share,
    Bar,
}

impl DailyCol {
    fn spec(
        self,
        metric_hdr: &'static str,
        narrow: bool,
        sort: DailySort,
    ) -> (&'static str, Option<SortDir>, bool, Option<u16>) {
        let active = match (self, sort) {
            (Self::Date, DailySort::DateDesc) | (Self::Metric, DailySort::MetricDesc) => {
                Some(SortDir::Desc)
            }
            (Self::Date, DailySort::DateAsc) | (Self::CacheHit, DailySort::CacheHitAsc) => {
                Some(SortDir::Asc)
            }
            _ => None,
        };
        let (label, right, width) = match self {
            Self::Date => ("Date", false, Some(10)),
            Self::Wd => ("Wd", false, Some(3)),
            Self::Turns => ("Turns", true, Some(6)),
            Self::Input => ("Input", true, Some(6)),
            Self::Cache => ("Cache", true, Some(6)),
            Self::Output => ("Output", true, Some(6)),
            Self::CacheHit => ("Cache%", true, Some(if active.is_some() { 8 } else { 6 })),
            Self::Metric => (
                metric_hdr,
                true,
                Some(if narrow && active.is_none() { 9 } else { 10 }),
            ),
            Self::Share => ("Share", true, Some(6)),
            Self::Bar => ("Bar", false, None),
        };
        (label, active, right, width)
    }
}

fn daily_columns(inner_w: usize) -> &'static [DailyCol] {
    use DailyCol::*;
    match inner_w {
        72.. => &[Date, Wd, Turns, Input, Cache, Output, CacheHit, Metric, Bar],
        48..72 => &[Date, Wd, CacheHit, Metric, Share, Bar],
        36..48 => &[Date, CacheHit, Metric, Bar],
        _ => &[Date, Metric, Bar],
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "daily pane borrows screen fields disjointly from hit_map during draw"
)]
fn draw_daily_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    active: bool,
    query: &StatsQuery,
    daily_idx: usize,
    table_state: &mut TableState,
    view: &StatsView,
    pal: &Palette,
) -> (TableHit, HeaderHits<DailyCol>) {
    let (metric, sort, sep) = (query.metric, query.sort, pal.sep());
    let title = format!(
        " 1. Daily Usage ({}d {sep} {} {sep} {}) ",
        view.daily_rows.len(),
        sort.label(pal.ascii),
        metric.label(),
    );
    if view.daily_rows.is_empty() {
        return (
            render_empty_pane(
                frame,
                area,
                Some((title, active)),
                "  No usage recorded in this window.",
                pal,
            ),
            HeaderHits::default(),
        );
    }

    let inner_w = usize::from(area.width.saturating_sub(2));
    let has_footer = usize::from(area.height.saturating_sub(2)) >= 5;
    let cols = daily_columns(inner_w);
    let total_mag = view.total_value.magnitude();
    let specs: Vec<_> = cols
        .iter()
        .map(|&c| c.spec(metric.label(), inner_w < 48, sort))
        .collect();
    let fixed_cols_w: usize = specs.iter().filter_map(|s| s.3.map(usize::from)).sum();
    let bar_w = inner_w
        .saturating_sub(2 + fixed_cols_w + cols.len().saturating_sub(1))
        .max(4);

    let header = Row::new(specs.iter().map(|&(label, dir, right, _)| {
        sort_header_cell(
            label,
            dir.is_some(),
            dir.unwrap_or(SortDir::Asc),
            right,
            pal,
        )
    }))
    .style(pal.dim());
    let widths: Vec<Constraint> = specs
        .iter()
        .map(|s| s.3.map_or(Constraint::Min(4), Constraint::Length))
        .collect();
    let header_hits = compute_header_hits(area, cols, &widths, true);

    let (bar_style, val_style) = (pal.fg(Color::Indexed(42)), pal.bold(Color::Cyan));
    let fmt_metric_cell = |col: &DailyCol,
                           s: &PeriodSummary,
                           mv: MetricValue,
                           row_style: Style,
                           m_style: Style,
                           hit_bold: bool|
     -> Option<Cell<'static>> {
        let cache = s.cache_read_tokens.saturating_add(s.cache_write_tokens);
        let hit = s.cache_hit_pct();
        let hit_style = if hit_bold {
            pal.cache_hit_style(hit).add_modifier(Modifier::BOLD)
        } else {
            pal.cache_hit_style(hit)
        };
        Some(match col {
            DailyCol::Turns => right_cell(s.requests.to_string(), row_style),
            DailyCol::Input => right_cell(fmt_tok(s.input_tokens), row_style),
            DailyCol::Cache => right_cell(fmt_tok(cache), row_style),
            DailyCol::Output => right_cell(fmt_tok(s.output_tokens), row_style),
            DailyCol::CacheHit => right_cell(format_pct(hit), hit_style),
            DailyCol::Metric => right_cell(metric.format_display(mv, true), m_style),
            _ => return None,
        })
    };

    let footer = has_footer.then(|| {
        let cells = cols.iter().map(|col| {
            fmt_metric_cell(
                col,
                &view.summary,
                view.total_value,
                val_style,
                val_style,
                true,
            )
            .unwrap_or_else(|| match col {
                DailyCol::Date => Cell::from("Total"),
                DailyCol::Share => {
                    right_cell(if total_mag > 0.0 { "100%" } else { "-" }, val_style)
                }
                _ => Cell::from(""),
            })
        });
        Row::new(cells).style(val_style)
    });

    let rows: Vec<Row<'static>> = view
        .daily_rows
        .iter()
        .map(|row| {
            let zero = row.summary.requests == 0;
            let row_style = if zero { pal.dim() } else { Style::default() };
            let m_style = if zero { pal.dim() } else { val_style };
            let bar = render_hbar(
                row.metric_value.magnitude(),
                view.daily_max,
                bar_w,
                pal.ascii,
            );
            let cells = cols.iter().map(|col| {
                fmt_metric_cell(
                    col,
                    &row.summary,
                    row.metric_value,
                    row_style,
                    m_style,
                    false,
                )
                .unwrap_or_else(|| match col {
                    DailyCol::Date => Cell::from(row.date.clone()),
                    DailyCol::Wd => Cell::from(row.weekday),
                    DailyCol::Share => {
                        let share = if total_mag > 0.0 {
                            format!("{:.1}%", (row.metric_value.magnitude() / total_mag) * 100.0)
                        } else {
                            "-".to_string()
                        };
                        right_cell(share, row_style)
                    }
                    DailyCol::Bar => Cell::from(bar.clone()).style(bar_style),
                    _ => Cell::from(""),
                })
            });
            Row::new(cells).style(row_style)
        })
        .collect();

    let table_hit = PaneTable::new(rows, widths, daily_idx, active)
        .titled(title)
        .header(header)
        .footer(footer)
        .render(frame, area, table_state, pal);
    (table_hit, header_hits)
}

fn draw_day_detail_pane(frame: &mut Frame<'_>, area: Rect, view: &StatsView, pal: &Palette) {
    let sep = pal.sep();
    let Some(day) = view.selected_day.as_ref() else {
        let _ = render_empty_pane(
            frame,
            area,
            Some((" 2. Day Detail ".to_string(), false)),
            "  Select a day to inspect.",
            pal,
        );
        return;
    };

    let s = &day.summary;
    let cost_str = StatsMetric::Cost.format_display(StatsMetric::Cost.extract(s), false);
    let spd = day
        .median_tok_per_sec
        .map_or_else(|| "-".to_string(), |v| format!("{v:.0}t/s"));
    let ttft = day
        .median_ttft_secs
        .map_or_else(|| "-".to_string(), |v| format!("{v:.2}s"));
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" Turns ", pal.dim()),
            Span::styled(format_grouped_u64(s.requests), pal.bold(Color::White)),
            Span::styled(format!(" {sep} Cost "), pal.dim()),
            Span::styled(cost_str, pal.bold(Color::Green)),
        ]),
        Line::from(vec![
            Span::styled(" Total ", pal.dim()),
            Span::styled(fmt_tok(s.total_tokens), pal.bold(Color::Cyan)),
            Span::styled(format!(" {sep} Hit "), pal.dim()),
            Span::styled(
                format_pct(s.cache_hit_pct()),
                pal.cache_hit_style(s.cache_hit_pct())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {sep} {spd} / {ttft}"), pal.dim()),
        ]),
    ];
    lines.extend(token_breakdown_lines(s, area, pal));
    frame.render_widget(
        Paragraph::new(lines)
            .block(pal.pane_block(format!(" 2. Day: {} ({}) ", day.date, day.weekday), false)),
        area,
    );
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
