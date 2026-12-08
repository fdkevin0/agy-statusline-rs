//! Multi-style, theme-aware statusline renderer (`Plain`, `Pill`, `Powerline`).

mod emit;
mod fit;
mod widgets;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{self, Write as IoWrite};

use unicode_width::UnicodeWidthStr;

use crate::agy::db::{ConversationMetrics, RetryAnomalySummary};
use crate::agy::quota::BucketHistory;
use crate::config::layout::{LayoutConfig, SpeedMode, WidgetId, MAX_BAR_LENGTH, MIN_BAR_LENGTH};
use crate::stats::ConversationCost;
use crate::statusline::metrics::{
    classify_credit_severity, current_context_tokens, resolve_effective_context_limit,
    resolve_primary_credit_from_map, resolve_quota_views_for_map, valid_cache_usage,
    CreditSeverity, CreditView, QuotaWindowView,
};
use crate::statusline::theme::{glyphs_for, palette_for, GlyphSet, Palette};
use crate::statusline::{valid_cost_usd, QuotaBucket, ResolvedModel, StatuslinePayload};
use crate::sys::fmt::truncate_to_width;
use crate::sys::git::GitInfo;
use crate::sys::time::unix_now_secs;

use emit::{compute_geometry, StyleGeometry};

const MAX_TERMINAL_WIDTH: usize = 4096;

macro_rules! define_compact_stages {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum CompactStage {
            $($variant,)+
        }

        impl CompactStage {
            const ALL: &'static [Self] = &[$(Self::$variant),+];
        }
    };
}

define_compact_stages!(
    VcsDropDiff,
    VcsTruncate,
    SubagentsDropLabel,
    CostStripSuffix,
    SpeedStripRetry,
    QuotaStripReset,
    CtxDropLimit,
    CtxCollapseBar,
    ModelAbbreviate,
    ModelDropEffort,
    ModelTruncate,
    AccountDropDomain,
    TitleTruncate,
);

#[derive(Debug, Clone)]
struct Segment {
    widget: WidgetId,
    text: String,
    fg: u8,
    accent_bg: Option<u8>,
    bold: bool,
    is_spacer: bool,
    fallbacks: Vec<(CompactStage, String)>,
}

impl Segment {
    fn plain(widget: WidgetId, text: String, fg: u8, bold: bool) -> Self {
        Self {
            widget,
            text,
            fg,
            accent_bg: None,
            bold,
            is_spacer: false,
            fallbacks: Vec::new(),
        }
    }

    fn accent(widget: WidgetId, text: String, fg: u8) -> Self {
        Self {
            accent_bg: Some(fg),
            ..Self::plain(widget, text, fg, true)
        }
    }

    fn spacer() -> Self {
        Self {
            is_spacer: true,
            ..Self::plain(WidgetId::Spacer, String::new(), 0, false)
        }
    }

    fn with_fallback(mut self, stage: CompactStage, text: String) -> Self {
        self.fallbacks.push((stage, text));
        self
    }

    fn with_fallback_opt(self, stage: CompactStage, text: Option<String>) -> Self {
        match text {
            Some(t) => self.with_fallback(stage, t),
            None => self,
        }
    }

    fn with_truncate_fallback(
        self,
        stage: CompactStage,
        src: &str,
        max_w: usize,
        ellipsis: &str,
    ) -> Self {
        self.with_fallback_opt(
            stage,
            (src.width() > max_w).then(|| truncate_to_width(src, max_w, ellipsis)),
        )
    }

    fn apply_compaction(&mut self, stage: CompactStage) {
        if let Some((_, replacement)) = self.fallbacks.iter().find(|(s, _)| *s == stage) {
            self.text.clone_from(replacement);
        }
    }
}

struct Renderer<'a> {
    cfg: &'a LayoutConfig,
    pal: &'a Palette,
    glyphs: &'a GlyphSet,
    geom: StyleGeometry,
}

impl<'a> Renderer<'a> {
    fn new(cfg: &'a LayoutConfig) -> Self {
        let glyphs = glyphs_for(cfg.glyph_mode);
        Self {
            cfg,
            pal: palette_for(cfg.theme),
            glyphs,
            geom: compute_geometry(cfg, glyphs),
        }
    }
}

