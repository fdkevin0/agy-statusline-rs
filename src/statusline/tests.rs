use super::*;

struct StubReader(Option<f64>);
impl ConversationReader for StubReader {
    fn conversation_metrics(&self, _id: &str) -> ConversationMetrics {
        ConversationMetrics {
            speed: self.0,
            median_speed: self.0,
            last_turn_speed: self.0,
            ..Default::default()
        }
    }
}

struct NoopGit;
impl GitProbe for NoopGit {
    fn probe(&self, _dir: &Path, _include_diff: bool) -> GitInfo {
        GitInfo::default()
    }
}

#[test]
fn empty_and_invalid_json_degrades_gracefully() {
    let mut cfg = LayoutConfig::preset_addon();
    cfg.theme = crate::config::layout::ThemeStyle::Mono;
    let git = NoopGit;

    let reader_none = StubReader(None);
    let mut out = Vec::new();
    process_statusline(
        "",
        &StatuslineRuntime::minimal(&reader_none, &git),
        &cfg,
        &mut out,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "◈ cache -- ⚡ --\n");

    let reader_some = StubReader(Some(100.0));
    let mut out2 = Vec::new();
    process_statusline(
        "{bad json",
        &StatuslineRuntime::minimal(&reader_some, &git),
        &cfg,
        &mut out2,
    )
    .unwrap();
    assert_eq!(String::from_utf8(out2).unwrap(), "◈ cache -- ⚡ --\n");
}

#[test]
fn parses_negative_reset_credit_bucket_disabled_and_subagent_status() {
    let json = r#"{
        "subagents": [
            {"name": "worker-1", "status": "running"},
            {"name": "worker-2", "status": "completed"},
            {"name": "legacy-worker"}
        ],
        "quota": {
            "pool-5h": {
                "remaining_amount": 420,
                "reset_in_seconds": -15,
                "disabled": false
            },
            "pool-7d": {
                "remaining_fraction": 0.10,
                "disabled": true
            }
        }
    }"#;
    let payload: StatuslinePayload = serde_json::from_str(json).unwrap();
    assert_eq!(subagent_count(&payload), 2);

    let quota = payload.quota.unwrap();
    assert_eq!(quota["pool-5h"].remaining_amount, Some(420));
    assert_eq!(quota["pool-5h"].reset_in_seconds, Some(-15));
    assert_eq!(quota["pool-5h"].disabled, Some(false));
    assert_eq!(quota["pool-7d"].disabled, Some(true));
}

#[test]
fn skips_git_probe_for_explicit_non_git_vcs() {
    use std::cell::Cell;

    struct CountingGit<'a>(&'a Cell<usize>);
    impl GitProbe for CountingGit<'_> {
        fn probe(&self, _dir: &Path, _include_diff: bool) -> GitInfo {
            self.0.set(self.0.get() + 1);
            GitInfo {
                branch: Some("unexpected-git".to_string()),
                ..Default::default()
            }
        }
    }

    let calls = Cell::new(0usize);
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = crate::config::layout::ThemeStyle::Mono;
    cfg.show_git_diff = true;
    cfg.rows = vec![vec![WidgetId::Vcs, WidgetId::Worktree]];
    let reader = StubReader(None);
    let git = CountingGit(&calls);
    let runtime = StatuslineRuntime::minimal(&reader, &git);

    let hg_json = r#"{
        "cwd": "/tmp/hg-repo",
        "vcs": {"type": "hg", "branch": "default"}
    }"#;
    let mut out = Vec::new();
    process_statusline(hg_json, &runtime, &cfg, &mut out).unwrap();
    assert_eq!(calls.get(), 0);

    let citc_json = r#"{
        "cwd": "/tmp/citc-ws",
        "vcs": {"type": "citc", "client": "my-client"}
    }"#;
    out.clear();
    process_statusline(citc_json, &runtime, &cfg, &mut out).unwrap();
    assert_eq!(calls.get(), 0);

    // Explicit "git" still probes.
    let git_json = r#"{
        "cwd": "/tmp/git-repo",
        "vcs": {"type": "git"}
    }"#;
    out.clear();
    process_statusline(git_json, &runtime, &cfg, &mut out).unwrap();
    assert_eq!(calls.get(), 1);
}

