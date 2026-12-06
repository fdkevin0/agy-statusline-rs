use std::collections::BTreeMap;

use unicode_width::UnicodeWidthStr;

use super::*;
use crate::config::layout::{GlyphMode, ThemeStyle, VisualStyle};
use crate::statusline::{
    AgentInfo, BattleInfo, ContextWindow, CostInfo, CurrentUsage, ModelInfo, QuotaBucket,
    SandboxInfo, SubagentInfo, VcsInfo, VimInfo, WorkspaceInfo,
};

fn render_mono(
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    git: &GitInfo,
    cfg: &LayoutConfig,
) -> String {
    let mut out = Vec::new();
    write_statusline(payload, meta, git, cfg, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn render_single(
    widget: WidgetId,
    payload: &StatuslinePayload,
    meta: &ConversationMetrics,
    glyph_mode: GlyphMode,
    smart_hide: bool,
) -> String {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.rows = vec![vec![widget]];
    cfg.glyph_mode = glyph_mode;
    cfg.theme = ThemeStyle::Mono;
    cfg.smart_hide = smart_hide;
    cfg.no_color = true;
    cfg.responsive = false;
    render_mono(payload, meta, &GitInfo::default(), &cfg)
}

fn visible_line_width(rendered: &str) -> usize {
    rendered
        .lines()
        .next()
        .map_or(0, |line| strip_ansi_escapes::strip_str(line).width())
}

fn base_compaction_payload(width: usize) -> StatuslinePayload {
    let mut quota = BTreeMap::new();
    quota.insert(
        "gemini-5h".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.84),
            reset_in_seconds: Some(11_400),
            ..Default::default()
        },
    );
    quota.insert(
        "gemini-weekly".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.92),
            reset_in_seconds: Some(432_000),
            ..Default::default()
        },
    );
    StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        cycle_mode: Some("plan".to_string()),
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Gemini 3.1 Pro Preview".to_string()),
            effort: Some("high".to_string()),
        }),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/work/agy-statusline".to_string()),
            project_dir: Some("/work/agy-statusline".to_string()),
        }),
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(56_000),
                output_tokens: None,
                cache_read_input_tokens: Some(200_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        cost: Some(CostInfo {
            total_usd: Some(0.42),
            subagent_usd: None,
            estimated: Some(true),
        }),
        quota: Some(quota),
        terminal_width: Some(width),
        ..Default::default()
    }
}

#[test]
fn renders_all_three_styles_and_drops_overflow_when_responsive() {
    let payload = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Gemini 4".to_string()),
            effort: Some("high".to_string()),
        }),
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
            used_percentage: Some(42.5),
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

    let mut powerline_cfg = LayoutConfig::preset_powerline();
    powerline_cfg.responsive = false;
    let meta = ConversationMetrics {
        speed: Some(64.0),
        last_turn_speed: Some(64.0),
        e2e_speed: Some(45.0),
        ttft_secs: Some(1.4),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };
    let git = GitInfo {
        branch: None,
        worktree: Some("feat-wt".to_string()),
        added: 12,
        deleted: 3,
    };
    let mut pl_out = Vec::new();
    write_statusline(&payload, &meta, &git, &powerline_cfg, &mut pl_out).unwrap();
    let pl_text = String::from_utf8(pl_out).unwrap();
    assert!(pl_text.contains("\u{e0b0}"));
    assert!(pl_text.contains("Gemini 4 · high"));
    assert!(pl_text.contains("~$0.14"));
    assert!(pl_text.contains("(1K/512K)"));

    let mut pill_cfg = LayoutConfig::preset_full();
    pill_cfg.style = VisualStyle::Pill;
    pill_cfg.glyph_mode = GlyphMode::Nerd;
    pill_cfg.responsive = false;
    let mut pill_out = Vec::new();
    write_statusline(&payload, &meta, &git, &pill_cfg, &mut pill_out).unwrap();
    let pill_text = String::from_utf8(pill_out).unwrap();
    assert!(pill_text.contains("\u{e0b6}"));
    assert!(pill_text.contains("\u{e0b4}"));
    assert!(pill_text.contains("\x1b[48;5;236m"));
    assert!(pill_text.contains("THINKING"));
    assert!(pill_text.contains("~$0.14"));
    assert!(!pill_text.contains("\u{e0b0}"));

    let mut narrow_cfg = LayoutConfig::preset_full();
    narrow_cfg.theme = ThemeStyle::Mono;
    let mut narrow_out = Vec::new();
    write_statusline(&payload, &meta, &git, &narrow_cfg, &mut narrow_out).unwrap();
    let narrow_text = String::from_utf8(narrow_out).unwrap();
    let mut narrow_lines = narrow_text.lines();
    let narrow_row1 = narrow_lines.next().unwrap();
    let narrow_row2 = narrow_lines.next().unwrap();
    assert!(narrow_lines.next().is_none());
    assert!(narrow_row1.width() <= 40, "row1: {narrow_row1:?}");
    assert!(narrow_row2.width() <= 40, "row2: {narrow_row2:?}");
    assert!(narrow_row1.contains("THINKING"));
    assert!(!narrow_row1.contains("wt:feat-wt"));
    assert!(!narrow_row1.contains("agy-statusline"));
    assert!(narrow_row2.contains("ctx 0.2%"));
    assert!(!narrow_row2.contains("~$0.14"));
    assert!(!narrow_text.contains("\u{e0b0}"));
    assert!(!narrow_text.contains("\u{e0b6}"));
}