#[derive(Clone, Copy)]
struct ResolvedCost {
    total_usd: f64,
    subagent_usd: Option<f64>,
    estimated: bool,
    unpriced_turns: u64,
}

/// Optional snapshot/cache enrichments passed from the statusline pipeline into the renderer.
#[derive(Default)]
pub(crate) struct RenderExtras<'a> {
    pub(crate) estimated_cost: Option<ConversationCost>,
    pub(crate) quota_override: Option<&'a BTreeMap<String, QuotaBucket>>,
    pub(crate) quota_snapshot_ts: Option<u64>,
    pub(crate) quota_history: Option<&'a BTreeMap<String, BucketHistory>>,
    pub(crate) plan_tier_override: Option<&'a str>,
    pub(crate) ai_credits_fallback: Option<i64>,
    pub(crate) resolved_model: Option<&'a ResolvedModel>,
    pub(crate) auto_compact_override: Option<&'a str>,
}

/// Resolved cross-widget placement for the primary AI credit reserve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CreditPlacement {
    Hidden,
    FallbackIn5h,
    FallbackInWeekly,
    InlineOn5h,
}

struct RenderContext<'a> {
    cache: Option<(f64, u64)>,
    used_pct: f64,
    cur_ctx: Option<u64>,
    eff_limit: Option<u64>,
    speed: Option<f64>,
    retry_anomaly: Option<RetryAnomalySummary>,
    ttft_secs: Option<f64>,
    thinking_tokens: Option<u64>,
    cost: Option<ResolvedCost>,
    quota_5h: Option<QuotaWindowView>,
    quota_weekly: Option<QuotaWindowView>,
    primary_credit: Option<CreditView>,
    credit_placement: CreditPlacement,
    plan_tier_override: Option<&'a str>,
    resolved_model: Option<&'a ResolvedModel>,
    git: &'a GitInfo,
}

/// Resolves whether the primary credit reserve should be surfaced (suppressing empty `<= 0`
/// credits while active windowed quota buckets still have remaining capacity, matching AGY `>= 1.5.14`)
/// and assigns it to at most one quota widget slot.
fn resolve_credit_placement(
    quota_5h: Option<&QuotaWindowView>,
    quota_weekly: Option<&QuotaWindowView>,
    primary_credit: Option<&CreditView>,
    cfg: &LayoutConfig,
) -> CreditPlacement {
    let Some(credit) = primary_credit else {
        return CreditPlacement::Hidden;
    };
    let has_available_window_quota = (quota_5h.is_some() || quota_weekly.is_some())
        && quota_5h.is_none_or(QuotaWindowView::has_remaining_capacity)
        && quota_weekly.is_none_or(QuotaWindowView::has_remaining_capacity);
    if credit.remaining_amount <= 0 && has_available_window_quota {
        return CreditPlacement::Hidden;
    }

    let has_5h = cfg.has(WidgetId::Quota5h);
    if has_5h && quota_5h.is_none() {
        CreditPlacement::FallbackIn5h
    } else if cfg.has(WidgetId::QuotaWeekly) && quota_weekly.is_none() {
        CreditPlacement::FallbackInWeekly
    } else if has_5h && quota_5h.is_some() && credit.severity != CreditSeverity::Ok {
        CreditPlacement::InlineOn5h
    } else {
        CreditPlacement::Hidden
    }
}

