use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use crate::stats::metric::StatsMetric;
use crate::stats::pricing::PricingCatalog;
use crate::stats::scan::collect_conversation_stats_report;
use crate::stats::scan::tests::test_pricing_catalog;
use crate::stats::test_helpers::build_gen_blob;
use crate::sys::time::TimeZoneSpec;

fn seed_cost_db(cli_dir: &Path, uuid: &str, idx: i64, blob: impl AsRef<[u8]>) {
    let db_path = cli_dir.join("conversations").join(format!("{uuid}.db"));
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(&db_path).unwrap();
    conn.execute(
        "CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
        rusqlite::params![idx, blob.as_ref()],
    )
    .unwrap();
}

fn lookup_hit_cost(lookup: &CostCacheLookup) -> Option<ConversationCost> {
    match lookup {
        CostCacheLookup::Hit(cost) => *cost,
        CostCacheLookup::Miss(_) => None,
    }
}

fn set_file_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

fn make_dummy_shard(id: &str, usd: f64) -> ConvCostShard {
    ConvCostShard {
        schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
        cli_dir: "/isolated/cli".to_string(),
        conversation_id: id.to_string(),
        complete: true,
        conv_dir_mtime: None,
        summaries_fp: None,
        topology_checked_at: 100,
        pricing_fp: PricingFileFingerprint::default(),
        cost: Some(ConversationCost {
            total_usd: Some(usd),
            subagent_usd: None,
            unpriced_turns: 0,
        }),
        strings: Vec::new(),
        tuple_rates: Vec::new(),
        parent: DbSlotState::Absent,
        descendants: BTreeMap::new(),
    }
}

#[test]
fn estimate_conversation_cost_aggregates_descendant_subagents_and_guards_cycles() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";
    let grandchild = "33333333-3333-4333-8333-333333333333";
    let missing_child = "44444444-4444-4444-8444-444444444444";
    let unrelated = "55555555-5555-4555-8555-555555555555";
    let pricing = PricingCatalog::default();

    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-parent", "", 100, 0, 50, 0, 1, 100, Some(0.10)),
    );
    seed_cost_db(
        &cli_dir,
        child,
        1,
        build_gen_blob(None, 10, "m-child", "", 100, 0, 50, 0, 1, 100, Some(0.20)),
    );
    seed_cost_db(
        &cli_dir,
        grandchild,
        1,
        build_gen_blob(None, 10, "m-grand", "", 100, 0, 50, 0, 1, 100, Some(0.15)),
    );
    seed_cost_db(
        &cli_dir,
        grandchild,
        2,
        build_gen_blob(None, 10, "m-unpriced", "", 100, 0, 50, 0, 1, 100, None),
    );
    seed_cost_db(
        &cli_dir,
        unrelated,
        1,
        build_gen_blob(None, 10, "m-other", "", 100, 0, 50, 0, 1, 100, Some(9.99)),
    );

    let parent_only = estimate_conversation_cost_usd(&cli_dir, parent, &pricing).unwrap();
    assert_eq!(parent_only.total_usd, Some(0.1));
    assert_eq!(parent_only.subagent_usd, None);
    assert_eq!(parent_only.unpriced_turns, 0);

    let summaries = Connection::open(cli_dir.join("conversation_summaries.db")).unwrap();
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
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 2)",
            [grandchild, child],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [missing_child, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [parent, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 3)",
            [parent, grandchild],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES ('not-a-uuid', ?1, 1)",
            [parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, NULL, 0)",
            [unrelated],
        )
        .unwrap();
    drop(summaries);

    let combined = estimate_conversation_cost_usd(&cli_dir, parent, &pricing).unwrap();
    assert_eq!(combined.total_usd, Some(0.45));
    assert_eq!(combined.subagent_usd, Some(0.35));
    assert_eq!(combined.unpriced_turns, 1);
}

