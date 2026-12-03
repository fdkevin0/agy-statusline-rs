//! Safe discovery and cleanup of empty AGY conversation databases (`steps = 0`, `gen_metadata = 0`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde::Serialize;

use super::{discover_sqlite_db_targets, table_columns};
use crate::agy::db::{
    is_safe_sqlite_file, is_valid_uuid, open_readonly_db, read_db_with_seqlock,
    safe_sqlite_metadata, sidecar_path,
};
use crate::sys::fs::{is_real_dir, modified_timestamp};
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
    /// Conversations skipped because they appear active (running status or non-empty `-wal`).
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

#[derive(Default)]
struct RootSafetyIndex {
    parent_ids: HashSet<String>,
    active_ids: HashSet<String>,
}

fn load_root_safety_index(root: &Path) -> RootSafetyIndex {
    let mut index = RootSafetyIndex::default();
    let summaries_path = root.join("conversation_summaries.db");
    if !is_safe_sqlite_file(&summaries_path) {
        return index;
    }
    let Ok(conn) = open_readonly_db(&summaries_path) else {
        return index;
    };

    let cols = table_columns(&conn, "conversation_summaries");
    if cols.contains("conversation_id") {
        let parent_expr = if cols.contains("parent_conversation_id") {
            "parent_conversation_id"
        } else {
            "NULL"
        };
        let status_expr = if cols.contains("status") {
            "status"
        } else {
            "NULL"
        };
        let not_idle_expr = if cols.contains("not_fully_idle") {
            "not_fully_idle"
        } else {
            "NULL"
        };
        let sql = format!(
            "SELECT conversation_id, {parent_expr}, {status_expr}, {not_idle_expr} FROM conversation_summaries"
        );
        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let Ok(cid_raw) = row.get::<_, String>(0) else {
                        continue;
                    };
                    if let Ok(Some(parent_raw)) = row.get::<_, Option<String>>(1) {
                        let parent = parent_raw.trim().to_ascii_lowercase();
                        if is_valid_uuid(&parent) {
                            index.parent_ids.insert(parent);
                        }
                    }
                    let status_active =
                        row.get::<_, Option<String>>(2)
                            .ok()
                            .flatten()
                            .is_some_and(|s| {
                                let upper = s.trim().to_ascii_uppercase();
                                upper.contains("RUNNING") || upper.contains("WAITING")
                            });
                    let not_idle = row
                        .get::<_, Option<i64>>(3)
                        .ok()
                        .flatten()
                        .is_some_and(|flag| flag != 0);
                    if status_active || not_idle {
                        let cid = cid_raw.trim().to_ascii_lowercase();
                        if is_valid_uuid(&cid) {
                            index.active_ids.insert(cid);
                        }
                    }
                }
            }
        }
    }

    let parent_cols = table_columns(&conn, "conversation_parents");
    if parent_cols.contains("parent_id") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT DISTINCT parent_id FROM conversation_parents WHERE parent_id IS NOT NULL",
        ) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    if let Ok(parent_raw) = row.get::<_, String>(0) {
                        let parent = parent_raw.trim().to_ascii_lowercase();
                        if is_valid_uuid(&parent) {
                            index.parent_ids.insert(parent);
                        }
                    }
                }
            }
        }
    }

    index
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get::<_, i64>(0),
    )
    .map(|v| v != 0)
}

fn table_has_any_row(conn: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    let sql = format!("SELECT EXISTS(SELECT 1 FROM \"{table}\" LIMIT 1)");
    conn.query_row(&sql, [], |row| row.get::<_, i64>(0))
        .map(|v| v != 0)
}

/// Returns `true` strictly when `conn` has a `steps` table with zero rows, and no rows
/// in `gen_metadata` or `parent_references` (when present). Fails closed on any SQLite error.
fn is_conversation_db_empty(conn: &Connection) -> bool {
    let Ok(has_steps_table) = table_exists(conn, "steps") else {
        return false;
    };
    if !has_steps_table {
        return false;
    }
    if table_has_any_row(conn, "steps").unwrap_or(true) {
        return false;
    }
    for table in ["gen_metadata", "parent_references"] {
        match table_exists(conn, table) {
            Ok(true) => {
                if table_has_any_row(conn, table).unwrap_or(true) {
                    return false;
                }
            }
            Ok(false) => {}
            Err(_) => return false,
        }
    }
    true
}

/// Checks whether `dir` is a real non-symlink directory containing zero files and zero symlinks
/// (only empty subdirectories, bounded by depth and entry count).
fn is_empty_brain_skeleton_dir(dir: &Path) -> bool {
    if !is_real_dir(dir) {
        return false;
    }
    let mut visited = 0usize;
    is_empty_dir_tree(dir, 0, &mut visited)
}

fn is_empty_dir_tree(dir: &Path, depth: usize, visited: &mut usize) -> bool {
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
        if !is_empty_dir_tree(&path, depth + 1, visited) {
            return false;
        }
    }
    true
}