#[test]
fn recomputes_used_pct_from_sniffed_compaction_threshold() {
    let payload = StatuslinePayload {
        context_window: Some(ContextWindow {
            context_window_size: Some(2_000_000),
            used_percentage: Some(10.9),
            current_usage: Some(CurrentUsage {
                input_tokens: Some(56_000),
                output_tokens: None,
                cache_read_input_tokens: Some(200_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(80.0),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    let mut out = Vec::new();
    write_statusline(&payload, &meta, &GitInfo::default(), &cfg, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("ctx 50.0% (512K)"));
}

#[test]
fn spacer_aligns_left_center_right_and_smart_hide_hides_zeros() {
    let payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        terminal_width: Some(40),
        ..Default::default()
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Spacer,
        WidgetId::Tasks,
        WidgetId::Speed,
    ]];
    let mut out = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("tasks 0"));
    assert!(text.starts_with("● READY"));
    assert!(text.ends_with("⚡ --\n"));
    assert!(text.contains("        "));

    // Three-group centering: Left, Center, Right.
    let mut cfg3 = LayoutConfig::preset_minimal();
    cfg3.theme = ThemeStyle::Mono;
    cfg3.rows = vec![vec![
        WidgetId::State,
        WidgetId::Spacer,
        WidgetId::Speed,
        WidgetId::Spacer,
        WidgetId::CacheHit,
    ]];
    let mut out3 = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg3,
        &mut out3,
    )
    .unwrap();
    let line3 = String::from_utf8(out3).unwrap();
    let trimmed = line3.trim_end_matches('\n');
    assert_eq!(trimmed.width(), 40);
    assert!(trimmed.starts_with("● READY"));
    assert!(trimmed.contains("⚡ --"));
    assert!(trimmed.ends_with("◈ cache --"));
}

#[test]
fn renders_mode_quota_subagent_cost_completed_state_and_credit_bucket() {
    let mut quota = BTreeMap::new();
    quota.insert(
        "acme-5h".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.84),
            reset_in_seconds: Some(11_400),
            ..Default::default()
        },
    );
    quota.insert(
        "acme-weekly".to_string(),
        QuotaBucket {
            remaining_fraction: None,
            remaining_amount: Some(450),
            reset_in_seconds: Some(172_800),
            ..Default::default()
        },
    );
    let payload = StatuslinePayload {
        agent_state: Some("reviewing".to_string()),
        cycle_mode: Some("plan".to_string()),
        exceeds_200k_tokens: Some(true),
        cost: Some(CostInfo {
            total_usd: Some(0.45),
            subagent_usd: Some(0.12),
            estimated: Some(false),
        }),
        quota: Some(quota),
        ..Default::default()
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Mode,
        WidgetId::Cost,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]];
    let mut out = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains('\x1b'));
    assert_eq!(
        text,
        "@ REVIEW * mode: PLAN >200K * $0.45 (sub $0.12) * 5h 84% r:3h10m * 7d 450 r:2d\n"
    );

    let completed = StatuslinePayload {
        agent_state: Some("completed".to_string()),
        ..Default::default()
    };
    cfg.rows = vec![vec![WidgetId::State]];
    let mut out_done = Vec::new();
    write_statusline(
        &completed,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_done,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out_done).unwrap(), "* DONE\n");
}