#[test]
fn skips_conversation_metrics_read_when_no_sqlite_widget_active() {
    use std::cell::Cell;

    struct CountingReader<'a>(&'a Cell<usize>);
    impl ConversationReader for CountingReader<'_> {
        fn conversation_metrics(&self, _id: &str) -> ConversationMetrics {
            self.0.set(self.0.get() + 1);
            ConversationMetrics {
                speed: Some(75.0),
                ..Default::default()
            }
        }
    }

    let calls = Cell::new(0usize);
    let reader = CountingReader(&calls);
    let git = NoopGit;
    let runtime = StatuslineRuntime::minimal(&reader, &git);
    let json = r#"{
        "agent_state": "idle",
        "conversation_id": "8d0371e1-5a05-423b-a8bc-ed75995f9a8b"
    }"#;

    let mut cfg_no_db = LayoutConfig::preset_minimal();
    cfg_no_db.rows = vec![vec![WidgetId::State, WidgetId::Model]];
    let mut out = Vec::new();
    process_statusline(json, &runtime, &cfg_no_db, &mut out).unwrap();
    assert_eq!(calls.get(), 0);

    let mut cfg_with_speed = LayoutConfig::preset_minimal();
    cfg_with_speed.rows = vec![vec![WidgetId::State, WidgetId::Speed]];
    out.clear();
    process_statusline(json, &runtime, &cfg_with_speed, &mut out).unwrap();
    assert_eq!(calls.get(), 1);
}

#[test]
fn project_display_name_trims_whitespace_only_candidates() {
    let p1: StatuslinePayload = serde_json::from_str(
        r#"{
            "workspace": {"project_dir": "   ", "current_dir": " /tmp/active-dir "},
            "cwd": "/tmp/fallback-cwd"
        }"#,
    )
    .unwrap();
    assert_eq!(project_display_name(&p1), Some("active-dir"));

    let p2: StatuslinePayload = serde_json::from_str(
        r#"{
            "workspace": {"project_dir": "\t ", "current_dir": "   "},
            "cwd": " /tmp/fallback-cwd "
        }"#,
    )
    .unwrap();
    assert_eq!(project_display_name(&p2), Some("fallback-cwd"));

    let p3: StatuslinePayload =
        serde_json::from_str(r#"{"workspace": {"project_dir": "  "}, "cwd": "  "}"#).unwrap();
    assert_eq!(project_display_name(&p3), None);
}

#[test]
fn active_working_dir_trims_whitespace_only_candidates() {
    let p1: StatuslinePayload = serde_json::from_str(
        r#"{
            "workspace": {"current_dir": "   ", "project_dir": " /tmp/proj-dir "},
            "cwd": "/tmp/fallback-cwd"
        }"#,
    )
    .unwrap();
    assert_eq!(active_working_dir(&p1), Some("/tmp/proj-dir"));

    let p2: StatuslinePayload = serde_json::from_str(
        r#"{
            "workspace": {"current_dir": "\t ", "project_dir": "   "},
            "cwd": " /tmp/fallback-cwd "
        }"#,
    )
    .unwrap();
    assert_eq!(active_working_dir(&p2), Some("/tmp/fallback-cwd"));

    let p3: StatuslinePayload =
        serde_json::from_str(r#"{"workspace": {"current_dir": "  "}, "cwd": "  "}"#).unwrap();
    assert_eq!(active_working_dir(&p3), None);
}

#[test]
fn negative_payload_cost_triggers_fallback_estimation() {
    let dir = tempfile::tempdir().unwrap();
    let conv_dir = dir.path().join("conversations");
    std::fs::create_dir_all(&conv_dir).unwrap();
    let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    let conn = rusqlite::Connection::open(conv_dir.join(format!("{uuid}.db"))).unwrap();
    conn.execute(
        "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
        [],
    )
    .unwrap();
    let blob = crate::agy::protobuf::encode_gen_blob(crate::agy::protobuf::GenBlobSpec {
        output_tok: 100,
        model_cost: Some(0.25),
        ..Default::default()
    });
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
        [blob],
    )
    .unwrap();
    drop(conn);

    let git = NoopGit;
    let pricing = PricingCatalog::default();
    let runtime = StatuslineRuntime {
        conversations: ConversationSource::LocalDir(dir.path()),
        git_probe: &git,
        cache_dir: None,
        pricing: PricingSource::Catalog(&pricing),
        now_unix_secs: 0,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = crate::config::layout::ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Cost]];

    let json =
        format!(r#"{{"conversation_id":"{uuid}","cost":{{"total_usd":-1.0,"estimated":false}}}}"#);
    let mut out = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "~$0.25\n");
}

