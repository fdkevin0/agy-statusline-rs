//! Protobuf decoder for AGY generation, step, and trajectory metadata backed by `prost`.
//!
//! Extracts turn timing, token counts, usage identities, retry attempts, model
//! metadata, timestamps, and context window metadata from
//! `CortexStepGeneratorMetadata` (`gen_metadata.data`), `CortexStepMetadata`
//! (`steps.metadata`), and `trajectory_metadata_blob.data`.
//!
//! Verified wire paths (from embedded `.proto` descriptors in `agy`):
//! - `CortexStepGeneratorMetadata`:
//!   - `chat_model` (`ChatModelMetadata`): field `1`
//!     - `model` (`Model` enum): field `3`
//!     - `usage` (`ModelUsageStats`): field `4`
//!       - `model_enum`: field `1`
//!       - `input_tokens`: field `2`
//!       - `output_tokens`: field `3`
//!       - `cache_write_tokens`: field `4`
//!       - `cache_read_tokens`: field `5`
//!       - `request_id`: field `7` (`string`)
//!       - `thinking_tokens`: field `9`
//!       - `response_output_tokens`: field `10`
//!       - `response_id`: field `11` (`string`)
//!       - `message_id`: field `12` (`string`)
//!     - `model_cost`: field `5` (`float` USD)
//!     - `chat_start_metadata` (`ChatStartMetadata`): field `9`
//!       - `created_at` (`google.protobuf.Timestamp`): field `4` (`seconds=1`)
//!       - `context_window_metadata` (`ContextWindowMetadata`): field `10`
//!         - `estimated_tokens_used`: field `1`
//!         - `max_context_tokens`: field `4`
//!     - `time_to_first_token` (`google.protobuf.Duration`): field `11` (`seconds=1`, `nanos=2`)
//!     - `streaming_duration` (`google.protobuf.Duration`): field `12` (`seconds=1`, `nanos=2`)
//!     - `retries` (repeated `RetryAttempt` -> `usage=2`, `error=3`, `reason_code=5`, `retry_delay=7`): field `17`
//!     - `response_model`: field `19` (`string`)
//!     - `extra_meta` (`map<string, string>` -> `key=1`, `value=2`; `cascade_id`): field `20`
//!     - `model_display_name`: field `21` (`string`)
//!   - `step_indices`: field `2` (`repeated uint32`, packed or unpacked)
//! - `CortexStepMetadata` (`steps.metadata`):
//!   - `created_at` (`google.protobuf.Timestamp`): field `1` (`seconds=1`)
//!   - `secondary_created_at` (`google.protobuf.Timestamp`): field `8` (`seconds=1`)
//!   - `usage` (`ModelUsageStats`): field `9`
//!   - `source_trajectory_step_info` (`cascade_id=4`): field `20`
//!   - `model_info` (`StepModelInfo`): field `24` (`model_enum=1`, `model_display_name=8`, `response_model=12`)
//!   - `retries` (repeated `RetryAttempt` -> `usage=2`, `error=3`, `reason_code=5`, `retry_delay=7`): field `28`
//! - `TrajectoryMetadataBlob` (`trajectory_metadata_blob.data`):
//!   - `created_at` (`google.protobuf.Timestamp`): field `2` (`seconds=1`)

use prost::Message;
use serde::{Deserialize, Serialize};

use crate::sys::fmt::{ascii_values_conflict, trimmed_non_empty};

/// Maximum character length preserved for decoded `RetryAttempt.error` excerpts.
const MAX_RETRY_ERROR_CHARS: usize = 320;

/// Minimum streaming decode duration (seconds) accepted as a valid turn speed sample.
const MIN_TURN_DECODE_SECS: f64 = 0.01;
/// Maximum decode throughput (tokens/second) accepted as a valid turn speed sample.
pub const MAX_TURN_SPEED_TPS: f64 = 10_000.0;
/// Maximum time-to-first-token (seconds) accepted as a valid TTFT sample.
pub const MAX_TTFT_SECS: f64 = 600.0;
/// Minimum valid `google.protobuf.Timestamp.seconds` (`0001-01-01T00:00:00Z`).
pub const MIN_TIMESTAMP_SECS: i64 = -62_135_596_800;
/// Maximum valid `google.protobuf.Timestamp.seconds` (`9999-12-31T23:59:59Z`).
pub const MAX_TIMESTAMP_SECS: i64 = 253_402_300_799;

#[derive(Clone, PartialEq, Message)]
struct GenMetadataBlob {
    #[prost(message, optional, tag = "1")]
    chat_model: Option<ChatModelMetadata>,
    #[prost(uint64, repeated, tag = "2")]
    step_indices: Vec<u64>,
}

#[derive(Clone, PartialEq, Message)]
struct RetryAttempt {
    #[prost(message, optional, tag = "2")]
    usage: Option<ModelUsage>,
    #[prost(string, optional, tag = "3")]
    error: Option<String>,
    #[prost(uint32, tag = "5")]
    reason_code: u32,
    #[prost(message, optional, tag = "7")]
    retry_delay: Option<ProtoDuration>,
}

/// Wire-compatible protobuf `map<string, string>` entry (`key = 1`, `value = 2`).
#[derive(Clone, PartialEq, Message)]
struct ProtoStringMapEntry {
    #[prost(string, tag = "1")]
    key: String,
    #[prost(string, tag = "2")]
    value: String,
}

#[derive(Clone, PartialEq, Message)]
struct ChatModelMetadata {
    #[prost(uint64, tag = "3")]
    model: u64,
    #[prost(message, optional, tag = "4")]
    usage: Option<ModelUsage>,
    #[prost(float, optional, tag = "5")]
    model_cost: Option<f32>,
    #[prost(message, optional, tag = "9")]
    chat_start_metadata: Option<ChatStartMetadata>,
    #[prost(message, optional, tag = "11")]
    time_to_first_token: Option<ProtoDuration>,
    #[prost(message, optional, tag = "12")]
    streaming_duration: Option<ProtoDuration>,
    #[prost(message, repeated, tag = "17")]
    retries: Vec<RetryAttempt>,
    #[prost(string, optional, tag = "19")]
    response_model: Option<String>,
    #[prost(message, repeated, tag = "20")]
    extra_meta: Vec<ProtoStringMapEntry>,
    #[prost(string, optional, tag = "21")]
    model_display_name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct ModelUsage {
    #[prost(uint64, tag = "1")]
    model_enum: u64,
    #[prost(uint64, tag = "2")]
    input_tokens: u64,
    #[prost(uint64, tag = "3")]
    output_tokens: u64,
    #[prost(uint64, tag = "4")]
    cache_write_tokens: u64,
    #[prost(uint64, tag = "5")]
    cache_read_tokens: u64,
    #[prost(string, optional, tag = "7")]
    request_id: Option<String>,
    #[prost(uint64, tag = "9")]
    thinking_tokens: u64,
    #[prost(uint64, tag = "10")]
    response_output_tokens: u64,
    #[prost(string, optional, tag = "11")]
    response_id: Option<String>,
    #[prost(string, optional, tag = "12")]
    message_id: Option<String>,
}

impl ModelUsage {
    /// Resolves total output tokens and thinking tokens consistently when providers
    /// split thinking (`f9`) and response (`f10`) output tokens or omit `f3`.
    fn resolved_tokens(&self) -> (u64, u64) {
        let output_tokens = self.output_tokens.max(
            self.thinking_tokens
                .saturating_add(self.response_output_tokens),
        );
        let thinking_tokens = output_tokens.min(self.thinking_tokens);
        (output_tokens, thinking_tokens)
    }

