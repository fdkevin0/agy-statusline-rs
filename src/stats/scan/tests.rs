use std::fs;

use super::*;
use crate::agy::protobuf::{encode_gen_blob, GenBlobSpec, RetrySpec, StepBlobSpec, UsageSpec};
use crate::stats::collect_stats_with_tz;
use crate::stats::metric::StatsMetric;
use crate::stats::render::render_stats_report_with_metric;
use crate::stats::test_util::{
    build_gen_blob, gen_spec, retry_spec, rfc3339, step_origin, test_pricing_catalog, ConvDbBuilder,
};

fn raw_turn(model_enum: u64, resp: Option<&str>, disp: Option<&str>) -> RawTurn {
    RawTurn {
        ts_secs: Some(1_795_000_000),
        ts_quality: TS_QUALITY_STEP_PRIMARY,
        model_enum,
        response_model: resp.map(str::to_string),
        model_display_name: disp.map(str::to_string),
        input_tokens: 1_000_000,
        ..Default::default()
    }
}

#[test]
fn derive_model_name_is_dynamic_and_strips_only_effort_suffixes() {
    let d = derive_model_name;
    assert_eq!(
        d(Some("Model Alpha (Medium)"), Some("model-alpha"), 1526),
        "Model Alpha"
    );
    assert_eq!(
        d(Some("Model Alpha (High)"), Some("model-alpha"), 1525),
        "Model Alpha"
    );
    assert_eq!(
        d(
            Some("Gemini 3.5 Flash (Extra Low)"),
            Some("gemini-3.5-flash-extra-low"),
            1527
        ),
        "Gemini 3.5 Flash"
    );
    assert_eq!(
        d(
            Some("Gemini 3.5 Flash (xLow)"),
            Some("gemini-3.5-flash-xlow"),
            1528
        ),
        "Gemini 3.5 Flash"
    );
    assert!(crate::agy::model::is_effort_modifier_token("extralow"));
    assert!(crate::agy::model::is_effort_modifier_token("xlow"));
    assert_eq!(
        d(Some("Orchestrator (TierA)"), Some("pro-orchestrator"), 1667),
        "Orchestrator (TierA)"
    );
    assert_eq!(
        d(
            Some("Orchestrator (TierB)"),
            Some("pro-orchestrator-b"),
            1681
        ),
        "Orchestrator (TierB)"
    );
    assert_eq!(
        d(
            Some("Worker Alpha (Orchestrator)"),
            Some("worker-agy"),
            1669
        ),
        "Worker Alpha (Orchestrator)"
    );
    assert_eq!(d(None, Some("worker-tiered"), 1322), "worker-tiered");
    assert_eq!(d(None, None, 1999), "model#1999");
    assert_eq!(d(None, None, 0), "unknown");
    assert_eq!(
        d(Some("Claude Opus 4.6 (High Thinking)"), None, 1),
        "Claude Opus 4.6"
    );
    assert_eq!(
        d(Some("Claude Sonnet 4.6 (Thinking)"), None, 1),
        "Claude Sonnet 4.6 (Thinking)"
    );
    assert_eq!(
        d(Some("Gemini 4 Carbon (XHigh)"), None, 1),
        "Gemini 4 Carbon"
    );
}

