//! Persistent per-DB raw unpriced scan cache (`stats_scan_cache.pb`) for global `stats`.
//!
//! Caches per-DB extracted [`ScannedDbData`] (pre-[`super::TurnPricer`] raw turns and
//! retry/error/compaction diagnostics) keyed by canonical DB path and [`DbFileFingerprint`]
//! in a compact `prost` protobuf envelope with interned model strings. Unchanged databases
//! skip `sqlite3_open` and protobuf decoding entirely while dynamic timezone and pricing
//! catalog projection still run fresh in memory.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::Path;

use prost::Message as _;

use super::{
    DbFileFingerprint, PbDbFingerprint, RawTurn, ScanDiagnostics, ScannedDbData, StringInterner,
};
use crate::sys::fs::{
    atomic_write_cache_preserving_mode, is_safe_cache_target, read_bounded_regular_file,
};

pub(crate) const STATS_SCAN_CACHE_FILE: &str = "stats_scan_cache.pb";
const LEGACY_STATS_SCAN_CACHE_JSON: &str = "stats_scan_cache.json";
const STATS_SCAN_CACHE_SCHEMA_VERSION: u32 = 1;
const MAX_STATS_SCAN_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_STATS_SCAN_CACHE_ENTRIES: usize = 10_000;

/// One cached database scan snapshot guarded by its file + WAL fingerprint.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct CachedDbEntry {
    pub(super) fingerprint: DbFileFingerprint,
    pub(super) data: ScannedDbData,
}

#[derive(Clone, prost::Message)]
struct PbRawTurn {
    #[prost(int64, optional, tag = "1")]
    ts_secs: Option<i64>,
    #[prost(uint32, tag = "2")]
    ts_quality: u32,
    #[prost(uint64, tag = "3")]
    model_enum: u64,
    #[prost(uint32, optional, tag = "4")]
    resp_idx: Option<u32>,
    #[prost(uint32, optional, tag = "5")]
    disp_idx: Option<u32>,
    #[prost(uint64, tag = "6")]
    input_tokens: u64,
    #[prost(uint64, tag = "7")]
    cache_read_tokens: u64,
    #[prost(uint64, tag = "8")]
    cache_write_tokens: u64,
    #[prost(uint64, tag = "9")]
    output_tokens: u64,
    #[prost(uint64, tag = "10")]
    thinking_tokens: u64,
    #[prost(double, optional, tag = "11")]
    native_cost_usd: Option<f64>,
    #[prost(double, optional, tag = "12")]
    decode_speed: Option<f64>,
    #[prost(double, optional, tag = "13")]
    ttft_secs: Option<f64>,
    #[prost(string, tag = "14")]
    response_id: String,
    #[prost(string, tag = "15")]
    message_id: String,
    #[prost(string, tag = "16")]
    request_id: String,
}

impl PbRawTurn {
    fn from_domain(turn: &RawTurn, interner: &mut StringInterner) -> Self {
        Self {
            ts_secs: turn.ts_secs,
            ts_quality: u32::from(turn.ts_quality),
            model_enum: turn.model_enum,
            resp_idx: interner.intern_opt(turn.response_model.as_deref()),
            disp_idx: interner.intern_opt(turn.model_display_name.as_deref()),
            input_tokens: turn.input_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_write_tokens: turn.cache_write_tokens,
            output_tokens: turn.output_tokens,
            thinking_tokens: turn.thinking_tokens,
            native_cost_usd: turn.native_cost_usd,
            decode_speed: turn.decode_speed,
            ttft_secs: turn.ttft_secs,
            response_id: turn.response_id.clone().unwrap_or_default(),
            message_id: turn.message_id.clone().unwrap_or_default(),
            request_id: turn.request_id.clone().unwrap_or_default(),
        }
    }

    fn into_domain(self, strings: &[String]) -> Option<RawTurn> {
        let resolve = |idx_opt: Option<u32>| -> Option<Option<String>> {
            match idx_opt {
                None => Some(None),
                Some(idx) => strings.get(idx as usize).cloned().map(Some),
            }
        };
        let non_empty = |s: String| (!s.is_empty()).then_some(s);
        Some(RawTurn {
            ts_secs: self.ts_secs,
            ts_quality: u8::try_from(self.ts_quality).ok()?,
            model_enum: self.model_enum,
            response_model: resolve(self.resp_idx)?,
            model_display_name: resolve(self.disp_idx)?,
            input_tokens: self.input_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            output_tokens: self.output_tokens,
            thinking_tokens: self.thinking_tokens,
            native_cost_usd: self.native_cost_usd,
            decode_speed: self.decode_speed,
            ttft_secs: self.ttft_secs,
            response_id: non_empty(self.response_id),
            message_id: non_empty(self.message_id),
            request_id: non_empty(self.request_id),
        })
    }
}

