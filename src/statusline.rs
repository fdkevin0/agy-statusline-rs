//! Null-safe AGY statusline JSON schema and pipeline orchestration.

pub mod format;
pub use crate::sys::git;
pub(crate) mod metrics;
pub mod render;
pub(crate) mod theme;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use serde::Deserialize;

use crate::agy::db::{
    query_session_snapshot_in, ActiveOrchestratorTurn, OrchestratorPhase, SessionMetadata,
    SpeedReader,
};
use crate::agy::model::{
    display_includes_effort, is_orchestrator_model_id, is_orchestrator_placeholder_label,
    split_sanitized_model_and_effort,
};
use crate::agy::quota::view::resolve_credit_views;
use crate::agy::quota::{
    load_quota_snapshot, parsed_reset_time_unix, save_quota_snapshot, BucketHistory, QuotaSnapshot,
    QuotaSource,
};
use crate::agy::settings::{read_orchestrator_settings, OrchestratorSettings};
use crate::config::layout::{LayoutConfig, WidgetId};
use crate::stats::{
    estimate_conversation_cost_usd_with_pre_scanned_parent, is_pricing_fingerprint_fresh,
    lookup_cached_conversation_cost, maybe_spawn_pricing_sync_if_stale, pricing_cache_fingerprint,
    read_parent_session_snapshot_and_turns, CostCacheLookup, PricingCatalog, ScanBudget, SyncMode,
};
use crate::statusline::git::{GitInfo, GitProbe};
use crate::statusline::render::{write_statusline_with, RenderExtras};
use crate::sys::fmt::{
    ascii_values_conflict, sanitize_inline_text, tokenize_alnum_lower, trimmed_non_empty,
};

/// Maximum age (6 hours) for falling back to cached `quota_snapshot.json` on empty statusline ticks.
pub(crate) const MAX_QUOTA_FALLBACK_AGE_SECS: u64 = 6 * 3_600;

/// Active AI model metadata (`"model": null` before a model is selected).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ModelInfo {
    /// Model identifier.
    pub id: Option<String>,
    /// Formatted display name shown in the TUI.
    pub display_name: Option<String>,
    /// Reasoning effort level (`low`, `medium`, `high`, `max`).
    pub effort: Option<String>,
}

/// Git / VCS status metadata.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct VcsInfo {
    /// VCS type (`"git"`, `"hg"`, `"citc"`, etc.).
    #[serde(rename = "type")]
    pub vcs_type: Option<String>,
    /// Active branch name.
    pub branch: Option<String>,
    /// VCS client / workspace name (used by non-Git VCS such as `CitC` or Perforce).
    pub client: Option<String>,
    /// Whether the working tree has uncommitted changes.
    pub dirty: Option<bool>,
}

/// Active agent metadata.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AgentInfo {
    /// Active agent name.
    pub name: Option<String>,
}

/// Sandbox mode status.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct SandboxInfo {
    /// Whether terminal sandbox is enabled.
    pub enabled: Option<bool>,
    /// Whether network access is permitted inside the sandbox.
    pub allow_network: Option<bool>,
}

/// Vim editing mode status (`normal`, `insert`, `visual`, etc.).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct VimInfo {
    /// Active Vim mode name.
    pub mode: Option<String>,
}

/// Battle / multi-arm comparison mode status.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BattleInfo {
    /// Battle mode status string.
    pub status: Option<String>,
    /// Currently focused arm index.
    pub focused_arm: Option<u64>,
}

/// Active workspace directory paths.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct WorkspaceInfo {
    /// Active working directory (`cwd`).
    pub current_dir: Option<String>,
    /// Root project directory.
    pub project_dir: Option<String>,
}

/// Token breakdown for the latest turn under `context_window.current_usage`.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct JsonUsage {
    /// Uncached input tokens.
    pub input_tokens: Option<i64>,
    /// Output tokens generated in the turn.
    pub output_tokens: Option<i64>,
    /// Cache read input tokens.
    pub cache_read_input_tokens: Option<i64>,
    /// Cache creation input tokens.
    pub cache_creation_input_tokens: Option<i64>,
}

/// Context window capacity and consumption metrics.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct ContextWindow {
    /// Maximum context window token capacity.
    pub context_window_size: Option<u64>,
    /// Percentage of the context window currently consumed (`0.0..=100.0`).
    pub used_percentage: Option<f64>,
    /// Cumulative input tokens over the session.
    pub total_input_tokens: Option<u64>,
    /// Cumulative output tokens over the session.
    pub total_output_tokens: Option<u64>,
    /// Token breakdown for the most recent turn.
    pub current_usage: Option<JsonUsage>,
}

/// Estimated session cost based on public model list pricing.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(default)]
pub struct CostInfo {
    /// Estimated total spend in USD (including sub-agents).
    pub total_usd: Option<f64>,
    /// Estimated spend driven by background sub-agents.
    pub subagent_usd: Option<f64>,
    /// Whether cost figures are list-price estimates.
    pub estimated: Option<bool>,
}

/// Subagent entry reported in AGY `subagents`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SubagentInfo {
    /// Subagent name.
    pub name: Option<String>,
    /// Subagent role label.
    pub role: Option<String>,
    /// Subagent lifecycle status (`running`, `completed`, etc.).
    pub status: Option<String>,
}

pub use crate::agy::quota::QuotaBucket;

