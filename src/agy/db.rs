//! Read-only SQLite conversation database reader and UUID validation.
//!
//! Queries `<agy_cli_dir>/conversations/<conversation_id>.db` for recent
//! `gen_metadata` rows and extracts decode/e2e speed, TTFT, thinking tokens,
//! and context window metadata.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::agy::protobuf::{
    extract_gen_metadata_record, extract_step_payload_system_text, extract_step_phase_metadata,
    is_foreign_cascade_id, RetryAttemptRecord, RetryStatusClass, TurnMetrics,
};
use crate::sys::fs::modified_timestamp;

const SQLITE_HEADER_BYTES: usize = 100;
const SQLITE_WAL_HEADER_BYTES: u64 = 32;
const SQLITE_MAGIC_PREFIX: &[u8; 16] = b"SQLite format 3\0";

/// Compact summary of recent retry anomalies sniffed from `gen_metadata` (`chat.17`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RetryAnomalySummary {
    /// Total actionable retry attempts observed across recent own turns.
    pub retry_count: u64,
    /// Actionable retries classified as HTTP 429 / rate-limit / quota exhaustion.
    pub retries_429: u64,
    /// Actionable retries classified as HTTP 503 / capacity / overload.
    pub retries_503: u64,
    /// Actionable retries in all other non-canceled categories (5xx, timeout, disconnect, etc.).
    pub retries_other: u64,
    /// Cumulative retry backoff delay in seconds across recent retries.
    pub total_retry_delay_secs: f64,
    /// Classification of the most recent actionable retry anomaly.
    pub latest_class: RetryStatusClass,
    /// Explicit HTTP status code (`429`, `503`, `500`, `502`, `504`, etc.) of the latest anomaly.
    pub latest_status_code: Option<u16>,
}

/// Conversation generation metrics sniffed from `gen_metadata`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ConversationMetrics {
    /// 5-turn token-weighted average decode speed (`sum(output) / sum(decode_secs)`).
    pub speed: Option<f64>,
    /// Median single-turn decode speed across up to 9 valid completed turns.
    pub median_speed: Option<f64>,
    /// Latest single completed turn decode speed (`output / decode_secs`).
    pub last_turn_speed: Option<f64>,
    /// Latest turn end-to-end throughput (`output / (ttft + decode_secs)`).
    pub e2e_speed: Option<f64>,
    /// Latest turn time-to-first-token in seconds.
    pub ttft_secs: Option<f64>,
    /// Server-issued compression context threshold (`max_context_tokens`).
    pub max_context_tokens: Option<u64>,
    /// Server-estimated context tokens used (`estimated_tokens_used`) from `gen_metadata`.
    pub estimated_context_tokens: Option<u64>,
    /// Thinking output tokens from the latest completed turn.
    pub thinking_tokens: Option<u64>,
    /// Recent retry anomaly summary (`429`/`503`/timeout/5xx) sniffed from `gen_metadata`.
    pub retry_anomaly: Option<RetryAnomalySummary>,
}

/// Trait abstracting conversation generation metrics lookup for testability.
pub trait ConversationReader {
    /// Returns conversation generation speed, TTFT, and context window metrics.
    fn conversation_metrics(&self, conversation_id: &str) -> ConversationMetrics;
}

/// Production [`ConversationReader`] backed by an AGY CLI directory (`<cli_dir>/conversations/*.db`).
#[derive(Debug, Clone)]
pub struct SqliteConversationReader {
    /// AGY CLI data directory containing `conversations/<uuid>.db`.
    pub cli_dir: PathBuf,
}

impl SqliteConversationReader {
    /// Constructs a reader targeting an explicit AGY CLI data directory.
    pub fn new(cli_dir: impl Into<PathBuf>) -> Self {
        Self {
            cli_dir: cli_dir.into(),
        }
    }
}

impl ConversationReader for SqliteConversationReader {
    fn conversation_metrics(&self, conversation_id: &str) -> ConversationMetrics {
        query_conversation_metadata_in(&self.cli_dir, conversation_id)
    }
}

pub(crate) fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Generic 3-state symlink-safe path inspection result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathCheck<T> {
    Valid(T),
    Missing,
    Unsafe,
}

/// Resolution status for `<cli_dir>/conversations/<conversation_id>.db`.
pub(crate) type ConversationDbResolution = PathCheck<PathBuf>;

