//! Dynamic quota pacing, burn-rate projection, credit classification, and multi-pool summaries.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::{
    canonicalize_bucket, is_primary_ai_credits_key, resolve_bucket_reset, BucketHistory,
    BucketReset, CanonicalBucketCapacity, QuotaBucket, QuotaSnapshot,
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

/// Each quota window reports either a count or a percentage with pacing data.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QuotaCapacity {
    /// Discrete remaining credit balance.
    Credits {
        /// Remaining credit count, including an explicit zero.
        remaining_amount: i64,
    },
    /// Percentage of quota remaining and its depletion forecast.
    Percent {
        /// Remaining quota percentage (`0.0..=100.0`).
        remaining_pct: f64,
        /// True when quota trails remaining time by more than 15 percentage points.
        #[serde(default)]
        pace_behind: bool,
        /// Observed consumption in percentage points per hour.
        #[serde(skip_serializing_if = "Option::is_none")]
        burn_rate_pct_per_hr: Option<f64>,
        /// Projected seconds until depletion at the observed burn rate.
        #[serde(skip_serializing_if = "Option::is_none")]
        eta_secs: Option<i64>,
        /// Whether depletion is expected before reset, falling back to linear pacing.
        #[serde(default)]
        will_exhaust_before_reset: bool,
    },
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

/// A quota window shared by the statusline, doctor and usage reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindowView {
    /// Dynamic bucket label (e.g. `"5h"`, `"3p 5h"` or `"7d"`).
    pub label: String,
    /// Canonical window token (`"5h"`, `"7d"`, `"1d"`, `"mo"`, etc.) preserved for grouped pool displays.
    #[serde(skip)]
    pub(crate) window_short: Option<String>,
    /// Exactly one remaining balance, flattened in `stats --json`.
    #[serde(flatten)]
    pub capacity: QuotaCapacity,
    /// Compact countdown until reset (e.g. `"3h10m"`), if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_compact: Option<String>,
}

impl QuotaWindowView {
    pub(crate) fn format_remaining(&self) -> String {
        match self.capacity {
            QuotaCapacity::Credits { remaining_amount } => remaining_amount.to_string(),
            QuotaCapacity::Percent { remaining_pct, .. } => format_quota_pct(remaining_pct),
        }
    }

    pub(crate) fn pool_display_label<'a>(
        &'a self,
        pool_name: &str,
        is_long_window: bool,
    ) -> &'a str {
        if let Some(short) = self.window_short.as_deref().filter(|s| !s.is_empty()) {
            return short;
        }
        if self.label.eq_ignore_ascii_case(pool_name) {
            if is_long_window {
                "7d"
            } else {
                "5h"
            }
        } else if pool_name.eq_ignore_ascii_case("Claude/3P") {
            self.label.strip_prefix("3p ").unwrap_or(&self.label)
        } else if let Some(rest) = self
            .label
            .get(..pool_name.len())
            .filter(|p| p.eq_ignore_ascii_case(pool_name))
            .and_then(|_| self.label[pool_name.len()..].strip_prefix(' '))
            .filter(|r| !r.is_empty())
        {
            rest
        } else {
            self.label.as_str()
        }
    }

    pub(crate) fn format_pool_brief(
        &self,
        pool_name: &str,
        is_long_window: bool,
        include_exhaustion: bool,
    ) -> String {
        let mut out = format!(
            "{} {}",
            self.pool_display_label(pool_name, is_long_window),
            self.format_remaining()
        );
        if let Some(ref reset) = self.reset_compact {
            let _ = write!(out, " ({reset})");
        }
        if include_exhaustion && self.show_exhaustion_warning() {
            out.push_str(" !");
        }
        out
    }

    pub(crate) fn has_remaining_capacity(&self) -> bool {
        match self.capacity {
            QuotaCapacity::Percent { remaining_pct, .. } => remaining_pct > 0.0,
            QuotaCapacity::Credits { remaining_amount } => remaining_amount > 0,
        }
    }

    pub(crate) fn show_exhaustion_warning(&self) -> bool {
        matches!(self.capacity, QuotaCapacity::Percent {
            remaining_pct, will_exhaust_before_reset: true, ..
        } if remaining_pct > 0.0)
    }

    pub(crate) fn severity(&self) -> QuotaSeverity {
        match self.capacity {
            QuotaCapacity::Credits { remaining_amount } => {
                match classify_credit_severity(remaining_amount) {
                    CreditSeverity::Critical => QuotaSeverity::Critical,
                    CreditSeverity::Low => QuotaSeverity::Warn,
                    CreditSeverity::Ok => QuotaSeverity::Ok,
                }
            }
            QuotaCapacity::Percent {
                remaining_pct,
                pace_behind,
                will_exhaust_before_reset,
                ..
            } => {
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
        }
    }
}

/// Warning band for discrete AI / prompt / flow credit balances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditSeverity {
    /// Balance is comfortably above the low-credit warning threshold (`> 50`).
    #[default]
    Ok,
    /// Balance is in the low-credit warning band (`1..=50`).
    Low,
    /// Balance is exhausted (`<= 0`).
    Critical,
}