/// Null-safe top-level AGY statusline JSON payload passed via `stdin`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StatuslinePayload {
    /// Agent execution state (`idle`, `thinking`, `working`, `tool_use`, `reviewing`, etc.).
    pub agent_state: Option<String>,
    /// Active session identifier.
    pub session_id: Option<String>,
    /// Active conversation UUID.
    pub conversation_id: Option<String>,
    /// Human-readable title for the active conversation.
    pub conversation_title: Option<String>,
    /// Filesystem path to the active conversation transcript (`transcript.jsonl`).
    pub transcript_path: Option<String>,
    /// AGY CLI version string (`"1.5.23"`).
    pub version: Option<String>,
    /// Product name string (e.g. `"Antigravity"`).
    pub product: Option<String>,
    /// Top-level current working directory fallback.
    pub cwd: Option<String>,
    /// Active agent cycle mode (`plan`, `auto`, `edit`, etc.).
    pub cycle_mode: Option<String>,
    /// Active account plan tier (`Pro`, `Ultra`, etc.).
    pub plan_tier: Option<String>,
    /// Authenticated user email address.
    pub email: Option<String>,
    /// Active agent metadata.
    pub agent: Option<AgentInfo>,
    /// Whether context exceeds 200K tokens.
    pub exceeds_200k_tokens: Option<bool>,
    /// Terminal column width.
    pub terminal_width: Option<usize>,
    /// Number of generated artifacts.
    pub artifact_count: Option<u64>,
    /// Background task count.
    pub task_count: Option<u64>,
    /// Whether a tool execution is awaiting user confirmation.
    pub tool_confirmation_pending: Option<bool>,
    /// Number of queued user inputs waiting to be processed.
    pub pending_input_count: Option<u64>,
    /// Active and completed subagents.
    pub subagents: Option<Vec<SubagentInfo>>,
    /// Active model info (`null` when unset).
    pub model: Option<ModelInfo>,
    /// Git / VCS status (`null` outside repos).
    pub vcs: Option<VcsInfo>,
    /// Sandbox status.
    pub sandbox: Option<SandboxInfo>,
    /// Vim editing mode state.
    pub vim: Option<VimInfo>,
    /// Battle mode state.
    pub battle: Option<BattleInfo>,
    /// Workspace directory paths.
    pub workspace: Option<WorkspaceInfo>,
    /// Context window metrics.
    pub context_window: Option<ContextWindow>,
    /// Session cost estimate.
    pub cost: Option<CostInfo>,
    /// Quota buckets keyed by server bucket ID.
    pub quota: Option<BTreeMap<String, QuotaBucket>>,
}

/// Returns the number of active subagents (`status != "completed"`).
pub(crate) fn subagent_count(payload: &StatuslinePayload) -> usize {
    active_subagents(payload).count()
}

/// Returns the role or name of the sole active subagent when `subagent_count(payload) == 1`.
pub(crate) fn single_active_subagent_label(payload: &StatuslinePayload) -> Option<&str> {
    let mut iter = active_subagents(payload);
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    trimmed_non_empty(first.role.as_deref()).or_else(|| trimmed_non_empty(first.name.as_deref()))
}

fn active_subagents(payload: &StatuslinePayload) -> impl Iterator<Item = &SubagentInfo> {
    payload.subagents.iter().flatten().filter(|item| {
        item.status
            .as_deref()
            .is_none_or(|status| !status.eq_ignore_ascii_case("completed"))
    })
}

fn first_workspace_candidate(payload: &StatuslinePayload, prefer_project: bool) -> Option<&str> {
    let ws = payload.workspace.as_ref();
    let cur = ws.and_then(|w| trimmed_non_empty(w.current_dir.as_deref()));
    let proj = ws.and_then(|w| trimmed_non_empty(w.project_dir.as_deref()));
    let (first, second) = if prefer_project {
        (proj, cur)
    } else {
        (cur, proj)
    };
    first
        .or(second)
        .or_else(|| trimmed_non_empty(payload.cwd.as_deref()))
}

/// Returns the trimmed workspace directory path preferring `workspace.current_dir`,
/// then `workspace.project_dir`, then top-level `cwd`.
fn workspace_path(payload: &StatuslinePayload) -> Option<&str> {
    first_workspace_candidate(payload, false)
}