/// Removes an already-verified empty directory tree bottom-up using only `fs::remove_dir`,
/// which refuses to delete any non-empty directory or regular file.
fn remove_empty_dir_tree(dir: &Path, depth: usize, visited: &mut usize) -> bool {
    if depth > MAX_BRAIN_SCAN_DEPTH || !is_real_dir(dir) {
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
        if !remove_empty_dir_tree(&path, depth + 1, visited) {
            return false;
        }
    }
    fs::remove_dir(dir).is_ok()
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
        if safety.active_ids.contains(&target.conversation_id) || has_non_empty_wal(&target.path) {
            report.skipped_active += 1;
            continue;
        }

        let mtime_secs = target.db_mtime_secs.unwrap_or(0);
        if is_within_grace_period(mtime_secs, now_unix_secs, min_age_secs) {
            report.skipped_recent += 1;
            continue;
        }

        let is_empty =
            read_db_with_seqlock(&target.path, |conn| Some(is_conversation_db_empty(conn)))
                .is_some_and(|(empty, _)| empty);
        if !is_empty {
            continue;
        }

        let brain_dir = target.root.join("brain").join(&target.conversation_id);
        let has_empty_brain_dir = is_empty_brain_skeleton_dir(&brain_dir);
        let last_modified_local = if mtime_secs > 0 {
            let dt = tz.local_datetime_string(mtime_secs);
            dt.get(..16).unwrap_or(&dt).to_string()
        } else {
            String::new()
        };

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
    let meta = safe_sqlite_metadata(&cand.db_path)?;
    if has_non_empty_wal(&cand.db_path)
        || is_within_grace_period(modified_timestamp(&meta).0, now_unix_secs, min_age_secs)
    {
        return None;
    }

    let db_bytes = meta.len();
    fs::remove_file(&cand.db_path).ok()?;

    let mut freed_bytes = db_bytes;
    freed_bytes = freed_bytes.saturating_add(remove_regular_file_if_present(&sidecar_path(
        &cand.db_path,
        "-wal",
    )));
    freed_bytes = freed_bytes.saturating_add(remove_regular_file_if_present(&sidecar_path(
        &cand.db_path,
        "-shm",
    )));
    let precompact = cand
        .root
        .join("conversations_precompact")
        .join(format!("{}.db", cand.conversation_id));
    freed_bytes = freed_bytes.saturating_add(remove_regular_file_if_present(&precompact));

    if let Some(cdir) = cache_dir {
        let shard = cdir.join(format!("cost_{}.pb", cand.conversation_id));
        let _ = remove_regular_file_if_present(&shard);
    }

    let brain_dir = cand.root.join("brain").join(&cand.conversation_id);
    let mut visited = 0usize;
    let removed_brain = is_empty_brain_skeleton_dir(&brain_dir)
        && remove_empty_dir_tree(&brain_dir, 0, &mut visited);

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
        if opts.json {
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| io::Error::other(format!("failed to serialize JSON: {e}")))?;
            writeln!(out, "{json}")?;
        } else {
            writeln!(out, "No empty conversations found.")?;
        }
        return Ok(());
    }

    if opts.mode == CleanEmptyMode::DryRun {
        report.dry_run = true;
        if opts.json {
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| io::Error::other(format!("failed to serialize JSON: {e}")))?;
            writeln!(out, "{json}")?;
        } else {
            write_preview_table(&report, out)?;
            writeln!(out, "Dry run: no files were modified.")?;
        }
        return Ok(());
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
            writeln!(out, "Aborted.")?;
            return Ok(());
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
            None => {
                report.failed += 1;
            }
        }
    }
    report.reclaimed_bytes = actual_reclaimed;

    if opts.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|e| io::Error::other(format!("failed to serialize JSON: {e}")))?;
        writeln!(out, "{json}")?;
    } else {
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
        writeln!(out, ".")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn create_conv_db(path: &Path, steps_rows: i64, gen_rows: i64) {
        let conn = Connection::open(path).unwrap();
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
        for i in 0..gen_rows {
            conn.execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (?1, X'01')",
                [i],
            )
            .unwrap();
        }
    }

    #[test]
    fn clean_empty_deletes_only_strictly_empty_idle_childless_conversations() {
        let tmp = tempfile::tempdir().unwrap();
        let cli_root = tmp.path().join("cli");
        let conv_dir = cli_root.join("conversations");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        let id_empty = "11111111-1111-1111-1111-111111111111";
        let id_non_empty = "22222222-2222-2222-2222-222222222222";
        let id_parent = "33333333-3333-3333-3333-333333333333";
        let id_active_wal = "44444444-4444-4444-4444-444444444444";
        let id_keep_brain = "55555555-5555-5555-5555-555555555555";

        create_conv_db(&conv_dir.join(format!("{id_empty}.db")), 0, 0);
        create_conv_db(&conv_dir.join(format!("{id_non_empty}.db")), 1, 0);
        create_conv_db(&conv_dir.join(format!("{id_parent}.db")), 0, 0);
        create_conv_db(&conv_dir.join(format!("{id_active_wal}.db")), 0, 0);
        create_conv_db(&conv_dir.join(format!("{id_keep_brain}.db")), 0, 0);

        // Non-empty WAL marks id_active_wal as active.
        fs::write(
            conv_dir.join(format!("{id_active_wal}.db-wal")),
            b"wal-data",
        )
        .unwrap();

        // Empty brain skeleton for id_empty (should be removed).
        fs::create_dir_all(cli_root.join("brain").join(id_empty).join("scratch")).unwrap();
        fs::create_dir_all(cli_root.join("brain").join(id_empty).join(".user_uploaded")).unwrap();

        // Non-empty brain dir for id_keep_brain (DB removed, brain dir preserved).
        fs::create_dir_all(cli_root.join("brain").join(id_keep_brain).join("scratch")).unwrap();
        fs::write(
            cli_root
                .join("brain")
                .join(id_keep_brain)
                .join("scratch")
                .join("notes.md"),
            b"keep me",
        )
        .unwrap();

        // Stale cost shard for id_empty.
        fs::write(cache_dir.join(format!("cost_{id_empty}.pb")), b"shard").unwrap();

        // Mark id_parent as a parent in conversation_summaries.db.
        let sum_conn = Connection::open(cli_root.join("conversation_summaries.db")).unwrap();
        sum_conn
            .execute_batch(&format!(
                "CREATE TABLE conversation_summaries (conversation_id TEXT, parent_conversation_id TEXT, status TEXT, not_fully_idle INTEGER);
                 INSERT INTO conversation_summaries VALUES ('{id_non_empty}', '{id_parent}', 'CASCADE_RUN_STATUS_IDLE', 0);"
            ))
            .unwrap();
        drop(sum_conn);

        let roots = vec![("cli", cli_root.clone())];
        let tz = TimeZoneSpec::utc();
        let now = 2_000_000_000u64;

        // 1) Dry run does not delete anything.
        let mut dry_out = Vec::new();
        run_clean_empty_conversations_command_with_tz(
            &roots,
            Some(&cache_dir),
            &tz,
            now,
            CleanEmptyOptions {
                mode: CleanEmptyMode::DryRun,
                min_age_secs: 0,
                json: true,
            },
            &mut Cursor::new(b""),
            &mut dry_out,
        )
        .unwrap();
        let dry_json: serde_json::Value = serde_json::from_slice(&dry_out).unwrap();
        assert_eq!(dry_json["dry_run"], true);
        assert_eq!(dry_json["matched"], 2);
        assert_eq!(dry_json["deleted"], 0);
        assert_eq!(dry_json["skipped_active"], 1);
        assert_eq!(dry_json["skipped_with_children"], 1);
        assert!(conv_dir.join(format!("{id_empty}.db")).exists());

        // 2) Interactive abort ("n") leaves files intact.
        let mut abort_out = Vec::new();
        run_clean_empty_conversations_command_with_tz(
            &roots,
            Some(&cache_dir),
            &tz,
            now,
            CleanEmptyOptions {
                mode: CleanEmptyMode::Interactive,
                min_age_secs: 0,
                json: false,
            },
            &mut Cursor::new(b"n\n"),
            &mut abort_out,
        )
        .unwrap();
        assert!(String::from_utf8(abort_out).unwrap().contains("Aborted."));
        assert!(conv_dir.join(format!("{id_empty}.db")).exists());

        // 3) Mode::Yes deletes id_empty (+ empty brain + cost shard) and id_keep_brain DB (keeping non-empty brain).
        let mut yes_out = Vec::new();
        run_clean_empty_conversations_command_with_tz(
            &roots,
            Some(&cache_dir),
            &tz,
            now,
            CleanEmptyOptions {
                mode: CleanEmptyMode::Yes,
                min_age_secs: 0,
                json: true,
            },
            &mut Cursor::new(b""),
            &mut yes_out,
        )
        .unwrap();
        let yes_json: serde_json::Value = serde_json::from_slice(&yes_out).unwrap();
        assert_eq!(yes_json["dry_run"], false);
        assert_eq!(yes_json["deleted"], 2);
        assert_eq!(yes_json["removed_brain_dirs"], 1);

        assert!(!conv_dir.join(format!("{id_empty}.db")).exists());
        assert!(!cli_root.join("brain").join(id_empty).exists());
        assert!(!cache_dir.join(format!("cost_{id_empty}.pb")).exists());
        assert!(!conv_dir.join(format!("{id_keep_brain}.db")).exists());
        assert!(cli_root
            .join("brain")
            .join(id_keep_brain)
            .join("scratch")
            .join("notes.md")
            .exists());
        assert!(conv_dir.join(format!("{id_non_empty}.db")).exists());
        assert!(conv_dir.join(format!("{id_parent}.db")).exists());
        assert!(conv_dir.join(format!("{id_active_wal}.db")).exists());
    }
}
