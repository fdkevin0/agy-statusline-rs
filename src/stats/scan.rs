//! Read-only SQLite `gen_metadata` and `steps.metadata` scanner.

mod clean;
mod conversation;
mod cost_cache;
mod global_cache;
mod summaries;

pub use clean::{
    run_clean_empty_conversations_command, CleanEmptyMode, CleanEmptyOptions,
    DEFAULT_CLEAN_EMPTY_MIN_AGE_SECS,
};

pub(in crate::stats) use conversation::{
    collect_conversation_stats_report, conversation_watch_fingerprint,
    conversations_list_fingerprint, list_conversations, ConversationWatchFingerprint,
};
pub use cost_cache::ScanBudget;
pub(crate) use cost_cache::{
    estimate_conversation_cost_usd_with_pre_scanned_parent, lookup_cached_conversation_cost,
    read_parent_session_snapshot_and_turns, ConversationCost, CostCacheLookup, CostCacheMiss,
};
pub(crate) use global_cache::STATS_SCAN_CACHE_FILE;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasher, Hash};
use std::path::{Path, PathBuf};

use super::pricing::{normalize_model_key, round_usd_6, PricingCatalog};
use super::SqliteStats;
use crate::agy::db::{
    compute_median, db_file_fingerprint, is_valid_uuid, read_db_with_seqlock, safe_sqlite_metadata,
    DbFileFingerprint,
};
use crate::agy::protobuf::{
    extract_gen_metadata_record, extract_step_metadata_record, extract_trajectory_created_at_secs,
    is_foreign_cascade_id, RetryAttemptRecord, UsageAttemptRecord, MAX_TTFT_SECS,
    MAX_TURN_SPEED_TPS,
};
use crate::sys::fmt::trimmed_non_empty;
use crate::sys::fs::{canonical_or_self, is_real_dir, modified_timestamp};
use crate::sys::time::TimeZoneSpec;

use summaries::table_columns;

const STEP_TYPE_ERROR_MESSAGE: i64 = 17;
const STEP_TYPE_CHECKPOINT: i64 = 23;

pub(in crate::stats) use super::model::ScanDiagnostics;

/// Raw unpriced scan output for a single conversation SQLite database.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ScannedDbData {
    pub(super) turns: Vec<RawTurn>,
    pub(super) diagnostics: ScanDiagnostics,
}

/// Shared protobuf wire representation of [`DbFileFingerprint`] used by `stats_scan_cache.pb`
/// and `cost_<uuid>.pb`.
#[derive(Clone, Copy, prost::Message)]
pub(super) struct PbDbFingerprint {
    #[prost(int64, tag = "1")]
    pub(super) db_mtime_secs: i64,
    #[prost(uint32, tag = "2")]
    pub(super) db_mtime_nanos: u32,
    #[prost(int64, tag = "3")]
    pub(super) db_ctime_secs: i64,
    #[prost(uint32, tag = "4")]
    pub(super) db_ctime_nanos: u32,
    #[prost(uint64, tag = "5")]
    pub(super) db_size: u64,
    #[prost(uint32, optional, tag = "6")]
    pub(super) change_counter: Option<u32>,
    #[prost(int64, tag = "7")]
    pub(super) wal_mtime_secs: i64,
    #[prost(uint32, tag = "8")]
    pub(super) wal_mtime_nanos: u32,
    #[prost(int64, tag = "9")]
    pub(super) wal_ctime_secs: i64,
    #[prost(uint32, tag = "10")]
    pub(super) wal_ctime_nanos: u32,
    #[prost(uint64, tag = "11")]
    pub(super) wal_size: u64,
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

impl PbDbFingerprint {
    pub(super) fn into_domain(self) -> DbFileFingerprint {
        DbFileFingerprint {
            db_mtime_secs: self.db_mtime_secs,
            db_mtime_nanos: self.db_mtime_nanos,
            db_ctime_secs: self.db_ctime_secs,
            db_ctime_nanos: self.db_ctime_nanos,
            db_size: self.db_size,
            change_counter: self.change_counter,
            wal_mtime_secs: self.wal_mtime_secs,
            wal_mtime_nanos: self.wal_mtime_nanos,
            wal_ctime_secs: self.wal_ctime_secs,
            wal_ctime_nanos: self.wal_ctime_nanos,
            wal_size: self.wal_size,
        }
    }
}

/// String table interner shared by protobuf scan caches to deduplicate repeated model strings.
#[derive(Default)]
pub(super) struct StringInterner {
    pub(super) strings: Vec<String>,
    index: HashMap<String, u32>,
}

impl StringInterner {
    pub(super) fn from_existing(strings: Vec<String>) -> Self {
        let mut index = HashMap::with_capacity(strings.len());
        for (idx, s) in strings.iter().enumerate() {
            if let Ok(id) = u32::try_from(idx) {
                index.entry(s.clone()).or_insert(id);
            }
        }
        Self { strings, index }
    }

    pub(super) fn intern(&mut self, value: &str) -> u32 {
        if let Some(&id) = self.index.get(value) {
            return id;
        }
        let id = u32::try_from(self.strings.len()).unwrap_or(u32::MAX);
        self.strings.push(value.to_string());
        self.index.insert(value.to_string(), id);
        id
    }

    pub(super) fn intern_opt(&mut self, value: Option<&str>) -> Option<u32> {
        value.filter(|s| !s.is_empty()).map(|s| self.intern(s))
    }
}

/// Full output of a global SQLite scan including diagnostics and per-DB cache stats.
#[derive(Debug, Clone)]
pub(crate) struct GlobalScanResult {
    pub(crate) sqlite: SqliteStats,
    pub(crate) events: Vec<UsageEvent>,
    pub(crate) diagnostics: ScanDiagnostics,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read in tests to assert scan cache hit counts")
    )]
    pub(crate) cache_hits: usize,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "read in tests to assert scan cache miss counts")
    )]
    pub(crate) cache_misses: usize,
}

/// Derives a clean display model group name strictly from AGY metadata without hardcoded models.
///
/// Strips trailing parenthetical effort tiers (e.g. `(Low)`, `(Medium)`, `(High)`, `(High Thinking)`)
/// while preserving non-effort qualifiers (e.g. `(Thinking)`, `(Orchestrator)`, or tier/backend labels).
fn derive_model_name(
    model_display_name: Option<&str>,
    response_model: Option<&str>,
    model_enum: u64,
) -> String {
    if let Some(disp) = trimmed_non_empty(model_display_name) {
        return crate::agy::model::split_parenthetical_effort(disp)
            .0
            .to_string();
    }
    if let Some(resp) = trimmed_non_empty(response_model) {
        return resp.to_string();
    }
    if model_enum > 0 {
        return format!("model#{model_enum}");
    }
    "unknown".to_string()
}

