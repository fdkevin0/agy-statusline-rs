use super::*;
use crate::agy::db::{OrchestratorPhase, RetryAnomalySummary};
use crate::agy::protobuf::RetryStatusClass;
use crate::agy::quota::BucketHistory;
use crate::statusline::{ModelEffort, ResolvedModel};

#[test]
fn thinking_widget_renders_glyph_modes_and_smart_hide() {
    let render_thinking = |thinking_tokens: Option<u64>, glyph_mode, smart_hide| {
        let meta = ConversationMetrics {
            thinking_tokens,
            ..Default::default()
        };
        render_single(
            WidgetId::Thinking,
            &StatuslinePayload::default(),
            &meta,
            glyph_mode,
            smart_hide,
        )
    };
    assert_eq!(
        render_thinking(Some(4_200), GlyphMode::Unicode, false),
        "◆ think 4.2K\n"
    );
    assert_eq!(
        render_thinking(Some(4_200), GlyphMode::Nerd, false),
        "\u{f0eb} think 4.2K\n"
    );
    assert_eq!(
        render_thinking(Some(4_200), GlyphMode::Ascii, false),
        "~ think 4.2K\n"
    );
    assert_eq!(render_thinking(None, GlyphMode::Unicode, true), "");
    assert_eq!(render_thinking(Some(0), GlyphMode::Unicode, true), "");
    assert_eq!(
        render_thinking(None, GlyphMode::Unicode, false),
        "◆ think --\n"
    );
    assert_eq!(
        render_thinking(Some(0), GlyphMode::Nerd, false),
        "\u{f0eb} think --\n"
    );
    assert_eq!(
        render_thinking(None, GlyphMode::Ascii, false),
        "~ think --\n"
    );
}

#[test]
fn state_widget_renders_confirm_alert_on_tool_confirmation_pending() {
    let empty_meta = ConversationMetrics::default();
    let pending = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        tool_confirmation_pending: Some(true),
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::State, &pending, true),
        "◎ CONFIRM\n"
    );
    assert_eq!(
        render_single(
            WidgetId::State,
            &pending,
            &empty_meta,
            GlyphMode::Ascii,
            true
        ),
        "@ CONFIRM\n"
    );

    let not_pending = StatuslinePayload {
        tool_confirmation_pending: Some(false),
        ..pending
    };
    assert_eq!(
        render_widget(WidgetId::State, &not_pending, true),
        "● READY\n"
    );
}

#[test]
fn vim_widget_renders_modes_trimming_and_smart_hide() {
    let render_vim = |mode: Option<&str>, smart_hide: bool| {
        let payload = StatuslinePayload {
            vim: mode.map(|m| VimInfo {
                mode: Some(m.to_string()),
            }),
            ..Default::default()
        };
        render_widget(WidgetId::Vim, &payload, smart_hide)
    };
    assert_eq!(render_vim(Some("insert"), true), "vim INSERT\n");
    assert_eq!(render_vim(Some("visual"), true), "vim VISUAL\n");
    assert_eq!(render_vim(Some("v-line"), true), "vim V-LINE\n");
    assert_eq!(render_vim(Some("v-block"), true), "vim V-BLOCK\n");
    assert_eq!(render_vim(Some("command"), true), "vim COMMAND\n");
    assert_eq!(render_vim(Some("replace"), true), "vim REPLACE\n");
    assert_eq!(render_vim(Some(" normal "), true), "vim NORMAL\n");
    assert_eq!(render_vim(Some("   "), true), "");
    assert_eq!(render_vim(None, false), "vim off\n");
}

#[test]
fn queue_widget_renders_count_and_smart_hide() {
    let queue_payload = |n| StatuslinePayload {
        pending_input_count: n,
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::Queue, &queue_payload(Some(3)), true),
        "queue 3\n"
    );
    assert_eq!(
        render_widget(WidgetId::Queue, &queue_payload(Some(0)), true),
        ""
    );
    assert_eq!(
        render_widget(WidgetId::Queue, &queue_payload(None), false),
        "queue 0\n"
    );
}