    fn into_attempt_record(self) -> UsageAttemptRecord {
        let (output_tokens, thinking_tokens) = self.resolved_tokens();
        UsageAttemptRecord {
            model_enum: self.model_enum,
            input_tokens: self.input_tokens,
            output_tokens,
            cache_write_tokens: self.cache_write_tokens,
            cache_read_tokens: self.cache_read_tokens,
            thinking_tokens,
            identity: UsageIdentity {
                response_id: trim_non_empty(self.response_id),
                message_id: trim_non_empty(self.message_id),
                request_id: trim_non_empty(self.request_id),
            },
        }
    }
}

#[derive(Clone, PartialEq, Message)]
struct ChatStartMetadata {
    #[prost(message, optional, tag = "4")]
    created_at: Option<ProtoTimestamp>,
    #[prost(message, optional, tag = "10")]
    context_window_metadata: Option<ContextWindowMetadata>,
}

#[derive(Clone, PartialEq, Message)]
struct ContextWindowMetadata {
    #[prost(int64, tag = "1")]
    estimated_tokens_used: i64,
    #[prost(int64, tag = "4")]
    max_context_tokens: i64,
}

#[derive(Clone, PartialEq, Message)]
struct ProtoDuration {
    #[prost(int64, tag = "1")]
    seconds: i64,
    #[prost(int64, tag = "2")]
    nanos: i64,
}

impl ProtoDuration {
    fn to_secs(&self) -> Option<f64> {
        if self.seconds < 0 || !(0..1_000_000_000).contains(&self.nanos) {
            return None;
        }
        Some((self.seconds as f64) + (self.nanos as f64) / 1e9)
    }
}

#[derive(Clone, PartialEq, Message)]
struct ProtoTimestamp {
    #[prost(int64, tag = "1")]
    seconds: i64,
}

impl ProtoTimestamp {
    fn valid_secs(&self) -> Option<i64> {
        (self.seconds != 0 && (MIN_TIMESTAMP_SECS..=MAX_TIMESTAMP_SECS).contains(&self.seconds))
            .then_some(self.seconds)
    }
}

#[derive(Clone, PartialEq, Message)]
struct StepModelInfo {
    #[prost(uint64, tag = "1")]
    model_enum: u64,
    #[prost(string, optional, tag = "8")]
    model_display_name: Option<String>,
    #[prost(string, optional, tag = "12")]
    response_model: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct SourceTrajectoryStepInfo {
    #[prost(string, optional, tag = "4")]
    cascade_id: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct StepToolCall {
    #[prost(string, optional, tag = "2")]
    name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct StepSystemMessage {
    #[prost(string, optional, tag = "1")]
    text: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct StepPayloadBlob {
    #[prost(message, optional, tag = "114")]
    system_message: Option<StepSystemMessage>,
}

#[derive(Clone, PartialEq, Message)]
struct StepMetadataBlob {
    #[prost(message, optional, tag = "1")]
    created_at: Option<ProtoTimestamp>,
    #[prost(message, optional, tag = "4")]
    tool_call: Option<StepToolCall>,
    #[prost(message, optional, tag = "8")]
    secondary_created_at: Option<ProtoTimestamp>,
    #[prost(message, optional, tag = "9")]
    usage: Option<ModelUsage>,
    #[prost(message, optional, tag = "20")]
    source_trajectory_step_info: Option<SourceTrajectoryStepInfo>,
    #[prost(message, optional, tag = "24")]
    model_info: Option<StepModelInfo>,
    #[prost(message, repeated, tag = "28")]
    retries: Vec<RetryAttempt>,
}

#[derive(Clone, PartialEq, Message)]
struct TrajectoryMetadataBlob {
    #[prost(message, optional, tag = "2")]
    created_at: Option<ProtoTimestamp>,
}

/// Deduplication identity keys observed on a `ModelUsageStats` protobuf message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageIdentity {
    /// Primary response identifier (`ModelUsageStats` field `11`).
    pub response_id: Option<String>,
    /// Secondary response/message identifier (`ModelUsageStats` field `12`).
    pub message_id: Option<String>,
    /// Fallback request/call identifier (`ModelUsageStats` field `7`).
    pub request_id: Option<String>,
}

impl UsageIdentity {
    /// Returns `true` when all identity keys are absent.
    pub fn is_empty(&self) -> bool {
        self.response_id.is_none() && self.message_id.is_none() && self.request_id.is_none()
    }
}

/// Decoded usage and identity metrics for a single model attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageAttemptRecord {
    /// Numeric `Model` enum reported on `ModelUsageStats` (field `1`).
    pub model_enum: u64,
    /// Uncached input tokens (field `2`).
    pub input_tokens: u64,
    /// Resolved total output tokens (`max(f3, f9 + f10)`).
    pub output_tokens: u64,
    /// Prompt cache write tokens (field `4`).
    pub cache_write_tokens: u64,
    /// Prompt cache read tokens (field `5`).
    pub cache_read_tokens: u64,
    /// Resolved thinking output tokens (`min(output_tokens, f9)`).
    pub thinking_tokens: u64,
    /// Non-empty trimmed deduplication identity keys (`f11`, `f12`, `f7`).
    pub identity: UsageIdentity,
}

/// Normalized retry/error status classification extracted from `RetryAttempt`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryStatusClass {
    /// HTTP 429 / `RESOURCE_EXHAUSTED` / rate-limit / quota exhaustion.
    RateLimit429,
    /// HTTP 503 / `UNAVAILABLE` / capacity / overloaded / high demand.
    Capacity503,
    /// HTTP 500 / 502 / 504 / `INTERNAL` / `BAD_GATEWAY` upstream errors.
    Upstream5xx,
    /// Stream idle / TLS / I/O / deadline timeout.
    Timeout,
    /// Connection reset / EOF / broken pipe / interrupted stream.
    Disconnect,
    /// Model produced invalid output / tool call (`reason_code == 2`).
    ModelOutput,
    /// User-initiated cancellation (`context canceled`).
    Canceled,
    /// Unclassified retry or error.
    #[default]
    Other,
}

/// Decoded error, status classification, and backoff delay from a `RetryAttempt` protobuf message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RetryAttemptRecord {
    /// Trimmed error excerpt (`RetryAttempt` field `3`), capped at 320 chars.
    pub error: Option<String>,
    /// Raw proto `reason_code` (`RetryAttempt` field `5`).
    pub reason_code: u32,
    /// Extracted HTTP status code (`429`, `503`, `500`, `502`, `504`, etc.) when identified.
    pub status_code: Option<u16>,
    /// Normalized retry/error category.
    pub status_class: RetryStatusClass,
    /// Retry backoff delay in seconds (`RetryAttempt` field `7`), if valid and non-negative.
    pub retry_delay_secs: Option<f64>,
}

impl RetryAttemptRecord {
    /// Returns `true` when this retry attempt represents an actionable non-canceled anomaly
    /// (error message, non-terminal reason code, explicit HTTP code, or positive backoff delay).
    pub fn is_anomaly(&self) -> bool {
        self.status_class != RetryStatusClass::Canceled
            && (self.error.is_some()
                || (self.reason_code > 0 && self.reason_code != 3)
                || self.status_code.is_some()
                || self
                    .retry_delay_secs
                    .is_some_and(|d| d.is_finite() && d > 0.0))
    }
}

/// Returns `true` when `origin_cascade_id` is non-empty and differs (ASCII case-insensitively)
/// from `expected_conversation_id`.
pub(crate) fn is_foreign_cascade_id(
    origin_cascade_id: Option<&str>,
    expected_conversation_id: Option<&str>,
) -> bool {
    ascii_values_conflict(origin_cascade_id, expected_conversation_id)
}

fn has_ascii_word(haystack_lower: &str, needle: &str) -> bool {
    let h = haystack_lower.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return false;
    }
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !h[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + n.len();
        let right_ok = right_idx == h.len() || !h[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Classifies a `RetryAttempt`'s `error` text and `reason_code` into a [`RetryStatusClass`]
/// and optional HTTP status code (`429`, `503`, `500`, `502`, `504`, etc.).
pub fn classify_retry_attempt(
    error: Option<&str>,
    reason_code: u32,
) -> (RetryStatusClass, Option<u16>) {
    let lower = error.map_or("", str::trim).to_ascii_lowercase();

    if lower.contains("context canceled by user")
        || (lower.contains("stream reading error:") && lower.contains("context canceled"))
    {
        return (RetryStatusClass::Canceled, None);
    }

    if reason_code == 2
        || contains_any(
            &lower,
            &[
                "model output error",
                "model produced invalid output",
                "invalid tool call",
            ],
        )
    {
        return (RetryStatusClass::ModelOutput, None);
    }

    if reason_code == 429
        || has_ascii_word(&lower, "429")
        || contains_any(
            &lower,
            &[
                "resource_exhausted",
                "quota reached",
                "usage limit reached",
                "prepaid ai credits are empty",
                "prepaid balance is insufficient",
                "rate limit",
                "rate-limit",
                "rate_limit",
                "ratelimit",
            ],
        )
    {
        return (RetryStatusClass::RateLimit429, Some(429));
    }

    if reason_code == 503
        || has_ascii_word(&lower, "503")
        || contains_any(
            &lower,
            &[
                "unavailable",
                "no capacity available",
                "overloaded",
                "high demand",
            ],
        )
    {
        return (RetryStatusClass::Capacity503, Some(503));
    }

    for (code, word) in [(500u16, "500"), (502, "502"), (504, "504")] {
        if reason_code == u32::from(code) || has_ascii_word(&lower, word) {
            return (RetryStatusClass::Upstream5xx, Some(code));
        }
    }

    if has_ascii_word(&lower, "timeout")
        || contains_any(
            &lower,
            &[
                "stream idle timeout",
                "tls handshake timeout",
                "i/o timeout",
                "context deadline exceeded",
            ],
        )
    {
        return (RetryStatusClass::Timeout, None);
    }

    if lower.contains("bad_gateway") || has_ascii_word(&lower, "internal") {
        return (RetryStatusClass::Upstream5xx, None);
    }

    if contains_any(
        &lower,
        &[
            "wsarecv",
            "wsasend",
            "forcibly closed",
            "connection reset",
            "broken pipe",
            "econnreset",
            "unexpected eof",
            "the stream was interrupted",
            "no such host",
            "dial tcp",
        ],
    ) {
        return (RetryStatusClass::Disconnect, None);
    }

    let explicit_http = (400..=599)
        .contains(&reason_code)
        .then_some(reason_code as u16);
    (RetryStatusClass::Other, explicit_http)
}

fn truncate_error_excerpt(value: Option<String>) -> Option<String> {
    let trimmed = trim_non_empty(value)?;
    if trimmed.chars().count() <= MAX_RETRY_ERROR_CHARS {
        Some(trimmed)
    } else {
        let mut out: String = trimmed.chars().take(MAX_RETRY_ERROR_CHARS - 1).collect();
        out.push('…');
        Some(out)
    }
}

fn extract_origin_cascade_id(entries: &[ProtoStringMapEntry]) -> Option<String> {
    entries
        .iter()
        .rev()
        .find_map(|entry| {
            (entry.key == "cascade_id")
                .then(|| trimmed_non_empty(Some(&entry.value)))
                .flatten()
        })
        .map(str::to_string)
}

fn decode_retry_attempts(
    retries: Vec<RetryAttempt>,
) -> (Vec<UsageAttemptRecord>, Vec<RetryAttemptRecord>) {
    let mut usages = Vec::new();
    let mut attempts = Vec::with_capacity(retries.len());
    for retry in retries {
        if let Some(usage) = retry.usage {
            usages.push(usage.into_attempt_record());
        }
        let error = truncate_error_excerpt(retry.error);
        let (status_class, status_code) =
            classify_retry_attempt(error.as_deref(), retry.reason_code);
        let retry_delay_secs = retry
            .retry_delay
            .and_then(|d| d.to_secs())
            .filter(|d| d.is_finite() && *d >= 0.0);
        attempts.push(RetryAttemptRecord {
            error,
            reason_code: retry.reason_code,
            status_code,
            status_class,
            retry_delay_secs,
        });
    }
    (usages, attempts)
}

/// Timing and output token metrics extracted from one `gen_metadata` turn.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct TurnMetrics {
    /// Resolved total output tokens (`max(f3, f9 + f10)`).
    pub(crate) output_tokens: u64,
    /// Optional thinking output tokens (`min(output_tokens, f9)`).
    pub(crate) thinking_tokens: Option<u64>,
    /// Streaming decode duration in seconds (`chat(1).streaming_duration(12)`).
    pub(crate) decode_secs: f64,
    /// Optional time-to-first-token in seconds (`chat(1).time_to_first_token(11)`).
    pub(crate) ttft_secs: Option<f64>,
}

/// Single-pass summary extracted from one `gen_metadata.data` Protobuf blob.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct GenMetadataSummary {
    /// Completed turn timing/output metrics when sanity bounds are satisfied.
    pub(crate) turn: Option<TurnMetrics>,
    /// Server-issued `max_context_tokens` when `> 0`.
    pub(crate) max_context_tokens: Option<u64>,
    /// Server-estimated `estimated_tokens_used` when `> 0`.
    pub(crate) estimated_context_tokens: Option<u64>,
    /// Originating conversation UUID (`chat(1).extra_meta(20)["cascade_id"]`), if present.
    pub(crate) origin_cascade_id: Option<String>,
    /// Decoded retry attempts (`chat(1).retries(17)`).
    pub(crate) retry_attempts: Vec<RetryAttemptRecord>,
    /// All step indices covered by this generation (`step_indices`, field `2`).
    pub(crate) step_indices: Vec<u64>,
    /// Server-reported response model slug (`chat(1).response_model(19)`).
    pub(crate) response_model: Option<String>,
    /// Server-reported model display name (`chat(1).model_display_name(21)`).
    pub(crate) model_display_name: Option<String>,
}

/// Full generation record decoded from `CortexStepGeneratorMetadata` (`gen_metadata.data`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GenMetadataRecord {
    /// All step indices covered by this generation (`step_indices`, field `2`).
    pub step_indices: Vec<u64>,
    /// Numeric `Model` enum (prefers `usage.model_enum(1)` when non-zero, else `chat.model(3)`).
    pub model_enum: u64,
    /// Uncached input tokens (`chat(1).usage(4).input_tokens(2)`).
    pub input_tokens: u64,
    /// Resolved total output tokens (`max(f3, f9 + f10)`).
    pub output_tokens: u64,
    /// Prompt cache write tokens (`chat(1).usage(4).cache_write_tokens(4)`).
    pub cache_write_tokens: u64,
    /// Prompt cache read tokens (`chat(1).usage(4).cache_read_tokens(5)`).
    pub cache_read_tokens: u64,
    /// Resolved thinking output tokens (`min(output_tokens, f9)`).
    pub thinking_tokens: u64,
    /// Native server-recorded turn cost in USD (`chat(1).model_cost(5)`), if `> 0` and finite.
    pub model_cost_usd: Option<f64>,
    /// Optional chat start timestamp seconds (`chat(1).chat_start_metadata(9).created_at(4).seconds(1)`).
    pub chat_start_created_at_secs: Option<i64>,
    /// Time-to-first-token in seconds (`chat(1).time_to_first_token(11)`), if in `(0, MAX_TTFT_SECS)`.
    pub ttft_secs: Option<f64>,
    /// Streaming decode duration in seconds (`chat(1).streaming_duration(12)`).
    pub decode_secs: Option<f64>,
    /// Wire response model string (`chat(1).response_model(19)`).
    pub response_model: Option<String>,
    /// Human-readable display model name (`chat(1).model_display_name(21)`).
    pub model_display_name: Option<String>,
    /// Originating conversation UUID (`chat(1).extra_meta(20)["cascade_id"]`), if present.
    pub origin_cascade_id: Option<String>,
    /// Non-empty trimmed deduplication identity keys from `chat(1).usage(4)`.
    pub identity: UsageIdentity,
    /// Usage attempts recorded on `chat(1).retries(17)`.
    pub retry_usages: Vec<UsageAttemptRecord>,
    /// Decoded retry error/delay metadata recorded on `chat(1).retries(17)`.
    pub retry_attempts: Vec<RetryAttemptRecord>,
}

