//! Sharded per-conversation incremental SQLite cost cache (`cost_<uuid>.pb`) and bounded
//! hot-path [`ScanBudget`] executor.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::Path;
use std::time::Instant;

use prost::Message as _;

use super::summaries::resolve_descendant_conversation_ids;
use super::{
    db_file_fingerprint, deduplicate_parent_priority_turns, extract_sqlite_db_turns,
    has_billable_tokens, merge_turn_core, valid_native_cost, DbFileFingerprint, PbDbFingerprint,
    RawTurn, StringInterner, TurnIdentities, TurnMergeSource, TurnMergeTarget, TurnPricer,
    TurnPricingView,
};
use crate::agy::db::{
    is_valid_uuid, query_conversation_snapshot_for_id, read_db_with_seqlock,
    resolve_conversation_db_path, resolve_conversation_db_status, ActiveOrchestratorTurn,
    ConversationDbResolution, ConversationMetrics,
};
use crate::stats::pricing::{
    round_usd_6, ModelPricingRate, PricingCatalog, PricingFileFingerprint,
};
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

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct ConversationCost {
    pub(crate) total_usd: Option<f64>,
    pub(crate) subagent_usd: Option<f64>,
    pub(crate) unpriced_turns: u64,
}

const CONV_COST_SHARD_SCHEMA_VERSION: u32 = 5;
const CONV_COST_MAX_SHARDS: usize = 32;
const MAX_CONV_COST_SHARD_BYTES: u64 = 4 * 1024 * 1024;
const MAX_COST_PRUNE_SCAN: usize = 128;
const TOPOLOGY_RECHECK_INTERVAL_SECS: u64 = 5;
const MAX_UNCOMPACTED_STRINGS: usize = 64;

fn fnv1a_64_nonzero(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash.max(1)
}

#[derive(Default)]
struct PreHashedIdHasher(u64);

impl Hasher for PreHashedIdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = self.0.rotate_left(7) ^ i;
    }
}

fn hash_opt_id(id: Option<&str>) -> u64 {
    id.map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(0, fnv1a_64_nonzero)
}

type ModelTuple = (Option<u32>, Option<u32>, u64);

/// Compact `prost::Message` of cost-relevant turn fields (zero per-turn heap allocations).
/// Model strings are interned in [`ConvCostShard::strings`]; per-turn UUID identities are hashed
/// to non-zero 64-bit FNV-1a tags (`0` = absent).
#[derive(Clone, Copy, PartialEq, prost::Message)]
struct CostTurn {
    #[prost(uint64, tag = "1")]
    model_enum: u64,
    #[prost(uint32, optional, tag = "2")]
    resp_idx: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    disp_idx: Option<u32>,
    #[prost(uint64, tag = "4")]
    input_tokens: u64,
    #[prost(uint64, tag = "5")]
    cache_read_tokens: u64,
    #[prost(uint64, tag = "6")]
    cache_write_tokens: u64,
    #[prost(uint64, tag = "7")]
    output_tokens: u64,
    #[prost(double, optional, tag = "8")]
    native_cost_usd: Option<f64>,
    #[prost(fixed64, tag = "9")]
    response_id: u64,
    #[prost(fixed64, tag = "10")]
    message_id: u64,
    #[prost(fixed64, tag = "11")]
    request_id: u64,
}

#[derive(prost::Message)]
struct PbDbTurns {
    #[prost(message, repeated, tag = "1")]
    turns: Vec<CostTurn>,
}

#[derive(Clone, Copy, prost::Message)]
struct PbPricingFingerprint {
    #[prost(bool, tag = "1")]
    exists: bool,
    #[prost(int64, tag = "2")]
    mtime_secs: i64,
    #[prost(uint32, tag = "3")]
    mtime_nanos: u32,
    #[prost(uint64, tag = "4")]
    size_bytes: u64,
}

impl From<PricingFileFingerprint> for PbPricingFingerprint {
    fn from(fp: PricingFileFingerprint) -> Self {
        Self {
            exists: fp.exists,
            mtime_secs: fp.mtime_secs,
            mtime_nanos: fp.mtime_nanos,
            size_bytes: fp.size_bytes,
        }
    }
}

impl From<PbPricingFingerprint> for PricingFileFingerprint {
    fn from(pb: PbPricingFingerprint) -> Self {
        Self {
            exists: pb.exists,
            mtime_secs: pb.mtime_secs,
            mtime_nanos: pb.mtime_nanos,
            size_bytes: pb.size_bytes,
        }
    }
}

#[derive(Clone, Copy, prost::Message)]
struct PbConversationCost {
    #[prost(double, optional, tag = "1")]
    total_usd: Option<f64>,
    #[prost(double, optional, tag = "2")]
    subagent_usd: Option<f64>,
    #[prost(uint64, tag = "3")]
    unpriced_turns: u64,
}

impl From<ConversationCost> for PbConversationCost {
    fn from(c: ConversationCost) -> Self {
        Self {
            total_usd: c.total_usd,
            subagent_usd: c.subagent_usd,
            unpriced_turns: c.unpriced_turns,
        }
    }
}

impl From<PbConversationCost> for ConversationCost {
    fn from(c: PbConversationCost) -> Self {
        Self {
            total_usd: c.total_usd,
            subagent_usd: c.subagent_usd,
            unpriced_turns: c.unpriced_turns,
        }
    }
}

