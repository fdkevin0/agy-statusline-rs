//! Usage metrics (`StatsMetric`) and cache-hit rate formatting for `agy-statusline stats`.
//!
//! Serves as the single source of truth for both the static terminal report
//! (`stats --plain`) and the interactive `ratatui` stats TUI.

use std::cmp::Ordering;

pub use crate::config::prefs::{
    ConversationSort, ConversationSortField, SortDir, StatsMetric, TuiPrefs, TurnSort,
    TurnSortField,
};

use super::{DailyUsage, ModelStats, PeriodSummary};
use crate::sys::fmt::format_tokens_string as fmt_tok;

/// Computes prompt cache hit percentage in `0.0..=100.0`, or `None` when no prompt tokens exist.
pub(super) fn cache_hit_pct(input: u64, cache_read: u64, cache_write: u64) -> Option<f64> {
    let denom = input.saturating_add(cache_read).saturating_add(cache_write);
    (denom > 0).then(|| (cache_read as f64) * 100.0 / (denom as f64))
}

/// Formats an optional percentage (`92.5%` or `-`).
pub(super) fn format_pct(pct: Option<f64>) -> String {
    match pct {
        Some(p) if p.is_finite() => format!("{p:.1}%"),
        _ => "-".to_string(),
    }
}

/// Shared read-only projection over usage aggregates (`PeriodSummary`, `DailyUsage`, `ModelStats`).
pub(super) trait UsageCounters {
    fn turns(&self) -> u64;
    fn input_tokens(&self) -> u64;
    fn cache_read_tokens(&self) -> u64;
    fn cache_write_tokens(&self) -> u64;
    fn output_tokens(&self) -> u64;
    fn total_tokens(&self) -> u64;
    fn priced_usd(&self) -> f64;
    fn priced_turns(&self) -> u64;
    fn unpriced_turns(&self) -> u64;

    fn cache_hit_pct(&self) -> Option<f64> {
        cache_hit_pct(
            self.input_tokens(),
            self.cache_read_tokens(),
            self.cache_write_tokens(),
        )
    }
}

macro_rules! impl_usage_counters {
    ($ty:ty, |$s:ident| $priced_turns:expr) => {
        impl UsageCounters for $ty {
            fn turns(&self) -> u64 {
                self.requests
            }
            fn input_tokens(&self) -> u64 {
                self.input_tokens
            }
            fn cache_read_tokens(&self) -> u64 {
                self.cache_read_tokens
            }
            fn cache_write_tokens(&self) -> u64 {
                self.cache_write_tokens
            }
            fn output_tokens(&self) -> u64 {
                self.output_tokens
            }
            fn total_tokens(&self) -> u64 {
                self.total_tokens
            }
            fn priced_usd(&self) -> f64 {
                self.priced_usd
            }
            fn priced_turns(&self) -> u64 {
                let $s = self;
                $priced_turns
            }
            fn unpriced_turns(&self) -> u64 {
                self.unpriced_requests
            }
        }
    };
}

impl_usage_counters!(PeriodSummary, |s| s.priced_requests);
impl_usage_counters!(DailyUsage, |s| s
    .requests
    .saturating_sub(s.unpriced_requests));
impl_usage_counters!(ModelStats, |s| s
    .requests
    .saturating_sub(s.unpriced_requests));

impl StatsMetric {
    /// Extracts this metric's value from any usage aggregate (`PeriodSummary`, `DailyUsage`, `ModelStats`).
    pub(super) fn extract<U: UsageCounters>(self, rec: &U) -> MetricValue {
        match self {
            Self::Total => MetricValue::Count(rec.total_tokens()),
            Self::Cost => MetricValue::Usd {
                usd: rec.priced_usd(),
                priced_turns: rec.priced_turns(),
                unpriced_turns: rec.unpriced_turns(),
            },
            Self::InputOutput => {
                MetricValue::Count(rec.input_tokens().saturating_add(rec.output_tokens()))
            }
            Self::Output => MetricValue::Count(rec.output_tokens()),
            Self::Turns => MetricValue::Count(rec.turns()),
        }
    }