fn inspect_non_symlink(path: &Path, want_dir: bool) -> PathCheck<fs::Metadata> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            let kind_ok = if want_dir { ft.is_dir() } else { ft.is_file() };
            if ft.is_symlink() || !kind_ok {
                PathCheck::Unsafe
            } else {
                PathCheck::Valid(meta)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => PathCheck::Missing,
        Err(_) => PathCheck::Unsafe,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FileStamp {
    mtime_secs: i64,
    mtime_nanos: u32,
    ctime_secs: i64,
    ctime_nanos: u32,
    size_bytes: u64,
}

impl FileStamp {
    fn from_meta(meta: &fs::Metadata) -> Self {
        let (mtime_secs, mtime_nanos) = modified_timestamp(meta);
        let (ctime_secs, ctime_nanos) = status_change_timestamp(meta);
        Self {
            mtime_secs,
            mtime_nanos,
            ctime_secs,
            ctime_nanos,
            size_bytes: meta.len(),
        }
    }
}

struct SidecarInspection {
    quiescent: bool,
    wal: FileStamp,
}

/// Inspects `<db_path>-shm` and `<db_path>-wal` without following symlinks, normalizing idle
/// 0-byte `-wal` timestamps to `0` so AGY startup touching empty WAL files does not invalidate caches.
fn inspect_wal_shm_sidecars(db_path: &Path) -> Option<SidecarInspection> {
    let shm_absent = match inspect_non_symlink(&sidecar_path(db_path, "-shm"), false) {
        PathCheck::Valid(_) => false,
        PathCheck::Missing => true,
        PathCheck::Unsafe => return None,
    };
    let (wal_absent, wal) = match inspect_non_symlink(&sidecar_path(db_path, "-wal"), false) {
        PathCheck::Valid(m) if m.len() > 0 => (false, FileStamp::from_meta(&m)),
        PathCheck::Valid(_) => (false, FileStamp::default()),
        PathCheck::Missing => (true, FileStamp::default()),
        PathCheck::Unsafe => return None,
    };
    Some(SidecarInspection {
        quiescent: wal_absent && shm_absent,
        wal,
    })
}

fn inspect_sqlite_path(db_path: &Path) -> PathCheck<fs::Metadata> {
    let base = inspect_non_symlink(db_path, false);
    if matches!(base, PathCheck::Unsafe) || inspect_wal_shm_sidecars(db_path).is_none() {
        return PathCheck::Unsafe;
    }
    base
}

/// Returns `db_path`'s `symlink_metadata` when `db_path` is a safe regular file with safe sidecars.
pub(crate) fn safe_sqlite_metadata(db_path: &Path) -> Option<fs::Metadata> {
    match inspect_sqlite_path(db_path) {
        PathCheck::Valid(meta) => Some(meta),
        PathCheck::Missing | PathCheck::Unsafe => None,
    }
}

#[cfg(test)]
pub(crate) fn is_safe_sqlite_file(db_path: &Path) -> bool {
    safe_sqlite_metadata(db_path).is_some()
}

/// Validated non-symlink UUID conversation `.db` entry discovered in a `conversations/` directory.
#[derive(Debug)]
pub(crate) struct DiscoveredConversationDb {
    pub(crate) conversation_id: String,
    pub(crate) path: PathBuf,
    pub(crate) metadata: fs::Metadata,
}

/// Enumerates all safe, non-symlink `<uuid>.db` conversation databases in `conv_dir` (sorted by name).
pub(crate) fn list_safe_conversation_dbs_in_dir(
    conv_dir: &Path,
) -> io::Result<Vec<DiscoveredConversationDb>> {
    let mut entries: Vec<_> = fs::read_dir(conv_dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    let dbs = entries
        .into_iter()
        .filter_map(|entry| {
            let name = entry.file_name();
            let stem = name.to_string_lossy().strip_suffix(".db")?.to_owned();
            if !is_valid_uuid(&stem) {
                return None;
            }
            let path = entry.path();
            let metadata = safe_sqlite_metadata(&path)?;
            Some(DiscoveredConversationDb {
                conversation_id: stem.to_ascii_lowercase(),
                path,
                metadata,
            })
        })
        .collect();
    Ok(dbs)
}

/// Resolves `<cli_dir>/conversations/<conversation_id>.db`, distinguishing `Missing` from `Unsafe`
/// so callers never treat rejected symlink paths as absent databases.
pub(crate) fn resolve_conversation_db_status(
    cli_dir: &Path,
    conversation_id: &str,
) -> ConversationDbResolution {
    if !is_valid_uuid(conversation_id) {
        return PathCheck::Unsafe;
    }
    let conv_dir = cli_dir.join("conversations");
    match inspect_non_symlink(&conv_dir, true) {
        PathCheck::Valid(_) => {}
        PathCheck::Missing => return PathCheck::Missing,
        PathCheck::Unsafe => return PathCheck::Unsafe,
    }
    let check = |name: &str| {
        let path = conv_dir.join(format!("{name}.db"));
        match inspect_sqlite_path(&path) {
            PathCheck::Valid(_) => PathCheck::Valid(path),
            PathCheck::Missing => PathCheck::Missing,
            PathCheck::Unsafe => PathCheck::Unsafe,
        }
    };
    match check(conversation_id) {
        PathCheck::Missing => {
            let lower = conversation_id.to_ascii_lowercase();
            if lower == conversation_id {
                PathCheck::Missing
            } else {
                check(&lower)
            }
        }
        other => other,
    }
}

/// Resolves `<cli_dir>/conversations/<conversation_id>.db`, falling back to lowercase
/// `<conversation_id_lower>.db` on case-sensitive filesystems only when the exact-case
/// file is absent.
///
/// Rejects symlinks and non-regular files for `conversations/`, the target `.db`,
/// and any existing `-wal`/`-shm` sidecars.
pub(crate) fn resolve_conversation_db_path(
    cli_dir: &Path,
    conversation_id: &str,
) -> Option<PathBuf> {
    match resolve_conversation_db_status(cli_dir, conversation_id) {
        PathCheck::Valid(path) => Some(path),
        PathCheck::Missing | PathCheck::Unsafe => None,
    }
}

/// Validates canonical `8-4-4-4-12` lowercase/uppercase hexadecimal UUID strings.
///
/// # Examples
///
/// ```
/// use agy_statusline::agy::db::is_valid_uuid;
///
/// assert!(is_valid_uuid("8d0371e1-5a05-423b-a8bc-ed75995f9a8b"));
/// assert!(!is_valid_uuid("------------------------------------"));
/// assert!(!is_valid_uuid("not-a-uuid"));
/// ```
pub fn is_valid_uuid(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Extracts the canonical lowercase UUID from a `<uuid>.db` file path when its stem is a valid UUID.
#[cfg(test)]
fn conversation_id_from_db_path(db_path: &Path) -> Option<String> {
    let stem = db_path.file_stem()?.to_str()?.trim();
    is_valid_uuid(stem).then(|| stem.to_ascii_lowercase())
}

/// File-level change fingerprint for a SQLite database and its `-wal` sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DbFileFingerprint {
    pub(crate) db_mtime_secs: i64,
    pub(crate) db_mtime_nanos: u32,
    pub(crate) db_ctime_secs: i64,
    pub(crate) db_ctime_nanos: u32,
    pub(crate) db_size_bytes: u64,
    /// SQLite header `header[24..28]` file change counter (`Some` when read from header).
    pub(crate) change_counter: Option<u32>,
    /// Normalized to `0` when `wal_size_bytes == 0` so AGY startup touching idle 0-byte
    /// `-wal` files does not trigger redundant re-scans.
    pub(crate) wal_mtime_secs: i64,
    pub(crate) wal_mtime_nanos: u32,
    pub(crate) wal_ctime_secs: i64,
    pub(crate) wal_ctime_nanos: u32,
    pub(crate) wal_size_bytes: u64,
}

impl DbFileFingerprint {
    /// Compares metadata fields (`mtime`/`ctime`/`size` on `.db` and `-wal`), and also
    /// compares `change_counter` whenever both fingerprints carry it.
    pub(crate) fn matches_stat(&self, other: &Self) -> bool {
        Self {
            change_counter: None,
            ..*self
        } == Self {
            change_counter: None,
            ..*other
        } && self
            .change_counter
            .zip(other.change_counter)
            .is_none_or(|(a, b)| a == b)
    }
}

/// Verified metadata and readiness state from a single-pass SQLite header + sidecar inspection.
#[derive(Debug, Clone)]
pub(crate) struct ReadySqliteDb {
    pub(crate) path: PathBuf,
    pub(crate) fingerprint: DbFileFingerprint,
    /// `true` strictly when BOTH `<db>-wal` and `<db>-shm` are absent (`NotFound`),
    /// enabling zero-mutation `immutable=1` opens guarded by post-read seqlock verification.
    pub(crate) quiescent: bool,
}

#[cfg(unix)]
fn status_change_timestamp(meta: &fs::Metadata) -> (i64, u32) {
    use std::os::unix::fs::MetadataExt;
    let secs = meta.ctime();
    let nanos = meta.ctime_nsec().clamp(0, 999_999_999) as u32;
    (secs, nanos)
}

#[cfg(not(unix))]
fn status_change_timestamp(_meta: &fs::Metadata) -> (i64, u32) {
    (0, 0)
}

fn build_db_fingerprint(
    db_meta: &fs::Metadata,
    wal: FileStamp,
    change_counter: Option<u32>,
) -> DbFileFingerprint {
    let db = FileStamp::from_meta(db_meta);
    DbFileFingerprint {
        db_mtime_secs: db.mtime_secs,
        db_mtime_nanos: db.mtime_nanos,
        db_ctime_secs: db.ctime_secs,
        db_ctime_nanos: db.ctime_nanos,
        db_size_bytes: db.size_bytes,
        change_counter,
        wal_mtime_secs: wal.mtime_secs,
        wal_mtime_nanos: wal.mtime_nanos,
        wal_ctime_secs: wal.ctime_secs,
        wal_ctime_nanos: wal.ctime_nanos,
        wal_size_bytes: wal.size_bytes,
    }
}

/// Computes an `lstat`-only [`DbFileFingerprint`] (zero `openat` calls on the `.db` file)
/// for fast cache validation while rejecting symlinked DBs or `-wal`/`-shm` sidecars.
pub(crate) fn db_file_fingerprint(db_path: &Path) -> Option<DbFileFingerprint> {
    let PathCheck::Valid(db_meta) = inspect_non_symlink(db_path, false) else {
        return None;
    };
    let sidecars = inspect_wal_shm_sidecars(db_path)?;
    Some(build_db_fingerprint(&db_meta, sidecars.wal, None))
}

/// Single-pass zero-lock SQLite readiness inspection (`4` `lstat`s + `100B` header read),
/// capturing `DbFileFingerprint` (including `header[24..28]` `change_counter`) and WAL absence.
pub(crate) fn inspect_ready_sqlite_db(db_path: &Path) -> Option<ReadySqliteDb> {
    let PathCheck::Valid(db_meta) = inspect_non_symlink(db_path, false) else {
        return None;
    };
    if db_meta.len() < SQLITE_HEADER_BYTES as u64 {
        return None;
    }
    let sidecars = inspect_wal_shm_sidecars(db_path)?;
    match inspect_non_symlink(&sidecar_path(db_path, "-journal"), false) {
        PathCheck::Unsafe => return None,
        PathCheck::Valid(m) if m.len() > 0 => return None,
        _ => {}
    }

    let mut header = [0u8; SQLITE_HEADER_BYTES];
    fs::File::open(db_path).ok()?.read_exact(&mut header).ok()?;
    if &header[0..16] != SQLITE_MAGIC_PREFIX {
        return None;
    }

    let be_u32 =
        |o: usize| u32::from_be_bytes([header[o], header[o + 1], header[o + 2], header[o + 3]]);
    let (change_counter, page_count, schema_cookie) = (be_u32(24), be_u32(28), be_u32(40));
    if !(page_count >= 2 && schema_cookie > 0) && sidecars.wal.size_bytes <= SQLITE_WAL_HEADER_BYTES
    {
        return None;
    }

    Some(ReadySqliteDb {
        path: db_path.to_path_buf(),
        fingerprint: build_db_fingerprint(&db_meta, sidecars.wal, Some(change_counter)),
        quiescent: sidecars.quiescent,
    })
}

/// Zero-lock 100-byte SQLite header readiness check run before `sqlite3_open_v2`.
///
/// Rejects symlinks, files shorter than 100 bytes, non-SQLite magic headers, non-empty or
/// symlinked rollback `<db>-journal` sidecars, and uninitialized databases whose schema has
/// neither been committed to the main DB (`page_count >= 2 && schema_cookie > 0`) nor written
/// to a non-empty WAL sidecar (`wal_size_bytes > 32`).
pub fn is_sqlite_db_ready_for_read(db_path: &Path) -> bool {
    inspect_ready_sqlite_db(db_path).is_some()
}

fn sqlite_immutable_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let mut uri = String::with_capacity(raw.len() + 32);
    uri.push_str("file:");
    #[cfg(windows)]
    let normalized = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = raw;
    #[cfg(windows)]
    if normalized.as_bytes().get(1) == Some(&b':') {
        uri.push('/');
    }
    for ch in normalized.chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3F"),
            '#' => uri.push_str("%23"),
            _ => uri.push(ch),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Some(uri)
}

pub(crate) fn open_readonly_db_from_ready(ready: &ReadySqliteDb) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&ready.path, flags)?;
    let _ = conn.busy_timeout(Duration::from_millis(25));
    Ok(conn)
}