#[test]
fn estimate_conversation_cost_uses_turn_pricer_for_compaction_and_worker_inference() {
    use crate::agy::protobuf::{
        encode_gen_blob, encode_step_blob, GenBlobSpec, StepBlobSpec, UsageSpec,
    };

    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let pricing = test_pricing_catalog(&dir.path().join("cache"));
    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";

    let parent_db = cli_dir.join("conversations").join(format!("{parent}.db"));
    fs::create_dir_all(parent_db.parent().unwrap()).unwrap();
    let pconn = Connection::open(&parent_db).unwrap();
    pconn
        .execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
    pconn
        .execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [encode_gen_blob(GenBlobSpec {
                step_indices: vec![1],
                model_enum: 1669,
                resp_model: Some("gemini-flash-worker-agy"),
                disp_name: Some("Gemini 4 Hydrogen (Orchestrator)"),
                input_tok: 1_000_000,
                ..Default::default()
            })],
        )
        .unwrap();
    pconn
        .execute(
            "INSERT INTO steps (idx, metadata) VALUES (2, ?1)",
            [encode_step_blob(StepBlobSpec {
                created_at_secs: Some(1_795_000_000),
                usage: Some(UsageSpec {
                    model_enum: 1669,
                    input_tok: 1_000_000,
                    ..Default::default()
                }),
                ..Default::default()
            })],
        )
        .unwrap();
    drop(pconn);

    seed_cost_db(
        &cli_dir,
        child,
        1,
        encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            model_enum: 0,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini Flash"),
            input_tok: 1_000_000,
            ..Default::default()
        }),
    );

    let summaries = Connection::open(cli_dir.join("conversation_summaries.db")).unwrap();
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

    let est = estimate_conversation_cost_usd(&cli_dir, parent, &pricing).unwrap();
    assert_eq!(est.total_usd, Some(4.5));
    assert_eq!(est.subagent_usd, Some(1.5));
    assert_eq!(est.unpriced_turns, 0);
}

#[cfg(unix)]
#[test]
fn db_file_fingerprint_tracks_ctime_and_zeros_idle_wal_ctime() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let wal_path = dir.path().join("test.db-wal");
    fs::write(&db_path, b"sqlite-bytes").unwrap();

    let fp_no_wal = db_file_fingerprint(&db_path).unwrap();
    assert!(fp_no_wal.db_ctime_secs > 0);
    assert_eq!(fp_no_wal.wal_ctime_secs, 0);
    assert_eq!(fp_no_wal.wal_ctime_nanos, 0);

    fs::write(&wal_path, b"").unwrap();
    let fp_empty_wal = db_file_fingerprint(&db_path).unwrap();
    assert_eq!(fp_empty_wal, fp_no_wal);

    fs::write(&wal_path, b"wal-frame").unwrap();
    let fp_active_wal = db_file_fingerprint(&db_path).unwrap();
    assert!(fp_active_wal.wal_ctime_secs > 0);
    assert_ne!(fp_active_wal, fp_no_wal);

    let mut altered = fp_no_wal;
    altered.db_ctime_secs = altered.db_ctime_secs.saturating_sub(1);
    assert_ne!(altered, fp_no_wal);
}

#[test]
fn sharded_cost_cache_prunes_oldest_mru_shards() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path();
    let id1 = "11111111-1111-4111-8111-111111111111";
    let id2 = "22222222-2222-4222-8222-222222222222";
    let id3 = "33333333-3333-4333-8333-333333333333";

    let mut s1 = make_dummy_shard(id1, 1.0);
    write_cost_shard_with_limit(cache_dir, &mut s1, true, 2);
    set_file_mtime(&cache_dir.join(shard_filename(id1)), 1_000);

    let mut s2 = make_dummy_shard(id2, 2.0);
    write_cost_shard_with_limit(cache_dir, &mut s2, true, 2);
    set_file_mtime(&cache_dir.join(shard_filename(id2)), 2_000);

    let mut s3 = make_dummy_shard(id3, 3.0);
    write_cost_shard_with_limit(cache_dir, &mut s3, true, 2);

    assert!(!cache_dir.join(shard_filename(id1)).exists());
    assert!(cache_dir.join(shard_filename(id2)).exists());
    assert!(cache_dir.join(shard_filename(id3)).exists());
}

#[test]
fn estimate_conversation_cost_excludes_cloned_fork_turns() {
    use crate::agy::protobuf::{encode_gen_blob, GenBlobSpec};

    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let pricing = PricingCatalog::default();
    let parent_id = "11111111-1111-4111-8111-111111111111";
    let fork_id = "22222222-2222-4222-8222-222222222222";

    seed_cost_db(
        &cli_dir,
        fork_id,
        1,
        encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(parent_id),
            model_enum: 10,
            resp_model: Some("m-parent"),
            input_tok: 100,
            output_tok: 50,
            model_cost: Some(9.00),
            ..Default::default()
        }),
    );
    seed_cost_db(
        &cli_dir,
        fork_id,
        2,
        encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(fork_id),
            model_enum: 10,
            resp_model: Some("m-fork"),
            input_tok: 100,
            output_tok: 50,
            model_cost: Some(0.25),
            ..Default::default()
        }),
    );

    let est = estimate_conversation_cost_usd(&cli_dir, fork_id, &pricing).unwrap();
    assert_eq!(est.total_usd, Some(0.25));
    assert_eq!(est.subagent_usd, None);
    assert_eq!(est.unpriced_turns, 0);
}

