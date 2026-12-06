//! Opportunistic zero-dependency `daemon/hub_*.json` discovery and loopback HTTP/1.1 Connect RPC client.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::agy::model::is_generic_model_noise_token;
use crate::agy::quota::view::{
    parse_window_token, parse_window_tokens_at, STRUCTURAL_NOISE_TOKENS,
};
use crate::agy::quota::{
    canonicalize_bucket, is_primary_ai_credits_key, load_quota_snapshot, resolve_bucket_reset,
    save_quota_snapshot, BucketReset, CanonicalBucketCapacity, QuotaBucket, QuotaSnapshot,
    QuotaSource,
};
use crate::sys::fmt::{tokenize_alnum_lower, trimmed_non_empty};
use crate::sys::fs::{is_real_dir, modified_timestamp, read_bounded_regular_file};
use crate::sys::process::{run_command_stdout_bounded, BoundedCommandError};
use crate::sys::time::parse_rfc3339_unix_secs;

/// Freshness TTL (seconds) before cached Hub RPC / `agy usage` snapshots trigger a new live probe.
pub const HUB_RPC_FRESH_TTL_SECS: u64 = 10;
/// Connect timeout for strictly loopback (`127.0.0.1`) Hub RPC probes.
pub const HUB_CONNECT_TIMEOUT: Duration = Duration::from_millis(250);
/// Read/write timeout for strictly loopback (`127.0.0.1`) Hub RPC probes.
pub const HUB_IO_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum HTTP response body bytes accepted from a local Hub RPC endpoint (`256 KiB`).
pub const HUB_MAX_RESPONSE_BODY_BYTES: usize = 256 * 1024;
/// Wall-clock timeout for non-hot-path `agy usage --json` fallback execution.
pub const AGY_USAGE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum stdout bytes accepted from `agy usage --json` (`256 KiB`).
pub const AGY_USAGE_MAX_STDOUT_BYTES: u64 = 256 * 1024;

const HUB_MAX_RESPONSE_HEADER_BYTES: usize = 16 * 1024;
const MAX_HUB_DISCOVERY_FILE_BYTES: u64 = 16 * 1024;
const MAX_CHUNK_LINE_BYTES: usize = 128;
const SIX_HOURS_SECS: u64 = 6 * 3_600;
const SHARED_QUOTA_FRAC_EPS: f64 = 0.015;
const SHARED_QUOTA_RESET_EPS_SECS: i64 = 120;

/// Controls non-hot-path `agy usage --json` subprocess fallback when no live Hub daemon is found.
#[derive(Debug, Clone, Copy, Default)]
pub enum AgyUsageFallback<'a> {
    /// Do not spawn `agy usage --json` (default for Hub-only probes and isolated tests).
    #[default]
    Disabled,
    /// Skip `agy usage --json` because `GEMINI_API_KEY` is active (`agy usage` exits `2`).
    SkippedApiKey,
    /// Search explicit `path_env` for `agy` and invoke bounded `agy usage --json`.
    Enabled {
        /// Explicit `PATH` used to locate the `agy` binary.
        path_env: Option<&'a OsStr>,
    },
}

/// Builds an [`AgyUsageFallback`] policy from explicit `GEMINI_API_KEY` state and `PATH`.
pub(crate) fn agy_usage_fallback_for(
    gemini_api_key_set: bool,
    path_env: Option<&OsStr>,
) -> AgyUsageFallback<'_> {
    if gemini_api_key_set {
        AgyUsageFallback::SkippedApiKey
    } else {
        AgyUsageFallback::Enabled { path_env }
    }
}

/// Discovered local Antigravity Hub / Language Server loopback endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct HubEndpoint {
    /// Owning Hub daemon process ID (`0` if unspecified).
    pub pid: u32,
    /// Loopback HTTP port (`1..=65535`).
    pub http_port: u16,
    /// Connect RPC `x-codeium-csrf-token` header value.
    pub csrf_token: String,
    /// Source `hub_*.json` path on disk.
    pub path: PathBuf,
    mtime: (i64, u32),
}

impl fmt::Debug for HubEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubEndpoint")
            .field("pid", &self.pid)
            .field("http_port", &self.http_port)
            .field("csrf_token", &"<redacted>")
            .field("path", &self.path)
            .field("mtime", &self.mtime)
            .finish()
    }
}

/// Outcome of [`fetch_or_load_quota_snapshot`].
#[derive(Debug, Clone)]
pub struct HubQuotaResult {
    /// Resolved quota snapshot (live or cached).
    pub snapshot: QuotaSnapshot,
    /// `true` when returned from `quota_snapshot.json` instead of a fresh live RPC call.
    pub from_cache: bool,
    /// `true` when a live loopback probe was attempted during this call.
    pub live_probe_attempted: bool,
    /// Error message from the live probe attempt, if it failed before falling back to cache.
    pub probe_error: Option<String>,
}

/// Checks whether `pid` appears alive using safe `/proc/<pid>` inspection on Linux.
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if !Path::new("/proc").is_dir() {
            return true;
        }
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        if !fs::metadata(&proc_dir).is_ok_and(|m| m.is_dir()) {
            return false;
        }
        if let Ok(stat) = fs::read_to_string(proc_dir.join("stat")) {
            if let Some(after_comm) = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start()) {
                if after_comm.starts_with('Z') {
                    return false;
                }
            }
        }
        true
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

fn is_hub_discovery_filename(name: &str) -> bool {
    name.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("hub_"))
        && Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn is_safe_header_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn parse_u64_flexible(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn read_hub_endpoint_file<F>(path: &Path, is_alive: &F) -> Option<HubEndpoint>
where
    F: Fn(u32) -> bool,
{
    let (bytes, meta) = read_bounded_regular_file(path, MAX_HUB_DISCOVERY_FILE_BYTES).ok()?;

    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let obj = parsed.as_object()?;
    let csrf_token = obj
        .get("csrfToken")
        .or_else(|| obj.get("csrf_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| is_safe_header_token(t))?
        .to_string();

    let http_port = obj
        .get("httpPort")
        .or_else(|| obj.get("http_port"))
        .or_else(|| obj.get("port"))
        .and_then(parse_u64_flexible)
        .and_then(|n| u16::try_from(n).ok())
        .filter(|&p| p > 0)?;

    let pid = obj
        .get("pid")
        .and_then(parse_u64_flexible)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if pid > 0 && !is_alive(pid) {
        return None;
    }

    Some(HubEndpoint {
        pid,
        http_port,
        csrf_token,
        path: path.to_path_buf(),
        mtime: modified_timestamp(&meta),
    })
}

/// Discovers candidate local Hub endpoints from `daemon_dirs`, filtering out symlinks,
/// non-regular files, and dead PIDs, ordered newest-first.
pub fn discover_hub_endpoints(daemon_dirs: &[PathBuf]) -> Vec<HubEndpoint> {
    discover_hub_endpoints_with(daemon_dirs, is_pid_alive)
}

/// Discovers candidate local Hub endpoints using an explicit PID-liveness predicate.
pub fn discover_hub_endpoints_with<F>(daemon_dirs: &[PathBuf], is_alive: F) -> Vec<HubEndpoint>
where
    F: Fn(u32) -> bool,
{
    let mut endpoints = Vec::new();
    let mut seen: HashSet<(u16, String)> = HashSet::new();

    for dir in daemon_dirs {
        if !is_real_dir(dir) {
            continue;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_str().is_some_and(is_hub_discovery_filename) {
                continue;
            }
            if let Some(ep) = read_hub_endpoint_file(&entry.path(), &is_alive) {
                if seen.insert((ep.http_port, ep.csrf_token.clone())) {
                    endpoints.push(ep);
                }
            }
        }
    }

    endpoints.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.pid.cmp(&a.pid)));
    endpoints
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

fn parse_http_status_code(status_line: &str) -> io::Result<u16> {
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty HTTP status line"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected HTTP response version: {version}"),
        ));
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status code"))
}