fn seed_gen_turn_db(
    cli_dir: &Path,
    uuid: &str,
    idx: i64,
    spec: crate::agy::protobuf::GenBlobSpec<'_>,
) -> std::path::PathBuf {
    let db_path = cli_dir.join("conversations").join(format!("{uuid}.db"));
    std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
        rusqlite::params![idx, crate::agy::protobuf::encode_gen_blob(spec)],
    )
    .unwrap();
    db_path
}

fn bump_mtime(path: &Path, secs: u64) {
    let meta = std::fs::metadata(path).unwrap();
    let mtime = meta.modified().unwrap();
    let file = if meta.is_dir() {
        std::fs::File::open(path).unwrap()
    } else {
        std::fs::File::options().write(true).open(path).unwrap()
    };
    file.set_modified(mtime + std::time::Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn conversation_cost_cache_hits_skip_pricing_parse_and_invalidate_on_all_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join("cli");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();

    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";
    let child2 = "33333333-3333-4333-8333-333333333333";

    let pricing_path = cache_dir.join("models_dev_pricing.json");
    std::fs::write(
        &pricing_path,
        r#"{"fetched_at":1700000000,"models":{"gemini-4-carbon":{"input_per_mtok":2.0,"output_per_mtok":0.0}}}"#,
    )
    .unwrap();

    let parent_db = seed_gen_turn_db(
        &cli_dir,
        parent,
        1,
        crate::agy::protobuf::GenBlobSpec {
            resp_model: Some("gemini-4-carbon"),
            input_tok: 1_000_000,
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        },
    );
    let child_db = seed_gen_turn_db(
        &cli_dir,
        child,
        1,
        crate::agy::protobuf::GenBlobSpec {
            resp_model: Some("gemini-4-carbon"),
            input_tok: 1_000_000,
            ..Default::default()
        },
    );
    let summaries_path = cli_dir.join("conversation_summaries.db");
    let summaries = rusqlite::Connection::open(&summaries_path).unwrap();
    summaries
        .execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER
            )",
            [],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [child, parent],
        )
        .unwrap();
    drop(summaries);

    let git = NoopGit;
    let runtime = StatuslineRuntime {
        conversations: ConversationSource::LocalDir(&cli_dir),
        git_probe: &git,
        cache_dir: Some(&cache_dir),
        pricing: PricingSource::Effective(SyncMode::Offline),
        now_unix_secs: 1_700_000_000,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = crate::config::layout::ThemeStyle::Mono;
    cfg.rows = vec![vec![WidgetId::Speed, WidgetId::Cost]];
    let json = format!(r#"{{"conversation_id":"{parent}"}}"#);

    // Run 1: cache miss populates cost_<uuid>.pb ($2 parent + $2 child = $4, sub $2).
    let mut out = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out).unwrap();
    let text1 = String::from_utf8(out).unwrap();
    assert!(text1.contains("50 tok/s"), "run 1: {text1:?}");
    assert!(text1.contains("~$4.00 (sub $2.00)"), "run 1: {text1:?}");
    assert!(cache_dir.join(format!("cost_{parent}.pb")).exists());

    // Cache hit skips parsing models_dev_pricing.json: corrupt bytes with identical length and
    // preserved mtime still serve the cached cost without parsing JSON.
    let pricing_meta = std::fs::metadata(&pricing_path).unwrap();
    let pricing_mtime = pricing_meta.modified().unwrap();
    std::fs::write(&pricing_path, vec![b'!'; pricing_meta.len() as usize]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&pricing_path)
        .unwrap()
        .set_modified(pricing_mtime)
        .unwrap();
    let mut out_hit = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out_hit).unwrap();
    let text_hit = String::from_utf8(out_hit).unwrap();
    assert!(text_hit.contains("50 tok/s"), "cache hit: {text_hit:?}");
    assert!(
        text_hit.contains("~$4.00 (sub $2.00)"),
        "cache hit: {text_hit:?}"
    );

    // (d) Pricing file change invalidates cache ($3.50 parent + $3.50 child = $7.00).
    std::fs::write(
        &pricing_path,
        r#"{"fetched_at":1700000001,"models":{"gemini-4-carbon":{"input_per_mtok":3.5,"output_per_mtok":0.0}}}"#,
    )
    .unwrap();
    bump_mtime(&pricing_path, 2);
    let mut out_pricing = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out_pricing).unwrap();
    let text_pricing = String::from_utf8(out_pricing).unwrap();
    assert!(
        text_pricing.contains("~$7.00 (sub $3.50)"),
        "pricing invalidation: {text_pricing:?}"
    );

    // (a) Parent DB change invalidates cache ($7.00 parent + $3.50 child = $10.50).
    seed_gen_turn_db(
        &cli_dir,
        parent,
        2,
        crate::agy::protobuf::GenBlobSpec {
            resp_model: Some("gemini-4-carbon"),
            input_tok: 1_000_000,
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        },
    );
    bump_mtime(&parent_db, 2);
    let mut out_parent = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out_parent).unwrap();
    let text_parent = String::from_utf8(out_parent).unwrap();
    assert!(
        text_parent.contains("~$10.50 (sub $3.50)"),
        "parent invalidation: {text_parent:?}"
    );

    // (c) Descendant subagent DB change invalidates cache while parent & summaries are untouched.
    seed_gen_turn_db(
        &cli_dir,
        child,
        2,
        crate::agy::protobuf::GenBlobSpec {
            resp_model: Some("gemini-4-carbon"),
            input_tok: 1_000_000,
            ..Default::default()
        },
    );
    bump_mtime(&child_db, 2);
    let mut out_child = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out_child).unwrap();
    let text_child = String::from_utf8(out_child).unwrap();
    assert!(
        text_child.contains("~$14.00 (sub $7.00)"),
        "descendant invalidation: {text_child:?}"
    );

    // (b) conversation_summaries.db change invalidates cache while parent & first child are untouched.
    seed_gen_turn_db(
        &cli_dir,
        child2,
        1,
        crate::agy::protobuf::GenBlobSpec {
            resp_model: Some("gemini-4-carbon"),
            input_tok: 1_000_000,
            ..Default::default()
        },
    );
    let summaries2 = rusqlite::Connection::open(&summaries_path).unwrap();
    summaries2
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [child2, parent],
        )
        .unwrap();
    drop(summaries2);
    bump_mtime(&cli_dir.join("conversations"), 2);
    bump_mtime(&summaries_path, 2);
    let mut out_summaries = Vec::new();
    process_statusline(&json, &runtime, &cfg, &mut out_summaries).unwrap();
    let text_summaries = String::from_utf8(out_summaries).unwrap();
    assert!(
        text_summaries.contains("~$17.50 (sub $10.50)"),
        "summaries invalidation: {text_summaries:?}"
    );
}