/// Returns a validated non-negative finite `cost.total_usd`, if present.
pub(crate) fn valid_cost_usd(payload: &StatuslinePayload) -> Option<f64> {
    payload
        .cost
        .as_ref()?
        .total_usd
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Returns the directory basename preferring `workspace.project_dir`,
/// then `workspace.current_dir`, then top-level `cwd`.
pub(crate) fn workspace_basename(payload: &StatuslinePayload) -> Option<&str> {
    let raw = first_workspace_candidate(payload, true)?;
    Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .or(Some(raw))
}

/// Builds a rich sample payload used for live preview and `doctor`.
pub(crate) fn sample_preview_payload(width: usize) -> StatuslinePayload {
    let mut quota = BTreeMap::new();
    quota.insert(
        "gemini-5h".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.84),
            reset_in_seconds: Some(11_400),
            ..Default::default()
        },
    );
    quota.insert(
        "gemini-weekly".to_string(),
        QuotaBucket {
            remaining_fraction: Some(0.92),
            reset_in_seconds: Some(432_000),
            ..Default::default()
        },
    );
    StatuslinePayload {
        agent_state: Some("thinking".to_string()),
        session_id: Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b".to_string()),
        conversation_title: Some("Add AGY payload widgets".to_string()),
        transcript_path: Some("/tmp/agy/logs/transcript.jsonl".to_string()),
        version: Some("1.5.23".to_string()),
        product: Some("Antigravity".to_string()),
        cycle_mode: Some("plan".to_string()),
        plan_tier: Some("Pro".to_string()),
        email: Some("dev@example.com".to_string()),
        agent: Some(AgentInfo {
            name: Some("researcher".to_string()),
        }),
        model: Some(ModelInfo {
            id: None,
            display_name: Some("Gemini 4".to_string()),
            effort: Some("high".to_string()),
        }),
        workspace: Some(WorkspaceInfo {
            current_dir: Some("/work/agy-statusline".to_string()),
            project_dir: Some("/work/agy-statusline".to_string()),
        }),
        vcs: Some(VcsInfo {
            vcs_type: Some("git".to_string()),
            branch: Some("main".to_string()),
            client: None,
            dirty: Some(true),
        }),
        sandbox: Some(SandboxInfo {
            enabled: Some(true),
            allow_network: None,
        }),
        vim: Some(VimInfo {
            mode: Some("NORMAL".to_string()),
        }),
        pending_input_count: Some(1),
        artifact_count: Some(2),
        subagents: Some(vec![SubagentInfo::default(), SubagentInfo::default()]),
        task_count: Some(3),
        context_window: Some(ContextWindow {
            used_percentage: Some(42.5),
            total_input_tokens: Some(48_000),
            total_output_tokens: Some(4_200),
            current_usage: Some(JsonUsage {
                input_tokens: Some(18_000),
                output_tokens: Some(50),
                cache_read_input_tokens: Some(200_000),
                cache_creation_input_tokens: Some(0),
            }),
            ..Default::default()
        }),
        cost: Some(CostInfo {
            total_usd: Some(0.14),
            subagent_usd: None,
            estimated: Some(true),
        }),
        quota: Some(quota),
        terminal_width: Some(width),
        ..Default::default()
    }
}

/// Builds sample SQLite session metadata used for live TUI preview and `doctor`.
pub(crate) fn sample_preview_metadata() -> SessionMetadata {
    SessionMetadata {
        speed: Some(64.0),
        median_speed: Some(68.0),
        last_turn_speed: Some(72.0),
        e2e_speed: Some(46.0),
        ttft_secs: Some(1.4),
        thinking_tokens: Some(4_200),
        max_context_tokens: Some(512_000),
        ..Default::default()
    }
}

/// Builds sample Git probe metadata used for live TUI preview and `doctor`.
pub(crate) fn sample_preview_git() -> GitInfo {
    GitInfo {
        branch: Some("main".to_string()),
        worktree: Some("feat-wt".to_string()),
        added: 42,
        deleted: 11,
    }
}

/// Controls how fallback session cost estimation loads model pricing rates.
#[derive(Debug, Clone, Copy, Default)]
pub enum PricingSource<'a> {
    /// Disable fallback cost pricing lookups (default for isolated tests).
    #[default]
    Disabled,
    /// Use an explicitly provided in-memory pricing catalog.
    Catalog(&'a PricingCatalog),
    /// Load models.dev rates from the XDG cache using `SyncMode`.
    Effective(SyncMode),
}

/// Source of session SQLite metadata and conversation cost estimation.
#[derive(Clone, Copy, Default)]
pub enum SessionSource<'a> {
    /// Isolated mode with no local session database.
    #[default]
    None,
    /// Local AGY CLI directory (`~/.gemini/antigravity-cli`) owning `conversations/*.db`.
    LocalDir(&'a Path),
    /// Custom [`SpeedReader`] override for isolated unit tests.
    Reader(&'a dyn SpeedReader),
}

impl std::fmt::Debug for SessionSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::LocalDir(dir) => f.debug_tuple("LocalDir").field(dir).finish(),
            Self::Reader(_) => f.write_str("Reader(<dyn SpeedReader>)"),
        }
    }
}

impl<'a> SessionSource<'a> {
    fn local_cli_dir(self) -> Option<&'a Path> {
        match self {
            Self::LocalDir(dir) => Some(dir),
            Self::None | Self::Reader(_) => None,
        }
    }
}

/// Explicit runtime dependencies for [`process_statusline`].
pub struct StatuslineRuntime<'a> {
    /// Session SQLite directory or custom metadata reader.
    pub session: SessionSource<'a>,
    /// Git branch/worktree/diff probe.
    pub git_probe: &'a dyn GitProbe,
    /// Optional statusline cache directory (`models_dev_pricing.json`, `cost_<uuid>.pb`).
    pub cache_dir: Option<&'a Path>,
    /// Pricing source for fallback cost estimation when `cost.total_usd` is absent.
    pub pricing: PricingSource<'a>,
    /// Current Unix epoch timestamp in seconds.
    pub now_unix_secs: u64,
    /// Execution budget for incremental SQLite conversation cost scanning.
    pub cost_scan_budget: ScanBudget,
    /// Optional `AGY_CLI_AUTO_COMPACT_OVERRIDE` value (`700000`, `800K`, `0.5M`, or `80%`).
    pub auto_compact_override: Option<&'a str>,
}

