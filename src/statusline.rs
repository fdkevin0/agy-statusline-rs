//! Null-safe AGY statusline JSON schema and pipeline orchestration.

pub(crate) mod metrics;
pub mod render;
pub(crate) mod theme;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use serde::Deserialize;

use crate::agy::db::{
    query_conversation_snapshot_in, ActiveOrchestratorTurn, ConversationMetrics,
    ConversationReader, OrchestratorPhase,
};
use crate::agy::model::{
    display_includes_effort, is_orchestrator_model_id, is_orchestrator_placeholder_label,
    split_parenthetical_effort_suffix, split_sanitized_model_and_effort,
};
use crate::agy::quota::view::resolve_credit_views;
use crate::agy::quota::{
    is_primary_ai_credits_key, load_quota_snapshot, save_quota_snapshot, BucketHistory,
    QuotaSnapshot, QuotaSource,
};
use crate::agy::settings::{read_orchestrator_settings, OrchestratorSettings, RoleSpec};
use crate::config::layout::{LayoutConfig, WidgetId};
use crate::stats::{
    estimate_conversation_cost_usd_with_pre_scanned_parent, is_pricing_fingerprint_fresh,
    lookup_cached_conversation_cost, maybe_spawn_pricing_sync_if_stale, pricing_cache_fingerprint,
    read_parent_conversation_snapshot_and_turns, ConversationCost, CostCacheLookup, CostCacheMiss,
    PricingCatalog, ScanBudget, SyncMode,
};
use crate::statusline::render::{write_statusline_with, RenderExtras};
use crate::sys::fmt::{sanitize_inline_text, trimmed_non_empty};
use crate::sys::git::{GitInfo, GitProbe};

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
    /// Reasoning effort level (`low`, `medium`, `high`, `xhigh`, `max`).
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
pub struct CurrentUsage {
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
    pub current_usage: Option<CurrentUsage>,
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
    /// Subagent model identifier or display name (AGY `>= 1.5.3`).
    pub model: Option<String>,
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
    /// AGY CLI version string (`"1.5.25"`).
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

/// Returns the role, name, or model of the sole active subagent when `subagent_count(payload) == 1`.
pub(crate) fn single_active_subagent_label(payload: &StatuslinePayload) -> Option<&str> {
    let mut iter = active_subagents(payload);
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    trimmed_non_empty(first.role.as_deref())
        .or_else(|| trimmed_non_empty(first.name.as_deref()))
        .or_else(|| trimmed_non_empty(first.model.as_deref()))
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

/// Returns the active working directory path preferring `workspace.current_dir`,
/// then `workspace.project_dir`, then top-level `cwd` (used for Git/worktree probing).
fn active_working_dir(payload: &StatuslinePayload) -> Option<&str> {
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

/// Returns the project display basename preferring `workspace.project_dir`,
/// then `workspace.current_dir`, then top-level `cwd` (used for `WidgetId::Directory`).
pub(crate) fn project_display_name(payload: &StatuslinePayload) -> Option<&str> {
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
        version: Some("1.5.25".to_string()),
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
            current_usage: Some(CurrentUsage {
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

/// Builds sample SQLite conversation metrics used for live TUI preview and `doctor`.
pub(crate) fn sample_preview_metadata() -> ConversationMetrics {
    ConversationMetrics {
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

/// Source of conversation SQLite metrics and cost estimation.
#[derive(Clone, Copy, Default)]
pub enum ConversationSource<'a> {
    /// Isolated mode with no local conversation database.
    #[default]
    None,
    /// Local AGY CLI directory (`~/.gemini/antigravity-cli`) owning `conversations/*.db`.
    LocalDir(&'a Path),
    /// Custom [`ConversationReader`] override for isolated unit tests.
    Reader(&'a dyn ConversationReader),
}

impl std::fmt::Debug for ConversationSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::LocalDir(dir) => f.debug_tuple("LocalDir").field(dir).finish(),
            Self::Reader(_) => f.write_str("Reader(<dyn ConversationReader>)"),
        }
    }
}

impl<'a> ConversationSource<'a> {
    fn local_cli_dir(self) -> Option<&'a Path> {
        match self {
            Self::LocalDir(dir) => Some(dir),
            Self::None | Self::Reader(_) => None,
        }
    }
}

/// Controls whether empty stdin payloads may fall back to cached OAuth `quota_snapshot.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuotaFallbackMode {
    /// Allow falling back to a fresh cached OAuth snapshot when stdin omits quota/account fields.
    #[default]
    AllowCached,
    /// Suppress cached OAuth quota/plan/credits fallback (e.g. `GEMINI_API_KEY` API-key sessions).
    SuppressApiKeySession,
}

/// Explicit runtime dependencies for [`process_statusline`].
pub struct StatuslineRuntime<'a> {
    /// Conversation SQLite directory or custom metrics reader.
    pub conversations: ConversationSource<'a>,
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
    /// Cached OAuth quota fallback policy (`SuppressApiKeySession` when `GEMINI_API_KEY` is set).
    pub quota_fallback: QuotaFallbackMode,
}

impl std::fmt::Debug for StatuslineRuntime<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatuslineRuntime")
            .field("conversations", &self.conversations)
            .field("git_probe", &"<dyn GitProbe>")
            .field("cache_dir", &self.cache_dir)
            .field("pricing", &self.pricing)
            .field("now_unix_secs", &self.now_unix_secs)
            .field("cost_scan_budget", &self.cost_scan_budget)
            .field("auto_compact_override", &self.auto_compact_override)
            .field("quota_fallback", &self.quota_fallback)
            .finish()
    }
}

impl<'a> StatuslineRuntime<'a> {
    /// Constructs an isolated runtime with a custom reader, no disk caches, and pricing disabled.
    pub fn minimal(reader: &'a dyn ConversationReader, git_probe: &'a dyn GitProbe) -> Self {
        Self {
            conversations: ConversationSource::Reader(reader),
            git_probe,
            cache_dir: None,
            pricing: PricingSource::Disabled,
            now_unix_secs: 0,
            cost_scan_budget: ScanBudget::Unlimited,
            auto_compact_override: None,
            quota_fallback: QuotaFallbackMode::AllowCached,
        }
    }
}

fn layout_needs_conversation_metrics(cfg: &LayoutConfig) -> bool {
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

/// Structured thinking/reasoning effort attached to a [`ResolvedModel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModelEffort {
    /// Separate effort suffix rendered with the widget joiner (` · high` / ` / high`).
    Separate(String),
    /// Original parenthetical effort stripped from `display_name` (` (High)`), plus an optional
    /// distinct explicit effort suffix (` · high`).
    Parenthetical {
        raw_suffix: String,
        extra_effort: Option<String>,
    },
}

/// Normalized active model resolved once at the `statusline` boundary for rendering and quota affinity.
///
/// Invariant: `display_name` never embeds a trailing parenthetical effort tier; any effort is
/// carried explicitly in `effort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedModel {
    pub(crate) phase: Option<OrchestratorPhase>,
    pub(crate) display_name: Option<String>,
    pub(crate) effort: Option<ModelEffort>,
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
        let raw_display = model
            .display_name
            .as_deref()
            .map(sanitize_inline_text)
            .filter(|s| !s.is_empty());
        let explicit_effort = raw_display.as_deref().and_then(|name| {
            model
                .effort
                .as_deref()
                .map(sanitize_inline_text)
                .filter(|e| !e.is_empty() && !display_includes_effort(name, e))
        });
        let (display_name, effort) = match raw_display {
            Some(raw) => {
                let (base, parenthetical) = split_parenthetical_effort_suffix(&raw);
                match parenthetical {
                    Some(suffix) => (
                        Some(base.to_string()),
                        Some(ModelEffort::Parenthetical {
                            raw_suffix: suffix.to_string(),
                            extra_effort: explicit_effort,
                        }),
                    ),
                    None => (Some(raw), explicit_effort.map(ModelEffort::Separate)),
                }
            }
            None => (None, None),
        };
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
            settings
                .and_then(|s| s.planner.clone())
                .map(|role| (Some(OrchestratorPhase::Planner), role, None))
        } else {
            let db_disp = active_turn
                .and_then(|t| t.model_display_name.as_deref())
                .and_then(|m| sanitize_concrete_model(m, false));
            let db_resp = active_turn
                .and_then(|t| t.response_model.as_deref())
                .and_then(|m| sanitize_concrete_model(m, true));
            let db_role = db_disp.or_else(|| db_resp.clone()).and_then(|raw| {
                let (model, effort) = split_sanitized_model_and_effort(&raw);
                (!model.is_empty()).then_some(RoleSpec { model, effort })
            });
            match active_turn.and_then(|t| t.phase) {
                Some(phase) => {
                    let cfg_role = settings.and_then(|s| match phase {
                        OrchestratorPhase::Planner => s.planner.clone(),
                        OrchestratorPhase::Executor => s.executor.clone(),
                    });
                    db_role
                        .or(cfg_role)
                        .map(|role| (Some(phase), role, db_resp))
                }
                None => match db_role {
                    Some(role) => Some((None, role, db_resp)),
                    None => settings
                        .and_then(|s| s.planner.clone())
                        .map(|role| (Some(OrchestratorPhase::Planner), role, None)),
                },
            }
        };

        if let Some((phase, role, db_resp)) = resolved_orch {
            let effective_phase =
                if settings.is_some_and(OrchestratorSettings::is_degenerate_single_agent) {
                    None
                } else {
                    phase
                };
            return Some(ResolvedModel {
                phase: effective_phase,
                display_name: Some(role.model),
                effort: role.effort.map(ModelEffort::Separate),
                quota_id: db_resp,
            });
        }
    }

    ResolvedModel::from_payload(model_info)
}

