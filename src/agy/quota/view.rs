//! Dynamic quota pacing, burn-rate projection, credit classification, and multi-pool summaries.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    canonicalize_bucket, is_primary_ai_credits_key, resolve_bucket_reset, BucketHistory,
    BucketReset, BurnProjection, CanonicalBucketCapacity, QuotaBucket, QuotaSnapshot,
};
use crate::sys::fmt::{format_duration_compact, tokenize_alnum_lower};
use crate::sys::time::{SECS_PER_DAY as SECS_PER_DAY_I64, SECS_PER_HOUR};

const SECS_PER_DAY: u64 = SECS_PER_DAY_I64 as u64;
const SECS_PER_WEEK: u64 = 7 * SECS_PER_DAY;
const SECS_PER_MONTH: u64 = 30 * SECS_PER_DAY;
const PACE_BEHIND_DELTA_PCT: f64 = 15.0;
const UNTOUCHED_WINDOW_TOLERANCE_SECS: u64 = 60;
const UNTOUCHED_FULL_FRAC_MIN: f64 = 1.0 - 1e-6;
/// Structural quota-key noise tokens shared between Hub slug derivation and bucket descriptor parsing.
pub(crate) const STRUCTURAL_NOISE_TOKENS: &[&str] = &["wtu", "quota", "pool", "limit"];
/// Credit balance threshold (`1..=50`) below which low-credit warnings trigger.
pub(crate) const LOW_CREDIT_WARN_THRESHOLD: i64 = 50;

/// Typed remaining capacity for a windowed quota bucket.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum QuotaCapacity {
    /// Percentage-based quota bucket (`0.0..=100.0`) with linear pacing and burn-rate projections.
    Percent {
        /// Remaining quota percentage (`0.0..=100.0`).
        remaining_pct: f64,
        /// True when remaining quota is lagging behind remaining time by `> 15%`.
        pace_behind: bool,
        /// Historical burn-rate and depletion ETA projection.
        burn: BurnProjection,
        /// True when historical burn rate projects exhaustion before reset, falling back to `pace_behind`.
        will_exhaust_before_reset: bool,
    },
    /// Discrete unit-based quota bucket (`remaining_amount >= 0`).
    Credits(i64),
}

/// Unified warning severity band for windowed quota views across statusline, stats, and TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QuotaSeverity {
    /// Healthy remaining capacity (`> 30%` and on pace, or credits `> 50`).
    Ok,
    /// Low remaining capacity (`10% < pct <= 30%` or behind linear pace, or credits `1..=50`).
    Warn,
    /// Historical burn rate or linear pacing projects exhaustion before reset (`pct > 10%`).
    Exhausting,
    /// Critically low or exhausted (`<= 10%` or credits `<= 0`).
    Critical,
}

/// Classifies a windowed quota bucket's severity using one canonical threshold policy.
pub(crate) fn classify_quota_severity(
    remaining_pct: f64,
    remaining_amount: Option<i64>,
    pace_behind: bool,
    will_exhaust_before_reset: bool,
) -> QuotaSeverity {
    if let Some(amt) = remaining_amount {
        return match classify_credit_severity(amt) {
            CreditSeverity::Critical => QuotaSeverity::Critical,
            CreditSeverity::Low => QuotaSeverity::Warn,
            CreditSeverity::Ok => QuotaSeverity::Ok,
        };
    }
    if remaining_pct <= 10.0 {
        QuotaSeverity::Critical
    } else if will_exhaust_before_reset {
        QuotaSeverity::Exhausting
    } else if remaining_pct <= 30.0 || pace_behind {
        QuotaSeverity::Warn
    } else {
        QuotaSeverity::Ok
    }
}

/// Resolved rate-limit view for `quota_5h` or `quota_weekly` widgets.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaWindowView {
    /// Dynamic bucket label (e.g. `"5h"`, `"3p 5h"`, `"7d"`, `"3p 7d"`, `"24h"`).
    pub(crate) label: String,
    /// Typed remaining capacity (percentage with pacing/burn or discrete credit units).
    pub(crate) capacity: QuotaCapacity,
    /// Compact countdown until reset (e.g. `"3h10m"`), if positive remaining time is known.
    pub(crate) reset_compact: Option<String>,
}