impl std::fmt::Debug for StatuslineRuntime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatuslineRuntime")
            .field("session", &self.session)
            .field("git_probe", &"<dyn GitProbe>")
            .field("cache_dir", &self.cache_dir)
            .field("pricing", &self.pricing)
            .field("now_unix_secs", &self.now_unix_secs)
            .field("cost_scan_budget", &self.cost_scan_budget)
            .field("auto_compact_override", &self.auto_compact_override)
            .finish()
    }
}

impl<'a> StatuslineRuntime<'a> {
    /// Constructs an isolated runtime with a custom reader, no disk caches, and pricing disabled.
    pub fn minimal(reader: &'a dyn SpeedReader, git_probe: &'a dyn GitProbe) -> Self {
        Self {
            session: SessionSource::Reader(reader),
            git_probe,
            cache_dir: None,
            pricing: PricingSource::Disabled,
            now_unix_secs: 0,
            cost_scan_budget: ScanBudget::Unlimited,
            auto_compact_override: None,
        }
    }
}

fn layout_needs_session_metadata(cfg: &LayoutConfig) -> bool {
    cfg.rows.iter().flatten().any(|w| {
        matches!(
            w,
            WidgetId::Speed
                | WidgetId::Ttft
                | WidgetId::Thinking
                | WidgetId::CtxBar
                | WidgetId::CtxPct
                | WidgetId::CtxTokens
        )
    })
}

fn layout_needs_quota_or_plan(cfg: &LayoutConfig) -> bool {
    cfg.rows.iter().flatten().any(|w| {
        matches!(
            w,
            WidgetId::Quota5h | WidgetId::QuotaWeekly | WidgetId::Plan
        )
    })
}

/// Normalized active model resolved once at the `statusline` boundary for rendering and quota affinity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedModel {
    pub(crate) phase: Option<OrchestratorPhase>,
    pub(crate) display_name: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) quota_id: Option<String>,
}

fn is_orchestrator_placeholder(model: &ModelInfo) -> bool {
    match trimmed_non_empty(model.display_name.as_deref()) {
        Some(d) => is_orchestrator_placeholder_label(d),
        None => trimmed_non_empty(model.id.as_deref()).is_some_and(is_orchestrator_model_id),
    }
}

fn sanitize_concrete_model(raw: &str, reject_spaced_orchestrator_id: bool) -> Option<String> {
    let cleaned = sanitize_inline_text(raw);
    if cleaned.is_empty()
        || is_orchestrator_placeholder_label(&cleaned)
        || ((reject_spaced_orchestrator_id || !cleaned.contains(' '))
            && is_orchestrator_model_id(&cleaned))
    {
        return None;
    }
    Some(cleaned)
}

impl ResolvedModel {
    pub(crate) fn from_payload(model: &ModelInfo) -> Option<Self> {
        let display_name = model
            .display_name
            .as_deref()
            .map(sanitize_inline_text)
            .filter(|s| !s.is_empty());
        let effort = display_name.as_deref().and_then(|name| {
            model
                .effort
                .as_deref()
                .map(sanitize_inline_text)
                .filter(|e| !e.is_empty() && !display_includes_effort(name, e))
        });
        // Drop wrapper Orchestrator IDs once `display_name` already resolves a concrete model so
        // its tokens (e.g. `gemini`) cannot poison 3p quota affinity.
        let quota_id = model.id.as_deref().map(sanitize_inline_text).filter(|id| {
            !id.is_empty()
                && (!is_orchestrator_model_id(id)
                    || display_name.is_none()
                    || is_orchestrator_placeholder(model))
        });
        (display_name.is_some() || quota_id.is_some()).then_some(Self {
            phase: None,
            display_name,
            effort,
            quota_id,
        })
    }
}

fn layout_needs_model_or_quota(cfg: &LayoutConfig) -> bool {
    cfg.rows.iter().flatten().any(|w| {
        matches!(
            w,
            WidgetId::Model | WidgetId::Quota5h | WidgetId::QuotaWeekly
        )
    })
}

/// Returns `true` when AGY is idle/completed (so the upcoming turn starts in Planner),
/// unless a tool confirmation prompt is still pending mid-turn.
fn is_payload_idle(payload: &StatuslinePayload) -> bool {
    if payload.tool_confirmation_pending == Some(true) {
        return false;
    }
    match trimmed_non_empty(payload.agent_state.as_deref()) {
        Some(state) => {
            let lower = state.to_ascii_lowercase();
            lower == "idle" || lower == "completed"
        }
        None => true,
    }
}