#[test]
fn scan_budget_converges_progressively_with_exact_parity_and_incremental_rescan() {
    use crate::agy::protobuf::{encode_gen_blob, GenBlobSpec};

    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    let pricing = test_pricing_catalog(&cache_dir);
    let pricing_fp = crate::stats::pricing_cache_fingerprint(Some(&cache_dir));
    let now = 1_795_000_000u64;

    let parent = "10000000-0000-4000-8000-000000000000";
    let d1 = "10000000-0000-4000-8000-000000000001";
    let d2 = "10000000-0000-4000-8000-000000000002";
    let d3 = "10000000-0000-4000-8000-000000000003";
    let d4 = "10000000-0000-4000-8000-000000000004";
    let d5 = "10000000-0000-4000-8000-000000000005";

    // Parent has concrete Hydrogen turn + shared-turn identity duplicated in d1.
    seed_cost_db(
        &cli_dir,
        parent,
        1,
        encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            model_enum: 1669,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini 4 Hydrogen (Orchestrator)"),
            input_tok: 1_000_000,
            response_id: Some("shared-turn"),
            ..Default::default()
        }),
    );
    // d1 duplicates shared-turn (must dedup to parent) + own generic worker turn (inferred via TurnPricer).
    seed_cost_db(
        &cli_dir,
        d1,
        1,
        encode_gen_blob(GenBlobSpec {
            step_indices: vec![1],
            model_enum: 0,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini Flash"),
            input_tok: 1_000_000,
            response_id: Some("shared-turn"),
            ..Default::default()
        }),
    );
    seed_cost_db(
        &cli_dir,
        d1,
        2,
        encode_gen_blob(GenBlobSpec {
            step_indices: vec![2],
            model_enum: 0,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini Flash"),
            input_tok: 500_000,
            ..Default::default()
        }),
    );
    seed_cost_db(
        &cli_dir,
        d2,
        1,
        build_gen_blob(None, 10, "m-d2", "", 100, 0, 50, 0, 1, 100, Some(0.111_111)),
    );
    seed_cost_db(
        &cli_dir,
        d3,
        1,
        build_gen_blob(None, 10, "m-d3", "", 100, 0, 50, 0, 1, 100, Some(0.222_222)),
    );
    seed_cost_db(
        &cli_dir,
        d4,
        1,
        build_gen_blob(None, 10, "m-d4", "", 100, 0, 50, 0, 1, 100, Some(0.333_333)),
    );
    seed_cost_db(
        &cli_dir,
        d5,
        1,
        build_gen_blob(None, 10, "m-d5", "", 100, 0, 50, 0, 1, 100, Some(0.444_444)),
    );

    let summaries_path = cli_dir.join("conversation_summaries.db");
    let summaries = Connection::open(&summaries_path).unwrap();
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
            [d1, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [d2, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [d3, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [d4, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [d5, parent],
        )
        .unwrap();
    drop(summaries);

    // Tick 1: MaxDbs(2) scans parent + d1 -> partial persisted, cost = None.
    let (cost1, stats1) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now,
        5,
        ScanBudget::MaxDbs(2),
    );
    assert_eq!(cost1, None);
    assert!(!stats1.complete);
    assert!(stats1.parent_opened);
    assert!(stats1.summaries_opened);
    assert_eq!(stats1.descendants_opened, 1);

    // Tick 2: MaxDbs(2) resumes at d2 + d3 -> still partial, cost = None, 0 opens on parent/summaries.
    let (cost2, stats2) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now,
        5,
        ScanBudget::MaxDbs(2),
    );
    assert_eq!(cost2, None);
    assert!(!stats2.complete);
    assert!(!stats2.parent_opened);
    assert!(!stats2.summaries_opened);
    assert_eq!(stats2.descendants_opened, 2);

    // Tick 3: MaxDbs(2) finishes d4 + d5 -> converges to exact parity with stats report.
    let (cost3, stats3) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now,
        5,
        ScanBudget::MaxDbs(2),
    );
    assert!(stats3.complete);
    assert!(!stats3.parent_opened);
    assert!(!stats3.summaries_opened);
    assert_eq!(stats3.descendants_opened, 2);
    let converged = cost3.unwrap();

    let report = collect_conversation_stats_report(
        &[("cli", cli_dir.clone())],
        parent,
        now,
        &TimeZoneSpec::utc(),
        &pricing,
        StatsMetric::Total,
    )
    .unwrap();
    assert_eq!(converged.total_usd, Some(report.totals.priced_usd));
    assert_eq!(
        converged.subagent_usd,
        Some(report.subagents_summary.priced_usd)
    );
    assert_eq!(converged.unpriced_turns, report.totals.unpriced_requests);

    // Mutating conversation_summaries.db alone (without conversations/ dir mtime change) hits cache with 0 opens.
    let sum_conn = Connection::open(&summaries_path).unwrap();
    sum_conn
        .execute(
            "INSERT INTO conversation_summaries VALUES ('99999999-9999-4999-8999-999999999999', NULL, 0)",
            [],
        )
        .unwrap();
    drop(sum_conn);
    set_file_mtime(&summaries_path, now + 100);
    let lookup_after_sum_churn =
        lookup_cached_conversation_cost(&cache_dir, &cli_dir, parent, pricing_fp, now + 100, 5);
    assert_eq!(lookup_hit_cost(&lookup_after_sum_churn), Some(converged));

    // Mutating 1 descendant DB in WAL mode (without changing conversations/ dir mtime)
    // re-opens ONLY that 1 DB (0 opens on parent, summaries, and other 4 descendants).
    let d3_path = cli_dir.join("conversations").join(format!("{d3}.db"));
    let conv_dir_before_d3 = fs::metadata(cli_dir.join("conversations"))
        .unwrap()
        .modified()
        .unwrap();
    seed_cost_db(
        &cli_dir,
        d3,
        2,
        build_gen_blob(None, 10, "m-d3", "", 100, 0, 50, 0, 1, 100, Some(1.0)),
    );
    fs::File::open(cli_dir.join("conversations"))
        .unwrap()
        .set_modified(conv_dir_before_d3)
        .unwrap();
    set_file_mtime(&d3_path, now + 200);
    let (cost_after_d3, stats_d3) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now + 200,
        5,
        ScanBudget::Unlimited,
    );
    assert!(stats_d3.complete);
    assert!(!stats_d3.parent_opened);
    assert!(!stats_d3.summaries_opened);
    assert_eq!(stats_d3.descendants_opened, 1);
    assert_eq!(
        cost_after_d3.unwrap().total_usd,
        Some(round_usd_6(converged.total_usd.unwrap() + 1.0))
    );
}

