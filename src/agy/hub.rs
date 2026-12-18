//! Opportunistic zero-dependency `daemon/hub_*.json` and `daemon/cli-server.json` discovery and loopback HTTP/1.1 Connect RPC client.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::agy::model::is_generic_model_noise_token;
use crate::agy::quota::view::{
    parse_window_token, parse_window_tokens_at, STRUCTURAL_NOISE_TOKENS,
};
use crate::agy::quota::{
    canonicalize_bucket, load_quota_snapshot, resolve_bucket_reset, save_quota_snapshot,
    BucketReset, QuotaBucket, QuotaSnapshot, QuotaSource,
};
use crate::sys::fmt::{sanitize_inline_text, tokenize_alnum_lower, trimmed_non_empty};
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
    /// Skip `agy usage --json` because a non-consumer auth mode (`GEMINI_API_KEY` or `AGY_ADC_AUTH`) is active.
    SkippedNonConsumer(&'static str),
    /// Search explicit `path_env` for `agy` and invoke bounded `agy usage --json`.
    Enabled {
        /// Explicit `PATH` used to locate the `agy` binary.
        path_env: Option<&'a OsStr>,
    },
}

/// Builds an [`AgyUsageFallback`] policy from explicit non-consumer auth state and `PATH`.
pub(crate) fn agy_usage_fallback_for<'a>(
    non_consumer_auth: Option<&'static str>,
    path_env: Option<&'a OsStr>,
) -> AgyUsageFallback<'a> {
    non_consumer_auth.map_or(
        AgyUsageFallback::Enabled { path_env },
        AgyUsageFallback::SkippedNonConsumer,
    )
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
    /// Source `hub_*.json` or `cli-server.json` path on disk.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliServerState {
    Running {
        pid: u32,
        port: u16,
        version: Option<String>,
        mode: Option<String>,
    },
    Stale(u32),
}

/// Outcome of [`fetch_or_load_quota_snapshot_with`].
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

const CLI_SERVER_DISCOVERY_FILE: &str = "cli-server.json";

fn is_hub_discovery_filename(name: &str) -> bool {
    name.eq_ignore_ascii_case(CLI_SERVER_DISCOVERY_FILE)
        || (name
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("hub_"))
            && Path::new(name)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json")))
}

fn is_safe_header_token(token: &str) -> bool {
    !token.is_empty() && !token.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
}

fn invalid_data(msg: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

macro_rules! flex_scalar {
    ($name:ident, $ty:ty, |$v:ident| $expr:expr) => {
        #[derive(Default)]
        struct $name(Option<$ty>);
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let $v = Value::deserialize(d)?;
                Ok(Self($expr))
            }
        }
    };
}

flex_scalar!(FlexStr, String, |v| v.as_str().map(str::to_string));
flex_scalar!(FlexBool, bool, |v| v.as_bool());
flex_scalar!(FlexU64, u64, |v| {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
});
flex_scalar!(FlexI64, i64, |v| {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .or_else(|| {
            v.as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.round() as i64)
        })
});
flex_scalar!(FlexF64, f64, |v| {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        .filter(|f| f.is_finite())
});

impl FlexStr {
    fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or("")
    }
    fn trimmed(&self) -> Option<&str> {
        trimmed_non_empty(self.0.as_deref())
    }
    fn or<'a>(&'a self, other: &'a Self) -> &'a str {
        self.0.as_deref().or(other.0.as_deref()).unwrap_or("")
    }
}

struct LossyVec<T>(Vec<T>);
impl<T> Default for LossyVec<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}
impl<'de, T: DeserializeOwned> Deserialize<'de> for LossyVec<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(match Value::deserialize(d)? {
            Value::Array(items) => items
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect(),
            _ => Vec::new(),
        }))
    }
}

fn from_json_obj<T: DeserializeOwned>(val: &Value) -> Option<T> {
    val.is_object()
        .then(|| serde_json::from_value(val.clone()).ok())
        .flatten()
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct HubEndpointDto {
    csrf_token: FlexStr,
    http_port: FlexU64,
    port: FlexU64,
    pid: FlexU64,
    version: FlexStr,
    mode: FlexStr,
}

impl HubEndpointDto {
    fn read(path: &Path) -> Option<(Self, fs::Metadata)> {
        let (bytes, meta) = read_bounded_regular_file(path, MAX_HUB_DISCOVERY_FILE_BYTES).ok()?;
        Some((serde_json::from_slice(&bytes).ok()?, meta))
    }

    fn pid(&self) -> u32 {
        self.pid.0.and_then(|n| u32::try_from(n).ok()).unwrap_or(0)
    }

    fn port(&self) -> Option<u16> {
        self.http_port
            .0
            .or(self.port.0)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|&p| p > 0)
    }
}

pub(crate) fn inspect_cli_server(
    daemon_dirs: &[PathBuf],
    is_alive: impl Fn(u32) -> bool,
) -> Option<CliServerState> {
    let clean = |s: &FlexStr| {
        s.trimmed()
            .map(sanitize_inline_text)
            .filter(|v| !v.is_empty())
    };
    let mut first_stale = None;
    for dir in daemon_dirs.iter().filter(|d| is_real_dir(d)) {
        let Some((dto, _)) = HubEndpointDto::read(&dir.join(CLI_SERVER_DISCOVERY_FILE)) else {
            continue;
        };
        let pid = dto.pid();
        if pid > 0 && !is_alive(pid) {
            first_stale.get_or_insert(CliServerState::Stale(pid));
        } else if let Some(port) = dto.port() {
            return Some(CliServerState::Running {
                pid,
                port,
                version: clean(&dto.version),
                mode: clean(&dto.mode),
            });
        }
    }
    first_stale
}

