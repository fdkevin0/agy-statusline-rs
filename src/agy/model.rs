//! Pure AGY model name, effort suffix, and Orchestrator identifier normalization/parsing.

use crate::sys::fmt::{sanitize_inline_text, tokenize_alnum_lower};

/// Returns `true` when `norm` (lowercase alphanumeric, separator-stripped) is an explicit
/// reasoning/thinking effort tier. Excludes bare `"extra"` so `"Model (Extra)"` is preserved.
pub(crate) fn is_standalone_effort_token(norm: &str) -> bool {
    matches!(
        norm,
        "xlow"
            | "extralow"
            | "low"
            | "medium"
            | "med"
            | "high"
            | "xhigh"
            | "extrahigh"
            | "minimal"
            | "max"
            | "none"
            | "off"
    )
}

/// Returns `true` when `norm` is an effort tier token or the `"extra"` modifier.
pub(crate) fn is_effort_modifier_token(norm: &str) -> bool {
    is_standalone_effort_token(norm) || norm == "extra"
}

/// Returns `true` when `norm` is a generic model tier/variant/routing noise token
/// shared across pricing alias matching and Hub quota pool inference.
pub(crate) fn is_generic_model_noise_token(norm: &str) -> bool {
    is_effort_modifier_token(norm)
        || matches!(
            norm,
            "pro"
                | "flash"
                | "agy"
                | "g1"
                | "worker"
                | "tiered"
                | "thinking"
                | "preview"
                | "latest"
        )
}

/// Normalizes an effort string or parenthetical tag into comparable lowercase tokens,
/// expanding `"x"` / `"xhigh"` / `"xlow"` / `"extrahigh"` / `"extralow"` shorthands to `["extra", ...]`.
pub(crate) fn normalize_effort_words(raw: &str) -> Vec<String> {
    let tokens = tokenize_alnum_lower(raw);
    let mut out = Vec::with_capacity(tokens.len());
    for (i, tok) in tokens.iter().enumerate() {
        if tok == "x" && i + 1 < tokens.len() {
            out.push("extra".to_string());
        } else if let Some(rest) = tok.strip_prefix('x') {
            if rest.len() >= 3 && rest.bytes().all(|b| b.is_ascii_alphabetic()) {
                out.push("extra".to_string());
                out.push(rest.to_string());
            } else {
                out.push(tok.clone());
            }
        } else if let Some(rest) = tok.strip_prefix("extra") {
            if matches!(rest, "high" | "low") {
                out.push("extra".to_string());
                out.push(rest.to_string());
            } else {
                out.push(tok.clone());
            }
        } else {
            out.push(tok.clone());
        }
    }
    out
}

fn extract_trailing_parenthetical(trimmed: &str) -> Option<(&str, &str)> {
    let open_idx = trimmed.rfind(['(', '（'])?;
    let after = &trimmed[open_idx..];
    let mut chars = after.chars();
    let open = chars.next()?;
    let close = if open == '(' { ')' } else { '）' };
    let inner = chars.as_str().strip_suffix(close)?;

    let raw_before = &trimmed[..open_idx];
    let base = raw_before.trim_end();
    if base.is_empty() || (open == '(' && base.len() == raw_before.len()) {
        return None;
    }
    Some((base, inner))
}

fn strip_trailing_thinking(words: &mut Vec<String>) {
    // Only strip trailing "thinking" when preceded by an effort word so bare "(Thinking)" stays intact.
    if words.len() >= 2 && words.last().is_some_and(|w| w == "thinking") {
        words.pop();
    }
}

fn canonical_effort_label(words: &[String]) -> String {
    match words {
        [first, second] if first == "x" && second == "high" => "xhigh".to_string(),
        [first, second] if first == "x" && second == "low" => "xlow".to_string(),
        [single] if single == "xhigh" || single == "xlow" => single.clone(),
        [first, second] if first == "extra" && second == "high" => "extra high".to_string(),
        [first, second] if first == "extra" && second == "low" => "extra low".to_string(),
        [single] if single == "extrahigh" => "extra high".to_string(),
        [single] if single == "extralow" => "extra low".to_string(),
        _ => words.join(" "),
    }
}

fn parse_standalone_effort(raw: &str) -> Option<String> {
    let mut words = tokenize_alnum_lower(raw);
    strip_trailing_thinking(&mut words);
    let joined: String = words.iter().map(String::as_str).collect();
    is_standalone_effort_token(&joined).then(|| canonical_effort_label(&words))
}

/// Canonicalizes a standalone thinking/reasoning effort label (`"Extra High"` -> `"extra high"`,
/// `"X-High"` -> `"xhigh"`, `"High Thinking"` -> `"high"`), preserving novel effort strings as-is.
pub(crate) fn canonicalize_effort_label(raw: &str) -> String {
    parse_standalone_effort(raw).unwrap_or_else(|| raw.to_string())
}