pub(crate) fn resolve_active_model(
    payload: &StatuslinePayload,
    settings: Option<&OrchestratorSettings>,
    active_turn: Option<&ActiveOrchestratorTurn>,
) -> Option<ResolvedModel> {
    let model_info = payload.model.as_ref()?;
    if is_orchestrator_placeholder(model_info) {
        let resolved_orch = if is_payload_idle(payload) {
            settings.and_then(|s| s.planner.as_deref()).map(|p| {
                (
                    Some(OrchestratorPhase::Planner),
                    sanitize_inline_text(p),
                    None,
                )
            })
        } else {
            let db_disp = active_turn
                .and_then(|t| t.model_display_name.as_deref())
                .and_then(|m| sanitize_concrete_model(m, false));
            let db_resp = active_turn
                .and_then(|t| t.response_model.as_deref())
                .and_then(|m| sanitize_concrete_model(m, true));
            let db_live = db_disp.or_else(|| db_resp.clone());
            match active_turn.and_then(|t| t.phase) {
                Some(phase) => {
                    let cfg_role = settings.and_then(|s| match phase {
                        OrchestratorPhase::Planner => s.planner.as_deref(),
                        OrchestratorPhase::Executor => s.executor.as_deref(),
                    });
                    db_live
                        .or_else(|| cfg_role.map(sanitize_inline_text))
                        .map(|chosen| (Some(phase), chosen, db_resp))
                }
                None => match db_live {
                    Some(live_model) => Some((None, live_model, db_resp)),
                    None => settings.and_then(|s| s.planner.as_deref()).map(|p| {
                        (
                            Some(OrchestratorPhase::Planner),
                            sanitize_inline_text(p),
                            None,
                        )
                    }),
                },
            }
        };

        if let Some((phase, chosen_clean, db_resp)) = resolved_orch {
            let (base, effort) = split_sanitized_model_and_effort(&chosen_clean);
            if !base.is_empty() {
                let effective_phase =
                    if settings.is_some_and(OrchestratorSettings::is_degenerate_single_agent) {
                        None
                    } else {
                        phase
                    };
                return Some(ResolvedModel {
                    phase: effective_phase,
                    display_name: Some(base),
                    effort,
                    quota_id: db_resp,
                });
            }
        }
    }

    ResolvedModel::from_payload(model_info)
}

fn filter_fresh_fallback_quota(
    snap: &QuotaSnapshot,
    now_unix_secs: u64,
) -> BTreeMap<String, QuotaBucket> {
    let elapsed = now_unix_secs.saturating_sub(snap.updated_at);
    let mut out = BTreeMap::new();
    for (key, bucket) in &snap.quota {
        if bucket.disabled == Some(true) {
            continue;
        }
        if let Some(reset_unix) = parsed_reset_time_unix(bucket) {
            if reset_unix <= i64::try_from(now_unix_secs).unwrap_or(i64::MAX) {
                continue;
            }
            let mut adjusted = bucket.clone();
            // Drop stale snapshot-relative countdown so renderer derives live remaining time from `reset_time`.
            adjusted.reset_in_seconds = None;
            out.insert(key.clone(), adjusted);
        } else if let Some(secs) = bucket.reset_in_seconds {
            let rem = secs.saturating_sub(elapsed.min(i64::MAX as u64) as i64);
            if rem <= 0 {
                continue;
            }
            let mut adjusted = bucket.clone();
            adjusted.reset_in_seconds = Some(rem);
            out.insert(key.clone(), adjusted);
        } else {
            out.insert(key.clone(), bucket.clone());
        }
    }
    out
}

fn extract_payload_ai_credits(
    quota: &BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) -> Option<i64> {
    resolve_credit_views(quota, now_unix_secs)
        .into_iter()
        .find(|c| {
            c.key.eq_ignore_ascii_case("google_one_ai") || c.key.eq_ignore_ascii_case("ai_credits")
        })
        .map(|c| c.remaining_amount)
}

fn should_enrich_plan_with_ultra(payload_tier: Option<&str>, snap: &QuotaSnapshot) -> bool {
    if snap.ultra_tier_label.is_none() {
        return false;
    }
    match payload_tier {
        None => true,
        Some(t) => {
            let tokens = tokenize_alnum_lower(t);
            tokens.iter().any(|tok| tok == "ultra") || tokens.as_slice() == ["pro"]
        }
    }
}

#[derive(Default)]
struct StatuslineQuotaState {
    fallback_quota: Option<BTreeMap<String, QuotaBucket>>,
    history: Option<BTreeMap<String, BucketHistory>>,
    plan_tier_override: Option<String>,
    ai_credits_fallback: Option<i64>,
}

fn new_empty_stdin_snapshot(
    now_unix_secs: u64,
    plan_tier: Option<&str>,
    email: Option<&str>,
) -> QuotaSnapshot {
    QuotaSnapshot {
        updated_at: now_unix_secs,
        source: QuotaSource::Stdin,
        plan_tier: plan_tier.map(str::to_string),
        email: email.map(str::to_string),
        ..Default::default()
    }
}

