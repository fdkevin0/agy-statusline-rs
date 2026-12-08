//! Sharded per-conversation incremental SQLite cost cache (`cost_<uuid>.pb`) and bounded
//! hot-path [`ScanBudget`] executor.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use prost::Message as _;

use super::summaries::resolve_descendant_conversation_ids;
use super::{
    db_file_fingerprint, deduplicate_parent_priority_turns, extract_sqlite_db_turns,
    merge_raw_turn, DbFileFingerprint, PbDbFingerprint, PbRawTurn, RawTurn, StringInterner,
    TurnPricer,
};
use crate::agy::db::{
    is_valid_uuid, query_conversation_snapshot_for_id, read_db_with_seqlock,
    resolve_conversation_db_path, resolve_conversation_db_status, ActiveOrchestratorTurn,
    ConversationDbResolution, ConversationMetrics,
};
use crate::stats::pricing::{round_usd_6, PricingCatalog, PricingFileFingerprint};
use crate::sys::fs::{
    atomic_write_cache, collect_regular_files_with_mtime, evict_oldest_files, is_safe_cache_target,
    modified_timestamp, read_bounded_regular_file,
};

/// Execution budget for incremental SQLite conversation cost scanning.
#[derive(Debug, Clone, Copy, Default)]
pub enum ScanBudget {
    /// Scan all uncached databases to completion (default for `stats` CLI and unbounded callers).
    #[default]
    Unlimited,
    /// Stop scanning additional uncached databases once `Instant::now() >= deadline`.
    Deadline(Instant),
    /// Scan at most `N` uncached databases per invocation (deterministic seam for unit tests).
    MaxDbs(usize),
}

impl ScanBudget {
    pub(crate) fn allows(self, dbs_scanned: usize) -> bool {
        match self {
            Self::Unlimited => true,
            Self::Deadline(deadline) => Instant::now() < deadline,
            Self::MaxDbs(limit) => dbs_scanned < limit,
        }
    }
}

/// Parent DB turns pre-extracted during the shared conversation-metrics seqlock pass.
pub(crate) struct PreScannedParent {
    turns: Vec<RawTurn>,
    verified_fp: Option<DbFileFingerprint>,
}

/// Reads conversation metrics, optional active Orchestrator turn, and parent `RawTurn`s in a single
/// seqlock-verified pass over `<cli_dir>/conversations/<conversation_id>.db`.
pub(crate) fn read_parent_conversation_snapshot_and_turns(
    cli_dir: &Path,
    conversation_id: &str,
    needs_metrics: bool,
    wants_live_orch: bool,
) -> (
    ConversationMetrics,
    ActiveOrchestratorTurn,
    Option<PreScannedParent>,
) {
    let Some(db_path) = resolve_conversation_db_path(cli_dir, conversation_id) else {
        return (
            ConversationMetrics::default(),
            ActiveOrchestratorTurn::default(),
            None,
        );
    };
    match read_db_with_seqlock(&db_path, |conn| {
        let (metrics, live_turn) = query_conversation_snapshot_for_id(
            conn,
            Some(conversation_id),
            needs_metrics,
            wants_live_orch,
        );
        let turns = extract_sqlite_db_turns(conn, None, Some(conversation_id));
        Some((metrics, live_turn, turns))
    }) {
        Some(((metrics, live_turn, Some(turns)), verified_fp)) => (
            metrics,
            live_turn,
            Some(PreScannedParent { turns, verified_fp }),
        ),
        Some(((metrics, live_turn, None), _)) => (metrics, live_turn, None),
        None => (
            ConversationMetrics::default(),
            ActiveOrchestratorTurn::default(),
            None,
        ),
    }
}

#[derive(Clone, Copy, PartialEq, prost::Message)]
pub(crate) struct ConversationCost {
    #[prost(double, optional, tag = "1")]
    pub(crate) total_usd: Option<f64>,
    #[prost(double, optional, tag = "2")]
    pub(crate) subagent_usd: Option<f64>,
    #[prost(uint64, tag = "3")]
    pub(crate) unpriced_turns: u64,
}

const CONV_COST_SHARD_SCHEMA_VERSION: u32 = 6;
const CONV_COST_MAX_SHARDS: usize = 32;
const MAX_CONV_COST_SHARD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_COST_PRUNE_SCAN: usize = 128;
const TOPOLOGY_RECHECK_INTERVAL_SECS: u64 = 5;

