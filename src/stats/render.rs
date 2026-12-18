//! Terminal report and 20-week activity heatmap renderer for `agy-statusline stats`.

use std::fmt::Write as _;
use std::io::{self, Write};

use jiff::civil::Date;
use jiff::ToSpan;
use unicode_width::UnicodeWidthStr;

use super::metric::{
    format_pct, format_usd_full, format_usd_short, heatmap_level_f64, MetricValue, StatsMetric,
    UsageCounters,
};
use super::query::{group_conversations_by_workspace, update_peak, HeatmapWeek, WEEKDAY_NAMES};
use super::{
    ConversationListItem, ConversationStatsReport, ConversationStatus, ConversationsViewOptions,
    DailyUsage, ModelStats, PeriodSummary, QuotaWindowReport, ScanDiagnostics, StatsQuotaReport,
    StatsReport, ACTIVITY_WEEKS,
};
use crate::agy::quota::view::{classify_credit_severity, QuotaSeverity};
use crate::stats::CreditSeverity;
use crate::sys::fmt::{
    format_duration_compact, format_tokens_string as fmt_tok, sanitize_inline_text,
    truncate_to_width,
};

const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
pub(super) const UNICODE_HEATMAP: [&str; 5] = ["··", "░░", "▒▒", "▓▓", "██"];
pub(super) const ASCII_HEATMAP: [&str; 5] = ["..", "==", "--", "##", "**"];
const HEATMAP_ANSI_CODES: [&str; 5] = ["2", "38;5;29", "38;5;36", "38;5;42", "1;38;5;78"];
const DEFAULT_STATIC_DAILY_LIMIT: usize = 14;
const DEFAULT_STATIC_TURN_LIMIT: usize = 20;
const DEFAULT_STATIC_CONVERSATION_LIMIT: usize = 30;

const DIM: &str = "2";
const BOLD: &str = "1";
const GREEN: &str = "38;5;78";
const YELLOW: &str = "38;5;221";
const RED: &str = "38;5;203";
const TITLE: &str = "38;5;117";
const BANNER: &str = "1;38;5;78";
const ACCENT: &str = "38;5;81";
const SUB: &str = "38;5;177";

fn plural<'a>(n: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 {
        singular
    } else {
        plural
    }
}

fn clamped_width<'a>(
    items: impl IntoIterator<Item = &'a str>,
    default_w: usize,
    min_w: usize,
    max_w: usize,
) -> usize {
    items
        .into_iter()
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(default_w)
        .clamp(min_w, max_w)
}

#[derive(Clone, Copy)]
struct RenderCtx {
    no_color: bool,
    ascii: bool,
}

impl RenderCtx {
    const fn sep(self) -> &'static str {
        if self.ascii {
            "|"
        } else {
            "·"
        }
    }
    fn style(self, code: &str, text: &str) -> String {
        if self.no_color {
            text.to_string()
        } else {
            format!("\x1b[{code}m{text}\x1b[0m")
        }
    }
    fn title<W: Write>(self, out: &mut W, title: &str) -> io::Result<()> {
        writeln!(out, "\n{}", self.style(TITLE, title))
    }
    fn dim_note<W: Write>(self, out: &mut W, text: &str) -> io::Result<()> {
        writeln!(out, "  {}", self.style(DIM, text))
    }
    fn banner<W: Write>(
        self,
        out: &mut W,
        parts: impl IntoIterator<Item = Option<String>>,
    ) -> io::Result<()> {
        let sep = format!(" {} ", self.sep());
        let line = parts.into_iter().flatten().collect::<Vec<_>>().join(&sep);
        writeln!(out, "{}", self.style(BANNER, &line))
    }
    fn table<'a>(self, cols: &[Col<'a>]) -> Table<'a> {
        Table {
            ctx: self,
            cols: cols.to_vec(),
        }
    }
}

#[derive(Clone, Copy)]
enum Col<'a> {
    L(&'a str, usize),
    R(&'a str, usize),
    R1(&'a str, usize),
    T(&'a str, usize),
}

struct Table<'a> {
    ctx: RenderCtx,
    cols: Vec<Col<'a>>,
}

impl<'a> Table<'a> {
    fn cols(mut self, extra: &[Col<'a>]) -> Self {
        self.cols.extend_from_slice(extra);
        self
    }
    fn col_if(mut self, cond: bool, col: Col<'a>) -> Self {
        if cond {
            self.cols.push(col);
        }
        self
    }
    fn open<W: Write>(self, out: &mut W, leading_nl: bool) -> io::Result<Self> {
        let mut r = self.row();
        for &col in &self.cols {
            let (Col::L(h, _) | Col::R(h, _) | Col::R1(h, _) | Col::T(h, _)) = col;
            r.str(h);
        }
        let nl = if leading_nl { "\n" } else { "" };
        writeln!(out, "{nl}{}", self.ctx.style(DIM, &r.line))?;
        Ok(self)
    }
    fn row(&self) -> Row<'_> {
        Row {
            tbl: self,
            col: 0,
            line: String::with_capacity(96),
        }
    }
}

struct Row<'a> {
    tbl: &'a Table<'a>,
    col: usize,
    line: String,
}

impl Row<'_> {
    fn push(&mut self, text: &str, ansi: Option<&str>) -> &mut Self {
        let Some(&col) = self.tbl.cols.get(self.col) else {
            return self;
        };
        self.col += 1;
        if matches!(col, Col::L(_, 0)) && text.is_empty() {
            return self;
        }
        self.line.push_str(if matches!(col, Col::R1(..)) {
            " "
        } else {
            "  "
        });
        let formatted = match col {
            Col::L(_, 0) => text.to_string(),
            Col::L(_, w) => format!("{text:<w$}"),
            Col::R(_, w) | Col::R1(_, w) => format!("{text:>w$}"),
            Col::T(_, w) => {
                let ellipsis = if self.tbl.ctx.ascii { "..." } else { "…" };
                let trunc = truncate_to_width(text, w, ellipsis);
                format!("{trunc}{}", " ".repeat(w.saturating_sub(trunc.width())))
            }
        };
        match ansi {
            Some(code) => self.line.push_str(&self.tbl.ctx.style(code, &formatted)),
            None => self.line.push_str(&formatted),
        }
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        self.push(s, None)
    }
    fn styled(&mut self, s: &str, code: &str) -> &mut Self {
        self.push(s, Some(code))
    }
    fn u64(&mut self, n: u64) -> &mut Self {
        self.push(&n.to_string(), None)
    }
    fn tok(&mut self, n: u64) -> &mut Self {
        self.push(&fmt_tok(n), None)
    }
    fn period_tokens(&mut self, s: &PeriodSummary, cache: u64) -> &mut Self {
        self.u64(s.requests)
            .tok(s.input_tokens)
            .tok(cache)
            .tok(s.output_tokens)
    }
    fn hit(&mut self, pct: Option<f64>) -> &mut Self {
        let code = match pct.filter(|p| p.is_finite()) {
            None => DIM,
            Some(p) if p >= 80.0 => GREEN,
            Some(p) if p >= 50.0 => YELLOW,
            Some(_) => RED,
        };
        self.push(&format_pct(pct), Some(code))
    }
    fn spd(&mut self, s: Option<f64>) -> &mut Self {
        self.push(
            &s.map_or_else(|| "-".to_string(), |v| format!("{v:.1}")),
            None,
        )
    }
    fn ttft(&mut self, t: Option<f64>) -> &mut Self {
        let code = match t {
            Some(v) if v >= 60.0 => Some(RED),
            Some(v) if v >= 15.0 => Some(YELLOW),
            _ => None,
        };
        self.push(
            &t.map_or_else(|| "-".to_string(), format_ttft_compact),
            code,
        )
    }
    fn if_then(&mut self, cond: bool, f: impl FnOnce(&mut Self)) -> &mut Self {
        if cond {
            f(self);
        }
        self
    }
    fn summary_cost_if(&mut self, show: bool, s: &PeriodSummary) -> &mut Self {
        self.if_then(show, |r| {
            r.str(&format_usd_full(
                s.priced_usd,
                s.priced_requests,
                s.unpriced_requests,
            ));
        })
    }
    fn write<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        writeln!(out, "{}", self.line)
    }
}