#[test]
fn quota_snapshot_persists_burn_rate_falls_back_when_empty_and_enriches_ultra_tier() {
    use crate::agy::quota::BucketHistory;
    use crate::config::layout::{GlyphMode, ThemeStyle};

    let cache = tempfile::tempdir().unwrap();
    let t0 = 1_700_000_000u64;
    // Seed a Hub RPC snapshot with Ultra 20x, low AI credits, one active bucket, and one expired bucket.
    let mut hist = BucketHistory::default();
    hist.record_sample(t0, 0.80, Some((t0 + 18_000) as i64));
    let seeded = QuotaSnapshot {
        updated_at: t0,
        source: QuotaSource::HubRpc,
        plan_tier: Some("Ultra".to_string()),
        ultra_tier_label: Some("20x".to_string()),
        email: Some("dev@example.com".to_string()),
        ai_credits: Some(30),
        quota: BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(18_000),
                    ..Default::default()
                },
            ),
            (
                "3p-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.10),
                    reset_time: Some("2020-01-01T00:00:00Z".to_string()),
                    ..Default::default()
                },
            ),
        ]),
        history: BTreeMap::from([("gemini-5h".to_string(), hist)]),
    };
    save_quota_snapshot(cache.path(), &seeded).unwrap();

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![vec![
        WidgetId::Plan,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]];
    let reader = StubReader(None);
    let git = NoopGit;

    // Tick 1: empty quota payload (10 min after Hub RPC) -> falls back to fresh snapshot,
    // enriches "Pro" -> "Ultra 20x", adjusts reset countdown, skips expired 3p-5h, surfaces credits.
    let rt1 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 600,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let idle_json =
        r#"{"plan_tier":"Pro","email":"dev@example.com","model":{"id":"gemini-4"},"quota":{}}"#;
    let mut out1 = Vec::new();
    process_statusline(idle_json, &rt1, &cfg, &mut out1).unwrap();
    let text1 = String::from_utf8(out1).unwrap();
    assert!(text1.contains("Ultra 20x"), "text1: {text1:?}");
    assert!(text1.contains("5h 80% r:4h50m"), "text1: {text1:?}");
    assert!(text1.contains("credits 30"), "text1: {text1:?}");
    assert!(!text1.contains("3p 5h"), "expired bucket leaked: {text1:?}");

    // Tick 2: stdin observation 1h later at 60% remaining (20%/hr burn rate -> 3h ETA < 4h reset).
    let rt2 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 3_600,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let active_json = r#"{
        "plan_tier":"Pro",
        "email":"dev@example.com",
        "model":{"id":"gemini-4"},
        "quota":{"gemini-5h":{"remaining_fraction":0.60,"reset_in_seconds":14400}}
    }"#;
    let mut out2 = Vec::new();
    process_statusline(active_json, &rt2, &cfg, &mut out2).unwrap();
    let text2 = String::from_utf8(out2).unwrap();
    assert!(text2.contains("Ultra 20x"), "text2: {text2:?}");
    assert!(text2.contains("5h 60% r:4h !3h"), "text2: {text2:?}");

    let persisted = load_quota_snapshot(cache.path()).unwrap().unwrap();
    assert_eq!(persisted.source, QuotaSource::Stdin);
    assert_eq!(persisted.display_plan_tier().as_deref(), Some("Ultra 20x"));
    assert_eq!(persisted.history["gemini-5h"].samples.len(), 2);

    // Tick 3: > 6h later with empty quota -> stale fallback is skipped cleanly.
    let rt3 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 3_600 + MAX_QUOTA_FALLBACK_AGE_SECS + 60,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let empty_json = r#"{"email":"dev@example.com","model":{"id":"gemini-4"}}"#;
    let mut out3 = Vec::new();
    process_statusline(empty_json, &rt3, &cfg, &mut out3).unwrap();
    let text3 = String::from_utf8(out3).unwrap();
    assert!(!text3.contains("5h 60%"), "stale quota leaked: {text3:?}");
}