/// Origin of a scanned usage event (`antigravity-cli` vs desktop `antigravity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UsageSource {
    Cli,
    Desktop,
}

impl UsageSource {
    fn from_root_label(label: &str) -> Self {
        if label == "desktop" {
            Self::Desktop
        } else {
            Self::Cli
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct UsageEvent {
    pub(super) source: UsageSource,
    pub(super) local_day: i64,
    pub(super) model_group: String,
    pub(super) pricing_key: Option<String>,
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) thinking_tokens: u64,
    pub(super) total_tokens: u64,
    pub(super) cost_usd: Option<f64>,
    pub(super) decode_speed: Option<f64>,
    pub(super) ttft_secs: Option<f64>,
}

#[derive(Debug, Clone)]
struct DbTarget {
    source: &'static str,
    root: PathBuf,
    conversation_id: String,
    path: PathBuf,
    db_mtime_secs: Option<i64>,
    db_size_bytes: u64,
}

const TS_QUALITY_NONE: u8 = 0;
const TS_QUALITY_DB_MTIME: u8 = 1;
const TS_QUALITY_TRAJECTORY: u8 = 2;
const TS_QUALITY_SECONDARY: u8 = 3;
const TS_QUALITY_STEP_PRIMARY: u8 = 4;

/// Timezone- and pricing-independent turn record extracted from a SQLite conversation DB.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RawTurn {
    pub(super) ts_secs: Option<i64>,
    pub(super) ts_quality: u8,
    pub(super) model_enum: u64,
    pub(super) response_model: Option<String>,
    pub(super) model_display_name: Option<String>,
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) thinking_tokens: u64,
    pub(super) native_cost_usd: Option<f64>,
    pub(super) decode_speed: Option<f64>,
    pub(super) ttft_secs: Option<f64>,
    pub(super) id_11: Option<String>,
    pub(super) id_12: Option<String>,
    pub(super) id_7: Option<String>,
}

pub(super) fn has_billable_tokens(
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    native_cost_usd: Option<f64>,
) -> bool {
    input_tokens > 0
        || output_tokens > 0
        || cache_read_tokens > 0
        || cache_write_tokens > 0
        || native_cost_usd.is_some()
}

impl RawTurn {
    fn has_billable_usage(&self) -> bool {
        has_billable_tokens(
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.output_tokens,
            self.native_cost_usd,
        )
    }

    fn has_signal(&self) -> bool {
        self.decode_speed.is_some() || self.ttft_secs.is_some() || self.has_billable_usage()
    }

    fn has_any_identity(&self) -> bool {
        self.id_11.is_some() || self.id_12.is_some() || self.id_7.is_some()
    }
}

/// Identity-key extraction contract shared by Union-Find turn deduplication (`RawTurn` and `CostTurn`).
pub(super) trait TurnIdentities {
    type Key<'a>: Eq + Hash
    where
        Self: 'a;
    type Hasher: BuildHasher + Default;

    fn identity_keys(&self) -> [Option<Self::Key<'_>>; 3];
}

impl TurnIdentities for RawTurn {
    type Key<'a> = (u8, &'a str);
    type Hasher = std::collections::hash_map::RandomState;

    fn identity_keys(&self) -> [Option<Self::Key<'_>>; 3] {
        [
            trimmed_non_empty(self.id_11.as_deref()).map(|s| (11, s)),
            trimmed_non_empty(self.id_12.as_deref()).map(|s| (12, s)),
            trimmed_non_empty(self.id_7.as_deref()).map(|s| (7, s)),
        ]
    }
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            // Attach larger root to smaller root so component order stays deterministic.
            if ra < rb {
                self.parent[rb] = ra;
            } else {
                self.parent[ra] = rb;
            }
        }
    }
}

fn display_name_rank(disp: Option<&str>) -> u8 {
    match trimmed_non_empty(disp) {
        None => 0,
        Some(s) if PricingCatalog::has_specific_model_qualifier(None, Some(s)) => 2,
        Some(_) => 1,
    }
}

fn response_model_rank(resp: Option<&str>) -> u8 {
    match trimmed_non_empty(resp) {
        None => 0,
        Some(s) if PricingCatalog::has_specific_model_qualifier(Some(s), None) => 2,
        Some(_) => 1,
    }
}

fn valid_decode_speed(speed: Option<f64>) -> Option<f64> {
    speed.filter(|s| s.is_finite() && *s > 0.0 && *s < MAX_TURN_SPEED_TPS)
}

fn valid_ttft_secs(ttft: Option<f64>) -> Option<f64> {
    ttft.filter(|t| t.is_finite() && *t > 0.0 && *t < MAX_TTFT_SECS)
}

fn valid_native_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|c| c.is_finite() && *c > 0.0)
}

/// Mutable view of the common billable/model/identity fields shared by [`RawTurn`] and `CostTurn`.
pub(super) struct TurnMergeTarget<'a, S, I> {
    pub(super) input_tokens: &'a mut u64,
    pub(super) cache_read_tokens: &'a mut u64,
    pub(super) cache_write_tokens: &'a mut u64,
    pub(super) output_tokens: &'a mut u64,
    pub(super) model_enum: &'a mut u64,
    pub(super) response_model: &'a mut S,
    pub(super) model_display_name: &'a mut S,
    pub(super) native_cost_usd: &'a mut Option<f64>,
    pub(super) id_11: &'a mut I,
    pub(super) id_12: &'a mut I,
    pub(super) id_7: &'a mut I,
}

/// Owned source values of the common billable/model/identity fields merged into [`TurnMergeTarget`].
pub(super) struct TurnMergeSource<S, I> {
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) model_enum: u64,
    pub(super) response_model: S,
    pub(super) model_display_name: S,
    pub(super) native_cost_usd: Option<f64>,
    pub(super) id_11: I,
    pub(super) id_12: I,
    pub(super) id_7: I,
}

/// Model-string slot abstraction shared by [`RawTurn`] (`Option<String>`) and `CostTurn`
/// (interned `Option<u32>`).
pub(super) trait ModelNameSlot {
    type Context: ?Sized;
    fn as_model_str<'a>(&'a self, ctx: &'a Self::Context) -> Option<&'a str>;
}

impl ModelNameSlot for Option<String> {
    type Context = ();
    fn as_model_str<'a>(&'a self, _ctx: &'a ()) -> Option<&'a str> {
        self.as_deref()
    }
}

impl ModelNameSlot for Option<u32> {
    type Context = [String];
    fn as_model_str<'a>(&'a self, strings: &'a [String]) -> Option<&'a str> {
        self.and_then(|idx| strings.get(idx as usize).map(String::as_str))
    }
}

