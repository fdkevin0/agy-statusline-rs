//! Statusline-specific payload metric derivation (cache hit rate, context tokens, and model-aware quota lookup).

use std::collections::BTreeMap;

pub(crate) use crate::agy::quota::view::{
    classify_credit_severity, format_quota_pct, resolve_primary_credit_from_map, CreditSeverity,
    CreditView, QuotaCapacity, QuotaSeverity, QuotaWindowView,
};
#[cfg(test)]
use crate::agy::quota::view::{
    resolve_credit_views, summarize_quota_pools_with_history, QuotaPoolKind,
};
use crate::agy::quota::{BucketHistory, QuotaBucket};
use crate::statusline::{ResolvedModel, StatuslinePayload};
/// Computes prompt cache hit percentage and cached token count from `current_usage`.
///
/// Includes `cache_creation_input_tokens` (when present) in the denominator so
/// incremental cache writes are accurately accounted for.
pub(crate) fn valid_cache_usage(payload: &StatuslinePayload) -> Option<(f64, u64)> {
    let u = payload.context_window.as_ref()?.current_usage?;
    let read = u.cache_read_input_tokens?;
    let input = u.input_tokens.unwrap_or(0);
    let create = u.cache_creation_input_tokens.unwrap_or(0);
    if input < 0 || read < 0 || create < 0 {
        return None;
    }
    let total = (input as f64) + (read as f64) + (create as f64);
    (total > 0.0).then(|| (100.0 * (read as f64) / total, read as u64))
}

/// Returns total active context tokens from `current_usage`.
pub(crate) fn current_context_tokens(payload: &StatuslinePayload) -> Option<u64> {
    let u = payload.context_window.as_ref()?.current_usage?;
    let fields = [
        u.input_tokens,
        u.cache_read_input_tokens,
        u.cache_creation_input_tokens,
    ];
    fields.iter().any(Option::is_some).then(|| {
        fields.into_iter().fold(0u64, |acc, v| {
            acc.saturating_add(v.unwrap_or(0).max(0) as u64)
        })
    })
}

/// Parses AGY's `AGY_CLI_AUTO_COMPACT_OVERRIDE` value (`700000`, `800K`, `0.5M`, or `80%`)
/// and clamps it to `window_size` when known (`AGY >= 1.5.15`).
pub(crate) fn parse_auto_compact_override(raw: &str, window_size: Option<u64>) -> Option<u64> {
    let trimmed = raw.trim();
    let win = window_size.filter(|&w| w > 0);
    let parsed = if let Some(s) = trimmed.strip_suffix('%') {
        let pct = s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|p| p.is_finite() && *p > 0.0 && *p <= 100.0)?;
        round_positive_u64((win? as f64) * (pct / 100.0))?
    } else if let Some(s) = trimmed.strip_suffix(['K', 'k']) {
        parse_scaled_token_count(s, 1_000.0)?
    } else if let Some(s) = trimmed.strip_suffix(['M', 'm']) {
        parse_scaled_token_count(s, 1_000_000.0)?
    } else {
        trimmed.parse::<u64>().ok().filter(|&v| v > 0)?
    };
    Some(win.map_or(parsed, |w| parsed.min(w)))
}

fn parse_scaled_token_count(num_str: &str, multiplier: f64) -> Option<u64> {
    let val = num_str
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    round_positive_u64(val * multiplier)
}

/// Converts a positive finite `f64` within the exact IEEE-754 integer range (`< 2^53`) to `u64`.
fn round_positive_u64(val: f64) -> Option<u64> {
    const MAX_EXACT_F64_INT: f64 = (1u64 << 53) as f64;
    let rounded = val.round();
    (1.0..MAX_EXACT_F64_INT)
        .contains(&rounded)
        .then_some(rounded as u64)
}

/// Resolves the effective context compaction budget in tokens:
/// explicit `AGY_CLI_AUTO_COMPACT_OVERRIDE` (clamped to `window_size`),
/// falling back to SQLite `gen_metadata.max_context_tokens`, then `window_size`.
pub(crate) fn resolve_effective_context_limit(
    window_size: Option<u64>,
    db_max_context: Option<u64>,
    env_override: Option<&str>,
) -> Option<u64> {
    let win = window_size.filter(|&v| v > 0);
    env_override
        .and_then(|raw| parse_auto_compact_override(raw, win))
        .or_else(|| db_max_context.filter(|&v| v > 0))
        .or(win)
}