#[derive(Clone, Copy, prost::Message)]
struct PbTimestamp {
    #[prost(int64, tag = "1")]
    secs: i64,
    #[prost(uint32, tag = "2")]
    nanos: u32,
}

const PB_DB_STATE_PENDING: u32 = 0;
const PB_DB_STATE_ABSENT: u32 = 1;
const PB_DB_STATE_VERIFIED: u32 = 2;

#[derive(prost::Message)]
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

/// Shared `lstat` fingerprint summary for both [`PbDbEntryHeader`] and [`DbSlotState`].
#[derive(Clone, Copy)]
enum DbStatSummary {
    Pending,
    Absent,
    Verified(DbFileFingerprint),
}

impl DbStatSummary {
    fn matches_stat(self, current: Option<DbFileFingerprint>) -> bool {
        match (self, current) {
            (Self::Absent, None) => true,
            (Self::Verified(fp), Some(cur)) => fp.matches_stat(&cur),
            _ => false,
        }
    }
}

impl PbDbEntryHeader {
    fn stat_summary(&self) -> DbStatSummary {
        match self.state {
            PB_DB_STATE_ABSENT => DbStatSummary::Absent,
            PB_DB_STATE_VERIFIED => self.fp.map_or(DbStatSummary::Pending, |fp| {
                DbStatSummary::Verified(fp.into())
            }),
            _ => DbStatSummary::Pending,
        }
    }

    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        self.stat_summary().matches_stat(current)
    }
}

#[derive(prost::Message)]
struct PbConvCostShard {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(string, tag = "2")]
    cli_dir: String,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(bool, tag = "4")]
    complete: bool,
    #[prost(message, optional, tag = "5")]
    conv_dir_mtime: Option<PbTimestamp>,
    #[prost(message, optional, tag = "6")]
    summaries_fp: Option<PbDbFingerprint>,
    #[prost(uint64, tag = "7")]
    topology_checked_at: u64,
    #[prost(message, optional, tag = "8")]
    pricing_fp: Option<PbPricingFingerprint>,
    #[prost(message, optional, tag = "9")]
    cost: Option<PbConversationCost>,
    #[prost(string, repeated, tag = "10")]
    strings: Vec<String>,
    /// Compact JSON of the ~2-5 resolved `(ModelTuple, Option<ModelPricingRate>)` entries.
    #[prost(bytes = "vec", tag = "11")]
    tuple_rates_json: Vec<u8>,
    #[prost(message, optional, tag = "12")]
    parent: Option<PbDbEntry>,
    #[prost(message, repeated, tag = "13")]
    descendants: Vec<PbDbEntry>,
}

/// Lightweight header projection of [`PbConvCostShard`] for warm `lstat`-only cache hits,
/// skipping `strings`, `tuple_rates_json`, and all `turns_pb` turn payloads.
#[derive(prost::Message)]
struct PbConvCostShardHeader {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(string, tag = "2")]
    cli_dir: String,
    #[prost(string, tag = "3")]
    conversation_id: String,
    #[prost(bool, tag = "4")]
    complete: bool,
    #[prost(message, optional, tag = "5")]
    conv_dir_mtime: Option<PbTimestamp>,
    #[prost(message, optional, tag = "6")]
    summaries_fp: Option<PbDbFingerprint>,
    #[prost(uint64, tag = "7")]
    topology_checked_at: u64,
    #[prost(message, optional, tag = "8")]
    pricing_fp: Option<PbPricingFingerprint>,
    #[prost(message, optional, tag = "9")]
    cost: Option<PbConversationCost>,
    #[prost(message, optional, tag = "12")]
    parent: Option<PbDbEntryHeader>,
    #[prost(message, repeated, tag = "13")]
    descendants: Vec<PbDbEntryHeader>,
}

impl PbConvCostShardHeader {
    fn topology_snapshot(&self) -> TopologySnapshot {
        TopologySnapshot {
            conv_dir_mtime: self.conv_dir_mtime.map(|t| (t.secs, t.nanos)),
            summaries_fp: self.summaries_fp.map(DbFileFingerprint::from),
            topology_checked_at: self.topology_checked_at,
            descendant_count: self.descendants.len(),
        }
    }
}

impl TurnIdentities for CostTurn {
    type Key<'a> = u64;
    type Hasher = BuildHasherDefault<PreHashedIdHasher>;

    fn identity_keys(&self) -> [Option<u64>; 3] {
        let tag_key = |tag: u64, hash: u64| {
            (hash != 0).then(|| hash.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ tag)
        };
        [
            tag_key(11, self.response_id),
            tag_key(12, self.message_id),
            tag_key(7, self.request_id),
        ]
    }
}

impl CostTurn {
    fn from_raw(turn: &RawTurn, interner: &mut StringInterner) -> Self {
        Self {
            model_enum: turn.model_enum,
            resp_idx: interner.intern_opt(turn.response_model.as_deref()),
            disp_idx: interner.intern_opt(turn.model_display_name.as_deref()),
            input_tokens: turn.input_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_write_tokens: turn.cache_write_tokens,
            output_tokens: turn.output_tokens,
            native_cost_usd: turn.native_cost_usd,
            response_id: hash_opt_id(turn.response_id.as_deref()),
            message_id: hash_opt_id(turn.message_id.as_deref()),
            request_id: hash_opt_id(turn.request_id.as_deref()),
        }
    }