/// Merges token maxima, highest-ranked model names, native cost, and missing turn identities
/// across any turn representation (`RawTurn` or `CostTurn`).
pub(super) fn merge_turn_core<S: ModelNameSlot, I>(
    dst: &mut TurnMergeTarget<'_, S, I>,
    other: TurnMergeSource<S, I>,
    ctx: &S::Context,
    is_absent_id: impl Fn(&I) -> bool,
) {
    *dst.input_tokens = (*dst.input_tokens).max(other.input_tokens);
    *dst.cache_read_tokens = (*dst.cache_read_tokens).max(other.cache_read_tokens);
    *dst.cache_write_tokens = (*dst.cache_write_tokens).max(other.cache_write_tokens);
    *dst.output_tokens = (*dst.output_tokens).max(other.output_tokens);

    if response_model_rank(other.response_model.as_model_str(ctx))
        > response_model_rank(dst.response_model.as_model_str(ctx))
    {
        *dst.response_model = other.response_model;
    }
    if display_name_rank(other.model_display_name.as_model_str(ctx))
        > display_name_rank(dst.model_display_name.as_model_str(ctx))
    {
        *dst.model_display_name = other.model_display_name;
    }
    if *dst.model_enum == 0 && other.model_enum != 0 {
        *dst.model_enum = other.model_enum;
    }
    *dst.native_cost_usd = match (
        valid_native_cost(*dst.native_cost_usd),
        valid_native_cost(other.native_cost_usd),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    if is_absent_id(dst.id_11) {
        *dst.id_11 = other.id_11;
    }
    if is_absent_id(dst.id_12) {
        *dst.id_12 = other.id_12;
    }
    if is_absent_id(dst.id_7) {
        *dst.id_7 = other.id_7;
    }
}

fn merge_raw_turn(dst: &mut RawTurn, other: RawTurn) {
    merge_turn_core(
        &mut TurnMergeTarget {
            input_tokens: &mut dst.input_tokens,
            cache_read_tokens: &mut dst.cache_read_tokens,
            cache_write_tokens: &mut dst.cache_write_tokens,
            output_tokens: &mut dst.output_tokens,
            model_enum: &mut dst.model_enum,
            response_model: &mut dst.response_model,
            model_display_name: &mut dst.model_display_name,
            native_cost_usd: &mut dst.native_cost_usd,
            id_11: &mut dst.id_11,
            id_12: &mut dst.id_12,
            id_7: &mut dst.id_7,
        },
        TurnMergeSource {
            input_tokens: other.input_tokens,
            cache_read_tokens: other.cache_read_tokens,
            cache_write_tokens: other.cache_write_tokens,
            output_tokens: other.output_tokens,
            model_enum: other.model_enum,
            response_model: other.response_model,
            model_display_name: other.model_display_name,
            native_cost_usd: other.native_cost_usd,
            id_11: other.id_11,
            id_12: other.id_12,
            id_7: other.id_7,
        },
        &(),
        Option::is_none,
    );
    dst.thinking_tokens = dst
        .output_tokens
        .min(dst.thinking_tokens.max(other.thinking_tokens));

    match (dst.ts_secs, other.ts_secs) {
        (None, Some(ts)) => {
            dst.ts_secs = Some(ts);
            dst.ts_quality = other.ts_quality;
        }
        (Some(dst_ts), Some(other_ts))
            if other.ts_quality > dst.ts_quality
                || (other.ts_quality == dst.ts_quality && other_ts < dst_ts) =>
        {
            dst.ts_secs = Some(other_ts);
            dst.ts_quality = other.ts_quality;
        }
        _ => {}
    }

    dst.decode_speed =
        valid_decode_speed(dst.decode_speed).or_else(|| valid_decode_speed(other.decode_speed));
    dst.ttft_secs = valid_ttft_secs(dst.ttft_secs).or_else(|| valid_ttft_secs(other.ttft_secs));
}

/// Deduplicates items sharing turn identities via lazy Union-Find.
///
/// Allocates [`UnionFind`] only when a duplicate identity key is encountered, returning `items`
/// unchanged when all turns have unique identities. When `should_replace(existing, incoming)` is
/// true, `incoming` becomes the primary entry and the prior primary is merged into it; otherwise
/// `incoming` is merged into `existing`.
pub(super) fn deduplicate_turns_by<T, U: TurnIdentities>(
    items: Vec<T>,
    turn_ref: impl Fn(&T) -> &U,
    should_replace: impl Fn(&T, &T) -> bool,
    mut merge_into: impl FnMut(&mut T, T),
) -> Vec<T> {
    if items.len() <= 1 {
        return items;
    }
    let uf = {
        let mut uf: Option<UnionFind> = None;
        let mut key_owner: HashMap<U::Key<'_>, usize, U::Hasher> =
            HashMap::with_capacity_and_hasher(items.len().saturating_mul(3), U::Hasher::default());
        for (idx, item) in items.iter().enumerate() {
            for key in turn_ref(item).identity_keys().into_iter().flatten() {
                if let Some(&prev) = key_owner.get(&key) {
                    uf.get_or_insert_with(|| UnionFind::new(items.len()))
                        .union(prev, idx);
                } else {
                    key_owner.insert(key, idx);
                }
            }
        }
        uf
    };
    let Some(mut uf) = uf else {
        return items;
    };
    let mut root_to_slot = vec![usize::MAX; items.len()];
    let mut deduped: Vec<T> = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        let root = uf.find(idx);
        let slot = root_to_slot[root];
        if slot == usize::MAX {
            root_to_slot[root] = deduped.len();
            deduped.push(item);
        } else {
            let existing = &mut deduped[slot];
            if should_replace(existing, &item) {
                let prev = std::mem::replace(existing, item);
                merge_into(existing, prev);
            } else {
                merge_into(existing, item);
            }
        }
    }
    deduped
}

impl RawTurn {
    fn from_attempt(
        attempt: UsageAttemptRecord,
        ts: (Option<i64>, u8),
        outer_model_enum: u64,
        outer_response_model: Option<&str>,
        outer_display_name: Option<&str>,
        inherit_when_outer_zero: bool,
    ) -> Self {
        // When a retry attempt ran on a different model_enum than the outer record,
        // omit outer strings so the scan-time model_enum learning table resolves it.
        let inherits_outer = attempt.model_enum == 0
            || attempt.model_enum == outer_model_enum
            || (inherit_when_outer_zero && outer_model_enum == 0);
        let (response_model, model_display_name) = if inherits_outer {
            (
                outer_response_model.map(str::to_string),
                outer_display_name.map(str::to_string),
            )
        } else {
            (None, None)
        };
        let model_enum = if attempt.model_enum != 0 {
            attempt.model_enum
        } else {
            outer_model_enum
        };
        Self {
            ts_secs: ts.0,
            ts_quality: ts.1,
            model_enum,
            response_model,
            model_display_name,
            input_tokens: attempt.input_tokens,
            cache_read_tokens: attempt.cache_read_tokens,
            cache_write_tokens: attempt.cache_write_tokens,
            output_tokens: attempt.output_tokens,
            thinking_tokens: attempt.thinking_output_tokens,
            native_cost_usd: None,
            decode_speed: None,
            ttft_secs: None,
            id_11: attempt.identity.id_11,
            id_12: attempt.identity.id_12,
            id_7: attempt.identity.id_7,
        }
    }
}