impl GenMetadataRecord {
    /// Returns decode throughput in tokens/second when output tokens and duration
    /// satisfy the minimum decode duration and [`MAX_TURN_SPEED_TPS`] bounds.
    pub fn decode_speed_tps(&self) -> Option<f64> {
        let secs = self.decode_secs?;
        if !is_sane_decode_speed(self.output_tokens, secs) {
            return None;
        }
        Some((self.output_tokens as f64) / secs)
    }
}

/// Decoded step timestamps, model info, and usage attempts from `CortexStepMetadata` (`steps.metadata`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepMetadataRecord {
    /// Primary step creation timestamp (`created_at`, field `1`).
    pub created_at_secs: Option<i64>,
    /// Secondary step timestamp (`field 8`), used when primary `created_at` is absent.
    pub secondary_created_at_secs: Option<i64>,
    /// Numeric `Model` enum from `model_info(24).model_enum(1)` (falling back to `usage(9).model_enum(1)`).
    pub model_enum: u64,
    /// Wire response model string (`model_info(24).response_model(12)`).
    pub response_model: Option<String>,
    /// Human-readable display model name (`model_info(24).model_display_name(8)`).
    pub model_display_name: Option<String>,
    /// Originating conversation UUID (`source_trajectory_step_info(20).cascade_id(4)`), if present.
    pub origin_cascade_id: Option<String>,
    /// Step-level usage record (`field 9`), e.g. compaction turns (`step_type = 23`).
    pub usage: Option<UsageAttemptRecord>,
    /// Step-level retry usage attempts (`field 28 -> usage(2)`).
    pub retry_usages: Vec<UsageAttemptRecord>,
    /// Step-level retry error/delay metadata (`field 28`).
    pub retry_attempts: Vec<RetryAttemptRecord>,
}