/// Resolves both the active short-window (`< 24h`) and multi-day (`>= 24h`) quota buckets
/// against an explicit `quota` map, `snapshot_ts`, and optional sample `history`.
pub(crate) fn resolve_quota_views_for_map(
    model: Option<&ResolvedModel>,
    quota: &BTreeMap<String, QuotaBucket>,
    history: Option<&BTreeMap<String, BucketHistory>>,
    snapshot_ts: u64,
    now_unix_secs: u64,
) -> (Option<QuotaWindowView>, Option<QuotaWindowView>) {
    crate::agy::quota::view::resolve_quota_views_for_model(
        model.and_then(|m| m.quota_id.as_deref()),
        model.and_then(|m| m.display_name.as_deref()),
        quota,
        history,
        snapshot_ts,
        now_unix_secs,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agy::db::OrchestratorPhase;
    use crate::agy::quota::view::parse_window_token;
    use crate::statusline::{ContextWindow, CurrentUsage, ModelEffort, ModelInfo};
    use std::collections::BTreeMap;

    const SECS_PER_DAY: u64 = crate::sys::time::SECS_PER_DAY as u64;

    fn bucket_pct(frac: f64, reset_secs: i64) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(frac),
            reset_in_seconds: Some(reset_secs),
            ..Default::default()
        }
    }

    fn bucket_rfc(frac: f64, rfc: &str) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(frac),
            reset_time: Some(rfc.to_string()),
            ..Default::default()
        }
    }

    fn bucket_credits(amt: i64, reset_secs: Option<i64>) -> QuotaBucket {
        QuotaBucket {
            remaining_amount: Some(amt),
            reset_in_seconds: reset_secs,
            ..Default::default()
        }
    }

    fn bucket_disabled(frac: f64, reset_secs: i64) -> QuotaBucket {
        QuotaBucket {
            remaining_fraction: Some(frac),
            reset_in_seconds: Some(reset_secs),
            disabled: Some(true),
            ..Default::default()
        }
    }

    fn quota_map<const N: usize>(
        entries: [(&str, QuotaBucket); N],
    ) -> BTreeMap<String, QuotaBucket> {
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect()
    }

    fn payload_usage(
        input_tokens: Option<i64>,
        output_tokens: Option<i64>,
        cache_read_input_tokens: Option<i64>,
        cache_creation_input_tokens: Option<i64>,
    ) -> StatuslinePayload {
        StatuslinePayload {
            context_window: Some(ContextWindow {
                current_usage: Some(CurrentUsage {
                    input_tokens,
                    output_tokens,
                    cache_read_input_tokens,
                    cache_creation_input_tokens,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn payload_quota(
        id: Option<&str>,
        display: Option<&str>,
        quota: BTreeMap<String, QuotaBucket>,
    ) -> StatuslinePayload {
        StatuslinePayload {
            model: (id.is_some() || display.is_some()).then(|| ModelInfo {
                id: id.map(str::to_string),
                display_name: display.map(str::to_string),
                effort: None,
            }),
            quota: Some(quota),
            ..Default::default()
        }
    }

    fn resolve_quota_views(
        payload: &StatuslinePayload,
        now_unix_secs: u64,
    ) -> (Option<QuotaWindowView>, Option<QuotaWindowView>) {
        let model = payload.model.as_ref().and_then(ResolvedModel::from_payload);
        payload.quota.as_ref().map_or((None, None), |q| {
            resolve_quota_views_for_map(model.as_ref(), q, None, now_unix_secs, now_unix_secs)
        })
    }

    fn pct_of(view: &QuotaWindowView) -> f64 {
        match view.capacity {
            QuotaCapacity::Percent { remaining_pct, .. } => remaining_pct,
            QuotaCapacity::Credits(amt) => panic!("expected Percent capacity, got Credits({amt})"),
        }
    }

    fn credits_of(view: &QuotaWindowView) -> Option<i64> {
        match view.capacity {
            QuotaCapacity::Credits(amt) => Some(amt),
            QuotaCapacity::Percent { .. } => None,
        }
    }

    fn pace_behind_of(view: &QuotaWindowView) -> bool {
        match view.capacity {
            QuotaCapacity::Percent { pace_behind, .. } => pace_behind,
            QuotaCapacity::Credits(_) => false,
        }
    }

    fn will_exhaust_of(view: &QuotaWindowView) -> bool {
        match view.capacity {
            QuotaCapacity::Percent {
                will_exhaust_before_reset,
                ..
            } => will_exhaust_before_reset,
            QuotaCapacity::Credits(_) => false,
        }
    }

    fn burn_rate_of(view: &QuotaWindowView) -> Option<f64> {
        match view.capacity {
            QuotaCapacity::Percent { burn, .. } => burn.burn_rate_pct_per_hr,
            QuotaCapacity::Credits(_) => None,
        }
    }

    fn eta_secs_of(view: &QuotaWindowView) -> Option<i64> {
        match view.capacity {
            QuotaCapacity::Percent { burn, .. } => burn.eta_secs,
            QuotaCapacity::Credits(_) => None,
        }
    }

    fn resolve_5h(payload: &StatuslinePayload, now: u64) -> Option<QuotaWindowView> {
        resolve_quota_views(payload, now).0
    }

    fn resolve_weekly(payload: &StatuslinePayload, now: u64) -> Option<QuotaWindowView> {
        resolve_quota_views(payload, now).1
    }

    fn assert_label_pct(view: &QuotaWindowView, label: &str, pct: f64) {
        assert_eq!(view.label, label);
        assert!((pct_of(view) - pct).abs() < 1e-6);
    }

    #[test]
    fn cache_usage_accounts_for_cache_creation_and_missing_field() {
        let with_create = payload_usage(Some(200), Some(50), Some(800), Some(1000));
        assert_eq!(valid_cache_usage(&with_create), Some((40.0, 800)));

        let without_create = payload_usage(Some(200), None, Some(800), None);
        assert_eq!(valid_cache_usage(&without_create), Some((80.0, 800)));
    }

    #[test]
    fn resolves_auto_compact_override_formats_and_clamps_to_window() {
        assert_eq!(
            parse_auto_compact_override("700000", Some(1_000_000)),
            Some(700_000)
        );
        assert_eq!(
            parse_auto_compact_override(" 800K ", Some(1_000_000)),
            Some(800_000)
        );
        assert_eq!(
            parse_auto_compact_override("0.5m", Some(1_000_000)),
            Some(500_000)
        );
        assert_eq!(
            parse_auto_compact_override("80%", Some(1_000_000)),
            Some(800_000)
        );
        assert_eq!(
            parse_auto_compact_override("2M", Some(1_000_000)),
            Some(1_000_000)
        );
        assert_eq!(parse_auto_compact_override("700000", None), Some(700_000));
        assert_eq!(parse_auto_compact_override("80%", None), None);
        assert_eq!(parse_auto_compact_override("0", Some(1_000_000)), None);
        assert_eq!(parse_auto_compact_override("120%", Some(1_000_000)), None);
        assert_eq!(parse_auto_compact_override("bogus", Some(1_000_000)), None);

        assert_eq!(
            resolve_effective_context_limit(Some(1_000_000), Some(900_000), Some("800K")),
            Some(800_000)
        );
        assert_eq!(
            resolve_effective_context_limit(Some(1_000_000), Some(900_000), Some("invalid")),
            Some(900_000)
        );
        assert_eq!(
            resolve_effective_context_limit(Some(1_000_000), None, None),
            Some(1_000_000)
        );
    }

    #[test]
    fn quota_resolution_selects_model_bucket_and_pace_warning() {
        let quota = quota_map([
            ("acme-5h", bucket_pct(0.40, 14_400)), // 80% time left vs 40% quota -> behind pace
            ("3p-5h", bucket_pct(0.90, 11_400)),
            ("acme-tier1-wtu-weekly", bucket_pct(0.9378, 560_580)),
        ]);

        let acme = payload_quota(
            Some("Acme 4 Tier1 (Medium)"),
            Some("Acme 4 Tier1 (Medium)"),
            quota.clone(),
        );
        let q5 = resolve_5h(&acme, 0).unwrap();
        assert_label_pct(&q5, "5h", 40.0);
        assert_eq!(q5.reset_compact.as_deref(), Some("4h"));
        assert!(pace_behind_of(&q5));

        let qw = resolve_weekly(&acme, 0).unwrap();
        assert_eq!(qw.label, "tier1");
        assert_eq!(qw.reset_compact.as_deref(), Some("6d11h"));
        assert!(!pace_behind_of(&qw));

        let third_party = payload_quota(Some("vendorx-large-4"), Some("VendorX Large 4"), quota);
        let q3p = resolve_5h(&third_party, 0).unwrap();
        assert_eq!(q3p.label, "3p 5h");
        assert_eq!(q3p.reset_compact.as_deref(), Some("3h10m"));
        assert!(!pace_behind_of(&q3p));
    }

    #[test]
    fn formats_sub_one_percent_quota_without_false_zero() {
        assert_eq!(format_quota_pct(0.0), "0%");
        assert_eq!(format_quota_pct(0.0001), "<0.1%");
        assert_eq!(format_quota_pct(0.05), "<0.1%");
        assert_eq!(format_quota_pct(0.099), "<0.1%");
        assert_eq!(format_quota_pct(0.1), "0.1%");
        assert_eq!(format_quota_pct(0.4), "0.4%");
        assert_eq!(format_quota_pct(0.44), "0.4%");
        assert_eq!(format_quota_pct(0.94), "0.9%");
        assert_eq!(format_quota_pct(1.0), "1%");
        assert_eq!(format_quota_pct(84.4), "84%");
        assert_eq!(format_quota_pct(93.78), "94%");
        assert_eq!(format_quota_pct(100.0), "100%");
    }

    #[test]
    fn reset_time_fallback_handles_z_and_offset_and_pace_behind() {
        // Target reset is 2026-11-18T12:00:00Z (1_795_003_200); now is 4h earlier (14_400s).
        let now = 1_795_003_200 - 14_400;
        let payload = payload_quota(
            Some("acme-4-base"),
            None,
            quota_map([
                ("acme-5h", bucket_rfc(0.40, "2026-11-18T12:00:00Z")),
                ("acme-weekly", bucket_rfc(0.80, "2026-11-18T20:00:00+08:00")),
            ]),
        );

        let q5 = resolve_5h(&payload, now).unwrap();
        assert_eq!(q5.reset_compact.as_deref(), Some("4h"));
        assert!(pace_behind_of(&q5));

        let qw = resolve_weekly(&payload, now).unwrap();
        assert_eq!(qw.reset_compact.as_deref(), Some("4h"));
        assert!(!pace_behind_of(&qw));
    }

    #[test]
    fn expired_negative_or_zero_reset_emits_no_timer_and_disabled_is_ignored() {
        let now = 1_795_003_200;
        let payload = payload_quota(
            None,
            None,
            quota_map([
                // Positive reset_time <= now is treated as expired and ignored.
                (
                    "acme-expired-5h",
                    QuotaBucket {
                        reset_in_seconds: Some(0),
                        ..bucket_rfc(0.05, "2026-11-18T12:00:00Z")
                    },
                ),
                // Epoch sentinel 1970-01-01T00:00:00Z normalizes to None and renders without timer.
                (
                    "acme-5h",
                    QuotaBucket {
                        reset_in_seconds: Some(-12),
                        ..bucket_rfc(0.10, "1970-01-01T00:00:00Z")
                    },
                ),
                // Zero relative reset_in_seconds without reset_time renders without timer.
                ("acme-weekly", bucket_pct(0.10, 0)),
                ("acme-disabled-5h", bucket_disabled(0.01, 600)),
            ]),
        );

        let q5 = resolve_5h(&payload, now).unwrap();
        assert_label_pct(&q5, "5h", 10.0);
        assert_eq!(q5.reset_compact, None);
        assert!(!pace_behind_of(&q5));

        let qw = resolve_weekly(&payload, now).unwrap();
        assert_eq!(qw.reset_compact, None);
        assert!(!pace_behind_of(&qw));

        let expired_only = payload_quota(
            None,
            None,
            quota_map([("acme-5h", bucket_rfc(0.42, "2026-11-18T12:00:00Z"))]),
        );
        assert_eq!(resolve_5h(&expired_only, now), None);
    }

    #[test]
    fn token_affinity_routes_qualifiers_3p_dynamic_windows_and_credits() {
        let base_quota = quota_map([
            ("acme-5h", bucket_pct(0.80, 3_600)),
            ("acme-weekly", bucket_pct(0.70, 86_400)),
            ("acme-tier1-wtu-weekly", bucket_pct(0.60, 86_400)),
            ("3p-5h", bucket_pct(0.004, 1_800)),
            ("3p-weekly", bucket_pct(0.50, 172_800)),
        ]);

        // Model without tier1 qualifier picks acme-weekly (7d), not tier1.
        let base_model =
            payload_quota(Some("acme-4-base"), Some("Acme 4 Base"), base_quota.clone());
        assert_eq!(resolve_weekly(&base_model, 0).unwrap().label, "7d");
        assert_eq!(resolve_5h(&base_model, 0).unwrap().label, "5h");

        // Model with qualifier token in display_name matches acme-tier1-wtu-weekly dynamically.
        let qualified = payload_quota(None, Some("Orchestrator (Tier1)"), base_quota.clone());
        assert_eq!(resolve_weekly(&qualified, 0).unwrap().label, "tier1");
        assert_eq!(resolve_5h(&qualified, 0).unwrap().label, "5h");

        // Arbitrary unknown third-party model picks 3p buckets automatically.
        let unknown_3p = payload_quota(Some("deepseek-r1"), Some("DeepSeek R1"), base_quota);
        let g5 = resolve_5h(&unknown_3p, 0).unwrap();
        assert_eq!(g5.label, "3p 5h");
        assert_eq!(format_quota_pct(pct_of(&g5)), "0.4%");
        assert_eq!(resolve_weekly(&unknown_3p, 0).unwrap().label, "3p 7d");

        // Custom 24h / 1h / credit-only buckets work dynamically.
        let custom = payload_quota(
            Some("acme-pro"),
            None,
            quota_map([
                ("acme-hourly", bucket_credits(450, Some(1_200))),
                ("acme-24h", bucket_pct(0.62, 43_200)),
            ]),
        );
        let c_short = resolve_5h(&custom, 0).unwrap();
        assert_eq!(c_short.label, "1h");
        assert_eq!(credits_of(&c_short), Some(450));
        assert!(!pace_behind_of(&c_short));
        assert_eq!(resolve_weekly(&custom, 0).unwrap().label, "24h");
    }

    #[test]
    fn dynamic_scan_picks_tightest_matching_bucket_without_cross_binding() {
        let quota = quota_map([
            ("acme-fast-5h", bucket_pct(0.65, 7_200)),
            ("acme-pro-5h", bucket_pct(0.12, 3_600)),
            ("3p-vendor-5h", bucket_pct(0.01, 900)),
            ("3p-alpha-weekly", bucket_pct(0.22, 86_400)),
            ("3p-beta-weekly", bucket_pct(0.55, 86_400)),
            ("acme-base-weekly", bucket_pct(0.02, 86_400)),
        ]);

        let acme = payload_quota(Some("acme-4-other"), None, quota.clone());
        assert_label_pct(&resolve_5h(&acme, 0).unwrap(), "pro 5h", 12.0);

        let third_party = payload_quota(Some("beta/model-5-5"), None, quota);
        assert_label_pct(&resolve_weekly(&third_party, 0).unwrap(), "3p 7d", 55.0);
    }

    #[test]
    fn current_context_tokens_saturates_on_i64_max() {
        let payload = payload_usage(Some(i64::MAX), None, Some(i64::MAX), Some(i64::MAX));
        assert_eq!(current_context_tokens(&payload), Some(u64::MAX));
    }

    #[test]
    fn untouched_full_window_suppresses_rolling_reset_time_and_keeps_active_windows() {
        // 2026-11-18T12:00:00Z is 1_795_003_200; 5h earlier is 1_794_985_200.
        let now = 1_795_003_200 - 18_000;

        let untouched_exact = payload_quota(
            Some("acme-4-base"),
            None,
            quota_map([
                ("acme-5h", bucket_pct(1.0, 18_000)),
                ("acme-weekly", bucket_pct(1.0, 604_800 + 60)),
            ]),
        );
        let (q5, qw) = resolve_quota_views(&untouched_exact, now);
        let (q5, qw) = (q5.unwrap(), qw.unwrap());
        assert_eq!(
            (q5.reset_compact.as_deref(), pace_behind_of(&q5)),
            (None, false)
        );
        assert_eq!(
            (qw.reset_compact.as_deref(), pace_behind_of(&qw)),
            (None, false)
        );

        // Lower -60s boundary and RFC3339 reset_time fallback are also suppressed at 100%.
        let untouched_rfc = payload_quota(
            Some("acme-4-base"),
            None,
            quota_map([
                ("acme-5h", bucket_rfc(1.0, "2026-11-18T12:00:00Z")),
                ("acme-weekly", bucket_pct(1.0, 604_800 - 60)),
            ]),
        );
        let (q5_rfc, qw_low) = resolve_quota_views(&untouched_rfc, now);
        let (q5_rfc, qw_low) = (q5_rfc.unwrap(), qw_low.unwrap());
        assert_eq!(
            (q5_rfc.reset_compact.as_deref(), pace_behind_of(&q5_rfc)),
            (None, false)
        );
        assert_eq!(
            (qw_low.reset_compact.as_deref(), pace_behind_of(&qw_low)),
            (None, false)
        );

        // 100% bucket whose window started (> 60s elapsed) keeps reset_compact.
        let started_full = payload_quota(
            Some("acme-4-base"),
            None,
            quota_map([("acme-5h", bucket_pct(1.0, 18_000 - 120))]),
        );
        let q5_started = resolve_5h(&started_full, now).unwrap();
        assert_eq!(q5_started.reset_compact.as_deref(), Some("4h58m"));
        assert!(!pace_behind_of(&q5_started));

        // 99% bucket keeps reset_compact even when reset_in_seconds == window_secs.
        let consumed_99 = payload_quota(
            Some("acme-4-base"),
            None,
            quota_map([("acme-5h", bucket_pct(0.99, 18_000))]),
        );
        let q5_99 = resolve_5h(&consumed_99, now).unwrap();
        assert_eq!(q5_99.reset_compact.as_deref(), Some("5h"));
        assert!(!pace_behind_of(&q5_99));
    }

    #[test]
    fn parses_monthly_and_month_windows() {
        assert_eq!(
            parse_window_token("monthly"),
            Some((30 * SECS_PER_DAY, "mo".to_string()))
        );
        assert_eq!(
            parse_window_token("month"),
            Some((30 * SECS_PER_DAY, "mo".to_string()))
        );

        let acme_monthly = payload_quota(
            Some("acme-pro"),
            None,
            quota_map([("acme-monthly", bucket_pct(0.75, 15 * SECS_PER_DAY as i64))]),
        );
        assert_label_pct(&resolve_weekly(&acme_monthly, 0).unwrap(), "mo", 75.0);

        let third_party_month = payload_quota(
            Some("vendorx-pro"),
            None,
            quota_map([("3p-month", bucket_pct(0.50, 10 * SECS_PER_DAY as i64))]),
        );
        assert_label_pct(
            &resolve_weekly(&third_party_month, 0).unwrap(),
            "3p mo",
            50.0,
        );
    }

    #[test]
    fn disabled_first_party_buckets_never_cross_match_third_party() {
        let quota = quota_map([
            ("gemini-5h", bucket_disabled(0.50, 3_600)),
            ("3p-5h", bucket_pct(0.80, 7_200)),
            ("acme-tier1-weekly", bucket_disabled(0.60, 86_400)),
            ("3p-weekly", bucket_pct(0.75, 172_800)),
        ]);

        // Gemini model sees disabled `gemini-5h` -> identified as KnownProvider("gemini"), rejects `3p-*`.
        let gemini = payload_quota(Some("gemini-4-pro"), None, quota.clone());
        assert_eq!(resolve_quota_views(&gemini, 0), (None, None));

        // Qualifier-matched model sees disabled `acme-tier1-weekly` -> identified as KnownProvider("acme"), rejects `3p-*`.
        let qualified = payload_quota(None, Some("Orchestrator (Tier1)"), quota.clone());
        assert_eq!(resolve_quota_views(&qualified, 0), (None, None));

        // Third-party model still matches active `3p-5h` and `3p-weekly`.
        let third_party = payload_quota(Some("claude-sonnet-4"), None, quota);
        assert_label_pct(&resolve_5h(&third_party, 0).unwrap(), "3p 5h", 80.0);
        assert_label_pct(&resolve_weekly(&third_party, 0).unwrap(), "3p 7d", 75.0);
    }

    #[test]
    fn proto3_zero_omission_with_future_reset_resolves_to_zero_percent() {
        let now = 1_795_000_000u64;
        let payload = payload_quota(
            Some("gemini-4-pro"),
            None,
            quota_map([
                (
                    "gemini-5h",
                    QuotaBucket {
                        reset_in_seconds: Some(7_200),
                        disabled: Some(false),
                        ..Default::default()
                    },
                ),
                (
                    "gemini-weekly",
                    QuotaBucket {
                        reset_in_seconds: Some(0),
                        ..Default::default()
                    },
                ),
            ]),
        );

        let (short, weekly) = resolve_quota_views(&payload, now);
        let q5 = short.unwrap();
        assert_eq!(q5.label, "5h");
        assert_eq!(pct_of(&q5), 0.0);
        assert_eq!(credits_of(&q5), None);
        assert_eq!(q5.reset_compact.as_deref(), Some("2h"));
        assert!(pace_behind_of(&q5));
        assert!(will_exhaust_of(&q5));
        assert_eq!(weekly, None);
    }

    #[test]
    fn non_windowed_credit_buckets_classify_warning_and_critical_bands() {
        let quota = quota_map([
            ("ai_credits", bucket_credits(45, Some(86_400))),
            ("prompt_credits", bucket_credits(0, None)),
            ("flow_credits", bucket_credits(250, None)),
            ("google_one_ai", bucket_credits(-5, None)),
        ]);

        let views = resolve_credit_views(&quota, 1_700_000_000, 1_700_000_000);
        assert_eq!(views.len(), 4);
        assert_eq!(
            (
                views[0].key.as_str(),
                views[0].label.as_str(),
                views[0].severity,
                views[0].reset_compact.as_deref()
            ),
            ("ai_credits", "AI credits", CreditSeverity::Low, Some("1d"))
        );
        assert_eq!(
            (
                views[1].key.as_str(),
                views[1].label.as_str(),
                views[1].severity
            ),
            ("flow_credits", "Flow credits", CreditSeverity::Ok)
        );
        assert_eq!(
            (views[2].key.as_str(), views[2].severity),
            ("google_one_ai", CreditSeverity::Critical)
        );
        assert_eq!(
            (
                views[3].key.as_str(),
                views[3].label.as_str(),
                views[3].severity
            ),
            ("prompt_credits", "Prompt credits", CreditSeverity::Critical)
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
        let quota = quota_map([
            ("gemini-5h", bucket_pct(0.80, 10_800)),
            ("gemini-weekly", bucket_pct(0.90, 432_000)),
            ("gemini-argon-weekly", bucket_pct(0.55, 432_000)),
            ("gemini-carbon-weekly", bucket_pct(0.30, 432_000)),
            ("gemini-neon-5h", bucket_pct(0.65, 7_200)),
            ("3p-5h", bucket_pct(0.45, 7_200)),
            ("google_one_ai", bucket_credits(30, None)),
        ]);

        let summary =
            summarize_quota_pools_with_history(&quota, None, 1_700_000_000, 1_700_000_000);
        assert_eq!(summary.pools.len(), 5);
        assert_eq!(
            (
                summary.pools[0].kind,
                summary.pools[0].name.as_str(),
                summary.pools[0].short_window.is_some(),
                summary.pools[0].long_window.is_some()
            ),
            (QuotaPoolKind::ProviderBase, "Gemini", true, true)
        );
        assert_eq!(
            (
                summary.pools[1].kind,
                summary.pools[1].name.as_str(),
                summary.pools[1].long_window.is_some()
            ),
            (QuotaPoolKind::ProviderQualified, "Argon", true)
        );
        assert_eq!(
            (
                summary.pools[2].kind,
                summary.pools[2].name.as_str(),
                summary.pools[2].long_window.is_some()
            ),
            (QuotaPoolKind::ProviderQualified, "Carbon", true)
        );
        assert_eq!(
            (
                summary.pools[3].kind,
                summary.pools[3].name.as_str(),
                summary.pools[3].short_window.is_some()
            ),
            (QuotaPoolKind::ProviderQualified, "Neon", true)
        );
        assert_eq!(
            (
                summary.pools[4].kind,
                summary.pools[4].name.as_str(),
                summary.pools[4].short_window.is_some()
            ),
            (QuotaPoolKind::ThirdParty, "Claude/3P", true)
        );
        assert_eq!(summary.credits.len(), 1);
        assert_eq!(
            (
                summary.credits[0].remaining_amount,
                summary.credits[0].severity
            ),
            (30, CreditSeverity::Low)
        );
    }

    #[test]
    fn quota_view_enriches_burn_rate_eta_and_falls_back_to_linear_pace() {
        let mut hist = BucketHistory::default();
        hist.record_sample(1_000, 0.80, Some(19_000));
        hist.record_sample(4_600, 0.60, Some(19_000));
        let history_map = BTreeMap::from([("gemini-5h".to_string(), hist)]);

        let payload = payload_quota(
            Some("gemini-4"),
            None,
            quota_map([("gemini-5h", bucket_pct(0.60, 14_400))]),
        );

        let model = payload.model.as_ref().and_then(ResolvedModel::from_payload);
        let q_with_hist = resolve_quota_views_for_map(
            model.as_ref(),
            payload.quota.as_ref().unwrap(),
            Some(&history_map),
            4_600,
            4_600,
        )
        .0
        .unwrap();
        assert!((burn_rate_of(&q_with_hist).unwrap() - 20.0).abs() < 1e-6);
        assert_eq!(eta_secs_of(&q_with_hist), Some(10_800));
        assert!(will_exhaust_of(&q_with_hist));

        let q_no_hist = resolve_5h(&payload, 4_600).unwrap();
        assert_eq!(
            (burn_rate_of(&q_no_hist), eta_secs_of(&q_no_hist)),
            (None, None)
        );
        assert_eq!(will_exhaust_of(&q_no_hist), pace_behind_of(&q_no_hist));
    }

    #[test]
    fn orchestrator_custom_role_matches_carbon_and_3p_quota_pools() {
        let now = 1_000_000;
        let quota = quota_map([
            ("gemini-5h", bucket_pct(0.90, 3_600)),
            ("gemini-neon-5h", bucket_pct(0.80, 3_600)),
            ("gemini-carbon-5h", bucket_pct(0.55, 3_600)),
            ("3p-5h", bucket_pct(0.40, 3_600)),
        ]);

        let carbon_planner = ResolvedModel {
            phase: Some(OrchestratorPhase::Planner),
            display_name: Some("Gemini 4 Carbon".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: None,
        };
        let carbon_view =
            resolve_quota_views_for_map(Some(&carbon_planner), &quota, None, now, now)
                .0
                .unwrap();
        assert_label_pct(&carbon_view, "carbon 5h", 55.0);

        let claude_executor = ResolvedModel {
            phase: Some(OrchestratorPhase::Executor),
            display_name: Some("Claude Opus 5.5".to_string()),
            effort: Some(ModelEffort::Separate("high".to_string())),
            quota_id: Some("claude-opus-5-5".to_string()),
        };
        let claude_view =
            resolve_quota_views_for_map(Some(&claude_executor), &quota, None, now, now)
                .0
                .unwrap();
        assert_label_pct(&claude_view, "3p 5h", 40.0);

        // Wrapper ID alongside concrete display_name drops wrapper tokens and matches 3p-5h.
        let payload_concrete = payload_quota(
            Some("gemini-pro-orchestrator-neon"),
            Some("Claude Opus 5.5 (High)"),
            quota.clone(),
        );
        assert_label_pct(&resolve_5h(&payload_concrete, now).unwrap(), "3p 5h", 40.0);

        // Unconfigured placeholder keeps neon wrapper pool affinity.
        let payload_wrapper = payload_quota(
            Some("gemini-pro-orchestrator-neon"),
            Some("Orchestrator (Neon)"),
            quota,
        );
        assert_label_pct(&resolve_5h(&payload_wrapper, now).unwrap(), "neon 5h", 80.0);
    }
}