fn split_parenthetical_effort_parts(raw: &str) -> (&str, Option<(&str, String)>) {
    let trimmed = raw.trim();
    let Some((base, inner)) = extract_trailing_parenthetical(trimmed) else {
        return (trimmed, None);
    };
    match parse_standalone_effort(inner) {
        Some(canonical) => (base, Some((&trimmed[base.len()..], canonical))),
        None => (trimmed, None),
    }
}

/// Splits a trailing parenthetical effort tier (`(High)`, `(X-High)`, `(High Thinking)`, etc.)
/// from a model display string while preserving non-effort qualifiers (`(Thinking)`, `(Extra)`).
pub(crate) fn split_parenthetical_effort(raw: &str) -> (&str, Option<String>) {
    let (base, parts) = split_parenthetical_effort_parts(raw);
    (base, parts.map(|(_, canonical)| canonical))
}

/// Splits a trailing parenthetical effort tier from a model display string, returning the base
/// name and the original raw parenthetical suffix (including leading spacing, e.g. `" (High)"`).
pub(crate) fn split_parenthetical_effort_suffix(raw: &str) -> (&str, Option<&str>) {
    let (base, parts) = split_parenthetical_effort_parts(raw);
    (base, parts.map(|(suffix, _)| suffix))
}

/// Splits an already-sanitized model label or kebab-case slug into `(base, effort)`.
pub(crate) fn split_sanitized_model_and_effort(cleaned: &str) -> (String, Option<String>) {
    if cleaned.is_empty() {
        return (String::new(), None);
    }
    let (base, effort) = split_parenthetical_effort(cleaned);
    if effort.is_some() {
        return (base.to_string(), effort);
    }
    if !cleaned.contains(' ') && cleaned.contains('-') {
        let slug = cleaned
            .rsplit_once('-')
            .filter(|(prefix, suffix)| {
                !prefix.is_empty()
                    && (suffix.eq_ignore_ascii_case("effort")
                        || suffix.eq_ignore_ascii_case("thinking"))
            })
            .map_or(cleaned, |(prefix, _)| prefix);
        if let Some((slug_base, tail)) = slug.rsplit_once('-') {
            if !slug_base.is_empty() {
                let tail_lower = tail.to_ascii_lowercase();
                if matches!(tail_lower.as_str(), "high" | "low") {
                    if let Some((prefix_base, modifier)) = slug_base.rsplit_once('-') {
                        let mod_lower = modifier.to_ascii_lowercase();
                        if !prefix_base.is_empty() && matches!(mod_lower.as_str(), "extra" | "x") {
                            return (
                                prefix_base.to_string(),
                                Some(canonical_effort_label(&[mod_lower, tail_lower])),
                            );
                        }
                    }
                }
                if is_standalone_effort_token(&tail_lower) {
                    return (
                        slug_base.to_string(),
                        Some(canonical_effort_label(&[tail_lower])),
                    );
                }
            }
        }
    }
    (cleaned.to_string(), None)
}

/// Splits a sanitized model label or kebab-case slug (`Gemini 4 Carbon (High)`,
/// `gemini-3-5-flash-extra-high`, `claude-sonnet-5-5-medium-effort`,
/// `claude-opus-4-6-high-thinking`) into `(base, effort)`.
#[cfg(test)]
pub(crate) fn split_model_and_effort(raw: &str) -> (String, Option<String>) {
    let cleaned = sanitize_inline_text(raw);
    split_sanitized_model_and_effort(&cleaned)
}

/// Returns `true` when `display_name` already encodes `effort` as a trailing parenthetical tag
/// (including `(<effort> thinking)`) or trailing word suffix, accounting for `x`/`extra` aliases.
pub(crate) fn display_includes_effort(display_name: &str, effort: &str) -> bool {
    let eff_words = normalize_effort_words(effort);
    if eff_words.is_empty() {
        return false;
    }
    let trimmed = display_name.trim();
    if let Some((_, inner)) = extract_trailing_parenthetical(trimmed) {
        let mut group_words = normalize_effort_words(inner);
        strip_trailing_thinking(&mut group_words);
        return !group_words.is_empty() && group_words == eff_words;
    }
    let disp_words = normalize_effort_words(trimmed);
    if disp_words.len() <= eff_words.len() {
        return false;
    }
    let split_idx = disp_words.len() - eff_words.len();
    if disp_words[split_idx..] != eff_words[..] {
        return false;
    }
    !(eff_words.len() == 1 && disp_words[split_idx - 1] == "extra")
}

