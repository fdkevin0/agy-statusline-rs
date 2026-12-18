//! Atomic `quota_snapshot.json` persistence and ring-buffer quota burn-rate tracking.

pub(crate) mod view;

pub use view::CreditSeverity;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sys::fmt::{ascii_values_conflict, tokenize_alnum_lower, trimmed_non_empty};
use crate::sys::fs::{
    atomic_write_cache, is_safe_cache_target, read_bounded_regular_file, BoundedReadError,
};
use crate::sys::time::parse_rfc3339_unix_secs;

/// Rolling rate-limit bucket from AGY `quota`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaBucket {
    /// Fraction of quota remaining (`0.0..=1.0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_fraction: Option<f64>,
    /// Remaining credit amount when the bucket reports discrete units instead of a fraction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_amount: Option<i64>,
    /// Countdown in seconds until the bucket resets (may be negative right after reset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_in_seconds: Option<i64>,
    /// ISO-8601 reset timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_time: Option<String>,
    /// Whether this bucket is disabled by the server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled: Option<bool>,
}

impl QuotaBucket {
    fn enabled_amount(&self) -> Option<i64> {
        self.remaining_amount
            .filter(|_| self.disabled != Some(true))
    }
}

/// Filename stored under `$XDG_CACHE_HOME/agy-statusline/`.
pub const QUOTA_SNAPSHOT_FILE: &str = "quota_snapshot.json";
/// Maximum permitted snapshot file size on disk (`64 KiB`).
pub const MAX_QUOTA_SNAPSHOT_BYTES: u64 = 64 * 1024;
/// Maximum number of spaced historical samples retained per quota bucket.
pub const MAX_HISTORY_SAMPLES: usize = 16;
/// Minimum spacing between consecutive recorded samples for the same bucket (seconds).
pub const MIN_SAMPLE_SPACING_SECS: u64 = 60;
/// Reset-time forward jump (seconds) that triggers a window rollover reset.
pub const ROLLOVER_RESET_ADVANCE_SECS: i64 = 120;
/// Remaining-fraction upward jump that triggers a window rollover reset when `reset_unix` is unknown.
pub const ROLLOVER_FRACTION_JUMP: f64 = 0.02;
/// Tolerance (seconds) for classifying an incoming bucket's reset timestamp as older than existing.
const OLDER_RESET_TOLERANCE_SECS: i64 = 60;
/// Minimum remaining-fraction shift that dirties `quota_snapshot.json` within the 60s heartbeat window.
const QUOTA_FRACTION_DIRTY_EPS: f64 = 1e-4;
/// Tolerance (seconds) for relative `reset_in_seconds` jitter when checking dirty persistence.
const RESET_JITTER_TOLERANCE_SECS: u64 = 5;

fn non_consumer_auth_env(
    gemini_key: Option<&OsStr>,
    adc_auth: Option<&OsStr>,
) -> Option<&'static str> {
    if gemini_key.is_some_and(|v| !v.to_string_lossy().trim().is_empty()) {
        return Some("GEMINI_API_KEY");
    }
    let adc = adc_auth?.to_str()?.trim();
    ["1", "true", "yes", "on"]
        .iter()
        .any(|t| adc.eq_ignore_ascii_case(t))
        .then_some("AGY_ADC_AUTH")
}

/// Returns the active non-consumer auth env var (`"GEMINI_API_KEY"` or `"AGY_ADC_AUTH"`), if any.
pub fn active_non_consumer_auth() -> Option<&'static str> {
    non_consumer_auth_env(
        std::env::var_os("GEMINI_API_KEY").as_deref(),
        std::env::var_os("AGY_ADC_AUTH").as_deref(),
    )
}

/// Origin of a persisted [`QuotaSnapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    /// Captured from `agy` statusline stdin JSON payload.
    #[default]
    Stdin,
    /// Fetched via loopback `daemon/hub_*.json` or `daemon/cli-server.json` Connect RPC.
    HubRpc,
    /// Fetched via non-hot-path `agy usage --json` CLI subprocess fallback.
    AgyCli,
}

impl QuotaSource {
    fn labels(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Stdin => ("stdin", "stdin", "stdin"),
            Self::HubRpc => ("hub rpc", "Hub RPC", "hub_rpc"),
            Self::AgyCli => ("agy usage", "agy usage", "agy_cli"),
        }
    }

    /// Returns a compact human-readable label for cached diagnostics.
    pub fn label(self) -> &'static str {
        self.labels().0
    }

    /// Returns a human-readable label for fresh live probe diagnostics.
    pub(crate) fn live_label(self) -> &'static str {
        self.labels().1
    }

    /// Returns the wire string used in `stats --json` (`"stdin"`, `"hub_rpc"`, `"agy_cli"`).
    pub(crate) fn wire_str(self) -> &'static str {
        self.labels().2
    }

    /// Returns `true` when this source came from an active live probe (`HubRpc` or `AgyCli`).
    pub(crate) fn is_live_probe(self) -> bool {
        matches!(self, Self::HubRpc | Self::AgyCli)
    }
}

/// Single timestamped remaining-fraction observation in a bucket's sample ring.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QuotaSample {
    /// Unix epoch timestamp in seconds when the observation was recorded.
    pub ts: u64,
    /// Clamped remaining fraction (`0.0..=1.0`).
    pub remaining_fraction: f64,
}

/// Projected depletion computed from a bucket's sample history ring.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BurnProjection {
    /// Consumption rate in percentage points per hour (`%/hr`), when enough history exists.
    pub burn_rate_pct_per_hr: Option<f64>,
    /// Projected seconds until quota reaches `0%` at the observed burn rate.
    pub eta_secs: Option<i64>,
    /// `Some(true/false)` when history is sufficient to project exhaustion against reset;
    /// `None` when callers should fall back to linear `pace_behind`.
    pub will_exhaust_before_reset: Option<bool>,
}

