use std::fs;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use crate::agy::protobuf::{GenBlobSpec, StepBlobSpec, UsageSpec};
use crate::stats::metric::StatsMetric;
use crate::stats::pricing::PricingCatalog;
use crate::stats::scan::collect_conversation_stats_report;
use crate::stats::test_util::{
    gen_spec, set_file_mtime, test_pricing_catalog, ConvDbBuilder, SummariesDbBuilder,
};
use crate::sys::time::TimeZoneSpec;

struct CostTestEnv {
    dir: tempfile::TempDir,
    cli_dir: PathBuf,
    cache_dir: PathBuf,
    pricing: PricingCatalog,
    pricing_fp: PricingFileFingerprint,
}

impl CostTestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join(".gemini/antigravity-cli");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        Self {
            dir,
            cli_dir,
            cache_dir,
            pricing: PricingCatalog::default(),
            pricing_fp: PricingFileFingerprint::default(),
        }
    }

    fn with_test_pricing() -> Self {
        let mut env = Self::new();
        env.pricing = test_pricing_catalog(&env.cache_dir);
        env.pricing_fp = crate::stats::pricing_cache_fingerprint(Some(&env.cache_dir));
        env
    }

    fn seed(&self, id: &str, idx: i64, model: &str, cost: Option<f32>) {
        ConvDbBuilder::gen_only_in(&self.cli_dir, id).cost_turn(idx, model, cost);
    }

    fn seed_spec(&self, id: &str, idx: i64, spec: GenBlobSpec<'_>) {
        ConvDbBuilder::gen_only_in(&self.cli_dir, id).gen(idx, spec);
    }

    fn conv_dir(&self) -> PathBuf {
        self.cli_dir.join("conversations")
    }

    fn db_path(&self, id: &str) -> PathBuf {
        self.conv_dir().join(format!("{id}.db"))
    }

    fn summaries_path(&self) -> PathBuf {
        self.cli_dir.join("conversation_summaries.db")
    }

    fn estimate_usd(&self, id: &str) -> Option<ConversationCost> {
        estimate_conversation_cost_usd(&self.cli_dir, id, &self.pricing)
    }

    fn est(
        &self,
        id: &str,
        now: u64,
        subs: usize,
        budget: ScanBudget,
    ) -> (Option<ConversationCost>, CostScanStats) {
        self.est_with(id, None, Some(&self.cache_dir), now, subs, budget)
    }

    fn est_with(
        &self,
        id: &str,
        pre: Option<PreScannedParent>,
        cache_dir: Option<&Path>,
        now: u64,
        subs: usize,
        budget: ScanBudget,
    ) -> (Option<ConversationCost>, CostScanStats) {
        estimate_conversation_cost_detailed(
            &self.cli_dir,
            id,
            || Cow::Borrowed(&self.pricing),
            pre,
            cache_dir.map(|c| (c, self.pricing_fp)),
            None,
            now,
            subs,
            budget,
        )
    }

    fn lookup(&self, id: &str, now: u64, subs: usize) -> CostCacheLookup {
        lookup_cached_conversation_cost(
            &self.cache_dir,
            &self.cli_dir,
            id,
            self.pricing_fp,
            now,
            subs,
        )
    }

    fn lookup_hit(&self, id: &str, now: u64, subs: usize) -> Option<ConversationCost> {
        match self.lookup(id, now, subs) {
            CostCacheLookup::Hit(cost) => cost,
            CostCacheLookup::Miss(_) => None,
        }
    }

    fn read_shard(&self, id: &str) -> Option<ConvCostShard> {
        let path = self.cache_dir.join(shard_filename(id));
        let (bytes, _) = read_bounded_regular_file(&path, MAX_CONV_COST_SHARD_BYTES).ok()?;
        decode_validated_shard(&bytes, &self.cli_dir, id)
    }

    fn tamper_shard(&self, id: &str, edit: impl FnOnce(&mut ConvCostShard)) {
        let path = self.cache_dir.join(shard_filename(id));
        let mut pb = ConvCostShard::decode(fs::read(&path).unwrap().as_slice()).unwrap();
        edit(&mut pb);
        fs::write(&path, pb.encode_to_vec()).unwrap();
    }
}