#[test]
fn scans_empty_home_and_falls_back_to_db_mtime_when_step_missing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let now = rfc3339("2026-11-18T12:00:00Z") as u64;

    let empty = collect_stats_with_tz(home, None, now, &TimeZoneSpec::utc());
    assert_eq!((empty.totals.requests, empty.sqlite.db_files), (0, 0));
    let mut out = Vec::new();
    render_stats_report_with_metric(&empty, StatsMetric::Total, None, true, true, &mut out)
        .unwrap();
    let txt = String::from_utf8(out).unwrap();
    assert!(!txt.contains('\x1b'));
    assert!(
        txt.contains("Activity (20w): no activity | Less .. == -- ## ** More"),
        "{txt}"
    );
    assert!(txt.contains("       Jul         Aug            Sep         Oct         Nov"));
    assert!(txt.contains("  Mon  .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .."));
    assert!(txt.contains("  Sun  .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .. .."));
    assert!(txt.contains("Models: none recorded"));

    let cli_dir = home.join(".gemini/antigravity-cli");
    let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    ConvDbBuilder::gen_only_in(&cli_dir, uuid).gen_blob(
        1,
        build_gen_blob(None, 10, "tiny-model", "", 100, 200, 100, 40, 2, 1000, None),
    );
    let conv_dir = cli_dir.join("conversations");
    fs::write(conv_dir.join(format!("{uuid}.db-wal")), b"junk").unwrap();
    fs::write(conv_dir.join("not-a-uuid.db"), b"junk").unwrap();

    let pop = collect_stats_with_tz(home, None, now, &TimeZoneSpec::utc());
    assert_eq!(
        (
            pop.sqlite.db_files,
            pop.sqlite.completed_turns,
            pop.windows.all_time.requests
        ),
        (1, 1, 1)
    );
    assert_eq!(pop.models[0].model, "tiny-model");
}

#[test]
fn project_sqlite_infers_unambiguous_response_model_without_crossing_ambiguous_or_explicit_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = test_pricing_catalog(&dir.path().join("cache"));
    let mk = |resp: &str, disp: Option<&str>| raw_turn(0, Some(resp), disp);

    let turns = vec![
        mk(
            "gemini-flash-worker-agy",
            Some("Gemini 4 Hydrogen (Orchestrator)"),
        ),
        mk("gemini-flash-worker-agy", Some("Gemini Flash")),
        mk("gemini-pro-orchestrator", Some("Orchestrator (Carbon)")),
        mk("gemini-pro-orchestrator", Some("Orchestrator (Argon)")),
        mk("gemini-pro-orchestrator", None),
        mk("custom-orchestrator", Some("Orchestrator (Carbon)")),
        mk("custom-orchestrator", Some("Orchestrator (Xenon)")),
        mk("custom-orchestrator", None),
        mk("shared-worker-id", Some("Gemini 4 Hydrogen (Orchestrator)")),
        mk("shared-worker-id", Some("Gemini 5 Plasma (Orchestrator)")),
        mk("shared-worker-id", Some("Gemini Flash")),
    ];

    let (_, ev) =
        project_sqlite_conversations([("cli", turns.as_slice())], &TimeZoneSpec::utc(), &pricing);
    let kc = |i: usize| (ev[i].pricing_key.as_deref(), ev[i].cost_usd);
    assert_eq!(ev.len(), 11);
    assert_eq!(kc(0), (Some("gemini-4-hydrogen"), Some(1.5)));
    assert_eq!(kc(1), (Some("gemini-4-hydrogen"), Some(1.5)));
    assert_eq!(ev[2].pricing_key.as_deref(), Some("gemini-4-carbon"));
    assert_eq!(ev[3].pricing_key.as_deref(), Some("gemini-4-argon"));
    assert_eq!(kc(4), (None, None));
    assert_eq!(ev[5].pricing_key.as_deref(), Some("gemini-4-carbon"));
    assert_eq!((kc(6), kc(7)), ((None, None), (None, None)));
    assert_eq!(ev[8].pricing_key.as_deref(), Some("gemini-4-hydrogen"));
    assert_eq!((kc(9), kc(10)), ((None, None), (None, None)));
}

