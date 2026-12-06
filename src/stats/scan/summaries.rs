//! Centralized read-only access to `conversation_summaries.db` (`conversation_summaries` and
//! `conversation_parents` tables) with schema probing via `PRAGMA table_info`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use rusqlite::Connection;

use super::bfs_descendant_ids;
use crate::agy::db::{is_valid_uuid, open_readonly_db, sidecar_path};
use crate::stats::ConversationStatus;
use crate::sys::fmt::sanitize_inline_text;
use crate::sys::fs::is_absent_or_real_file;
use crate::sys::time::parse_rfc3339_unix_secs;

/// Returns the lowercase column names present on `table` (empty when the table does not exist),
/// or `None` when `PRAGMA table_info` fails due to a busy or unreadable database.
pub(super) fn try_table_columns(conn: &Connection, table: &str) -> Option<HashSet<String>> {
    let mut cols = HashSet::new();
    let sql = format!("PRAGMA table_info({table})");
    let mut pragma = conn.prepare(&sql).ok()?;
    let mut rows = pragma.query([]).ok()?;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if let Ok(name) = row.get::<_, String>(1) {
                    cols.insert(name.to_ascii_lowercase());
                }
            }
            Ok(None) => return Some(cols),
            Err(_) => return None,
        }
    }
}

/// Returns the lowercase column names present on `table` (empty when absent or unreadable).
pub(super) fn table_columns(conn: &Connection, table: &str) -> HashSet<String> {
    try_table_columns(conn, table).unwrap_or_default()
}

enum SummariesDbOpen {
    Opened(Connection),
    AbsentClean,
    Unavailable,
}

fn open_summaries_db(root: &Path) -> SummariesDbOpen {
    let summaries_path = root.join("conversation_summaries.db");
    match fs::symlink_metadata(&summaries_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let clean_sidecars = ["-wal", "-shm", "-journal"]
                .iter()
                .all(|suffix| is_absent_or_real_file(&sidecar_path(&summaries_path, suffix)));
            if clean_sidecars {
                SummariesDbOpen::AbsentClean
            } else {
                SummariesDbOpen::Unavailable
            }
        }
        Err(_) => SummariesDbOpen::Unavailable,
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() || !ft.is_file() {
                return SummariesDbOpen::Unavailable;
            }
            match open_readonly_db(&summaries_path) {
                Ok(conn) => SummariesDbOpen::Opened(conn),
                Err(_) => SummariesDbOpen::Unavailable,
            }
        }
    }
}

fn query_parent_edges_from_table(
    conn: &Connection,
    table: &str,
    child_col: &str,
    parent_col: &str,
    out: &mut Vec<(String, String)>,
) -> Option<()> {
    let cols = try_table_columns(conn, table)?;
    if !cols.contains(child_col) || !cols.contains(parent_col) {
        return Some(());
    }
    let sql = format!(
        "SELECT {child_col}, {parent_col} FROM {table} \
         WHERE {parent_col} IS NOT NULL AND {parent_col} != ''"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    let mut rows = stmt.query([]).ok()?;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                let (Ok(child_raw), Ok(parent_raw)) =
                    (row.get::<_, String>(0), row.get::<_, String>(1))
                else {
                    continue;
                };
                let child = child_raw.trim();
                let parent = parent_raw.trim();
                if is_valid_uuid(child) && is_valid_uuid(parent) {
                    out.push((child.to_ascii_lowercase(), parent.to_ascii_lowercase()));
                }
            }
            Ok(None) => return Some(()),
            Err(_) => return None,
        }
    }
}