const PB_DB_STATE_PENDING: u32 = 0;
const PB_DB_STATE_ABSENT: u32 = 1;
const PB_DB_STATE_VERIFIED: u32 = 2;

/// Self-contained per-DB turn payload with local string table so unchanged DB slots can be
/// carried verbatim across incremental shard updates without re-interning or compaction.
#[derive(prost::Message)]
struct PbDbTurns {
    #[prost(string, repeated, tag = "1")]
    strings: Vec<String>,
    #[prost(message, repeated, tag = "2")]
    turns: Vec<PbRawTurn>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PbDbEntry {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(uint32, tag = "2")]
    state: u32,
    #[prost(message, optional, tag = "3")]
    fp: Option<PbDbFingerprint>,
    /// Pre-encoded [`PbDbTurns`] bytes; carried verbatim across incremental shard updates.
    #[prost(bytes = "vec", tag = "4")]
    turns_pb: Vec<u8>,
}

impl PbDbEntry {
    fn has_valid_turns_pb(&self) -> bool {
        if self.state != PB_DB_STATE_VERIFIED || self.turns_pb.is_empty() {
            return true;
        }
        PbDbTurns::decode(self.turns_pb.as_slice()).is_ok_and(|pb| {
            let len = pb.strings.len();
            pb.turns.iter().all(|t| {
                u8::try_from(t.ts_quality).is_ok()
                    && t.resp_idx.is_none_or(|i| (i as usize) < len)
                    && t.disp_idx.is_none_or(|i| (i as usize) < len)
            })
        })
    }
}

/// Header-only projection of [`PbDbEntry`] omitting tag `4` (`turns_pb`) so warm cache hits
/// skip all per-DB turn payloads in O(1) wire jumps.
#[derive(prost::Message)]
struct PbDbEntryHeader {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(uint32, tag = "2")]
    state: u32,
    #[prost(message, optional, tag = "3")]
    fp: Option<PbDbFingerprint>,
}

impl PbDbEntryHeader {
    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        match (self.state, self.fp, current) {
            (PB_DB_STATE_ABSENT, _, None) => true,
            (PB_DB_STATE_VERIFIED, Some(fp), Some(cur)) => {
                DbFileFingerprint::from(fp).matches_stat(&cur)
            }
            _ => false,
        }
    }
}

/// Shared metadata header embedded identically in [`ConvCostShard`] and [`PbConvCostShardHeader`].
#[derive(Clone, PartialEq, prost::Message)]
struct ShardHeader {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(string, tag = "2")]
    cli_dir: String,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(bool, tag = "4")]
    complete: bool,
    #[prost(int64, optional, tag = "5")]
    conv_dir_mtime_secs: Option<i64>,
    #[prost(uint32, tag = "6")]
    conv_dir_mtime_nanos: u32,
    #[prost(message, optional, tag = "7")]
    summaries_fp: Option<PbDbFingerprint>,
    #[prost(uint64, tag = "8")]
    topology_checked_at: u64,
    #[prost(message, optional, tag = "9")]
    pricing_fp: Option<PricingFileFingerprint>,
    #[prost(message, optional, tag = "10")]
    cost: Option<ConversationCost>,
}

impl ShardHeader {
    fn conv_dir_mtime(&self) -> Option<(i64, u32)> {
        self.conv_dir_mtime_secs
            .map(|secs| (secs, self.conv_dir_mtime_nanos))
    }