/// Compact ring buffer of spaced remaining-fraction samples for a single quota bucket.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BucketHistory {
    /// Unix epoch timestamp of the active window's reset time, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_unix: Option<i64>,
    /// Spaced historical samples ordered ascending by `ts` (capped at [`MAX_HISTORY_SAMPLES`]).
    pub samples: Vec<QuotaSample>,
}

impl BucketHistory {
    /// Appends a sample to the ring buffer, resetting history on window rollover
    /// (when `reset_unix` advances beyond tolerance, or `remaining_fraction` jumps up without
    /// a matching active `reset_unix` window).
    pub fn record_sample(&mut self, ts: u64, remaining_fraction: f64, reset_unix: Option<i64>) {
        if !remaining_fraction.is_finite() {
            return;
        }
        let clamped = remaining_fraction.clamp(0.0, 1.0);
        let reset_unix = reset_unix.filter(|&r| r > 0);
        self.reset_unix = self.reset_unix.filter(|&r| r > 0);

        if let (Some(prev), Some(next)) = (self.reset_unix, reset_unix) {
            if next.saturating_add(OLDER_RESET_TOLERANCE_SECS) < prev {
                return;
            }
        }

        let pair = self.reset_unix.zip(reset_unix);
        let same_reset_window =
            pair.is_some_and(|(p, n)| n.abs_diff(p) <= ROLLOVER_RESET_ADVANCE_SECS as u64);
        let reset_advanced =
            pair.is_some_and(|(p, n)| n.saturating_sub(p) > ROLLOVER_RESET_ADVANCE_SECS);
        let fraction_jumped = !same_reset_window
            && self
                .samples
                .last()
                .is_some_and(|last| clamped > last.remaining_fraction + ROLLOVER_FRACTION_JUMP);

        let sample = QuotaSample {
            ts,
            remaining_fraction: clamped,
        };
        if reset_advanced || fraction_jumped {
            self.samples.clear();
            self.reset_unix = reset_unix;
            self.samples.push(sample);
            return;
        }

        self.reset_unix = self.reset_unix.or(reset_unix);
        if self.samples.last().is_some_and(|last| {
            ts < last.ts || ts.saturating_sub(last.ts) < MIN_SAMPLE_SPACING_SECS
        }) {
            return;
        }

        self.samples.push(sample);
        if self.samples.len() > MAX_HISTORY_SAMPLES {
            self.samples
                .drain(..self.samples.len() - MAX_HISTORY_SAMPLES);
        }
    }

    /// Computes average consumption burn rate in percentage points per hour (`%/hr`)
    /// across the retained ring window, returning `None` until at least two spaced samples exist.
    pub fn burn_rate_pct_per_hr(&self) -> Option<f64> {
        let first = self.samples.first()?;
        let last = self.samples.last()?;
        if self.samples.len() < 2 {
            return None;
        }
        let dt_secs = last.ts.saturating_sub(first.ts);
        if dt_secs < MIN_SAMPLE_SPACING_SECS {
            return None;
        }
        let delta_frac = (first.remaining_fraction - last.remaining_fraction).max(0.0);
        Some((delta_frac * 100.0) * 3_600.0 / (dt_secs as f64))
    }

    /// Computes burn rate, depletion ETA, and exhaustion forecast against `reset_remaining_secs`.
    pub fn project_depletion(
        &self,
        current_remaining_pct: f64,
        reset_remaining_secs: Option<u64>,
    ) -> BurnProjection {
        let Some(rate) = self.burn_rate_pct_per_hr() else {
            return BurnProjection::default();
        };
        if current_remaining_pct <= 0.0 {
            return BurnProjection {
                burn_rate_pct_per_hr: Some(rate),
                eta_secs: Some(0),
                will_exhaust_before_reset: Some(reset_remaining_secs.is_some_and(|s| s > 0)),
            };
        }
        if rate <= 1e-9 {
            return BurnProjection {
                burn_rate_pct_per_hr: Some(0.0),
                eta_secs: None,
                will_exhaust_before_reset: Some(false),
            };
        }
        let eta_f = (current_remaining_pct / rate) * 3_600.0;
        let eta_secs = if eta_f.is_finite() {
            Some(eta_f.round().clamp(0.0, i64::MAX as f64) as i64)
        } else {
            None
        };
        let will_exhaust = reset_remaining_secs.is_some_and(|rem| {
            let rem_i64 = rem.min(i64::MAX as u64) as i64;
            eta_secs.is_some_and(|eta| eta < rem_i64)
        });
        BurnProjection {
            burn_rate_pct_per_hr: Some(rate),
            eta_secs,
            will_exhaust_before_reset: Some(will_exhaust),
        }
    }
}

/// Persisted quota, AI credits, tier, and sample history snapshot stored in `quota_snapshot.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaSnapshot {
    /// Unix epoch timestamp in seconds when this snapshot was last updated.
    pub updated_at: u64,
    /// Data source that produced this snapshot.
    pub source: QuotaSource,
    /// Account plan tier (`"Free"`, `"Pro"`, `"Ultra"`, etc.).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_tier: Option<String>,
    /// Resolved Ultra multiplier label (`"5x"` or `"20x"`) when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ultra_tier_label: Option<String>,
    /// Authenticated user email address, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Available `GOOGLE_ONE_AI` / AI credits balance, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_credits: Option<i64>,
    /// Latest normalized quota buckets keyed by bucket identifier.
    pub quota: BTreeMap<String, QuotaBucket>,
    /// Per-bucket ring-buffer sample history for burn-rate and depletion ETA calculation.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub history: BTreeMap<String, BucketHistory>,
}

impl QuotaSnapshot {
    /// Formats a human-readable tier label combining `plan_tier` and `ultra_tier_label`
    /// (e.g. `"Ultra 20x"`, `"Ultra 5x"`, `"Pro"`).
    pub fn display_plan_tier(&self) -> Option<String> {
        let tier = trimmed_non_empty(self.plan_tier.as_deref());
        let ultra = trimmed_non_empty(self.ultra_tier_label.as_deref());
        match (tier, ultra) {
            (Some(t), Some(u)) if t.to_ascii_lowercase().contains(&u.to_ascii_lowercase()) => {
                Some(t.to_string())
            }
            (Some(t), Some(u)) => Some(format!("{t} {u}")),
            (Some(t), None) => Some(t.to_string()),
            (None, Some(u)) => Some(format!("Ultra {u}")),
            (None, None) => None,
        }
    }