#[test]
fn extract_sqlite_db_turns_merges_steps_f9_f28_f17_and_suppresses_keyless_covered_steps() {
    let dir = tempfile::tempdir().unwrap();
    let conn = ConvDbBuilder::open(&dir.path().join("conv.db"))
        .trajectory_meta(1_795_000_000)
        .step_spec(
            1,
            0,
            StepBlobSpec {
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
            },
        )
        .step_spec(
            2,
            0,
            StepBlobSpec {
                secondary_created_at_secs: Some(1_795_000_200),
                usage: Some(UsageSpec {
                    model_enum: 1669,
                    input_tok: 4_000,
                    output_tok: 80,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .gen(
            1,
            GenBlobSpec {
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
                ..gen_spec(
                    1,
                    1669,
                    "gemini-flash-worker-agy",
                    "Gemini 4 Hydrogen (Orchestrator)",
                    (1_200, 0, 200),
                )
            },
        )
        .gen(
            2,
            GenBlobSpec {
                response_id: Some("r-traj-fallback"),
                ..gen_spec(99, 1418, "gemini-4-argon", "Gemini 4 Argon", (500, 0, 50))
            },
        )
        .into_conn();

    let t = extract_sqlite_db_turns(&conn, Some(1_795_000_999), None).unwrap();
    assert_eq!(t.len(), 4);
    assert_eq!(
        (
            t[0].ts_secs,
            t[0].ts_quality,
            t[0].input_tokens,
            t[0].output_tokens
        ),
        (Some(1_795_000_100), TS_QUALITY_STEP_PRIMARY, 1_200, 300)
    );
    assert_eq!(
        (t[0].response_id.as_deref(), t[0].request_id.as_deref()),
        (Some("r1"), Some("c1"))
    );
    assert_eq!(
        (
            t[0].model_display_name.as_deref(),
            t[0].decode_speed,
            t[0].ttft_secs
        ),
        (
            Some("Gemini 4 Hydrogen (Orchestrator)"),
            Some(100.0),
            Some(0.5)
        )
    );

    assert_eq!(
        (
            t[1].model_enum,
            t[1].response_model.as_deref(),
            t[1].model_display_name.as_deref(),
            t[1].input_tokens
        ),
        (1418, None, None, 600)
    );
    assert_eq!(
        (t[2].ts_secs, t[2].ts_quality),
        (Some(1_795_000_000), TS_QUALITY_TRAJECTORY)
    );
    assert_eq!(
        (
            t[3].ts_secs,
            t[3].ts_quality,
            t[3].model_enum,
            t[3].input_tokens,
            t[3].output_tokens
        ),
        (Some(1_795_000_200), TS_QUALITY_SECONDARY, 1669, 4_000, 80)
    );
}

#[test]
fn project_sqlite_union_find_transitively_dedups_three_records_across_roots() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = test_pricing_catalog(&dir.path().join("cache"));

    let desk_a = [RawTurn {
        ts_secs: Some(1_795_002_000),
        ts_quality: TS_QUALITY_DB_MTIME,
        input_tokens: 1_000,
        output_tokens: 100,
        thinking_tokens: 20,
        response_id: Some("r-shared".to_string()),
        ..raw_turn(1669, Some("gemini-flash-worker-agy"), Some("Gemini Flash"))
    }];
    let cli_b = [RawTurn {
        ts_secs: Some(1_795_001_500),
        input_tokens: 2_000,
        cache_read_tokens: 500,
        output_tokens: 200,
        thinking_tokens: 50,
        decode_speed: Some(100.0),
        ttft_secs: Some(0.5),
        response_id: Some("r-shared".to_string()),
        request_id: Some("c-shared".to_string()),
        ..raw_turn(
            1669,
            Some("gemini-flash-worker-agy"),
            Some("Gemini 4 Hydrogen (Orchestrator)"),
        )
    }];
    let desk_c = [RawTurn {
        ts_secs: Some(1_795_001_400),
        input_tokens: 1_500,
        cache_write_tokens: 100,
        output_tokens: 500,
        thinking_tokens: 120,
        decode_speed: Some(80.0),
        ttft_secs: Some(0.9),
        message_id: Some("m-shared".to_string()),
        request_id: Some("c-shared".to_string()),
        ..raw_turn(0, None, None)
    }];

    let (st, ev) = project_sqlite_conversations(
        [
            ("desktop", desk_a.as_slice()),
            ("cli", cli_b.as_slice()),
            ("desktop", desk_c.as_slice()),
        ],
        &TimeZoneSpec::utc(),
        &pricing,
    );
    assert_eq!(
        (
            st.db_files,
            st.completed_turns,
            st.ttft_samples,
            st.total_output_tokens
        ),
        (3, 1, 1, 500)
    );
    assert_eq!(
        (st.median_tok_per_sec, st.median_ttft_secs, ev.len()),
        (Some(100.0), Some(0.5), 1)
    );
    assert_eq!(
        (
            ev[0].source,
            ev[0].input_tokens,
            ev[0].cache_read_tokens,
            ev[0].cache_write_tokens,
            ev[0].output_tokens,
            ev[0].thinking_tokens
        ),
        (UsageSource::Cli, 2_000, 500, 100, 500, 120)
    );
    assert_eq!(
        (ev[0].model_group.as_str(), ev[0].pricing_key.as_deref()),
        (
            "Gemini 4 Hydrogen (Orchestrator)",
            Some("gemini-4-hydrogen")
        )
    );
}

#[test]
fn turn_pricer_learns_model_enum_without_generic_poisoning_and_poisons_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let pricing = test_pricing_catalog(&dir.path().join("cache"));

    let turns = vec![
        raw_turn(1669, Some("gemini-flash-worker-agy"), Some("Gemini Flash")),
        raw_turn(
            1669,
            Some("gemini-flash-worker-agy"),
            Some("Gemini 4 Hydrogen (Orchestrator)"),
        ),
        raw_turn(1669, None, None),
        raw_turn(1418, Some("gemini-4-argon"), Some("Gemini 4 Argon (High)")),
        raw_turn(1418, Some("gemini-4-argon-trial"), None),
        raw_turn(1418, None, None),
        raw_turn(9999, Some("gemini-4-carbon"), Some("Gemini 4 Carbon")),
        raw_turn(9999, Some("gemini-4-argon"), Some("Gemini 4 Argon")),
        raw_turn(9999, None, None),
    ];

    let (_, ev) =
        project_sqlite_conversations([("cli", turns.as_slice())], &TimeZoneSpec::utc(), &pricing);
    let info = |i: usize| {
        (
            ev[i].model_group.as_str(),
            ev[i].pricing_key.as_deref(),
            ev[i].cost_usd,
        )
    };
    assert_eq!(ev.len(), 9);
    assert_eq!(
        info(2),
        (
            "Gemini 4 Hydrogen (Orchestrator)",
            Some("gemini-4-hydrogen"),
            Some(1.5)
        )
    );
    assert_eq!(
        info(5),
        ("Gemini 4 Argon", Some("gemini-4-argon"), Some(4.0))
    );
    assert_eq!(info(8), ("model#9999", None, None));
}

#[test]
fn global_scan_filters_forks_aggregates_diagnostics_and_caches_with_wal_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let cli_root = dir.path().join(".gemini/antigravity-cli");
    let parent_id = "11111111-1111-4111-8111-111111111111";
    let fork_id = "22222222-2222-4222-8222-222222222222";

    let conn = ConvDbBuilder::open_in(&cli_root, fork_id)
        .wal()
        .step_spec(
            1,
            17,
            StepBlobSpec {
                retry_records: vec![retry_spec("HTTP 429 cloned", 429, 5)],
                ..step_origin(1_795_000_100, Some(parent_id))
            },
        )
        .step_spec(2, 17, step_origin(1_795_000_200, Some(fork_id)))
        .step_spec(
            3,
            23,
            StepBlobSpec {
                usage: Some(UsageSpec {
                    model_enum: 1669,
                    input_tok: 500,
                    output_tok: 50,
                    ..Default::default()
                }),
                retry_records: vec![retry_spec("No capacity available", 0, 2)],
                ..step_origin(1_795_000_250, Some(fork_id))
            },
        )
        .gen(
            1,
            GenBlobSpec {
                origin_cascade_id: Some(parent_id),
                dur_secs: 1,
                ..gen_spec(1, 1669, "gemini-4-hydrogen", "", (99_999, 0, 999))
            },
        )
        .gen(
            2,
            GenBlobSpec {
                origin_cascade_id: Some(fork_id),
                dur_secs: 2,
                retry_records: vec![RetrySpec {
                    delay_nanos: 500_000_000,
                    ..retry_spec("HTTP 429 quota reached", 429, 1)
                }],
                ..gen_spec(2, 1669, "gemini-4-hydrogen", "", (1_000_000, 0, 100))
            },
        )
        .into_conn();

    let roots = [("cli", cli_root)];
    let cache_dir = dir.path().join("cache");
    let pricing = test_pricing_catalog(&cache_dir);
    let stats_cache = cache_dir.join(STATS_SCAN_CACHE_FILE);
    let scan = || {
        scan_sqlite_conversations_with_cache(
            &roots,
            &TimeZoneSpec::utc(),
            &pricing,
            Some(&stats_cache),
        )
    };

    let first = scan();
    assert_eq!(
        (first.cache_misses, first.cache_hits, first.events.len()),
        (1, 0, 2)
    );
    let d = &first.diagnostics;
    assert_eq!(
        (
            d.retry_count,
            d.retries_429,
            d.retries_503,
            d.error_steps,
            d.compaction_steps
        ),
        (2, 1, 1, 1, 1)
    );
    assert!((d.total_retry_delay_secs - 3.5).abs() < 1e-6);
    assert!(stats_cache.is_file());

    let second = scan();
    assert_eq!(
        (second.cache_hits, second.cache_misses, second.events.len()),
        (1, 0, 2)
    );
    assert_eq!(second.diagnostics, first.diagnostics);

    // WAL-only mutation (writer stays open) invalidates cache.
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (3, ?1)",
        [encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(fork_id),
            dur_secs: 2,
            ..gen_spec(2, 1669, "gemini-4-hydrogen", "", (2_000, 0, 200))
        })],
    )
    .unwrap();
    let third = scan();
    assert_eq!(
        (third.cache_hits, third.cache_misses, third.events.len()),
        (0, 1, 3)
    );
    drop(conn);
}