impl<'a> RenderContext<'a> {
    fn build(
        payload: &StatuslinePayload,
        meta: &ConversationMetrics,
        git: &'a GitInfo,
        resolved_model: Option<&'a ResolvedModel>,
        extras: &RenderExtras<'a>,
        now_unix_secs: u64,
        cfg: &LayoutConfig,
    ) -> Self {
        let effective_quota = extras
            .quota_override
            .or_else(|| payload.quota.as_ref().filter(|q| !q.is_empty()));
        let quota_ts = extras
            .quota_override
            .and(extras.quota_snapshot_ts)
            .unwrap_or(now_unix_secs);
        let (quota_5h, quota_weekly) = effective_quota.map_or((None, None), |q| {
            resolve_quota_views_for_map(
                resolved_model,
                q,
                extras.quota_history,
                quota_ts,
                now_unix_secs,
            )
        });
        let primary_credit = effective_quota
            .and_then(|q| resolve_primary_credit_from_map(q, quota_ts, now_unix_secs))
            .or_else(|| {
                extras.ai_credits_fallback.map(|amt| CreditView {
                    key: "google_one_ai".to_string(),
                    label: "AI credits".to_string(),
                    remaining_amount: amt,
                    reset_compact: None,
                    severity: classify_credit_severity(amt),
                })
            });
        let cur_ctx = current_context_tokens(payload)
            .or_else(|| meta.estimated_context_tokens.filter(|&v| v > 0));
        let window_size = payload
            .context_window
            .as_ref()
            .and_then(|c| c.context_window_size);
        let eff_limit = resolve_effective_context_limit(
            window_size,
            meta.max_context_tokens,
            extras.auto_compact_override,
        );
        let used_pct = match (cur_ctx, eff_limit) {
            (Some(cur), Some(lim)) => (cur as f64) * 100.0 / (lim as f64),
            _ => payload
                .context_window
                .as_ref()
                .and_then(|c| c.used_percentage)
                .filter(|v| v.is_finite())
                .map_or(0.0, |v| v.max(0.0)),
        };
        let speed = match cfg.speed_mode {
            SpeedMode::Weighted => meta.speed,
            SpeedMode::Median => meta.median_speed.or(meta.speed),
            SpeedMode::Instant => meta.last_turn_speed.or(meta.speed),
            SpeedMode::E2e => meta.e2e_speed.or(meta.speed),
        }
        .filter(|s| s.is_finite() && *s >= 0.0);
        let valid_sub = |v: Option<f64>| v.filter(|&s| s.is_finite() && s >= 0.01);
        let cost = if let Some(total_usd) = valid_cost_usd(payload) {
            let pc = payload.cost.as_ref();
            Some(ResolvedCost {
                total_usd,
                subagent_usd: valid_sub(pc.and_then(|c| c.subagent_usd)),
                estimated: pc.is_some_and(|c| c.estimated == Some(true)),
                unpriced_turns: 0,
            })
        } else {
            extras.estimated_cost.and_then(|est| {
                est.total_usd
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|total_usd| ResolvedCost {
                        total_usd,
                        subagent_usd: valid_sub(est.subagent_usd),
                        estimated: true,
                        unpriced_turns: est.unpriced_turns,
                    })
            })
        };
        let credit_placement = resolve_credit_placement(
            quota_5h.as_ref(),
            quota_weekly.as_ref(),
            primary_credit.as_ref(),
            cfg,
        );
        Self {
            cache: valid_cache_usage(payload),
            used_pct,
            cur_ctx,
            eff_limit,
            speed,
            retry_anomaly: meta.retry_anomaly.filter(|r| r.retry_count > 0),
            ttft_secs: meta.ttft_secs.filter(|t| t.is_finite() && *t >= 0.0),
            thinking_tokens: meta.thinking_tokens.filter(|&t| t > 0),
            cost,
            quota_5h,
            quota_weekly,
            primary_credit,
            credit_placement,
            plan_tier_override: extras.plan_tier_override,
            resolved_model,
            git,
        }
    }
}

/// Builds a `bar_len`-segment Unicode context progress bar (`█▓▒░·`).
pub fn build_progress_bar(used_percentage: f64, bar_len: usize) -> (String, f64) {
    let clamped = if used_percentage.is_finite() {
        used_percentage.clamp(0.0, 100.0)
    } else {
        0.0
    };
    (
        build_progress_bar_with_chars(clamped, bar_len, ['█', '▓', '▒', '░', '·']),
        clamped,
    )
}