fn read_hub_endpoint_file<F: Fn(u32) -> bool>(path: &Path, is_alive: &F) -> Option<HubEndpoint> {
    let (dto, meta) = HubEndpointDto::read(path)?;
    let csrf_token = dto
        .csrf_token
        .trimmed()
        .filter(|t| is_safe_header_token(t))?
        .to_string();
    let (pid, http_port) = (dto.pid(), dto.port()?);
    (pid == 0 || is_alive(pid)).then(|| HubEndpoint {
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
pub fn discover_hub_endpoints_with<F: Fn(u32) -> bool>(
    daemon_dirs: &[PathBuf],
    is_alive: F,
) -> Vec<HubEndpoint> {
    let mut endpoints = Vec::new();
    let mut seen: HashSet<(u16, String)> = HashSet::new();
    for dir in daemon_dirs.iter().filter(|d| is_real_dir(d)) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if !entry
                .file_name()
                .to_str()
                .is_some_and(is_hub_discovery_filename)
            {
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

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_len: usize,
    eof_msg: &str,
    overflow_msg: &str,
) -> io::Result<(String, usize)> {
    let mut buf = Vec::with_capacity(64);
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, eof_msg));
        }
        let nl = avail.iter().position(|&b| b == b'\n');
        let take = nl.map_or(avail.len(), |i| i + 1);
        if buf.len() + take > max_len {
            return Err(invalid_data(overflow_msg));
        }
        buf.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if nl.is_some() {
            break;
        }
    }
    let line = std::str::from_utf8(&buf).map_err(invalid_data)?;
    Ok((line.trim_end_matches(['\r', '\n']).to_string(), buf.len()))
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let (size_line, _) = read_bounded_line(
            reader,
            MAX_CHUNK_LINE_BYTES,
            "unexpected EOF in chunked body",
            "chunk header line exceeded maximum length",
        )?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| invalid_data(format!("invalid hex chunk size '{hex}': {e}")))?;
        if size == 0 {
            return Ok(out);
        }
        let new_len = out
            .len()
            .checked_add(size)
            .filter(|&n| n <= max_bytes)
            .ok_or_else(|| invalid_data(format!("response body exceeds {max_bytes} bytes")))?;
        let start = out.len();
        out.resize(new_len, 0);
        reader.read_exact(&mut out[start..new_len])?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" {
            return Err(invalid_data("missing CRLF terminator after chunk data"));
        }
    }
}

fn read_http_response<R: Read>(reader: R, max_body_bytes: usize) -> io::Result<(u16, Vec<u8>)> {
    let mut buffered = BufReader::new(reader);
    let mut budget = HUB_MAX_RESPONSE_HEADER_BYTES;
    let mut next_line = |buf: &mut BufReader<R>| -> io::Result<String> {
        let (line, n) = read_bounded_line(
            buf,
            budget,
            "EOF before end of HTTP response headers",
            "HTTP response headers exceeded maximum size",
        )?;
        budget -= n;
        Ok(line)
    };

    let status_line = next_line(&mut buffered)?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| invalid_data("empty HTTP status line"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(invalid_data(format!(
            "unexpected HTTP response version: {version}"
        )));
    }
    let status = parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .ok_or_else(|| invalid_data("invalid HTTP status code"))?;

    let (mut content_length, mut chunked) = (None, false);
    loop {
        let line = next_line(&mut buffered)?;
        if line.is_empty() {
            break;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let (name, val) = (name.trim(), val.trim());
        if name.eq_ignore_ascii_case("content-length") {
            let parsed = val
                .parse::<usize>()
                .map_err(|e| invalid_data(format!("invalid Content-Length '{val}': {e}")))?;
            if content_length.is_some_and(|prev| prev != parsed) {
                return Err(invalid_data("conflicting Content-Length headers"));
            }
            content_length = Some(parsed);
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && val
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    let body = if chunked {
        read_chunked_body(&mut buffered, max_body_bytes)?
    } else if let Some(len) = content_length {
        if len > max_body_bytes {
            return Err(invalid_data(format!(
                "Content-Length {len} exceeds {max_body_bytes} bytes"
            )));
        }
        let mut buf = vec![0u8; len];
        buffered.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        buffered
            .take((max_body_bytes + 1) as u64)
            .read_to_end(&mut buf)?;
        if buf.len() > max_body_bytes {
            return Err(invalid_data(format!(
                "response body exceeds {max_body_bytes} bytes"
            )));
        }
        buf
    };
    Ok((status, body))
}

/// Executes a single Connect RPC POST request strictly to `127.0.0.1:<port>` using pure safe Rust
/// `TcpStream` HTTP/1.1 with bounded timeouts (`250ms` connect, `500ms` I/O) and a `256 KiB` body cap.
pub fn call_loopback_rpc(
    port: u16,
    csrf_token: &str,
    method: &str,
    body_json: &str,
) -> io::Result<Value> {
    let bad_input = |msg| io::Error::new(io::ErrorKind::InvalidInput, msg);
    if port == 0 {
        return Err(bad_input("invalid loopback port 0"));
    }
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(bad_input("invalid RPC method name"));
    }
    if !is_safe_header_token(csrf_token) {
        return Err(bad_input("invalid CSRF token"));
    }

    let mut stream = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        HUB_CONNECT_TIMEOUT,
    )?;
    stream.set_read_timeout(Some(HUB_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(HUB_IO_TIMEOUT))?;
    write!(
        stream,
        "POST /exa.language_server_pb.LanguageServerService/{method} HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         x-codeium-csrf-token: {csrf_token}\r\n\
         Connection: close\r\n\r\n{body_json}",
        body_json.len()
    )?;
    stream.flush()?;

    let (status, body) = read_http_response(stream, HUB_MAX_RESPONSE_BODY_BYTES)?;
    if !(200..=299).contains(&status) {
        return Err(io::Error::other(format!(
            "Hub RPC {method} returned HTTP {status}"
        )));
    }
    serde_json::from_slice(&body).map_err(|e| invalid_data(format!("invalid JSON body: {e}")))
}

fn contains_any_token(tokens: &[String], needles: &[&str]) -> bool {
    tokens.iter().any(|t| needles.contains(&t.as_str()))
}

fn is_third_party_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_any_token(
        &tokenize_alnum_lower(&lower),
        &["claude", "gpt", "anthropic", "openai", "3p", "other"],
    ) || lower.contains("third-party")
        || lower.contains("third party")
}

fn is_generic_pool_noise_token(tok: &str) -> bool {
    const POOL_NOISE: &[&str] = &[
        "bucket",
        "model",
        "models",
        "shared",
        "google",
        "placeholder",
        "orchestrator",
        "coordinator",
        "five",
        "hr",
        "hrs",
        "hour",
        "hours",
        "week",
        "day",
        "days",
        "month",
        "remaining",
    ];
    let is_placeholder = tok
        .strip_prefix('m')
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()));
    tok.bytes().all(|b| b.is_ascii_digit())
        || parse_window_token(tok).is_some()
        || is_generic_model_noise_token(tok)
        || is_placeholder
        || STRUCTURAL_NOISE_TOKENS.contains(&tok)
        || POOL_NOISE.contains(&tok)
}

