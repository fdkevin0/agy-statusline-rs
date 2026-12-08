//! Widget renderers and inline text sanitization.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;

use crate::agy::db::{OrchestratorPhase, RetryAnomalySummary};
use crate::agy::protobuf::RetryStatusClass;
use crate::config::layout::{GlyphMode, WidgetId};
use crate::statusline::metrics::{
    format_quota_pct, CreditSeverity, QuotaCapacity, QuotaSeverity, QuotaWindowView,
};
use crate::statusline::theme::Palette;
use crate::statusline::{
    project_display_name, single_active_subagent_label, subagent_count, ModelEffort, ResolvedModel,
    StatuslinePayload,
};
use crate::sys::fmt::{
    format_duration_compact, format_tokens, format_tokens_string as format_tok_str,
    sanitize_inline_text, truncate_to_width,
};

use super::{
    build_progress_bar_with_chars, CompactStage, CreditPlacement, RenderContext, Renderer, Segment,
};

const CACHE_HIT_MIN_CONTEXT_TOKENS: u64 = 10_000;

fn clean_str(s: Option<&str>) -> Option<String> {
    s.map(sanitize_inline_text).filter(|s| !s.is_empty())
}

impl Renderer<'_> {
    fn smart_muted(&self, widget: WidgetId, fallback: impl Into<String>) -> Option<Segment> {
        (!self.cfg.smart_hide)
            .then(|| Segment::plain(widget, fallback.into(), self.pal.muted, false))
    }

    fn count_seg(
        &self,
        widget: WidgetId,
        n: u64,
        label: &str,
        fg: u8,
        bold: bool,
    ) -> Option<Segment> {
        if n > 0 {
            Some(Segment::plain(widget, format!("{label} {n}"), fg, bold))
        } else {
            self.smart_muted(widget, format!("{label} 0"))
        }
    }

    pub(super) fn render_widget(
        &self,
        widget: WidgetId,
        payload: &StatuslinePayload,
        ctx: &RenderContext<'_>,
    ) -> Option<Segment> {
        let pal = self.pal;
        let glyphs = self.glyphs;

        match widget {
            WidgetId::Spacer => Some(Segment::spacer()),
            WidgetId::State => {
                let (glyph, label, fg) = if payload.tool_confirmation_pending == Some(true) {
                    (glyphs.review, Cow::Borrowed("CONFIRM"), pal.thinking)
                } else {
                    let owned = clean_str(payload.agent_state.as_deref());
                    match owned.as_deref().unwrap_or("idle") {
                        "idle" => (glyphs.ready, Cow::Borrowed("READY"), pal.ready),
                        "thinking" => (glyphs.thinking, Cow::Borrowed("THINKING"), pal.thinking),
                        "working" => (glyphs.working, Cow::Borrowed("WORKING"), pal.working),
                        "tool_use" => (glyphs.tool, Cow::Borrowed("TOOL"), pal.tool),
                        "reviewing" => (glyphs.review, Cow::Borrowed("REVIEW"), pal.review),
                        "authenticating" => (glyphs.thinking, Cow::Borrowed("AUTH"), pal.thinking),
                        "initializing" => (glyphs.thinking, Cow::Borrowed("INIT"), pal.thinking),
                        "completed" => (glyphs.ready, Cow::Borrowed("DONE"), pal.ready),
                        "error" => (glyphs.error, Cow::Borrowed("ERROR"), pal.error),
                        other => (
                            glyphs.other,
                            Cow::Owned(other.to_ascii_uppercase()),
                            pal.muted,
                        ),
                    }
                };
                Some(Segment::accent(widget, format!("{glyph} {label}"), fg))
            }
            WidgetId::Model => self.render_model(ctx),
            WidgetId::Mode => {
                let mode = clean_str(payload.cycle_mode.as_deref())?;
                let mut text = format!("{} {}", glyphs.mode, mode.to_ascii_uppercase());
                if payload.exceeds_200k_tokens == Some(true) {
                    text.push_str(" >200K");
                }
                let fg = match mode.to_ascii_lowercase().as_str() {
                    "plan" => pal.thinking,
                    "auto" => pal.ready,
                    _ => pal.model,
                };
                Some(Segment::plain(widget, text, fg, true))
            }
            WidgetId::Version => {
                let ver = clean_str(payload.version.as_deref())?;
                let text = if ver.starts_with(['v', 'V']) {
                    ver
                } else {
                    format!("v{ver}")
                };
                Some(Segment::plain(widget, text, pal.muted, false))
            }
            WidgetId::Plan => {
                let tier = clean_str(ctx.plan_tier_override.or(payload.plan_tier.as_deref()))?;
                Some(Segment::plain(widget, tier, pal.model, true))
            }
            WidgetId::Account => {
                let email = clean_str(payload.email.as_deref())?;
                let local = email
                    .split_once('@')
                    .map(|(l, _)| l)
                    .filter(|l| !l.is_empty())
                    .map(str::to_string);
                Some(
                    Segment::plain(widget, email, pal.muted, false)
                        .with_fallback_opt(CompactStage::AccountDropDomain, local),
                )
            }
            WidgetId::Title => {
                let raw = clean_str(payload.conversation_title.as_deref())?;
                let text = truncate_to_width(&raw, 32, glyphs.ellipsis);
                Some(
                    Segment::plain(widget, text, pal.dir, false).with_truncate_fallback(
                        CompactStage::TitleTruncate,
                        &raw,
                        16,
                        glyphs.ellipsis,
                    ),
                )
            }
            WidgetId::Agent => {
                let name = clean_str(payload.agent.as_ref().and_then(|a| a.name.as_deref()))?;
                Some(Segment::plain(
                    widget,
                    format!("agent {name}"),
                    pal.tool,
                    true,
                ))
            }
            WidgetId::Product => {
                let prod = clean_str(payload.product.as_deref())?;
                Some(Segment::plain(widget, prod, pal.muted, false))
            }
            WidgetId::Session => {
                let sid = clean_str(payload.session_id.as_deref())?;
                let short: String = sid.chars().take(8).collect();
                Some(Segment::plain(
                    widget,
                    format!("sid:{short}"),
                    pal.muted,
                    false,
                ))
            }
            WidgetId::Transcript => {
                let raw = payload
                    .transcript_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                let base = Path::new(raw)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(raw);
                let name = clean_str(Some(base))?;
                Some(Segment::plain(
                    widget,
                    format!("log:{name}"),
                    pal.muted,
                    false,
                ))
            }
            WidgetId::Directory => {
                let dir = clean_str(project_display_name(payload))?;
                Some(Segment::plain(
                    widget,
                    format!("{} {dir}", glyphs.dir),
                    pal.dir,
                    false,
                ))
            }
            WidgetId::Vcs => self.render_vcs(payload, ctx),
            WidgetId::Worktree => match clean_str(ctx.git.worktree.as_deref()) {
                Some(wt) => {
                    let text = if self.cfg.glyph_mode == GlyphMode::Ascii {
                        format!("wt:{wt}")
                    } else {
                        format!("{} wt:{wt}", glyphs.branch)
                    };
                    Some(Segment::plain(widget, text, pal.dir, true))
                }
                None => self.smart_muted(widget, "wt:main"),
            },
            WidgetId::CtxBar => Some(self.render_ctx_bar(ctx)),
            WidgetId::CtxPct => {
                let (tag, disp_pct) = ctx_display_metrics(ctx.used_pct, self.cfg.ctx_remaining);
                let base = format!("{tag} {disp_pct:.1}%");
                let full = ctx.eff_limit.map_or_else(
                    || base.clone(),
                    |lim| format!("{base} ({})", format_tok_str(lim)),
                );
                Some(
                    Segment::plain(widget, full, ctx_color(ctx.used_pct, pal), false)
                        .with_fallback_opt(CompactStage::CtxDropLimit, ctx.eff_limit.map(|_| base)),
                )
            }
            WidgetId::CtxTokens => {
                if let (Some(cur), Some(lim)) = (ctx.cur_ctx, ctx.eff_limit) {
                    return Some(Segment::plain(
                        widget,
                        format!("{}/{}", format_tok_str(cur), format_tok_str(lim)),
                        pal.muted,
                        false,
                    ));
                }
                let cw = payload.context_window.as_ref()?;
                let total = cw
                    .total_input_tokens
                    .unwrap_or(0)
                    .saturating_add(cw.total_output_tokens.unwrap_or(0));
                (total > 0).then(|| {
                    Segment::plain(
                        widget,
                        format!("{} tok", format_tok_str(total)),
                        pal.muted,
                        false,
                    )
                })
            }
            WidgetId::CacheHit => {
                let text = ctx.cache.map_or_else(
                    || format!("{} --", glyphs.cache_label),
                    |(pct, _)| format!("{} {pct:.1}%", glyphs.cache_label),
                );
                let non_trivial = ctx
                    .cur_ctx
                    .is_some_and(|tok| tok >= CACHE_HIT_MIN_CONTEXT_TOKENS);
                let (fg, bold) = match ctx.cache {
                    Some((pct, _)) if non_trivial && pct < 20.0 => (pal.error, true),
                    Some((pct, _)) if non_trivial && pct < 50.0 => (pal.thinking, false),
                    Some(_) => (pal.cache, false),
                    None => (pal.muted, false),
                };
                Some(Segment::plain(widget, text, fg, bold))
            }
            WidgetId::CacheRead => ctx.cache.map(|(_, read)| {
                let mut buf = format!("{} ", glyphs.cache_read);
                format_tokens(read, &mut buf);
                Segment::plain(widget, buf, pal.cache, false)
            }),
            WidgetId::Speed => Some(self.render_speed(ctx)),
            WidgetId::Ttft => match ctx.ttft_secs {
                Some(t) if t < 1.0 => Some(Segment::plain(
                    widget,
                    format!("{} {:.0}ms", glyphs.ttft, t * 1000.0),
                    pal.muted,
                    false,
                )),
                Some(t) => Some(Segment::plain(
                    widget,
                    format!("{} {t:.1}s", glyphs.ttft),
                    if t >= 5.0 { pal.speed_slow } else { pal.muted },
                    false,
                )),
                None => self.smart_muted(widget, format!("{} --", glyphs.ttft)),
            },
            WidgetId::Thinking => match ctx.thinking_tokens {
                Some(tok) => Some(Segment::plain(
                    widget,
                    format!("{} think {}", glyphs.thinking, format_tok_str(tok)),
                    pal.thinking,
                    false,
                )),
                None => self.smart_muted(widget, format!("{} think --", glyphs.thinking)),
            },
            WidgetId::Cost => {
                let c = ctx.cost?;
                let base = format!("{}{:.2}", if c.estimated { "~$" } else { "$" }, c.total_usd);
                let full = match (c.subagent_usd, c.unpriced_turns) {
                    (None, 0) => base.clone(),
                    (Some(sub), 0) => format!("{base} (sub ${sub:.2})"),
                    (None, n) => format!("{base} ({n} unpriced)"),
                    (Some(sub), n) => format!("{base} (sub ${sub:.2}, {n} unpriced)"),
                };
                let has_suffix = full != base;
                Some(
                    Segment::plain(widget, full, pal.cost, false).with_fallback_opt(
                        CompactStage::CostStripSuffix,
                        has_suffix.then_some(base),
                    ),
                )
            }
            WidgetId::Quota5h => self.render_quota_widget(widget, ctx.quota_5h.as_ref(), "5h", ctx),
            WidgetId::QuotaWeekly => {
                self.render_quota_widget(widget, ctx.quota_weekly.as_ref(), "7d", ctx)
            }
            WidgetId::Artifacts => self.count_seg(
                widget,
                payload.artifact_count.unwrap_or(0),
                "art",
                pal.muted,
                false,
            ),
            WidgetId::Subagents => {
                let n = subagent_count(payload);
                if self.cfg.smart_hide && n == 0 {
                    return None;
                }
                let base = format!("sub {n}");
                Some(match clean_str(single_active_subagent_label(payload)) {
                    Some(clean) => {
                        let short = truncate_to_width(&clean, 20, glyphs.ellipsis);
                        Segment::plain(widget, format!("{base} ({short})"), pal.muted, false)
                            .with_fallback(CompactStage::SubagentsDropLabel, base)
                    }
                    None => Segment::plain(widget, base, pal.muted, false),
                })
            }
            WidgetId::Tasks => self.count_seg(
                widget,
                payload.task_count.unwrap_or(0),
                "tasks",
                pal.muted,
                false,
            ),
            WidgetId::Queue => self.count_seg(
                widget,
                payload.pending_input_count.unwrap_or(0),
                "queue",
                pal.thinking,
                true,
            ),
            WidgetId::Vim => {
                match clean_str(payload.vim.as_ref().and_then(|v| v.mode.as_deref())) {
                    Some(m) => {
                        let upper = m.to_ascii_uppercase();
                        let fg = match upper.as_str() {
                            "INSERT" => pal.ready,
                            "VISUAL" | "V-LINE" | "V-BLOCK" => pal.model,
                            "COMMAND" | "REPLACE" => pal.thinking,
                            _ => pal.dir,
                        };
                        Some(Segment::plain(widget, format!("vim {upper}"), fg, true))
                    }
                    None => self.smart_muted(widget, "vim off"),
                }
            }
            WidgetId::Battle => {
                let battle = payload.battle.as_ref();
                match clean_str(battle.and_then(|b| b.status.as_deref())) {
                    Some(st) => {
                        let upper = st.to_ascii_uppercase();
                        let text = match battle.and_then(|b| b.focused_arm) {
                            Some(arm) => format!("battle {upper} #{arm}"),
                            None => format!("battle {upper}"),
                        };
                        Some(Segment::plain(widget, text, pal.review, true))
                    }
                    None => self.smart_muted(widget, "battle off"),
                }
            }
            WidgetId::Sandbox => {
                let sb = payload.sandbox.as_ref();
                if !sb.and_then(|s| s.enabled).unwrap_or(false) {
                    return self.smart_muted(widget, "sandbox off");
                }
                let text = if sb.and_then(|s| s.allow_network).unwrap_or(false) {
                    "sandbox ON+net"
                } else {
                    "sandbox ON"
                };
                Some(Segment::plain(widget, text.to_string(), pal.ready, true))
            }
        }
    }

    fn render_model(&self, ctx: &RenderContext<'_>) -> Option<Segment> {
        let texts = format_model_segment_texts(
            ctx.resolved_model?,
            self.cfg.glyph_mode == GlyphMode::Ascii,
        )?;
        let shortest = texts.no_effort.as_deref().unwrap_or(&texts.abbrev);
        Some(
            Segment::plain(WidgetId::Model, texts.full.clone(), self.pal.model, true)
                .with_fallback_opt(
                    CompactStage::ModelAbbreviate,
                    (texts.abbrev != texts.full).then(|| texts.abbrev.clone()),
                )
                .with_fallback_opt(
                    CompactStage::ModelDropEffort,
                    texts
                        .no_effort
                        .as_ref()
                        .filter(|n| *n != &texts.abbrev)
                        .cloned(),
                )
                .with_truncate_fallback(
                    CompactStage::ModelTruncate,
                    shortest,
                    20,
                    self.glyphs.ellipsis,
                ),
        )
    }

    fn render_vcs(&self, payload: &StatuslinePayload, ctx: &RenderContext<'_>) -> Option<Segment> {
        let vcs = payload.vcs.as_ref();
        let branch = vcs
            .and_then(|v| clean_str(v.branch.as_deref()).or_else(|| clean_str(v.client.as_deref())))
            .or_else(|| clean_str(ctx.git.branch.as_deref()))?;
        let dirty =
            vcs.and_then(|v| v.dirty).unwrap_or(false) || ctx.git.added > 0 || ctx.git.deleted > 0;
        let prefix = if self.cfg.glyph_mode == GlyphMode::Ascii {
            clean_str(vcs.and_then(|v| v.vcs_type.as_deref()))
                .map_or_else(|| self.glyphs.branch.to_string(), |t| format!("{t}:"))
        } else {
            self.glyphs.branch.to_string()
        };
        let base = if dirty {
            format!("{prefix} {branch}*")
        } else {
            format!("{prefix} {branch}")
        };
        let has_diff = self.cfg.show_git_diff && (ctx.git.added > 0 || ctx.git.deleted > 0);
        let full = if has_diff {
            format!("{base} +{} -{}", ctx.git.added, ctx.git.deleted)
        } else {
            base.clone()
        };
        let fg = if dirty {
            self.pal.error
        } else {
            self.pal.vcs_clean
        };
        Some(
            Segment::plain(WidgetId::Vcs, full, fg, dirty)
                .with_fallback_opt(CompactStage::VcsDropDiff, has_diff.then(|| base.clone()))
                .with_truncate_fallback(CompactStage::VcsTruncate, &base, 20, self.glyphs.ellipsis),
        )
    }

    fn render_ctx_bar(&self, ctx: &RenderContext<'_>) -> Segment {
        let bar =
            build_progress_bar_with_chars(ctx.used_pct, self.cfg.bar_length, self.glyphs.bar_chars);
        let (tag, disp_pct) = ctx_display_metrics(ctx.used_pct, self.cfg.ctx_remaining);
        let compact_pct = format!("{tag} {disp_pct:.1}%");
        let without_limit = format!("{tag} {bar} {disp_pct:.1}%");
        let full = match (ctx.cur_ctx, ctx.eff_limit) {
            (Some(cur), Some(lim)) => {
                let shown = if self.cfg.ctx_remaining {
                    lim.saturating_sub(cur)
                } else {
                    cur
                };
                format!(
                    "{without_limit} ({}/{})",
                    format_tok_str(shown),
                    format_tok_str(lim)
                )
            }
            (None, Some(lim)) => format!("{without_limit} ({})", format_tok_str(lim)),
            (_, None) => without_limit.clone(),
        };
        Segment::plain(
            WidgetId::CtxBar,
            full,
            ctx_color(ctx.used_pct, self.pal),
            ctx.used_pct >= 85.0,
        )
        .with_fallback_opt(
            CompactStage::CtxDropLimit,
            ctx.eff_limit.map(|_| without_limit),
        )
        .with_fallback(CompactStage::CtxCollapseBar, compact_pct)
    }

    fn render_speed(&self, ctx: &RenderContext<'_>) -> Segment {
        let base = ctx.speed.map_or_else(
            || format!("{} --", self.glyphs.speed),
            |s| format!("{} {s:.0} tok/s", self.glyphs.speed),
        );
        if let Some(anom) = ctx.retry_anomaly.as_ref() {
            let tag = format_retry_anomaly_tag(anom, self.cfg.glyph_mode == GlyphMode::Ascii);
            let full = if ctx.speed.is_some() {
                format!("{base} {tag}")
            } else {
                format!("{} {tag}", self.glyphs.speed)
            };
            let retry_fg = if anom.retries_429 > 0 {
                self.pal.error
            } else {
                self.pal.thinking
            };
            return Segment::accent(WidgetId::Speed, full, retry_fg)
                .with_fallback(CompactStage::SpeedStripRetry, base);
        }
        match ctx.speed {
            Some(s) if s < self.cfg.speed_warn_threshold => {
                Segment::accent(WidgetId::Speed, base, self.pal.speed_slow)
            }
            Some(_) => Segment::plain(WidgetId::Speed, base, self.pal.speed_ok, false),
            None => Segment::plain(WidgetId::Speed, base, self.pal.muted, false),
        }
    }

    fn render_quota_widget(
        &self,
        widget: WidgetId,
        view: Option<&QuotaWindowView>,
        fallback_label: &str,
        ctx: &RenderContext<'_>,
    ) -> Option<Segment> {
        let pal = self.pal;
        let Some(q) = view else {
            let show_credit_fallback = matches!(
                (widget, ctx.credit_placement),
                (WidgetId::Quota5h, CreditPlacement::FallbackIn5h)
                    | (WidgetId::QuotaWeekly, CreditPlacement::FallbackInWeekly)
            );
            if show_credit_fallback {
                if let Some(credit) = ctx.primary_credit.as_ref() {
                    let core = format!(
                        "{} {}",
                        compact_credit_label(&credit.label),
                        credit.remaining_amount
                    );
                    let (fg, bold) = credit_severity_style(credit.severity, pal);
                    let mut full = core.clone();
                    if let Some(reset) = &credit.reset_compact {
                        let _ = write!(full, " {}{reset}", self.glyphs.reset);
                    }
                    return Some(finish_quota_seg(widget, core, full, fg, bold));
                }
            }
            return self.smart_muted(widget, format!("{fallback_label} --"));
        };
        let core = match q.capacity {
            QuotaCapacity::Credits(amt) => format!("{} {amt}", q.label),
            QuotaCapacity::Percent { remaining_pct, .. } => {
                format!("{} {}", q.label, format_quota_pct(remaining_pct))
            }
        };
        let (mut fg, mut bold) = quota_severity_style(q.severity(), pal);
        let mut full = core.clone();
        if let Some(reset) = &q.reset_compact {
            let _ = write!(full, " {}{reset}", self.glyphs.reset);
        }
        if let QuotaCapacity::Percent {
            remaining_pct,
            burn,
            will_exhaust_before_reset: true,
            ..
        } = q.capacity
        {
            if remaining_pct > 0.0 {
                full.push_str(" !");
                if let Some(eta) = burn
                    .eta_secs
                    .filter(|&e| e > 0 && burn.burn_rate_pct_per_hr.is_some())
                {
                    full.push_str(&format_duration_compact(eta as u64));
                }
            }
        }
        // Surface low/critical AI credits alongside Quota5h when QuotaWeekly will not display them.
        if widget == WidgetId::Quota5h && ctx.credit_placement == CreditPlacement::InlineOn5h {
            if let Some(credit) = ctx.primary_credit.as_ref() {
                let _ = write!(full, " cr:{}", credit.remaining_amount);
                if credit.severity == CreditSeverity::Critical {
                    fg = pal.error;
                    bold = true;
                } else if fg == pal.ready {
                    fg = pal.thinking;
                }
            }
        }
        Some(finish_quota_seg(widget, core, full, fg, bold))
    }
}