struct ResponseHeaders {
    status: u16,
    content_length: Option<usize>,
    chunked: bool,
}

fn parse_response_headers(raw_headers: &[u8]) -> io::Result<ResponseHeaders> {
    let header_str = std::str::from_utf8(raw_headers)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status line"))?;
    let status = parse_http_status_code(status_line)?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name_lower = name.trim().to_ascii_lowercase();
        let val = value.trim();
        if name_lower == "content-length" {
            let parsed = val.parse::<usize>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid Content-Length header '{val}': {e}"),
                )
            })?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "conflicting Content-Length headers",
                    ));
                }
            }
            content_length = Some(parsed);
        } else if name_lower == "transfer-encoding"
            && val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    Ok(ResponseHeaders {
        status,
        content_length,
        chunked,
    })
}

fn read_crlf_line_bounded<R: BufRead>(reader: &mut R, max_len: usize) -> io::Result<String> {
    let mut buf = Vec::with_capacity(32);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF in chunked body",
            ));
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if buf.len() + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "chunk header line exceeded maximum length",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let avail_len = available.len();
        if buf.len() + avail_len > max_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "chunk header line exceeded maximum length",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(avail_len);
    }
    let line =
        std::str::from_utf8(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn read_chunked_body<R: Read>(reader: R, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut buffered = BufReader::new(reader);
    let mut out = Vec::new();
    loop {
        let size_line = read_crlf_line_bounded(&mut buffered, MAX_CHUNK_LINE_BYTES)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid hex chunk size '{hex_part}': {e}"),
            )
        })?;
        if chunk_size == 0 {
            break;
        }
        let new_len = out.len().checked_add(chunk_size).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "chunked response overflow")
        })?;
        if new_len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("response body exceeds {max_bytes} bytes"),
            ));
        }
        let start = out.len();
        out.resize(new_len, 0);
        buffered.read_exact(&mut out[start..new_len])?;
        let mut crlf = [0u8; 2];
        buffered.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing CRLF terminator after chunk data",
            ));
        }
    }
    Ok(out)
}

fn read_http_response<R: Read>(mut reader: R, max_body_bytes: usize) -> io::Result<(u16, Vec<u8>)> {
    let mut raw = Vec::with_capacity(1024);
    let mut scratch = [0u8; 2048];
    let header_end = loop {
        if let Some(end) = find_header_end(&raw) {
            break end;
        }
        if raw.len() >= HUB_MAX_RESPONSE_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceeded maximum size",
            ));
        }
        let n = reader.read(&mut scratch)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before end of HTTP response headers",
            ));
        }
        raw.extend_from_slice(&scratch[..n]);
    };

    let headers = parse_response_headers(&raw[..header_end])?;
    let leftover = raw[header_end..].to_vec();
    let mut body_reader = Cursor::new(leftover).chain(reader);

    let body = if headers.chunked {
        read_chunked_body(body_reader, max_body_bytes)?
    } else if let Some(len) = headers.content_length {
        if len > max_body_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Content-Length {len} exceeds {max_body_bytes} bytes"),
            ));
        }
        let mut buf = vec![0u8; len];
        body_reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        body_reader
            .take((max_body_bytes + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > max_body_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("response body exceeds {max_body_bytes} bytes"),
            ));
        }
        buf
    };

    Ok((headers.status, body))
}

/// Executes a single Connect RPC POST request strictly to `127.0.0.1:<port>` using pure safe Rust
/// `TcpStream` HTTP/1.1 with bounded timeouts (`250ms` connect, `500ms` I/O) and a `256 KiB` body cap.
pub fn call_loopback_rpc(
    port: u16,
    csrf_token: &str,
    method: &str,
    body_json: &str,
) -> io::Result<Value> {
    if port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid loopback port 0",
        ));
    }
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid RPC method name",
        ));
    }
    if !is_safe_header_token(csrf_token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid CSRF token",
        ));
    }

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, HUB_CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(HUB_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(HUB_IO_TIMEOUT))?;

    let req = format!(
        "POST /exa.language_server_pb.LanguageServerService/{method} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         x-codeium-csrf-token: {csrf_token}\r\n\
         Connection: close\r\n\
         \r\n\
         {body_json}",
        body_json.len()
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let (status, body) = read_http_response(stream, HUB_MAX_RESPONSE_BODY_BYTES)?;
    if !(200..=299).contains(&status) {
        return Err(io::Error::other(format!(
            "Hub RPC {method} returned HTTP {status}"
        )));
    }

    serde_json::from_slice(&body).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON body: {e}"),
        )
    })
}

fn unwrap_rpc_response(val: &Value) -> &Value {
    val.get("response").unwrap_or(val)
}

fn parse_i64_flexible(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        })
}

fn parse_f64_flexible(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        .filter(|f| f.is_finite())
}

fn contains_any_token(tokens: &[String], needles: &[&str]) -> bool {
    tokens
        .iter()
        .any(|t| needles.iter().any(|needle| t == needle))
}

fn is_third_party_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let tokens = tokenize_alnum_lower(&lower);
    contains_any_token(
        &tokens,
        &["claude", "gpt", "anthropic", "openai", "3p", "other"],
    ) || lower.contains("third-party")
        || lower.contains("third party")
}

