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
    extract_gen_metadata_summary, extract_step_payload_system_text, extract_step_phase_metadata,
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

/// Classification of a single path inspected via `symlink_metadata` (without following links).
enum RegularFilePresence {
    Present(fs::Metadata),
    Missing,
    Unsafe,
}

fn inspect_regular_file(path: &Path) -> RegularFilePresence {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() || !ft.is_file() {
                RegularFilePresence::Unsafe
            } else {
                RegularFilePresence::Present(meta)
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => RegularFilePresence::Missing,
        Err(_) => RegularFilePresence::Unsafe,
    }
}

/// Verified `-wal`/`-shm` sidecar metadata with 0-byte WAL timestamps normalized to `0`.
struct SidecarInspection {
    wal_absent: bool,
    shm_absent: bool,
    wal_mtime_secs: i64,
    wal_mtime_nanos: u32,
    wal_ctime_secs: i64,
    wal_ctime_nanos: u32,
    wal_size_bytes: u64,
}

/// Inspects `<db_path>-shm` and `<db_path>-wal` without following symlinks, normalizing idle
/// 0-byte `-wal` timestamps to `0` so AGY startup touching empty WAL files does not invalidate caches.
fn inspect_wal_shm_sidecars(db_path: &Path) -> Option<SidecarInspection> {
    let shm_absent = match inspect_regular_file(&sidecar_path(db_path, "-shm")) {
        RegularFilePresence::Present(_) => false,
        RegularFilePresence::Missing => true,
        RegularFilePresence::Unsafe => return None,
    };
    let (
        wal_absent,
        wal_mtime_secs,
        wal_mtime_nanos,
        wal_ctime_secs,
        wal_ctime_nanos,
        wal_size_bytes,
    ) = match inspect_regular_file(&sidecar_path(db_path, "-wal")) {
        RegularFilePresence::Present(wal_meta) if wal_meta.len() > 0 => {
            let (mtime_secs, mtime_nanos) = modified_timestamp(&wal_meta);
            let (ctime_secs, ctime_nanos) = status_change_timestamp(&wal_meta);
            (
                false,
                mtime_secs,
                mtime_nanos,
                ctime_secs,
                ctime_nanos,
                wal_meta.len(),
            )
        }
        RegularFilePresence::Present(_) => (false, 0, 0, 0, 0, 0),
        RegularFilePresence::Missing => (true, 0, 0, 0, 0, 0),
        RegularFilePresence::Unsafe => return None,
    };
    Some(SidecarInspection {
        wal_absent,
        shm_absent,
        wal_mtime_secs,
        wal_mtime_nanos,
        wal_ctime_secs,
        wal_ctime_nanos,
        wal_size_bytes,
    })
}

/// Safety classification for a SQLite database file and its `-wal`/`-shm` sidecars.
#[derive(Debug)]
enum SqlitePathStatus {
    /// Regular non-symlink database file whose `-wal`/`-shm` sidecars are absent or regular files.
    Valid(fs::Metadata),
    /// Database file is absent and its `-wal`/`-shm` sidecars are absent or regular files.
    Missing,
    /// Database path or a `-wal`/`-shm` sidecar is a symlink, non-regular file, or unreadable.
    Unsafe,
}

/// Inspects `db_path` and its `-wal`/`-shm` sidecars without following symlinks.
fn inspect_sqlite_path(db_path: &Path) -> SqlitePathStatus {
    let base = match inspect_regular_file(db_path) {
        RegularFilePresence::Present(meta) => SqlitePathStatus::Valid(meta),
        RegularFilePresence::Missing => SqlitePathStatus::Missing,
        RegularFilePresence::Unsafe => return SqlitePathStatus::Unsafe,
    };
    if inspect_wal_shm_sidecars(db_path).is_none() {
        return SqlitePathStatus::Unsafe;
    }
    base
}

/// Returns `db_path`'s `symlink_metadata` when `db_path` is a safe regular file with safe sidecars.
pub(crate) fn safe_sqlite_metadata(db_path: &Path) -> Option<fs::Metadata> {
    match inspect_sqlite_path(db_path) {
        SqlitePathStatus::Valid(meta) => Some(meta),
        SqlitePathStatus::Missing | SqlitePathStatus::Unsafe => None,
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
    let mut dbs = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(stem) = name_str.strip_suffix(".db") else {
            continue;
        };
        if !is_valid_uuid(stem) {
            continue;
        }
        let path = entry.path();
        let Some(metadata) = safe_sqlite_metadata(&path) else {
            continue;
        };
        dbs.push(DiscoveredConversationDb {
            conversation_id: stem.to_ascii_lowercase(),
            path,
            metadata,
        });
    }
    Ok(dbs)
}

/// Resolution status for `<cli_dir>/conversations/<conversation_id>.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConversationDbResolution {
    /// Regular non-symlink database file with safe sidecars.
    Valid(PathBuf),
    /// Database file is genuinely absent (and exact-case sidecars are absent/regular).
    Missing,
    /// Invalid UUID, symlinked `conversations/` dir, symlinked `.db`/sidecar, or unreadable metadata.
    Unsafe,
}