impl QuotaWindowView {
    /// Returns `true` when this windowed quota bucket still has remaining capacity.
    pub(crate) fn has_remaining_capacity(&self) -> bool {
        match self.capacity {
            QuotaCapacity::Percent { remaining_pct, .. } => remaining_pct > 0.0,
            QuotaCapacity::Credits(amt) => amt > 0,
        }
    }

    /// Returns the unified warning severity band for this windowed quota view.
    pub(crate) fn severity(&self) -> QuotaSeverity {
        match self.capacity {
            QuotaCapacity::Percent {
                remaining_pct,
                pace_behind,
                will_exhaust_before_reset,
                ..
            } => {
                classify_quota_severity(remaining_pct, None, pace_behind, will_exhaust_before_reset)
            }
            QuotaCapacity::Credits(amt) => classify_quota_severity(0.0, Some(amt), false, false),
        }
    }
}

/// Warning band for discrete AI / prompt / flow credit balances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditSeverity {
    /// Balance is comfortably above [`LOW_CREDIT_WARN_THRESHOLD`].
    #[default]
    Ok,
    /// Balance is in the low-credit warning band (`1..=50`).
    Low,
    /// Balance is exhausted (`<= 0`).
    Critical,
}

/// Resolved view for a non-windowed credit bucket (`ai_credits`, `prompt_credits`, `flow_credits`, `google_one_ai`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreditView {
    /// Original quota map key.
    pub(crate) key: String,
    /// Human-readable credit label.
    pub(crate) label: String,
    /// Remaining credit units (may be `<= 0`).
    pub(crate) remaining_amount: i64,
    /// Compact countdown until reset, if present.
    pub(crate) reset_compact: Option<String>,
    /// Severity classification (`Ok`, `Low`, or `Critical`).
    pub(crate) severity: CreditSeverity,
}

/// Canonical model pool classification for multi-pool summaries (`doctor` and `stats`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum QuotaPoolKind {
    ProviderBase,
    ProviderQualified,
    ThirdParty,
    Other,
}

/// Grouped short-window and multi-day quota views for a single model pool.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct QuotaPoolSummary {
    pub(crate) kind: QuotaPoolKind,
    pub(crate) name: String,
    pub(crate) short_window: Option<QuotaWindowView>,
    pub(crate) long_window: Option<QuotaWindowView>,
}

/// Complete grouped overview of all active quota pools and credit balances.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct QuotaSummary {
    pub(crate) pools: Vec<QuotaPoolSummary>,
    pub(crate) credits: Vec<CreditView>,
}

/// Classifies a credit balance into `Critical` (`<= 0`), `Low` (`1..=50`), or `Ok` (`> 50`).
pub(crate) fn classify_credit_severity(amount: i64) -> CreditSeverity {
    if amount <= 0 {
        CreditSeverity::Critical
    } else if amount <= LOW_CREDIT_WARN_THRESHOLD {
        CreditSeverity::Low
    } else {
        CreditSeverity::Ok
    }
}

#[derive(Debug, Clone)]
struct BucketDescriptor {
    window_secs: u64,
    win_short: String,
    is_3p: bool,
    provider: Option<String>,
    qualifiers: Vec<String>,
}

/// Formats a validated remaining quota percentage (`0.0..=100.0`) without rounding sub-1% values to `0%`.
///
/// Returns `"0%"` strictly when `remaining_pct <= 0.0`, `"<0.1%"`
/// when `0.0 < pct < 0.1`, `"{:.1}%"` when `0.1 <= pct < 1.0`, and rounded `"{:.0}%"`
/// when `pct >= 1.0`.
pub(crate) fn format_quota_pct(remaining_pct: f64) -> String {
    if remaining_pct <= 0.0 {
        "0%".to_string()
    } else if remaining_pct < 0.1 {
        "<0.1%".to_string()
    } else if remaining_pct < 1.0 {
        format!("{remaining_pct:.1}%")
    } else {
        format!("{:.0}%", remaining_pct.round())
    }
}

