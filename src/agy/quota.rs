//! Atomic `quota_snapshot.json` persistence and ring-buffer quota burn-rate tracking.

pub(crate) mod view;

pub use view::CreditSeverity;

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sys::fmt::{ascii_values_conflict, tokenize_alnum_lower, trimmed_non_empty};
use crate::sys::fs::{
    atomic_write_cache_preserving_mode, is_safe_cache_target, read_bounded_regular_file,
    BoundedReadError,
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

/// Origin of a persisted [`QuotaSnapshot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    /// Captured from `agy` statusline stdin JSON payload.
    #[default]
    Stdin,
    /// Fetched via loopback `daemon/hub_*.json` Connect RPC.
    HubRpc,
    /// Fetched via non-hot-path `agy usage --json` CLI subprocess fallback.
    AgyCli,
}

impl QuotaSource {
    /// Returns a compact human-readable label for cached diagnostics.
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::HubRpc => "hub rpc",
            Self::AgyCli => "agy usage",
        }
    }

    /// Returns a human-readable label for fresh live probe diagnostics.
    pub(crate) fn live_label(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::HubRpc => "Hub RPC",
            Self::AgyCli => "agy usage",
        }
    }

    /// Returns the wire string used in `stats --json` (`"stdin"`, `"hub_rpc"`, `"agy_cli"`).
    pub(crate) fn wire_str(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::HubRpc => "hub_rpc",
            Self::AgyCli => "agy_cli",
        }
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

        let same_reset_window = match (self.reset_unix, reset_unix) {
            (Some(prev), Some(next)) => next.abs_diff(prev) <= ROLLOVER_RESET_ADVANCE_SECS as u64,
            _ => false,
        };
        let reset_advanced = match (self.reset_unix, reset_unix) {
            (Some(prev), Some(next)) => next.saturating_sub(prev) > ROLLOVER_RESET_ADVANCE_SECS,
            _ => false,
        };
        let fraction_jumped = !same_reset_window
            && self
                .samples
                .last()
                .is_some_and(|last| clamped > last.remaining_fraction + ROLLOVER_FRACTION_JUMP);

        if reset_advanced || fraction_jumped {
            self.samples.clear();
            self.reset_unix = reset_unix;
            self.samples.push(QuotaSample {
                ts,
                remaining_fraction: clamped,
            });
            return;
        }

        if let Some(next_reset) = reset_unix {
            if self.reset_unix.is_none() {
                self.reset_unix = Some(next_reset);
            }
        }

        if let Some(last) = self.samples.last() {
            if ts < last.ts || ts.saturating_sub(last.ts) < MIN_SAMPLE_SPACING_SECS {
                return;
            }
        }

        self.samples.push(QuotaSample {
            ts,
            remaining_fraction: clamped,
        });
        if self.samples.len() > MAX_HISTORY_SAMPLES {
            let excess = self.samples.len() - MAX_HISTORY_SAMPLES;
            self.samples.drain(..excess);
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
    /// Data source that produced this snapshot (`Stdin` or `HubRpc`).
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

    /// Returns `true` when at least one non-disabled, non-expired quota or credit bucket remains
    /// active at `now_unix_secs`.
    pub(crate) fn has_active_quota(&self, now_unix_secs: u64) -> bool {
        self.quota.values().any(|bucket| {
            canonicalize_bucket(bucket, self.updated_at, now_unix_secs).is_some()
                || (bucket.disabled != Some(true) && bucket.remaining_amount.is_some())
        })
    }

    /// Records the current `quota` map into `history` ring buffers at `now_unix_secs`
    /// and prunes history keys that no longer exist in `quota`.
    pub fn record_bucket_samples(&mut self, now_unix_secs: u64) {
        self.history.retain(|k, _| self.quota.contains_key(k));
        for (key, bucket) in &self.quota {
            if let Some((frac, reset_unix)) =
                effective_bucket_fraction(bucket, now_unix_secs, now_unix_secs)
            {
                self.history.entry(key.clone()).or_default().record_sample(
                    now_unix_secs,
                    frac,
                    reset_unix,
                );
            }
        }
    }

    /// Normalizes epoch/negative sentinel `reset_time` values and prunes expired buckets
    /// relative to `(snapshot_ts, now_unix_secs)`.
    pub(crate) fn normalize_and_prune_quota(&mut self, snapshot_ts: u64, now_unix_secs: u64) {
        for bucket in self.quota.values_mut() {
            normalize_bucket_reset_time(bucket);
        }
        self.quota.retain(|_, bucket| {
            !matches!(
                resolve_bucket_reset(bucket, snapshot_ts, now_unix_secs),
                BucketReset::Expired
            )
        });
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
            self.updated_at = now_unix_secs;
            self.source = source;
            self.history.clear();
            self.quota.clear();
            self.email = email;
            self.plan_tier = plan_tier;
            self.ultra_tier_label = ultra_tier_label;
            self.ai_credits = ai_credits;
            return true;
        }

        let mut changed = false;
        if let Some(em) = email {
            if self.email.as_deref() != Some(em.as_str()) {
                self.email = Some(em);
                changed = true;
            }
        }
        if let Some(tier) = plan_tier {
            if source == QuotaSource::Stdin
                && ultra_tier_label.is_none()
                && self.should_preserve_ultra_tier(Some(&tier))
            {
                if self.plan_tier.is_none() {
                    self.plan_tier = Some("Ultra".to_string());
                    changed = true;
                }
            } else if self.plan_tier.as_deref() != Some(tier.as_str())
                || self.ultra_tier_label != ultra_tier_label
            {
                self.plan_tier = Some(tier);
                self.ultra_tier_label = ultra_tier_label;
                changed = true;
            }
        } else if let Some(ultra) = ultra_tier_label {
            if self.ultra_tier_label.as_deref() != Some(ultra.as_str()) {
                self.ultra_tier_label = Some(ultra);
                changed = true;
            }
        }
        if let Some(credits) = ai_credits {
            if self.ai_credits != Some(credits) {
                self.ai_credits = Some(credits);
                changed = true;
            }
        }
        changed
    }

    /// Merges an incoming quota observation into this snapshot using per-bucket monotonic window
    /// semantics, delegating account/tier handling to [`Self::merge_account_metadata`] and
    /// advancing `updated_at` and per-bucket ring buffers when fresh buckets arrive.
    ///
    /// Returns `true` when at least one incoming bucket was rejected in favor of a fresher
    /// cached bucket (newer reset window or lower remaining fraction in the same window).
    pub fn merge_quota_observation(&mut self, incoming: QuotaSnapshot, now_unix_secs: u64) -> bool {
        let prev_updated_at = self.updated_at;
        let incoming_source = incoming.source;
        let incoming_empty = incoming.quota.is_empty();

        self.merge_account_metadata(
            incoming_source,
            incoming.email.as_deref(),
            incoming.plan_tier.as_deref(),
            incoming.ultra_tier_label.as_deref(),
            incoming.ai_credits,
            now_unix_secs,
        );
        self.source = incoming_source;

        self.normalize_and_prune_quota(prev_updated_at, now_unix_secs);
        let mut saw_non_expired_incoming = false;
        let mut retained_fresher_bucket = false;
        let mut inserted_keys: Vec<String> = Vec::new();
        for (key, mut inc_bucket) in incoming.quota {
            normalize_bucket_reset_time(&mut inc_bucket);
            if matches!(
                resolve_bucket_reset(&inc_bucket, now_unix_secs, now_unix_secs),
                BucketReset::Expired
            ) {
                continue;
            }
            saw_non_expired_incoming = true;
            if let Some(prev_bucket) = self.quota.get(&key) {
                let prev_reset = resolve_bucket_reset_unix(prev_bucket, prev_updated_at);
                let inc_reset = resolve_bucket_reset_unix(&inc_bucket, now_unix_secs);
                if let (Some(pr), Some(ir)) = (prev_reset, inc_reset) {
                    if ir.saturating_add(OLDER_RESET_TOLERANCE_SECS) < pr {
                        retained_fresher_bucket = true;
                        continue;
                    }
                    if ir.abs_diff(pr) <= ROLLOVER_RESET_ADVANCE_SECS as u64 {
                        let prev_frac =
                            effective_bucket_fraction(prev_bucket, prev_updated_at, now_unix_secs)
                                .map(|(f, _)| f);
                        let inc_frac =
                            effective_bucket_fraction(&inc_bucket, now_unix_secs, now_unix_secs)
                                .map(|(f, _)| f);
                        if let (Some(pf), Some(inf)) = (prev_frac, inc_frac) {
                            if inf > pf {
                                retained_fresher_bucket = true;
                                continue;
                            }
                        }
                    }
                }
            }
            inserted_keys.push(key.clone());
            self.quota.insert(key, inc_bucket);
        }
        let should_advance_ts =
            saw_non_expired_incoming || (incoming_source.is_live_probe() && incoming_empty);
        if should_advance_ts {
            let elapsed = now_unix_secs.saturating_sub(prev_updated_at);
            if prev_updated_at > 0 && elapsed > 0 {
                let elapsed_i64 = elapsed.min(i64::MAX as u64) as i64;
                self.quota.retain(|key, bucket| {
                    if inserted_keys.iter().any(|k| k == key)
                        || parsed_reset_time_unix(bucket).is_some()
                    {
                        return true;
                    }
                    if let Some(secs) = bucket.reset_in_seconds.filter(|&s| s > 0) {
                        let rem = secs.saturating_sub(elapsed_i64);
                        if rem <= 0 {
                            return false;
                        }
                        bucket.reset_in_seconds = Some(rem);
                    }
                    true
                });
            }
            self.updated_at = now_unix_secs;
            self.record_bucket_samples(now_unix_secs);
        }
        retained_fresher_bucket
    }

    /// Returns `true` when persisting `self` to `quota_snapshot.json` is warranted relative to `prev`
    /// (metadata/history/bucket change, fraction shift `>= 1e-4`, or `>= 60s` heartbeat elapsed).
    pub(crate) fn needs_persist(&self, prev: Option<&QuotaSnapshot>) -> bool {
        let Some(p) = prev else {
            return true;
        };
        if self.updated_at.saturating_sub(p.updated_at) >= MIN_SAMPLE_SPACING_SECS {
            return true;
        }
        if self.email != p.email
            || self.plan_tier != p.plan_tier
            || self.ultra_tier_label != p.ultra_tier_label
            || self.ai_credits != p.ai_credits
            || self.history != p.history
            || self.quota.len() != p.quota.len()
        {
            return true;
        }
        for (key, cur) in &self.quota {
            let Some(old) = p.quota.get(key) else {
                return true;
            };
            if cur.disabled != old.disabled || cur.remaining_amount != old.remaining_amount {
                return true;
            }
            let cur_reset = resolve_bucket_reset_unix(cur, self.updated_at);
            let old_reset = resolve_bucket_reset_unix(old, p.updated_at);
            let reset_changed = match (cur_reset, old_reset) {
                (None, None) => false,
                (Some(a), Some(b)) => a.abs_diff(b) > RESET_JITTER_TOLERANCE_SECS,
                _ => true,
            };
            if reset_changed {
                return true;
            }
            let frac_changed = match (cur.remaining_fraction, old.remaining_fraction) {
                (None, None) => false,
                (Some(a), Some(b)) => (a - b).abs() >= QUOTA_FRACTION_DIRTY_EPS,
                _ => true,
            };
            if frac_changed {
                return true;
            }
        }
        false
    }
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
    if let Some(reset_unix) = parsed_reset_time_unix(bucket) {
        let diff = i128::from(reset_unix) - i128::from(now_unix_secs);
        return if diff > 0 {
            BucketReset::Future {
                remaining_secs: diff.min(i128::from(u64::MAX)) as u64,
                reset_unix: Some(reset_unix),
            }
        } else {
            BucketReset::Expired
        };
    }

    let Some(secs) = bucket.reset_in_seconds.filter(|&s| s > 0) else {
        return BucketReset::None;
    };
    let elapsed = now_unix_secs
        .saturating_sub(snapshot_ts)
        .min(i64::MAX as u64) as i64;
    let rem = secs.saturating_sub(elapsed);
    if rem <= 0 {
        BucketReset::Expired
    } else {
        let base = i64::try_from(snapshot_ts).unwrap_or(i64::MAX);
        BucketReset::Future {
            remaining_secs: rem as u64,
            reset_unix: base.checked_add(secs),
        }
    }
}