fn make_dummy_shard(id: &str, usd: f64) -> ConvCostShard {
    ConvCostShard {
        header: Some(ShardHeader {
            schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
            cli_dir: "/isolated/cli".to_string(),
            conversation_id: id.to_string(),
            complete: true,
            conv_dir_mtime_secs: None,
            conv_dir_mtime_nanos: 0,
            summaries_fp: None,
            topology_checked_at: 100,
            pricing_fp: Some(PricingFileFingerprint::default()),
            cost: Some(ConversationCost {
                total_usd: Some(usd),
                subagent_usd: None,
                unpriced_turns: 0,
            }),
        }),
        parent: Some(DbSlotState::Absent.to_pb(String::new())),
        descendants: Vec::new(),
    }
}

#[test]
fn estimate_conversation_cost_aggregates_descendant_subagents_and_guards_cycles() {
    let env = CostTestEnv::new();
    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";
    let grandchild = "33333333-3333-4333-8333-333333333333";
    let missing_child = "44444444-4444-4444-8444-444444444444";
    let unrelated = "55555555-5555-4555-8555-555555555555";

    env.seed(parent, 1, "m-parent", Some(0.10));
    env.seed(child, 1, "m-child", Some(0.20));
    env.seed(grandchild, 1, "m-grand", Some(0.15));
    env.seed(grandchild, 2, "m-unpriced", None);
    env.seed(unrelated, 1, "m-other", Some(9.99));

    let p = env.estimate_usd(parent).unwrap();
    assert_eq!(
        (p.total_usd, p.subagent_usd, p.unpriced_turns),
        (Some(0.1), None, 0)
    );

    SummariesDbBuilder::minimal(&env.cli_dir)
        .link(child, Some(parent), 1)
        .link(grandchild, Some(child), 2)
        .link(missing_child, Some(parent), 1)
        .link(parent, Some(parent), 1)
        .link(parent, Some(grandchild), 3)
        .link("not-a-uuid", Some(parent), 1)
        .link(unrelated, None, 0);

    let c = env.estimate_usd(parent).unwrap();
    assert_eq!(
        (c.total_usd, c.subagent_usd, c.unpriced_turns),
        (Some(0.45), Some(0.35), 1)
    );
}