    fn re_intern(self, src: &[String], dst: &mut StringInterner) -> Self {
        let map_id = |id: Option<u32>, dst: &mut StringInterner| {
            id.and_then(|idx| src.get(idx as usize))
                .map(|s| dst.intern(s))
        };
        Self {
            resp_idx: map_id(self.resp_idx, dst),
            disp_idx: map_id(self.disp_idx, dst),
            ..self
        }
    }

    fn has_billable_usage(&self) -> bool {
        has_billable_tokens(
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.output_tokens,
            self.native_cost_usd,
        )
    }

    fn model_tuple(&self) -> ModelTuple {
        (self.resp_idx, self.disp_idx, self.model_enum)
    }
}

fn encode_db_turns(turns: Vec<CostTurn>) -> Vec<u8> {
    if turns.is_empty() {
        return Vec::new();
    }
    PbDbTurns { turns }.encode_to_vec()
}

fn decode_db_turns_into(turns_pb: &[u8], is_sub: bool, out: &mut Vec<(bool, CostTurn)>) -> bool {
    if turns_pb.is_empty() {
        return true;
    }
    let Ok(decoded) = PbDbTurns::decode(turns_pb) else {
        return false;
    };
    out.reserve(decoded.turns.len());
    for turn in decoded.turns {
        out.push((is_sub, turn));
    }
    true
}

fn merge_cost_turn(dst: &mut CostTurn, other: CostTurn, strings: &[String]) {
    merge_turn_core(
        &mut TurnMergeTarget {
            input_tokens: &mut dst.input_tokens,
            cache_read_tokens: &mut dst.cache_read_tokens,
            cache_write_tokens: &mut dst.cache_write_tokens,
            output_tokens: &mut dst.output_tokens,
            model_enum: &mut dst.model_enum,
            response_model: &mut dst.resp_idx,
            model_display_name: &mut dst.disp_idx,
            native_cost_usd: &mut dst.native_cost_usd,
            response_id: &mut dst.response_id,
            message_id: &mut dst.message_id,
            request_id: &mut dst.request_id,
        },
        TurnMergeSource {
            input_tokens: other.input_tokens,
            cache_read_tokens: other.cache_read_tokens,
            cache_write_tokens: other.cache_write_tokens,
            output_tokens: other.output_tokens,
            model_enum: other.model_enum,
            response_model: other.resp_idx,
            model_display_name: other.disp_idx,
            native_cost_usd: other.native_cost_usd,
            response_id: other.response_id,
            message_id: other.message_id,
            request_id: other.request_id,
        },
        strings,
        |id| *id == 0,
    );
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
    Unverified(Vec<CostTurn>),
    Verified {
        fp: DbFileFingerprint,
        /// Pre-encoded [`PbDbTurns`] bytes carried verbatim across incremental updates.
        turns_pb: Vec<u8>,
    },
}

impl DbSlotState {
    fn stat_summary(&self) -> DbStatSummary {
        match self {
            Self::Absent => DbStatSummary::Absent,
            Self::Verified { fp, .. } => DbStatSummary::Verified(*fp),
            Self::Pending | Self::Unverified(_) => DbStatSummary::Pending,
        }
    }

    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        self.stat_summary().matches_stat(current)
    }

    fn is_available(&self) -> bool {
        !matches!(self, Self::Pending)
    }

    fn is_persisted_complete(&self) -> bool {
        matches!(self, Self::Absent | Self::Verified { .. })
    }

    fn is_valid_turns_pb(&self) -> bool {
        match self {
            Self::Verified { turns_pb, .. } => PbDbTurns::decode(turns_pb.as_slice()).is_ok(),
            Self::Pending | Self::Absent | Self::Unverified(_) => true,
        }
    }

    fn to_pb(&self, id: String) -> PbDbEntry {
        match self {
            Self::Pending | Self::Unverified(_) => PbDbEntry {
                id,
                state: PB_DB_STATE_PENDING,
                fp: None,
                turns_pb: Vec::new(),
            },
            Self::Absent => PbDbEntry {
                id,
                state: PB_DB_STATE_ABSENT,
                fp: None,
                turns_pb: Vec::new(),
            },
            Self::Verified { fp, turns_pb } => PbDbEntry {
                id,
                state: PB_DB_STATE_VERIFIED,
                fp: Some((*fp).into()),
                turns_pb: turns_pb.clone(),
            },
        }
    }

    fn from_pb(entry: PbDbEntry) -> Self {
        match entry.state {
            PB_DB_STATE_ABSENT => Self::Absent,
            PB_DB_STATE_VERIFIED => match entry.fp {
                Some(fp) => Self::Verified {
                    fp: fp.into(),
                    turns_pb: entry.turns_pb,
                },
                None => Self::Pending,
            },
            _ => Self::Pending,
        }
    }
}