/// Resolves all descendant conversation UUIDs rooted at `root_id` from `conversation_summaries.db`
/// across both `conversation_summaries` and `conversation_parents`.
///
/// Returns `Some(Vec::new())` only when `conversation_summaries.db` is genuinely absent (with clean
/// sidecars), when neither parent table has the required columns, or when scans reach `Ok(None)`
/// EOF without error. Returns `None` on symlinks, unready DBs, `SQLITE_BUSY`, or mid-scan errors so
/// callers never wipe cached descendants on transient failures.
pub(super) fn resolve_descendant_conversation_ids(
    cli_dir: &Path,
    root_id: &str,
) -> Option<Vec<String>> {
    if !is_valid_uuid(root_id) {
        return Some(Vec::new());
    }
    let conn = match open_summaries_db(cli_dir) {
        SummariesDbOpen::AbsentClean => return Some(Vec::new()),
        SummariesDbOpen::Unavailable => return None,
        SummariesDbOpen::Opened(conn) => conn,
    };

    let mut edges: Vec<(String, String)> = Vec::new();
    query_parent_edges_from_table(
        &conn,
        "conversation_summaries",
        "conversation_id",
        "parent_conversation_id",
        &mut edges,
    )?;
    query_parent_edges_from_table(
        &conn,
        "conversation_parents",
        "conversation_id",
        "parent_id",
        &mut edges,
    )?;

    Some(bfs_descendant_ids(
        edges.iter().map(|(c, p)| (c.as_str(), p.as_str())),
        root_id,
    ))
}

#[derive(Debug, Clone, Default)]
pub(super) struct IndexedSummaryRow {
    pub(super) title: Option<String>,
    pub(super) preview: Option<String>,
    pub(super) workspace: Option<String>,
    pub(super) workspace_paths: Vec<String>,
    pub(super) agent_name: Option<String>,
    pub(super) parent_conversation_id: Option<String>,
    pub(super) nesting_depth: Option<u32>,
    pub(super) step_count: Option<u64>,
    pub(super) status: Option<ConversationStatus>,
    pub(super) last_modified_secs: Option<i64>,
}

impl IndexedSummaryRow {
    pub(super) fn display_title(&self) -> Option<String> {
        self.title.clone().or_else(|| self.preview.clone())
    }
}