#[test]
fn extract_sqlite_db_data_dedups_mirrored_gen_and_step_retries_while_keeping_compaction_retries() {
    let dir = tempfile::tempdir().unwrap();
    let conn = ConvDbBuilder::open(&dir.path().join("mirrored_retries.db"))
        .step_spec(
            1,
            15,
            StepBlobSpec {
                retry_records: vec![retry_spec("HTTP 429 rate limit", 429, 2)],
                ..step_origin(1_795_000_100, None)
            },
        )
        .gen(
            1,
            GenBlobSpec {
                dur_secs: 1,
                retry_records: vec![retry_spec("HTTP 429 rate limit", 429, 2)],
                ..gen_spec(1, 1669, "", "", (1_000, 0, 100))
            },
        )
        .step_spec(
            2,
            23,
            StepBlobSpec {
                retry_records: vec![retry_spec("HTTP 503 overloaded", 503, 3)],
                ..step_origin(1_795_000_200, None)
            },
        )
        .into_conn();

    let d = extract_sqlite_db_data(&conn, None, None)
        .unwrap()
        .diagnostics;
    assert_eq!(
        (
            d.retry_count,
            d.retries_429,
            d.retries_503,
            d.retries_non_429_503(),
            d.compaction_steps
        ),
        (2, 1, 1, 0, 1)
    );
    assert!((d.total_retry_delay_secs - 5.0).abs() < 1e-6);
    assert!(!d.is_empty());
}
