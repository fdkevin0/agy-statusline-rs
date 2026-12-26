//! Statusline-specific payload metric derivation (cache hit rate, context usage, and model-aware quota lookup).

use std::collections::BTreeMap;

pub(crate) use crate::agy::quota::view::{
    classify_credit_severity, resolve_primary_credit_from_map, CreditSeverity, CreditView,
    QuotaCapacity, QuotaSeverity, QuotaWindowView,
};
#[cfg(test)]
use crate::agy::quota::view::{
    format_quota_pct, resolve_credit_views, summarize_quota_pools_with_history,
};
use crate::agy::quota::{BucketHistory, QuotaBucket};
use crate::statusline::{CurrentUsage, ResolvedModel, StatuslinePayload};

#[derive(Clone, Copy, Debug)]
pub(super) struct CacheUsage {
    pub hit_pct: f64,
    pub read_tokens: u64,
    pub large_prompt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ContextUsage {
    pub used_pct: f64,
    pub remaining_pct: f64,
    pub used_tokens: Option<u64>,
}

fn prompt_input_tokens(u: CurrentUsage) -> Option<u64> {
    let fields = [
        u.input_tokens,
        u.cache_read_input_tokens,
        u.cache_creation_input_tokens,
    ];
    let total = fields.into_iter().flatten().try_fold(0u64, |acc, v| {
        Some(acc.saturating_add(u64::try_from(v).ok()?))
    })?;
    (total > 0).then_some(total)
}

/// Include cache writes in both the hit-rate denominator and the warning threshold.
pub(super) fn valid_cache_usage(payload: &StatuslinePayload) -> Option<CacheUsage> {
    const MIN_WARNING_TOKENS: u64 = 10_000;
    let u = payload.context_window.as_ref()?.current_usage?;
    let read = u64::try_from(u.cache_read_input_tokens?).ok()?;
    let total = prompt_input_tokens(u)?;
    Some(CacheUsage {
        hit_pct: 100.0 * (read as f64) / (total as f64),
        read_tokens: read,
        large_prompt: total >= MIN_WARNING_TOKENS,
    })
}

/// AGY reports both percentages as zero before model selection. Only derive a missing value.
pub(super) fn context_usage(payload: &StatuslinePayload) -> Option<ContextUsage> {
    let window = payload.context_window.as_ref()?;
    let remaining = window
        .remaining_percentage
        .filter(|v| (0.0..=100.0).contains(v));
    let used_pct = window
        .used_percentage
        .filter(|v| v.is_finite() && *v >= 0.0)
        .or_else(|| remaining.map(|v| 100.0 - v))?;
    Some(ContextUsage {
        used_pct,
        remaining_pct: remaining.unwrap_or_else(|| (100.0 - used_pct).max(0.0)),
        used_tokens: window.current_usage.and_then(prompt_input_tokens),
    })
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
            QuotaCapacity::Credits {
                remaining_amount: amt,
            } => panic!("expected Percent capacity, got Credits({amt})"),
        }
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
        let cache = valid_cache_usage(&with_create).unwrap();
        assert_eq!((cache.hit_pct, cache.read_tokens), (40.0, 800));

