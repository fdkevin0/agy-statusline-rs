use std::collections::BTreeMap;

use unicode_width::UnicodeWidthStr;

use super::*;
use crate::agy::quota::view::{
    test_bucket_credits as bucket_credits, test_bucket_pct as bucket_pct,
    test_quota_map as quota_map,
};
use crate::config::layout::{GlyphMode, ThemeStyle, VisualStyle};
use crate::statusline::{
    sample_preview_payload, AgentInfo, BattleInfo, ContextWindow, CostInfo, CurrentUsage,
    ModelInfo, SandboxInfo, SubagentInfo, VcsInfo, VimInfo, WorkspaceInfo,
};

fn render(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    cfg: &LayoutConfig,
) -> String {
    let mut out = Vec::new();
    write_statusline(payload, meta, git, cfg, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn render_with(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    extras: &RenderExtras<'_>,
    now: u64,
    cfg: &LayoutConfig,
) -> String {
    let mut out = Vec::new();
    write_statusline_with(payload, meta, git, extras, now, cfg, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn render_default(payload: &StatuslinePayload, cfg: &LayoutConfig) -> String {
    render(
        payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        cfg,
    )
}

fn mono_cfg(widgets: &[WidgetId]) -> LayoutConfig {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![widgets.to_vec()];
    cfg
}

fn color_cfg(widgets: &[WidgetId]) -> LayoutConfig {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Default;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.no_color = false;
    cfg.rows = vec![widgets.to_vec()];
    cfg
}

fn render_single(
    widget: WidgetId,
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    glyph_mode: GlyphMode,
    smart_hide: bool,
) -> String {
    let mut cfg = mono_cfg(&[widget]);
    cfg.glyph_mode = glyph_mode;
    cfg.smart_hide = smart_hide;
    cfg.no_color = true;
    cfg.responsive = false;
    render(payload, meta, &GitInfo::default(), &cfg)
}

fn render_widget(widget: WidgetId, payload: &StatuslinePayload, smart_hide: bool) -> String {
    render_single(
        widget,
        payload,
        &ConversationMetrics::default(),
        GlyphMode::Unicode,
        smart_hide,
    )
}

fn model_info(id: Option<&str>, display: Option<&str>, effort: Option<&str>) -> ModelInfo {
    ModelInfo {
        id: id.map(str::to_string),
        display_name: display.map(str::to_string),
        effort: effort.map(str::to_string),
    }
}

fn ctx_usage(input: i64, cache_read: i64) -> ContextWindow {
    ContextWindow {
        current_usage: Some(CurrentUsage {
            input_tokens: Some(input),
            output_tokens: None,
            cache_read_input_tokens: Some(cache_read),
            cache_creation_input_tokens: Some(0),
        }),
        ..Default::default()
    }
}

fn visible_line_width(rendered: &str) -> usize {
    rendered
        .lines()
        .next()
        .map_or(0, |line| strip_ansi_escapes::strip_str(line).width())
}

fn base_compaction_payload(width: usize) -> StatuslinePayload {
    let preview = sample_preview_payload(width);
    StatuslinePayload {
        agent_state: preview.agent_state,
        cycle_mode: preview.cycle_mode,
        workspace: preview.workspace,
        quota: preview.quota,
        terminal_width: preview.terminal_width,
        model: Some(model_info(
            None,
            Some("Gemini 3.1 Pro Preview"),
            Some("high"),
        )),
        context_window: Some(ContextWindow {
            used_percentage: Some(50.0),
            ..ctx_usage(56_000, 200_000)
        }),
        cost: Some(CostInfo {
            total_usd: Some(0.42),
            subagent_usd: None,
            estimated: Some(true),
        }),
        ..Default::default()
    }
}

#[test]
fn renders_all_three_styles_and_drops_overflow_when_responsive() {
    let payload = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(model_info(None, Some("Gemini 4"), Some("high"))),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/tmp/agy-statusline".to_string()),
            project_dir: None,
        }),
        vcs: Some(VcsInfo {
            vcs_type: None,
            branch: Some("main".to_string()),
            client: None,
            dirty: Some(true),
        }),
        context_window: Some(ContextWindow {
            used_percentage: Some(0.2),
            current_usage: Some(CurrentUsage {
                input_tokens: Some(200),
                output_tokens: Some(50),
                cache_read_input_tokens: Some(800),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        cost: Some(CostInfo {
            total_usd: Some(0.14),
            subagent_usd: None,
            estimated: Some(true),
        }),
        terminal_width: Some(40),
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(64.0),
        last_turn_speed: Some(64.0),
        e2e_speed: Some(45.0),
        ttft_secs: Some(1.4),
        ..Default::default()
    };
    let git = GitInfo {
        branch: None,
        worktree: Some("feat-wt".to_string()),
        added: 12,
        deleted: 3,
    };

    let mut powerline_cfg = LayoutConfig::preset_powerline();
    powerline_cfg.responsive = false;
    let pl_text = render(&payload, &meta, &git, &powerline_cfg);
    assert!(pl_text.contains("\u{e0b0}"));
    assert!(pl_text.contains("Gemini 4 · high"));
    assert!(pl_text.contains("~$0.14"));
    assert!(pl_text.contains("0.2%"));

    let mut pill_cfg = LayoutConfig::preset_full();
    pill_cfg.style = VisualStyle::Pill;
    pill_cfg.glyph_mode = GlyphMode::Nerd;
    pill_cfg.responsive = false;
    let pill_text = render(&payload, &meta, &git, &pill_cfg);
    assert!(pill_text.contains("\u{e0b6}"));
    assert!(pill_text.contains("\u{e0b4}"));
    assert!(pill_text.contains("\x1b[48;5;236m"));
    assert!(pill_text.contains("THINKING"));
    assert!(pill_text.contains("~$0.14"));
    assert!(!pill_text.contains("\u{e0b0}"));

    let mut narrow_cfg = LayoutConfig::preset_full();
    narrow_cfg.theme = ThemeStyle::Mono;
    let narrow_text = render(&payload, &meta, &git, &narrow_cfg);
    let mut narrow_lines = narrow_text.lines();
    let (row1, row2) = (narrow_lines.next().unwrap(), narrow_lines.next().unwrap());
    assert!(narrow_lines.next().is_none());
    assert!(row1.width() <= 40, "row1: {row1:?}");
    assert!(row2.width() <= 40, "row2: {row2:?}");
    assert!(row1.contains("THINKING"));
    assert!(!row1.contains("wt:feat-wt"));
    assert!(!row1.contains("agy-statusline"));
    assert!(row2.contains("ctx 0.2%"));
    assert!(!row2.contains("~$0.14"));
    assert!(!narrow_text.contains("\u{e0b0}"));
    assert!(!narrow_text.contains("\u{e0b6}"));
}

#[test]
fn context_uses_reported_percentages_and_session_totals_even_near_zero() {
    let payload = serde_json::from_str(r#"{"context_window":{
        "context_window_size":1000000, "used_percentage":0.16, "remaining_percentage":99.84,
        "current_usage":{"input_tokens":1200}, "total_input_tokens":87700, "total_output_tokens":2300
    }}"#).unwrap();
    let cfg = mono_cfg(&[WidgetId::CtxBar, WidgetId::CtxPct, WidgetId::CtxTokens]);
    assert_eq!(
        render_default(&payload, &cfg),
        "ctx ········ 0.2% (1.2K) · ctx 0.2% (1.2K) · 90K tok\n"
    );
}

#[test]
fn context_disambiguates_used_tokens_in_remaining_mode_and_compacts_bar_before_tokens() {
    let render_at = |w, c: &LayoutConfig| render_default(&base_compaction_payload(w), c);
    let mut bar = mono_cfg(&[WidgetId::CtxBar]);
    assert_eq!(render_at(30, &bar), "ctx ████···· 50.0% (256K)\n");
    assert_eq!(render_at(20, &bar), "ctx 50.0% (256K)\n");
    assert_eq!(render_at(12, &bar), "ctx 50.0%\n");

    bar.ctx_remaining = true;
    assert_eq!(render_at(35, &bar), "rem ████···· 50.0% (256K used)\n");
    assert_eq!(render_at(24, &bar), "rem 50.0% (256K used)\n");
    assert_eq!(render_at(12, &bar), "rem 50.0%\n");

    let mut pct = mono_cfg(&[WidgetId::CtxPct]);
    assert_eq!(render_at(20, &pct), "ctx 50.0% (256K)\n");
    assert_eq!(render_at(12, &pct), "ctx 50.0%\n");
    pct.ctx_remaining = true;
    assert_eq!(render_at(24, &pct), "rem 50.0% (256K used)\n");
}

#[test]
fn context_respects_remaining_percentage_before_the_first_response() {
    let mut cfg = mono_cfg(&[WidgetId::CtxPct]);
    cfg.ctx_remaining = true;
    let startup = serde_json::from_str(
        r#"{"context_window":{"context_window_size":0,"used_percentage":0,"remaining_percentage":0,"current_usage":null}}"#,
    )
    .unwrap();
    assert_eq!(render_default(&startup, &cfg), "rem 0.0%\n");

    let remaining =
        serde_json::from_str(r#"{"context_window":{"remaining_percentage":57.5}}"#).unwrap();
    cfg.ctx_remaining = false;
    assert_eq!(render_default(&remaining, &cfg), "ctx 42.5%\n");
}

#[test]
fn spacer_aligns_left_center_right_and_smart_hide_hides_zeros() {
    let payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        terminal_width: Some(40),
        ..Default::default()
    };
    let cfg = mono_cfg(&[
        WidgetId::State,
        WidgetId::Spacer,
        WidgetId::Tasks,
        WidgetId::Speed,
    ]);
    let text = render_default(&payload, &cfg);
    assert!(!text.contains("tasks 0"));
    assert!(text.starts_with("● READY"));
    assert!(text.ends_with("⚡ --\n"));
    assert!(text.contains("        "));

    // Three-group centering: Left, Center, Right.
    let cfg3 = mono_cfg(&[
        WidgetId::State,
        WidgetId::Spacer,
        WidgetId::Speed,
        WidgetId::Spacer,
        WidgetId::CacheHit,
    ]);
    let line3 = render_default(&payload, &cfg3);
    let trimmed = line3.trim_end_matches('\n');
    assert_eq!(trimmed.width(), 40);
    assert!(trimmed.starts_with("● READY"));
    assert!(trimmed.contains("⚡ --"));
    assert!(trimmed.ends_with("◈ cache --"));
}

#[test]
fn renders_mode_quota_subagent_cost_completed_state_and_credit_bucket() {
    let payload = StatuslinePayload {
        agent_state: Some("reviewing".to_string()),
        cycle_mode: Some("plan".to_string()),
        cost: Some(CostInfo {
            total_usd: Some(0.45),
            subagent_usd: Some(0.12),
            estimated: Some(false),
        }),
        quota: Some(quota_map([
            ("acme-5h", bucket_pct(0.84, 11_400)),
            ("acme-weekly", bucket_credits(450, Some(172_800))),
        ])),
        ..Default::default()
    };
    let mut cfg = mono_cfg(&[
        WidgetId::State,
        WidgetId::Mode,
        WidgetId::Cost,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]);
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    let text = render_default(&payload, &cfg);
    assert!(!text.contains('\x1b'));
    assert_eq!(
        text,
        "@ REVIEW * mode: PLAN * $0.45 (sub $0.12) * 5h 84% r:3h10m * 7d 450 r:2d\n"
    );

    let completed = StatuslinePayload {
        agent_state: Some("completed".to_string()),
        ..Default::default()
    };
    cfg.rows = vec![vec![WidgetId::State]];
    assert_eq!(render_default(&completed, &cfg), "* DONE\n");
}

#[test]
fn model_structural_effort_matching_works_for_arbitrary_tiers() {
    let cfg = mono_cfg(&[WidgetId::Model]);
    let render_model = |display: &str, effort: &str| {
        let p = StatuslinePayload {
            model: Some(model_info(None, Some(display), Some(effort))),
            ..Default::default()
        };
        render_default(&p, &cfg)
    };
    assert_eq!(
        render_model("Model-X 120B (Extra High)", "xhigh"),
        "Model-X 120B (Extra High)\n"
    );
    assert_eq!(render_model("VendorM M2", "max"), "VendorM M2 · max\n");
    assert_eq!(
        render_model("Model-X 120B (Extra High)", "high"),
        "Model-X 120B (Extra High) · high\n"
    );
    assert_eq!(
        render_model("Acme Model Minimal", "minimal"),
        "Acme Model Minimal\n"
    );
    assert_eq!(
        render_model("DeepSeek R2 (Turbo)", "turbo"),
        "DeepSeek R2 (Turbo)\n"
    );
    assert_eq!(
        render_model("Model-Z - Ultra", "ultra"),
        "Model-Z - Ultra\n"
    );
}

#[test]
fn context_overflow_above_100_pct_renders_true_pct_and_crit_remaining_zero() {
    let payload = serde_json::from_str(r#"{"context_window":{"used_percentage":104.7}}"#).unwrap();
    let widgets = [WidgetId::CtxBar, WidgetId::CtxPct];
    assert_eq!(
        render_default(&payload, &mono_cfg(&widgets)),
        "ctx ████████ 104.7% · ctx 104.7%\n"
    );

    let mut cfg_rem = color_cfg(&widgets);
    cfg_rem.ctx_remaining = true;
    let rem_text = render_default(&payload, &cfg_rem);
    let crit_code = format!("\x1b[38;5;{}m", palette_for(ThemeStyle::Default).error);
    assert!(rem_text.contains(&crit_code));
    assert!(rem_text.contains("rem ████████ 0.0%"));
    assert!(rem_text.contains("rem 0.0%"));
}

#[test]
fn nerd_font_credit_bucket_strips_reset_timer_in_stage2_compaction() {
    let mut cfg = mono_cfg(&[WidgetId::Vcs, WidgetId::Quota5h]);
    cfg.glyph_mode = GlyphMode::Nerd;
    cfg.responsive = true;

    // Full row: "<nf_branch> main · 1h 450 <nf_reset>20m" (19 cols).
    // After Stage 2: "<nf_branch> main · 1h 450" (15 cols).
    let payload = StatuslinePayload {
        quota: Some(quota_map([("acme-1h", bucket_credits(450, Some(1_200)))])),
        terminal_width: Some(16),
        ..Default::default()
    };
    let git = GitInfo {
        branch: Some("main".to_string()),
        ..Default::default()
    };
    let text = render(&payload, &ConversationMetrics::default(), &git, &cfg);
    assert!(text.contains("1h 450"), "text was: {text:?}");
    assert!(!text.contains('\u{f021}'), "reset glyph remained: {text:?}");
    assert!(!text.contains("20m"), "reset timer remained: {text:?}");
}

#[test]
fn ctx_tokens_total_saturates_on_u64_max() {
    let cfg = mono_cfg(&[WidgetId::CtxTokens]);
    let payload = StatuslinePayload {
        context_window: Some(ContextWindow {
            total_input_tokens: Some(u64::MAX),
            total_output_tokens: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(render_default(&payload, &cfg), "18,446,744,073B tok\n");
}

#[test]
fn cost_widget_falls_back_to_extras_estimated_cost_when_payload_cost_missing() {
    let cfg = mono_cfg(&[WidgetId::Cost]);
    let payload = StatuslinePayload::default();
    let empty_meta = ConversationMetrics::default();
    let empty_git = GitInfo::default();
    let render_est = |subagent_usd: Option<f64>, unpriced_turns: u64| {
        let extras = RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                subagent_usd,
                unpriced_turns,
            }),
            ..Default::default()
        };
        render_with(&payload, &empty_meta, &empty_git, &extras, 0, &cfg)
    };

    assert_eq!(render_est(None, 0), "~$1.23\n");
    assert_eq!(render_est(Some(0.25), 0), "~$1.23 (sub $0.25)\n");
    assert_eq!(render_est(Some(0.004), 0), "~$1.23\n");
    assert_eq!(
        render_est(Some(0.25), 2),
        "~$1.23 (sub $0.25, 2 unpriced)\n"
    );
    assert_eq!(render_est(None, 2), "~$1.23 (2 unpriced)\n");
}

#[test]
fn render_widgets_strip_escape_sequences_and_newlines_from_untrusted_fields() {
    let payload = StatuslinePayload {
        agent_state: Some("\x1b[31mcustom\nstate\x1b[0m".to_string()),
        model: Some(model_info(
            None,
            Some("Gemini\n4\x1b[31m"),
            Some("\x1b[1mhigh\tmode\x1b[0m"),
        )),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/tmp/my\x1b[32mdir\nname".to_string()),
            project_dir: None,
        }),
        vcs: Some(VcsInfo {
            vcs_type: Some("git\x1b[0m".to_string()),
            branch: Some("feat/\x1b[31mbar\nbaz".to_string()),
            client: None,
            dirty: Some(false),
        }),
        cycle_mode: Some("plan\x1b[33m\n".to_string()),
        vim: Some(VimInfo {
            mode: Some("\x1b[31minsert\n".to_string()),
        }),
        battle: Some(BattleInfo {
            status: Some("active\x1b[0m\tnow".to_string()),
            focused_arm: Some(1),
        }),
        conversation_title: Some("\x1b]0;evil\x07Hello\nWorld".to_string()),
        agent: Some(AgentInfo {
            name: Some("rev\x1b[2Kiewer\n".to_string()),
        }),
        ..Default::default()
    };
    let git = GitInfo {
        worktree: Some("wt\x1b[31m\n1".to_string()),
        ..Default::default()
    };
    let mut cfg = mono_cfg(&[
        WidgetId::State,
        WidgetId::Model,
        WidgetId::Directory,
        WidgetId::Vcs,
        WidgetId::Worktree,
        WidgetId::Mode,
        WidgetId::Vim,
        WidgetId::Battle,
        WidgetId::Title,
        WidgetId::Agent,
    ]);
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.responsive = false;

    let text = render(&payload, &ConversationMetrics::default(), &git, &cfg);
    assert!(!text.contains('\x1b'), "ESC leaked: {text:?}");
    assert_eq!(text.lines().count(), 1, "newline leaked: {text:?}");
    assert!(text.contains("CUSTOM STATE"), "text: {text}");
    assert!(text.contains("Gemini 4 / high mode"), "text: {text}");
    assert!(text.contains("mydir name"), "text: {text}");
    assert!(text.contains("git: feat/bar baz"), "text: {text}");
    assert!(text.contains("wt:wt 1"), "text: {text}");
    assert!(text.contains("mode: PLAN"), "text: {text}");
    assert!(text.contains("vim INSERT"), "text: {text}");
    assert!(text.contains("battle ACTIVE NOW #1"), "text: {text}");
    assert!(text.contains("Hello World"), "text: {text}");
    assert!(text.contains("agent reviewer"), "text: {text}");
}

#[test]
fn non_finite_and_negative_floats_fail_closed_in_cost_speed_and_ttft() {
    let mut cfg = mono_cfg(&[WidgetId::Speed, WidgetId::Ttft, WidgetId::Cost]);
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.smart_hide = false;

    let bad_payload = StatuslinePayload {
        cost: Some(CostInfo {
            total_usd: Some(f64::INFINITY),
            subagent_usd: Some(f64::NAN),
            estimated: Some(false),
        }),
        ..Default::default()
    };
    let bad_meta = ConversationMetrics {
        speed: Some(f64::NAN),
        ttft_secs: Some(-0.5),
        ..Default::default()
    };
    let bad_extras = RenderExtras {
        estimated_cost: Some(ConversationCost {
            total_usd: Some(-2.0),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        render_with(
            &bad_payload,
            &bad_meta,
            &GitInfo::default(),
            &bad_extras,
            0,
            &cfg
        ),
        "spd -- * ttft --\n"
    );

    let partial_payload = StatuslinePayload {
        cost: Some(CostInfo {
            total_usd: Some(1.50),
            subagent_usd: Some(f64::INFINITY),
            estimated: Some(false),
        }),
        ..Default::default()
    };
    let partial_meta = ConversationMetrics {
        speed: Some(-10.0),
        ttft_secs: Some(f64::INFINITY),
        ..Default::default()
    };
    assert_eq!(
        render(&partial_payload, &partial_meta, &GitInfo::default(), &cfg),
        "spd -- * ttft -- * $1.50\n"
    );
}

#[test]
fn missing_context_percentages_stay_unknown_even_with_raw_capacity_and_usage() {
    let payload = serde_json::from_str(
        r#"{"context_window":{
        "context_window_size":200000, "current_usage":{"input_tokens":85000}
    }}"#,
    )
    .unwrap();
    let mut cfg = mono_cfg(&[WidgetId::CtxBar, WidgetId::CtxTokens]);
    assert_eq!(render_default(&payload, &cfg), "ctx --\n");
    cfg.ctx_remaining = true;
    assert_eq!(render_default(&payload, &cfg), "rem --\n");
}

#[test]
fn stage1_vcs_strips_diff_stats_then_caps_at_20_cols() {
    let cfg = mono_cfg(&[WidgetId::Vcs, WidgetId::Speed]);
    let meta = ConversationMetrics {
        speed: Some(64.0),
        ..Default::default()
    };

    // Strip diff stats (+120 -45) so branch + Speed both fit at width 28.
    let git_short = GitInfo {
        branch: Some("feat-branch".to_string()),
        added: 120,
        deleted: 45,
        ..Default::default()
    };
    let s1 = render(&base_compaction_payload(28), &meta, &git_short, &cfg);
    assert!(s1.contains("feat-branch*"));
    assert!(!s1.contains("+120"));
    assert!(s1.contains("64 tok/s"));
    assert!(visible_line_width(&s1) <= 28);

    // Long branch still overflows after stripping diff stats -> capped at 20 cols with ellipsis.
    let git_long = GitInfo {
        branch: Some("feature/extremely-long-branch-name".to_string()),
        added: 10,
        deleted: 2,
        ..Default::default()
    };
    let s2 = render(&base_compaction_payload(35), &meta, &git_long, &cfg);
    assert!(!s2.contains("+10"));
    assert!(s2.contains('…'));
    assert!(s2.contains("64 tok/s"));
    assert!(visible_line_width(&s2) <= 35);
}

#[test]
fn stage2_quota_strips_timer_before_dropping_widgets() {
    let cfg = mono_cfg(&[
        WidgetId::Vcs,
        WidgetId::Speed,
        WidgetId::Cost,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]);
    let git = GitInfo {
        branch: Some("main".to_string()),
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(64.0),
        ..Default::default()
    };

    // Uncompacted: 58 cols; After Stage 2: 47 cols.
    let out = render(&base_compaction_payload(48), &meta, &git, &cfg);
    assert!(out.contains("64 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(out.contains("5h 84%"));
    assert!(out.contains("7d 92%"));
    assert!(!out.contains("3h10m"));
    assert!(!out.contains("5d"));
    assert!(visible_line_width(&out) <= 48);
}

#[test]
fn stage3_compacts_ctx_bar_instead_of_dropping_speed_cost_vcs() {
    let cfg = mono_cfg(&[
        WidgetId::State,
        WidgetId::Model,
        WidgetId::Vcs,
        WidgetId::CtxBar,
        WidgetId::Speed,
        WidgetId::Cost,
        WidgetId::Quota5h,
    ]);
    let git = GitInfo {
        branch: Some("feat/ui".to_string()),
        added: 12,
        deleted: 3,
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(82.0),
        ..Default::default()
    };

    let out = render(&base_compaction_payload(90), &meta, &git, &cfg);
    assert!(out.contains("feat/ui*"));
    assert!(out.contains("82 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(out.contains("ctx 50.0%"));
    assert!(out.contains("5h 84%"));
    assert!(!out.contains('█'));
    assert!(visible_line_width(&out) <= 90);

    let mut rem_cfg = cfg;
    rem_cfg.ctx_remaining = true;
    let out_rem = render(&base_compaction_payload(90), &meta, &git, &rem_cfg);
    assert!(out_rem.contains("rem 50.0%"));
    assert!(visible_line_width(&out_rem) <= 90);
}

#[test]
fn stage4_abbreviates_models_while_preserving_ctx_pct() {
    let cfg = mono_cfg(&[
        WidgetId::Model,
        WidgetId::CtxPct,
        WidgetId::Speed,
        WidgetId::Cost,
    ]);
    let meta = ConversationMetrics {
        speed: Some(75.0),
        ..Default::default()
    };

    let out = render(
        &base_compaction_payload(56),
        &meta,
        &GitInfo::default(),
        &cfg,
    );
    assert!(out.contains("G3.1 Pro Preview"));
    assert!(out.contains("ctx 50.0%"));
    assert!(out.contains("75 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(visible_line_width(&out) <= 56);

    let mut claude_payload = base_compaction_payload(55);
    claude_payload.model = Some(model_info(None, Some("Claude Sonnet 4.6 (Thinking)"), None));
    let out_claude = render(&claude_payload, &meta, &GitInfo::default(), &cfg);
    assert!(out_claude.contains("CSonnet 4.6"));
    assert!(out_claude.contains("75 tok/s"));
    assert!(out_claude.contains("~$0.42"));
    assert!(visible_line_width(&out_claude) <= 55);
}

#[test]
fn optional_widgets_enforce_confirm_override_version_prefix_sandbox_net_and_smart_hide() {
    let empty = StatuslinePayload::default();
    let empty_meta = ConversationMetrics::default();

    // Confirm overrides idle state; false reverts to READY.
    let pending = StatuslinePayload {
        agent_state: Some("idle".into()),
        tool_confirmation_pending: Some(true),
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::State, &pending, true),
        "◎ CONFIRM\n"
    );
    assert_eq!(
        render_widget(
            WidgetId::State,
            &StatuslinePayload {
                tool_confirmation_pending: Some(false),
                ..pending
            },
            true
        ),
        "● READY\n"
    );

    // Version normalizes optional leading 'v' and omits blank strings even when smart_hide=false.
    let ver = |v: &str| StatuslinePayload {
        version: Some(v.into()),
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::Version, &ver("1.5.11"), true),
        "v1.5.11\n"
    );
    assert_eq!(
        render_widget(WidgetId::Version, &ver(" v1.5.11 "), true),
        "v1.5.11\n"
    );
    assert_eq!(render_widget(WidgetId::Version, &ver("  "), false), "");

    // Sandbox allow_network + smart_hide toggling.
    let sb = |enabled, allow_network| StatuslinePayload {
        sandbox: Some(SandboxInfo {
            enabled: Some(enabled),
            allow_network,
        }),
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::Sandbox, &sb(true, Some(true)), true),
        "sandbox ON+net\n"
    );
    assert_eq!(
        render_widget(WidgetId::Sandbox, &sb(true, Some(false)), true),
        "sandbox ON\n"
    );
    assert_eq!(
        render_widget(WidgetId::Sandbox, &sb(false, Some(true)), true),
        ""
    );
    assert_eq!(
        render_widget(WidgetId::Sandbox, &sb(false, Some(true)), false),
        "sandbox off\n"
    );

    // Smart-hide & active rendering for Thinking, Queue, Vim, Battle, and ASCII CacheRead prefix.
    let think_meta = ConversationMetrics {
        thinking_tokens: Some(4_200),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Thinking,
            &empty,
            &think_meta,
            GlyphMode::Unicode,
            true
        ),
        "◆ think 4.2K\n"
    );
    assert_eq!(
        render_single(
            WidgetId::Thinking,
            &empty,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        ""
    );
    assert_eq!(
        render_widget(
            WidgetId::Queue,
            &StatuslinePayload {
                pending_input_count: Some(0),
                ..Default::default()
            },
            true
        ),
        ""
    );
    assert_eq!(
        render_widget(
            WidgetId::Queue,
            &StatuslinePayload {
                pending_input_count: Some(3),
                ..Default::default()
            },
            true
        ),
        "queue 3\n"
    );
    assert_eq!(
        render_widget(
            WidgetId::Vim,
            &StatuslinePayload {
                vim: Some(VimInfo {
                    mode: Some(" normal ".into())
                }),
                ..Default::default()
            },
            true
        ),
        "vim NORMAL\n"
    );
    assert_eq!(
        render_widget(
            WidgetId::Battle,
            &StatuslinePayload {
                battle: Some(BattleInfo {
                    status: Some("active".into()),
                    focused_arm: Some(2)
                }),
                ..Default::default()
            },
            true
        ),
        "battle ACTIVE #2\n"
    );
    assert_eq!(
        render_widget(
            WidgetId::Battle,
            &StatuslinePayload {
                battle: Some(BattleInfo {
                    status: Some("tie".into()),
                    focused_arm: None
                }),
                ..Default::default()
            },
            true
        ),
        "battle TIE\n"
    );

    let mut ascii = mono_cfg(&[WidgetId::CacheRead, WidgetId::Quota5h]);
    ascii.glyph_mode = GlyphMode::Ascii;
    let cr_payload = StatuslinePayload {
        context_window: Some(ctx_usage(200, 800)),
        quota: Some(quota_map([("gemini-5h", bucket_pct(0.80, 3_600))])),
        ..Default::default()
    };
    assert_eq!(
        render_default(&cr_payload, &ascii),
        "cr: 800 * 5h 80% r:1h\n"
    );
}

#[path = "tests_widgets.rs"]
mod widgets;
