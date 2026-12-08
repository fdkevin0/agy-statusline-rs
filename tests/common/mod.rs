#![allow(
    dead_code,
    reason = "shared test helpers; not every integration test binary uses all items"
)]
//! Shared test fixtures, SQLite/protobuf builders, and isolated CLI/PTY runners.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use agy_statusline::config::layout::{save_layout_config, LayoutConfig};
use prost::Message;
use rusqlite::Connection;
use serde::de::DeserializeOwned;

pub(crate) const BIN: &str = env!("CARGO_BIN_EXE_agy-statusline");

pub(crate) use agy_statusline::unix_now_secs;

/// Seeds a fresh empty `models_dev_pricing.json` under `cache_dir/agy-statusline` when absent
/// so offline CLI tests never trigger detached background `pricing sync` child processes while
/// preserving existing fixtures.
pub(crate) fn seed_offline_cache_stamps_if_missing(cache_dir: &Path) {
    let app_cache = cache_dir.join("agy-statusline");
    fs::create_dir_all(&app_cache).unwrap();
    let now_secs = unix_now_secs();
    let payload = format!("{{\"fetched_at\":{now_secs},\"models\":{{}}}}");
    let _ = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(app_cache.join("models_dev_pricing.json"))
        .and_then(|mut f| f.write_all(payload.as_bytes()));
}

/// Returns a `Command` for `program` isolated inside `dir` with a cleared environment,
/// `XDG_CONFIG_HOME = dir/config`, `XDG_CACHE_HOME = dir/cache`,
/// `ANTIGRAVITY_CLI_HOME = dir/.gemini/antigravity-cli`, `TZ = UTC`,
/// and an offline pricing cache pre-seeded if missing.
pub(crate) fn isolated_cmd(program: impl AsRef<Path>, dir: &Path) -> Command {
    let xdg_cache = dir.join("cache");
    seed_offline_cache_stamps_if_missing(&xdg_cache);

    let mut cmd = Command::new(program.as_ref());
    cmd.current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_CACHE_HOME", xdg_cache)
        .env("ANTIGRAVITY_CLI_HOME", dir.join(".gemini/antigravity-cli"))
        .env("TZ", "UTC");
    cmd
}

/// Returns an isolated `Command` for the compiled `agy-statusline` binary inside `dir`.
pub(crate) fn isolated_agy_cmd(dir: &Path) -> Command {
    isolated_cmd(BIN, dir)
}