pub(crate) fn is_sane_decode_speed(output_tokens: u64, decode_secs: f64) -> bool {
    if decode_secs < MIN_TURN_DECODE_SECS || output_tokens == 0 {
        return false;
    }
    let speed = (output_tokens as f64) / decode_secs;
    speed.is_finite() && speed > 0.0 && speed < MAX_TURN_SPEED_TPS
}

fn trim_non_empty(value: Option<String>) -> Option<String> {
    let raw = value?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == raw.len() {
        Some(raw)
    } else {
        Some(trimmed.to_string())
    }
}

/// Decodes a `gen_metadata.data` Protobuf blob once to extract turn speed/TTFT metrics
/// and server-reported context window metadata.
///
/// Enforces unified speed sanity bounds: `decode_secs >= 0.01`, `output_tokens > 0`,
/// and `0.0 < output_tokens / decode_secs < 10_000.0`.
pub(crate) fn extract_gen_metadata_summary(data: &[u8]) -> Option<GenMetadataSummary> {
    let blob = GenMetadataBlob::decode(data).ok()?;
    let step_indices = blob.step_indices;
    let chat = blob.chat_model?;
    let origin_cascade_id = extract_origin_cascade_id(&chat.extra_meta);
    let response_model = trim_non_empty(chat.response_model);
    let model_display_name = trim_non_empty(chat.model_display_name);
    let (_, retry_attempts) = decode_retry_attempts(chat.retries);
    let turn = match (
        chat.usage,
        chat.streaming_duration.and_then(|d| d.to_secs()),
    ) {
        (Some(usage), Some(decode_secs)) => {
            let (output_tokens, thinking_tokens) = usage.resolved_tokens();
            is_sane_decode_speed(output_tokens, decode_secs).then(|| TurnMetrics {
                output_tokens,
                thinking_tokens: (thinking_tokens > 0).then_some(thinking_tokens),
                decode_secs,
                ttft_secs: chat
                    .time_to_first_token
                    .and_then(|d| d.to_secs())
                    .filter(|&t| t > 0.0 && t < MAX_TTFT_SECS),
            })
        }
        _ => None,
    };
    let ctx_window = chat
        .chat_start_metadata
        .and_then(|start| start.context_window_metadata);
    let max_context_tokens = ctx_window
        .as_ref()
        .map(|cw| cw.max_context_tokens)
        .filter(|&v| v > 0)
        .map(|v| v as u64);
    let estimated_context_tokens = ctx_window
        .map(|cw| cw.estimated_tokens_used)
        .filter(|&v| v > 0)
        .map(|v| v as u64);
    Some(GenMetadataSummary {
        turn,
        max_context_tokens,
        estimated_context_tokens,
        origin_cascade_id,
        retry_attempts,
        step_indices,
        response_model,
        model_display_name,
    })
}

/// Minimal step metadata needed for live Orchestrator phase detection (`steps.metadata`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct StepPhaseMetadata {
    pub(crate) origin_cascade_id: Option<String>,
    pub(crate) tool_name: Option<String>,
}

/// Extracts originating `cascade_id` (`20.4`) and tool call name (`4.2`) from `steps.metadata`.
pub(crate) fn extract_step_phase_metadata(data: &[u8]) -> Option<StepPhaseMetadata> {
    let blob = StepMetadataBlob::decode(data).ok()?;
    Some(StepPhaseMetadata {
        origin_cascade_id: blob
            .source_trajectory_step_info
            .and_then(|info| trim_non_empty(info.cascade_id)),
        tool_name: blob.tool_call.and_then(|tc| trim_non_empty(tc.name)),
    })
}

/// Extracts `system_message.text` (`114.1`) from `steps.step_payload` for `step_type = 101`.
pub(crate) fn extract_step_payload_system_text(data: &[u8]) -> Option<String> {
    let blob = StepPayloadBlob::decode(data).ok()?;
    blob.system_message.and_then(|sm| trim_non_empty(sm.text))
}

/// Extracts a complete [`GenMetadataRecord`] from `CortexStepGeneratorMetadata` (`gen_metadata.data`).
///
/// Returns `None` if `chat_model` (field `1`) is missing or malformed.
///
/// # Examples
///
/// ```
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// use agy_statusline::agy::protobuf::extract_gen_metadata_record;
///
/// // chat(1) -> { usage(4) -> { output(3)=100 }, duration(12) -> { seconds(1)=2 } }
/// let blob = [0x0a, 0x08, 0x22, 0x02, 0x18, 0x64, 0x62, 0x02, 0x08, 0x02];
/// let rec = extract_gen_metadata_record(&blob).ok_or("missing record")?;
/// assert_eq!(rec.decode_speed_tps(), Some(50.0));
/// # Ok(())
/// # }
/// ```
pub fn extract_gen_metadata_record(data: &[u8]) -> Option<GenMetadataRecord> {
    let blob = GenMetadataBlob::decode(data).ok()?;
    let step_indices = blob.step_indices;
    let chat = blob.chat_model?;
    let origin_cascade_id = extract_origin_cascade_id(&chat.extra_meta);
    let usage = chat.usage.map_or_default(ModelUsage::into_attempt_record);
    let model_enum = if usage.model_enum != 0 {
        usage.model_enum
    } else {
        chat.model
    };
    let (retry_usages, retry_attempts) = decode_retry_attempts(chat.retries);

    let model_cost_usd = chat
        .model_cost
        .map(f64::from)
        .filter(|&cost| cost.is_finite() && cost > 0.0);

    let chat_start_created_at_secs = chat
        .chat_start_metadata
        .and_then(|start| start.created_at)
        .and_then(|ts| ts.valid_secs());

    let ttft_secs = chat
        .time_to_first_token
        .and_then(|d| d.to_secs())
        .filter(|&t| t > 0.0 && t < MAX_TTFT_SECS);

    let decode_secs = chat
        .streaming_duration
        .and_then(|d| d.to_secs())
        .filter(|&d| d > 0.0);

    Some(GenMetadataRecord {
        step_indices,
        model_enum,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        thinking_tokens: usage.thinking_tokens,
        model_cost_usd,
        chat_start_created_at_secs,
        ttft_secs,
        decode_secs,
        response_model: trim_non_empty(chat.response_model),
        model_display_name: trim_non_empty(chat.model_display_name),
        origin_cascade_id,
        identity: usage.identity,
        retry_usages,
        retry_attempts,
    })
}