fn discover_sqlite_db_targets(roots: &[(&'static str, PathBuf)]) -> Vec<DbTarget> {
    let mut seen_dbs = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut targets = Vec::new();

    for (source, root) in roots {
        let conv_dir = root.join("conversations");
        if !is_real_dir(&conv_dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&conv_dir) else {
            continue;
        };
        let mut sorted: Vec<_> = entries.filter_map(Result::ok).collect();
        sorted.sort_by_key(std::fs::DirEntry::file_name);
        for entry in sorted {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let Some(stem) = name_str.strip_suffix(".db") else {
                continue;
            };
            if !is_valid_uuid(stem) {
                continue;
            }
            let path = entry.path();
            let Some(meta) = safe_sqlite_metadata(&path) else {
                continue;
            };
            let real = canonical_or_self(&path);
            let conversation_id = stem.to_ascii_lowercase();
            if !seen_dbs.insert(real) || !seen_ids.insert(conversation_id.clone()) {
                continue;
            }
            let db_mtime_secs = Some(modified_timestamp(&meta).0).filter(|&secs| secs > 0);
            targets.push(DbTarget {
                source,
                root: root.clone(),
                conversation_id,
                path,
                db_mtime_secs,
                db_size_bytes: meta.len(),
            });
        }
    }

    targets
}

fn fallback_timestamp(trajectory_ts: Option<i64>, db_mtime_secs: Option<i64>) -> (Option<i64>, u8) {
    if let Some(ts) = trajectory_ts {
        (Some(ts), TS_QUALITY_TRAJECTORY)
    } else if let Some(ts) = db_mtime_secs {
        (Some(ts), TS_QUALITY_DB_MTIME)
    } else {
        (None, TS_QUALITY_NONE)
    }
}

#[derive(Default)]
struct StepsScanOutput {
    has_table: bool,
    timestamps: HashMap<u64, (i64, u8)>,
    turn_candidates: Vec<(u64, RawTurn)>,
    retry_candidates: Vec<(u64, Vec<RetryAttemptRecord>)>,
}

fn scan_steps_table(
    conn: &rusqlite::Connection,
    trajectory_ts: Option<i64>,
    db_mtime_secs: Option<i64>,
    expected_conversation_id: Option<&str>,
    diagnostics: &mut ScanDiagnostics,
) -> StepsScanOutput {
    let mut out = StepsScanOutput::default();
    let cols = table_columns(conn, "steps");
    let has_metadata = cols.contains("metadata");
    let has_step_type = cols.contains("step_type");
    let step_sql = match (has_step_type, has_metadata) {
        (true, true) => {
            "SELECT idx, step_type, metadata FROM steps WHERE metadata IS NOT NULL OR step_type IN (17, 23) ORDER BY idx ASC"
        }
        (false, true) => {
            "SELECT idx, NULL, metadata FROM steps WHERE metadata IS NOT NULL ORDER BY idx ASC"
        }
        (true, false) => {
            "SELECT idx, step_type, NULL FROM steps WHERE step_type IN (17, 23) ORDER BY idx ASC"
        }
        (false, false) => return out,
    };
    let Ok(mut step_stmt) = conn.prepare(step_sql) else {
        return out;
    };
    let Ok(mut step_rows) = step_stmt.query([]) else {
        return out;
    };

    out.has_table = true;
    while let Ok(Some(row)) = step_rows.next() {
        let Ok(idx) = row.get::<_, i64>(0) else {
            continue;
        };
        if idx < 0 {
            continue;
        }
        let step_idx = idx as u64;
        let step_type = row.get::<_, Option<i64>>(1).ok().flatten();
        let step_rec = row
            .get::<_, Option<Vec<u8>>>(2)
            .ok()
            .flatten()
            .as_deref()
            .filter(|b| !b.is_empty())
            .and_then(extract_step_metadata_record);

        if step_rec.as_ref().is_some_and(|rec| {
            is_foreign_cascade_id(rec.origin_cascade_id.as_deref(), expected_conversation_id)
        }) {
            continue;
        }

        match step_type {
            Some(STEP_TYPE_ERROR_MESSAGE) => diagnostics.record_error_step(),
            Some(STEP_TYPE_CHECKPOINT) => diagnostics.record_compaction_step(),
            _ => {}
        }

        let Some(step_rec) = step_rec else {
            continue;
        };
        if !step_rec.retry_attempts.is_empty() {
            out.retry_candidates
                .push((step_idx, step_rec.retry_attempts));
        }

        let step_ts = if let Some(ts) = step_rec.created_at_secs {
            out.timestamps
                .insert(step_idx, (ts, TS_QUALITY_STEP_PRIMARY));
            (Some(ts), TS_QUALITY_STEP_PRIMARY)
        } else if let Some(ts) = step_rec.secondary_created_at_secs {
            out.timestamps.insert(step_idx, (ts, TS_QUALITY_SECONDARY));
            (Some(ts), TS_QUALITY_SECONDARY)
        } else {
            fallback_timestamp(trajectory_ts, db_mtime_secs)
        };

        if let Some(usage) = step_rec.usage {
            let turn = RawTurn::from_attempt(
                usage,
                step_ts,
                step_rec.model_enum,
                step_rec.response_model.as_deref(),
                step_rec.model_display_name.as_deref(),
                true,
            );
            if turn.has_signal() {
                out.turn_candidates.push((step_idx, turn));
            }
        }
        for retry in step_rec.retry_usages {
            let turn = RawTurn::from_attempt(
                retry,
                step_ts,
                step_rec.model_enum,
                step_rec.response_model.as_deref(),
                step_rec.model_display_name.as_deref(),
                false,
            );
            if turn.has_signal() {
                out.turn_candidates.push((step_idx, turn));
            }
        }
    }
    out
}

#[derive(Default)]
struct GenScanOutput {
    has_table: bool,
    covered_steps: HashSet<u64>,
    retry_covered_steps: HashSet<u64>,
    turns: Vec<RawTurn>,
}

fn scan_gen_metadata_table(
    conn: &rusqlite::Connection,
    step_timestamps: &HashMap<u64, (i64, u8)>,
    trajectory_ts: Option<i64>,
    db_mtime_secs: Option<i64>,
    expected_conversation_id: Option<&str>,
    diagnostics: &mut ScanDiagnostics,
) -> GenScanOutput {
    let mut out = GenScanOutput::default();
    let Ok(mut stmt) =
        conn.prepare("SELECT data FROM gen_metadata WHERE data IS NOT NULL ORDER BY idx ASC")
    else {
        return out;
    };
    let Ok(mut rows) = stmt.query([]) else {
        return out;
    };

    out.has_table = true;
    while let Ok(Some(row)) = rows.next() {
        let Ok(blob) = row.get::<_, Vec<u8>>(0) else {
            continue;
        };
        let Some(rec) = extract_gen_metadata_record(&blob) else {
            continue;
        };
        if is_foreign_cascade_id(rec.origin_cascade_id.as_deref(), expected_conversation_id) {
            continue;
        }
        let mut recorded_gen_retry = false;
        for attempt in &rec.retry_attempts {
            if attempt.is_anomaly() {
                recorded_gen_retry = true;
                diagnostics.record_retry(attempt);
            }
        }
        if recorded_gen_retry {
            out.retry_covered_steps
                .extend(rec.step_indices.iter().copied());
        }
        out.covered_steps.extend(rec.step_indices.iter().copied());

        let (ts_secs, ts_quality) = rec
            .step_indices
            .iter()
            .find_map(|idx| step_timestamps.get(idx).copied())
            .map(|(ts, q)| (Some(ts), q))
            .or_else(|| {
                rec.chat_start_created_at_secs
                    .map(|ts| (Some(ts), TS_QUALITY_SECONDARY))
            })
            .unwrap_or_else(|| fallback_timestamp(trajectory_ts, db_mtime_secs));

        let decode_speed = rec.decode_speed_tps();
        let main_turn = RawTurn {
            ts_secs,
            ts_quality,
            model_enum: rec.model_enum,
            response_model: rec.response_model.clone(),
            model_display_name: rec.model_display_name.clone(),
            input_tokens: rec.input_tokens,
            cache_read_tokens: rec.cache_read_tokens,
            cache_write_tokens: rec.cache_write_tokens,
            output_tokens: rec.output_tokens,
            thinking_tokens: rec.thinking_output_tokens,
            native_cost_usd: rec.model_cost_usd,
            decode_speed,
            ttft_secs: rec.ttft_secs,
            id_11: rec.identity.id_11,
            id_12: rec.identity.id_12,
            id_7: rec.identity.id_7,
        };
        if main_turn.has_signal() {
            out.turns.push(main_turn);
        }

        for retry in rec.retry_usages {
            let retry_turn = RawTurn::from_attempt(
                retry,
                (ts_secs, ts_quality),
                rec.model_enum,
                rec.response_model.as_deref(),
                rec.model_display_name.as_deref(),
                false,
            );
            if retry_turn.has_signal() {
                out.turns.push(retry_turn);
            }
        }
    }
    out
}

/// Extracts and intra-DB deduplicates all turns plus retry/error/compaction diagnostics from one
/// SQLite conversation DB across `gen_metadata` (main + `f17` retries), `steps` (`step_type`,
/// `metadata` `f1`/`f8` timestamps, `f9` usage, `f20` origin cascade ID, `f24` model info, `f28`
/// retries), and `trajectory_metadata_blob` (`f2` fallback timestamp).
///
/// When `expected_conversation_id` is `Some`, rows whose decoded `origin_cascade_id` is non-empty
/// and differs (ASCII case-insensitively) are skipped to prevent double-counting forked or
/// side-question cloned turns.
///
/// Returns `None` only when neither `gen_metadata` nor `steps` exists in the database.
pub(super) fn extract_sqlite_db_data(
    conn: &rusqlite::Connection,
    db_mtime_secs: Option<i64>,
    expected_conversation_id: Option<&str>,
) -> Option<ScannedDbData> {
    let trajectory_ts = conn
        .prepare("SELECT data FROM trajectory_metadata_blob WHERE data IS NOT NULL LIMIT 1")
        .ok()
        .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, Vec<u8>>(0)).ok())
        .and_then(|blob| extract_trajectory_created_at_secs(&blob));

    let mut diagnostics = ScanDiagnostics::default();
    let steps = scan_steps_table(
        conn,
        trajectory_ts,
        db_mtime_secs,
        expected_conversation_id,
        &mut diagnostics,
    );
    let mut gen_out = scan_gen_metadata_table(
        conn,
        &steps.timestamps,
        trajectory_ts,
        db_mtime_secs,
        expected_conversation_id,
        &mut diagnostics,
    );

    if !gen_out.has_table && !steps.has_table {
        return None;
    }

    // Avoid double-counting retries mirrored onto both `gen_metadata.chat(17)` and
    // `steps.metadata(28)` for the same step while retaining uncovered/step-only retries.
    for (step_idx, attempts) in steps.retry_candidates {
        if gen_out.retry_covered_steps.contains(&step_idx) {
            continue;
        }
        for attempt in &attempts {
            diagnostics.record_retry(attempt);
        }
    }

    for (step_idx, turn) in steps.turn_candidates {
        if !turn.has_any_identity() && gen_out.covered_steps.contains(&step_idx) {
            continue;
        }
        gen_out.turns.push(turn);
    }

    Some(ScannedDbData {
        turns: deduplicate_turns_by(gen_out.turns, |t| t, |_, _| false, merge_raw_turn),
        diagnostics,
    })
}

