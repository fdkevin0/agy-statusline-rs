//! Sharded per-conversation incremental SQLite cost cache (`cost_<uuid>.json`) and bounded
//! hot-path [`ScanBudget`] executor.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::{
    db_file_fingerprint, display_name_rank, extract_sqlite_db_turns,
    resolve_descendant_conversation_ids, response_model_rank, valid_native_cost, DbFileFingerprint,
    RawTurn, TurnPricer, TurnPricingView, UnionFind,
};
use crate::agy::db::{inspect_ready_sqlite_db, is_valid_uuid, read_db_with_seqlock};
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
    fn allows(self, dbs_scanned: usize) -> bool {
        match self {
            Self::Unlimited => true,
            Self::Deadline(deadline) => Instant::now() < deadline,
            Self::MaxDbs(limit) => dbs_scanned < limit,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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

/// Inline `Copy` representation of cost-relevant turn fields (zero per-turn heap allocations).
/// Model strings are interned in [`ConvCostShard::strings`]; per-turn UUID identities are hashed
/// to non-zero 64-bit FNV-1a tags (`0` = absent).
#[derive(Debug, Clone, Copy, PartialEq)]
struct CostTurn {
    model_enum: u64,
    resp_idx: Option<u32>,
    disp_idx: Option<u32>,
    input_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    output_tokens: u64,
    native_cost_usd: Option<f64>,
    id_11: u64,
    id_12: u64,
    id_7: u64,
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

    fn re_intern(&self, src: &[String], dst: &mut StringInterner) -> Self {
        let map_id = |id: Option<u32>, dst: &mut StringInterner| {
            id.and_then(|idx| src.get(idx as usize))
                .map(|s| dst.intern(s))
        };
        Self {
            resp_idx: map_id(self.resp_idx, dst),
            disp_idx: map_id(self.disp_idx, dst),
            ..*self
        }
    }

    fn has_billable_usage(&self) -> bool {
        self.input_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
            || self.output_tokens > 0
            || self.native_cost_usd.is_some()
    }

    fn model_tuple(&self) -> (Option<u32>, Option<u32>, u64) {
        (self.resp_idx, self.disp_idx, self.model_enum)
    }
}

fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut out = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *bytes.get(*pos)?;
        *pos += 1;
        out |= u64::from(b & 0x7f).checked_shl(shift)?;
        if (b & 0x80) == 0 {
            return Some(out);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_ENC[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_ENC[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_ENC[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(B64_ENC[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

const B64_DEC: [u8; 256] = {
    let mut lut = [0xffu8; 256];
    let mut i = 0usize;
    while i < 64 {
        lut[B64_ENC[i] as usize] = i as u8;
        i += 1;
    }
    lut
};

fn b64_decode_into(input: &str, out: &mut Vec<u8>) -> bool {
    let raw = input.as_bytes();
    let rem = raw.len() % 4;
    if rem == 1 {
        return false;
    }
    out.clear();
    out.reserve((raw.len() / 4) * 3 + rem.saturating_sub(1));
    let (chunks, tail) = raw.as_chunks::<4>();
    for c in chunks {
        let a = B64_DEC[c[0] as usize];
        let b = B64_DEC[c[1] as usize];
        let d = B64_DEC[c[2] as usize];
        let e = B64_DEC[c[3] as usize];
        if (a | b | d | e) & 0x80 != 0 {
            return false;
        }
        let v = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(d) << 6) | u32::from(e);
        out.push((v >> 16) as u8);
        out.push((v >> 8) as u8);
        out.push(v as u8);
    }
    if tail.len() == 2 {
        let a = B64_DEC[tail[0] as usize];
        let b = B64_DEC[tail[1] as usize];
        if (a | b) & 0x80 != 0 {
            return false;
        }
        let v = (u32::from(a) << 18) | (u32::from(b) << 12);
        out.push((v >> 16) as u8);
    } else if tail.len() == 3 {
        let a = B64_DEC[tail[0] as usize];
        let b = B64_DEC[tail[1] as usize];
        let d = B64_DEC[tail[2] as usize];
        if (a | b | d) & 0x80 != 0 {
            return false;
        }
        let v = (u32::from(a) << 18) | (u32::from(b) << 12) | (u32::from(d) << 6);
        out.push((v >> 16) as u8);
        out.push((v >> 8) as u8);
    }
    true
}

fn encode_cost_turns(turns: &[CostTurn]) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let mut raw = Vec::with_capacity(turns.len() * 24);
    push_varint(&mut raw, turns.len() as u64);
    for t in turns {
        let id_mode: u8 = if t.id_11 == 0 && t.id_12 == 0 && t.id_7 == 0 {
            0
        } else if t.id_11 != 0 && t.id_11 == t.id_12 && t.id_11 == t.id_7 {
            1
        } else {
            2
        };
        let mut flags = id_mode << 6;
        if t.model_enum != 0 {
            flags |= 1 << 0;
        }
        if t.resp_idx.is_some() {
            flags |= 1 << 1;
        }
        if t.disp_idx.is_some() {
            flags |= 1 << 2;
        }
        if t.cache_read_tokens != 0 {
            flags |= 1 << 3;
        }
        if t.cache_write_tokens != 0 {
            flags |= 1 << 4;
        }
        if t.native_cost_usd.is_some() {
            flags |= 1 << 5;
        }
        raw.push(flags);
        if t.model_enum != 0 {
            push_varint(&mut raw, t.model_enum);
        }
        if let Some(r) = t.resp_idx {
            push_varint(&mut raw, u64::from(r));
        }
        if let Some(d) = t.disp_idx {
            push_varint(&mut raw, u64::from(d));
        }
        push_varint(&mut raw, t.input_tokens);
        if t.cache_read_tokens != 0 {
            push_varint(&mut raw, t.cache_read_tokens);
        }
        if t.cache_write_tokens != 0 {
            push_varint(&mut raw, t.cache_write_tokens);
        }
        push_varint(&mut raw, t.output_tokens);
        if let Some(nc) = t.native_cost_usd {
            raw.extend_from_slice(&nc.to_le_bytes());
        }
        match id_mode {
            1 => raw.extend_from_slice(&t.id_11.to_le_bytes()),
            2 => {
                raw.extend_from_slice(&t.id_11.to_le_bytes());
                raw.extend_from_slice(&t.id_12.to_le_bytes());
                raw.extend_from_slice(&t.id_7.to_le_bytes());
            }
            _ => {}
        }
    }
    b64_encode(&raw)
}

fn decode_cost_turns_into(
    encoded: &str,
    is_sub: bool,
    raw_buf: &mut Vec<u8>,
    out: &mut Vec<(bool, CostTurn)>,
    all_ids_uniform: &mut bool,
) -> bool {
    if encoded.is_empty() {
        return true;
    }
    if !b64_decode_into(encoded, raw_buf) {
        return false;
    }
    let raw = raw_buf.as_slice();
    let mut pos = 0usize;
    let Some(count_u64) = read_varint(raw, &mut pos) else {
        return false;
    };
    let Ok(count) = usize::try_from(count_u64) else {
        return false;
    };
    out.reserve(count);
    for _ in 0..count {
        let Some(&flags) = raw.get(pos) else {
            return false;
        };
        pos += 1;
        let model_enum = if (flags & (1 << 0)) != 0 {
            let Some(v) = read_varint(raw, &mut pos) else {
                return false;
            };
            v
        } else {
            0
        };
        let resp_idx = if (flags & (1 << 1)) != 0 {
            let Some(v) = read_varint(raw, &mut pos) else {
                return false;
            };
            u32::try_from(v).ok()
        } else {
            None
        };
        let disp_idx = if (flags & (1 << 2)) != 0 {
            let Some(v) = read_varint(raw, &mut pos) else {
                return false;
            };
            u32::try_from(v).ok()
        } else {
            None
        };
        let Some(input_tokens) = read_varint(raw, &mut pos) else {
            return false;
        };
        let cache_read_tokens = if (flags & (1 << 3)) != 0 {
            let Some(v) = read_varint(raw, &mut pos) else {
                return false;
            };
            v
        } else {
            0
        };
        let cache_write_tokens = if (flags & (1 << 4)) != 0 {
            let Some(v) = read_varint(raw, &mut pos) else {
                return false;
            };
            v
        } else {
            0
        };
        let Some(output_tokens) = read_varint(raw, &mut pos) else {
            return false;
        };
        let native_cost_usd = if (flags & (1 << 5)) != 0 {
            let Some(slice) = raw.get(pos..pos + 8) else {
                return false;
            };
            pos += 8;
            Some(f64::from_le_bytes(slice.try_into().unwrap()))
        } else {
            None
        };
        let (id_11, id_12, id_7) = match flags >> 6 {
            0 => (0, 0, 0),
            1 => {
                let Some(slice) = raw.get(pos..pos + 8) else {
                    return false;
                };
                pos += 8;
                let h = u64::from_le_bytes(slice.try_into().unwrap());
                (h, h, h)
            }
            2 => {
                *all_ids_uniform = false;
                let Some(slice) = raw.get(pos..pos + 24) else {
                    return false;
                };
                pos += 24;
                (
                    u64::from_le_bytes(slice[0..8].try_into().unwrap()),
                    u64::from_le_bytes(slice[8..16].try_into().unwrap()),
                    u64::from_le_bytes(slice[16..24].try_into().unwrap()),
                )
            }
            _ => return false,
        };
        out.push((
            is_sub,
            CostTurn {
                model_enum,
                resp_idx,
                disp_idx,
                input_tokens,
                cache_read_tokens,
                cache_write_tokens,
                output_tokens,
                native_cost_usd,
                id_11,
                id_12,
                id_7,
            },
        ));
    }
    pos == raw.len()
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CachedDbTurns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fp: Option<DbFileFingerprint>,
    /// Base64-encoded packed LEB128 stream of [`CostTurn`]s; unchanged DBs are carried
    /// verbatim across incremental updates without re-encoding.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    t: String,
}

/// Sharded per-conversation incremental cost cache persisted in `cost_<uuid>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ConvCostShard {
    schema_version: u32,
    cli_dir: String,
    conversation_id: String,
    complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conv_dir_mtime: Option<(i64, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summaries_fp: Option<DbFileFingerprint>,
    #[serde(default)]
    topology_checked_at: u64,
    pricing_fp: PricingFileFingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cost: Option<ConversationCost>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    strings: Vec<String>,
    /// Subset of `models_dev_pricing.json` entries matched by this conversation's turns under `pricing_fp`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    resolved_models: BTreeMap<String, ModelPricingRate>,
    /// Distinct `(resp_idx, disp_idx, model_enum)` tuples already resolved against `pricing_fp`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    known_models: Vec<(Option<u32>, Option<u32>, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<CachedDbTurns>,
    /// Discovered descendant IDs mapped to `Some(CachedDbTurns)` once scanned, or `None` while
    /// awaiting a subsequent [`ScanBudget`] tick.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    descendants: BTreeMap<String, Option<CachedDbTurns>>,
}

/// Pre-validated shard and dirty-descendant subset carried from a cache miss into incremental rescan.
pub(crate) struct CostCacheMiss {
    pub(crate) shard: Box<ConvCostShard>,
    /// When `true`, `lookup_cached_conversation_cost` already `lstat`-verified every descendant
    /// in `shard.descendants`; only entries in `dirty_descendants` need re-scanning when topology is reused.
    descendants_verified: bool,
    dirty_descendants: Vec<(String, Option<DbFileFingerprint>)>,
}

/// Result of a fast `lstat`-only lookup in `cost_<uuid>.json`.
pub(crate) enum CostCacheLookup {
    /// Complete, valid cache hit (zero SQLite opens and zero pricing JSON parsing required).
    Hit(Option<ConversationCost>),
    /// Cache miss (or incomplete shard); carries any already-parsed shard and stat'd fingerprints
    /// so incremental rescan avoids reading `cost_<uuid>.json` or re-statting DBs twice.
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
    format!("cost_{conv_id_lower}.json")
}

fn is_cost_shard_filename(name: &str) -> bool {
    name.len() == 46
        && name.starts_with("cost_")
        && name.ends_with(".json")
        && is_valid_uuid(&name[5..41])
}

fn cli_dir_key(cli_dir: &Path) -> String {
    cli_dir.to_string_lossy().into_owned()
}

fn conversation_db_path_in_dir(conv_dir: &Path, conversation_id: &str) -> Option<PathBuf> {
    if !is_valid_uuid(conversation_id) {
        return None;
    }
    let exact = conv_dir.join(format!("{conversation_id}.db"));
    if exact.exists() {
        return Some(exact);
    }
    let lower = conversation_id.to_ascii_lowercase();
    if lower != conversation_id {
        let candidate = conv_dir.join(format!("{lower}.db"));
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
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

fn should_skip_topology_recheck(
    shard: &ConvCostShard,
    conv_dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
    now_unix_secs: u64,
    payload_total_subagents: usize,
) -> bool {
    // Never skip when `conversation_summaries.db` appeared or disappeared.
    if shard.summaries_fp.is_some() != summaries_fp.is_some() {
        return false;
    }
    if conv_dir_mtime != shard.conv_dir_mtime {
        return false;
    }
    fp_opt_matches_stat(shard.summaries_fp, summaries_fp)
        || now_unix_secs.saturating_sub(shard.topology_checked_at) < TOPOLOGY_RECHECK_INTERVAL_SECS
        || shard.descendants.len() >= payload_total_subagents
}

fn read_cost_shard(cache_dir: &Path, cli_dir: &Path, conv_id_lower: &str) -> Option<ConvCostShard> {
    let path = cache_dir.join(shard_filename(conv_id_lower));
    let (bytes, _) = read_bounded_regular_file(&path, MAX_CONV_COST_SHARD_BYTES).ok()?;
    let parsed = serde_json::from_slice::<ConvCostShard>(&bytes).ok()?;
    if parsed.schema_version != CONV_COST_SHARD_SCHEMA_VERSION
        || parsed.cli_dir != cli_dir_key(cli_dir)
        || parsed.conversation_id != conv_id_lower
    {
        return None;
    }
    Some(parsed)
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
    let mut scratch = Vec::new();
    let mut raw_buf = Vec::new();
    let mut uniform_unused = true;
    if let Some(parent) = shard.parent.as_mut() {
        scratch.clear();
        if decode_cost_turns_into(
            &parent.t,
            false,
            &mut raw_buf,
            &mut scratch,
            &mut uniform_unused,
        ) {
            let re: Vec<CostTurn> = scratch
                .iter()
                .map(|(_, t)| t.re_intern(&old_strings, &mut next_interner))
                .collect();
            parent.t = encode_cost_turns(&re);
        }
    }
    for cached in shard.descendants.values_mut().flatten() {
        scratch.clear();
        if decode_cost_turns_into(
            &cached.t,
            true,
            &mut raw_buf,
            &mut scratch,
            &mut uniform_unused,
        ) {
            let re: Vec<CostTurn> = scratch
                .iter()
                .map(|(_, t)| t.re_intern(&old_strings, &mut next_interner))
                .collect();
            cached.t = encode_cost_turns(&re);
        }
    }
    if !shard.known_models.is_empty() {
        let mut remapped = BTreeSet::new();
        for &(r, d, m) in &shard.known_models {
            let nr = r
                .and_then(|idx| old_strings.get(idx as usize))
                .map(|s| next_interner.intern(s));
            let nd = d
                .and_then(|idx| old_strings.get(idx as usize))
                .map(|s| next_interner.intern(s));
            remapped.insert((nr, nd, m));
        }
        shard.known_models = remapped.into_iter().collect();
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
    let Ok(bytes) = serde_json::to_vec(shard) else {
        return;
    };
    if bytes.len() as u64 > MAX_CONV_COST_SHARD_BYTES {
        return;
    }
    if atomic_write_cache(&cache_path, &bytes).is_ok() && prune_on_write {
        prune_excess_cost_shards(cache_dir, &file_name, max_shards);
    }
}

/// Fast `lstat`-only lookup in `cost_<uuid>.json` before parsing `models_dev_pricing.json`
/// or opening any SQLite DB for cost scanning.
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
    let Some(shard) = read_cost_shard(cache_dir, cli_dir, &conv_id_lower) else {
        return CostCacheLookup::Miss(None);
    };

    let unverified_miss = |shard: ConvCostShard| {
        CostCacheLookup::Miss(Some(CostCacheMiss {
            shard: Box::new(shard),
            descendants_verified: false,
            dirty_descendants: Vec::new(),
        }))
    };

    if !shard.complete || shard.pricing_fp != pricing_fp || !is_valid_cost(shard.cost) {
        return unverified_miss(shard);
    }

    let conv_dir = cli_dir.join("conversations");
    let conv_dir_meta = fs::symlink_metadata(&conv_dir)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
    let conv_dir_mtime = conv_dir_meta.as_ref().map(modified_timestamp);

    let parent_fp = conv_dir_meta.as_ref().and_then(|_| {
        db_file_fingerprint(&conv_dir.join(format!("{conversation_id}.db"))).or_else(|| {
            (conv_id_lower != conversation_id)
                .then(|| db_fingerprint_in_conv_dir(&conv_dir, &conv_id_lower))
                .flatten()
        })
    });
    let parent_matches = shard
        .parent
        .as_ref()
        .is_some_and(|p| fp_opt_matches_stat(p.fp, parent_fp));
    if !parent_matches {
        return unverified_miss(shard);
    }

    let summaries_fp = summaries_db_fingerprint(cli_dir);
    if !should_skip_topology_recheck(
        &shard,
        conv_dir_mtime,
        summaries_fp,
        now_unix_secs,
        payload_total_subagents,
    ) {
        return unverified_miss(shard);
    }

    // Zero allocations on warm cache hit; only record actually dirty descendants on miss.
    let mut dirty_descendants: Vec<(String, Option<DbFileFingerprint>)> = Vec::new();
    for (desc_id, cached_opt) in &shard.descendants {
        let cur_fp = conv_dir_meta
            .as_ref()
            .and_then(|_| db_fingerprint_in_conv_dir(&conv_dir, desc_id));
        let matches = cached_opt
            .as_ref()
            .is_some_and(|cached| fp_opt_matches_stat(cached.fp, cur_fp));
        if !matches {
            dirty_descendants.push((desc_id.clone(), cur_fp));
        }
    }
    if !dirty_descendants.is_empty() {
        return CostCacheLookup::Miss(Some(CostCacheMiss {
            shard: Box::new(shard),
            descendants_verified: true,
            dirty_descendants,
        }));
    }

    CostCacheLookup::Hit(shard.cost)
}

fn decode_all_tagged_turns(
    parent: Option<&CachedDbTurns>,
    descendants: &BTreeMap<String, Option<CachedDbTurns>>,
) -> Option<(Vec<(bool, CostTurn)>, bool)> {
    let mut total_b64_bytes = parent.map_or(0, |p| p.t.len());
    for cached in descendants.values().flatten() {
        total_b64_bytes = total_b64_bytes.saturating_add(cached.t.len());
    }
    let mut tagged = Vec::with_capacity(total_b64_bytes / 24);
    let mut raw_buf = Vec::new();
    let mut all_ids_uniform = true;
    if let Some(p) = parent {
        if !decode_cost_turns_into(&p.t, false, &mut raw_buf, &mut tagged, &mut all_ids_uniform) {
            return None;
        }
    }
    for cached in descendants.values().flatten() {
        if !decode_cost_turns_into(
            &cached.t,
            true,
            &mut raw_buf,
            &mut tagged,
            &mut all_ids_uniform,
        ) {
            return None;
        }
    }
    Some((tagged, all_ids_uniform))
}

fn compute_conversation_cost_from_tagged(
    tagged: Vec<(bool, CostTurn)>,
    all_ids_uniform: bool,
    distinct_tuples: &[(Option<u32>, Option<u32>, u64)],
    strings: &[String],
    pricing: &PricingCatalog,
) -> (Option<ConversationCost>, BTreeMap<String, ModelPricingRate>) {
    if tagged.is_empty() {
        return (None, BTreeMap::new());
    }

    // Cross-DB Union-Find deduplication directly on pre-hashed 64-bit IDs; lazily allocate
    // UnionFind only if an actual cross-DB duplicate hash is encountered.
    let mut uf: Option<UnionFind> = None;
    if all_ids_uniform {
        let mut key_owner =
            FastIdMap::with_capacity_and_hasher(tagged.len(), BuildHasherDefault::default());
        for (idx, (_, turn)) in tagged.iter().enumerate() {
            let hash = turn.id_11;
            if hash == 0 {
                continue;
            }
            if let Some(&prev) = key_owner.get(&hash) {
                uf.get_or_insert_with(|| UnionFind::new(tagged.len()))
                    .union(prev, idx);
            } else {
                key_owner.insert(hash, idx);
            }
        }
    } else {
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
    }

    let (deduped, eff_tuples_owned) = match uf {
        None => (tagged, None),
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
            let merged_tuples = collect_distinct_model_tuples(&out);
            (out, Some(merged_tuples))
        }
    };
    let eff_tuples = eff_tuples_owned.as_deref().unwrap_or(distinct_tuples);

    // Build TurnPricer over only the distinct model tuples (typically 2-5 entries) and pre-resolve
    // each tuple's catalog entry index once so per-turn pricing does zero allocations/HashMap probes.
    let get_str =
        |id: Option<u32>| id.and_then(|idx| strings.get(idx as usize).map(String::as_str));
    let pricer = TurnPricer::build_from_views(
        pricing,
        eff_tuples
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
    let matched_rates = pricer.collect_matched_rates();
    let tuple_entry_idx: Vec<(ModelTuple, Option<usize>)> = eff_tuples
        .iter()
        .map(|&tuple| {
            let idx =
                pricer.resolve_entry_idx_for_tuple(get_str(tuple.0), get_str(tuple.1), tuple.2);
            (tuple, idx)
        })
        .collect();

    let mut parent_usd = 0.0_f64;
    let mut parent_priced = 0_u64;
    let mut parent_unpriced = 0_u64;
    let mut sub_usd = 0.0_f64;
    let mut sub_priced = 0_u64;
    let mut sub_unpriced = 0_u64;
    let mut last_tuple: Option<(ModelTuple, Option<usize>)> = None;

    for (is_sub, turn) in &deduped {
        if !turn.has_billable_usage() {
            continue;
        }
        let cost_usd = if let Some(native) = valid_native_cost(turn.native_cost_usd) {
            Some(round_usd_6(native))
        } else {
            let tuple = turn.model_tuple();
            let entry_idx = match last_tuple {
                Some((cached_tuple, cached_idx)) if cached_tuple == tuple => cached_idx,
                _ => {
                    let found = tuple_entry_idx
                        .binary_search_by_key(&tuple, |(k, _)| *k)
                        .ok()
                        .and_then(|pos| tuple_entry_idx[pos].1);
                    last_tuple = Some((tuple, found));
                    found
                }
            };
            entry_idx.and_then(|idx| {
                pricing.estimate_cost_usd_for_entry(
                    idx,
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
    let cost = (total_priced > 0 || total_unpriced > 0).then(|| ConversationCost {
        usd: (total_priced > 0 && total_usd.is_finite()).then(|| round_usd_6(total_usd)),
        subagent_usd: (sub_priced > 0 && sub_usd.is_finite()).then(|| round_usd_6(sub_usd)),
        unpriced_turns: total_unpriced,
    });
    (cost, matched_rates)
}

fn collect_distinct_model_tuples(
    tagged: &[(bool, CostTurn)],
) -> Vec<(Option<u32>, Option<u32>, u64)> {
    let mut set = BTreeSet::new();
    for (_, t) in tagged {
        set.insert(t.model_tuple());
    }
    set.into_iter().collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn estimate_conversation_cost_detailed<'a>(
    cli_dir: &Path,
    conversation_id: &str,
    resolve_pricing: impl FnOnce() -> Cow<'a, PricingCatalog>,
    parent_conn: Option<&rusqlite::Connection>,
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
        Some(m) => (Some(*m.shard), m.descendants_verified, m.dirty_descendants),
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
                Some((shard.pricing_fp, shard.resolved_models, shard.known_models)),
            ),
            None => (StringInterner::default(), None, BTreeMap::new(), None, None),
        };

    let mut dbs_scanned = 0usize;
    let mut budget_exhausted = false;

    // Step 1: Validate or scan parent DB.
    let conv_dir = cli_dir.join("conversations");
    let conv_dir_meta = fs::symlink_metadata(&conv_dir)
        .ok()
        .filter(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
    let conv_dir_mtime = conv_dir_meta.as_ref().map(modified_timestamp);
    let parent_db_path = conv_dir_meta
        .as_ref()
        .and_then(|_| conversation_db_path_in_dir(&conv_dir, conversation_id));
    let parent_stat_fp = parent_db_path.as_deref().and_then(db_file_fingerprint);
    let parent_cached_ok = parent_cache
        .as_ref()
        .is_some_and(|p| fp_opt_matches_stat(p.fp, parent_stat_fp));

    if !parent_cached_ok {
        match parent_db_path.as_deref() {
            None => {
                parent_cache = Some(CachedDbTurns {
                    fp: None,
                    t: String::new(),
                });
            }
            Some(db_path) => {
                if !budget.allows(dbs_scanned) {
                    budget_exhausted = true;
                } else {
                    stats.parent_opened = true;
                    dbs_scanned += 1;
                    let scanned = if let Some(conn) = parent_conn {
                        let before = inspect_ready_sqlite_db(db_path);
                        let turns = extract_sqlite_db_turns(conn, None, Some(conversation_id));
                        let after = inspect_ready_sqlite_db(db_path);
                        let verified_fp = before.zip(after).and_then(|(b, a)| {
                            (b.fingerprint == a.fingerprint).then_some(b.fingerprint)
                        });
                        turns.map(|t| (t, verified_fp))
                    } else {
                        read_db_with_seqlock(db_path, |conn| {
                            extract_sqlite_db_turns(conn, None, Some(conversation_id))
                        })
                    };
                    match scanned {
                        Some((raw_turns, verified_fp)) => {
                            let turns: Vec<CostTurn> = raw_turns
                                .iter()
                                .map(|t| CostTurn::from_raw(t, &mut interner))
                                .collect();
                            parent_cache = Some(CachedDbTurns {
                                fp: verified_fp,
                                t: encode_cost_turns(&turns),
                            });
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

    let (eff_conv_dir_mtime, eff_summaries_fp, eff_topology_checked_at) = if reuse_topology {
        let (prev_dir_mtime, prev_sum_fp, prev_checked) = prev_meta.unwrap();
        (prev_dir_mtime, prev_sum_fp, prev_checked)
    } else {
        stats.summaries_opened = true;
        let discovered = resolve_descendant_conversation_ids(cli_dir, conversation_id);
        let discovered_set: HashSet<&str> = discovered.iter().map(String::as_str).collect();
        descendants.retain(|k, _| discovered_set.contains(k.as_str()));
        for id in discovered {
            descendants.entry(id).or_insert(None);
        }
        (conv_dir_mtime, summaries_stat_fp, now_unix_secs)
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
                            .is_some_and(|cached| fp_opt_matches_stat(cached.fp, cur_stat_fp));
                        (!already_fresh).then(|| (desc_id.clone(), cur_stat_fp))
                    })
                    .collect()
            };
        for (desc_id, cur_stat_fp) in candidates {
            if cur_stat_fp.is_none() {
                descendants.insert(
                    desc_id,
                    Some(CachedDbTurns {
                        fp: None,
                        t: String::new(),
                    }),
                );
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
                Some((raw_turns, verified_fp)) => {
                    let turns: Vec<CostTurn> = raw_turns
                        .iter()
                        .map(|t| CostTurn::from_raw(t, &mut interner))
                        .collect();
                    descendants.insert(
                        desc_id,
                        Some(CachedDbTurns {
                            fp: verified_fp,
                            t: encode_cost_turns(&turns),
                        }),
                    );
                }
                None => {
                    descendants.insert(
                        desc_id,
                        Some(CachedDbTurns {
                            fp: None,
                            t: String::new(),
                        }),
                    );
                }
            }
        }
    }

    let complete =
        !budget_exhausted && parent_cache.is_some() && descendants.values().all(Option::is_some);
    stats.complete = complete;

    if !complete {
        if let Some((cache_dir, pricing_fp)) = cache_target {
            let (resolved_models, known_models) = match prev_pricing_state {
                Some((prev_fp, models, known)) if prev_fp == pricing_fp => (models, known),
                _ => (BTreeMap::new(), Vec::new()),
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
                resolved_models,
                known_models,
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

    let Some((tagged, all_ids_uniform)) =
        decode_all_tagged_turns(parent_cache.as_ref(), &descendants)
    else {
        return (None, stats);
    };
    let distinct_tuples = collect_distinct_model_tuples(&tagged);
    let can_reuse_subset_pricing = cache_target.is_some()
        && prev_pricing_state
            .as_ref()
            .is_some_and(|(prev_fp, _, prev_known)| {
                cache_target.is_some_and(|(_, cur_fp)| *prev_fp == cur_fp)
                    && !prev_known.is_empty()
                    && distinct_tuples
                        .iter()
                        .all(|t| prev_known.binary_search(t).is_ok())
            });

    let (cost, resolved_models) = if can_reuse_subset_pricing {
        let (_, prev_models, _) = prev_pricing_state.unwrap();
        let mini_catalog = PricingCatalog::from_models(prev_models.clone());
        let (cost, _) = compute_conversation_cost_from_tagged(
            tagged,
            all_ids_uniform,
            &distinct_tuples,
            &interner.strings,
            &mini_catalog,
        );
        (cost, prev_models)
    } else {
        let pricing = resolve_pricing();
        compute_conversation_cost_from_tagged(
            tagged,
            all_ids_uniform,
            &distinct_tuples,
            &interner.strings,
            pricing.as_ref(),
        )
    };

    if let Some((cache_dir, pricing_fp)) = cache_target {
        let mut completed = ConvCostShard {
            schema_version: CONV_COST_SHARD_SCHEMA_VERSION,
            cli_dir: cli_dir_key(cli_dir),
            conversation_id: conv_id_lower,
            complete: true,
            conv_dir_mtime: eff_conv_dir_mtime,
            summaries_fp: eff_summaries_fp,
            topology_checked_at: eff_topology_checked_at,
            pricing_fp,
            cost,
            strings: interner.strings,
            resolved_models,
            known_models: distinct_tuples,
            parent: parent_cache,
            descendants,
        };
        write_cost_shard_with_limit(
            cache_dir,
            &mut completed,
            is_new_shard,
            CONV_COST_MAX_SHARDS,
        );
    }

    (cost, stats)
}

/// Estimates the subtotal for priced usage in a SQLite conversation and any descendant subagents,
/// incrementally reusing cached per-DB turns under `budget` and persisting progress to
/// `cost_<uuid>.json`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn estimate_conversation_cost_usd_with_parent_conn<'a>(
    cli_dir: &Path,
    conversation_id: &str,
    resolve_pricing: impl FnOnce() -> Cow<'a, PricingCatalog>,
    parent_conn: Option<&rusqlite::Connection>,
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
        parent_conn,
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
    estimate_conversation_cost_usd_with_parent_conn(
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
            resolved_models: BTreeMap::new(),
            known_models: Vec::new(),
            parent: Some(CachedDbTurns {
                fp: None,
                t: String::new(),
            }),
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
}