pub(crate) fn parse_window_token(token: &str) -> Option<(u64, String)> {
    match token {
        "hourly" | "hour" => return Some((SECS_PER_HOUR, "1h".to_string())),
        "daily" | "day" => return Some((SECS_PER_DAY, "1d".to_string())),
        "weekly" | "week" => return Some((SECS_PER_WEEK, "7d".to_string())),
        "monthly" | "month" => return Some((SECS_PER_MONTH, "mo".to_string())),
        _ => {}
    }
    if let Some(num) = token.strip_suffix('h') {
        if let Some(n) = num.parse::<u64>().ok().filter(|&n| n > 0) {
            return n.checked_mul(SECS_PER_HOUR).map(|s| (s, format!("{n}h")));
        }
    }
    if let Some(num) = token.strip_suffix('d') {
        if let Some(n) = num.parse::<u64>().ok().filter(|&n| n > 0) {
            return n.checked_mul(SECS_PER_DAY).map(|s| (s, format!("{n}d")));
        }
    }
    None
}

/// Parses an adjacent `(number | "five", unit)` window token pair at `idx`, falling back to
/// single-token [`parse_window_token`]. Returns `(window_secs, win_short, tokens_consumed)`.
pub(crate) fn parse_window_tokens_at(
    tokens: &[String],
    idx: usize,
) -> Option<(u64, String, usize)> {
    if let (Some(num_tok), Some(unit_tok)) = (tokens.get(idx), tokens.get(idx + 1)) {
        let count = if num_tok == "five" {
            Some(5u64)
        } else {
            num_tok.parse::<u64>().ok().filter(|&n| n > 0)
        };
        if let Some(n) = count {
            let pair = match unit_tok.as_str() {
                "h" | "hr" | "hrs" | "hour" | "hours" => {
                    n.checked_mul(SECS_PER_HOUR).map(|s| (s, format!("{n}h")))
                }
                "d" | "day" | "days" => n.checked_mul(SECS_PER_DAY).map(|s| (s, format!("{n}d"))),
                _ => None,
            };
            if let Some((secs, short)) = pair {
                return Some((secs, short, 2));
            }
        }
    }
    parse_window_token(tokens.get(idx)?).map(|(secs, short)| (secs, short, 1))
}

fn parse_bucket_descriptor(key: &str) -> Option<BucketDescriptor> {
    let mut window_info: Option<(u64, String)> = None;
    let mut is_3p = false;
    let mut non_3p_tokens = Vec::new();
    let tokens = tokenize_alnum_lower(key);
    let mut i = 0;

    while i < tokens.len() {
        if let Some((secs, short, consumed)) = parse_window_tokens_at(&tokens, i) {
            if window_info.is_none() {
                window_info = Some((secs, short));
            }
            i += consumed;
            continue;
        }
        let tok = &tokens[i];
        if STRUCTURAL_NOISE_TOKENS.contains(&tok.as_str()) {
            i += 1;
            continue;
        }
        if tok == "3p" {
            is_3p = true;
            i += 1;
            continue;
        }
        non_3p_tokens.push(tok.clone());
        i += 1;
    }

    let (window_secs, win_short) = window_info?;
    let (provider, qualifiers) = if is_3p {
        (None, non_3p_tokens)
    } else {
        let mut iter = non_3p_tokens.into_iter();
        (iter.next(), iter.collect())
    };
    Some(BucketDescriptor {
        window_secs,
        win_short,
        is_3p,
        provider,
        qualifiers,
    })
}

fn synthesize_label(desc: &BucketDescriptor) -> String {
    if desc.is_3p {
        return format!("3p {}", desc.win_short);
    }
    if !desc.qualifiers.is_empty() {
        let joined = desc.qualifiers.join(" ");
        if desc.window_secs >= SECS_PER_DAY {
            return joined;
        }
        return format!("{joined} {}", desc.win_short);
    }
    desc.win_short.clone()
}

fn collect_model_tokens(quota_id: Option<&str>, display_name: Option<&str>) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    if let Some(id) = quota_id {
        tokens.extend(tokenize_alnum_lower(id));
    }
    if let Some(name) = display_name {
        tokens.extend(tokenize_alnum_lower(name));
    }
    tokens.remove("orchestrator");
    tokens.remove("coordinator");
    tokens
}

/// Suppresses rolling `now + window_secs` countdowns on untouched 100% buckets so idle ticks
/// do not render a synthetic full-window countdown.
fn suppress_untouched_full_reset(
    remaining_secs: Option<u64>,
    remaining_frac: Option<f64>,
    window_secs: u64,
) -> Option<u64> {
    let is_untouched_full = remaining_frac.is_some_and(|frac| frac >= UNTOUCHED_FULL_FRAC_MIN)
        && remaining_secs
            .is_some_and(|s| s.abs_diff(window_secs) <= UNTOUCHED_WINDOW_TOLERANCE_SECS);
    if is_untouched_full {
        None
    } else {
        remaining_secs
    }
}

