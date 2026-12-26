use super::*;
use crate::agy::protobuf::GenBlobSpec;
use crate::agy::quota::BucketHistory;
use crate::config::layout::{GlyphMode, ThemeStyle};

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

fn run_statusline(json: &str, runtime: &StatuslineRuntime<'_>, cfg: &LayoutConfig) -> String {
    let mut out = Vec::new();
    process_statusline(json, runtime, cfg, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn run_at(cache_dir: &Path, now: u64, json: &str, cfg: &LayoutConfig) -> String {
    let (reader, git) = (StubReader(None), NoopGit);
    let rt = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache_dir),
        pricing: PricingSource::Disabled,
        now_unix_secs: now,
        cost_scan_budget: ScanBudget::Unlimited,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    run_statusline(json, &rt, cfg)
}

fn ascii_cfg(widgets: &[WidgetId]) -> LayoutConfig {
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![widgets.to_vec()];
    cfg
}

fn parse_payload(json: &str) -> StatuslinePayload {
    serde_json::from_str(json).unwrap()
}

fn seed_gen_turn_db(
    cli_dir: &Path,
    uuid: &str,
    idx: i64,
    spec: GenBlobSpec<'_>,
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
fn empty_and_invalid_json_degrades_gracefully() {
    let mut cfg = LayoutConfig::preset_addon();
    cfg.theme = ThemeStyle::Mono;
    let git = NoopGit;

    let reader_none = StubReader(None);
    assert_eq!(
        run_statusline("", &StatuslineRuntime::minimal(&reader_none, &git), &cfg),
        "◈ cache -- ⚡ --\n"
    );
    let reader_some = StubReader(Some(100.0));
    assert_eq!(
        run_statusline(
            "{bad json",
            &StatuslineRuntime::minimal(&reader_some, &git),
            &cfg
        ),
        "◈ cache -- ⚡ --\n"
    );
}

#[test]
fn parses_negative_reset_credit_bucket_disabled_and_subagent_status() {
    let payload = parse_payload(
        r#"{
            "subagents": [
                {"name": "worker-1", "status": "running"},
                {"name": "worker-2", "status": "completed"},
                {"name": "legacy-worker"}
            ],
            "quota": {
                "pool-5h": {"remaining_amount": 420, "reset_in_seconds": -15, "disabled": false},
                "pool-7d": {"remaining_fraction": 0.10, "disabled": true}
            }
        }"#,
    );
    assert_eq!(active_subagent_summary(&payload), (2, None));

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
    let mut cfg = ascii_cfg(&[WidgetId::Vcs, WidgetId::Worktree]);
    cfg.show_git_diff = true;
    let (reader, git) = (StubReader(None), CountingGit(&calls));
    let rt = StatuslineRuntime::minimal(&reader, &git);

    run_statusline(
        r#"{"cwd":"/tmp/hg-repo","vcs":{"type":"hg","branch":"default"}}"#,
        &rt,
        &cfg,
    );
    assert_eq!(calls.get(), 0);
    run_statusline(
        r#"{"cwd":"/tmp/citc-ws","vcs":{"type":"citc","client":"my-client"}}"#,
        &rt,
        &cfg,
    );
    assert_eq!(calls.get(), 0);
    // Explicit "git" still probes.
    run_statusline(r#"{"cwd":"/tmp/git-repo","vcs":{"type":"git"}}"#, &rt, &cfg);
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
    let (reader, git) = (CountingReader(&calls), NoopGit);
    let rt = StatuslineRuntime::minimal(&reader, &git);
    let json = r#"{"agent_state":"idle","conversation_id":"8d0371e1-5a05-423b-a8bc-ed75995f9a8b"}"#;

    run_statusline(
        json,
        &rt,
        &ascii_cfg(&[
            WidgetId::State,
            WidgetId::Model,
            WidgetId::CtxBar,
            WidgetId::CtxPct,
            WidgetId::CtxTokens,
        ]),
    );
    assert_eq!(calls.get(), 0);
    run_statusline(json, &rt, &ascii_cfg(&[WidgetId::State, WidgetId::Speed]));
    assert_eq!(calls.get(), 1);
}

#[test]
fn project_display_name_trims_whitespace_only_candidates() {
    let p1 = parse_payload(
        r#"{"workspace":{"project_dir":"   ","current_dir":" /tmp/active-dir "},"cwd":"/tmp/fallback-cwd"}"#,
    );
    assert_eq!(project_display_name(&p1), Some("active-dir"));
    let p2 = parse_payload(
        r#"{"workspace":{"project_dir":"\t ","current_dir":"   "},"cwd":" /tmp/fallback-cwd "}"#,
    );
    assert_eq!(project_display_name(&p2), Some("fallback-cwd"));
    let p3 = parse_payload(r#"{"workspace":{"project_dir":"  "},"cwd":"  "}"#);
    assert_eq!(project_display_name(&p3), None);
}

#[test]
fn active_working_dir_trims_whitespace_only_candidates() {
    let p1 = parse_payload(
        r#"{"workspace":{"current_dir":"   ","project_dir":" /tmp/proj-dir "},"cwd":"/tmp/fallback-cwd"}"#,
    );
    assert_eq!(active_working_dir(&p1), Some("/tmp/proj-dir"));
    let p2 = parse_payload(
        r#"{"workspace":{"current_dir":"\t ","project_dir":"   "},"cwd":" /tmp/fallback-cwd "}"#,
    );
    assert_eq!(active_working_dir(&p2), Some("/tmp/fallback-cwd"));
    let p3 = parse_payload(r#"{"workspace":{"current_dir":"  "},"cwd":"  "}"#);
    assert_eq!(active_working_dir(&p3), None);
}

#[test]
fn negative_payload_cost_triggers_fallback_estimation() {
    let dir = tempfile::tempdir().unwrap();
    let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    seed_gen_turn_db(
        dir.path(),
        uuid,
        1,
        GenBlobSpec {
            output_tok: 100,
            model_cost: Some(0.25),
            ..Default::default()
        },
    );

    let (git, pricing) = (NoopGit, PricingCatalog::default());
    let runtime = StatuslineRuntime {
        conversations: ConversationSource::LocalDir(dir.path()),
        git_probe: &git,
        cache_dir: None,
        pricing: PricingSource::Catalog(&pricing),
        now_unix_secs: 0,
        cost_scan_budget: ScanBudget::Unlimited,
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let json =
        format!(r#"{{"conversation_id":"{uuid}","cost":{{"total_usd":-1.0,"estimated":false}}}}"#);
    assert_eq!(
        run_statusline(&json, &runtime, &ascii_cfg(&[WidgetId::Cost])),
        "~$0.25\n"
    );
}

#[test]
fn conversation_cost_cache_hits_skip_pricing_parse_and_invalidate_on_all_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let (cli_dir, cache_dir) = (dir.path().join("cli"), dir.path().join("cache"));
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

    let parent_spec = || GenBlobSpec {
        resp_model: Some("gemini-4-carbon"),
        input_tok: 1_000_000,
        output_tok: 100,
        dur_secs: 2,
        ..Default::default()
    };
    let child_spec = || GenBlobSpec {
        resp_model: Some("gemini-4-carbon"),
        input_tok: 1_000_000,
        ..Default::default()
    };
    let parent_db = seed_gen_turn_db(&cli_dir, parent, 1, parent_spec());
    let child_db = seed_gen_turn_db(&cli_dir, child, 1, child_spec());

    let summaries_path = cli_dir.join("conversation_summaries.db");
    let summaries = rusqlite::Connection::open(&summaries_path).unwrap();
    summaries
        .execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT, parent_conversation_id TEXT, nesting_depth INTEGER)",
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
        quota_fallback: QuotaFallbackMode::AllowCached,
    };
    let cfg = ascii_cfg(&[WidgetId::Speed, WidgetId::Cost]);
    let json = format!(r#"{{"conversation_id":"{parent}"}}"#);

    // Run 1: cache miss populates cost_<uuid>.pb ($2 parent + $2 child = $4, sub $2).
    let text1 = run_statusline(&json, &runtime, &cfg);
    assert!(
        text1.contains("50 tok/s") && text1.contains("~$4.00 (sub $2.00)"),
        "run 1: {text1:?}"
    );
    assert!(cache_dir.join(format!("cost_{parent}.pb")).exists());

    // Cache hit skips parsing models_dev_pricing.json (corrupt bytes with identical len & mtime).
    let pricing_meta = std::fs::metadata(&pricing_path).unwrap();
    let pricing_mtime = pricing_meta.modified().unwrap();
    std::fs::write(&pricing_path, vec![b'!'; pricing_meta.len() as usize]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&pricing_path)
        .unwrap()
        .set_modified(pricing_mtime)
        .unwrap();
    let text_hit = run_statusline(&json, &runtime, &cfg);
    assert!(
        text_hit.contains("50 tok/s") && text_hit.contains("~$4.00 (sub $2.00)"),
        "cache hit: {text_hit:?}"
    );

    // (d) Pricing file change invalidates cache ($3.50 parent + $3.50 child = $7.00).
    std::fs::write(
        &pricing_path,
        r#"{"fetched_at":1700000001,"models":{"gemini-4-carbon":{"input_per_mtok":3.5,"output_per_mtok":0.0}}}"#,
    )
    .unwrap();
    bump_mtime(&pricing_path, 2);
    let text_pricing = run_statusline(&json, &runtime, &cfg);
    assert!(
        text_pricing.contains("~$7.00 (sub $3.50)"),
        "pricing invalidation: {text_pricing:?}"
    );

    // (a) Parent DB change invalidates cache ($7.00 parent + $3.50 child = $10.50).
    seed_gen_turn_db(&cli_dir, parent, 2, parent_spec());
    bump_mtime(&parent_db, 2);
    let text_parent = run_statusline(&json, &runtime, &cfg);
    assert!(
        text_parent.contains("~$10.50 (sub $3.50)"),
        "parent invalidation: {text_parent:?}"
    );

    // (c) Descendant subagent DB change invalidates cache while parent & summaries are untouched.
    seed_gen_turn_db(&cli_dir, child, 2, child_spec());
    bump_mtime(&child_db, 2);
    let text_child = run_statusline(&json, &runtime, &cfg);
    assert!(
        text_child.contains("~$14.00 (sub $7.00)"),
        "descendant invalidation: {text_child:?}"
    );

    // (b) conversation_summaries.db change invalidates cache while parent & first child are untouched.
    seed_gen_turn_db(&cli_dir, child2, 1, child_spec());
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
    let text_summaries = run_statusline(&json, &runtime, &cfg);
    assert!(
        text_summaries.contains("~$17.50 (sub $10.50)"),
        "summaries invalidation: {text_summaries:?}"
    );
}

#[test]
fn non_expired_credit_windows_replace_cached_balance_while_expired_readings_are_ignored() {
    let cache = tempfile::tempdir().unwrap();
    let cfg = ascii_cfg(&[WidgetId::Quota5h]);
    let now = 1_795_003_200;
    let current = r#"{"quota":{"google_one_ai":{"remaining_amount":30,"reset_in_seconds":7200}}}"#;
    let expired =
        r#"{"quota":{"ai_credits":{"remaining_amount":100,"reset_time":"2020-01-01T00:00:00Z"}}}"#;
    let updated = r#"{"quota":{"ai_credits":{"remaining_amount":50,"reset_in_seconds":3600}}}"#;
    assert_eq!(run_at(cache.path(), now, expired, &cfg), "");
    assert_eq!(
        run_at(cache.path(), now, current, &cfg),
        "credits 30 r:2h\n"
    );
    run_at(cache.path(), now, expired, &cfg);
    assert_eq!(run_at(cache.path(), now, "{}", &cfg), "credits 30 r:2h\n");
    assert_eq!(
        run_at(cache.path(), now, updated, &cfg),
        "credits 50 r:1h\n"
    );
    assert_eq!(run_at(cache.path(), now + 3600, "{}", &cfg), "");
}

#[test]
fn unavailable_credits_supersede_the_cached_balance() {
    let cache = tempfile::tempdir().unwrap();
    let cfg = ascii_cfg(&[WidgetId::Quota5h]);
    let available = r#"{"quota":{
        "ai_credits":{"remaining_amount":90,"disabled":true},
        "google_one_ai":{"remaining_amount":30}
    }}"#;
    let unavailable = r#"{"quota":{"ai_credits":{"reset_in_seconds":7200}}}"#;
    assert_eq!(run_at(cache.path(), 1000, available, &cfg), "credits 30\n");
    let snapshot = load_quota_snapshot(cache.path()).unwrap().unwrap();
    assert_eq!(snapshot.ai_credits, Some(30));
    assert_eq!(run_at(cache.path(), 1060, unavailable, &cfg), "");
    assert_eq!(run_at(cache.path(), 1120, "{}", &cfg), "");
}

#[test]
fn quota_snapshot_persists_burn_rate_falls_back_when_empty_and_enriches_ultra_tier() {
    let cache = tempfile::tempdir().unwrap();
    let t0 = 1_700_000_000u64;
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
    let cfg = ascii_cfg(&[WidgetId::Plan, WidgetId::Quota5h, WidgetId::QuotaWeekly]);

    // Tick 1: empty quota payload (10 min after Hub RPC) -> fresh fallback + Ultra 20x + credits, skips expired 3p-5h.
    let idle_json =
        r#"{"plan_tier":"Pro","email":"dev@example.com","model":{"id":"gemini-4"},"quota":{}}"#;
    let text1 = run_at(cache.path(), t0 + 600, idle_json, &cfg);
    assert!(text1.contains("Ultra 20x"), "text1: {text1:?}");
    assert!(text1.contains("5h 80% r:4h50m"), "text1: {text1:?}");
    assert!(text1.contains("credits 30"), "text1: {text1:?}");
    assert!(!text1.contains("3p 5h"), "expired bucket leaked: {text1:?}");

    // Tick 2: stdin observation 1h later at 60% remaining (20%/hr burn rate -> 3h ETA < 4h reset).
    let active_json = r#"{"plan_tier":"Pro","email":"dev@example.com","model":{"id":"gemini-4"},"quota":{"gemini-5h":{"remaining_fraction":0.60,"reset_in_seconds":14400}}}"#;
    let text2 = run_at(cache.path(), t0 + 3_600, active_json, &cfg);
    assert!(text2.contains("Ultra 20x"), "text2: {text2:?}");
    assert!(text2.contains("5h 60% r:4h !3h"), "text2: {text2:?}");

    let persisted = load_quota_snapshot(cache.path()).unwrap().unwrap();
    assert_eq!(persisted.source, QuotaSource::Stdin);
    assert_eq!(persisted.display_plan_tier().as_deref(), Some("Ultra 20x"));
    assert_eq!(persisted.history["gemini-5h"].samples.len(), 2);

    // Tick 3: > 6h later with empty quota -> stale fallback is skipped cleanly.
    let empty_json = r#"{"email":"dev@example.com","model":{"id":"gemini-4"}}"#;
    let text3 = run_at(
        cache.path(),
        t0 + 3_600 + MAX_QUOTA_FALLBACK_AGE_SECS + 60,
        empty_json,
        &cfg,
    );
    assert!(!text3.contains("5h 60%"), "stale quota leaked: {text3:?}");
}

#[test]
fn orchestrator_placeholder_and_live_role_resolution() {
    let mk_model = |id: &str, display: &str, effort: Option<&str>| ModelInfo {
        id: Some(id.to_string()),
        display_name: Some(display.to_string()),
        effort: effort.map(str::to_string),
    };
    let concrete_with_wrapper_id = mk_model(
        "gemini-pro-orchestrator-neon",
        "Claude Opus 5.5 (High)",
        None,
    );
    assert!(!is_orchestrator_placeholder(&concrete_with_wrapper_id));

    let placeholder = mk_model("gemini-pro-orchestrator-neon", "Orchestrator (Neon)", None);
    assert!(is_orchestrator_placeholder(&placeholder));

    let placeholder_with_effort = mk_model(
        "gemini-pro-orchestrator-neon",
        "Orchestrator (Neon)",
        Some("high"),
    );
    assert!(is_orchestrator_placeholder(&placeholder_with_effort));
    assert_eq!(
        ResolvedModel::from_payload(&placeholder_with_effort),
        Some(ResolvedModel {
            phase: None,
            display_name: Some("Orchestrator (Neon)".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: Some("gemini-pro-orchestrator-neon".to_string()),
        })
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
    let idle = StatuslinePayload {
        agent_state: Some("idle".to_string()),
        model: Some(placeholder.clone()),
        ..Default::default()
    };
    assert_eq!(
        resolve_active_model(&idle, Some(&settings), None),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Planner),
            display_name: Some("Gemini 4 Carbon".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: None,
        })
    );

    // Pending confirmation overrides idle so live Executor phase stays visible.
    let confirm = StatuslinePayload {
        tool_confirmation_pending: Some(true),
        ..idle
    };
    let exec_turn = ActiveOrchestratorTurn {
        phase: Some(OrchestratorPhase::Executor),
        model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
        response_model: Some("claude-sonnet-5-5".to_string()),
    };
    assert_eq!(
        resolve_active_model(&confirm, Some(&settings), Some(&exec_turn)),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Executor),
            display_name: Some("Claude Sonnet 5.5".to_string()),
            effort: Some(ModelEffort::Separate("medium".to_string())),
            quota_id: Some("claude-sonnet-5-5".to_string()),
        })
    );

    // Active with DB phase=Executor before first gen_metadata row -> falls back to settings.executor.
    let thinking = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(placeholder),
        ..Default::default()
    };
    let exec_pending = ActiveOrchestratorTurn {
        phase: Some(OrchestratorPhase::Executor),
        model_display_name: None,
        response_model: None,
    };
    assert_eq!(
        resolve_active_model(&thinking, Some(&settings), Some(&exec_pending)),
        Some(ResolvedModel {
            phase: Some(OrchestratorPhase::Executor),
            display_name: Some("Claude Sonnet 5.5".to_string()),
            effort: Some(ModelEffort::Separate("medium".to_string())),
            quota_id: None,
        })
    );

    // Active session with concrete payload ignores disk settings, strips parenthetical effort, drops wrapper ID.
    let concrete = StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        model: Some(concrete_with_wrapper_id),
        ..Default::default()
    };
    assert_eq!(
        resolve_active_model(&concrete, Some(&settings), Some(&exec_turn)),
        Some(ResolvedModel {
            phase: None,
            display_name: Some("Claude Opus 5.5".to_string()),
            effort: Some(ModelEffort::Parenthetical {
                raw_suffix: " (High)".to_string(),
                extra_effort: None
            }),
            quota_id: None,
        })
    );

    // Unknown-phase active turn with live DB model omits fabricated Orch·P prefix, accepts worker label, rejects wrapper ID.
    let unknown_phase = ActiveOrchestratorTurn {
        phase: None,
        model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
        response_model: Some("gemini-4-orchestrator-neon".to_string()),
    };
    assert_eq!(
        resolve_active_model(&thinking, Some(&settings), Some(&unknown_phase)),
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
    use crate::agy::quota::quota_snapshot_path;
    use std::os::unix::fs::MetadataExt;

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
    let cfg = ascii_cfg(&[WidgetId::Plan, WidgetId::Quota5h]);

    let tick_json = |frac: f64| {
        format!(
            r#"{{"plan_tier":"Google AI Ultra","email":"dev@example.com","model":{{"id":"gemini-4"}},"quota":{{"gemini-5h":{{"remaining_fraction":{frac},"reset_time":"2026-12-04T00:00:00Z"}}}}}}"#
        )
    };
    let payload_80 = tick_json(0.80);

    // Tick 1 (t0 + 10): "Google AI Ultra" retains ultra_tier_label "20x" and records initial sample.
    let text1 = run_at(cache.path(), t0 + 10, &payload_80, &cfg);
    assert!(text1.contains("Ultra 20x"), "text1: {text1:?}");
    assert_eq!(
        load_quota_snapshot(cache.path())
            .unwrap()
            .unwrap()
            .ultra_tier_label
            .as_deref(),
        Some("20x")
    );

    let snap_path = quota_snapshot_path(cache.path());
    let inode_before = std::fs::metadata(&snap_path).unwrap().ino();

    // Tick 2 (t0 + 30, < 60s later, identical quota): must NOT rewrite quota_snapshot.json.
    run_at(cache.path(), t0 + 30, &payload_80, &cfg);
    assert_eq!(std::fs::metadata(&snap_path).unwrap().ino(), inode_before);
    assert_eq!(
        load_quota_snapshot(cache.path())
            .unwrap()
            .unwrap()
            .updated_at,
        t0 + 10
    );

    // Tick 3 (t0 + 75, >= 60s after last write): heartbeat refreshes quota_snapshot.json.
    run_at(cache.path(), t0 + 75, &payload_80, &cfg);
    assert_eq!(
        load_quota_snapshot(cache.path())
            .unwrap()
            .unwrap()
            .updated_at,
        t0 + 75
    );

    // Tick 4 & 5: consume to 50%, then rolling replenishment increases to 78% on same window ->
    // renders live 78% directly and persists 0.78 instead of pinning at 50%.
    let text4 = run_at(cache.path(), t0 + 200, &tick_json(0.50), &cfg);
    assert!(text4.contains("50%"), "text4: {text4:?}");
    let text5 = run_at(cache.path(), t0 + 260, &tick_json(0.78), &cfg);
    assert!(
        text5.contains("78%") && !text5.contains("50%"),
        "text5: {text5:?}"
    );
    assert_eq!(
        load_quota_snapshot(cache.path()).unwrap().unwrap().quota["gemini-5h"].remaining_fraction,
        Some(0.78)
    );
}