#[test]
fn orchestrator_placeholder_and_live_role_resolution() {
    // Concrete display_name must override wrapper ID (bug #2).
    let concrete_with_wrapper_id = ModelInfo {
        id: Some("gemini-pro-orchestrator-neon".to_string()),
        display_name: Some("Claude Opus 5.5 (High)".to_string()),
        effort: None,
    };
    assert!(!is_orchestrator_placeholder(&concrete_with_wrapper_id));

    let placeholder = ModelInfo {
        id: Some("gemini-pro-orchestrator-neon".to_string()),
        display_name: Some("Orchestrator (Neon)".to_string()),
        effort: None,
    };
    assert!(is_orchestrator_placeholder(&placeholder));

    // Wrapper placeholder with `effort` set must still resolve orchestrator role and preserve
    // wrapper `quota_id` when unconfigured.
    let placeholder_with_effort = ModelInfo {
        id: Some("gemini-pro-orchestrator-neon".to_string()),
        display_name: Some("Orchestrator (Neon)".to_string()),
        effort: Some("high".to_string()),
    };
    assert!(is_orchestrator_placeholder(&placeholder_with_effort));
    assert_eq!(
        ResolvedModel::from_payload(&placeholder_with_effort),
        Some(ResolvedModel {
            phase: None,
            display_name: Some("Orchestrator (Neon)".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: Some("gemini-pro-orchestrator-neon".to_string()),
        }),
        "placeholder with explicit effort preserves wrapper quota_id"
    );

    let settings = OrchestratorSettings {
        planner: Some(RoleSpec {
            model: "Gemini 4 Carbon".to_string(),
            effort: Some("high".to_string()),
        }),
        executor: Some(RoleSpec {
            model: "Claude Sonnet 5.5".to_string(),
            effort: Some("medium".to_string()),
        }),
    };

    // Idle -> upcoming Planner from settings.
    let idle_payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        model: Some(placeholder.clone()),
        ..Default::default()
    };
    assert_eq!(
        resolve_active_model(&idle_payload, Some(&settings), None),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Planner),
            display_name: Some("Gemini 4 Carbon".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: None,
        }),
        "idle resolves to planner RoleSpec"
    );

    // Pending confirmation overrides idle so live Executor phase stays visible.
    let confirm_payload = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        tool_confirmation_pending: Some(true),
        model: Some(placeholder.clone()),
        ..Default::default()
    };
    let exec_turn = ActiveOrchestratorTurn {
        phase: Some(OrchestratorPhase::Executor),
        model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
        response_model: Some("claude-sonnet-5-5".to_string()),
    };
    assert_eq!(
        resolve_active_model(&confirm_payload, Some(&settings), Some(&exec_turn)),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Executor),
            display_name: Some("Claude Sonnet 5.5".to_string()),
            effort: Some(ModelEffort::Separate("medium".to_string())),
            quota_id: Some("claude-sonnet-5-5".to_string()),
        }),
        "pending confirmation preserves live executor turn"
    );

    // Active with DB phase=Executor before first gen_metadata row -> falls back to settings.executor.
    let thinking_payload = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(placeholder),
        ..Default::default()
    };
    let exec_pending_gen = ActiveOrchestratorTurn {
        phase: Some(OrchestratorPhase::Executor),
        model_display_name: None,
        response_model: None,
    };
    assert_eq!(
        resolve_active_model(&thinking_payload, Some(&settings), Some(&exec_pending_gen)),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Executor),
            display_name: Some("Claude Sonnet 5.5".to_string()),
            effort: Some(ModelEffort::Separate("medium".to_string())),
            quota_id: None,
        }),
        "executor without gen_metadata falls back to settings.executor"
    );

    // Active session with concrete payload ignores disk settings, strips parenthetical effort
    // into structured `ModelEffort`, and drops wrapper ID from quota tokens.
    let concrete_payload = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(concrete_with_wrapper_id),
        ..Default::default()
    };
    assert_eq!(
        resolve_active_model(&concrete_payload, Some(&settings), Some(&exec_turn)),
        Some(ResolvedModel {
            phase: None,
            display_name: Some("Claude Opus 5.5".to_string()),
            effort: Some(ModelEffort::Parenthetical {
                raw_suffix: " (High)".to_string(),
                extra_effort: None,
            }),
            quota_id: None,
        }),
        "concrete payload normalizes parenthetical effort and drops wrapper ID"
    );

    // Unknown-phase active turn with live DB model omits fabricated Orch·P prefix, while
    // worker display labels like "(Orchestrator)" are accepted and wrapper IDs rejected.
    let unknown_phase_turn = ActiveOrchestratorTurn {
        phase: None,
        model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
        response_model: Some("gemini-4-orchestrator-neon".to_string()),
    };
    assert_eq!(
        resolve_active_model(
            &thinking_payload,
            Some(&settings),
            Some(&unknown_phase_turn)
        ),
        Some(ResolvedModel {
            phase: None,
            display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
            effort: None,
            quota_id: None,
        })
    );
}