fn record_stdin_quota_observation(
    dir: &Path,
    prev: Option<QuotaSnapshot>,
    quota_map: &BTreeMap<String, QuotaBucket>,
    payload_tier: Option<&str>,
    payload_email: Option<&str>,
    now_unix_secs: u64,
) -> StatuslineQuotaState {
    // Stdin upstream often reports "Pro" for Google AI Ultra users and never carries
    // `ultra_tier_label`; preserve the cached Hub RPC Ultra multiplier for the same account.
    let (eff_tier, eff_ultra) = match prev.as_ref() {
        Some(p)
            if !ascii_values_conflict(p.email.as_deref(), payload_email)
                && should_enrich_plan_with_ultra(payload_tier, p) =>
        {
            (
                p.plan_tier.clone().or_else(|| Some("Ultra".to_string())),
                p.ultra_tier_label.clone(),
            )
        }
        _ => (payload_tier.map(str::to_string), None),
    };
    let incoming = QuotaSnapshot {
        updated_at: now_unix_secs,
        source: QuotaSource::Stdin,
        plan_tier: eff_tier,
        ultra_tier_label: eff_ultra,
        email: payload_email.map(str::to_string),
        ai_credits: extract_payload_ai_credits(quota_map, now_unix_secs),
        quota: quota_map.clone(),
        history: BTreeMap::new(),
    };
    let (merged, should_save, retained_fresher) = if let Some(existing) = prev {
        let mut updated = existing.clone();
        let retained = updated.merge_observation(incoming, now_unix_secs);
        let dirty = updated.needs_persist(Some(&existing), now_unix_secs);
        (updated, dirty, retained)
    } else {
        let mut fresh = incoming;
        fresh.normalize_and_prune_quota(now_unix_secs);
        fresh.record_bucket_samples(now_unix_secs);
        (fresh, true, false)
    };
    if should_save {
        let _ = save_quota_snapshot(dir, &merged);
    }
    let fallback_quota = retained_fresher
        .then(|| {
            let filtered = filter_fresh_fallback_quota(&merged, now_unix_secs);
            (!filtered.is_empty()).then_some(filtered)
        })
        .flatten();
    let plan_tier_override = (merged.ultra_tier_label.is_some() || payload_tier.is_none())
        .then(|| merged.display_plan_tier())
        .flatten();
    StatuslineQuotaState {
        fallback_quota,
        history: (!merged.history.is_empty()).then_some(merged.history),
        plan_tier_override,
        ai_credits_fallback: merged.ai_credits,
    }
}

fn resolve_cached_quota_fallback(
    dir: &Path,
    prev: Option<QuotaSnapshot>,
    payload_tier: Option<&str>,
    payload_email: Option<&str>,
    has_observation: bool,
    needs_fallback: bool,
    now_unix_secs: u64,
) -> StatuslineQuotaState {
    // Update account/tier metadata without refreshing stale bucket timestamps, then load a
    // fresh-enough (<= 6h) cached snapshot as fallback.
    let active_snap = match prev {
        Some(existing) if ascii_values_conflict(existing.email.as_deref(), payload_email) => {
            let fresh = new_empty_stdin_snapshot(now_unix_secs, payload_tier, payload_email);
            let _ = save_quota_snapshot(dir, &fresh);
            Some(fresh)
        }
        Some(mut existing) => {
            let mut dirty = false;
            if let Some(em) = payload_email.filter(|&em| existing.email.as_deref() != Some(em)) {
                existing.email = Some(em.to_string());
                dirty = true;
            }
            if let Some(tier) = payload_tier {
                let preserve_ultra = should_enrich_plan_with_ultra(Some(tier), &existing);
                if !preserve_ultra && existing.plan_tier.as_deref() != Some(tier) {
                    existing.plan_tier = Some(tier.to_string());
                    existing.ultra_tier_label = None;
                    dirty = true;
                }
            }
            if dirty {
                let _ = save_quota_snapshot(dir, &existing);
            }
            Some(existing)
        }
        None if has_observation => {
            let fresh = new_empty_stdin_snapshot(now_unix_secs, payload_tier, payload_email);
            let _ = save_quota_snapshot(dir, &fresh);
            Some(fresh)
        }
        None => None,
    };

    let Some(snap) = active_snap else {
        return StatuslineQuotaState::default();
    };
    if now_unix_secs.saturating_sub(snap.updated_at) > MAX_QUOTA_FALLBACK_AGE_SECS {
        return StatuslineQuotaState::default();
    }

    let plan_tier_override = (payload_tier.is_none()
        || should_enrich_plan_with_ultra(payload_tier, &snap))
    .then(|| snap.display_plan_tier())
    .flatten();
    if !needs_fallback {
        return StatuslineQuotaState {
            plan_tier_override,
            ..Default::default()
        };
    }

    let filtered = filter_fresh_fallback_quota(&snap, now_unix_secs);
    let fallback_quota = (!filtered.is_empty()).then_some(filtered);
    let history = (fallback_quota.is_some() && !snap.history.is_empty()).then_some(snap.history);
    StatuslineQuotaState {
        fallback_quota,
        history,
        plan_tier_override,
        ai_credits_fallback: snap.ai_credits,
    }
}

fn resolve_statusline_quota_state(
    payload: &StatuslinePayload,
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    cfg: &LayoutConfig,
) -> StatuslineQuotaState {
    let Some(dir) = cache_dir else {
        return StatuslineQuotaState::default();
    };

    let payload_quota = payload.quota.as_ref().filter(|q| !q.is_empty());
    let payload_tier = trimmed_non_empty(payload.plan_tier.as_deref());
    let payload_email = trimmed_non_empty(payload.email.as_deref());
    let has_observation =
        payload_quota.is_some() || payload_tier.is_some() || payload_email.is_some();
    let needs_fallback = payload_quota.is_none() && layout_needs_quota_or_plan(cfg);

    if !has_observation && !needs_fallback {
        return StatuslineQuotaState::default();
    }

    let prev = load_quota_snapshot(dir).ok().flatten();
    match payload_quota {
        Some(quota_map) => record_stdin_quota_observation(
            dir,
            prev,
            quota_map,
            payload_tier,
            payload_email,
            now_unix_secs,
        ),
        None => resolve_cached_quota_fallback(
            dir,
            prev,
            payload_tier,
            payload_email,
            has_observation,
            needs_fallback,
            now_unix_secs,
        ),
    }
}

