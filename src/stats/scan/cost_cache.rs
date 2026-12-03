//! Sharded per-conversation incremental SQLite cost cache (`cost_<uuid>.pb`) and bounded
//! hot-path [`ScanBudget`] executor.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::time::Instant;

use prost::Message as _;

use super::{
    db_file_fingerprint, display_name_rank, extract_sqlite_db_turns,
    resolve_descendant_conversation_ids, response_model_rank, valid_native_cost, DbFileFingerprint,
    RawTurn, TurnPricer, TurnPricingView, UnionFind,
};
use crate::agy::db::{
    is_valid_uuid, query_session_snapshot_for_id, read_db_with_seqlock,
    resolve_conversation_db_path, resolve_conversation_db_status, ActiveOrchestratorTurn,
    ConversationDbResolution, SessionMetadata,
};
use crate::stats::pricing::{
    round_usd_6, ModelPricingRate, PricingCatalog, PricingFileFingerprint,
};
use crate::sys::fs::{
    atomic_write_cache, is_real_dir, is_safe_cache_target, modified_timestamp,
    read_bounded_regular_file,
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

/// Parent DB turns pre-extracted during the shared session-metadata seqlock pass.
pub(crate) struct PreScannedParent {
    turns: Vec<RawTurn>,
    verified_fp: Option<DbFileFingerprint>,
}

/// Reads session metadata, optional active Orchestrator turn, and parent `RawTurn`s in a single
/// seqlock-verified pass over `<cli_dir>/conversations/<conversation_id>.db`.
pub(crate) fn read_parent_session_snapshot_and_turns(
    cli_dir: &Path,
    conversation_id: &str,
    needs_meta: bool,
    wants_live_orch: bool,
) -> (
    SessionMetadata,
    ActiveOrchestratorTurn,
    Option<PreScannedParent>,
) {
    let Some(db_path) = resolve_conversation_db_path(cli_dir, conversation_id) else {
        return (
            SessionMetadata::default(),
            ActiveOrchestratorTurn::default(),
            None,
        );
    };
    match read_db_with_seqlock(&db_path, |conn| {
        let (meta, live_turn) =
            query_session_snapshot_for_id(conn, Some(conversation_id), needs_meta, wants_live_orch);
        let turns = extract_sqlite_db_turns(conn, None, Some(conversation_id));
        Some((meta, live_turn, turns))
    }) {
        Some(((meta, live_turn, Some(turns)), verified_fp)) => (
            meta,
            live_turn,
            Some(PreScannedParent { turns, verified_fp }),
        ),
        Some(((meta, live_turn, None), _)) => (meta, live_turn, None),
        None => (
            SessionMetadata::default(),
            ActiveOrchestratorTurn::default(),
            None,
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ConversationCost {
    pub(crate) usd: Option<f64>,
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
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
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
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
    fn write_u64(&mut self, i: u64) {
        self.0 = self.0.rotate_left(7) ^ i;
    }
}

type FastIdMap = HashMap<u64, usize, BuildHasherDefault<PreHashedIdHasher>>;

fn hash_opt_id(id: Option<&str>) -> u64 {
    id.map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(0, fnv1a_64_nonzero)
}

type ModelTuple = (Option<u32>, Option<u32>, u64);

/// Compact `prost::Message` of cost-relevant turn fields (zero per-turn heap allocations).
/// Model strings are interned in [`ConvCostShard::strings`]; per-turn UUID identities are hashed
/// to non-zero 64-bit FNV-1a tags (`0` = absent).
#[derive(Clone, Copy, prost::Message)]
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
    id_11: u64,
    #[prost(fixed64, tag = "10")]
    id_12: u64,
    #[prost(fixed64, tag = "11")]
    id_7: u64,
}

#[derive(prost::Message)]
struct PbDbTurns {
    #[prost(message, repeated, tag = "1")]
    turns: Vec<CostTurn>,
}

#[derive(Clone, Copy, prost::Message)]
struct PbDbFingerprint {
    #[prost(int64, tag = "1")]
    db_mtime_secs: i64,
    #[prost(uint32, tag = "2")]
    db_mtime_nanos: u32,
    #[prost(int64, tag = "3")]
    db_ctime_secs: i64,
    #[prost(uint32, tag = "4")]
    db_ctime_nanos: u32,
    #[prost(uint64, tag = "5")]
    db_size: u64,
    #[prost(uint32, optional, tag = "6")]
    change_counter: Option<u32>,
    #[prost(int64, tag = "7")]
    wal_mtime_secs: i64,
    #[prost(uint32, tag = "8")]
    wal_mtime_nanos: u32,
    #[prost(int64, tag = "9")]
    wal_ctime_secs: i64,
    #[prost(uint32, tag = "10")]
    wal_ctime_nanos: u32,
    #[prost(uint64, tag = "11")]
    wal_size: u64,
}

impl From<DbFileFingerprint> for PbDbFingerprint {
    fn from(fp: DbFileFingerprint) -> Self {
        Self {
            db_mtime_secs: fp.db_mtime_secs,
            db_mtime_nanos: fp.db_mtime_nanos,
            db_ctime_secs: fp.db_ctime_secs,
            db_ctime_nanos: fp.db_ctime_nanos,
            db_size: fp.db_size,
            change_counter: fp.change_counter,
            wal_mtime_secs: fp.wal_mtime_secs,
            wal_mtime_nanos: fp.wal_mtime_nanos,
            wal_ctime_secs: fp.wal_ctime_secs,
            wal_ctime_nanos: fp.wal_ctime_nanos,
            wal_size: fp.wal_size,
        }
    }
}

impl From<PbDbFingerprint> for DbFileFingerprint {
    fn from(fp: PbDbFingerprint) -> Self {
        Self {
            db_mtime_secs: fp.db_mtime_secs,
            db_mtime_nanos: fp.db_mtime_nanos,
            db_ctime_secs: fp.db_ctime_secs,
            db_ctime_nanos: fp.db_ctime_nanos,
            db_size: fp.db_size,
            change_counter: fp.change_counter,
            wal_mtime_secs: fp.wal_mtime_secs,
            wal_mtime_nanos: fp.wal_mtime_nanos,
            wal_ctime_secs: fp.wal_ctime_secs,
            wal_ctime_nanos: fp.wal_ctime_nanos,
            wal_size: fp.wal_size,
        }
    }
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
    len: u64,
}

impl From<PricingFileFingerprint> for PbPricingFingerprint {
    fn from(fp: PricingFileFingerprint) -> Self {
        Self {
            exists: fp.exists,
            mtime_secs: fp.mtime_secs,
            mtime_nanos: fp.mtime_nanos,
            len: fp.len,
        }
    }
}

impl From<PbPricingFingerprint> for PricingFileFingerprint {
    fn from(fp: PbPricingFingerprint) -> Self {
        Self {
            exists: fp.exists,
            mtime_secs: fp.mtime_secs,
            mtime_nanos: fp.mtime_nanos,
            len: fp.len,
        }
    }
}

#[derive(Clone, Copy, prost::Message)]
struct PbConversationCost {
    #[prost(double, optional, tag = "1")]
    usd: Option<f64>,
    #[prost(double, optional, tag = "2")]
    subagent_usd: Option<f64>,
    #[prost(uint64, tag = "3")]
    unpriced_turns: u64,
}

impl From<ConversationCost> for PbConversationCost {
    fn from(c: ConversationCost) -> Self {
        Self {
            usd: c.usd,
            subagent_usd: c.subagent_usd,
            unpriced_turns: c.unpriced_turns,
        }
    }
}

impl From<PbConversationCost> for ConversationCost {
    fn from(c: PbConversationCost) -> Self {
        Self {
            usd: c.usd,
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

impl PbDbEntryHeader {
    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        match self.state {
            PB_DB_STATE_ABSENT => current.is_none(),
            PB_DB_STATE_VERIFIED => self
                .fp
                .zip(current)
                .is_some_and(|(fp, cur)| DbFileFingerprint::from(fp).matches_stat(&cur)),
            _ => false,
        }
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

#[derive(Default)]
struct StringInterner {
    strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringInterner {
    fn from_existing(strings: Vec<String>) -> Self {
        let mut index = HashMap::with_capacity(strings.len());
        for (idx, s) in strings.iter().enumerate() {
            if let Ok(id) = u32::try_from(idx) {
                index.entry(s.clone()).or_insert(id);
            }
        }
        Self { strings, index }
    }

    fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.index.get(value) {
            return id;
        }
        let id = u32::try_from(self.strings.len()).unwrap_or(u32::MAX);
        self.strings.push(value.to_string());
        self.index.insert(value.to_string(), id);
        id
    }

    fn intern_opt(&mut self, value: Option<&str>) -> Option<u32> {
        value.filter(|s| !s.is_empty()).map(|s| self.intern(s))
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
            id_11: hash_opt_id(turn.id_11.as_deref()),
            id_12: hash_opt_id(turn.id_12.as_deref()),
            id_7: hash_opt_id(turn.id_7.as_deref()),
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
        self.input_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
            || self.output_tokens > 0
            || self.native_cost_usd.is_some()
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
    let get = |id: Option<u32>| id.and_then(|idx| strings.get(idx as usize).map(String::as_str));
    dst.input_tokens = dst.input_tokens.max(other.input_tokens);
    dst.cache_read_tokens = dst.cache_read_tokens.max(other.cache_read_tokens);
    dst.cache_write_tokens = dst.cache_write_tokens.max(other.cache_write_tokens);
    dst.output_tokens = dst.output_tokens.max(other.output_tokens);

    if response_model_rank(get(other.resp_idx)) > response_model_rank(get(dst.resp_idx)) {
        dst.resp_idx = other.resp_idx;
    }
    if display_name_rank(get(other.disp_idx)) > display_name_rank(get(dst.disp_idx)) {
        dst.disp_idx = other.disp_idx;
    }
    if dst.model_enum == 0 && other.model_enum != 0 {
        dst.model_enum = other.model_enum;
    }
    dst.native_cost_usd = match (
        valid_native_cost(dst.native_cost_usd),
        valid_native_cost(other.native_cost_usd),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if dst.id_11 == 0 {
        dst.id_11 = other.id_11;
    }
    if dst.id_12 == 0 {
        dst.id_12 = other.id_12;
    }
    if dst.id_7 == 0 {
        dst.id_7 = other.id_7;
    }
}

/// Explicitly distinguishes an absent DB from a seqlock-verified scanned DB so a concurrent
/// mid-read mutation (`verified_fp == None`) can never be conflated with an absent file.
#[derive(Debug, Clone, PartialEq)]
enum CachedDbState {
    Absent,
    Verified {
        fp: DbFileFingerprint,
        /// Pre-encoded [`PbDbTurns`] bytes carried verbatim across incremental updates.
        turns_pb: Vec<u8>,
    },
}

impl CachedDbState {
    fn matches_stat(&self, current: Option<DbFileFingerprint>) -> bool {
        match (self, current) {
            (Self::Absent, None) => true,
            (Self::Verified { fp, .. }, Some(cur)) => fp.matches_stat(&cur),
            _ => false,
        }
    }

    fn to_pb(&self, id: String) -> PbDbEntry {
        match self {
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

    fn from_pb(entry: PbDbEntry) -> Option<Self> {
        match entry.state {
            PB_DB_STATE_ABSENT => Some(Self::Absent),
            PB_DB_STATE_VERIFIED => Some(Self::Verified {
                fp: entry.fp?.into(),
                turns_pb: entry.turns_pb,
            }),
            _ => None,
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
    parent: Option<CachedDbState>,
    /// Discovered descendant IDs mapped to `Some(CachedDbState)` once verified, or `None` while
    /// awaiting a subsequent [`ScanBudget`] or quiescent tick.
    descendants: BTreeMap<String, Option<CachedDbState>>,
}

impl ConvCostShard {
    fn encode_pb(&self) -> Vec<u8> {
        let tuple_rates_json = if self.tuple_rates.is_empty() {
            Vec::new()
        } else {
            serde_json::to_vec(&self.tuple_rates).unwrap_or_default()
        };
        let parent = self.parent.as_ref().map(|p| p.to_pb(String::new()));
        let descendants = self
            .descendants
            .iter()
            .map(|(id, slot)| match slot {
                Some(state) => state.to_pb(id.clone()),
                None => PbDbEntry {
                    id: id.clone(),
                    state: PB_DB_STATE_PENDING,
                    fp: None,
                    turns_pb: Vec::new(),
                },
            })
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
        let parent = pb.parent.and_then(CachedDbState::from_pb);
        let mut descendants = BTreeMap::new();
        for entry in pb.descendants {
            let id = entry.id.clone();
            let state = CachedDbState::from_pb(entry);
            descendants.insert(id, state);
        }
        Some(Self {
            schema_version: pb.schema_version,
            cli_dir: pb.cli_dir,
            conversation_id: pb.conversation_id,
            complete: pb.complete,
            conv_dir_mtime: pb.conv_dir_mtime.map(|t| (t.secs, t.nanos)),
            summaries_fp: pb.summaries_fp.map(Into::into),
            topology_checked_at: pb.topology_checked_at,
            pricing_fp: pb.pricing_fp.map(Into::into).unwrap_or_default(),
            cost: pb.cost.map(Into::into),
            strings: pb.strings,
            tuple_rates,
            parent,
            descendants,
        })
    }
}

/// Raw shard bytes and dirty-descendant subset carried from a cache miss into incremental rescan.
pub(crate) struct CostCacheMiss {
    raw_bytes: Vec<u8>,
    /// `true` when `lookup_cached_conversation_cost` already `lstat`-verified the parent DB is fresh.
    pub(crate) parent_verified_fresh: bool,
    /// When `true`, `lookup_cached_conversation_cost` already `lstat`-verified every descendant
    /// in `shard.descendants`; only entries in `dirty_descendants` need re-scanning when topology is reused.
    descendants_verified: bool,
    dirty_descendants: Vec<(String, Option<DbFileFingerprint>)>,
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
#[cfg_attr(not(test), allow(dead_code))]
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
    name.len() == 44
        && name.starts_with("cost_")
        && name.ends_with(".pb")
        && is_valid_uuid(&name[5..41])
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
            c.usd.is_none_or(|v| v.is_finite() && v >= 0.0)
                && c.subagent_usd.is_none_or(|v| v.is_finite() && v >= 0.0)
        }
    }
}

fn should_skip_topology_recheck_header(
    shard: &PbConvCostShardHeader,
    conv_dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
    now_unix_secs: u64,
    payload_total_subagents: usize,
) -> bool {
    let cached_summaries_fp = shard.summaries_fp.map(DbFileFingerprint::from);
    // Never skip when `conversation_summaries.db` appeared or disappeared.
    if cached_summaries_fp.is_some() != summaries_fp.is_some() {
        return false;
    }
    let cached_dir_mtime = shard.conv_dir_mtime.map(|t| (t.secs, t.nanos));
    if conv_dir_mtime != cached_dir_mtime {
        return false;
    }
    fp_opt_matches_stat(cached_summaries_fp, summaries_fp)
        || now_unix_secs.saturating_sub(shard.topology_checked_at) < TOPOLOGY_RECHECK_INTERVAL_SECS
        || shard.descendants.len() >= payload_total_subagents
}

fn is_canonical_descendant_uuid(id: &str, conv_id_lower: &str) -> bool {
    is_valid_uuid(id) && !id.bytes().any(|b| b.is_ascii_uppercase()) && id != conv_id_lower
}

fn is_valid_cached_db_state(state: &Option<CachedDbState>) -> bool {
    match state {
        Some(CachedDbState::Verified { turns_pb, .. }) => {
            PbDbTurns::decode(turns_pb.as_slice()).is_ok()
        }
        Some(CachedDbState::Absent) | None => true,
    }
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
        || !is_valid_cached_db_state(&parsed.parent)
        || !parsed.descendants.values().all(is_valid_cached_db_state)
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
    if !is_real_dir(cache_dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    let mut others: Vec<((i64, u32), PathBuf)> = Vec::new();
    for entry in entries.flatten().take(MAX_COST_PRUNE_SCAN) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == current_file || !is_cost_shard_filename(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        others.push((modified_timestamp(&meta), path));
    }
    let max_others = max_shards.saturating_sub(1);
    if others.len() > max_others {
        others.sort_by_key(|(mtime, _)| *mtime);
        let remove_count = others.len() - max_others;
        for (_, path) in others.into_iter().take(remove_count) {
            let _ = fs::remove_file(path);
        }
    }
}

fn compact_shard_strings_if_needed(shard: &mut ConvCostShard) {
    if shard.strings.len() <= MAX_UNCOMPACTED_STRINGS {
        return;
    }
    let old_strings = std::mem::take(&mut shard.strings);
    let mut next_interner = StringInterner::default();
    if let Some(CachedDbState::Verified { turns_pb, .. }) = shard.parent.as_mut() {
        if let Ok(mut pb) = PbDbTurns::decode(turns_pb.as_slice()) {
            for turn in &mut pb.turns {
                *turn = turn.re_intern(&old_strings, &mut next_interner);
            }
            *turns_pb = encode_db_turns(pb.turns);
        }
    }
    for cached in shard.descendants.values_mut().flatten() {
        if let CachedDbState::Verified { turns_pb, .. } = cached {
            if let Ok(mut pb) = PbDbTurns::decode(turns_pb.as_slice()) {
                for turn in &mut pb.turns {
                    *turn = turn.re_intern(&old_strings, &mut next_interner);
                }
                *turns_pb = encode_db_turns(pb.turns);
            }
        }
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
            descendants_verified: false,
            dirty_descendants: Vec::new(),
        }))
    };

    let cached_pricing_fp = header
        .pricing_fp
        .map(PricingFileFingerprint::from)
        .unwrap_or_default();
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
    if !should_skip_topology_recheck_header(
        &header,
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
            descendants_verified: true,
            dirty_descendants,
        }));
    }

    CostCacheLookup::Hit(cached_cost)
}

fn collect_all_tagged_turns(
    parent: Option<&CachedDbState>,
    ephemeral_parent: Option<&[CostTurn]>,
    descendants: &BTreeMap<String, Option<CachedDbState>>,
    ephemeral_descendants: &HashMap<String, Vec<CostTurn>>,
) -> Option<Vec<(bool, CostTurn)>> {
    let mut tagged = Vec::new();
    if let Some(eph) = ephemeral_parent {
        tagged.reserve(eph.len());
        for &turn in eph {
            tagged.push((false, turn));
        }
    } else if let Some(CachedDbState::Verified { turns_pb, .. }) = parent {
        if !decode_db_turns_into(turns_pb, false, &mut tagged) {
            return None;
        }
    }
    for (desc_id, slot) in descendants {
        if let Some(eph) = ephemeral_descendants.get(desc_id) {
            tagged.reserve(eph.len());
            for &turn in eph {
                tagged.push((true, turn));
            }
        } else if let Some(CachedDbState::Verified { turns_pb, .. }) = slot {
            if !decode_db_turns_into(turns_pb, true, &mut tagged) {
                return None;
            }
        }
    }
    Some(tagged)
}

fn deduplicate_tagged_turns(
    tagged: Vec<(bool, CostTurn)>,
    strings: &[String],
) -> Vec<(bool, CostTurn)> {
    if tagged.is_empty() {
        return tagged;
    }
    // Cross-DB Union-Find deduplication directly on pre-hashed 64-bit IDs; lazily allocate
    // UnionFind only if an actual cross-DB duplicate hash is encountered.
    let mut uf: Option<UnionFind> = None;
    let mut key_owner = FastIdMap::with_capacity_and_hasher(
        tagged.len().saturating_mul(3),
        BuildHasherDefault::default(),
    );
    for (idx, (_, turn)) in tagged.iter().enumerate() {
        for (tag, hash) in [(11u64, turn.id_11), (12u64, turn.id_12), (7u64, turn.id_7)] {
            if hash == 0 {
                continue;
            }
            let tagged_key = hash.wrapping_mul(0x9e3779b97f4a7c15) ^ tag;
            if let Some(&prev) = key_owner.get(&tagged_key) {
                uf.get_or_insert_with(|| UnionFind::new(tagged.len()))
                    .union(prev, idx);
            } else {
                key_owner.insert(tagged_key, idx);
            }
        }
    }

    match uf {
        None => tagged,
        Some(mut uf) => {
            let mut root_to_slot = vec![usize::MAX; tagged.len()];
            let mut out: Vec<(bool, CostTurn)> = Vec::with_capacity(tagged.len());
            for (idx, (is_sub, turn)) in tagged.into_iter().enumerate() {
                let root = uf.find(idx);
                let slot = root_to_slot[root];
                if slot != usize::MAX {
                    let (existing_sub, existing_turn) = &mut out[slot];
                    if *existing_sub && !is_sub {
                        let prev = std::mem::replace(existing_turn, turn);
                        *existing_sub = false;
                        merge_cost_turn(existing_turn, prev, strings);
                    } else {
                        merge_cost_turn(existing_turn, turn, strings);
                    }
                } else {
                    root_to_slot[root] = out.len();
                    out.push((is_sub, turn));
                }
            }
            out
        }
    }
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
        usd: (total_priced > 0 && total_usd.is_finite()).then(|| round_usd_6(total_usd)),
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

#[allow(clippy::too_many_arguments)]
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
    let (existing_shard, descendants_verified, dirty_descendants) = match existing_miss {
        Some(m) => (
            decode_validated_shard(&m.raw_bytes, cli_dir, &conv_id_lower),
            m.descendants_verified,
            m.dirty_descendants,
        ),
        None => (None, false, Vec::new()),
    };
    let loaded_shard = existing_shard.or_else(|| {
        cache_target.and_then(|(dir, _)| read_cost_shard(dir, cli_dir, &conv_id_lower))
    });
    let is_new_shard = loaded_shard.is_none();

    let (mut interner, mut parent_cache, mut descendants, prev_meta, prev_pricing_state) =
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
            None => (StringInterner::default(), None, BTreeMap::new(), None, None),
        };

    let mut dbs_scanned = 0usize;
    let mut budget_exhausted = false;
    let mut has_unverified_read = false;
    let mut ephemeral_parent: Option<Vec<CostTurn>> = None;
    let mut ephemeral_descendants: HashMap<String, Vec<CostTurn>> = HashMap::new();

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
    let parent_cached_ok = parent_cache
        .as_ref()
        .is_some_and(|p| p.matches_stat(parent_stat_fp));

    if !parent_cached_ok {
        match parent_db_path.as_deref() {
            None => {
                parent_cache = Some(CachedDbState::Absent);
            }
            Some(db_path) => {
                if !budget.allows(dbs_scanned) {
                    budget_exhausted = true;
                } else {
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
                            parent_cache = Some(CachedDbState::Verified {
                                fp: verified_fp,
                                turns_pb: encode_db_turns(turns),
                            });
                        }
                        Some((raw_turns, None)) => {
                            let turns: Vec<CostTurn> = raw_turns
                                .iter()
                                .map(|t| CostTurn::from_raw(t, &mut interner))
                                .collect();
                            has_unverified_read = true;
                            parent_cache = None;
                            ephemeral_parent = Some(turns);
                        }
                        None => return (None, stats),
                    }
                }
            }
        }
    }

    // Step 2: Topology discovery (decoupled from unrelated conversation_summaries.db FTS5 churn).
    let summaries_stat_fp = summaries_db_fingerprint(cli_dir);
    let reuse_topology = prev_meta.is_some_and(|(prev_dir_mtime, prev_sum_fp, prev_checked)| {
        if prev_sum_fp.is_some() != summaries_stat_fp.is_some() || conv_dir_mtime != prev_dir_mtime
        {
            return false;
        }
        fp_opt_matches_stat(prev_sum_fp, summaries_stat_fp)
            || now_unix_secs.saturating_sub(prev_checked) < TOPOLOGY_RECHECK_INTERVAL_SECS
            || descendants.len() >= payload_total_subagents
    });

    let (topology_verified, eff_conv_dir_mtime, eff_summaries_fp, eff_topology_checked_at) =
        if reuse_topology {
            let (prev_dir_mtime, prev_sum_fp, prev_checked) = prev_meta.unwrap();
            (true, prev_dir_mtime, prev_sum_fp, prev_checked)
        } else {
            stats.summaries_opened = true;
            match resolve_descendant_conversation_ids(cli_dir, conversation_id) {
                Some(discovered) => {
                    let discovered_set: HashSet<&str> =
                        discovered.iter().map(String::as_str).collect();
                    descendants.retain(|k, _| discovered_set.contains(k.as_str()));
                    for id in discovered {
                        descendants.entry(id).or_insert(None);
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
            if reuse_topology && descendants_verified {
                dirty_descendants
            } else {
                descendants
                    .keys()
                    .filter_map(|desc_id| {
                        let candidate_path = conv_dir.join(format!("{desc_id}.db"));
                        let cur_stat_fp = conv_dir_meta
                            .as_ref()
                            .and_then(|_| db_file_fingerprint(&candidate_path));
                        let already_fresh = descendants
                            .get(desc_id)
                            .and_then(|opt| opt.as_ref())
                            .is_some_and(|cached| cached.matches_stat(cur_stat_fp));
                        (!already_fresh).then(|| (desc_id.clone(), cur_stat_fp))
                    })
                    .collect()
            };
        for (desc_id, cur_stat_fp) in candidates {
            if cur_stat_fp.is_none() {
                descendants.insert(desc_id, Some(CachedDbState::Absent));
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
            match scanned {
                Some((raw_turns, Some(verified_fp))) => {
                    let turns: Vec<CostTurn> = raw_turns
                        .iter()
                        .map(|t| CostTurn::from_raw(t, &mut interner))
                        .collect();
                    descendants.insert(
                        desc_id,
                        Some(CachedDbState::Verified {
                            fp: verified_fp,
                            turns_pb: encode_db_turns(turns),
                        }),
                    );
                }
                Some((raw_turns, None)) => {
                    let turns: Vec<CostTurn> = raw_turns
                        .iter()
                        .map(|t| CostTurn::from_raw(t, &mut interner))
                        .collect();
                    has_unverified_read = true;
                    descendants.insert(desc_id.clone(), None);
                    ephemeral_descendants.insert(desc_id, turns);
                }
                None => {
                    has_unverified_read = true;
                    descendants.insert(desc_id, None);
                }
            }
        }
    }

    let all_parent_available = parent_cache.is_some() || ephemeral_parent.is_some();
    let all_descendants_available = descendants
        .iter()
        .all(|(id, slot)| slot.is_some() || ephemeral_descendants.contains_key(id));
    let can_compute_now =
        topology_verified && !budget_exhausted && all_parent_available && all_descendants_available;
    let complete = can_compute_now
        && !has_unverified_read
        && parent_cache.is_some()
        && descendants.values().all(Option::is_some);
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
                parent: parent_cache,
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

    let Some(tagged) = collect_all_tagged_turns(
        parent_cache.as_ref(),
        ephemeral_parent.as_deref(),
        &descendants,
        &ephemeral_descendants,
    ) else {
        return (None, stats);
    };
    let deduped = deduplicate_tagged_turns(tagged, &interner.strings);
    let post_dedup_tuples = collect_distinct_model_tuples(&deduped);

    let can_reuse_tuple_rates = cache_target.is_some_and(|(_, cur_fp)| {
        prev_pricing_state
            .as_ref()
            .is_some_and(|(prev_fp, prev_rates)| {
                *prev_fp == cur_fp
                    && !prev_rates.is_empty()
                    && tuple_rates_match_exact(prev_rates, &post_dedup_tuples)
            })
    });

    let tuple_rates = if can_reuse_tuple_rates {
        prev_pricing_state.unwrap().1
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
            parent: parent_cache,
            descendants,
        };
        write_cost_shard_with_limit(cache_dir, &mut shard, is_new_shard, CONV_COST_MAX_SHARDS);
    }

    (cost, stats)
}

/// Estimates the subtotal for priced usage in a SQLite conversation and any descendant subagents,
/// incrementally reusing cached per-DB turns under `budget` and persisting progress to
/// `cost_<uuid>.pb`.
#[allow(clippy::too_many_arguments)]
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
mod tests {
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

    fn seed_cost_db(cli_dir: &Path, uuid: &str, idx: i64, blob: Vec<u8>) {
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
            rusqlite::params![idx, blob],
        )
        .unwrap();
    }

    fn lookup_hit_cost(lookup: CostCacheLookup) -> Option<ConversationCost> {
        match lookup {
            CostCacheLookup::Hit(cost) => cost,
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
                usd: Some(usd),
                subagent_usd: None,
                unpriced_turns: 0,
            }),
            strings: Vec::new(),
            tuple_rates: Vec::new(),
            parent: Some(CachedDbState::Absent),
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
        assert_eq!(parent_only.usd, Some(0.1));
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
        assert_eq!(combined.usd, Some(0.45));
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
        assert_eq!(est.usd, Some(4.5));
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
        assert_eq!(est.usd, Some(0.25));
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
                id_11: Some("shared-turn"),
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
                id_11: Some("shared-turn"),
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
            build_gen_blob(None, 10, "m-d2", "", 100, 0, 50, 0, 1, 100, Some(0.111111)),
        );
        seed_cost_db(
            &cli_dir,
            d3,
            1,
            build_gen_blob(None, 10, "m-d3", "", 100, 0, 50, 0, 1, 100, Some(0.222222)),
        );
        seed_cost_db(
            &cli_dir,
            d4,
            1,
            build_gen_blob(None, 10, "m-d4", "", 100, 0, 50, 0, 1, 100, Some(0.333333)),
        );
        seed_cost_db(
            &cli_dir,
            d5,
            1,
            build_gen_blob(None, 10, "m-d5", "", 100, 0, 50, 0, 1, 100, Some(0.444444)),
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
        assert_eq!(converged.usd, Some(report.totals.priced_usd));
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
        assert_eq!(lookup_hit_cost(lookup_after_sum_churn), Some(converged));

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
            cost_after_d3.unwrap().usd,
            Some(round_usd_6(converged.usd.unwrap() + 1.0))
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
        assert_eq!(initial.unwrap().usd, Some(0.50));

        // 1) Dangling symlink at <UPPER>.db must block fallback to <lower>.db in both lookup and estimate.
        let conv_dir = cli_dir.join("conversations");
        let upper_db = conv_dir.join(format!("{upper}.db"));
        symlink(dir.path().join("nonexistent.db"), &upper_db).unwrap();
        assert_eq!(
            lookup_hit_cost(lookup_cached_conversation_cost(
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
            lookup_hit_cost(lookup_cached_conversation_cost(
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
        assert_eq!(warm.unwrap().usd, Some(1.0));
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
        assert_eq!(recovered.unwrap().usd, Some(1.0));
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
                id_11: None,
                id_12: None,
                id_7: None,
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
        assert_eq!(live_cost.unwrap().usd, Some(0.42));
        assert!(!stats_race.complete);

        // Shard persisted on disk must be incomplete with parent left dirty (None), never Absent/Verified.
        let shard = read_cost_shard(&cache_dir, &cli_dir, parent).unwrap();
        assert!(!shard.complete);
        assert_eq!(shard.cost, None);
        assert_eq!(shard.parent, None);

        // If the DB is deleted next, lookup must miss (never serve phantom turns via Absent match).
        fs::remove_file(cli_dir.join("conversations").join(format!("{parent}.db"))).unwrap();
        assert_eq!(
            lookup_hit_cost(lookup_cached_conversation_cost(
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
        assert_eq!(clean.unwrap().usd, Some(1.00));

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
        assert_eq!(rebuilt.unwrap().usd, Some(1.00));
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
        assert_eq!(clean.unwrap().usd, Some(1.25));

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
        assert_eq!(healed.unwrap().usd, Some(1.25));
        assert!(
            read_cost_shard(&cache_dir, &cli_dir, parent)
                .unwrap()
                .complete
        );
    }
}
