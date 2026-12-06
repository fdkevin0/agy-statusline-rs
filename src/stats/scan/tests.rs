use std::fs;

use rusqlite::Connection;

use super::*;
use crate::stats::collect_stats_with_tz;
use crate::stats::metric::StatsMetric;
use crate::stats::render::render_stats_report_with_metric;
use crate::stats::test_helpers::build_gen_blob;
use crate::sys::time::parse_rfc3339_unix_secs;

#[test]
fn derive_model_name_is_dynamic_and_strips_only_effort_suffixes() {
    assert_eq!(
        derive_model_name(Some("Model Alpha (Medium)"), Some("model-alpha"), 1526),
        "Model Alpha"
    );
    assert_eq!(
        derive_model_name(Some("Model Alpha (High)"), Some("model-alpha"), 1525),
        "Model Alpha"
    );
    assert_eq!(
        derive_model_name(
            Some("Gemini 3.5 Flash (Extra Low)"),
            Some("gemini-3.5-flash-extra-low"),
            1527
        ),
        "Gemini 3.5 Flash"
    );
    assert_eq!(
        derive_model_name(
            Some("Gemini 3.5 Flash (xLow)"),
            Some("gemini-3.5-flash-xlow"),
            1528
        ),
        "Gemini 3.5 Flash"
    );
    assert!(crate::agy::model::is_effort_modifier_token("extralow"));
    assert!(crate::agy::model::is_effort_modifier_token("xlow"));
    assert_eq!(
        derive_model_name(Some("Orchestrator (TierA)"), Some("pro-orchestrator"), 1667),
        "Orchestrator (TierA)"
    );
    assert_eq!(
        derive_model_name(
            Some("Orchestrator (TierB)"),
            Some("pro-orchestrator-b"),
            1681
        ),
        "Orchestrator (TierB)"
    );
    assert_eq!(
        derive_model_name(
            Some("Worker Alpha (Orchestrator)"),
            Some("worker-agy"),
            1669
        ),
        "Worker Alpha (Orchestrator)"
    );
    assert_eq!(
        derive_model_name(None, Some("worker-tiered"), 1322),
        "worker-tiered"
    );
    assert_eq!(derive_model_name(None, None, 1999), "model#1999");
    assert_eq!(derive_model_name(None, None, 0), "unknown");
    assert_eq!(
        derive_model_name(Some("Claude Opus 4.6 (High Thinking)"), None, 1),
        "Claude Opus 4.6"
    );
    assert_eq!(
        derive_model_name(Some("Claude Sonnet 4.6 (Thinking)"), None, 1),
        "Claude Sonnet 4.6 (Thinking)"
    );
    assert_eq!(
        derive_model_name(Some("Gemini 4 Carbon (XHigh)"), None, 1),
        "Gemini 4 Carbon"
    );
}

#[test]
fn scans_empty_home_and_falls_back_to_db_mtime_when_step_missing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let now_secs = parse_rfc3339_unix_secs("2026-11-18T12:00:00Z").unwrap() as u64;

    let empty = collect_stats_with_tz(home, None, now_secs, &TimeZoneSpec::utc());
    assert_eq!(empty.totals.requests, 0);
    assert_eq!(empty.sqlite.db_files, 0);
    let mut empty_out = Vec::new();
    render_stats_report_with_metric(&empty, StatsMetric::Total, None, true, true, &mut empty_out)
        .unwrap();
    let empty_text = String::from_utf8(empty_out).unwrap();
    assert!(!empty_text.contains('\x1b'));
    assert!(
        empty_text.contains("Activity (20w): no activity | Less .. == -- ## ** More"),
        "unexpected text:\n{empty_text}"
    );
    assert!(empty_text.contains("       Jul         Aug            Sep         Oct         Nov"));
    assert!(
        empty_text.contains("  Mon  .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. ..")
    );
    assert!(empty_text.contains("  Sun  .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .."));
    assert!(empty_text.contains("Models: none recorded"));

    // Minimal gen_metadata-only DB without steps table falls back to DB mtime.
    let conv_dir = home.join(".gemini/antigravity-cli/conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    let db_path = conv_dir.join("8d0371e1-5a05-423b-a8bc-ed75995f9a8b.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
        [],
    )
    .unwrap();
    let blob_50 = build_gen_blob(None, 10, "tiny-model", "", 100, 200, 100, 40, 2, 1000, None);
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
        [blob_50],
    )
    .unwrap();
    drop(conn);
    fs::write(
        conv_dir.join("8d0371e1-5a05-423b-a8bc-ed75995f9a8b.db-wal"),
        b"junk",
    )
    .unwrap();
    fs::write(conv_dir.join("not-a-uuid.db"), b"junk").unwrap();

    let populated = collect_stats_with_tz(home, None, now_secs, &TimeZoneSpec::utc());
    assert_eq!(populated.sqlite.db_files, 1);
    assert_eq!(populated.sqlite.completed_turns, 1);
    assert_eq!(populated.windows.all_time.requests, 1);
    assert_eq!(populated.models[0].model, "tiny-model");
}

