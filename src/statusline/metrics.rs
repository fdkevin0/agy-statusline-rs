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
    if u.input_tokens.is_none()
        && u.cache_read_input_tokens.is_none()
        && u.cache_creation_input_tokens.is_none()
    {
        return None;
    }
    let inp = u.input_tokens.unwrap_or(0).max(0) as u64;
    let read = u.cache_read_input_tokens.unwrap_or(0).max(0) as u64;
    let create = u.cache_creation_input_tokens.unwrap_or(0).max(0) as u64;
    Some(inp.saturating_add(read).saturating_add(create))
}

/// Parses AGY's `AGY_CLI_AUTO_COMPACT_OVERRIDE` value (`700000`, `800K`, `0.5M`, or `80%`)
/// and clamps it to `window_size` when known (`AGY >= 1.5.15`).
pub(crate) fn parse_auto_compact_override(raw: &str, window_size: Option<u64>) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let win = window_size.filter(|&w| w > 0);
    let parsed = if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: f64 = pct_str.trim().parse().ok()?;
        if !pct.is_finite() || pct <= 0.0 || pct > 100.0 {
            return None;
        }
        round_positive_u64((win? as f64) * (pct / 100.0))?
    } else if let Some(num_str) = trimmed
        .strip_suffix('K')
        .or_else(|| trimmed.strip_suffix('k'))
    {
        parse_scaled_token_count(num_str, 1_000.0)?
    } else if let Some(num_str) = trimmed
        .strip_suffix('M')
        .or_else(|| trimmed.strip_suffix('m'))
    {
        parse_scaled_token_count(num_str, 1_000_000.0)?
    } else {
        trimmed.parse::<u64>().ok().filter(|&v| v > 0)?
    };
    Some(win.map_or(parsed, |w| parsed.min(w)))
}

