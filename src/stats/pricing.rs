//! Model token pricing catalog (TTL-cached `models.dev` rates).

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::sys::fmt::{sanitize_inline_text, tokenize_alnum_lower};
use crate::sys::fs::{
    atomic_write_cache, is_safe_cache_target, modified_timestamp, read_bounded_regular_file,
    safe_regular_metadata, BoundedReadError,
};
use crate::sys::process::{run_command_stdout_bounded, BoundedCommandError};
use crate::sys::time::{unix_now_secs, SECS_PER_DAY};

/// Default cache TTL for auto-fetched `models.dev` pricing data (24 hours).
pub(crate) const DEFAULT_PRICING_TTL_SECS: u64 = SECS_PER_DAY as u64;
/// Cooldown after a failed network fetch before retrying automatically (5 minutes).
const PRICING_RETRY_COOLDOWN_SECS: u64 = 300;
/// Public unauthenticated `models.dev` API endpoint.
const MODELS_DEV_API_URL: &str = "https://models.dev/api.json";
pub(crate) const MODELS_DEV_CACHE_FILE: &str = "models_dev_pricing.json";
const MODELS_DEV_ERR_FILE: &str = "models_dev_pricing.err";
const MAX_PRICING_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// Metadata-only change fingerprint for `models_dev_pricing.json`.
#[derive(Clone, Copy, PartialEq, Eq, prost::Message)]
pub(crate) struct PricingFileFingerprint {
    #[prost(bool, tag = "1")]
    pub(crate) exists: bool,
    #[prost(int64, tag = "2")]
    pub(crate) mtime_secs: i64,
    #[prost(uint32, tag = "3")]
    pub(crate) mtime_nanos: u32,
    #[prost(uint64, tag = "4")]
    pub(crate) size_bytes: u64,
}

fn is_within_ttl(ts_secs: u64, now_unix_secs: u64, ttl_secs: u64) -> bool {
    now_unix_secs.saturating_sub(ts_secs) < ttl_secs
}

/// Computes a metadata-only fingerprint for `models_dev_pricing.json` without reading or parsing it,
/// rejecting symlinked parent directories, symlinked files, and non-regular files.
pub(crate) fn pricing_cache_fingerprint(cache_dir: Option<&Path>) -> PricingFileFingerprint {
    let Some(dir) = cache_dir else {
        return PricingFileFingerprint::default();
    };
    let Ok(meta) = safe_regular_metadata(&dir.join(MODELS_DEV_CACHE_FILE)) else {
        return PricingFileFingerprint::default();
    };
    let (mtime_secs, mtime_nanos) = modified_timestamp(&meta);
    PricingFileFingerprint {
        exists: true,
        mtime_secs,
        mtime_nanos,
        size_bytes: meta.len(),
    }
}

/// Returns `true` when the pricing file exists and its file mtime is within the default 24h TTL.
pub(crate) fn is_pricing_fingerprint_fresh(fp: PricingFileFingerprint, now_unix_secs: u64) -> bool {
    fp.exists
        && fp.mtime_secs >= 0
        && is_within_ttl(
            fp.mtime_secs as u64,
            now_unix_secs,
            DEFAULT_PRICING_TTL_SECS,
        )
}

fn is_safe_pricing_cache_dir(cache_dir: &Path) -> bool {
    is_safe_cache_target(&cache_dir.join(MODELS_DEV_CACHE_FILE))
        && is_safe_cache_target(&cache_dir.join(MODELS_DEV_ERR_FILE))
}

fn trigger_background_sync_if_allowed(cache_dir: &Path, now_unix_secs: u64, spawn: impl FnOnce()) {
    if is_safe_pricing_cache_dir(cache_dir) && !is_in_retry_cooldown(cache_dir, now_unix_secs) {
        record_retry_cooldown(cache_dir, now_unix_secs);
        spawn();
    }
}

fn maybe_spawn_pricing_sync_if_stale_with<F>(cache_dir: Option<&Path>, now_unix_secs: u64, spawn: F)
where
    F: FnOnce(),
{
    let Some(dir) = cache_dir else {
        return;
    };
    if !is_pricing_fingerprint_fresh(pricing_cache_fingerprint(Some(dir)), now_unix_secs) {
        trigger_background_sync_if_allowed(dir, now_unix_secs, spawn);
    }
}

/// Spawns a detached background `pricing sync --if-stale` when `models_dev_pricing.json` is
/// missing or its file mtime is past the default TTL, without reading or parsing the JSON file.
pub(crate) fn maybe_spawn_pricing_sync_if_stale(cache_dir: Option<&Path>, now_unix_secs: u64) {
    maybe_spawn_pricing_sync_if_stale_with(cache_dir, now_unix_secs, spawn_background_pricing_sync);
}

/// Controls how [`PricingCatalog`] cache loading handles missing or expired pricing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Never perform network I/O or spawn background sync; read local files only.
    Offline,
    /// Synchronously refresh from `models.dev` if the cache is missing or past TTL.
    BlockingIfStale,
    /// Spawn a detached background `pricing sync --if-stale` process if missing or past TTL.
    SpawnIfStale,
}

/// Per-million-token USD pricing rates shared by base models and context-length tiers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct TokenRates {
    #[serde(rename = "input_per_mtok")]
    input: f64,
    #[serde(rename = "cache_read_per_mtok")]
    cache_read: f64,
    #[serde(rename = "cache_write_per_mtok")]
    cache_write: f64,
    #[serde(rename = "output_per_mtok")]
    output: f64,
}

impl TokenRates {
    fn is_valid(self) -> bool {
        [self.input, self.cache_read, self.cache_write, self.output]
            .iter()
            .all(|v| v.is_finite() && *v >= 0.0)
    }

    fn cost_usd(self, input: u64, cache_read: u64, cache_write: u64, output: u64) -> Option<f64> {
        let cost = ((input as f64) * self.input
            + (cache_read as f64) * self.cache_read
            + (cache_write as f64) * self.cache_write
            + (output as f64) * self.output)
            / 1_000_000.0;
        cost.is_finite().then(|| round_usd_6(cost))
    }
}