/// Opens a verified SQLite database using standard read-only flags (never `immutable=1`),
/// safe for live handles such as `conversation_summaries.db`.
pub(crate) fn open_readonly_db(path: &Path) -> rusqlite::Result<Connection> {
    let ready =
        inspect_ready_sqlite_db(path).ok_or_else(|| rusqlite::Error::InvalidPath(path.into()))?;
    open_readonly_db_from_ready(&ready)
}

/// Opens a quiescent SQLite DB (both `-wal` and `-shm` absent) via `file:<uri>?mode=ro&immutable=1`
/// to avoid creating `.db-wal`/`.db-shm` sidecars or issuing `ftruncate`/`pwrite64` journal writes;
/// falls back to [`open_readonly_db_from_ready`] when either sidecar is present or URI open fails.
///
/// Returns `(connection, used_immutable)`.
pub(crate) fn open_quiescent_or_readonly_db(
    ready: &ReadySqliteDb,
) -> rusqlite::Result<(Connection, bool)> {
    if ready.quiescent {
        if let Some(uri) = sqlite_immutable_uri(&ready.path) {
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if let Ok(conn) = Connection::open_with_flags(uri, flags) {
                return Ok((conn, true));
            }
        }
    }
    open_readonly_db_from_ready(ready).map(|conn| (conn, false))
}

/// Reads from `db_path` using [`open_quiescent_or_readonly_db`] and post-read seqlock
/// verification (`fp_before == fp_after`), retrying once via standard read-only open if an
/// `immutable=1` read returned `None` or raced with a concurrent writer.
///
/// Returns `Some((value, verified_fingerprint))`, where `verified_fingerprint` is `Some(fp)` only
/// when the pre-read and post-read fingerprints (including SQLite `change_counter`) match.
pub(crate) fn read_db_with_seqlock<T, F>(
    db_path: &Path,
    mut reader: F,
) -> Option<(T, Option<DbFileFingerprint>)>
where
    F: FnMut(&Connection) -> Option<T>,
{
    let verify = |fp: DbFileFingerprint| {
        inspect_ready_sqlite_db(db_path)
            .is_some_and(|after| after.fingerprint == fp)
            .then_some(fp)
    };
    let before = inspect_ready_sqlite_db(db_path)?;
    let (conn, used_immutable) = open_quiescent_or_readonly_db(&before).ok()?;
    let first = reader(&conn);
    drop(conn);

    if let Some(val) = first {
        let verified = verify(before.fingerprint);
        if verified.is_some() || !used_immutable {
            return Some((val, verified));
        }
    } else if !used_immutable {
        return None;
    }

    // Retry once via standard read-only open after an immutable=1 miss or concurrent mutation.
    let retry_before = inspect_ready_sqlite_db(db_path)?;
    let conn = open_readonly_db_from_ready(&retry_before).ok()?;
    let val = reader(&conn)?;
    drop(conn);
    Some((val, verify(retry_before.fingerprint)))
}