#[cfg(unix)]
#[test]
fn google_ai_ultra_preserves_tier_and_identical_stdin_ticks_within_60s_skip_disk_write() {
    use std::os::unix::fs::MetadataExt;

    use crate::agy::quota::quota_snapshot_path;
    use crate::config::layout::{GlyphMode, ThemeStyle};

    let cache = tempfile::tempdir().unwrap();
    let t0 = 1_796_300_000u64;
    let seeded = QuotaSnapshot {
        updated_at: t0,
        source: QuotaSource::HubRpc,
        plan_tier: Some("Ultra".to_string()),
        ultra_tier_label: Some("20x".to_string()),
        email: Some("dev@example.com".to_string()),
        quota: BTreeMap::from([(
            "gemini-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.80),
                reset_time: Some("2026-12-04T00:00:00Z".to_string()),
                ..Default::default()
            },
        )]),
        ..Default::default()
    };
    save_quota_snapshot(cache.path(), &seeded).unwrap();

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![vec![WidgetId::Plan, WidgetId::Quota5h]];
    let reader = StubReader(None);
    let git = NoopGit;

    // Tick 1 (at t0 + 10): "Google AI Ultra" retains ultra_tier_label "20x" and records initial history sample.
    let payload_json = r#"{
        "plan_tier": "Google AI Ultra",
        "email": "dev@example.com",
        "model": {"id": "gemini-4"},
        "quota": {"gemini-5h": {"remaining_fraction": 0.80, "reset_time": "2026-12-04T00:00:00Z"}}
    }"#;
    let rt1 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 10,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut out1 = Vec::new();
    process_statusline(payload_json, &rt1, &cfg, &mut out1).unwrap();
    let text1 = String::from_utf8(out1).unwrap();
    assert!(text1.contains("Ultra 20x"), "text1: {text1:?}");
    let snap1 = load_quota_snapshot(cache.path()).unwrap().unwrap();
    assert_eq!(snap1.ultra_tier_label.as_deref(), Some("20x"));

    let snap_path = quota_snapshot_path(cache.path());
    let inode_before = std::fs::metadata(&snap_path).unwrap().ino();

    // Tick 2 (at t0 + 30, < 60s later, identical quota): must NOT rewrite quota_snapshot.json.
    let rt2 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 30,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut out2 = Vec::new();
    process_statusline(payload_json, &rt2, &cfg, &mut out2).unwrap();
    let inode_after_noop = std::fs::metadata(&snap_path).unwrap().ino();
    assert_eq!(inode_after_noop, inode_before);
    assert_eq!(
        load_quota_snapshot(cache.path())
            .unwrap()
            .unwrap()
            .updated_at,
        t0 + 10
    );

    // Tick 3 (at t0 + 75, >= 60s after last write): heartbeat refreshes quota_snapshot.json.
    let rt3 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 75,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut out3 = Vec::new();
    process_statusline(payload_json, &rt3, &cfg, &mut out3).unwrap();
    assert_eq!(
        load_quota_snapshot(cache.path())
            .unwrap()
            .unwrap()
            .updated_at,
        t0 + 75
    );

    // Tick 4 (at t0 + 200): consume quota to 50%, then a stale sibling sends 78% for the
    // same reset window -> rendered statusline must show monotonic 50%, not stale 78%.
    let consumed_json = r#"{
        "plan_tier": "Google AI Ultra",
        "email": "dev@example.com",
        "model": {"id": "gemini-4"},
        "quota": {"gemini-5h": {"remaining_fraction": 0.50, "reset_time": "2026-12-04T00:00:00Z"}}
    }"#;
    let rt4 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 200,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut out4 = Vec::new();
    process_statusline(consumed_json, &rt4, &cfg, &mut out4).unwrap();
    let text4 = String::from_utf8(out4).unwrap();
    assert!(text4.contains("50%"), "text4: {text4:?}");

    let stale_sibling_json = r#"{
        "plan_tier": "Google AI Ultra",
        "email": "dev@example.com",
        "model": {"id": "gemini-4"},
        "quota": {"gemini-5h": {"remaining_fraction": 0.78, "reset_time": "2026-12-04T00:00:00Z"}}
    }"#;
    let rt5 = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 260,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let mut out5 = Vec::new();
    process_statusline(stale_sibling_json, &rt5, &cfg, &mut out5).unwrap();
    let text5 = String::from_utf8(out5).unwrap();
    assert!(text5.contains("50%"), "text5: {text5:?}");
    assert!(!text5.contains("78%"), "text5: {text5:?}");
}