#[cfg(unix)]
#[test]
fn sharded_cost_cache_skips_writes_into_symlinked_cache_dir_or_file() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real_cache = dir.path().join("real_cache");
    fs::create_dir_all(&real_cache).unwrap();
    let sym_cache = dir.path().join("sym_cache");
    symlink(&real_cache, &sym_cache).unwrap();

    let id = "11111111-1111-4111-8111-111111111111";
    let mut shard = make_dummy_shard(id, 1.0);

    write_cost_shard_with_limit(&sym_cache, &mut shard, true, 4);
    assert!(!real_cache.join(shard_filename(id)).exists());

    let sentinel = dir.path().join("sentinel.json");
    fs::write(&sentinel, b"sentinel").unwrap();
    symlink(&sentinel, real_cache.join(shard_filename(id))).unwrap();

    write_cost_shard_with_limit(&real_cache, &mut shard, true, 4);
    assert_eq!(fs::read(&sentinel).unwrap(), b"sentinel");
}

#[cfg(unix)]
#[test]
fn uppercase_symlinked_db_or_wal_never_falls_back_to_lowercase_in_cost_cache() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();
    let lower = "abcdef12-3456-4789-abcd-ef1234567890";
    let upper = "ABCDEF12-3456-4789-ABCD-EF1234567890";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();

    // Seed a valid lowercase DB and cache it cleanly.
    seed_cost_db(
        &cli_dir,
        lower,
        1,
        build_gen_blob(None, 10, "m-lower", "", 100, 0, 50, 0, 1, 100, Some(0.50)),
    );
    let (initial, _) = estimate_conversation_cost_detailed(
        &cli_dir,
        lower,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        1_000,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(initial.unwrap().total_usd, Some(0.50));

    // 1) Dangling symlink at <UPPER>.db must block fallback to <lower>.db in both lookup and estimate.
    let conv_dir = cli_dir.join("conversations");
    let upper_db = conv_dir.join(format!("{upper}.db"));
    symlink(dir.path().join("nonexistent.db"), &upper_db).unwrap();
    assert_eq!(
        lookup_hit_cost(&lookup_cached_conversation_cost(
            &cache_dir, &cli_dir, upper, pricing_fp, 1_001, 0,
        )),
        None
    );
    assert_eq!(
        estimate_conversation_cost_usd(&cli_dir, upper, &pricing),
        None
    );
    fs::remove_file(&upper_db).unwrap();

    // 2) Valid <UPPER>.db with a symlinked <UPPER>.db-wal sidecar must also reject without falling back.
    seed_cost_db(
        &cli_dir,
        upper,
        1,
        build_gen_blob(None, 10, "m-upper", "", 100, 0, 50, 0, 1, 100, Some(0.99)),
    );
    let upper_wal = conv_dir.join(format!("{upper}.db-wal"));
    symlink(dir.path().join("evil-wal"), &upper_wal).unwrap();
    assert_eq!(
        lookup_hit_cost(&lookup_cached_conversation_cost(
            &cache_dir, &cli_dir, upper, pricing_fp, 1_002, 0,
        )),
        None
    );
    // Rejected symlink path must never persist an Absent shard under cost_<lower>.pb.
    let fresh_cache = dir.path().join("fresh_cache");
    fs::create_dir_all(&fresh_cache).unwrap();
    let (unsafe_cost, _) = estimate_conversation_cost_detailed(
        &cli_dir,
        upper,
        || Cow::Borrowed(&pricing),
        None,
        Some((&fresh_cache, pricing_fp)),
        None,
        1_002,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(unsafe_cost, None);
    assert!(!fresh_cache.join(shard_filename(lower)).exists());
    assert_eq!(
        estimate_conversation_cost_usd(&cli_dir, upper, &pricing),
        None
    );
}

#[test]
fn unreadable_or_corrupt_summaries_db_preserves_cached_descendants_without_completing() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let child = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();
    let now = 1_760_000_000u64;

    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(0.25)),
    );
    seed_cost_db(
        &cli_dir,
        child,
        1,
        build_gen_blob(None, 10, "m-c", "", 100, 0, 50, 0, 1, 100, Some(0.75)),
    );
    let summaries_path = cli_dir.join("conversation_summaries.db");
    let sum_conn = Connection::open(&summaries_path).unwrap();
    sum_conn
        .execute(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT,
                parent_conversation_id TEXT,
                nesting_depth INTEGER
            )",
            [],
        )
        .unwrap();
    sum_conn
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, ?2, 1)",
            [child, parent],
        )
        .unwrap();
    drop(sum_conn);

    // Warm shard with parent + child verified.
    let (warm, stats_warm) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now,
        1,
        ScanBudget::Unlimited,
    );
    assert!(stats_warm.complete);
    assert_eq!(warm.unwrap().total_usd, Some(1.0));
    let shard_before = read_cost_shard(&cache_dir, &cli_dir, parent).unwrap();

    // Corrupt conversation_summaries.db and force a topology recheck via conv_dir mtime bump.
    let saved_summaries = fs::read(&summaries_path).unwrap();
    fs::write(&summaries_path, b"not-a-valid-sqlite-header").unwrap();
    set_file_mtime(&summaries_path, now + 50);
    fs::File::open(cli_dir.join("conversations"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(now + 50))
        .unwrap();

    let (during_err, stats_err) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now + 50,
        1,
        ScanBudget::Unlimited,
    );
    assert_eq!(during_err, None);
    assert!(!stats_err.complete);
    let shard_during = read_cost_shard(&cache_dir, &cli_dir, parent).unwrap();
    assert!(!shard_during.complete);
    assert!(shard_during.descendants.contains_key(child));
    assert_eq!(shard_during.summaries_fp, shard_before.summaries_fp);
    assert_eq!(
        shard_during.topology_checked_at,
        shard_before.topology_checked_at
    );

    // Restore valid conversation_summaries.db -> converges without re-opening the cached child DB!
    fs::write(&summaries_path, saved_summaries).unwrap();
    set_file_mtime(&summaries_path, now + 100);
    let (recovered, stats_rec) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now + 100,
        1,
        ScanBudget::Unlimited,
    );
    assert!(stats_rec.complete);
    assert_eq!(stats_rec.descendants_opened, 0);
    assert_eq!(recovered.unwrap().total_usd, Some(1.0));
}