/// Computes the exact median of finite values in `values`, returning `None` if empty.
pub(crate) fn compute_median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        Some(f64::midpoint(sorted[mid - 1], sorted[mid]))
    } else {
        Some(sorted[mid])
    }
}

/// Live execution phase within an Orchestrator turn derived from `steps` + `gen_metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrchestratorPhase {
    Planner,
    Executor,
}

/// Live role phase and most recent matching LLM model observed in the active Orchestrator turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ActiveOrchestratorTurn {
    pub(crate) phase: Option<OrchestratorPhase>,
    pub(crate) model_display_name: Option<String>,
    pub(crate) response_model: Option<String>,
}

const MAX_ORCH_STEP_BLOB_BYTES: i64 = 262_144;
const STEP_TYPE_USER_INPUT: i64 = 14;
const STEP_TYPE_SYSTEM_MESSAGE: i64 = 101;
const STEP_TYPE_TOOL_CALL: i64 = 132;

fn record_retry_anomaly(summary: &mut RetryAnomalySummary, attempt: &RetryAttemptRecord) {
    if !attempt.is_anomaly() {
        return;
    }
    if summary.retry_count == 0 {
        summary.latest_class = attempt.status_class;
        summary.latest_status_code = attempt.status_code;
    }
    summary.retry_count = summary.retry_count.saturating_add(1);
    let bucket = match attempt.status_class {
        RetryStatusClass::RateLimit429 => &mut summary.retries_429,
        RetryStatusClass::Capacity503 => &mut summary.retries_503,
        _ => &mut summary.retries_other,
    };
    *bucket = bucket.saturating_add(1);
    if let Some(d) = attempt
        .retry_delay_secs
        .filter(|d| d.is_finite() && *d > 0.0)
    {
        summary.total_retry_delay_secs += d;
    }
}

fn finalize_conversation_metrics(
    metrics: &mut ConversationMetrics,
    turns: &[TurnMetrics],
    retry_summary: RetryAnomalySummary,
) {
    if retry_summary.retry_count > 0 {
        metrics.retry_anomaly = Some(retry_summary);
    }
    let Some(first) = turns.first() else {
        return;
    };
    metrics.last_turn_speed = Some((first.output_tokens as f64) / first.decode_secs);
    metrics.ttft_secs = first.ttft_secs;
    metrics.e2e_speed = first
        .ttft_secs
        .map(|t| (first.output_tokens as f64) / (t + first.decode_secs));
    metrics.thinking_tokens = first.thinking_tokens;

    let (tok5, sec5) = turns.iter().take(5).fold((0u64, 0.0), |(t, s), turn| {
        (t.saturating_add(turn.output_tokens), s + turn.decode_secs)
    });
    if sec5 > 0.0 {
        metrics.speed = Some((tok5 as f64) / sec5);
    }
    let speeds: Vec<f64> = turns
        .iter()
        .map(|t| (t.output_tokens as f64) / t.decode_secs)
        .collect();
    metrics.median_speed = compute_median(&speeds);
}

fn classify_step_phase_transition(
    step_type: i64,
    tool_name: Option<&str>,
    payload_blob: Option<&[u8]>,
) -> Option<OrchestratorPhase> {
    match step_type {
        STEP_TYPE_TOOL_CALL => match tool_name? {
            "exit_plan_mode" => Some(OrchestratorPhase::Executor),
            "enter_plan_mode" => Some(OrchestratorPhase::Planner),
            _ => None,
        },
        STEP_TYPE_SYSTEM_MESSAGE => {
            let text = payload_blob.and_then(extract_step_payload_system_text)?;
            let trimmed = text.trim_start();
            if trimmed.starts_with("Plan mode is off") {
                Some(OrchestratorPhase::Executor)
            } else if trimmed.starts_with("Plan mode is on") || trimmed.starts_with("[plan review]")
            {
                Some(OrchestratorPhase::Planner)
            } else {
                None
            }
        }
        STEP_TYPE_USER_INPUT => Some(OrchestratorPhase::Planner),
        _ => None,
    }
}

fn scan_boundary_rows(
    mut step_rows: rusqlite::Rows<'_>,
    expected_conversation_id: Option<&str>,
) -> Option<(OrchestratorPhase, u64)> {
    while let Ok(Some(row)) = step_rows.next() {
        let (Ok(raw_idx), Ok(step_type)) = (row.get::<_, i64>(0), row.get::<_, i64>(1)) else {
            continue;
        };
        let Ok(idx) = u64::try_from(raw_idx) else {
            continue;
        };
        let meta = row
            .get::<_, Option<Vec<u8>>>(2)
            .ok()
            .flatten()
            .as_deref()
            .and_then(extract_step_phase_metadata);
        if is_foreign_cascade_id(
            meta.as_ref().and_then(|m| m.origin_cascade_id.as_deref()),
            expected_conversation_id,
        ) {
            continue;
        }
        let payload = row.get::<_, Option<Vec<u8>>>(3).ok().flatten();
        if let Some(phase) = classify_step_phase_transition(
            step_type,
            meta.as_ref().and_then(|m| m.tool_name.as_deref()),
            payload.as_deref(),
        ) {
            return Some((phase, idx));
        }
    }
    None
}

fn run_boundary_query(
    conn: &Connection,
    sql: &str,
    params: &[i64],
    expected_conversation_id: Option<&str>,
) -> Option<(OrchestratorPhase, u64)> {
    let mut stmt = conn.prepare(sql).ok()?;
    let rows = stmt.query(rusqlite::params_from_iter(params)).ok()?;
    scan_boundary_rows(rows, expected_conversation_id)
}

fn query_orchestrator_phase_boundary(
    conn: &Connection,
    expected_conversation_id: Option<&str>,
) -> Option<(OrchestratorPhase, u64)> {
    let min_after = |b: Option<(OrchestratorPhase, u64)>| {
        b.and_then(|(_, idx)| i64::try_from(idx).ok()).unwrap_or(-1)
    };
    // Stage 1a: newest own USER_INPUT (Planner) via pure reverse-index scan.
    let user_boundary = run_boundary_query(
        conn,
        "SELECT idx, step_type, metadata, NULL FROM steps \
         WHERE step_type = 14 AND (metadata IS NULL OR length(metadata) <= ?1) \
         ORDER BY idx DESC LIMIT 16",
        &[MAX_ORCH_STEP_BLOB_BYTES],
        expected_conversation_id,
    );
    // Stage 1b: system handoff messages strictly newer than `user_boundary`.
    let sys_boundary = run_boundary_query(
        conn,
        "SELECT idx, step_type, metadata, step_payload FROM steps \
         WHERE step_type = 101 AND idx > ?2 AND (metadata IS NULL OR length(metadata) <= ?1) \
           AND step_payload IS NOT NULL AND length(step_payload) <= ?1 \
         ORDER BY idx DESC LIMIT 256",
        &[MAX_ORCH_STEP_BLOB_BYTES, min_after(user_boundary)],
        expected_conversation_id,
    );
    let base_boundary = sys_boundary.or(user_boundary);
    // Stage 2: in-flight `exit_plan_mode`/`enter_plan_mode` tool calls newer than `base_boundary`.
    let tool_boundary = run_boundary_query(
        conn,
        "SELECT idx, step_type, metadata, NULL FROM steps \
         WHERE step_type = 132 AND idx > ?2 AND (metadata IS NULL OR length(metadata) <= ?1) \
         ORDER BY idx DESC LIMIT 256",
        &[MAX_ORCH_STEP_BLOB_BYTES, min_after(base_boundary)],
        expected_conversation_id,
    );
    tool_boundary.or(base_boundary)
}