/// Asserts that `output` succeeded and returns UTF-8 stdout.
pub(crate) fn assert_stdout(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Runs `agy-statusline` in `dir` with `NO_COLOR=1`, asserts success, and returns stdout.
pub(crate) fn run_agy(dir: &Path, args: &[&str]) -> String {
    assert_stdout(
        isolated_agy_cmd(dir)
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap(),
    )
}

/// Runs `agy-statusline` in `dir` with `NO_COLOR=1`, asserts failure, and returns stderr.
pub(crate) fn run_agy_err(dir: &Path, args: &[&str]) -> String {
    let output = isolated_agy_cmd(dir)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "expected non-zero exit: {output:?}"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs `agy-statusline` in `dir`, asserts success, and deserializes stdout JSON.
pub(crate) fn run_agy_json<T: DeserializeOwned>(dir: &Path, args: &[&str]) -> T {
    let out = assert_stdout(isolated_agy_cmd(dir).args(args).output().unwrap());
    serde_json::from_str(&out).unwrap()
}

/// Runs `agy-statusline` with `NO_COLOR=1` and `payload` piped to stdin, returning stdout.
pub(crate) fn run_statusline_stdin(dir: &Path, args: &[&str], payload: &str) -> String {
    let mut child = isolated_agy_cmd(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    assert_stdout(child.wait_with_output().unwrap())
}

/// Runs a shell command inside a Linux PTY via `/usr/bin/script`, invoking `on_ready` after the
/// first terminal output byte, then sending `keys` and returning captured output.
#[cfg(target_os = "linux")]
pub(crate) fn run_pty_shell(
    dir: &Path,
    cmd_str: &str,
    envs: &[(&str, &std::ffi::OsStr)],
    keys: &[u8],
    on_ready: impl FnOnce(),
) -> String {
    use std::io::Read;

    let mut cmd = isolated_cmd("/usr/bin/script", dir);
    cmd.env("NO_COLOR", "1")
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("SHELL", "/bin/sh");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut tui = cmd
        .args(["-qec", cmd_str, "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    tui.stdout.as_mut().unwrap().read_exact(&mut [0]).unwrap();
    on_ready();
    tui.stdin.as_mut().unwrap().write_all(keys).unwrap();
    let output = tui.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Runs `agy-statusline` inside a 36x120 Linux PTY, sends `keys` once ready, and returns output.
#[cfg(target_os = "linux")]
pub(crate) fn run_pty(dir: &Path, args: &[&str], keys: &[u8]) -> String {
    let cmd_str = format!("stty rows 36 cols 120 && exec '{BIN}' {}", args.join(" "));
    run_pty_shell(dir, &cmd_str, &[], keys, || {})
}

/// Persists a `LayoutConfig` to the isolated `config/agy-statusline/config.json` path under `home`.
pub(crate) fn save_test_config(home: &Path, cfg: &LayoutConfig) {
    save_layout_config(&home.join("config/agy-statusline/config.json"), cfg).unwrap();
}

/// Seeds `models_dev_pricing.json` under `home/cache/agy-statusline` with a single model input rate.
pub(crate) fn seed_pricing_rate(home: &Path, model: &str, input_per_mtok: f64) {
    let path = home.join("cache/agy-statusline/models_dev_pricing.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let payload = serde_json::json!({
        "fetched_at": unix_now_secs(),
        "models": { model: { "input_per_mtok": input_per_mtok, "output_per_mtok": 0.0 } }
    });
    fs::write(path, payload.to_string()).unwrap();
}

/// Seeds `model-alpha` at `$1.00 / Mtok` input in the isolated pricing cache.
pub(crate) fn seed_alpha_rate(home: &Path) {
    seed_pricing_rate(home, "model-alpha", 1.0);
}

/// Seeds `conversation_summaries.db` under `cli_root` with `(conversation_id, title, parent_id, agent_name)` rows.
pub(crate) fn seed_summaries_db(cli_root: &Path, rows: &[(&str, &str, &str, &str)]) {
    fs::create_dir_all(cli_root).unwrap();
    let conn = Connection::open(cli_root.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            agent_name TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0
        );",
    )
    .unwrap();
    for &(id, title, parent, agent) in rows {
        conn.execute(
            "INSERT OR REPLACE INTO conversation_summaries (conversation_id, title, parent_conversation_id, agent_name) VALUES (?1, ?2, ?3, ?4)",
            [id, title, parent, agent],
        )
        .unwrap();
    }
}

/// Fluent builder for creating and mutating `<cli_root>/conversations/<uuid>.db` SQLite fixtures.
#[derive(Debug)]
pub(crate) struct ConvDbBuilder {
    conn: Connection,
}

impl ConvDbBuilder {
    pub(crate) fn open(cli_root: &Path, uuid: &str) -> Self {
        let db_path = cli_root.join("conversations").join(format!("{uuid}.db"));
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB, step_payload BLOB);
             CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        Self { conn }
    }

    pub(crate) fn wal(&mut self) -> &mut Self {
        self.conn
            .execute_batch("PRAGMA journal_mode = WAL;")
            .unwrap();
        self
    }

    pub(crate) fn step_type_index(&mut self) -> &mut Self {
        self.conn
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_steps_step_type ON steps(step_type, idx);",
            )
            .unwrap();
        self
    }

    pub(crate) fn step(
        &mut self,
        idx: i64,
        step_type: i64,
        meta: Option<&[u8]>,
        payload: Option<&[u8]>,
    ) -> &mut Self {
        self.conn
            .execute(
                "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![idx, step_type, meta, payload],
            )
            .unwrap();
        self
    }

    pub(crate) fn step_ts(&mut self, idx: i64, secs: u64) -> &mut Self {
        let blob = build_step_meta_blob(secs);
        self.step(idx, 1, Some(&blob), None)
    }

    pub(crate) fn gen(&mut self, idx: i64, spec: TestGenSpec<'_>) -> &mut Self {
        self.conn
            .execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
                rusqlite::params![idx, build_gen_blob(spec)],
            )
            .unwrap();
        self
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

#[derive(Clone, PartialEq, Message)]
struct GenMetadataBlob {
    #[prost(message, optional, tag = "1")]
    chat_model: Option<ChatModelMetadata>,
    #[prost(uint64, repeated, tag = "2")]
    step_indices: Vec<u64>,
}

#[derive(Clone, PartialEq, Message)]
struct RetryAttempt {
    #[prost(string, optional, tag = "3")]
    error: Option<String>,
    #[prost(uint32, tag = "5")]
    reason_code: u32,
    #[prost(message, optional, tag = "7")]
    retry_delay: Option<ProtoDuration>,
}

#[derive(Clone, PartialEq, Message)]
struct ProtoMapEntry {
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
    #[prost(string, tag = "19")]
    response_model: String,
    #[prost(message, repeated, tag = "20")]
    extra_meta: Vec<ProtoMapEntry>,
    #[prost(string, tag = "21")]
    model_display_name: String,
}

#[derive(Clone, PartialEq, Message)]
#[expect(clippy::struct_field_names, reason = "mirrors protobuf field names")]
struct ModelUsage {
    #[prost(uint64, tag = "2")]
    input_tokens: u64,
    #[prost(uint64, tag = "3")]
    output_tokens: u64,
    #[prost(uint64, tag = "5")]
    cache_read_tokens: u64,
    #[prost(uint64, tag = "9")]
    thinking_tokens: u64,
    #[prost(uint64, tag = "10")]
    response_output_tokens: u64,
}

#[derive(Clone, PartialEq, Message)]
struct ChatStartMetadata {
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

#[derive(Clone, PartialEq, Message)]
struct ProtoTimestamp {
    #[prost(int64, tag = "1")]
    seconds: i64,
}

#[derive(Clone, PartialEq, Message)]
struct StepToolCall {
    #[prost(string, optional, tag = "2")]
    name: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
struct SourceTrajectoryStepInfo {
    #[prost(string, optional, tag = "4")]
    cascade_id: Option<String>,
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
    #[prost(message, optional, tag = "20")]
    source_trajectory_step_info: Option<SourceTrajectoryStepInfo>,
}

pub(crate) fn build_step_meta_with_origin(secs: u64, origin_cid: Option<&str>) -> Vec<u8> {
    StepMetadataBlob {
        created_at: Some(ProtoTimestamp {
            seconds: secs as i64,
        }),
        tool_call: None,
        source_trajectory_step_info: origin_cid.map(|cid| SourceTrajectoryStepInfo {
            cascade_id: Some(cid.to_owned()),
        }),
    }
    .encode_to_vec()
}

pub(crate) fn build_step_meta_blob(secs: u64) -> Vec<u8> {
    build_step_meta_with_origin(secs, None)
}

pub(crate) fn build_step_tool_call_meta_blob(tool_name: &str) -> Vec<u8> {
    StepMetadataBlob {
        created_at: None,
        tool_call: Some(StepToolCall {
            name: Some(tool_name.to_owned()),
        }),
        source_trajectory_step_info: None,
    }
    .encode_to_vec()
}

pub(crate) fn build_step_system_payload_blob(text: &str) -> Vec<u8> {
    StepPayloadBlob {
        system_message: Some(StepSystemMessage {
            text: Some(text.to_owned()),
        }),
    }
    .encode_to_vec()
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TestRetrySpec<'a> {
    pub error: Option<&'a str>,
    pub reason_code: u32,
    pub delay_ms: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TestGenSpec<'a> {
    pub step_idx: u64,
    pub model_enum: u64,
    pub resp_model: &'a str,
    pub disp_name: &'a str,
    pub origin_cascade_id: Option<&'a str>,
    pub model_cost: Option<f32>,
    pub input_tok: u64,
    pub cache_read_tok: u64,
    pub output_tok: u64,
    pub thinking_tok: u64,
    pub resp_out_tok: u64,
    pub max_context_tokens: i64,
    pub estimated_context_tokens: i64,
    pub dur_secs: u64,
    pub ttft_ms: u64,
    pub retries: &'a [TestRetrySpec<'a>],
}

pub(crate) fn build_gen_blob(spec: TestGenSpec<'_>) -> Vec<u8> {
    let retries = spec
        .retries
        .iter()
        .map(|r| RetryAttempt {
            error: r.error.map(str::to_owned),
            reason_code: r.reason_code,
            retry_delay: (r.delay_ms > 0).then_some(ProtoDuration {
                seconds: (r.delay_ms / 1_000) as i64,
                nanos: ((r.delay_ms % 1_000) * 1_000_000) as i64,
            }),
        })
        .collect();
    let extra_meta = spec
        .origin_cascade_id
        .map(|cid| ProtoMapEntry {
            key: "cascade_id".to_owned(),
            value: cid.to_owned(),
        })
        .into_iter()
        .collect();
    GenMetadataBlob {
        chat_model: Some(ChatModelMetadata {
            model: spec.model_enum,
            usage: Some(ModelUsage {
                input_tokens: spec.input_tok,
                output_tokens: spec.output_tok,
                cache_read_tokens: spec.cache_read_tok,
                thinking_tokens: spec.thinking_tok,
                response_output_tokens: spec.resp_out_tok,
            }),
            model_cost: spec.model_cost,
            chat_start_metadata: Some(ChatStartMetadata {
                context_window_metadata: Some(ContextWindowMetadata {
                    estimated_tokens_used: spec.estimated_context_tokens,
                    max_context_tokens: spec.max_context_tokens,
                }),
            }),
            time_to_first_token: Some(ProtoDuration {
                seconds: (spec.ttft_ms / 1_000) as i64,
                nanos: ((spec.ttft_ms % 1_000) * 1_000_000) as i64,
            }),
            streaming_duration: Some(ProtoDuration {
                seconds: spec.dur_secs as i64,
                nanos: 0,
            }),
            retries,
            response_model: spec.resp_model.to_owned(),
            extra_meta,
            model_display_name: spec.disp_name.to_owned(),
        }),
        step_indices: vec![spec.step_idx],
    }
    .encode_to_vec()
}