    fn is_valid_identity<'a>(
        &self,
        cli_dir: &Path,
        conv_id_lower: &str,
        mut descendant_ids: impl Iterator<Item = &'a str>,
    ) -> bool {
        self.schema_version == CONV_COST_SHARD_SCHEMA_VERSION
            && self.cli_dir == cli_dir.to_string_lossy()
            && self.conversation_id == conv_id_lower
            && descendant_ids.all(|id| {
                is_valid_uuid(id)
                    && !id.bytes().any(|b| b.is_ascii_uppercase())
                    && id != conv_id_lower
            })
    }

    /// Returns `true` when cached descendant topology can be reused without opening
    /// `conversation_summaries.db`.
    ///
    /// Only short-circuits on `descendant_count >= payload_total_subagents` when
    /// `payload_total_subagents > 0`, so `/swarm` and `run_workflow` sessions (where stdin
    /// `payload.subagents` is empty) still re-probe `conversation_summaries.db` once the
    /// throttle interval elapses after a summaries mutation.
    fn should_skip_topology_recheck(
        &self,
        conv_dir_mtime: Option<(i64, u32)>,
        summaries_fp: Option<DbFileFingerprint>,
        now_unix_secs: u64,
        payload_total_subagents: usize,
        descendant_count: usize,
    ) -> bool {
        let cached_sum = self.summaries_fp.map(DbFileFingerprint::from);
        if cached_sum.is_some() != summaries_fp.is_some() || conv_dir_mtime != self.conv_dir_mtime()
        {
            return false;
        }
        let summaries_match = match (cached_sum, summaries_fp) {
            (None, None) => true,
            (Some(c), Some(cur)) => c.matches_stat(&cur),
            _ => false,
        };
        summaries_match
            || now_unix_secs.saturating_sub(self.topology_checked_at)
                < TOPOLOGY_RECHECK_INTERVAL_SECS
            || (payload_total_subagents > 0 && descendant_count >= payload_total_subagents)
    }
}

/// Sharded per-conversation incremental cost cache persisted in `cost_<uuid>.pb`.
#[derive(Clone, PartialEq, prost::Message)]
struct ConvCostShard {
    #[prost(message, optional, tag = "1")]
    header: Option<ShardHeader>,
    #[prost(message, optional, tag = "2")]
    parent: Option<PbDbEntry>,
    #[prost(message, repeated, tag = "3")]
    descendants: Vec<PbDbEntry>,
}

/// Lightweight header projection of [`ConvCostShard`] for warm `lstat`-only cache hits,
/// skipping all `turns_pb` turn payloads.
#[derive(prost::Message)]
struct PbConvCostShardHeader {
    #[prost(message, optional, tag = "1")]
    header: Option<ShardHeader>,
    #[prost(message, optional, tag = "2")]
    parent: Option<PbDbEntryHeader>,
    #[prost(message, repeated, tag = "3")]
    descendants: Vec<PbDbEntryHeader>,
}

fn encode_db_turns(turns: &[RawTurn]) -> Vec<u8> {
    if turns.is_empty() {
        return Vec::new();
    }
    let mut interner = StringInterner::default();
    let pb_turns = turns
        .iter()
        .map(|t| PbRawTurn::from_domain(t, &mut interner))
        .collect();
    PbDbTurns {
        strings: interner.strings,
        turns: pb_turns,
    }
    .encode_to_vec()
}

/// Lifecycle state for a parent or descendant SQLite DB slot inside a cost scan and shard.
///
/// `Unverified` carries turns from a seqlock-raced read so the current live render can still
/// return an estimate, while serializing as `PB_DB_STATE_PENDING` so unverified data is never
/// persisted as verified or absent.
#[derive(Debug, Clone, PartialEq)]
enum DbSlotState {
    Pending,
    Absent,
    Unverified(Vec<RawTurn>),
    Verified {
        fp: DbFileFingerprint,
        turns_pb: Vec<u8>,
    },
}