#[test]
fn gemini_api_key_session_suppresses_stale_oauth_quota_fallback_while_honoring_explicit_stdin() {
    use crate::config::layout::{GlyphMode, ThemeStyle};

    let cache = tempfile::tempdir().expect("tempdir");
    let t0 = 1_795_000_000u64;
    let seeded = QuotaSnapshot {
        updated_at: t0,
        source: QuotaSource::HubRpc,
        plan_tier: Some("Ultra".to_string()),
        ultra_tier_label: Some("20x".to_string()),
        email: Some("oauth@example.com".to_string()),
        ai_credits: Some(0),
        quota: BTreeMap::from([(
            "gemini-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.80),
                reset_in_seconds: Some(7_200),
                ..Default::default()
            },
        )]),
        history: BTreeMap::new(),
    };
    save_quota_snapshot(cache.path(), &seeded).expect("seed snapshot");

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.smart_hide = true;
    cfg.rows = vec![vec![
        WidgetId::Plan,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]];
    let reader = StubReader(None);
    let git = NoopGit;

    let rt_api_key = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 300,
        cost_scan_budget: ScanBudget::Unlimited,
        auto_compact_override: None,
        quota_fallback: QuotaFallbackMode::SuppressApiKeySession,
    };

    // Empty stdin under GEMINI_API_KEY must NOT leak cached OAuth plan, quota, or credits 0.
    let api_key_json = r#"{"agent_state":"idle","model":{"id":"gemini-4"}}"#;
    let mut out_suppressed = Vec::new();
    process_statusline(api_key_json, &rt_api_key, &cfg, &mut out_suppressed)
        .expect("process_statusline should succeed");
    let text_suppressed = String::from_utf8(out_suppressed).expect("utf8");
    assert!(
        !text_suppressed.contains("Ultra"),
        "cached OAuth tier leaked under GEMINI_API_KEY: {text_suppressed:?}"
    );
    assert!(
        !text_suppressed.contains("80%"),
        "cached OAuth quota leaked under GEMINI_API_KEY: {text_suppressed:?}"
    );
    assert!(
        !text_suppressed.contains("credits"),
        "cached OAuth credits leaked under GEMINI_API_KEY: {text_suppressed:?}"
    );

    // Explicit stdin quota fields still render even when SuppressApiKeySession is active.
    let explicit_json = r#"{
        "plan_tier": "Pro",
        "model": {"id": "gemini-4"},
        "quota": {"gemini-5h": {"remaining_fraction": 0.65, "reset_in_seconds": 6900}}
    }"#;
    let mut out_explicit = Vec::new();
    process_statusline(explicit_json, &rt_api_key, &cfg, &mut out_explicit)
        .expect("explicit stdin should succeed");
    let text_explicit = String::from_utf8(out_explicit).expect("utf8");
    assert!(
        text_explicit.contains("5h 65%"),
        "explicit stdin quota must render: {text_explicit:?}"
    );
}