fn build_quota_view(
    desc: &BucketDescriptor,
    bucket: &QuotaBucket,
    bucket_history: Option<&BucketHistory>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Option<QuotaWindowView> {
    let canon = canonicalize_bucket(bucket, snapshot_ts, now_unix_secs)?;
    let (capacity, remaining_secs) = match canon.capacity {
        CanonicalBucketCapacity::Fraction(frac) => {
            let remaining_pct = frac * 100.0;
            let rem_secs = suppress_untouched_full_reset(
                canon.remaining_reset_secs,
                Some(frac),
                desc.window_secs,
            );
            let pace_behind = rem_secs
                .filter(|&s| s <= desc.window_secs)
                .is_some_and(|s| {
                    let time_left_pct = (s as f64) * 100.0 / (desc.window_secs as f64);
                    (time_left_pct - remaining_pct) > PACE_BEHIND_DELTA_PCT
                });
            let burn =
                bucket_history.map_or_default(|h| h.project_depletion(remaining_pct, rem_secs));
            let will_exhaust_before_reset = burn.will_exhaust_before_reset.unwrap_or(pace_behind);
            (
                QuotaCapacity::Percent {
                    remaining_pct,
                    pace_behind,
                    burn,
                    will_exhaust_before_reset,
                },
                rem_secs,
            )
        }
        CanonicalBucketCapacity::Amount(amt) => {
            (QuotaCapacity::Credits(amt), canon.remaining_reset_secs)
        }
    };
    Some(QuotaWindowView {
        label: synthesize_label(desc),
        capacity,
        reset_compact: remaining_secs.map(format_duration_compact),
    })
}

/// Model-to-provider affinity derived across all quota descriptors (including disabled buckets).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelAffinity {
    /// Model matched one or more 1p provider namespaces present in the quota map.
    KnownProvider(BTreeSet<String>),
    /// Model identity is known, but does not match any 1p provider in the quota map.
    ThirdParty,
    /// Payload has no model identity (`id` and `display_name` absent or empty).
    Unknown,
}

fn resolve_model_affinity<'a>(
    model_tokens: &BTreeSet<String>,
    all_descriptors: impl IntoIterator<Item = &'a BucketDescriptor>,
) -> ModelAffinity {
    if model_tokens.is_empty() {
        return ModelAffinity::Unknown;
    }

    // Infer 1p provider affinity across both active and disabled buckets so disabling all
    // 1p buckets for a model still identifies it as 1p instead of falling back to `3p-*`.
    let mut effective_providers = BTreeSet::new();
    for desc in all_descriptors {
        let Some(ref p) = desc.provider else {
            continue;
        };
        let direct_match = model_tokens.contains(p);
        let qualifier_match =
            !desc.qualifiers.is_empty() && desc.qualifiers.iter().all(|q| model_tokens.contains(q));
        if direct_match || qualifier_match {
            effective_providers.insert(p.clone());
        }
    }

    if effective_providers.is_empty() {
        ModelAffinity::ThirdParty
    } else {
        ModelAffinity::KnownProvider(effective_providers)
    }
}

/// Ordered bucket-to-model affinity precedence (higher variants win).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BucketMatchTier {
    /// 3p bucket when model identity is absent and qualifiers are unmatched.
    ThirdPartyMismatch,
    /// 3p bucket when model identity is absent and qualifiers are empty.
    ThirdPartyFallback,
    /// 1p bucket from an unrelated provider when model identity is known.
    UnrelatedProvider,
    /// Qualified 1p bucket when model identity is absent.
    NoModelQualified,
    /// 1p bucket matching provider with unmatched qualifiers.
    ProviderPartialQualifier,
    /// Unqualified 1p bucket with no model identity, or 3p bucket for a 3p model with unmatched qualifiers.
    GenericOrThirdPartyPartial,
    /// Unqualified match on active provider, exact qualifier-only match, or unqualified 3p match for a 3p model.
    ProviderOrThirdPartyExact,
    /// Exact qualified match on active provider (or qualified 3p match for a 3p model).
    ExactQualifiedMatch,
}

type AffinityScore = (BucketMatchTier, usize, isize);