impl DbSlotState {
    fn from_scan(turns: Vec<RawTurn>, verified_fp: Option<DbFileFingerprint>) -> Self {
        match verified_fp {
            Some(fp) => Self::Verified {
                fp,
                turns_pb: encode_db_turns(&turns),
            },
            None => Self::Unverified(turns),
        }
    }

    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        match (self, current) {
            (Self::Absent, None) => true,
            (Self::Verified { fp, .. }, Some(cur)) => fp.matches_stat(&cur),
            _ => false,
        }
    }

    fn is_available(&self) -> bool {
        !matches!(self, Self::Pending)
    }

    fn is_persisted_complete(&self) -> bool {
        matches!(self, Self::Absent | Self::Verified { .. })
    }

    fn to_pb(&self, id: String) -> PbDbEntry {
        let (state, fp, turns_pb) = match self {
            Self::Pending | Self::Unverified(_) => (PB_DB_STATE_PENDING, None, Vec::new()),
            Self::Absent => (PB_DB_STATE_ABSENT, None, Vec::new()),
            Self::Verified { fp, turns_pb } => {
                (PB_DB_STATE_VERIFIED, Some((*fp).into()), turns_pb.clone())
            }
        };
        PbDbEntry {
            id,
            state,
            fp,
            turns_pb,
        }
    }

    fn from_pb(entry: PbDbEntry) -> Self {
        match (entry.state, entry.fp) {
            (PB_DB_STATE_ABSENT, _) => Self::Absent,
            (PB_DB_STATE_VERIFIED, Some(fp)) => Self::Verified {
                fp: fp.into(),
                turns_pb: entry.turns_pb,
            },
            _ => Self::Pending,
        }
    }

    fn push_turns(&self, is_sub: bool, out: &mut Vec<(bool, RawTurn)>) -> bool {
        match self {
            Self::Absent => true,
            Self::Pending => false,
            Self::Unverified(turns) => {
                out.extend(turns.iter().cloned().map(|t| (is_sub, t)));
                true
            }
            Self::Verified { turns_pb, .. } => {
                if turns_pb.is_empty() {
                    return true;
                }
                let Ok(decoded) = PbDbTurns::decode(turns_pb.as_slice()) else {
                    return false;
                };
                out.reserve(decoded.turns.len());
                for raw in decoded.turns {
                    let Some(turn) = raw.into_domain(&decoded.strings) else {
                        return false;
                    };
                    out.push((is_sub, turn));
                }
                true
            }
        }
    }
}

/// Descendant `lstat` state forwarded from [`lookup_cached_conversation_cost`] on a cache miss.
enum DescendantCheck {
    /// Descendants were not stat-verified during lookup (e.g. parent/pricing/topology miss).
    Unchecked,
    /// Every cached descendant was stat-verified; only these entries need rescanning if topology is reused.
    Dirty(Vec<(String, Option<DbFileFingerprint>)>),
}

/// Raw shard bytes and dirty-descendant subset carried from a cache miss into incremental rescan.
pub(crate) struct CostCacheMiss {
    raw_bytes: Vec<u8>,
    /// `true` when `lookup_cached_conversation_cost` already `lstat`-verified the parent DB is fresh.
    pub(crate) parent_verified_fresh: bool,
    descendant_check: DescendantCheck,
}

/// Result of a fast `lstat`-only lookup in `cost_<uuid>.pb`.
pub(crate) enum CostCacheLookup {
    /// Complete, valid cache hit (zero SQLite opens and zero pricing JSON parsing required).
    Hit(Option<ConversationCost>),
    /// Cache miss (or incomplete shard); carries any already-read shard bytes and stat'd fingerprints
    /// so incremental rescan avoids reading `cost_<uuid>.pb` or re-statting DBs twice.
    Miss(Option<CostCacheMiss>),
}

/// Diagnostics reported by [`estimate_conversation_cost_detailed`] for verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CostScanStats {
    pub(crate) parent_opened: bool,
    pub(crate) summaries_opened: bool,
    pub(crate) descendants_opened: usize,
    pub(crate) complete: bool,
}

fn shard_filename(conv_id_lower: &str) -> String {
    format!("cost_{conv_id_lower}.pb")
}

struct ParentProbe {
    conv_dir: PathBuf,
    conv_dir_is_real: bool,
    conv_dir_mtime: Option<(i64, u32)>,
    db_path: Option<PathBuf>,
    fp: Option<DbFileFingerprint>,
}

/// Probes `conversations/` directory mtime and symlink-safe parent DB status/fingerprint once.
/// Returns `None` when the parent DB or its sidecars are unsafe (symlinked).
fn probe_parent_context(cli_dir: &Path, conversation_id: &str) -> Option<ParentProbe> {
    let conv_dir = cli_dir.join("conversations");
    let conv_dir_meta = fs::symlink_metadata(&conv_dir)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
    let db_path = match resolve_conversation_db_status(cli_dir, conversation_id) {
        ConversationDbResolution::Valid(path) => Some(path),
        ConversationDbResolution::Missing => None,
        ConversationDbResolution::Unsafe => return None,
    };
    let fp = db_path.as_deref().and_then(db_file_fingerprint);
    Some(ParentProbe {
        conv_dir,
        conv_dir_is_real: conv_dir_meta.is_some(),
        conv_dir_mtime: conv_dir_meta.as_ref().map(modified_timestamp),
        db_path,
        fp,
    })
}

