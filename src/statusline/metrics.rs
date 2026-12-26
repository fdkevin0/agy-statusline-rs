//! Statusline-specific payload metric derivation (cache hit rate and context usage).

use crate::statusline::{CurrentUsage, StatuslinePayload};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::statusline::ContextWindow;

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
}