#[derive(Clone, Copy, prost::Message)]
struct PbScanDiagnostics {
    #[prost(uint64, tag = "1")]
    retry_count: u64,
    #[prost(uint64, tag = "2")]
    retries_429: u64,
    #[prost(uint64, tag = "3")]
    retries_503: u64,
    #[prost(uint64, tag = "4")]
    retries_5xx: u64,
    #[prost(uint64, tag = "5")]
    retries_timeout: u64,
    #[prost(uint64, tag = "6")]
    retries_other: u64,
    #[prost(double, tag = "7")]
    total_retry_delay_secs: f64,
    #[prost(uint64, tag = "8")]
    error_steps: u64,
    #[prost(uint64, tag = "9")]
    compaction_steps: u64,
}

impl From<ScanDiagnostics> for PbScanDiagnostics {
    fn from(d: ScanDiagnostics) -> Self {
        Self {
            retry_count: d.retry_count,
            retries_429: d.retries_429,
            retries_503: d.retries_503,
            retries_5xx: d.retries_5xx,
            retries_timeout: d.retries_timeout,
            retries_other: d.retries_other,
            total_retry_delay_secs: d.total_retry_delay_secs,
            error_steps: d.error_steps,
            compaction_steps: d.compaction_steps,
        }
    }
}

impl From<PbScanDiagnostics> for ScanDiagnostics {
    fn from(d: PbScanDiagnostics) -> Self {
        Self {
            retry_count: d.retry_count,
            retries_429: d.retries_429,
            retries_503: d.retries_503,
            retries_5xx: d.retries_5xx,
            retries_timeout: d.retries_timeout,
            retries_other: d.retries_other,
            total_retry_delay_secs: d.total_retry_delay_secs,
            error_steps: d.error_steps,
            compaction_steps: d.compaction_steps,
        }
    }
}

#[derive(prost::Message)]
struct PbStatsScanEntry {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(message, optional, tag = "2")]
    fingerprint: Option<PbDbFingerprint>,
    #[prost(message, repeated, tag = "3")]
    turns: Vec<PbRawTurn>,
    #[prost(message, optional, tag = "4")]
    diagnostics: Option<PbScanDiagnostics>,
}

#[derive(prost::Message)]
struct PbStatsScanCache {
    #[prost(uint32, tag = "1")]
    schema_version: u32,
    #[prost(string, repeated, tag = "2")]
    strings: Vec<String>,
    #[prost(message, repeated, tag = "3")]
    entries: Vec<PbStatsScanEntry>,
}

fn cleanup_legacy_json_cache(pb_cache_path: &Path) {
    if pb_cache_path.file_name() != Some(OsStr::new(STATS_SCAN_CACHE_FILE)) {
        return;
    }
    let Some(parent) = pb_cache_path.parent() else {
        return;
    };
    let legacy_path = parent.join(LEGACY_STATS_SCAN_CACHE_JSON);
    if let Ok(meta) = fs::symlink_metadata(&legacy_path) {
        let ft = meta.file_type();
        if !ft.is_symlink() && ft.is_file() {
            let _ = fs::remove_file(&legacy_path);
        }
    }
}

/// In-memory view of `stats_scan_cache.pb` tracking whether disk persistence is needed.
#[derive(Debug, Default)]
pub(super) struct GlobalStatsCache {
    entries: BTreeMap<String, CachedDbEntry>,
    dirty: bool,
}

impl GlobalStatsCache {
    fn encode_pb(&self) -> Vec<u8> {
        let mut interner = StringInterner::default();
        let mut entries = Vec::with_capacity(self.entries.len());
        for (key, entry) in &self.entries {
            let turns = entry
                .data
                .turns
                .iter()
                .map(|t| PbRawTurn::from_domain(t, &mut interner))
                .collect();
            let diagnostics = (!entry.data.diagnostics.is_empty())
                .then(|| PbScanDiagnostics::from(entry.data.diagnostics));
            entries.push(PbStatsScanEntry {
                key: key.clone(),
                fingerprint: Some(entry.fingerprint.into()),
                turns,
                diagnostics,
            });
        }
        PbStatsScanCache {
            schema_version: STATS_SCAN_CACHE_SCHEMA_VERSION,
            strings: interner.strings,
            entries,
        }
        .encode_to_vec()
    }