fn decode_validated_shard(
    bytes: &[u8],
    cli_dir: &Path,
    conv_id_lower: &str,
) -> Option<ConvCostShard> {
    let parsed = ConvCostShard::decode(bytes).ok()?;
    let header = parsed.header.as_ref()?;
    let valid_identity = header.is_valid_identity(
        cli_dir,
        conv_id_lower,
        parsed.descendants.iter().map(|d| d.id.as_str()),
    );
    let valid_turns = parsed
        .parent
        .as_ref()
        .is_none_or(PbDbEntry::has_valid_turns_pb)
        && parsed.descendants.iter().all(PbDbEntry::has_valid_turns_pb);
    (valid_identity && valid_turns).then_some(parsed)
}

fn write_cost_shard_with_limit(
    cache_dir: &Path,
    shard: &ConvCostShard,
    prune_on_write: bool,
    max_shards: usize,
) {
    let Some(header) = shard.header.as_ref() else {
        return;
    };
    let file_name = shard_filename(&header.conversation_id);
    let cache_path = cache_dir.join(&file_name);
    if !is_safe_cache_target(&cache_path) {
        return;
    }
    let bytes = shard.encode_to_vec();
    if bytes.len() as u64 > MAX_CONV_COST_SHARD_BYTES {
        return;
    }
    if atomic_write_cache(&cache_path, &bytes).is_ok() && prune_on_write {
        let others = collect_regular_files_with_mtime(cache_dir, MAX_COST_PRUNE_SCAN, |name| {
            name != file_name
                && name
                    .strip_prefix("cost_")
                    .and_then(|rest| rest.strip_suffix(".pb"))
                    .is_some_and(is_valid_uuid)
        });
        evict_oldest_files(others, max_shards.saturating_sub(1));
    }
}

/// Fast `lstat`-only lookup in `cost_<uuid>.pb` before parsing `models_dev_pricing.json`
/// or opening any SQLite DB for cost scanning. Uses a header-only protobuf projection that
/// skips all per-DB turn payloads in O(1) on warm cache hits.
pub(crate) fn lookup_cached_conversation_cost(
    cache_dir: &Path,
    cli_dir: &Path,
    conversation_id: &str,
    pricing_fp: PricingFileFingerprint,
    now_unix_secs: u64,
    payload_total_subagents: usize,
) -> CostCacheLookup {
    if !is_valid_uuid(conversation_id) {
        return CostCacheLookup::Miss(None);
    }
    let conv_id_lower = conversation_id.to_ascii_lowercase();
    let path = cache_dir.join(shard_filename(&conv_id_lower));
    let Ok((raw_bytes, _)) = read_bounded_regular_file(&path, MAX_CONV_COST_SHARD_BYTES) else {
        return CostCacheLookup::Miss(None);
    };
    let Ok(pb) = PbConvCostShardHeader::decode(raw_bytes.as_slice()) else {
        return CostCacheLookup::Miss(None);
    };
    let Some(header) = pb.header.as_ref() else {
        return CostCacheLookup::Miss(None);
    };
    if !header.is_valid_identity(
        cli_dir,
        &conv_id_lower,
        pb.descendants.iter().map(|entry| entry.id.as_str()),
    ) {
        return CostCacheLookup::Miss(None);
    }

    let Some(probe) = probe_parent_context(cli_dir, conversation_id) else {
        return CostCacheLookup::Miss(None);
    };
    let parent_matches = pb.parent.as_ref().is_some_and(|p| p.matches_stat(probe.fp));
    let unverified_miss = |raw_bytes: Vec<u8>, parent_verified_fresh: bool| {
        CostCacheLookup::Miss(Some(CostCacheMiss {
            raw_bytes,
            parent_verified_fresh,
            descendant_check: DescendantCheck::Unchecked,
        }))
    };

    let valid_cost = header.cost.is_none_or(|c| {
        c.total_usd.is_none_or(|v| v.is_finite() && v >= 0.0)
            && c.subagent_usd.is_none_or(|v| v.is_finite() && v >= 0.0)
    });
    if !header.complete || header.pricing_fp.unwrap_or_default() != pricing_fp || !valid_cost {
        return unverified_miss(raw_bytes, parent_matches);
    }
    if !parent_matches {
        return unverified_miss(raw_bytes, false);
    }

    let summaries_fp = db_file_fingerprint(&cli_dir.join("conversation_summaries.db"));
    if !header.should_skip_topology_recheck(
        probe.conv_dir_mtime,
        summaries_fp,
        now_unix_secs,
        payload_total_subagents,
        pb.descendants.len(),
    ) {
        return unverified_miss(raw_bytes, true);
    }

    // Zero allocations on warm cache hit; only record actually dirty descendants on miss.
    let mut dirty_descendants: Vec<(String, Option<DbFileFingerprint>)> = Vec::new();
    for entry in &pb.descendants {
        let cur_fp = probe
            .conv_dir_is_real
            .then(|| db_file_fingerprint(&probe.conv_dir.join(format!("{}.db", entry.id))))
            .flatten();
        if !entry.matches_stat(cur_fp) {
            dirty_descendants.push((entry.id.clone(), cur_fp));
        }
    }
    if !dirty_descendants.is_empty() {
        return CostCacheLookup::Miss(Some(CostCacheMiss {
            raw_bytes,
            parent_verified_fresh: true,
            descendant_check: DescendantCheck::Dirty(dirty_descendants),
        }));
    }

    CostCacheLookup::Hit(header.cost)
}