/// Context-length pricing tier overriding base rates above `min_context_tokens`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
struct ContextPricingTier {
    /// Strict lower bound (`prompt_context_tokens > min_context_tokens`) for activating this tier.
    min_context_tokens: u64,
    #[serde(flatten)]
    rates: TokenRates,
}

/// Per-million-token pricing rates supplied by `models.dev`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ModelPricingRate {
    #[serde(flatten)]
    rates: TokenRates,
    /// Optional context-length pricing tiers sorted ascending by `min_context_tokens`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    context_tiers: Vec<ContextPricingTier>,
}

/// Persisted `models.dev` cache envelope stored in `$XDG_CACHE_HOME/agy-statusline/models_dev_pricing.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct CachedPricingFile {
    fetched_at: u64,
    #[serde(default)]
    models: BTreeMap<String, ModelPricingRate>,
}

impl ModelPricingRate {
    fn estimate_cost_usd(
        &self,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        output_tokens: u64,
    ) -> Option<f64> {
        let prompt_context_tokens = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        let rates = self
            .context_tiers
            .iter()
            .rfind(|tier| prompt_context_tokens > tier.min_context_tokens)
            .map_or(self.rates, |tier| tier.rates);
        rates.cost_usd(
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
struct IndexedEntry {
    key: String,
    pat_lower: String,
    pat_norm: String,
    rate: ModelPricingRate,
}

/// Indexed model pricing catalog.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PricingCatalog {
    entries: Vec<IndexedEntry>,
    exact_raw: HashMap<String, usize>,
    exact_norm: HashMap<String, usize>,
}

impl PricingCatalog {
    /// Builds a pre-indexed [`PricingCatalog`] from a map of model patterns to rates.
    fn from_models(models: BTreeMap<String, ModelPricingRate>) -> Self {
        let mut entries = Vec::with_capacity(models.len());
        let mut exact_raw: HashMap<String, usize> = HashMap::with_capacity(models.len());
        let mut exact_norm: HashMap<String, usize> = HashMap::with_capacity(models.len());

        for (pattern, mut rate) in models {
            if !rate.rates.is_valid() {
                continue;
            }
            let pat_lower = pattern.trim().to_ascii_lowercase();
            if pat_lower.is_empty() {
                continue;
            }
            rate.context_tiers
                .retain(|t| t.min_context_tokens > 0 && t.rates.is_valid());
            rate.context_tiers
                .sort_by_key(|tier| tier.min_context_tokens);
            let pat_norm = normalize_model_key(&pat_lower);
            let idx = entries.len();
            entries.push(IndexedEntry {
                key: pattern,
                pat_lower: pat_lower.clone(),
                pat_norm: pat_norm.clone(),
                rate,
            });
            exact_raw.entry(pat_lower).or_insert(idx);
            if !pat_norm.is_empty() {
                exact_norm.entry(pat_norm).or_insert(idx);
            }
        }

        Self {
            entries,
            exact_raw,
            exact_norm,
        }
    }

    /// Loads rates from an explicit `cache_dir` using `mode` (returns empty catalog when `None`).
    pub(crate) fn load_effective_in(
        cache_dir: Option<&Path>,
        mode: SyncMode,
        now_unix_secs: u64,
    ) -> Self {
        Self::load_effective_with(
            cache_dir,
            mode,
            now_unix_secs,
            DEFAULT_PRICING_TTL_SECS,
            fetch_models_dev_via_curl,
        )
    }

    /// Loads effective pricing with an explicit cache path, TTL, and fetcher boundary for deterministic tests.
    pub(super) fn load_effective_with<F>(
        cache_dir: Option<&Path>,
        mode: SyncMode,
        now_unix_secs: u64,
        ttl_secs: u64,
        fetcher: F,
    ) -> Self
    where
        F: FnOnce(&str) -> io::Result<String>,
    {
        let Some(dir) = cache_dir else {
            return Self::default();
        };
        let cached = load_cached_file(&dir.join(MODELS_DEV_CACHE_FILE));
        let is_fresh = cached
            .as_ref()
            .is_some_and(|c| is_within_ttl(c.fetched_at, now_unix_secs, ttl_secs));

        let active = if is_fresh {
            cached
        } else {
            match mode {
                SyncMode::Offline => cached,
                SyncMode::BlockingIfStale => {
                    if !is_safe_pricing_cache_dir(dir) || is_in_retry_cooldown(dir, now_unix_secs) {
                        cached
                    } else if let Ok(fresh) = sync_models_dev_to_dir(dir, now_unix_secs, fetcher) {
                        Some(fresh)
                    } else {
                        record_retry_cooldown(dir, now_unix_secs);
                        cached
                    }
                }
                SyncMode::SpawnIfStale => {
                    trigger_background_sync_if_allowed(
                        dir,
                        now_unix_secs,
                        spawn_background_pricing_sync,
                    );
                    cached
                }
            }
        };

        Self::from_models(active.map_or_default(|c| c.models))
    }

    /// Estimates USD cost for one turn if any candidate model string matches a valid entry.
    #[cfg(test)]
    fn estimate_cost(
        &self,
        candidates: &[&str],
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        output_tokens: u64,
    ) -> Option<(String, f64)> {
        let entry_idx = self.resolve_entry_idx(candidates)?;
        self.estimate_cost_for_entry(
            entry_idx,
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        )
    }

    /// Resolves the best matching catalog entry index for `candidates`, independent of token counts.
    pub(super) fn resolve_entry_idx(&self, candidates: &[&str]) -> Option<usize> {
        if self.entries.is_empty() {
            return None;
        }
        let lowered_candidates: Vec<(String, String)> = candidates
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| !c.is_empty())
            .map(|raw| {
                let norm = normalize_model_key(&raw);
                (raw, norm)
            })
            .collect();
        if lowered_candidates.is_empty() {
            return None;
        }

        let matched = lowered_candidates
            .iter()
            .find_map(|(raw, _)| self.exact_raw.get(raw))
            .or_else(|| {
                lowered_candidates
                    .iter()
                    .find_map(|(_, norm)| self.exact_norm.get(norm))
            })
            .copied();

        // Substring fallback prefers the longest match, breaking equal-length ties by
        // preferring literal raw matches over separator-normalized matches, then key order.
        let matched = matched.or_else(|| {
            self.entries
                .iter()
                .enumerate()
                .filter_map(|(idx, entry)| {
                    let score = if lowered_candidates
                        .iter()
                        .any(|(raw, _)| raw.contains(&entry.pat_lower))
                    {
                        (entry.pat_lower.len(), true)
                    } else if !entry.pat_norm.is_empty()
                        && lowered_candidates
                            .iter()
                            .any(|(_, norm)| norm.contains(&entry.pat_norm))
                    {
                        (entry.pat_norm.len(), false)
                    } else {
                        return None;
                    };
                    Some((score, Reverse(&entry.key), idx))
                })
                .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
                .map(|(_, _, idx)| idx)
        });

        matched.or_else(|| self.resolve_orchestrator_alias_idx(&lowered_candidates))
    }

    /// Computes USD cost for a pre-resolved catalog entry index.
    pub(super) fn estimate_cost_for_entry(
        &self,
        entry_idx: usize,
        input_tokens: u64,
        cache_read_tokens: u64,
        cache_write_tokens: u64,
        output_tokens: u64,
    ) -> Option<(String, f64)> {
        let entry = self.entries.get(entry_idx)?;
        let cost = entry.rate.estimate_cost_usd(
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
            output_tokens,
        )?;
        Some((entry.key.clone(), cost))
    }

    /// Returns `true` when `response_model` carries an explicit orchestrator codename or
    /// `model_display_name` carries any specific model/version token beyond generic family,
    /// role, and effort words.
    pub(super) fn has_specific_model_qualifier(
        response_model: Option<&str>,
        model_display_name: Option<&str>,
    ) -> bool {
        let resp_has_codename = response_model
            .map(|s| normalize_model_key(s.trim()))
            .is_some_and(|norm| extract_orchestrator_codename(&norm).is_some());
        let disp_is_specific = model_display_name
            .map(|s| normalize_model_key(s.trim()))
            .is_some_and(|norm| norm.split_whitespace().any(|w| !is_generic_family_token(w)));
        resp_has_codename || disp_is_specific
    }

    fn find_best_canonical_gemini_entry(
        &self,
        codename: &str,
        requested_ver: Option<(u32, u32)>,
    ) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(idx, entry)| {
                let (ver, entry_codename) = parse_canonical_gemini_codename_entry(entry)?;
                (entry_codename == codename && requested_ver.is_none_or(|req| ver == req))
                    .then_some((
                        (ver, entry.pat_lower.contains('-')),
                        Reverse(&entry.key),
                        idx,
                    ))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, _, idx)| idx)
    }

    fn resolve_orchestrator_alias_idx(&self, candidates: &[(String, String)]) -> Option<usize> {
        // Dynamically resolve an explicit orchestrator codename against canonical Gemini entries
        // in the loaded catalog (no hardcoded generation or cross-tier fallback).
        // Scan all post-`orchestrator` tokens across candidates so non-catalog routing tags
        // (e.g. `-v2`, `-b`, `-agent`) do not shadow a real codename later in the same string
        // or in a subsequent candidate such as `model_display_name`.
        let fallback_ver = candidates
            .iter()
            .filter(|(_, norm)| norm.split_whitespace().any(|w| w == "orchestrator"))
            .find_map(|(_, norm)| extract_explicit_version(norm));

        for (_, norm) in candidates {
            let requested_ver = extract_explicit_version(norm).or(fallback_ver);
            for codename in orchestrator_codename_candidates(norm) {
                if let Some(idx) = self.find_best_canonical_gemini_entry(codename, requested_ver) {
                    return Some(idx);
                }
            }
        }
        None
    }
}

