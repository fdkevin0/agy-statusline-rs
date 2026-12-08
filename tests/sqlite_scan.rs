//! Real-SQLite integration tests for header readiness, fork exclusion, and WAL cache invalidation.

mod common;

use std::fs;

use agy_statusline::agy::db::{
    is_sqlite_db_ready_for_read, ConversationReader, SqliteConversationReader,
};
use agy_statusline::config::layout::{LayoutConfig, ThemeStyle, WidgetId};
use agy_statusline::stats::{ConversationStatsReport, StatsReport};
use common::{
    build_step_meta_with_origin, run_agy_json, run_statusline_stdin, save_test_config,
    seed_pricing_rate, unix_now_secs, ConvDbBuilder, TestGenSpec, TestRetrySpec,
};
use rusqlite::Connection;

#[test]
fn header_readiness_rejects_uninitialized_and_journaled_dbs_while_accepting_wal_and_non_wal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // 0-byte, short (<100 B), and non-SQLite magic files -> rejected.
    let zero_db = root.join("zero.db");
    fs::write(&zero_db, b"").unwrap();
    assert!(!is_sqlite_db_ready_for_read(&zero_db));

    let short_db = root.join("short.db");
    fs::write(&short_db, b"SQLite format 3\0short").unwrap();
    assert!(!is_sqlite_db_ready_for_read(&short_db));

    let bad_magic = root.join("bad_magic.db");
    fs::write(&bad_magic, [0x42u8; 100]).unwrap();
    assert!(!is_sqlite_db_ready_for_read(&bad_magic));

    // Uninitialized header (page_count=1, schema_cookie=0): rejected without WAL or with 32-byte header-only WAL;
    // accepted once WAL contains frames (>32 B).
    let mut uninit_hdr = [0u8; 100];
    uninit_hdr[0..16].copy_from_slice(b"SQLite format 3\0");
    uninit_hdr[18] = 1;
    uninit_hdr[19] = 1;
    uninit_hdr[28..32].copy_from_slice(&1u32.to_be_bytes());
    let uninit_db = root.join("uninit.db");
    fs::write(&uninit_db, uninit_hdr).unwrap();
    assert!(!is_sqlite_db_ready_for_read(&uninit_db));

    fs::write(root.join("uninit.db-wal"), [0u8; 32]).unwrap();
    assert!(!is_sqlite_db_ready_for_read(&uninit_db));

    fs::write(root.join("uninit.db-wal"), [0u8; 64]).unwrap();
    assert!(is_sqlite_db_ready_for_read(&uninit_db));

    // Valid finalized non-WAL DB -> accepted; active rollback journal -> rejected; 0-byte journal -> accepted.
    let non_wal = root.join("non_wal.db");
    let conn = Connection::open(&non_wal).unwrap();
    conn.execute(
        "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
        [],
    )
    .unwrap();
    drop(conn);
    assert!(is_sqlite_db_ready_for_read(&non_wal));

    let journal = root.join("non_wal.db-journal");
    fs::write(&journal, b"active-rollback-journal").unwrap();
    assert!(!is_sqlite_db_ready_for_read(&non_wal));

    fs::write(&journal, b"").unwrap();
    assert!(is_sqlite_db_ready_for_read(&non_wal));

    // Live WAL-mode DB with open writer and after close -> both accepted.
    let wal_db = root.join("live_wal.db");
    let wal_conn = Connection::open(&wal_db).unwrap();
    wal_conn
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             INSERT INTO gen_metadata (idx, data) VALUES (1, X'0102');",
        )
        .unwrap();
    assert!(is_sqlite_db_ready_for_read(&wal_db));
    drop(wal_conn);
    assert!(is_sqlite_db_ready_for_read(&wal_db));
}

#[cfg(unix)]
#[test]
fn header_readiness_rejects_symlinked_journal_and_db() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let valid_db = root.join("real.db");
    let conn = Connection::open(&valid_db).unwrap();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)", [])
        .unwrap();
    drop(conn);
    assert!(is_sqlite_db_ready_for_read(&valid_db));

    let sym_db = root.join("link.db");
    symlink(&valid_db, &sym_db).unwrap();
    assert!(!is_sqlite_db_ready_for_read(&sym_db));

    let dummy = root.join("empty_target");
    fs::write(&dummy, b"").unwrap();
    symlink(&dummy, root.join("real.db-journal")).unwrap();
    assert!(!is_sqlite_db_ready_for_read(&valid_db));
}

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
                max_context_tokens: 900_000,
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
                max_context_tokens: 256_000,
                dur_secs: 2,
                ttft_ms: 500,
                ..Default::default()
            },
        );

    // 1. Speed/context reader excludes cloned parent row.
    let meta = SqliteConversationReader::new(&cli_dir).conversation_metrics(fork_id);
    assert_eq!(meta.speed, Some(50.0));
    assert_eq!(meta.max_context_tokens, Some(256_000));

    // 2. Statusline CLI fallback session cost excludes cloned parent row ($0.25, NOT $9.25).
    let mut cfg = LayoutConfig::preset_addon();
    cfg.rows = vec![vec![WidgetId::Cost]];
    cfg.theme = ThemeStyle::Mono;
    save_test_config(home, &cfg);
    let payload = format!(r#"{{"agent_state":"idle","conversation_id":"{fork_id}"}}"#);
    let status_text = run_statusline_stdin(home, &[], &payload);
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
                max_context_tokens: 512_000,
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
            max_context_tokens: 512_000,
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