/// Extracts [`StepMetadataRecord`] from `CortexStepMetadata` (`steps.metadata`).
pub fn extract_step_metadata_record(data: &[u8]) -> Option<StepMetadataRecord> {
    let blob = StepMetadataBlob::decode(data).ok()?;
    let created_at_secs = blob.created_at.and_then(|ts| ts.valid_secs());
    let secondary_created_at_secs = blob.secondary_created_at.and_then(|ts| ts.valid_secs());
    let origin_cascade_id = blob
        .source_trajectory_step_info
        .and_then(|info| trim_non_empty(info.cascade_id));
    let usage = blob.usage.map(ModelUsage::into_attempt_record);
    let (retry_usages, retry_attempts) = decode_retry_attempts(blob.retries);
    let (info_model_enum, response_model, model_display_name) = match blob.model_info {
        Some(info) => (
            info.model_enum,
            trim_non_empty(info.response_model),
            trim_non_empty(info.model_display_name),
        ),
        None => (0, None, None),
    };
    let usage_model_enum = usage.as_ref().map_or(0, |u| u.model_enum);
    let model_enum = if info_model_enum != 0 {
        info_model_enum
    } else {
        usage_model_enum
    };
    Some(StepMetadataRecord {
        created_at_secs,
        secondary_created_at_secs,
        model_enum,
        response_model,
        model_display_name,
        origin_cascade_id,
        usage,
        retry_usages,
        retry_attempts,
    })
}

/// Extracts `TrajectoryMetadataBlob.created_at` (`field 2 -> google.protobuf.Timestamp.seconds = 1`)
/// from a `trajectory_metadata_blob.data` Protobuf blob.
pub fn extract_trajectory_created_at_secs(data: &[u8]) -> Option<i64> {
    TrajectoryMetadataBlob::decode(data)
        .ok()?
        .created_at?
        .valid_secs()
}

#[cfg(test)]
#[derive(Default, Clone)]
pub(crate) struct UsageSpec<'a> {
    pub(crate) model_enum: u64,
    pub(crate) input_tok: u64,
    pub(crate) output_tok: u64,
    pub(crate) cache_write_tok: u64,
    pub(crate) cache_read_tok: u64,
    pub(crate) thinking_tok: u64,
    pub(crate) resp_out_tok: u64,
    pub(crate) response_id: Option<&'a str>,
    pub(crate) message_id: Option<&'a str>,
    pub(crate) request_id: Option<&'a str>,
}

#[cfg(test)]
impl UsageSpec<'_> {
    fn to_proto(&self) -> ModelUsage {
        ModelUsage {
            model_enum: self.model_enum,
            input_tokens: self.input_tok,
            output_tokens: self.output_tok,
            cache_write_tokens: self.cache_write_tok,
            cache_read_tokens: self.cache_read_tok,
            request_id: self.request_id.map(str::to_string),
            thinking_tokens: self.thinking_tok,
            response_output_tokens: self.resp_out_tok,
            response_id: self.response_id.map(str::to_string),
            message_id: self.message_id.map(str::to_string),
        }
    }
}

#[cfg(test)]
#[derive(Default, Clone)]
pub(crate) struct RetrySpec<'a> {
    pub(crate) usage: Option<UsageSpec<'a>>,
    pub(crate) error: Option<&'a str>,
    pub(crate) reason_code: u32,
    pub(crate) delay_secs: i64,
    pub(crate) delay_nanos: i64,
}