    /// Returns `true` when `incoming_tier` from stdin (e.g. `"Pro"`, `"Google AI Ultra"`, or
    /// absent) should preserve an existing cached Ultra multiplier (`ultra_tier_label`) for the
    /// same account.
    pub(crate) fn should_preserve_ultra_tier(&self, incoming_tier: Option<&str>) -> bool {
        if self.ultra_tier_label.is_none() {
            return false;
        }
        match trimmed_non_empty(incoming_tier) {
            None => true,
            Some(t) => {
                let tokens = tokenize_alnum_lower(t);
                tokens.iter().any(|tok| tok == "ultra") || tokens.as_slice() == ["pro"]
            }
        }
    }

    /// Records the current `quota` map into `history` ring buffers at `now_unix_secs`
    /// and prunes history keys that no longer exist in `quota`.
    pub fn record_bucket_samples(&mut self, now_unix_secs: u64) {
        self.history.retain(|k, _| self.quota.contains_key(k));
        for (key, bucket) in &self.quota {
            if let Some(canon) = canonicalize_bucket(bucket, now_unix_secs, now_unix_secs) {
                if let Some(frac) = canon.fraction() {
                    self.history.entry(key.clone()).or_default().record_sample(
                        now_unix_secs,
                        frac,
                        canon.reset_unix,
                    );
                }
            }
        }
    }

    /// Normalizes epoch/negative sentinel `reset_time` values and prunes expired buckets
    /// relative to `(snapshot_ts, now_unix_secs)`.
    pub(crate) fn normalize_and_prune_quota(&mut self, snapshot_ts: u64, now_unix_secs: u64) {
        self.quota.retain(|key, bucket| {
            normalize_bucket_reset_time(bucket);
            let expired = matches!(
                resolve_bucket_reset(bucket, snapshot_ts, now_unix_secs),
                BucketReset::Expired
            );
            if expired && is_primary_ai_credits_key(key) {
                self.ai_credits = None;
            }
            !expired
        });
        // Older snapshots can carry a stale summary alongside a newer bucket.
        if let Some(primary) = self.primary_ai_bucket() {
            self.ai_credits = primary.enabled_amount();
        }
    }

    /// An explicit bucket with no balance still supersedes a cached credit reading.
    fn primary_ai_bucket(&self) -> Option<&QuotaBucket> {
        self.quota
            .iter()
            .filter(|(key, _)| is_primary_ai_credits_key(key))
            .map(|(_, bucket)| bucket)
            .min_by_key(|bucket| bucket.enabled_amount().is_none())
    }

    /// Updates account identity, plan tier, and credit metadata without advancing `updated_at`
    /// on existing cached buckets (unless an email conflict resets the snapshot).
    ///
    /// Owns the stdin `"Pro"` vs cached Ultra-tier preservation rule so callers never pre-patch
    /// or mutate `QuotaSnapshot` fields directly. Returns `true` when persisted state changed.
    pub fn merge_account_metadata(
        &mut self,
        source: QuotaSource,
        email: Option<&str>,
        plan_tier: Option<&str>,
        ultra_tier_label: Option<&str>,
        ai_credits: Option<i64>,
        now_unix_secs: u64,
    ) -> bool {
        let email = trimmed_non_empty(email).map(str::to_string);
        let plan_tier = trimmed_non_empty(plan_tier).map(str::to_string);
        let ultra_tier_label = trimmed_non_empty(ultra_tier_label).map(str::to_string);

        if ascii_values_conflict(self.email.as_deref(), email.as_deref()) {
            *self = Self {
                updated_at: now_unix_secs,
                source,
                email,
                plan_tier,
                ultra_tier_label,
                ai_credits,
                ..Self::default()
            };
            return true;
        }

        let mut changed = update_opt(&mut self.email, email);
        if let Some(tier) = plan_tier {
            if source == QuotaSource::Stdin
                && ultra_tier_label.is_none()
                && self.should_preserve_ultra_tier(Some(&tier))
            {
                if self.plan_tier.is_none() {
                    self.plan_tier = Some("Ultra".into());
                    changed = true;
                }
            } else if self.plan_tier.as_deref() != Some(tier.as_str())
                || self.ultra_tier_label != ultra_tier_label
            {
                self.plan_tier = Some(tier);
                self.ultra_tier_label = ultra_tier_label;
                changed = true;
            }
        } else {
            changed |= update_opt(&mut self.ultra_tier_label, ultra_tier_label);
        }
        changed | update_opt(&mut self.ai_credits, ai_credits)
    }