#[test]
fn model_structural_effort_matching_works_for_arbitrary_tiers() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Model]];

    let model_xhigh = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Model-X 120B (Extra High)".to_string()),
            effort: Some("xhigh".to_string()),
        }),
        ..Default::default()
    };
    let mut out1 = Vec::new();
    write_statusline(
        &model_xhigh,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out1,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out1).unwrap(),
        "Model-X 120B (Extra High)\n"
    );

    let model_m2 = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("VendorM M2".to_string()),
            effort: Some("max".to_string()),
        }),
        ..Default::default()
    };
    let mut out2 = Vec::new();
    write_statusline(
        &model_m2,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out2,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out2).unwrap(), "VendorM M2 · max\n");

    let model_high_vs_xhigh = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Model-X 120B (Extra High)".to_string()),
            effort: Some("high".to_string()),
        }),
        ..Default::default()
    };
    let mut out3 = Vec::new();
    write_statusline(
        &model_high_vs_xhigh,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out3,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out3).unwrap(),
        "Model-X 120B (Extra High) · high\n"
    );

    let model_min = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Acme Model Minimal".to_string()),
            effort: Some("minimal".to_string()),
        }),
        ..Default::default()
    };
    let mut out4 = Vec::new();
    write_statusline(
        &model_min,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out4,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out4).unwrap(), "Acme Model Minimal\n");

    let model_turbo = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("DeepSeek R2 (Turbo)".to_string()),
            effort: Some("turbo".to_string()),
        }),
        ..Default::default()
    };
    let mut out5 = Vec::new();
    write_statusline(
        &model_turbo,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out5,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out5).unwrap(), "DeepSeek R2 (Turbo)\n");

    let model_ultra = StatuslinePayload {
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Model-Z - Ultra".to_string()),
            effort: Some("ultra".to_string()),
        }),
        ..Default::default()
    };
    let mut out6 = Vec::new();
    write_statusline(
        &model_ultra,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out6,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out6).unwrap(), "Model-Z - Ultra\n");
}