fn is_generic_family_token(word: &str) -> bool {
    crate::agy::model::is_generic_model_noise_token(word)
        || matches!(word, "gemini" | "orchestrator" | "antigravity" | "google")
}

fn orchestrator_codename_candidates(norm: &str) -> impl Iterator<Item = &str> {
    norm.split_whitespace()
        .skip_while(|&w| w != "orchestrator")
        .skip(1)
        .filter(|w| {
            !crate::agy::model::is_generic_model_noise_token(w)
                && !w.bytes().all(|b| b.is_ascii_digit())
        })
}

fn extract_orchestrator_codename(norm: &str) -> Option<&str> {
    orchestrator_codename_candidates(norm).next()
}

fn extract_explicit_version(norm: &str) -> Option<(u32, u32)> {
    // Only inspect tokens before `orchestrator` so trailing date/build suffixes
    // (e.g. `gemini-pro-orchestrator-2026-04`) are never misread as generation numbers.
    let mut words = norm.split_whitespace().take_while(|&w| w != "orchestrator");
    while let Some(w) = words.next() {
        if let Ok(major) = w.parse::<u32>() {
            let minor = words
                .next()
                .and_then(|next| next.parse::<u32>().ok())
                .unwrap_or(0);
            return Some((major, minor));
        }
    }
    None
}

/// Parses a canonical unprefixed Gemini catalog key (`gemini-<major>[.<minor>]-<codename>` or
/// separator-equivalent `Gemini 4 Argon`), excluding provider-prefixed (`vertex/...`),
/// regional (`...@eu`), and variant-suffixed (`...-contributor`) keys.
fn parse_canonical_gemini_codename_entry(entry: &IndexedEntry) -> Option<((u32, u32), &str)> {
    if entry.pat_lower.contains('/') || entry.pat_lower.contains('@') {
        return None;
    }
    let mut words = entry.pat_norm.split_whitespace();
    if words.next()? != "gemini" {
        return None;
    }
    let major = words.next()?.parse::<u32>().ok()?;
    let third = words.next()?;
    let (minor, codename) = match third.parse::<u32>() {
        Ok(minor) => (minor, words.next()?),
        Err(_) => (0, third),
    };
    if words.next().is_some() {
        return None;
    }
    Some(((major, minor), codename))
}