/// Canonicalized capacity for an active (non-disabled, non-expired) [`QuotaBucket`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum CanonicalBucketCapacity {
    /// Remaining fraction clamped to `0.0..=1.0` (including Proto3 omitted-`0.0` recovery).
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

/// Canonicalizes a [`QuotaBucket`] once against `(snapshot_ts, now_unix_secs)`, unifying
/// disabled/expired filtering, reset precedence, and Proto3 omitted-`0.0` recovery.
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
    } else if let Some(amt) = bucket.remaining_amount.filter(|&a| a >= 0) {
        CanonicalBucketCapacity::Amount(amt)
    } else if bucket.remaining_fraction.is_none()
        && bucket.remaining_amount.is_none()
        && remaining_reset_secs.is_some()
    {
        // Proto3 omits 0.0 float fields; an active future reset with absent fraction means 0% remaining.
        CanonicalBucketCapacity::Fraction(0.0)
    } else {
        return None;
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

/// Resolves a bucket's effective remaining fraction and reset timestamp for sample history.
pub(crate) fn effective_bucket_fraction(
    bucket: &QuotaBucket,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> Option<(f64, Option<i64>)> {
    let canon = canonicalize_bucket(bucket, snapshot_ts, now_unix_secs)?;
    match canon.capacity {
        CanonicalBucketCapacity::Fraction(frac) => Some((frac, canon.reset_unix)),
        CanonicalBucketCapacity::Amount(_) => None,
    }
}

pub(crate) fn resolve_bucket_reset_unix(bucket: &QuotaBucket, snapshot_ts: u64) -> Option<i64> {
    if let Some(ts) = parsed_reset_time_unix(bucket) {
        return Some(ts);
    }
    let base = i64::try_from(snapshot_ts).unwrap_or(i64::MAX);
    bucket
        .reset_in_seconds
        .filter(|&s| s > 0)
        .and_then(|s| base.checked_add(s))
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
    let path = quota_snapshot_path(cache_dir);
    let (bytes, _) = match read_bounded_regular_file(&path, MAX_QUOTA_SNAPSHOT_BYTES) {
        Ok(read) => read,
        Err(BoundedReadError::Missing) => return Ok(None),
        Err(BoundedReadError::Symlink) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to read symlinked quota_snapshot.json",
            ));
        }
        Err(BoundedReadError::NotAFile) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "quota_snapshot.json is not a regular file",
            ));
        }
        Err(BoundedReadError::Oversized(size)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("quota_snapshot.json exceeds {MAX_QUOTA_SNAPSHOT_BYTES} bytes ({size})"),
            ));
        }
        Err(BoundedReadError::Io(e)) => return Err(e),
    };
    serde_json::from_slice::<QuotaSnapshot>(&bytes)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Atomically persists `snapshot` to `<cache_dir>/quota_snapshot.json` via
