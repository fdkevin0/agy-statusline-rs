//! Real-SQLite integration tests for fork exclusion and WAL cache invalidation.

mod common;

use std::fs;

use agy_statusline::config::layout::{LayoutConfig, ThemeStyle, WidgetId};
use agy_statusline::stats::{ConversationStatsReport, StatsReport};
use common::{
    build_step_meta_with_origin, run_agy_json, run_statusline_stdin, save_test_config,
    seed_pricing_rate, unix_now_secs, ConvDbBuilder, TestGenSpec, TestRetrySpec,
};

#[test]
fn fork_origin_cascade_id_excluded_across_statusline_cost_single_conv_and_global_stats() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_dir = home.join(".gemini/antigravity-cli");
    let parent_id = "aaaa1111-1111-4111-8111-111111111111";
    let fork_id = "bbbb2222-2222-4222-8222-222222222222";
    let now_secs = unix_now_secs();

    // Fork DB contains cloned parent turn + own turn (parent DB does NOT exist on disk).
    let parent_step = build_step_meta_with_origin(now_secs - 60, Some(parent_id));
    let fork_step = build_step_meta_with_origin(now_secs - 30, Some(fork_id));
    ConvDbBuilder::open(&cli_dir, fork_id)
        .step(1, 17, Some(&parent_step), None)
        .step(2, 15, Some(&fork_step), None)
        .gen(
            1,
            TestGenSpec {
                step_idx: 1,
                model_enum: 1669,
                resp_model: "gemini-4-hydrogen",
                disp_name: "Gemini 4 Hydrogen",
                origin_cascade_id: Some(parent_id),
                model_cost: Some(9.00),
                input_tok: 50_000,
                output_tok: 500,
                dur_secs: 1,
                ttft_ms: 500,
                ..Default::default()
            },
        )
        .gen(
            2,
            TestGenSpec {
                step_idx: 2,
                model_enum: 1669,
                resp_model: "gemini-4-hydrogen",
                disp_name: "Gemini 4 Hydrogen",
                origin_cascade_id: Some(fork_id),
                model_cost: Some(0.25),
                input_tok: 1_000,
                output_tok: 100,
                dur_secs: 2,
                ttft_ms: 500,
                ..Default::default()
            },
        );

    // 1. Statusline CLI speed & fallback session cost both exclude cloned parent row (50 tok/s, $0.25, NOT $9.25).
    let mut cfg = LayoutConfig::preset_addon();
    cfg.rows = vec![vec![WidgetId::Speed, WidgetId::Cost]];
    cfg.theme = ThemeStyle::Mono;
    save_test_config(home, &cfg);
    let payload = format!(r#"{{"agent_state":"idle","conversation_id":"{fork_id}"}}"#);
    let status_text = run_statusline_stdin(home, &[], &payload);
    assert!(status_text.contains("50 tok/s"), "{status_text}");
    assert!(status_text.contains("$0.25"), "{status_text}");
    assert!(!status_text.contains("$9.25"), "{status_text}");

    // 3. Single-conversation and global stats CLI both exclude cloned parent row.
    let single: ConversationStatsReport = run_agy_json(home, &["stats", fork_id, "--json"]);
    assert_eq!(single.totals.requests, 1);
    assert_eq!(single.totals.input_tokens, 1_000);
    assert!((single.totals.priced_usd - 0.25).abs() < 1e-6);

    let global: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(global.totals.requests, 1);
    assert_eq!(global.totals.input_tokens, 1_000);
    assert!((global.totals.priced_usd - 0.25).abs() < 1e-6);
}