pub(super) fn normalize_model_key(raw: &str) -> String {
    tokenize_alnum_lower(raw).join(" ")
}

fn load_cached_file(path: &Path) -> Option<CachedPricingFile> {
    let (bytes, _) = read_bounded_regular_file(path, MAX_PRICING_JSON_BYTES).ok()?;
    serde_json::from_slice::<CachedPricingFile>(&bytes).ok()
}

/// Inspects `models_dev_pricing.json` under `cache_dir` and returns a concise diagnostic status.
pub(crate) fn inspect_pricing_cache(cache_dir: &Path, now_unix_secs: u64) -> String {
    #[derive(Deserialize)]
    #[expect(
        clippy::zero_sized_map_values,
        reason = "counts JSON object keys without allocating value ASTs"
    )]
    struct Summary {
        fetched_at: u64,
        #[serde(default)]
        models: BTreeMap<String, IgnoredAny>,
    }

    let path = cache_dir.join(MODELS_DEV_CACHE_FILE);
    let (bytes, _) = match read_bounded_regular_file(&path, MAX_PRICING_JSON_BYTES) {
        Ok(read) => read,
        Err(BoundedReadError::Missing) => return "not found".to_string(),
        Err(BoundedReadError::Symlink) => return "symlink (ignored)".to_string(),
        Err(BoundedReadError::NotAFile) => return "not a regular file (ignored)".to_string(),
        Err(BoundedReadError::Oversized(_)) => {
            return "corrupt (exceeds maximum inspected size)".to_string();
        }
        Err(BoundedReadError::Io(e)) => return format!("unreadable ({e})"),
    };
    let parsed: Summary = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            let reason: String = sanitize_inline_text(&e.to_string())
                .chars()
                .take(80)
                .collect();
            return format!("corrupt ({reason})");
        }
    };
    let freshness = if is_within_ttl(parsed.fetched_at, now_unix_secs, DEFAULT_PRICING_TTL_SECS) {
        "fresh"
    } else {
        "stale"
    };
    format!("found, {} models ({freshness})", parsed.models.len())
}

fn is_in_retry_cooldown(cache_dir: &Path, now_unix_secs: u64) -> bool {
    let Ok((bytes, _)) = read_bounded_regular_file(&cache_dir.join(MODELS_DEV_ERR_FILE), 64) else {
        return false;
    };
    let Some(ts) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
    else {
        return false;
    };
    is_within_ttl(ts, now_unix_secs, PRICING_RETRY_COOLDOWN_SECS)
}

fn record_retry_cooldown(cache_dir: &Path, now_unix_secs: u64) {
    let err_path = cache_dir.join(MODELS_DEV_ERR_FILE);
    if !is_safe_cache_target(&err_path) {
        return;
    }
    let _ = atomic_write_cache(&err_path, format!("{now_unix_secs}\n").as_bytes());
}

fn spawn_background_pricing_sync() {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let _ = Command::new(exe)
        .args(["pricing", "sync", "--if-stale"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Fetches `url` using `curl` with bounded connect/total timeouts and response size limit.
pub(super) fn fetch_models_dev_via_curl(url: &str) -> io::Result<String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "--connect-timeout", "5", "--max-time", "15", url]);
    let out =
        match run_command_stdout_bounded(&mut cmd, Duration::from_secs(16), MAX_PRICING_JSON_BYTES)
        {
            Ok(out) => out,
            Err(BoundedCommandError::TimedOut) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "curl timed out fetching models.dev pricing",
                ));
            }
            Err(BoundedCommandError::Io(err)) => return Err(err),
        };
    if out.truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "models.dev response exceeded size limit",
        ));
    }
    if !out.status.is_some_and(|s| s.success()) {
        return Err(io::Error::other(match out.status {
            Some(status) => format!("curl failed ({status})"),
            None => "curl failed".to_string(),
        }));
    }
    String::from_utf8(out.stdout).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

const CANONICAL_PROVIDERS: &[&str] = &[
    "google",
    "anthropic",
    "openai",
    "deepseek",
    "xai",
    "mistral",
    "meta-llama",
];

/// Tolerant wrapper that discards malformed/non-matching JSON subtrees without failing the document.
#[derive(Deserialize)]
#[serde(untagged)]
enum Maybe<T> {
    Some(T),
    Ignore(IgnoredAny),
}

impl<T> Default for Maybe<T> {
    fn default() -> Self {
        Self::Ignore(IgnoredAny)
    }
}