    fn decode_pb(bytes: &[u8]) -> Option<BTreeMap<String, CachedDbEntry>> {
        let parsed = PbStatsScanCache::decode(bytes).ok()?;
        if parsed.schema_version != STATS_SCAN_CACHE_SCHEMA_VERSION {
            return None;
        }
        let mut entries = BTreeMap::new();
        for entry in parsed.entries {
            let fingerprint = entry.fingerprint?.into();
            let mut turns = Vec::with_capacity(entry.turns.len());
            for raw in entry.turns {
                turns.push(raw.into_domain(&parsed.strings)?);
            }
            let diagnostics = entry.diagnostics.map_or_default(ScanDiagnostics::from);
            entries.insert(
                entry.key,
                CachedDbEntry {
                    fingerprint,
                    data: ScannedDbData { turns, diagnostics },
                },
            );
        }
        Some(entries)
    }

    /// Loads the cache from `cache_path`, rejecting symlinked parents/files, oversized payloads,
    /// corrupt protobufs, and mismatched schemas using a bounded read (`MAX_STATS_SCAN_CACHE_BYTES + 1`).
    pub(super) fn load(cache_path: &Path) -> Self {
        let Ok((bytes, _)) = read_bounded_regular_file(cache_path, MAX_STATS_SCAN_CACHE_BYTES)
        else {
            return Self::default();
        };
        let Some(entries) = Self::decode_pb(&bytes) else {
            return Self::default();
        };
        Self {
            entries,
            dirty: false,
        }
    }

    /// Returns cached [`ScannedDbData`] when `canonical_key` exists and its fingerprint matches.
    pub(super) fn matching(
        &self,
        canonical_key: &str,
        fingerprint: DbFileFingerprint,
    ) -> Option<&ScannedDbData> {
        let entry = self.entries.get(canonical_key)?;
        entry
            .fingerprint
            .matches_stat(&fingerprint)
            .then_some(&entry.data)
    }

    /// Inserts or updates a scanned DB entry and marks the cache dirty if it changed.
    pub(super) fn upsert(
        &mut self,
        canonical_key: String,
        fingerprint: DbFileFingerprint,
        data: ScannedDbData,
    ) {
        let next = CachedDbEntry { fingerprint, data };
        if self.entries.get(&canonical_key) != Some(&next) {
            self.entries.insert(canonical_key, next);
            self.dirty = true;
        }
    }