fn probe_git(payload: &StatuslinePayload, git_probe: &dyn GitProbe, cfg: &LayoutConfig) -> GitInfo {
    let has_vcs = cfg
        .rows
        .iter()
        .flatten()
        .any(|w| matches!(w, WidgetId::Vcs));
    let has_wt = cfg
        .rows
        .iter()
        .flatten()
        .any(|w| matches!(w, WidgetId::Worktree));
    let payload_has_vcs_ref = payload.vcs.as_ref().is_some_and(|v| {
        v.branch.as_deref().is_some_and(|b| !b.trim().is_empty())
            || v.client.as_deref().is_some_and(|c| !c.trim().is_empty())
    });
    let explicit_non_git_vcs = payload
        .vcs
        .as_ref()
        .and_then(|v| v.vcs_type.as_deref())
        .map(str::trim)
        .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("git"));
    let needs_git = !explicit_non_git_vcs
        && (has_wt || (has_vcs && (cfg.show_git_diff || !payload_has_vcs_ref)));
    if needs_git {
        workspace_path(payload).map_or_default(|dir| {
            let want_diff = cfg.show_git_diff && has_vcs;
            git_probe.probe(Path::new(dir), want_diff)
        })
    } else {
        GitInfo::default()
    }
}

struct ResolvedSessionState {
    meta: SessionMetadata,
    unpriced_turns: u64,
    resolved_model: Option<ResolvedModel>,
}

fn resolve_session_state(
    payload: &StatuslinePayload,
    runtime: &StatuslineRuntime<'_>,
    cfg: &LayoutConfig,
) -> ResolvedSessionState {
    let conv_id = trimmed_non_empty(payload.conversation_id.as_deref());
    let cli_dir = runtime.session.local_cli_dir();
    let needs_meta = layout_needs_session_metadata(cfg);
    let wants_orch = layout_needs_model_or_quota(cfg)
        && payload
            .model
            .as_ref()
            .is_some_and(is_orchestrator_placeholder);
    let wants_live_orch = wants_orch && !is_payload_idle(payload);
    let needs_cost = cfg
        .rows
        .iter()
        .flatten()
        .any(|w| matches!(w, WidgetId::Cost))
        && valid_cost_usd(payload).is_none()
        && !matches!(runtime.pricing, PricingSource::Disabled);

    let payload_total_subagents = payload.subagents.as_ref().map_or(0, Vec::len);

    // Fast path: check sharded conversation cost cache (`cost_<uuid>.pb`) via lstat before
    // parsing pricing JSON or opening any SQLite DB for cost scanning.
    let (cost_cache_hit, cached_cost, existing_cost_shard, blocking_pricing_refresh) = if needs_cost
    {
        match (runtime.pricing, runtime.cache_dir, cli_dir, conv_id) {
            (PricingSource::Effective(mode), Some(cache_dir), Some(cli_dir), Some(cid)) => {
                if mode == SyncMode::SpawnIfStale {
                    maybe_spawn_pricing_sync_if_stale(Some(cache_dir), runtime.now_unix_secs);
                }
                let pricing_fp = pricing_cache_fingerprint(Some(cache_dir));
                let blocking_refresh = mode == SyncMode::BlockingIfStale
                    && !is_pricing_fingerprint_fresh(pricing_fp, runtime.now_unix_secs);
                if blocking_refresh {
                    (false, None, None, true)
                } else {
                    match lookup_cached_conversation_cost(
                        cache_dir,
                        cli_dir,
                        cid,
                        pricing_fp,
                        runtime.now_unix_secs,
                        payload_total_subagents,
                    ) {
                        CostCacheLookup::Hit(hit) => (true, hit, None, false),
                        CostCacheLookup::Miss(miss) => (false, None, miss, false),
                    }
                }
            }
            _ => (false, None, None, false),
        }
    } else {
        (false, None, None, false)
    };

    // Combine parent metadata, active Orchestrator phase, and uncached parent turn extraction into
    // a single seqlock-verified SQLite pass whenever the parent DB itself needs cost scanning.
    let needs_parent_cost_scan = needs_cost
        && !cost_cache_hit
        && !matches!(runtime.pricing, PricingSource::Disabled)
        && !existing_cost_shard
            .as_ref()
            .is_some_and(|m| m.parent_verified_fresh)
        && runtime.cost_scan_budget.allows(0);

    let (mut meta, live_turn, pre_scanned_parent) =
        if (needs_meta || wants_live_orch) && needs_parent_cost_scan {
            match (cli_dir, conv_id) {
                (Some(dir), Some(cid)) => {
                    read_parent_session_snapshot_and_turns(dir, cid, needs_meta, wants_live_orch)
                }
                _ => (
                    SessionMetadata::default(),
                    ActiveOrchestratorTurn::default(),
                    None,
                ),
            }
        } else if wants_live_orch {
            match (cli_dir, conv_id) {
                (Some(dir), Some(cid)) => {
                    let (m, lt) = query_session_snapshot_in(dir, cid, needs_meta, wants_live_orch);
                    (m, lt, None)
                }
                _ => (
                    SessionMetadata::default(),
                    ActiveOrchestratorTurn::default(),
                    None,
                ),
            }
        } else {
            let meta = if needs_meta {
                match (runtime.session, conv_id) {
                    (SessionSource::LocalDir(dir), Some(id)) => {
                        query_session_snapshot_in(dir, id, true, false).0
                    }
                    (SessionSource::Reader(reader), Some(id)) => reader.session_metadata(id),
                    _ => SessionMetadata::default(),
                }
            } else {
                SessionMetadata::default()
            };
            (meta, ActiveOrchestratorTurn::default(), None)
        };

    let orch_settings = wants_orch
        .then(|| cli_dir.and_then(read_orchestrator_settings))
        .flatten();
    let active_turn = wants_live_orch.then_some(live_turn);
    let resolved_model =
        resolve_active_model(payload, orch_settings.as_ref(), active_turn.as_ref());

    let mut unpriced_turns = 0u64;
    if needs_cost {
        let resolved = if cost_cache_hit {
            cached_cost
        } else {
            cli_dir
                .zip(conv_id)
                .and_then(|(dir, cid)| match runtime.pricing {
                    PricingSource::Disabled => None,
                    PricingSource::Catalog(pricing) => {
                        estimate_conversation_cost_usd_with_pre_scanned_parent(
                            dir,
                            cid,
                            || Cow::Borrowed(pricing),
                            pre_scanned_parent,
                            None,
                            None,
                            runtime.now_unix_secs,
                            payload_total_subagents,
                            runtime.cost_scan_budget,
                        )
                    }
                    PricingSource::Effective(mode) => {
                        let refreshed_catalog = blocking_pricing_refresh.then(|| {
                            PricingCatalog::load_effective_in(
                                runtime.cache_dir,
                                mode,
                                runtime.now_unix_secs,
                            )
                        });
                        let cache_target = runtime
                            .cache_dir
                            .map(|cdir| (cdir, pricing_cache_fingerprint(Some(cdir))));
                        estimate_conversation_cost_usd_with_pre_scanned_parent(
                            dir,
                            cid,
                            || match refreshed_catalog.as_ref() {
                                Some(catalog) => Cow::Borrowed(catalog),
                                None => Cow::Owned(PricingCatalog::load_effective_in(
                                    runtime.cache_dir,
                                    mode,
                                    runtime.now_unix_secs,
                                )),
                            },
                            pre_scanned_parent,
                            cache_target,
                            existing_cost_shard,
                            runtime.now_unix_secs,
                            payload_total_subagents,
                            runtime.cost_scan_budget,
                        )
                    }
                })
        };
        if let Some(cost) = resolved {
            unpriced_turns = cost.unpriced_turns;
            meta.estimated_cost_usd = cost.usd;
            meta.estimated_subagent_cost_usd = cost.subagent_usd;
        }
    }

    ResolvedSessionState {
        meta,
        unpriced_turns,
        resolved_model,
    }
}