#[test]
fn project_sqlite_infers_unambiguous_response_model_without_crossing_ambiguous_or_explicit_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    fs::write(
        cache_dir.join("models_dev_pricing.json"),
        r#"{
          "fetched_at": 1000,
          "models": {
            "gemini-4-hydrogen": { "input_per_mtok": 1.5, "output_per_mtok": 7.5 },
            "gemini-4-carbon": { "input_per_mtok": 2.0, "output_per_mtok": 10.0 },
            "gemini-4-argon": { "input_per_mtok": 4.0, "output_per_mtok": 20.0 }
          }
        }"#,
    )
    .unwrap();
    let pricing = PricingCatalog::load_effective_with(
        Some(&cache_dir),
        crate::stats::SyncMode::Offline,
        1000,
        86_400,
        |_| unreachable!(),
    );

    let ts = Some(1_700_000_000_i64);
    let mk_turn = |resp: &str, disp: Option<&str>| RawTurn {
        ts_secs: ts,
        ts_quality: TS_QUALITY_STEP_PRIMARY,
        model_enum: 0,
        response_model: Some(resp.to_string()),
        model_display_name: disp.map(str::to_string),
        input_tokens: 1_000_000,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 0,
        thinking_tokens: 0,
        native_cost_usd: None,
        decode_speed: None,
        ttft_secs: None,
        response_id: None,
        message_id: None,
        request_id: None,
    };

    let turns = vec![
        // Unambiguous worker routing ID: turn 0 has full display name, turn 1 has legacy generic name.
        mk_turn(
            "gemini-flash-worker-agy",
            Some("Gemini 4 Hydrogen (Orchestrator)"),
        ),
        mk_turn("gemini-flash-worker-agy", Some("Gemini Flash")),
        // Ambiguous routing ID observed with two distinct models: bare turn 4 must stay unpriced.
        mk_turn("gemini-pro-orchestrator", Some("Orchestrator (Carbon)")),
        mk_turn("gemini-pro-orchestrator", Some("Orchestrator (Argon)")),
        mk_turn("gemini-pro-orchestrator", None),
        // Routing ID with an explicit unpriced codename: turn 6 and bare turn 7 must stay unpriced.
        mk_turn("custom-orchestrator", Some("Orchestrator (Carbon)")),
        mk_turn("custom-orchestrator", Some("Orchestrator (Xenon)")),
        mk_turn("custom-orchestrator", None),
        // Shared worker routing ID upgraded to a newer unpriced model whose name precedes
        // `(Orchestrator)`: turn 9 and generic turn 10 must stay unpriced (never mispriced as Hydrogen).
        mk_turn("shared-worker-id", Some("Gemini 4 Hydrogen (Orchestrator)")),
        mk_turn("shared-worker-id", Some("Gemini 5 Plasma (Orchestrator)")),
        mk_turn("shared-worker-id", Some("Gemini Flash")),
    ];

    let (_, events) =
        project_sqlite_conversations([("cli", turns.as_slice())], &TimeZoneSpec::utc(), &pricing);
    assert_eq!(events.len(), 11);
    assert_eq!(events[0].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(events[0].cost_usd, Some(1.5));
    assert_eq!(events[1].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(events[1].cost_usd, Some(1.5));

    assert_eq!(events[2].pricing_key.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(events[3].pricing_key.as_deref(), Some("gemini-4-argon"));
    assert_eq!(events[4].pricing_key, None);
    assert_eq!(events[4].cost_usd, None);

    assert_eq!(events[5].pricing_key.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(events[6].pricing_key, None);
    assert_eq!(events[6].cost_usd, None);
    assert_eq!(events[7].pricing_key, None);
    assert_eq!(events[7].cost_usd, None);

    assert_eq!(events[8].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(events[9].pricing_key, None);
    assert_eq!(events[9].cost_usd, None);
    assert_eq!(events[10].pricing_key, None);
    assert_eq!(events[10].cost_usd, None);
}

pub(super) fn test_pricing_catalog(cache_dir: &Path) -> PricingCatalog {
    fs::create_dir_all(cache_dir).unwrap();
    fs::write(
        cache_dir.join("models_dev_pricing.json"),
        r#"{
          "fetched_at": 1000,
          "models": {
            "gemini-4-hydrogen": { "input_per_mtok": 1.5, "output_per_mtok": 7.5 },
            "gemini-4-carbon": { "input_per_mtok": 2.0, "output_per_mtok": 10.0 },
            "gemini-4-argon": { "input_per_mtok": 4.0, "output_per_mtok": 20.0 }
          }
        }"#,
    )
    .unwrap();
    PricingCatalog::load_effective_with(
        Some(cache_dir),
        crate::stats::SyncMode::Offline,
        1000,
        86_400,
        |_| unreachable!(),
    )
}

#[test]
fn extract_sqlite_db_turns_merges_steps_f9_f28_f17_and_suppresses_keyless_covered_steps() {
    use crate::agy::protobuf::{
        encode_gen_blob, encode_step_blob, encode_trajectory_meta_blob, GenBlobSpec, StepBlobSpec,
        UsageSpec,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("conv.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE trajectory_metadata_blob (data BLOB);
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
         CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
    )
    .unwrap();

    conn.execute(
        "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
        [encode_trajectory_meta_blob(1_795_000_000)],
    )
    .unwrap();

    // Step 1 is covered by gen_metadata(1): keyless f9 must be suppressed, while f28 retry
    // sharing id_11="r1" merges into gen_metadata(1) and lifts output_tokens to 300.
    conn.execute(
        "INSERT INTO steps (idx, metadata) VALUES (1, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_100),
            usage: Some(UsageSpec {
                model_enum: 1669,
                input_tok: 99_999,
                output_tok: 999,
                ..Default::default()
            }),
            retries: vec![UsageSpec {
                model_enum: 1669,
                input_tok: 1_000,
                output_tok: 300,
                response_id: Some("r1"),
                request_id: Some("c1"),
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();

    // Step 2 is NOT covered by gen_metadata (e.g. step_type = 23 compaction turn) with f8 ts.
    conn.execute(
        "INSERT INTO steps (idx, metadata) VALUES (2, ?1)",
        [encode_step_blob(StepBlobSpec {
            secondary_created_at_secs: Some(1_795_000_200),
            usage: Some(UsageSpec {
                model_enum: 1669,
                input_tok: 4_000,
                output_tok: 80,
                ..Default::default()
            }),
            ..Default::default()
        })],
    )
    .unwrap();

    // gen_metadata(1): covers step 1; has main turn id_11="r1", plus f17 retry on different
    // model_enum=1418 (must NOT inherit outer response_model/display_name).
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            model_enum: 1669,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini 4 Hydrogen (Orchestrator)"),
            input_tok: 1_200,
            output_tok: 200,
            response_id: Some("r1"),
            dur_secs: 2,
            ttft_nanos: 500_000_000,
            retries: vec![UsageSpec {
                model_enum: 1418,
                input_tok: 600,
                output_tok: 40,
                response_id: Some("r-retry-other-model"),
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();

    // gen_metadata(2): no step timestamp and no chat_start -> falls back to trajectory_metadata_blob.f2.
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![99],
            model_enum: 1418,
            resp_model: Some("gemini-4-argon"),
            disp_name: Some("Gemini 4 Argon"),
            input_tok: 500,
            output_tok: 50,
            response_id: Some("r-traj-fallback"),
            ..Default::default()
        })],
    )
    .unwrap();

    let turns = extract_sqlite_db_turns(&conn, Some(1_795_000_999), None).unwrap();
    assert_eq!(turns.len(), 4);

    // Turn 0: merged gen_metadata(1) + steps(1).f28 retry via id_11="r1".
    assert_eq!(turns[0].ts_secs, Some(1_795_000_100));
    assert_eq!(turns[0].ts_quality, TS_QUALITY_STEP_PRIMARY);
    assert_eq!(turns[0].input_tokens, 1_200);
    assert_eq!(turns[0].output_tokens, 300);
    assert_eq!(turns[0].response_id.as_deref(), Some("r1"));
    assert_eq!(turns[0].request_id.as_deref(), Some("c1"));
    assert_eq!(
        turns[0].model_display_name.as_deref(),
        Some("Gemini 4 Hydrogen (Orchestrator)")
    );
    assert_eq!(turns[0].decode_speed, Some(100.0));
    assert_eq!(turns[0].ttft_secs, Some(0.5));

    // Turn 1: f17 retry on model_enum=1418 did NOT inherit outer strings.
    assert_eq!(turns[1].model_enum, 1418);
    assert_eq!(turns[1].response_model, None);
    assert_eq!(turns[1].model_display_name, None);
    assert_eq!(turns[1].input_tokens, 600);

    // Turn 2: gen_metadata(2) fell back to trajectory_metadata_blob.f2 (q=2) before db_mtime.
    assert_eq!(turns[2].ts_secs, Some(1_795_000_000));
    assert_eq!(turns[2].ts_quality, TS_QUALITY_TRAJECTORY);

    // Turn 3: uncovered compaction step(2).f9 with f8 timestamp (q=3).
    assert_eq!(turns[3].ts_secs, Some(1_795_000_200));
    assert_eq!(turns[3].ts_quality, TS_QUALITY_SECONDARY);
    assert_eq!(turns[3].model_enum, 1669);
    assert_eq!(turns[3].input_tokens, 4_000);
    assert_eq!(turns[3].output_tokens, 80);
}

#[test]
fn project_sqlite_union_find_transitively_dedups_three_records_across_roots() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = test_pricing_catalog(&dir.path().join("cache"));

    let desk_a = vec![RawTurn {
        ts_secs: Some(1_795_002_000),
        ts_quality: TS_QUALITY_DB_MTIME,
        model_enum: 1669,
        response_model: Some("gemini-flash-worker-agy".to_string()),
        model_display_name: Some("Gemini Flash".to_string()),
        input_tokens: 1_000,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 100,
        thinking_tokens: 20,
        native_cost_usd: None,
        decode_speed: None,
        ttft_secs: None,
        response_id: Some("r-shared".to_string()),
        message_id: None,
        request_id: None,
    }];
    let cli_b = vec![RawTurn {
        ts_secs: Some(1_795_001_500),
        ts_quality: TS_QUALITY_STEP_PRIMARY,
        model_enum: 1669,
        response_model: Some("gemini-flash-worker-agy".to_string()),
        model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
        input_tokens: 2_000,
        cache_read_tokens: 500,
        cache_write_tokens: 0,
        output_tokens: 200,
        thinking_tokens: 50,
        native_cost_usd: None,
        decode_speed: Some(100.0),
        ttft_secs: Some(0.5),
        response_id: Some("r-shared".to_string()),
        message_id: None,
        request_id: Some("c-shared".to_string()),
    }];
    let desk_c = vec![RawTurn {
        ts_secs: Some(1_795_001_400),
        ts_quality: TS_QUALITY_STEP_PRIMARY,
        model_enum: 0,
        response_model: None,
        model_display_name: None,
        input_tokens: 1_500,
        cache_read_tokens: 0,
        cache_write_tokens: 100,
        output_tokens: 500,
        thinking_tokens: 120,
        native_cost_usd: None,
        decode_speed: Some(80.0),
        ttft_secs: Some(0.9),
        response_id: None,
        message_id: Some("m-shared".to_string()),
        request_id: Some("c-shared".to_string()),
    }];

    let (stats, events) = project_sqlite_conversations(
        [
            ("desktop", desk_a.as_slice()),
            ("cli", cli_b.as_slice()),
            ("desktop", desk_c.as_slice()),
        ],
        &TimeZoneSpec::utc(),
        &pricing,
    );

    assert_eq!(stats.db_files, 3);
    assert_eq!(stats.completed_turns, 1);
    assert_eq!(stats.ttft_samples, 1);
    assert_eq!(stats.total_output_tokens, 500);
    assert_eq!(stats.median_tok_per_sec, Some(100.0));
    assert_eq!(stats.median_ttft_secs, Some(0.5));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source, UsageSource::Cli);
    assert_eq!(events[0].input_tokens, 2_000);
    assert_eq!(events[0].cache_read_tokens, 500);
    assert_eq!(events[0].cache_write_tokens, 100);
    assert_eq!(events[0].output_tokens, 500);
    assert_eq!(events[0].thinking_tokens, 120);
    assert_eq!(events[0].model_group, "Gemini 4 Hydrogen (Orchestrator)");
    assert_eq!(events[0].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
}

#[test]
fn turn_pricer_learns_model_enum_without_generic_poisoning_and_poisons_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = test_pricing_catalog(&dir.path().join("cache"));
    let ts = Some(1_795_000_000_i64);
    let mk = |model_enum: u64, resp: Option<&str>, disp: Option<&str>| RawTurn {
        ts_secs: ts,
        ts_quality: TS_QUALITY_STEP_PRIMARY,
        model_enum,
        response_model: resp.map(str::to_string),
        model_display_name: disp.map(str::to_string),
        input_tokens: 1_000_000,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        output_tokens: 0,
        thinking_tokens: 0,
        native_cost_usd: None,
        decode_speed: None,
        ttft_secs: None,
        response_id: None,
        message_id: None,
        request_id: None,
    };

    let turns = vec![
        // Enum 1669: generic "Gemini Flash" + concrete Hydrogen must NOT poison 1669.
        mk(1669, Some("gemini-flash-worker-agy"), Some("Gemini Flash")),
        mk(
            1669,
            Some("gemini-flash-worker-agy"),
            Some("Gemini 4 Hydrogen (Orchestrator)"),
        ),
        mk(1669, None, None),
        // Enum 1418: "gemini-4-argon" + "gemini-4-argon-trial" resolve identically -> NOT poisoned.
        mk(1418, Some("gemini-4-argon"), Some("Gemini 4 Argon (High)")),
        mk(1418, Some("gemini-4-argon-trial"), None),
        mk(1418, None, None),
        // Enum 9999: genuine conflict Carbon vs Argon -> POISONED.
        mk(9999, Some("gemini-4-carbon"), Some("Gemini 4 Carbon")),
        mk(9999, Some("gemini-4-argon"), Some("Gemini 4 Argon")),
        mk(9999, None, None),
    ];

    let (_, events) =
        project_sqlite_conversations([("cli", turns.as_slice())], &TimeZoneSpec::utc(), &pricing);
    assert_eq!(events.len(), 9);

    // Bare enum 1669 compaction turn learns Hydrogen.
    assert_eq!(events[2].model_group, "Gemini 4 Hydrogen (Orchestrator)");
    assert_eq!(events[2].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!(events[2].cost_usd, Some(1.5));

    // Bare enum 1418 turn learns Argon.
    assert_eq!(events[5].model_group, "Gemini 4 Argon");
    assert_eq!(events[5].pricing_key.as_deref(), Some("gemini-4-argon"));
    assert_eq!(events[5].cost_usd, Some(4.0));

    // Poisoned enum 9999 bare turn remains unresolved and unpriced.
    assert_eq!(events[8].model_group, "model#9999");
    assert_eq!(events[8].pricing_key, None);
    assert_eq!(events[8].cost_usd, None);
}

#[test]
fn global_scan_filters_forks_aggregates_diagnostics_and_caches_with_wal_invalidation() {
    use crate::agy::protobuf::{
        encode_gen_blob, encode_step_blob, GenBlobSpec, RetrySpec, StepBlobSpec, UsageSpec,
    };

    let dir = tempfile::tempdir().unwrap();
    let cli_root = dir.path().join(".gemini/antigravity-cli");
    let conv_dir = cli_root.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();

    let parent_id = "11111111-1111-4111-8111-111111111111";
    let fork_id = "22222222-2222-4222-8222-222222222222";
    let fork_db = conv_dir.join(format!("{fork_id}.db"));

    // WAL-mode fork DB with cloned parent turn (parent DB deleted) + own turn + step_type 17/23 + retries.
    let conn = Connection::open(&fork_db).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB);
         CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (1, 17, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_100),
            origin_cascade_id: Some(parent_id),
            retry_records: vec![RetrySpec {
                error: Some("HTTP 429 cloned"),
                reason_code: 429,
                delay_secs: 5,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (2, 17, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_200),
            origin_cascade_id: Some(fork_id),
            ..Default::default()
        })],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (3, 23, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_250),
            origin_cascade_id: Some(fork_id),
            usage: Some(UsageSpec {
                model_enum: 1669,
                input_tok: 500,
                output_tok: 50,
                ..Default::default()
            }),
            retry_records: vec![RetrySpec {
                error: Some("No capacity available"),
                reason_code: 0,
                delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            origin_cascade_id: Some(parent_id),
            model_enum: 1669,
            resp_model: Some("gemini-4-hydrogen"),
            input_tok: 99_999,
            output_tok: 999,
            dur_secs: 1,
            ..Default::default()
        })],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![2],
            origin_cascade_id: Some(fork_id),
            model_enum: 1669,
            resp_model: Some("gemini-4-hydrogen"),
            input_tok: 1_000_000,
            output_tok: 100,
            dur_secs: 2,
            retry_records: vec![RetrySpec {
                error: Some("HTTP 429 quota reached"),
                reason_code: 429,
                delay_secs: 1,
                delay_nanos: 500_000_000,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();

    let roots = [("cli", cli_root)];
    let cache_dir = dir.path().join("cache");
    let pricing = test_pricing_catalog(&cache_dir);
    let stats_cache = cache_dir.join(STATS_SCAN_CACHE_FILE);

    // Cold scan: miss = 1, hit = 0; foreign parent rows excluded; own turns + diagnostics captured.
    let first = scan_sqlite_conversations_with_cache(
        &roots,
        &TimeZoneSpec::utc(),
        &pricing,
        Some(&stats_cache),
    );
    assert_eq!(first.cache_misses, 1);
    assert_eq!(first.cache_hits, 0);
    assert_eq!(first.events.len(), 2);
    assert_eq!(first.diagnostics.retry_count, 2);
    assert_eq!(first.diagnostics.retries_429, 1);
    assert_eq!(first.diagnostics.retries_503, 1);
    assert!((first.diagnostics.total_retry_delay_secs - 3.5).abs() < 1e-6);
    assert_eq!(first.diagnostics.error_steps, 1);
    assert_eq!(first.diagnostics.compaction_steps, 1);
    assert!(stats_cache.is_file());

    // Second scan on unchanged DB hits cache and preserves identical events & diagnostics.
    let second = scan_sqlite_conversations_with_cache(
        &roots,
        &TimeZoneSpec::utc(),
        &pricing,
        Some(&stats_cache),
    );
    assert_eq!(second.cache_hits, 1);
    assert_eq!(second.cache_misses, 0);
    assert_eq!(second.events.len(), 2);
    assert_eq!(second.diagnostics, first.diagnostics);

    // WAL-only mutation (writer stays open so new frame lands in -wal) invalidates cache.
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (3, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![2],
            origin_cascade_id: Some(fork_id),
            model_enum: 1669,
            resp_model: Some("gemini-4-hydrogen"),
            input_tok: 2_000,
            output_tok: 200,
            dur_secs: 2,
            ..Default::default()
        })],
    )
    .unwrap();
    let third = scan_sqlite_conversations_with_cache(
        &roots,
        &TimeZoneSpec::utc(),
        &pricing,
        Some(&stats_cache),
    );
    assert_eq!(third.cache_hits, 0);
    assert_eq!(third.cache_misses, 1);
    assert_eq!(third.events.len(), 3);
    drop(conn);
}