/// Resolved view for a non-windowed credit bucket (`ai_credits`, `prompt_credits`, `flow_credits`, `google_one_ai`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditView {
    /// Original quota map key.
    pub key: String,
    /// Human-readable credit label.
    pub label: String,
    /// Remaining credit units (may be `<= 0`).
    pub remaining_amount: i64,
    /// Compact countdown until reset, if present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_compact: Option<String>,
    /// Warning severity (`"ok"`, `"low"`, or `"critical"`).
    pub severity: CreditSeverity,
}

/// Sort base pools before qualified and third-party pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum QuotaPoolKind {
    ProviderBase,
    ProviderQualified,
    ThirdParty,
    Other,
}

/// Grouped short-window and multi-day quota views for a single model pool.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaPoolSummary {
    /// Display name of the pool.
    pub name: String,
    /// Short-window (`< 24h`) bucket, if active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub short_window: Option<QuotaWindowView>,
    /// Multi-day (`>= 24h`) bucket, if active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub long_window: Option<QuotaWindowView>,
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
pub(crate) struct BucketDescriptor {
    pub(crate) window_secs: u64,
    pub(crate) win_short: String,
    pub(crate) is_3p: bool,
    pub(crate) provider: Option<String>,
    pub(crate) qualifiers: Vec<String>,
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

fn scale_window(n: u64, unit_secs: u64, suffix: char) -> Option<(u64, String)> {
    (n > 0)
        .then(|| {
            n.checked_mul(unit_secs)
                .map(|s| (s, format!("{n}{suffix}")))
        })
        .flatten()
}

pub(crate) fn parse_window_token(token: &str) -> Option<(u64, String)> {
    match token {
        "hourly" | "hour" => return Some((SECS_PER_HOUR, "1h".into())),
        "daily" | "day" => return Some((SECS_PER_DAY, "1d".into())),
        "weekly" | "week" => return Some((SECS_PER_WEEK, "7d".into())),
        "monthly" | "month" => return Some((SECS_PER_MONTH, "mo".into())),
        _ => {}
    }
    for (suffix, unit_secs) in [('h', SECS_PER_HOUR), ('d', SECS_PER_DAY)] {
        if let Some(n) = token.strip_suffix(suffix).and_then(|s| s.parse().ok()) {
            return scale_window(n, unit_secs, suffix);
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
            Some(5)
        } else {
            num_tok.parse().ok()
        };
        let unit = match unit_tok.as_str() {
            "h" | "hr" | "hrs" | "hour" | "hours" => Some((SECS_PER_HOUR, 'h')),
            "d" | "day" | "days" => Some((SECS_PER_DAY, 'd')),
            _ => None,
        };
        if let Some((secs, short)) = count
            .zip(unit)
            .and_then(|(n, (u, s))| scale_window(n, u, s))
        {
            return Some((secs, short, 2));
        }
    }
    parse_window_token(tokens.get(idx)?).map(|(secs, short)| (secs, short, 1))
}

pub(crate) fn parse_bucket_descriptor(key: &str) -> Option<BucketDescriptor> {
    let (mut window_info, mut is_3p, mut rest) = (None, false, Vec::new());
    let tokens = tokenize_alnum_lower(key);
    let mut i = 0;
    while i < tokens.len() {
        if let Some((secs, short, consumed)) = parse_window_tokens_at(&tokens, i) {
            window_info.get_or_insert((secs, short));
            i += consumed;
            continue;
        }
        let tok = &tokens[i];
        if tok == "3p" {
            is_3p = true;
        } else if !STRUCTURAL_NOISE_TOKENS.contains(&tok.as_str()) {
            rest.push(tok.clone());
        }
        i += 1;
    }
    let (window_secs, win_short) = window_info?;
    let (provider, qualifiers) = if is_3p {
        (None, rest)
    } else {
        let mut it = rest.into_iter();
        (it.next(), it.collect())
    };
    Some(BucketDescriptor {
        window_secs,
        win_short,
        is_3p,
        provider,
        qualifiers,
    })
}

pub(super) fn is_short_window_key(key: &str) -> bool {
    parse_bucket_descriptor(key).is_some_and(|d| d.window_secs < SECS_PER_DAY)
}

fn synthesize_label(desc: &BucketDescriptor) -> String {
    if desc.is_3p {
        format!("3p {}", desc.win_short)
    } else if !desc.qualifiers.is_empty() {
        let joined = desc.qualifiers.join(" ");
        if desc.window_secs >= SECS_PER_DAY {
            joined
        } else {
            format!("{joined} {}", desc.win_short)
        }
    } else {
        desc.win_short.clone()
    }
}

fn collect_model_tokens(quota_id: Option<&str>, display_name: Option<&str>) -> BTreeSet<String> {
    let mut tokens: BTreeSet<String> = [quota_id, display_name]
        .into_iter()
        .flatten()
        .flat_map(tokenize_alnum_lower)
        .collect();
    tokens.remove("orchestrator");
    tokens.remove("coordinator");
    tokens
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
            // Suppress rolling `now + window_secs` countdowns on untouched 100% buckets.
            let rem_secs = canon.remaining_reset_secs.filter(|&s| {
                !(frac >= UNTOUCHED_FULL_FRAC_MIN
                    && s.abs_diff(desc.window_secs) <= UNTOUCHED_WINDOW_TOLERANCE_SECS)
            });
            let pace_behind = rem_secs
                .filter(|&s| s <= desc.window_secs)
                .is_some_and(|s| {
                    ((s as f64) * 100.0 / (desc.window_secs as f64) - remaining_pct)
                        > PACE_BEHIND_DELTA_PCT
                });
            // Only project short-horizon 16x60s burn-rate ETA on short (< 24h) windows.
            let burn = (desc.window_secs < SECS_PER_DAY)
                .then_some(bucket_history)
                .flatten()
                .map_or_default(|h| h.project_depletion(remaining_pct, rem_secs));
            let will_exhaust_before_reset = burn.will_exhaust_before_reset.unwrap_or(pace_behind);
            (
                QuotaCapacity::Percent {
                    remaining_pct,
                    pace_behind,
                    burn_rate_pct_per_hr: burn.burn_rate_pct_per_hr,
                    eta_secs: burn.eta_secs,
                    will_exhaust_before_reset,
                },
                rem_secs,
            )
        }
        CanonicalBucketCapacity::Amount(amt) => (
            QuotaCapacity::Credits {
                remaining_amount: amt,
            },
            canon.remaining_reset_secs,
        ),
    };
    Some(QuotaWindowView {
        label: synthesize_label(desc),
        window_short: Some(desc.win_short.clone()),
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

/// Compact bucket-to-model affinity score `(tier_rank, matched_qualifiers, -unmatched_qualifiers)`.
/// Higher `tier_rank` wins: 0=3p mismatch, 1=3p fallback, 2=unrelated 1p, 3=no-model qualified,
/// 4=1p partial qualifier, 5=generic 1p / 3p partial, 6=exact provider/3p, 7=exact qualified.
type AffinityScore = (u8, usize, isize);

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

    let rank = match (desc.is_3p, affinity) {
        // Known 1p models never cross-match 3p pools when their 1p buckets are disabled.
        (true, ModelAffinity::KnownProvider(_)) => return None,
        (true, ModelAffinity::ThirdParty) if unmatched_q == 0 && matched_q > 0 => 7,
        (true, ModelAffinity::ThirdParty) if unmatched_q == 0 => 6,
        (true, ModelAffinity::ThirdParty) => 5,
        (true, ModelAffinity::Unknown) => u8::from(unmatched_q == 0),
        (false, ModelAffinity::KnownProvider(providers)) => {
            let prov = desc
                .provider
                .as_ref()
                .is_some_and(|p| providers.contains(p));
            if prov && unmatched_q == 0 && matched_q > 0 {
                7
            } else if unmatched_q == 0 && (prov || matched_q > 0) {
                6
            } else if prov {
                4
            } else {
                2
            }
        }
        // Third-party models never cross-match known 1p provider pools when 3p buckets are absent/disabled.
        (false, ModelAffinity::ThirdParty) if desc.provider.is_some() => return None,
        (false, ModelAffinity::ThirdParty) => 2,
        (false, ModelAffinity::Unknown) if unmatched_q == 0 => 5,
        (false, ModelAffinity::Unknown) => 3,
    };
    Some((rank, matched_q, -(unmatched_q as isize)))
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
        (QuotaCapacity::Percent { .. }, QuotaCapacity::Credits { .. }) => true,
        (QuotaCapacity::Credits { .. }, QuotaCapacity::Percent { .. }) => false,
        (
            QuotaCapacity::Credits {
                remaining_amount: a,
            },
            QuotaCapacity::Credits {
                remaining_amount: b,
            },
        ) => a < b,
    }
}