    /// Formats a [`MetricValue`] for full (`compact = false`) or column-aligned (`compact = true`) display.
    pub fn format_display(self, value: MetricValue, compact: bool) -> String {
        match (self, value) {
            (
                Self::Cost,
                MetricValue::Usd {
                    priced_turns: 0, ..
                },
            ) => "-".to_string(),
            (
                Self::Cost,
                MetricValue::Usd {
                    usd,
                    priced_turns,
                    unpriced_turns,
                },
            ) if !compact => format_usd_full(usd, priced_turns, unpriced_turns),
            (
                Self::Cost,
                MetricValue::Usd {
                    usd,
                    unpriced_turns,
                    ..
                },
            ) if unpriced_turns > 0 => format!("{}+", format_usd_short(usd)),
            (Self::Turns, MetricValue::Count(n)) => format_grouped_u64(n),
            (_, MetricValue::Count(n)) => fmt_tok(n),
            (_, MetricValue::Usd { usd, .. }) => format_usd_short(usd),
        }
    }

    /// Formats a daily average scalar for this metric across `active_days`.
    pub fn format_average(self, total: MetricValue, active_days: usize) -> String {
        if active_days == 0 {
            return "-".to_string();
        }
        let denom = active_days as f64;
        match (self, total) {
            (
                Self::Cost,
                MetricValue::Usd {
                    priced_turns: 0, ..
                },
            ) => "-".to_string(),
            (_, MetricValue::Usd { usd, .. }) => format_usd_short(usd / denom),
            (Self::Turns, MetricValue::Count(n)) => {
                let avg = (n as f64) / denom;
                if avg >= 100.0 {
                    format_grouped_u64(avg.round() as u64)
                } else {
                    format!("{avg:.1}")
                }
            }
            (_, MetricValue::Count(n)) => fmt_tok(((n as f64) / denom).round() as u64),
        }
    }
}

/// Typed scalar extracted for a [`StatsMetric`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MetricValue {
    Count(u64),
    Usd {
        usd: f64,
        priced_turns: u64,
        unpriced_turns: u64,
    },
}

impl MetricValue {
    pub fn magnitude(self) -> f64 {
        match self {
            Self::Count(n) => n as f64,
            Self::Usd {
                usd, priced_turns, ..
            } if priced_turns > 0 && usd.is_finite() && usd > 0.0 => usd,
            Self::Usd { .. } => 0.0,
        }
    }

    pub fn is_positive(self) -> bool {
        self.magnitude() > 0.0
    }

    pub fn cmp_desc(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => b.cmp(&a),
            _ => other.magnitude().total_cmp(&self.magnitude()),
        }
    }
}

/// Maps `(value, peak)` into a 5-step heatmap intensity level (`0..=4`).
pub(super) fn heatmap_level_f64(value: f64, peak: f64) -> usize {
    if !value.is_finite() || !peak.is_finite() || value <= 0.0 || peak <= 0.0 {
        return 0;
    }
    match value / peak {
        p if p <= 0.25 => 1,
        p if p <= 0.50 => 2,
        p if p <= 0.75 => 3,
        _ => 4,
    }
}

/// Formats USD with `~` prefix and optional `(+N)` unpriced-turn annotation.
pub(super) fn format_usd_full(usd: f64, priced_turns: u64, unpriced_turns: u64) -> String {
    if priced_turns == 0 {
        return "-".to_string();
    }
    let base = format_usd_short(usd);
    if unpriced_turns > 0 {
        format!("{base} (+{unpriced_turns})")
    } else {
        base
    }
}

/// Formats a USD amount compactly (`~$0.0042` below `$0.01`, `~$12.34` otherwise).
pub(super) fn format_usd_short(usd: f64) -> String {
    if usd > 0.0 && usd < 0.01 {
        format!("~${usd:.4}")
    } else {
        format!("~${usd:.2}")
    }
}