/// Sharded per-conversation incremental cost cache persisted in `cost_<uuid>.pb`.
#[derive(Debug, Clone)]
pub(crate) struct ConvCostShard {
    schema_version: u32,
    cli_dir: String,
    conversation_id: String,
    complete: bool,
    conv_dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
    topology_checked_at: u64,
    pricing_fp: PricingFileFingerprint,
    cost: Option<ConversationCost>,
    strings: Vec<String>,
    /// Post-deduplication sorted `(ModelTuple, Option<ModelPricingRate>)` resolved under `pricing_fp`.
    /// Reused iff `pricing_fp` and the exact post-dedup tuple set match.
    tuple_rates: Vec<(ModelTuple, Option<ModelPricingRate>)>,
    parent: DbSlotState,
    /// Discovered descendant IDs mapped to their current [`DbSlotState`].
    descendants: BTreeMap<String, DbSlotState>,
}

impl ConvCostShard {
    fn encode_pb(&self) -> Vec<u8> {
        let tuple_rates_json = if self.tuple_rates.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(&self.tuple_rates).unwrap_or_default()
        };
        let parent = self
            .parent
            .is_persisted_complete()
            .then(|| self.parent.to_pb(String::new()));
        let descendants = self
            .descendants
            .iter()
            .map(|(id, slot)| slot.to_pb(id.clone()))
            .collect();
        PbConvCostShard {
            schema_version: self.schema_version,
            cli_dir: self.cli_dir.clone(),
            conversation_id: self.conversation_id.clone(),
            complete: self.complete,
            conv_dir_mtime: self
                .conv_dir_mtime
                .map(|(secs, nanos)| PbTimestamp { secs, nanos }),
            summaries_fp: self.summaries_fp.map(Into::into),
            topology_checked_at: self.topology_checked_at,
            pricing_fp: Some(self.pricing_fp.into()),
            cost: self.cost.map(Into::into),
            strings: self.strings.clone(),
            tuple_rates_json,
            parent,
            descendants,
        }
        .encode_to_vec()
    }

    fn decode_pb(bytes: &[u8]) -> Option<Self> {
        let pb = PbConvCostShard::decode(bytes).ok()?;
        let tuple_rates = if pb.tuple_rates_json.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice(&pb.tuple_rates_json).ok()?
        };
        let parent = pb.parent.map_or(DbSlotState::Pending, DbSlotState::from_pb);
        let mut descendants = BTreeMap::new();
        for entry in pb.descendants {
            let id = entry.id.clone();
            let state = DbSlotState::from_pb(entry);
            descendants.insert(id, state);
        }
        Some(Self {
            schema_version: pb.schema_version,
            cli_dir: pb.cli_dir,
            conversation_id: pb.conversation_id,
            complete: pb.complete,
            conv_dir_mtime: pb.conv_dir_mtime.map(|t| (t.secs, t.nanos)),
            summaries_fp: pb.summaries_fp.map(DbFileFingerprint::from),
            topology_checked_at: pb.topology_checked_at,
            pricing_fp: pb.pricing_fp.map_or_default(PricingFileFingerprint::from),
            cost: pb.cost.map(Into::into),
            strings: pb.strings,
            tuple_rates,
            parent,
            descendants,
        })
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

fn is_cost_shard_filename(name: &str) -> bool {
    name.strip_prefix("cost_")
        .and_then(|rest| rest.strip_suffix(".pb"))
        .is_some_and(is_valid_uuid)
}

fn cli_dir_key(cli_dir: &Path) -> String {
    cli_dir.to_string_lossy().into_owned()
}

fn db_fingerprint_in_conv_dir(conv_dir: &Path, conv_id_lower: &str) -> Option<DbFileFingerprint> {
    db_file_fingerprint(&conv_dir.join(format!("{conv_id_lower}.db")))
}

fn summaries_db_fingerprint(cli_dir: &Path) -> Option<DbFileFingerprint> {
    db_file_fingerprint(&cli_dir.join("conversation_summaries.db"))
}

fn fp_opt_matches_stat(
    cached: Option<DbFileFingerprint>,
    current: Option<DbFileFingerprint>,
) -> bool {
    match (cached, current) {
        (None, None) => true,
        (Some(c), Some(cur)) => c.matches_stat(&cur),
        _ => false,
    }
}

fn is_valid_cost(cost: Option<ConversationCost>) -> bool {
    match cost {
        None => true,
        Some(c) => {
            c.total_usd.is_none_or(|v| v.is_finite() && v >= 0.0)
                && c.subagent_usd.is_none_or(|v| v.is_finite() && v >= 0.0)
        }
    }
}

#[derive(Clone, Copy)]
struct TopologySnapshot {
    conv_dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
    topology_checked_at: u64,
    descendant_count: usize,
}

/// Returns `true` when cached descendant topology can be reused without opening
/// `conversation_summaries.db`.
///
/// Only short-circuits on `cached.descendant_count >= payload_total_subagents` when
/// `payload_total_subagents > 0`, so `/swarm` and `run_workflow` sessions (where stdin
/// `payload.subagents` is empty) still re-probe `conversation_summaries.db` once the
/// throttle interval elapses after a summaries mutation.
fn should_skip_topology_recheck(
    cached: TopologySnapshot,
    conv_dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
    now_unix_secs: u64,
    payload_total_subagents: usize,
) -> bool {
    // Never skip when `conversation_summaries.db` appeared or disappeared.
    if cached.summaries_fp.is_some() != summaries_fp.is_some() {
        return false;
    }
    if conv_dir_mtime != cached.conv_dir_mtime {
        return false;
    }
    fp_opt_matches_stat(cached.summaries_fp, summaries_fp)
        || now_unix_secs.saturating_sub(cached.topology_checked_at) < TOPOLOGY_RECHECK_INTERVAL_SECS
        || (payload_total_subagents > 0 && cached.descendant_count >= payload_total_subagents)
}