fn extract_payload_ai_credits(
    quota: &BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) -> Option<i64> {
    resolve_credit_views(quota, now_unix_secs, now_unix_secs)
        .into_iter()
        .find(|c| is_primary_ai_credits_key(&c.key))
        .map(|c| c.remaining_amount)
}

#[derive(Default)]
struct StatuslineQuotaState {
    fallback_quota: Option<BTreeMap<String, QuotaBucket>>,
    fallback_snapshot_ts: Option<u64>,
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
    let incoming = QuotaSnapshot {
        updated_at: now_unix_secs,
        source: QuotaSource::Stdin,
        plan_tier: payload_tier.map(str::to_string),
        ultra_tier_label: None,
        email: payload_email.map(str::to_string),
        ai_credits: extract_payload_ai_credits(quota_map, now_unix_secs),
        quota: quota_map.clone(),
        history: BTreeMap::new(),
    };
    let (merged, should_save, retained_fresher) = if let Some(existing) = prev {
        let mut updated = existing.clone();
        let retained = updated.merge_quota_observation(incoming, now_unix_secs);
        let dirty = updated.needs_persist(Some(&existing));
        (updated, dirty, retained)
    } else {
        let mut fresh = incoming;
        fresh.normalize_and_prune_quota(now_unix_secs, now_unix_secs);
        fresh.record_bucket_samples(now_unix_secs);
        (fresh, true, false)
    };
    if should_save {
        let _ = save_quota_snapshot(dir, &merged);
    }
    let has_active_fallback = retained_fresher && merged.has_active_quota(now_unix_secs);
    let fallback_snapshot_ts = has_active_fallback.then_some(merged.updated_at);
    let plan_tier_override = (merged.ultra_tier_label.is_some() || payload_tier.is_none())
        .then(|| merged.display_plan_tier())
        .flatten();
    let ai_credits_fallback = merged.ai_credits;
    let history = (!merged.history.is_empty()).then_some(merged.history);
    let fallback_quota = has_active_fallback.then_some(merged.quota);
    StatuslineQuotaState {
        fallback_quota,
        fallback_snapshot_ts,
        history,
        plan_tier_override,
        ai_credits_fallback,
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
    let active_snap = match prev {
        Some(mut existing) => {
            if has_observation
                && existing.merge_account_metadata(
                    QuotaSource::Stdin,
                    payload_email,
                    payload_tier,
                    None,
                    None,
                    now_unix_secs,
                )
            {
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
        || snap.should_preserve_ultra_tier(payload_tier))
    .then(|| snap.display_plan_tier())
    .flatten();
    if !needs_fallback {
        return StatuslineQuotaState {
            plan_tier_override,
            ..Default::default()
        };
    }

    let has_active = snap.has_active_quota(now_unix_secs);
    let fallback_snapshot_ts = has_active.then_some(snap.updated_at);
    let history = (has_active && !snap.history.is_empty()).then_some(snap.history);
    let ai_credits_fallback = snap.ai_credits;
    let fallback_quota = has_active.then_some(snap.quota);
    StatuslineQuotaState {
        fallback_quota,
        fallback_snapshot_ts,
        history,
        plan_tier_override,
        ai_credits_fallback,
    }
}

fn resolve_statusline_quota_state(
    payload: &StatuslinePayload,
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    quota_fallback: QuotaFallbackMode,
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

    // API-key sessions (`GEMINI_API_KEY`) omit OAuth quota/plan/email; suppress stale OAuth fallback.
    if quota_fallback == QuotaFallbackMode::SuppressApiKeySession && !has_observation {
        return StatuslineQuotaState::default();
    }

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
        active_working_dir(payload).map_or_default(|dir| {
            let want_diff = cfg.show_git_diff && has_vcs;
            git_probe.probe(Path::new(dir), want_diff)
        })
    } else {
        GitInfo::default()
    }
}

enum CostCacheProbe {
    /// Cost widget is absent, stdin supplied `cost.total_usd`, or pricing is disabled.
    Skipped,
    /// Warm `lstat`-only cache hit; skips SQLite cost scanning and pricing JSON parsing.
    Hit(Option<ConversationCost>),
    /// Cache miss carrying any already-read shard metadata for incremental rescan.
    Miss(Option<CostCacheMiss>),
    /// Blocking pricing refresh is required before scanning or pricing conversation cost.
    RefreshPricing,
}

impl CostCacheProbe {
    fn needs_parent_scan(&self) -> bool {
        match self {
            Self::Skipped | Self::Hit(_) => false,
            Self::RefreshPricing => true,
            Self::Miss(miss) => !miss.as_ref().is_some_and(|m| m.parent_verified_fresh),
        }
    }
}

struct ResolvedConversationState {
    metrics: ConversationMetrics,
    estimated_cost: Option<ConversationCost>,
    resolved_model: Option<ResolvedModel>,
}

fn resolve_conversation_state(
    payload: &StatuslinePayload,
    runtime: &StatuslineRuntime<'_>,
    cfg: &LayoutConfig,
) -> ResolvedConversationState {
    let conv_id = trimmed_non_empty(payload.conversation_id.as_deref());
    let cli_dir = runtime.conversations.local_cli_dir();
    let needs_metrics = layout_needs_conversation_metrics(cfg);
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
    let cost_probe = if !needs_cost {
        CostCacheProbe::Skipped
    } else if let (PricingSource::Effective(mode), Some(cache_dir), Some(cli_dir), Some(cid)) =
        (runtime.pricing, runtime.cache_dir, cli_dir, conv_id)
    {
        if mode == SyncMode::SpawnIfStale {
            maybe_spawn_pricing_sync_if_stale(Some(cache_dir), runtime.now_unix_secs);
        }
        let pricing_fp = pricing_cache_fingerprint(Some(cache_dir));
        if mode == SyncMode::BlockingIfStale
            && !is_pricing_fingerprint_fresh(pricing_fp, runtime.now_unix_secs)
        {
            CostCacheProbe::RefreshPricing
        } else {
            match lookup_cached_conversation_cost(
                cache_dir,
                cli_dir,
                cid,
                pricing_fp,
                runtime.now_unix_secs,
                payload_total_subagents,
            ) {
                CostCacheLookup::Hit(hit) => CostCacheProbe::Hit(hit),
                CostCacheLookup::Miss(miss) => CostCacheProbe::Miss(miss),
            }
        }
    } else {
        CostCacheProbe::Miss(None)
    };

    // Combine parent metadata, active Orchestrator phase, and uncached parent turn extraction into
    // a single seqlock-verified SQLite pass whenever the parent DB itself needs cost scanning.
    let needs_parent_cost_scan =
        cost_probe.needs_parent_scan() && runtime.cost_scan_budget.allows(0);

    let (metrics, live_turn, pre_scanned_parent) = match (runtime.conversations, conv_id) {
        (ConversationSource::LocalDir(dir), Some(cid)) if needs_metrics || wants_live_orch => {
            if needs_parent_cost_scan {
                read_parent_conversation_snapshot_and_turns(
                    dir,
                    cid,
                    needs_metrics,
                    wants_live_orch,
                )
            } else {
                let (m, lt) =
                    query_conversation_snapshot_in(dir, cid, needs_metrics, wants_live_orch);
                (m, lt, None)
            }
        }
        (ConversationSource::Reader(reader), Some(cid)) if needs_metrics => (
            reader.conversation_metrics(cid),
            ActiveOrchestratorTurn::default(),
            None,
        ),
        _ => (
            ConversationMetrics::default(),
            ActiveOrchestratorTurn::default(),
            None,
        ),
    };

    let orch_settings = wants_orch
        .then(|| cli_dir.and_then(read_orchestrator_settings))
        .flatten();
    let active_turn = wants_live_orch.then_some(live_turn);
    let resolved_model =
        resolve_active_model(payload, orch_settings.as_ref(), active_turn.as_ref());

    let estimated_cost = match cost_probe {
        CostCacheProbe::Skipped => None,
        CostCacheProbe::Hit(cached) => cached,
        probe => cli_dir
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
                    let (existing_cost_shard, refreshed_catalog) = match probe {
                        CostCacheProbe::Miss(miss) => (miss, None),
                        CostCacheProbe::RefreshPricing => (
                            None,
                            Some(PricingCatalog::load_effective_in(
                                runtime.cache_dir,
                                mode,
                                runtime.now_unix_secs,
                            )),
                        ),
                        CostCacheProbe::Skipped | CostCacheProbe::Hit(_) => (None, None),
                    };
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
            }),
    };

