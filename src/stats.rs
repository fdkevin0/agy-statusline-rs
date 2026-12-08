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
mod test_util;
pub(crate) mod tui;

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub use metric::{
    ConversationSort, ConversationSortField, MetricValue, SortDir, StatsMetric, TuiPrefs, TurnSort,
    TurnSortField,
};
pub use model::*;
pub(crate) use pricing::{
    inspect_pricing_cache, is_pricing_fingerprint_fresh, maybe_spawn_pricing_sync_if_stale,
    pricing_cache_fingerprint, DEFAULT_PRICING_TTL_SECS, MODELS_DEV_CACHE_FILE,
};
pub use pricing::{run_pricing_command, PricingAction, PricingCatalog, SyncMode};
pub(crate) use scan::{
    estimate_conversation_cost_usd_with_pre_scanned_parent, lookup_cached_conversation_cost,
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

pub(crate) fn load_pricing_blocking(
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
) -> PricingCatalog {
    PricingCatalog::load_effective_with(
        cache_dir,
        SyncMode::BlockingIfStale,
        now_unix_secs,
        DEFAULT_PRICING_TTL_SECS,
        pricing::fetch_models_dev_via_curl,
    )
}

fn write_pretty_json<T: serde::Serialize, W: Write>(
    value: &T,
    label: &str,
    out: &mut W,
) -> io::Result<()> {
    let formatted = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::other(format!("failed to serialize {label} JSON: {e}")))?;
    writeln!(out, "{formatted}")
}