fn parse_scaled_token_count(num_str: &str, multiplier: f64) -> Option<u64> {
    let val: f64 = num_str.trim().parse().ok()?;
    (val.is_finite() && val > 0.0)
        .then(|| round_positive_u64(val * multiplier))
        .flatten()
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
    let db_max = db_max_context.filter(|&v| v > 0);
    env_override
        .and_then(|raw| parse_auto_compact_override(raw, win))
        .or(db_max)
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
    use crate::agy::quota::view::parse_window_token;
    use crate::statusline::{ContextWindow, CurrentUsage, ModelInfo};
    use crate::sys::fmt::format_duration_compact;
    use std::collections::BTreeMap;

    const SECS_PER_DAY: u64 = crate::sys::time::SECS_PER_DAY as u64;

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

    fn resolve_quota_5h_at(
        payload: &StatuslinePayload,
        now_unix_secs: u64,
    ) -> Option<QuotaWindowView> {
        resolve_quota_views(payload, now_unix_secs).0
    }

    fn resolve_quota_weekly_at(
        payload: &StatuslinePayload,
        now_unix_secs: u64,
    ) -> Option<QuotaWindowView> {
        resolve_quota_views(payload, now_unix_secs).1
    }

    #[test]
    fn cache_usage_accounts_for_cache_creation_and_missing_field() {
        let with_create = StatuslinePayload {
            context_window: Some(ContextWindow {
                current_usage: Some(CurrentUsage {
                    input_tokens: Some(200),
                    output_tokens: Some(50),
                    cache_read_input_tokens: Some(800),
                    cache_creation_input_tokens: Some(1000),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(valid_cache_usage(&with_create), Some((40.0, 800)));

        let without_create = StatuslinePayload {
            context_window: Some(ContextWindow {
                current_usage: Some(CurrentUsage {
                    input_tokens: Some(200),
                    output_tokens: None,
                    cache_read_input_tokens: Some(800),
                    cache_creation_input_tokens: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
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
        let mut quota = BTreeMap::new();
        quota.insert(
            "acme-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.40),
                reset_in_seconds: Some(14_400), // 80% time left vs 40% quota -> behind pace
                ..Default::default()
            },
        );
        quota.insert(
            "3p-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.90),
                reset_in_seconds: Some(11_400),
                ..Default::default()
            },
        );
        quota.insert(
            "acme-tier1-wtu-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.9378),
                reset_in_seconds: Some(560_580),
                ..Default::default()
            },
        );

        let acme_payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("Acme 4 Tier1 (Medium)".to_string()),
                display_name: Some("Acme 4 Tier1 (Medium)".to_string()),
                effort: None,
            }),
            quota: Some(quota.clone()),
            ..Default::default()
        };
        let q5 = resolve_quota_5h_at(&acme_payload, 0).unwrap();
        assert_eq!(q5.label, "5h");
        assert!((pct_of(&q5) - 40.0).abs() < 1e-6);
        assert_eq!(q5.reset_compact.as_deref(), Some("4h"));
        assert!(pace_behind_of(&q5));

        let qw = resolve_quota_weekly_at(&acme_payload, 0).unwrap();
        assert_eq!(qw.label, "tier1");
        assert_eq!(qw.reset_compact.as_deref(), Some("6d11h"));
        assert!(!pace_behind_of(&qw));

        let third_party_payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("vendorx-large-4".to_string()),
                display_name: Some("VendorX Large 4".to_string()),
                effort: None,
            }),
            quota: Some(quota),
            ..Default::default()
        };
        let q3p = resolve_quota_5h_at(&third_party_payload, 0).unwrap();
        assert_eq!(q3p.label, "3p 5h");
        assert_eq!(q3p.reset_compact.as_deref(), Some("3h10m"));
        assert!(!pace_behind_of(&q3p));
    }

    #[test]
    fn formats_compact_durations() {
        assert_eq!(format_duration_compact(45), "45s");
        assert_eq!(format_duration_compact(720), "12m");
        assert_eq!(format_duration_compact(11_400), "3h10m");
        assert_eq!(format_duration_compact(14_400), "4h");
        assert_eq!(format_duration_compact(172_800), "2d");
        assert_eq!(format_duration_compact(560_580), "6d11h");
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
        let mut quota = BTreeMap::new();
        quota.insert(
            "acme-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.40),
                reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                ..Default::default()
            },
        );
        quota.insert(
            "acme-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.80),
                reset_time: Some("2026-11-18T20:00:00+08:00".to_string()),
                ..Default::default()
            },
        );

        let payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                ..Default::default()
            }),
            quota: Some(quota),
            ..Default::default()
        };

        let q5 = resolve_quota_5h_at(&payload, now).unwrap();
        assert_eq!(q5.reset_compact.as_deref(), Some("4h"));
        assert!(pace_behind_of(&q5));

        let qw = resolve_quota_weekly_at(&payload, now).unwrap();
        assert_eq!(qw.reset_compact.as_deref(), Some("4h"));
        assert!(!pace_behind_of(&qw));
    }

    #[test]
    fn expired_negative_or_zero_reset_emits_no_timer_and_disabled_is_ignored() {
        let now = 1_795_003_200;
        let mut quota = BTreeMap::new();
        // Positive reset_time <= now is treated as expired and ignored.
        quota.insert(
            "acme-expired-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.05),
                reset_in_seconds: Some(0),
                reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                ..Default::default()
            },
        );
        // Epoch sentinel 1970-01-01T00:00:00Z normalizes to None and renders without timer.
        quota.insert(
            "acme-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.10),
                reset_in_seconds: Some(-12),
                reset_time: Some("1970-01-01T00:00:00Z".to_string()),
                ..Default::default()
            },
        );
        // Zero relative reset_in_seconds without reset_time renders without timer.
        quota.insert(
            "acme-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.10),
                reset_in_seconds: Some(0),
                reset_time: None,
                ..Default::default()
            },
        );
        quota.insert(
            "acme-disabled-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.01),
                reset_in_seconds: Some(600),
                disabled: Some(true),
                ..Default::default()
            },
        );

        let payload = StatuslinePayload {
            quota: Some(quota),
            ..Default::default()
        };

        let q5 = resolve_quota_5h_at(&payload, now).unwrap();
        assert_eq!(q5.label, "5h");
        assert!((pct_of(&q5) - 10.0).abs() < 1e-6);
        assert_eq!(q5.reset_compact, None);
        assert!(!pace_behind_of(&q5));

        let qw = resolve_quota_weekly_at(&payload, now).unwrap();
        assert_eq!(qw.reset_compact, None);
        assert!(!pace_behind_of(&qw));

        // When only an expired bucket exists, quota view resolves to None.
        let expired_only = StatuslinePayload {
            quota: Some(BTreeMap::from([(
                "acme-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.42),
                    reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        assert_eq!(resolve_quota_5h_at(&expired_only, now), None);
    }

    #[test]
    fn token_affinity_routes_qualifiers_3p_dynamic_windows_and_credits() {
        let mut base_quota = BTreeMap::new();
        base_quota.insert(
            "acme-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.80),
                reset_in_seconds: Some(3_600),
                ..Default::default()
            },
        );
        base_quota.insert(
            "acme-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.70),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        );
        base_quota.insert(
            "acme-tier1-wtu-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.60),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        );
        base_quota.insert(
            "3p-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.004),
                reset_in_seconds: Some(1_800),
                ..Default::default()
            },
        );
        base_quota.insert(
            "3p-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.50),
                reset_in_seconds: Some(172_800),
                ..Default::default()
            },
        );

        // Model without tier1 qualifier picks acme-weekly (7d), not tier1.
        let base_model = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                display_name: Some("Acme 4 Base".to_string()),
                effort: None,
            }),
            quota: Some(base_quota.clone()),
            ..Default::default()
        };
        assert_eq!(resolve_quota_weekly_at(&base_model, 0).unwrap().label, "7d");
        assert_eq!(resolve_quota_5h_at(&base_model, 0).unwrap().label, "5h");

        // Model with qualifier token in display_name matches acme-tier1-wtu-weekly dynamically.
        let qualified_display = StatuslinePayload {
            model: Some(ModelInfo {
                id: None,
                display_name: Some("Orchestrator (Tier1)".to_string()),
                effort: None,
            }),
            quota: Some(base_quota.clone()),
            ..Default::default()
        };
        assert_eq!(
            resolve_quota_weekly_at(&qualified_display, 0)
                .unwrap()
                .label,
            "tier1"
        );
        assert_eq!(
            resolve_quota_5h_at(&qualified_display, 0).unwrap().label,
            "5h"
        );

        // Arbitrary unknown third-party model picks 3p buckets automatically.
        let unknown_3p = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("deepseek-r1".to_string()),
                display_name: Some("DeepSeek R1".to_string()),
                effort: None,
            }),
            quota: Some(base_quota),
            ..Default::default()
        };
        let g5 = resolve_quota_5h_at(&unknown_3p, 0).unwrap();
        assert_eq!(g5.label, "3p 5h");
        assert_eq!(format_quota_pct(pct_of(&g5)), "0.4%");
        assert_eq!(
            resolve_quota_weekly_at(&unknown_3p, 0).unwrap().label,
            "3p 7d"
        );

        // Custom 24h / 1h / credit-only buckets work dynamically.
        let mut custom_quota = BTreeMap::new();
        custom_quota.insert(
            "acme-hourly".to_string(),
            QuotaBucket {
                remaining_fraction: None,
                remaining_amount: Some(450),
                reset_in_seconds: Some(1_200),
                ..Default::default()
            },
        );
        custom_quota.insert(
            "acme-24h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.62),
                reset_in_seconds: Some(43_200),
                ..Default::default()
            },
        );
        let custom_payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-pro".to_string()),
                ..Default::default()
            }),
            quota: Some(custom_quota),
            ..Default::default()
        };
        let c_short = resolve_quota_5h_at(&custom_payload, 0).unwrap();
        assert_eq!(c_short.label, "1h");
        assert_eq!(credits_of(&c_short), Some(450));
        assert!(!pace_behind_of(&c_short));

        let c_day = resolve_quota_weekly_at(&custom_payload, 0).unwrap();
        assert_eq!(c_day.label, "24h");
    }

    #[test]
    fn dynamic_scan_picks_tightest_matching_bucket_without_cross_binding() {
        let mut quota = BTreeMap::new();
        quota.insert(
            "acme-fast-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.65),
                reset_in_seconds: Some(7_200),
                ..Default::default()
            },
        );
        quota.insert(
            "acme-pro-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.12),
                reset_in_seconds: Some(3_600),
                ..Default::default()
            },
        );
        quota.insert(
            "3p-vendor-5h".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.01),
                reset_in_seconds: Some(900),
                ..Default::default()
            },
        );
        quota.insert(
            "3p-alpha-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.22),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        );
        quota.insert(
            "3p-beta-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.55),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        );
        quota.insert(
            "acme-base-weekly".to_string(),
            QuotaBucket {
                remaining_fraction: Some(0.02),
                reset_in_seconds: Some(86_400),
                ..Default::default()
            },
        );

        let acme = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-other".to_string()),
                ..Default::default()
            }),
            quota: Some(quota.clone()),
            ..Default::default()
        };
        let g5 = resolve_quota_5h_at(&acme, 0).unwrap();
        assert_eq!(g5.label, "pro 5h");
        assert!((pct_of(&g5) - 12.0).abs() < 1e-6);

        let third_party = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("beta/model-5-5".to_string()),
                ..Default::default()
            }),
            quota: Some(quota),
            ..Default::default()
        };
        let tw = resolve_quota_weekly_at(&third_party, 0).unwrap();
        assert_eq!(tw.label, "3p 7d");
        assert!((pct_of(&tw) - 55.0).abs() < 1e-6);
    }

    #[test]
    fn current_context_tokens_saturates_on_i64_max() {
        let payload = StatuslinePayload {
            context_window: Some(ContextWindow {
                current_usage: Some(CurrentUsage {
                    input_tokens: Some(i64::MAX),
                    output_tokens: None,
                    cache_read_input_tokens: Some(i64::MAX),
                    cache_creation_input_tokens: Some(i64::MAX),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(current_context_tokens(&payload), Some(u64::MAX));
    }

    #[test]
    fn untouched_full_window_suppresses_rolling_reset_time_and_keeps_active_windows() {
        // 2026-11-18T12:00:00Z is 1_795_003_200; 5h earlier is 1_794_985_200.
        let now = 1_795_003_200 - 18_000;

        let untouched_exact = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([
                (
                    "acme-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(1.0),
                        reset_in_seconds: Some(18_000),
                        ..Default::default()
                    },
                ),
                (
                    "acme-weekly".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(1.0),
                        reset_in_seconds: Some(604_800 + 60),
                        ..Default::default()
                    },
                ),
            ])),
            ..Default::default()
        };
        let (short_res, weekly_res) = resolve_quota_views(&untouched_exact, now);
        let q5 = short_res.unwrap();
        assert_eq!(q5.reset_compact, None);
        assert!(!pace_behind_of(&q5));
        let qw = weekly_res.unwrap();
        assert_eq!(qw.reset_compact, None);
        assert!(!pace_behind_of(&qw));

        // Lower -60s boundary and RFC3339 reset_time fallback are also suppressed at 100%.
        let untouched_rfc3339 = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([
                (
                    "acme-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(1.0),
                        reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                        ..Default::default()
                    },
                ),
                (
                    "acme-weekly".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(1.0),
                        reset_in_seconds: Some(604_800 - 60),
                        ..Default::default()
                    },
                ),
            ])),
            ..Default::default()
        };
        let (short_rfc, weekly_low) = resolve_quota_views(&untouched_rfc3339, now);
        let q5_rfc = short_rfc.unwrap();
        assert_eq!(q5_rfc.reset_compact, None);
        assert!(!pace_behind_of(&q5_rfc));
        let qw_low = weekly_low.unwrap();
        assert_eq!(qw_low.reset_compact, None);
        assert!(!pace_behind_of(&qw_low));

        // 100% bucket whose window started (> 60s elapsed) keeps reset_compact.
        let started_full = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([(
                "acme-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(1.0),
                    reset_in_seconds: Some(18_000 - 120),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let q5_started = resolve_quota_views(&started_full, now).0.unwrap();
        assert_eq!(q5_started.reset_compact.as_deref(), Some("4h58m"));
        assert!(!pace_behind_of(&q5_started));

        // 99% bucket keeps reset_compact even when reset_in_seconds == window_secs.
        let consumed_99 = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-4-base".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([(
                "acme-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.99),
                    reset_in_seconds: Some(18_000),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let q5_99 = resolve_quota_views(&consumed_99, now).0.unwrap();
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

        let acme_monthly = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("acme-pro".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([(
                "acme-monthly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.75),
                    reset_in_seconds: Some(15 * SECS_PER_DAY as i64),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let qm = resolve_quota_weekly_at(&acme_monthly, 0).unwrap();
        assert_eq!(qm.label, "mo");
        assert!((pct_of(&qm) - 75.0).abs() < 1e-6);

        let third_party_month = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("vendorx-pro".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([(
                "3p-month".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.50),
                    reset_in_seconds: Some(10 * SECS_PER_DAY as i64),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };
        let q3m = resolve_quota_weekly_at(&third_party_month, 0).unwrap();
        assert_eq!(q3m.label, "3p mo");
        assert!((pct_of(&q3m) - 50.0).abs() < 1e-6);
    }

    #[test]
    fn disabled_first_party_buckets_never_cross_match_third_party() {
        let quota = BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.50),
                    reset_in_seconds: Some(3_600),
                    disabled: Some(true),
                    ..Default::default()
                },
            ),
            (
                "3p-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "acme-tier1-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.60),
                    reset_in_seconds: Some(86_400),
                    disabled: Some(true),
                    ..Default::default()
                },
            ),
            (
                "3p-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.75),
                    reset_in_seconds: Some(172_800),
                    ..Default::default()
                },
            ),
        ]);

        // Gemini model sees disabled `gemini-5h` -> identified as KnownProvider("gemini"), rejects `3p-*`.
        let gemini = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("gemini-4-pro".to_string()),
                ..Default::default()
            }),
            quota: Some(quota.clone()),
            ..Default::default()
        };
        assert_eq!(resolve_quota_5h_at(&gemini, 0), None);
        assert_eq!(resolve_quota_weekly_at(&gemini, 0), None);

        // Qualifier-matched model sees disabled `acme-tier1-weekly` -> identified as KnownProvider("acme"), rejects `3p-*`.
        let qualified = StatuslinePayload {
            model: Some(ModelInfo {
                id: None,
                display_name: Some("Orchestrator (Tier1)".to_string()),
                ..Default::default()
            }),
            quota: Some(quota.clone()),
            ..Default::default()
        };
        assert_eq!(resolve_quota_weekly_at(&qualified, 0), None);
        assert_eq!(resolve_quota_5h_at(&qualified, 0), None);

        // Third-party model still matches active `3p-5h` and `3p-weekly`.
        let third_party = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("claude-sonnet-4".to_string()),
                ..Default::default()
            }),
            quota: Some(quota),
            ..Default::default()
        };
        let q5 = resolve_quota_5h_at(&third_party, 0).unwrap();
        assert_eq!(q5.label, "3p 5h");
        assert!((pct_of(&q5) - 80.0).abs() < 1e-6);
        let qw = resolve_quota_weekly_at(&third_party, 0).unwrap();
        assert_eq!(qw.label, "3p 7d");
        assert!((pct_of(&qw) - 75.0).abs() < 1e-6);
    }

    #[test]
    fn proto3_zero_omission_with_future_reset_resolves_to_zero_percent() {
        let now = 1_795_000_000u64;
        let quota = BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: None,
                    remaining_amount: None,
                    reset_in_seconds: Some(7_200),
                    reset_time: None,
                    disabled: Some(false),
                },
            ),
            (
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: None,
                    remaining_amount: None,
                    reset_in_seconds: Some(0),
                    reset_time: None,
                    disabled: None,
                },
            ),
        ]);
        let payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("gemini-4-pro".to_string()),
                ..Default::default()
            }),
            quota: Some(quota),
            ..Default::default()
        };

        let (short, weekly) = resolve_quota_views(&payload, now);
        let q5 = short.unwrap();
        assert_eq!(q5.label, "5h");
        assert_eq!(pct_of(&q5), 0.0);
        assert_eq!(credits_of(&q5), None);
        assert_eq!(q5.reset_compact.as_deref(), Some("2h"));
        assert!(pace_behind_of(&q5));
        assert!(will_exhaust_of(&q5));
        // Expired reset with absent fraction/amount still returns None.
        assert_eq!(weekly, None);
    }

    #[test]
    fn non_windowed_credit_buckets_classify_warning_and_critical_bands() {
        let quota = BTreeMap::from([
            (
                "ai_credits".to_string(),
                QuotaBucket {
                    remaining_amount: Some(45),
                    reset_in_seconds: Some(86_400),
                    ..Default::default()
                },
            ),
            (
                "prompt_credits".to_string(),
                QuotaBucket {
                    remaining_amount: Some(0),
                    ..Default::default()
                },
            ),
            (
                "flow_credits".to_string(),
                QuotaBucket {
                    remaining_amount: Some(250),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(-5),
                    ..Default::default()
                },
            ),
        ]);

        let views = resolve_credit_views(&quota, 1_700_000_000, 1_700_000_000);
        assert_eq!(views.len(), 4);
        assert_eq!(views[0].key, "ai_credits");
        assert_eq!(views[0].label, "AI credits");
        assert_eq!(views[0].severity, CreditSeverity::Low);
        assert_eq!(views[0].reset_compact.as_deref(), Some("1d"));
        assert_eq!(views[1].key, "flow_credits");
        assert_eq!(views[1].label, "Flow credits");
        assert_eq!(views[1].severity, CreditSeverity::Ok);
        assert_eq!(views[2].key, "google_one_ai");
        assert_eq!(views[2].severity, CreditSeverity::Critical);
        assert_eq!(views[3].key, "prompt_credits");
        assert_eq!(views[3].label, "Prompt credits");
        assert_eq!(views[3].severity, CreditSeverity::Critical);

        let primary =
            resolve_primary_credit_from_map(&quota, 1_700_000_000, 1_700_000_000).unwrap();
        assert_eq!(primary.key, "ai_credits");
        assert_eq!(primary.severity, CreditSeverity::Low);
    }

    #[test]
    fn summarize_quota_pools_groups_gemini_argon_carbon_3p_and_credits() {
        let quota = BTreeMap::from([
            (
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(10_800),
                    ..Default::default()
                },
            ),
            (
                "gemini-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.90),
                    reset_in_seconds: Some(432_000),
                    ..Default::default()
                },
            ),
            (
                "gemini-argon-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.55),
                    reset_in_seconds: Some(432_000),
                    ..Default::default()
                },
            ),
            (
                "gemini-carbon-weekly".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.30),
                    reset_in_seconds: Some(432_000),
                    ..Default::default()
                },
            ),
            (
                "gemini-neon-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.65),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "3p-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.45),
                    reset_in_seconds: Some(7_200),
                    ..Default::default()
                },
            ),
            (
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(30),
                    ..Default::default()
                },
            ),
        ]);

        let summary =
            summarize_quota_pools_with_history(&quota, None, 1_700_000_000, 1_700_000_000);
        assert_eq!(summary.pools.len(), 5);
        assert_eq!(summary.pools[0].kind, QuotaPoolKind::ProviderBase);
        assert_eq!(summary.pools[0].name, "Gemini");
        assert!(summary.pools[0].short_window.is_some());
        assert!(summary.pools[0].long_window.is_some());
        assert_eq!(summary.pools[1].kind, QuotaPoolKind::ProviderQualified);
        assert_eq!(summary.pools[1].name, "Argon");
        assert!(summary.pools[1].long_window.is_some());
        assert_eq!(summary.pools[2].kind, QuotaPoolKind::ProviderQualified);
        assert_eq!(summary.pools[2].name, "Carbon");
        assert!(summary.pools[2].long_window.is_some());
        assert_eq!(summary.pools[3].kind, QuotaPoolKind::ProviderQualified);
        assert_eq!(summary.pools[3].name, "Neon");
        assert!(summary.pools[3].short_window.is_some());
        assert_eq!(summary.pools[4].kind, QuotaPoolKind::ThirdParty);
        assert_eq!(summary.pools[4].name, "Claude/3P");
        assert!(summary.pools[4].short_window.is_some());
        assert_eq!(summary.credits.len(), 1);
        assert_eq!(summary.credits[0].remaining_amount, 30);
        assert_eq!(summary.credits[0].severity, CreditSeverity::Low);
    }

    #[test]
    fn quota_view_enriches_burn_rate_eta_and_falls_back_to_linear_pace() {
        let mut hist = BucketHistory::default();
        hist.record_sample(1_000, 0.80, Some(19_000));
        hist.record_sample(4_600, 0.60, Some(19_000));
        let history_map = BTreeMap::from([("gemini-5h".to_string(), hist)]);

        let payload = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("gemini-4".to_string()),
                ..Default::default()
            }),
            quota: Some(BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.60),
                    reset_in_seconds: Some(14_400),
                    ..Default::default()
                },
            )])),
            ..Default::default()
        };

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

        let q_no_hist = resolve_quota_views(&payload, 4_600).0.unwrap();
        assert_eq!(burn_rate_of(&q_no_hist), None);
        assert_eq!(eta_secs_of(&q_no_hist), None);
        assert_eq!(will_exhaust_of(&q_no_hist), pace_behind_of(&q_no_hist));
    }

    #[test]
    fn orchestrator_custom_role_matches_carbon_and_3p_quota_pools() {
        use crate::agy::db::OrchestratorPhase;
        use crate::statusline::{ModelEffort, ResolvedModel};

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
                "gemini-neon-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.80),
                    reset_in_seconds: Some(3_600),
                    ..Default::default()
                },
            ),
            (
                "gemini-carbon-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.55),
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
        assert_eq!(carbon_view.label, "carbon 5h");
        assert!((pct_of(&carbon_view) - 55.0).abs() < 1e-6);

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
        assert_eq!(claude_view.label, "3p 5h");
        assert!((pct_of(&claude_view) - 40.0).abs() < 1e-6);

        // Wrapper ID alongside concrete display_name drops wrapper tokens and matches 3p-5h.
        let payload_concrete_display = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("gemini-pro-orchestrator-neon".to_string()),
                display_name: Some("Claude Opus 5.5 (High)".to_string()),
                effort: None,
            }),
            quota: Some(quota.clone()),
            ..Default::default()
        };
        let concrete_view = resolve_quota_5h_at(&payload_concrete_display, now).unwrap();
        assert_eq!(concrete_view.label, "3p 5h");
        assert!((pct_of(&concrete_view) - 40.0).abs() < 1e-6);

        // Unconfigured placeholder keeps neon wrapper pool affinity.
        let payload_wrapper = StatuslinePayload {
            model: Some(ModelInfo {
                id: Some("gemini-pro-orchestrator-neon".to_string()),
                display_name: Some("Orchestrator (Neon)".to_string()),
                effort: None,
            }),
            quota: Some(quota),
            ..Default::default()
        };
        let fallback_view = resolve_quota_5h_at(&payload_wrapper, now).unwrap();
        assert_eq!(fallback_view.label, "neon 5h");
        assert!((pct_of(&fallback_view) - 80.0).abs() < 1e-6);
    }
}