    /// Merges an incoming quota observation into this snapshot using per-bucket monotonic window
    /// semantics, delegating account/tier handling to [`Self::merge_account_metadata`] and
    /// advancing `updated_at` and per-bucket ring buffers when fresh buckets arrive.
    ///
    /// Returns `true` when at least one incoming bucket was rejected in favor of a fresher
    /// cached bucket (newer reset window or lower remaining fraction in the same window).
    pub fn merge_quota_observation(
        &mut self,
        mut incoming: QuotaSnapshot,
        now_unix_secs: u64,
    ) -> bool {
        let prev_updated_at = self.updated_at;
        let empty_live_probe = incoming.source.is_live_probe() && incoming.quota.is_empty();
        self.merge_account_metadata(
            incoming.source,
            incoming.email.as_deref(),
            incoming.plan_tier.as_deref(),
            incoming.ultra_tier_label.as_deref(),
            incoming
                .ai_credits
                .filter(|_| incoming.primary_ai_bucket().is_none()),
            now_unix_secs,
        );
        self.source = incoming.source;
        self.normalize_and_prune_quota(prev_updated_at, now_unix_secs);
        incoming.normalize_and_prune_quota(now_unix_secs, now_unix_secs);
        if incoming.quota.is_empty() && !empty_live_probe {
            return false;
        }

        // Compare aliases as one balance before invalidating the previous reading.
        let cached_primary = self.primary_ai_bucket();
        let before = incoming.quota.len();
        incoming.quota.retain(|key, bucket| {
            let cached = if is_primary_ai_credits_key(key) {
                cached_primary
            } else {
                self.quota.get(key)
            };
            cached.is_none_or(|prev| {
                !is_cached_bucket_fresher(prev, prev_updated_at, bucket, now_unix_secs)
            })
        });
        let retained_fresher = incoming.quota.len() < before;
        if let Some(primary) = incoming.primary_ai_bucket() {
            self.quota.retain(|key, _| !is_primary_ai_credits_key(key));
            self.ai_credits = primary.enabled_amount();
        }

        // Rebase the retained relative countdowns before adding this tick's readings.
        let elapsed = now_unix_secs.saturating_sub(prev_updated_at);
        if prev_updated_at > 0 && elapsed > 0 {
            let elapsed = i64::try_from(elapsed).unwrap_or(i64::MAX);
            for bucket in self.quota.values_mut() {
                if parsed_reset_time_unix(bucket).is_none() {
                    if let Some(secs) = bucket.reset_in_seconds.as_mut().filter(|s| **s > 0) {
                        *secs = secs.saturating_sub(elapsed);
                    }
                }
            }
        }
        self.quota.extend(incoming.quota);
        self.updated_at = now_unix_secs;
        self.record_bucket_samples(now_unix_secs);
        retained_fresher
    }

    /// Returns `true` when persisting `self` to `quota_snapshot.json` is warranted relative to `prev`
    /// (metadata/history/bucket change, fraction shift `>= 1e-4`, or `>= 60s` heartbeat elapsed).
    pub(crate) fn needs_persist(&self, prev: Option<&QuotaSnapshot>) -> bool {
        let Some(p) = prev else {
            return true;
        };
        if self.updated_at.saturating_sub(p.updated_at) >= MIN_SAMPLE_SPACING_SECS
            || self.email != p.email
            || self.plan_tier != p.plan_tier
            || self.ultra_tier_label != p.ultra_tier_label
            || self.ai_credits != p.ai_credits
            || self.history != p.history
            || self.quota.len() != p.quota.len()
        {
            return true;
        }
        self.quota.iter().any(|(key, cur)| {
            let Some(old) = p.quota.get(key) else {
                return true;
            };
            cur.disabled != old.disabled
                || cur.remaining_amount != old.remaining_amount
                || opt_differs(
                    resolve_bucket_reset_unix(cur, self.updated_at),
                    resolve_bucket_reset_unix(old, p.updated_at),
                    |a, b| a.abs_diff(b) > RESET_JITTER_TOLERANCE_SECS,
                )
                || opt_differs(cur.remaining_fraction, old.remaining_fraction, |a, b| {
                    (a - b).abs() >= QUOTA_FRACTION_DIRTY_EPS
                })
        })
    }
}

fn update_opt<T: PartialEq>(slot: &mut Option<T>, incoming: Option<T>) -> bool {
    if let Some(val) = incoming {
        if slot.as_ref() != Some(&val) {
            *slot = Some(val);
            return true;
        }
    }
    false
}

fn opt_differs<T>(a: Option<T>, b: Option<T>, differs: impl FnOnce(T, T) -> bool) -> bool {
    match (a, b) {
        (None, None) => false,
        (Some(x), Some(y)) => differs(x, y),
        _ => true,
    }
}

fn is_cached_bucket_fresher(
    prev: &QuotaBucket,
    prev_ts: u64,
    inc: &QuotaBucket,
    now_unix_secs: u64,
) -> bool {
    let (Some(pr), Some(ir)) = (
        resolve_bucket_reset_unix(prev, prev_ts),
        resolve_bucket_reset_unix(inc, now_unix_secs),
    ) else {
        return false;
    };
    if ir.saturating_add(OLDER_RESET_TOLERANCE_SECS) < pr {
        return true;
    }
    ir.abs_diff(pr) <= ROLLOVER_RESET_ADVANCE_SECS as u64
        && canonicalize_bucket(prev, prev_ts, now_unix_secs)
            .and_then(CanonicalBucket::fraction)
            .zip(
                canonicalize_bucket(inc, now_unix_secs, now_unix_secs)
                    .and_then(CanonicalBucket::fraction),
            )
            .is_some_and(|(pf, inf)| inf > pf)
}

/// Returns `true` when `key` identifies the primary `GOOGLE_ONE_AI` / `ai_credits` balance.
pub(crate) fn is_primary_ai_credits_key(key: &str) -> bool {
    let tokens = tokenize_alnum_lower(key);
    tokens == ["google", "one", "ai"] || tokens == ["ai", "credits"] || tokens == ["ai", "credit"]
}

/// Parses `bucket.reset_time` as a positive Unix timestamp, normalizing epoch/negative sentinel
/// timestamps (`<= 0`, e.g. `"1970-01-01T00:00:00Z"`) to `None`.
pub(crate) fn parsed_reset_time_unix(bucket: &QuotaBucket) -> Option<i64> {
    bucket
        .reset_time
        .as_deref()
        .and_then(parse_rfc3339_unix_secs)
        .filter(|&ts| ts > 0)
}

/// Canonical reset state for a [`QuotaBucket`] evaluated at `now_unix_secs` against `snapshot_ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BucketReset {
    /// Valid absolute `reset_time` or snapshot-age-adjusted `reset_in_seconds` still in the future.
    Future {
        remaining_secs: u64,
        reset_unix: Option<i64>,
    },
    /// Valid `reset_time` or previously positive snapshot countdown has already elapsed.
    Expired,
    /// Neither a valid `reset_time` nor a positive `reset_in_seconds` is present.
    None,
}