#[test]
fn extract_sqlite_db_data_dedups_mirrored_gen_and_step_retries_while_keeping_compaction_retries() {
    use crate::agy::protobuf::{
        encode_gen_blob, encode_step_blob, GenBlobSpec, RetrySpec, StepBlobSpec,
    };

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("mirrored_retries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB);
         CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
    )
    .unwrap();

    // Step 1 is covered by gen_metadata(1), and BOTH mirror the same 429 retry -> count ONCE.
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (1, 15, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_100),
            retry_records: vec![RetrySpec {
                error: Some("HTTP 429 rate limit"),
                reason_code: 429,
                delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
        [encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            model_enum: 1669,
            input_tok: 1_000,
            output_tok: 100,
            dur_secs: 1,
            retry_records: vec![RetrySpec {
                error: Some("HTTP 429 rate limit"),
                reason_code: 429,
                delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();

    // Step 2 is an uncovered compaction checkpoint (step_type = 23) with a 503 retry -> counted.
    conn.execute(
        "INSERT INTO steps (idx, step_type, metadata) VALUES (2, 23, ?1)",
        [encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_200),
            retry_records: vec![RetrySpec {
                error: Some("HTTP 503 overloaded"),
                reason_code: 503,
                delay_secs: 3,
                ..Default::default()
            }],
            ..Default::default()
        })],
    )
    .unwrap();

    let data = extract_sqlite_db_data(&conn, None, None).unwrap();
    assert_eq!(data.diagnostics.retry_count, 2);
    assert_eq!(data.diagnostics.retries_429, 1);
    assert_eq!(data.diagnostics.retries_503, 1);
    assert_eq!(data.diagnostics.retries_non_429_503(), 0);
    assert!((data.diagnostics.total_retry_delay_secs - 5.0).abs() < 1e-6);
    assert_eq!(data.diagnostics.compaction_steps, 1);
    assert!(!data.diagnostics.is_empty());
}