#[cfg(test)]
impl RetrySpec<'_> {
    fn to_proto(&self) -> RetryAttempt {
        let retry_delay =
            (self.delay_secs != 0 || self.delay_nanos != 0).then_some(ProtoDuration {
                seconds: self.delay_secs,
                nanos: self.delay_nanos,
            });
        RetryAttempt {
            usage: self.usage.as_ref().map(UsageSpec::to_proto),
            error: self.error.map(str::to_string),
            reason_code: self.reason_code,
            retry_delay,
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct GenBlobSpec<'a> {
    pub(crate) step_indices: Vec<u64>,
    pub(crate) model_enum: u64,
    pub(crate) usage_model_enum: u64,
    pub(crate) resp_model: Option<&'a str>,
    pub(crate) disp_name: Option<&'a str>,
    pub(crate) origin_cascade_id: Option<&'a str>,
    pub(crate) model_cost: Option<f32>,
    pub(crate) input_tok: u64,
    pub(crate) output_tok: u64,
    pub(crate) cache_write_tok: u64,
    pub(crate) cache_read_tok: u64,
    pub(crate) thinking_tok: u64,
    pub(crate) resp_out_tok: u64,
    pub(crate) response_id: Option<&'a str>,
    pub(crate) message_id: Option<&'a str>,
    pub(crate) request_id: Option<&'a str>,
    pub(crate) retries: Vec<UsageSpec<'a>>,
    pub(crate) retry_records: Vec<RetrySpec<'a>>,
    pub(crate) created_at_secs: Option<i64>,
    pub(crate) estimated_context_tokens: i64,
    pub(crate) max_context_tokens: i64,
    pub(crate) ttft_secs: i64,
    pub(crate) ttft_nanos: i64,
    pub(crate) dur_secs: i64,
    pub(crate) dur_nanos: i64,
}

#[cfg(test)]
fn encode_test_retries(usages: &[UsageSpec<'_>], records: &[RetrySpec<'_>]) -> Vec<RetryAttempt> {
    usages
        .iter()
        .map(|u| RetryAttempt {
            usage: Some(u.to_proto()),
            error: None,
            reason_code: 0,
            retry_delay: None,
        })
        .chain(records.iter().map(RetrySpec::to_proto))
        .collect()
}

#[cfg(test)]
pub(crate) fn encode_gen_blob(spec: GenBlobSpec<'_>) -> Vec<u8> {
    let retries = encode_test_retries(&spec.retries, &spec.retry_records);

    let extra_meta = spec.origin_cascade_id.map_or_else(Vec::new, |cid| {
        vec![ProtoStringMapEntry {
            key: "cascade_id".to_string(),
            value: cid.to_string(),
        }]
    });

    GenMetadataBlob {
        chat_model: Some(ChatModelMetadata {
            model: spec.model_enum,
            usage: Some(ModelUsage {
                model_enum: spec.usage_model_enum,
                input_tokens: spec.input_tok,
                output_tokens: spec.output_tok,
                cache_write_tokens: spec.cache_write_tok,
                cache_read_tokens: spec.cache_read_tok,
                request_id: spec.request_id.map(str::to_string),
                thinking_tokens: spec.thinking_tok,
                response_output_tokens: spec.resp_out_tok,
                response_id: spec.response_id.map(str::to_string),
                message_id: spec.message_id.map(str::to_string),
            }),
            model_cost: spec.model_cost,
            chat_start_metadata: Some(ChatStartMetadata {
                created_at: spec
                    .created_at_secs
                    .map(|seconds| ProtoTimestamp { seconds }),
                context_window_metadata: Some(ContextWindowMetadata {
                    estimated_tokens_used: spec.estimated_context_tokens,
                    max_context_tokens: spec.max_context_tokens,
                }),
            }),
            time_to_first_token: Some(ProtoDuration {
                seconds: spec.ttft_secs,
                nanos: spec.ttft_nanos,
            }),
            streaming_duration: Some(ProtoDuration {
                seconds: spec.dur_secs,
                nanos: spec.dur_nanos,
            }),
            retries,
            response_model: spec.resp_model.map(str::to_string),
            extra_meta,
            model_display_name: spec.disp_name.map(str::to_string),
        }),
        step_indices: spec.step_indices,
    }
    .encode_to_vec()
}

#[cfg(test)]
pub(crate) fn encode_step_tool_call_meta(
    tool_name: Option<&str>,
    origin_cascade_id: Option<&str>,
) -> Vec<u8> {
    StepMetadataBlob {
        tool_call: tool_name.map(|name| StepToolCall {
            name: Some(name.to_string()),
        }),
        source_trajectory_step_info: origin_cascade_id.map(|cid| SourceTrajectoryStepInfo {
            cascade_id: Some(cid.to_string()),
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

#[cfg(test)]
pub(crate) fn encode_step_system_payload(text: &str) -> Vec<u8> {
    StepPayloadBlob {
        system_message: Some(StepSystemMessage {
            text: Some(text.to_string()),
        }),
    }
    .encode_to_vec()
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct StepBlobSpec<'a> {
    pub(crate) created_at_secs: Option<i64>,
    pub(crate) secondary_created_at_secs: Option<i64>,
    pub(crate) origin_cascade_id: Option<&'a str>,
    pub(crate) usage: Option<UsageSpec<'a>>,
    pub(crate) model_info_enum: u64,
    pub(crate) model_display_name: Option<&'a str>,
    pub(crate) response_model: Option<&'a str>,
    pub(crate) retries: Vec<UsageSpec<'a>>,
    pub(crate) retry_records: Vec<RetrySpec<'a>>,
}

#[cfg(test)]
pub(crate) fn encode_step_blob(spec: StepBlobSpec<'_>) -> Vec<u8> {
    let has_info = spec.model_info_enum != 0
        || spec.model_display_name.is_some()
        || spec.response_model.is_some();
    let retries = encode_test_retries(&spec.retries, &spec.retry_records);
    StepMetadataBlob {
        created_at: spec
            .created_at_secs
            .map(|seconds| ProtoTimestamp { seconds }),
        tool_call: None,
        secondary_created_at: spec
            .secondary_created_at_secs
            .map(|seconds| ProtoTimestamp { seconds }),
        usage: spec.usage.map(|u| u.to_proto()),
        source_trajectory_step_info: spec.origin_cascade_id.map(|cid| SourceTrajectoryStepInfo {
            cascade_id: Some(cid.to_string()),
        }),
        model_info: has_info.then(|| StepModelInfo {
            model_enum: spec.model_info_enum,
            model_display_name: spec.model_display_name.map(str::to_string),
            response_model: spec.response_model.map(str::to_string),
        }),
        retries,
    }
    .encode_to_vec()
}

#[cfg(test)]
pub(crate) fn encode_step_meta_blob(created_at_secs: i64) -> Vec<u8> {
    encode_step_blob(StepBlobSpec {
        created_at_secs: Some(created_at_secs),
        ..Default::default()
    })
}

#[cfg(test)]
pub(crate) fn encode_trajectory_meta_blob(created_at_secs: i64) -> Vec<u8> {
    TrajectoryMetadataBlob {
        created_at: Some(ProtoTimestamp {
            seconds: created_at_secs,
        }),
    }
    .encode_to_vec()
}

#[cfg(test)]
pub(crate) fn encode_speed_1s_blob(output_tokens: u64) -> Vec<u8> {
    encode_gen_blob(GenBlobSpec {
        output_tok: output_tokens,
        dur_secs: 1,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_speed_valid_and_invalid() {
        let valid = encode_gen_blob(GenBlobSpec {
            output_tok: 100,
            dur_secs: 2,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_record(&valid).and_then(|r| r.decode_speed_tps()),
            Some(50.0)
        );
        assert_eq!(extract_gen_metadata_record(&[0x0a, 0xff]), None);
        assert_eq!(extract_gen_metadata_record(&[]), None);
    }

    #[test]
    fn max_context_tokens_valid_and_invalid() {
        let valid = encode_gen_blob(GenBlobSpec {
            max_context_tokens: 512_000,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_summary(&valid).and_then(|s| s.max_context_tokens),
            Some(512_000)
        );
        let zero = encode_gen_blob(GenBlobSpec {
            max_context_tokens: 0,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_summary(&zero).and_then(|s| s.max_context_tokens),
            None
        );
        assert_eq!(extract_gen_metadata_summary(&[]), None);
    }

    #[test]
    fn turn_metrics_extracts_ttft_and_short_decode() {
        let blob = encode_gen_blob(GenBlobSpec {
            output_tok: 100,
            ttft_secs: 1,
            dur_secs: 2,
            ..Default::default()
        });
        let m = extract_gen_metadata_summary(&blob).unwrap().turn.unwrap();
        assert_eq!(m.output_tokens, 100);
        assert_eq!(m.thinking_tokens, None);
        assert!((m.decode_secs - 2.0).abs() < 1e-9);
        assert!((m.ttft_secs.unwrap() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn turn_metrics_extracts_thinking_tokens() {
        let blob = encode_gen_blob(GenBlobSpec {
            output_tok: 350,
            thinking_tok: 250,
            dur_secs: 2,
            ..Default::default()
        });
        let m = extract_gen_metadata_summary(&blob).unwrap().turn.unwrap();
        assert_eq!(m.output_tokens, 350);
        assert_eq!(m.thinking_tokens, Some(250));
        assert!((m.decode_secs - 2.0).abs() < 1e-9);
    }

    #[test]
    fn resolved_output_uses_max_of_f3_and_f9_plus_f10() {
        let split_only = encode_gen_blob(GenBlobSpec {
            output_tok: 0,
            thinking_tok: 40,
            resp_out_tok: 60,
            dur_secs: 2,
            ..Default::default()
        });
        let summary = extract_gen_metadata_summary(&split_only)
            .unwrap()
            .turn
            .unwrap();
        assert_eq!(summary.output_tokens, 100);
        assert_eq!(summary.thinking_tokens, Some(40));

        let rec = extract_gen_metadata_record(&split_only).unwrap();
        assert_eq!(rec.output_tokens, 100);
        assert_eq!(rec.thinking_tokens, 40);
        assert_eq!(rec.decode_speed_tps(), Some(50.0));

        let larger_f3 = encode_gen_blob(GenBlobSpec {
            output_tok: 150,
            thinking_tok: 40,
            resp_out_tok: 60,
            dur_secs: 2,
            ..Default::default()
        });
        let rec_larger = extract_gen_metadata_record(&larger_f3).unwrap();
        assert_eq!(rec_larger.output_tokens, 150);
        assert_eq!(rec_larger.thinking_tokens, 40);
    }

    #[test]
    fn estimated_context_tokens_valid_and_invalid() {
        let valid = encode_gen_blob(GenBlobSpec {
            estimated_context_tokens: 64_000,
            max_context_tokens: 512_000,
            ..Default::default()
        });
        let summary = extract_gen_metadata_summary(&valid).unwrap();
        assert_eq!(summary.estimated_context_tokens, Some(64_000));
        assert_eq!(summary.max_context_tokens, Some(512_000));
        assert_eq!(summary.turn, None);

        let zero = encode_gen_blob(GenBlobSpec {
            estimated_context_tokens: 0,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_summary(&zero).and_then(|s| s.estimated_context_tokens),
            None
        );
        assert_eq!(extract_gen_metadata_summary(&[]), None);
    }

    #[test]
    fn unified_speed_sanity_bounds() {
        // decode_secs = 0.005s (5_000_000 nanos) -> rejected (< 0.01s)
        let too_short = encode_gen_blob(GenBlobSpec {
            output_tok: 10,
            dur_nanos: 5_000_000,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_summary(&too_short).and_then(|s| s.turn),
            None
        );
        assert_eq!(
            extract_gen_metadata_record(&too_short).and_then(|r| r.decode_speed_tps()),
            None
        );

        // decode_secs = 0.05s (50_000_000 nanos) -> accepted (10 / 0.05 = 200.0 tok/s)
        let fast_50ms = encode_gen_blob(GenBlobSpec {
            output_tok: 10,
            dur_nanos: 50_000_000,
            ..Default::default()
        });
        assert!(
            (extract_gen_metadata_record(&fast_50ms)
                .and_then(|r| r.decode_speed_tps())
                .unwrap()
                - 200.0)
                .abs()
                < 1e-6
        );

        // output = 1000, decode_secs = 1s -> 1000.0 tok/s -> accepted (< 10_000.0)
        let fast_1000 = encode_speed_1s_blob(1_000);
        assert_eq!(
            extract_gen_metadata_record(&fast_1000).and_then(|r| r.decode_speed_tps()),
            Some(1000.0)
        );

        // output = 10_000, decode_secs = 1s -> 10_000.0 tok/s -> rejected (>= 10_000.0)
        let too_fast = encode_speed_1s_blob(10_000);
        assert_eq!(
            extract_gen_metadata_summary(&too_fast).and_then(|s| s.turn),
            None
        );
        assert_eq!(
            extract_gen_metadata_record(&too_fast).and_then(|r| r.decode_speed_tps()),
            None
        );
    }

    #[test]
    fn gen_metadata_record_decodes_full_schema_and_packed_or_unpacked_steps() {
        let root_packed = encode_gen_blob(GenBlobSpec {
            step_indices: vec![7, 8],
            model_enum: 1526,
            resp_model: Some("model-alpha-v1"),
            disp_name: Some("Model Alpha (Medium)"),
            model_cost: Some(0.0425),
            input_tok: 12_000,
            output_tok: 600,
            cache_write_tok: 250,
            cache_read_tok: 48_000,
            thinking_tok: 400,
            ttft_nanos: 500_000_000,
            dur_secs: 2,
            ..Default::default()
        });

        let rec = extract_gen_metadata_record(&root_packed).unwrap();
        assert_eq!(rec.step_indices, vec![7, 8]);
        assert_eq!(rec.model_enum, 1526);
        assert_eq!(rec.input_tokens, 12_000);
        assert_eq!(rec.output_tokens, 600);
        assert_eq!(rec.cache_write_tokens, 250);
        assert_eq!(rec.cache_read_tokens, 48_000);
        assert_eq!(rec.thinking_tokens, 400);
        assert!((rec.model_cost_usd.unwrap() - 0.0425).abs() < 1e-6);
        assert!((rec.ttft_secs.unwrap() - 0.5).abs() < 1e-6);
        assert!((rec.decode_secs.unwrap() - 2.0).abs() < 1e-6);
        assert!((rec.decode_speed_tps().unwrap() - 300.0).abs() < 1e-6);
        assert_eq!(rec.response_model.as_deref(), Some("model-alpha-v1"));
        assert_eq!(
            rec.model_display_name.as_deref(),
            Some("Model Alpha (Medium)")
        );
        assert!(rec.identity.is_empty());
        assert_eq!(rec.retry_usages, Vec::new());

        // Wire-compatibility: unpacked repeated step_indices = [14, 15] (prost emits packed by default).
        // chat(1) -> { model(3)=1 }, step_indices(2)=14, step_indices(2)=15
        let root_unpacked: &[u8] = &[0x0a, 0x02, 0x18, 0x01, 0x10, 0x0e, 0x10, 0x0f];
        let rec_unpacked = extract_gen_metadata_record(root_unpacked).unwrap();
        assert_eq!(rec_unpacked.step_indices, vec![14, 15]);
        assert_eq!(rec_unpacked.model_enum, 1);
    }

    #[test]
    fn gen_metadata_decodes_usage_model_enum_identities_and_f17_retries() {
        let blob = encode_gen_blob(GenBlobSpec {
            step_indices: vec![3, 4],
            model_enum: 1500,
            usage_model_enum: 1669,
            resp_model: Some("gemini-flash-worker-agy"),
            disp_name: Some("Gemini 4 Hydrogen (Orchestrator)"),
            input_tok: 5_000,
            output_tok: 200,
            response_id: Some("  resp-main-11  "),
            message_id: Some("   "),
            request_id: Some("call-main-7"),
            retries: vec![UsageSpec {
                model_enum: 1418,
                input_tok: 2_000,
                output_tok: 0,
                thinking_tok: 30,
                resp_out_tok: 50,
                response_id: Some("resp-retry-11"),
                message_id: Some("msg-retry-12"),
                ..Default::default()
            }],
            dur_secs: 2,
            ..Default::default()
        });

        let rec = extract_gen_metadata_record(&blob).unwrap();
        assert_eq!(rec.model_enum, 1669);
        assert_eq!(rec.identity.response_id.as_deref(), Some("resp-main-11"));
        assert_eq!(rec.identity.message_id, None);
        assert_eq!(rec.identity.request_id.as_deref(), Some("call-main-7"));
        assert!(!rec.identity.is_empty());
        assert_eq!(rec.retry_usages.len(), 1);
        assert_eq!(rec.retry_usages[0].model_enum, 1418);
        assert_eq!(rec.retry_usages[0].input_tokens, 2_000);
        assert_eq!(rec.retry_usages[0].output_tokens, 80);
        assert_eq!(rec.retry_usages[0].thinking_tokens, 30);
        assert_eq!(
            rec.retry_usages[0].identity.response_id.as_deref(),
            Some("resp-retry-11")
        );
        assert_eq!(
            rec.retry_usages[0].identity.message_id.as_deref(),
            Some("msg-retry-12")
        );
    }

    #[test]
    fn step_metadata_decodes_f1_f8_f9_f24_f28_and_trajectory_f2() {
        let step_blob = encode_step_blob(StepBlobSpec {
            created_at_secs: None,
            secondary_created_at_secs: Some(1_795_000_050),
            usage: Some(UsageSpec {
                model_enum: 1669,
                input_tok: 8_000,
                cache_read_tok: 12_000,
                output_tok: 0,
                thinking_tok: 25,
                resp_out_tok: 75,
                response_id: Some("step-id-11"),
                request_id: Some("step-id-7"),
                ..Default::default()
            }),
            model_info_enum: 1669,
            model_display_name: Some("Gemini 4 Hydrogen (Orchestrator)"),
            response_model: Some("gemini-flash-worker-agy"),
            retries: vec![UsageSpec {
                model_enum: 1418,
                input_tok: 1_500,
                output_tok: 40,
                message_id: Some("step-retry-12"),
                ..Default::default()
            }],
            ..Default::default()
        });

        let step = extract_step_metadata_record(&step_blob).unwrap();
        assert_eq!(step.created_at_secs, None);
        assert_eq!(step.secondary_created_at_secs, Some(1_795_000_050));
        assert_eq!(step.model_enum, 1669);
        assert_eq!(
            step.model_display_name.as_deref(),
            Some("Gemini 4 Hydrogen (Orchestrator)")
        );
        assert_eq!(
            step.response_model.as_deref(),
            Some("gemini-flash-worker-agy")
        );
        let usage = step.usage.unwrap();
        assert_eq!(usage.input_tokens, 8_000);
        assert_eq!(usage.cache_read_tokens, 12_000);
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.thinking_tokens, 25);
        assert_eq!(usage.identity.response_id.as_deref(), Some("step-id-11"));
        assert_eq!(usage.identity.request_id.as_deref(), Some("step-id-7"));
        assert_eq!(step.retry_usages.len(), 1);
        assert_eq!(step.retry_usages[0].model_enum, 1418);
        assert_eq!(step.retry_usages[0].output_tokens, 40);
        assert_eq!(
            step.retry_usages[0].identity.message_id.as_deref(),
            Some("step-retry-12")
        );

        let traj_valid = encode_trajectory_meta_blob(1_795_000_000);
        assert_eq!(
            extract_trajectory_created_at_secs(&traj_valid),
            Some(1_795_000_000)
        );
        let traj_oob = encode_trajectory_meta_blob(253_402_300_800);
        assert_eq!(extract_trajectory_created_at_secs(&traj_oob), None);
    }

    #[test]
    fn step_created_at_secs_rejects_out_of_range_years() {
        assert_eq!(
            extract_step_metadata_record(&encode_step_meta_blob(-62_135_596_800))
                .and_then(|r| r.created_at_secs),
            Some(-62_135_596_800)
        );
        assert_eq!(
            extract_step_metadata_record(&encode_step_meta_blob(253_402_300_799))
                .and_then(|r| r.created_at_secs),
            Some(253_402_300_799)
        );
        assert_eq!(
            extract_step_metadata_record(&encode_step_meta_blob(-62_135_596_801))
                .and_then(|r| r.created_at_secs),
            None
        );
        assert_eq!(
            extract_step_metadata_record(&encode_step_meta_blob(253_402_300_800))
                .and_then(|r| r.created_at_secs),
            None
        );
    }

    #[test]
    fn duration_rejects_negative_seconds_and_invalid_nanos() {
        let neg_secs = ProtoDuration {
            seconds: -1,
            nanos: 0,
        }
        .encode_to_vec();
        assert_eq!(
            ProtoDuration::decode(&neg_secs[..]).unwrap().to_secs(),
            None
        );

        let neg_nanos = ProtoDuration {
            seconds: 1,
            nanos: -1,
        }
        .encode_to_vec();
        assert_eq!(
            ProtoDuration::decode(&neg_nanos[..]).unwrap().to_secs(),
            None
        );

        let huge_nanos = ProtoDuration {
            seconds: 1,
            nanos: 1_000_000_000,
        }
        .encode_to_vec();
        assert_eq!(
            ProtoDuration::decode(&huge_nanos[..]).unwrap().to_secs(),
            None
        );

        let root = encode_gen_blob(GenBlobSpec {
            dur_secs: -1,
            ..Default::default()
        });
        assert_eq!(
            extract_gen_metadata_record(&root).unwrap().decode_secs,
            None
        );
    }

    #[test]
    fn chat_start_created_at_rejects_out_of_range_timestamps() {
        let decode_chat_start = |secs: i64| -> Option<i64> {
            let root = encode_gen_blob(GenBlobSpec {
                created_at_secs: Some(secs),
                ..Default::default()
            });
            extract_gen_metadata_record(&root)
                .unwrap()
                .chat_start_created_at_secs
        };

        assert_eq!(decode_chat_start(1_763_400_000), Some(1_763_400_000));
        assert_eq!(decode_chat_start(-62_135_596_801), None);
        assert_eq!(decode_chat_start(253_402_300_800), None);
    }

    #[test]
    fn decodes_origin_cascade_ids_and_retry_error_classifications() {
        let gen_blob = encode_gen_blob(GenBlobSpec {
            step_indices: vec![10],
            origin_cascade_id: Some("  AAAA1111-1111-4111-8111-111111111111  "),
            output_tok: 200,
            dur_secs: 2,
            retry_records: vec![
                RetrySpec {
                    error: Some("API error (attempt 1): HTTP 429 RESOURCE_EXHAUSTED"),
                    reason_code: 429,
                    delay_secs: 1,
                    delay_nanos: 500_000_000,
                    ..Default::default()
                },
                RetrySpec {
                    error: Some("No capacity available, overloaded"),
                    reason_code: 0,
                    delay_secs: 2,
                    delay_nanos: 0,
                    ..Default::default()
                },
                RetrySpec {
                    error: Some("HTTP 502 BAD_GATEWAY"),
                    reason_code: 0,
                    delay_secs: 0,
                    delay_nanos: 500_000_000,
                    ..Default::default()
                },
                RetrySpec {
                    error: Some("stream idle timeout"),
                    reason_code: 0,
                    delay_secs: 3,
                    delay_nanos: 0,
                    ..Default::default()
                },
                RetrySpec {
                    error: Some("context canceled by user"),
                    reason_code: 0,
                    ..Default::default()
                },
            ],
            ..Default::default()
        });

        let rec = extract_gen_metadata_record(&gen_blob).unwrap();
        assert_eq!(
            rec.origin_cascade_id.as_deref(),
            Some("AAAA1111-1111-4111-8111-111111111111")
        );
        assert_eq!(rec.retry_attempts.len(), 5);
        assert_eq!(
            rec.retry_attempts[0].status_class,
            RetryStatusClass::RateLimit429
        );
        assert_eq!(rec.retry_attempts[0].status_code, Some(429));
        assert!((rec.retry_attempts[0].retry_delay_secs.unwrap() - 1.5).abs() < 1e-6);
        assert!(rec.retry_attempts[0].is_anomaly());

        assert_eq!(
            rec.retry_attempts[1].status_class,
            RetryStatusClass::Capacity503
        );
        assert_eq!(rec.retry_attempts[1].status_code, Some(503));
        assert!((rec.retry_attempts[1].retry_delay_secs.unwrap() - 2.0).abs() < 1e-6);

        assert_eq!(
            rec.retry_attempts[2].status_class,
            RetryStatusClass::Upstream5xx
        );
        assert_eq!(rec.retry_attempts[2].status_code, Some(502));
        assert!((rec.retry_attempts[2].retry_delay_secs.unwrap() - 0.5).abs() < 1e-6);

        assert_eq!(
            rec.retry_attempts[3].status_class,
            RetryStatusClass::Timeout
        );
        assert_eq!(rec.retry_attempts[3].status_code, None);
        assert!((rec.retry_attempts[3].retry_delay_secs.unwrap() - 3.0).abs() < 1e-6);

        assert_eq!(
            rec.retry_attempts[4].status_class,
            RetryStatusClass::Canceled
        );
        assert!(!rec.retry_attempts[4].is_anomaly());

        let summary = extract_gen_metadata_summary(&gen_blob).unwrap();
        assert_eq!(
            summary.origin_cascade_id.as_deref(),
            Some("AAAA1111-1111-4111-8111-111111111111")
        );
        assert_eq!(summary.retry_attempts.len(), 5);

        let step_blob = encode_step_blob(StepBlobSpec {
            created_at_secs: Some(1_795_000_000),
            origin_cascade_id: Some("bbbb2222-2222-4222-8222-222222222222"),
            retry_records: vec![RetrySpec {
                error: Some("504 Gateway Timeout"),
                reason_code: 504,
                delay_secs: 4,
                delay_nanos: 0,
                ..Default::default()
            }],
            ..Default::default()
        });
        let step = extract_step_metadata_record(&step_blob).unwrap();
        assert_eq!(
            step.origin_cascade_id.as_deref(),
            Some("bbbb2222-2222-4222-8222-222222222222")
        );
        assert_eq!(step.retry_attempts.len(), 1);
        assert_eq!(
            step.retry_attempts[0].status_class,
            RetryStatusClass::Upstream5xx
        );
        assert_eq!(step.retry_attempts[0].status_code, Some(504));
        assert!((step.retry_attempts[0].retry_delay_secs.unwrap() - 4.0).abs() < 1e-6);

        assert_eq!(
            classify_retry_attempt(Some("HTTP 500 Internal Server Error"), 0),
            (RetryStatusClass::Upstream5xx, Some(500))
        );
        assert_eq!(
            classify_retry_attempt(Some("rate-limit exceeded"), 0),
            (RetryStatusClass::RateLimit429, Some(429))
        );
        assert_eq!(
            classify_retry_attempt(Some("5-hour usage limit reached"), 0),
            (RetryStatusClass::RateLimit429, Some(429)),
            "AGY 1.5.25 5-hour usage limit error must classify as RateLimit429"
        );
        assert_eq!(
            classify_retry_attempt(Some("Organization prepaid AI credits are empty"), 0),
            (RetryStatusClass::RateLimit429, Some(429)),
            "AGY 1.5.17/1.5.25 empty org prepaid credits error must classify as RateLimit429"
        );
        assert_eq!(
            classify_retry_attempt(
                Some("Your organization's prepaid balance is insufficient"),
                0
            ),
            (RetryStatusClass::RateLimit429, Some(429)),
            "AGY 1.5.25 insufficient org prepaid balance error must classify as RateLimit429"
        );
        assert!(!is_foreign_cascade_id(
            Some("AAAA1111-1111-4111-8111-111111111111"),
            Some("aaaa1111-1111-4111-8111-111111111111")
        ));
        assert!(is_foreign_cascade_id(
            Some("bbbb2222-2222-4222-8222-222222222222"),
            Some("aaaa1111-1111-4111-8111-111111111111")
        ));
        assert!(!is_foreign_cascade_id(
            None,
            Some("aaaa1111-1111-4111-8111-111111111111")
        ));
    }
}
