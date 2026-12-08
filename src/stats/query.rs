//! In-memory dataset and dynamic multi-metric query engine for `agy-statusline stats`.
//!
//! Scans local SQLite conversation DBs once into [`StatsDataset`], then serves
//! [`StatsReport`] generation and sub-millisecond interactive TUI queries across
//! arbitrary metrics, time ranges, sort orders, sources, and model filters.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::sys::fs::canonical_or_self;
use crate::sys::git::resolve_git_common_dir;

use super::metric::{MetricValue, StatsMetric, UsageCounters};
use super::pricing::{round_usd_6, PricingCatalog};
use super::scan::{
    scan_sqlite_conversations_with_cache, ScanDiagnostics, UsageEvent, UsageSource,
    STATS_SCAN_CACHE_FILE,
};
use super::{
    activity_week_mondays, build_weekly_usage, finalize_models, load_pricing_blocking,
    ConversationListItem, ConversationStatus, DailyUsage, ModelAccumulator, ModelStats,
    PeriodSummary, QuotaCreditReport, QuotaPoolReport, QuotaWindowReport, SqliteStats,
    StatsQuotaReport, StatsReport, WindowSummaries, DAYS_PER_WEEK,
};
use crate::agy::db::compute_median;
use crate::agy::hub::{agy_usage_fallback_for, fetch_or_load_quota_snapshot_with, HubQuotaResult};
use crate::agy::quota::view::{summarize_quota_snapshot, QuotaCapacity, QuotaWindowView};
use crate::sys::time::{civil_date_from_unix_day, format_day, unix_secs_to_utc_date, TimeZoneSpec};

pub(super) const WEEKDAY_NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
/// Upper bound on calendar gap-fill span to prevent pathological allocations on huge `--days` or outlier timestamps.
const MAX_GAP_FILL_DAYS: i64 = 1096;

pub(super) fn weekday_name(day_idx: i64) -> &'static str {
    let idx = civil_date_from_unix_day(day_idx)
        .weekday()
        .to_monday_zero_offset() as usize;
    WEEKDAY_NAMES[idx]
}

/// Time window preset for interactive stats queries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(super) enum RangePreset {
    /// Rolling last `N` local calendar days including today (`N >= 1`).
    Days(u32),
    /// All recorded history.
    #[default]
    All,
}

impl RangePreset {
    /// Standard time window options in display order.
    pub(super) const STANDARD: &'static [Self] = &[
        Self::Days(7),
        Self::Days(14),
        Self::Days(30),
        Self::Days(90),
        Self::All,
    ];

    /// Builds the ordered range options list, inserting a custom `--days N` in ascending order when needed.
    pub(super) fn options_with_custom(custom_days: Option<u32>) -> Vec<Self> {
        let mut opts = Self::STANDARD.to_vec();
        if let Some(d) = custom_days.filter(|&d| d > 0) {
            let preset = Self::Days(d);
            if !opts.contains(&preset) {
                let pos = opts
                    .iter()
                    .position(|o| match o {
                        Self::Days(existing) => d < *existing,
                        Self::All => true,
                    })
                    .unwrap_or(opts.len());
                opts.insert(pos, preset);
            }
        }
        opts
    }

    /// Short pill label (e.g. `7d`, `30d`, `All`).
    pub(super) fn label(self) -> String {
        match self {
            Self::Days(d) => format!("{d}d"),
            Self::All => "All".to_string(),
        }
    }

    /// Inclusive lower bound day index (`None` for `All`).
    pub(super) fn cutoff_day(self, today_day_idx: i64) -> Option<i64> {
        match self {
            Self::Days(d) if d > 0 => Some(today_day_idx - i64::from(d - 1)),
            _ => None,
        }
    }
}

/// Sort order for the daily usage list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum DailySort {
    /// Newest date first (default).
    #[default]
    DateDesc,
    /// Chronological order (oldest first).
    DateAsc,
    /// Highest value under the active [`StatsMetric`] first.
    MetricDesc,
    /// Lowest prompt cache hit rate first (days without prompt tokens sink to the bottom).
    CacheHitAsc,
}

impl DailySort {
    pub(super) const fn next(self) -> Self {
        match self {
            Self::DateDesc => Self::DateAsc,
            Self::DateAsc => Self::MetricDesc,
            Self::MetricDesc => Self::CacheHitAsc,
            Self::CacheHitAsc => Self::DateDesc,
        }
    }

    pub(super) const fn label(self, ascii: bool) -> &'static str {
        match (self, ascii) {
            (Self::DateDesc, false) => "Date ↓",
            (Self::DateAsc, false) => "Date ↑",
            (Self::MetricDesc, false) => "Value ↓",
            (Self::CacheHitAsc, false) => "Cache% ↑",
            (Self::DateDesc, true) => "Date desc",
            (Self::DateAsc, true) => "Date asc",
            (Self::MetricDesc, true) => "Value desc",
            (Self::CacheHitAsc, true) => "Cache% asc",
        }
    }
}

/// Event origin filter (`All`, `CLI`, or `Desktop`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SourceFilter {
    #[default]
    All,
    Cli,
    Desktop,
}

