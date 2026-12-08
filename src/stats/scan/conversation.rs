//! Single-conversation stats reporting and historical conversation catalog.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::summaries::{load_conversation_summaries, IndexedSummaryRow};
use super::{
    bfs_descendant_ids, db_file_fingerprint, deduplicate_parent_priority_turns,
    discover_sqlite_db_targets, extract_sqlite_db_data, format_local_minute, merge_raw_turn,
    scan_sqlite_targets_indexed, valid_decode_speed, valid_ttft_secs, DbFileFingerprint, RawTurn,
    ScannedDbData, TurnPricer, STATS_SCAN_CACHE_FILE,
};
use crate::agy::db::{
    compute_median, is_valid_uuid, read_db_with_seqlock, resolve_conversation_db_path,
    safe_sqlite_metadata,
};
use crate::stats::metric::{cache_hit_pct, StatsMetric};
use crate::stats::pricing::{round_usd_6, PricingCatalog};
use crate::stats::{
    finalize_models, mid_session_miss_flags, ConversationDiagnostics, ConversationListItem,
    ConversationStatsReport, ConversationTurnStats, ModelAccumulator, PeriodSummary, SqliteStats,
    SubagentConversationStats, UsageDelta,
};
use crate::sys::fs::modified_timestamp;
use crate::sys::time::TimeZoneSpec;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RootWatchFingerprint {
    dir_mtime: Option<(i64, u32)>,
    summaries_fp: Option<DbFileFingerprint>,
}

fn probe_root_watch_fingerprint(root: &Path) -> RootWatchFingerprint {
    RootWatchFingerprint {
        dir_mtime: fs::symlink_metadata(root.join("conversations"))
            .ok()
            .map(|m| modified_timestamp(&m)),
        summaries_fp: db_file_fingerprint(&root.join("conversation_summaries.db")),
    }
}

fn safe_db_mtime_secs(path: &Path) -> Option<i64> {
    safe_sqlite_metadata(path)
        .map(|m| modified_timestamp(&m).0)
        .filter(|&secs| secs > 0)
}

/// Lightweight metadata-only fingerprint for live-watching a single conversation and its subagents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::stats) struct ConversationWatchFingerprint {
    root_idx: Option<usize>,
    root_fp: RootWatchFingerprint,
    main_fp: Option<DbFileFingerprint>,
    subagent_fps: Vec<(String, Option<DbFileFingerprint>)>,
}

/// Computes a zero-SQLite-open change fingerprint for a conversation, its `conversation_summaries.db`,
/// its `conversations/` directory, and all currently known descendant subagent DBs.
pub(in crate::stats) fn conversation_watch_fingerprint(
    roots: &[(&'static str, PathBuf)],
    conv_id: &str,
    known_subagent_ids: &[String],
) -> ConversationWatchFingerprint {
    for (idx, (_, root)) in roots.iter().enumerate() {
        let Some(db_path) = resolve_conversation_db_path(root, conv_id) else {
            continue;
        };
        let mut subagent_fps: Vec<(String, Option<DbFileFingerprint>)> = known_subagent_ids
            .iter()
            .map(|sub_id| {
                let fp = resolve_conversation_db_path(root, sub_id)
                    .and_then(|p| db_file_fingerprint(&p));
                (sub_id.clone(), fp)
            })
            .collect();
        subagent_fps.sort_by(|a, b| a.0.cmp(&b.0));
        return ConversationWatchFingerprint {
            root_idx: Some(idx),
            root_fp: probe_root_watch_fingerprint(root),
            main_fp: db_file_fingerprint(&db_path),
            subagent_fps,
        };
    }

    ConversationWatchFingerprint::default()
}

/// Lightweight metadata-only fingerprint for live-watching the historical conversations list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::stats) struct ConversationsListFingerprint {
    roots: Vec<RootWatchFingerprint>,
    dbs: Vec<(String, Option<DbFileFingerprint>)>,
}

/// Computes a zero-SQLite-open change fingerprint across all AGY roots' conversation lists.
pub(in crate::stats) fn conversations_list_fingerprint(
    roots: &[(&'static str, PathBuf)],
) -> ConversationsListFingerprint {
    let root_fps = roots
        .iter()
        .map(|(_, root)| probe_root_watch_fingerprint(root))
        .collect();
    let mut dbs: Vec<(String, Option<DbFileFingerprint>)> = discover_sqlite_db_targets(roots)
        .into_iter()
        .map(|t| (t.conversation_id, db_file_fingerprint(&t.path)))
        .collect();
    dbs.sort_by(|a, b| a.0.cmp(&b.0));
    ConversationsListFingerprint {
        roots: root_fps,
        dbs,
    }
}

#[derive(Debug, Clone)]
struct ResolvedConversationTarget {
    source: &'static str,
    root: PathBuf,
    conversation_id: String,
    db_path: PathBuf,
    db_mtime_secs: Option<i64>,
}

fn resolve_conversation_target(
    roots: &[(&'static str, PathBuf)],
    query: &str,
) -> io::Result<ResolvedConversationTarget> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "conversation ID cannot be empty",
        ));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid conversation ID '{trimmed}': expected a UUID or hex prefix"),
        ));
    }

    if is_valid_uuid(trimmed) {
        let canonical_id = trimmed.to_ascii_lowercase();
        for (source, root) in roots {
            if let Some(db_path) = resolve_conversation_db_path(root, trimmed) {
                let db_mtime_secs = safe_db_mtime_secs(&db_path);
                return Ok(ResolvedConversationTarget {
                    source,
                    root: root.clone(),
                    conversation_id: canonical_id,
                    db_path,
                    db_mtime_secs,
                });
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("conversation '{trimmed}' not found"),
        ));
    }

    if trimmed.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "conversation ID prefix '{trimmed}' is too short (use at least 4 hex characters or a full UUID)"
            ),
        ));
    }

    let prefix = trimmed.to_ascii_lowercase();
    let mut matches: Vec<ResolvedConversationTarget> = discover_sqlite_db_targets(roots)
        .into_iter()
        .filter(|t| t.conversation_id.starts_with(&prefix))
        .map(|t| ResolvedConversationTarget {
            source: t.source,
            root: t.root,
            conversation_id: t.conversation_id,
            db_path: t.path,
            db_mtime_secs: t.db_mtime_secs,
        })
        .collect();

    let Some(first) = matches.pop() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("conversation '{trimmed}' not found"),
        ));
    };
    if matches.is_empty() {
        return Ok(first);
    }
    matches.push(first);
    let count = matches.len();
    matches.sort_by(|a, b| a.conversation_id.cmp(&b.conversation_id));
    let preview: Vec<&str> = matches
        .iter()
        .take(5)
        .map(|m| m.conversation_id.as_str())
        .collect();
    let suffix = if count > preview.len() { ", ..." } else { "" };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "ambiguous conversation prefix '{trimmed}' matches {count} conversations: {}{suffix}",
            preview.join(", ")
        ),
    ))
}