#[test]
fn battle_widget_renders_status_arm_and_smart_hide() {
    let battle_payload = |status: &str, focused_arm| StatuslinePayload {
        battle: Some(BattleInfo {
            status: Some(status.to_string()),
            focused_arm,
        }),
        ..Default::default()
    };
    assert_eq!(
        render_widget(WidgetId::Battle, &battle_payload("active", Some(2)), true),
        "battle ACTIVE #2\n"
    );
    assert_eq!(
        render_widget(WidgetId::Battle, &battle_payload("tie", None), true),
        "battle TIE\n"
    );
    assert_eq!(
        render_widget(WidgetId::Battle, &StatuslinePayload::default(), true),
        ""
    );
    assert_eq!(
        render_widget(WidgetId::Battle, &StatuslinePayload::default(), false),
        "battle off\n"
    );
}

#[test]
fn sandbox_widget_renders_allow_network_states() {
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
        render_widget(WidgetId::Sandbox, &sb(true, None), true),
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
}

#[test]
fn version_widget_renders_payload_version_and_handles_missing_or_prefixed() {
    let ver = |json, smart_hide| {
        let p: StatuslinePayload = serde_json::from_str(json).unwrap();
        render_widget(WidgetId::Version, &p, smart_hide)
            .trim()
            .to_string()
    };
    assert_eq!(
        ver(r#"{"agent_state":"idle","version":"1.5.11"}"#, true),
        "v1.5.11"
    );
    assert_eq!(
        ver(r#"{"agent_state":"idle","version":" v1.5.11 "}"#, true),
        "v1.5.11"
    );
    assert_eq!(ver(r#"{"agent_state":"idle","version":"  "}"#, false), "");
}

#[test]
fn agy_payload_widgets_render_and_omit_when_absent() {
    let empty_meta = ConversationMetrics::default();
    let payload: StatuslinePayload = serde_json::from_str(
        r#"{
            "session_id": "8d0371e1-5a05-423b-a8bc-ed75995f9a8b",
            "conversation_title": "Refactor\n  statusline\tpayload   widgets for long title test",
            "transcript_path": "/home/user/.gemini/logs/transcript.jsonl",
            "workspace": {"project_dir": "/work/agy-statusline"},
            "agent": {"name": "researcher"},
            "vcs": {"type": "citc", "client": "my-citc-ws", "dirty": true},
            "subagents": [
                {"name": "sub-a", "role": "Codebase Researcher", "status": "running"},
                {"name": "sub-b", "role": "Done Worker", "status": "completed"}
            ]
        }"#,
    )
    .unwrap();

    let r = |w, p, sh| {
        render_single(w, p, &empty_meta, GlyphMode::Ascii, sh)
            .trim()
            .to_string()
    };
    assert_eq!(
        r(WidgetId::Title, &payload, true),
        "Refactor statusline payload wi.."
    );
    assert_eq!(
        r(WidgetId::Directory, &payload, true),
        "dir: agy-statusline"
    );
    assert_eq!(r(WidgetId::Agent, &payload, true), "agent researcher");
    assert_eq!(r(WidgetId::Session, &payload, true), "sid:8d0371e1");
    assert_eq!(
        r(WidgetId::Transcript, &payload, true),
        "log:transcript.jsonl"
    );
    assert_eq!(r(WidgetId::Vcs, &payload, true), "citc: my-citc-ws*");
    let jj = |extra, m, w| {
        let p = serde_json::from_str(&format!(r#"{{"vcs":{{"type":"jj"{extra}}}}}"#)).unwrap();
        assert_eq!(render_single(WidgetId::Vcs, &p, &empty_meta, m, true), w);
    };
    jj("", GlyphMode::Unicode, "⎇ jj\n");
    jj(r#","dirty":true"#, GlyphMode::Unicode, "⎇ jj*\n");
    jj(r#","dirty":true"#, GlyphMode::Ascii, "jj*\n");
    jj(
        r#","branch":"feat/auth""#,
        GlyphMode::Ascii,
        "jj: feat/auth\n",
    );
    assert_eq!(
        r(WidgetId::Subagents, &payload, true),
        "sub 1 (Codebase Researcher)"
    );

    let blank = StatuslinePayload::default();
    assert_eq!(r(WidgetId::Title, &blank, false), "");
    assert_eq!(r(WidgetId::Directory, &blank, false), "");
    assert_eq!(r(WidgetId::Agent, &blank, false), "");
    assert_eq!(r(WidgetId::Session, &blank, false), "");
    assert_eq!(r(WidgetId::Transcript, &blank, false), "");
    assert_eq!(r(WidgetId::Vcs, &blank, false), "");
}

#[test]
fn responsive_compaction_shortens_subagents_account_and_title() {
    let payload: StatuslinePayload = serde_json::from_str(
        r#"{
            "agent_state": "idle",
            "conversation_title": "Implement full AGY statusline payload widgets",
            "email": "alice@example.com",
            "subagents": [{"role": "Reviewer (Rust)", "status": "running"}],
            "terminal_width": 52
        }"#,
    )
    .unwrap();
    let mut cfg = mono_cfg(&[
        WidgetId::State,
        WidgetId::Title,
        WidgetId::Account,
        WidgetId::Subagents,
    ]);
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = true;

    let rendered = render_default(&payload, &cfg);
    assert!(rendered.contains("READY"), "rendered: {rendered}");
    assert!(
        rendered.contains("Implement full.."),
        "rendered: {rendered}"
    );
    assert!(rendered.contains("alice"), "rendered: {rendered}");
    assert!(!rendered.contains("@example.com"), "rendered: {rendered}");
    assert!(rendered.contains("sub 1"), "rendered: {rendered}");
    assert!(!rendered.contains("Reviewer"), "rendered: {rendered}");
    assert!(!rendered.contains('('), "unclosed paren in: {rendered}");
}

#[test]
fn cost_strip_suffix_runs_before_ctx_bar_compaction() {
    let mut cfg = mono_cfg(&[WidgetId::CtxBar, WidgetId::Cost]);
    cfg.bar_length = 8;

    let mut payload = base_compaction_payload(35);
    payload.cost = Some(CostInfo {
        total_usd: Some(0.42),
        subagent_usd: Some(0.12),
        estimated: Some(true),
    });
    assert_eq!(
        render_default(&payload, &cfg),
        "ctx ████···· 50.0% (256K) · ~$0.42\n"
    );
}

#[test]
fn subagents_label_drops_before_quota_reset_timer() {
    let cfg = mono_cfg(&[WidgetId::Quota5h, WidgetId::Subagents]);
    let quota = quota_map([("gemini-5h", bucket_pct(0.84, 9_900))]);
    let render_at = |width: usize| {
        let payload = StatuslinePayload {
            quota: Some(quota.clone()),
            subagents: Some(vec![SubagentInfo {
                name: None,
                role: Some("Codebase Researcher".to_string()),
                model: None,
                status: Some("running".to_string()),
            }]),
            terminal_width: Some(width),
            ..Default::default()
        };
        render_with(
            &payload,
            &ConversationMetrics::default(),
            &GitInfo::default(),
            &RenderExtras::default(),
            0,
            &cfg,
        )
    };
    assert_eq!(render_at(22), "5h 84% ↻2h45m · sub 1\n");
    assert_eq!(render_at(15), "5h 84% · sub 1\n");
}

#[test]
fn cache_hit_outlives_directory_on_narrow_row() {
    let cfg = mono_cfg(&[WidgetId::State, WidgetId::Directory, WidgetId::CacheHit]);
    let payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/work/agy-statusline".to_string()),
            project_dir: None,
        }),
        context_window: Some(ctx_usage(200, 800)),
        terminal_width: Some(25),
        ..Default::default()
    };
    // Directory (p2) drops before CacheHit (p3) even though CacheHit is rightmost.
    assert_eq!(render_default(&payload, &cfg), "● READY · ◈ cache 80.0%\n");
}

#[test]
fn preset_full_fits_realistic_session_uncompacted_at_120_cols() {
    let cfg = LayoutConfig::preset_full();
    let mut payload = base_compaction_payload(120);
    payload.version = Some("1.5.16".to_string());
    let meta = ConversationMetrics {
        speed: Some(82.0),
        ..Default::default()
    };
    let git = GitInfo {
        branch: Some("feat/ui".to_string()),
        added: 12,
        deleted: 3,
        ..Default::default()
    };

    let plain = strip_ansi_escapes::strip_str(render(&payload, &meta, &git, &cfg));
    let mut lines = plain.lines();
    let (row1, row2) = (lines.next().unwrap(), lines.next().unwrap());
    assert!(lines.next().is_none(), "expected 2 rows: {plain:?}");

    assert!(
        row1.width() <= 120,
        "row1 width {} > 120: {row1:?}",
        row1.width()
    );
    assert!(row1.contains("THINKING"), "row1: {row1:?}");
    assert!(row1.contains("PLAN"), "row1: {row1:?}");
    assert!(
        row1.contains("Gemini 3.1 Pro Preview · high"),
        "row1: {row1:?}"
    );
    assert!(row1.contains("agy-statusline"), "row1: {row1:?}");
    assert!(row1.contains("feat/ui* +12 -3"), "row1: {row1:?}");
    assert!(row1.contains("v1.5.16"), "row1: {row1:?}");

    assert!(
        row2.width() <= 120,
        "row2 width {} > 120: {row2:?}",
        row2.width()
    );
    assert!(row2.contains("ctx ████···· 50.0% (256K)"), "row2: {row2:?}");
    assert!(row2.contains("cache 78.1%"), "row2: {row2:?}");
    assert!(row2.contains("82 tok/s"), "row2: {row2:?}");
    assert!(row2.contains("~$0.42"), "row2: {row2:?}");
    assert!(row2.contains("5h 84% ↻3h10m"), "row2: {row2:?}");
    assert!(row2.contains("7d 92% ↻5d"), "row2: {row2:?}");
}

#[test]
fn renders_burn_rate_eta_credit_severity_retry_anomaly_and_cache_hit_warnings() {
    // 1) Burn-rate ETA suffix vs linear pace_behind vs responsive QuotaStripReset.
    let t0 = 1_700_000_000u64;
    let mut hist = BucketHistory::default();
    hist.record_sample(t0, 0.80, Some((t0 + 18_000) as i64));
    hist.record_sample(t0 + 3_600, 0.60, Some((t0 + 18_000) as i64));
    let history = BTreeMap::from([("gemini-5h".to_string(), hist)]);

    let payload = StatuslinePayload {
        model: Some(model_info(Some("gemini-4"), None, None)),
        quota: Some(quota_map([
            ("gemini-5h", bucket_pct(0.60, 14_400)),
            ("gemini-weekly", bucket_pct(0.25, 86_400)),
        ])),
        terminal_width: Some(80),
        ..Default::default()
    };
    let mut cfg = color_cfg(&[WidgetId::Quota5h, WidgetId::QuotaWeekly]);
    cfg.responsive = true;
    let extras = RenderExtras {
        quota: StatuslineQuotaState {
            history: Some(history),
            ..Default::default()
        },
        ..Default::default()
    };
    let empty_meta = ConversationMetrics::default();
    let empty_git = GitInfo::default();

    let raw = render_with(&payload, &empty_meta, &empty_git, &extras, t0 + 3_600, &cfg);
    let plain = strip_ansi_escapes::strip_str(&raw);
    assert!(plain.contains("5h 60% ↻4h !3h"), "plain: {plain:?}");
    assert!(plain.contains("7d 25% ↻1d"), "plain: {plain:?}");
    assert!(!plain.contains("7d 25% ↻1d !"), "plain: {plain:?}");
    // Exhausting quota uses bold warn (ANSI 1 + 220); ordinary <= 30% uses non-bold warn.
    assert!(
        raw.contains("\x1b[1m\x1b[38;5;220m5h 60% ↻4h !3h"),
        "raw: {raw:?}"
    );

    let narrow_payload = StatuslinePayload {
        terminal_width: Some(18),
        ..payload
    };
    let plain_narrow = strip_ansi_escapes::strip_str(render_with(
        &narrow_payload,
        &empty_meta,
        &empty_git,
        &extras,
        t0 + 3_600,
        &cfg,
    ));
    assert_eq!(plain_narrow, "5h 60% · 7d 25%\n");

    // 2) CreditSeverity (Low -> ctx_warn 220, Critical -> bold ctx_crit 203) & standalone fallback.
    let credit_payload = |amt| StatuslinePayload {
        quota: Some(quota_map([("google_one_ai", bucket_credits(amt, None))])),
        ..Default::default()
    };
    let raw_low = render_default(&credit_payload(25), &cfg);
    assert!(
        raw_low.contains("\x1b[38;5;220mcredits 25"),
        "raw_low: {raw_low:?}"
    );
    assert!(!raw_low.contains("7d --"), "raw_low: {raw_low:?}");

    let raw_crit = render_default(&credit_payload(0), &cfg);
    assert!(
        raw_crit.contains("\x1b[1m\x1b[38;5;203mcredits 0"),
        "raw_crit: {raw_crit:?}"
    );

    // 3) Speed retry anomaly badge (! 429×2 / ! 503) and responsive SpeedStripRetry fallback.
    let mut spd_cfg = color_cfg(&[WidgetId::Speed]);
    spd_cfg.responsive = true;
    let meta_429 = ConversationMetrics {
        speed: Some(64.0),
        retry_anomaly: Some(RetryAnomalySummary {
            retry_count: 2,
            retries_429: 2,
            latest_class: RetryStatusClass::RateLimit429,
            latest_status_code: Some(429),
            ..Default::default()
        }),
        ..Default::default()
    };
    let raw_429 = render(
        &StatuslinePayload {
            terminal_width: Some(80),
            ..Default::default()
        },
        &meta_429,
        &empty_git,
        &spd_cfg,
    );
    assert!(
        raw_429.contains("\x1b[1m\x1b[38;5;203m⚡ 64 tok/s ! 429×2"),
        "raw_429: {raw_429:?}"
    );

    let plain_429_narrow = strip_ansi_escapes::strip_str(render(
        &StatuslinePayload {
            terminal_width: Some(12),
            ..Default::default()
        },
        &meta_429,
        &empty_git,
        &spd_cfg,
    ));
    assert_eq!(plain_429_narrow, "⚡ 64 tok/s\n");

    // 4) CacheHit semantic warning color only on non-trivial context (>= 10_000 tokens).
    let mut cache_cfg = color_cfg(&[WidgetId::CacheHit]);
    cache_cfg.responsive = false;
    let render_cache = |input, cache_read| {
        render_default(
            &StatuslinePayload {
                context_window: Some(ctx_usage(input, cache_read)),
                ..Default::default()
            },
            &cache_cfg,
        )
    };
    assert!(render_cache(1_800, 200).contains("\x1b[38;5;111m◈ cache 10.0%"));
    assert!(render_cache(32_500, 17_500).contains("\x1b[38;5;220m◈ cache 35.0%"));
    assert!(render_cache(45_000, 5_000).contains("\x1b[1m\x1b[38;5;203m◈ cache 10.0%"));
}

#[test]
fn renders_custom_orchestrator_variants_and_compaction() {
    let orch_placeholder = || {
        Some(model_info(
            Some("gemini-pro-orchestrator-neon"),
            Some("Orchestrator (Neon)"),
            None,
        ))
    };
    let mut cfg = mono_cfg(&[WidgetId::Model]);
    cfg.no_color = true;
    cfg.responsive = false;
    let mut ascii_cfg = cfg.clone();
    ascii_cfg.glyph_mode = GlyphMode::Ascii;
    let mut resp_cfg = cfg.clone();
    resp_cfg.responsive = true;

    let render_orch =
        |payload: &StatuslinePayload, resolved: Option<&ResolvedModel>, layout: &LayoutConfig| {
            render_with(
                payload,
                &ConversationMetrics::default(),
                &GitInfo::default(),
                &RenderExtras {
                    resolved_model: resolved,
                    ..Default::default()
                },
                0,
                layout,
            )
        };

    // 1) Active Planner + ModelAbbreviate + ModelDropEffort compaction.
    let planner_model = ResolvedModel {
        phase: Some(OrchestratorPhase::Planner),
        display_name: Some("Gemini 4 Carbon".to_string()),
        effort: Some(ModelEffort::Separate("high".to_string())),
        quota_id: None,
    };
    let wide = StatuslinePayload {
        model: orch_placeholder(),
        terminal_width: Some(30),
        ..Default::default()
    };
    assert_eq!(
        render_orch(&wide, Some(&planner_model), &cfg),
        "Orch·P · Gemini 4 Carbon · high\n"
    );
    assert_eq!(
        render_orch(&wide, Some(&planner_model), &ascii_cfg),
        "Orch-P / Gemini 4 Carbon / high\n"
    );
    assert_eq!(
        render_orch(&wide, Some(&planner_model), &resp_cfg),
        "Orch·P · G4 Carbon · high\n"
    );
    let drop_effort = StatuslinePayload {
        model: orch_placeholder(),
        terminal_width: Some(18),
        ..Default::default()
    };
    assert_eq!(
        render_orch(&drop_effort, Some(&planner_model), &resp_cfg),
        "Orch·P · G4 Carbon\n"
    );

    // 2) Active Executor role indicator + effort compaction.
    let executor_model = ResolvedModel {
        phase: Some(OrchestratorPhase::Executor),
        display_name: Some("Claude Sonnet 5.5".to_string()),
        effort: Some(ModelEffort::Separate("medium".to_string())),
        quota_id: Some("claude-sonnet-5-5".to_string()),
    };
    assert_eq!(
        render_orch(&wide, Some(&executor_model), &cfg),
        "Orch·E · Claude Sonnet 5.5 · medium\n"
    );
    assert_eq!(
        render_orch(&wide, Some(&executor_model), &ascii_cfg),
        "Orch-E / Claude Sonnet 5.5 / medium\n"
    );
    assert_eq!(
        render_orch(&wide, Some(&executor_model), &resp_cfg),
        "Orch·E · CSonnet 5.5 · med\n"
    );

    // 3) Embedded parenthetical effort compacts consistently with separate `effort` under narrow cols.
    let embedded_narrow = StatuslinePayload {
        model: Some(model_info(
            Some("gemini-4-carbon"),
            Some("Gemini 4 Carbon (High)"),
            None,
        )),
        terminal_width: Some(11),
        ..Default::default()
    };
    assert_eq!(
        render_orch(&embedded_narrow, None, &resp_cfg),
        "G4 Carbon\n"
    );
}

#[test]
fn suppresses_zero_ai_credits_while_window_quota_is_available() {
    let mut cfg = color_cfg(&[WidgetId::Quota5h, WidgetId::QuotaWeekly]);
    cfg.smart_hide = true;
    let base = StatuslinePayload {
        model: Some(model_info(
            Some("gemini-4-carbon"),
            Some("Gemini 4 Carbon"),
            None,
        )),
        ..Default::default()
    };
    let render_q = |quota| {
        render_default(
            &StatuslinePayload {
                quota: Some(quota),
                ..base.clone()
            },
            &cfg,
        )
    };

    // 1) Active 5h + 7d quota with 0 AI credits: no `cr:0` suffix, stays green (ctx_ok 78).
    let raw_healthy = render_q(quota_map([
        ("gemini-5h", bucket_pct(0.80, 7_200)),
        ("gemini-weekly", bucket_pct(0.90, 300_000)),
        ("google_one_ai", bucket_credits(0, None)),
    ]));
    assert!(
        raw_healthy.contains("\x1b[38;5;78m5h 80%"),
        "raw_healthy: {raw_healthy:?}"
    );
    assert!(
        !raw_healthy.contains("cr:0"),
        "raw_healthy: {raw_healthy:?}"
    );
    assert!(
        !raw_healthy.contains("\x1b[38;5;203m"),
        "raw_healthy: {raw_healthy:?}"
    );

    // 2) Active 5h only + 0 AI credits: QuotaWeekly does not fall back to red `credits 0`.
    let plain_short = strip_ansi_escapes::strip_str(render_q(quota_map([
        ("gemini-5h", bucket_pct(0.80, 7_200)),
        ("google_one_ai", bucket_credits(0, None)),
    ])));
    assert!(
        !plain_short.contains("credits"),
        "plain_short: {plain_short:?}"
    );
    assert!(
        !plain_short.contains("cr:0"),
        "plain_short: {plain_short:?}"
    );

    // 3) Positive low credits (25) still surface as amber `cr:25` alongside active window quota.
    let raw_low = render_q(quota_map([
        ("gemini-5h", bucket_pct(0.80, 7_200)),
        ("gemini-weekly", bucket_pct(0.90, 300_000)),
        ("google_one_ai", bucket_credits(25, None)),
    ]));
    assert!(
        raw_low.contains("\x1b[38;5;220m5h 80%") && raw_low.contains("cr:25"),
        "raw_low: {raw_low:?}"
    );

    // 4) Exhausted 5h quota (0%) + 0 AI credits surfaces bold red `cr:0`.
    let raw_exhausted = render_q(quota_map([
        ("gemini-5h", bucket_pct(0.0, 3_600)),
        ("gemini-weekly", bucket_pct(0.90, 300_000)),
        ("google_one_ai", bucket_credits(0, None)),
    ]));
    assert!(
        raw_exhausted.contains("\x1b[1m\x1b[38;5;203m5h 0%") && raw_exhausted.contains("cr:0"),
        "raw_exhausted: {raw_exhausted:?}"
    );
}

#[test]
fn ascii_cache_read_uses_distinct_prefix_from_quota_reset() {
    let mut cfg = mono_cfg(&[WidgetId::CacheRead, WidgetId::Quota5h]);
    cfg.glyph_mode = GlyphMode::Ascii;
    let payload = StatuslinePayload {
        context_window: Some(ctx_usage(200, 800)),
        quota: Some(quota_map([("gemini-5h", bucket_pct(0.80, 3_600))])),
        ..Default::default()
    };
    assert_eq!(
        render_default(&payload, &cfg),
        "cr: 800 * 5h 80% r:1h\n",
        "ASCII CacheRead should use 'cr:' distinct from quota reset 'r:'"
    );
}