#[test]
fn unverified_seqlock_parent_read_returns_live_cost_without_persisting_verified_or_complete() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let parent = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();
    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(0.42)),
    );

    // Simulate a concurrent write mid-read (verified_fp == None) via PreScannedParent.
    let unverified_parent = PreScannedParent {
        turns: vec![RawTurn {
            ts_secs: None,
            ts_quality: 0,
            model_enum: 10,
            response_model: Some("m-p".to_string()),
            model_display_name: None,
            input_tokens: 100,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 50,
            thinking_tokens: 0,
            native_cost_usd: Some(0.42),
            decode_speed: None,
            ttft_secs: None,
            response_id: None,
            message_id: None,
            request_id: None,
        }],
        verified_fp: None,
    };
    let (live_cost, stats_race) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        Some(unverified_parent),
        Some((&cache_dir, pricing_fp)),
        None,
        1_000,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(live_cost.unwrap().total_usd, Some(0.42));
    assert!(!stats_race.complete);

    // Shard persisted on disk must be incomplete with parent left Pending, never Absent/Verified.
    let shard = read_cost_shard(&cache_dir, &cli_dir, parent).unwrap();
    assert!(
        !shard.complete,
        "shard with unverified parent must be incomplete"
    );
    assert_eq!(shard.cost, None, "incomplete shard must not persist cost");
    assert_eq!(
        shard.parent,
        DbSlotState::Pending,
        "unverified parent must serialize as Pending"
    );

    // If the DB is deleted next, lookup must miss (never serve phantom turns via Absent match).
    fs::remove_file(cli_dir.join("conversations").join(format!("{parent}.db"))).unwrap();
    assert_eq!(
        lookup_hit_cost(&lookup_cached_conversation_cost(
            &cache_dir, &cli_dir, parent, pricing_fp, 1_001, 0,
        )),
        None
    );
}