    ResolvedConversationState {
        metrics,
        estimated_cost,
        resolved_model,
    }
}

/// Parses `input` JSON and writes the statusline according to `runtime` and `cfg`.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use agy_statusline::agy::db::{ConversationMetrics, ConversationReader};
/// use agy_statusline::sys::git::{GitInfo, GitProbe};
/// use agy_statusline::config::layout::LayoutConfig;
/// use agy_statusline::statusline::{process_statusline, StatuslineRuntime};
///
/// struct FixedSpeed(Option<f64>);
/// impl ConversationReader for FixedSpeed {
///     fn conversation_metrics(&self, _id: &str) -> ConversationMetrics {
///         ConversationMetrics { speed: self.0, ..Default::default() }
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
    let conv_state = resolve_conversation_state(&payload, runtime, cfg);
    let quota_state = resolve_statusline_quota_state(
        &payload,
        runtime.cache_dir,
        runtime.now_unix_secs,
        runtime.quota_fallback,
        cfg,
    );
    let extras = RenderExtras {
        estimated_cost: conv_state.estimated_cost,
        quota_override: quota_state.fallback_quota.as_ref(),
        quota_snapshot_ts: quota_state.fallback_snapshot_ts,
        quota_history: quota_state.history.as_ref(),
        plan_tier_override: quota_state.plan_tier_override.as_deref(),
        ai_credits_fallback: quota_state.ai_credits_fallback,
        resolved_model: conv_state.resolved_model.as_ref(),
        auto_compact_override: runtime.auto_compact_override,
    };

    write_statusline_with(
        &payload,
        &conv_state.metrics,
        &git_info,
        &extras,
        runtime.now_unix_secs,
        cfg,
        out,
    )
}

#[cfg(test)]
mod tests;