fn finish_quota_seg(widget: WidgetId, core: String, full: String, fg: u8, bold: bool) -> Segment {
    let has_suffix = full != core;
    Segment::plain(widget, full, fg, bold)
        .with_fallback_opt(CompactStage::QuotaStripReset, has_suffix.then_some(core))
}

fn quota_severity_style(severity: QuotaSeverity, pal: &Palette) -> (u8, bool) {
    match severity {
        QuotaSeverity::Critical => (pal.error, true),
        QuotaSeverity::Exhausting => (pal.thinking, true),
        QuotaSeverity::Warn => (pal.thinking, false),
        QuotaSeverity::Ok => (pal.ready, false),
    }
}

fn credit_severity_style(severity: CreditSeverity, pal: &Palette) -> (u8, bool) {
    match severity {
        CreditSeverity::Critical => (pal.error, true),
        CreditSeverity::Low => (pal.thinking, false),
        CreditSeverity::Ok => (pal.ready, false),
    }
}

fn compact_credit_label(label: &str) -> &str {
    if label.eq_ignore_ascii_case("AI credits") {
        "credits"
    } else if label.eq_ignore_ascii_case("Prompt credits") {
        "prompt"
    } else if label.eq_ignore_ascii_case("Flow credits") {
        "flow"
    } else {
        label
    }
}