pub(crate) fn query_conversation_snapshot_for_id(
    conn: &Connection,
    expected_conversation_id: Option<&str>,
    needs_metrics: bool,
    needs_orchestrator_phase: bool,
) -> (ConversationMetrics, ActiveOrchestratorTurn) {
    let mut metrics = ConversationMetrics::default();
    let mut active_turn = ActiveOrchestratorTurn::default();
    if !needs_metrics && !needs_orchestrator_phase {
        return (metrics, active_turn);
    }

    let boundary = needs_orchestrator_phase
        .then(|| query_orchestrator_phase_boundary(conn, expected_conversation_id))
        .flatten();
    active_turn.phase = boundary.map(|(phase, _)| phase);

    let Ok(mut gen_stmt) = conn
        .prepare("SELECT data FROM gen_metadata WHERE data IS NOT NULL ORDER BY idx DESC LIMIT 32")
    else {
        return (metrics, active_turn);
    };
    let Ok(mut gen_rows) = gen_stmt.query([]) else {
        return (metrics, active_turn);
    };

    let mut turns: Vec<TurnMetrics> = Vec::with_capacity(9);
    let mut own_rows_seen = 0usize;
    let mut retry_summary = RetryAnomalySummary::default();
    let mut phase_model_resolved = !needs_orchestrator_phase;

    while let Ok(Some(row)) = gen_rows.next() {
        let Ok(blob) = row.get::<_, Vec<u8>>(0) else {
            continue;
        };
        let Some(rec) = extract_gen_metadata_record(&blob) else {
            continue;
        };
        if is_foreign_cascade_id(rec.origin_cascade_id.as_deref(), expected_conversation_id) {
            continue;
        }

        if needs_metrics && own_rows_seen < 9 {
            own_rows_seen += 1;
            if let Some(tm) = rec.turn_metrics() {
                turns.push(tm);
            }
            metrics.max_context_tokens = metrics.max_context_tokens.or(rec.max_context_tokens);
            metrics.estimated_context_tokens = metrics
                .estimated_context_tokens
                .or(rec.estimated_context_tokens);
            for attempt in rec.retry_attempts.iter().rev() {
                record_retry_anomaly(&mut retry_summary, attempt);
            }
        }

        // Only bind a generation executed strictly after the boundary step so Planner's
        // exit_plan_mode turn cannot leak into the newly started Executor phase; if no step
        // boundary exists yet, bind the newest own gen_metadata model with `phase = None`.
        let after_boundary = boundary.is_none_or(|(_, phase_start_idx)| {
            rec.step_indices.iter().any(|&s| s > phase_start_idx)
        });
        if !phase_model_resolved
            && after_boundary
            && (rec.model_display_name.is_some() || rec.response_model.is_some())
        {
            active_turn.model_display_name = rec.model_display_name;
            active_turn.response_model = rec.response_model;
            phase_model_resolved = true;
        }

        let metrics_done = !needs_metrics || own_rows_seen >= 9;
        if metrics_done && phase_model_resolved {
            break;
        }
    }

    if needs_metrics {
        finalize_conversation_metrics(&mut metrics, &turns, retry_summary);
    }
    (metrics, active_turn)
}

/// Extracts requested conversation metrics and/or active Orchestrator turn in a single `gen_metadata` pass.
#[cfg(test)]
fn query_conversation_snapshot_from_conn(
    conn: &Connection,
    needs_metrics: bool,
    needs_orchestrator_phase: bool,
) -> (ConversationMetrics, ActiveOrchestratorTurn) {
    let expected_id = conn
        .path()
        .and_then(|p| conversation_id_from_db_path(Path::new(p)));
    query_conversation_snapshot_for_id(
        conn,
        expected_id.as_deref(),
        needs_metrics,
        needs_orchestrator_phase,
    )
}

#[cfg(test)]
pub(crate) fn query_active_orchestrator_turn_from_conn(
    conn: &Connection,
    expected_conversation_id: Option<&str>,
) -> ActiveOrchestratorTurn {
    query_conversation_snapshot_for_id(conn, expected_conversation_id, false, true).1
}

/// Resolves `<cli_dir>/conversations/<conversation_id>.db` and extracts conversation metrics
/// and/or active Orchestrator turn under seqlock verification.
pub(crate) fn query_conversation_snapshot_in(
    cli_dir: &Path,
    conversation_id: &str,
    needs_metrics: bool,
    needs_orchestrator_phase: bool,
) -> (ConversationMetrics, ActiveOrchestratorTurn) {
    let Some(db_path) = resolve_conversation_db_path(cli_dir, conversation_id) else {
        return (
            ConversationMetrics::default(),
            ActiveOrchestratorTurn::default(),
        );
    };
    read_db_with_seqlock(&db_path, |conn| {
        Some(query_conversation_snapshot_for_id(
            conn,
            Some(conversation_id),
            needs_metrics,
            needs_orchestrator_phase,
        ))
    })
    .map_or_default(|(snap, _)| snap)
}