type WindowSlotPair<S> = (Option<(S, QuotaWindowView)>, Option<(S, QuotaWindowView)>);

fn update_window_slot<S: Ord>(
    pair: &mut WindowSlotPair<S>,
    window_secs: u64,
    score: S,
    view: QuotaWindowView,
) {
    let slot = if window_secs < SECS_PER_DAY {
        &mut pair.0
    } else {
        &mut pair.1
    };
    let replace = slot.as_ref().is_none_or(|(cur_score, cur_view)| {
        score > *cur_score || (score == *cur_score && is_tighter_view(&view, cur_view))
    });
    if replace {
        *slot = Some((score, view));
    }
}

fn format_credit_label(tokens: &[String]) -> String {
    match tokens
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["google", "one", "ai"] | ["ai", "credits" | "credit"] => "AI credits".into(),
        ["prompt", "credits" | "credit"] => "Prompt credits".into(),
        ["flow", "credits" | "credit"] => "Flow credits".into(),
        [] => "Credits".into(),
        _ => tokens.join(" "),
    }
}

/// Extracts all active non-windowed credit buckets (`ai_credits`, `prompt_credits`,
/// `flow_credits`, `google_one_ai`, org prepaid credits, and other amount-only credit entries).
pub(crate) fn resolve_credit_views(
    quota: &BTreeMap<String, QuotaBucket>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> impl Iterator<Item = CreditView> + '_ {
    quota.iter().filter_map(move |(key, bucket)| {
        let amount = bucket.enabled_amount()?;
        if parse_bucket_descriptor(key).is_some() {
            return None;
        }
        let tokens = tokenize_alnum_lower(key);
        let known_credit_key = tokens
            .iter()
            .any(|t| matches!(t.as_str(), "credit" | "credits" | "prepaid"))
            || is_primary_ai_credits_key(key);
        if !known_credit_key && bucket.remaining_fraction.is_some() {
            return None;
        }
        let reset_compact = match resolve_bucket_reset(bucket, snapshot_ts, now_unix_secs) {
            BucketReset::Future { remaining_secs, .. } => {
                Some(format_duration_compact(remaining_secs))
            }
            BucketReset::Expired => return None,
            BucketReset::None => None,
        };
        Some(CreditView {
            key: key.clone(),
            label: format_credit_label(&tokens),
            remaining_amount: amount,
            reset_compact,
            severity: classify_credit_severity(amount),
        })
    })
}