#[test]
fn global_scan_cache_hit_dynamic_pricing_wal_invalidation_and_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_dir = home.join(".gemini/antigravity-cli");
    let conv_id = "cccc3333-3333-4333-8333-333333333333";
    let now_secs = unix_now_secs();
    let db_path = cli_dir.join(format!("conversations/{conv_id}.db"));

    // Seed live WAL-mode DB with step_type 17 (error), 23 (compaction), and 429/503 retries.
    let step_err = build_step_meta_with_origin(now_secs - 60, Some(conv_id));
    let step_compact = build_step_meta_with_origin(now_secs - 40, Some(conv_id));
    let retries = [
        TestRetrySpec {
            error: Some("HTTP 429 RESOURCE_EXHAUSTED"),
            reason_code: 429,
            delay_ms: 1_500,
        },
        TestRetrySpec {
            error: Some("503 UNAVAILABLE overloaded"),
            reason_code: 0,
            delay_ms: 2_000,
        },
    ];
    let mut db = ConvDbBuilder::open(&cli_dir, conv_id);
    db.wal()
        .step(1, 17, Some(&step_err), None)
        .step(2, 23, Some(&step_compact), None)
        .gen(
            1,
            TestGenSpec {
                step_idx: 1,
                model_enum: 1669,
                resp_model: "gemini-4-hydrogen",
                disp_name: "Gemini 4 Hydrogen",
                origin_cascade_id: Some(conv_id),
                input_tok: 1_000_000,
                output_tok: 200,
                dur_secs: 2,
                ttft_ms: 500,
                retries: &retries,
                ..Default::default()
            },
        );

    // Run 1: $1.00/Mtok populates stats_scan_cache.pb with raw turns and diagnostics.
    seed_pricing_rate(home, "gemini-4-hydrogen", 1.0);
    let rep1: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(rep1.totals.requests, 1);
    assert!((rep1.totals.priced_usd - 1.0).abs() < 1e-6);
    assert_eq!(rep1.diagnostics.retry_count, 2);
    assert_eq!(rep1.diagnostics.retries_429, 1);
    assert_eq!(rep1.diagnostics.retries_503, 1);
    assert_eq!(rep1.diagnostics.error_steps, 1);
    assert_eq!(rep1.diagnostics.compaction_steps, 1);
    assert!((rep1.diagnostics.total_retry_delay_secs - 3.5).abs() < 1e-6);

    let cache_path = home.join("cache/agy-statusline/stats_scan_cache.pb");
    assert!(cache_path.is_file(), "stats_scan_cache.pb should exist");
    let cache_size_populated = fs::metadata(&cache_path).unwrap().len();
    assert!(cache_size_populated > 0);

    // Run 2: repricing to $3.00/Mtok hits cached raw turns dynamically without rescanning.
    seed_pricing_rate(home, "gemini-4-hydrogen", 3.0);
    let rep2: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(rep2.totals.requests, 1);
    assert!((rep2.totals.priced_usd - 3.0).abs() < 1e-6);
    assert_eq!(rep2.diagnostics, rep1.diagnostics);

    // Run 3: WAL mutation on open writer invalidates cache and picks up turn 2 ($6.00 total).
    db.gen(
        2,
        TestGenSpec {
            step_idx: 1,
            model_enum: 1669,
            resp_model: "gemini-4-hydrogen",
            disp_name: "Gemini 4 Hydrogen",
            origin_cascade_id: Some(conv_id),
            input_tok: 1_000_000,
            output_tok: 200,
            dur_secs: 2,
            ttft_ms: 500,
            ..Default::default()
        },
    );
    let rep3: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(rep3.totals.requests, 2);
    assert!((rep3.totals.priced_usd - 6.0).abs() < 1e-6);

    // Run 4: deleting DB prunes its entry from stats_scan_cache.pb.
    drop(db);
    fs::remove_file(&db_path).unwrap();
    let rep4: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(rep4.totals.requests, 0);
    let cache_size_pruned = fs::metadata(&cache_path).unwrap().len();
    assert!(
        cache_size_pruned < cache_size_populated,
        "pruned cache ({cache_size_pruned} B) should shrink below {cache_size_populated} B"
    );
}