#[test]
fn rejects_path_traversal_descendant_id_in_cost_shard() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let parent = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();
    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(1.00)),
    );
    // Place a valid SQLite DB outside `conversations/` that `../outside_secret` would reach.
    let outside_db = cli_dir.join("outside_secret.db");
    let outside_conn = Connection::open(&outside_db).unwrap();
    outside_conn
        .execute(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
            [],
        )
        .unwrap();
    outside_conn
        .execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [build_gen_blob(
                None,
                10,
                "m-s",
                "",
                100,
                0,
                50,
                0,
                1,
                100,
                Some(7.00),
            )],
        )
        .unwrap();
    drop(outside_conn);

    // Seed a valid shard, then tamper its descendants list with a traversal ID.
    let (clean, _) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        1_000,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(clean.unwrap().total_usd, Some(1.00));

    let shard_path = cache_dir.join(shard_filename(parent));
    let mut pb = PbConvCostShard::decode(fs::read(&shard_path).unwrap().as_slice()).unwrap();
    pb.complete = false;
    pb.descendants.push(PbDbEntry {
        id: "../outside_secret".to_string(),
        state: PB_DB_STATE_PENDING,
        fp: None,
        turns_pb: Vec::new(),
    });
    fs::write(&shard_path, pb.encode_to_vec()).unwrap();

    // Lookup must reject the tampered shard (Miss(None)), never carrying tampered bytes.
    assert!(matches!(
        lookup_cached_conversation_cost(&cache_dir, &cli_dir, parent, pricing_fp, 1_001, 0),
        CostCacheLookup::Miss(None)
    ));
    assert!(read_cost_shard(&cache_dir, &cli_dir, parent).is_none());

    // Full estimation must ignore the tampered shard and compute parent-only $1.00.
    let (rebuilt, stats) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        1_001,
        0,
        ScanBudget::Unlimited,
    );
    assert!(stats.complete);
    assert_eq!(stats.descendants_opened, 0);
    assert_eq!(rebuilt.unwrap().total_usd, Some(1.00));
    assert_eq!(rebuilt.unwrap().subagent_usd, None);
}