pub(super) fn extract_sqlite_db_turns(
    conn: &rusqlite::Connection,
    db_mtime_secs: Option<i64>,
    expected_conversation_id: Option<&str>,
) -> Option<Vec<RawTurn>> {
    extract_sqlite_db_data(conn, db_mtime_secs, expected_conversation_id).map(|data| data.turns)
}

fn scan_single_sqlite_db_raw(
    target: &DbTarget,
) -> Option<(ScannedDbData, Option<DbFileFingerprint>)> {
    read_db_with_seqlock(&target.path, |conn| {
        extract_sqlite_db_data(conn, target.db_mtime_secs, Some(&target.conversation_id))
    })
}

type ScannedMissResult = (
    usize,
    String,
    Option<(ScannedDbData, Option<DbFileFingerprint>)>,
);

fn scan_missed_targets_parallel(misses: &[(usize, String, &DbTarget)]) -> Vec<ScannedMissResult> {
    let workers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .clamp(1, 8);
    if misses.len() <= 8 || workers == 1 {
        misses
            .iter()
            .map(|(slot, key, target)| (*slot, key.clone(), scan_single_sqlite_db_raw(target)))
            .collect()
    } else {
        let chunk_size = misses.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = misses
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|(slot, key, target)| {
                                (*slot, key.clone(), scan_single_sqlite_db_raw(target))
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut merged = Vec::with_capacity(misses.len());
            for h in handles {
                if let Ok(part) = h.join() {
                    merged.extend(part);
                }
            }
            merged
        })
    }
}