/// Returns `true` when `id` is an AGY Orchestrator/Coordinator catalog model ID.
pub(crate) fn is_orchestrator_model_id(id: &str) -> bool {
    tokenize_alnum_lower(id)
        .iter()
        .any(|tok| matches!(tok.as_str(), "orchestrator" | "coordinator"))
}

/// Returns `true` when `raw` is a generic Orchestrator placeholder label (`"Orchestrator"`
/// or `"Orchestrator (<tier>)"`) rather than a resolved concrete model name.
pub(crate) fn is_orchestrator_placeholder_label(raw: &str) -> bool {
    let lower = sanitize_inline_text(raw).to_ascii_lowercase();
    lower == "orchestrator" || lower.starts_with("orchestrator (")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_parenthetical_effort_handles_effort_and_thinking_variants() {
        assert_eq!(
            split_parenthetical_effort("Gemini 4 Carbon (X-High)"),
            ("Gemini 4 Carbon", Some("xhigh".to_string()))
        );
        assert_eq!(
            split_parenthetical_effort("Claude Opus 4.6 (High Thinking)"),
            ("Claude Opus 4.6", Some("high".to_string()))
        );
        assert_eq!(
            split_parenthetical_effort("Claude Sonnet 4.6 (Thinking)"),
            ("Claude Sonnet 4.6 (Thinking)", None)
        );
        assert_eq!(
            split_parenthetical_effort("Orchestrator (Neon)"),
            ("Orchestrator (Neon)", None)
        );
        assert_eq!(
            split_parenthetical_effort("Model (Extra)"),
            ("Model (Extra)", None)
        );
    }

    #[test]
    fn split_model_and_effort_handles_labels_and_kebab_slugs() {
        assert_eq!(
            split_model_and_effort("gemini-4-carbon-extrahigh"),
            (
                "gemini-4-carbon".to_string(),
                Some("extra high".to_string())
            )
        );
        assert_eq!(
            split_model_and_effort("gemini-3-5-flash-extra-high"),
            (
                "gemini-3-5-flash".to_string(),
                Some("extra high".to_string())
            )
        );
        assert_eq!(
            split_model_and_effort("claude-sonnet-5-5-medium-effort"),
            ("claude-sonnet-5-5".to_string(), Some("medium".to_string()))
        );
        assert_eq!(
            split_model_and_effort("claude-opus-4-6-high-thinking"),
            ("claude-opus-4-6".to_string(), Some("high".to_string()))
        );
        assert_eq!(
            split_model_and_effort("claude-sonnet-4-6-thinking"),
            ("claude-sonnet-4-6-thinking".to_string(), None)
        );
        assert_eq!(
            split_model_and_effort("模型-high"),
            ("模型".to_string(), Some("high".to_string()))
        );
        assert_eq!(
            split_model_and_effort("模型-extra-high"),
            ("模型".to_string(), Some("extra high".to_string()))
        );
    }

    #[test]
    fn display_includes_effort_handles_thinking_and_novel_tiers() {
        assert!(display_includes_effort(
            "Claude Opus 4.6 (High Thinking)",
            "high"
        ));
        assert!(display_includes_effort(
            "Claude Opus 4.6 (Extra High Thinking)",
            "xhigh"
        ));
        assert!(!display_includes_effort(
            "Claude Sonnet 4.6 (Thinking)",
            "high"
        ));
        assert!(display_includes_effort("DeepSeek R2 (Turbo)", "turbo"));
        assert!(display_includes_effort("Model-Z - Ultra", "ultra"));
        assert!(!display_includes_effort(
            "Model-X 120B (Extra High)",
            "high"
        ));
        assert!(display_includes_effort(
            "Gemini 4 Carbon (ExtraHigh)",
            "extra high"
        ));
    }

    #[test]
    fn orchestrator_placeholder_helpers_distinguish_wrappers_from_concrete_models() {
        assert!(is_orchestrator_model_id("gemini-pro-orchestrator-neon"));
        assert!(is_orchestrator_model_id("gemini-4-orchestrator-neon"));
        assert!(is_orchestrator_model_id("orchestrator-carbon"));
        assert!(is_orchestrator_model_id("gemini-pro-coordinator"));
        assert!(!is_orchestrator_model_id("gemini-4-carbon-high"));
        assert!(is_orchestrator_placeholder_label("Orchestrator (Neon)"));
        assert!(is_orchestrator_placeholder_label("Orchestrator"));
        assert!(!is_orchestrator_placeholder_label(
            "Orchestrator · Gemini 4 Carbon"
        ));
        assert!(!is_orchestrator_placeholder_label("Claude Opus 5.5 (High)"));
        assert!(!is_orchestrator_placeholder_label("Gemini 4 Neon (High)"));
    }
}