/// Resolves `<cli_dir>/conversations/<conversation_id>.db`, distinguishing `Missing` from `Unsafe`
/// so callers never treat rejected symlink paths as absent databases.
pub(crate) fn resolve_conversation_db_status(
    cli_dir: &Path,
    conversation_id: &str,
) -> ConversationDbResolution {
    if !is_valid_uuid(conversation_id) {
        return ConversationDbResolution::Unsafe;
    }
    let conv_dir = cli_dir.join("conversations");
    match fs::symlink_metadata(&conv_dir) {
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() || !ft.is_dir() {
                return ConversationDbResolution::Unsafe;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return ConversationDbResolution::Missing;
        }
        Err(_) => return ConversationDbResolution::Unsafe,
    }
    let exact = conv_dir.join(format!("{conversation_id}.db"));
    match inspect_sqlite_path(&exact) {
        SqlitePathStatus::Valid(_) => ConversationDbResolution::Valid(exact),
        SqlitePathStatus::Unsafe => ConversationDbResolution::Unsafe,
        SqlitePathStatus::Missing => {
            let lower = conversation_id.to_ascii_lowercase();
            if lower == conversation_id {
                ConversationDbResolution::Missing
            } else {
                let candidate = conv_dir.join(format!("{lower}.db"));
                match inspect_sqlite_path(&candidate) {
                    SqlitePathStatus::Valid(_) => ConversationDbResolution::Valid(candidate),
                    SqlitePathStatus::Missing => ConversationDbResolution::Missing,
                    SqlitePathStatus::Unsafe => ConversationDbResolution::Unsafe,
                }
            }
        }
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
        ConversationDbResolution::Valid(path) => Some(path),
        ConversationDbResolution::Missing | ConversationDbResolution::Unsafe => None,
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
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let is_hyphen_pos = matches!(i, 8 | 13 | 18 | 23);
        if is_hyphen_pos {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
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
        self.db_mtime_secs == other.db_mtime_secs
            && self.db_mtime_nanos == other.db_mtime_nanos
            && self.db_ctime_secs == other.db_ctime_secs
            && self.db_ctime_nanos == other.db_ctime_nanos
            && self.db_size_bytes == other.db_size_bytes
            && self.wal_mtime_secs == other.wal_mtime_secs
            && self.wal_mtime_nanos == other.wal_mtime_nanos
            && self.wal_ctime_secs == other.wal_ctime_secs
            && self.wal_ctime_nanos == other.wal_ctime_nanos
            && self.wal_size_bytes == other.wal_size_bytes
            && match (self.change_counter, other.change_counter) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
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
    sidecars: &SidecarInspection,
    change_counter: Option<u32>,
) -> DbFileFingerprint {
    let (db_mtime_secs, db_mtime_nanos) = modified_timestamp(db_meta);
    let (db_ctime_secs, db_ctime_nanos) = status_change_timestamp(db_meta);
    DbFileFingerprint {
        db_mtime_secs,
        db_mtime_nanos,
        db_ctime_secs,
        db_ctime_nanos,
        db_size_bytes: db_meta.len(),
        change_counter,
        wal_mtime_secs: sidecars.wal_mtime_secs,
        wal_mtime_nanos: sidecars.wal_mtime_nanos,
        wal_ctime_secs: sidecars.wal_ctime_secs,
        wal_ctime_nanos: sidecars.wal_ctime_nanos,
        wal_size_bytes: sidecars.wal_size_bytes,
    }
}

/// Computes an `lstat`-only [`DbFileFingerprint`] (zero `openat` calls on the `.db` file)
/// for fast cache validation while rejecting symlinked DBs or `-wal`/`-shm` sidecars.
pub(crate) fn db_file_fingerprint(db_path: &Path) -> Option<DbFileFingerprint> {
    let RegularFilePresence::Present(db_meta) = inspect_regular_file(db_path) else {
        return None;
    };
    let sidecars = inspect_wal_shm_sidecars(db_path)?;
    Some(build_db_fingerprint(&db_meta, &sidecars, None))
}

/// Single-pass zero-lock SQLite readiness inspection (`4` `lstat`s + `100B` header read),
/// capturing `DbFileFingerprint` (including `header[24..28]` `change_counter`) and WAL absence.
pub(crate) fn inspect_ready_sqlite_db(db_path: &Path) -> Option<ReadySqliteDb> {
    let RegularFilePresence::Present(db_meta) = inspect_regular_file(db_path) else {
        return None;
    };
    if db_meta.len() < SQLITE_HEADER_BYTES as u64 {
        return None;
    }
    let sidecars = inspect_wal_shm_sidecars(db_path)?;
    match inspect_regular_file(&sidecar_path(db_path, "-journal")) {
        RegularFilePresence::Present(journal_meta) if journal_meta.len() > 0 => return None,
        RegularFilePresence::Unsafe => return None,
        RegularFilePresence::Present(_) | RegularFilePresence::Missing => {}
    }

    let mut file = fs::File::open(db_path).ok()?;
    let mut header = [0u8; SQLITE_HEADER_BYTES];
    file.read_exact(&mut header).ok()?;
    if &header[0..16] != SQLITE_MAGIC_PREFIX {
        return None;
    }

    let change_counter = u32::from_be_bytes([header[24], header[25], header[26], header[27]]);
    let page_count = u32::from_be_bytes([header[28], header[29], header[30], header[31]]);
    let schema_cookie = u32::from_be_bytes([header[40], header[41], header[42], header[43]]);
    if !(page_count >= 2 && schema_cookie > 0) && sidecars.wal_size_bytes <= SQLITE_WAL_HEADER_BYTES
    {
        return None;
    }

    Some(ReadySqliteDb {
        path: db_path.to_path_buf(),
        fingerprint: build_db_fingerprint(&db_meta, &sidecars, Some(change_counter)),
        quiescent: sidecars.wal_absent && sidecars.shm_absent,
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
    let before = inspect_ready_sqlite_db(db_path)?;
    let (conn, used_immutable) = open_quiescent_or_readonly_db(&before).ok()?;
    let first = reader(&conn);
    drop(conn);

    if let Some(val) = first {
        let after = inspect_ready_sqlite_db(db_path);
        if after
            .as_ref()
            .is_some_and(|a| a.fingerprint == before.fingerprint)
        {
            return Some((val, Some(before.fingerprint)));
        }
        if !used_immutable {
            return Some((val, None));
        }
    } else if !used_immutable {
        return None;
    }

    // Retry once via standard read-only open after an immutable=1 miss or concurrent mutation.
    let retry_before = inspect_ready_sqlite_db(db_path)?;
    let conn = open_readonly_db_from_ready(&retry_before).ok()?;
    let val = reader(&conn)?;
    drop(conn);
    let retry_after = inspect_ready_sqlite_db(db_path);
    let verified_fp = retry_after
        .as_ref()
        .is_some_and(|a| a.fingerprint == retry_before.fingerprint)
        .then_some(retry_before.fingerprint);
    Some((val, verified_fp))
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
    match attempt.status_class {
        RetryStatusClass::RateLimit429 => {
            summary.retries_429 = summary.retries_429.saturating_add(1);
        }
        RetryStatusClass::Capacity503 => {
            summary.retries_503 = summary.retries_503.saturating_add(1);
        }
        _ => {
            summary.retries_other = summary.retries_other.saturating_add(1);
        }
    }
    if let Some(delay) = attempt
        .retry_delay_secs
        .filter(|d| d.is_finite() && *d > 0.0)
    {
        summary.total_retry_delay_secs += delay;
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

    let total_tokens: u64 = turns
        .iter()
        .take(5)
        .map(|t| t.output_tokens)
        .fold(0u64, u64::saturating_add);
    let total_secs: f64 = turns.iter().take(5).map(|t| t.decode_secs).sum();
    if total_secs > 0.0 {
        metrics.speed = Some((total_tokens as f64) / total_secs);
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
        STEP_TYPE_TOOL_CALL => match tool_name {
            Some("exit_plan_mode") => Some(OrchestratorPhase::Executor),
            Some("enter_plan_mode") => Some(OrchestratorPhase::Planner),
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
        let Ok(idx) = row.get::<_, i64>(0).and_then(|v| {
            u64::try_from(v).map_err(|_| {
                rusqlite::Error::InvalidColumnType(0, "idx".into(), rusqlite::types::Type::Integer)
            })
        }) else {
            continue;
        };
        let Ok(step_type) = row.get::<_, i64>(1) else {
            continue;
        };
        let meta_blob: Option<Vec<u8>> = row.get(2).ok().flatten();
        let meta = meta_blob.as_deref().and_then(extract_step_phase_metadata);
        if is_foreign_cascade_id(
            meta.as_ref().and_then(|m| m.origin_cascade_id.as_deref()),
            expected_conversation_id,
        ) {
            continue;
        }
        let payload_blob: Option<Vec<u8>> = row.get(3).ok().flatten();
        if let Some(phase) = classify_step_phase_transition(
            step_type,
            meta.as_ref().and_then(|m| m.tool_name.as_deref()),
            payload_blob.as_deref(),
        ) {
            return Some((phase, idx));
        }
    }
    None
}

fn query_orchestrator_phase_boundary(
    conn: &Connection,
    expected_conversation_id: Option<&str>,
) -> Option<(OrchestratorPhase, u64)> {
    // Stage 1a: anchor the newest own USER_INPUT (Planner) via pure reverse-index scan on
    // `idx_steps_step_type(step_type, idx)` (zero TEMP B-TREE, immune to step_type=101 floods).
    let user_boundary = conn
        .prepare(
            "SELECT idx, step_type, metadata, NULL
             FROM steps
             WHERE step_type = 14
               AND (metadata IS NULL OR length(metadata) <= ?1)
             ORDER BY idx DESC
             LIMIT 16",
        )
        .ok()
        .and_then(|mut stmt| {
            stmt.query([MAX_ORCH_STEP_BLOB_BYTES])
                .ok()
                .and_then(|rows| scan_boundary_rows(rows, expected_conversation_id))
        });

    // Stage 1b: scan system handoff messages strictly newer than `user_boundary` via pure
    // reverse-index scan (zero TEMP B-TREE) so Swarm board notifications cannot evict USER_INPUT.
    let user_min_idx = user_boundary
        .and_then(|(_, idx)| i64::try_from(idx).ok())
        .unwrap_or(-1);
    let sys_boundary = conn
        .prepare(
            "SELECT idx, step_type, metadata, step_payload
             FROM steps
             WHERE step_type = 101
               AND idx > ?2
               AND (metadata IS NULL OR length(metadata) <= ?1)
               AND step_payload IS NOT NULL
               AND length(step_payload) <= ?1
             ORDER BY idx DESC
             LIMIT 256",
        )
        .ok()
        .and_then(|mut stmt| {
            stmt.query([MAX_ORCH_STEP_BLOB_BYTES, user_min_idx])
                .ok()
                .and_then(|rows| scan_boundary_rows(rows, expected_conversation_id))
        });
    let base_boundary = sys_boundary.or(user_boundary);

    // Stage 2: check only tool calls strictly newer than `base_boundary` so an in-flight
    // `exit_plan_mode` / `enter_plan_mode` before its system message lands still takes effect.
    let min_idx = base_boundary
        .and_then(|(_, idx)| i64::try_from(idx).ok())
        .unwrap_or(-1);
    let tool_boundary = conn
        .prepare(
            "SELECT idx, step_type, metadata, NULL
             FROM steps
             WHERE step_type = 132
               AND idx > ?2
               AND (metadata IS NULL OR length(metadata) <= ?1)
             ORDER BY idx DESC
             LIMIT 256",
        )
        .ok()
        .and_then(|mut stmt| {
            stmt.query([MAX_ORCH_STEP_BLOB_BYTES, min_idx])
                .ok()
                .and_then(|rows| scan_boundary_rows(rows, expected_conversation_id))
        });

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
        let Some(summary) = extract_gen_metadata_summary(&blob) else {
            continue;
        };
        if is_foreign_cascade_id(
            summary.origin_cascade_id.as_deref(),
            expected_conversation_id,
        ) {
            continue;
        }

        if needs_metrics && own_rows_seen < 9 {
            own_rows_seen += 1;
            if let Some(tm) = summary.turn {
                turns.push(tm);
            }
            metrics.max_context_tokens = metrics.max_context_tokens.or(summary.max_context_tokens);
            metrics.estimated_context_tokens = metrics
                .estimated_context_tokens
                .or(summary.estimated_context_tokens);
            for attempt in summary.retry_attempts.iter().rev() {
                record_retry_anomaly(&mut retry_summary, attempt);
            }
        }

        // Only bind a generation executed strictly after the boundary step so Planner's
        // exit_plan_mode turn cannot leak into the newly started Executor phase; if no step
        // boundary exists yet, bind the newest own gen_metadata model with `phase = None`.
        let after_boundary = boundary.is_none_or(|(_, phase_start_idx)| {
            summary.step_indices.iter().any(|&s| s > phase_start_idx)
        });
        if !phase_model_resolved
            && after_boundary
            && (summary.model_display_name.is_some() || summary.response_model.is_some())
        {
            active_turn.model_display_name = summary.model_display_name;
            active_turn.response_model = summary.response_model;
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
    use crate::agy::protobuf::{encode_gen_blob, encode_speed_1s_blob, GenBlobSpec};

    #[test]
    fn uuid_validation() {
        assert!(is_valid_uuid("8d0371e1-5a05-423b-a8bc-ed75995f9a8b"));
        assert!(is_valid_uuid("8D0371E1-5A05-423B-A8BC-ED75995F9A8B"));
        assert!(!is_valid_uuid("------------------------------------"));
        assert!(!is_valid_uuid("8d0371e15a05-423b-a8bc-ed75995f9a8b0"));
        assert!(!is_valid_uuid("8d0371e1-5a05-423b-a8bc-ed75995f9a8g"));
    }

    #[test]
    fn query_real_sqlite_db_in_temp_dir() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let blob = encode_gen_blob(GenBlobSpec {
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        });
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [blob],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        assert_eq!(reader.conversation_metrics(uuid).speed, Some(50.0));
        assert_eq!(reader.conversation_metrics("invalid").speed, None);
    }

    #[test]
    fn falls_back_when_newest_row_is_incomplete() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let valid = encode_gen_blob(GenBlobSpec {
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        });
        let incomplete: &[u8] = &[0x12, 0x00];
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [valid],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [incomplete],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        assert_eq!(reader.conversation_metrics(uuid).speed, Some(50.0));
    }

    fn create_temp_conv_db() -> (tempfile::TempDir, Connection, &'static str) {
        let dir = tempfile::tempdir().unwrap();
        let conv_dir = dir.path().join("conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
        let db_path = conv_dir.join(format!("{uuid}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
            [],
        )
        .unwrap();
        (dir, conn, uuid)
    }

    #[test]
    fn median_speed_odd_nine_turns_and_weighted_five_turns() {
        let (dir, conn, uuid) = create_temp_conv_db();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [encode_speed_1s_blob(5)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [encode_speed_1s_blob(10)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [encode_speed_1s_blob(20)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (3, ?1)",
            [encode_speed_1s_blob(30)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (4, ?1)",
            [encode_speed_1s_blob(40)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (5, ?1)",
            [encode_speed_1s_blob(80)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (6, ?1)",
            [encode_speed_1s_blob(90)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (7, ?1)",
            [encode_speed_1s_blob(100)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (8, ?1)",
            [encode_speed_1s_blob(110)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (9, ?1)",
            [encode_speed_1s_blob(120)],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        let meta = reader.conversation_metrics(uuid);
        assert_eq!(meta.speed, Some(100.0));
        assert_eq!(meta.median_speed, Some(80.0));
        assert_eq!(meta.last_turn_speed, Some(120.0));
    }

    #[test]
    fn median_speed_even_turns_averages_middle_two() {
        let (dir, conn, uuid) = create_temp_conv_db();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [encode_speed_1s_blob(100)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [encode_speed_1s_blob(20)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (3, ?1)",
            [encode_speed_1s_blob(60)],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (4, ?1)",
            [encode_speed_1s_blob(40)],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        let meta = reader.conversation_metrics(uuid);
        assert_eq!(meta.median_speed, Some(50.0));
        assert_eq!(meta.speed, Some(55.0));
    }

    #[test]
    fn populates_estimated_context_and_thinking_tokens() {
        let (dir, conn, uuid) = create_temp_conv_db();
        let turn_with_thinking = encode_gen_blob(GenBlobSpec {
            output_tok: 350,
            thinking_tok: 250,
            dur_secs: 2,
            ..Default::default()
        });
        let ctx_start = encode_gen_blob(GenBlobSpec {
            estimated_context_tokens: 64_000,
            max_context_tokens: 512_000,
            ..Default::default()
        });
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [turn_with_thinking],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [ctx_start],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        let meta = reader.conversation_metrics(uuid);
        assert_eq!(meta.estimated_context_tokens, Some(64_000));
        assert_eq!(meta.max_context_tokens, Some(512_000));
        assert_eq!(meta.thinking_tokens, Some(250));
        assert_eq!(meta.speed, Some(175.0));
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
        let upper = uuid.to_ascii_uppercase();

        let exact = resolve_conversation_db_path(cli_dir, uuid).unwrap();
        let via_upper = resolve_conversation_db_path(cli_dir, &upper).unwrap();
        assert_eq!(exact, via_upper);
        assert!(resolve_conversation_db_path(cli_dir, "not-a-uuid").is_none());
    }

    #[test]
    fn resolve_conversation_db_path_accepts_regular_sidecars_and_rejects_non_files() {
        let (dir, conn, uuid) = create_temp_conv_db();
        drop(conn);
        let cli_dir = dir.path();
        let conv_dir = cli_dir.join("conversations");

        fs::write(conv_dir.join(format!("{uuid}.db-wal")), b"wal").unwrap();
        fs::write(conv_dir.join(format!("{uuid}.db-shm")), b"shm").unwrap();
        assert!(resolve_conversation_db_path(cli_dir, uuid).is_some());

        let dir_uuid = "11111111-1111-4111-8111-111111111111";
        fs::create_dir(conv_dir.join(format!("{dir_uuid}.db"))).unwrap();
        assert!(resolve_conversation_db_path(cli_dir, dir_uuid).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_conversation_db_path_rejects_symlinks_for_dir_db_and_sidecars() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join("cli");
        let conv_dir = cli_dir.join("conversations");
        let external = dir.path().join("external");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&external).unwrap();

        let target_db = external.join("target.db");
        fs::write(&target_db, b"sqlite").unwrap();
        let target_sidecar = external.join("sidecar");
        fs::write(&target_sidecar, b"sidecar").unwrap();

        // Symlinked <uuid>.db is rejected (exact and uppercase lookup).
        let sym_uuid = "22222222-2222-4222-8222-222222222222";
        symlink(&target_db, conv_dir.join(format!("{sym_uuid}.db"))).unwrap();
        assert!(resolve_conversation_db_path(&cli_dir, sym_uuid).is_none());
        assert!(resolve_conversation_db_path(&cli_dir, &sym_uuid.to_ascii_uppercase()).is_none());

        // Real <uuid>.db with symlinked -wal sidecar is rejected.
        let wal_uuid = "33333333-3333-4333-8333-333333333333";
        fs::write(conv_dir.join(format!("{wal_uuid}.db")), b"sqlite").unwrap();
        symlink(&target_sidecar, conv_dir.join(format!("{wal_uuid}.db-wal"))).unwrap();
        assert!(resolve_conversation_db_path(&cli_dir, wal_uuid).is_none());

        // Real <uuid>.db with symlinked -shm sidecar is rejected.
        let shm_uuid = "44444444-4444-4444-8444-444444444444";
        fs::write(conv_dir.join(format!("{shm_uuid}.db")), b"sqlite").unwrap();
        symlink(&target_sidecar, conv_dir.join(format!("{shm_uuid}.db-shm"))).unwrap();
        assert!(resolve_conversation_db_path(&cli_dir, shm_uuid).is_none());

        // Symlinked conversations/ directory is rejected.
        let sym_cli = dir.path().join("sym_cli");
        let real_conv = dir.path().join("real_conv");
        fs::create_dir_all(&sym_cli).unwrap();
        fs::create_dir_all(&real_conv).unwrap();
        let ok_uuid = "55555555-5555-4555-8555-555555555555";
        fs::write(real_conv.join(format!("{ok_uuid}.db")), b"sqlite").unwrap();
        symlink(&real_conv, sym_cli.join("conversations")).unwrap();
        assert!(resolve_conversation_db_path(&sym_cli, ok_uuid).is_none());

        // Uppercase symlink or poisoned sidecar must never fall back to a lowercase real DB.
        let mixed_lower = "66666666-6666-4666-8666-66666666666a";
        let mixed_upper = mixed_lower.to_ascii_uppercase();
        fs::write(conv_dir.join(format!("{mixed_lower}.db")), b"sqlite").unwrap();
        symlink(&target_db, conv_dir.join(format!("{mixed_upper}.db"))).unwrap();
        assert!(resolve_conversation_db_path(&cli_dir, &mixed_upper).is_none());

        let wal_mixed_lower = "77777777-7777-4777-8777-77777777777b";
        let wal_mixed_upper = wal_mixed_lower.to_ascii_uppercase();
        fs::write(conv_dir.join(format!("{wal_mixed_lower}.db")), b"sqlite").unwrap();
        fs::write(conv_dir.join(format!("{wal_mixed_upper}.db")), b"sqlite").unwrap();
        symlink(
            &target_sidecar,
            conv_dir.join(format!("{wal_mixed_upper}.db-wal")),
        )
        .unwrap();
        assert!(resolve_conversation_db_path(&cli_dir, &wal_mixed_upper).is_none());

        // Missing DB with clean sidecars is Missing; dangling symlink and
        // missing DB with symlinked sidecars are Unsafe.
        let missing_db = conv_dir.join("absent.db");
        assert!(matches!(
            inspect_sqlite_path(&missing_db),
            SqlitePathStatus::Missing
        ));
        assert!(!is_safe_sqlite_file(&missing_db));

        let dangling_db = conv_dir.join("dangling.db");
        symlink(external.join("does_not_exist.db"), &dangling_db).unwrap();
        assert!(matches!(
            inspect_sqlite_path(&dangling_db),
            SqlitePathStatus::Unsafe
        ));

        let poisoned_missing = conv_dir.join("poisoned_missing.db");
        symlink(&target_sidecar, sidecar_path(&poisoned_missing, "-wal")).unwrap();
        assert!(matches!(
            inspect_sqlite_path(&poisoned_missing),
            SqlitePathStatus::Unsafe
        ));
    }

    #[test]
    fn query_conversation_metadata_skips_foreign_fork_rows_and_tracks_retry_anomaly() {
        use crate::agy::protobuf::RetrySpec;

        let (dir, conn, uuid) = create_temp_conv_db();
        let parent_uuid = "11111111-1111-4111-8111-111111111111";

        let own_blob = encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(uuid),
            output_tok: 200,
            dur_secs: 2,
            ttft_secs: 1,
            max_context_tokens: 256_000,
            estimated_context_tokens: 32_000,
            retry_records: vec![
                RetrySpec {
                    error: Some("HTTP 429 rate limit"),
                    reason_code: 429,
                    delay_secs: 1,
                    delay_nanos: 0,
                    ..Default::default()
                },
                RetrySpec {
                    error: Some("HTTP 503 overloaded"),
                    reason_code: 503,
                    delay_secs: 2,
                    delay_nanos: 500_000_000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let foreign_blob = encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(parent_uuid),
            output_tok: 900,
            dur_secs: 1,
            max_context_tokens: 999_000,
            estimated_context_tokens: 888_000,
            retry_records: vec![RetrySpec {
                error: Some("HTTP 500 internal"),
                reason_code: 500,
                delay_secs: 9,
                delay_nanos: 0,
                ..Default::default()
            }],
            ..Default::default()
        });
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [own_blob],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [foreign_blob],
        )
        .unwrap();
        drop(conn);

        let reader = SqliteConversationReader::new(dir.path());
        let meta = reader.conversation_metrics(uuid);
        assert_eq!(meta.speed, Some(100.0));
        assert_eq!(meta.max_context_tokens, Some(256_000));
        assert_eq!(meta.estimated_context_tokens, Some(32_000));
        let anomaly = meta.retry_anomaly.unwrap();
        assert_eq!(anomaly.retry_count, 2);
        assert_eq!(anomaly.retries_429, 1);
        assert_eq!(anomaly.retries_503, 1);
        assert_eq!(anomaly.retries_other, 0);
        assert!((anomaly.total_retry_delay_secs - 3.5).abs() < 1e-6);
        assert_eq!(anomaly.latest_class, RetryStatusClass::Capacity503);
        assert_eq!(anomaly.latest_status_code, Some(503));
    }

    #[test]
    fn query_active_orchestrator_turn_tracks_planner_executor_transitions_and_ignores_tool_arg_mentions(
    ) {
        use crate::agy::protobuf::{encode_step_system_payload, encode_step_tool_call_meta};

        let (_dir, conn, uuid) = create_temp_conv_db();
        let parent_uuid = "11111111-1111-4111-8111-111111111111";
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB)",
            [],
        )
        .unwrap();

        // Missing boundary yields empty turn.
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn::default()
        );

        // User input starts Planner; Planner generation covers step 1.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (0, 14, ?1, NULL)",
            [encode_step_tool_call_meta(None, Some(uuid))],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [encode_gen_blob(GenBlobSpec {
                origin_cascade_id: Some(uuid),
                step_indices: vec![1],
                disp_name: Some("Gemini 4 Carbon (High)"),
                resp_model: Some("gemini-4-carbon"),
                ..Default::default()
            })],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Planner),
                model_display_name: Some("Gemini 4 Carbon (High)".to_string()),
                response_model: Some("gemini-4-carbon".to_string()),
            }
        );

        // Transition to Executor via exit_plan_mode at step 2 + system_message at step 3,
        // before Executor has written its first gen_metadata row: must NOT inherit Planner model.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (2, 132, ?1, NULL)",
            [encode_step_tool_call_meta(
                Some("exit_plan_mode"),
                Some(uuid),
            )],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (3, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("Plan mode is off. Execute."),
            ],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: None,
                response_model: None,
            }
        );

        // Foreign [plan review] step must be ignored; Executor gen at step 4 resolves Executor model.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (4, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(parent_uuid)),
                encode_step_system_payload("[plan review] Plan mode is on"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [encode_gen_blob(GenBlobSpec {
                origin_cascade_id: Some(uuid),
                step_indices: vec![4],
                disp_name: Some("Claude Sonnet 5.5 (Medium)"),
                resp_model: Some("claude-sonnet-5-5"),
                ..Default::default()
            })],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );

        // Regular step 132 run_command whose step_payload mentions enter_plan_mode, "[plan review due]"
        // sent to Executor before enter_plan_mode, and a model-less gen row must keep Executor + its model.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (5, 132, ?1, ?2)",
            [
                encode_step_tool_call_meta(Some("run_command"), Some(uuid)),
                encode_step_system_payload("[plan review] enter_plan_mode"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (6, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("[plan review due] 30 invocations..."),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (2, ?1)",
            [encode_gen_blob(GenBlobSpec {
                origin_cascade_id: Some(uuid),
                step_indices: vec![6],
                ..Default::default()
            })],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );

        // Actual step 101 "[plan review]" returns phase to Planner without leaking stale Executor gen.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (7, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("[plan review] Plan mode is on"),
            ],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Planner),
                model_display_name: None,
                response_model: None,
            }
        );

        // Single-pass snapshot returns BOTH session metadata and active turn cleanly.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (8, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("Plan mode is off. Resume executor."),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (3, ?1)",
            [encode_gen_blob(GenBlobSpec {
                origin_cascade_id: Some(uuid),
                step_indices: vec![9],
                disp_name: Some("Claude Sonnet 5.5 (Medium)"),
                resp_model: Some("claude-sonnet-5-5"),
                output_tok: 120,
                dur_secs: 2,
                max_context_tokens: 200_000,
                ..Default::default()
            })],
        )
        .unwrap();
        let (snap_meta, snap_turn) = query_conversation_snapshot_from_conn(&conn, true, true);
        assert_eq!(snap_meta.speed, Some(60.0));
        assert_eq!(snap_meta.max_context_tokens, Some(200_000));
        assert_eq!(
            snap_turn,
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );

        // Executor phase stays intact even after >600 regular tool calls following step 8.
        conn.execute(
            "WITH RECURSIVE cnt(x) AS (VALUES(10) UNION ALL SELECT x + 1 FROM cnt WHERE x < 620)
             INSERT INTO steps (idx, step_type, metadata, step_payload)
             SELECT x, 132, ?1, NULL FROM cnt",
            [encode_step_tool_call_meta(Some("run_command"), Some(uuid))],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );

        // Without step boundaries, gen_metadata-only DB surfaces the live executed model with `phase = None`.
        conn.execute("DELETE FROM steps", []).unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: None,
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );
    }

    #[test]
    fn large_gen_metadata_and_plan_mode_on_step_resolve_active_model() {
        use crate::agy::protobuf::{encode_step_system_payload, encode_step_tool_call_meta};

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";

        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (1, 132, ?1, NULL)",
            [encode_step_tool_call_meta(
                Some("exit_plan_mode"),
                Some(uuid),
            )],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (2, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("Plan mode is on. Revise plan."),
            ],
        )
        .unwrap();
        conn.execute(
            "WITH RECURSIVE cnt(x) AS (VALUES(3) UNION ALL SELECT x + 1 FROM cnt WHERE x < 270)
             INSERT INTO steps (idx, step_type, metadata, step_payload)
             SELECT x, 132, ?1, NULL FROM cnt",
            [encode_step_tool_call_meta(Some("run_command"), Some(uuid))],
        )
        .unwrap();

        let padding = "x".repeat(300_000);
        let large_blob = encode_gen_blob(GenBlobSpec {
            origin_cascade_id: Some(uuid),
            step_indices: vec![271],
            disp_name: Some("Gemini 4 Carbon (High)"),
            resp_model: Some("gemini-4-carbon"),
            request_id: Some(&padding),
            ..Default::default()
        });
        assert!(large_blob.len() > MAX_ORCH_STEP_BLOB_BYTES as usize);
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            [large_blob],
        )
        .unwrap();

        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Planner),
                model_display_name: Some("Gemini 4 Carbon (High)".to_string()),
                response_model: Some("gemini-4-carbon".to_string()),
            }
        );
    }

    fn explain_plan_details(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn open_quiescent_or_readonly_db_leaves_no_wal_or_shm_sidecars_on_closed_wal_db() {
        let dir = tempfile::tempdir().unwrap();
        let special_dir = dir.path().join("dir with #hash?query%20");
        fs::create_dir_all(&special_dir).unwrap();
        let db_path = special_dir.join("closed.db");

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);
             INSERT INTO gen_metadata (idx, data) VALUES (1, X'0102');",
        )
        .unwrap();
        drop(conn);

        assert!(!sidecar_path(&db_path, "-wal").exists());
        assert!(!sidecar_path(&db_path, "-shm").exists());

        let ready = inspect_ready_sqlite_db(&db_path).unwrap();
        assert!(ready.quiescent);
        assert!(ready.fingerprint.change_counter.is_some());

        let (ro_conn, used_immutable) = open_quiescent_or_readonly_db(&ready).unwrap();
        assert!(used_immutable);
        let count: i64 = ro_conn
            .query_row("SELECT COUNT(*) FROM gen_metadata", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(ro_conn);

        assert!(!sidecar_path(&db_path, "-wal").exists());
        assert!(!sidecar_path(&db_path, "-shm").exists());

        // Even a 0-byte -wal sidecar (live open connection after TRUNCATE checkpoint) must NOT use immutable=1.
        fs::write(sidecar_path(&db_path, "-wal"), []).unwrap();
        let live_ready = inspect_ready_sqlite_db(&db_path).unwrap();
        assert!(!live_ready.quiescent);
        let (live_conn, live_used_immutable) = open_quiescent_or_readonly_db(&live_ready).unwrap();
        assert!(!live_used_immutable);
        drop(live_conn);
    }

    #[test]
    fn orchestrator_phase_survives_100_swarm_system_messages_with_zero_temp_btree() {
        use crate::agy::protobuf::{encode_step_system_payload, encode_step_tool_call_meta};

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB);
             CREATE INDEX idx_steps_step_type ON steps(step_type, idx);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";

        // Verify Stage 1a and Stage 1b plans use idx_steps_step_type with zero TEMP B-TREE.
        let plan_1a = explain_plan_details(
            &conn,
            "SELECT idx, step_type, metadata, NULL FROM steps WHERE step_type = 14 ORDER BY idx DESC LIMIT 16",
        )
        .join(" | ");
        assert!(
            !plan_1a.contains("TEMP B-TREE"),
            "unexpected TEMP B-TREE in Stage 1a: {plan_1a}"
        );
        let plan_1b = explain_plan_details(
            &conn,
            "SELECT idx, step_type, metadata, step_payload FROM steps WHERE step_type = 101 AND idx > 0 ORDER BY idx DESC LIMIT 256",
        )
        .join(" | ");
        assert!(
            !plan_1b.contains("TEMP B-TREE"),
            "unexpected TEMP B-TREE in Stage 1b: {plan_1b}"
        );

        // User input (Planner) at idx 1, followed by 100 consecutive [swarm] board messages.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (1, 14, ?1, NULL)",
            [encode_step_tool_call_meta(None, Some(uuid))],
        )
        .unwrap();
        conn.execute(
            "WITH RECURSIVE cnt(x) AS (VALUES(2) UNION ALL SELECT x + 1 FROM cnt WHERE x < 101)
             INSERT INTO steps (idx, step_type, metadata, step_payload)
             SELECT x, 101, ?1, ?2 FROM cnt",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("[swarm] new board message #5"),
            ],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Planner),
                model_display_name: None,
                response_model: None,
            }
        );

        // Now transition to Executor ("Plan mode is off") at idx 102, followed by 100 more [swarm] messages.
        conn.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (102, 101, ?1, ?2)",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("Plan mode is off. Execute."),
            ],
        )
        .unwrap();
        conn.execute(
            "WITH RECURSIVE cnt(x) AS (VALUES(103) UNION ALL SELECT x + 1 FROM cnt WHERE x < 202)
             INSERT INTO steps (idx, step_type, metadata, step_payload)
             SELECT x, 101, ?1, ?2 FROM cnt",
            [
                encode_step_tool_call_meta(None, Some(uuid)),
                encode_step_system_payload("[swarm] new board message #99"),
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (1, ?1)",
            [encode_gen_blob(GenBlobSpec {
                origin_cascade_id: Some(uuid),
                step_indices: vec![103],
                disp_name: Some("Claude Sonnet 5.5 (Medium)"),
                resp_model: Some("claude-sonnet-5-5"),
                ..Default::default()
            })],
        )
        .unwrap();
        assert_eq!(
            query_active_orchestrator_turn_from_conn(&conn, Some(uuid)),
            ActiveOrchestratorTurn {
                phase: Some(OrchestratorPhase::Executor),
                model_display_name: Some("Claude Sonnet 5.5 (Medium)".to_string()),
                response_model: Some("claude-sonnet-5-5".to_string()),
            }
        );
    }
}