impl SourceFilter {
    pub(super) const fn next(self) -> Self {
        match self {
            Self::All => Self::Cli,
            Self::Cli => Self::Desktop,
            Self::Desktop => Self::All,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Cli => "CLI",
            Self::Desktop => "Desk",
        }
    }

    pub(super) const fn matches(self, source: UsageSource) -> bool {
        match self {
            Self::All => true,
            Self::Cli => matches!(source, UsageSource::Cli),
            Self::Desktop => matches!(source, UsageSource::Desktop),
        }
    }
}

/// Scope displayed in the TUI Models pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ModelScope {
    /// Models used on the currently highlighted date.
    #[default]
    SelectedDay,
    /// Models aggregated across the active time window.
    Window,
}

impl ModelScope {
    pub(super) const fn toggle(self) -> Self {
        match self {
            Self::SelectedDay => Self::Window,
            Self::Window => Self::SelectedDay,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::SelectedDay => "Day",
            Self::Window => "Window",
        }
    }
}

/// Active interactive query parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct StatsQuery {
    pub(super) range: RangePreset,
    pub(super) metric: StatsMetric,
    pub(super) sort: DailySort,
    pub(super) model_filter: Option<String>,
    pub(super) source_filter: SourceFilter,
    pub(super) fill_empty_days: bool,
    pub(super) model_scope: ModelScope,
}

/// Single day row rendered in the Daily Usage table.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DailyRow {
    pub(super) day_idx: i64,
    pub(super) date: String,
    pub(super) weekday: &'static str,
    pub(super) summary: PeriodSummary,
    pub(super) metric_value: MetricValue,
    pub(super) median_tok_per_sec: Option<f64>,
    pub(super) median_ttft_secs: Option<f64>,
}

/// One Monday–Sunday week of metric-aware 20-week activity heatmap cells.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct HeatmapWeek {
    pub(super) week_start: String,
    pub(super) week_end: String,
    /// `(YYYY-MM-DD, MetricValue)` for Mon (`0`)..Sun (`6`); `None` for future days after `today_local`.
    pub(super) daily: [Option<(String, MetricValue)>; 7],
}

/// Detailed breakdown for the currently selected date.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DayDetail {
    pub(super) date: String,
    pub(super) weekday: &'static str,
    pub(super) summary: PeriodSummary,
    pub(super) metric_value: MetricValue,
    pub(super) median_tok_per_sec: Option<f64>,
    pub(super) median_ttft_secs: Option<f64>,
    pub(super) models: Vec<ModelStats>,
}