fn turn_usage_delta(turn: &RawTurn, cost_usd: Option<f64>) -> (u64, UsageDelta) {
    let prompt_tokens = turn
        .input_tokens
        .saturating_add(turn.cache_read_tokens)
        .saturating_add(turn.cache_write_tokens);
    let total_tokens = prompt_tokens.saturating_add(turn.output_tokens);
    (
        prompt_tokens,
        UsageDelta {
            input_tokens: turn.input_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_write_tokens: turn.cache_write_tokens,
            output_tokens: turn.output_tokens,
            thinking_tokens: turn.thinking_tokens,
            total_tokens,
            cost_usd,
        },
    )
}

fn span_secs(first_ts: Option<i64>, last_ts: Option<i64>) -> Option<u64> {
    match (first_ts, last_ts) {
        (Some(a), Some(b)) if b >= a => Some(b.abs_diff(a)),
        _ => None,
    }
}

fn apply_conversation_rollup(
    item: &mut ConversationListItem,
    main_idx: usize,
    descendant_indices: &[usize],
    scanned_slots: &[Option<ScannedDbData>],
    pricer: &TurnPricer<'_, '_>,
) {
    let mut diagnostics = scanned_slots[main_idx]
        .as_ref()
        .map_or_default(|d| d.diagnostics);

    let owned_deduped: Vec<RawTurn>;
    let turns_slice: &[RawTurn] = if descendant_indices.is_empty() {
        scanned_slots[main_idx]
            .as_ref()
            .map_or(&[], |d| d.turns.as_slice())
    } else {
        let mut combined: Vec<(bool, RawTurn)> = Vec::new();
        if let Some(main_data) = scanned_slots[main_idx].as_ref() {
            combined.extend(main_data.turns.iter().cloned().map(|t| (false, t)));
        }
        for &desc_idx in descendant_indices {
            if let Some(desc_data) = scanned_slots[desc_idx].as_ref() {
                diagnostics.merge(&desc_data.diagnostics);
                combined.extend(desc_data.turns.iter().cloned().map(|t| (true, t)));
            }
        }
        owned_deduped = deduplicate_parent_priority_turns(
            combined,
            |(_, turn)| turn,
            |(is_sub, _)| *is_sub,
            |existing, (_, turn)| merge_raw_turn(&mut existing.1, turn),
        )
        .into_iter()
        .map(|(_, turn)| turn)
        .collect();
        &owned_deduped
    };

    let mut summary = PeriodSummary::default();
    let mut peak_context_tokens: Option<u64> = None;
    let mut first_ts: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut model_totals: HashMap<String, (u64, i64)> = HashMap::new();

    for turn in turns_slice {
        if !turn.has_billable_usage() {
            continue;
        }
        if let Some(ts) = turn.ts_secs {
            first_ts = Some(first_ts.map_or(ts, |prev| prev.min(ts)));
            last_ts = Some(last_ts.map_or(ts, |prev| prev.max(ts)));
        }
        let resolved = pricer.price_turn(turn);
        let (prompt_tokens, delta) = turn_usage_delta(turn, resolved.cost_usd);
        if prompt_tokens > 0 {
            peak_context_tokens =
                Some(peak_context_tokens.map_or(prompt_tokens, |prev| prev.max(prompt_tokens)));
        }
        summary.record_usage(delta);
        let entry = model_totals.entry(resolved.model_group).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(delta.total_tokens);
        if let Some(ts) = turn.ts_secs {
            entry.1 = entry.1.max(ts);
        }
    }

    let mut ranked_models: Vec<(String, u64, i64)> = model_totals
        .into_iter()
        .map(|(name, (tok, ts))| (name, tok, ts))
        .collect();
    ranked_models.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let models: Vec<String> = ranked_models.into_iter().map(|(name, _, _)| name).collect();

    item.model = models.first().cloned();
    item.models = models;
    item.turns = summary.requests;
    item.total_tokens = summary.total_tokens;
    item.peak_context_tokens = peak_context_tokens;
    item.cache_hit_pct = cache_hit_pct(
        summary.input_tokens,
        summary.cache_read_tokens,
        summary.cache_write_tokens,
    );
    item.priced_usd = (summary.priced_requests > 0).then(|| round_usd_6(summary.priced_usd));
    item.unpriced_requests = summary.unpriced_requests;
    item.duration_secs = span_secs(first_ts, last_ts);
    item.diagnostics = diagnostics;
}