        let without_create = payload_usage(Some(200), None, Some(800), None);
        assert_eq!(valid_cache_usage(&without_create).unwrap().hit_pct, 80.0);
    }

    #[test]
    fn context_usage_sums_prompt_tokens_and_rejects_zero_or_negative_usage() {
        let with_pct = |mut p: StatuslinePayload, pct| {
            p.context_window.as_mut().unwrap().used_percentage = Some(pct);
            p
        };
        let u = context_usage(&with_pct(
            payload_usage(Some(18_000), Some(500), Some(200_000), Some(1_000)),
            42.5,
        ))
        .unwrap();
        assert_eq!(
            (u.used_pct, u.remaining_pct, u.used_tokens),
            (42.5, 57.5, Some(219_000))
        );
        let zero = with_pct(payload_usage(Some(0), Some(200), Some(0), None), 0.0);
        assert_eq!(context_usage(&zero).unwrap().used_tokens, None);
        let neg = with_pct(payload_usage(Some(-1), None, Some(800), None), 10.0);
        assert_eq!(
            (
                context_usage(&neg).unwrap().used_tokens,
                valid_cache_usage(&neg).is_none()
            ),
            (None, true)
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
        assert_eq!(g5.format_remaining(), "0.4%");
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
        assert_eq!(
            c_short.capacity,
            QuotaCapacity::Credits {
                remaining_amount: 450
            }
        );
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

        // Symmetric guard: third-party model never cross-matches 1p `gemini-*` when `3p-*` is absent/disabled.
        let no_active_3p = payload_quota(
            Some("claude-opus-5-5"),
            Some("Claude Opus 5.5"),
            quota_map([
                ("gemini-5h", bucket_pct(0.85, 3_600)),
                ("gemini-weekly", bucket_pct(0.46, 172_800)),
                ("3p-5h", bucket_disabled(1.0, 0)),
            ]),
        );
        assert_eq!(resolve_quota_views(&no_active_3p, 0), (None, None));
    }

    #[test]
    fn quota_skips_missing_balances_but_renders_explicit_zero() {
        let now = 1_795_000_000u64;
        let payload = payload_quota(
            Some("gemini-4-pro"),
            None,
            quota_map([
                ("gemini-5h", bucket_pct(0.0, 7_200)),
                (
                    "gemini-weekly",
                    QuotaBucket {
                        reset_in_seconds: Some(7_200),
                        ..Default::default()
                    },
                ),
            ]),
        );

        let (short, weekly) = resolve_quota_views(&payload, now);
        let q5 = short.unwrap();
        assert_eq!(q5.label, "5h");
        assert_eq!(q5.reset_compact.as_deref(), Some("2h"));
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
        let quota = quota_map([
            ("ai_credits", bucket_credits(45, Some(86_400))),
            ("prompt_credits", bucket_credits(0, None)),
            ("flow_credits", bucket_credits(250, None)),
            ("google_one_ai", bucket_credits(-5, None)),
            ("org_prepaid_credits", QuotaBucket::default()),
        ]);

        let views: Vec<_> = resolve_credit_views(&quota, 1_700_000_000, 1_700_000_000).collect();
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
        assert_label_pct(argon.long_window.as_ref().unwrap(), "argon", 55.0);
        assert_label_pct(carbon.long_window.as_ref().unwrap(), "carbon", 30.0);
        assert_label_pct(neon.short_window.as_ref().unwrap(), "neon 5h", 65.0);
        assert_label_pct(third_party.short_window.as_ref().unwrap(), "3p 5h", 45.0);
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

        // Non-7d qualified long windows preserve their real window token (`mo`) in grouped pool briefs.
        let monthly_summary = summarize_quota_pools_with_history(
            &quota_map([("gemini-argon-monthly", bucket_pct(0.55, 864_000))]),
            None,
            1_700_000_000,
            1_700_000_000,
        );
        assert_eq!(
            monthly_summary.pools[0]
                .long_window
                .as_ref()
                .unwrap()
                .format_pool_brief(&monthly_summary.pools[0].name, true, false),
            "mo 55% (10d)"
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
        assert!(matches!(
            q_with_hist.capacity,
            QuotaCapacity::Percent {
                burn_rate_pct_per_hr: Some(19.999_999..=20.000_001),
                eta_secs: Some(10_800),
                will_exhaust_before_reset: true,
                ..
            }
        ));

        let q_no_hist = resolve_5h(&payload, 4_600).unwrap();
        assert_eq!(
            q_no_hist.capacity,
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
        let weekly_payload = payload_quota(
            Some("gemini-4"),
            None,
            quota_map([("gemini-weekly", bucket_pct(0.80, 400_000))]),
        );
        let q_weekly = resolve_quota_views_for_map(
            model.as_ref(),
            weekly_payload.quota.as_ref().unwrap(),
            Some(&weekly_hist_map),
            1_900,
            1_900,
        )
        .1
        .unwrap();
        assert_eq!(
            q_weekly.capacity,
            QuotaCapacity::Percent {
                remaining_pct: 80.0,
                pace_behind: false,
                will_exhaust_before_reset: false,
                burn_rate_pct_per_hr: None,
                eta_secs: None,
            }
        );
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
