//! Safe discovery and cleanup of empty AGY conversation databases (`steps = 0`, `gen_metadata = 0`).

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;

use super::summaries::{load_root_safety_index, try_table_columns, RootSafetyIndex};
use super::{discover_sqlite_db_targets, format_local_minute};
use crate::agy::db::{
    inspect_ready_sqlite_db, read_db_with_seqlock, sidecar_path, DbFileFingerprint,
};
use crate::sys::fs::{is_real_dir, safe_regular_metadata, BoundedReadError};
use crate::sys::time::TimeZoneSpec;

/// Default grace period (10 minutes) protecting freshly created conversations from cleanup.
pub const DEFAULT_CLEAN_EMPTY_MIN_AGE_SECS: u64 = 600;

const MAX_BRAIN_SCAN_DEPTH: usize = 4;
const MAX_BRAIN_SCAN_ENTRIES: usize = 64;
const PREVIEW_MAX_ROWS: usize = 20;

/// Execution mode for empty-conversation cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanEmptyMode {
    /// Preview matched empty conversations without modifying disk.
    DryRun,
    /// Prompt for confirmation on stdin before deleting.
    Interactive,
    /// Delete matched empty conversations without prompting.
    Yes,
}

/// Options controlling [`run_clean_empty_conversations_command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanEmptyOptions {
    /// Whether to preview, prompt interactively, or delete immediately.
    pub mode: CleanEmptyMode,
    /// Minimum age in seconds since last modification before a DB is eligible for deletion.
    pub min_age_secs: u64,
    /// Emit machine-readable JSON instead of human-readable text.
    pub json: bool,
}

/// Candidate empty conversation eligible for deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct EmptyConversationCandidate {
    /// Canonical lowercase conversation UUID.
    pub(crate) conversation_id: String,
    /// Origin root label (`"cli"` or `"desktop"`).
    pub(crate) source: String,
    /// Size of `<uuid>.db` in bytes.
    pub(crate) db_size_bytes: u64,
    /// Last-modified Unix timestamp in seconds.
    pub(crate) last_modified_secs: i64,
    /// Local formatted timestamp (`YYYY-MM-DD HH:MM`).
    pub(crate) last_modified_local: String,
    /// Whether an empty `<root>/brain/<uuid>/` skeleton directory was found alongside the DB.
    pub(crate) has_empty_brain_dir: bool,
    #[serde(skip)]
    root: PathBuf,
    #[serde(skip)]
    db_path: PathBuf,
    #[serde(skip)]
    fingerprint: DbFileFingerprint,
}

/// Summary of an empty-conversation scan or cleanup run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct CleanEmptyReport {
    /// `true` when no files were deleted (`DryRun` or aborted prompt).
    pub(crate) dry_run: bool,
    /// Number of empty conversations matched for cleanup.
    pub(crate) matched: usize,
    /// Number of conversations successfully deleted.
    pub(crate) deleted: usize,
    /// Number of matched conversations that failed deletion.
    pub(crate) failed: usize,
    /// Conversations skipped because they were modified within `min_age_secs`.
    pub(crate) skipped_recent: usize,
    /// Conversations skipped due to an active status, non-empty WAL, or unavailable presence lock.
    pub(crate) skipped_active: usize,
    /// Conversations skipped because other conversations reference them as a parent.
    pub(crate) skipped_with_children: usize,
    /// Total bytes reclaimed (or reclaimable during `dry_run`).
    pub(crate) reclaimed_bytes: u64,
    /// Number of empty `brain/<uuid>/` directories removed.
    pub(crate) removed_brain_dirs: usize,
    /// Matched empty conversations sorted oldest-first.
    pub(crate) conversations: Vec<EmptyConversationCandidate>,
}

fn table_has_any_row(conn: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" LIMIT 1)");
    conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
        .map(|v| v != 0)
}