fn is_canonical_descendant_uuid(id: &str, conv_id_lower: &str) -> bool {
    is_valid_uuid(id) && !id.bytes().any(|b| b.is_ascii_uppercase()) && id != conv_id_lower
}

fn decode_validated_shard(
    bytes: &[u8],
    cli_dir: &Path,
    conv_id_lower: &str,
) -> Option<ConvCostShard> {
    let parsed = ConvCostShard::decode_pb(bytes)?;
    if parsed.schema_version != CONV_COST_SHARD_SCHEMA_VERSION
        || parsed.cli_dir != cli_dir_key(cli_dir)
        || parsed.conversation_id != conv_id_lower
        || !parsed
            .descendants
            .keys()
            .all(|id| is_canonical_descendant_uuid(id, conv_id_lower))
        || !parsed.parent.is_valid_turns_pb()
        || !parsed
            .descendants
            .values()
            .all(DbSlotState::is_valid_turns_pb)
    {
        return None;
    }
    Some(parsed)
}

fn read_cost_shard(cache_dir: &Path, cli_dir: &Path, conv_id_lower: &str) -> Option<ConvCostShard> {
    let path = cache_dir.join(shard_filename(conv_id_lower));
    let (bytes, _) = read_bounded_regular_file(&path, MAX_CONV_COST_SHARD_BYTES).ok()?;
    decode_validated_shard(&bytes, cli_dir, conv_id_lower)
}

fn prune_excess_cost_shards(cache_dir: &Path, current_file: &str, max_shards: usize) {
    let others = collect_regular_files_with_mtime(cache_dir, MAX_COST_PRUNE_SCAN, |name| {
        name != current_file && is_cost_shard_filename(name)
    });
    evict_oldest_files(others, max_shards.saturating_sub(1));
}

fn re_intern_slot(
    slot: &mut DbSlotState,
    old_strings: &[String],
    next_interner: &mut StringInterner,
) {
    match slot {
        DbSlotState::Verified { turns_pb, .. } => {
            if let Ok(mut pb) = PbDbTurns::decode(turns_pb.as_slice()) {
                for turn in &mut pb.turns {
                    *turn = turn.re_intern(old_strings, next_interner);
                }
                *turns_pb = encode_db_turns(pb.turns);
            }
        }
        DbSlotState::Unverified(turns) => {
            for turn in turns {
                *turn = turn.re_intern(old_strings, next_interner);
            }
        }
        DbSlotState::Pending | DbSlotState::Absent => {}
    }
}

fn compact_shard_strings_if_needed(shard: &mut ConvCostShard) {
    if shard.strings.len() <= MAX_UNCOMPACTED_STRINGS {
        return;
    }
    let old_strings = std::mem::take(&mut shard.strings);
    let mut next_interner = StringInterner::default();
    re_intern_slot(&mut shard.parent, &old_strings, &mut next_interner);
    for slot in shard.descendants.values_mut() {
        re_intern_slot(slot, &old_strings, &mut next_interner);
    }
    if !shard.tuple_rates.is_empty() {
        let mut remapped: BTreeMap<ModelTuple, Option<ModelPricingRate>> = BTreeMap::new();
        for ((r, d, m), rate) in std::mem::take(&mut shard.tuple_rates) {
            let nr = r
                .and_then(|idx| old_strings.get(idx as usize))
                .map(|s| next_interner.intern(s));
            let nd = d
                .and_then(|idx| old_strings.get(idx as usize))
                .map(|s| next_interner.intern(s));
            remapped.insert((nr, nd, m), rate);
        }
        shard.tuple_rates = remapped.into_iter().collect();
    }
    shard.strings = next_interner.strings;
}