fn collect_pool_qualifiers(raw: &str, exclude: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for tok in tokenize_alnum_lower(raw) {
        if !is_generic_pool_noise_token(&tok)
            && !exclude.contains(&tok.as_str())
            && !out.contains(&tok)
        {
            out.push(tok);
        }
    }
    out
}

fn classify_pool_slug(primary_fields: &[&str], fallback_desc: Option<&str>) -> Option<String> {
    let has_gemini = |s: &str| s.to_ascii_lowercase().contains("gemini");
    let primary_has_gemini = primary_fields.iter().any(|s| has_gemini(s));
    if primary_fields.iter().any(|s| is_third_party_text(s))
        || (!primary_has_gemini && fallback_desc.is_some_and(is_third_party_text))
    {
        return Some("3p".into());
    }
    if primary_has_gemini || fallback_desc.is_some_and(has_gemini) {
        return primary_fields
            .iter()
            .find_map(|s| {
                let q = collect_pool_qualifiers(s, &["gemini"]);
                (!q.is_empty()).then(|| format!("gemini-{}", q.join("-")))
            })
            .or_else(|| Some("gemini".into()));
    }
    primary_fields.iter().find_map(|s| {
        let q = collect_pool_qualifiers(s, &[]);
        (!q.is_empty()).then(|| q.join("-"))
    })
}

fn extract_window_slug(raw: &str) -> Option<String> {
    let tokens = tokenize_alnum_lower(raw);
    (0..tokens.len()).find_map(|i| {
        parse_window_tokens_at(&tokens, i).map(|(_, short, _)| {
            if short == "7d" {
                "weekly".into()
            } else {
                short
            }
        })
    })
}