/// Computed view backing one frame of the interactive TUI (or metric-aware static heatmap).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatsView {
    pub(super) summary: PeriodSummary,
    pub(super) total_value: MetricValue,
    pub(super) active_days: usize,
    pub(super) span_days: usize,
    pub(super) peak_day: Option<(String, &'static str, MetricValue)>,
    pub(super) median_tok_per_sec: Option<f64>,
    pub(super) median_ttft_secs: Option<f64>,
    pub(super) daily_rows: Vec<DailyRow>,
    pub(super) daily_max: f64,
    pub(super) heatmap_weeks: Vec<HeatmapWeek>,
    pub(super) heatmap_peak: Option<(String, &'static str, MetricValue)>,
    pub(super) window_models: Vec<ModelStats>,
    pub(super) selected_day: Option<DayDetail>,
}

/// In-memory snapshot of all locally scanned usage events and environment metadata.
#[derive(Debug, Clone)]
pub(super) struct StatsDataset {
    pub(super) today_day_idx: i64,
    pub(super) today_local: String,
    pub(super) timezone: String,
    pub(super) today_utc: String,
    pub(super) first_active_date: Option<String>,
    pub(super) sqlite: SqliteStats,
    pub(super) quota: Option<StatsQuotaReport>,
    pub(super) diagnostics: ScanDiagnostics,
    events: Vec<UsageEvent>,
    pub(super) has_cli: bool,
    pub(super) has_desktop: bool,
}

fn quota_view_to_report(v: QuotaWindowView) -> QuotaWindowReport {
    let mut report = QuotaWindowReport {
        label: v.label,
        reset_compact: v.reset_compact,
        ..Default::default()
    };
    match v.capacity {
        QuotaCapacity::Percent {
            remaining_pct,
            pace_behind,
            burn,
            will_exhaust_before_reset,
        } => {
            report.remaining_pct = remaining_pct;
            report.pace_behind = pace_behind;
            report.burn_rate_pct_per_hr = burn.burn_rate_pct_per_hr;
            report.eta_secs = burn.eta_secs;
            report.will_exhaust_before_reset = will_exhaust_before_reset;
        }
        QuotaCapacity::Credits(amt) => report.remaining_amount = Some(amt),
    }
    report
}

fn build_stats_quota_report(res: HubQuotaResult, now_unix_secs: u64) -> Option<StatsQuotaReport> {
    let snap = res.snapshot;
    let summary = summarize_quota_snapshot(&snap, now_unix_secs);
    let report = StatsQuotaReport {
        source: snap.source.wire_str().to_string(),
        from_cache: res.from_cache,
        updated_at: snap.updated_at,
        age_secs: now_unix_secs.saturating_sub(snap.updated_at),
        plan_tier: snap.display_plan_tier(),
        ai_credits: snap.ai_credits,
        pools: summary
            .pools
            .into_iter()
            .map(|p| QuotaPoolReport {
                name: p.name,
                short_window: p.short_window.map(quota_view_to_report),
                long_window: p.long_window.map(quota_view_to_report),
            })
            .collect(),
        credits: summary
            .credits
            .into_iter()
            .map(|c| QuotaCreditReport {
                key: c.key,
                label: c.label,
                remaining_amount: c.remaining_amount,
                reset_compact: c.reset_compact,
                severity: c.severity,
            })
            .collect(),
    };
    report.has_visible_content().then_some(report)
}

/// Precomputed directory & Git worktree matcher for `--cwd` / TUI `w` filtering.
#[derive(Debug, Clone)]
pub(in crate::stats) struct CwdMatcher {
    target_dir: PathBuf,
    target_git_common: Option<PathBuf>,
}

impl CwdMatcher {
    pub(in crate::stats) fn new(dir: &Path) -> Self {
        let target_dir = canonical_or_self(dir);
        let target_git_common = resolve_git_common_dir(&target_dir);
        Self {
            target_dir,
            target_git_common,
        }
    }

    pub(in crate::stats) fn matches_paths(
        &self,
        workspace_paths: &[String],
        git_cache: &mut HashMap<String, Option<PathBuf>>,
    ) -> bool {
        for raw_ws in workspace_paths {
            let norm_ws = canonical_or_self(Path::new(raw_ws));
            if norm_ws.starts_with(&self.target_dir) {
                return true;
            }
            if let Some(target_common) = self.target_git_common.as_ref() {
                let ws_common = git_cache
                    .entry(raw_ws.clone())
                    .or_insert_with(|| resolve_git_common_dir(&norm_ws));
                if ws_common.as_ref() == Some(target_common) {
                    return true;
                }
            } else if self.target_dir.starts_with(&norm_ws) {
                // Only match ancestor workspaces when not inside a Git repo so a session opened
                // in a broad parent directory (e.g. `~`) does not match unrelated nested repos.
                return true;
            }
        }
        false
    }
}

/// One workspace group for grouped conversation listing (`--group` / TUI `W`).
#[derive(Debug, Clone)]
pub(in crate::stats) struct WorkspaceConversationGroup {
    pub(in crate::stats) label: String,
    pub(in crate::stats) path: Option<String>,
    pub(in crate::stats) indices: Vec<usize>,
    pub(in crate::stats) total_tokens: u64,
    pub(in crate::stats) priced_usd: f64,
    pub(in crate::stats) has_priced: bool,
}

/// Groups `ordered_indices` into workspace buckets ordered by each bucket's first appearing item.
pub(in crate::stats) fn group_conversations_by_workspace(
    items: &[ConversationListItem],
    ordered_indices: &[usize],
) -> Vec<WorkspaceConversationGroup> {
    let mut group_pos: HashMap<String, usize> = HashMap::new();
    let mut groups: Vec<WorkspaceConversationGroup> = Vec::new();

    for &idx in ordered_indices {
        let it = &items[idx];
        let (key, label, path) = if let Some(first_path) = it.workspace_paths.first() {
            let lbl = it.workspace.clone().unwrap_or_else(|| first_path.clone());
            (first_path.clone(), lbl, Some(first_path.clone()))
        } else if let Some(ws) = it.workspace.as_deref() {
            (format!("name:{ws}"), ws.to_string(), None)
        } else {
            (String::new(), "(no workspace)".to_string(), None)
        };

        let g_idx = *group_pos.entry(key).or_insert_with(|| {
            let pos = groups.len();
            groups.push(WorkspaceConversationGroup {
                label,
                path,
                indices: Vec::new(),
                total_tokens: 0,
                priced_usd: 0.0,
                has_priced: false,
            });
            pos
        });
        let g = &mut groups[g_idx];
        g.indices.push(idx);
        g.total_tokens = g.total_tokens.saturating_add(it.total_tokens);
        if let Some(usd) = it.priced_usd {
            g.priced_usd += usd;
            g.has_priced = true;
        }
    }

    groups
}

/// Filters and fuzzy-ranks historical conversations using `nucleo-matcher` (shared by TUI and CLI).
///
/// Preserves chronological newest-first order when `query` is empty; ranks by fuzzy relevance
/// score descending (tie-breaking by `last_modified_secs` descending) when `query` is non-empty.
pub(in crate::stats) fn filter_and_rank_conversations(
    items: &[ConversationListItem],
    query: &str,
    show_subagents: bool,
    source_filter: SourceFilter,
    cwd_filter: Option<&Path>,
) -> Vec<usize> {
    let trimmed = query.trim();
    let cwd_matcher = cwd_filter.map(CwdMatcher::new);
    let mut git_cache: HashMap<String, Option<PathBuf>> = HashMap::new();
    let candidates: Vec<(usize, &ConversationListItem)> = items
        .iter()
        .enumerate()
        .filter(|(_, it)| show_subagents || it.parent_conversation_id.is_none())
        .filter(|(_, it)| match source_filter {
            SourceFilter::All => true,
            SourceFilter::Cli => it.source == "cli",
            SourceFilter::Desktop => it.source == "desktop",
        })
        .filter(|(_, it)| {
            cwd_matcher
                .as_ref()
                .is_none_or(|m| m.matches_paths(&it.workspace_paths, &mut git_cache))
        })
        .collect();

    if trimmed.is_empty() {
        return candidates.into_iter().map(|(idx, _)| idx).collect();
    }

    let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut utf32_buf = Vec::new();
    let mut scored: Vec<(u32, i64, usize)> = Vec::new();

    for (idx, it) in candidates {
        let mut haystack = String::with_capacity(96);
        haystack.push_str(&it.conversation_id);
        for part in [
            it.title.as_deref(),
            it.model.as_deref(),
            it.workspace.as_deref(),
            it.agent_name.as_deref(),
            it.status.map(ConversationStatus::as_str),
            Some(it.source.as_str()),
        ]
        .into_iter()
        .flatten()
        {
            haystack.push(' ');
            haystack.push_str(part);
        }

        utf32_buf.clear();
        let needle_haystack = Utf32Str::new(&haystack, &mut utf32_buf);
        if let Some(score) = pattern.score(needle_haystack, &mut matcher) {
            scored.push((score, it.last_modified_secs, idx));
        }
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored.into_iter().map(|(_, _, idx)| idx).collect()
}

pub(super) fn update_peak(
    peak: &mut Option<(String, &'static str, MetricValue)>,
    date: &str,
    weekday: &'static str,
    val: MetricValue,
) {
    if val.is_positive()
        && peak
            .as_ref()
            .is_none_or(|(_, _, prev)| val.magnitude() > prev.magnitude())
    {
        *peak = Some((date.to_string(), weekday, val));
    }
}

fn finish_day_row(
    day_idx: i64,
    acc: Option<ModelAccumulator>,
    metric: StatsMetric,
    peak_day: &mut Option<(String, &'static str, MetricValue)>,
) -> DailyRow {
    let weekday = weekday_name(day_idx);
    let date = format_day(day_idx);
    let mut acc = acc.unwrap_or_default();
    acc.summary.priced_usd = round_usd_6(acc.summary.priced_usd);
    let metric_value = metric.extract(&acc.summary);
    update_peak(peak_day, &date, weekday, metric_value);
    DailyRow {
        day_idx,
        date,
        weekday,
        summary: acc.summary,
        metric_value,
        median_tok_per_sec: compute_median(&acc.speeds),
        median_ttft_secs: compute_median(&acc.ttfts),
    }
}

impl StatsDataset {
    pub(super) fn turn_count(&self) -> usize {
        self.events.len()
    }

    pub(super) fn quota(&self) -> Option<&StatsQuotaReport> {
        self.quota.as_ref()
    }

    #[cfg(test)]
    #[expect(
        clippy::too_many_arguments,
        reason = "test constructor mirrors StatsDataset fields"
    )]
    pub(in crate::stats) fn for_tests(
        today_day_idx: i64,
        today_local: impl Into<String>,
        timezone: impl Into<String>,
        today_utc: impl Into<String>,
        first_active_date: Option<String>,
        sqlite: SqliteStats,
        has_cli: bool,
        has_desktop: bool,
        events: Vec<UsageEvent>,
    ) -> Self {
        Self {
            today_day_idx,
            today_local: today_local.into(),
            timezone: timezone.into(),
            today_utc: today_utc.into(),
            first_active_date,
            sqlite,
            quota: None,
            diagnostics: ScanDiagnostics::default(),
            events,
            has_cli,
            has_desktop,
        }
    }

    /// Scans the given AGY SQLite roots using the local timezone, persistent per-DB scan cache,
    /// `models.dev` pricing cache, and opportunistic loopback Hub RPC / cached quota snapshot.
    pub(super) fn collect(
        roots: &[(&'static str, PathBuf)],
        daemon_dirs: &[PathBuf],
        cache_dir: Option<&Path>,
        now_unix_secs: u64,
        force_quota_refresh: bool,
    ) -> Self {
        let pricing = load_pricing_blocking(cache_dir, now_unix_secs);
        let tz = TimeZoneSpec::local();
        let scan_cache_path = cache_dir.map(|dir| dir.join(STATS_SCAN_CACHE_FILE));
        let mut ds = Self::collect_for_roots_with_cache(
            roots,
            now_unix_secs,
            &tz,
            &pricing,
            scan_cache_path.as_deref(),
        );
        let path_env = std::env::var_os("PATH");
        if !daemon_dirs.is_empty() || cache_dir.is_some() || path_env.is_some() {
            let gemini_api_key_set = std::env::var_os("GEMINI_API_KEY")
                .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
            ds.quota = fetch_or_load_quota_snapshot_with(
                daemon_dirs,
                cache_dir,
                now_unix_secs,
                force_quota_refresh,
                agy_usage_fallback_for(gemini_api_key_set, path_env.as_deref()),
            )
            .and_then(|res| build_stats_quota_report(res, now_unix_secs));
        }
        ds
    }

    /// Scans explicit SQLite roots with an explicit timezone and pricing catalog (no disk scan cache).
    #[cfg(test)]
    pub(super) fn collect_for_roots(
        roots: &[(&'static str, PathBuf)],
        now_unix_secs: u64,
        tz: &TimeZoneSpec,
        pricing: &PricingCatalog,
    ) -> Self {
        Self::collect_for_roots_with_cache(roots, now_unix_secs, tz, pricing, None)
    }

    /// Scans explicit SQLite roots with an explicit timezone, pricing catalog, and optional scan cache path.
    pub(super) fn collect_for_roots_with_cache(
        roots: &[(&'static str, PathBuf)],
        now_unix_secs: u64,
        tz: &TimeZoneSpec,
        pricing: &PricingCatalog,
        scan_cache_path: Option<&Path>,
    ) -> Self {
        let now_i64 = i64::try_from(now_unix_secs).unwrap_or(i64::MAX);
        let today_day_idx = tz.local_day(now_i64);
        let scan = scan_sqlite_conversations_with_cache(roots, tz, pricing, scan_cache_path);

        let (mut first_day, mut has_cli, mut has_desktop) = (None::<i64>, false, false);
        for ev in &scan.events {
            first_day = Some(first_day.map_or(ev.local_day, |prev| prev.min(ev.local_day)));
            match ev.source {
                UsageSource::Cli => has_cli = true,
                UsageSource::Desktop => has_desktop = true,
            }
        }

        Self {
            today_day_idx,
            today_local: format_day(today_day_idx),
            timezone: tz.format_offset_at(now_i64),
            today_utc: unix_secs_to_utc_date(now_i64),
            first_active_date: first_day.map(format_day),
            sqlite: scan.sqlite,
            quota: None,
            diagnostics: scan.diagnostics,
            events: scan.events,
            has_cli,
            has_desktop,
        }
    }

    /// Builds a [`StatsReport`] whose `models` leaderboard is sorted by `sort_metric`.
    pub(super) fn to_report_with_metric(
        &self,
        days: Option<u32>,
        sort_metric: StatsMetric,
    ) -> StatsReport {
        let filter_days = days.filter(|&d| d > 0);
        let filter_cutoff = filter_days.map(|d| self.today_day_idx - i64::from(d - 1));

        let mut windows = WindowSummaries::default();
        let mut totals = PeriodSummary::default();
        let mut daily_map: BTreeMap<i64, PeriodSummary> = BTreeMap::new();
        let mut unfiltered_daily_tokens: HashMap<i64, u64> = HashMap::new();
        let mut model_map: HashMap<String, ModelAccumulator> = HashMap::new();

        for ev in &self.events {
            let day_tok = unfiltered_daily_tokens.entry(ev.local_day).or_insert(0);
            *day_tok = day_tok.saturating_add(ev.total_tokens);

            windows.all_time.record_event(ev);
            if ev.local_day == self.today_day_idx {
                windows.today.record_event(ev);
            }
            if ev.local_day <= self.today_day_idx {
                if ev.local_day >= self.today_day_idx - 6 {
                    windows.last_7d.record_event(ev);
                }
                if ev.local_day >= self.today_day_idx - 29 {
                    windows.last_30d.record_event(ev);
                }
            }
            if filter_cutoff
                .is_some_and(|cutoff| ev.local_day < cutoff || ev.local_day > self.today_day_idx)
            {
                continue;
            }

            totals.record_event(ev);
            daily_map.entry(ev.local_day).or_default().record_event(ev);
            model_map
                .entry(ev.model_group.clone())
                .or_default()
                .record_model_event(ev);
        }

        for summary in [
            &mut windows.today,
            &mut windows.last_7d,
            &mut windows.last_30d,
            &mut windows.all_time,
            &mut totals,
        ] {
            summary.priced_usd = round_usd_6(summary.priced_usd);
        }

        let daily = daily_map
            .into_iter()
            .map(|(day_idx, s)| DailyUsage {
                date: format_day(day_idx),
                requests: s.requests,
                input_tokens: s.input_tokens,
                cache_read_tokens: s.cache_read_tokens,
                cache_write_tokens: s.cache_write_tokens,
                output_tokens: s.output_tokens,
                thinking_tokens: s.thinking_tokens,
                total_tokens: s.total_tokens,
                priced_usd: round_usd_6(s.priced_usd),
                unpriced_requests: s.unpriced_requests,
            })
            .collect();

        StatsReport {
            today_local: self.today_local.clone(),
            timezone: self.timezone.clone(),
            today_utc: self.today_utc.clone(),
            filter_days,
            first_active_date: self.first_active_date.clone(),
            windows,
            totals,
            daily,
            weekly: build_weekly_usage(self.today_day_idx, &unfiltered_daily_tokens),
            models: finalize_models(model_map, sort_metric),
            sqlite: self.sqlite.clone(),
            quota: self.quota.clone(),
            diagnostics: self.diagnostics,
        }
    }

    /// Computes a metric-aware 20-week heatmap for the active `source_filter` and `model_filter`.
    pub(super) fn build_metric_heatmap(
        &self,
        metric: StatsMetric,
        source_filter: SourceFilter,
        model_filter: Option<&str>,
    ) -> (
        Vec<HeatmapWeek>,
        Option<(String, &'static str, MetricValue)>,
    ) {
        let mut by_day: HashMap<i64, PeriodSummary> = HashMap::new();
        for ev in &self.events {
            if !source_filter.matches(ev.source)
                || model_filter.is_some_and(|target| ev.model_group != target)
            {
                continue;
            }
            by_day.entry(ev.local_day).or_default().record_event(ev);
        }
        for s in by_day.values_mut() {
            s.priced_usd = round_usd_6(s.priced_usd);
        }

        let zero_val = metric.extract(&PeriodSummary::default());
        let mut peak: Option<(String, &'static str, MetricValue)> = None;
        let weeks = activity_week_mondays(self.today_day_idx)
            .map(|week_mon| {
                let daily = std::array::from_fn(|d| {
                    let day_idx = week_mon + (d as i64);
                    (day_idx <= self.today_day_idx).then(|| {
                        let date = format_day(day_idx);
                        let val = by_day.get(&day_idx).map_or(zero_val, |s| metric.extract(s));
                        update_peak(&mut peak, &date, WEEKDAY_NAMES[d], val);
                        (date, val)
                    })
                });
                HeatmapWeek {
                    week_start: format_day(week_mon),
                    week_end: format_day(week_mon + DAYS_PER_WEEK - 1),
                    daily,
                }
            })
            .collect();

        (weeks, peak)
    }

    /// Evaluates an interactive [`StatsQuery`] in memory without re-scanning disk.
    pub(super) fn compute_view(
        &self,
        query: &StatsQuery,
        selected_date: Option<&str>,
    ) -> StatsView {
        let cutoff = query.range.cutoff_day(self.today_day_idx);

        let mut window_acc = ModelAccumulator::default();
        let mut day_map: BTreeMap<i64, ModelAccumulator> = BTreeMap::new();
        let mut window_model_map: HashMap<String, ModelAccumulator> = HashMap::new();

        for ev in &self.events {
            if !query.source_filter.matches(ev.source)
                || cutoff.is_some_and(|c| ev.local_day < c || ev.local_day > self.today_day_idx)
            {
                continue;
            }

            // Keep full window model list across all models so users can switch/clear filters freely.
            window_model_map
                .entry(ev.model_group.clone())
                .or_default()
                .record_model_event(ev);

            if query
                .model_filter
                .as_deref()
                .is_some_and(|target| ev.model_group != target)
            {
                continue;
            }

            window_acc.record_samples(ev);
            day_map.entry(ev.local_day).or_default().record_samples(ev);
        }

        window_acc.summary.priced_usd = round_usd_6(window_acc.summary.priced_usd);
        let total_value = query.metric.extract(&window_acc.summary);
        let active_days = day_map.len();
        let span_days = match query.range {
            RangePreset::Days(n) => n as usize,
            RangePreset::All => day_map.keys().next().map_or(0, |&first| {
                usize::try_from(
                    self.today_day_idx
                        .saturating_sub(first)
                        .saturating_add(1)
                        .max(1),
                )
                .unwrap_or(usize::MAX)
            }),
        };

        let mut peak_day: Option<(String, &'static str, MetricValue)> = None;
        let mut daily_rows: Vec<DailyRow> = if query.fill_empty_days {
            cutoff
                .or_else(|| day_map.keys().next().copied())
                .map_or_default(|raw_start| {
                    let end = self.today_day_idx.max(
                        day_map
                            .keys()
                            .next_back()
                            .copied()
                            .unwrap_or(self.today_day_idx),
                    );
                    let start = raw_start.max(end.saturating_sub(MAX_GAP_FILL_DAYS - 1));
                    (start..=end)
                        .map(|d| finish_day_row(d, day_map.remove(&d), query.metric, &mut peak_day))
                        .collect()
                })
        } else {
            day_map
                .into_iter()
                .map(|(d, acc)| finish_day_row(d, Some(acc), query.metric, &mut peak_day))
                .collect()
        };

        match query.sort {
            DailySort::DateDesc => daily_rows.sort_by_key(|a| std::cmp::Reverse(a.day_idx)),
            DailySort::DateAsc => daily_rows.sort_by_key(|a| a.day_idx),
            DailySort::MetricDesc => daily_rows.sort_by(|a, b| {
                a.metric_value
                    .cmp_desc(b.metric_value)
                    .then_with(|| b.day_idx.cmp(&a.day_idx))
            }),
            DailySort::CacheHitAsc => daily_rows.sort_by(|a, b| {
                match (a.summary.cache_hit_pct(), b.summary.cache_hit_pct()) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    // Days without prompt tokens (including empty gap rows) sink to the bottom.
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                }
                .then_with(|| b.day_idx.cmp(&a.day_idx))
            }),
        }

        let daily_max = daily_rows
            .iter()
            .map(|r| r.metric_value.magnitude())
            .fold(0.0_f64, f64::max);
        let (heatmap_weeks, heatmap_peak) = self.build_metric_heatmap(
            query.metric,
            query.source_filter,
            query.model_filter.as_deref(),
        );
        let selected_day = selected_date
            .and_then(|d| daily_rows.iter().find(|r| r.date == d))
            .or_else(|| daily_rows.first())
            .map(|row| {
                let mut day_models: HashMap<String, ModelAccumulator> = HashMap::new();
                for ev in &self.events {
                    if ev.local_day == row.day_idx && query.source_filter.matches(ev.source) {
                        day_models
                            .entry(ev.model_group.clone())
                            .or_default()
                            .record_model_event(ev);
                    }
                }
                DayDetail {
                    date: row.date.clone(),
                    weekday: row.weekday,
                    summary: row.summary.clone(),
                    metric_value: row.metric_value,
                    median_tok_per_sec: row.median_tok_per_sec,
                    median_ttft_secs: row.median_ttft_secs,
                    models: finalize_models(day_models, query.metric),
                }
            });

        StatsView {
            summary: window_acc.summary,
            total_value,
            active_days,
            span_days,
            peak_day,
            median_tok_per_sec: compute_median(&window_acc.speeds),
            median_ttft_secs: compute_median(&window_acc.ttfts),
            daily_rows,
            daily_max,
            heatmap_weeks,
            heatmap_peak,
            window_models: finalize_models(window_model_map, query.metric),
            selected_day,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::agy::quota::{CreditSeverity, QuotaBucket, QuotaSnapshot, QuotaSource};
    use crate::stats::test_util::{day, usage_event};

    fn sample_dataset() -> StatsDataset {
        let (d1, d2, d3) = (day("2026-11-18"), day("2026-11-19"), day("2026-11-20"));
        StatsDataset {
            today_day_idx: d3,
            today_local: "2026-11-20".to_string(),
            timezone: "UTC+08:00".to_string(),
            today_utc: "2026-11-20".to_string(),
            first_active_date: Some("2026-11-18".to_string()),
            sqlite: SqliteStats::default(),
            quota: None,
            diagnostics: ScanDiagnostics::default(),
            has_cli: true,
            has_desktop: true,
            events: vec![
                usage_event(
                    UsageSource::Cli,
                    d1,
                    "Model Fast",
                    "model-fast",
                    (1_000, 90_000, 500, 500, 100),
                    (Some(0.10), Some(200.0), Some(0.5)),
                ),
                usage_event(
                    UsageSource::Cli,
                    d2,
                    "Model Pro",
                    "model-pro",
                    (5_000, 10_000, 2_000, 4_000, 3_000),
                    (Some(2.50), Some(80.0), Some(1.5)),
                ),
                usage_event(
                    UsageSource::Desktop,
                    d3,
                    "Model Fast",
                    "model-fast",
                    (2_000, 0, 0, 200, 0),
                    (Some(0.20), Some(150.0), Some(0.8)),
                ),
            ],
        }
    }

    fn ws_item(
        id: &str,
        ws: &str,
        path: &Path,
        total_tokens: u64,
        usd: Option<f64>,
    ) -> ConversationListItem {
        ConversationListItem {
            conversation_id: id.to_string(),
            source: "cli".to_string(),
            workspace: Some(ws.to_string()),
            workspace_paths: vec![path.to_string_lossy().into_owned()],
            total_tokens,
            priced_usd: usd,
            ..Default::default()
        }
    }

    #[test]
    fn compute_view_switches_metrics_sorting_heatmap_and_filters() {
        let ds = sample_dataset();
        let v = |q: StatsQuery| ds.compute_view(&q, None);

        let vt = v(StatsQuery {
            metric: StatsMetric::Total,
            sort: DailySort::MetricDesc,
            ..Default::default()
        });
        assert_eq!(
            (
                vt.daily_rows[0].date.as_str(),
                vt.heatmap_peak.as_ref().unwrap().0.as_str(),
                vt.window_models[0].model.as_str()
            ),
            ("2026-11-18", "2026-11-18", "Model Fast")
        );

        let vc = v(StatsQuery {
            metric: StatsMetric::Cost,
            sort: DailySort::MetricDesc,
            ..Default::default()
        });
        assert_eq!(
            (
                vc.daily_rows[0].date.as_str(),
                vc.heatmap_peak.as_ref().unwrap().0.as_str(),
                vc.window_models[0].model.as_str()
            ),
            ("2026-11-19", "2026-11-19", "Model Pro")
        );

        let vo = v(StatsQuery {
            metric: StatsMetric::Output,
            sort: DailySort::MetricDesc,
            ..Default::default()
        });
        assert_eq!(
            (
                vo.daily_rows[0].date.as_str(),
                vo.daily_rows[0].metric_value,
                vo.total_value
            ),
            (
                "2026-11-19",
                MetricValue::Count(4_000),
                MetricValue::Count(4_700)
            )
        );

        let vd = v(StatsQuery {
            source_filter: SourceFilter::Desktop,
            ..Default::default()
        });
        assert_eq!(
            (vd.daily_rows.len(), vd.daily_rows[0].date.as_str()),
            (1, "2026-11-20")
        );

        let vm = v(StatsQuery {
            model_filter: Some("Model Pro".to_string()),
            ..Default::default()
        });
        assert_eq!(
            (
                vm.daily_rows.len(),
                vm.daily_rows[0].date.as_str(),
                vm.window_models.len()
            ),
            (1, "2026-11-19", 2)
        );

        let vf = v(StatsQuery {
            range: RangePreset::Days(7),
            fill_empty_days: true,
            ..Default::default()
        });
        assert_eq!(
            (
                vf.daily_rows.len(),
                vf.active_days,
                vf.daily_rows[0].date.as_str(),
                vf.daily_rows[6].date.as_str()
            ),
            (7, 3, "2026-11-20", "2026-11-14")
        );

        let vbig = v(StatsQuery {
            range: RangePreset::Days(1_000_000),
            fill_empty_days: true,
            ..Default::default()
        });
        assert_eq!(
            (vbig.daily_rows.len(), vbig.active_days),
            (MAX_GAP_FILL_DAYS as usize, 3)
        );

        // CacheHitAsc: Day 3 (0.0%) -> Day 2 (58.8%) -> Day 1 (98.4%), empty gap days last.
        let vh = v(StatsQuery {
            range: RangePreset::Days(5),
            sort: DailySort::CacheHitAsc,
            fill_empty_days: true,
            ..Default::default()
        });
        assert_eq!(
            (
                vh.daily_rows[0].date.as_str(),
                vh.daily_rows[1].date.as_str(),
                vh.daily_rows[2].date.as_str()
            ),
            ("2026-11-20", "2026-11-19", "2026-11-18")
        );
        assert_eq!(
            (
                vh.daily_rows[3].summary.requests,
                vh.daily_rows[4].summary.requests
            ),
            (0, 0)
        );
    }

    #[test]
    fn cwd_matcher_matches_subdirs_git_worktrees_and_groups_by_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let main_repo = dir.path().join("repo-main");
        let main_sub = main_repo.join("src/stats");
        let wt_gitdir = main_repo.join(".git/worktrees/feat-x");
        let wt_dir = dir.path().join("repo-wt-feat-x");
        let sibling_dir = dir.path().join("repo-main-other");

        std::fs::create_dir_all(&main_sub).unwrap();
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        let items = vec![
            ws_item(
                "11111111-1111-4111-8111-111111111111",
                "repo-main",
                &main_repo,
                1_000,
                Some(0.10),
            ),
            ws_item(
                "22222222-2222-4222-8222-222222222222",
                "repo-wt-feat-x",
                &wt_dir,
                2_000,
                Some(0.25),
            ),
            ws_item(
                "33333333-3333-4333-8333-333333333333",
                "repo-main-other",
                &sibling_dir,
                500,
                None,
            ),
        ];
        assert_eq!(
            filter_and_rank_conversations(&items, "", false, SourceFilter::All, Some(&main_sub)),
            vec![0, 1]
        );
        assert_eq!(
            filter_and_rank_conversations(&items, "", false, SourceFilter::All, Some(&wt_dir)),
            vec![0, 1]
        );

        let g = group_conversations_by_workspace(&items, &[0, 1, 2]);
        assert_eq!(
            (
                g.len(),
                g[0].label.as_str(),
                g[0].total_tokens,
                g[1].label.as_str(),
                g[2].label.as_str()
            ),
            (3, "repo-main", 1_000, "repo-wt-feat-x", "repo-main-other")
        );
    }

    #[test]
    fn stats_quota_report_ages_countdowns_and_serializes_credit_severity_wire_strings() {
        let now = 1_795_003_200u64 - 3_600; // 2026-11-18T11:00:00Z
        let credit = |amt: i64| QuotaBucket {
            remaining_amount: Some(amt),
            ..Default::default()
        };
        let res = HubQuotaResult {
            snapshot: QuotaSnapshot {
                updated_at: now - 600,
                source: QuotaSource::AgyCli,
                plan_tier: Some("Ultra".to_string()),
                ultra_tier_label: Some("20x".to_string()),
                quota: BTreeMap::from([
                    (
                        "gemini-5h".to_string(),
                        QuotaBucket {
                            remaining_fraction: Some(0.70),
                            reset_in_seconds: Some(18_000),
                            reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                            ..Default::default()
                        },
                    ),
                    (
                        "3p-5h".to_string(),
                        QuotaBucket {
                            remaining_fraction: Some(0.50),
                            reset_in_seconds: Some(3_600),
                            ..Default::default()
                        },
                    ),
                    ("prompt_credits".to_string(), credit(25)),
                    ("flow_credits".to_string(), credit(0)),
                    ("org_prepaid_credits".to_string(), credit(500)),
                ]),
                history: BTreeMap::new(),
                email: None,
                ai_credits: None,
            },
            from_cache: true,
            live_probe_attempted: false,
            probe_error: None,
        };

        let report = build_stats_quota_report(res, now).unwrap();
        assert_eq!((report.source.as_str(), report.pools.len()), ("agy_cli", 2));
        let reset = |i: usize| {
            report.pools[i]
                .short_window
                .as_ref()
                .and_then(|w| w.reset_compact.as_deref())
        };
        assert_eq!((reset(0), reset(1)), (Some("1h"), Some("50m")));

        let json_val = serde_json::to_value(&report).unwrap();
        let cr = json_val["credits"].as_array().unwrap();
        assert_eq!(cr.len(), 3);
        assert_eq!(
            (&cr[0]["severity"], &cr[1]["severity"], &cr[2]["severity"]),
            (
                &serde_json::json!("critical"),
                &serde_json::json!("ok"),
                &serde_json::json!("low")
            )
        );
        let rt: StatsQuotaReport = serde_json::from_value(json_val).unwrap();
        assert_eq!(
            (
                rt.credits[0].severity,
                rt.credits[1].severity,
                rt.credits[2].severity
            ),
            (
                CreditSeverity::Critical,
                CreditSeverity::Ok,
                CreditSeverity::Low
            )
        );
    }
}