#[test]
fn context_overflow_above_100_pct_renders_true_pct_and_crit_remaining_zero() {
    let payload = StatuslinePayload {
        context_window: Some(ContextWindow {
            context_window_size: Some(2_000_000),
            used_percentage: Some(26.8),
            current_usage: Some(CurrentUsage {
                input_tokens: Some(36_000),
                output_tokens: None,
                cache_read_input_tokens: Some(500_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let meta = ConversationMetrics {
        max_context_tokens: Some(512_000),
        ..Default::default()
    };

    let mut cfg_used = LayoutConfig::preset_minimal();
    cfg_used.theme = ThemeStyle::Mono;
    cfg_used.bar_length = 8;
    cfg_used.rows = vec![vec![WidgetId::CtxBar, WidgetId::CtxPct]];
    let mut out_used = Vec::new();
    write_statusline(
        &payload,
        &meta,
        &GitInfo::default(),
        &cfg_used,
        &mut out_used,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out_used).unwrap(),
        "ctx ████████ 104.7% (536K/512K) · ctx 104.7% (512K)\n"
    );

    let mut cfg_rem = LayoutConfig::preset_minimal();
    cfg_rem.theme = ThemeStyle::Default;
    cfg_rem.ctx_remaining = true;
    cfg_rem.bar_length = 8;
    cfg_rem.rows = vec![vec![WidgetId::CtxBar, WidgetId::CtxPct]];
    let mut out_rem = Vec::new();
    write_statusline(&payload, &meta, &GitInfo::default(), &cfg_rem, &mut out_rem).unwrap();
    let rem_text = String::from_utf8(out_rem).unwrap();
    let crit_code = format!("\x1b[38;5;{}m", palette_for(ThemeStyle::Default).ctx_crit);
    assert!(rem_text.contains(&crit_code));
    assert!(rem_text.contains("rem ████████ 0.0% (0/512K)"));
    assert!(rem_text.contains("rem 0.0% (512K)"));

    // Non-overflow remaining mode renders (remaining/limit) in ctx_bar.
    let payload_half = StatuslinePayload {
        context_window: Some(ContextWindow {
            context_window_size: Some(200_000),
            current_usage: Some(CurrentUsage {
                input_tokens: Some(15_000),
                output_tokens: None,
                cache_read_input_tokens: Some(70_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut out_rem_half = Vec::new();
    write_statusline(
        &payload_half,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg_rem,
        &mut out_rem_half,
    )
    .unwrap();
    let rem_half = String::from_utf8(out_rem_half).unwrap();
    assert!(rem_half.contains("57.5% (115K/200K)"));
}

#[test]
fn nerd_font_credit_bucket_strips_reset_timer_in_stage2_compaction() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Nerd;
    cfg.responsive = true;
    cfg.rows = vec![vec![WidgetId::Vcs, WidgetId::Quota5h]];

    let mut quota = BTreeMap::new();
    quota.insert(
        "acme-1h".to_string(),
        QuotaBucket {
            remaining_amount: Some(450),
            reset_in_seconds: Some(1_200),
            ..Default::default()
        },
    );
    // Full row: "<nf_branch> main · 1h 450 <nf_reset>20m" (19 cols).
    // After Stage 2: "<nf_branch> main · 1h 450" (15 cols).
    let payload = StatuslinePayload {
        quota: Some(quota),
        terminal_width: Some(16),
        ..Default::default()
    };
    let git = GitInfo {
        branch: Some("main".to_string()),
        ..Default::default()
    };

    let mut out = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &git,
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("1h 450"), "text was: {text:?}");
    assert!(!text.contains('\u{f021}'), "reset glyph remained: {text:?}");
    assert!(!text.contains("20m"), "reset timer remained: {text:?}");
}

#[test]
fn ctx_tokens_total_saturates_on_u64_max() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::CtxTokens]];

    let payload = StatuslinePayload {
        context_window: Some(ContextWindow {
            total_input_tokens: Some(u64::MAX),
            total_output_tokens: Some(1),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut out = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "18,446,744,073B tok\n");
}

#[test]
fn cost_widget_falls_back_to_extras_estimated_cost_when_payload_cost_missing() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Cost]];

    let payload = StatuslinePayload::default();
    let empty_metrics = ConversationMetrics::default();
    let mut out = Vec::new();
    write_statusline_with(
        &payload,
        &empty_metrics,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                ..Default::default()
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "~$1.23\n");

    let mut out_sub = Vec::new();
    write_statusline_with(
        &payload,
        &empty_metrics,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                subagent_usd: Some(0.25),
                unpriced_turns: 0,
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out_sub,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out_sub).unwrap(), "~$1.23 (sub $0.25)\n");

    let mut out_tiny = Vec::new();
    write_statusline_with(
        &payload,
        &empty_metrics,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                subagent_usd: Some(0.004),
                unpriced_turns: 0,
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out_tiny,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out_tiny).unwrap(), "~$1.23\n");

    let mut out_partial_sub = Vec::new();
    write_statusline_with(
        &payload,
        &empty_metrics,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                subagent_usd: Some(0.25),
                unpriced_turns: 2,
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out_partial_sub,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out_partial_sub).unwrap(),
        "~$1.23 (sub $0.25, 2 unpriced)\n"
    );

    let mut out_partial_only = Vec::new();
    write_statusline_with(
        &payload,
        &empty_metrics,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(1.2345),
                subagent_usd: None,
                unpriced_turns: 2,
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out_partial_only,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out_partial_only).unwrap(),
        "~$1.23 (2 unpriced)\n"
    );
}

#[test]
fn render_widgets_strip_escape_sequences_and_newlines_from_untrusted_fields() {
    let payload = StatuslinePayload {
        agent_state: Some("\x1b[31mcustom\nstate\x1b[0m".to_string()),
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Gemini\n4\x1b[31m".to_string()),
            effort: Some("\x1b[1mhigh\tmode\x1b[0m".to_string()),
        }),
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
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.responsive = false;
    cfg.rows = vec![vec![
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
    ]];

    let mut out = Vec::new();
    write_statusline(
        &payload,
        &ConversationMetrics::default(),
        &git,
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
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
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.smart_hide = false;
    cfg.rows = vec![vec![WidgetId::Speed, WidgetId::Ttft, WidgetId::Cost]];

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
    let mut out = Vec::new();
    write_statusline_with(
        &bad_payload,
        &bad_meta,
        &GitInfo::default(),
        &RenderExtras {
            estimated_cost: Some(ConversationCost {
                total_usd: Some(-2.0),
                ..Default::default()
            }),
            ..Default::default()
        },
        0,
        &cfg,
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "spd -- * ttft --\n");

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
    let mut out2 = Vec::new();
    write_statusline(
        &partial_payload,
        &partial_meta,
        &GitInfo::default(),
        &cfg,
        &mut out2,
    )
    .unwrap();
    let text2 = String::from_utf8(out2).unwrap();
    assert_eq!(text2, "spd -- * ttft -- * $1.50\n");
}

#[test]
fn write_statusline_falls_back_to_estimated_context_tokens() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::CtxBar, WidgetId::CtxTokens]];

    let payload_no_usage = StatuslinePayload {
        context_window: Some(ContextWindow {
            context_window_size: Some(200_000),
            used_percentage: None,
            current_usage: None,
            ..Default::default()
        }),
        ..Default::default()
    };
    let meta_est = ConversationMetrics {
        estimated_context_tokens: Some(128_000),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };

    let rendered_est = render_mono(&payload_no_usage, &meta_est, &GitInfo::default(), &cfg);
    assert!(rendered_est.contains("25.0% (128K/512K)"));
    assert!(rendered_est.contains("· 128K/512K"));

    // Actual current_usage takes precedence over estimated_context_tokens.
    let payload_with_usage = StatuslinePayload {
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(56_000),
                output_tokens: None,
                cache_read_input_tokens: Some(200_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let rendered_actual = render_mono(&payload_with_usage, &meta_est, &GitInfo::default(), &cfg);
    assert!(rendered_actual.contains("50.0% (256K/512K)"));

    // Zero estimated_context_tokens falls back to showing only the limit in ctx_bar.
    let meta_zero = ConversationMetrics {
        estimated_context_tokens: Some(0),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };
    let rendered_zero = render_mono(&payload_no_usage, &meta_zero, &GitInfo::default(), &cfg);
    assert!(rendered_zero.contains("0.0% (512K)"));
}

#[test]
fn stage1_vcs_strips_diff_stats_then_caps_at_20_cols() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Vcs, WidgetId::Speed]];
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
    let s1 = render_mono(&base_compaction_payload(28), &meta, &git_short, &cfg);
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
    let s2 = render_mono(&base_compaction_payload(35), &meta, &git_long, &cfg);
    assert!(!s2.contains("+10"));
    assert!(s2.contains('…'));
    assert!(s2.contains("64 tok/s"));
    assert!(visible_line_width(&s2) <= 35);
}