/// Resolves the primary credit view from a quota map, preferring `ai_credits` /
/// `google_one_ai`, then the lowest remaining credit balance.
pub(crate) fn resolve_primary_credit_from_map(
    quota: &BTreeMap<String, QuotaBucket>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Option<CreditView> {
    // None sorts before any fallback amount, including negative balances.
    resolve_credit_views(quota, snapshot_ts, now_unix_secs)
        .min_by_key(|c| (!is_primary_ai_credits_key(&c.key)).then_some(c.remaining_amount))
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
            "Claude/3P".into()
        } else {
            title_case_words(&desc.qualifiers)
        };
        (QuotaPoolKind::ThirdParty, name)
    } else if !desc.qualifiers.is_empty() {
        (
            QuotaPoolKind::ProviderQualified,
            title_case_words(&desc.qualifiers),
        )
    } else if let Some(provider) = desc.provider.as_ref().filter(|p| p.as_str() != "other") {
        (
            QuotaPoolKind::ProviderBase,
            title_case_words(std::slice::from_ref(provider)),
        )
    } else {
        (QuotaPoolKind::Other, "Other".into())
    }
}

fn for_each_active_window<'a>(
    descriptors: impl IntoIterator<Item = (&'a String, BucketDescriptor, &'a QuotaBucket)>,
    history: Option<&BTreeMap<String, BucketHistory>>,
    snapshot_ts: u64,
    now_unix_secs: u64,
    mut on_view: impl FnMut(BucketDescriptor, QuotaWindowView),
) {
    for (key, desc, bucket) in descriptors {
        if let Some(view) = build_quota_view(
            &desc,
            bucket,
            history.and_then(|h| h.get(key)),
            snapshot_ts,
            now_unix_secs,
        ) {
            on_view(desc, view);
        }
    }
}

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
    let mut grouped: BTreeMap<(QuotaPoolKind, String), WindowSlotPair<()>> = BTreeMap::new();
    let descs = quota
        .iter()
        .filter_map(|(k, b)| parse_bucket_descriptor(k).map(|d| (k, d, b)));
    for_each_active_window(descs, history, snapshot_ts, now_unix_secs, |desc, view| {
        let entry = grouped.entry(classify_pool_kind(&desc)).or_default();
        update_window_slot(entry, desc.window_secs, (), view);
    });

    let pools = grouped
        .into_iter()
        .map(|((_, name), (short_w, long_w))| QuotaPoolSummary {
            name,
            short_window: short_w.map(|((), v)| v),
            long_window: long_w.map(|((), v)| v),
        })
        .collect();
    QuotaSummary {
        pools,
        credits: resolve_credit_views(quota, snapshot_ts, now_unix_secs).collect(),
    }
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
    let all_descriptors: Vec<_> = quota
        .iter()
        .filter_map(|(k, b)| parse_bucket_descriptor(k).map(|d| (k, d, b)))
        .collect();
    let affinity = resolve_model_affinity(
        &model_tokens,
        all_descriptors.iter().map(|(_, desc, _)| desc),
    );

    let mut best: WindowSlotPair<AffinityScore> = (None, None);
    for_each_active_window(
        all_descriptors,
        history,
        snapshot_ts,
        now_unix_secs,
        |desc, view| {
            if let Some(score) = score_bucket(&desc, &model_tokens, &affinity) {
                update_window_slot(&mut best, desc.window_secs, score, view);
            }
        },
    );
    (best.0.map(|(_, v)| v), best.1.map(|(_, v)| v))
}

#[cfg(test)]
pub(crate) fn test_bucket_pct(frac: f64, reset_secs: i64) -> QuotaBucket {
    QuotaBucket {
        remaining_fraction: Some(frac),
        reset_in_seconds: Some(reset_secs),
        ..Default::default()
    }
}

#[cfg(test)]
pub(crate) fn test_bucket_credits(amt: i64, reset_secs: Option<i64>) -> QuotaBucket {
    QuotaBucket {
        remaining_amount: Some(amt),
        reset_in_seconds: reset_secs,
        ..Default::default()
    }
}

