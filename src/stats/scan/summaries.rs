//! Centralized read-only access to `conversation_summaries.db` (`conversation_summaries` and
//! `conversation_parents` tables) with schema probing via `PRAGMA table_info`.

use std::borrow::Cow;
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
    pub(super) is_active: bool,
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

fn is_windows_drive_prefix(s: &str) -> bool {
    matches!(s.as_bytes(), [d, b':'] | [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic())
}

/// Decodes `%XX` escapes into UTF-8, keeping `%00` literal and falling back to `input` on invalid UTF-8.
fn percent_decode_utf8(input: &str) -> String {
    let (mut raw, mut b) = (Vec::with_capacity(input.len()), input.as_bytes());
    while let Some((&first, rest)) = b.split_first() {
        if let Some((v, tail)) = b.strip_prefix(b"%").and_then(|s| {
            let (&[h, l], tail) = s.split_first_chunk::<2>()?;
            let v = ((char::from(h).to_digit(16)? << 4) | char::from(l).to_digit(16)?) as u8;
            (v != 0).then_some((v, tail))
        }) {
            raw.push(v);
            b = tail;
        } else {
            raw.push(first);
            b = rest;
        }
    }
    String::from_utf8(raw).unwrap_or_else(|_| input.to_string())
}

fn decode_workspace_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let decoded = match trimmed.split_at_checked(7) {
        Some((p, rest)) if p.eq_ignore_ascii_case("file://") => {
            let body = match rest.split_at_checked(10) {
                Some((h, _)) if h.eq_ignore_ascii_case("localhost/") => &rest[9..],
                _ => rest,
            };
            let mut s = percent_decode_utf8(body);
            if !body.starts_with('/') && !is_windows_drive_prefix(&s) {
                s.insert_str(0, "//");
            } else if s.strip_prefix('/').is_some_and(is_windows_drive_prefix) {
                s.remove(0);
            }
            Cow::Owned(s)
        }
        _ => Cow::Borrowed(trimmed),
    };
    let path = if decoded == "/" || (decoded.len() == 3 && is_windows_drive_prefix(&decoded)) {
        decoded.as_ref()
    } else {
        decoded.trim_end_matches(['/', '\\'])
    };
    let cleaned = sanitize_inline_text(path);
    (!cleaned.is_empty()).then_some(cleaned)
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
        let Some(clean_path) = decode_workspace_uri(&uri) else {
            continue;
        };
        if primary_name.is_none() {
            if let Some(name) = clean_path.rsplit(['/', '\\']).find(|seg| !seg.is_empty()) {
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
    let upper = raw_status.map(|s| s.trim().to_ascii_uppercase());
    if upper.as_deref().is_some_and(|s| s.contains("WAITING")) {
        Some(ConversationStatus::Waiting)
    } else if not_fully_idle || upper.as_deref().is_some_and(|s| s.contains("RUNNING")) {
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
                    let Ok(id_raw) = row.get::<_, String>(0) else {
                        continue;
                    };
                    let id = id_raw.trim();
                    if !is_valid_uuid(id) {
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
                    let raw_status = row.get::<_, Option<String>>(8).ok().flatten();
                    let not_fully_idle =
                        row.get::<_, Option<i64>>(9).ok().flatten().unwrap_or(0) != 0;
                    let killed = row.get::<_, Option<i64>>(10).ok().flatten().unwrap_or(0) != 0;
                    let status = normalize_conversation_status(
                        raw_status.as_deref(),
                        not_fully_idle,
                        killed,
                    );
                    let is_active = matches!(
                        status,
                        Some(ConversationStatus::Running | ConversationStatus::Waiting)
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
                            is_active,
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
    for (id, row) in load_conversation_summaries(root) {
        if let Some(parent) = row.parent_conversation_id {
            index.parent_ids.insert(parent);
        }
        if row.is_active {
            index.active_ids.insert(id);
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_encoded_windows_legacy_and_unc_file_uris() {
        let eq = |u, want| assert_eq!(decode_workspace_uri(u).as_deref(), Some(want));
        eq("file:///a/My%20Project/", "/a/My Project");
        eq("file:///a/%E9%A1%B9%E7%9B%AE", "/a/项目");
        eq("file://localhost/a/app%201/", "/a/app 1");
        eq("file:///C:/a/My%20Repo/", "C:/a/My Repo");
        eq("file:///c%3A/a/repo", "c:/a/repo");
        eq("file://C:/a/legacy/", "C:/a/legacy");
        eq("file://wsl.localhost/U/r/", "//wsl.localhost/U/r");
        eq("file:///a/100%25_ok", "/a/100%_ok");
        eq("file:///a/bad%ZZ%00", "/a/bad%ZZ%00");
        eq("file:///a/bad%FF", "/a/bad%FF");
        let (name, paths) = extract_workspace_info(Some(
            r#"["file:///C:/a/My%20Repo/","file:///a/%E9%A1%B9%E7%9B%AE"]"#.into(),
        ));
        assert_eq!(name.as_deref(), Some("My Repo"));
        assert_eq!(paths, ["C:/a/My Repo", "/a/项目"]);
    }

    #[test]
    fn normalizes_waiting_running_and_killed_status_precedence() {
        use ConversationStatus::{Killed, Running, Waiting};
        let eq = |s, i, k, w| assert_eq!(normalize_conversation_status(s, i, k), w);
        let (wait, run, idle) = (
            Some("CASCADE_RUN_STATUS_WAITING_FOR_USER"),
            Some("CASCADE_RUN_STATUS_RUNNING"),
            Some("CASCADE_RUN_STATUS_IDLE"),
        );
        eq(wait, true, true, Some(Waiting));
        eq(Some(" waiting "), false, false, Some(Waiting));
        eq(run, false, true, Some(Running));
        eq(idle, true, true, Some(Running));
        eq(idle, false, true, Some(Killed));
        eq(idle, false, false, None);
        eq(None, false, false, None);
    }
}