fn score_bucket(
    desc: &BucketDescriptor,
    model_tokens: &BTreeSet<String>,
    affinity: &ModelAffinity,
) -> Option<AffinityScore> {
    let matched_q = desc
        .qualifiers
        .iter()
        .filter(|q| model_tokens.contains(*q))
        .count();
    let unmatched_q = desc.qualifiers.len() - matched_q;

    let tier = match (desc.is_3p, affinity) {
        // Known 1p models never cross-match 3p pools when their 1p buckets are disabled.
        (true, ModelAffinity::KnownProvider(_)) => return None,
        (true, ModelAffinity::ThirdParty) => {
            if unmatched_q == 0 && matched_q > 0 {
                BucketMatchTier::ExactQualifiedMatch
            } else if unmatched_q == 0 {
                BucketMatchTier::ProviderOrThirdPartyExact
            } else {
                BucketMatchTier::GenericOrThirdPartyPartial
            }
        }
        (true, ModelAffinity::Unknown) => {
            if unmatched_q == 0 {
                BucketMatchTier::ThirdPartyFallback
            } else {
                BucketMatchTier::ThirdPartyMismatch
            }
        }
        (false, ModelAffinity::KnownProvider(providers)) => {
            let provider_matched = desc
                .provider
                .as_ref()
                .is_some_and(|p| providers.contains(p));
            if provider_matched && unmatched_q == 0 && matched_q > 0 {
                BucketMatchTier::ExactQualifiedMatch
            } else if unmatched_q == 0 && (provider_matched || matched_q > 0) {
                BucketMatchTier::ProviderOrThirdPartyExact
            } else if provider_matched {
                BucketMatchTier::ProviderPartialQualifier
            } else {
                BucketMatchTier::UnrelatedProvider
            }
        }
        (false, ModelAffinity::ThirdParty) => BucketMatchTier::UnrelatedProvider,
        (false, ModelAffinity::Unknown) => {
            if unmatched_q == 0 {
                BucketMatchTier::GenericOrThirdPartyPartial
            } else {
                BucketMatchTier::NoModelQualified
            }
        }
    };

    Some((tier, matched_q, -(unmatched_q as isize)))
}

struct Candidate {
    score: AffinityScore,
    view: QuotaWindowView,
}

fn is_tighter_view(cand_view: &QuotaWindowView, cur_view: &QuotaWindowView) -> bool {
    match (cand_view.capacity, cur_view.capacity) {
        (
            QuotaCapacity::Percent {
                remaining_pct: a, ..
            },
            QuotaCapacity::Percent {
                remaining_pct: b, ..
            },
        ) => a < b,
        (QuotaCapacity::Percent { .. }, QuotaCapacity::Credits(_)) => true,
        (QuotaCapacity::Credits(_), QuotaCapacity::Percent { .. }) => false,
        (QuotaCapacity::Credits(a), QuotaCapacity::Credits(b)) => a < b,
    }
}

fn update_best_candidate(slot: &mut Option<Candidate>, cand: Candidate) {
    let replace = match slot {
        None => true,
        Some(cur) => {
            cand.score > cur.score
                || (cand.score == cur.score && is_tighter_view(&cand.view, &cur.view))
        }
    };
    if replace {
        *slot = Some(cand);
    }
}

fn is_credit_bucket_key(key: &str) -> bool {
    let tokens = tokenize_alnum_lower(key);
    tokens
        .iter()
        .any(|t| t == "credit" || t == "credits" || t == "prepaid")
        || is_primary_ai_credits_key(key)
}

fn format_credit_label(key: &str) -> String {
    if is_primary_ai_credits_key(key) {
        return "AI credits".to_string();
    }
    let tokens = tokenize_alnum_lower(key);
    if tokens == ["prompt", "credits"] || tokens == ["prompt", "credit"] {
        return "Prompt credits".to_string();
    }
    if tokens == ["flow", "credits"] || tokens == ["flow", "credit"] {
        return "Flow credits".to_string();
    }
    if tokens.is_empty() {
        "Credits".to_string()
    } else {
        tokens.join(" ")
    }
}