#[cfg(test)]
pub(crate) fn test_quota_map<const N: usize>(
    entries: [(&str, QuotaBucket); N],
) -> BTreeMap<String, QuotaBucket> {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket_rfc(frac: f64, rfc: &str) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(frac),
            reset_time: Some(rfc.to_string()),
            ..Default::default()
        }
    }

    fn bucket_disabled(frac: f64, reset_secs: i64) -> QuotaBucket {
        QuotaBucket {
            disabled: Some(true),
            ..test_bucket_pct(frac, reset_secs)
        }
    }

    fn check_desc(raw: &str, secs: u64, short: &str, prov: Option<&str>, is_3p: bool) {
        let d = parse_bucket_descriptor(raw).unwrap();
        assert_eq!(
            (
                d.window_secs,
                d.win_short.as_str(),
                d.provider.as_deref(),
                d.is_3p
            ),
            (secs, short, prov, is_3p),
            "{raw}"
        );
        assert!(d.qualifiers.is_empty(), "qualifiers for {raw}");
    }

    fn pct_view(remaining_pct: f64, exhausting: bool, reset: &str) -> QuotaWindowView {
        QuotaWindowView {
            label: "5h".to_string(),
            window_short: Some("5h".to_string()),
            capacity: QuotaCapacity::Percent {
                remaining_pct,
                pace_behind: exhausting,
                burn_rate_pct_per_hr: None,
                eta_secs: None,
                will_exhaust_before_reset: exhausting,
            },
            reset_compact: Some(reset.to_string()),
        }
    }

    fn cred_view(amount: i64) -> QuotaWindowView {
        QuotaWindowView {
            label: "1h".to_string(),
            window_short: Some("1h".to_string()),
            capacity: QuotaCapacity::Credits {
                remaining_amount: amount,
            },
            reset_compact: None,
        }
    }

    fn resolve(
        id: Option<&str>,
        display: Option<&str>,
        quota: &BTreeMap<String, QuotaBucket>,
        now: u64,
    ) -> (Option<QuotaWindowView>, Option<QuotaWindowView>) {
        resolve_quota_views_for_model(id, display, quota, None, now, now)
    }

    fn pace_behind_of(view: &QuotaWindowView) -> bool {
        matches!(
            view.capacity,
            QuotaCapacity::Percent {
                pace_behind: true,
                ..
            }
        )
    }

    fn assert_label_pct(view: &QuotaWindowView, label: &str, pct: f64) {
        assert_eq!(view.label, label);
        let QuotaCapacity::Percent { remaining_pct, .. } = view.capacity else {
            panic!("expected Percent capacity, got {:?}", view.capacity);
        };
        assert!((remaining_pct - pct).abs() < 1e-6);
    }

    #[test]
    fn parses_numeric_spelled_and_monthly_window_labels_without_leaking_qualifiers() {
        check_desc(
            "gemini-5-hour",
            5 * SECS_PER_HOUR,
            "5h",
            Some("gemini"),
            false,
        );
        check_desc(
            "gemini 5 hour",
            5 * SECS_PER_HOUR,
            "5h",
            Some("gemini"),
            false,
        );
        check_desc(
            "gemini-7-day",
            7 * SECS_PER_DAY,
            "7d",
            Some("gemini"),
            false,
        );
        check_desc(
            "gemini-24-hour",
            24 * SECS_PER_HOUR,
            "24h",
            Some("gemini"),
            false,
        );
        check_desc(
            "gemini-five-hour",
            5 * SECS_PER_HOUR,
            "5h",
            Some("gemini"),
            false,
        );
        check_desc("3p five hour", 5 * SECS_PER_HOUR, "5h", None, true);
        check_desc("acme-monthly", 30 * SECS_PER_DAY, "mo", Some("acme"), false);
        check_desc("3p-month", 30 * SECS_PER_DAY, "mo", None, true);
    }

    #[test]
    fn unconfigured_orchestrator_without_gemini_tokens_resolves_as_unknown_affinity() {
        let now = 1_000_000;
        let quota = test_quota_map([
            ("gemini-5h", test_bucket_pct(0.90, 3_600)),
            ("3p-5h", test_bucket_pct(0.40, 3_600)),
        ]);

        let descs: Vec<_> = quota
            .keys()
            .filter_map(|k| parse_bucket_descriptor(k))
            .collect();
        let tokens = collect_model_tokens(Some("orchestrator"), Some("Orchestrator"));
        assert_eq!(
            resolve_model_affinity(&tokens, &descs),
            ModelAffinity::Unknown
        );

        let view = resolve(Some("orchestrator"), Some("Orchestrator"), &quota, now)
            .0
            .expect("active 5h quota view");
        assert_label_pct(&view, "5h", 90.0);
    }

    #[test]
    fn quota_severity_pct_formatting_and_primary_ai_credits_identity_are_canonical() {
        assert_eq!(pct_view(60.0, false, "3h").severity(), QuotaSeverity::Ok);
        assert_eq!(pct_view(25.0, false, "3h").severity(), QuotaSeverity::Warn);
        assert_eq!(
            pct_view(55.0, true, "4h").severity(),
            QuotaSeverity::Exhausting
        );
        assert_eq!(
            pct_view(10.0, false, "1h").severity(),
            QuotaSeverity::Critical
        );
        assert_eq!(cred_view(20).severity(), QuotaSeverity::Warn);
        assert_eq!(cred_view(0).severity(), QuotaSeverity::Critical);

        assert_eq!(format_quota_pct(0.0), "0%");
        assert_eq!(format_quota_pct(0.05), "<0.1%");
        assert_eq!(format_quota_pct(0.1), "0.1%");
        assert_eq!(format_quota_pct(0.44), "0.4%");
        assert_eq!(format_quota_pct(93.78), "94%");

        assert!(is_primary_ai_credits_key("google_one_ai"));
        assert!(is_primary_ai_credits_key("GOOGLE_ONE_AI"));
        assert!(is_primary_ai_credits_key("ai_credits"));
        assert!(!is_primary_ai_credits_key("org_prepaid_credits"));
    }

    #[test]
    fn expired_negative_or_zero_reset_emits_no_timer_and_disabled_is_ignored() {
        let now = 1_795_003_200;
        let quota = test_quota_map([
            (
                "acme-expired-5h",
                QuotaBucket {
                    reset_in_seconds: Some(0),
                    ..bucket_rfc(0.05, "2026-11-18T12:00:00Z")
                },
            ),
            (
                "acme-5h",
                QuotaBucket {
                    reset_in_seconds: Some(-12),
                    ..bucket_rfc(0.10, "1970-01-01T00:00:00Z")
                },
            ),
            ("acme-weekly", test_bucket_pct(0.10, 0)),
            ("acme-disabled-5h", bucket_disabled(0.01, 600)),
        ]);

        let (q5, qw) = resolve(None, None, &quota, now);
        let (q5, qw) = (q5.unwrap(), qw.unwrap());
        assert_label_pct(&q5, "5h", 10.0);
        assert_eq!(
            (q5.reset_compact.as_deref(), pace_behind_of(&q5)),
            (None, false)
        );
        assert_eq!(
            (qw.reset_compact.as_deref(), pace_behind_of(&qw)),
            (None, false)
        );

        let expired_only = test_quota_map([("acme-5h", bucket_rfc(0.42, "2026-11-18T12:00:00Z"))]);
        assert_eq!(resolve(None, None, &expired_only, now).0, None);
    }

    #[test]
    fn token_affinity_routes_qualifiers_3p_tightest_bucket_and_credits() {
        let base_quota = test_quota_map([
            ("acme-5h", test_bucket_pct(0.40, 14_400)), // 80% time left vs 40% quota -> pace_behind
            ("acme-weekly", test_bucket_pct(0.70, 86_400)),
            ("acme-tier1-wtu-weekly", test_bucket_pct(0.60, 86_400)),
            ("3p-5h", test_bucket_pct(0.004, 1_800)),
            ("3p-weekly", test_bucket_pct(0.50, 172_800)),
        ]);

        let (q5, qw) = resolve(Some("acme-4-base"), Some("Acme 4 Base"), &base_quota, 0);
        let (q5, qw) = (q5.unwrap(), qw.unwrap());
        assert_label_pct(&q5, "5h", 40.0);
        assert!(pace_behind_of(&q5));
        assert_eq!(qw.label, "7d");

        assert_eq!(
            resolve(None, Some("Orchestrator (Tier1)"), &base_quota, 0)
                .1
                .unwrap()
                .label,
            "tier1"
        );

        let (g5, gw) = resolve(Some("deepseek-r1"), Some("DeepSeek R1"), &base_quota, 0);
        let g5 = g5.unwrap();
        assert_eq!(
            (g5.label.as_str(), g5.format_remaining().as_str()),
            ("3p 5h", "0.4%")
        );
        assert_eq!(gw.unwrap().label, "3p 7d");

        // Tightest matching bucket without cross-binding between 1p and 3p.
        let tight = test_quota_map([
            ("acme-fast-5h", test_bucket_pct(0.65, 7_200)),
            ("acme-pro-5h", test_bucket_pct(0.12, 3_600)),
            ("3p-vendor-5h", test_bucket_pct(0.01, 900)),
            ("3p-alpha-weekly", test_bucket_pct(0.22, 86_400)),
            ("3p-beta-weekly", test_bucket_pct(0.55, 86_400)),
            ("acme-base-weekly", test_bucket_pct(0.02, 86_400)),
        ]);
        assert_label_pct(
            &resolve(Some("acme-4-other"), None, &tight, 0).0.unwrap(),
            "pro 5h",
            12.0,
        );
        assert_label_pct(
            &resolve(Some("beta/model-5-5"), None, &tight, 0).1.unwrap(),
            "3p 7d",
            55.0,
        );

        // Custom 1h credit-only and 24h buckets work dynamically.
        let custom = test_quota_map([
            ("acme-hourly", test_bucket_credits(450, Some(1_200))),
            ("acme-24h", test_bucket_pct(0.62, 43_200)),
        ]);
        let (c_short, c_long) = resolve(Some("acme-pro"), None, &custom, 0);
        let c_short = c_short.unwrap();
        assert_eq!(
            (c_short.label.as_str(), c_short.capacity),
            (
                "1h",
                QuotaCapacity::Credits {
                    remaining_amount: 450
                }
            )
        );
        assert_eq!(c_long.unwrap().label, "24h");

        // Orchestrator role pools: Carbon planner vs 3p executor vs neon placeholder.
        let orch = test_quota_map([
            ("gemini-5h", test_bucket_pct(0.90, 3_600)),
            ("gemini-neon-5h", test_bucket_pct(0.80, 3_600)),
            ("gemini-carbon-5h", test_bucket_pct(0.55, 3_600)),
            ("3p-5h", test_bucket_pct(0.40, 3_600)),
        ]);
        assert_label_pct(
            &resolve(None, Some("Gemini 4 Carbon"), &orch, 1_000_000)
                .0
                .unwrap(),
            "carbon 5h",
            55.0,
        );
        assert_label_pct(
            &resolve(
                Some("claude-opus-5-5"),
                Some("Claude Opus 5.5"),
                &orch,
                1_000_000,
            )
            .0
            .unwrap(),
            "3p 5h",
            40.0,
        );
        assert_label_pct(
            &resolve(
                Some("gemini-pro-orchestrator-neon"),
                Some("Orchestrator (Neon)"),
                &orch,
                1_000_000,
            )
            .0
            .unwrap(),
            "neon 5h",
            80.0,
        );
    }

    #[test]
    fn untouched_full_window_suppresses_rolling_reset_time_and_keeps_active_windows() {
        // 2026-11-18T12:00:00Z is 1_795_003_200; 5h earlier is 1_794_985_200.
        let now = 1_795_003_200 - 18_000;

        let untouched = test_quota_map([
            ("acme-5h", test_bucket_pct(1.0, 18_000)),
            ("acme-weekly", test_bucket_pct(1.0, 604_800 + 60)),
        ]);
        let (q5, qw) = resolve(Some("acme-4-base"), None, &untouched, now);
        assert_eq!(
            (q5.unwrap().reset_compact, qw.unwrap().reset_compact),
            (None, None)
        );

        // Lower -60s boundary and RFC3339 offset reset_time are also suppressed at 100%.
        let untouched_rfc = test_quota_map([
            ("acme-5h", bucket_rfc(1.0, "2026-11-18T20:00:00+08:00")),
            ("acme-weekly", test_bucket_pct(1.0, 604_800 - 60)),
        ]);
        let (q5_rfc, qw_low) = resolve(Some("acme-4-base"), None, &untouched_rfc, now);
        assert_eq!(
            (q5_rfc.unwrap().reset_compact, qw_low.unwrap().reset_compact),
            (None, None)
        );

        // Started (>60s elapsed) or consumed (99%) windows retain reset_compact.
        let started = test_quota_map([("acme-5h", test_bucket_pct(1.0, 18_000 - 120))]);
        assert_eq!(
            resolve(Some("acme-4-base"), None, &started, now)
                .0
                .unwrap()
                .reset_compact
                .as_deref(),
            Some("4h58m")
        );
        let consumed = test_quota_map([("acme-5h", test_bucket_pct(0.99, 18_000))]);
        assert_eq!(
            resolve(Some("acme-4-base"), None, &consumed, now)
                .0
                .unwrap()
                .reset_compact
                .as_deref(),
            Some("5h")
        );
    }

    #[test]
    fn disabled_first_party_buckets_never_cross_match_third_party() {
        let quota = test_quota_map([
            ("gemini-5h", bucket_disabled(0.50, 3_600)),
            ("3p-5h", test_bucket_pct(0.80, 7_200)),
            ("acme-tier1-weekly", bucket_disabled(0.60, 86_400)),
            ("3p-weekly", test_bucket_pct(0.75, 172_800)),
        ]);
        assert_eq!(resolve(Some("gemini-4-pro"), None, &quota, 0), (None, None));
        assert_eq!(
            resolve(None, Some("Orchestrator (Tier1)"), &quota, 0),
            (None, None)
        );

        let (q5, qw) = resolve(Some("claude-sonnet-4"), None, &quota, 0);
        assert_label_pct(&q5.unwrap(), "3p 5h", 80.0);
        assert_label_pct(&qw.unwrap(), "3p 7d", 75.0);

        let no_active_3p = test_quota_map([
            ("gemini-5h", test_bucket_pct(0.85, 3_600)),
            ("gemini-weekly", test_bucket_pct(0.46, 172_800)),
            ("3p-5h", bucket_disabled(1.0, 0)),
        ]);
        assert_eq!(
            resolve(
                Some("claude-opus-5-5"),
                Some("Claude Opus 5.5"),
                &no_active_3p,
                0
            ),
            (None, None)
        );
    }

    #[test]
    fn quota_skips_missing_balances_but_renders_explicit_zero() {
        let now = 1_795_000_000u64;
        let quota = test_quota_map([
            ("gemini-5h", test_bucket_pct(0.0, 7_200)),
            (
                "gemini-weekly",
                QuotaBucket {
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
        ]);
        let (short, weekly) = resolve(Some("gemini-4-pro"), None, &quota, now);
        let q5 = short.unwrap();
        assert_eq!(
            (q5.label.as_str(), q5.reset_compact.as_deref()),
            ("5h", Some("2h"))
        );
        assert_eq!(
            q5.capacity,
            QuotaCapacity::Percent {
                remaining_pct: 0.0,
                pace_behind: true,
                will_exhaust_before_reset: true,
                burn_rate_pct_per_hr: None,
                eta_secs: None,
            }
        );
        assert_eq!(weekly, None);
    }

    #[test]
    fn non_windowed_credit_buckets_classify_warning_and_critical_bands() {
        let quota = test_quota_map([
            ("ai_credits", test_bucket_credits(45, Some(86_400))),
            ("prompt_credits", test_bucket_credits(0, None)),
            ("flow_credits", test_bucket_credits(250, None)),
            ("google_one_ai", test_bucket_credits(-5, None)),
            ("org_prepaid_credits", QuotaBucket::default()),
        ]);

        let views: Vec<_> = resolve_credit_views(&quota, 1_700_000_000, 1_700_000_000).collect();
        assert_eq!(views.len(), 4);
        assert_eq!(
            (
                views[0].key.as_str(),
                views[0].severity,
                views[0].reset_compact.as_deref()
            ),
            ("ai_credits", CreditSeverity::Low, Some("1d"))
        );
        assert_eq!(
            (views[1].key.as_str(), views[1].severity),
            ("flow_credits", CreditSeverity::Ok)
        );
        assert_eq!(
            (views[2].key.as_str(), views[2].severity),
            ("google_one_ai", CreditSeverity::Critical)
        );
        assert_eq!(
            (views[3].key.as_str(), views[3].severity),
            ("prompt_credits", CreditSeverity::Critical)
        );

        let primary =
            resolve_primary_credit_from_map(&quota, 1_700_000_000, 1_700_000_000).unwrap();
        assert_eq!(
            (primary.key.as_str(), primary.severity),
            ("ai_credits", CreditSeverity::Low)
        );
    }

    #[test]
    fn summarize_quota_pools_groups_gemini_argon_carbon_3p_and_credits() {
        let quota = test_quota_map([
            ("gemini-5h", test_bucket_pct(0.80, 10_800)),
            ("gemini-weekly", test_bucket_pct(0.90, 432_000)),
            ("gemini-argon-weekly", test_bucket_pct(0.55, 432_000)),
            ("gemini-carbon-weekly", test_bucket_pct(0.30, 432_000)),
            ("gemini-neon-5h", test_bucket_pct(0.65, 7_200)),
            ("3p-5h", test_bucket_pct(0.45, 7_200)),
            ("google_one_ai", test_bucket_credits(30, None)),
        ]);

        let summary =
            summarize_quota_pools_with_history(&quota, None, 1_700_000_000, 1_700_000_000);
        let [gemini, argon, carbon, neon, third_party]: [_; 5] = summary.pools.try_into().unwrap();
        assert_eq!(
            [
                &gemini.name,
                &argon.name,
                &carbon.name,
                &neon.name,
                &third_party.name
            ],
            ["Gemini", "Argon", "Carbon", "Neon", "Claude/3P"]
        );
        assert_label_pct(gemini.short_window.as_ref().unwrap(), "5h", 80.0);
        assert_label_pct(gemini.long_window.as_ref().unwrap(), "7d", 90.0);
        assert_eq!(
            argon
                .long_window
                .as_ref()
                .unwrap()
                .format_pool_brief(&argon.name, true, false),
            "7d 55% (5d)"
        );
        assert_eq!(
            neon.short_window
                .as_ref()
                .unwrap()
                .format_pool_brief(&neon.name, false, false),
            "5h 65% (2h)"
        );
        assert_eq!(
            third_party
                .short_window
                .as_ref()
                .unwrap()
                .format_pool_brief(&third_party.name, false, false),
            "5h 45% (2h)"
        );

        let monthly = summarize_quota_pools_with_history(
            &test_quota_map([("gemini-argon-monthly", test_bucket_pct(0.55, 864_000))]),
            None,
            1_700_000_000,
            1_700_000_000,
        );
        assert_eq!(
            monthly.pools[0]
                .long_window
                .as_ref()
                .unwrap()
                .format_pool_brief(&monthly.pools[0].name, true, false),
            "mo 55% (10d)"
        );
        assert_eq!(
            (summary.credits.len(), summary.credits[0].remaining_amount),
            (1, 30)
        );
    }

    #[test]
    fn quota_view_enriches_burn_rate_eta_and_falls_back_to_linear_pace() {
        let mut hist = BucketHistory::default();
        hist.record_sample(1_000, 0.80, Some(19_000));
        hist.record_sample(4_600, 0.60, Some(19_000));
        let history_map = BTreeMap::from([("gemini-5h".to_string(), hist)]);
        let quota = test_quota_map([("gemini-5h", test_bucket_pct(0.60, 14_400))]);

        let q_with_hist = resolve_quota_views_for_model(
            Some("gemini-4"),
            None,
            &quota,
            Some(&history_map),
            4_600,
            4_600,
        )
        .0
        .unwrap();
        assert!(matches!(
            q_with_hist.capacity,
            QuotaCapacity::Percent {
                burn_rate_pct_per_hr: Some(19.999_999..=20.000_001),
                eta_secs: Some(10_800),
                will_exhaust_before_reset: true,
                ..
            }
        ));

        assert_eq!(
            resolve(Some("gemini-4"), None, &quota, 4_600)
                .0
                .unwrap()
                .capacity,
            QuotaCapacity::Percent {
                remaining_pct: 60.0,
                pace_behind: true,
                will_exhaust_before_reset: true,
                burn_rate_pct_per_hr: None,
                eta_secs: None,
            }
        );

        // Long (>= 24h) rolling windows do not extrapolate short-horizon burn-rate history into false `!eta`.
        let mut weekly_hist = BucketHistory::default();
        weekly_hist.record_sample(1_000, 0.85, Some(500_000));
        weekly_hist.record_sample(1_900, 0.80, Some(500_000));
        let weekly_hist_map = BTreeMap::from([("gemini-weekly".to_string(), weekly_hist)]);
        let weekly_quota = test_quota_map([("gemini-weekly", test_bucket_pct(0.80, 400_000))]);
        assert_eq!(
            resolve_quota_views_for_model(
                Some("gemini-4"),
                None,
                &weekly_quota,
                Some(&weekly_hist_map),
                1_900,
                1_900,
            )
            .1
            .unwrap()
            .capacity,
            QuotaCapacity::Percent {
                remaining_pct: 80.0,
                pace_behind: false,
                will_exhaust_before_reset: false,
                burn_rate_pct_per_hr: None,
                eta_secs: None,
            }
        );
    }
}