fn format_retry_anomaly_tag(anom: &RetryAnomalySummary, ascii: bool) -> String {
    let code = match anom.latest_class {
        RetryStatusClass::RateLimit429 => Cow::Borrowed("429"),
        RetryStatusClass::Capacity503 => Cow::Borrowed("503"),
        RetryStatusClass::Upstream5xx => anom
            .latest_status_code
            .map_or(Cow::Borrowed("5xx"), |c| Cow::Owned(c.to_string())),
        RetryStatusClass::Timeout => Cow::Borrowed("timeout"),
        RetryStatusClass::Disconnect => Cow::Borrowed("disc"),
        RetryStatusClass::ModelOutput => Cow::Borrowed("output"),
        RetryStatusClass::Canceled | RetryStatusClass::Other => anom
            .latest_status_code
            .map_or(Cow::Borrowed("retry"), |c| Cow::Owned(c.to_string())),
    };
    let times = if ascii { "x" } else { "×" };
    if anom.retry_count > 1 {
        format!("! {code}{times}{}", anom.retry_count)
    } else {
        format!("! {code}")
    }
}

fn ctx_color(pct: f64, pal: &Palette) -> u8 {
    if pct >= 85.0 {
        pal.error
    } else if pct >= 60.0 {
        pal.thinking
    } else {
        pal.ready
    }
}