fn price_conversation_turns(
    deduped: &[(bool, RawTurn)],
    pricing: &PricingCatalog,
) -> Option<ConversationCost> {
    let pricer = TurnPricer::build(pricing, deduped.iter().map(|(_, t)| t));
    let (mut parent_usd, mut parent_priced, mut parent_unpriced) = (0.0_f64, 0_u64, 0_u64);
    let (mut sub_usd, mut sub_priced, mut sub_unpriced) = (0.0_f64, 0_u64, 0_u64);

    for (is_sub, turn) in deduped {
        if !turn.has_billable_usage() {
            continue;
        }
        let (usd_acc, priced_acc, unpriced_acc) = if *is_sub {
            (&mut sub_usd, &mut sub_priced, &mut sub_unpriced)
        } else {
            (&mut parent_usd, &mut parent_priced, &mut parent_unpriced)
        };
        match pricer.price_turn(turn).cost_usd {
            Some(usd) => {
                *usd_acc += usd;
                *priced_acc += 1;
            }
            None => *unpriced_acc += 1,
        }
    }

    let total_priced = parent_priced + sub_priced;
    let total_unpriced = parent_unpriced + sub_unpriced;
    let total_usd = parent_usd + sub_usd;
    (total_priced > 0 || total_unpriced > 0).then(|| ConversationCost {
        total_usd: (total_priced > 0 && total_usd.is_finite()).then(|| round_usd_6(total_usd)),
        subagent_usd: (sub_priced > 0 && sub_usd.is_finite()).then(|| round_usd_6(sub_usd)),
        unpriced_turns: total_unpriced,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit dependency injection for incremental cost cache scan"
)]
pub(crate) fn estimate_conversation_cost_detailed<'a>(
    cli_dir: &Path,
    conversation_id: &str,
    resolve_pricing: impl FnOnce() -> Cow<'a, PricingCatalog>,
    pre_scanned_parent: Option<PreScannedParent>,
    cache_target: Option<(&Path, PricingFileFingerprint)>,
    existing_miss: Option<CostCacheMiss>,
    now_unix_secs: u64,
    payload_total_subagents: usize,
    budget: ScanBudget,
) -> (Option<ConversationCost>, CostScanStats) {
    let mut stats = CostScanStats::default();
    if !is_valid_uuid(conversation_id) {
        return (None, stats);
    }

    let conv_id_lower = conversation_id.to_ascii_lowercase();
    let (existing_shard, descendant_check) = match existing_miss {
        Some(m) => (
            decode_validated_shard(&m.raw_bytes, cli_dir, &conv_id_lower),
            m.descendant_check,
        ),
        None => (None, DescendantCheck::Unchecked),
    };
    let loaded_shard = existing_shard.or_else(|| {
        cache_target.and_then(|(dir, _)| {
            let (bytes, _) = read_bounded_regular_file(
                &dir.join(shard_filename(&conv_id_lower)),
                MAX_CONV_COST_SHARD_BYTES,
            )
            .ok()?;
            decode_validated_shard(&bytes, cli_dir, &conv_id_lower)
        })
    });
    let is_new_shard = loaded_shard.is_none();

    let (mut parent_slot, mut descendants, prev_header) = match loaded_shard {
        Some(shard) => (
            shard
                .parent
                .map_or(DbSlotState::Pending, DbSlotState::from_pb),
            shard
                .descendants
                .into_iter()
                .map(|entry| (entry.id.clone(), DbSlotState::from_pb(entry)))
                .collect(),
            shard.header,
        ),
        None => (DbSlotState::Pending, BTreeMap::new(), None),
    };

    let mut dbs_scanned = 0usize;
    let mut budget_exhausted = false;

    // Step 1: Validate or scan parent DB via symlink-safe `probe_parent_context`.
    let Some(probe) = probe_parent_context(cli_dir, conversation_id) else {
        return (None, stats);
    };

    if !parent_slot.matches_stat(probe.fp) {
        match probe.db_path.as_deref() {
            None => parent_slot = DbSlotState::Absent,
            Some(db_path) if budget.allows(dbs_scanned) => {
                stats.parent_opened = true;
                dbs_scanned += 1;
                let scanned = match pre_scanned_parent {
                    Some(pre) => Some((pre.turns, pre.verified_fp)),
                    None => read_db_with_seqlock(db_path, |conn| {
                        extract_sqlite_db_turns(conn, None, Some(conversation_id))
                    }),
                };
                let Some((turns, verified_fp)) = scanned else {
                    return (None, stats);
                };
                parent_slot = DbSlotState::from_scan(turns, verified_fp);
            }
            Some(_) => {
                parent_slot = DbSlotState::Pending;
                budget_exhausted = true;
            }
        }
    }

    // Step 2: Topology discovery (decoupled from unrelated conversation_summaries.db FTS5 churn).
    let summaries_stat_fp = db_file_fingerprint(&cli_dir.join("conversation_summaries.db"));
    let reusable_topology = prev_header.as_ref().filter(|h| {
        h.should_skip_topology_recheck(
            probe.conv_dir_mtime,
            summaries_stat_fp,
            now_unix_secs,
            payload_total_subagents,
            descendants.len(),
        )
    });

    let (topology_verified, eff_conv_dir_mtime, eff_summaries_fp, eff_topology_checked_at) =
        if let Some(h) = reusable_topology {
            (
                true,
                h.conv_dir_mtime(),
                h.summaries_fp.map(DbFileFingerprint::from),
                h.topology_checked_at,
            )
        } else {
            stats.summaries_opened = true;
            match resolve_descendant_conversation_ids(cli_dir, conversation_id) {
                Some(discovered) => {
                    let discovered_set: HashSet<&str> =
                        discovered.iter().map(String::as_str).collect();
                    descendants.retain(|k, _| discovered_set.contains(k.as_str()));
                    for id in discovered {
                        descendants.entry(id).or_insert(DbSlotState::Pending);
                    }
                    (true, probe.conv_dir_mtime, summaries_stat_fp, now_unix_secs)
                }
                None => match prev_header.as_ref() {
                    Some(h) => (
                        false,
                        h.conv_dir_mtime(),
                        h.summaries_fp.map(DbFileFingerprint::from),
                        h.topology_checked_at,
                    ),
                    None => (false, None, None, 0),
                },
            }
        };

    // Step 3: Incrementally scan only uncached or fingerprint-changed descendants under budget.
    if !budget_exhausted {
        let candidates: Vec<(String, Option<DbFileFingerprint>)> =
            match (reusable_topology.is_some(), descendant_check) {
                (true, DescendantCheck::Dirty(dirty)) => dirty,
                _ => descendants
                    .iter()
                    .filter_map(|(desc_id, slot)| {
                        let cur_stat_fp = probe
                            .conv_dir_is_real
                            .then(|| {
                                db_file_fingerprint(&probe.conv_dir.join(format!("{desc_id}.db")))
                            })
                            .flatten();
                        (!slot.matches_stat(cur_stat_fp)).then(|| (desc_id.clone(), cur_stat_fp))
                    })
                    .collect(),
            };
        for (desc_id, cur_stat_fp) in candidates {
            if cur_stat_fp.is_none() {
                descendants.insert(desc_id, DbSlotState::Absent);
                continue;
            }
            if !budget.allows(dbs_scanned) {
                budget_exhausted = true;
                break;
            }
            stats.descendants_opened += 1;
            dbs_scanned += 1;
            let db_path = probe.conv_dir.join(format!("{desc_id}.db"));
            let scanned = read_db_with_seqlock(&db_path, |conn| {
                extract_sqlite_db_turns(conn, None, Some(&desc_id))
            });
            let next_state = scanned.map_or(DbSlotState::Pending, |(turns, fp)| {
                DbSlotState::from_scan(turns, fp)
            });
            descendants.insert(desc_id, next_state);
        }
    }

    let can_compute_now = topology_verified
        && !budget_exhausted
        && parent_slot.is_available()
        && descendants.values().all(DbSlotState::is_available);
    let complete = can_compute_now
        && parent_slot.is_persisted_complete()
        && descendants.values().all(DbSlotState::is_persisted_complete);
    stats.complete = complete;

    let cost = if can_compute_now {
        let mut tagged = Vec::new();
        if !parent_slot.push_turns(false, &mut tagged)
            || !descendants
                .values()
                .all(|slot| slot.push_turns(true, &mut tagged))
        {
            return (None, stats);
        }
        if tagged.is_empty() {
            None
        } else {
            let deduped = deduplicate_parent_priority_turns(
                tagged,
                |(_, turn)| turn,
                |(is_sub, _)| *is_sub,
                |dst, (_, other)| merge_raw_turn(&mut dst.1, other),
            );
            let pricing = resolve_pricing();
            price_conversation_turns(&deduped, pricing.as_ref())
        }
    } else {
        None
    };

    if let Some((cache_dir, pricing_fp)) = cache_target {
        let shard = ConvCostShard {
            header: Some(ShardHeader {
                schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
                cli_dir: cli_dir.to_string_lossy().into_owned(),
                conversation_id: conv_id_lower,
                complete,
                conv_dir_mtime_secs: eff_conv_dir_mtime.map(|(secs, _)| secs),
                conv_dir_mtime_nanos: eff_conv_dir_mtime.map_or(0, |(_, nanos)| nanos),
                summaries_fp: eff_summaries_fp.map(Into::into),
                topology_checked_at: eff_topology_checked_at,
                pricing_fp: Some(pricing_fp),
                cost: complete.then_some(cost).flatten(),
            }),
            parent: parent_slot
                .is_persisted_complete()
                .then(|| parent_slot.to_pb(String::new())),
            descendants: descendants
                .iter()
                .map(|(id, slot)| slot.to_pb(id.clone()))
                .collect(),
        };
        write_cost_shard_with_limit(cache_dir, &shard, is_new_shard, CONV_COST_MAX_SHARDS);
    }

    (cost, stats)
}