fn scan_sqlite_targets_indexed(
    targets: &[DbTarget],
    cache_path: Option<&Path>,
) -> (Vec<Option<ScannedDbData>>, usize, usize) {
    let mut cache = cache_path.map(global_cache::GlobalStatsCache::load);
    let mut slots: Vec<Option<ScannedDbData>> = vec![None; targets.len()];
    let mut live_keys: HashSet<String> = HashSet::with_capacity(targets.len());
    let mut misses: Vec<(usize, String, &DbTarget)> = Vec::new();
    let mut cache_hits = 0usize;

    for (idx, target) in targets.iter().enumerate() {
        let key = canonical_or_self(&target.path)
            .to_string_lossy()
            .into_owned();
        live_keys.insert(key.clone());
        let fp = db_file_fingerprint(&target.path);
        if let (Some(c), Some(fp_val)) = (cache.as_ref(), fp) {
            if let Some(hit) = c.matching(&key, fp_val) {
                slots[idx] = Some(hit.clone());
                cache_hits += 1;
                continue;
            }
        }
        misses.push((idx, key, target));
    }

    let cache_misses = misses.len();
    let scanned_misses = scan_missed_targets_parallel(&misses);
    for (slot_idx, key, res_opt) in scanned_misses {
        if let Some((data, verified_fp)) = res_opt {
            if let (Some(c), Some(fp_val)) = (cache.as_mut(), verified_fp) {
                c.upsert(key, fp_val, data.clone());
            }
            slots[slot_idx] = Some(data);
        }
    }

    if let (Some(mut c), Some(path)) = (cache, cache_path) {
        c.prune_missing(&live_keys);
        c.save_if_dirty(path);
    }

    (slots, cache_hits, cache_misses)
}

fn scan_sqlite_targets_with_cache(
    targets: &[DbTarget],
    cache_path: Option<&Path>,
) -> (Vec<(&'static str, ScannedDbData)>, usize, usize) {
    let (slots, cache_hits, cache_misses) = scan_sqlite_targets_indexed(targets, cache_path);
    let results = targets
        .iter()
        .zip(slots)
        .filter_map(|(target, data)| data.map(|d| (target.source, d)))
        .collect();
    (results, cache_hits, cache_misses)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelEnumIdentity {
    CatalogEntry(usize),
    NormalizedName(String),
}

enum LearnedModelEnum<'b> {
    Generic {
        response_model: Option<&'b str>,
        model_display_name: Option<&'b str>,
        quality: (u8, u8),
    },
    Concrete {
        identity: ModelEnumIdentity,
        response_model: Option<&'b str>,
        model_display_name: Option<&'b str>,
        quality: (u8, u8),
    },
    Poisoned,
}

fn normalized_fallback_model_identity(group: &str) -> String {
    let norm = normalize_model_key(group);
    let mut words: Vec<&str> = norm.split_whitespace().collect();
    while words.len() > 1 && matches!(words.last().copied(), Some("trial" | "preview" | "latest")) {
        words.pop();
    }
    words.join(" ")
}

struct ResolvedTurnPricing {
    model_group: String,
    pricing_key: Option<String>,
    cost_usd: Option<f64>,
}

type ModelLookupKey<'b> = (Option<&'b str>, Option<&'b str>, u64);
type ResolvedModelInfo = (String, Option<usize>, bool);

/// Zero-allocation borrowed view of turn fields needed by [`TurnPricer`].
#[derive(Debug, Clone, Copy)]
pub(super) struct TurnPricingView<'b> {
    pub(super) model_enum: u64,
    pub(super) response_model: Option<&'b str>,
    pub(super) model_display_name: Option<&'b str>,
    pub(super) input_tokens: u64,
    pub(super) cache_read_tokens: u64,
    pub(super) cache_write_tokens: u64,
    pub(super) output_tokens: u64,
    pub(super) native_cost_usd: Option<f64>,
}

impl RawTurn {
    pub(super) fn pricing_view(&self) -> TurnPricingView<'_> {
        TurnPricingView {
            model_enum: self.model_enum,
            response_model: self.response_model.as_deref(),
            model_display_name: self.model_display_name.as_deref(),
            input_tokens: self.input_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            output_tokens: self.output_tokens,
            native_cost_usd: self.native_cost_usd,
        }
    }
}

/// Shared scan-time model-enum learner, memoized catalog resolver, and dynamic
/// `response_model` pricing inferrer used by both `stats` projection and statusline cost.
struct TurnPricer<'a, 'b> {
    pricing: &'a PricingCatalog,
    learned_enums: HashMap<u64, (Option<&'b str>, Option<&'b str>)>,
    resolution_cache: HashMap<ModelLookupKey<'b>, ResolvedModelInfo>,
    inferred_response_models: HashMap<&'b str, Option<usize>>,
}

impl<'a, 'b> TurnPricer<'a, 'b> {
    fn resolve_uncached(
        pricing: &PricingCatalog,
        resp: Option<&str>,
        disp: Option<&str>,
        model_enum: u64,
    ) -> ResolvedModelInfo {
        let group = derive_model_name(disp, resp, model_enum);
        let active: Vec<&str> = [resp, disp, Some(group.as_str())]
            .into_iter()
            .flatten()
            .collect();
        let entry_idx = pricing.resolve_entry_idx(&active);
        let specific = PricingCatalog::has_specific_model_qualifier(resp, disp);
        (group, entry_idx, specific)
    }