fn ctx_display_metrics(used_pct: f64, ctx_remaining: bool) -> (&'static str, f64) {
    if ctx_remaining {
        ("rem", (100.0 - used_pct).max(0.0))
    } else {
        ("ctx", used_pct)
    }
}

struct ModelDisplayTexts {
    full: String,
    abbrev: String,
    no_effort: Option<String>,
}

fn abbreviate_effort_compact(effort: &str) -> &str {
    match effort {
        "medium" => "med",
        "extra high" => "xhigh",
        "extra low" => "xlow",
        other => other,
    }
}

fn format_model_segment_texts(model: &ResolvedModel, ascii: bool) -> Option<ModelDisplayTexts> {
    let name = model.display_name.as_deref().filter(|s| !s.is_empty())?;
    let joiner = if ascii { " / " } else { " · " };
    let prefix = match (model.phase, ascii) {
        (Some(OrchestratorPhase::Planner), false) => Some("Orch·P"),
        (Some(OrchestratorPhase::Planner), true) => Some("Orch-P"),
        (Some(OrchestratorPhase::Executor), false) => Some("Orch·E"),
        (Some(OrchestratorPhase::Executor), true) => Some("Orch-E"),
        (None, _) => None,
    };
    let with_prefix = |body: &str| match prefix {
        Some(p) => format!("{p}{joiner}{body}"),
        None => body.to_string(),
    };
    let full_base = with_prefix(name);
    let abbrev_base = with_prefix(&abbreviate_leading_word(name));

    let (suffix, extra) = match model.effort.as_ref() {
        None => {
            return Some(ModelDisplayTexts {
                full: full_base,
                abbrev: abbrev_base,
                no_effort: None,
            });
        }
        Some(ModelEffort::Separate(effort)) => ("", Some(effort.as_str())),
        Some(ModelEffort::Parenthetical {
            raw_suffix,
            extra_effort,
        }) => (raw_suffix.as_str(), extra_effort.as_deref()),
    };
    let (full, abbrev) = match extra {
        Some(effort) => (
            format!("{full_base}{suffix}{joiner}{effort}"),
            format!(
                "{abbrev_base}{suffix}{joiner}{}",
                abbreviate_effort_compact(effort)
            ),
        ),
        None => (
            format!("{full_base}{suffix}"),
            format!("{abbrev_base}{suffix}"),
        ),
    };
    Some(ModelDisplayTexts {
        full,
        abbrev,
        no_effort: Some(abbrev_base),
    })
}

