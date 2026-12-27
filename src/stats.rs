//! Local usage, estimated cost, and speed statistics (`agy-statusline stats`).
//!
//! Scans AGY local directories (`conversations/<uuid>.db`: `gen_metadata` joined with
//! `steps.metadata`) in read-only mode as the single authoritative source for turns,
//! tokens, thinking tokens, model names, timestamps, decode speed, and TTFT.

mod metric;
mod model;
mod pricing;
mod query;
mod render;
mod scan;
#[cfg(test)]
pub(crate) mod test_util;
pub(crate) mod tui;

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub use metric::{
    ConversationSort, ConversationSortField, MetricValue, SortDir, StatsMetric, TuiPrefs, TurnSort,
    TurnSortField,
};
pub use model::*;
#[cfg(test)]
pub(crate) use pricing::DEFAULT_PRICING_TTL_SECS;
pub(crate) use pricing::{
    inspect_pricing_cache, is_pricing_fingerprint_fresh, maybe_spawn_pricing_sync_if_stale,
    pricing_cache_fingerprint, MODELS_DEV_CACHE_FILE,
};
pub use pricing::{run_pricing_command, PricingAction, PricingCatalog, SyncMode};
pub(crate) use scan::{
    estimate_conversation_cost_detailed, lookup_cached_conversation_cost,
    read_parent_conversation_snapshot_and_turns, ConversationCost, CostCacheLookup, CostCacheMiss,
};
pub use scan::{
    run_clean_empty_conversations_command, CleanEmptyMode, CleanEmptyOptions, ScanBudget,
    DEFAULT_CLEAN_EMPTY_MIN_AGE_SECS,
};
pub use tui::{run_conversation_stats_tui, run_conversations_tui, run_stats_tui};

use crate::agy::db::compute_median;
use crate::sys::time::{civil_date_from_unix_day, format_day, TimeZoneSpec};
use pricing::round_usd_6;
use query::{filter_and_rank_conversations, SourceFilter, StatsDataset};
use render::{
    render_conversation_stats_report, render_conversations_list, render_stats_report_with_metric,
};
use scan::{collect_conversation_stats_report, list_conversations, UsageEvent};

const DAYS_PER_WEEK: i64 = 7;
const ACTIVITY_WEEKS: usize = 20;

#[derive(Clone, Copy)]
pub(super) struct UsageDelta {
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) thinking_tokens: u64,
    pub(super) total_tokens: u64,
    pub(super) cost_usd: Option<f64>,
}