/// Parses `input` JSON and writes the statusline according to `runtime` and `cfg`.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use agy_statusline::agy::db::{SessionMetadata, SpeedReader};
/// use agy_statusline::statusline::git::{GitInfo, GitProbe};
/// use agy_statusline::config::layout::LayoutConfig;
/// use agy_statusline::statusline::{process_statusline, StatuslineRuntime};
///
/// struct FixedSpeed(Option<f64>);
/// impl SpeedReader for FixedSpeed {
///     fn session_metadata(&self, _id: &str) -> SessionMetadata {
///         SessionMetadata { speed: self.0, ..Default::default() }
///     }
/// }
/// struct NoopGit;
/// impl GitProbe for NoopGit {
///     fn probe(&self, _dir: &Path, _include_diff: bool) -> GitInfo { GitInfo::default() }
/// }
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let json = r#"{"agent_state":"idle","conversation_id":"8d0371e1-5a05-423b-a8bc-ed75995f9a8b","context_window":{"current_usage":{"input_tokens":200,"cache_read_input_tokens":800,"cache_creation_input_tokens":0}}}"#;
/// let reader = FixedSpeed(Some(60.0));
/// let git = NoopGit;
/// let runtime = StatuslineRuntime::minimal(&reader, &git);
/// let mut out = Vec::new();
/// process_statusline(json, &runtime, &LayoutConfig::default(), &mut out)?;
/// let text = String::from_utf8(out)?;
/// assert!(text.contains("READY"));
/// assert!(text.contains("80.0%"));
/// assert!(text.contains("60 tok/s"));
/// # Ok(())
/// # }
/// ```
pub fn process_statusline<W: Write>(
    input: &str,
    runtime: &StatuslineRuntime<'_>,
    cfg: &LayoutConfig,
    out: &mut W,
) -> io::Result<()> {
    let payload: StatuslinePayload = serde_json::from_str(input).unwrap_or_default();
    let git_info = probe_git(&payload, runtime.git_probe, cfg);
    let session_state = resolve_session_state(&payload, runtime, cfg);
    let quota_state =
        resolve_statusline_quota_state(&payload, runtime.cache_dir, runtime.now_unix_secs, cfg);
    let extras = RenderExtras {
        unpriced_turns: session_state.unpriced_turns,
        quota_override: quota_state.fallback_quota.as_ref(),
        quota_history: quota_state.history.as_ref(),
        plan_tier_override: quota_state.plan_tier_override.as_deref(),
        ai_credits_fallback: quota_state.ai_credits_fallback,
        resolved_model: session_state.resolved_model.as_ref(),
        auto_compact_override: runtime.auto_compact_override,
    };

    write_statusline_with(
        &payload,
        &session_state.meta,
        &git_info,
        &extras,
        runtime.now_unix_secs,
        cfg,
        out,
    )
}

#[cfg(test)]
mod tests;