pub(super) fn build_month_header(week_dates: &[Option<Date>]) -> String {
    let months: Vec<Option<usize>> = week_dates
        .iter()
        .map(|d| d.map(|date| (date.month() - 1) as usize))
        .collect();
    let mut out = String::new();
    for (w, maybe_m) in months.iter().copied().enumerate() {
        let Some(m) = maybe_m else { continue };
        let show = if w == 0 {
            months.get(1).copied().flatten().is_none_or(|m1| m1 == m)
        } else {
            months[w - 1] != Some(m)
        };
        let col_pos = w * 3;
        if show && col_pos >= if out.is_empty() { 0 } else { out.len() + 1 } {
            out.push_str(&" ".repeat(col_pos - out.len()));
            out.push_str(MONTH_NAMES[m]);
        }
    }
    out
}

fn weekly_usage_to_heatmap(report: &StatsReport) -> Vec<HeatmapWeek> {
    report
        .weekly
        .iter()
        .map(|week| {
            let mon: Option<Date> = week.week_start.parse().ok();
            let daily = std::array::from_fn(|wd_idx| {
                week.daily_tokens[wd_idx].map(|tok| {
                    let date = mon
                        .and_then(|m| m.checked_add((wd_idx as i64).days()).ok())
                        .map_or_else(|| week.week_start.clone(), |d| d.to_string());
                    (date, MetricValue::Count(tok))
                })
            });
            HeatmapWeek {
                week_start: week.week_start.clone(),
                week_end: week.week_end.clone(),
                daily,
            }
        })
        .collect()
}