#[test]
fn self_heals_corrupt_nested_turns_pb_in_incomplete_shard() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let parent = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();
    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(1.25)),
    );

    let (clean, _) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        1_000,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(clean.unwrap().total_usd, Some(1.25));

    // Corrupt nested `parent.turns_pb` while marking the shard incomplete.
    let shard_path = cache_dir.join(shard_filename(parent));
    let mut pb = PbConvCostShard::decode(fs::read(&shard_path).unwrap().as_slice()).unwrap();
    pb.complete = false;
    pb.parent.as_mut().unwrap().turns_pb = vec![0xff, 0xff, 0xff, 0xff, 0xff];
    fs::write(&shard_path, pb.encode_to_vec()).unwrap();

    assert!(read_cost_shard(&cache_dir, &cli_dir, parent).is_none());

    let (healed, stats) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        1_001,
        0,
        ScanBudget::Unlimited,
    );
    assert!(stats.complete);
    assert!(stats.parent_opened);
    assert_eq!(healed.unwrap().total_usd, Some(1.25));
    assert!(
        read_cost_shard(&cache_dir, &cli_dir, parent)
            .unwrap()
            .complete,
        "rebuilt shard should be complete after self-healing"
    );
}

#[test]
fn conversation_parents_table_resolves_descendants_in_cost_and_conversation_report() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let parent = "11111111-1111-4111-8111-aaaaaaaaaaaa";
    let child = "22222222-2222-4222-8222-bbbbbbbbbbbb";
    let grandchild = "33333333-3333-4333-8333-cccccccccccc";
    let pricing = PricingCatalog::default();

    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(0.20)),
    );
    seed_cost_db(
        &cli_dir,
        child,
        1,
        build_gen_blob(None, 10, "m-c", "", 100, 0, 50, 0, 1, 100, Some(0.30)),
    );
    seed_cost_db(
        &cli_dir,
        grandchild,
        1,
        build_gen_blob(None, 10, "m-g", "", 100, 0, 50, 0, 1, 100, Some(0.50)),
    );

    // Parent->child is only in `conversation_parents` (no parent_conversation_id in summaries);
    // child->grandchild is also in `conversation_parents`.
    let summaries = Connection::open(cli_dir.join("conversation_summaries.db")).unwrap();
    summaries
        .execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);
             CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;",
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'Swarm Coordinator')",
            [parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_parents VALUES (?1, ?2)",
            [child, parent],
        )
        .unwrap();
    summaries
        .execute(
            "INSERT INTO conversation_parents VALUES (?1, ?2)",
            [grandchild, child],
        )
        .unwrap();
    drop(summaries);

    let est = estimate_conversation_cost_usd(&cli_dir, parent, &pricing).unwrap();
    assert_eq!(
        est.total_usd,
        Some(1.0),
        "cost estimate must include descendants linked via conversation_parents"
    );
    assert_eq!(
        est.subagent_usd,
        Some(0.8),
        "subagent subtotal must sum child + grandchild from conversation_parents"
    );

    let report = collect_conversation_stats_report(
        &[("cli", cli_dir)],
        parent,
        1_795_000_000,
        &TimeZoneSpec::utc(),
        &pricing,
        StatsMetric::Total,
    )
    .unwrap();
    assert_eq!(
        report.totals.priced_usd, 1.0,
        "conversation report must include descendants linked via conversation_parents"
    );
    assert_eq!(
        report.subagents.len(),
        2,
        "conversation report must list both descendants from conversation_parents"
    );
}