    /// Removes entries whose canonical DB paths are absent from `live_keys`.
    pub(super) fn prune_missing(&mut self, live_keys: &HashSet<String>) {
        let before = self.entries.len();
        self.entries.retain(|key, _| live_keys.contains(key));
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    /// Persists the cache atomically via [`atomic_write_cache_preserving_mode`] only if modified,
    /// enforcing symlink rejection and the serialized size cap.
    pub(super) fn save_if_dirty(&mut self, cache_path: &Path) -> bool {
        if !self.dirty {
            return false;
        }
        if !is_safe_cache_target(cache_path) {
            return false;
        }

        while self.entries.len() > MAX_STATS_SCAN_CACHE_ENTRIES {
            if self.entries.pop_first().is_none() {
                break;
            }
        }

        let bytes = self.encode_pb();
        if bytes.len() as u64 > MAX_STATS_SCAN_CACHE_BYTES {
            return false;
        }

        if atomic_write_cache_preserving_mode(cache_path, &bytes).is_ok() {
            self.dirty = false;
            cleanup_legacy_json_cache(cache_path);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::scan::{RawTurn, ScanDiagnostics};

    fn sample_fp(size_bytes: u64, wal_size_bytes: u64, wal_ts: i64) -> DbFileFingerprint {
        DbFileFingerprint {
            db_mtime_secs: 1_795_000_000,
            db_mtime_nanos: 0,
            db_ctime_secs: 1_795_000_000,
            db_ctime_nanos: 0,
            db_size_bytes: size_bytes,
            change_counter: Some(42),
            wal_mtime_secs: wal_ts,
            wal_mtime_nanos: 0,
            wal_ctime_secs: wal_ts,
            wal_ctime_nanos: 0,
            wal_size_bytes,
        }
    }

    fn sample_data(input_tokens: u64) -> ScannedDbData {
        ScannedDbData {
            turns: vec![RawTurn {
                ts_secs: Some(1_795_000_100),
                ts_quality: 4,
                model_enum: 1669,
                response_model: Some("gemini-4-hydrogen".to_string()),
                model_display_name: Some("Gemini 4 Hydrogen".to_string()),
                input_tokens,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: 100,
                thinking_tokens: 20,
                native_cost_usd: None,
                decode_speed: Some(50.0),
                ttft_secs: Some(0.5),
                response_id: Some("turn-1".to_string()),
                message_id: None,
                request_id: None,
            }],
            diagnostics: ScanDiagnostics {
                retry_count: 1,
                retries_429: 1,
                total_retry_delay_secs: 1.5,
                error_steps: 1,
                compaction_steps: 2,
                ..Default::default()
            },
        }
    }

    fn seed_multi_db_cache(db_count: usize, turns_per_db: usize) -> (GlobalStatsCache, usize) {
        let mut cache = GlobalStatsCache::default();
        let mut legacy_json_entries = serde_json::Map::with_capacity(db_count);
        for db_idx in 0..db_count {
            let mut turns = Vec::with_capacity(turns_per_db);
            let mut json_turns = Vec::with_capacity(turns_per_db);
            for turn_idx in 0..turns_per_db {
                let ts_secs = 1_795_000_000 + (db_idx * 100 + turn_idx) as i64;
                let response_id = format!("11111111-1111-4111-8111-{db_idx:06x}{turn_idx:06x}");
                turns.push(RawTurn {
                    ts_secs: Some(ts_secs),
                    ts_quality: 4,
                    model_enum: 1669,
                    response_model: Some("gemini-4-hydrogen-worker-agy".to_string()),
                    model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
                    input_tokens: 25_000 + turn_idx as u64,
                    cache_read_tokens: 120_000,
                    cache_write_tokens: 4_096,
                    output_tokens: 1_200,
                    thinking_tokens: 400,
                    native_cost_usd: None,
                    decode_speed: Some(85.5),
                    ttft_secs: Some(0.65),
                    response_id: Some(response_id.clone()),
                    message_id: None,
                    request_id: None,
                });
                json_turns.push(serde_json::json!({
                    "ts_secs": ts_secs,
                    "ts_quality": 4,
                    "model_enum": 1669,
                    "response_model": "gemini-4-hydrogen-worker-agy",
                    "model_display_name": "Gemini 4 Hydrogen (Orchestrator)",
                    "input_tokens": 25_000 + turn_idx as u64,
                    "cache_read_tokens": 120_000,
                    "cache_write_tokens": 4_096,
                    "output_tokens": 1_200,
                    "thinking_tokens": 400,
                    "decode_speed": 85.5,
                    "ttft_secs": 0.65,
                    "id_11": response_id,
                }));
            }
            let key = format!("/home/user/.gemini/antigravity-cli/conversations/00000000-0000-4000-8000-{db_idx:012x}.db");
            let fp = sample_fp(65_536 + db_idx as u64, 0, 0);
            legacy_json_entries.insert(
                key.clone(),
                serde_json::json!({
                    "fingerprint": {
                        "db_mtime_secs": fp.db_mtime_secs,
                        "db_mtime_nanos": fp.db_mtime_nanos,
                        "db_ctime_secs": fp.db_ctime_secs,
                        "db_ctime_nanos": fp.db_ctime_nanos,
                        "db_size": fp.db_size_bytes,
                        "change_counter": fp.change_counter,
                        "wal_mtime_secs": fp.wal_mtime_secs,
                        "wal_mtime_nanos": fp.wal_mtime_nanos,
                        "wal_ctime_secs": fp.wal_ctime_secs,
                        "wal_ctime_nanos": fp.wal_ctime_nanos,
                        "wal_size": fp.wal_size_bytes,
                    },
                    "data": {
                        "turns": json_turns,
                        "diagnostics": ScanDiagnostics::default(),
                    }
                }),
            );
            cache.upsert(
                key,
                fp,
                ScannedDbData {
                    turns,
                    diagnostics: ScanDiagnostics::default(),
                },
            );
        }
        let legacy_json_bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "entries": legacy_json_entries,
        }))
        .unwrap()
        .len();
        (cache, legacy_json_bytes)
    }

    #[test]
    fn global_cache_roundtrips_prunes_deleted_and_skips_clean_writes() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(STATS_SCAN_CACHE_FILE);