fn write_cost_shard_with_limit(
    cache_dir: &Path,
    shard: &mut ConvCostShard,
    prune_on_write: bool,
    max_shards: usize,
) {
    let file_name = shard_filename(&shard.conversation_id);
    let cache_path = cache_dir.join(&file_name);
    if !is_safe_cache_target(&cache_path) {
        return;
    }
    compact_shard_strings_if_needed(shard);
    let bytes = shard.encode_pb();
    if bytes.len() as u64 > MAX_CONV_COST_SHARD_BYTES {
        return;
    }
    if atomic_write_cache(&cache_path, &bytes).is_ok() && prune_on_write {
        prune_excess_cost_shards(cache_dir, &file_name, max_shards);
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
    let Ok(header) = PbConvCostShardHeader::decode(raw_bytes.as_slice()) else {
        return CostCacheLookup::Miss(None);
    };
    if header.schema_version != CONV_COST_SHARD_SCHEMA_VERSION
        || header.cli_dir != cli_dir_key(cli_dir)
        || header.conversation_id != conv_id_lower
        || !header
            .descendants
            .iter()
            .all(|entry| is_canonical_descendant_uuid(&entry.id, &conv_id_lower))
    {
        return CostCacheLookup::Miss(None);
    }

    let unverified_miss = |raw_bytes: Vec<u8>, parent_verified_fresh: bool| {
        CostCacheLookup::Miss(Some(CostCacheMiss {
            raw_bytes,
            parent_verified_fresh,
            descendant_check: DescendantCheck::Unchecked,
        }))
    };

    let cached_pricing_fp = header
        .pricing_fp
        .map_or_default(PricingFileFingerprint::from);
    let cached_cost = header.cost.map(ConversationCost::from);

    let conv_dir = cli_dir.join("conversations");
    let conv_dir_meta = fs::symlink_metadata(&conv_dir)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
    let conv_dir_mtime = conv_dir_meta.as_ref().map(modified_timestamp);

    let parent_fp = match resolve_conversation_db_status(cli_dir, conversation_id) {
        ConversationDbResolution::Valid(path) => db_file_fingerprint(&path),
        ConversationDbResolution::Missing => None,
        ConversationDbResolution::Unsafe => return CostCacheLookup::Miss(None),
    };
    let parent_matches = header
        .parent
        .as_ref()
        .is_some_and(|p| p.matches_stat(parent_fp));
    if !header.complete || cached_pricing_fp != pricing_fp || !is_valid_cost(cached_cost) {
        return unverified_miss(raw_bytes, parent_matches);
    }
    if !parent_matches {
        return unverified_miss(raw_bytes, false);
    }

    let summaries_fp = summaries_db_fingerprint(cli_dir);
    if !should_skip_topology_recheck(
        header.topology_snapshot(),
        conv_dir_mtime,
        summaries_fp,
        now_unix_secs,
        payload_total_subagents,
    ) {
        return unverified_miss(raw_bytes, true);
    }

    // Zero allocations on warm cache hit; only record actually dirty descendants on miss.
    let mut dirty_descendants: Vec<(String, Option<DbFileFingerprint>)> = Vec::new();
    for entry in &header.descendants {
        let cur_fp = conv_dir_meta
            .as_ref()
            .and_then(|_| db_fingerprint_in_conv_dir(&conv_dir, &entry.id));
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

    CostCacheLookup::Hit(cached_cost)
}

fn push_slot_turns(slot: &DbSlotState, is_sub: bool, out: &mut Vec<(bool, CostTurn)>) -> bool {
    match slot {
        DbSlotState::Absent => true,
        DbSlotState::Unverified(turns) => {
            out.reserve(turns.len());
            for &turn in turns {
                out.push((is_sub, turn));
            }
            true
        }
        DbSlotState::Verified { turns_pb, .. } => decode_db_turns_into(turns_pb, is_sub, out),
        DbSlotState::Pending => false,
    }
}

fn collect_all_tagged_turns(
    parent: &DbSlotState,
    descendants: &BTreeMap<String, DbSlotState>,
) -> Option<Vec<(bool, CostTurn)>> {
    let mut tagged = Vec::new();
    if !push_slot_turns(parent, false, &mut tagged) {
        return None;
    }
    for slot in descendants.values() {
        if !push_slot_turns(slot, true, &mut tagged) {
            return None;
        }
    }
    Some(tagged)
}

fn deduplicate_tagged_turns(
    tagged: Vec<(bool, CostTurn)>,
    strings: &[String],
) -> Vec<(bool, CostTurn)> {
    deduplicate_parent_priority_turns(
        tagged,
        |(_, turn)| turn,
        |(is_sub, _)| *is_sub,
        |dst, (_, other)| merge_cost_turn(&mut dst.1, other, strings),
    )
}

fn resolve_tuple_rates(
    post_dedup_tuples: &[ModelTuple],
    strings: &[String],
    pricing: &PricingCatalog,
) -> Vec<(ModelTuple, Option<ModelPricingRate>)> {
    let get_str =
        |id: Option<u32>| id.and_then(|idx| strings.get(idx as usize).map(String::as_str));
    let pricer = TurnPricer::build_from_views(
        pricing,
        post_dedup_tuples
            .iter()
            .map(|&(resp_idx, disp_idx, model_enum)| TurnPricingView {
                model_enum,
                response_model: get_str(resp_idx),
                model_display_name: get_str(disp_idx),
                input_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 0,
                native_cost_usd: None,
            }),
    );
    post_dedup_tuples
        .iter()
        .map(|&tuple| {
            let rate = pricer.resolve_rate_for_tuple(get_str(tuple.0), get_str(tuple.1), tuple.2);
            (tuple, rate)
        })
        .collect()
}

fn price_deduped_turns(
    deduped: &[(bool, CostTurn)],
    tuple_rates: &[(ModelTuple, Option<ModelPricingRate>)],
) -> Option<ConversationCost> {
    if deduped.is_empty() {
        return None;
    }
    let mut parent_usd = 0.0_f64;
    let mut parent_priced = 0_u64;
    let mut parent_unpriced = 0_u64;
    let mut sub_usd = 0.0_f64;
    let mut sub_priced = 0_u64;
    let mut sub_unpriced = 0_u64;
    let mut last_tuple: Option<(ModelTuple, Option<&ModelPricingRate>)> = None;

    for &(is_sub, turn) in deduped {
        if !turn.has_billable_usage() {
            continue;
        }
        let cost_usd = if let Some(native) = valid_native_cost(turn.native_cost_usd) {
            Some(round_usd_6(native))
        } else {
            let tuple = turn.model_tuple();
            let rate = match last_tuple {
                Some((cached_tuple, cached_rate)) if cached_tuple == tuple => cached_rate,
                _ => {
                    let found = tuple_rates
                        .binary_search_by_key(&tuple, |(k, _)| *k)
                        .ok()
                        .and_then(|pos| tuple_rates[pos].1.as_ref());
                    last_tuple = Some((tuple, found));
                    found
                }
            };
            rate.and_then(|r| {
                r.estimate_cost_usd(
                    turn.input_tokens,
                    turn.cache_read_tokens,
                    turn.cache_write_tokens,
                    turn.output_tokens,
                )
            })
        };
        match (is_sub, cost_usd) {
            (false, Some(usd)) => {
                parent_usd += usd;
                parent_priced += 1;
            }
            (false, None) => parent_unpriced += 1,
            (true, Some(usd)) => {
                sub_usd += usd;
                sub_priced += 1;
            }
            (true, None) => sub_unpriced += 1,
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

fn collect_distinct_model_tuples(deduped: &[(bool, CostTurn)]) -> Vec<ModelTuple> {
    let mut set = BTreeSet::new();
    for (_, t) in deduped {
        set.insert(t.model_tuple());
    }
    set.into_iter().collect()
}

fn tuple_rates_match_exact(
    cached: &[(ModelTuple, Option<ModelPricingRate>)],
    post_dedup_tuples: &[ModelTuple],
) -> bool {
    cached.len() == post_dedup_tuples.len()
        && cached
            .iter()
            .zip(post_dedup_tuples)
            .all(|((cached_tuple, _), cur_tuple)| cached_tuple == cur_tuple)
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
        cache_target.and_then(|(dir, _)| read_cost_shard(dir, cli_dir, &conv_id_lower))
    });
    let is_new_shard = loaded_shard.is_none();

    let (mut interner, mut parent_slot, mut descendants, prev_meta, prev_pricing_state) =
        match loaded_shard {
            Some(shard) => (
                StringInterner::from_existing(shard.strings),
                shard.parent,
                shard.descendants,
                Some((
                    shard.conv_dir_mtime,
                    shard.summaries_fp,
                    shard.topology_checked_at,
                )),
                Some((shard.pricing_fp, shard.tuple_rates)),
            ),
            None => (
                StringInterner::default(),
                DbSlotState::Pending,
                BTreeMap::new(),
                None,
                None,
            ),
        };

    let mut dbs_scanned = 0usize;
    let mut budget_exhausted = false;

    // Step 1: Validate or scan parent DB via symlink-safe `resolve_conversation_db_status`.
    let conv_dir = cli_dir.join("conversations");
    let conv_dir_meta = fs::symlink_metadata(&conv_dir)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
    let conv_dir_mtime = conv_dir_meta.as_ref().map(modified_timestamp);
    let parent_db_path = match resolve_conversation_db_status(cli_dir, conversation_id) {
        ConversationDbResolution::Valid(path) => Some(path),
        ConversationDbResolution::Missing => None,
        ConversationDbResolution::Unsafe => return (None, stats),
    };
    let parent_stat_fp = parent_db_path.as_deref().and_then(db_file_fingerprint);

    if !parent_slot.matches_stat(parent_stat_fp) {
        match parent_db_path.as_deref() {
            None => {
                parent_slot = DbSlotState::Absent;
            }
            Some(db_path) => {
                if budget.allows(dbs_scanned) {
                    stats.parent_opened = true;
                    dbs_scanned += 1;
                    let scanned = match pre_scanned_parent {
                        Some(pre) => Some((pre.turns, pre.verified_fp)),
                        None => read_db_with_seqlock(db_path, |conn| {
                            extract_sqlite_db_turns(conn, None, Some(conversation_id))
                        }),
                    };
                    match scanned {
                        Some((raw_turns, Some(verified_fp))) => {
                            let turns: Vec<CostTurn> = raw_turns
                                .iter()
                                .map(|t| CostTurn::from_raw(t, &mut interner))
                                .collect();
                            parent_slot = DbSlotState::Verified {
                                fp: verified_fp,
                                turns_pb: encode_db_turns(turns),
                            };
                        }
                        Some((raw_turns, None)) => {
                            let turns: Vec<CostTurn> = raw_turns
                                .iter()
                                .map(|t| CostTurn::from_raw(t, &mut interner))
                                .collect();
                            parent_slot = DbSlotState::Unverified(turns);
                        }
                        None => return (None, stats),
                    }
                } else {
                    parent_slot = DbSlotState::Pending;
                    budget_exhausted = true;
                }
            }
        }
    }

    // Step 2: Topology discovery (decoupled from unrelated conversation_summaries.db FTS5 churn).
    let summaries_stat_fp = summaries_db_fingerprint(cli_dir);
    let reusable_topology = prev_meta.filter(|&(prev_dir_mtime, prev_sum_fp, prev_checked)| {
        should_skip_topology_recheck(
            TopologySnapshot {
                conv_dir_mtime: prev_dir_mtime,
                summaries_fp: prev_sum_fp,
                topology_checked_at: prev_checked,
                descendant_count: descendants.len(),
            },
            conv_dir_mtime,
            summaries_stat_fp,
            now_unix_secs,
            payload_total_subagents,
        )
    });

    let (topology_verified, eff_conv_dir_mtime, eff_summaries_fp, eff_topology_checked_at) =
        if let Some((prev_dir_mtime, prev_sum_fp, prev_checked)) = reusable_topology {
            (true, prev_dir_mtime, prev_sum_fp, prev_checked)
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
                    (true, conv_dir_mtime, summaries_stat_fp, now_unix_secs)
                }
                None => match prev_meta {
                    Some((prev_dir_mtime, prev_sum_fp, prev_checked)) => {
                        (false, prev_dir_mtime, prev_sum_fp, prev_checked)
                    }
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
                        let candidate_path = conv_dir.join(format!("{desc_id}.db"));
                        let cur_stat_fp = conv_dir_meta
                            .as_ref()
                            .and_then(|_| db_file_fingerprint(&candidate_path));
                        (!slot.matches_stat(cur_stat_fp)).then(|| (desc_id.clone(), cur_stat_fp))
                    })
                    .collect(),
            };
        for (desc_id, cur_stat_fp) in candidates {
            if cur_stat_fp.is_none() {
                descendants.insert(desc_id, DbSlotState::Absent);
                continue;
            }
            let candidate_path = conv_dir.join(format!("{desc_id}.db"));
            let db_path = candidate_path.as_path();
            if !budget.allows(dbs_scanned) {
                budget_exhausted = true;
                break;
            }
            stats.descendants_opened += 1;
            dbs_scanned += 1;
            let scanned = read_db_with_seqlock(db_path, |conn| {
                extract_sqlite_db_turns(conn, None, Some(&desc_id))
            });
            let next_state = match scanned {
                Some((raw_turns, Some(verified_fp))) => {
                    let turns: Vec<CostTurn> = raw_turns
                        .iter()
                        .map(|t| CostTurn::from_raw(t, &mut interner))
                        .collect();
                    DbSlotState::Verified {
                        fp: verified_fp,
                        turns_pb: encode_db_turns(turns),
                    }
                }
                Some((raw_turns, None)) => {
                    let turns: Vec<CostTurn> = raw_turns
                        .iter()
                        .map(|t| CostTurn::from_raw(t, &mut interner))
                        .collect();
                    DbSlotState::Unverified(turns)
                }
                None => DbSlotState::Pending,
            };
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

    if !can_compute_now {
        if let Some((cache_dir, pricing_fp)) = cache_target {
            let tuple_rates = match prev_pricing_state {
                Some((prev_fp, rates)) if prev_fp == pricing_fp => rates,
                _ => Vec::new(),
            };
            let mut partial = ConvCostShard {
                schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
                cli_dir: cli_dir_key(cli_dir),
                conversation_id: conv_id_lower,
                complete: false,
                conv_dir_mtime: eff_conv_dir_mtime,
                summaries_fp: eff_summaries_fp,
                topology_checked_at: eff_topology_checked_at,
                pricing_fp,
                cost: None,
                strings: interner.strings,
                tuple_rates,
                parent: parent_slot,
                descendants,
            };
            write_cost_shard_with_limit(
                cache_dir,
                &mut partial,
                is_new_shard,
                CONV_COST_MAX_SHARDS,
            );
        }
        return (None, stats);
    }

    let Some(tagged) = collect_all_tagged_turns(&parent_slot, &descendants) else {
        return (None, stats);
    };
    let deduped = deduplicate_tagged_turns(tagged, &interner.strings);
    let post_dedup_tuples = collect_distinct_model_tuples(&deduped);

    let tuple_rates = if let Some((_, prev_rates)) =
        prev_pricing_state.filter(|(prev_fp, prev_rates)| {
            cache_target.is_some_and(|(_, cur_fp)| {
                *prev_fp == cur_fp
                    && !prev_rates.is_empty()
                    && tuple_rates_match_exact(prev_rates, &post_dedup_tuples)
            })
        }) {
        prev_rates
    } else {
        let pricing = resolve_pricing();
        resolve_tuple_rates(&post_dedup_tuples, &interner.strings, pricing.as_ref())
    };
    let cost = price_deduped_turns(&deduped, &tuple_rates);

    if let Some((cache_dir, pricing_fp)) = cache_target {
        let mut shard = ConvCostShard {
            schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
            cli_dir: cli_dir_key(cli_dir),
            conversation_id: conv_id_lower,
            complete,
            conv_dir_mtime: eff_conv_dir_mtime,
            summaries_fp: eff_summaries_fp,
            topology_checked_at: eff_topology_checked_at,
            pricing_fp,
            cost: complete.then_some(cost).flatten(),
            strings: interner.strings,
            tuple_rates: if complete { tuple_rates } else { Vec::new() },
            parent: parent_slot,
            descendants,
        };
        write_cost_shard_with_limit(cache_dir, &mut shard, is_new_shard, CONV_COST_MAX_SHARDS);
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