/// Formats a `u64` with thousands separators (e.g. `20,271`).
pub(super) fn format_grouped_u64(n: u64) -> String {
    let raw = n.to_string();
    let len = raw.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::test_util::{csort, tsort};

    #[test]
    fn metric_parsing_and_serde_roundtrip() {
        let pm = |s: &str| s.parse::<StatsMetric>();
        assert_eq!(pm("total").unwrap(), StatsMetric::Total);
        assert_eq!(pm("cost").unwrap(), StatsMetric::Cost);
        assert_eq!(pm("usd").unwrap(), StatsMetric::Cost);
        assert_eq!(pm("io").unwrap(), StatsMetric::InputOutput);
        assert_eq!(pm("input+output").unwrap(), StatsMetric::InputOutput);
        assert_eq!(pm("out").unwrap(), StatsMetric::Output);
        assert_eq!(pm("turns").unwrap(), StatsMetric::Turns);

        let enc = serde_json::to_string(&StatsMetric::InputOutput).unwrap();
        assert_eq!(enc, "\"io\"");
        assert_eq!(
            serde_json::from_str::<StatsMetric>(&enc).unwrap(),
            StatsMetric::InputOutput
        );
        assert!(pm("").is_err() && pm("bogus").is_err() && pm("input+").is_err());
    }

    #[test]
    fn sort_types_parse_aliases_default_dirs_and_reject_invalid() {
        use ConversationSortField as C;
        use SortDir::{Asc, Desc};
        use TurnSortField as T;

        let pt = |s: &str| s.parse::<TurnSort>();
        assert_eq!(pt("turn").unwrap(), tsort(T::Turn, Asc));
        assert_eq!(pt("cost").unwrap(), tsort(T::Cost, Desc));
        assert_eq!(pt("hit:desc").unwrap(), tsort(T::CacheHit, Desc));
        assert_eq!(pt("tok/s:asc").unwrap(), tsort(T::Speed, Asc));
        assert!(pt("cost:sideways").is_err() && pt("unknown:asc").is_err());

        let pc = |s: &str| s.parse::<ConversationSort>();
        assert_eq!(pc("ws").unwrap(), csort(C::Workspace, Asc));
        assert_eq!(pc("sub").unwrap(), csort(C::Subagents, Desc));
        assert_eq!(pc("time:asc").unwrap(), csort(C::Modified, Asc));
        assert_eq!(pc("model").unwrap(), csort(C::Model, Asc));
        assert_eq!(pc("cost").unwrap(), csort(C::Cost, Desc));
        assert_eq!(pc("tok:asc").unwrap(), csort(C::Tokens, Asc));
        assert_eq!(pc("hit").unwrap(), csort(C::CacheHit, Desc));
        assert_eq!(pc("dur").unwrap(), csort(C::Duration, Desc));
        assert_eq!(pc("turns").unwrap(), csort(C::Turns, Desc));
        assert!(pc("steps:up").is_err() && pc("bogus:desc").is_err());

        assert_eq!(
            (Asc.apply(Ordering::Less), Desc.apply(Ordering::Less)),
            (Ordering::Less, Ordering::Greater)
        );
    }

    #[test]
    fn metric_extracts_values_and_computes_cache_hit_pct() {
        let s = PeriodSummary {
            requests: 12,
            input_tokens: 1_000,
            cache_read_tokens: 9_000,
            cache_write_tokens: 500,
            output_tokens: 400,
            thinking_tokens: 250,
            total_tokens: 10_900,
            priced_usd: 1.25,
            priced_requests: 10,
            unpriced_requests: 2,
        };
        assert_eq!(StatsMetric::Total.extract(&s), MetricValue::Count(10_900));
        assert_eq!(
            StatsMetric::InputOutput.extract(&s),
            MetricValue::Count(1_400)
        );
        assert_eq!(StatsMetric::Output.extract(&s), MetricValue::Count(400));
        assert_eq!(StatsMetric::Turns.extract(&s), MetricValue::Count(12));
        assert_eq!(
            StatsMetric::Cost.format_display(StatsMetric::Cost.extract(&s), false),
            "~$1.25 (+2)"
        );
        assert_eq!(format_pct(s.cache_hit_pct()), "85.7%");
        assert_eq!(format_pct(PeriodSummary::default().cache_hit_pct()), "-");
    }
}