        let mut cache = GlobalStatsCache::load(&cache_path);
        assert!(
            !cache.save_if_dirty(&cache_path),
            "clean empty cache should not write"
        );
        assert!(
            !cache_path.exists(),
            "clean cache should not create file on disk"
        );

        let fp_a = sample_fp(4096, 0, 0);
        let fp_b = sample_fp(8192, 512, 1_795_000_010);
        cache.upsert("/db/a.db".to_string(), fp_a, sample_data(1_000));
        cache.upsert("/db/b.db".to_string(), fp_b, sample_data(2_000));
        assert!(
            cache.save_if_dirty(&cache_path),
            "dirty cache should persist to disk"
        );
        assert!(
            !cache.save_if_dirty(&cache_path),
            "subsequent save with no mutations should be skipped"
        );

        let mut reloaded = GlobalStatsCache::load(&cache_path);
        assert_eq!(
            reloaded.matching("/db/a.db", fp_a).unwrap().turns[0].input_tokens,
            1_000,
            "reloaded turn input_tokens should round-trip exactly"
        );
        assert_eq!(
            reloaded
                .matching("/db/a.db", fp_a)
                .unwrap()
                .diagnostics
                .compaction_steps,
            2,
            "reloaded diagnostics should round-trip exactly"
        );
        assert!(
            reloaded
                .matching("/db/a.db", sample_fp(4096, 64, 1_795_000_010))
                .is_none(),
            "changed WAL fingerprint should miss cache"
        );

        let live = HashSet::from(["/db/a.db".to_string()]);
        reloaded.prune_missing(&live);
        assert!(
            reloaded.save_if_dirty(&cache_path),
            "pruning missing keys should mark cache dirty"
        );