/// Estimates the subtotal for priced usage in a SQLite conversation and any descendant subagents,
/// incrementally reusing cached per-DB turns under `budget` and persisting progress to
/// `cost_<uuid>.pb`.
#[expect(
    clippy::too_many_arguments,
    reason = "forwards explicit incremental cost cache parameters"
)]
pub(crate) fn estimate_conversation_cost_usd_with_pre_scanned_parent<'a>(
    cli_dir: &Path,
    conversation_id: &str,
    resolve_pricing: impl FnOnce() -> Cow<'a, PricingCatalog>,
    pre_scanned_parent: Option<PreScannedParent>,
    cache_target: Option<(&Path, PricingFileFingerprint)>,
    existing_miss: Option<CostCacheMiss>,
    now_unix_secs: u64,
    payload_total_subagents: usize,
    budget: ScanBudget,
) -> Option<ConversationCost> {
    estimate_conversation_cost_detailed(
        cli_dir,
        conversation_id,
        resolve_pricing,
        pre_scanned_parent,
        cache_target,
        existing_miss,
        now_unix_secs,
        payload_total_subagents,
        budget,
    )
    .0
}

#[cfg(test)]
fn estimate_conversation_cost_usd(
    cli_dir: &Path,
    conversation_id: &str,
    pricing: &PricingCatalog,
) -> Option<ConversationCost> {
    estimate_conversation_cost_usd_with_pre_scanned_parent(
        cli_dir,
        conversation_id,
        || Cow::Borrowed(pricing),
        None,
        None,
        None,
        0,
        0,
        ScanBudget::Unlimited,
    )
}

#[cfg(test)]
#[path = "cost_cache_tests.rs"]
mod tests;