/// Authoritative reset-countdown resolver honoring valid absolute `reset_time` over relative
/// `reset_in_seconds` (adjusting relative countdowns by `now_unix_secs - snapshot_ts`).
pub(crate) fn resolve_bucket_reset(
    bucket: &QuotaBucket,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> BucketReset {
    let reset_unix = resolve_bucket_reset_unix(bucket, snapshot_ts);
    let diff = if let Some(abs) = parsed_reset_time_unix(bucket) {
        i128::from(abs) - i128::from(now_unix_secs)
    } else if let Some(secs) = bucket.reset_in_seconds.filter(|&s| s > 0) {
        i128::from(secs) - i128::from(now_unix_secs.saturating_sub(snapshot_ts))
    } else {
        return BucketReset::None;
    };
    if diff <= 0 {
        BucketReset::Expired
    } else {
        BucketReset::Future {
            remaining_secs: diff.min(i128::from(u64::MAX)) as u64,
            reset_unix,
        }
    }
}

/// Canonicalized capacity for an active (non-disabled, non-expired) [`QuotaBucket`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CanonicalBucketCapacity {
    /// Remaining fraction clamped to `0.0..=1.0`.
    Fraction(f64),
    /// Non-negative discrete remaining credit units.
    Amount(i64),
}

/// Canonicalized active bucket capacity and reset metadata resolved once at the `agy::quota` boundary.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CanonicalBucket {
    pub(crate) capacity: CanonicalBucketCapacity,
    pub(crate) remaining_reset_secs: Option<u64>,
    pub(crate) reset_unix: Option<i64>,
}

impl CanonicalBucket {
    fn fraction(self) -> Option<f64> {
        match self.capacity {
            CanonicalBucketCapacity::Fraction(frac) => Some(frac),
            CanonicalBucketCapacity::Amount(_) => None,
        }
    }
}

/// Returns an active bucket only when AGY reports a remaining fraction or amount.
pub(crate) fn canonicalize_bucket(
    bucket: &QuotaBucket,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Option<CanonicalBucket> {
    if bucket.disabled == Some(true) {
        return None;
    }
    let (remaining_reset_secs, reset_unix) =
        match resolve_bucket_reset(bucket, snapshot_ts, now_unix_secs) {
            BucketReset::Expired => return None,
            BucketReset::Future {
                remaining_secs,
                reset_unix,
            } => (Some(remaining_secs), reset_unix),
            BucketReset::None => (None, None),
        };
    let capacity = if let Some(frac) = bucket.remaining_fraction.filter(|f| f.is_finite()) {
        CanonicalBucketCapacity::Fraction(frac.clamp(0.0, 1.0))
    } else {
        CanonicalBucketCapacity::Amount(bucket.remaining_amount.filter(|&a| a >= 0)?)
    };
    Some(CanonicalBucket {
        capacity,
        remaining_reset_secs,
        reset_unix,
    })
}

fn normalize_bucket_reset_time(bucket: &mut QuotaBucket) {
    if bucket
        .reset_time
        .as_deref()
        .and_then(parse_rfc3339_unix_secs)
        .is_some_and(|ts| ts <= 0)
    {
        bucket.reset_time = None;
    }
}

pub(crate) fn resolve_bucket_reset_unix(bucket: &QuotaBucket, snapshot_ts: u64) -> Option<i64> {
    parsed_reset_time_unix(bucket).or_else(|| {
        let base = i64::try_from(snapshot_ts).unwrap_or(i64::MAX);
        bucket
            .reset_in_seconds
            .filter(|&s| s > 0)
            .and_then(|s| base.checked_add(s))
    })
}

/// Diagnostic inspection result for `quota_snapshot.json` on disk.
#[derive(Debug, Clone)]
pub enum SnapshotFileState {
    /// Snapshot file does not exist.
    Missing,
    /// Snapshot path is a symlink and was rejected.
    Symlink,
    /// Snapshot path is not a regular file.
    NotAFile,
    /// Snapshot file exceeds [`MAX_QUOTA_SNAPSHOT_BYTES`].
    Oversized(u64),
    /// Snapshot could not be read or parsed.
    Invalid(String),
    /// Valid snapshot loaded from disk.
    Loaded(QuotaSnapshot),
}

/// Returns `<cache_dir>/quota_snapshot.json`.
pub fn quota_snapshot_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(QUOTA_SNAPSHOT_FILE)
}

/// Inspects and loads `quota_snapshot.json` from `cache_dir` with symlink and size-cap guards.
pub fn inspect_quota_snapshot_file(cache_dir: &Path) -> SnapshotFileState {
    let path = quota_snapshot_path(cache_dir);
    let (bytes, _) = match read_bounded_regular_file(&path, MAX_QUOTA_SNAPSHOT_BYTES) {
        Ok(read) => read,
        Err(BoundedReadError::Missing) => return SnapshotFileState::Missing,
        Err(BoundedReadError::Symlink) => return SnapshotFileState::Symlink,
        Err(BoundedReadError::NotAFile) => return SnapshotFileState::NotAFile,
        Err(BoundedReadError::Oversized(size)) => return SnapshotFileState::Oversized(size),
        Err(BoundedReadError::Io(e)) => return SnapshotFileState::Invalid(e.to_string()),
    };
    match serde_json::from_slice::<QuotaSnapshot>(&bytes) {
        Ok(snapshot) => SnapshotFileState::Loaded(snapshot),
        Err(e) => SnapshotFileState::Invalid(e.to_string()),
    }
}