#[test]
fn subagent_model_falls_back_cleanly_when_role_and_name_are_absent() {
    use crate::config::layout::{GlyphMode, ThemeStyle};

    let model_only: StatuslinePayload =
        serde_json::from_str(r#"{"subagents":[{"model":"gemini-4-flash","status":"running"}]}"#)
            .expect("parse subagent with model");
    assert_eq!(
        single_active_subagent_label(&model_only),
        Some("gemini-4-flash"),
        "single active subagent should fall back to model when role and name are absent"
    );

    let role_wins: StatuslinePayload = serde_json::from_str(
        r#"{"subagents":[{"role":"planner","name":"worker-1","model":"gemini-4-carbon","status":"running"}]}"#,
    )
    .expect("parse subagent with role/name/model");
    assert_eq!(
        single_active_subagent_label(&role_wins),
        Some("planner"),
        "role must take precedence over name and model"
    );

    let name_wins: StatuslinePayload = serde_json::from_str(
        r#"{"subagents":[{"name":"worker-1","model":"gemini-4-carbon","status":"running"}]}"#,
    )
    .expect("parse subagent with name/model");
    assert_eq!(
        single_active_subagent_label(&name_wins),
        Some("worker-1"),
        "name must take precedence over model"
    );

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![vec![WidgetId::Subagents]];
    let reader = StubReader(None);
    let git = NoopGit;
    let rt = StatuslineRuntime::minimal(&reader, &git);
    let mut out = Vec::new();
    process_statusline(
        r#"{"subagents":[{"model":"gemini-4-flash","status":"running"}]}"#,
        &rt,
        &cfg,
        &mut out,
    )
    .expect("render subagent model fallback");
    let rendered = String::from_utf8(out).expect("utf8");
    assert_eq!(
        rendered, "sub 1 (gemini-4-flash)\n",
        "Subagents widget should render compact model fallback label"
    );
}