fn build_progress_bar_with_chars(used_percentage: f64, bar_len: usize, chars: [char; 5]) -> String {
    let pct_int = used_percentage.clamp(0.0, 100.0).trunc() as usize;
    let len = bar_len.clamp(MIN_BAR_LENGTH, MAX_BAR_LENGTH);
    let (filled, rem) = ((pct_int * len) / 100, (pct_int * len) % 100);
    (0..len)
        .map(|i| match i.cmp(&filled) {
            Ordering::Less => chars[0],
            Ordering::Equal if rem >= 75 => chars[1],
            Ordering::Equal if rem >= 50 => chars[2],
            Ordering::Equal if rem >= 25 => chars[3],
            _ => chars[4],
        })
        .collect()
}

/// Renders all non-empty configured rows in `cfg` for `payload`, `meta`, and `git`.
pub fn write_statusline<W: IoWrite>(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    cfg: &LayoutConfig,
    out: &mut W,
) -> io::Result<()> {
    write_statusline_with(
        payload,
        meta,
        git,
        &RenderExtras::default(),
        unix_now_secs(),
        cfg,
        out,
    )
}

fn layout_statusline_rows<'a>(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &'a GitInfo,
    extras: &RenderExtras<'a>,
    now_unix_secs: u64,
    cfg: &'a LayoutConfig,
) -> (Renderer<'a>, Vec<Vec<Vec<Segment>>>, Option<usize>) {
    let fallback_model = extras
        .resolved_model
        .is_none()
        .then(|| payload.model.as_ref().and_then(ResolvedModel::from_payload))
        .flatten();
    let active_model = extras.resolved_model.or(fallback_model.as_ref());
    let renderer = Renderer::new(cfg);
    let ctx = RenderContext::build(payload, meta, git, active_model, extras, now_unix_secs, cfg);
    let term_width = payload.terminal_width.map(|w| w.min(MAX_TERMINAL_WIDTH));
    let max_width = cfg.responsive.then_some(term_width).flatten();

    let rows = cfg
        .rows
        .iter()
        .map(|row| {
            let segs: Vec<Segment> = row
                .iter()
                .filter_map(|&w| renderer.render_widget(w, payload, &ctx))
                .collect();
            let groups = fit::split_into_groups(segs);
            fit::fit_row_groups(groups, max_width, renderer.geom, renderer.glyphs.ellipsis)
        })
        .collect();
    (renderer, rows, term_width)
}

/// Renders all non-empty configured rows using explicit snapshot/cache enrichments and timestamp.
pub(crate) fn write_statusline_with<W: IoWrite>(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    extras: &RenderExtras<'_>,
    now_unix_secs: u64,
    cfg: &LayoutConfig,
    out: &mut W,
) -> io::Result<()> {
    let (renderer, rows, term_width) =
        layout_statusline_rows(payload, meta, git, extras, now_unix_secs, cfg);
    for fitted in &rows {
        renderer.write_row_groups(fitted, term_width, out)?;
    }
    Ok(())
}

/// Renders all non-empty configured rows directly into styled [`ratatui::text::Line`] values.
pub(crate) fn render_statusline_lines(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    cfg: &LayoutConfig,
) -> Vec<ratatui::text::Line<'static>> {
    let extras = RenderExtras::default();
    let (renderer, rows, term_width) =
        layout_statusline_rows(payload, meta, git, &extras, unix_now_secs(), cfg);
    rows.iter()
        .filter_map(|fitted| renderer.render_row_groups_line(fitted, term_width))
        .collect()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod clamp_tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    #[test]
    fn spacer_clamps_huge_terminal_width() {
        let payload = StatuslinePayload {
            agent_state: Some("idle".to_string()),
            terminal_width: Some(usize::MAX),
            ..Default::default()
        };
        let cfg = LayoutConfig {
            no_color: true,
            rows: vec![vec![WidgetId::State, WidgetId::Spacer, WidgetId::State]],
            ..LayoutConfig::default()
        };
        let (meta, git) = (ConversationMetrics::default(), GitInfo::default());

        let mut out = Vec::new();
        write_statusline(&payload, &meta, &git, &cfg, &mut out).unwrap();
        let line = String::from_utf8(out).unwrap();
        assert_eq!(line.trim_end_matches('\n').width(), MAX_TERMINAL_WIDTH);

        let lines = render_statusline_lines(&payload, &meta, &git, &cfg);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].width(), MAX_TERMINAL_WIDTH);
    }
}