fn infer_window_from_reset(bucket: &QuotaBucket, now_unix_secs: u64) -> &'static str {
    match resolve_bucket_reset(bucket, now_unix_secs, now_unix_secs) {
        BucketReset::Future { remaining_secs, .. } if remaining_secs > SIX_HOURS_SECS => "weekly",
        _ => "5h",
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcBucketDto {
    disabled: FlexBool,
    #[serde(alias = "reset_time")]
    reset_time: FlexStr,
    #[serde(alias = "reset_in_seconds")]
    reset_in_seconds: FlexI64,
    #[serde(alias = "remaining_amount")]
    remaining_amount: FlexI64,
    #[serde(alias = "remaining_fraction")]
    remaining_fraction: FlexF64,
    window: FlexStr,
    bucket_id: FlexStr,
    id: FlexStr,
    display_name: FlexStr,
    name: FlexStr,
}

impl RpcBucketDto {
    fn to_quota_bucket(&self, source: QuotaSource, now_unix_secs: u64) -> Option<QuotaBucket> {
        let mut candidate = QuotaBucket {
            remaining_fraction: self.remaining_fraction.0.map(|f| f.clamp(0.0, 1.0)),
            remaining_amount: self.remaining_amount.0,
            reset_in_seconds: self.reset_in_seconds.0,
            reset_time: self.reset_time.trimmed().map(str::to_string),
            disabled: self.disabled.0,
        };
        if candidate.disabled == Some(true) {
            return Some(candidate);
        }
        if candidate.remaining_fraction.is_some() || candidate.remaining_amount.is_some() {
            canonicalize_bucket(&candidate, now_unix_secs, now_unix_secs)?;
        } else if source == QuotaSource::HubRpc {
            // Only Hub Proto3 elides zero fractions with an active reset.
            let BucketReset::Future { .. } =
                resolve_bucket_reset(&candidate, now_unix_secs, now_unix_secs)
            else {
                return None;
            };
            candidate.remaining_fraction = Some(0.0);
        } else {
            // An identified CLI bucket with no balance supersedes the cached reading.
            self.id
                .trimmed()
                .or(self.bucket_id.trimmed())
                .or(self.window.trimmed())?;
        }
        Some(candidate)
    }

    fn window_slug(&self, norm: &QuotaBucket, now_unix_secs: u64) -> String {
        [
            &self.window,
            &self.bucket_id,
            &self.id,
            &self.display_name,
            &self.name,
        ]
        .into_iter()
        .filter_map(|f| f.0.as_deref())
        .find_map(extract_window_slug)
        .unwrap_or_else(|| infer_window_from_reset(norm, now_unix_secs).to_string())
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcGroupDto {
    display_name: FlexStr,
    name: FlexStr,
    description: FlexStr,
    buckets: LossyVec<RpcBucketDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcSummaryDto {
    groups: LossyVec<RpcGroupDto>,
    buckets: LossyVec<RpcBucketDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcCreditDto {
    credit_type: FlexStr,
    credit_amount: FlexI64,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcUserTierDto {
    id: FlexStr,
    name: FlexStr,
    description: FlexStr,
    available_credits: LossyVec<RpcCreditDto>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RpcModelConfigDto {
    model_id: FlexStr,
    label: FlexStr,
    model_or_alias: Value,
    quota_info: Value,
}

fn quotas_match_shared_pool(a: &QuotaBucket, b: &QuotaBucket) -> bool {
    let (Some(fa), Some(fb)) = (a.remaining_fraction, b.remaining_fraction) else {
        return false;
    };
    (fa - fb).abs() <= SHARED_QUOTA_FRAC_EPS
        && a.reset_time
            .as_deref()
            .and_then(parse_rfc3339_unix_secs)
            .zip(b.reset_time.as_deref().and_then(parse_rfc3339_unix_secs))
            .is_none_or(|(ra, rb)| (ra - rb).abs() <= SHARED_QUOTA_RESET_EPS_SECS)
}

fn strip_google_ai_prefix(raw: &str) -> Option<String> {
    let trimmed = trimmed_non_empty(Some(raw))?;
    let p = "google ai ";
    if trimmed
        .get(..p.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(p))
    {
        trimmed_non_empty(Some(&trimmed[p.len()..])).map(str::to_string)
    } else {
        Some(trimmed.to_string())
    }
}

#[derive(Default)]
struct ExtractedAccount {
    email: Option<String>,
    plan_tier: Option<String>,
    ultra_tier_label: Option<String>,
    credit_buckets: Vec<(String, i64)>,
}

fn extract_tier_and_account(user_status: &Value) -> ExtractedAccount {
    let tier = user_status
        .get("userTier")
        .and_then(from_json_obj::<RpcUserTierDto>);
    let (raw_tier_id, raw_tier_name, raw_tier_desc) = tier.as_ref().map_or(("", "", ""), |t| {
        (
            t.id.trimmed().unwrap_or(""),
            t.name.trimmed().unwrap_or(""),
            t.description.trimmed().unwrap_or(""),
        )
    });
    let raw_plan_name = user_status
        .pointer("/planStatus/planInfo/planName")
        .and_then(Value::as_str)
        .map_or("", str::trim);

    let tier_id_lower = raw_tier_id.to_ascii_lowercase();
    let tier_text = format!("{raw_tier_id} {raw_tier_name} {raw_tier_desc}").to_ascii_lowercase();
    let tier_tokens = tokenize_alnum_lower(&tier_text);

    let ultra_tier_label = tier_tokens
        .iter()
        .find_map(|tok| {
            let n = tok
                .strip_suffix('x')?
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 1)?;
            Some(format!("{n}x"))
        })
        .or_else(|| {
            if ["ultra-lite", "ultra_lite", "ultralite"]
                .iter()
                .any(|pat| tier_text.contains(pat))
            {
                Some("5x".into())
            } else if tier_id_lower == "g1-ultra-tier"
                || (tier_id_lower.starts_with("g1-ultra")
                    && tier_id_lower.ends_with("-tier")
                    && !tier_id_lower.contains("lite"))
            {
                Some("20x".into())
            } else {
                None
            }
        });

    let is_ultra = contains_any_token(&tokenize_alnum_lower(raw_tier_name), &["ultra"])
        || tier_id_lower.contains("ultra")
        || ultra_tier_label.is_some();

    let plan_tier = if is_ultra {
        (!raw_plan_name.is_empty() && !raw_plan_name.eq_ignore_ascii_case("pro"))
            .then(|| raw_plan_name.to_string())
            .or_else(|| strip_google_ai_prefix(raw_tier_name))
            .or_else(|| Some("Ultra".into()))
    } else if !raw_plan_name.is_empty() {
        Some(raw_plan_name.to_string())
    } else {
        strip_google_ai_prefix(raw_tier_name).or_else(|| {
            if tier_id_lower.contains("pro") {
                Some("Pro".into())
            } else if tier_id_lower.contains("free") || tier_id_lower.contains("standard") {
                Some("Free".into())
            } else {
                None
            }
        })
    };

    let mut credit_buckets = Vec::new();
    for entry in tier.iter().flat_map(|t| &t.available_credits.0) {
        let (Some(kind), Some(amount)) = (entry.credit_type.0.as_deref(), entry.credit_amount.0)
        else {
            continue;
        };
        let key = tokenize_alnum_lower(kind).join("_");
        if key.is_empty() {
            continue;
        }
        credit_buckets.push((key, amount));
    }

    ExtractedAccount {
        email: trimmed_non_empty(user_status.get("email").and_then(Value::as_str))
            .map(str::to_string),
        plan_tier,
        ultra_tier_label,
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
    let Some(existing) = quota.get(&key) else {
        quota.insert(key, bucket);
        return;
    };
    let weekly_key = format!("{slug}-weekly");
    if window != "5h" || quota.contains_key(&weekly_key) {
        return;
    }
    let reset = |b: &QuotaBucket| {
        b.reset_time
            .as_deref()
            .and_then(parse_rfc3339_unix_secs)
            .unwrap_or(i64::MAX)
    };
    let next_reset = reset(&bucket);
    if next_reset < reset(existing) && next_reset > i64::try_from(now_unix_secs).unwrap_or(i64::MAX)
    {
        if let Some(moved) = quota.insert(key, bucket) {
            quota.insert(weekly_key, moved);
        }
    } else {
        quota.insert(weekly_key, bucket);
    }
}

fn collect_summary_buckets(
    raw_summary: &Value,
    source: QuotaSource,
    quota: &mut BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) {
    let Some(summary) = from_json_obj::<RpcSummaryDto>(raw_summary) else {
        return;
    };
    let mut push = |group_name: &str, group_desc: &str, b: &RpcBucketDto| {
        let Some(norm) = b.to_quota_bucket(source, now_unix_secs) else {
            return;
        };
        let slug = classify_pool_slug(
            &[
                b.bucket_id.or(&b.id),
                b.display_name.or(&b.name),
                group_name,
            ],
            Some(group_desc),
        )
        .unwrap_or_else(|| "other".into());
        insert_pool_bucket(
            quota,
            &slug,
            &b.window_slug(&norm, now_unix_secs),
            norm,
            now_unix_secs,
        );
    };
    if summary.groups.0.is_empty() {
        for b in &summary.buckets.0 {
            push("", "", b);
        }
    } else {
        for grp in &summary.groups.0 {
            let gname = grp.display_name.or(&grp.name);
            for b in &grp.buckets.0 {
                push(gname, grp.description.as_str(), b);
            }
        }
    }
}

fn is_base_pool_key(key: &str, base_slug: &str) -> bool {
    key.strip_prefix(base_slug)
        .and_then(|s| s.strip_prefix('-'))
        .is_some_and(|rest| !rest.contains('-') && parse_window_token(rest).is_some())
}

fn infer_fallback_model_pools(
    user_status: &Value,
    quota: &mut BTreeMap<String, QuotaBucket>,
    now_unix_secs: u64,
) {
    let Some(configs) = user_status
        .pointer("/cascadeModelConfigData/clientModelConfigs")
        .and_then(Value::as_array)
    else {
        return;
    };

    let mut samples: BTreeMap<String, QuotaBucket> = BTreeMap::new();
    for cfg in configs
        .iter()
        .filter_map(from_json_obj::<RpcModelConfigDto>)
    {
        let Some(norm) = from_json_obj::<RpcBucketDto>(&cfg.quota_info)
            .and_then(|q| q.to_quota_bucket(QuotaSource::HubRpc, now_unix_secs))
        else {
            continue;
        };
        let alias = cfg
            .model_or_alias
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(slug) =
            classify_pool_slug(&[cfg.model_id.as_str(), cfg.label.as_str(), alias], None)
        {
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

    if !quota.keys().any(|k| is_base_pool_key(k, "gemini")) {
        return;
    }
    let mut distinct_pools: Vec<QuotaBucket> = quota
        .iter()
        .filter(|(k, _)| k.starts_with("gemini-"))
        .map(|(_, b)| b.clone())
        .collect();
    for (slug, sample) in samples {
        if matches!(slug.as_str(), "gemini" | "3p")
            || quota.keys().any(|k| k.starts_with(&format!("{slug}-")))
            || distinct_pools
                .iter()
                .any(|e| quotas_match_shared_pool(&sample, e))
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
    if let Some(raw_summary) = quota_summary_resp {
        collect_summary_buckets(raw_summary, QuotaSource::HubRpc, &mut quota, now_unix_secs);
    }
    let user_status = user_status_resp.map(|v| v.get("userStatus").unwrap_or(v));
    let account = user_status.map_or_else(ExtractedAccount::default, extract_tier_and_account);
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
        quota,
        ..Default::default()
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
        .pointer("/command/data")
        .or_else(|| raw.get("data"))
        .unwrap_or(raw);
    let mut quota = BTreeMap::new();
    collect_summary_buckets(data, QuotaSource::AgyCli, &mut quota, now_unix_secs);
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
/// probes local `daemon/hub_*.json` and `daemon/cli-server.json` loopback endpoints (with an
/// optional non-hot-path `agy usage --json` fallback) and persists the merged snapshot to
/// `quota_snapshot.json` (falling back to any existing cached snapshot if probing fails).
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
    let mut cached = cache_dir.and_then(|dir| load_quota_snapshot(dir).ok().flatten());
    if let Some(snap) = &mut cached {
        snap.normalize_and_prune_quota(snap.updated_at, now_unix_secs);
    }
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

    let finish_live = |cached: Option<QuotaSnapshot>, incoming: QuotaSnapshot| -> HubQuotaResult {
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
        HubQuotaResult {
            snapshot: merged,
            from_cache: false,
            live_probe_attempted: true,
            probe_error: None,
        }
    };

    let endpoints = discover_hub_endpoints(daemon_dirs);
    let mut last_err: Option<String> = None;

    for endpoint in &endpoints {
        match probe_hub_endpoint(endpoint, now_unix_secs) {
            Ok(incoming) => return Some(finish_live(cached, incoming)),
            Err(e) => last_err = Some(e.to_string()),
        }
    }

    let mut attempted = !endpoints.is_empty();
    match usage_fallback {
        AgyUsageFallback::Enabled {
            path_env: Some(paths),
        } => {
            attempted = true;
            match run_agy_usage(paths) {
                Ok(incoming) => return Some(finish_live(cached, incoming)),
                Err(err) => last_err = Some(err),
            }
        }
        AgyUsageFallback::SkippedNonConsumer(env_var) => {
            last_err = Some(format!("skipped agy usage ({env_var} active)"));
        }
        AgyUsageFallback::Disabled | AgyUsageFallback::Enabled { path_env: None } => {}
    }

    let probe_error = last_err.or_else(|| {
        endpoints
            .is_empty()
            .then(|| "no active Hub daemon found".into())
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
    use serde_json::{json, Value};
    use std::io::Cursor;

    fn hub_bkt(id: &str, win: Option<&str>, frac: Option<f64>, reset: &str) -> Value {
        let mut o = serde_json::Map::from_iter([
            ("bucketId".into(), json!(id)),
            ("resetTime".into(), json!(reset)),
        ]);
        if let Some(w) = win {
            o.insert("window".into(), json!(w));
        }
        if let Some(f) = frac {
            o.insert("remainingFraction".into(), json!(f));
        }
        Value::Object(o)
    }

    fn model_cfg(label: &str, id: &str, frac: f64, reset: &str) -> Value {
        json!({ "label": label, "modelId": id, "quotaInfo": { "remainingFraction": frac, "resetTime": reset } })
    }

    fn alias_cfg(label: &str, model: &str, frac: f64, reset: Option<&str>) -> Value {
        let qi = reset.map_or_else(
            || json!({ "remainingFraction": frac }),
            |r| json!({ "remainingFraction": frac, "resetTime": r }),
        );
        json!({ "label": label, "modelOrAlias": { "model": model }, "quotaInfo": qi })
    }

    fn status_with(tier: &Value, models: &[Value]) -> Value {
        json!({ "userStatus": { "userTier": tier, "cascadeModelConfigData": { "clientModelConfigs": models } } })
    }

    fn assert_frac(snap: &QuotaSnapshot, key: &str, expected: f64) {
        assert_eq!(snap.quota[key].remaining_fraction, Some(expected), "{key}");
    }

    fn assert_amt(snap: &QuotaSnapshot, key: &str, expected: i64) {
        assert_eq!(snap.quota[key].remaining_amount, Some(expected), "{key}");
    }

    #[test]
    fn parses_ultra_5x_and_20x_tiers_google_one_ai_credits_and_multi_pools() {
        let now = 1_795_000_000u64;
        let summary = json!({
            "groups": [
                {
                    "displayName": "Gemini Models",
                    "description": "Shared Gemini quota",
                    "buckets": [
                        hub_bkt("gemini-5h", None, Some(0.65), "2026-11-18T14:00:00Z"),
                        hub_bkt("gemini-weekly", None, None, "2026-11-24T12:00:00Z"),
                    ]
                },
                {
                    "displayName": "Claude & GPT",
                    "description": "Third party models separate from Gemini",
                    "buckets": [hub_bkt("3p-5h", None, Some(0.40), "2026-11-18T13:00:00Z")]
                }
            ]
        });
        let status_20x = json!({
            "userStatus": {
                "email": "ultra@example.com",
                "userTier": {
                    "id": "g1-ultra-tier", "name": "Google AI Ultra", "description": "20x quota",
                    "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "creditAmount": "1250"}]
                },
                "planStatus": { "planInfo": { "planName": "Pro" } }
            }
        });

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status_20x), now);
        assert_eq!(snap.plan_tier.as_deref(), Some("Ultra"));
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("20x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 20x"));
        assert_eq!(snap.ai_credits, Some(1250));
        assert_eq!(snap.email.as_deref(), Some("ultra@example.com"));
        assert_frac(&snap, "gemini-5h", 0.65);
        // Proto3 omitted 0% remainingFraction with future reset -> 0.0.
        assert_frac(&snap, "gemini-weekly", 0.0);
        assert_frac(&snap, "3p-5h", 0.40);
        assert_amt(&snap, "google_one_ai", 1250);

        let status_5x = json!({
            "userStatus": {
                "userTier": { "id": "g1-ultra-lite-tier", "name": "Google AI Ultra", "description": "5x quota" },
                "planStatus": { "planInfo": { "planName": "Pro" } }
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
        let summary = json!({
            "groups": [{ "displayName": "Gemini Models", "buckets": [hub_bkt("gemini-5h", None, Some(0.90), "2026-11-18T14:00:00Z")] }]
        });
        let status = status_with(
            &json!({ "id": "g1-pro-tier", "name": "Google AI Pro" }),
            &[
                model_cfg(
                    "Gemini 4 Flash",
                    "gemini-4-flash",
                    0.90,
                    "2026-11-18T14:00:00Z",
                ),
                model_cfg(
                    "Gemini 4 Argon",
                    "gemini-4-argon",
                    0.55,
                    "2026-11-24T12:00:00Z",
                ),
                model_cfg(
                    "Gemini 4 Carbon",
                    "gemini-4-carbon",
                    0.25,
                    "2026-11-24T12:00:00Z",
                ),
            ],
        );

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status), now);
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_frac(&snap, "gemini-5h", 0.90);
        assert_frac(&snap, "gemini-argon-weekly", 0.55);
        assert_frac(&snap, "gemini-carbon-weekly", 0.25);
    }

    #[test]
    fn parses_dynamic_pool_codenames_windows_and_arbitrary_multipliers() {
        let now = 1_795_000_000u64;
        let neon_group = json!({
            "displayName": "Gemini 4 Neon",
            "buckets": [hub_bkt("gemini-neon-1h", Some("1h"), Some(0.72), "2026-11-18T13:30:00Z")]
        });
        let summary = json!({
            "groups": [
                neon_group,
                { "displayName": "Gemini Daily", "buckets": [hub_bkt("gemini-1d", Some("daily"), Some(0.85), "2026-11-19T12:00:00Z")] }
            ]
        });
        let status_10x = status_with(
            &json!({ "id": "g1-ultra-10x-tier", "name": "Google AI Ultra", "description": "10x quota" }),
            &[
                model_cfg(
                    "Gemini 4 Flash",
                    "gemini-4-flash",
                    0.85,
                    "2026-11-19T12:00:00Z",
                ),
                model_cfg(
                    "Gemini 4 Hydrogen",
                    "gemini-4-hydrogen",
                    0.85,
                    "2026-11-19T12:00:00Z",
                ),
                model_cfg(
                    "Gemini 4 Krypton",
                    "gemini-4-krypton",
                    0.30,
                    "2026-11-24T12:00:00Z",
                ),
            ],
        );

        let snap = parse_hub_quota_responses(Some(&summary), Some(&status_10x), now);
        assert_eq!(snap.ultra_tier_label.as_deref(), Some("10x"));
        assert_eq!(snap.display_plan_tier().as_deref(), Some("Ultra 10x"));
        assert_frac(&snap, "gemini-neon-1h", 0.72);
        assert_frac(&snap, "gemini-1d", 0.85);
        // Hydrogen matches base Gemini 1d quota so it deduplicates; Krypton is distinct and added.
        assert!(!snap.quota.contains_key("gemini-hydrogen-weekly"));
        assert_frac(&snap, "gemini-krypton-weekly", 0.30);

        // Qualified summary bucket alone still infers base `gemini-*` and distinct `krypton`.
        let qonly = json!({ "groups": [neon_group] });
        let snap_q = parse_hub_quota_responses(Some(&qonly), Some(&status_10x), now);
        assert_frac(&snap_q, "gemini-weekly", 0.85);
        assert_frac(&snap_q, "gemini-krypton-weekly", 0.30);
    }

    #[test]
    fn http_response_parser_decodes_content_length_chunked_and_enforces_cap() {
        let cl = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"ok\":true}  ";
        assert_eq!(
            read_http_response(Cursor::new(&cl[..]), 1024).unwrap(),
            (200, b"{\"ok\":true}  ".to_vec())
        );

        let ch = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n{\"ok\"\r\n6\r\n:true}\r\n0\r\n\r\n";
        assert_eq!(
            read_http_response(Cursor::new(&ch[..]), 1024).unwrap(),
            (200, b"{\"ok\":true}".to_vec())
        );

        let big = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n";
        assert_eq!(
            read_http_response(Cursor::new(&big[..]), 32)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn discover_hub_endpoints_filters_dead_pids_invalid_tokens_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("daemon");
        fs::create_dir_all(&d).unwrap();

        fs::write(
            d.join("hub_live.json"),
            r#"{"pid":1234,"httpPort":41001,"csrfToken":"tok-good"}"#,
        )
        .unwrap();
        fs::write(
            d.join("hub_dead.json"),
            r#"{"pid":9999,"httpPort":41002,"csrfToken":"tok-dead"}"#,
        )
        .unwrap();
        fs::write(
            d.join("hub_inject.json"),
            "{\"pid\":1234,\"httpPort\":41003,\"csrfToken\":\"bad\\r\\ntoken\"}",
        )
        .unwrap();
        fs::write(
            d.join("other.json"),
            r#"{"pid":1234,"httpPort":41004,"csrfToken":"ignored"}"#,
        )
        .unwrap();

        let eps = discover_hub_endpoints_with(&[d], |pid| pid == 1234);
        assert_eq!(eps.len(), 1);
        assert_eq!(
            (eps[0].http_port, eps[0].csrf_token.as_str()),
            (41001, "tok-good")
        );
        let dbg = format!("{:?}", eps[0]);
        assert!(dbg.contains("<redacted>") && !dbg.contains("tok-good"));
    }

    #[cfg(unix)]
    #[test]
    fn discover_hub_endpoints_rejects_symlinked_hub_files_and_dirs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("daemon");
        fs::create_dir_all(&d).unwrap();
        let ext = dir.path().join("external_hub.json");
        fs::write(
            &ext,
            r#"{"pid":1234,"httpPort":41099,"csrfToken":"tok-sym"}"#,
        )
        .unwrap();
        symlink(&ext, d.join("hub_sym.json")).unwrap();
        assert_eq!(
            discover_hub_endpoints_with(std::slice::from_ref(&d), |_| true),
            Vec::new()
        );

        let sym_d = dir.path().join("sym_daemon");
        fs::write(
            d.join("hub_real.json"),
            r#"{"pid":1234,"httpPort":41098,"csrfToken":"tok-real"}"#,
        )
        .unwrap();
        symlink(&d, &sym_d).unwrap();
        assert_eq!(discover_hub_endpoints_with(&[sym_d], |_| true), Vec::new());
    }

    #[test]
    fn fallback_model_pools_ignore_placeholder_enum_noise_extra_and_default_untouched_to_5h() {
        let now = 1_795_000_000u64;
        let status = status_with(
            &json!({ "id": "g1-pro-tier", "name": "Google AI Pro" }),
            &[
                alias_cfg(
                    "Gemini 2.5 Flash",
                    "MODEL_GOOGLE_GEMINI_2_5_FLASH",
                    1.0,
                    None,
                ),
                alias_cfg(
                    "Gemini 4 Carbon (Extra High)",
                    "MODEL_PLACEHOLDER_M18",
                    0.45,
                    Some("2026-11-24T12:00:00Z"),
                ),
                alias_cfg(
                    "Claude Opus 4.6 (Thinking)",
                    "MODEL_PLACEHOLDER_M26",
                    1.0,
                    None,
                ),
            ],
        );

        let snap = parse_hub_quota_responses(None, Some(&status), now);
        assert_frac(&snap, "gemini-5h", 1.0);
        assert_frac(&snap, "gemini-carbon-weekly", 0.45);
        assert_frac(&snap, "3p-5h", 1.0);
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
    fn agy_usage_replaces_stale_balances_and_preserves_counted_buckets() {
        let now = 1_795_000_000;
        let mut usage = json!({
            "status": "SUCCESS",
            "command": { "name": "usage", "data": { "groups": [{
                "name": "Gemini Models",
                "buckets": [
                    {"id": "gemini-5h", "remaining_fraction": 0.4, "reset_time": "2026-11-18T14:00:00Z"},
                    {"id": "gemini-weekly", "remaining_amount": 0}
                ]
            }]}}
        });
        let mut cached = parse_agy_usage_json(&usage, now - 60).unwrap();
        usage["command"]["data"]["groups"][0]["buckets"][0]
            .as_object_mut()
            .unwrap()
            .remove("remaining_fraction");
        let update = parse_agy_usage_json(&usage, now).unwrap();
        cached.merge_quota_observation(update, now);
        let summary = crate::agy::quota::view::summarize_quota_snapshot(&cached, now);
        assert!(summary.pools[0].short_window.is_none());
        assert_amt(&cached, "gemini-weekly", 0);
        assert_eq!(cached.history["gemini-5h"].samples.len(), 1);
    }

    #[test]
    fn parses_agy_usage_json_and_merges_without_clobbering_cached_account_metadata() {
        let now = 1_796_580_000u64;
        let ub = |id, name, win, frac: Value, reset| json!({ "id": id, "name": name, "window": win, "remaining_fraction": frac, "reset_time": reset });
        let usage_json = json!({
            "conversation_id": "", "status": "SUCCESS",
            "command": { "name": "usage", "data": { "groups": [
                {
                    "name": "Gemini Models",
                    "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon",
                    "buckets": [
                        ub("gemini-weekly", "Weekly Limit Remaining", "weekly", json!(0.83), "2026-12-12T21:53:03Z"),
                        ub("gemini-5h", "Five Hour Limit Remaining", "5h", json!(0.90), "2026-12-06T22:53:03Z"),
                    ]
                },
                {
                    "name": "Claude and GPT models",
                    "description": "Models within this group: Claude Opus 5.5",
                    "buckets": [
                        ub("3p-weekly", "Weekly Limit Remaining", "weekly", json!(0.66), "2026-12-08T03:35:29Z"),
                        ub("3p-5h", "Five Hour Limit Remaining", "5h", json!(1), "1970-01-01T00:00:00Z"),
                    ]
                }
            ]}}
        });

        let parsed = parse_agy_usage_json(&usage_json, now).expect("valid agy usage JSON");
        assert_eq!(parsed.source, QuotaSource::AgyCli);
        assert_frac(&parsed, "gemini-5h", 0.90);
        assert_frac(&parsed, "gemini-weekly", 0.83);
        assert_frac(&parsed, "3p-weekly", 0.66);
        assert_frac(&parsed, "3p-5h", 1.0);
        assert_eq!(
            parsed.quota["3p-5h"].reset_time, None,
            "epoch sentinel normalizes to None"
        );

        let failed = json!({ "status": "ERROR", "command": { "data": { "groups": [] } } });
        assert!(parse_agy_usage_json(&failed, now).is_none());

        // Seed cached HubRpc snapshot; AgyCli merge preserves account metadata.
        let cache = tempfile::tempdir().unwrap();
        let seeded = QuotaSnapshot {
            updated_at: now - 300,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".into()),
            ultra_tier_label: Some("20x".into()),
            email: Some("dev@example.com".into()),
            ai_credits: Some(1200),
            quota: BTreeMap::from([(
                "google_one_ai".into(),
                QuotaBucket {
                    remaining_amount: Some(1200),
                    ..Default::default()
                },
            )]),
            history: BTreeMap::new(),
        };
        save_quota_snapshot(cache.path(), &seeded).unwrap();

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
        .unwrap();
        assert!(!res.from_cache && res.live_probe_attempted);
        assert_eq!(res.snapshot.source, QuotaSource::AgyCli);
        assert_eq!(
            res.snapshot.display_plan_tier().as_deref(),
            Some("Ultra 20x")
        );
        assert_eq!(res.snapshot.email.as_deref(), Some("dev@example.com"));
        assert_eq!(res.snapshot.ai_credits, Some(1200));
        assert_frac(&res.snapshot, "gemini-5h", 0.90);

        // SkippedNonConsumer must not invoke the probe and falls back to cache with diagnostic message.
        let skipped = fetch_or_load_quota_snapshot_with_probe(
            &[],
            Some(cache.path()),
            now + HUB_RPC_FRESH_TTL_SECS + 5,
            false,
            agy_usage_fallback_for(Some("AGY_ADC_AUTH"), None),
            |_| panic!("probe must not execute under SkippedNonConsumer"),
        )
        .unwrap();
        assert!(skipped.from_cache);
        assert!(skipped
            .probe_error
            .as_deref()
            .is_some_and(|e| e.contains("AGY_ADC_AUTH")));
    }

    #[test]
    fn parses_org_prepaid_available_credits_without_breaking_google_one_ai() {
        let now = 1_795_000_000u64;
        let status_both = json!({
            "userStatus": { "userTier": {
                "id": "g1-ultra-tier", "name": "Google AI Ultra",
                "availableCredits": [
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "800"},
                    {"creditType": "ORG_PREPAID_CREDITS", "creditAmount": "45"}
                ]
            }}
        });
        let snap_both = parse_hub_quota_responses(None, Some(&status_both), now);
        assert_eq!(snap_both.ai_credits, Some(800));
        assert_amt(&snap_both, "google_one_ai", 800);
        assert_amt(&snap_both, "org_prepaid_credits", 45);

        let status_org = json!({
            "userStatus": { "userTier": {
                "id": "enterprise-tier", "name": "Enterprise",
                "availableCredits": [{"creditType": "ORGANIZATION_PREPAID_AI", "creditAmount": "0"}]
            }}
        });
        let snap_org = parse_hub_quota_responses(None, Some(&status_org), now);
        assert_eq!(snap_org.ai_credits, None);
        let summary = crate::agy::quota::view::summarize_quota_snapshot(&snap_org, now);
        assert_eq!(summary.credits.len(), 1);
        assert_eq!(summary.credits[0].remaining_amount, 0);
        assert_eq!(
            summary.credits[0].severity,
            crate::agy::quota::CreditSeverity::Critical
        );
    }

    #[cfg(unix)]
    #[test]
    fn probe_agy_usage_cli_handles_success_and_api_key_exit_code_2() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let write_bin = |sub: &str, body: &str| {
            let bin = dir.path().join(sub);
            fs::create_dir_all(&bin).unwrap();
            let script = bin.join("agy");
            fs::write(&script, body).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
            bin
        };

        let ok_bin = write_bin(
            "bin_ok",
            "#!/bin/sh\nprintf '%s' '{\"status\":\"SUCCESS\",\"command\":{\"name\":\"usage\",\"data\":{\"groups\":[{\"name\":\"Gemini Models\",\"buckets\":[{\"id\":\"gemini-5h\",\"window\":\"5h\",\"remaining_fraction\":0.75,\"reset_time\":\"2026-12-06T22:53:03Z\"}]}]}}}'\n",
        );
        let now = 1_796_580_000u64;
        let snap = probe_agy_usage_cli(ok_bin.as_os_str(), now).unwrap();
        assert_eq!(snap.source, QuotaSource::AgyCli);
        assert_frac(&snap, "gemini-5h", 0.75);

        let err_bin = write_bin("bin_err", "#!/bin/sh\nexit 2\n");
        let err = probe_agy_usage_cli(err_bin.as_os_str(), now).unwrap_err();
        assert!(err.contains("exit 2"), "got: {err}");
    }

    #[test]
    fn discovers_and_inspects_shared_cli_server_files() {
        let dir = tempfile::tempdir().unwrap();
        let (stale, live) = (dir.path().join("stale"), dir.path().join("live"));
        let write = |d: &Path, json: &str| {
            fs::create_dir_all(d).unwrap();
            fs::write(d.join(CLI_SERVER_DISCOVERY_FILE), json).unwrap();
        };
        write(
            &stale,
            r#"{"pid":999999,"port":39900,"csrfToken":"s","version":"1.5.29","mode":"local"}"#,
        );
        write(
            &live,
            r#"{"pid":4242,"port":39923,"csrfToken":"l","version":"1.6.0","mode":"local"}"#,
        );

        let alive = |pid: u32| pid == 4242;
        let eps = discover_hub_endpoints_with(&[stale.clone(), live.clone()], alive);
        assert_eq!(eps.len(), 1);
        assert_eq!(
            (eps[0].pid, eps[0].http_port, eps[0].csrf_token.as_str()),
            (4242, 39923, "l")
        );
        let running = CliServerState::Running {
            pid: 4242,
            port: 39923,
            version: Some("1.6.0".into()),
            mode: Some("local".into()),
        };
        assert_eq!(
            inspect_cli_server(&[stale.clone(), live], alive),
            Some(running)
        );
        assert_eq!(
            inspect_cli_server(&[stale], alive),
            Some(CliServerState::Stale(999_999))
        );
        assert_eq!(
            inspect_cli_server(&[dir.path().join("absent")], alive),
            None
        );
    }
}