impl PeriodSummary {
    pub(super) fn record_usage(&mut self, delta: UsageDelta) {
        self.requests += 1;
        self.input_tokens = self.input_tokens.saturating_add(delta.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(delta.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(delta.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(delta.output_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(delta.thinking_tokens);
        self.total_tokens = self.total_tokens.saturating_add(delta.total_tokens);
        match delta.cost_usd {
            Some(usd) => {
                self.priced_usd += usd;
                self.priced_requests += 1;
            }
            None => self.unpriced_requests += 1,
        }
    }
    fn record_event(&mut self, ev: &UsageEvent) {
        self.record_usage(UsageDelta {
            input_tokens: ev.input_tokens,
            cache_read_tokens: ev.cache_read_tokens,
            cache_write_tokens: ev.cache_write_tokens,
            output_tokens: ev.output_tokens,
            thinking_tokens: ev.thinking_tokens,
            total_tokens: ev.total_tokens,
            cost_usd: ev.cost_usd,
        });
    }
}

#[derive(Default)]
struct ModelAccumulator {
    pricing_key: Option<String>,
    summary: PeriodSummary,
    speeds: Vec<f64>,
    ttfts: Vec<f64>,
}

impl ModelAccumulator {
    fn record_samples(&mut self, ev: &UsageEvent) {
        self.summary.record_event(ev);
        self.speeds.extend(ev.decode_speed);
        self.ttfts.extend(ev.ttft_secs);
    }

    fn record_model_event(&mut self, ev: &UsageEvent) {
        if self.pricing_key.is_none() {
            self.pricing_key.clone_from(&ev.pricing_key);
        }
        self.record_samples(ev);
    }
}

fn finalize_models(
    model_map: HashMap<String, ModelAccumulator>,
    sort_metric: StatsMetric,
) -> Vec<ModelStats> {
    let mut models: Vec<ModelStats> = model_map
        .into_iter()
        .map(|(model, acc)| ModelStats {
            model,
            pricing_key: acc.pricing_key,
            requests: acc.summary.requests,
            input_tokens: acc.summary.input_tokens,
            cache_read_tokens: acc.summary.cache_read_tokens,
            cache_write_tokens: acc.summary.cache_write_tokens,
            output_tokens: acc.summary.output_tokens,
            thinking_tokens: acc.summary.thinking_tokens,
            total_tokens: acc.summary.total_tokens,
            priced_usd: round_usd_6(acc.summary.priced_usd),
            unpriced_requests: acc.summary.unpriced_requests,
            speed_samples: acc.speeds.len(),
            median_tok_per_sec: compute_median(&acc.speeds),
            ttft_samples: acc.ttfts.len(),
            median_ttft_secs: compute_median(&acc.ttfts),
        })
        .collect();

    models.sort_by(|a, b| {
        sort_metric
            .extract(a)
            .cmp_desc(sort_metric.extract(b))
            .then_with(|| b.total_tokens.cmp(&a.total_tokens))
            .then_with(|| a.model.cmp(&b.model))
    });
    models
}

/// Yields the 20 Monday Unix day indices ending with the calendar week containing `today_idx`.
pub(super) fn activity_week_mondays(today_idx: i64) -> impl Iterator<Item = i64> {
    let today_wd = i64::from(
        civil_date_from_unix_day(today_idx)
            .weekday()
            .to_monday_zero_offset(),
    );
    let first_monday = (today_idx - today_wd) - ((ACTIVITY_WEEKS as i64 - 1) * DAYS_PER_WEEK);
    (0..ACTIVITY_WEEKS).map(move |w| first_monday + (w as i64) * DAYS_PER_WEEK)
}

fn build_weekly_usage(today_idx: i64, daily_by_day: &HashMap<i64, u64>) -> Vec<WeeklyUsage> {
    activity_week_mondays(today_idx)
        .map(|week_mon| {
            let daily_tokens = std::array::from_fn(|d| {
                let day_idx = week_mon + (d as i64);
                (day_idx <= today_idx).then(|| daily_by_day.get(&day_idx).copied().unwrap_or(0))
            });
            WeeklyUsage {
                week_start: format_day(week_mon),
                week_end: format_day(week_mon + DAYS_PER_WEEK - 1),
                total_tokens: daily_tokens
                    .into_iter()
                    .flatten()
                    .fold(0u64, u64::saturating_add),
                daily_tokens,
            }
        })
        .collect()
}

pub(in crate::stats) fn write_pretty_json<T: serde::Serialize, W: Write>(
    value: &T,
    label: &str,
    out: &mut W,
) -> io::Result<()> {
    let formatted = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::other(format!("failed to serialize {label} JSON: {e}")))?;
    writeln!(out, "{formatted}")
}

/// Shared runtime options for `agy-statusline stats` (static output and interactive TUI).
#[derive(Debug, Clone, Copy)]
pub struct StatsOptions<'a> {
    /// Optional XDG cache directory for `models_dev_pricing.json`, `stats_scan_cache.pb`, and `quota_snapshot.json`.
    pub cache_dir: Option<&'a Path>,
    /// Candidate AGY `daemon/` directories for opportunistic loopback Hub RPC quota probing.
    pub daemon_dirs: &'a [PathBuf],
    /// Optional trailing day window (`--days N`).
    pub days: Option<u32>,
    /// Primary aggregation metric (`--metric`).
    pub metric: StatsMetric,
    /// Disable ANSI color escapes (`NO_COLOR`).
    pub no_color: bool,
    /// Use pure 7-bit ASCII characters (`--ascii`).
    pub ascii: bool,
    /// Reference Unix epoch timestamp in seconds.
    pub now_unix_secs: u64,
}

/// Runs the non-interactive `agy-statusline stats` subcommand (`--plain` / `--json` / piped).
pub fn run_stats_command<W: Write>(
    roots: &[(&'static str, PathBuf)],
    opts: &StatsOptions<'_>,
    json: bool,
    out: &mut W,
) -> io::Result<()> {
    let dataset = StatsDataset::collect(
        roots,
        opts.daemon_dirs,
        opts.cache_dir,
        opts.now_unix_secs,
        false,
    );
    let report = dataset.to_report_with_metric(
        opts.days,
        if json {
            StatsMetric::Total
        } else {
            opts.metric
        },
    );

    if json {
        return write_pretty_json(&report, "stats", out);
    }

    let metric_heatmap = (opts.metric != StatsMetric::Total).then(|| {
        dataset
            .build_metric_heatmap(opts.metric, SourceFilter::All, None)
            .0
    });
    render_stats_report_with_metric(
        &report,
        opts.metric,
        metric_heatmap.as_deref(),
        opts.no_color,
        opts.ascii,
        out,
    )
}

/// Runs single-conversation stats (`agy-statusline stats <CONVERSATION_ID>`).
pub fn run_conversation_stats_command<W: Write>(
    roots: &[(&'static str, PathBuf)],
    conversation_query: &str,
    show_all_turns: bool,
    opts: &StatsOptions<'_>,
    json: bool,
    out: &mut W,
) -> io::Result<()> {
    let pricing = PricingCatalog::load_effective_in(
        opts.cache_dir,
        SyncMode::BlockingIfStale,
        opts.now_unix_secs,
    );
    let tz = TimeZoneSpec::local();
    let sort_metric = if json {
        StatsMetric::Total
    } else {
        opts.metric
    };
    let report = collect_conversation_stats_report(
        roots,
        conversation_query,
        opts.now_unix_secs,
        &tz,
        &pricing,
        sort_metric,
    )?;

    if json {
        return write_pretty_json(&report, "conversation stats", out);
    }

    render_conversation_stats_report(
        &report,
        opts.metric,
        show_all_turns,
        opts.no_color,
        opts.ascii,
        out,
    )
}

/// Shared filter and presentation options for `agy-statusline conversations` (CLI and TUI).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConversationsViewOptions<'a> {
    pub query: Option<&'a str>,
    pub show_subagents: bool,
    pub current_dir: Option<&'a Path>,
    pub cwd_only: bool,
    pub group_by_workspace: bool,
    pub limit: Option<usize>,
}

impl<'a> ConversationsViewOptions<'a> {
    pub(crate) fn effective_cwd_filter(&self) -> Option<&'a Path> {
        self.cwd_only.then_some(self.current_dir).flatten()
    }
}

/// Runs the non-interactive `agy-statusline conversations` listing (`--plain` / `--json` / piped).
pub fn run_conversations_command<W: Write>(
    roots: &[(&'static str, PathBuf)],
    view: &ConversationsViewOptions<'_>,
    opts: &StatsOptions<'_>,
    json: bool,
    out: &mut W,
) -> io::Result<()> {
    let pricing = PricingCatalog::load_effective_in(
        opts.cache_dir,
        SyncMode::BlockingIfStale,
        opts.now_unix_secs,
    );
    let tz = TimeZoneSpec::local();
    let timezone = tz.format_offset_at(i64::try_from(opts.now_unix_secs).unwrap_or(i64::MAX));
    let all_items = list_conversations(roots, &tz, opts.cache_dir, &pricing);
    let indices = filter_and_rank_conversations(
        &all_items,
        view.query.unwrap_or(""),
        view.show_subagents,
        SourceFilter::All,
        view.effective_cwd_filter(),
    );
    let mut matched: Vec<ConversationListItem> =
        indices.into_iter().map(|i| all_items[i].clone()).collect();

    if json {
        if let Some(max_n) = view.limit {
            matched.truncate(max_n);
        }
        return write_pretty_json(&matched, "conversations", out);
    }

    render_conversations_list(&matched, &timezone, view, opts, out)
}