    fn observe_model_enum(
        enum_states: &mut HashMap<u64, LearnedModelEnum<'b>>,
        model_enum: u64,
        resp: Option<&'b str>,
        disp: Option<&'b str>,
        group: &str,
        entry_idx: Option<usize>,
    ) {
        if model_enum == 0 || (resp.is_none() && disp.is_none()) {
            return;
        }

        let disp_rank = display_name_rank(disp);
        let resp_rank = response_model_rank(resp);
        let quality = (disp_rank, resp_rank);
        let is_concrete = entry_idx.is_some()
            || disp_rank == 2
            || PricingCatalog::has_specific_model_qualifier(None, resp);
        let new_identity = is_concrete.then(|| match entry_idx {
            Some(idx) => ModelEnumIdentity::CatalogEntry(idx),
            None => ModelEnumIdentity::NormalizedName(normalized_fallback_model_identity(group)),
        });

        match enum_states.get_mut(&model_enum) {
            None => {
                let state = match new_identity {
                    Some(identity) => LearnedModelEnum::Concrete {
                        identity,
                        response_model: resp,
                        model_display_name: disp,
                        quality,
                    },
                    None => LearnedModelEnum::Generic {
                        response_model: resp,
                        model_display_name: disp,
                        quality,
                    },
                };
                enum_states.insert(model_enum, state);
            }
            Some(LearnedModelEnum::Poisoned) => {}
            Some(slot @ LearnedModelEnum::Generic { .. }) => {
                if let Some(identity) = new_identity {
                    *slot = LearnedModelEnum::Concrete {
                        identity,
                        response_model: resp,
                        model_display_name: disp,
                        quality,
                    };
                } else if let LearnedModelEnum::Generic {
                    response_model,
                    model_display_name,
                    quality: prev_q,
                } = slot
                {
                    if quality > *prev_q {
                        *response_model = resp;
                        *model_display_name = disp;
                        *prev_q = quality;
                    }
                }
            }
            Some(slot @ LearnedModelEnum::Concrete { .. }) => {
                // Generic-only observations (e.g. legacy "Gemini Flash") never poison a concrete enum.
                let Some(identity) = new_identity else {
                    return;
                };
                let same_identity = matches!(
                    slot,
                    LearnedModelEnum::Concrete {
                        identity: prev_id,
                        ..
                    } if *prev_id == identity
                );
                if !same_identity {
                    *slot = LearnedModelEnum::Poisoned;
                } else if let LearnedModelEnum::Concrete {
                    response_model,
                    model_display_name,
                    quality: prev_q,
                    ..
                } = slot
                {
                    if quality > *prev_q {
                        if resp.is_some() {
                            *response_model = resp;
                        }
                        if disp_rank >= display_name_rank(*model_display_name) && disp.is_some() {
                            *model_display_name = disp;
                        }
                        *prev_q = (
                            display_name_rank(*model_display_name),
                            response_model_rank(*response_model),
                        );
                    }
                }
            }
        }
    }

    fn build_inferred_response_models(
        resolution_cache: &HashMap<ModelLookupKey<'b>, ResolvedModelInfo>,
    ) -> HashMap<&'b str, Option<usize>> {
        // Map response_models that uniquely resolved to one catalog entry elsewhere in the
        // dataset, poisoning ambiguous or explicitly-qualified unpriced variants.
        let mut inferred: HashMap<&'b str, Option<usize>> = HashMap::new();
        for ((resp_opt, _, _), (_, entry_idx, has_specific_qualifier)) in resolution_cache {
            let Some(resp) = *resp_opt else {
                continue;
            };
            match (*entry_idx, *has_specific_qualifier) {
                (Some(idx), _) => {
                    inferred
                        .entry(resp)
                        .and_modify(|slot| {
                            if *slot != Some(idx) {
                                *slot = None;
                            }
                        })
                        .or_insert(Some(idx));
                }
                (None, true) => {
                    inferred.insert(resp, None);
                }
                (None, false) => {}
            }
        }
        inferred
    }

    fn build(pricing: &'a PricingCatalog, turns: impl IntoIterator<Item = &'b RawTurn>) -> Self {
        Self::build_from_views(pricing, turns.into_iter().map(RawTurn::pricing_view))
    }

    fn build_from_views(
        pricing: &'a PricingCatalog,
        turns: impl IntoIterator<Item = TurnPricingView<'b>>,
    ) -> Self {
        let mut resolution_cache: HashMap<ModelLookupKey<'b>, ResolvedModelInfo> = HashMap::new();
        let mut enum_states: HashMap<u64, LearnedModelEnum<'b>> = HashMap::new();

        for turn in turns {
            let resp = trimmed_non_empty(turn.response_model);
            let disp = trimmed_non_empty(turn.model_display_name);
            let (group, entry_idx, _) = resolution_cache
                .entry((resp, disp, turn.model_enum))
                .or_insert_with(|| Self::resolve_uncached(pricing, resp, disp, turn.model_enum));
            Self::observe_model_enum(
                &mut enum_states,
                turn.model_enum,
                resp,
                disp,
                group,
                *entry_idx,
            );
        }

        let mut learned_enums = HashMap::new();
        for (model_enum, state) in enum_states {
            match state {
                LearnedModelEnum::Concrete {
                    response_model,
                    model_display_name,
                    ..
                }
                | LearnedModelEnum::Generic {
                    response_model,
                    model_display_name,
                    ..
                } => {
                    learned_enums.insert(model_enum, (response_model, model_display_name));
                    resolution_cache
                        .entry((response_model, model_display_name, model_enum))
                        .or_insert_with(|| {
                            Self::resolve_uncached(
                                pricing,
                                response_model,
                                model_display_name,
                                model_enum,
                            )
                        });
                }
                LearnedModelEnum::Poisoned => {}
            }
        }

        let inferred_response_models = Self::build_inferred_response_models(&resolution_cache);
        Self {
            pricing,
            learned_enums,
            resolution_cache,
            inferred_response_models,
        }
    }

    fn resolve_entry<'r>(
        &'r self,
        response_model: Option<&'r str>,
        model_display_name: Option<&'r str>,
        model_enum: u64,
    ) -> (Cow<'r, str>, Option<usize>) {
        let raw_resp = trimmed_non_empty(response_model);
        let raw_disp = trimmed_non_empty(model_display_name);
        let (eff_resp, eff_disp) = if raw_resp.is_none() && raw_disp.is_none() && model_enum > 0 {
            self.learned_enums
                .get(&model_enum)
                .copied()
                .unwrap_or((None, None))
        } else {
            (raw_resp, raw_disp)
        };

        let (model_group, direct_entry_idx, has_specific_qualifier) =
            if let Some(entry) = self.resolution_cache.get(&(eff_resp, eff_disp, model_enum)) {
                (Cow::Borrowed(entry.0.as_str()), entry.1, entry.2)
            } else {
                let fallback = Self::resolve_uncached(self.pricing, eff_resp, eff_disp, model_enum);
                (Cow::Owned(fallback.0), fallback.1, fallback.2)
            };

        let entry_idx = direct_entry_idx.or_else(|| {
            (!has_specific_qualifier)
                .then(|| {
                    eff_resp
                        .and_then(|resp| self.inferred_response_models.get(resp).copied())
                        .flatten()
                })
                .flatten()
        });
        (model_group, entry_idx)
    }

    /// Resolves the catalog [`ModelPricingRate`] for a single `(response_model, display_name, enum)` tuple.
    fn resolve_rate_for_tuple(
        &self,
        response_model: Option<&str>,
        model_display_name: Option<&str>,
        model_enum: u64,
    ) -> Option<super::pricing::ModelPricingRate> {
        let (_, entry_idx) = self.resolve_entry(response_model, model_display_name, model_enum);
        self.pricing.entry_rate(entry_idx?).cloned()
    }

    fn price_turn(&self, turn: &RawTurn) -> ResolvedTurnPricing {
        self.price_view(turn.pricing_view())
    }

    fn price_view(&self, turn: TurnPricingView<'_>) -> ResolvedTurnPricing {
        let (model_group, resolved_idx) = self.resolve_entry(
            turn.response_model,
            turn.model_display_name,
            turn.model_enum,
        );

        let (pricing_key, cost_usd) = if let Some(usd) = valid_native_cost(turn.native_cost_usd) {
            (Some("native".to_string()), Some(round_usd_6(usd)))
        } else {
            resolved_idx
                .and_then(|idx| {
                    self.pricing.estimate_cost_for_entry(
                        idx,
                        turn.input_tokens,
                        turn.cache_read_tokens,
                        turn.cache_write_tokens,
                        turn.output_tokens,
                    )
                })
                .unzip()
        };

        ResolvedTurnPricing {
            model_group: model_group.into_owned(),
            pricing_key,
            cost_usd,
        }
    }
}