fn abbreviate_leading_word(text: &str) -> String {
    if let Some((first, rest)) = text.split_once(' ') {
        if first.len() >= 4 && first.bytes().all(|b| b.is_ascii_alphabetic()) {
            if let Some(ch) = first.chars().next() {
                if rest
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                {
                    return format!("{}{rest}", ch.to_ascii_uppercase());
                }
                if rest.starts_with('(') {
                    return format!("{} {rest}", ch.to_ascii_uppercase());
                }
            }
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abbreviate_leading_word_is_vendor_agnostic() {
        assert_eq!(abbreviate_leading_word("AlphaModel M2 · max"), "AM2 · max");
        assert_eq!(abbreviate_leading_word("VendorName 3.1 Pro"), "V3.1 Pro");
        assert_eq!(
            abbreviate_leading_word("Orchestrator (Carbon) · high"),
            "O (Carbon) · high"
        );
        assert_eq!(abbreviate_leading_word("M2 · max"), "M2 · max");
        assert_eq!(abbreviate_leading_word("Model-X 120B"), "Model-X 120B");
    }

    #[test]
    fn sanitize_inline_text_strips_ansi_and_controls_and_collapses_whitespace() {
        assert_eq!(sanitize_inline_text("\x1b[31mhello\x1b[0m"), "hello");
        assert_eq!(
            sanitize_inline_text("  \x1b]0;title\x07foo\n\tbar\r\nbaz \x07 "),
            "foo bar baz"
        );
        assert_eq!(
            sanitize_inline_text("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
            "link"
        );
        assert_eq!(sanitize_inline_text("a\x00\u{0085}b\x7fc"), "a bc");
        assert_eq!(sanitize_inline_text("   \x1b[0m\n\t  "), "");
    }
}