#[test]
fn estimate_conversation_cost_uses_turn_pricer_for_compaction_and_worker_inference() {
    let env = CostTestEnv::with_test_pricing();
    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";

    ConvDbBuilder::open_in(&env.cli_dir, parent)
        .gen(
            1,
            gen_spec(
                1,
                1669,
                "gemini-flash-worker-agy",
                "Gemini 4 Hydrogen (Orchestrator)",
                (1_000_000, 0, 0),
            ),
        )
        .step_spec(
            2,
            0,
            StepBlobSpec {
                created_at_secs: Some(1_795_000_000),
                usage: Some(UsageSpec {
                    model_enum: 1669,
                    input_tok: 1_000_000,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    env.seed_spec(
        child,
        1,
        gen_spec(
            1,
            0,
            "gemini-flash-worker-agy",
            "Gemini Flash",
            (1_000_000, 0, 0),
        ),
    );
    SummariesDbBuilder::minimal(&env.cli_dir).link(child, Some(parent), 1);

    let est = env.estimate_usd(parent).unwrap();
    assert_eq!(
        (est.total_usd, est.subagent_usd, est.unpriced_turns),
        (Some(4.5), Some(1.5), 0)
    );
}

#[cfg(unix)]
#[test]
fn db_file_fingerprint_tracks_ctime_and_zeros_idle_wal_ctime() {
    let dir = tempfile::tempdir().unwrap();
    let (db_path, wal_path) = (dir.path().join("test.db"), dir.path().join("test.db-wal"));
    fs::write(&db_path, b"sqlite-bytes").unwrap();

    let fp_no_wal = db_file_fingerprint(&db_path).unwrap();
    assert!(fp_no_wal.db_ctime_secs > 0);
    assert_eq!(
        (fp_no_wal.wal_ctime_secs, fp_no_wal.wal_ctime_nanos),
        (0, 0)
    );

    fs::write(&wal_path, b"").unwrap();
    assert_eq!(db_file_fingerprint(&db_path).unwrap(), fp_no_wal);

    fs::write(&wal_path, b"wal-frame").unwrap();
    let fp_active = db_file_fingerprint(&db_path).unwrap();
    assert!(fp_active.wal_ctime_secs > 0);
    assert_ne!(fp_active, fp_no_wal);

    let mut altered = fp_no_wal;
    altered.db_ctime_secs = altered.db_ctime_secs.saturating_sub(1);
    assert_ne!(altered, fp_no_wal);
}

#[test]
fn sharded_cost_cache_prunes_oldest_mru_shards() {
    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path();
    let (id1, id2, id3) = (
        "11111111-1111-4111-8111-111111111111",
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
    );

    write_cost_shard_with_limit(cache, &make_dummy_shard(id1, 1.0), true, 2);
    set_file_mtime(&cache.join(shard_filename(id1)), 1_000);
    write_cost_shard_with_limit(cache, &make_dummy_shard(id2, 2.0), true, 2);
    set_file_mtime(&cache.join(shard_filename(id2)), 2_000);
    write_cost_shard_with_limit(cache, &make_dummy_shard(id3, 3.0), true, 2);

    assert!(!cache.join(shard_filename(id1)).exists());
    assert!(cache.join(shard_filename(id2)).exists());
    assert!(cache.join(shard_filename(id3)).exists());
}

#[test]
fn estimate_conversation_cost_excludes_cloned_fork_turns() {
    let env = CostTestEnv::new();
    let parent_id = "11111111-1111-4111-8111-111111111111";
    let fork_id = "22222222-2222-4222-8222-222222222222";

    ConvDbBuilder::gen_only_in(&env.cli_dir, fork_id)
        .gen(
            1,
            GenBlobSpec {
                origin_cascade_id: Some(parent_id),
                model_cost: Some(9.00),
                ..gen_spec(0, 10, "m-parent", "", (100, 0, 50))
            },
        )
        .gen(
            2,
            GenBlobSpec {
                origin_cascade_id: Some(fork_id),
                model_cost: Some(0.25),
                ..gen_spec(0, 10, "m-fork", "", (100, 0, 50))
            },
        );

    let est = env.estimate_usd(fork_id).unwrap();
    assert_eq!(
        (est.total_usd, est.subagent_usd, est.unpriced_turns),
        (Some(0.25), None, 0)
    );
}

#[test]
fn scan_budget_converges_progressively_with_exact_parity_and_incremental_rescan() {
    let env = CostTestEnv::with_test_pricing();
    let now = 1_795_000_000u64;
    let parent = "10000000-0000-4000-8000-000000000000";
    let (d1, d2, d3, d4, d5) = (
        "10000000-0000-4000-8000-000000000001",
        "10000000-0000-4000-8000-000000000002",
        "10000000-0000-4000-8000-000000000003",
        "10000000-0000-4000-8000-000000000004",
        "10000000-0000-4000-8000-000000000005",
    );

    env.seed_spec(
        parent,
        1,
        GenBlobSpec {
            response_id: Some("shared-turn"),
            ..gen_spec(
                1,
                1669,
                "gemini-flash-worker-agy",
                "Gemini 4 Hydrogen (Orchestrator)",
                (1_000_000, 0, 0),
            )
        },
    );
    ConvDbBuilder::gen_only_in(&env.cli_dir, d1)
        .gen(
            1,
            GenBlobSpec {
                response_id: Some("shared-turn"),
                ..gen_spec(
                    1,
                    0,
                    "gemini-flash-worker-agy",
                    "Gemini Flash",
                    (1_000_000, 0, 0),
                )
            },
        )
        .gen(
            2,
            gen_spec(
                2,
                0,
                "gemini-flash-worker-agy",
                "Gemini Flash",
                (500_000, 0, 0),
            ),
        );
    env.seed(d2, 1, "m-d2", Some(0.111_111));
    env.seed(d3, 1, "m-d3", Some(0.222_222));
    env.seed(d4, 1, "m-d4", Some(0.333_333));
    env.seed(d5, 1, "m-d5", Some(0.444_444));

    SummariesDbBuilder::minimal(&env.cli_dir)
        .link(d1, Some(parent), 1)
        .link(d2, Some(parent), 1)
        .link(d3, Some(parent), 1)
        .link(d4, Some(parent), 1)
        .link(d5, Some(parent), 1);

    // Tick 1: parent + d1 -> partial; Tick 2: d2 + d3 -> partial; Tick 3: d4 + d5 -> complete.
    let (c1, s1) = env.est(parent, now, 5, ScanBudget::MaxDbs(2));
    assert_eq!(c1, None);
    assert_eq!(
        (
            s1.complete,
            s1.parent_opened,
            s1.summaries_opened,
            s1.descendants_opened
        ),
        (false, true, true, 1)
    );

    let (c2, s2) = env.est(parent, now, 5, ScanBudget::MaxDbs(2));
    assert_eq!(c2, None);
    assert_eq!(
        (
            s2.complete,
            s2.parent_opened,
            s2.summaries_opened,
            s2.descendants_opened
        ),
        (false, false, false, 2)
    );

    let (c3, s3) = env.est(parent, now, 5, ScanBudget::MaxDbs(2));
    assert_eq!(
        (
            s3.complete,
            s3.parent_opened,
            s3.summaries_opened,
            s3.descendants_opened
        ),
        (true, false, false, 2)
    );
    let converged = c3.unwrap();

    let report = collect_conversation_stats_report(
        &[("cli", env.cli_dir.clone())],
        parent,
        now,
        &TimeZoneSpec::utc(),
        &env.pricing,
        StatsMetric::Total,
    )
    .unwrap();
    assert_eq!(
        (
            converged.total_usd,
            converged.subagent_usd,
            converged.unpriced_turns
        ),
        (
            Some(report.totals.priced_usd),
            Some(report.subagents_summary.priced_usd),
            report.totals.unpriced_requests,
        )
    );

    // Mutating conversation_summaries.db alone hits cache with 0 opens.
    SummariesDbBuilder::minimal(&env.cli_dir).link("99999999-9999-4999-8999-999999999999", None, 0);
    set_file_mtime(&env.summaries_path(), now + 100);
    assert_eq!(env.lookup_hit(parent, now + 100, 5), Some(converged));

    // Mutating 1 descendant DB without changing conversations/ dir mtime re-opens ONLY that 1 DB.
    let conv_mtime = fs::metadata(env.conv_dir()).unwrap().modified().unwrap();
    env.seed(d3, 2, "m-d3", Some(1.0));
    fs::File::open(env.conv_dir())
        .unwrap()
        .set_modified(conv_mtime)
        .unwrap();
    set_file_mtime(&env.db_path(d3), now + 200);
    let (after_d3, sd3) = env.est(parent, now + 200, 5, ScanBudget::Unlimited);
    assert_eq!(
        (
            sd3.complete,
            sd3.parent_opened,
            sd3.summaries_opened,
            sd3.descendants_opened
        ),
        (true, false, false, 1)
    );
    assert_eq!(
        after_d3.unwrap().total_usd,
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
    let shard = make_dummy_shard(id, 1.0);
    write_cost_shard_with_limit(&sym_cache, &shard, true, 4);
    assert!(!real_cache.join(shard_filename(id)).exists());

    let sentinel = dir.path().join("sentinel.json");
    fs::write(&sentinel, b"sentinel").unwrap();
    symlink(&sentinel, real_cache.join(shard_filename(id))).unwrap();
    write_cost_shard_with_limit(&real_cache, &shard, true, 4);
    assert_eq!(fs::read(&sentinel).unwrap(), b"sentinel");
}

#[cfg(unix)]
#[test]
fn uppercase_symlinked_db_or_wal_never_falls_back_to_lowercase_in_cost_cache() {
    use std::os::unix::fs::symlink;

    let env = CostTestEnv::new();
    let lower = "abcdef12-3456-4789-abcd-ef1234567890";
    let upper = "ABCDEF12-3456-4789-ABCD-EF1234567890";

    env.seed(lower, 1, "m-lower", Some(0.50));
    assert_eq!(
        env.est(lower, 1_000, 0, ScanBudget::Unlimited)
            .0
            .unwrap()
            .total_usd,
        Some(0.50)
    );

    // 1) Dangling symlink at <UPPER>.db blocks fallback to <lower>.db.
    let upper_db = env.db_path(upper);
    symlink(env.dir.path().join("nonexistent.db"), &upper_db).unwrap();
    assert_eq!(
        (env.lookup_hit(upper, 1_001, 0), env.estimate_usd(upper)),
        (None, None)
    );
    fs::remove_file(&upper_db).unwrap();

    // 2) Valid <UPPER>.db with symlinked -wal rejects without fallback or persisting Absent shard.
    env.seed(upper, 1, "m-upper", Some(0.99));
    symlink(
        env.dir.path().join("evil-wal"),
        env.conv_dir().join(format!("{upper}.db-wal")),
    )
    .unwrap();
    assert_eq!(env.lookup_hit(upper, 1_002, 0), None);

    let fresh = env.dir.path().join("fresh_cache");
    fs::create_dir_all(&fresh).unwrap();
    let (unsafe_cost, _) = env.est_with(upper, None, Some(&fresh), 1_002, 0, ScanBudget::Unlimited);
    assert_eq!(unsafe_cost, None);
    assert!(!fresh.join(shard_filename(lower)).exists());
    assert_eq!(env.estimate_usd(upper), None);
}

#[test]
fn unreadable_or_corrupt_summaries_db_preserves_cached_descendants_without_completing() {
    let env = CostTestEnv::new();
    let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let child = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let now = 1_760_000_000u64;

    env.seed(parent, 1, "m-p", Some(0.25));
    env.seed(child, 1, "m-c", Some(0.75));
    SummariesDbBuilder::minimal(&env.cli_dir).link(child, Some(parent), 1);

    let (warm, sw) = env.est(parent, now, 1, ScanBudget::Unlimited);
    assert!(sw.complete);
    assert_eq!(warm.unwrap().total_usd, Some(1.0));
    let before = env.read_shard(parent).unwrap();

    // Corrupt summaries DB and bump conv_dir mtime to force topology recheck.
    let sum_path = env.summaries_path();
    let saved = fs::read(&sum_path).unwrap();
    fs::write(&sum_path, b"not-a-valid-sqlite-header").unwrap();
    set_file_mtime(&sum_path, now + 50);
    fs::File::open(env.conv_dir())
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(now + 50))
        .unwrap();

    let (during_err, se) = env.est(parent, now + 50, 1, ScanBudget::Unlimited);
    assert_eq!((during_err, se.complete), (None, false));
    let during = env.read_shard(parent).unwrap();
    let before_h = before.header.as_ref().unwrap();
    let during_h = during.header.as_ref().unwrap();
    assert!(!during_h.complete);
    assert!(during.descendants.iter().any(|d| d.id == child));
    assert_eq!(
        (during_h.summaries_fp, during_h.topology_checked_at),
        (before_h.summaries_fp, before_h.topology_checked_at)
    );

    // Restore valid summaries DB -> converges without re-opening cached child DB.
    fs::write(&sum_path, saved).unwrap();
    set_file_mtime(&sum_path, now + 100);
    let (rec, sr) = env.est(parent, now + 100, 1, ScanBudget::Unlimited);
    assert_eq!((sr.complete, sr.descendants_opened), (true, 0));
    assert_eq!(rec.unwrap().total_usd, Some(1.0));
}

#[test]
fn unverified_seqlock_parent_read_returns_live_cost_without_persisting_verified_or_complete() {
    let env = CostTestEnv::new();
    let parent = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    env.seed(parent, 1, "m-p", Some(0.42));

    let unverified = PreScannedParent {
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
    let (live, stats) = env.est_with(
        parent,
        Some(unverified),
        Some(&env.cache_dir),
        1_000,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(
        (live.unwrap().total_usd, stats.complete),
        (Some(0.42), false)
    );

    let shard = env.read_shard(parent).unwrap();
    let header = shard.header.as_ref().unwrap();
    assert_eq!(
        (header.complete, header.cost, shard.parent),
        (false, None, None)
    );

    fs::remove_file(env.db_path(parent)).unwrap();
    assert_eq!(env.lookup_hit(parent, 1_001, 0), None);
}

#[test]
fn rejects_path_traversal_descendant_id_in_cost_shard() {
    let env = CostTestEnv::new();
    let parent = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    env.seed(parent, 1, "m-p", Some(1.00));
    ConvDbBuilder::gen_only(&env.cli_dir.join("outside_secret.db")).cost_turn(1, "m-s", Some(7.00));

    assert_eq!(
        env.est(parent, 1_000, 0, ScanBudget::Unlimited)
            .0
            .unwrap()
            .total_usd,
        Some(1.00)
    );

    env.tamper_shard(parent, |pb| {
        pb.header.as_mut().unwrap().complete = false;
        pb.descendants.push(PbDbEntry {
            id: "../outside_secret".to_string(),
            state: PB_DB_STATE_PENDING,
            fp: None,
            turns_pb: Vec::new(),
        });
    });

    assert!(matches!(
        env.lookup(parent, 1_001, 0),
        CostCacheLookup::Miss(None)
    ));
    assert!(env.read_shard(parent).is_none());

    let (rebuilt, stats) = env.est(parent, 1_001, 0, ScanBudget::Unlimited);
    assert_eq!((stats.complete, stats.descendants_opened), (true, 0));
    assert_eq!(
        (rebuilt.unwrap().total_usd, rebuilt.unwrap().subagent_usd),
        (Some(1.00), None)
    );
}

#[test]
fn self_heals_corrupt_nested_turns_pb_in_incomplete_shard() {
    let env = CostTestEnv::new();
    let parent = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
    env.seed(parent, 1, "m-p", Some(1.25));

    assert_eq!(
        env.est(parent, 1_000, 0, ScanBudget::Unlimited)
            .0
            .unwrap()
            .total_usd,
        Some(1.25)
    );

    env.tamper_shard(parent, |pb| {
        pb.header.as_mut().unwrap().complete = false;
        pb.parent.as_mut().unwrap().turns_pb = vec![0xff, 0xff, 0xff, 0xff, 0xff];
    });
    assert!(env.read_shard(parent).is_none());

    let (healed, stats) = env.est(parent, 1_001, 0, ScanBudget::Unlimited);
    assert_eq!(
        (
            stats.complete,
            stats.parent_opened,
            healed.unwrap().total_usd
        ),
        (true, true, Some(1.25))
    );
    assert!(env.read_shard(parent).unwrap().header.unwrap().complete);
}

#[test]
fn conversation_parents_table_resolves_descendants_in_cost_and_conversation_report() {
    let env = CostTestEnv::new();
    let parent = "11111111-1111-4111-8111-aaaaaaaaaaaa";
    let child = "22222222-2222-4222-8222-bbbbbbbbbbbb";
    let grandchild = "33333333-3333-4333-8333-cccccccccccc";

    env.seed(parent, 1, "m-p", Some(0.20));
    env.seed(child, 1, "m-c", Some(0.30));
    env.seed(grandchild, 1, "m-g", Some(0.50));

    SummariesDbBuilder::open(
        &env.cli_dir,
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);",
    )
    .with_parents_table()
    .exec(
        "INSERT INTO conversation_summaries VALUES (?1, 'Swarm Coordinator')",
        [parent],
    )
    .parent_link(child, parent)
    .parent_link(grandchild, child);

    let est = env.estimate_usd(parent).unwrap();
    assert_eq!((est.total_usd, est.subagent_usd), (Some(1.0), Some(0.8)));

    let report = collect_conversation_stats_report(
        &[("cli", env.cli_dir.clone())],
        parent,
        1_795_000_000,
        &TimeZoneSpec::utc(),
        &env.pricing,
        StatsMetric::Total,
    )
    .unwrap();
    assert_eq!((report.totals.priced_usd, report.subagents.len()), (1.0, 2));
}

#[test]
fn empty_payload_subagents_still_rechecks_topology_for_swarm_children_after_interval() {
    let env = CostTestEnv::new();
    let parent = "11111111-1111-4111-8111-dddddddddddd";
    let swarm_worker = "22222222-2222-4222-8222-eeeeeeeeeeee";
    let now = 1_795_000_000u64;

    env.seed(parent, 1, "m-p", Some(0.25));
    env.seed(swarm_worker, 1, "m-w", Some(0.75));
    SummariesDbBuilder::open(
        &env.cli_dir,
        "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, parent_conversation_id TEXT);",
    )
    .with_parents_table();

    let (initial, s1) = env.est(parent, now, 0, ScanBudget::Unlimited);
    assert_eq!(
        (s1.complete, initial.unwrap().total_usd),
        (true, Some(0.25))
    );

    let conv_mtime = fs::metadata(env.conv_dir()).unwrap().modified().unwrap();
    SummariesDbBuilder::open(&env.cli_dir, "").parent_link(swarm_worker, parent);
    set_file_mtime(&env.summaries_path(), now + 10);
    fs::File::open(env.conv_dir())
        .unwrap()
        .set_modified(conv_mtime)
        .unwrap();

    // Within throttle window (< 5s), hits cache; after throttle window (>= 5s), triggers recheck.
    assert_eq!(
        env.lookup_hit(parent, now + TOPOLOGY_RECHECK_INTERVAL_SECS - 1, 0),
        initial
    );
    assert!(matches!(
        env.lookup(parent, now + TOPOLOGY_RECHECK_INTERVAL_SECS, 0),
        CostCacheLookup::Miss(Some(_))
    ));

    let (updated, s2) = env.est(
        parent,
        now + TOPOLOGY_RECHECK_INTERVAL_SECS,
        0,
        ScanBudget::Unlimited,
    );
    assert_eq!(
        (s2.complete, s2.summaries_opened, s2.descendants_opened),
        (true, true, 1)
    );
    assert_eq!(
        (updated.unwrap().total_usd, updated.unwrap().subagent_usd),
        (Some(1.0), Some(0.75))
    );
}

#[test]
fn db_slot_state_unverified_is_available_for_live_render_and_serializes_as_pending() {
    let slot = DbSlotState::Unverified(vec![RawTurn {
        input_tokens: 100,
        output_tokens: 50,
        native_cost_usd: Some(0.15),
        ..Default::default()
    }]);
    assert!(slot.is_available());
    assert!(!slot.is_persisted_complete());
    assert!(!slot.matches_stat(None));

    let pb = slot.to_pb("child-id".to_string());
    assert_eq!(pb.state, PB_DB_STATE_PENDING);
    assert!(
        pb.turns_pb.is_empty(),
        "unverified slot must not serialize turn payloads"
    );
    assert_eq!(DbSlotState::from_pb(pb), DbSlotState::Pending);
}