fn sanitize_summary_text(raw: Option<String>) -> Option<String> {
    let cleaned = sanitize_inline_text(&raw?);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn parse_summary_timestamp_secs(raw: Option<String>) -> Option<i64> {
    let raw = raw?;
    let trimmed = raw.trim();
    if trimmed.as_bytes().get(10) == Some(&b' ') {
        let normalized = format!("{}T{}", &trimmed[..10], &trimmed[11..]);
        parse_rfc3339_unix_secs(&normalized)
    } else {
        parse_rfc3339_unix_secs(trimmed)
    }
}

fn extract_workspace_info(raw_uris: Option<String>) -> (Option<String>, Vec<String>) {
    let Some(raw) = raw_uris else {
        return (None, Vec::new());
    };
    let Ok(uris) = serde_json::from_str::<Vec<String>>(&raw) else {
        return (None, Vec::new());
    };
    let mut primary_name: Option<String> = None;
    let mut paths: Vec<String> = Vec::new();
    for uri in uris {
        let trimmed = uri.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let path_part = trimmed.strip_prefix("file://").unwrap_or(trimmed);
        let Some(clean_path) = sanitize_summary_text(Some(path_part.to_string())) else {
            continue;
        };
        if primary_name.is_none() {
            if let Some(name) = path_part.rsplit('/').find(|seg| !seg.is_empty()) {
                primary_name = sanitize_summary_text(Some(name.to_string()));
            }
        }
        if !paths.contains(&clean_path) {
            paths.push(clean_path);
        }
    }
    (primary_name, paths)
}

fn normalize_conversation_status(
    raw_status: Option<&str>,
    not_fully_idle: bool,
    killed: bool,
) -> Option<ConversationStatus> {
    let is_running = not_fully_idle
        || raw_status.is_some_and(|s| s.trim().eq_ignore_ascii_case("CASCADE_RUN_STATUS_RUNNING"));
    if is_running {
        Some(ConversationStatus::Running)
    } else if killed {
        Some(ConversationStatus::Killed)
    } else {
        None
    }
}

/// Loads display metadata and parent links from `conversation_summaries.db`, enriching missing
/// `parent_conversation_id` links from `conversation_parents` when present.
pub(super) fn load_conversation_summaries(root: &Path) -> HashMap<String, IndexedSummaryRow> {
    let mut out = HashMap::new();
    let SummariesDbOpen::Opened(conn) = open_summaries_db(root) else {
        return out;
    };

    let cols = table_columns(&conn, "conversation_summaries");
    if cols.contains("conversation_id") {
        let col_or = |name: &'static str, fallback: &'static str| -> &'static str {
            if cols.contains(name) {
                name
            } else {
                fallback
            }
        };
        let sql = format!(
            "SELECT conversation_id, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM conversation_summaries",
            col_or("title", "''"),
            col_or("preview", "''"),
            col_or("workspace_uris", "''"),
            col_or("agent_name", "''"),
            col_or("parent_conversation_id", "''"),
            col_or("step_count", "NULL"),
            col_or("last_modified_time", "''"),
            col_or("status", "''"),
            col_or("not_fully_idle", "0"),
            col_or("killed", "0"),
            col_or("nesting_depth", "0"),
        );

        if let Ok(mut stmt) = conn.prepare(&sql) {
            if let Ok(mut rows) = stmt.query([]) {
                while let Ok(Some(row)) = rows.next() {
                    let Ok(id) = row.get::<_, String>(0) else {
                        continue;
                    };
                    if !is_valid_uuid(&id) {
                        continue;
                    }
                    let lower_id = id.to_ascii_lowercase();
                    let step_count = row
                        .get::<_, Option<i64>>(6)
                        .ok()
                        .flatten()
                        .filter(|&v| v > 0)
                        .map(|v| v as u64);
                    let (workspace, workspace_paths) =
                        extract_workspace_info(row.get::<_, Option<String>>(3).ok().flatten());
                    let not_fully_idle =
                        row.get::<_, Option<i64>>(9).ok().flatten().unwrap_or(0) != 0;
                    let killed = row.get::<_, Option<i64>>(10).ok().flatten().unwrap_or(0) != 0;
                    let status = normalize_conversation_status(
                        row.get::<_, Option<String>>(8).ok().flatten().as_deref(),
                        not_fully_idle,
                        killed,
                    );
                    let nesting_depth = row
                        .get::<_, Option<i64>>(11)
                        .ok()
                        .flatten()
                        .filter(|&v| v > 0)
                        .and_then(|v| u32::try_from(v).ok());
                    out.insert(
                        lower_id,
                        IndexedSummaryRow {
                            title: sanitize_summary_text(
                                row.get::<_, Option<String>>(1).ok().flatten(),
                            ),
                            preview: sanitize_summary_text(
                                row.get::<_, Option<String>>(2).ok().flatten(),
                            ),
                            workspace,
                            workspace_paths,
                            agent_name: sanitize_summary_text(
                                row.get::<_, Option<String>>(4).ok().flatten(),
                            ),
                            parent_conversation_id: sanitize_summary_text(
                                row.get::<_, Option<String>>(5).ok().flatten(),
                            )
                            .filter(|p| is_valid_uuid(p))
                            .map(|p| p.to_ascii_lowercase()),
                            nesting_depth,
                            step_count,
                            status,
                            last_modified_secs: parse_summary_timestamp_secs(
                                row.get::<_, Option<String>>(7).ok().flatten(),
                            ),
                        },
                    );
                }
            }
        }
    }

    let mut parent_edges = Vec::new();
    if query_parent_edges_from_table(
        &conn,
        "conversation_parents",
        "conversation_id",
        "parent_id",
        &mut parent_edges,
    )
    .is_some()
    {
        for (child, parent) in parent_edges {
            let entry = out.entry(child).or_default();
            if entry.parent_conversation_id.is_none() {
                entry.parent_conversation_id = Some(parent);
            }
        }
    }

    out
}

/// Parent and active-conversation guard sets derived from `conversation_summaries.db`
/// to protect live or parent conversations during `clean-empty`.
#[derive(Default)]
pub(super) struct RootSafetyIndex {
    pub(super) parent_ids: HashSet<String>,
    pub(super) active_ids: HashSet<String>,
}

pub(super) fn load_root_safety_index(root: &Path) -> RootSafetyIndex {
    let mut index = RootSafetyIndex::default();
    let SummariesDbOpen::Opened(conn) = open_summaries_db(root) else {
        return index;
    };

    let cols = table_columns(&conn, "conversation_summaries");
    if cols.contains("conversation_id") {
        let col_or = |name: &'static str| -> &'static str {
            if cols.contains(name) {
                name
            } else {
                "NULL"
            }
        };
        let sql = format!(
            "SELECT conversation_id, {}, {}, {} FROM conversation_summaries",
            col_or("parent_conversation_id"),
            col_or("status"),
            col_or("not_fully_idle"),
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