/// Resolves `<cli_dir>/conversations/<conversation_id>.db` and extracts conversation metrics
/// under seqlock verification.
pub(crate) fn query_conversation_metadata_in(
    cli_dir: &Path,
    conversation_id: &str,
) -> ConversationMetrics {
    query_conversation_snapshot_in(cli_dir, conversation_id, true, false).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::protobuf::{
        encode_gen_blob, encode_speed_1s_blob, encode_step_system_payload,
        encode_step_tool_call_meta, GenBlobSpec, RetrySpec,
    };

    const UUID: &str = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    const PARENT_UUID: &str = "11111111-1111-4111-8111-111111111111";

    struct OrchDb(Connection);

    impl OrchDb {
        fn open(indexed: bool) -> Self {
            let conn = Connection::open_in_memory().unwrap();
            let idx = if indexed {
                "CREATE INDEX idx_steps_step_type ON steps(step_type, idx);"
            } else {
                ""
            };
            conn.execute_batch(&format!(
                "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
                 CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB);
                 {idx}"
            ))
            .unwrap();
            Self(conn)
        }

        fn step_raw(
            &self,
            idx: i64,
            ty: i64,
            tool: Option<&str>,
            origin: &str,
            body: Option<&str>,
        ) {
            let meta = encode_step_tool_call_meta(tool, Some(origin));
            let body = body.map(encode_step_system_payload);
            self.0
                .execute(
                    "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![idx, ty, meta, body],
                )
                .unwrap();
        }

        fn user(&self, idx: i64) {
            self.step_raw(idx, 14, None, UUID, None);
        }

        fn tool(&self, idx: i64, name: &str, body: Option<&str>) {
            self.step_raw(idx, 132, Some(name), UUID, body);
        }

        fn sys(&self, idx: i64, text: &str) {
            self.step_raw(idx, 101, None, UUID, Some(text));
        }

        fn fill(&self, start: i64, end_incl: i64, ty: i64, tool: Option<&str>, body: Option<&str>) {
            let meta = encode_step_tool_call_meta(tool, Some(UUID));
            let body = body.map(encode_step_system_payload);
            self.0
                .execute(
                    "WITH RECURSIVE cnt(x) AS (VALUES(?1) UNION ALL SELECT x + 1 FROM cnt WHERE x < ?2)
                     INSERT INTO steps (idx, step_type, metadata, step_payload)
                     SELECT x, ?3, ?4, ?5 FROM cnt",
                    rusqlite::params![start, end_incl, ty, meta, body],
                )
                .unwrap();
        }

        fn gen(&self, idx: i64, spec: GenBlobSpec<'_>) {
            insert_gen(&self.0, idx, &encode_gen_blob(spec));
        }

        fn assert_turn(
            &self,
            phase: Option<OrchestratorPhase>,
            disp: Option<&str>,
            resp: Option<&str>,
        ) {
            assert_eq!(
                query_active_orchestrator_turn_from_conn(&self.0, Some(UUID)),
                orch_turn(phase, disp, resp)
            );
        }
    }

    fn create_temp_conv_db() -> (tempfile::TempDir, Connection, &'static str) {
        let dir = tempfile::tempdir().unwrap();
        let conv_dir = dir.path().join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let conn = Connection::open(conv_dir.join(format!("{UUID}.db"))).unwrap();
        conn.execute(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
            [],
        )
        .unwrap();
        (dir, conn, UUID)
    }

    fn insert_gen(conn: &Connection, idx: i64, blob: &[u8]) {
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
            rusqlite::params![idx, blob],
        )
        .unwrap();
    }

    fn insert_gen_spec(conn: &Connection, idx: i64, spec: GenBlobSpec<'_>) {
        insert_gen(conn, idx, &encode_gen_blob(spec));
    }

    fn insert_speeds(conn: &Connection, start_idx: i64, speeds: &[u64]) {
        for (i, &s) in speeds.iter().enumerate() {
            insert_gen(conn, start_idx + i as i64, &encode_speed_1s_blob(s));
        }
    }

    fn orch_turn(
        phase: Option<OrchestratorPhase>,
        disp: Option<&str>,
        resp: Option<&str>,
    ) -> ActiveOrchestratorTurn {
        ActiveOrchestratorTurn {
            phase,
            model_display_name: disp.map(str::to_string),
            response_model: resp.map(str::to_string),
        }
    }

    fn explain_plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ")
    }

    #[test]
    fn uuid_validation() {
        assert!(is_valid_uuid(UUID));
        assert!(is_valid_uuid("8D0371E1-5A05-423B-A8BC-ED75995F9A8B"));
        assert!(!is_valid_uuid("------------------------------------"));
        assert!(!is_valid_uuid("8d0371e15a05-423b-a8bc-ed75995f9a8b0"));
        assert!(!is_valid_uuid("8d0371e1-5a05-423b-a8bc-ed75995f9a8g"));
    }

    #[test]
    fn query_real_sqlite_db_in_temp_dir() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let spec = GenBlobSpec {
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        };
        insert_gen_spec(&conn, 1, spec);
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        assert_eq!(reader.conversation_metrics(uuid).speed, Some(50.0));
        assert_eq!(reader.conversation_metrics("invalid").speed, None);
    }

    #[test]
    fn falls_back_when_newest_row_is_incomplete() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let spec = GenBlobSpec {
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        };
        insert_gen_spec(&conn, 1, spec);
        insert_gen(&conn, 2, &[0x12, 0x00]);
        drop(conn);

        let meta = SqliteConversationReader::new(dir.path()).conversation_metrics(uuid);
        assert_eq!(meta.speed, Some(50.0));
    }

    #[test]
    fn median_speed_odd_nine_turns_and_weighted_five_turns() {
        let (dir, conn, uuid) = create_temp_conv_db();
        insert_speeds(&conn, 0, &[5, 10, 20, 30, 40, 80, 90, 100, 110, 120]);
        drop(conn);

        let m = SqliteConversationReader::new(dir.path()).conversation_metrics(uuid);
        assert_eq!(m.speed, Some(100.0));
        assert_eq!(m.median_speed, Some(80.0));
        assert_eq!(m.last_turn_speed, Some(120.0));
    }

    #[test]
    fn median_speed_even_turns_averages_middle_two() {
        let (dir, conn, uuid) = create_temp_conv_db();
        insert_speeds(&conn, 1, &[100, 20, 60, 40]);
        drop(conn);

        let m = SqliteConversationReader::new(dir.path()).conversation_metrics(uuid);
        assert_eq!((m.median_speed, m.speed), (Some(50.0), Some(55.0)));
    }

    #[test]
    fn populates_estimated_context_and_thinking_tokens() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let s1 = GenBlobSpec {
            output_tok: 350,
            thinking_tok: 250,
            dur_secs: 2,
            ..Default::default()
        };
        let s2 = GenBlobSpec {
            estimated_context_tokens: 64_000,
            max_context_tokens: 512_000,
            ..Default::default()
        };
        insert_gen_spec(&conn, 1, s1);
        insert_gen_spec(&conn, 2, s2);
        drop(conn);

        let m = SqliteConversationReader::new(dir.path()).conversation_metrics(uuid);
        assert_eq!(m.estimated_context_tokens, Some(64_000));
        assert_eq!(m.max_context_tokens, Some(512_000));
        assert_eq!((m.thinking_tokens, m.speed), (Some(250), Some(175.0)));
    }

    #[test]
    fn compute_median_handles_empty_odd_and_even() {
        assert_eq!(compute_median(&[]), None);
        assert_eq!(compute_median(&[30.0, 10.0, 20.0]), Some(20.0));
        assert_eq!(compute_median(&[40.0, 10.0, 20.0, 30.0]), Some(25.0));
    }

    #[test]
    fn resolve_conversation_db_path_falls_back_to_lowercase_uuid() {
        let (dir, conn, uuid) = create_temp_conv_db();
        drop(conn);
        let cli_dir = dir.path();

        let exact = resolve_conversation_db_path(cli_dir, uuid).unwrap();
        let upper = resolve_conversation_db_path(cli_dir, &uuid.to_ascii_uppercase()).unwrap();
        assert_eq!(exact, upper);
        assert!(resolve_conversation_db_path(cli_dir, "not-a-uuid").is_none());
    }

    #[test]
    fn resolve_conversation_db_path_accepts_regular_sidecars_and_rejects_non_files() {
        let (dir, conn, uuid) = create_temp_conv_db();
        drop(conn);
        let conv_dir = dir.path().join("conversations");

        fs::write(conv_dir.join(format!("{uuid}.db-wal")), b"wal").unwrap();
        fs::write(conv_dir.join(format!("{uuid}.db-shm")), b"shm").unwrap();
        assert!(resolve_conversation_db_path(dir.path(), uuid).is_some());

        fs::create_dir(conv_dir.join(format!("{PARENT_UUID}.db"))).unwrap();
        assert!(resolve_conversation_db_path(dir.path(), PARENT_UUID).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_conversation_db_path_rejects_symlinks_for_dir_db_and_sidecars() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("cli");
        let conv = cli.join("conversations");
        let ext = dir.path().join("external");
        fs::create_dir_all(&conv).unwrap();
        fs::create_dir_all(&ext).unwrap();

        let target_db = ext.join("target.db");
        let target_sc = ext.join("sidecar");
        fs::write(&target_db, b"sqlite").unwrap();
        fs::write(&target_sc, b"sidecar").unwrap();
        let touch = |name: &str| fs::write(conv.join(name), b"sqlite").unwrap();

        // Symlinked <uuid>.db is rejected (exact and uppercase lookup).
        let sym_u = "22222222-2222-4222-8222-222222222222";
        symlink(&target_db, conv.join(format!("{sym_u}.db"))).unwrap();
        assert!(resolve_conversation_db_path(&cli, sym_u).is_none());
        assert!(resolve_conversation_db_path(&cli, &sym_u.to_ascii_uppercase()).is_none());

        // Real <uuid>.db with symlinked -wal or -shm sidecar is rejected.
        let wal_u = "33333333-3333-4333-8333-333333333333";
        touch(&format!("{wal_u}.db"));
        symlink(&target_sc, conv.join(format!("{wal_u}.db-wal"))).unwrap();
        assert!(resolve_conversation_db_path(&cli, wal_u).is_none());

        let shm_u = "44444444-4444-4444-8444-444444444444";
        touch(&format!("{shm_u}.db"));
        symlink(&target_sc, conv.join(format!("{shm_u}.db-shm"))).unwrap();
        assert!(resolve_conversation_db_path(&cli, shm_u).is_none());

        // Symlinked conversations/ directory is rejected.
        let sym_cli = dir.path().join("sym_cli");
        let real_conv = dir.path().join("real_conv");
        fs::create_dir_all(&sym_cli).unwrap();
        fs::create_dir_all(&real_conv).unwrap();
        let ok_u = "55555555-5555-4555-8555-555555555555";
        fs::write(real_conv.join(format!("{ok_u}.db")), b"sqlite").unwrap();
        symlink(&real_conv, sym_cli.join("conversations")).unwrap();
        assert!(resolve_conversation_db_path(&sym_cli, ok_u).is_none());

        // Uppercase symlink or poisoned sidecar must never fall back to a lowercase real DB.
        let m_low = "66666666-6666-4666-8666-66666666666a";
        let m_up = m_low.to_ascii_uppercase();
        touch(&format!("{m_low}.db"));
        symlink(&target_db, conv.join(format!("{m_up}.db"))).unwrap();
        assert!(resolve_conversation_db_path(&cli, &m_up).is_none());

        let wm_low = "77777777-7777-4777-8777-77777777777b";
        let wm_up = wm_low.to_ascii_uppercase();
        touch(&format!("{wm_low}.db"));
        touch(&format!("{wm_up}.db"));
        symlink(&target_sc, conv.join(format!("{wm_up}.db-wal"))).unwrap();
        assert!(resolve_conversation_db_path(&cli, &wm_up).is_none());

        // Missing DB with clean sidecars is Missing; dangling symlink & poisoned missing are Unsafe.
        let missing = conv.join("absent.db");
        assert!(matches!(inspect_sqlite_path(&missing), PathCheck::Missing));
        assert!(!is_safe_sqlite_file(&missing));

        let dangling = conv.join("dangling.db");
        symlink(ext.join("does_not_exist.db"), &dangling).unwrap();
        assert!(matches!(inspect_sqlite_path(&dangling), PathCheck::Unsafe));

        let poisoned = conv.join("poisoned_missing.db");
        symlink(&target_sc, sidecar_path(&poisoned, "-wal")).unwrap();
        assert!(matches!(inspect_sqlite_path(&poisoned), PathCheck::Unsafe));
    }

    #[test]
    fn query_conversation_metadata_skips_foreign_fork_rows_and_tracks_retry_anomaly() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let r1 = RetrySpec {
            error: Some("HTTP 429 rate limit"),
            reason_code: 429,
            delay_secs: 1,
            ..Default::default()
        };
        let r2 = RetrySpec {
            error: Some("HTTP 503 overloaded"),
            reason_code: 503,
            delay_secs: 2,
            delay_nanos: 500_000_000,
            ..Default::default()
        };
        let r3 = RetrySpec {
            error: Some("HTTP 500 internal"),
            reason_code: 500,
            delay_secs: 9,
            ..Default::default()
        };

        insert_gen_spec(
            &conn,
            1,
            GenBlobSpec {
                origin_cascade_id: Some(uuid),
                output_tok: 200,
                dur_secs: 2,
                ttft_secs: 1,
                max_context_tokens: 256_000,
                estimated_context_tokens: 32_000,
                retry_records: vec![r1, r2],
                ..Default::default()
            },
        );
        insert_gen_spec(
            &conn,
            2,
            GenBlobSpec {
                origin_cascade_id: Some(PARENT_UUID),
                output_tok: 900,
                dur_secs: 1,
                max_context_tokens: 999_000,
                estimated_context_tokens: 888_000,
                retry_records: vec![r3],
                ..Default::default()
            },
        );
        drop(conn);

        let m = SqliteConversationReader::new(dir.path()).conversation_metrics(uuid);
        assert_eq!(m.speed, Some(100.0));
        assert_eq!(
            (m.max_context_tokens, m.estimated_context_tokens),
            (Some(256_000), Some(32_000))
        );
        let a = m.retry_anomaly.unwrap();
        assert_eq!(
            (a.retry_count, a.retries_429, a.retries_503, a.retries_other),
            (2, 1, 1, 0)
        );
        assert!((a.total_retry_delay_secs - 3.5).abs() < 1e-6);
        assert_eq!(a.latest_class, RetryStatusClass::Capacity503);
        assert_eq!(a.latest_status_code, Some(503));
    }

    #[test]
    fn query_active_orchestrator_turn_tracks_planner_executor_transitions_and_ignores_tool_arg_mentions(
    ) {
        let db = OrchDb::open(false);
        let p_disp = Some("Gemini 4 Carbon (High)");
        let p_resp = Some("gemini-4-carbon");
        let e_disp = Some("Claude Sonnet 5.5 (Medium)");
        let e_resp = Some("claude-sonnet-5-5");
        let gen_for = |step, disp, resp| GenBlobSpec {
            origin_cascade_id: Some(UUID),
            step_indices: vec![step],
            disp_name: disp,
            resp_model: resp,
            ..Default::default()
        };

        // Missing boundary yields empty turn.
        db.assert_turn(None, None, None);

        // User input starts Planner; Planner generation covers step 1.
        db.user(0);
        db.gen(0, gen_for(1, p_disp, p_resp));
        db.assert_turn(Some(OrchestratorPhase::Planner), p_disp, p_resp);

        // Transition to Executor before its first gen_metadata row must NOT inherit Planner model.
        db.tool(2, "exit_plan_mode", None);
        db.sys(3, "Plan mode is off. Execute.");
        db.assert_turn(Some(OrchestratorPhase::Executor), None, None);

        // Foreign [plan review] step must be ignored; Executor gen at step 4 resolves Executor model.
        db.step_raw(
            4,
            101,
            None,
            PARENT_UUID,
            Some("[plan review] Plan mode is on"),
        );
        db.gen(1, gen_for(4, e_disp, e_resp));
        db.assert_turn(Some(OrchestratorPhase::Executor), e_disp, e_resp);

        // Tool payload mentioning enter_plan_mode, "[plan review due]", and model-less gen keep Executor.
        db.tool(5, "run_command", Some("[plan review] enter_plan_mode"));
        db.sys(6, "[plan review due] 30 invocations...");
        db.gen(2, gen_for(6, None, None));
        db.assert_turn(Some(OrchestratorPhase::Executor), e_disp, e_resp);

        // Actual step 101 "[plan review]" returns phase to Planner without leaking stale Executor gen.
        db.sys(7, "[plan review] Plan mode is on");
        db.assert_turn(Some(OrchestratorPhase::Planner), None, None);

        // Single-pass snapshot returns BOTH session metadata and active turn cleanly.
        db.sys(8, "Plan mode is off. Resume executor.");
        db.gen(
            3,
            GenBlobSpec {
                output_tok: 120,
                dur_secs: 2,
                max_context_tokens: 200_000,
                ..gen_for(9, e_disp, e_resp)
            },
        );
        let (snap_meta, snap_turn) = query_conversation_snapshot_from_conn(&db.0, true, true);
        assert_eq!(
            (snap_meta.speed, snap_meta.max_context_tokens),
            (Some(60.0), Some(200_000))
        );
        assert_eq!(
            snap_turn,
            orch_turn(Some(OrchestratorPhase::Executor), e_disp, e_resp)
        );

        // Executor phase stays intact even after >600 regular tool calls following step 8.
        db.fill(10, 620, 132, Some("run_command"), None);
        db.assert_turn(Some(OrchestratorPhase::Executor), e_disp, e_resp);

        // Without step boundaries, gen_metadata-only DB surfaces the live executed model with `phase = None`.
        db.0.execute("DELETE FROM steps", []).unwrap();
        db.assert_turn(None, e_disp, e_resp);
    }

    #[test]
    fn large_gen_metadata_and_plan_mode_on_step_resolve_active_model() {
        let db = OrchDb::open(false);
        db.tool(1, "exit_plan_mode", None);
        db.sys(2, "Plan mode is on. Revise plan.");
        db.fill(3, 270, 132, Some("run_command"), None);

        let padding = "x".repeat(300_000);
        let large_blob = encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(UUID),
            step_indices: vec![271],
            disp_name: Some("Gemini 4 Carbon (High)"),
            resp_model: Some("gemini-4-carbon"),
            request_id: Some(&padding),
            ..Default::default()
        });
        assert!(large_blob.len() > MAX_ORCH_STEP_BLOB_BYTES as usize);
        insert_gen(&db.0, 0, &large_blob);
        db.assert_turn(
            Some(OrchestratorPhase::Planner),
            Some("Gemini 4 Carbon (High)"),
            Some("gemini-4-carbon"),
        );
    }

    #[test]
    fn open_quiescent_or_readonly_db_leaves_no_wal_or_shm_sidecars_on_closed_wal_db() {
        let dir = tempfile::tempdir().unwrap();
        let special = dir.path().join("dir with #hash?query%20");
        fs::create_dir_all(&special).unwrap();
        let db_path = special.join("closed.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             INSERT INTO gen_metadata (idx, data) VALUES (1, X'0102');",
        )
        .unwrap();
        drop(conn);

        assert!(
            !sidecar_path(&db_path, "-wal").exists() && !sidecar_path(&db_path, "-shm").exists()
        );
        let ready = inspect_ready_sqlite_db(&db_path).unwrap();
        assert!(ready.quiescent && ready.fingerprint.change_counter.is_some());

        let (ro, used_immutable) = open_quiescent_or_readonly_db(&ready).unwrap();
        assert!(used_immutable);
        let count: i64 = ro
            .query_row("SELECT COUNT(*) FROM gen_metadata", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(ro);
        assert!(
            !sidecar_path(&db_path, "-wal").exists() && !sidecar_path(&db_path, "-shm").exists()
        );

        // Even a 0-byte -wal sidecar (live open connection after TRUNCATE checkpoint) must NOT use immutable=1.
        fs::write(sidecar_path(&db_path, "-wal"), []).unwrap();
        let live_ready = inspect_ready_sqlite_db(&db_path).unwrap();
        assert!(!live_ready.quiescent);
        let (live_conn, live_immutable) = open_quiescent_or_readonly_db(&live_ready).unwrap();
        assert!(!live_immutable);
        drop(live_conn);
    }

    #[test]
    fn orchestrator_phase_survives_100_swarm_system_messages_with_zero_temp_btree() {
        let db = OrchDb::open(true);

        // Verify Stage 1a and Stage 1b plans use idx_steps_step_type with zero TEMP B-TREE.
        let p1a = explain_plan(&db.0, "SELECT idx, step_type, metadata, NULL FROM steps WHERE step_type = 14 ORDER BY idx DESC LIMIT 16");
        assert!(!p1a.contains("TEMP B-TREE"), "Stage 1a: {p1a}");
        let p1b = explain_plan(&db.0, "SELECT idx, step_type, metadata, step_payload FROM steps WHERE step_type = 101 AND idx > 0 ORDER BY idx DESC LIMIT 256");
        assert!(!p1b.contains("TEMP B-TREE"), "Stage 1b: {p1b}");

        // User input (Planner) at idx 1, followed by 100 consecutive [swarm] board messages.
        db.user(1);
        db.fill(2, 101, 101, None, Some("[swarm] new board message #5"));
        db.assert_turn(Some(OrchestratorPhase::Planner), None, None);

        // Transition to Executor ("Plan mode is off") at idx 102, followed by 100 more [swarm] messages.
        db.sys(102, "Plan mode is off. Execute.");
        db.fill(103, 202, 101, None, Some("[swarm] new board message #99"));
        db.gen(
            1,
            GenBlobSpec {
                origin_cascade_id: Some(UUID),
                step_indices: vec![103],
                disp_name: Some("Claude Sonnet 5.5 (Medium)"),
                resp_model: Some("claude-sonnet-5-5"),
                ..Default::default()
            },
        );
        db.assert_turn(
            Some(OrchestratorPhase::Executor),
            Some("Claude Sonnet 5.5 (Medium)"),
            Some("claude-sonnet-5-5"),
        );
    }
}