fn is_placeholder_model_token(tok: &str) -> bool {
    tok.strip_prefix('m')
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_generic_pool_noise_token(tok: &str) -> bool {
    tok.bytes().all(|b| b.is_ascii_digit())
        || parse_window_token(tok).is_some()
        || is_generic_model_noise_token(tok)
        || is_placeholder_model_token(tok)
        || STRUCTURAL_NOISE_TOKENS.contains(&tok)
        || matches!(
            tok,
            "bucket"
                | "model"
                | "models"
                | "shared"
                | "google"
                | "placeholder"
                | "orchestrator"
                | "coordinator"
                | "five"
                | "hr"
                | "hrs"
                | "hour"
                | "hours"
                | "week"
                | "day"
                | "days"
                | "month"
                | "remaining"
        )
}

fn collect_pool_qualifiers(raw: &str, exclude: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for tok in tokenize_alnum_lower(raw) {
        if is_generic_pool_noise_token(&tok) || exclude.iter().any(|e| *e == tok) {
            continue;
        }
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

fn classify_pool_slug(primary_fields: &[&str], fallback_desc: Option<&str>) -> Option<String> {
    let primary_has_gemini = primary_fields
        .iter()
        .any(|s| s.to_ascii_lowercase().contains("gemini"));
    if primary_fields.iter().any(|s| is_third_party_text(s))
        || (!primary_has_gemini && fallback_desc.is_some_and(is_third_party_text))
    {
        return Some("3p".to_string());
    }
    let desc_has_gemini = fallback_desc.is_some_and(|d| d.to_ascii_lowercase().contains("gemini"));
    if primary_has_gemini || desc_has_gemini {
        for src in primary_fields {
            let qualifiers = collect_pool_qualifiers(src, &["gemini"]);
            if !qualifiers.is_empty() {
                return Some(format!("gemini-{}", qualifiers.join("-")));
            }
        }
        return Some("gemini".to_string());
    }
    for src in primary_fields {
        let tokens = collect_pool_qualifiers(src, &[]);
        if !tokens.is_empty() {
            return Some(tokens.join("-"));
        }
    }
    None
}

fn extract_window_slug(raw: &str) -> Option<String> {
    let tokens = tokenize_alnum_lower(raw);
    for i in 0..tokens.len() {
        if let Some((_, win_short, _)) = parse_window_tokens_at(&tokens, i) {
            return Some(if win_short == "7d" {
                "weekly".to_string()
            } else {
                win_short
            });
        }
    }
    None
}

fn infer_window_from_reset(bucket: &QuotaBucket, now_unix_secs: u64) -> &'static str {
    match resolve_bucket_reset(bucket, now_unix_secs, now_unix_secs) {
        BucketReset::Future { remaining_secs, .. } if remaining_secs > SIX_HOURS_SECS => "weekly",
        _ => "5h",
    }
}

fn classify_rpc_bucket_window(
    raw_bucket: &Value,
    norm: &QuotaBucket,
    now_unix_secs: u64,
) -> String {
    for key in ["window", "bucketId", "id", "displayName", "name"] {
        if let Some(slug) = raw_bucket
            .get(key)
            .and_then(Value::as_str)
            .and_then(extract_window_slug)
        {
            return slug;
        }
    }
    infer_window_from_reset(norm, now_unix_secs).to_string()
}

fn normalize_rpc_quota_bucket(raw: &Value, now_unix_secs: u64) -> Option<QuotaBucket> {
    let obj = raw.as_object()?;
    let disabled = obj.get("disabled").and_then(Value::as_bool);
    let reset_time = obj
        .get("resetTime")
        .or_else(|| obj.get("reset_time"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let reset_in_seconds = obj
        .get("resetInSeconds")
        .or_else(|| obj.get("reset_in_seconds"))
        .and_then(parse_i64_flexible);
    let remaining_amount = obj
        .get("remainingAmount")
        .or_else(|| obj.get("remaining_amount"))
        .and_then(parse_i64_flexible);

    if disabled == Some(true) {
        return Some(QuotaBucket {
            remaining_fraction: Some(0.0),
            remaining_amount,
            reset_in_seconds,
            reset_time,
            disabled: Some(true),
        });
    }

    let remaining_fraction = obj
        .get("remainingFraction")
        .or_else(|| obj.get("remaining_fraction"))
        .and_then(parse_f64_flexible)
        .map(|f| f.clamp(0.0, 1.0));

    let mut candidate = QuotaBucket {
        remaining_fraction,
        remaining_amount,
        reset_in_seconds,
        reset_time,
        disabled,
    };
    let canon = canonicalize_bucket(&candidate, now_unix_secs, now_unix_secs)?;
    if let CanonicalBucketCapacity::Fraction(frac) = canon.capacity {
        candidate.remaining_fraction = Some(frac);
    }
    Some(candidate)
}

fn quotas_match_shared_pool(a: &QuotaBucket, b: &QuotaBucket) -> bool {
    let (Some(fa), Some(fb)) = (a.remaining_fraction, b.remaining_fraction) else {
        return false;
    };
    if (fa - fb).abs() > SHARED_QUOTA_FRAC_EPS {
        return false;
    }
    if let (Some(ra), Some(rb)) = (
        a.reset_time.as_deref().and_then(parse_rfc3339_unix_secs),
        b.reset_time.as_deref().and_then(parse_rfc3339_unix_secs),
    ) {
        if (ra - rb).abs() > SHARED_QUOTA_RESET_EPS_SECS {
            return false;
        }
    }
    true
}

fn extract_multiplier_token(tokens: &[String]) -> Option<String> {
    tokens.iter().find_map(|tok| {
        let num = tok
            .strip_suffix('x')?
            .parse::<u64>()
            .ok()
            .filter(|&n| n > 1)?;
        Some(format!("{num}x"))
    })
}

fn strip_google_ai_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let prefix = "google ai ";
    if trimmed
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    {
        trimmed_non_empty(Some(&trimmed[prefix.len()..])).map(str::to_string)
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Default)]
struct ExtractedAccount {
    email: Option<String>,
    plan_tier: Option<String>,
    ultra_tier_label: Option<String>,
    ai_credits: Option<i64>,
    credit_buckets: Vec<(String, i64)>,
}

fn extract_tier_and_account(user_status: &Value) -> ExtractedAccount {
    let email = user_status
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let user_tier = user_status.get("userTier");
    let raw_tier_id = user_tier
        .and_then(|t| t.get("id"))
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let raw_tier_name = user_tier
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let raw_tier_desc = user_tier
        .and_then(|t| t.get("description"))
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let raw_plan_name = user_status
        .get("planStatus")
        .and_then(|ps| ps.get("planInfo"))
        .and_then(|pi| pi.get("planName"))
        .and_then(Value::as_str)
        .map_or("", str::trim);

    let tier_id_lower = raw_tier_id.to_ascii_lowercase();
    let tier_text = format!("{raw_tier_id} {raw_tier_name} {raw_tier_desc}").to_ascii_lowercase();
    let tier_tokens = tokenize_alnum_lower(&tier_text);

    let ultra_tier_label = extract_multiplier_token(&tier_tokens).or_else(|| {
        if tier_text.contains("ultra-lite")
            || tier_text.contains("ultra_lite")
            || tier_text.contains("ultralite")
        {
            Some("5x".to_string())
        } else if tier_id_lower == "g1-ultra-tier"
            || (tier_id_lower.starts_with("g1-ultra")
                && tier_id_lower.ends_with("-tier")
                && !tier_id_lower.contains("lite"))
        {
            Some("20x".to_string())
        } else {
            None
        }
    });

    let name_tokens = tokenize_alnum_lower(raw_tier_name);
    let is_ultra = contains_any_token(&name_tokens, &["ultra"])
        || tier_id_lower.contains("ultra")
        || ultra_tier_label.is_some();

    let plan_tier = if is_ultra {
        if !raw_plan_name.is_empty() && !raw_plan_name.eq_ignore_ascii_case("pro") {
            Some(raw_plan_name.to_string())
        } else {
            strip_google_ai_prefix(raw_tier_name).or_else(|| Some("Ultra".to_string()))
        }
    } else if !raw_plan_name.is_empty() {
        Some(raw_plan_name.to_string())
    } else if let Some(name) = strip_google_ai_prefix(raw_tier_name) {
        Some(name)
    } else if tier_id_lower.contains("pro") {
        Some("Pro".to_string())
    } else if tier_id_lower.contains("free") || tier_id_lower.contains("standard") {
        Some("Free".to_string())
    } else {
        None
    };

    let mut ai_credits = None;
    let mut credit_buckets = Vec::new();
    if let Some(credits) = user_tier
        .and_then(|t| t.get("availableCredits"))
        .and_then(Value::as_array)
    {
        for entry in credits {
            let Some(kind) = entry.get("creditType").and_then(Value::as_str) else {
                continue;
            };
            let Some(amount) = entry.get("creditAmount").and_then(parse_i64_flexible) else {
                continue;
            };
            let key = tokenize_alnum_lower(kind).join("_");
            if key.is_empty() {
                continue;
            }
            if key == "google_one_ai" || (ai_credits.is_none() && is_primary_ai_credits_key(&key)) {
                ai_credits = Some(amount);
            }
            credit_buckets.push((key, amount));
        }
    }

    ExtractedAccount {
        email,
        plan_tier,
        ultra_tier_label,
        ai_credits,
        credit_buckets,
    }
}

fn insert_pool_bucket(
    quota: &mut BTreeMap<String, QuotaBucket>,
    slug: &str,
    window: &str,
    bucket: QuotaBucket,
    now_unix_secs: u64,
) {
    let key = format!("{slug}-{window}");
    if let Some(existing) = quota.get(&key) {
        if window == "5h" {
            let weekly_key = format!("{slug}-weekly");
            if !quota.contains_key(&weekly_key) {
                let prev_reset = existing
                    .reset_time
                    .as_deref()
                    .and_then(parse_rfc3339_unix_secs)
                    .unwrap_or(i64::MAX);
                let next_reset = bucket
                    .reset_time
                    .as_deref()
                    .and_then(parse_rfc3339_unix_secs)
                    .unwrap_or(i64::MAX);
                if next_reset < prev_reset
                    && next_reset > i64::try_from(now_unix_secs).unwrap_or(i64::MAX)
                {
                    let moved = existing.clone();
                    quota.insert(key, bucket);
                    quota.insert(weekly_key, moved);
                } else {
                    quota.insert(weekly_key, bucket);
                }
                return;
            }
        }
        return;
    }
    quota.insert(key, bucket);
}

fn collect_summary_buckets(
    raw_summary: &Value,
    quota: &mut BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) {
    let mut push_bucket = |group_name: &str, group_desc: &str, b: &Value| {
        let Some(norm) = normalize_rpc_quota_bucket(b, now_unix_secs) else {
            return;
        };
        let bucket_id = b
            .get("bucketId")
            .or_else(|| b.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let bucket_name = b
            .get("displayName")
            .or_else(|| b.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let slug = classify_pool_slug(&[bucket_id, bucket_name, group_name], Some(group_desc))
            .unwrap_or_else(|| "other".to_string());
        let window = classify_rpc_bucket_window(b, &norm, now_unix_secs);
        insert_pool_bucket(quota, &slug, &window, norm, now_unix_secs);
    };

    if let Some(groups) = raw_summary.get("groups").and_then(Value::as_array) {
        for grp in groups {
            let group_name = grp
                .get("displayName")
                .or_else(|| grp.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let group_desc = grp.get("description").and_then(Value::as_str).unwrap_or("");
            for b in grp
                .get("buckets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                push_bucket(group_name, group_desc, b);
            }
        }
    } else if let Some(buckets) = raw_summary.get("buckets").and_then(Value::as_array) {
        for b in buckets {
            push_bucket("", "", b);
        }
    }
}

fn is_base_pool_key(key: &str, base_slug: &str) -> bool {
    let Some(rest) = key
        .strip_prefix(base_slug)
        .and_then(|s| s.strip_prefix('-'))
    else {
        return false;
    };
    !rest.contains('-') && parse_window_token(rest).is_some()
}

fn infer_fallback_model_pools(
    user_status: &Value,
    quota: &mut BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) {
    let Some(configs) = user_status
        .get("cascadeModelConfigData")
        .and_then(|d| d.get("clientModelConfigs"))
        .and_then(Value::as_array)
    else {
        return;
    };

    let mut samples: BTreeMap<String, QuotaBucket> = BTreeMap::new();
    for cfg in configs {
        let Some(norm) = cfg
            .get("quotaInfo")
            .and_then(|q| normalize_rpc_quota_bucket(q, now_unix_secs))
        else {
            continue;
        };
        let model_id = cfg.get("modelId").and_then(Value::as_str).unwrap_or("");
        let label = cfg.get("label").and_then(Value::as_str).unwrap_or("");
        let model_alias = cfg
            .get("modelOrAlias")
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(slug) = classify_pool_slug(&[model_id, label, model_alias], None) {
            samples.entry(slug).or_insert(norm);
        }
    }

    for base_slug in ["gemini", "3p"] {
        if !quota.keys().any(|k| is_base_pool_key(k, base_slug)) {
            if let Some(sample) = samples.get(base_slug) {
                let win = infer_window_from_reset(sample, now_unix_secs);
                quota.insert(format!("{base_slug}-{win}"), sample.clone());
            }
        }
    }

    let has_gemini_base = quota.keys().any(|k| is_base_pool_key(k, "gemini"));
    if !has_gemini_base {
        return;
    }
    let mut distinct_pools: Vec<QuotaBucket> = quota
        .iter()
        .filter(|(k, _)| k.starts_with("gemini-"))
        .map(|(_, b)| b.clone())
        .collect();

    for (slug, sample) in samples {
        if slug == "gemini" || slug == "3p" {
            continue;
        }
        if quota.keys().any(|k| k.starts_with(&format!("{slug}-"))) {
            continue;
        }
        if distinct_pools
            .iter()
            .any(|existing| quotas_match_shared_pool(&sample, existing))
        {
            continue;
        }
        let win = infer_window_from_reset(&sample, now_unix_secs);
        quota.insert(format!("{slug}-{win}"), sample.clone());
        distinct_pools.push(sample);
    }
}

/// Parses `RetrieveUserQuotaSummary` and `GetUserStatus` JSON responses into a unified [`QuotaSnapshot`].
pub fn parse_hub_quota_responses(
    quota_summary_resp: Option<&Value>,
    user_status_resp: Option<&Value>,
    now_unix_secs: u64,
) -> QuotaSnapshot {
    let mut quota = BTreeMap::new();
    if let Some(raw_summary) = quota_summary_resp.map(unwrap_rpc_response) {
        collect_summary_buckets(raw_summary, &mut quota, now_unix_secs);
    }

    let user_status = user_status_resp
        .map(unwrap_rpc_response)
        .and_then(|v| v.get("userStatus").or(Some(v)));
    let account = user_status.map_or_else(ExtractedAccount::default, extract_tier_and_account);

    // Fallback inference from `clientModelConfigs.quotaInfo` for Pro Argon/Carbon pools
    // or when `RetrieveUserQuotaSummary` returned no buckets for a family.
    if let Some(status) = user_status {
        infer_fallback_model_pools(status, &mut quota, now_unix_secs);
    }

    for (key, amount) in account.credit_buckets {
        quota.insert(
            key,
            QuotaBucket {
                remaining_amount: Some(amount),
                ..Default::default()
            },
        );
    }

    let mut snap = QuotaSnapshot {
        updated_at: now_unix_secs,
        source: QuotaSource::HubRpc,
        plan_tier: account.plan_tier,
        ultra_tier_label: account.ultra_tier_label,
        email: account.email,
        ai_credits: account.ai_credits,
        quota,
        history: BTreeMap::new(),
    };
    snap.normalize_and_prune_quota(now_unix_secs, now_unix_secs);
    snap.record_bucket_samples(now_unix_secs);
    snap
}

/// Parses `agy usage --json` output (`command.data.groups[].buckets[]`) into a [`QuotaSnapshot`]
/// without populating account/tier/credit fields so merging preserves cached metadata.
pub fn parse_agy_usage_json(raw: &Value, now_unix_secs: u64) -> Option<QuotaSnapshot> {
    if raw
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.eq_ignore_ascii_case("SUCCESS"))
    {
        return None;
    }
    let data = raw
        .get("command")
        .and_then(|c| c.get("data"))
        .or_else(|| raw.get("data"))
        .unwrap_or(raw);
    let mut quota = BTreeMap::new();
    collect_summary_buckets(data, &mut quota, now_unix_secs);
    if quota.is_empty() {
        return None;
    }
    let mut snap = QuotaSnapshot {
        updated_at: now_unix_secs,
        source: QuotaSource::AgyCli,
        quota,
        ..Default::default()
    };
    snap.normalize_and_prune_quota(now_unix_secs, now_unix_secs);
    if snap.quota.is_empty() {
        return None;
    }
    snap.record_bucket_samples(now_unix_secs);
    Some(snap)
}

/// Probes `agy usage --json` in a bounded subprocess (non-hot-path only).
fn probe_agy_usage_cli(path_env: &OsStr, now_unix_secs: u64) -> Result<QuotaSnapshot, String> {
    let agy_bin = which::which_in("agy", Some(path_env), ".")
        .map_err(|_| "agy binary not found".to_string())?;
    let mut cmd = Command::new(&agy_bin);
    cmd.args(["usage", "--json"]);
    let out = run_command_stdout_bounded(&mut cmd, AGY_USAGE_TIMEOUT, AGY_USAGE_MAX_STDOUT_BYTES)
        .map_err(|err| match err {
        BoundedCommandError::TimedOut => "agy usage timed out".to_string(),
        BoundedCommandError::Io(e) => format!("agy usage failed: {e}"),
    })?;
    if out.truncated {
        return Err("agy usage output exceeded size cap".to_string());
    }
    let Some(status) = out.status else {
        return Err("agy usage did not exit cleanly".to_string());
    };
    if !status.success() {
        return Err(match status.code() {
            Some(2) => {
                "agy usage unavailable (exit 2; API key mode or unauthenticated)".to_string()
            }
            _ => format!("agy usage failed ({status})"),
        });
    }
    let parsed: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("invalid agy usage JSON: {e}"))?;
    parse_agy_usage_json(&parsed, now_unix_secs)
        .ok_or_else(|| "agy usage returned no active quota buckets".to_string())
}

/// Probes a single discovered [`HubEndpoint`] for `RetrieveUserQuotaSummary` and `GetUserStatus`.
pub fn probe_hub_endpoint(endpoint: &HubEndpoint, now_unix_secs: u64) -> io::Result<QuotaSnapshot> {
    let summary_res = call_loopback_rpc(
        endpoint.http_port,
        &endpoint.csrf_token,
        "RetrieveUserQuotaSummary",
        r#"{"forceRefresh":true}"#,
    );
    let status_res = call_loopback_rpc(
        endpoint.http_port,
        &endpoint.csrf_token,
        "GetUserStatus",
        "{}",
    );

    match (summary_res, status_res) {
        (Err(e1), Err(_)) => Err(e1),
        (summary_ok, status_ok) => Ok(parse_hub_quota_responses(
            summary_ok.ok().as_ref(),
            status_ok.ok().as_ref(),
            now_unix_secs,
        )),
    }
}

/// Loads a fresh (`< 10s`) cached live quota snapshot when available, otherwise opportunistically
/// probes local `daemon/hub_*.json` loopback endpoints and persists the merged snapshot to
/// `quota_snapshot.json` (falling back to any existing cached snapshot if probing fails).
pub fn fetch_or_load_quota_snapshot(
    daemon_dirs: &[PathBuf],
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    force_refresh: bool,
) -> Option<HubQuotaResult> {
    fetch_or_load_quota_snapshot_with(
        daemon_dirs,
        cache_dir,
        now_unix_secs,
        force_refresh,
        AgyUsageFallback::Disabled,
    )
}

/// Like [`fetch_or_load_quota_snapshot`], with an optional non-hot-path `agy usage --json`
/// fallback when no live Hub daemon is available.
pub fn fetch_or_load_quota_snapshot_with(
    daemon_dirs: &[PathBuf],
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    force_refresh: bool,
    usage_fallback: AgyUsageFallback<'_>,
) -> Option<HubQuotaResult> {
    fetch_or_load_quota_snapshot_with_probe(
        daemon_dirs,
        cache_dir,
        now_unix_secs,
        force_refresh,
        usage_fallback,
        |paths| probe_agy_usage_cli(paths, now_unix_secs),
    )
}

pub(crate) fn fetch_or_load_quota_snapshot_with_probe<F>(
    daemon_dirs: &[PathBuf],
    cache_dir: Option<&Path>,
    now_unix_secs: u64,
    force_refresh: bool,
    usage_fallback: AgyUsageFallback<'_>,
    run_agy_usage: F,
) -> Option<HubQuotaResult>
where
    F: FnOnce(&OsStr) -> Result<QuotaSnapshot, String>,
{
    let cached = cache_dir.and_then(|dir| load_quota_snapshot(dir).ok().flatten());
    if !force_refresh
        && cached.as_ref().is_some_and(|snap| {
            snap.source.is_live_probe()
                && now_unix_secs.saturating_sub(snap.updated_at) < HUB_RPC_FRESH_TTL_SECS
        })
    {
        return cached.map(|snapshot| HubQuotaResult {
            snapshot,
            from_cache: true,
            live_probe_attempted: false,
            probe_error: None,
        });
    }

    let endpoints = discover_hub_endpoints(daemon_dirs);
    let mut last_err: Option<String> = None;

    for endpoint in &endpoints {
        match probe_hub_endpoint(endpoint, now_unix_secs) {
            Ok(incoming) => {
                let merged = match cached {
                    Some(mut prev) => {
                        prev.merge_quota_observation(incoming, now_unix_secs);
                        prev
                    }
                    None => incoming,
                };
                if let Some(dir) = cache_dir {
                    let _ = save_quota_snapshot(dir, &merged);
                }
                return Some(HubQuotaResult {
                    snapshot: merged,
                    from_cache: false,
                    live_probe_attempted: true,
                    probe_error: None,
                });
            }
            Err(e) => {
                last_err = Some(e.to_string());
            }
        }
    }

    let mut attempted = !endpoints.is_empty();
    match usage_fallback {
        AgyUsageFallback::Enabled {
            path_env: Some(paths),
        } => {
            attempted = true;
            match run_agy_usage(paths) {
                Ok(incoming) => {
                    let merged = match cached {
                        Some(mut prev) => {
                            prev.merge_quota_observation(incoming, now_unix_secs);
                            prev
                        }
                        None => incoming,
                    };
                    if let Some(dir) = cache_dir {
                        let _ = save_quota_snapshot(dir, &merged);
                    }
                    return Some(HubQuotaResult {
                        snapshot: merged,
                        from_cache: false,
                        live_probe_attempted: true,
                        probe_error: None,
                    });
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        AgyUsageFallback::SkippedApiKey => {
            last_err = Some("skipped agy usage (GEMINI_API_KEY active)".to_string());
        }
        AgyUsageFallback::Disabled | AgyUsageFallback::Enabled { path_env: None } => {}
    }

    let probe_error = last_err.or_else(|| {
        if endpoints.is_empty() {
            Some("no active Hub daemon found".to_string())
        } else {
            None
        }
    });

    cached.map(|snapshot| HubQuotaResult {
        snapshot,
        from_cache: true,
        live_probe_attempted: attempted,
        probe_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ultra_5x_and_20x_tiers_google_one_ai_credits_and_multi_pools() {
        let now = 1_795_000_000u64;
        let summary = serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "description": "Shared Gemini quota",
                    "buckets": [
                        {
                            "bucketId": "gemini-5h",
                            "remainingFraction": 0.65,
                            "resetTime": "2026-11-18T14:00:00Z"
                        },
                        {
                            "bucketId": "gemini-weekly",
                            "resetTime": "2026-11-24T12:00:00Z"
                        }
                    ]
                },
                {
                    "displayName": "Claude & GPT",
                    "description": "Third party models separate from Gemini",
                    "buckets": [
                        {
                            "bucketId": "3p-5h",
                            "remainingFraction": 0.40,
                            "resetTime": "2026-11-18T13:00:00Z"
                        }
                    ]
                }
            ]
        });
        let status_20x = serde_json::json!({
            "userStatus": {
                "email": "ultra@example.com",
                "userTier": {
                    "id": "g1-ultra-tier",
                    "name": "Google AI Ultra",
                    "description": "20x quota",
                    "availableCredits": [
                        {"creditType": "GOOGLE_ONE_AI", "creditAmount": "1250"}
                    ]
                },
                "planStatus": {
                    "planInfo": {
                        "planName": "Pro"
                    }
                }
            }
        });

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status_20x), now);
        assert_eq!(snap.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));
        assert_eq!(snap.ai_credits, Some(1250));
        assert_eq!(snap.email.as_deref(), Some("ultra@example.com"));
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.65));
        // Proto3 omitted 0% remainingFraction with future reset -> 0.0.
        assert_eq!(snap.quota["gemini-weekly"].remaining_fraction, Some(0.0));
        assert_eq!(snap.quota["3p-5h"].remaining_fraction, Some(0.40));
        assert_eq!(snap.quota["google_one_ai"].remaining_amount, Some(1250));

        let status_5x = serde_json::json!({
            "userStatus": {
                "userTier": {
                    "id": "g1-ultra-lite-tier",
                    "name": "Google AI Ultra",
                    "description": "5x quota"
                },
                "planStatus": {
                    "planInfo": {
                        "planName": "Pro"
                    }
                }
            }
        });
        let snap_5x = parse_hub_quota_responses(None, Some(&status_5x), now);
        assert_eq!(snap_5x.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(snap_5x.ultra_tier_label.as_deref(), Some("5x"));
        assert_eq!(snap_5x.display_plan_tier().as_deref(), Some("Ultra 5x"));
    }

    #[test]
    fn infers_pro_argon_and_carbon_pools_from_client_model_configs() {
        let now = 1_795_000_000u64;
        let summary = serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "buckets": [
                        {
                            "bucketId": "gemini-5h",
                            "remainingFraction": 0.90,
                            "resetTime": "2026-11-18T14:00:00Z"
                        }
                    ]
                }
            ]
        });
        let status = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Flash",
                            "modelId": "gemini-4-flash",
                            "quotaInfo": { "remainingFraction": 0.90, "resetTime": "2026-11-18T14:00:00Z" }
                        },
                        {
                            "label": "Gemini 4 Argon",
                            "modelId": "gemini-4-argon",
                            "quotaInfo": { "remainingFraction": 0.55, "resetTime": "2026-11-24T12:00:00Z" }
                        },
                        {
                            "label": "Gemini 4 Carbon",
                            "modelId": "gemini-4-carbon",
                            "quotaInfo": { "remainingFraction": 0.25, "resetTime": "2026-11-24T12:00:00Z" }
                        }
                    ]
                }
            }
        });

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status), now);
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(0.90));
        assert_eq!(
            snap.quota["gemini-argon-weekly"].remaining_fraction,
            Some(0.55)
        );
        assert_eq!(
            snap.quota["gemini-carbon-weekly"].remaining_fraction,
            Some(0.25)
        );
    }

    #[test]
    fn parses_dynamic_pool_codenames_windows_and_arbitrary_multipliers() {
        let now = 1_795_000_000u64;
        let summary = serde_json::json!({
            "groups": [
                {
                    "displayName": "Gemini 4 Neon",
                    "buckets": [
                        {
                            "bucketId": "gemini-neon-1h",
                            "window": "1h",
                            "remainingFraction": 0.72,
                            "resetTime": "2026-11-18T13:30:00Z"
                        }
                    ]
                },
                {
                    "displayName": "Gemini Daily",
                    "buckets": [
                        {
                            "bucketId": "gemini-1d",
                            "window": "daily",
                            "remainingFraction": 0.85,
                            "resetTime": "2026-11-19T12:00:00Z"
                        }
                    ]
                }
            ]
        });
        let status_10x = serde_json::json!({
            "userStatus": {
                "userTier": {
                    "id": "g1-ultra-10x-tier",
                    "name": "Google AI Ultra",
                    "description": "10x quota"
                },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 4 Flash",
                            "modelId": "gemini-4-flash",
                            "quotaInfo": { "remainingFraction": 0.85, "resetTime": "2026-11-19T12:00:00Z" }
                        },
                        {
                            "label": "Gemini 4 Hydrogen",
                            "modelId": "gemini-4-hydrogen",
                            "quotaInfo": { "remainingFraction": 0.85, "resetTime": "2026-11-19T12:00:00Z" }
                        },
                        {
                            "label": "Gemini 4 Krypton",
                            "modelId": "gemini-4-krypton",
                            "quotaInfo": { "remainingFraction": 0.30, "resetTime": "2026-11-24T12:00:00Z" }
                        }
                    ]
                }
            }
        });

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status_10x), now);
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("10x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 10x"));
        assert_eq!(snap.quota["gemini-neon-1h"].remaining_fraction, Some(0.72));
        assert_eq!(snap.quota["gemini-1d"].remaining_fraction, Some(0.85));
        // Hydrogen matches base Gemini 1d quota so it deduplicates; Krypton is distinct and added.
        assert!(!snap.quota.contains_key("gemini-hydrogen-weekly"));
        assert_eq!(
            snap.quota["gemini-krypton-weekly"].remaining_fraction,
            Some(0.30)
        );

        // Qualified summary bucket alone (`gemini-neon-1h`, no base `gemini-*`) must still infer
        // the base `gemini-*` bucket from Flash and any distinct qualified pool (`krypton`).
        let qualified_only_summary = serde_json::json!({
            "groups": [{
                "displayName": "Gemini 4 Neon",
                "buckets": [{
                    "bucketId": "gemini-neon-1h",
                    "window": "1h",
                    "remainingFraction": 0.72,
                    "resetTime": "2026-11-18T13:30:00Z"
                }]
            }]
        });
        let snap_qonly =
            parse_hub_quota_responses(Some(&qualified_only_summary), Some(&status_10x), now);
        assert_eq!(
            snap_qonly.quota["gemini-weekly"].remaining_fraction,
            Some(0.85)
        );
        assert_eq!(
            snap_qonly.quota["gemini-krypton-weekly"].remaining_fraction,
            Some(0.30)
        );
    }

    #[test]
    fn http_response_parser_decodes_content_length_chunked_and_enforces_cap() {
        let cl_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"ok\":true}  ";
        let (status, body) = read_http_response(Cursor::new(cl_resp.as_slice()), 1024).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"ok\":true}  ");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"ok\"\r\n6\r\n:true}\r\n0\r\n\r\n";
        let (c_status, c_body) = read_http_response(Cursor::new(chunked.as_slice()), 1024).unwrap();
        assert_eq!(c_status, 200);
        assert_eq!(c_body, b"{\"ok\":true}");

        let oversized = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n";
        let err = read_http_response(Cursor::new(oversized.as_slice()), 32).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn discover_hub_endpoints_filters_dead_pids_invalid_tokens_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = dir.path().join("daemon");
        fs::create_dir_all(&daemon).unwrap();

        fs::write(
            daemon.join("hub_live.json"),
            r#"{"pid":1234,"httpPort":41001,"csrfToken":"tok-good"}"#,
        )
        .unwrap();
        fs::write(
            daemon.join("hub_dead.json"),
            r#"{"pid":9999,"httpPort":41002,"csrfToken":"tok-dead"}"#,
        )
        .unwrap();
        fs::write(
            daemon.join("hub_inject.json"),
            "{\"pid\":1234,\"httpPort\":41003,\"csrfToken\":\"bad\\r\\ntoken\"}",
        )
        .unwrap();
        fs::write(
            daemon.join("other.json"),
            r#"{"pid":1234,"httpPort":41004,"csrfToken":"ignored"}"#,
        )
        .unwrap();

        let eps = discover_hub_endpoints_with(&[daemon], |pid| pid == 1234);
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].http_port, 41001);
        assert_eq!(eps[0].csrf_token, "tok-good");
        let dbg = format!("{:?}", eps[0]);
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("tok-good"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_hub_endpoints_rejects_symlinked_hub_files_and_dirs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let daemon = dir.path().join("daemon");
        fs::create_dir_all(&daemon).unwrap();
        let external = dir.path().join("external_hub.json");
        fs::write(
            &external,
            r#"{"pid":1234,"httpPort":41099,"csrfToken":"tok-sym"}"#,
        )
        .unwrap();
        symlink(&external, daemon.join("hub_sym.json")).unwrap();

        let eps = discover_hub_endpoints_with(std::slice::from_ref(&daemon), |_| true);
        assert_eq!(eps, Vec::new());

        let sym_dir = dir.path().join("sym_daemon");
        fs::write(
            daemon.join("hub_real.json"),
            r#"{"pid":1234,"httpPort":41098,"csrfToken":"tok-real"}"#,
        )
        .unwrap();
        symlink(&daemon, &sym_dir).unwrap();
        let sym_eps = discover_hub_endpoints_with(&[sym_dir], |_| true);
        assert_eq!(sym_eps, Vec::new());
    }

    #[test]
    fn fallback_model_pools_ignore_placeholder_enum_noise_extra_and_default_untouched_to_5h() {
        let now = 1_795_000_000u64;
        let status = serde_json::json!({
            "userStatus": {
                "userTier": { "id": "g1-pro-tier", "name": "Google AI Pro" },
                "cascadeModelConfigData": {
                    "clientModelConfigs": [
                        {
                            "label": "Gemini 2.5 Flash",
                            "modelOrAlias": { "model": "MODEL_GOOGLE_GEMINI_2_5_FLASH" },
                            "quotaInfo": { "remainingFraction": 1.0 }
                        },
                        {
                            "label": "Gemini 4 Carbon (Extra High)",
                            "modelOrAlias": { "model": "MODEL_PLACEHOLDER_M18" },
                            "quotaInfo": {
                                "remainingFraction": 0.45,
                                "resetTime": "2026-11-24T12:00:00Z"
                            }
                        },
                        {
                            "label": "Claude Opus 4.6 (Thinking)",
                            "modelOrAlias": { "model": "MODEL_PLACEHOLDER_M26" },
                            "quotaInfo": { "remainingFraction": 1.0 }
                        }
                    ]
                }
            }
        });

        let snap = parse_hub_quota_responses(None, Some(&status), now);
        assert_eq!(snap.quota["gemini-5h"].remaining_fraction, Some(1.0));
        assert_eq!(
            snap.quota["gemini-carbon-weekly"].remaining_fraction,
            Some(0.45)
        );
        assert_eq!(snap.quota["3p-5h"].remaining_fraction, Some(1.0));
        assert!(!snap.quota.keys().any(|k| {
            k.contains("placeholder")
                || k.contains("m18")
                || k.contains("m26")
                || k.contains("google")
                || k.contains("extra")
        }));
    }

    #[test]
    fn extract_window_slug_parses_numeric_and_spelled_pairs() {
        assert_eq!(extract_window_slug("5-hour").as_deref(), Some("5h"));
        assert_eq!(extract_window_slug("5 hour").as_deref(), Some("5h"));
        assert_eq!(extract_window_slug("7-day").as_deref(), Some("weekly"));
        assert_eq!(extract_window_slug("24-hour").as_deref(), Some("24h"));
        assert_eq!(extract_window_slug("five hour").as_deref(), Some("5h"));
        assert_eq!(extract_window_slug("5 hrs").as_deref(), Some("5h"));
    }

    #[test]
    fn parses_agy_usage_json_and_merges_without_clobbering_cached_account_metadata() {
        let now = 1_796_580_000u64;
        let usage_json = serde_json::json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.83,
                                    "reset_time": "2026-12-12T21:53:03Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.90,
                                    "reset_time": "2026-12-06T22:53:03Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "description": "Models within this group: Claude Opus 5.5",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.66,
                                    "reset_time": "2026-12-08T03:35:29Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 1,
                                    "reset_time": "1970-01-01T00:00:00Z"
                                }
                            ]
                        }
                    ]
                }
            }
        });

        let parsed = parse_agy_usage_json(&usage_json, now)
            .expect("valid agy usage --json must parse into QuotaSnapshot");
        assert_eq!(parsed.source, QuotaSource::AgyCli, "source must be AgyCli");
        assert_eq!(
            parsed.quota["gemini-5h"].remaining_fraction,
            Some(0.90),
            "gemini-5h fraction"
        );
        assert_eq!(
            parsed.quota["gemini-weekly"].remaining_fraction,
            Some(0.83),
            "gemini-weekly fraction"
        );
        assert_eq!(
            parsed.quota["3p-weekly"].remaining_fraction,
            Some(0.66),
            "3p-weekly fraction"
        );
        assert_eq!(
            parsed.quota["3p-5h"].remaining_fraction,
            Some(1.0),
            "3p-5h fraction"
        );
        assert_eq!(
            parsed.quota["3p-5h"].reset_time, None,
            "epoch sentinel reset_time must normalize to None"
        );

        let failed =
            serde_json::json!({ "status": "ERROR", "command": { "data": { "groups": [] } } });
        assert!(
            parse_agy_usage_json(&failed, now).is_none(),
            "non-SUCCESS agy usage JSON must be rejected"
        );

        // Seed cached HubRpc snapshot with account metadata; fallback via AgyCli merges buckets
        // without clobbering email, plan_tier, ultra_tier_label, or ai_credits.
        let cache = tempfile::tempdir().expect("tempdir");
        let seeded = QuotaSnapshot {
            updated_at: now - 300,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".to_string()),
            ultra_tier_label: Some("20x".to_string()),
            email: Some("dev@example.com".to_string()),
            ai_credits: Some(1200),
            quota: BTreeMap::from([(
                "google_one_ai".to_string(),
                QuotaBucket {
                    remaining_amount: Some(1200),
                    ..Default::default()
                },
            )]),
            history: BTreeMap::new(),
        };
        save_quota_snapshot(cache.path(), &seeded).expect("seed snapshot");

        let res = fetch_or_load_quota_snapshot_with_probe(
            &[],
            Some(cache.path()),
            now,
            false,
            AgyUsageFallback::Enabled {
                path_env: Some(OsStr::new("/fake/bin")),
            },
            |_| Ok(parsed.clone()),
        )
        .expect("fallback probe should return merged result");
        assert!(
            !res.from_cache,
            "fresh agy usage fallback should not be marked from_cache"
        );
        assert!(
            res.live_probe_attempted,
            "live_probe_attempted must be true"
        );
        assert_eq!(
            res.snapshot.source,
            QuotaSource::AgyCli,
            "merged source must be AgyCli"
        );
        assert_eq!(
            res.snapshot.display_plan_tier().as_deref(),
            Some("Ultra 20x"),
            "cached Ultra 20x tier must survive agy usage merge"
        );
        assert_eq!(
            res.snapshot.email.as_deref(),
            Some("dev@example.com"),
            "cached email must survive agy usage merge"
        );
        assert_eq!(
            res.snapshot.ai_credits,
            Some(1200),
            "cached ai_credits must survive agy usage merge"
        );
        assert_eq!(
            res.snapshot.quota["gemini-5h"].remaining_fraction,
            Some(0.90),
            "merged snapshot must contain fresh agy usage buckets"
        );

        // SkippedApiKey must not invoke the probe and falls back to cache with diagnostic message.
        let skipped = fetch_or_load_quota_snapshot_with_probe(
            &[],
            Some(cache.path()),
            now + HUB_RPC_FRESH_TTL_SECS + 5,
            false,
            AgyUsageFallback::SkippedApiKey,
            |_| panic!("probe must not execute under SkippedApiKey"),
        )
        .expect("cached snapshot should still be returned when SkippedApiKey");
        assert!(
            skipped.from_cache,
            "SkippedApiKey must return cached snapshot"
        );
        assert!(
            skipped
                .probe_error
                .as_deref()
                .is_some_and(|e| e.contains("GEMINI_API_KEY")),
            "SkippedApiKey should report GEMINI_API_KEY reason: {:?}",
            skipped.probe_error
        );
    }

    #[test]
    fn parses_org_prepaid_available_credits_without_breaking_google_one_ai() {
        let now = 1_795_000_000u64;
        let status_both = serde_json::json!({
            "userStatus": {
                "userTier": {
                    "id": "g1-ultra-tier",
                    "name": "Google AI Ultra",
                    "availableCredits": [
                        {"creditType": "GOOGLE_ONE_AI", "creditAmount": "800"},
                        {"creditType": "ORG_PREPAID_CREDITS", "creditAmount": "45"}
                    ]
                }
            }
        });
        let snap_both = parse_hub_quota_responses(None, Some(&status_both), now);
        assert_eq!(
            snap_both.ai_credits,
            Some(800),
            "GOOGLE_ONE_AI must remain primary ai_credits"
        );
        assert_eq!(
            snap_both.quota["google_one_ai"].remaining_amount,
            Some(800),
            "google_one_ai bucket preserved"
        );
        assert_eq!(
            snap_both.quota["org_prepaid_credits"].remaining_amount,
            Some(45),
            "org prepaid credits preserved as separate bucket"
        );

        let status_org_only = serde_json::json!({
            "userStatus": {
                "userTier": {
                    "id": "enterprise-tier",
                    "name": "Enterprise",
                    "availableCredits": [
                        {"creditType": "ORGANIZATION_PREPAID_AI", "creditAmount": "0"}
                    ]
                }
            }
        });
        let snap_org = parse_hub_quota_responses(None, Some(&status_org_only), now);
        assert_eq!(
            snap_org.ai_credits, None,
            "non-GOOGLE_ONE_AI org credit does not forge Google One AI"
        );
        let summary = crate::agy::quota::view::summarize_quota_snapshot(&snap_org, now);
        assert_eq!(
            summary.credits.len(),
            1,
            "org prepaid credit must surface in quota summary"
        );
        assert_eq!(
            summary.credits[0].remaining_amount, 0,
            "org prepaid amount must be 0"
        );
        assert_eq!(
            summary.credits[0].severity,
            crate::agy::quota::CreditSeverity::Critical,
            "empty org prepaid balance must classify as Critical"
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_agy_usage_cli_handles_success_and_api_key_exit_code_2() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let ok_bin = dir.path().join("bin_ok");
        let err_bin = dir.path().join("bin_err");
        fs::create_dir_all(&ok_bin).expect("create ok_bin");
        fs::create_dir_all(&err_bin).expect("create err_bin");

        let ok_script = ok_bin.join("agy");
        fs::write(
            &ok_script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[{\"name\":\"Gemini Models\",\"buckets\":[{\"id\":\"gemini-5h\",\"window\":\"5h\",\"remaining_fraction\":0.75,\"reset_time\":\"2026-12-06T22:53:03Z\"}]}]}}}'\n",
        )
        .expect("write ok script");
        fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o755)).expect("chmod ok");

        let now = 1_796_580_000u64;
        let snap = probe_agy_usage_cli(ok_bin.as_os_str(), now)
            .expect("fake agy usage --json should parse cleanly");
        assert_eq!(snap.source, QuotaSource::AgyCli, "source must be AgyCli");
        assert_eq!(
            snap.quota["gemini-5h"].remaining_fraction,
            Some(0.75),
            "parsed gemini-5h remaining_fraction"
        );

        let err_script = err_bin.join("agy");
        fs::write(&err_script, "#!/bin/sh\nexit 2\n").expect("write err script");
        fs::set_permissions(&err_script, fs::Permissions::from_mode(0o755)).expect("chmod err");

        let err = probe_agy_usage_cli(err_bin.as_os_str(), now)
            .expect_err("exit code 2 must return error");
        assert!(
            err.contains("exit 2"),
            "exit code 2 error should mention exit 2: {err}"
        );
    }
}
