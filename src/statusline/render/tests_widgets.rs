use super::*;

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
        render_single(
            WidgetId::State,
            &pending,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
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
        agent_state: Some("idle".to_string()),
        tool_confirmation_pending: Some(false),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::State,
            &not_pending,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "● READY\n"
    );
}

#[test]
fn vim_widget_renders_modes_trimming_and_smart_hide() {
    let empty_meta = ConversationMetrics::default();
    let render_vim = |mode: Option<&str>, smart_hide: bool| {
        let payload = StatuslinePayload {
            vim: mode.map(|m| VimInfo {
                mode: Some(m.to_string()),
            }),
            ..Default::default()
        };
        render_single(
            WidgetId::Vim,
            &payload,
            &empty_meta,
            GlyphMode::Unicode,
            smart_hide,
        )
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
    let empty_meta = ConversationMetrics::default();
    let active = StatuslinePayload {
        pending_input_count: Some(3),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Queue,
            &active,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "queue 3\n"
    );

    let zero = StatuslinePayload {
        pending_input_count: Some(0),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Queue,
            &zero,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        ""
    );
    assert_eq!(
        render_single(
            WidgetId::Queue,
            &StatuslinePayload::default(),
            &empty_meta,
            GlyphMode::Unicode,
            false
        ),
        "queue 0\n"
    );
}

#[test]
fn battle_widget_renders_status_arm_and_smart_hide() {
    let empty_meta = ConversationMetrics::default();
    let with_arm = StatuslinePayload {
        battle: Some(BattleInfo {
            status: Some("active".to_string()),
            focused_arm: Some(2),
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Battle,
            &with_arm,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "battle ACTIVE #2\n"
    );

    let no_arm = StatuslinePayload {
        battle: Some(BattleInfo {
            status: Some("tie".to_string()),
            focused_arm: None,
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Battle,
            &no_arm,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "battle TIE\n"
    );
    assert_eq!(
        render_single(
            WidgetId::Battle,
            &StatuslinePayload::default(),
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        ""
    );
    assert_eq!(
        render_single(
            WidgetId::Battle,
            &StatuslinePayload::default(),
            &empty_meta,
            GlyphMode::Unicode,
            false
        ),
        "battle off\n"
    );
}

#[test]
fn sandbox_widget_renders_allow_network_states() {
    let empty_meta = ConversationMetrics::default();
    let on_net = StatuslinePayload {
        sandbox: Some(SandboxInfo {
            enabled: Some(true),
            allow_network: Some(true),
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Sandbox,
            &on_net,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "sandbox ON+net\n"
    );

    let on_no_net = StatuslinePayload {
        sandbox: Some(SandboxInfo {
            enabled: Some(true),
            allow_network: Some(false),
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Sandbox,
            &on_no_net,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "sandbox ON\n"
    );

    let on_none_net = StatuslinePayload {
        sandbox: Some(SandboxInfo {
            enabled: Some(true),
            allow_network: None,
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Sandbox,
            &on_none_net,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        "sandbox ON\n"
    );

    let off_with_net = StatuslinePayload {
        sandbox: Some(SandboxInfo {
            enabled: Some(false),
            allow_network: Some(true),
        }),
        ..Default::default()
    };
    assert_eq!(
        render_single(
            WidgetId::Sandbox,
            &off_with_net,
            &empty_meta,
            GlyphMode::Unicode,
            true
        ),
        ""
    );
    assert_eq!(
        render_single(
            WidgetId::Sandbox,
            &off_with_net,
            &empty_meta,
            GlyphMode::Unicode,
            false
        ),
        "sandbox off\n"
    );
}

#[test]
fn version_widget_renders_payload_version_and_handles_missing_or_prefixed() {
    let empty_meta = ConversationMetrics::default();
    let payload: StatuslinePayload =
        serde_json::from_str(r#"{"agent_state":"idle","version":"1.5.11"}"#).unwrap();
    assert_eq!(
        render_single(
            WidgetId::Version,
            &payload,
            &empty_meta,
            GlyphMode::Unicode,
            true
        )
        .trim(),
        "v1.5.11"
    );

    let payload_prefixed: StatuslinePayload =
        serde_json::from_str(r#"{"agent_state":"idle","version":" v1.5.11 "}"#).unwrap();
    assert_eq!(
        render_single(
            WidgetId::Version,
            &payload_prefixed,
            &empty_meta,
            GlyphMode::Unicode,
            true
        )
        .trim(),
        "v1.5.11"
    );

    let payload_empty: StatuslinePayload =
        serde_json::from_str(r#"{"agent_state":"idle","version":"  "}"#).unwrap();
    assert_eq!(
        render_single(
            WidgetId::Version,
            &payload_empty,
            &empty_meta,
            GlyphMode::Unicode,
            false
        )
        .trim(),
        ""
    );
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

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Title,
        WidgetId::Account,
        WidgetId::Subagents,
    ]];
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = true;

    let rendered = render_mono(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
    );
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
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.bar_length = 8;
    cfg.rows = vec![vec![WidgetId::CtxBar, WidgetId::Cost]];

    let mut payload = base_compaction_payload(40);
    payload.cost = Some(CostInfo {
        total_usd: Some(0.42),
        subagent_usd: Some(0.12),
        estimated: Some(true),
    });
    let meta = ConversationMetrics {
        max_context_tokens: Some(512_000),
        ..Default::default()
    };

    // Uncompacted: "ctx ████···· 50.0% (256K/512K) · ~$0.42 (sub $0.12)" (51 cols)
    // After CostStripSuffix: "ctx ████···· 50.0% (256K/512K) · ~$0.42" (39 cols)
    let out = render_mono(&payload, &meta, &GitInfo::default(), &cfg);
    assert!(
        out.contains("ctx ████···· 50.0% (256K/512K)"),
        "out: {out:?}"
    );
    assert!(out.contains("~$0.42"), "out: {out:?}");
    assert!(!out.contains("sub $0.12"), "out: {out:?}");
    assert!(visible_line_width(&out) <= 40, "out: {out:?}");
}

#[test]
fn subagents_label_drops_before_quota_reset_timer() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Quota5h, WidgetId::Subagents]];

    let quota = BTreeMap::from([(
        "gemini-5h".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.84),
            reset_in_seconds: Some(9_900),
            ..Default::default()
        },
    )]);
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
        let mut out = Vec::new();
        write_statusline_with(
            &payload,
            &ConversationMetrics::default(),
            &GitInfo::default(),
            &RenderExtras::default(),
            0,
            &cfg,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    // Full (42 cols): "5h 84% ↻2h45m · sub 1 (Codebase Researcher)"
    // SubagentsDropLabel runs before QuotaStripReset (21 cols):
    assert_eq!(render_at(22), "5h 84% ↻2h45m · sub 1\n");
    // QuotaStripReset drops ↻2h45m when narrower (14 cols):
    assert_eq!(render_at(15), "5h 84% · sub 1\n");
}

#[test]
fn cache_hit_outlives_directory_on_narrow_row() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Directory,
        WidgetId::CacheHit,
    ]];

    let payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/work/agy-statusline".to_string()),
            project_dir: None,
        }),
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(200),
                output_tokens: None,
                cache_read_input_tokens: Some(800),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        terminal_width: Some(25),
        ..Default::default()
    };

    // Full: "● READY · ⌂ agy-statusline · ◈ cache 80.0%" (42 cols).
    // Even though CacheHit is rightmost, Directory (p2) drops before CacheHit (p3).
    let out = render_mono(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
    );
    assert_eq!(out, "● READY · ◈ cache 80.0%\n");
}

#[test]
fn preset_full_fits_realistic_session_uncompacted_at_120_cols() {
    let cfg = LayoutConfig::preset_full();
    let mut payload = base_compaction_payload(120);
    payload.version = Some("1.5.16".to_string());
    let meta = ConversationMetrics {
        speed: Some(82.0),
        max_context_tokens: Some(512_000),
        ..Default::default()
    };
    let git = GitInfo {
        branch: Some("feat/ui".to_string()),
        added: 12,
        deleted: 3,
        ..Default::default()
    };

    let mut out = Vec::new();
    write_statusline(&payload, &meta, &git, &cfg, &mut out).unwrap();
    let plain = strip_ansi_escapes::strip_str(String::from_utf8(out).unwrap());
    let mut lines = plain.lines();
    let row1 = lines.next().unwrap();
    let row2 = lines.next().unwrap();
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
    assert!(
        row2.contains("ctx ████···· 50.0% (256K/512K)"),
        "row2: {row2:?}"
    );
    assert!(row2.contains("cache 78.1%"), "row2: {row2:?}");
    assert!(row2.contains("82 tok/s"), "row2: {row2:?}");
    assert!(row2.contains("~$0.42"), "row2: {row2:?}");
    assert!(row2.contains("5h 84% ↻3h10m"), "row2: {row2:?}");
    assert!(row2.contains("7d 92% ↻5d"), "row2: {row2:?}");
}

#[test]
fn renders_burn_rate_eta_credit_severity_retry_anomaly_and_cache_hit_warnings() {
    use crate::agy::db::RetryAnomalySummary;
    use crate::agy::protobuf::RetryStatusClass;
    use crate::agy::quota::BucketHistory;

    // 1) Burn-rate ETA suffix vs linear pace_behind vs responsive QuotaStripReset.
    let t0 = 1_700_000_000u64;
    let mut hist = BucketHistory::default();
    hist.record_sample(t0, 0.80, Some((t0 + 18_000) as i64));
    hist.record_sample(t0 + 3_600, 0.60, Some((t0 + 18_000) as i64));
    let history = BTreeMap::from([("gemini-5h".to_string(), hist)]);

    let quota = BTreeMap::from([
        (
            "gemini-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.60),
                reset_in_seconds: Some(14_400),
                ..Default::default()
            },
        ),
        (
            "gemini-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.25),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        ),
    ]);
    let payload = StatuslinePayload {
        model: Some(ModelInfo {
            id: Some("gemini-4".to_string()),
            ..Default::default()
        }),
        quota: Some(quota),
        terminal_width: Some(80),
        ..Default::default()
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Default;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.no_color = false;
    cfg.responsive = true;
    cfg.rows = vec![vec![WidgetId::Quota5h, WidgetId::QuotaWeekly]];
    let extras = RenderExtras {
        quota_history: Some(&history),
        ..Default::default()
    };
    let mut out = Vec::new();
    write_statusline_with(
        &payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &extras,
        t0 + 3_600,
        &cfg,
        &mut out,
    )
    .unwrap();
    let raw = String::from_utf8(out).unwrap();
    let plain = strip_ansi_escapes::strip_str(&raw);
    assert!(plain.contains("5h 60% ↻4h !3h"), "plain: {plain:?}");
    assert!(plain.contains("7d 25% ↻1d"), "plain: {plain:?}");
    assert!(!plain.contains("7d 25% ↻1d !"), "plain: {plain:?}");
    // Exhausting quota uses bold warn (ANSI 1 + 220); ordinary <= 30% uses non-bold warn.
    assert!(
        raw.contains("\x1b[1m\x1b[38;5;220m5h 60% ↻4h !3h"),
        "raw: {raw:?}"
    );

    // Narrow terminal strips reset + ETA cleanly via QuotaStripReset.
    let mut narrow_payload = payload.clone();
    narrow_payload.terminal_width = Some(18);
    let mut out_narrow = Vec::new();
    write_statusline_with(
        &narrow_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &extras,
        t0 + 3_600,
        &cfg,
        &mut out_narrow,
    )
    .unwrap();
    let plain_narrow = strip_ansi_escapes::strip_str(String::from_utf8(out_narrow).unwrap());
    assert_eq!(plain_narrow, "5h 60% · 7d 25%\n");

    // 2) CreditSeverity (Low -> ctx_warn 220, Critical -> bold ctx_crit 203) & standalone fallback.
    let low_credit_payload = StatuslinePayload {
        quota: Some(BTreeMap::from([(
            "google_one_ai".to_string(),
            QuotaBucket {
                remaining_amount: Some(25),
                ..Default::default()
            },
        )])),
        ..Default::default()
    };
    let mut out_low = Vec::new();
    write_statusline(
        &low_credit_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_low,
    )
    .unwrap();
    let raw_low = String::from_utf8(out_low).unwrap();
    assert!(
        raw_low.contains("\x1b[38;5;220mcredits 25"),
        "raw_low: {raw_low:?}"
    );
    assert!(!raw_low.contains("7d --"), "raw_low: {raw_low:?}");

    let crit_credit_payload = StatuslinePayload {
        quota: Some(BTreeMap::from([(
            "google_one_ai".to_string(),
            QuotaBucket {
                remaining_amount: Some(0),
                ..Default::default()
            },
        )])),
        ..Default::default()
    };
    let mut out_crit = Vec::new();
    write_statusline(
        &crit_credit_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_crit,
    )
    .unwrap();
    let raw_crit = String::from_utf8(out_crit).unwrap();
    assert!(
        raw_crit.contains("\x1b[1m\x1b[38;5;203mcredits 0"),
        "raw_crit: {raw_crit:?}"
    );

    // 3) Speed retry anomaly badge (! 429×2 / ! 503) and responsive SpeedStripRetry fallback.
    let mut spd_cfg = LayoutConfig::preset_minimal();
    spd_cfg.theme = ThemeStyle::Default;
    spd_cfg.glyph_mode = GlyphMode::Unicode;
    spd_cfg.no_color = false;
    spd_cfg.responsive = true;
    spd_cfg.rows = vec![vec![WidgetId::Speed]];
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
    let mut out_429 = Vec::new();
    write_statusline(
        &StatuslinePayload {
            terminal_width: Some(80),
            ..Default::default()
        },
        &meta_429,
        &GitInfo::default(),
        &spd_cfg,
        &mut out_429,
    )
    .unwrap();
    let raw_429 = String::from_utf8(out_429).unwrap();
    assert!(
        raw_429.contains("\x1b[1m\x1b[38;5;203m⚡ 64 tok/s ! 429×2"),
        "raw_429: {raw_429:?}"
    );

    // Narrow terminal strips `! 429×2` cleanly via SpeedStripRetry.
    let mut out_429_narrow = Vec::new();
    write_statusline(
        &StatuslinePayload {
            terminal_width: Some(12),
            ..Default::default()
        },
        &meta_429,
        &GitInfo::default(),
        &spd_cfg,
        &mut out_429_narrow,
    )
    .unwrap();
    let plain_429_narrow =
        strip_ansi_escapes::strip_str(String::from_utf8(out_429_narrow).unwrap());
    assert_eq!(plain_429_narrow, "⚡ 64 tok/s\n");

    // 4) CacheHit semantic warning color only on non-trivial context (>= 10_000 tokens).
    let mut cache_cfg = LayoutConfig::preset_minimal();
    cache_cfg.theme = ThemeStyle::Default;
    cache_cfg.no_color = false;
    cache_cfg.responsive = false;
    cache_cfg.rows = vec![vec![WidgetId::CacheHit]];

    let small_low = StatuslinePayload {
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(1_800),
                cache_read_input_tokens: Some(200),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut out_small = Vec::new();
    write_statusline(
        &small_low,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cache_cfg,
        &mut out_small,
    )
    .unwrap();
    let raw_small = String::from_utf8(out_small).unwrap();
    assert!(
        raw_small.contains("\x1b[38;5;111m◈ cache 10.0%"),
        "raw_small: {raw_small:?}"
    );

    let large_warn = StatuslinePayload {
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(32_500),
                cache_read_input_tokens: Some(17_500),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut out_warn = Vec::new();
    write_statusline(
        &large_warn,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cache_cfg,
        &mut out_warn,
    )
    .unwrap();
    let raw_warn = String::from_utf8(out_warn).unwrap();
    assert!(
        raw_warn.contains("\x1b[38;5;220m◈ cache 35.0%"),
        "raw_warn: {raw_warn:?}"
    );

    let large_crit = StatuslinePayload {
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(45_000),
                cache_read_input_tokens: Some(5_000),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut out_cache_crit = Vec::new();
    write_statusline(
        &large_crit,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cache_cfg,
        &mut out_cache_crit,
    )
    .unwrap();
    let raw_cache_crit = String::from_utf8(out_cache_crit).unwrap();
    assert!(
        raw_cache_crit.contains("\x1b[1m\x1b[38;5;203m◈ cache 10.0%"),
        "raw_cache_crit: {raw_cache_crit:?}"
    );
}

#[test]
fn renders_custom_orchestrator_variants_and_compaction() {
    use crate::agy::db::OrchestratorPhase;
    use crate::statusline::{ModelEffort, ResolvedModel};

    let orch_placeholder = || {
        Some(ModelInfo {
            id: Some("gemini-pro-orchestrator-neon".to_string()),
            display_name: Some("Orchestrator (Neon)".to_string()),
            effort: None,
        })
    };

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.rows = vec![vec![WidgetId::Model]];
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.no_color = true;
    cfg.responsive = false;

    let render_orch = |payload: &StatuslinePayload,
                       resolved: Option<&ResolvedModel>,
                       layout: &LayoutConfig|
     -> String {
        let mut out = Vec::new();
        write_statusline_with(
            payload,
            &ConversationMetrics::default(),
            &GitInfo::default(),
            &RenderExtras {
                resolved_model: resolved,
                ..Default::default()
            },
            0,
            layout,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    // 1) Active Planner + ModelAbbreviate + ModelDropEffort compaction.
    let planner_model = ResolvedModel {
        phase: Some(OrchestratorPhase::Planner),
        display_name: Some("Gemini 4 Carbon".to_string()),
        effort: Some(ModelEffort::Separate("high".to_string())),
        quota_id: None,
    };
    let wide_payload = StatuslinePayload {
        model: orch_placeholder(),
        terminal_width: Some(30),
        ..Default::default()
    };
    assert_eq!(
        render_orch(&wide_payload, Some(&planner_model), &cfg),
        "Orch·P · Gemini 4 Carbon · high\n"
    );
    let mut ascii_cfg = cfg.clone();
    ascii_cfg.glyph_mode = GlyphMode::Ascii;
    assert_eq!(
        render_orch(&wide_payload, Some(&planner_model), &ascii_cfg),
        "Orch-P / Gemini 4 Carbon / high\n"
    );
    let mut resp_cfg = cfg.clone();
    resp_cfg.responsive = true;
    assert_eq!(
        render_orch(&wide_payload, Some(&planner_model), &resp_cfg),
        "Orch·P · G4 Carbon · high\n"
    );
    let drop_effort_payload = StatuslinePayload {
        model: orch_placeholder(),
        terminal_width: Some(18),
        ..Default::default()
    };
    assert_eq!(
        render_orch(&drop_effort_payload, Some(&planner_model), &resp_cfg),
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
        render_orch(&wide_payload, Some(&executor_model), &cfg),
        "Orch·E · Claude Sonnet 5.5 · medium\n"
    );
    assert_eq!(
        render_orch(&wide_payload, Some(&executor_model), &ascii_cfg),
        "Orch-E / Claude Sonnet 5.5 / medium\n"
    );
    assert_eq!(
        render_orch(&wide_payload, Some(&executor_model), &resp_cfg),
        "Orch·E · CSonnet 5.5 · med\n"
    );

    // 3) Embedded parenthetical effort compacts consistently with separate `effort` under narrow cols.
    let embedded_narrow = StatuslinePayload {
        model: Some(ModelInfo {
            id: Some("gemini-4-carbon".to_string()),
            display_name: Some("Gemini 4 Carbon (High)".to_string()),
            effort: None,
        }),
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
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Default;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.no_color = false;
    cfg.smart_hide = true;
    cfg.rows = vec![vec![WidgetId::Quota5h, WidgetId::QuotaWeekly]];

    // 1) Active 5h + 7d quota with 0 AI credits: no `cr:0` suffix, stays green (ctx_ok 78).
    let healthy_payload = StatuslinePayload {
        model: Some(ModelInfo {
            id: Some("gemini-4-carbon".to_string()),
            display_name: Some("Gemini 4 Carbon".to_string()),
            effort: None,
        }),
        quota: Some(BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(300_000),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(0),
                    ..Default::default()
                },
            ),
        ])),
        ..Default::default()
    };
    let mut out_healthy = Vec::new();
    write_statusline(
        &healthy_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_healthy,
    )
    .unwrap();
    let raw_healthy = String::from_utf8(out_healthy).unwrap();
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
    let short_only_payload = StatuslinePayload {
        quota: Some(BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(0),
                    ..Default::default()
                },
            ),
        ])),
        ..healthy_payload.clone()
    };
    let mut out_short = Vec::new();
    write_statusline(
        &short_only_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_short,
    )
    .unwrap();
    let plain_short = strip_ansi_escapes::strip_str(String::from_utf8(out_short).unwrap());
    assert!(
        !plain_short.contains("credits"),
        "plain_short: {plain_short:?}"
    );
    assert!(
        !plain_short.contains("cr:0"),
        "plain_short: {plain_short:?}"
    );

    // 3) Positive low credits (25) still surface as amber `cr:25` alongside active window quota.
    let low_credit_payload = StatuslinePayload {
        quota: Some(BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(300_000),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(25),
                    ..Default::default()
                },
            ),
        ])),
        ..healthy_payload.clone()
    };
    let mut out_low = Vec::new();
    write_statusline(
        &low_credit_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_low,
    )
    .unwrap();
    let raw_low = String::from_utf8(out_low).unwrap();
    assert!(
        raw_low.contains("\x1b[38;5;220m5h 80%") && raw_low.contains("cr:25"),
        "raw_low: {raw_low:?}"
    );

    // 4) Exhausted 5h quota (0%) + 0 AI credits surfaces bold red `cr:0`.
    let exhausted_payload = StatuslinePayload {
        quota: Some(BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.0),
                    reset_in_seconds: Some(3_600),
                    ..Default::default()
                },
            ),
            (
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(300_000),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(0),
                    ..Default::default()
                },
            ),
        ])),
        ..healthy_payload
    };
    let mut out_exhausted = Vec::new();
    write_statusline(
        &exhausted_payload,
        &ConversationMetrics::default(),
        &GitInfo::default(),
        &cfg,
        &mut out_exhausted,
    )
    .unwrap();
    let raw_exhausted = String::from_utf8(out_exhausted).unwrap();
    assert!(
        raw_exhausted.contains("\x1b[1m\x1b[38;5;203m5h 0%") && raw_exhausted.contains("cr:0"),
        "raw_exhausted: {raw_exhausted:?}"
    );
}

#[test]
fn ascii_cache_read_uses_distinct_prefix_from_quota_reset() {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.rows = vec![vec![WidgetId::CacheRead, WidgetId::Quota5h]];

    let payload = StatuslinePayload {
        context_window: Some(ContextWindow {
            current_usage: Some(CurrentUsage {
                input_tokens: Some(200),
                cache_read_input_tokens: Some(800),
                ..Default::default()
            }),
            ..Default::default()
        }),
        quota: Some(BTreeMap::from([(
            "gemini-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.80),
                reset_in_seconds: Some(3_600),
                ..Default::default()
            },
        )])),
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
    .expect("rendering ASCII cache_read and quota_5h should succeed");
    let text = String::from_utf8(out).expect("statusline output should be UTF-8");
    assert_eq!(
        text, "cr: 800 * 5h 80% r:1h\n",
        "ASCII CacheRead should use 'cr:' distinct from quota reset 'r:'"
    );
}