/// `atomic_write_cache_preserving_mode`, rejecting symlinks/non-regular targets and payloads `> 64 KiB`.
pub fn save_quota_snapshot(cache_dir: &Path, snapshot: &QuotaSnapshot) -> io::Result<()> {
    let path = quota_snapshot_path(cache_dir);
    if !is_safe_cache_target(&path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to overwrite symlink or non-regular quota_snapshot.json",
        ));
    }

    let mut bytes =
        serde_json::to_vec(snapshot).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if bytes.len() as u64 > MAX_QUOTA_SNAPSHOT_BYTES {
        let mut trimmed = snapshot.clone();
        trimmed.history.clear();
        bytes = serde_json::to_vec(&trimmed)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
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

    atomic_write_cache_preserving_mode(&path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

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
        let rate = hist.burn_rate_pct_per_hr().unwrap();
        assert!((rate - 20.0).abs() < 1e-6);

        let will_exhaust = hist.project_depletion(60.0, Some(14_400));
        assert_eq!(will_exhaust.eta_secs, Some(10_800));
        assert_eq!(will_exhaust.will_exhaust_before_reset, Some(true));

        let safe = hist.project_depletion(60.0, Some(7_200));
        assert_eq!(safe.eta_secs, Some(10_800));
        assert_eq!(safe.will_exhaust_before_reset, Some(false));
    }

    #[test]
    fn bucket_history_resets_on_rollover_and_caps_ring_at_16_points() {
        let mut hist = BucketHistory::default();
        let reset = Some(19_000);
        hist.record_sample(1_000, 1.00, reset);
        hist.record_sample(1_120, 0.98, reset);
        hist.record_sample(1_240, 0.96, reset);
        hist.record_sample(1_360, 0.94, reset);
        hist.record_sample(1_480, 0.92, reset);
        hist.record_sample(1_600, 0.90, reset);
        hist.record_sample(1_720, 0.88, reset);
        hist.record_sample(1_840, 0.86, reset);
        hist.record_sample(1_960, 0.84, reset);
        hist.record_sample(2_080, 0.82, reset);
        hist.record_sample(2_200, 0.80, reset);
        hist.record_sample(2_320, 0.78, reset);
        hist.record_sample(2_440, 0.76, reset);
        hist.record_sample(2_560, 0.74, reset);
        hist.record_sample(2_680, 0.72, reset);
        hist.record_sample(2_800, 0.70, reset);
        hist.record_sample(2_920, 0.68, reset);
        hist.record_sample(3_040, 0.66, reset);
        assert_eq!(hist.samples.len(), MAX_HISTORY_SAMPLES);
        assert_eq!(hist.samples.first().unwrap().ts, 1_240);
        assert_eq!(hist.samples.last().unwrap().ts, 3_040);

        // Reset time advances significantly -> clears ring.
        hist.record_sample(5_000, 0.95, Some(37_000));
        assert_eq!(hist.samples.len(), 1);
        assert_eq!(hist.reset_unix, Some(37_000));
        assert!((hist.samples[0].remaining_fraction - 0.95).abs() < 1e-9);

        // Within the same active reset window, upward fraction jump (e.g. stale sibling) does NOT clear ring.
        hist.record_sample(5_600, 0.70, Some(37_000));
        assert_eq!(hist.samples.len(), 2);
        hist.record_sample(6_200, 0.90, Some(37_000));
        assert_eq!(hist.samples.len(), 3);
        assert!((hist.samples[0].remaining_fraction - 0.95).abs() < 1e-9);

        // Without a known reset window, upward fraction jump still clears the ring.
        let mut unknown_reset = BucketHistory::default();
        unknown_reset.record_sample(1_000, 0.70, None);
        unknown_reset.record_sample(1_600, 0.95, None);
        assert_eq!(unknown_reset.samples.len(), 1);
        assert!((unknown_reset.samples[0].remaining_fraction - 0.95).abs() < 1e-9);
    }

    #[test]
    fn merge_observation_clears_ultra_label_on_tier_downgrade_and_preserves_when_absent() {
        let mut snap = QuotaSnapshot {
            updated_at: 1_000,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".to_string()),
            ultra_tier_label: Some("20x".to_string()),
            email: Some("dev@example.com".to_string()),
            ..Default::default()
        };

        // Update without plan_tier preserves existing tier and ultra label.
        let partial = QuotaSnapshot {
            updated_at: 1_100,
            source: QuotaSource::Stdin,
            plan_tier: None,
            ultra_tier_label: None,
            email: Some("dev@example.com".to_string()),
            ..Default::default()
        };
        snap.merge_quota_observation(partial, 1_100);
        assert_eq!(snap.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));

        // Tier downgrade to Pro with ultra_tier_label=None clears stale "20x".
        let downgrade = QuotaSnapshot {
            updated_at: 1_200,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Pro".to_string()),
            ultra_tier_label: None,
            email: Some("dev@example.com".to_string()),
            ..Default::default()
        };
        snap.merge_quota_observation(downgrade, 1_200);
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(snap.ultra_tier_label, None);
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Pro"));
    }

    #[test]
    fn snapshot_roundtrip_persists_fields_and_rejects_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut snap = QuotaSnapshot {
            updated_at: 1_700_000_000,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".to_string()),
            ultra_tier_label: Some("20x".to_string()),
            email: Some("dev@example.com".to_string()),
            ai_credits: Some(420),
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.75),
                    reset_in_seconds: Some(12_000),
                    ..Default::default()
                },
            )]),
            history: BTreeMap::new(),
        };
        snap.record_bucket_samples(1_700_000_000);
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));

        save_quota_snapshot(dir.path(), &snap).unwrap();
        let loaded = load_quota_snapshot(dir.path()).unwrap().unwrap();
        assert_eq!(loaded.updated_at, 1_700_000_000);
        assert_eq!(loaded.source, QuotaSource::HubRpc);
        assert_eq!(loaded.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(loaded.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(loaded.email.as_deref(), Some("dev@example.com"));
        assert_eq!(loaded.ai_credits, Some(420));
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
        assert_eq!(
            save_quota_snapshot(dir.path(), &QuotaSnapshot::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn merge_observation_rejects_expired_and_stale_sibling_higher_fraction_without_wiping_history()
    {
        let now = 1_796_300_000u64;
        let active_reset = "2026-12-04T00:00:00Z";
        let expired_reset = "2026-12-02T00:00:00Z";

        let mut snap = QuotaSnapshot {
            updated_at: now - 1_800,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_time: Some(active_reset.to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        snap.record_bucket_samples(now - 1_800);

        // Consume quota down to 0.50 in same active window -> 2 history samples.
        let consumed = QuotaSnapshot {
            updated_at: now - 600,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.50),
                    reset_time: Some(active_reset.to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        snap.merge_quota_observation(consumed, now - 600);
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.50));
        assert_eq!(snap.history["gemini-5h"].samples.len(), 2);

        // Stale sibling sends higher remaining_fraction (0.78) on same reset window + expired 3p-5h
        // + epoch sentinel 1970-01-01T00:00:00Z on untouched bucket.
        let stale_sibling = QuotaSnapshot {
            updated_at: now,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([
                (
                    "gemini-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.78),
                        reset_time: Some(active_reset.to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "gemini-weekly".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.90),
                        reset_time: Some(expired_reset.to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "3p-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(1.0),
                        reset_time: Some("1970-01-01T00:00:00Z".to_string()),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };
        snap.merge_quota_observation(stale_sibling, now);

        // Fresher 0.50 fraction is retained, expired gemini-weekly is ignored, and ring buffer is intact.
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.50));
        assert!(!snap.quota.contains_key("gemini-weekly"));
        assert_eq!(snap.quota["3p-5h"].reset_time, None);
        assert_eq!(snap.history["3p-5h"].reset_unix, None);
        assert_eq!(snap.history["gemini-5h"].samples.len(), 3);
        assert!((snap.history["gemini-5h"].samples[0].remaining_fraction - 0.80).abs() < 1e-9);
        assert!((snap.history["gemini-5h"].samples[2].remaining_fraction - 0.50).abs() < 1e-9);

        // An idle sibling with 100%-expired buckets must not refresh updated_at or trigger persistence.
        let before_all_expired = snap.clone();
        let all_expired_sibling = QuotaSnapshot {
            updated_at: now + 300,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([(
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.95),
                    reset_time: Some(expired_reset.to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        let retained = snap.merge_quota_observation(all_expired_sibling, now + 300);
        assert!(!retained);
        assert_eq!(snap.updated_at, now);
        assert!(!snap.needs_persist(Some(&before_all_expired)));
    }

    #[test]
    fn merge_observation_decrements_relative_countdown_on_retained_buckets() {
        let t0 = 1_796_300_000u64;
        let mut snap = QuotaSnapshot {
            updated_at: t0,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([
                (
                    "rel-live".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.50),
                        reset_in_seconds: Some(600),
                        ..Default::default()
                    },
                ),
                (
                    "rel-expiring".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.40),
                        reset_in_seconds: Some(100),
                        ..Default::default()
                    },
                ),
            ]),
            ..Default::default()
        };

        // Another bucket arrives at t0 + 120; retained relative buckets decrement by 120s.
        let incoming = QuotaSnapshot {
            updated_at: t0 + 120,
            source: QuotaSource::Stdin,
            email: Some("dev@example.com".to_string()),
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(3_600),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        snap.merge_quota_observation(incoming, t0 + 120);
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

        // Valid absolute reset_time overrides stale snapshot-time reset_in_seconds (18_000).
        let both = QuotaBucket {
            remaining_fraction: Some(0.75),
            reset_in_seconds: Some(18_000),
            reset_time: Some("2026-11-18T12:00:00Z".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_bucket_reset(&both, t0, now),
            BucketReset::Future {
                remaining_secs: 3_600,
                reset_unix: Some(reset_unix),
            },
            "valid reset_time must win over stale reset_in_seconds"
        );

        // Valid absolute reset_time also overrides stale zero reset_in_seconds.
        let zero_rel = QuotaBucket {
            remaining_fraction: Some(0.50),
            reset_in_seconds: Some(0),
            reset_time: Some("2026-11-18T12:00:00Z".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_bucket_reset(&zero_rel, t0, now),
            BucketReset::Future {
                remaining_secs: 3_600,
                reset_unix: Some(reset_unix),
            },
            "valid reset_time must win over zero reset_in_seconds"
        );

        // Relative-only bucket ages by (now - snapshot_ts) and expires once elapsed.
        let rel_only = QuotaBucket {
            remaining_fraction: Some(0.60),
            reset_in_seconds: Some(7_200),
            ..Default::default()
        };
        assert_eq!(
            resolve_bucket_reset(&rel_only, t0, t0 + 120),
            BucketReset::Future {
                remaining_secs: 7_080,
                reset_unix: Some((t0 as i64) + 7_200),
            },
            "relative reset_in_seconds must subtract snapshot age"
        );
        assert_eq!(
            resolve_bucket_reset(&rel_only, t0, t0 + 7_200),
            BucketReset::Expired,
            "relative reset_in_seconds must expire once snapshot age reaches countdown"
        );

        // Proto3 omitted 0.0 recovery via canonicalize_bucket.
        let proto3_zero = QuotaBucket {
            reset_time: Some("2026-11-18T12:00:00Z".to_string()),
            ..Default::default()
        };
        let canon = canonicalize_bucket(&proto3_zero, t0, now)
            .expect("omitted fraction with future reset should recover 0.0");
        assert_eq!(
            canon.capacity,
            CanonicalBucketCapacity::Fraction(0.0),
            "proto3 omitted fraction must canonicalize to 0.0"
        );
        assert_eq!(
            canon.remaining_reset_secs,
            Some(3_600),
            "proto3 zero bucket must carry resolved countdown"
        );
    }

    #[test]
    fn quota_snapshot_lifecycle_splits_metadata_updates_and_preserves_ultra_and_agy_cli_metadata() {
        let t0 = 1_795_000_000u64;
        let mut snap = QuotaSnapshot {
            updated_at: t0,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".to_string()),
            ultra_tier_label: Some("20x".to_string()),
            email: Some("ultra@example.com".to_string()),
            ai_credits: Some(900),
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            )]),
            history: BTreeMap::new(),
        };

        // Stdin metadata-only tick with "Pro" preserves Ultra 20x and does NOT advance updated_at.
        let changed = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("ultra@example.com"),
            Some("Pro"),
            None,
            None,
            t0 + 600,
        );
        assert!(!changed, "matching stdin Pro metadata should be a no-op");
        assert_eq!(
            snap.updated_at, t0,
            "metadata update must not advance updated_at"
        );
        assert_eq!(
            snap.display_plan_tier().as_deref(),
            Some("Ultra 20x"),
            "stdin Pro must preserve cached Ultra 20x multiplier"
        );

        // AgyCli bucket observation updates buckets and updated_at without clobbering cached metadata.
        let cli_obs = QuotaSnapshot {
            updated_at: t0 + 900,
            source: QuotaSource::AgyCli,
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.65),
                    reset_time: Some("2026-11-18T14:00:00Z".to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        snap.merge_quota_observation(cli_obs, t0 + 900);
        assert_eq!(
            snap.source,
            QuotaSource::AgyCli,
            "source should update to AgyCli"
        );
        assert_eq!(
            snap.updated_at,
            t0 + 900,
            "fresh AgyCli buckets should advance updated_at"
        );
        assert_eq!(
            snap.email.as_deref(),
            Some("ultra@example.com"),
            "AgyCli merge must preserve cached email"
        );
        assert_eq!(
            snap.display_plan_tier().as_deref(),
            Some("Ultra 20x"),
            "AgyCli merge must preserve cached Ultra 20x tier"
        );
        assert_eq!(
            snap.ai_credits,
            Some(900),
            "AgyCli merge must preserve cached ai_credits"
        );
        assert_eq!(
            snap.quota["gemini-5h"].remaining_fraction,
            Some(0.65),
            "AgyCli bucket fraction should be merged"
        );

        // Stdin "Free" downgrade clears stale Ultra multiplier without advancing updated_at.
        let downgraded = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("ultra@example.com"),
            Some("Free"),
            None,
            None,
            t0 + 1_200,
        );
        assert!(downgraded, "tier change to Free must report dirty");
        assert_eq!(
            snap.updated_at,
            t0 + 900,
            "metadata downgrade must not bump bucket timestamp"
        );
        assert_eq!(
            snap.plan_tier.as_deref(),
            Some("Free"),
            "plan_tier should update to Free"
        );
        assert_eq!(
            snap.ultra_tier_label, None,
            "ultra_tier_label must clear on downgrade"
        );

        // Account conflict resets buckets, tier, and credits.
        let switched = snap.merge_account_metadata(
            QuotaSource::Stdin,
            Some("other@example.com"),
            Some("Pro"),
            None,
            None,
            t0 + 1_500,
        );
        assert!(switched, "account switch must report dirty");
        assert!(
            snap.quota.is_empty(),
            "account switch must clear cached buckets"
        );
        assert_eq!(
            snap.ai_credits, None,
            "account switch must clear cached credits"
        );
        assert_eq!(
            snap.email.as_deref(),
            Some("other@example.com"),
            "email should switch"
        );
    }
}