/// Lists all discoverable historical conversations across `roots`, enriched from
/// `conversation_summaries.db` and `stats_scan_cache.pb` (incrementally scanning
/// missing/stale DBs and rolling up main + descendant subagent usage), sorted newest first.
pub(in crate::stats) fn list_conversations(
    roots: &[(&'static str, PathBuf)],
    tz: &TimeZoneSpec,
    cache_dir: Option<&Path>,
    pricing: &PricingCatalog,
) -> Vec<ConversationListItem> {
    let targets = discover_sqlite_db_targets(roots);
    let cache_path = cache_dir.map(|d| d.join(STATS_SCAN_CACHE_FILE));
    let (scanned_slots, _, _) = scan_sqlite_targets_indexed(&targets, cache_path.as_deref());
    let pricer = TurnPricer::build(
        pricing,
        scanned_slots
            .iter()
            .flatten()
            .flat_map(|data| data.turns.iter()),
    );

    let mut summaries_by_root: HashMap<PathBuf, HashMap<String, IndexedSummaryRow>> =
        HashMap::new();
    let mut id_to_idx: HashMap<String, usize> = HashMap::with_capacity(targets.len());
    let mut parent_links: HashMap<String, String> = HashMap::new();
    let mut items: Vec<ConversationListItem> = Vec::with_capacity(targets.len());

    for (idx, target) in targets.iter().enumerate() {
        let summaries = summaries_by_root
            .entry(target.root.clone())
            .or_insert_with(|| load_conversation_summaries(&target.root));
        let indexed = summaries.get(&target.conversation_id);
        let title = indexed.and_then(IndexedSummaryRow::display_title);
        let parent_id = indexed.and_then(|s| s.parent_conversation_id.clone());
        if let Some(parent) = parent_id.as_ref() {
            parent_links.insert(target.conversation_id.clone(), parent.clone());
        }
        let last_modified_secs = indexed
            .and_then(|s| s.last_modified_secs)
            .or(target.db_mtime_secs)
            .unwrap_or(0);
        let last_modified_local = format_local_minute(tz, last_modified_secs);

        id_to_idx.insert(target.conversation_id.clone(), idx);
        items.push(ConversationListItem {
            conversation_id: target.conversation_id.clone(),
            source: target.source.to_string(),
            title,
            workspace: indexed.and_then(|s| s.workspace.clone()),
            workspace_paths: indexed.map_or_else(Vec::new, |s| s.workspace_paths.clone()),
            agent_name: indexed.and_then(|s| s.agent_name.clone()),
            parent_conversation_id: parent_id,
            nesting_depth: indexed.and_then(|s| s.nesting_depth),
            subagent_count: 0,
            step_count: indexed.and_then(|s| s.step_count),
            status: indexed.and_then(|s| s.status),
            last_modified_secs,
            last_modified_local,
            db_size_bytes: target.db_size_bytes,
            ..Default::default()
        });
    }

    // Attribute each child DB to every ancestor (depth <= 8, cycle-safe) for both subagent count
    // and main + descendant usage/diagnostic rollup, and inherit ancestor workspace info when empty.
    let mut descendants_by_idx: Vec<Vec<usize>> = vec![Vec::new(); items.len()];
    let mut inherited_ws: Vec<Option<(Option<String>, Vec<String>)>> = vec![None; items.len()];
    for (child_idx, item) in items.iter().enumerate() {
        let mut visited: HashSet<&str> = HashSet::from([item.conversation_id.as_str()]);
        let mut cursor = item.parent_conversation_id.as_deref();
        let mut depth = 0usize;
        while let Some(parent) = cursor {
            if depth >= 8 || !visited.insert(parent) {
                break;
            }
            if let Some(&ancestor_idx) = id_to_idx.get(parent) {
                descendants_by_idx[ancestor_idx].push(child_idx);
                if item.workspace_paths.is_empty()
                    && inherited_ws[child_idx].is_none()
                    && (!items[ancestor_idx].workspace_paths.is_empty()
                        || items[ancestor_idx].workspace.is_some())
                {
                    inherited_ws[child_idx] = Some((
                        items[ancestor_idx].workspace.clone(),
                        items[ancestor_idx].workspace_paths.clone(),
                    ));
                }
            }
            cursor = parent_links.get(parent).map(String::as_str);
            depth += 1;
        }
    }

    for (idx, item) in items.iter_mut().enumerate() {
        if let Some((ws_name, ws_paths)) = inherited_ws[idx].take() {
            if item.workspace.is_none() {
                item.workspace = ws_name;
            }
            item.workspace_paths = ws_paths;
        }
        let desc = &descendants_by_idx[idx];
        item.subagent_count = desc.len();
        apply_conversation_rollup(item, idx, desc, &scanned_slots, &pricer);
    }

    items.retain(|it| !it.is_empty_conversation());
    items.sort_by(|a, b| {
        b.last_modified_secs
            .cmp(&a.last_modified_secs)
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });
    items
}

/// Walks descendant conversation IDs in memory (BFS, depth <= 8, cycle-safe) from a
/// preloaded `conversation_summaries.db` map so callers never open the summary DB twice.
fn descendant_ids_from_summaries(
    summaries: &HashMap<String, IndexedSummaryRow>,
    root_id: &str,
) -> Vec<String> {
    bfs_descendant_ids(
        summaries.iter().filter_map(|(id, row)| {
            row.parent_conversation_id
                .as_deref()
                .map(|parent| (id.as_str(), parent))
        }),
        root_id,
    )
}

struct ConversationTurnSlot {
    conversation_id: String,
    is_subagent: bool,
    order: usize,
    turn: RawTurn,
}

#[derive(Default)]
struct UsageGroup {
    summary: PeriodSummary,
    speeds: Vec<f64>,
    ttfts: Vec<f64>,
}

impl UsageGroup {
    fn record(&mut self, delta: UsageDelta, speed: Option<f64>, ttft: Option<f64>) {
        self.summary.record_usage(delta);
        if let Some(s) = speed {
            self.speeds.push(s);
        }
        if let Some(t) = ttft {
            self.ttfts.push(t);
        }
    }
}

fn push_db_turns(
    tagged_turns: &mut Vec<ConversationTurnSlot>,
    conversation_id: &str,
    is_subagent: bool,
    turns: Vec<RawTurn>,
) {
    for turn in turns {
        let order = tagged_turns.len();
        tagged_turns.push(ConversationTurnSlot {
            conversation_id: conversation_id.to_string(),
            is_subagent,
            order,
            turn,
        });
    }
}

fn load_conversation_turn_slots(
    target: &ResolvedConversationTarget,
    desc_ids: &[String],
) -> (
    Vec<ConversationTurnSlot>,
    Vec<String>,
    u64,
    ConversationDiagnostics,
) {
    let mut tagged_turns: Vec<ConversationTurnSlot> = Vec::new();
    let mut db_files: u64 = 1;
    let mut diagnostics = ConversationDiagnostics::default();

    if let Some((data, _)) = read_db_with_seqlock(&target.db_path, |conn| {
        extract_sqlite_db_data(conn, target.db_mtime_secs, Some(&target.conversation_id))
    }) {
        diagnostics.main.merge(&data.diagnostics);
        diagnostics.total.merge(&data.diagnostics);
        push_db_turns(
            &mut tagged_turns,
            &target.conversation_id,
            false,
            data.turns,
        );
    }

    let mut active_subagent_ids: Vec<String> = Vec::new();
    for desc_id in desc_ids {
        let Some(desc_path) = resolve_conversation_db_path(&target.root, desc_id) else {
            continue;
        };
        let desc_mtime = safe_db_mtime_secs(&desc_path);
        let lower_desc_id = desc_id.to_ascii_lowercase();
        let Some((data, _)) = read_db_with_seqlock(&desc_path, |conn| {
            extract_sqlite_db_data(conn, desc_mtime, Some(&lower_desc_id))
        }) else {
            continue;
        };
        db_files += 1;
        diagnostics.subagents.merge(&data.diagnostics);
        diagnostics.total.merge(&data.diagnostics);
        push_db_turns(&mut tagged_turns, &lower_desc_id, true, data.turns);
        active_subagent_ids.push(lower_desc_id);
    }

    (tagged_turns, active_subagent_ids, db_files, diagnostics)
}

/// Scans a single conversation (and any descendant subagent conversations) and produces
/// a complete [`ConversationStatsReport`] including its [`ConversationDiagnostics`].
pub(in crate::stats) fn collect_conversation_stats_report(
    roots: &[(&'static str, PathBuf)],
    conversation_query: &str,
    now_unix_secs: u64,
    tz: &TimeZoneSpec,
    pricing: &PricingCatalog,
    sort_metric: StatsMetric,
) -> io::Result<ConversationStatsReport> {
    let target = resolve_conversation_target(roots, conversation_query)?;
    let timezone = tz.format_offset_at(i64::try_from(now_unix_secs).unwrap_or(i64::MAX));

    // Open `conversation_summaries.db` once to resolve both descendants and display metadata.
    let summary_meta = load_conversation_summaries(&target.root);
    let desc_ids = descendant_ids_from_summaries(&summary_meta, &target.conversation_id);
    let (tagged_turns, active_subagent_ids, db_files, diagnostics) =
        load_conversation_turn_slots(&target, &desc_ids);

    let mut deduped = deduplicate_parent_priority_turns(
        tagged_turns,
        |slot| &slot.turn,
        |slot| slot.is_subagent,
        |existing, slot| {
            existing.order = existing.order.min(slot.order);
            merge_raw_turn(&mut existing.turn, slot.turn);
        },
    );

    deduped.sort_by_key(|slot| (slot.turn.ts_secs.unwrap_or(i64::MAX), slot.order));

    let pricer = TurnPricer::build(pricing, deduped.iter().map(|slot| &slot.turn));

    let mut sqlite = SqliteStats {
        db_files,
        ..Default::default()
    };
    let mut speed_samples = Vec::new();
    let mut ttft_samples = Vec::new();
    let mut totals = PeriodSummary::default();
    let mut main_group = UsageGroup::default();
    let mut sub_group = UsageGroup::default();
    let mut model_map: HashMap<String, ModelAccumulator> = HashMap::new();
    let mut subagent_map: HashMap<String, UsageGroup> = active_subagent_ids
        .iter()
        .map(|id| (id.clone(), UsageGroup::default()))
        .collect();
    let mut first_ts: Option<i64> = None;
    let mut last_ts: Option<i64> = None;
    let mut peak_context_tokens: Option<u64> = None;
    let mut turns_out: Vec<ConversationTurnStats> = Vec::new();

    for slot in &deduped {
        let turn = &slot.turn;
        let decode_speed = valid_decode_speed(turn.decode_speed);
        let ttft_secs = valid_ttft_secs(turn.ttft_secs);

        if let Some(speed) = decode_speed {
            sqlite.completed_turns += 1;
            sqlite.total_output_tokens = sqlite
                .total_output_tokens
                .saturating_add(turn.output_tokens);
            speed_samples.push(speed);
        }
        if let Some(ttft) = ttft_secs {
            ttft_samples.push(ttft);
        }

        if !turn.has_billable_usage() {
            continue;
        }

        if let Some(ts) = turn.ts_secs {
            first_ts = Some(first_ts.map_or(ts, |prev| prev.min(ts)));
            last_ts = Some(last_ts.map_or(ts, |prev| prev.max(ts)));
        }

        let resolved = pricer.price_turn(turn);
        let (prompt_tokens, delta) = turn_usage_delta(turn, resolved.cost_usd);
        if prompt_tokens > 0 {
            peak_context_tokens =
                Some(peak_context_tokens.map_or(prompt_tokens, |prev| prev.max(prompt_tokens)));
        }

        totals.record_usage(delta);
        if slot.is_subagent {
            sub_group.record(delta, decode_speed, ttft_secs);
            subagent_map
                .entry(slot.conversation_id.clone())
                .or_default()
                .record(delta, decode_speed, ttft_secs);
        } else {
            main_group.record(delta, decode_speed, ttft_secs);
        }
        let model_entry = model_map.entry(resolved.model_group.clone()).or_default();
        if model_entry.pricing_key.is_none() {
            model_entry.pricing_key = resolved.pricing_key;
        }
        model_entry.summary.record_usage(delta);
        if let Some(speed) = decode_speed {
            model_entry.speeds.push(speed);
        }
        if let Some(ttft) = ttft_secs {
            model_entry.ttfts.push(ttft);
        }

        turns_out.push(ConversationTurnStats {
            index: turns_out.len() + 1,
            conversation_id: slot.conversation_id.clone(),
            is_subagent: slot.is_subagent,
            timestamp_local: turn.ts_secs.map(|ts| tz.local_datetime_string(ts)),
            model: resolved.model_group,
            input_tokens: turn.input_tokens,
            cache_read_tokens: turn.cache_read_tokens,
            cache_write_tokens: turn.cache_write_tokens,
            output_tokens: turn.output_tokens,
            thinking_tokens: turn.thinking_tokens,
            total_tokens: delta.total_tokens,
            cache_hit_pct: cache_hit_pct(
                turn.input_tokens,
                turn.cache_read_tokens,
                turn.cache_write_tokens,
            ),
            priced_usd: resolved.cost_usd,
            tok_per_sec: decode_speed,
            ttft_secs,
        });
    }

    let miss_flags = mid_session_miss_flags(&turns_out);
    let mut mid_session_misses: u64 = 0;
    let mut mid_session_miss_usd: f64 = 0.0;
    for (turn, is_miss) in turns_out.iter().zip(miss_flags) {
        if is_miss {
            mid_session_misses += 1;
            if let Some(usd) = turn.priced_usd {
                mid_session_miss_usd += usd;
            }
        }
    }

    totals.priced_usd = round_usd_6(totals.priced_usd);
    main_group.summary.priced_usd = round_usd_6(main_group.summary.priced_usd);
    sub_group.summary.priced_usd = round_usd_6(sub_group.summary.priced_usd);
    sqlite.ttft_samples = ttft_samples.len();
    sqlite.median_tok_per_sec = compute_median(&speed_samples);
    sqlite.median_ttft_secs = compute_median(&ttft_samples);

    let duration_secs = span_secs(first_ts, last_ts);

    let models = finalize_models(model_map, sort_metric);
    let mut subagents: Vec<SubagentConversationStats> = subagent_map
        .into_iter()
        .map(|(conv_id, mut acc)| {
            acc.summary.priced_usd = round_usd_6(acc.summary.priced_usd);
            let meta = summary_meta.get(&conv_id);
            SubagentConversationStats {
                conversation_id: conv_id,
                agent_name: meta.and_then(|m| m.agent_name.clone()),
                title: meta.and_then(IndexedSummaryRow::display_title),
                summary: acc.summary,
                median_tok_per_sec: compute_median(&acc.speeds),
                median_ttft_secs: compute_median(&acc.ttfts),
            }
        })
        .collect();
    subagents.sort_by(|a, b| {
        sort_metric
            .extract(&a.summary)
            .cmp_desc(sort_metric.extract(&b.summary))
            .then_with(|| b.summary.total_tokens.cmp(&a.summary.total_tokens))
            .then_with(|| a.conversation_id.cmp(&b.conversation_id))
    });

    let root_meta = summary_meta.get(&target.conversation_id);
    Ok(ConversationStatsReport {
        conversation_id: target.conversation_id,
        title: root_meta.and_then(IndexedSummaryRow::display_title),
        parent_conversation_id: root_meta.and_then(|m| m.parent_conversation_id.clone()),
        agent_name: root_meta.and_then(|m| m.agent_name.clone()),
        source: target.source.to_string(),
        timezone,
        first_turn_local: first_ts.map(|ts| tz.local_datetime_string(ts)),
        last_turn_local: last_ts.map(|ts| tz.local_datetime_string(ts)),
        duration_secs,
        peak_context_tokens,
        mid_session_misses,
        mid_session_miss_usd: round_usd_6(mid_session_miss_usd),
        totals,
        main: main_group.summary,
        subagents_summary: sub_group.summary,
        main_median_tok_per_sec: compute_median(&main_group.speeds),
        main_median_ttft_secs: compute_median(&main_group.ttfts),
        subagents_median_tok_per_sec: compute_median(&sub_group.speeds),
        subagents_median_ttft_secs: compute_median(&sub_group.ttfts),
        models,
        subagents,
        turns: turns_out,
        sqlite,
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::agy::protobuf::GenBlobSpec;
    use crate::stats::pricing::PricingCatalog;
    use crate::stats::test_util::{
        gen_spec, retry_spec, rfc3339, step_origin, touch_empty_dbs, ConvDbBuilder,
        SummariesDbBuilder,
    };
    use crate::stats::ConversationStatus;

    const FOUR_COL_SCHEMA: &str = "CREATE TABLE conversation_summaries (
        conversation_id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '',
        parent_conversation_id TEXT NOT NULL DEFAULT '', agent_name TEXT NOT NULL DEFAULT ''
    );";

    #[test]
    fn conversation_stats_dedups_parent_subagent_and_validates_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join(".gemini/antigravity-cli");
        let parent_id = "aaaa1111-1111-4111-8111-111111111111";
        let child_id = "aaaa2222-2222-4222-8222-222222222222";
        let (ts1, ts2) = (
            rfc3339("2026-11-24T08:00:00Z"),
            rfc3339("2026-11-24T08:01:00Z"),
        );

        ConvDbBuilder::open_in(&cli_root, parent_id)
            .step(1, ts1)
            .gen(
                1,
                GenBlobSpec {
                    thinking_tok: 100,
                    response_id: Some("shared-turn"),
                    dur_secs: 2,
                    ttft_nanos: 500_000_000,
                    ..gen_spec(
                        1,
                        1532,
                        "model-alpha",
                        "Model Alpha (High)",
                        (2_000, 8_000, 400),
                    )
                },
            );
        ConvDbBuilder::open_in(&cli_root, child_id)
            .step(1, ts1)
            .step(2, ts2)
            .gen(
                1,
                GenBlobSpec {
                    response_id: Some("shared-turn"),
                    dur_secs: 2,
                    ..gen_spec(
                        1,
                        1532,
                        "model-alpha",
                        "Model Alpha (High)",
                        (2_000, 8_000, 400),
                    )
                },
            )
            .gen(
                2,
                GenBlobSpec {
                    response_id: Some("child-only"),
                    dur_secs: 1,
                    ttft_nanos: 250_000_000,
                    ..gen_spec(
                        2,
                        1532,
                        "model-alpha",
                        "Model Alpha (High)",
                        (1_000, 3_000, 200),
                    )
                },
            );

        SummariesDbBuilder::open(&cli_root, FOUR_COL_SCHEMA)
            .exec(
                "INSERT INTO conversation_summaries VALUES (?1, 'Parent\nTitle', '', '')",
                [parent_id],
            )
            .exec(
                "INSERT INTO conversation_summaries VALUES (?1, '', ?2, 'explorer')",
                [child_id, parent_id],
            );

        let roots = [("cli", cli_root)];
        let pricing = PricingCatalog::default();
        let tz = TimeZoneSpec::fixed_offset(8 * 3_600);

        let r = collect_conversation_stats_report(
            &roots,
            "aaaa1111",
            ts2 as u64,
            &tz,
            &pricing,
            StatsMetric::Total,
        )
        .unwrap();
        assert_eq!(
            (
                r.conversation_id.as_str(),
                r.title.as_deref(),
                r.timezone.as_str()
            ),
            (parent_id, Some("Parent Title"), "UTC+08:00")
        );
        assert_eq!(
            (r.first_turn_local.as_deref(), r.last_turn_local.as_deref()),
            (Some("2026-11-24 16:00:00"), Some("2026-11-24 16:01:00"))
        );
        assert_eq!(
            (r.duration_secs, r.peak_context_tokens, r.mid_session_misses),
            (Some(60), Some(10_000), 0)
        );
        assert_eq!(
            (
                r.totals.requests,
                r.main.requests,
                r.subagents_summary.requests
            ),
            (2, 1, 1)
        );
        assert_eq!(
            (
                r.subagents.len(),
                r.subagents[0].agent_name.as_deref(),
                r.subagents[0].summary.requests
            ),
            (1, Some("explorer"), 1)
        );
        assert!((r.turns[0].cache_hit_pct.unwrap() - 80.0).abs() < 1e-6);
        assert!((r.turns[1].cache_hit_pct.unwrap() - 75.0).abs() < 1e-6);

        let cr = collect_conversation_stats_report(
            &roots,
            "aaaa2222",
            ts2 as u64,
            &tz,
            &pricing,
            StatsMetric::Total,
        )
        .unwrap();
        assert_eq!(
            (
                cr.parent_conversation_id.as_deref(),
                cr.agent_name.as_deref()
            ),
            (Some(parent_id), Some("explorer"))
        );
        assert_eq!(cr.subagents, []);

        let ambig = resolve_conversation_target(&roots, "aaaa").unwrap_err();
        assert_eq!(ambig.kind(), io::ErrorKind::InvalidInput);
        assert!(ambig.to_string().contains("ambiguous"), "{ambig}");
        assert_eq!(
            resolve_conversation_target(&roots, "aaa")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            resolve_conversation_target(&roots, "../etc")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            resolve_conversation_target(&roots, "deadbeef")
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn list_conversations_enriches_summaries_counts_subagents_and_handles_minimal_schema() {
        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join("cli");
        let (root_a, child_a, root_b) = (
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333",
        );
        touch_empty_dbs(&cli_root, &[root_a, child_a, root_b]);

        SummariesDbBuilder::open(
            &cli_root,
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '', step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT '', workspace_uris TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '', parent_conversation_id TEXT NOT NULL DEFAULT ''
            );",
        )
        .exec("INSERT INTO conversation_summaries VALUES (?1, 'Cache Audit', 'ignored', 42, '2026-11-24 08:00:00+00:00', '[\"file:///home/dev/agy-statusline\"]', '', '')", [root_a])
        .exec("INSERT INTO conversation_summaries VALUES (?1, '', 'subagent preview', 5, '2026-11-24 08:01:00+00:00', '', 'research', ?2)", [child_a, root_a])
        .exec("INSERT INTO conversation_summaries VALUES (?1, '', 'Fallback\nPreview', 10, '2026-11-24 09:30:00+00:00', '[\"file:///work/demo/\"]', '', '')", [root_b]);

        let pricing = PricingCatalog::default();
        let roots = [("cli", cli_root)];
        let tz = TimeZoneSpec::fixed_offset(8 * 3_600);
        let items = list_conversations(&roots, &tz, None, &pricing);

        assert_eq!(items.len(), 3);
        assert_eq!(
            (
                items[0].conversation_id.as_str(),
                items[0].title.as_deref(),
                items[0].workspace.as_deref()
            ),
            (root_b, Some("Fallback Preview"), Some("demo"))
        );
        assert_eq!(
            (
                items[0].workspace_paths.as_slice(),
                items[0].last_modified_local.as_str()
            ),
            (&["/work/demo".to_string()][..], "2026-11-24 17:30")
        );
        assert_eq!(
            (items[0].step_count, items[0].subagent_count),
            (Some(10), 0)
        );

        assert_eq!(
            (
                items[1].conversation_id.as_str(),
                items[1].parent_conversation_id.as_deref(),
                items[1].agent_name.as_deref()
            ),
            (child_a, Some(root_a), Some("research"))
        );
        assert_eq!(
            (
                items[2].conversation_id.as_str(),
                items[2].title.as_deref(),
                items[2].workspace.as_deref()
            ),
            (root_a, Some("Cache Audit"), Some("agy-statusline"))
        );
        assert_eq!(
            (items[2].subagent_count, items[2].step_count),
            (1, Some(42))
        );

        let rb = collect_conversation_stats_report(
            &roots,
            "33333333",
            0,
            &tz,
            &pricing,
            StatsMetric::Total,
        )
        .unwrap();
        assert_eq!(rb.title.as_deref(), Some("Fallback Preview"));

        // Minimal 4-column schema still succeeds without error.
        let min_dir = tempfile::tempdir().unwrap();
        let min_root = min_dir.path().join("cli");
        touch_empty_dbs(&min_root, &[root_a]);
        SummariesDbBuilder::open(&min_root, FOUR_COL_SCHEMA).exec(
            "INSERT INTO conversation_summaries VALUES (?1, 'Minimal Row', '', '')",
            [root_a],
        );
        let min_items = list_conversations(&[("cli", min_root)], &tz, None, &pricing);
        assert_eq!(
            (min_items.len(), min_items[0].title.as_deref()),
            (1, Some("Minimal Row"))
        );
    }

    #[test]
    fn list_conversations_guards_against_parent_cycles_and_self_loops() {
        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join("cli");
        let (self_loop, cycle_a, cycle_b) = (
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333",
        );
        touch_empty_dbs(&cli_root, &[self_loop, cycle_a, cycle_b]);

        SummariesDbBuilder::open(&cli_root, FOUR_COL_SCHEMA)
            .exec(
                "INSERT INTO conversation_summaries VALUES (?1, 'Self', ?1, '')",
                [self_loop],
            )
            .exec(
                "INSERT INTO conversation_summaries VALUES (?1, 'Cycle A', ?2, '')",
                [cycle_a, cycle_b],
            )
            .exec(
                "INSERT INTO conversation_summaries VALUES (?1, 'Cycle B', ?2, '')",
                [cycle_b, cycle_a],
            );

        let items = list_conversations(
            &[("cli", cli_root)],
            &TimeZoneSpec::fixed_offset(0),
            None,
            &PricingCatalog::default(),
        );
        let counts: HashMap<&str, usize> = items
            .iter()
            .map(|i| (i.conversation_id.as_str(), i.subagent_count))
            .collect();
        assert_eq!(
            (counts[self_loop], counts[cycle_a], counts[cycle_b]),
            (0, 1, 1)
        );
    }

    #[test]
    fn conversation_stats_filters_cloned_fork_turns_and_aggregates_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join(".gemini/antigravity-cli");
        let parent_id = "aaaa1111-1111-4111-8111-111111111111";
        let fork_id = "bbbb2222-2222-4222-8222-222222222222";
        let ts = rfc3339("2026-11-24T08:00:00Z");

        ConvDbBuilder::open_in(&cli_root, fork_id)
            .step_spec(1, 17, step_origin(ts, Some(parent_id)))
            .step_spec(2, 17, step_origin(ts + 10, Some(fork_id)))
            .step_spec(3, 23, step_origin(ts + 20, Some(fork_id)))
            .gen(
                1,
                GenBlobSpec {
                    origin_cascade_id: Some(parent_id),
                    dur_secs: 2,
                    ..gen_spec(1, 1532, "model-alpha", "", (50_000, 0, 500))
                },
            )
            .gen(
                2,
                GenBlobSpec {
                    origin_cascade_id: Some(fork_id),
                    dur_secs: 1,
                    retry_records: vec![retry_spec("HTTP 429 rate limit", 429, 2)],
                    ..gen_spec(2, 1532, "model-alpha", "", (1_000, 0, 100))
                },
            );

        let report = collect_conversation_stats_report(
            &[("cli", cli_root)],
            fork_id,
            ts as u64,
            &TimeZoneSpec::utc(),
            &PricingCatalog::default(),
            StatsMetric::Total,
        )
        .unwrap();
        let d = report.diagnostics;
        assert_eq!(
            (report.totals.requests, report.totals.input_tokens),
            (1, 1_000)
        );
        assert_eq!(
            (
                d.total.retry_count,
                d.total.retries_429,
                d.total.error_steps,
                d.total.compaction_steps
            ),
            (1, 1, 1, 1)
        );
        assert!((d.total.total_retry_delay_secs - 2.0).abs() < 1e-6);
        assert_eq!(d.main, d.total);
        assert!(d.subagents.is_empty());
    }

    #[test]
    fn list_conversations_enriches_usage_status_diagnostics_and_rolls_up_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join(".gemini/antigravity-cli");
        let cache_dir = dir.path().join(".cache/agy-statusline");
        fs::create_dir_all(&cache_dir).unwrap();

        let (root_id, sub_id, killed_id, empty_draft_id, fresh_running_id) = (
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "33333333-3333-4333-8333-333333333333",
            "44444444-4444-4444-8444-444444444444",
            "55555555-5555-4555-8555-555555555555",
        );
        let t0 = rfc3339("2026-11-24T08:00:00Z");
        let t1 = t0 + 180;

        ConvDbBuilder::open_in(&cli_root, root_id)
            .step_spec(1, 23, step_origin(t0, Some(root_id)))
            .gen(
                1,
                GenBlobSpec {
                    origin_cascade_id: Some(root_id),
                    model_cost: Some(0.15),
                    dur_secs: 2,
                    response_id: Some("shared-1"),
                    ..gen_spec(
                        1,
                        1532,
                        "gemini-4-neon",
                        "Gemini 4 Neon (Medium)",
                        (2_000, 8_000, 500),
                    )
                },
            );
        ConvDbBuilder::open_in(&cli_root, sub_id)
            .step_spec(1, 0, step_origin(t0, Some(sub_id)))
            .step_spec(2, 0, step_origin(t1, Some(sub_id)))
            .gen(
                1,
                GenBlobSpec {
                    origin_cascade_id: Some(sub_id),
                    model_cost: Some(0.15),
                    dur_secs: 2,
                    response_id: Some("shared-1"),
                    ..gen_spec(
                        1,
                        1532,
                        "gemini-4-neon",
                        "Gemini 4 Neon (Medium)",
                        (2_000, 8_000, 500),
                    )
                },
            )
            .gen(
                2,
                GenBlobSpec {
                    origin_cascade_id: Some(sub_id),
                    model_cost: Some(0.05),
                    dur_secs: 1,
                    response_id: Some("sub-only-2"),
                    retry_records: vec![retry_spec("HTTP 429", 429, 3)],
                    ..gen_spec(
                        2,
                        1533,
                        "claude-sonnet",
                        "Claude Sonnet",
                        (1_000, 4_000, 200),
                    )
                },
            );
        touch_empty_dbs(&cli_root, &[killed_id, empty_draft_id, fresh_running_id]);

        SummariesDbBuilder::open(
            &cli_root,
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '', step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time TEXT NOT NULL DEFAULT '', workspace_uris TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '', parent_conversation_id TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '', not_fully_idle INTEGER NOT NULL DEFAULT 0,
                killed INTEGER NOT NULL DEFAULT 0, nesting_depth INTEGER NOT NULL DEFAULT 0
            );",
        )
        .exec("INSERT INTO conversation_summaries VALUES (?1, 'Active Root', '', 12, '2026-11-24 08:03:00+00:00', '[\"file:///work/agy\"]', '', '', 'CASCADE_RUN_STATUS_RUNNING', 1, 0, 0)", [root_id])
        .exec("INSERT INTO conversation_summaries VALUES (?1, 'Sub Worker', '', 4, '2026-11-24 08:02:00+00:00', '', 'research', ?2, 'CASCADE_RUN_STATUS_IDLE', 0, 0, 1)", [sub_id, root_id])
        .exec("INSERT INTO conversation_summaries VALUES (?1, 'Killed Run', '', 2, '2026-11-24 07:00:00+00:00', '', '', '', 'CASCADE_RUN_STATUS_IDLE', 0, 1, 0)", [killed_id])
        .exec("INSERT INTO conversation_summaries VALUES (?1, '', '', 0, '2026-11-24 08:04:00+00:00', '[\"file:///work/agy\"]', '', '', 'CASCADE_RUN_STATUS_IDLE', 0, 0, 0)", [empty_draft_id])
        .exec("INSERT INTO conversation_summaries VALUES (?1, '', '', 0, '2026-11-24 08:05:00+00:00', '[\"file:///work/agy\"]', '', '', 'CASCADE_RUN_STATUS_RUNNING', 1, 0, 0)", [fresh_running_id]);

        let items = list_conversations(
            &[("cli", cli_root)],
            &TimeZoneSpec::utc(),
            Some(&cache_dir),
            &PricingCatalog::default(),
        );
        assert_eq!(items.len(), 4);

        assert_eq!(
            (
                items[0].conversation_id.as_str(),
                items[0].status,
                items[0].turns
            ),
            (fresh_running_id, Some(ConversationStatus::Running), 0)
        );

        let root = &items[1];
        assert_eq!(
            (
                root.conversation_id.as_str(),
                root.status,
                root.workspace.as_deref()
            ),
            (root_id, Some(ConversationStatus::Running), Some("agy"))
        );
        assert_eq!(root.workspace_paths, vec!["/work/agy".to_string()]);
        assert_eq!(
            (
                root.subagent_count,
                root.model.as_deref(),
                root.turns,
                root.total_tokens
            ),
            (1, Some("Gemini 4 Neon"), 2, 15_700)
        );
        assert_eq!(
            root.models,
            vec!["Gemini 4 Neon".to_string(), "Claude Sonnet".to_string()]
        );
        assert_eq!(
            (root.peak_context_tokens, root.duration_secs),
            (Some(10_000), Some(180))
        );
        assert!((root.cache_hit_pct.unwrap() - 80.0).abs() < 1e-6);
        assert!((root.priced_usd.unwrap() - 0.20).abs() < 1e-6);
        assert_eq!(
            (
                root.diagnostics.compaction_steps,
                root.diagnostics.retries_429
            ),
            (1, 1)
        );

        let sub = &items[2];
        assert_eq!(
            (
                sub.conversation_id.as_str(),
                sub.nesting_depth,
                sub.status,
                sub.workspace.as_deref()
            ),
            (sub_id, Some(1), None, Some("agy"))
        );
        assert_eq!(sub.workspace_paths, vec!["/work/agy".to_string()]);

        assert_eq!(
            (
                items[3].conversation_id.as_str(),
                items[3].status,
                items[3].turns
            ),
            (killed_id, Some(ConversationStatus::Killed), 0)
        );
        assert!(cache_dir.join(STATS_SCAN_CACHE_FILE).is_file());
    }
}