fn write_heatmap_grid<W: Write>(
    out: &mut W,
    weeks: &[HeatmapWeek],
    metric: StatsMetric,
    include_metric_tag: bool,
    ctx: RenderCtx,
) -> io::Result<()> {
    let mut peak: Option<(String, &'static str, MetricValue)> = None;
    for week in weeks {
        for (wd_idx, slot) in week.daily.iter().enumerate() {
            if let Some((date, val)) = slot {
                update_peak(&mut peak, date, WEEKDAY_NAMES[wd_idx], *val);
            }
        }
    }

    let glyphs = if ctx.ascii {
        &ASCII_HEATMAP
    } else {
        &UNICODE_HEATMAP
    };
    let sep = ctx.sep();
    let peak_mag = peak.as_ref().map_or(0.0, |(_, _, v)| v.magnitude());
    let peak_note = peak.map_or_else(
        || "no activity".to_string(),
        |(d, wd, v)| format!("peak {} on {d} ({wd})", metric.format_display(v, true)),
    );
    let legend_tiles = (0..5)
        .map(|lvl| ctx.style(HEATMAP_ANSI_CODES[lvl], glyphs[lvl]))
        .collect::<Vec<_>>()
        .join(" ");
    let span = if weeks.is_empty() {
        ACTIVITY_WEEKS
    } else {
        weeks.len()
    };
    let title = if include_metric_tag {
        format!("Activity ({span}w {sep} {}):", metric.label())
    } else {
        format!("Activity ({span}w):")
    };
    writeln!(
        out,
        "\n{} {peak_note} {sep} {} {legend_tiles} {}",
        ctx.style(TITLE, &title),
        ctx.style(DIM, "Less"),
        ctx.style(DIM, "More"),
    )?;
    if weeks.is_empty() {
        return Ok(());
    }

    let week_dates: Vec<Option<Date>> = weeks.iter().map(|w| w.week_start.parse().ok()).collect();
    let month_hdr = build_month_header(&week_dates);
    if !month_hdr.is_empty() {
        writeln!(out, "{}", ctx.style(DIM, &format!("       {month_hdr}")))?;
    }

    for (wd_idx, wd_name) in WEEKDAY_NAMES.iter().enumerate() {
        let wd_label = ctx.style(DIM, wd_name);
        if let Some(last_w) = weeks.iter().rposition(|w| w.daily[wd_idx].is_some()) {
            let cells: Vec<String> = weeks[..=last_w]
                .iter()
                .map(|week| match &week.daily[wd_idx] {
                    Some((_, val)) => {
                        let lvl = heatmap_level_f64(val.magnitude(), peak_mag);
                        ctx.style(HEATMAP_ANSI_CODES[lvl], glyphs[lvl])
                    }
                    None => "  ".to_string(),
                })
                .collect();
            writeln!(out, "  {wd_label}  {}", cells.join(" "))?;
        } else {
            writeln!(out, "  {wd_label}")?;
        }
    }
    Ok(())
}

fn static_bar(value: f64, max: f64, width: usize, ascii: bool) -> String {
    if width == 0 || !value.is_finite() || !max.is_finite() || value <= 0.0 || max <= 0.0 {
        return String::new();
    }
    let filled = ((value / max).clamp(0.0, 1.0) * (width as f64))
        .round()
        .max(1.0) as usize;
    (if ascii { "#" } else { "█" }).repeat(filled.min(width))
}

fn write_daily_table<W: Write>(
    out: &mut W,
    report: &StatsReport,
    metric: StatsMetric,
    show_cost: bool,
    ctx: RenderCtx,
) -> io::Result<()> {
    use Col::*;
    if report.daily.is_empty() {
        return Ok(());
    }
    // Show newest days first; cap unfiltered all-time static output to 14 active days.
    let mut rows: Vec<&DailyUsage> = report.daily.iter().rev().collect();
    let total_days = rows.len();
    let omitted = if report.filter_days.is_none() && total_days > DEFAULT_STATIC_DAILY_LIMIT {
        rows.truncate(DEFAULT_STATIC_DAILY_LIMIT);
        total_days - rows.len()
    } else {
        0
    };
    let title = if omitted > 0 {
        format!(
            "Daily (latest {} of {total_days}d {} {}):",
            rows.len(),
            ctx.sep(),
            metric.label()
        )
    } else {
        format!("Daily ({total_days}d {} {}):", ctx.sep(), metric.label())
    };
    ctx.title(out, &title)?;

    let cost_extra = show_cost && metric != StatsMetric::Cost;
    let tbl = ctx
        .table(&[
            L("Date", 10),
            R1("Turns", 6),
            R("Input", 8),
            R("Cache", 8),
            R("Output", 8),
            R("Cache Hit", 9),
            R(metric.label(), 10),
        ])
        .col_if(cost_extra, R("Est. Cost", 9))
        .col_if(true, L("Bar", 0))
        .open(out, false)?;

    let max_mag = rows
        .iter()
        .map(|d| metric.extract(*d).magnitude())
        .fold(0.0_f64, f64::max);
    for d in &rows {
        let cache = d.cache_read_tokens.saturating_add(d.cache_write_tokens);
        let val = metric.extract(*d);
        let bar = static_bar(val.magnitude(), max_mag, 10, ctx.ascii);
        tbl.row()
            .str(&d.date)
            .u64(d.requests)
            .tok(d.input_tokens)
            .tok(cache)
            .tok(d.output_tokens)
            .str(&format_pct(d.cache_hit_pct()))
            .styled(&metric.format_display(val, true), "1;38;5;81")
            .if_then(cost_extra, |r| {
                r.str(&StatsMetric::Cost.format_display(StatsMetric::Cost.extract(*d), true));
            })
            .styled(&bar, "38;5;42")
            .write(out)?;
    }
    if omitted > 0 {
        ctx.dim_note(
            out,
            &format!("... {omitted} older active days omitted (use --days N or interactive TUI)"),
        )?;
    }
    Ok(())
}

pub(super) fn format_quota_source_age(q: &StatsQuotaReport) -> String {
    if q.from_cache {
        format!("cached {}", format_duration_compact(q.age_secs))
    } else {
        "live".to_string()
    }
}

pub(super) fn format_quota_window_brief(
    pool_name: &str,
    win: &QuotaWindowReport,
    is_long_window: bool,
) -> String {
    let metric = win.format_remaining();
    let display_label = if win.label.eq_ignore_ascii_case(pool_name) {
        if is_long_window {
            "7d"
        } else {
            "5h"
        }
    } else if pool_name.eq_ignore_ascii_case("Claude/3P") {
        win.label.strip_prefix("3p ").unwrap_or(&win.label)
    } else {
        win.label.as_str()
    };
    let mut out = format!("{display_label} {metric}");
    if let Some(ref reset) = win.reset_compact {
        let _ = write!(out, " ({reset})");
    }
    if win.show_exhaustion_warning() {
        out.push_str(" !");
    }
    out
}

fn format_retry_inner(diag: &ScanDiagnostics, ascii: bool, compact: bool) -> Option<String> {
    if diag.retry_count == 0 {
        return None;
    }
    let times = if ascii { "x" } else { "×" };
    let mut parts: Vec<String> = [
        (diag.retries_429, "429"),
        (diag.retries_503, "503"),
        (
            diag.retries_non_429_503(),
            if compact { "err" } else { "other" },
        ),
    ]
    .into_iter()
    .filter(|&(n, _)| n > 0)
    .map(|(n, lbl)| format!("{n}{times}{lbl}"))
    .collect();
    let delay = diag
        .total_retry_delay_secs
        .is_finite()
        .then_some(diag.total_retry_delay_secs)
        .filter(|&s| s >= 0.5);
    if compact {
        let base = if parts.is_empty() {
            format!("{} retry", diag.retry_count)
        } else {
            parts.join(" ")
        };
        return Some(match delay {
            Some(s) => format!(
                "{base} ({})",
                format_duration_compact(s.round().max(1.0) as u64)
            ),
            None => base,
        });
    }
    if let Some(s) = delay {
        let d = if s >= 60.0 {
            format_duration_compact(s.round() as u64)
        } else {
            format!("{s:.1}s")
        };
        parts.push(format!("{d} delay"));
    }
    let noun = plural(diag.retry_count, "retry", "retries");
    Some(if parts.is_empty() {
        format!("{} {noun}", diag.retry_count)
    } else {
        format!("{} {noun} ({})", diag.retry_count, parts.join(", "))
    })
}

fn diagnostic_parts(
    diag: &ScanDiagnostics,
    ascii: bool,
    compact: bool,
) -> Vec<(&'static str, String)> {
    let retry_ansi = if diag.retries_429 > 0 { RED } else { YELLOW };
    let cmp_lbl = if compact {
        "cmp"
    } else {
        plural(diag.compaction_steps, "compaction", "compactions")
    };
    let err_lbl = if compact {
        "err"
    } else {
        plural(diag.error_steps, "error", "errors")
    };
    [
        format_retry_inner(diag, ascii, compact).map(|s| (retry_ansi, s)),
        (diag.compaction_steps > 0)
            .then(|| (YELLOW, format!("{} {cmp_lbl}", diag.compaction_steps))),
        (diag.error_steps > 0).then(|| (RED, format!("{} {err_lbl}", diag.error_steps))),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn format_diagnostics_inner(diag: &ScanDiagnostics, ascii: bool, compact: bool) -> Option<String> {
    let parts: Vec<String> = diagnostic_parts(diag, ascii, compact)
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    (!parts.is_empty()).then(|| parts.join(if ascii { " | " } else { " · " }))
}

/// Compact retry anomaly label for tight TUI strips (e.g. `2×429 1×503 (12s)`).
pub(super) fn format_retry_compact(diag: &ScanDiagnostics, ascii: bool) -> Option<String> {
    format_retry_inner(diag, ascii, true)
}

/// Compact diagnostics summary for TUI summary cards (e.g. `2×429 1×503 (12s) · 2 cmp`).
pub(super) fn format_diagnostics_compact(diag: &ScanDiagnostics, ascii: bool) -> Option<String> {
    format_diagnostics_inner(diag, ascii, true)
}

fn write_quota_section<W: Write>(
    out: &mut W,
    q: &StatsQuotaReport,
    ctx: RenderCtx,
) -> io::Result<()> {
    if !q.has_visible_content() {
        return Ok(());
    }
    let sep = if ctx.ascii { " | " } else { " · " };
    let meta: Vec<String> = [
        q.plan_tier
            .as_deref()
            .map(sanitize_inline_text)
            .filter(|s| !s.is_empty()),
        q.ai_credits.map(|credits| {
            let tag = match classify_credit_severity(credits) {
                CreditSeverity::Critical => " [empty]",
                CreditSeverity::Low => " [low]",
                CreditSeverity::Ok => "",
            };
            format!("AI credits {credits}{tag}")
        }),
        Some(format_quota_source_age(q)),
    ]
    .into_iter()
    .flatten()
    .collect();
    ctx.title(out, &format!("Quota ({}):", meta.join(sep)))?;

    let mut items: Vec<String> = q
        .pools
        .iter()
        .filter_map(|pool| {
            let wins: Vec<String> = [
                (pool.short_window.as_ref(), false),
                (pool.long_window.as_ref(), true),
            ]
            .into_iter()
            .filter_map(|(opt, is_long)| {
                let win = opt?;
                let code = match win.severity() {
                    QuotaSeverity::Critical => "1;38;5;203",
                    QuotaSeverity::Exhausting => "1;38;5;221",
                    QuotaSeverity::Warn => YELLOW,
                    QuotaSeverity::Ok => GREEN,
                };
                Some(ctx.style(code, &format_quota_window_brief(&pool.name, win, is_long)))
            })
            .collect();
            (!wins.is_empty())
                .then(|| format!("{} {}", ctx.style(BOLD, &pool.name), wins.join(", ")))
        })
        .collect();
    for credit in q.extra_credits() {
        let code = match credit.severity {
            CreditSeverity::Critical => "1;38;5;203",
            CreditSeverity::Low => YELLOW,
            CreditSeverity::Ok => GREEN,
        };
        items.push(ctx.style(
            code,
            &format!("{} {}", credit.label, credit.remaining_amount),
        ));
    }
    if !items.is_empty() {
        writeln!(out, "  {}", items.join(sep))?;
    }
    Ok(())
}

fn write_models_table<W: Write>(
    out: &mut W,
    models: &[ModelStats],
    section_title: Option<&str>,
    (min_w, max_w): (usize, usize),
    show_cost: bool,
    ctx: RenderCtx,
) -> io::Result<()> {
    use Col::*;
    let model_w = clamped_width(models.iter().map(|m| m.model.as_str()), min_w, min_w, max_w);
    if let Some(title) = section_title {
        ctx.title(out, title)?;
    }
    let tbl = ctx
        .table(&[
            T("Model", model_w),
            R1("Turns", 6),
            R("Tokens", 8),
            R("Output", 8),
            R("Thinking", 8),
            R("Cache Hit", 9),
            R("Med tok/s", 9),
            R("Med TTFT", 8),
        ])
        .col_if(show_cost, R("Est. Cost", 9))
        .open(out, section_title.is_none())?;

    for m in models {
        let priced = m.requests.saturating_sub(m.unpriced_requests);
        tbl.row()
            .str(&m.model)
            .u64(m.requests)
            .tok(m.total_tokens)
            .tok(m.output_tokens)
            .tok(m.thinking_tokens)
            .hit(m.cache_hit_pct())
            .spd(m.median_tok_per_sec)
            .ttft(m.median_ttft_secs)
            .if_then(show_cost, |r| {
                r.str(&format_usd_full(m.priced_usd, priced, m.unpriced_requests));
            })
            .write(out)?;
    }
    Ok(())
}

/// Renders [`StatsReport`] using `metric` for the daily usage table and optional metric-colored heatmap.
pub(super) fn render_stats_report_with_metric<W: Write>(
    report: &StatsReport,
    metric: StatsMetric,
    metric_heatmap: Option<&[HeatmapWeek]>,
    no_color: bool,
    ascii: bool,
    out: &mut W,
) -> io::Result<()> {
    use Col::*;
    let ctx = RenderCtx { no_color, ascii };
    ctx.banner(
        out,
        [
            Some("agy-statusline stats".to_string()),
            Some(format!(
                "Local {} ({})",
                report.today_local, report.timezone
            )),
            report.filter_days.map(|d| format!("Last {d}d")),
            (metric != StatsMetric::Total).then(|| format!("Metric {}", metric.label())),
            report
                .first_active_date
                .as_deref()
                .map(|f| format!("first {f}")),
        ],
    )?;

    let show_cost =
        report.windows.all_time.priced_requests > 0 || report.totals.priced_requests > 0;
    let win_tbl = ctx
        .table(&[
            L("Window", 10),
            R1("Turns", 6),
            R("Input", 8),
            R("Cache", 8),
            R("Output", 8),
            R("Thinking", 8),
            R("Cache Hit", 9),
        ])
        .col_if(show_cost, L("Est. Cost", 0))
        .open(out, false)?;

    let filter_label = report.filter_days.map(|d| format!("Last {d}d"));
    for (label, s) in filter_label
        .as_deref()
        .map(|l| (l, &report.totals))
        .into_iter()
        .chain([
            ("Today", &report.windows.today),
            ("7d", &report.windows.last_7d),
            ("30d", &report.windows.last_30d),
            ("All-Time", &report.windows.all_time),
        ])
    {
        win_tbl
            .row()
            .str(label)
            .period_tokens(s, s.cache_read_tokens)
            .tok(s.thinking_tokens)
            .str(&format_pct(s.cache_hit_pct()))
            .summary_cost_if(show_cost, s)
            .write(out)?;
    }

    if let Some(quota) = report.quota.as_ref() {
        write_quota_section(out, quota, ctx)?;
    }
    match (metric, metric_heatmap) {
        (m, Some(weeks)) if m != StatsMetric::Total => {
            write_heatmap_grid(out, weeks, m, true, ctx)?;
        }
        _ => {
            let fallback = weekly_usage_to_heatmap(report);
            write_heatmap_grid(out, &fallback, StatsMetric::Total, false, ctx)?;
        }
    }
    write_daily_table(out, report, metric, show_cost, ctx)?;

    if report.models.is_empty() {
        writeln!(out, "\nModels: none recorded")?;
    } else {
        write_models_table(out, &report.models, None, (20, 36), show_cost, ctx)?;
    }

    let db_speed = report
        .sqlite
        .median_tok_per_sec
        .map_or_else(|| "-".to_string(), |s| format!("{s:.1} tok/s"));
    let db_ttft = report
        .sqlite
        .median_ttft_secs
        .map_or_else(|| "-".to_string(), |t| format!("{t:.2}s"));
    writeln!(
        out,
        "\nSQLite Turns: {} turns across {} DBs {} med {db_speed} {} TTFT {db_ttft}",
        report.sqlite.completed_turns,
        report.sqlite.db_files,
        ctx.sep(),
        ctx.sep(),
    )?;
    if let Some(diag_line) = format_diagnostics_inner(&report.diagnostics, ascii, false) {
        let code = if report.diagnostics.retries_429 > 0 || report.diagnostics.error_steps > 0 {
            RED
        } else {
            YELLOW
        };
        writeln!(out, "Diagnostics:  {}", ctx.style(code, &diag_line))?;
    }
    Ok(())
}

pub(super) fn format_subagent_short_label(id: &str, agent: Option<&str>) -> String {
    let short: String = id.chars().take(8).collect();
    agent.map_or_else(|| short.clone(), |a| format!("{short} [{a}]"))
}

pub(super) fn format_conversation_display_title(item: &ConversationListItem) -> String {
    let base = item.title.as_deref().unwrap_or("(untitled)");
    let with_sub = match (
        item.parent_conversation_id.is_some(),
        item.agent_name.as_deref(),
    ) {
        (true, Some(agent)) => format!("[{agent}] {base}"),
        (true, None) => format!("[sub] {base}"),
        (false, _) => base.to_string(),
    };
    match item.status {
        Some(ConversationStatus::Waiting) => format!("[wait] {with_sub}"),
        Some(ConversationStatus::Running) => format!("[run] {with_sub}"),
        Some(ConversationStatus::Killed) => format!("[kill] {with_sub}"),
        None => with_sub,
    }
}

pub(super) fn format_conversation_cost(item: &ConversationListItem) -> String {
    item.priced_usd.map_or_else(
        || "-".to_string(),
        |usd| {
            let base = format_usd_short(usd);
            if item.unpriced_requests > 0 {
                format!("{base}+")
            } else {
                base
            }
        },
    )
}

pub(super) fn format_turn_time(ts: Option<&str>, multi_day: bool) -> &str {
    let Some(s) = ts else { return "-" };
    // "YYYY-MM-DD HH:MM:SS" -> "MM-DD HH:MM" or "HH:MM:SS"
    if multi_day {
        s.get(5..16).unwrap_or(s)
    } else {
        s.get(11..19).unwrap_or(s)
    }
}

pub(super) fn format_ttft_compact(secs: f64) -> String {
    if secs >= 60.0 {
        let total = secs.round() as u64;
        format!("{}m{:02}s", total / 60, total % 60)
    } else {
        format!("{secs:.2}s")
    }
}

pub(super) fn format_time_span(
    first: Option<&str>,
    last: Option<&str>,
    duration_secs: Option<u64>,
    arrow: &str,
) -> Option<String> {
    let (first, last) = (first?, last?);
    let base = if first == last {
        first.to_string()
    } else if first.get(..10) == last.get(..10) {
        format!("{first} {arrow} {}", last.get(11..19).unwrap_or(last))
    } else {
        format!("{first} {arrow} {last}")
    };
    Some(match duration_secs {
        Some(secs) if secs > 0 => format!("{base} ({})", format_duration_compact(secs)),
        _ => base,
    })
}

/// Renders a single-conversation usage report (`agy-statusline stats <CONVERSATION_ID>`).
pub(super) fn render_conversation_stats_report<W: Write>(
    report: &ConversationStatsReport,
    metric: StatsMetric,
    show_all_turns: bool,
    no_color: bool,
    ascii: bool,
    out: &mut W,
) -> io::Result<()> {
    use Col::*;
    let ctx = RenderCtx { no_color, ascii };
    let r = report;
    let (sep, arrow, dash) = if ascii {
        ("|", "->", "-")
    } else {
        ("·", "→", "–")
    };
    ctx.banner(
        out,
        [
            Some("agy-statusline stats".to_string()),
            Some(format!("Conversation {}", report.conversation_id)),
            Some(report.source.clone()),
            Some(report.timezone.clone()),
            (metric != StatsMetric::Total).then(|| format!("Metric {}", metric.label())),
        ],
    )?;

    if let Some(title) = report.title.as_deref() {
        writeln!(out, "  {}", ctx.style(BOLD, title))?;
    }
    let meta: Vec<String> = [
        report.agent_name.as_deref().map(|a| format!("agent {a}")),
        report
            .parent_conversation_id
            .as_deref()
            .map(|p| format!("parent {p}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !meta.is_empty() {
        ctx.dim_note(out, &meta.join(&format!(" {sep} ")))?;
    }

    let mut info: Vec<String> = [
        (report.models.len() == 1).then(|| ctx.style(ACCENT, &report.models[0].model)),
        format_time_span(
            report.first_turn_local.as_deref(),
            report.last_turn_local.as_deref(),
            report.duration_secs,
            arrow,
        )
        .map(|s| ctx.style(DIM, &s)),
        report
            .peak_context_tokens
            .map(|p| ctx.style(DIM, &format!("peak ctx {}", fmt_tok(p)))),
        (report.mid_session_misses > 0).then(|| {
            let noun = plural(report.mid_session_misses, "cache miss", "cache misses");
            let usd = if report.mid_session_miss_usd > 0.0 {
                format!(" ({})", format_usd_short(report.mid_session_miss_usd))
            } else {
                String::new()
            };
            ctx.style(RED, &format!("{} {noun}{usd}", report.mid_session_misses))
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let diag = &report.diagnostics.total;
    let mut diag_parts = diagnostic_parts(diag, ascii, false);
    if diag.retry_count > 0 && diag.compaction_steps > 0 {
        diag_parts.swap(0, 1);
    }
    info.extend(
        diag_parts
            .into_iter()
            .map(|(code, text)| ctx.style(code, &text)),
    );
    if !info.is_empty() {
        writeln!(out, "  {}", info.join(&ctx.style(DIM, &format!(" {sep} "))))?;
    }

    let show_cost = report.totals.priced_requests > 0;
    let has_sub = !report.subagents.is_empty();
    let sum_tbl = ctx
        .table(&[])
        .col_if(has_sub, L("Scope", 10))
        .cols(&[
            if has_sub {
                R1("Turns", 6)
            } else {
                R("Turns", 5)
            },
            R("Input", 8),
            R("Cache", 8),
            R("Output", 8),
            R("Thinking", 8),
            R("Cache Hit", 9),
            R("Med tok/s", 9),
            R("Med TTFT", 8),
        ])
        .col_if(show_cost, R("Est. Cost", 9))
        .open(out, true)?;

    let write_sum = |out: &mut W, scope: Option<&str>, s: &PeriodSummary, spd, ttft| {
        let cache = s.cache_read_tokens.saturating_add(s.cache_write_tokens);
        sum_tbl
            .row()
            .if_then(scope.is_some(), |row| {
                row.str(scope.unwrap_or_default());
            })
            .period_tokens(s, cache)
            .tok(s.thinking_tokens)
            .hit(s.cache_hit_pct())
            .spd(spd)
            .ttft(ttft)
            .summary_cost_if(show_cost, s)
            .write(out)
    };
    let (tot_spd, tot_ttft) = (r.sqlite.median_tok_per_sec, r.sqlite.median_ttft_secs);
    if has_sub {
        let sub_lbl = format!("Sub ({})", r.subagents.len());
        write_sum(
            out,
            Some("Main"),
            &r.main,
            r.main_median_tok_per_sec,
            r.main_median_ttft_secs,
        )?;
        write_sum(
            out,
            Some(&sub_lbl),
            &r.subagents_summary,
            r.subagents_median_tok_per_sec,
            r.subagents_median_ttft_secs,
        )?;
        write_sum(out, Some("Total"), &r.totals, tot_spd, tot_ttft)?;
    } else {
        write_sum(out, None, &r.totals, tot_spd, tot_ttft)?;
    }

    if has_sub {
        ctx.title(out, &format!("Subagents ({}):", r.subagents.len()))?;
        let sub_labels: Vec<String> = r
            .subagents
            .iter()
            .map(|sub| {
                let base =
                    format_subagent_short_label(&sub.conversation_id, sub.agent_name.as_deref());
                sub.title
                    .as_deref()
                    .map_or_else(|| base.clone(), |t| format!("{base} {t}"))
            })
            .collect();
        let sub_w = clamped_width(sub_labels.iter().map(String::as_str), 16, 16, 36);
        let sub_tbl = ctx
            .table(&[
                T("Subagent", sub_w),
                R1("Turns", 6),
                R("Input", 8),
                R("Cache", 8),
                R("Output", 8),
                R("Cache Hit", 9),
                R("Med tok/s", 9),
            ])
            .col_if(show_cost, R("Est. Cost", 9))
            .open(out, false)?;
        for (sub, label) in r.subagents.iter().zip(&sub_labels) {
            let s = &sub.summary;
            let cache = s.cache_read_tokens.saturating_add(s.cache_write_tokens);
            sub_tbl
                .row()
                .str(label)
                .period_tokens(s, cache)
                .hit(s.cache_hit_pct())
                .spd(sub.median_tok_per_sec)
                .summary_cost_if(show_cost, s)
                .write(out)?;
        }
    }

    if report.models.is_empty() {
        writeln!(out, "\nModels: none recorded")?;
    } else if report.models.len() > 1 {
        let title = format!("Models ({}):", report.models.len());
        write_models_table(out, &report.models, Some(&title), (16, 36), show_cost, ctx)?;
    }

    if !report.turns.is_empty() {
        let total_turns = report.turns.len();
        let start = if show_all_turns {
            0
        } else {
            total_turns.saturating_sub(DEFAULT_STATIC_TURN_LIMIT)
        };
        let visible = &report.turns[start..];
        let title = if start > 0 {
            format!("Turns (latest {} of {total_turns}):", visible.len())
        } else {
            format!("Turns ({total_turns}):")
        };
        ctx.title(out, &title)?;

        let multi_day = matches!(
            (
                report.first_turn_local.as_deref().and_then(|s| s.get(..10)),
                report.last_turn_local.as_deref().and_then(|s| s.get(..10)),
            ),
            (Some(a), Some(b)) if a != b
        );
        let idx_w = total_turns.to_string().len().max(2);
        let show_model_col = report.models.len() > 1 || has_sub;
        let labels: Vec<String> = if show_model_col {
            visible
                .iter()
                .map(|t| {
                    if t.is_subagent {
                        format!("sub:{}", t.model)
                    } else {
                        t.model.clone()
                    }
                })
                .collect()
        } else {
            Vec::new()
        };
        let model_w = clamped_width(labels.iter().map(String::as_str), 14, 14, 28);
        let num_w = if show_model_col { 7 } else { 8 };
        let turn_tbl = ctx
            .table(&[R("#", idx_w), L("Time", if multi_day { 11 } else { 8 })])
            .col_if(show_model_col, T("Model", model_w))
            .cols(&[
                R("Ctx", 7),
                R("Input", num_w),
                R("Cache", num_w),
                R("Output", num_w),
                R("Cache Hit", 9),
                R("tok/s", 7),
                R("TTFT", 7),
            ])
            .col_if(show_cost, R("Cost", 8))
            .open(out, false)?;
        if start > 0 {
            ctx.dim_note(
                out,
                &format!("... turns #1{dash}#{start} omitted (use --all or --json)"),
            )?;
        }
        for (pos, t) in visible.iter().enumerate() {
            let cache = t.cache_read_tokens.saturating_add(t.cache_write_tokens);
            let ctx_tok = t.input_tokens.saturating_add(cache);
            turn_tbl
                .row()
                .u64(t.index as u64)
                .str(format_turn_time(t.timestamp_local.as_deref(), multi_day))
                .if_then(show_model_col, |r| {
                    r.str(&labels[pos]);
                })
                .tok(ctx_tok)
                .tok(t.input_tokens)
                .tok(cache)
                .tok(t.output_tokens)
                .hit(t.cache_hit_pct)
                .spd(t.tok_per_sec)
                .ttft(t.ttft_secs)
                .if_then(show_cost, |r| {
                    let raw = t
                        .priced_usd
                        .map_or_else(|| "-".to_string(), format_usd_short);
                    r.push(
                        &raw,
                        t.priced_usd.is_some_and(|u| u >= 0.50).then_some(YELLOW),
                    );
                })
                .write(out)?;
        }
    }

    if report.sqlite.db_files > 1 || report.sqlite.completed_turns != report.totals.requests {
        let db_unit = plural(report.sqlite.db_files, "DB", "DBs");
        let msg = format!(
            "SQLite: {} speed samples across {} {db_unit}",
            report.sqlite.completed_turns, report.sqlite.db_files,
        );
        writeln!(out, "\n{}", ctx.style(DIM, &msg))?;
    }
    Ok(())
}

pub(super) fn format_conversation_turns(it: &ConversationListItem) -> String {
    if it.turns > 0 {
        it.turns.to_string()
    } else if let Some(steps) = it.step_count {
        format!("{steps}st")
    } else {
        "-".to_string()
    }
}

pub(super) fn format_conversation_tokens(it: &ConversationListItem) -> String {
    if it.total_tokens > 0 {
        fmt_tok(it.total_tokens)
    } else {
        "-".to_string()
    }
}

pub(super) fn format_conversation_duration(it: &ConversationListItem) -> String {
    it.duration_secs
        .filter(|&s| s > 0)
        .map_or_else(|| "-".to_string(), format_duration_compact)
}

pub(super) fn format_conversation_subagents(it: &ConversationListItem) -> String {
    if it.subagent_count > 0 {
        format!("+{}", it.subagent_count)
    } else {
        "-".to_string()
    }
}

pub(super) fn format_conversation_source_tag(it: &ConversationListItem) -> &'static str {
    if it.source == "desktop" {
        "app"
    } else {
        "cli"
    }
}

/// Renders a static historical conversation table (`agy-statusline conversations --plain`).
pub(super) fn render_conversations_list<W: Write>(
    items: &[ConversationListItem],
    timezone: &str,
    view: &ConversationsViewOptions<'_>,
    opts: &super::StatsOptions<'_>,
    out: &mut W,
) -> io::Result<()> {
    use Col::*;
    let ctx = RenderCtx {
        no_color: opts.no_color,
        ascii: opts.ascii,
    };
    ctx.banner(
        out,
        [
            Some("agy-statusline conversations".to_string()),
            Some(format!("{} found", items.len())),
            Some(timezone.to_string()),
            view.show_subagents.then(|| "+Sub".to_string()),
            view.effective_cwd_filter().map(|d| {
                format!(
                    "Cwd:{}",
                    d.file_name().and_then(|n| n.to_str()).unwrap_or(".")
                )
            }),
            view.group_by_workspace.then(|| "Grouped".to_string()),
            view.query
                .map(str::trim)
                .filter(|q| !q.is_empty())
                .map(|q| format!("/{q}")),
        ],
    )?;

    if items.is_empty() {
        writeln!(out)?;
        return ctx.dim_note(out, "No matching local conversations found.");
    }

    let shown = &items[..items
        .len()
        .min(view.limit.unwrap_or(DEFAULT_STATIC_CONVERSATION_LIMIT))];
    let show_src =
        items.iter().any(|it| it.source == "cli") && items.iter().any(|it| it.source == "desktop");
    let show_cost = shown.iter().any(|it| it.priced_usd.is_some());
    let show_diag = shown.iter().any(|it| !it.diagnostics.is_empty());

    let titles: Vec<String> = shown
        .iter()
        .map(format_conversation_display_title)
        .collect();
    let title_w = clamped_width(titles.iter().map(String::as_str), 20, 16, 40);
    let model_w = clamped_width(shown.iter().filter_map(|it| it.model.as_deref()), 8, 8, 18);
    let ws_w = clamped_width(
        shown.iter().filter_map(|it| it.workspace.as_deref()),
        9,
        9,
        18,
    );

    let tbl = ctx
        .table(&[
            L("Modified", 16),
            L("ID", 8),
            T("Title", title_w),
            T("Model", model_w),
        ])
        .col_if(!view.group_by_workspace, T("Workspace", ws_w))
        .cols(&[R("Turns", 5), R("Tokens", 7), R("Hit%", 6)])
        .col_if(show_cost, R("Cost", 7))
        .cols(&[R("Dur", 6), R("Sub", 3)])
        .col_if(show_diag, L("Diag", 0))
        .col_if(show_src, L("Src", 0))
        .open(out, true)?;

    let write_row = |out: &mut W, idx: usize| -> io::Result<()> {
        let it = &shown[idx];
        let modified = if it.last_modified_local.is_empty() {
            "-"
        } else {
            &it.last_modified_local
        };
        let short_id: String = it.conversation_id.chars().take(8).collect();
        let title_ansi = match it.status {
            Some(ConversationStatus::Waiting) => Some("1;38;5;221"),
            Some(ConversationStatus::Running) => Some(BANNER),
            _ if it.parent_conversation_id.is_some() => Some(SUB),
            Some(ConversationStatus::Killed) => Some(DIM),
            None => it.title.is_none().then_some(DIM),
        };
        let sub_ansi = if it.subagent_count > 0 { SUB } else { DIM };
        tbl.row()
            .styled(modified, DIM)
            .styled(&short_id, ACCENT)
            .push(&titles[idx], title_ansi)
            .styled(it.model.as_deref().unwrap_or("-"), TITLE)
            .if_then(!view.group_by_workspace, |r| {
                r.styled(it.workspace.as_deref().unwrap_or("-"), "38;5;75");
            })
            .str(&format_conversation_turns(it))
            .str(&format_conversation_tokens(it))
            .str(&format_pct(it.cache_hit_pct))
            .if_then(show_cost, |r| {
                r.str(&format_conversation_cost(it));
            })
            .str(&format_conversation_duration(it))
            .styled(&format_conversation_subagents(it), sub_ansi)
            .if_then(show_diag, |r| {
                let s = format_diagnostics_compact(&it.diagnostics, ctx.ascii)
                    .unwrap_or_else(|| "-".to_string());
                r.styled(
                    &s,
                    if it.diagnostics.is_empty() {
                        DIM
                    } else {
                        "38;5;214"
                    },
                );
            })
            .if_then(show_src, |r| {
                r.styled(format_conversation_source_tag(it), DIM);
            })
            .write(out)
    };

    if view.group_by_workspace {
        let indices: Vec<usize> = (0..shown.len()).collect();
        let arrow = if ctx.ascii { ">" } else { "▸" };
        let sep = ctx.sep();
        for group in &group_conversations_by_workspace(shown, &indices) {
            let cost_part = if group.has_priced {
                format!(" {sep} {}", format_usd_short(group.priced_usd))
            } else {
                String::new()
            };
            let path_part = group.path.as_deref().map_or_default(|p| format!("  {p}"));
            let grp_line = format!(
                "{arrow} {} ({} convs {sep} {}{cost_part}){path_part}",
                group.label,
                group.indices.len(),
                fmt_tok(group.total_tokens),
            );
            writeln!(out, "\n  {}", ctx.style("1;38;5;75", &grp_line))?;
            for &idx in &group.indices {
                write_row(out, idx)?;
            }
        }
    } else {
        for idx in 0..shown.len() {
            write_row(out, idx)?;
        }
    }

    if shown.len() < items.len() {
        writeln!(out)?;
        ctx.dim_note(
            out,
            &format!(
                "... showing {} of {} conversations (use --limit N or run interactively in a TTY)",
                shown.len(),
                items.len(),
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::stats::test_util::day;
    use crate::stats::{
        build_weekly_usage, ConversationTurnStats, ModelStats, SqliteStats, WeeklyUsage,
    };

    fn weekly_for(today: &str, daily: &[(&str, u64)]) -> Vec<WeeklyUsage> {
        let map: HashMap<i64, u64> = daily.iter().map(|&(d, tok)| (day(d), tok)).collect();
        build_weekly_usage(day(today), &map)
    }

    fn render_stats(report: &StatsReport, no_color: bool, ascii: bool) -> String {
        let mut out = Vec::new();
        render_stats_report_with_metric(
            report,
            StatsMetric::Total,
            None,
            no_color,
            ascii,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn render_conv(report: &ConversationStatsReport, show_all: bool) -> String {
        let mut out = Vec::new();
        render_conversation_stats_report(
            report,
            StatsMetric::Total,
            show_all,
            true,
            false,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn conv_turn(
        index: usize,
        input_tokens: u64,
        cache_read_tokens: u64,
        hit_pct: f64,
        usd: f64,
        ttft_secs: f64,
    ) -> ConversationTurnStats {
        ConversationTurnStats {
            index,
            conversation_id: "a724a956-091b-4bc9-a168-c301b572b1ed".to_string(),
            is_subagent: false,
            timestamp_local: Some(format!("2026-11-24 17:{index:02}:00")),
            model: "Gemini 4 Neon".to_string(),
            input_tokens,
            cache_read_tokens,
            cache_write_tokens: 0,
            output_tokens: 500,
            thinking_tokens: 100,
            total_tokens: input_tokens + cache_read_tokens + 500,
            cache_hit_pct: Some(hit_pct),
            priced_usd: Some(usd),
            tok_per_sec: Some(135.0),
            ttft_secs: Some(ttft_secs),
        }
    }

    #[test]
    fn github_tile_activity_renders_20w_grid_months_and_blanks_future_days() {
        let report = StatsReport {
            today_local: "2026-11-18".to_string(),
            timezone: "UTC+08:00".to_string(),
            today_utc: "2026-11-18".to_string(),
            weekly: weekly_for(
                "2026-11-18",
                &[
                    ("2026-11-03", 250_000),
                    ("2026-11-15", 1_000_000),
                    ("2026-11-16", 500_000),
                    ("2026-11-17", 750_000),
                    // Clock-skewed future date after today_local must stay blank and uncounted.
                    ("2026-11-20", 9_999_999),
                ],
            ),
            ..Default::default()
        };

        let unicode_text = render_stats(&report, true, false);
        assert!(unicode_text
            .contains("Activity (20w): peak 1M on 2026-11-15 (Sun) · Less ·· ░░ ▒▒ ▓▓ ██ More"));
        assert!(
            unicode_text.contains("       Jul         Aug            Sep         Oct         Nov")
        );
        assert!(unicode_text
            .contains("  Mon  ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ▒▒"));
        assert!(unicode_text
            .contains("  Tue  ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ░░ ·· ▓▓"));
        assert!(unicode_text
            .contains("  Wed  ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ··"));
        assert!(unicode_text
            .contains("  Thu  ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ··\n"));
        assert!(unicode_text
            .contains("  Sun  ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ·· ██\n"));

        // Trailing-month week 0 omits Jun collision, and year-rollover renders Jan cleanly.
        let trailing = StatsReport {
            today_local: "2026-11-11".to_string(),
            timezone: "UTC".to_string(),
            today_utc: "2026-11-11".to_string(),
            weekly: weekly_for("2026-11-11", &[]),
            ..Default::default()
        };
        let trailing_text = render_stats(&trailing, true, true);
        assert!(!trailing_text.contains("JunJul"));
        assert!(trailing_text.contains("          Jul         Aug"));

        let rollover = StatsReport {
            today_local: "2027-01-06".to_string(),
            timezone: "UTC".to_string(),
            today_utc: "2027-01-06".to_string(),
            weekly: weekly_for("2027-01-06", &[]),
            ..Default::default()
        };
        let rollover_text = render_stats(&rollover, false, true);
        assert!(rollover_text.contains("\x1b["));
        assert!(rollover_text.contains("Dec         Jan"));
    }

    #[test]
    fn render_stats_report_aligns_long_and_unicode_model_names() {
        let report = StatsReport {
            today_local: "2026-11-18".to_string(),
            timezone: "UTC".to_string(),
            today_utc: "2026-11-18".to_string(),
            models: vec![
                ModelStats {
                    model: "extremely-long-model-display-name-45-chars-xy".to_string(),
                    requests: 3,
                    input_tokens: 300,
                    cache_read_tokens: 1_000,
                    total_tokens: 1_500,
                    output_tokens: 200,
                    thinking_tokens: 50,
                    median_tok_per_sec: Some(64.0),
                    median_ttft_secs: Some(0.5),
                    ..Default::default()
                },
                ModelStats {
                    model: "模型-α-wide".to_string(),
                    requests: 1,
                    total_tokens: 500,
                    output_tokens: 100,
                    thinking_tokens: 0,
                    median_tok_per_sec: Some(32.0),
                    median_ttft_secs: Some(0.8),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let text = render_stats(&report, true, false);
        let lines: Vec<&str> = text.lines().collect();
        let hdr_idx = lines
            .iter()
            .position(|l| l.contains("Model") && l.contains("Turns"))
            .unwrap();
        let hdr_col = lines[hdr_idx].find(" Turns").unwrap();
        let row1_col = lines[hdr_idx + 1].find("     3").unwrap();
        let row2_col = lines[hdr_idx + 2].find("     1").unwrap();
        assert!(lines[hdr_idx].contains("Cache Hit"), "{}", lines[hdr_idx]);
        assert!(
            lines[hdr_idx + 1].contains("76.9%"),
            "{}",
            lines[hdr_idx + 1]
        );
        assert_eq!(
            lines[hdr_idx][..hdr_col].width(),
            lines[hdr_idx + 1][..row1_col].width()
        );
        assert_eq!(
            lines[hdr_idx][..hdr_col].width(),
            lines[hdr_idx + 2][..row2_col].width()
        );
    }

    #[test]
    fn conversation_report_hides_redundant_single_model_and_formats_anomalies() {
        let mut turns: Vec<ConversationTurnStats> = (1..=20)
            .map(|idx| conv_turn(idx, 5_000, 100_000, 95.2, 0.08, 5.2))
            .collect();
        turns.push(conv_turn(21, 300_000, 0, 0.0, 1.02, 5.2));
        turns.push(conv_turn(22, 5_000, 100_000, 95.2, 0.08, 121.7));

        let report = ConversationStatsReport {
            conversation_id: "a724a956-091b-4bc9-a168-c301b572b1ed".to_string(),
            title: Some("Cache Audit".to_string()),
            source: "cli".to_string(),
            timezone: "UTC+08:00".to_string(),
            first_turn_local: Some("2026-11-24 17:01:00".to_string()),
            last_turn_local: Some("2026-11-24 17:22:00".to_string()),
            duration_secs: Some(1_260),
            peak_context_tokens: Some(300_000),
            mid_session_misses: 1,
            mid_session_miss_usd: 1.02,
            totals: PeriodSummary {
                requests: 22,
                input_tokens: 405_000,
                cache_read_tokens: 2_100_000,
                output_tokens: 11_000,
                thinking_tokens: 2_200,
                total_tokens: 2_516_000,
                priced_usd: 2.70,
                priced_requests: 22,
                ..Default::default()
            },
            models: vec![ModelStats {
                model: "Gemini 4 Neon".to_string(),
                requests: 22,
                ..Default::default()
            }],
            turns,
            sqlite: SqliteStats {
                db_files: 1,
                completed_turns: 22,
                median_tok_per_sec: Some(135.0),
                median_ttft_secs: Some(5.2),
                ..Default::default()
            },
            ..Default::default()
        };

        let text = render_conv(&report, false);
        assert!(text.contains("Gemini 4 Neon · 2026-11-24 17:01:00 → 17:22:00 (21m) · peak ctx 300K · 1 cache miss (~$1.02)"), "{text}");
        assert!(!text.contains("Scope"));
        assert!(!text.contains("Models ("));
        assert!(!text.contains("SQLite:"));
        assert!(text.contains("2m02s"), "{text}");

        // Omitted indicator sits ABOVE turn #3, not after turn #22.
        let omitted_pos = text
            .find("... turns #1–#2 omitted (use --all or --json)")
            .unwrap();
        let turn3_pos = text.find("  3  17:03:00").unwrap();
        assert!(omitted_pos < turn3_pos, "{text}");

        let full_text = render_conv(&report, true);
        assert!(!full_text.contains("omitted"), "{full_text}");
        assert!(full_text.contains("Turns (22):"), "{full_text}");
        assert!(full_text.contains("  1  17:01:00"), "{full_text}");

        let waiting = ConversationListItem {
            title: Some("Approve Plan".into()),
            status: Some(ConversationStatus::Waiting),
            ..Default::default()
        };
        assert_eq!(
            format_conversation_display_title(&waiting),
            "[wait] Approve Plan"
        );
    }
}