#[cfg(test)]
fn collect_stats_with_tz(
    home: &Path,
    days: Option<u32>,
    now_unix_secs: u64,
    tz: &TimeZoneSpec,
) -> StatsReport {
    let roots = [
        ("cli", home.join(".gemini").join("antigravity-cli")),
        ("desktop", home.join(".gemini").join("antigravity")),
    ];
    let pricing = PricingCatalog::load_effective_with(
        Some(&home.join(".cache/agy-statusline")),
        SyncMode::Offline,
        now_unix_secs,
        DEFAULT_PRICING_TTL_SECS,
        |_| unreachable!(),
    );
    StatsDataset::collect_for_roots(&roots, now_unix_secs, tz, &pricing)
        .to_report_with_metric(days, StatsMetric::Total)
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
    let pricing = load_pricing_blocking(opts.cache_dir, opts.now_unix_secs);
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
    let pricing = load_pricing_blocking(opts.cache_dir, opts.now_unix_secs);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::protobuf::GenBlobSpec;
    use crate::stats::test_util::{gen_spec, rfc3339, seed_pricing_json, ConvDbBuilder};

    fn render_ascii(report: &StatsReport) -> String {
        let mut out = Vec::new();
        render_stats_report_with_metric(report, StatsMetric::Total, None, true, true, &mut out)
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn sqlite_aggregates_cli_and_desktop_roots_with_timezone_and_medians() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let uuid = "11111111-1111-4111-8111-111111111111";
        let desk_uuid = "22222222-2222-4222-8222-222222222222";
        let ts_today = rfc3339("2026-11-17T20:00:00Z"); // 2026-11-18T04:00:00+08:00
        let ts_desk = rfc3339("2026-11-17T21:00:00Z");
        let ts_old = rfc3339("2026-11-10T10:00:00Z");

        ConvDbBuilder::open_in(&home.join(".gemini/antigravity-cli"), uuid)
            .step(1, ts_today)
            .step(2, ts_today)
            .step(3, ts_old)
            .gen(
                1,
                GenBlobSpec {
                    thinking_tok: 150,
                    dur_secs: 2,
                    ttft_nanos: 400_000_000,
                    ..gen_spec(
                        1,
                        1526,
                        "model-alpha",
                        "Model Alpha (Medium)",
                        (1000, 9000, 200),
                    )
                },
            )
            .gen(
                2,
                GenBlobSpec {
                    thinking_tok: 300,
                    dur_secs: 2,
                    ttft_nanos: 600_000_000,
                    ..gen_spec(2, 1525, "model-alpha", "Model Alpha (High)", (2000, 0, 400))
                },
            )
            .gen(
                3,
                GenBlobSpec {
                    thinking_tok: 50,
                    dur_secs: 1,
                    ttft_nanos: 250_000_000,
                    ..gen_spec(3, 1322, "worker-tiered", "", (500, 0, 100))
                },
            );

        ConvDbBuilder::open_in(&home.join(".gemini/antigravity"), desk_uuid)
            .step(1, ts_desk)
            .gen(
                1,
                GenBlobSpec {
                    dur_secs: 1,
                    ttft_nanos: 300_000_000,
                    ..gen_spec(1, 1400, "desktop-model", "", (400, 600, 100))
                },
            );

        let tz_plus8 = TimeZoneSpec::fixed_offset(8 * 3_600);
        let report = collect_stats_with_tz(
            home,
            None,
            rfc3339("2026-11-17T22:00:00Z") as u64,
            &tz_plus8,
        );

        assert_eq!(
            (
                report.today_local.as_str(),
                report.timezone.as_str(),
                report.today_utc.as_str()
            ),
            ("2026-11-18", "UTC+08:00", "2026-11-17")
        );
        assert_eq!(
            (report.first_active_date.as_deref(), report.sqlite.db_files),
            (Some("2026-11-10"), 2)
        );

        let td = &report.windows.today;
        assert_eq!(
            (
                td.requests,
                td.input_tokens,
                td.cache_read_tokens,
                td.output_tokens,
                td.thinking_tokens
            ),
            (3, 3400, 9600, 700, 450)
        );
        assert_eq!(
            (
                report.windows.all_time.requests,
                report.windows.all_time.priced_requests
            ),
            (4, 0)
        );

        assert_eq!(report.models.len(), 3);
        assert_eq!(
            (
                report.models[0].model.as_str(),
                report.models[0].requests,
                report.models[0].thinking_tokens
            ),
            ("Model Alpha", 2, 450)
        );
        assert!((report.models[0].median_tok_per_sec.unwrap() - 150.0).abs() < 1e-6);
        assert!((report.models[0].median_ttft_secs.unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(
            (
                report.models[1].model.as_str(),
                report.models[2].model.as_str()
            ),
            ("desktop-model", "worker-tiered")
        );

        let text = render_ascii(&report);
        assert!(text.contains("Local 2026-11-18 (UTC+08:00)"));
        assert!(!text.contains("Est. Cost") && !text.contains("unpriced"));
        assert!(text.contains("Thinking") && text.contains("Cache Hit"));
    }

    #[test]
    fn cached_rates_and_native_cost_enable_cost_column() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let uuid = "33333333-3333-4333-8333-333333333333";
        let ts = rfc3339("2026-11-18T10:00:00Z");

        ConvDbBuilder::open_in(&home.join(".gemini/antigravity-cli"), uuid)
            .step(1, ts)
            .step(2, ts)
            .gen(
                1,
                GenBlobSpec {
                    dur_secs: 10,
                    ttft_nanos: 500_000_000,
                    ..gen_spec(
                        1,
                        100,
                        "custom-pro",
                        "Custom Pro (High)",
                        (1_000_000, 0, 1_000_000),
                    )
                },
            )
            .gen(
                2,
                GenBlobSpec {
                    model_cost: Some(0.25),
                    dur_secs: 1,
                    ttft_nanos: 200_000_000,
                    ..gen_spec(2, 101, "native-billed", "Native Billed", (1_000, 0, 100))
                },
            );

        seed_pricing_json(
            &home.join(".cache/agy-statusline"),
            r#"{"fetched_at":0,"models":{"custom-pro":{"input_per_mtok":2.0,"cache_read_per_mtok":0.2,"output_per_mtok":8.0}}}"#,
        );

        let report = collect_stats_with_tz(home, None, ts as u64, &TimeZoneSpec::utc());
        assert_eq!(report.windows.all_time.priced_requests, 2);
        assert!((report.windows.all_time.priced_usd - 10.25).abs() < 1e-6);

        let text = render_ascii(&report);
        assert!(text.contains("Est. Cost") && text.contains("~$10.25"));
    }

    #[test]
    fn days_filter_preserves_20w_weekly_activity() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let uuid = "44444444-4444-4444-8444-444444444444";
        let now_secs = rfc3339("2026-11-18T12:00:00Z") as u64;
        let old_secs = rfc3339("2026-11-03T12:00:00Z");

        ConvDbBuilder::open_in(&home.join(".gemini/antigravity-cli"), uuid)
            .step(1, old_secs)
            .gen(
                1,
                GenBlobSpec {
                    dur_secs: 2,
                    ttft_nanos: 300_000_000,
                    ..gen_spec(1, 1526, "model-alpha", "Model Alpha", (2_500, 0, 500))
                },
            );

        let report = collect_stats_with_tz(home, Some(7), now_secs, &TimeZoneSpec::utc());
        assert_eq!(
            (
                report.filter_days,
                report.daily.as_slice(),
                report.models.as_slice()
            ),
            (Some(7), &[][..], &[][..])
        );
        assert_eq!(report.weekly.len(), 20);
        let w = &report.weekly[17];
        assert_eq!(
            (
                w.week_start.as_str(),
                w.week_end.as_str(),
                w.daily_tokens[1],
                w.total_tokens
            ),
            ("2026-11-02", "2026-11-08", Some(3_000), 3_000)
        );

        let text = render_ascii(&report);
        assert!(!text.contains("no activity"), "{text}");
        assert!(
            text.contains("Activity (20w): peak 3K on 2026-11-03 (Tue) | Less .. == -- ## ** More"),
            "{text}"
        );
        assert!(
            text.contains("  Tue  .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. ** .. .."),
            "{text}"
        );
    }
}