/// Returns `true` strictly when `conn` has a `steps` table with zero rows, and no rows
/// in `gen_metadata` or `parent_references` (when present). Fails closed on any SQLite error.
fn is_conversation_db_empty(conn: &Connection) -> bool {
    if try_table_columns(conn, "steps").is_none_or(|cols| cols.is_empty())
        || table_has_any_row(conn, "steps").unwrap_or(true)
    {
        return false;
    }
    for table in ["gen_metadata", "parent_references"] {
        let Some(cols) = try_table_columns(conn, table) else {
            return false;
        };
        if !cols.is_empty() && table_has_any_row(conn, table).unwrap_or(true) {
            return false;
        }
    }
    true
}

/// Collects all directories in `dir` in post-order (children before parents) iff `dir` is a
/// real non-symlink tree containing zero files and zero symlinks (bounded by depth and entry count).
fn collect_empty_brain_dirs(dir: &Path) -> Option<Vec<PathBuf>> {
    if !is_real_dir(dir) {
        return None;
    }
    let mut visited = 0usize;
    let mut post_order = Vec::new();
    collect_empty_dir_tree(dir, 0, &mut visited, &mut post_order).then_some(post_order)
}

fn collect_empty_dir_tree(
    dir: &Path,
    depth: usize,
    visited: &mut usize,
    post_order: &mut Vec<PathBuf>,
) -> bool {
    if depth > MAX_BRAIN_SCAN_DEPTH {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        *visited += 1;
        if *visited > MAX_BRAIN_SCAN_ENTRIES {
            return false;
        }
        let Ok(entry) = entry else {
            return false;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        let ft = meta.file_type();
        if ft.is_symlink() || !ft.is_dir() {
            return false;
        }
        if !collect_empty_dir_tree(&path, depth + 1, visited, post_order) {
            return false;
        }
    }
    post_order.push(dir.to_path_buf());
    true
}

/// Removes a verified empty directory tree bottom-up using only `fs::remove_dir`, which refuses
/// to delete any non-empty directory or regular file.
fn remove_empty_brain_skeleton_dir(dir: &Path) -> bool {
    let Some(dirs) = collect_empty_brain_dirs(dir) else {
        return false;
    };
    dirs.into_iter().all(|d| fs::remove_dir(d).is_ok())
}

fn remove_regular_file_if_present(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_file() {
        return 0;
    }
    let len = meta.len();
    if fs::remove_file(path).is_ok() {
        len
    } else {
        0
    }
}

fn has_non_empty_wal(db_path: &Path) -> bool {
    let wal = sidecar_path(db_path, "-wal");
    fs::symlink_metadata(&wal).is_ok_and(|m| m.file_type().is_file() && m.len() > 0)
}

/// An idle AGY session can hold a presence lock even with no active turn or WAL writes.
fn try_lock_presence(root: &Path, id: &str) -> io::Result<Option<fs::File>> {
    let path = root.join("presence").join(format!("{id}.lock"));
    match safe_regular_metadata(&path) {
        Ok(_) => {}
        Err(BoundedReadError::Missing) => return Ok(None),
        Err(BoundedReadError::Io(err)) => return Err(err),
        Err(_) => return Err(io::ErrorKind::InvalidInput.into()),
    }
    let file = fs::File::open(path)?;
    file.try_lock()?;
    Ok(Some(file))
}

fn is_within_grace_period(mtime_secs: i64, now_unix_secs: u64, min_age_secs: u64) -> bool {
    min_age_secs > 0
        && (mtime_secs <= 0
            || u64::try_from(mtime_secs)
                .map_or(true, |m| now_unix_secs.saturating_sub(m) < min_age_secs))
}

#[derive(Debug, Clone, Copy)]
struct DeletedEntry {
    freed_bytes: u64,
    removed_brain: bool,
}

/// Scans `roots` for strictly empty, inactive, childless conversation DBs older than `min_age_secs`.
pub(in crate::stats) fn scan_empty_conversations(
    roots: &[(&'static str, PathBuf)],
    tz: &TimeZoneSpec,
    now_unix_secs: u64,
    min_age_secs: u64,
) -> CleanEmptyReport {
    let targets = discover_sqlite_db_targets(roots);
    let mut safety_by_root: HashMap<PathBuf, RootSafetyIndex> = HashMap::new();
    let mut report = CleanEmptyReport {
        dry_run: true,
        ..Default::default()
    };

    for target in targets {
        let safety = safety_by_root
            .entry(target.root.clone())
            .or_insert_with(|| load_root_safety_index(&target.root));

        if safety.parent_ids.contains(&target.conversation_id) {
            report.skipped_with_children += 1;
            continue;
        }
        if safety.active_ids.contains(&target.conversation_id)
            || has_non_empty_wal(&target.path)
            || try_lock_presence(&target.root, &target.conversation_id).is_err()
        {
            report.skipped_active += 1;
            continue;
        }

        let mtime_secs = target.db_mtime_secs.unwrap_or(0);
        if is_within_grace_period(mtime_secs, now_unix_secs, min_age_secs) {
            report.skipped_recent += 1;
            continue;
        }

        let Some((true, Some(fingerprint))) =
            read_db_with_seqlock(&target.path, |conn| Some(is_conversation_db_empty(conn)))
        else {
            continue;
        };

        let brain_dir = target.root.join("brain").join(&target.conversation_id);
        let has_empty_brain_dir = collect_empty_brain_dirs(&brain_dir).is_some();
        let last_modified_local = format_local_minute(tz, mtime_secs);

        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(target.db_size_bytes);
        report.conversations.push(EmptyConversationCandidate {
            conversation_id: target.conversation_id,
            source: target.source.to_string(),
            db_size_bytes: target.db_size_bytes,
            last_modified_secs: mtime_secs,
            last_modified_local,
            has_empty_brain_dir,
            root: target.root,
            db_path: target.path,
            fingerprint,
        });
    }

    report.conversations.sort_by(|a, b| {
        a.last_modified_secs
            .cmp(&b.last_modified_secs)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    report.matched = report.conversations.len();
    report
}

fn delete_candidate(
    cand: &EmptyConversationCandidate,
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    min_age_secs: u64,
) -> Option<DeletedEntry> {
    // A session may have opened, written data and closed since the preview.
    let _presence = try_lock_presence(&cand.root, &cand.conversation_id).ok()?;
    let current = inspect_ready_sqlite_db(&cand.db_path)?.fingerprint;
    if current != cand.fingerprint
        || current.wal_size_bytes > 0
        || is_within_grace_period(current.db_mtime_secs, now_unix_secs, min_age_secs)
    {
        return None;
    }

    fs::remove_file(&cand.db_path).ok()?;

    let precompact = cand
        .root
        .join("conversations_precompact")
        .join(format!("{}.db", cand.conversation_id));
    let mut freed_bytes = current.db_size_bytes;
    for path in [
        sidecar_path(&cand.db_path, "-wal"),
        sidecar_path(&cand.db_path, "-shm"),
        precompact.clone(),
        sidecar_path(&precompact, "-wal"),
        sidecar_path(&precompact, "-shm"),
    ] {
        freed_bytes = freed_bytes.saturating_add(remove_regular_file_if_present(&path));
    }

    if let Some(cdir) = cache_dir {
        let shard = cdir.join(format!("cost_{}.pb", cand.conversation_id));
        let _ = remove_regular_file_if_present(&shard);
    }

    let brain_dir = cand.root.join("brain").join(&cand.conversation_id);
    let removed_brain = remove_empty_brain_skeleton_dir(&brain_dir);

    Some(DeletedEntry {
        freed_bytes,
        removed_brain,
    })
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn write_preview_table<W: Write>(report: &CleanEmptyReport, out: &mut W) -> io::Result<()> {
    writeln!(
        out,
        "Matched {} empty conversation(s) ({} on disk):",
        report.matched,
        format_bytes_human(report.reclaimed_bytes)
    )?;
    for cand in report.conversations.iter().take(PREVIEW_MAX_ROWS) {
        let when = if cand.last_modified_local.is_empty() {
            "unknown"
        } else {
            &cand.last_modified_local
        };
        let brain_tag = if cand.has_empty_brain_dir {
            " +brain"
        } else {
            ""
        };
        writeln!(
            out,
            "  {}  {:>9}  {:16}  {}{}",
            cand.conversation_id,
            format_bytes_human(cand.db_size_bytes),
            when,
            cand.source,
            brain_tag
        )?;
    }
    if report.matched > PREVIEW_MAX_ROWS {
        writeln!(out, "  ... and {} more", report.matched - PREVIEW_MAX_ROWS)?;
    }
    let mut skipped = Vec::new();
    if report.skipped_recent > 0 {
        skipped.push(format!("{} recent", report.skipped_recent));
    }
    if report.skipped_active > 0 {
        skipped.push(format!("{} active", report.skipped_active));
    }
    if report.skipped_with_children > 0 {
        skipped.push(format!("{} with subagents", report.skipped_with_children));
    }
    if !skipped.is_empty() {
        writeln!(out, "Skipped: {}", skipped.join(", "))?;
    }
    Ok(())
}

/// Runs `agy-statusline conversations clean-empty` across `roots` using the local timezone.
///
/// # Errors
///
/// Returns an `io::Error` if reading confirmation input, serializing JSON output,
/// or writing to `out` fails.
pub fn run_clean_empty_conversations_command<R: BufRead, W: Write>(
    roots: &[(&'static str, PathBuf)],
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    opts: CleanEmptyOptions,
    stdin: &mut R,
    out: &mut W,
) -> io::Result<()> {
    run_clean_empty_conversations_command_with_tz(
        roots,
        cache_dir,
        &TimeZoneSpec::local(),
        now_unix_secs,
        opts,
        stdin,
        out,
    )
}

fn write_json_report<W: Write>(report: &CleanEmptyReport, out: &mut W) -> io::Result<()> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| io::Error::other(format!("failed to serialize JSON: {e}")))?;
    writeln!(out, "{json}")
}

fn run_clean_empty_conversations_command_with_tz<R: BufRead, W: Write>(
    roots: &[(&'static str, PathBuf)],
    cache_dir: Option<&Path>,
    tz: &TimeZoneSpec,
    now_unix_secs: u64,
    opts: CleanEmptyOptions,
    stdin: &mut R,
    out: &mut W,
) -> io::Result<()> {
    let mut report = scan_empty_conversations(roots, tz, now_unix_secs, opts.min_age_secs);

    if report.matched == 0 {
        return if opts.json {
            write_json_report(&report, out)
        } else {
            writeln!(out, "No empty conversations found.")
        };
    }

    if opts.mode == CleanEmptyMode::DryRun {
        return if opts.json {
            write_json_report(&report, out)
        } else {
            write_preview_table(&report, out)?;
            writeln!(out, "Dry run: no files were modified.")
        };
    }

    if opts.mode == CleanEmptyMode::Interactive {
        write_preview_table(&report, out)?;
        write!(
            out,
            "Delete {} empty conversation(s) ({})? [y/N]: ",
            report.matched,
            format_bytes_human(report.reclaimed_bytes)
        )?;
        out.flush()?;
        let mut answer = String::new();
        stdin.read_line(&mut answer)?;
        let trimmed = answer.trim();
        if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
            return writeln!(out, "Aborted.");
        }
    }

    report.dry_run = false;
    let mut actual_reclaimed = 0u64;
    for cand in &report.conversations {
        match delete_candidate(cand, cache_dir, now_unix_secs, opts.min_age_secs) {
            Some(deleted) => {
                report.deleted += 1;
                actual_reclaimed = actual_reclaimed.saturating_add(deleted.freed_bytes);
                if deleted.removed_brain {
                    report.removed_brain_dirs += 1;
                }
            }
            None => report.failed += 1,
        }
    }
    report.reclaimed_bytes = actual_reclaimed;

    if opts.json {
        return write_json_report(&report, out);
    }
    write!(
        out,
        "Deleted {} empty conversation(s), reclaimed {}",
        report.deleted,
        format_bytes_human(report.reclaimed_bytes)
    )?;
    if report.removed_brain_dirs > 0 {
        write!(
            out,
            " (removed {} empty brain dirs)",
            report.removed_brain_dirs
        )?;
    }
    if report.failed > 0 {
        write!(out, " ({} failed)", report.failed)?;
    }
    writeln!(out, ".")
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::stats::test_util::SummariesDbBuilder;

    fn create_conv_db(conv_dir: &Path, id: &str, steps_rows: i64) {
        let conn = Connection::open(conv_dir.join(format!("{id}.db"))).unwrap();
        conn.execute_batch(
            "CREATE TABLE trajectory_meta (k TEXT, v TEXT);
             INSERT INTO trajectory_meta VALUES ('id', 'x');
             CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB);
             CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        for i in 0..steps_rows {
            conn.execute(
                "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, 1, X'01')",
                [i],
            )
            .unwrap();
        }
    }

    fn run_clean(
        roots: &[(&'static str, PathBuf)],
        cache_dir: &Path,
        mode: CleanEmptyMode,
        json: bool,
        stdin: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        run_clean_empty_conversations_command_with_tz(
            roots,
            Some(cache_dir),
            &TimeZoneSpec::utc(),
            2_000_000_000,
            CleanEmptyOptions {
                mode,
                min_age_secs: 0,
                json,
            },
            &mut Cursor::new(stdin),
            &mut out,
        )
        .unwrap();
        out
    }

    #[test]
    fn clean_empty_rechecks_presence_after_preview_and_ignores_unlocked_files() {
        let root = tempfile::tempdir().unwrap();
        let id = "11111111-1111-1111-1111-111111111111";
        let conversations = root.path().join("conversations");
        fs::create_dir(&conversations).unwrap();
        create_conv_db(&conversations, id, 0);
        let roots = [("cli", root.path().to_owned())];
        let scan = || scan_empty_conversations(&roots, &TimeZoneSpec::utc(), 2_000_000_000, 0);
        let preview = scan();
        let candidate = &preview.conversations[0];

        let presence = root.path().join("presence");
        fs::create_dir(&presence).unwrap();
        let lock = fs::File::create_new(presence.join(format!("{id}.lock"))).unwrap();
        assert_eq!(scan().matched, 1);
        lock.try_lock_shared().unwrap();
        let active = scan();
        assert_eq!((active.matched, active.skipped_active), (0, 1));
        assert!(delete_candidate(candidate, None, 2_000_000_000, 0).is_none());
        assert!(candidate.db_path.exists());

        Connection::open(&candidate.db_path)
            .unwrap()
            .execute("INSERT INTO steps (idx, step_type) VALUES (1, 1)", [])
            .unwrap();
        drop(lock);
        assert!(delete_candidate(candidate, None, 2_000_000_000, 0).is_none());
        assert!(candidate.db_path.exists());
    }

    #[test]
    fn clean_empty_deletes_only_strictly_empty_idle_childless_conversations() {
        let tmp = tempfile::tempdir().unwrap();
        let cli_root = tmp.path().join("cli");
        let conv_dir = cli_root.join("conversations");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        let (id_empty, id_non_empty, id_parent, id_active_wal, id_keep_brain) = (
            "11111111-1111-1111-1111-111111111111",
            "22222222-2222-2222-2222-222222222222",
            "33333333-3333-3333-3333-333333333333",
            "44444444-4444-4444-4444-444444444444",
            "55555555-5555-5555-5555-555555555555",
        );
        create_conv_db(&conv_dir, id_empty, 0);
        create_conv_db(&conv_dir, id_non_empty, 1);
        create_conv_db(&conv_dir, id_parent, 0);
        create_conv_db(&conv_dir, id_active_wal, 0);
        create_conv_db(&conv_dir, id_keep_brain, 0);

        fs::write(
            conv_dir.join(format!("{id_active_wal}.db-wal")),
            b"wal-data",
        )
        .unwrap();
        fs::create_dir_all(cli_root.join("brain").join(id_empty).join("scratch")).unwrap();
        fs::create_dir_all(cli_root.join("brain").join(id_empty).join(".user_uploaded")).unwrap();

        let keep_note = cli_root
            .join("brain")
            .join(id_keep_brain)
            .join("scratch/notes.md");
        fs::create_dir_all(keep_note.parent().unwrap()).unwrap();
        fs::write(&keep_note, b"keep me").unwrap();

        fs::write(cache_dir.join(format!("cost_{id_empty}.pb")), b"shard").unwrap();
        let pre = cli_root.join("conversations_precompact");
        fs::create_dir_all(&pre).unwrap();
        fs::write(pre.join(format!("{id_empty}.db")), b"backup").unwrap();
        fs::write(pre.join(format!("{id_empty}.db-wal")), b"wal").unwrap();
        fs::write(pre.join(format!("{id_empty}.db-shm")), b"shm").unwrap();

        SummariesDbBuilder::open(
            &cli_root,
            "CREATE TABLE conversation_summaries (conversation_id TEXT, parent_conversation_id TEXT, status TEXT, not_fully_idle INTEGER);",
        )
        .exec("INSERT INTO conversation_summaries VALUES (?1, ?2, 'CASCADE_RUN_STATUS_IDLE', 0)", [id_non_empty, id_parent]);

        let roots = vec![("cli", cli_root.clone())];
        let dry: serde_json::Value = serde_json::from_slice(&run_clean(
            &roots,
            &cache_dir,
            CleanEmptyMode::DryRun,
            true,
            b"",
        ))
        .unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["matched"], 2);
        assert_eq!(dry["deleted"], 0);
        assert_eq!(dry["skipped_active"], 1);
        assert_eq!(dry["skipped_with_children"], 1);
        assert!(conv_dir.join(format!("{id_empty}.db")).exists());

        let abort_out = run_clean(
            &roots,
            &cache_dir,
            CleanEmptyMode::Interactive,
            false,
            b"n\n",
        );
        assert!(String::from_utf8(abort_out).unwrap().contains("Aborted."));
        assert!(conv_dir.join(format!("{id_empty}.db")).exists());

        let yes: serde_json::Value = serde_json::from_slice(&run_clean(
            &roots,
            &cache_dir,
            CleanEmptyMode::Yes,
            true,
            b"",
        ))
        .unwrap();
        assert_eq!(yes["dry_run"], false);
        assert_eq!(yes["deleted"], 2);
        assert_eq!(yes["removed_brain_dirs"], 1);

        assert!(!conv_dir.join(format!("{id_empty}.db")).exists());
        assert!(!cli_root.join("brain").join(id_empty).exists());
        assert!(!cache_dir.join(format!("cost_{id_empty}.pb")).exists());
        assert!(
            !pre.join(format!("{id_empty}.db")).exists()
                && !pre.join(format!("{id_empty}.db-wal")).exists()
                && !pre.join(format!("{id_empty}.db-shm")).exists()
        );
        assert!(!conv_dir.join(format!("{id_keep_brain}.db")).exists() && keep_note.exists());
        assert!(
            conv_dir.join(format!("{id_non_empty}.db")).exists()
                && conv_dir.join(format!("{id_parent}.db")).exists()
                && conv_dir.join(format!("{id_active_wal}.db")).exists()
        );
    }
}