/// Extracts all active non-windowed credit buckets (`ai_credits`, `prompt_credits`,
/// `flow_credits`, `google_one_ai`, org prepaid credits, and other amount-only credit entries).
pub(crate) fn resolve_credit_views(
    quota: &BTreeMap<String, QuotaBucket>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Vec<CreditView> {
    let mut credits = Vec::new();
    for (key, bucket) in quota {
        if bucket.disabled == Some(true) || parse_bucket_descriptor(key).is_some() {
            continue;
        }
        let known_credit_key = is_credit_bucket_key(key);
        let amount = match bucket.remaining_amount {
            Some(amt) => amt,
            None if known_credit_key && bucket.remaining_fraction.is_none() => 0,
            None => continue,
        };
        if !known_credit_key && bucket.remaining_fraction.is_some() {
            continue;
        }
        let reset_compact = match resolve_bucket_reset(bucket, snapshot_ts, now_unix_secs) {
            BucketReset::Future { remaining_secs, .. } => {
                Some(format_duration_compact(remaining_secs))
            }
            BucketReset::Expired | BucketReset::None => None,
        };
        credits.push(CreditView {
            key: key.clone(),
            label: format_credit_label(key),
            remaining_amount: amount,
            reset_compact,
            severity: classify_credit_severity(amount),
        });
    }
    credits
}

/// Resolves the primary credit view from a quota map, preferring `ai_credits` /
/// `google_one_ai`, then the lowest remaining credit balance.
pub(crate) fn resolve_primary_credit_from_map(
    quota: &BTreeMap<String, QuotaBucket>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Option<CreditView> {
    let credits = resolve_credit_views(quota, snapshot_ts, now_unix_secs);
    credits
        .iter()
        .find(|c| is_primary_ai_credits_key(&c.key))
        .cloned()
        .or_else(|| credits.into_iter().min_by_key(|c| c.remaining_amount))
}

fn title_case_words(words: &[String]) -> String {
    words
        .iter()
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify_pool_kind(desc: &BucketDescriptor) -> (QuotaPoolKind, String) {
    if desc.is_3p {
        let name = if desc.qualifiers.is_empty() {
            "Claude/3P".to_string()
        } else {
            title_case_words(&desc.qualifiers)
        };
        return (QuotaPoolKind::ThirdParty, name);
    }
    if !desc.qualifiers.is_empty() {
        return (
            QuotaPoolKind::ProviderQualified,
            title_case_words(&desc.qualifiers),
        );
    }
    if let Some(provider) = desc.provider.as_ref().filter(|p| p.as_str() != "other") {
        return (
            QuotaPoolKind::ProviderBase,
            title_case_words(std::slice::from_ref(provider)),
        );
    }
    (QuotaPoolKind::Other, "Other".to_string())
}

fn update_tightest_view(slot: &mut Option<QuotaWindowView>, view: QuotaWindowView) {
    let replace = match slot {
        None => true,
        Some(cur) => is_tighter_view(&view, cur),
    };
    if replace {
        *slot = Some(view);
    }
}

type PoolBucketsMap =
    BTreeMap<(QuotaPoolKind, String), (Option<QuotaWindowView>, Option<QuotaWindowView>)>;

/// Summarizes a [`QuotaSnapshot`] using its authoritative `updated_at` timestamp for
/// relative countdown aging and its sample ring buffers for burn-rate projections.
pub(crate) fn summarize_quota_snapshot(snap: &QuotaSnapshot, now_unix_secs: u64) -> QuotaSummary {
    summarize_quota_pools_with_history(
        &snap.quota,
        Some(&snap.history),
        snap.updated_at,
        now_unix_secs,
    )
}

/// Groups all active quota pools and credit buckets while enriching windowed views with
/// historical burn-rate and depletion ETA projections when `history` is provided.
pub(crate) fn summarize_quota_pools_with_history(
    quota: &BTreeMap<String, QuotaBucket>,
    history: Option<&BTreeMap<String, BucketHistory>>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> QuotaSummary {
    let mut grouped: PoolBucketsMap = BTreeMap::new();

    for (key, bucket) in quota {
        if bucket.disabled == Some(true) {
            continue;
        }
        let Some(desc) = parse_bucket_descriptor(key) else {
            continue;
        };
        let bucket_hist = history.and_then(|h| h.get(key));
        let Some(view) = build_quota_view(&desc, bucket, bucket_hist, snapshot_ts, now_unix_secs)
        else {
            continue;
        };
        let pool_key = classify_pool_kind(&desc);
        let entry = grouped.entry(pool_key).or_insert((None, None));
        if desc.window_secs < SECS_PER_DAY {
            update_tightest_view(&mut entry.0, view);
        } else {
            update_tightest_view(&mut entry.1, view);
        }
    }

    let pools = grouped
        .into_iter()
        .map(
            |((kind, name), (short_window, long_window))| QuotaPoolSummary {
                kind,
                name,
                short_window,
                long_window,
            },
        )
        .collect();

    let credits = resolve_credit_views(quota, snapshot_ts, now_unix_secs);
    QuotaSummary { pools, credits }
}

/// Resolves both the active short-window (`< 24h`) and multi-day (`>= 24h`) quota buckets
/// against an explicit `quota` map, `snapshot_ts`, and optional sample `history`.
pub(crate) fn resolve_quota_views_for_model(
    model_quota_id: Option<&str>,
    model_display_name: Option<&str>,
    quota: &BTreeMap<String, QuotaBucket>,
    history: Option<&BTreeMap<String, BucketHistory>>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> (Option<QuotaWindowView>, Option<QuotaWindowView>) {
    let model_tokens = collect_model_tokens(model_quota_id, model_display_name);
    let all_descriptors: Vec<(&String, BucketDescriptor, &QuotaBucket)> = quota
        .iter()
        .filter_map(|(key, bucket)| parse_bucket_descriptor(key).map(|desc| (key, desc, bucket)))
        .collect();
    let affinity = resolve_model_affinity(
        &model_tokens,
        all_descriptors.iter().map(|(_, desc, _)| desc),
    );

    let mut best_short: Option<Candidate> = None;
    let mut best_multi: Option<Candidate> = None;
    for (key, desc, bucket) in all_descriptors {
        if bucket.disabled == Some(true) {
            continue;
        }
        let Some(score) = score_bucket(&desc, &model_tokens, &affinity) else {
            continue;
        };
        let bucket_hist = history.and_then(|h| h.get(key));
        let Some(view) = build_quota_view(&desc, bucket, bucket_hist, snapshot_ts, now_unix_secs)
        else {
            continue;
        };
        let cand = Candidate { score, view };
        if desc.window_secs < SECS_PER_DAY {
            update_best_candidate(&mut best_short, cand);
        } else {
            update_best_candidate(&mut best_multi, cand);
        }
    }

    (best_short.map(|c| c.view), best_multi.map(|c| c.view))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hyphen_and_space_numeric_window_labels_without_leaking_qualifiers() {
        let d_hyphen = parse_bucket_descriptor("gemini-5-hour").unwrap();
        assert_eq!(d_hyphen.window_secs, 5 * SECS_PER_HOUR);
        assert_eq!(d_hyphen.win_short, "5h");
        assert_eq!(d_hyphen.provider.as_deref(), Some("gemini"));
        assert_eq!(d_hyphen.qualifiers, Vec::<String>::new());

        let d_space = parse_bucket_descriptor("gemini 5 hour").unwrap();
        assert_eq!(d_space.window_secs, 5 * SECS_PER_HOUR);
        assert_eq!(d_space.win_short, "5h");
        assert_eq!(d_space.qualifiers, Vec::<String>::new());

        let d_7day = parse_bucket_descriptor("gemini-7-day").unwrap();
        assert_eq!(d_7day.window_secs, 7 * SECS_PER_DAY);
        assert_eq!(d_7day.win_short, "7d");
        assert_eq!(d_7day.qualifiers, Vec::<String>::new());

        let d_24h = parse_bucket_descriptor("gemini-24-hour").unwrap();
        assert_eq!(d_24h.window_secs, 24 * SECS_PER_HOUR);
        assert_eq!(d_24h.win_short, "24h");
        assert_eq!(d_24h.qualifiers, Vec::<String>::new());

        let d_five = parse_bucket_descriptor("gemini-five-hour").unwrap();
        assert_eq!(d_five.window_secs, 5 * SECS_PER_HOUR);
        assert_eq!(d_five.win_short, "5h");
        assert_eq!(d_five.qualifiers, Vec::<String>::new());

        let d_five_space = parse_bucket_descriptor("3p five hour").unwrap();
        assert_eq!(d_five_space.window_secs, 5 * SECS_PER_HOUR);
        assert_eq!(d_five_space.win_short, "5h");
        assert!(d_five_space.is_3p);
        assert_eq!(d_five_space.qualifiers, Vec::<String>::new());
    }

    #[test]
    fn unconfigured_orchestrator_without_gemini_tokens_resolves_as_unknown_affinity() {
        let now = 1_000_000;
        let quota = BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(3_600),
                    ..Default::default()
                },
            ),
            (
                "3p-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.40),
                    reset_in_seconds: Some(3_600),
                    ..Default::default()
                },
            ),
        ]);

        let descriptors: Vec<BucketDescriptor> = quota
            .keys()
            .filter_map(|k| parse_bucket_descriptor(k))
            .collect();
        assert_eq!(
            resolve_model_affinity(
                &collect_model_tokens(Some("orchestrator"), Some("Orchestrator")),
                &descriptors
            ),
            ModelAffinity::Unknown
        );

        let view = resolve_quota_views_for_model(
            Some("orchestrator"),
            Some("Orchestrator"),
            &quota,
            None,
            now,
            now,
        )
        .0
        .expect("expected active 5h quota view");
        assert_eq!(view.label, "5h", "expected generic 5h label");
        assert!(
            matches!(
                view.capacity,
                QuotaCapacity::Percent { remaining_pct, .. }
                    if (remaining_pct - 90.0).abs() < 1e-6
            ),
            "expected 90% remaining capacity, got {:?}",
            view.capacity
        );
    }

    #[test]
    fn quota_severity_and_primary_ai_credits_identity_are_canonical() {
        let ok_view = QuotaWindowView {
            label: "5h".to_string(),
            capacity: QuotaCapacity::Percent {
                remaining_pct: 60.0,
                pace_behind: false,
                burn: BurnProjection::default(),
                will_exhaust_before_reset: false,
            },
            reset_compact: Some("3h".to_string()),
        };
        let warn_low = QuotaWindowView {
            label: "5h".to_string(),
            capacity: QuotaCapacity::Percent {
                remaining_pct: 25.0,
                pace_behind: false,
                burn: BurnProjection::default(),
                will_exhaust_before_reset: false,
            },
            reset_compact: Some("3h".to_string()),
        };
        let exhausting = QuotaWindowView {
            label: "5h".to_string(),
            capacity: QuotaCapacity::Percent {
                remaining_pct: 55.0,
                pace_behind: true,
                burn: BurnProjection::default(),
                will_exhaust_before_reset: true,
            },
            reset_compact: Some("4h".to_string()),
        };
        let crit_pct = QuotaWindowView {
            label: "5h".to_string(),
            capacity: QuotaCapacity::Percent {
                remaining_pct: 10.0,
                pace_behind: false,
                burn: BurnProjection::default(),
                will_exhaust_before_reset: false,
            },
            reset_compact: Some("1h".to_string()),
        };
        let cred_low = QuotaWindowView {
            label: "1h".to_string(),
            capacity: QuotaCapacity::Credits(20),
            reset_compact: None,
        };
        let cred_crit = QuotaWindowView {
            label: "1h".to_string(),
            capacity: QuotaCapacity::Credits(0),
            reset_compact: None,
        };

        assert_eq!(
            ok_view.severity(),
            QuotaSeverity::Ok,
            "60% on-pace should be Ok"
        );
        assert_eq!(
            warn_low.severity(),
            QuotaSeverity::Warn,
            "25% should be Warn"
        );
        assert_eq!(
            exhausting.severity(),
            QuotaSeverity::Exhausting,
            "exhausting bucket >10% should be Exhausting"
        );
        assert_eq!(
            crit_pct.severity(),
            QuotaSeverity::Critical,
            "<=10% should be Critical"
        );
        assert_eq!(
            cred_low.severity(),
            QuotaSeverity::Warn,
            "credits 1..=50 should be Warn"
        );
        assert_eq!(
            cred_crit.severity(),
            QuotaSeverity::Critical,
            "credits <=0 should be Critical"
        );

        assert!(
            is_primary_ai_credits_key("google_one_ai"),
            "google_one_ai must match"
        );
        assert!(
            is_primary_ai_credits_key("GOOGLE_ONE_AI"),
            "uppercase GOOGLE_ONE_AI must match"
        );
        assert!(
            is_primary_ai_credits_key("ai_credits"),
            "ai_credits must match"
        );
        assert!(
            !is_primary_ai_credits_key("org_prepaid_credits"),
            "org prepaid must not match primary google_one_ai"
        );
    }
}
