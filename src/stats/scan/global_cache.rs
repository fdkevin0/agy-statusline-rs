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
    DbFileFingerprint, PbDbFingerprint, PbRawTurn, ScanDiagnostics, ScannedDbData, StringInterner,
};
use crate::sys::fs::{atomic_write_cache, is_safe_cache_target, read_bounded_regular_file};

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

    /// Persists the cache atomically via [`atomic_write_cache`] only if modified,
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

        if atomic_write_cache(cache_path, &bytes).is_ok() {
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

    fn sample_fp(db_size_bytes: u64, wal_size_bytes: u64, wal_ts: i64) -> DbFileFingerprint {
        DbFileFingerprint {
            db_mtime_secs: 1_795_000_000,
            db_mtime_nanos: 0,
            db_ctime_secs: 1_795_000_000,
            db_ctime_nanos: 0,
            db_size_bytes,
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
        let mut json_entries = serde_json::Map::with_capacity(db_count);
        for db_idx in 0..db_count {
            let mut turns = Vec::with_capacity(turns_per_db);
            let mut json_turns = Vec::with_capacity(turns_per_db);
            for turn_idx in 0..turns_per_db {
                let ts = 1_795_000_000 + (db_idx * 100 + turn_idx) as i64;
                let rid = format!("11111111-1111-4111-8111-{db_idx:06x}{turn_idx:06x}");
                let inp = 25_000 + turn_idx as u64;
                turns.push(RawTurn {
                    ts_secs: Some(ts),
                    ts_quality: 4,
                    model_enum: 1669,
                    response_model: Some("gemini-4-hydrogen-worker-agy".to_string()),
                    model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)".to_string()),
                    input_tokens: inp,
                    cache_read_tokens: 120_000,
                    cache_write_tokens: 4_096,
                    output_tokens: 1_200,
                    thinking_tokens: 400,
                    native_cost_usd: None,
                    decode_speed: Some(85.5),
                    ttft_secs: Some(0.65),
                    response_id: Some(rid.clone()),
                    message_id: None,
                    request_id: None,
                });
                json_turns.push(serde_json::json!({
                    "ts_secs": ts, "ts_quality": 4, "model_enum": 1669,
                    "response_model": "gemini-4-hydrogen-worker-agy",
                    "model_display_name": "Gemini 4 Hydrogen (Orchestrator)",
                    "input_tokens": inp, "cache_read_tokens": 120_000, "cache_write_tokens": 4_096,
                    "output_tokens": 1_200, "thinking_tokens": 400, "decode_speed": 85.5,
                    "ttft_secs": 0.65, "id_11": rid,
                }));
            }
            let key = format!("/home/user/.gemini/antigravity-cli/conversations/00000000-0000-4000-8000-{db_idx:012x}.db");
            let fp = sample_fp(65_536 + db_idx as u64, 0, 0);
            json_entries.insert(
                key.clone(),
                serde_json::json!({
                    "fingerprint": {
                        "db_mtime_secs": fp.db_mtime_secs, "db_mtime_nanos": 0,
                        "db_ctime_secs": fp.db_ctime_secs, "db_ctime_nanos": 0,
                        "db_size": fp.db_size_bytes, "change_counter": fp.change_counter,
                        "wal_mtime_secs": 0, "wal_mtime_nanos": 0,
                        "wal_ctime_secs": 0, "wal_ctime_nanos": 0, "wal_size": 0,
                    },
                    "data": { "turns": json_turns, "diagnostics": ScanDiagnostics::default() }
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
        let legacy_bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "entries": json_entries
        }))
        .unwrap()
        .len();
        (cache, legacy_bytes)
    }

    #[test]
    fn global_cache_roundtrips_prunes_deleted_and_skips_clean_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_SCAN_CACHE_FILE);

        let mut cache = GlobalStatsCache::load(&path);
        assert!(!cache.save_if_dirty(&path));
        assert!(!path.exists());

        let fp_a = sample_fp(4096, 0, 0);
        let fp_b = sample_fp(8192, 512, 1_795_000_010);
        cache.upsert("/db/a.db".to_string(), fp_a, sample_data(1_000));
        cache.upsert("/db/b.db".to_string(), fp_b, sample_data(2_000));
        assert!(cache.save_if_dirty(&path));
        assert!(!cache.save_if_dirty(&path));

        let mut reloaded = GlobalStatsCache::load(&path);
        let entry_a = reloaded.matching("/db/a.db", fp_a).unwrap();
        assert_eq!(entry_a.turns[0].input_tokens, 1_000);
        assert_eq!(entry_a.diagnostics.compaction_steps, 2);
        assert!(reloaded
            .matching("/db/a.db", sample_fp(4096, 64, 1_795_000_010))
            .is_none());

        reloaded.prune_missing(&HashSet::from(["/db/a.db".to_string()]));
        assert!(reloaded.save_if_dirty(&path));

        let pruned = GlobalStatsCache::load(&path);
        assert!(pruned.matching("/db/a.db", fp_a).is_some());
        assert!(pruned.matching("/db/b.db", fp_b).is_none());
    }

    fn pb_single(schema_version: u32, strings: Vec<String>, turns: Vec<PbRawTurn>) -> Vec<u8> {
        PbStatsScanCache {
            schema_version,
            strings,
            entries: vec![PbStatsScanEntry {
                key: "/db/a.db".to_string(),
                fingerprint: Some(sample_fp(4096, 0, 0).into()),
                turns,
                diagnostics: None,
            }],
        }
        .encode_to_vec()
    }

    #[test]
    fn global_cache_falls_back_cleanly_on_corrupt_schema_mismatch_and_bad_string_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_SCAN_CACHE_FILE);

        fs::write(&path, [0xff, 0xff, 0xff, 0xff, 0x7f]).unwrap();
        assert!(GlobalStatsCache::load(&path).entries.is_empty());

        fs::write(
            &path,
            pb_single(STATS_SCAN_CACHE_SCHEMA_VERSION + 99, vec![], vec![]),
        )
        .unwrap();
        assert!(GlobalStatsCache::load(&path).entries.is_empty());

        let bad_turn = PbRawTurn {
            resp_idx: Some(99),
            ..Default::default()
        };
        let bad = pb_single(
            STATS_SCAN_CACHE_SCHEMA_VERSION,
            vec!["only-zero".to_string()],
            vec![bad_turn],
        );
        fs::write(&path, bad).unwrap();
        assert!(GlobalStatsCache::load(&path).entries.is_empty());
    }

    #[test]
    fn global_cache_protobuf_is_compact_enough_for_max_entry_scale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATS_SCAN_CACHE_FILE);

        let (mut cache, approx_json_bytes) = seed_multi_db_cache(100, 12);
        assert!(cache.save_if_dirty(&path));
        let pb_bytes = fs::metadata(&path).unwrap().len() as usize;
        assert!(pb_bytes * 3 < approx_json_bytes);
        let projected_10k_bytes = (pb_bytes as u64) * (MAX_STATS_SCAN_CACHE_ENTRIES as u64) / 100;
        assert!(projected_10k_bytes < MAX_STATS_SCAN_CACHE_BYTES);
        assert_eq!(GlobalStatsCache::load(&path).entries.len(), 100);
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
        assert!(cache.save_if_dirty(&pb_path));
        assert!(pb_path.is_file());
        assert!(!legacy_json.exists());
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
        assert!(!cache.save_if_dirty(&link_path));
        assert_eq!(fs::read(&real_target).unwrap(), b"sentinel");

        // Symlinked parent directory is rejected on both read and write.
        let real_dir = dir.path().join("real_cache_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let valid_cache = real_dir.join(STATS_SCAN_CACHE_FILE);
        let mut seed = GlobalStatsCache::default();
        seed.upsert(
            "/db/a.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(500),
        );
        assert!(seed.save_if_dirty(&valid_cache));

        let sym_dir = dir.path().join("sym_cache_dir");
        symlink(&real_dir, &sym_dir).unwrap();
        let via_sym = sym_dir.join(STATS_SCAN_CACHE_FILE);
        assert!(GlobalStatsCache::load(&via_sym)
            .matching("/db/a.db", sample_fp(4096, 0, 0))
            .is_none());
        let mut writer = GlobalStatsCache::default();
        writer.upsert(
            "/db/c.db".to_string(),
            sample_fp(4096, 0, 0),
            sample_data(999),
        );
        assert!(!writer.save_if_dirty(&via_sym));

        // Symlinked legacy JSON sibling must NOT be unlinked when writing protobuf cache.
        let legacy_sentinel = dir.path().join("legacy_sentinel.json");
        fs::write(&legacy_sentinel, b"keep-me").unwrap();
        let legacy_link = real_dir.join(LEGACY_STATS_SCAN_CACHE_JSON);
        symlink(&legacy_sentinel, &legacy_link).unwrap();
        seed.upsert(
            "/db/b.db".to_string(),
            sample_fp(8192, 0, 0),
            sample_data(750),
        );
        assert!(seed.save_if_dirty(&valid_cache));
        assert!(fs::symlink_metadata(&legacy_link).is_ok());
        assert_eq!(fs::read(&legacy_sentinel).unwrap(), b"keep-me");
    }
}