#[test]
fn gemini_api_key_session_suppresses_stale_oauth_quota_fallback_while_honoring_explicit_stdin() {
    let cache = tempfile::tempdir().unwrap();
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
    save_quota_snapshot(cache.path(), &seeded).unwrap();

    let mut cfg = ascii_cfg(&[WidgetId::Plan, WidgetId::Quota5h, WidgetId::QuotaWeekly]);
    cfg.smart_hide = true;
    let (reader, git) = (StubReader(None), NoopGit);
    let rt_api_key = StatuslineRuntime {
        conversations: ConversationSource::Reader(&reader),
        git_probe: &git,
        cache_dir: Some(cache.path()),
        pricing: PricingSource::Disabled,
        now_unix_secs: t0 + 300,
        cost_scan_budget: ScanBudget::Unlimited,
        quota_fallback: QuotaFallbackMode::SuppressNonConsumer,
    };

    // Empty stdin under GEMINI_API_KEY must NOT leak cached OAuth plan, quota, or credits 0.
    let text_suppressed = run_statusline(
        r#"{"agent_state":"idle","model":{"id":"gemini-4"}}"#,
        &rt_api_key,
        &cfg,
    );
    assert!(
        !text_suppressed.contains("Ultra"),
        "leaked: {text_suppressed:?}"
    );
    assert!(
        !text_suppressed.contains("80%"),
        "leaked: {text_suppressed:?}"
    );
    assert!(
        !text_suppressed.contains("credits"),
        "leaked: {text_suppressed:?}"
    );

    // Explicit stdin quota fields still render even when SuppressNonConsumer is active.
    let explicit_json = r#"{"plan_tier":"Pro","model":{"id":"gemini-4"},"quota":{"gemini-5h":{"remaining_fraction":0.65,"reset_in_seconds":6900}}}"#;
    let text_explicit = run_statusline(explicit_json, &rt_api_key, &cfg);
    assert!(
        text_explicit.contains("5h 65%"),
        "explicit stdin quota must render: {text_explicit:?}"
    );
}

#[test]
fn subagent_model_falls_back_cleanly_when_role_and_name_are_absent() {
    let role_wins = parse_payload(
        r#"{"subagents":[{"role":"planner","name":"worker-1","model":"gemini-4-carbon","status":"running"}]}"#,
    );
    assert_eq!(active_subagent_summary(&role_wins), (1, Some("planner")));

    let name_wins = parse_payload(
        r#"{"subagents":[{"name":"worker-1","model":"gemini-4-carbon","status":"running"}]}"#,
    );
    assert_eq!(active_subagent_summary(&name_wins), (1, Some("worker-1")));

    let (reader, git) = (StubReader(None), NoopGit);
    let rt = StatuslineRuntime::minimal(&reader, &git);
    let rendered = run_statusline(
        r#"{"subagents":[{"model":"gemini-4-flash","status":"running"}]}"#,
        &rt,
        &ascii_cfg(&[WidgetId::Subagents]),
    );
    assert_eq!(rendered, "sub 1 (gemini-4-flash)\n");
}