impl<T> Maybe<T> {
    fn ok(&self) -> Option<&T> {
        match self {
            Self::Some(v) => Some(v),
            Self::Ignore(_) => None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawRateFields {
    input: Maybe<f64>,
    output: Maybe<f64>,
    cache_read: Maybe<f64>,
    cache_write: Maybe<f64>,
}

impl RawRateFields {
    fn resolve(&self, base: TokenRates) -> TokenRates {
        let get = |m: &Maybe<f64>, fb| m.ok().copied().unwrap_or(fb);
        TokenRates {
            input: get(&self.input, base.input),
            cache_read: get(&self.cache_read, base.cache_read),
            cache_write: get(&self.cache_write, base.cache_write),
            output: get(&self.output, base.output),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawTierMeta {
    #[serde(rename = "type")]
    kind: Maybe<String>,
    size: Maybe<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawTier {
    tier: Maybe<RawTierMeta>,
    #[serde(flatten)]
    rates: RawRateFields,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawCost {
    #[serde(flatten)]
    rates: RawRateFields,
    tiers: Maybe<Vec<Maybe<RawTier>>>,
    context_over_200k: Maybe<RawRateFields>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawModel {
    cost: Maybe<RawCost>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawProvider {
    models: Maybe<BTreeMap<String, Maybe<RawModel>>>,
}

impl RawCost {
    fn to_rate(&self) -> Option<ModelPricingRate> {
        let base = self.rates.resolve(TokenRates::default());
        if !base.is_valid() || (base.input == 0.0 && base.output == 0.0) {
            return None;
        }
        let mut context_tiers: Vec<ContextPricingTier> = self
            .tiers
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let tier = t.ok()?;
                let meta = tier.tier.ok()?;
                if meta.kind.ok().map(String::as_str) != Some("context") {
                    return None;
                }
                let min_context_tokens = meta.size.ok().copied().filter(|&s| s > 0)?;
                let rates = tier.rates.resolve(base);
                rates.is_valid().then_some(ContextPricingTier {
                    min_context_tokens,
                    rates,
                })
            })
            .collect();

        if context_tiers.is_empty() {
            if let Some(over_200k) = self.context_over_200k.ok() {
                let rates = over_200k.resolve(base);
                if rates.is_valid() {
                    context_tiers.push(ContextPricingTier {
                        min_context_tokens: 200_000,
                        rates,
                    });
                }
            }
        }

        context_tiers.sort_by_key(|tier| tier.min_context_tokens);
        context_tiers.dedup_by_key(|tier| tier.min_context_tokens);
        Some(ModelPricingRate {
            rates: base,
            context_tiers,
        })
    }
}

/// Parses `https://models.dev/api.json` payload into a flat `model_id -> ModelPricingRate` map.
///
/// Canonical direct providers (`google`, `anthropic`, `openai`, etc.) take precedence over
/// aggregator/cloud-reseller providers when identical or separator-equivalent model IDs appear
/// under multiple providers.
fn parse_models_dev_json(raw: &str) -> io::Result<BTreeMap<String, ModelPricingRate>> {
    let providers: BTreeMap<String, Maybe<RawProvider>> = serde_json::from_str(raw)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid JSON: {e}")))?;

    let mut out = BTreeMap::new();
    let mut canonical_norm_keys = HashSet::new();

    for &prov_id in CANONICAL_PROVIDERS {
        if let Some(prov) = providers.get(prov_id).and_then(Maybe::ok) {
            insert_provider_models(prov, &mut out, &mut canonical_norm_keys, true);
        }
    }
    for (prov_id, prov_val) in &providers {
        if !CANONICAL_PROVIDERS.contains(&prov_id.as_str()) {
            if let Some(prov) = prov_val.ok() {
                insert_provider_models(prov, &mut out, &mut canonical_norm_keys, false);
            }
        }
    }

    Ok(out)
}

fn insert_provider_models(
    prov: &RawProvider,
    out: &mut BTreeMap<String, ModelPricingRate>,
    canonical_norm_keys: &mut HashSet<String>,
    canonical: bool,
) {
    let Some(models) = prov.models.ok() else {
        return;
    };
    for (model_id, model_val) in models {
        let Some(rate) = model_val
            .ok()
            .and_then(|m| m.cost.ok())
            .and_then(RawCost::to_rate)
        else {
            continue;
        };
        let key = model_id.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let norm_key = normalize_model_key(&key);
        if canonical {
            out.insert(key, rate);
            if !norm_key.is_empty() {
                canonical_norm_keys.insert(norm_key);
            }
        } else if !out.contains_key(&key)
            && (norm_key.is_empty() || !canonical_norm_keys.contains(&norm_key))
        {
            out.insert(key, rate);
        }
    }
}

fn sync_models_dev_to_dir<F>(
    cache_dir: &Path,
    now_unix_secs: u64,
    fetcher: F,
) -> io::Result<CachedPricingFile>
where
    F: FnOnce(&str) -> io::Result<String>,
{
    let target = cache_dir.join(MODELS_DEV_CACHE_FILE);
    if !is_safe_cache_target(&target) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to write pricing cache to unsafe target {}",
                target.display()
            ),
        ));
    }
    let raw = fetcher(MODELS_DEV_API_URL)?;
    let models = parse_models_dev_json(&raw)?;
    let cached = CachedPricingFile {
        fetched_at: now_unix_secs,
        models,
    };
    let encoded = serde_json::to_string(&cached)
        .map_err(|e| io::Error::other(format!("serialize pricing cache: {e}")))?;
    atomic_write_cache(&target, encoded.as_bytes())?;
    let err_path = cache_dir.join(MODELS_DEV_ERR_FILE);
    if is_safe_cache_target(&err_path) {
        let _ = fs::remove_file(&err_path);
    }
    Ok(cached)
}

/// Action requested for `agy-statusline pricing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PricingAction {
    /// Display current pricing cache status without network I/O.
    Status,
    /// Force-refresh pricing from `models.dev`.
    Sync,
    /// Refresh pricing only if the cache is missing or stale.
    SyncIfStale,
}

/// Runs the `agy-statusline pricing` subcommand (`status` or `sync [--if-stale]`).
pub fn run_pricing_command<W: io::Write>(
    cache_dir: &Path,
    action: PricingAction,
    out: &mut W,
) -> io::Result<()> {
    let now_unix_secs = unix_now_secs();
    let cache_path = cache_dir.join(MODELS_DEV_CACHE_FILE);
    let ttl_hours = DEFAULT_PRICING_TTL_SECS / 3_600;

    match action {
        PricingAction::Sync | PricingAction::SyncIfStale => {
            if action == PricingAction::SyncIfStale {
                if let Some(existing) = load_cached_file(&cache_path) {
                    if is_within_ttl(existing.fetched_at, now_unix_secs, DEFAULT_PRICING_TTL_SECS) {
                        return writeln!(
                            out,
                            "Pricing cache is fresh ({} models, ttl {ttl_hours}h): {}",
                            existing.models.len(),
                            cache_path.display()
                        );
                    }
                }
            }
            let synced =
                sync_models_dev_to_dir(cache_dir, now_unix_secs, fetch_models_dev_via_curl)?;
            writeln!(
                out,
                "Synced {} models from models.dev -> {}",
                synced.models.len(),
                cache_path.display()
            )
        }
        PricingAction::Status => {
            let cached = load_cached_file(&cache_path);
            let age_desc = match cached.as_ref().map(|c| c.fetched_at) {
                Some(ts) => {
                    let age = now_unix_secs.saturating_sub(ts);
                    let state = if is_within_ttl(ts, now_unix_secs, DEFAULT_PRICING_TTL_SECS) {
                        "fresh"
                    } else {
                        "stale"
                    };
                    format!("{age}s ago ({state}, ttl {ttl_hours}h)")
                }
                None => "not cached".to_string(),
            };
            writeln!(out, "Pricing cache: {}", cache_path.display())?;
            writeln!(
                out,
                "Models cached: {} ({age_desc})",
                cached.map_or(0, |c| c.models.len())
            )
        }
    }
}

pub(super) fn round_usd_6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_from(entries: &[(&str, f64, f64)]) -> PricingCatalog {
        PricingCatalog::from_models(
            entries
                .iter()
                .map(|&(k, input_per_mtok, output_per_mtok)| {
                    (
                        k.to_string(),
                        ModelPricingRate {
                            rates: TokenRates {
                                input: input_per_mtok,
                                output: output_per_mtok,
                                ..Default::default()
                            },
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        )
    }

    fn cost_1m(cat: &PricingCatalog, cands: &[&str]) -> Option<(String, f64)> {
        cat.estimate_cost(cands, 1_000_000, 0, 0, 0)
    }

    fn hit(cat: &PricingCatalog, cands: &[&str], key: &str, usd: f64) {
        let (k, u) = cost_1m(cat, cands).expect("expected pricing match");
        assert_eq!(k, key);
        assert!((u - usd).abs() < 1e-6, "got {u}, want {usd}");
    }

    fn tiered(cat: &PricingCatalog, model: &str, t: (u64, u64, u64, u64), usd: f64) {
        let (_, got) = cat.estimate_cost(&[model], t.0, t.1, t.2, t.3).unwrap();
        assert!((got - usd).abs() < 1e-6, "got {got}, want {usd}");
    }

    #[test]
    fn pricing_catalog_prefers_exact_specificity_then_longest_deterministic_substring() {
        let cat = catalog_from(&[
            ("claude-sonnet", 1.0, 2.0),
            ("claude-sonnet-4-6-thinking", 10.0, 20.0),
            ("alpha-a", 3.0, 0.0),
            ("alpha-b", 9.0, 0.0),
        ]);
        let c = &cat;
        hit(
            c,
            &[
                "claude-sonnet-4-6-thinking",
                "Claude Sonnet 4.6 (Thinking)",
                "claude-sonnet",
            ],
            "claude-sonnet-4-6-thinking",
            10.0,
        );
        assert_eq!(
            cost_1m(c, &["alpha.b", "alpha-a"]),
            Some(("alpha-a".to_owned(), 3.0))
        );
        hit(c, &["alpha-b-and-alpha-a-model"], "alpha-a", 3.0);
    }

    #[test]
    fn models_dev_sync_respects_ttl_and_normalizes_model_names() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let sample_api = r#"{
          "reseller": { "models": { "gemini-4-hydrogen": { "cost": { "input": 99.0, "output": 99.0 } } } },
          "google": { "models": {
            "gemini-4-hydrogen": { "cost": { "input": 1.5, "output": 7.5, "cache_read": 0.075 } },
            "gemini-4-carbon": { "cost": { "input": 2.0, "output": 10.0, "cache_read": 0.1 } },
            "gemini-4-argon": { "cost": { "input": 2.0, "output": 10.0, "cache_read": 0.1 } }
          } },
          "anthropic": { "models": {
            "claude-opus-5-5": { "cost": { "input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_write": 5.0 } }
          } }
        }"#;

        let (t0, mut calls) = (1_700_000_000, 0usize);
        let cat = PricingCatalog::load_effective_with(
            Some(&cache_dir),
            SyncMode::BlockingIfStale,
            t0,
            DEFAULT_PRICING_TTL_SECS,
            |_| {
                calls += 1;
                Ok(sample_api.to_string())
            },
        );
        assert_eq!(calls, 1);
        let c = &cat;
        hit(c, &["gemini-4-hydrogen"], "gemini-4-hydrogen", 1.5);
        hit(c, &["Claude Opus 5.5"], "claude-opus-5-5", 4.0);
        hit(c, &["Gemini 4 Carbon (High)"], "gemini-4-carbon", 2.0);
        hit(
            c,
            &["gemini-pro-orchestrator", "Orchestrator (Carbon)"],
            "gemini-4-carbon",
            2.0,
        );
        hit(
            c,
            &["gemini-pro-orchestrator-argon", "Orchestrator (Argon)"],
            "gemini-4-argon",
            2.0,
        );

        let _fresh = PricingCatalog::load_effective_with(
            Some(&cache_dir),
            SyncMode::BlockingIfStale,
            t0 + 100,
            DEFAULT_PRICING_TTL_SECS,
            |_| -> io::Result<String> { panic!("unexpected fetch while cache is fresh") },
        );
    }

    #[test]
    fn orchestrator_alias_resolves_dynamically_across_generations_without_hardcoded_fallbacks() {
        let cat = catalog_from(&[
            ("gemini-4-carbon", 2.0, 10.0),
            ("Gemini 4 Argon", 4.0, 20.0),
            ("gemini-4-neon", 3.0, 15.0),
            ("gemini-5.2-neon", 5.5, 25.0),
            ("vertex/gemini-9-neon", 99.0, 99.0),
            ("gemini-9-neon@eu", 88.0, 88.0),
            ("gemini-9-neon-contributor", 77.0, 77.0),
            ("Gemini 4 Krypton", 6.25, 30.0),
        ]);
        let ok = |cands: &[&str], k, u| hit(&cat, cands, k, u);
        let miss = |cands: &[&str]| assert_eq!(cost_1m(&cat, cands), None);

        ok(
            &["gemini-pro-orchestrator", "Orchestrator (Neon)"],
            "gemini-5.2-neon",
            5.5,
        );
        ok(&["gemini-pro-orchestrator-neon"], "gemini-5.2-neon", 5.5);
        ok(
            &["gemini-pro-orchestrator", "Gemini 4 Orchestrator (Neon)"],
            "gemini-4-neon",
            3.0,
        );
        ok(
            &["gemini-pro-orchestrator-2026-04", "Orchestrator (Neon)"],
            "gemini-5.2-neon",
            5.5,
        );
        miss(&["gemini-pro-orchestrator", "Gemini 6 Orchestrator (Neon)"]);
        ok(
            &["gemini-pro-orchestrator-g1-pro", "Orchestrator (Argon)"],
            "Gemini 4 Argon",
            4.0,
        );
        ok(
            &["gemini-pro-orchestrator", "Orchestrator (Krypton) (High)"],
            "Gemini 4 Krypton",
            6.25,
        );

        miss(&["gemini-pro-orchestrator"]);
        miss(&["gemini-pro-orchestrator", "Orchestrator (High)"]);
        miss(&["gemini-pro-orchestrator-g1-pro"]);
        miss(&["gemini-flash-worker-agy", "Gemini Flash"]);
        miss(&["gemini-pro-orchestrator", "Orchestrator (Xenon)"]);
    }

    #[test]
    fn orchestrator_alias_skips_unmatched_tokens_across_candidates_and_preserves_version_pinning() {
        let cat = catalog_from(&[
            ("gemini-4-carbon", 2.0, 10.0),
            ("gemini-4-argon", 4.0, 20.0),
            ("gemini-4-neon", 3.0, 15.0),
            ("gemini-5.2-neon", 5.5, 25.0),
        ]);
        let ok = |cands: &[&str], k, u| hit(&cat, cands, k, u);
        ok(
            &["gemini-pro-orchestrator-v2", "Orchestrator (Argon)"],
            "gemini-4-argon",
            4.0,
        );
        ok(
            &["gemini-pro-orchestrator-b", "Orchestrator (Argon)"],
            "gemini-4-argon",
            4.0,
        );
        ok(
            &["gemini-pro-orchestrator-agent", "Orchestrator (Argon)"],
            "gemini-4-argon",
            4.0,
        );
        ok(&["Orchestrator (v2) (Carbon)"], "gemini-4-carbon", 2.0);
        ok(
            &["gemini-4-orchestrator-v2", "Orchestrator (Neon)"],
            "gemini-4-neon",
            3.0,
        );

        let gen5 = catalog_from(&[("gemini-5.2-neon", 5.5, 25.0)]);
        assert_eq!(
            cost_1m(&gen5, &["gemini-4-orchestrator-v2", "Orchestrator (Neon)"]),
            None
        );
    }

    #[test]
    fn parse_models_dev_json_blocks_reseller_punctuation_collisions() {
        let sample_api = r#"{
          "google": { "models": { "gemini-3.8-flash": { "cost": { "input": 0.75, "output": 3.0 } } } },
          "frogbot": { "models": { "gemini-3-8-flash": { "cost": { "input": 1.50, "output": 6.0 } } } },
          "anthropic": { "models": { "claude-opus-5-5": { "cost": { "input": 4.00, "output": 20.0 } } } },
          "aigrow": { "models": {
            "claude-opus-5.5": { "cost": { "input": 1.60, "output": 8.0 } },
            "reseller-only-model": { "cost": { "input": 0.50, "output": 1.0 } }
          } }
        }"#;

        let parsed = parse_models_dev_json(sample_api).unwrap();
        assert!(
            parsed.contains_key("gemini-3.8-flash") && !parsed.contains_key("gemini-3-8-flash")
        );
        assert!(parsed.contains_key("claude-opus-5-5") && !parsed.contains_key("claude-opus-5.5"));
        assert!(parsed.contains_key("reseller-only-model"));

        let cat = PricingCatalog::from_models(parsed);
        hit(&cat, &["gemini-3.8-flash-tiered"], "gemini-3.8-flash", 0.75);
        hit(&cat, &["Claude Opus 5.5"], "claude-opus-5-5", 4.0);
    }

    #[test]
    fn substring_fallback_ranks_raw_match_above_normalized_match() {
        let cat = catalog_from(&[
            ("gemini-3-8-flash", 1.50, 6.0),
            ("gemini-3.8-flash", 0.75, 3.0),
        ]);
        hit(&cat, &["gemini-3.8-flash-tiered"], "gemini-3.8-flash", 0.75);
        hit(&cat, &["gemini-3-8-flash-tiered"], "gemini-3-8-flash", 1.50);

        let short_vs_long = catalog_from(&[("o3", 2.0, 8.0), ("o3-pro", 20.0, 80.0)]);
        hit(&short_vs_long, &["o3 Pro (High)"], "o3-pro", 20.0);
    }

    #[test]
    fn context_tiered_pricing_applies_cost_tiers_and_over_200k_fallback() {
        let sample_api = r#"{
          "openai": { "models": { "gpt-5.4": { "cost": {
            "input": 2.5, "output": 15.0, "cache_read": 0.25, "cache_write": 3.0,
            "tiers": [
              { "tier": { "type": "batch", "size": 1000 }, "input": 99.0 },
              { "tier": { "type": "context", "size": 272000 }, "input": 5.0, "output": 22.5, "cache_read": 0.5 }
            ]
          } } } },
          "anthropic": { "models": {
            "claude-haiku-next": { "cost": {
              "input": 1.0, "output": 5.0, "cache_read": 0.1, "cache_write": 1.25,
              "tiers": [
                { "tier": { "type": "context", "size": 200000 }, "input": 3.0, "output": 15.0 },
                { "tier": { "type": "context", "size": 100000 }, "input": 2.0, "output": 10.0 }
              ],
              "context_over_200k": { "input": 99.0, "output": 99.0 }
            } },
            "claude-sonnet-legacy": { "cost": {
              "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75,
              "context_over_200k": { "input": 6.0, "output": 22.5, "cache_read": 0.6 }
            } }
          } }
        }"#;

        let cat = PricingCatalog::from_models(parse_models_dev_json(sample_api).unwrap());
        let t = |m, toks, usd| tiered(&cat, m, toks, usd);
        t("gpt-5.4", (172_000, 100_000, 0, 100_000), 1.955);
        t("gpt-5.4", (172_001, 100_000, 0, 100_000), 3.160_005);
        t("gpt-5.4", (200_000, 0, 100_000, 0), 1.3);
        t("claude-haiku-next", (100_000, 0, 0, 0), 0.1);
        t("claude-haiku-next", (100_001, 0, 0, 0), 0.200_002);
        t("claude-haiku-next", (200_000, 0, 0, 0), 0.4);
        t("claude-haiku-next", (200_001, 0, 0, 0), 0.600_003);
        t("claude-sonnet-legacy", (100_000, 50_000, 50_000, 0), 0.5025);
        t(
            "claude-sonnet-legacy",
            (100_001, 50_000, 50_000, 0),
            0.817_506,
        );
    }

    #[cfg(unix)]
    fn assert_symlink_cache_rejected(dir: &Path) {
        assert_eq!(
            pricing_cache_fingerprint(Some(dir)),
            PricingFileFingerprint::default()
        );
        assert!(load_cached_file(&dir.join(MODELS_DEV_CACHE_FILE)).is_none());
        assert_eq!(inspect_pricing_cache(dir, 1000), "symlink (ignored)");
    }

    #[cfg(unix)]
    #[test]
    fn pricing_cache_fingerprint_and_loader_consistently_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join(MODELS_DEV_CACHE_FILE);
        fs::write(&real_file, r#"{"fetched_at":1000,"models":{}}"#).unwrap();
        assert!(pricing_cache_fingerprint(Some(&real_dir)).exists);

        let file_link = dir.path().join("file_link");
        fs::create_dir_all(&file_link).unwrap();
        symlink(&real_file, file_link.join(MODELS_DEV_CACHE_FILE)).unwrap();
        assert_symlink_cache_rejected(&file_link);

        let sym_parent = dir.path().join("sym_parent");
        symlink(&real_dir, &sym_parent).unwrap();
        assert_symlink_cache_rejected(&sym_parent);
    }

    #[cfg(unix)]
    #[test]
    fn pricing_writes_cooldown_and_background_spawn_reject_symlinks() {
        use std::cell::Cell;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = dir.path().join("sym_dir");
        symlink(&real_dir, &sym_dir).unwrap();

        let (spawns, fetches) = (Cell::new(0usize), Cell::new(0usize));
        let spawn_at = |d: &Path, now| {
            maybe_spawn_pricing_sync_if_stale_with(Some(d), now, || spawns.set(spawns.get() + 1));
        };
        let sync_err_kind = |d: &Path| {
            sync_models_dev_to_dir(d, 10_000, |_| {
                fetches.set(fetches.get() + 1);
                Ok("{}".to_string())
            })
            .unwrap_err()
            .kind()
        };

        // Symlinked cache dir.
        spawn_at(&sym_dir, 10_000);
        assert_eq!(sync_err_kind(&sym_dir), io::ErrorKind::InvalidInput);
        assert_eq!((spawns.get(), fetches.get()), (0, 0));
        assert!(!real_dir.join(MODELS_DEV_ERR_FILE).exists());
        assert!(!real_dir.join(MODELS_DEV_CACHE_FILE).exists());

        // Symlinked cache file inside real dir.
        let file_link_dir = dir.path().join("file_link");
        fs::create_dir_all(&file_link_dir).unwrap();
        let sentinel_cache = dir.path().join("sentinel_cache.json");
        fs::write(&sentinel_cache, b"sentinel").unwrap();
        symlink(&sentinel_cache, file_link_dir.join(MODELS_DEV_CACHE_FILE)).unwrap();

        spawn_at(&file_link_dir, 10_000);
        assert_eq!(sync_err_kind(&file_link_dir), io::ErrorKind::InvalidInput);
        assert_eq!((spawns.get(), fetches.get()), (0, 0));
        assert!(!file_link_dir.join(MODELS_DEV_ERR_FILE).exists());
        assert_eq!(fs::read(&sentinel_cache).unwrap(), b"sentinel");

        // Symlinked .err file inside real dir: rejects spawn/overwrite and sync never unlinks it.
        let err_link_dir = dir.path().join("err_link");
        fs::create_dir_all(&err_link_dir).unwrap();
        let sentinel_err = dir.path().join("sentinel.err");
        fs::write(&sentinel_err, b"keep").unwrap();
        let err_symlink = err_link_dir.join(MODELS_DEV_ERR_FILE);
        symlink(&sentinel_err, &err_symlink).unwrap();

        spawn_at(&err_link_dir, 10_000);
        assert_eq!(spawns.get(), 0);
        assert_eq!(fs::read(&sentinel_err).unwrap(), b"keep");
        sync_models_dev_to_dir(&err_link_dir, 10_000, |_| Ok("{}".to_string())).unwrap();
        assert!(fs::symlink_metadata(&err_symlink)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&sentinel_err).unwrap(), b"keep");

        // Regular cache dir spawns once and respects cooldown on subsequent ticks.
        spawn_at(&real_dir, 10_000);
        spawn_at(&real_dir, 10_050);
        assert_eq!(spawns.get(), 1);
        assert!(real_dir.join(MODELS_DEV_ERR_FILE).is_file());
    }
}