        let pruned = GlobalStatsCache::load(&cache_path);
        assert!(
            pruned.matching("/db/a.db", fp_a).is_some(),
            "live entry should remain after prune"
        );
        assert!(
            pruned.matching("/db/b.db", fp_b).is_none(),
            "deleted entry should be pruned"
        );
    }

    #[test]
    fn global_cache_falls_back_cleanly_on_corrupt_schema_mismatch_and_bad_string_index() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(STATS_SCAN_CACHE_FILE);

        // Corrupt bytes fall back to empty cache without panicking.
        fs::write(&cache_path, [0xff, 0xff, 0xff, 0xff, 0x7f]).unwrap();
        let corrupt = GlobalStatsCache::load(&cache_path);
        assert!(
            corrupt.entries.is_empty(),
            "corrupt protobuf payload should load as empty cache"
        );

        // Mismatched schema version falls back to empty cache.
        let wrong_version = PbStatsScanCache {
            schema_version: STATS_SCAN_CACHE_SCHEMA_VERSION + 99,
            strings: Vec::new(),
            entries: vec![PbStatsScanEntry {
                key: "/db/a.db".to_string(),
                fingerprint: Some(sample_fp(4096, 0, 0).into()),
                turns: Vec::new(),
                diagnostics: None,
            }],
        }
        .encode_to_vec();
        fs::write(&cache_path, wrong_version).unwrap();
        assert!(
            GlobalStatsCache::load(&cache_path).entries.is_empty(),
            "mismatched schema_version should load as empty cache"
        );

        // Out-of-bounds interned string index falls back to empty cache.
        let bad_string_idx = PbStatsScanCache {
            schema_version: STATS_SCAN_CACHE_SCHEMA_VERSION,
            strings: vec!["only-zero".to_string()],
            entries: vec![PbStatsScanEntry {
                key: "/db/a.db".to_string(),
                fingerprint: Some(sample_fp(4096, 0, 0).into()),
                turns: vec![PbRawTurn {
                    resp_idx: Some(99),
                    ..Default::default()
                }],
                diagnostics: None,
            }],
        }
        .encode_to_vec();
        fs::write(&cache_path, bad_string_idx).unwrap();
        assert!(
            GlobalStatsCache::load(&cache_path).entries.is_empty(),
            "out-of-bounds interned string index should fall back to empty cache"
        );
    }

    #[test]
    fn global_cache_protobuf_is_compact_enough_for_max_entry_scale() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(STATS_SCAN_CACHE_FILE);

        let (mut cache, approx_json_bytes) = seed_multi_db_cache(100, 12);
        assert!(
            cache.save_if_dirty(&cache_path),
            "100-DB protobuf cache should save cleanly"
        );
        let pb_bytes = fs::metadata(&cache_path).unwrap().len() as usize;
        assert!(
            pb_bytes * 3 < approx_json_bytes,
            "protobuf cache ({pb_bytes} B) should be >3x smaller than equivalent JSON ({approx_json_bytes} B)"
        );

        let projected_10k_bytes = (pb_bytes as u64) * (MAX_STATS_SCAN_CACHE_ENTRIES as u64) / 100;
        assert!(
            projected_10k_bytes < MAX_STATS_SCAN_CACHE_BYTES,
            "projected 10,000-DB cache ({projected_10k_bytes} B) must fit under MAX_STATS_SCAN_CACHE_BYTES ({MAX_STATS_SCAN_CACHE_BYTES} B)"
        );

        let reloaded = GlobalStatsCache::load(&cache_path);
        assert_eq!(
            reloaded.entries.len(),
            100,
            "all 100 entries should round-trip from protobuf cache"
        );
    }

    #[test]
    fn global_cache_cleans_up_regular_legacy_json_after_pb_write() {
        let dir = tempfile::tempdir().unwrap();
        let pb_path = dir.path().join(STATS_SCAN_CACHE_FILE);
        let legacy_json = dir.path().join(LEGACY_STATS_SCAN_CACHE_JSON);
        fs::write(&legacy_json, br#"{"schema_version":1,"entries":{}}"#).unwrap();

        let mut cache = GlobalStatsCache::default();
        cache.upsert(
            "/db/a.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(500),
        );
        assert!(
            cache.save_if_dirty(&pb_path),
            "protobuf cache save should succeed"
        );
        assert!(pb_path.is_file(), "protobuf cache file should exist");
        assert!(
            !legacy_json.exists(),
            "stale regular stats_scan_cache.json should be cleaned up after pb write"
        );
    }

    #[cfg(unix)]
    #[test]
    fn global_cache_rejects_symlinks_on_read_and_write() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_target = dir.path().join("target.pb");
        fs::write(&real_target, b"sentinel").unwrap();
        let link_path = dir.path().join(STATS_SCAN_CACHE_FILE);
        symlink(&real_target, &link_path).unwrap();

        let mut cache = GlobalStatsCache::load(&link_path);
        cache.upsert(
            "/db/a.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(500),
        );
        assert!(
            !cache.save_if_dirty(&link_path),
            "symlinked cache target must be rejected"
        );
        assert_eq!(
            fs::read(&real_target).unwrap(),
            b"sentinel",
            "symlink target must remain untouched"
        );

        // Symlinked parent directory is also rejected on both read and write.
        let real_dir = dir.path().join("real_cache_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let valid_cache = real_dir.join(STATS_SCAN_CACHE_FILE);
        let mut seed = GlobalStatsCache::default();
        seed.upsert(
            "/db/a.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(500),
        );
        assert!(
            seed.save_if_dirty(&valid_cache),
            "regular cache in real dir should save"
        );

        let sym_dir = dir.path().join("sym_cache_dir");
        symlink(&real_dir, &sym_dir).unwrap();
        let via_sym_parent = sym_dir.join(STATS_SCAN_CACHE_FILE);
        let loaded = GlobalStatsCache::load(&via_sym_parent);
        assert!(
            loaded.matching("/db/a.db", sample_fp(4096, 0, 0)).is_none(),
            "cache read through symlinked parent dir must be rejected"
        );
        let mut writer = GlobalStatsCache::default();
        writer.upsert(
            "/db/c.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(999),
        );
        assert!(
            !writer.save_if_dirty(&via_sym_parent),
            "cache write through symlinked parent dir must be rejected"
        );

        // Symlinked legacy JSON sibling must NOT be removed when writing protobuf cache.
        let legacy_sentinel = dir.path().join("legacy_sentinel.json");
        fs::write(&legacy_sentinel, b"keep-me").unwrap();
        let legacy_link = real_dir.join(LEGACY_STATS_SCAN_CACHE_JSON);
        symlink(&legacy_sentinel, &legacy_link).unwrap();
        seed.upsert(
            "/db/b.db".to_string(),
            sample_fp(8192, 0, 0),
            sample_data(750),
        );
        assert!(
            seed.save_if_dirty(&valid_cache),
            "protobuf cache save should succeed alongside symlinked legacy json"
        );
        assert!(
            fs::symlink_metadata(&legacy_link).is_ok(),
            "symlinked legacy stats_scan_cache.json must not be unlinked"
        );
        assert_eq!(
            fs::read(&legacy_sentinel).unwrap(),
            b"keep-me",
            "target of symlinked legacy json must remain intact"
        );
    }
}