/// Loads `quota_snapshot.json` from `cache_dir`, returning `Ok(None)` if absent and rejecting
/// symlinks, non-regular files, and files exceeding `64 KiB`.
pub fn load_quota_snapshot(cache_dir: &Path) -> io::Result<Option<QuotaSnapshot>> {
    use io::ErrorKind::{InvalidData, InvalidInput};
    let (kind, msg) = match inspect_quota_snapshot_file(cache_dir) {
        SnapshotFileState::Loaded(s) => return Ok(Some(s)),
        SnapshotFileState::Missing => return Ok(None),
        SnapshotFileState::Symlink => (
            InvalidInput,
            "refusing to read symlinked quota_snapshot.json".into(),
        ),
        SnapshotFileState::NotAFile => (
            InvalidInput,
            "quota_snapshot.json is not a regular file".into(),
        ),
        SnapshotFileState::Oversized(size) => (
            InvalidData,
            format!("quota_snapshot.json exceeds {MAX_QUOTA_SNAPSHOT_BYTES} bytes ({size})"),
        ),
        SnapshotFileState::Invalid(msg) => (InvalidData, msg),
    };
    Err(io::Error::new(kind, msg))
}

/// Atomically persists `snapshot` to `<cache_dir>/quota_snapshot.json` via
/// `atomic_write_cache`, rejecting symlinks/non-regular targets and payloads `> 64 KiB`.
pub fn save_quota_snapshot(cache_dir: &Path, snapshot: &QuotaSnapshot) -> io::Result<()> {
    let path = quota_snapshot_path(cache_dir);
    if !is_safe_cache_target(&path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to overwrite symlink or non-regular quota_snapshot.json",
        ));
    }

    let encode = |s: &QuotaSnapshot| {
        serde_json::to_vec(s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    };
    let mut bytes = encode(snapshot)?;
    if bytes.len() as u64 > MAX_QUOTA_SNAPSHOT_BYTES {
        let mut trimmed = snapshot.clone();
        trimmed.history.clear();
        bytes = encode(&trimmed)?;
        if bytes.len() as u64 > MAX_QUOTA_SNAPSHOT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "serialized quota_snapshot.json exceeds {MAX_QUOTA_SNAPSHOT_BYTES} bytes ({})",
                    bytes.len()
                ),
            ));
        }
    }

    atomic_write_cache(&path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn frac_rel(f: f64, secs: i64) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(f),
            reset_in_seconds: Some(secs),
            ..Default::default()
        }
    }

    fn frac_abs(f: f64, ts: &str) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(f),
            reset_time: Some(ts.into()),
            ..Default::default()
        }
    }

    fn snap_with(
        ts: u64,
        src: QuotaSource,
        email: Option<&str>,
        b: &[(&str, QuotaBucket)],
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            updated_at: ts,
            source: src,
            email: email.map(str::to_string),
            quota: b.iter().map(|(k, v)| ((*k).into(), v.clone())).collect(),
            ..Default::default()
        }
    }

    fn ultra_snap(
        ts: u64,
        email: &str,
        credits: Option<i64>,
        b: &[(&str, QuotaBucket)],
    ) -> QuotaSnapshot {
        QuotaSnapshot {
            plan_tier: Some("Ultra".into()),
            ultra_tier_label: Some("20x".into()),
            ai_credits: credits,
            ..snap_with(ts, QuotaSource::HubRpc, Some(email), b)
        }
    }

    fn record_spaced(
        hist: &mut BucketHistory,
        start_ts: u64,
        step_secs: u64,
        count: usize,
        start_frac: f64,
        frac_step: f64,
        reset: Option<i64>,
    ) {
        for i in 0..count {
            hist.record_sample(
                start_ts + (i as u64) * step_secs,
                start_frac - (i as f64) * frac_step,
                reset,
            );
        }
    }

    #[test]
    fn bucket_history_computes_burn_rate_and_eta_projection() {
        let mut hist = BucketHistory::default();
        hist.record_sample(1_000, 0.80, Some(19_000));
        assert_eq!(hist.burn_rate_pct_per_hr(), None);

        // Sample within MIN_SAMPLE_SPACING_SECS is ignored so the ring stays spaced.
        hist.record_sample(1_030, 0.78, Some(19_000));
        assert_eq!(hist.samples.len(), 1);

        // 1 hour later, 20% consumed -> 20%/hr burn rate; 60% remaining -> 3h (10_800s) ETA.
        hist.record_sample(4_600, 0.60, Some(19_000));
        assert!((hist.burn_rate_pct_per_hr().unwrap() - 20.0).abs() < 1e-6);

        let w = hist.project_depletion(60.0, Some(14_400));
        assert_eq!(
            (w.eta_secs, w.will_exhaust_before_reset),
            (Some(10_800), Some(true))
        );

        let s = hist.project_depletion(60.0, Some(7_200));
        assert_eq!(
            (s.eta_secs, s.will_exhaust_before_reset),
            (Some(10_800), Some(false))
        );
    }

    #[test]
    fn bucket_history_resets_on_rollover_and_caps_ring_at_16_points() {
        let mut hist = BucketHistory::default();
        record_spaced(&mut hist, 1_000, 120, 18, 1.00, 0.02, Some(19_000));
        assert_eq!(hist.samples.len(), MAX_HISTORY_SAMPLES);
        assert_eq!(hist.samples.first().unwrap().ts, 1_240);
        assert_eq!(hist.samples.last().unwrap().ts, 3_040);

        // Reset time advances significantly -> clears ring.
        hist.record_sample(5_000, 0.95, Some(37_000));
        assert_eq!((hist.samples.len(), hist.reset_unix), (1, Some(37_000)));
        assert!((hist.samples[0].remaining_fraction - 0.95).abs() < 1e-9);

        // Within the same active reset window, upward fraction jump does NOT clear ring.
        hist.record_sample(5_600, 0.70, Some(37_000));
        assert_eq!(hist.samples.len(), 2);
        hist.record_sample(6_200, 0.90, Some(37_000));
        assert_eq!(hist.samples.len(), 3);
        assert!((hist.samples[0].remaining_fraction - 0.95).abs() < 1e-9);

        // Without a known reset window, upward fraction jump still clears the ring.
        let mut unknown = BucketHistory::default();
        unknown.record_sample(1_000, 0.70, None);
        unknown.record_sample(1_600, 0.95, None);
        assert_eq!(unknown.samples.len(), 1);
        assert!((unknown.samples[0].remaining_fraction - 0.95).abs() < 1e-9);
    }

    #[test]
    fn merge_observation_clears_ultra_label_on_tier_downgrade_and_preserves_when_absent() {
        let email = Some("dev@example.com");
        let mut snap = ultra_snap(1_000, "dev@example.com", None, &[]);

        // Update without plan_tier preserves existing tier and ultra label.
        snap.merge_quota_observation(snap_with(1_100, QuotaSource::Stdin, email, &[]), 1_100);
        assert_eq!(snap.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));

        // Tier downgrade to Pro with ultra_tier_label=None clears stale "20x".
        let down = QuotaSnapshot {
            plan_tier: Some("Pro".into()),
            ..snap_with(1_200, QuotaSource::HubRpc, email, &[])
        };
        snap.merge_quota_observation(down, 1_200);
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(snap.ultra_tier_label, None);
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Pro"));
    }

    #[test]
    fn snapshot_roundtrip_persists_fields_and_rejects_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut snap = ultra_snap(
            1_700_000_000,
            "dev@example.com",
            Some(420),
            &[("gemini-5h", frac_rel(0.75, 12_000))],
        );
        snap.record_bucket_samples(1_700_000_000);
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));

        save_quota_snapshot(dir.path(), &snap).unwrap();
        let loaded = load_quota_snapshot(dir.path()).unwrap().unwrap();
        assert_eq!(
            (loaded.updated_at, loaded.source, loaded.ai_credits),
            (1_700_000_000, QuotaSource::HubRpc, Some(420))
        );
        assert_eq!(loaded.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(loaded.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(loaded.email.as_deref(), Some("dev@example.com"));
        assert_eq!(loaded.quota["gemini-5h"].remaining_fraction, Some(0.75));
        assert_eq!(loaded.history["gemini-5h"].samples.len(), 1);

        // Oversized snapshot (> 64 KiB) is rejected on load.
        fs::write(
            quota_snapshot_path(dir.path()),
            vec![b' '; (MAX_QUOTA_SNAPSHOT_BYTES + 1) as usize],
        )
        .unwrap();
        assert_eq!(
            load_quota_snapshot(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_load_and_save_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.json");
        fs::write(&target, r#"{"updated_at":100}"#).unwrap();
        symlink(&target, quota_snapshot_path(dir.path())).unwrap();

        assert_eq!(
            load_quota_snapshot(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let save_err = save_quota_snapshot(dir.path(), &QuotaSnapshot::default()).unwrap_err();
        assert_eq!(save_err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn merge_observation_rejects_expired_and_stale_sibling_higher_fraction_without_wiping_history()
    {
        let now = 1_796_300_000u64;
        let act = "2026-12-04T00:00:00Z";
        let exp = "2026-12-02T00:00:00Z";
        let email = Some("dev@example.com");

        let mut snap = snap_with(
            now - 1_800,
            QuotaSource::Stdin,
            email,
            &[("gemini-5h", frac_abs(0.80, act))],
        );
        snap.record_bucket_samples(now - 1_800);

        // Consume quota down to 0.50 in same active window -> 2 history samples.
        let consumed = snap_with(
            now - 600,
            QuotaSource::Stdin,
            email,
            &[("gemini-5h", frac_abs(0.50, act))],
        );
        snap.merge_quota_observation(consumed, now - 600);
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.50));
        assert_eq!(snap.history["gemini-5h"].samples.len(), 2);

        // Stale sibling sends higher fraction (0.78) on same window + expired + epoch sentinel.
        let stale = snap_with(
            now,
            QuotaSource::Stdin,
            email,
            &[
                ("gemini-5h", frac_abs(0.78, act)),
                ("gemini-weekly", frac_abs(0.90, exp)),
                ("3p-5h", frac_abs(1.0, "1970-01-01T00:00:00Z")),
            ],
        );
        snap.merge_quota_observation(stale, now);

        // Fresher 0.50 retained, expired gemini-weekly ignored, ring buffer intact.
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.50));
        assert!(!snap.quota.contains_key("gemini-weekly"));
        assert_eq!(snap.quota["3p-5h"].reset_time, None);
        assert_eq!(snap.history["3p-5h"].reset_unix, None);
        assert_eq!(snap.history["gemini-5h"].samples.len(), 3);
        assert!((snap.history["gemini-5h"].samples[0].remaining_fraction - 0.80).abs() < 1e-9);
        assert!((snap.history["gemini-5h"].samples[2].remaining_fraction - 0.50).abs() < 1e-9);

        // Idle sibling with 100%-expired buckets must not refresh updated_at or trigger persistence.
        let before = snap.clone();
        let all_exp = snap_with(
            now + 300,
            QuotaSource::Stdin,
            email,
            &[("gemini-weekly", frac_abs(0.95, exp))],
        );
        assert!(!snap.merge_quota_observation(all_exp, now + 300));
        assert_eq!(snap.updated_at, now);
        assert!(!snap.needs_persist(Some(&before)));
    }

    #[test]
    fn merge_observation_decrements_relative_countdown_on_retained_buckets() {
        let t0 = 1_796_300_000u64;
        let email = Some("dev@example.com");
        let mut snap = snap_with(
            t0,
            QuotaSource::Stdin,
            email,
            &[
                ("rel-live", frac_rel(0.50, 600)),
                ("rel-expiring", frac_rel(0.40, 100)),
            ],
        );

        // Another bucket arrives at t0 + 120; retained relative buckets decrement by 120s.
        let inc = snap_with(
            t0 + 120,
            QuotaSource::Stdin,
            email,
            &[("gemini-5h", frac_rel(0.90, 3_600))],
        );
        snap.merge_quota_observation(inc, t0 + 120);
        assert_eq!(snap.quota["rel-live"].reset_in_seconds, Some(480));
        assert!(!snap.quota.contains_key("rel-expiring"));
        assert_eq!(snap.quota["gemini-5h"].reset_in_seconds, Some(3_600));
    }

    #[test]
    fn canonical_reset_prefers_absolute_reset_time_over_stale_relative_and_ages_relative_only() {
        // 2026-11-18T12:00:00Z == 1_795_003_200.
        let reset_unix = 1_795_003_200i64;
        let t0 = (reset_unix as u64) - 18_000;
        let now = (reset_unix as u64) - 3_600;
        let abs = "2026-11-18T12:00:00Z";
        let expected = BucketReset::Future {
            remaining_secs: 3_600,
            reset_unix: Some(reset_unix),
        };

        // Valid absolute reset_time overrides stale snapshot-time and zero reset_in_seconds.
        let both = QuotaBucket {
            reset_in_seconds: Some(18_000),
            ..frac_abs(0.75, abs)
        };
        let zero_rel = QuotaBucket {
            reset_in_seconds: Some(0),
            ..frac_abs(0.50, abs)
        };
        assert_eq!(resolve_bucket_reset(&both, t0, now), expected);
        assert_eq!(resolve_bucket_reset(&zero_rel, t0, now), expected);

        // Relative-only bucket ages by (now - snapshot_ts) and expires once elapsed.
        let rel = frac_rel(0.60, 7_200);
        let rel_expected = BucketReset::Future {
            remaining_secs: 7_080,
            reset_unix: Some((t0 as i64) + 7_200),
        };
        assert_eq!(resolve_bucket_reset(&rel, t0, t0 + 120), rel_expected);
        assert_eq!(
            resolve_bucket_reset(&rel, t0, t0 + 7_200),
            BucketReset::Expired
        );

        let unavailable = QuotaBucket {
            reset_time: Some(abs.into()),
            ..Default::default()
        };
        let mut snap = snap_with(t0, QuotaSource::Stdin, None, &[("gemini-5h", unavailable)]);
        snap.record_bucket_samples(now);
        assert_eq!(canonicalize_bucket(&snap.quota["gemini-5h"], t0, now), None);
        assert!(snap.history.is_empty());

        let zero = QuotaBucket {
            remaining_fraction: Some(0.0),
            ..Default::default()
        };
        assert_eq!(
            canonicalize_bucket(&zero, now, now).and_then(CanonicalBucket::fraction),
            Some(0.0)
        );
    }

    #[test]
    fn cached_credit_buckets_override_a_stale_summary_even_when_unavailable() {
        let now = 1_795_000_000;
        let mut cached = ultra_snap(now, "dev@example.com", Some(30), &[]);
        cached.normalize_and_prune_quota(now, now);
        assert_eq!(cached.ai_credits, Some(30));

        cached
            .quota
            .insert("ai_credits".into(), QuotaBucket::default());
        cached.normalize_and_prune_quota(now, now);
        assert_eq!(cached.ai_credits, None);

        cached.ai_credits = Some(30);
        cached.quota.insert(
            "google_one_ai".into(),
            QuotaBucket {
                remaining_amount: Some(0),
                ..Default::default()
            },
        );
        cached.normalize_and_prune_quota(now, now);
        assert_eq!(cached.ai_credits, Some(0));
    }

    #[test]
    fn quota_snapshot_lifecycle_splits_metadata_updates_and_preserves_ultra_and_agy_cli_metadata() {
        let t0 = 1_795_000_000u64;
        let mut snap = ultra_snap(
            t0,
            "ultra@example.com",
            Some(900),
            &[("gemini-5h", frac_rel(0.80, 7_200))],
        );

        // Stdin metadata-only tick with "Pro" preserves Ultra 20x and does NOT advance updated_at.
        let changed = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("ultra@example.com"),
            Some("Pro"),
            None,
            None,
            t0 + 600,
        );
        assert!(!changed);
        assert_eq!(snap.updated_at, t0);
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));

        // AgyCli bucket observation updates buckets and updated_at without clobbering cached metadata.
        let cli_obs = snap_with(
            t0 + 900,
            QuotaSource::AgyCli,
            None,
            &[("gemini-5h", frac_abs(0.65, "2026-11-18T14:00:00Z"))],
        );
        snap.merge_quota_observation(cli_obs, t0 + 900);
        assert_eq!(
            (snap.source, snap.updated_at, snap.ai_credits),
            (QuotaSource::AgyCli, t0 + 900, Some(900))
        );
        assert_eq!(snap.email.as_deref(), Some("ultra@example.com"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.65));

        // Stdin "Free" downgrade clears stale Ultra multiplier without advancing updated_at.
        let down = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("ultra@example.com"),
            Some("Free"),
            None,
            None,
            t0 + 1_200,
        );
        assert!(down);
        assert_eq!(snap.updated_at, t0 + 900);
        assert_eq!(snap.plan_tier.as_deref(), Some("Free"));
        assert_eq!(snap.ultra_tier_label, None);

        // Account conflict resets buckets, tier, and credits.
        let switched = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("other@example.com"),
            Some("Pro"),
            None,
            None,
            t0 + 1_500,
        );
        assert!(switched);
        assert!(snap.quota.is_empty());
        assert_eq!(snap.ai_credits, None);
        assert_eq!(snap.email.as_deref(), Some("other@example.com"));
    }

    #[test]
    fn non_consumer_auth_detects_api_key_and_truthy_adc_values() {
        let env = |k: Option<&str>, a: Option<&str>| {
            non_consumer_auth_env(k.map(OsStr::new), a.map(OsStr::new))
        };
        assert_eq!(env(Some("k"), Some("true")), Some("GEMINI_API_KEY"));
        assert_eq!(env(Some("  "), Some("true")), Some("AGY_ADC_AUTH"));
        assert_eq!(env(None, Some("YES")), Some("AGY_ADC_AUTH"));
        assert_eq!(env(None, Some("1")), Some("AGY_ADC_AUTH"));
        assert_eq!(env(None, Some("false")), None);
        assert_eq!(env(None, None), None);
    }
}