#[test]
fn stage2_quota_strips_timer_before_dropping_widgets() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![
        WidgetId::Vcs,
        WidgetId::Speed,
        WidgetId::Cost,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]];
    let git = GitInfo {
        branch: Some("main".to_string()),
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(64.0),
        ..Default::default()
    };

    // Uncompacted: "⎇ main · ⚡ 64 tok/s · ~$0.42 · 5h 84% ↻3h10m · 7d 92% ↻5d" (58 cols)
    // After Stage 2: "⎇ main · ⚡ 64 tok/s · ~$0.42 · 5h 84% · 7d 92%" (47 cols)
    let out = render_mono(&base_compaction_payload(48), &meta, &git, &cfg);
    assert!(out.contains("64 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(out.contains("5h 84%"));
    assert!(out.contains("7d 92%"));
    assert!(!out.contains("3h10m"));
    assert!(!out.contains("5d"));
    assert!(visible_line_width(&out) <= 48);
}

#[test]
fn stage3_88col_row_compacts_ctx_bar_instead_of_dropping_speed_cost_vcs() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Model,
        WidgetId::Vcs,
        WidgetId::CtxBar,
        WidgetId::Speed,
        WidgetId::Cost,
        WidgetId::Quota5h,
    ]];
    let git = GitInfo {
        branch: Some("feat/ui".to_string()),
        added: 12,
        deleted: 3,
        ..Default::default()
    };
    let meta = ConversationMetrics {
        speed: Some(82.0),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };

    // At 90 cols, Stages 1-4 compact Vcs/Quota/CtxBar/Model so core widgets survive.
    let out = render_mono(&base_compaction_payload(90), &meta, &git, &cfg);
    assert!(out.contains("feat/ui*"));
    assert!(out.contains("82 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(out.contains("ctx 50.0%"));
    assert!(out.contains("5h 84%"));
    assert!(!out.contains("512K"));
    assert!(!out.contains('█'));
    assert!(visible_line_width(&out) <= 90);

    // Remaining mode collapses to "rem 50.0%".
    let mut rem_cfg = cfg;
    rem_cfg.ctx_remaining = true;
    let out_rem = render_mono(&base_compaction_payload(90), &meta, &git, &rem_cfg);
    assert!(out_rem.contains("rem 50.0%"));
    assert!(visible_line_width(&out_rem) <= 90);
}

#[test]
fn stage3_ctx_pct_strips_limit_suffix_and_stage4_abbreviates_models() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![
        WidgetId::Model,
        WidgetId::CtxPct,
        WidgetId::Speed,
        WidgetId::Cost,
    ]];
    let meta = ConversationMetrics {
        speed: Some(75.0),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };

    // Stage 3 strips (512K); Stage 4 abbreviates "Gemini " -> "G" & caps Model at 20 cols.
    let out = render_mono(
        &base_compaction_payload(56),
        &meta,
        &GitInfo::default(),
        &cfg,
    );
    assert!(out.contains("G3.1 Pro Preview"));
    assert!(out.contains("ctx 50.0%"));
    assert!(!out.contains("(512K)"));
    assert!(out.contains("75 tok/s"));
    assert!(out.contains("~$0.42"));
    assert!(visible_line_width(&out) <= 56);

    // Claude abbreviation check: "Claude Sonnet 4.6 (Thinking)" -> "CSonnet 4.6 (Thin…"
    let mut claude_payload = base_compaction_payload(55);
    claude_payload.model = Some(ModelInfo {
        id: None,
        display_name: Some("Claude Sonnet 4.6 (Thinking)".to_string()),
        effort: None,
    });
    let out_claude = render_mono(&claude_payload, &meta, &GitInfo::default(), &cfg);
    assert!(out_claude.contains("CSonnet 4.6"));
    assert!(out_claude.contains("75 tok/s"));
    assert!(out_claude.contains("~$0.42"));
    assert!(visible_line_width(&out_claude) <= 55);
}

#[path = "tests_widgets.rs"]
mod widgets;