#[test]
fn empty_payload_subagents_still_rechecks_topology_for_swarm_children_after_interval() {
    let dir = tempfile::tempdir().unwrap();
    let cli_dir = dir.path().join(".gemini/antigravity-cli");
    let cache_dir = dir.path().join("cache");
    fs::create_dir_all(&cache_dir).unwrap();

    let parent = "11111111-1111-4111-8111-dddddddddddd";
    let swarm_worker = "22222222-2222-4222-8222-eeeeeeeeeeee";
    let pricing = PricingCatalog::default();
    let pricing_fp = PricingFileFingerprint::default();
    let now = 1_795_000_000u64;

    // Both DB files already exist before the parent-child link lands in conversation_summaries.db,
    // so conversations/ dir mtime does NOT change when the link is written later.
    seed_cost_db(
        &cli_dir,
        parent,
        1,
        build_gen_blob(None, 10, "m-p", "", 100, 0, 50, 0, 1, 100, Some(0.25)),
    );
    seed_cost_db(
        &cli_dir,
        swarm_worker,
        1,
        build_gen_blob(None, 10, "m-w", "", 100, 0, 50, 0, 1, 100, Some(0.75)),
    );
    let summaries_path = cli_dir.join("conversation_summaries.db");
    let sum_conn = Connection::open(&summaries_path).unwrap();
    sum_conn
        .execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT);
             CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;",
        )
        .unwrap();
    drop(sum_conn);

    // Tick 1: payload_total_subagents == 0 (swarm workers are omitted from payload.subagents).
    let (initial, stats1) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now,
        0,
        ScanBudget::Unlimited,
    );
    assert!(stats1.complete, "initial parent-only scan should complete");
    assert_eq!(
        initial.unwrap().total_usd,
        Some(0.25),
        "initial cost should reflect parent only before swarm link lands"
    );

    // Swarm worker parent link is written to conversation_summaries.db while conversations/ mtime stays unchanged.
    let conv_dir_mtime = fs::metadata(cli_dir.join("conversations"))
        .unwrap()
        .modified()
        .unwrap();
    let sum_conn = Connection::open(&summaries_path).unwrap();
    sum_conn
        .execute(
            "INSERT INTO conversation_parents VALUES (?1, ?2)",
            [swarm_worker, parent],
        )
        .unwrap();
    drop(sum_conn);
    set_file_mtime(&summaries_path, now + 10);
    fs::File::open(cli_dir.join("conversations"))
        .unwrap()
        .set_modified(conv_dir_mtime)
        .unwrap();

    // Within throttle window (< 5s), lookup still hits cache to avoid hammering summaries DB.
    let within_throttle = lookup_cached_conversation_cost(
        &cache_dir,
        &cli_dir,
        parent,
        pricing_fp,
        now + TOPOLOGY_RECHECK_INTERVAL_SECS - 1,
        0,
    );
    assert_eq!(
        lookup_hit_cost(&within_throttle),
        initial,
        "within throttle interval lookup should still reuse cached cost"
    );

    // After throttle window (>= 5s) with payload_total_subagents == 0, lookup MUST NOT short-circuit
    // on `0 >= 0`; it must miss so the swarm worker child is discovered and attributed.
    let after_throttle = lookup_cached_conversation_cost(
        &cache_dir,
        &cli_dir,
        parent,
        pricing_fp,
        now + TOPOLOGY_RECHECK_INTERVAL_SECS,
        0,
    );
    assert!(
        matches!(after_throttle, CostCacheLookup::Miss(Some(_))),
        "after throttle interval with 0 payload subagents, mutated summaries DB must trigger topology recheck"
    );

    let (updated, stats2) = estimate_conversation_cost_detailed(
        &cli_dir,
        parent,
        || Cow::Borrowed(&pricing),
        None,
        Some((&cache_dir, pricing_fp)),
        None,
        now + TOPOLOGY_RECHECK_INTERVAL_SECS,
        0,
        ScanBudget::Unlimited,
    );
    assert!(stats2.complete, "rechecked scan should complete");
    assert!(
        stats2.summaries_opened,
        "topology recheck must open conversation_summaries.db"
    );
    assert_eq!(
        stats2.descendants_opened, 1,
        "newly discovered swarm worker DB should be scanned"
    );
    assert_eq!(
        updated.unwrap().total_usd,
        Some(1.0),
        "updated cost must include swarm worker attributed via conversation_parents"
    );
    assert_eq!(
        updated.unwrap().subagent_usd,
        Some(0.75),
        "subagent cost must reflect swarm worker spend"
    );
}

#[test]
fn db_slot_state_unverified_is_available_for_live_render_and_serializes_as_pending() {
    let slot = DbSlotState::Unverified(vec![CostTurn {
        input_tokens: 100,
        output_tokens: 50,
        native_cost_usd: Some(0.15),
        ..Default::default()
    }]);
    assert!(
        slot.is_available(),
        "Unverified slot should be available for live cost calculation"
    );
    assert!(
        !slot.is_persisted_complete(),
        "Unverified slot must not count as persisted-complete"
    );
    assert!(
        !slot.matches_stat(None),
        "Unverified slot must never match an Absent DB stat"
    );

    let pb = slot.to_pb("child-id".to_string());
    assert_eq!(
        pb.state, PB_DB_STATE_PENDING,
        "Unverified slot must serialize to PB_DB_STATE_PENDING"
    );
    assert!(
        pb.turns_pb.is_empty(),
        "Unverified slot must not serialize turn payloads to disk"
    );
    assert_eq!(
        DbSlotState::from_pb(pb),
        DbSlotState::Pending,
        "serialized Unverified slot must decode back as Pending"
    );
}