struct SourcedTurn {
    source: UsageSource,
    turn: RawTurn,
}

fn project_sqlite_conversations<'a>(
    conversations: impl IntoIterator<Item = (&'static str, &'a [RawTurn])>,
    tz: &TimeZoneSpec,
    pricing: &PricingCatalog,
) -> (SqliteStats, Vec<UsageEvent>) {
    let mut stats = SqliteStats::default();
    let mut raw_items: Vec<SourcedTurn> = Vec::new();

    for (source, turns) in conversations {
        stats.db_files += 1;
        let usage_source = UsageSource::from_root_label(source);
        for turn in turns {
            raw_items.push(SourcedTurn {
                source: usage_source,
                turn: turn.clone(),
            });
        }
    }

    let merged_turns = deduplicate_turns_by(
        raw_items,
        |i| &i.turn,
        // Enforce deterministic UsageSource priority (Cli > Desktop).
        |existing, incoming| {
            existing.source == UsageSource::Desktop && incoming.source == UsageSource::Cli
        },
        |dst, other| merge_raw_turn(&mut dst.turn, other.turn),
    );
    let pricer = TurnPricer::build(pricing, merged_turns.iter().map(|m| &m.turn));

    let mut speed_samples = Vec::new();
    let mut ttft_samples = Vec::new();
    let mut events = Vec::new();

    for entry in &merged_turns {
        let turn = &entry.turn;
        if let Some(speed) = valid_decode_speed(turn.decode_speed) {
            stats.completed_turns += 1;
            stats.total_output_tokens =
                stats.total_output_tokens.saturating_add(turn.output_tokens);
            speed_samples.push(speed);
        }
        if let Some(ttft) = valid_ttft_secs(turn.ttft_secs) {
            ttft_samples.push(ttft);
        }
        if !turn.has_billable_usage() {
            continue;
        }
        let Some(ts_secs) = turn.ts_secs else {
            continue;
        };

        let total_tokens = turn
            .input_tokens
            .saturating_add(turn.cache_read_tokens)
            .saturating_add(turn.cache_write_tokens)
            .saturating_add(turn.output_tokens);
        let local_day = tz.local_day(ts_secs);
        let resolved = pricer.price_turn(turn);

        events.push(UsageEvent {
            source: entry.source,
            local_day,
            model_group: resolved.model_group,
            pricing_key: resolved.pricing_key,
            input_tokens: turn.input_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_write_tokens: turn.cache_write_tokens,
            output_tokens: turn.output_tokens,
            thinking_tokens: turn.thinking_tokens,
            total_tokens,
            cost_usd: resolved.cost_usd,
            decode_speed: valid_decode_speed(turn.decode_speed),
            ttft_secs: valid_ttft_secs(turn.ttft_secs),
        });
    }

    stats.ttft_samples = ttft_samples.len();
    stats.median_tok_per_sec = compute_median(&speed_samples);
    stats.median_ttft_secs = compute_median(&ttft_samples);
    (stats, events)
}

/// Scans all SQLite conversation DBs across `roots` using an optional explicit per-DB cache path,
/// returning projected usage events, SQLite speed/TTFT stats, retry/error/compaction diagnostics,
/// and per-DB cache hit/miss counts.
pub(crate) fn scan_sqlite_conversations_with_cache(
    roots: &[(&'static str, PathBuf)],
    tz: &TimeZoneSpec,
    pricing: &PricingCatalog,
    cache_path: Option<&Path>,
) -> GlobalScanResult {
    let targets = discover_sqlite_db_targets(roots);
    let (scanned, cache_hits, cache_misses) = scan_sqlite_targets_with_cache(&targets, cache_path);
    let mut diagnostics = ScanDiagnostics::default();
    for (_, data) in &scanned {
        diagnostics.merge(&data.diagnostics);
    }
    let (sqlite, events) = project_sqlite_conversations(
        scanned
            .iter()
            .map(|(source, data)| (*source, data.turns.as_slice())),
        tz,
        pricing,
    );
    GlobalScanResult {
        sqlite,
        events,
        diagnostics,
        cache_hits,
        cache_misses,
    }
}

/// Walks descendant conversation IDs in memory (BFS, depth <= 8, cycle-safe) from
/// `(child_lower, parent_lower)` edges, returning deterministically sorted lowercase UUIDs.
pub(super) fn bfs_descendant_ids<'a>(
    edges: impl IntoIterator<Item = (&'a str, &'a str)>,
    root_id: &str,
) -> Vec<String> {
    let root_lower = root_id.to_ascii_lowercase();
    let mut children_by_parent: HashMap<&'a str, Vec<&'a str>> = HashMap::new();
    for (child, parent) in edges {
        children_by_parent.entry(parent).or_default().push(child);
    }
    let mut seen: HashSet<&str> = HashSet::from([root_lower.as_str()]);
    let mut frontier: Vec<(&str, usize)> = vec![(root_lower.as_str(), 0)];
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < frontier.len() {
        let (cur, depth) = frontier[idx];
        idx += 1;
        if depth >= 8 {
            continue;
        }
        if let Some(children) = children_by_parent.get(cur) {
            for &child in children {
                if seen.insert(child) {
                    out.push(child.to_string());
                    frontier.push((child, depth + 1));
                }
            }
        }
    }
    out.sort();
    out
}

/// Deduplicates tagged turns across parent + descendant DBs via Union-Find, preferring
/// parent (`is_subagent == false`) attribution when the same turn appears in both.
pub(super) fn deduplicate_parent_priority_turns<T, U: TurnIdentities>(
    items: Vec<T>,
    turn_ref: impl Fn(&T) -> &U,
    is_sub: impl Fn(&T) -> bool,
    merge_into: impl FnMut(&mut T, T),
) -> Vec<T> {
    deduplicate_turns_by(
        items,
        turn_ref,
        |existing, incoming| is_sub(existing) && !is_sub(incoming),
        merge_into,
    )
}

#[cfg(test)]
mod tests;
