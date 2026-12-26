//! Tier 2 CLI binary boundary tests for statusline rendering across SQLite,
//! XDG config/pricing cache, wall-clock quota reset, and live Git CLI boundaries.

mod common;

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use agy_statusline::config::layout::{GlyphMode, LayoutConfig, SpeedMode, ThemeStyle, WidgetId};

use common::{
    assert_stdout, build_step_system_payload_blob, build_step_tool_call_meta_blob,
    isolated_agy_cmd, run_statusline_stdin, save_test_config, seed_alpha_rate, seed_summaries_db,
    ConvDbBuilder, TestGenSpec, TestRetrySpec,
};

fn isolated_git_path(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let git_bin = which::which("git").unwrap();
    #[cfg(unix)]
    {
        let bin_dir = root.join("git-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let link = bin_dir.join("git");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&git_bin, &link).unwrap();
        (link, bin_dir)
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        let bin_dir = git_bin.parent().unwrap().to_path_buf();
        (git_bin, bin_dir)
    }
}

fn run_git(git_bin: &Path, bin_dir: &Path, home: &Path, empty_gitconfig: &Path, args: &[&str]) {
    let out = Command::new(git_bin)
        .env_clear()
        .env("PATH", bin_dir)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", empty_gitconfig)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
}

fn cache_has_tmp_files(cache_dir: &Path) -> bool {
    fs::read_dir(cache_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(".tmp"))
}

// ---------------------------------------------------------------------------
// SQLite speed and thinking metrics alongside AGY context data
// ---------------------------------------------------------------------------

#[test]
fn tier2_binary_combines_sqlite_speed_and_thinking_with_agy_context() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join(".gemini/antigravity-cli");

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.rows = vec![vec![
        WidgetId::CtxBar,
        WidgetId::CtxTokens,
        WidgetId::Speed,
        WidgetId::Thinking,
    ]];
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.speed_mode = SpeedMode::Median;
    cfg.smart_hide = true;
    cfg.responsive = false;
    save_test_config(dir.path(), &cfg);

    let uuid = "01234567-89ab-cdef-0123-456789abcdef";
    let speed_spec = |output_tok| TestGenSpec {
        output_tok,
        dur_secs: 1,
        ..Default::default()
    };
    // 6 completed turns: sorted [20, 40, 50, 60, 80, 100] -> median = 55.0; turn 6 also carries 4.2K thinking tokens.
    ConvDbBuilder::open(&cli, uuid)
        .gen(1, speed_spec(20))
        .gen(2, speed_spec(40))
        .gen(3, speed_spec(50))
        .gen(4, speed_spec(60))
        .gen(5, speed_spec(80))
        .gen(
            6,
            TestGenSpec {
                output_tok: 4_300,
                thinking_tok: 4_200,
                dur_secs: 43,
                ..Default::default()
            },
        );

    let stdin_json = serde_json::json!({
        "conversation_id": uuid,
        "context_window": {
            "context_window_size": 1_000_000,
            "current_usage": { "input_tokens": 56_000, "cache_read_input_tokens": 200_000 },
            "used_percentage": 32.0, "remaining_percentage": 68.0,
            "total_input_tokens": 320_000, "total_output_tokens": 40_000
        },
        "terminal_width": 120
    })
    .to_string();
    let stdout = run_statusline_stdin(dir.path(), &[], &stdin_json);
    assert!(
        stdout.contains("ctx ██▒····· 32.0% (256K) · 360K tok"),
        "stdout: {stdout}"
    );
    assert!(stdout.contains("55 tok/s"), "stdout: {stdout}");
    assert!(stdout.contains("◆ think 4.2K"), "stdout: {stdout}");
}

// ---------------------------------------------------------------------------
// Quota wall-clock reset, XDG config loading, and subagent approvals
// ---------------------------------------------------------------------------

#[test]
fn cli_renders_quota_edge_cases_subagents_and_novel_models() {
    let dir = tempfile::tempdir().unwrap();

    // 1) `--preset full`: 1970 epoch normalizes to None (0.4% without timer); expired 2020 bucket suppressed.
    let preset_payload = serde_json::json!({
        "agent_state": "idle",
        "model": { "id": "gpt-oss-120b", "display_name": "GPT-OSS 120B" },
        "quota": {
            "gemini-5h": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 },
            "3p-5h": { "remaining_fraction": 0.004, "reset_time": "1970-01-01T00:00:00Z" },
            "3p-weekly": { "remaining_fraction": 0.42, "reset_time": "2020-01-01T00:00:00Z" }
        }
    })
    .to_string();
    let full_out = run_statusline_stdin(dir.path(), &["--preset", "full"], &preset_payload);
    let mut lines = full_out.lines();
    let row1 = lines.next().expect("preset full should render row 1");
    let row2 = lines.next().expect("preset full should render row 2");
    assert_eq!(lines.next(), None, "expected 2 lines: {full_out}");
    assert!(row1.contains("READY"), "{row1}");
    assert!(row1.contains("GPT-OSS 120B"), "{row1}");
    assert!(row2.contains("3p 5h 0.4%"), "{row2}");
    assert!(!row2.contains("3p 5h 0%"), "{row2}");
    assert!(!row2.contains("3p 7d"), "expired 3p-weekly leaked: {row2}");
    assert!(!full_out.contains('↻'), "unexpected timer: {full_out}");

    // 2) Sub-0.1% quota and Carbon weekly under an isolated Mono/ASCII config.
    let snap = dir.path().join("cache/agy-statusline/quota_snapshot.json");
    let _ = fs::remove_file(&snap);
    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.rows = vec![vec![
        WidgetId::State,
        WidgetId::Model,
        WidgetId::Subagents,
        WidgetId::Quota5h,
        WidgetId::QuotaWeekly,
    ]];
    save_test_config(dir.path(), &cfg);

    let carbon_payload = serde_json::json!({
        "agent_state": "working",
        "model": { "id": "m670", "display_name": "Gemini 4 Carbon" },
        "quota": {
            "gemini-5h": { "remaining_fraction": 0.0005, "reset_in_seconds": 1800 },
            "gemini-carbon-wtu-weekly": { "remaining_fraction": 0.32, "reset_time": "2099-01-01T00:00:00Z" }
        }
    })
    .to_string();
    let carbon_out = run_statusline_stdin(dir.path(), &[], &carbon_payload);
    assert!(carbon_out.contains("5h <0.1% r:30m"), "{carbon_out}");
    assert!(carbon_out.contains("carbon 32% r:"), "{carbon_out}");

    let _ = fs::remove_file(&snap);
    let waiting_payload = serde_json::json!({
        "agent_state": "idle",
        "tool_confirmation_pending": true,
        "model": { "id": "deepseek-r2", "display_name": "DeepSeek R2 (Turbo)", "effort": "turbo" },
        "subagents": [
            { "name": "worker-a", "status": "waiting" },
            { "name": "worker-b", "status": "completed" }
        ],
        "quota": {
            "gemini-5h": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 },
            "3p-disabled-5h": { "remaining_fraction": 0.01, "disabled": true },
            "3p-5h": { "remaining_amount": 450, "reset_in_seconds": -12 },
            "3p-weekly": { "remaining_fraction": 0.72, "reset_in_seconds": 172_800 }
        }
    })
    .to_string();
    assert_eq!(
        run_statusline_stdin(dir.path(), &[], &waiting_payload),
        "@ CONFIRM * DeepSeek R2 (Turbo) * sub 1 (worker-a) * 3p 5h 450 * 3p 7d 72% r:2d\n"
    );
}

// ---------------------------------------------------------------------------
// Cost estimation boundary: pricing cache, SQLite turns, descendant subagents
// ---------------------------------------------------------------------------

#[test]
fn cost_widget_labels_partial_and_unpriced_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli = home.join(".gemini/antigravity-cli");
    let uuid = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";

    seed_alpha_rate(home);
    let mut db = ConvDbBuilder::open(&cli, uuid);
    db.gen(
        1,
        TestGenSpec {
            step_idx: 1,
            model_enum: 1526,
            resp_model: "model-alpha",
            disp_name: "Model Alpha (Medium)",
            input_tok: 10_000,
            cache_read_tok: 20_000,
            output_tok: 200,
            thinking_tok: 120,
            dur_secs: 2,
            ttft_ms: 400,
            ..Default::default()
        },
    )
    .gen(
        2,
        TestGenSpec {
            step_idx: 2,
            model_enum: 1437,
            resp_model: "model-beta",
            disp_name: "Model Beta (High)",
            input_tok: 5_000,
            output_tok: 100,
            thinking_tok: 40,
            dur_secs: 1,
            ttft_ms: 800,
            ..Default::default()
        },
    );
    drop(db);

    let mut payload = serde_json::json!({
        "model": { "id": "model-alpha" },
        "context_window": { "current_usage": { "input_tokens": 1_000_000 } }
    });
    let no_conv_out = run_statusline_stdin(home, &["--full"], &payload.to_string());
    assert!(!no_conv_out.contains('$'), "{no_conv_out}");

    payload["conversation_id"] = uuid.into();
    let partial_out = run_statusline_stdin(home, &["--full"], &payload.to_string());
    assert!(partial_out.contains("~$0.01 (1 unpriced)"), "{partial_out}");

    let db = ConvDbBuilder::open(&cli, uuid);
    db.conn()
        .execute("DELETE FROM gen_metadata WHERE idx = 1", [])
        .unwrap();
    drop(db);

    let unpriced_out = run_statusline_stdin(home, &["--full"], &payload.to_string());
    assert!(!unpriced_out.contains('$'), "{unpriced_out}");
}

#[test]
fn cost_widget_attributes_descendant_subagent_dbs_from_conversation_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli = home.join(".gemini/antigravity-cli");
    let parent = "11111111-1111-4111-8111-111111111111";
    let child = "22222222-2222-4222-8222-222222222222";
    let grandchild = "33333333-3333-4333-8333-333333333333";

    seed_alpha_rate(home);
    let alpha_spec = |input_tok| TestGenSpec {
        step_idx: 1,
        model_enum: 1526,
        resp_model: "model-alpha",
        disp_name: "Model Alpha",
        input_tok,
        dur_secs: 1,
        ttft_ms: 200,
        ..Default::default()
    };
    ConvDbBuilder::open(&cli, parent).gen(1, alpha_spec(100_000));
    ConvDbBuilder::open(&cli, child).gen(1, alpha_spec(200_000));
    ConvDbBuilder::open(&cli, grandchild).gen(1, alpha_spec(150_000));

    let payload =
        serde_json::json!({ "conversation_id": parent, "terminal_width": 240 }).to_string();

    // Without conversation_summaries.db, only parent spend ($0.10) is shown.
    let parent_only = run_statusline_stdin(home, &["--full"], &payload);
    assert!(parent_only.contains("~$0.10"), "{parent_only}");
    assert!(!parent_only.contains("(sub "), "{parent_only}");

    // Link parent -> child -> grandchild in conversation_summaries.db.
    seed_summaries_db(
        &cli,
        &[(child, "", parent, ""), (grandchild, "", child, "")],
    );
    let with_subs = run_statusline_stdin(home, &["--full"], &payload);
    assert!(with_subs.contains("~$0.45 (sub $0.35)"), "{with_subs}");

    // Adding an unpriced turn in the grandchild renders combined sub + unpriced suffix.
    ConvDbBuilder::open(&cli, grandchild).gen(
        2,
        TestGenSpec {
            step_idx: 2,
            model_enum: 1437,
            resp_model: "model-beta",
            disp_name: "Model Beta",
            input_tok: 50_000,
            dur_secs: 1,
            ttft_ms: 200,
            ..Default::default()
        },
    );
    let partial = run_statusline_stdin(home, &["--full"], &payload);
    assert!(
        partial.contains("~$0.45 (sub $0.35, 1 unpriced)"),
        "{partial}"
    );
}

// ---------------------------------------------------------------------------
// Live Git CLI boundary
// ---------------------------------------------------------------------------

#[test]
fn live_git_cli_probe_extracts_branch_and_diff_stats() {
    let dir = tempfile::tempdir().unwrap();
    let (git_bin, git_path_dir) = isolated_git_path(dir.path());
    let empty_gitconfig = dir.path().join("empty.gitconfig");
    fs::write(&empty_gitconfig, "").unwrap();
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_str().unwrap();

    let git = |args: &[&str]| run_git(&git_bin, &git_path_dir, dir.path(), &empty_gitconfig, args);
    git(&["init", repo_str]);
    git(&["-C", repo_str, "checkout", "-b", "feat-live"]);
    fs::write(repo.join("notes.txt"), "line1\nline2\n").unwrap();
    git(&["-C", repo_str, "add", "notes.txt"]);
    git(&[
        "-C",
        repo_str,
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit",
        "-m",
        "init",
    ]);
    fs::write(repo.join("notes.txt"), "line1\nchanged\nadded_line\n").unwrap();

    let payload = serde_json::json!({
        "agent_state": "idle",
        "cwd": repo,
        "vcs": { "type": "git" }
    })
    .to_string();
    let mut child = isolated_agy_cmd(dir.path())
        .env("PATH", &git_path_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &empty_gitconfig)
        .env("NO_COLOR", "1")
        .args(["--preset", "minimal"])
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
    let rendered = assert_stdout(child.wait_with_output().unwrap());
    assert!(rendered.contains("feat-live* +2 -1"), "{rendered}");
}

#[test]
fn cli_statusline_persists_quota_snapshot_falls_back_on_empty_tick_and_shows_retry_anomaly() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli = home.join(".gemini/antigravity-cli");
    let uuid = "55555555-5555-4555-8555-555555555555";

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Ascii;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![vec![WidgetId::Speed, WidgetId::Quota5h]];
    save_test_config(home, &cfg);

    let retries = [TestRetrySpec {
        error: Some("HTTP 429 RESOURCE_EXHAUSTED"),
        reason_code: 1,
        delay_ms: 5_000,
    }];
    ConvDbBuilder::open(&cli, uuid).gen(
        1,
        TestGenSpec {
            step_idx: 1,
            output_tok: 120,
            dur_secs: 2,
            retries: &retries,
            ..Default::default()
        },
    );

    // Tick 1: stdin carries quota -> persists quota_snapshot.json and shows retry anomaly on speed.
    let active_payload = serde_json::json!({
        "conversation_id": uuid,
        "model": { "id": "gemini-4" },
        "quota": { "gemini-5h": { "remaining_fraction": 0.72, "reset_in_seconds": 7200 } }
    })
    .to_string();
    let out1 = run_statusline_stdin(home, &[], &active_payload);
    assert!(out1.contains("spd 60 tok/s ! 429"), "out1: {out1:?}");
    assert!(out1.contains("5h 72% r:2h"), "out1: {out1:?}");
    assert!(home
        .join("cache/agy-statusline/quota_snapshot.json")
        .is_file());

    // Tick 2: idle tick with empty quota -> falls back cleanly to cached quota_snapshot.json.
    let idle_payload = serde_json::json!({
        "conversation_id": uuid,
        "model": { "id": "gemini-4" },
        "quota": {}
    })
    .to_string();
    let out2 = run_statusline_stdin(home, &[], &idle_payload);
    assert!(out2.contains("5h 72%"), "out2: {out2:?}");
}

#[test]
fn tier2_orchestrator_tracks_live_roles_settings_fallback_and_quota_pool() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli = home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&cli).unwrap();
    // 1) BOM-prefixed settings.json works cleanly (#4) and dual-role config tracks live Planner vs Executor.
    fs::write(
        cli.join("settings.json"),
        format!(
            "\u{feff}{}",
            serde_json::json!({
                "model": "Orchestrator (Neon)",
                "orchestrator": {
                    "planner": "Gemini 4 Carbon (High)",
                    "executor": "Claude Sonnet 5.5 (Medium)"
                }
            })
        ),
    )
    .unwrap();

    let mut cfg = LayoutConfig::preset_minimal();
    cfg.theme = ThemeStyle::Mono;
    cfg.glyph_mode = GlyphMode::Unicode;
    cfg.no_color = true;
    cfg.responsive = false;
    cfg.rows = vec![vec![WidgetId::State, WidgetId::Model, WidgetId::Quota5h]];
    save_test_config(home, &cfg);

    let conv_id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    let mut db = ConvDbBuilder::open(&cli, conv_id);
    db.step(0, 14, None, None).gen(
        0,
        TestGenSpec {
            step_idx: 1,
            disp_name: "Gemini 4 Carbon (High)",
            resp_model: "gemini-4-carbon",
            ..Default::default()
        },
    );

    let orch_payload = |state: &str| {
        serde_json::json!({
            "agent_state": state,
            "conversation_id": conv_id,
            "model": { "id": "gemini-pro-orchestrator-neon", "display_name": "Orchestrator (Neon)" },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 },
                "gemini-carbon-5h": { "remaining_fraction": 0.42, "reset_in_seconds": 3600 },
                "3p-5h": { "remaining_fraction": 0.85, "reset_in_seconds": 3600 }
            }
        })
        .to_string()
    };
    let orch_idle_payload = orch_payload("idle");
    let orch_idle_out = run_statusline_stdin(home, &[], &orch_idle_payload);
    assert!(
        orch_idle_out.contains("Orch·P · Gemini 4 Carbon · high"),
        "{orch_idle_out:?}"
    );
    assert!(orch_idle_out.contains("carbon 5h 42%"), "{orch_idle_out:?}");

    // Transition DB to Executor (exit_plan_mode + Plan mode is off + Executor gen) and verify live switch!
    let exit_meta = build_step_tool_call_meta_blob("exit_plan_mode");
    let exec_sys = build_step_system_payload_blob("Plan mode is off. Execute.");
    db.step(2, 132, Some(&exit_meta), None)
        .step(3, 101, None, Some(&exec_sys))
        .gen(
            1,
            TestGenSpec {
                step_idx: 4,
                disp_name: "Claude Sonnet 5.5 (Medium)",
                resp_model: "claude-sonnet-5-5",
                ..Default::default()
            },
        );
    drop(db);

    let orch_exec_out = run_statusline_stdin(home, &[], &orch_payload("tool_use"));
    assert!(
        orch_exec_out.contains("Orch·E · Claude Sonnet 5.5 · medium"),
        "{orch_exec_out:?}"
    );
    assert!(orch_exec_out.contains("3p 5h 85%"), "{orch_exec_out:?}");

    // 2) Wrapper ID + concrete display_name overrides disk settings.
    let concrete_payload = serde_json::json!({
        "model": { "id": "gemini-pro-orchestrator-neon", "display_name": "Claude Opus 5.5 (High)" },
        "quota": {
            "gemini-5h": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 },
            "gemini-carbon-5h": { "remaining_fraction": 0.42, "reset_in_seconds": 3600 },
            "3p-5h": { "remaining_fraction": 0.77, "reset_in_seconds": 3600 }
        }
    })
    .to_string();
    let concrete_out = run_statusline_stdin(home, &[], &concrete_payload);
    assert!(
        concrete_out.contains("Claude Opus 5.5 (High)"),
        "{concrete_out:?}"
    );
    assert!(concrete_out.contains("3p 5h 77%"), "{concrete_out:?}");

    // 3) Valid Unicode model slug in settings.json never panics (exits 0).
    fs::write(
        cli.join("settings.json"),
        serde_json::json!({
            "model": "Orchestrator (Neon)",
            "orchestrator": { "planner": "模型-high" }
        })
        .to_string(),
    )
    .unwrap();
    let unicode_out = run_statusline_stdin(home, &[], &orch_idle_payload);
    assert!(
        unicode_out.contains("Orch·P · 模型 · high"),
        "{unicode_out:?}"
    );
}

#[test]
fn tier2_full_swarm_orchestrator_quota_and_closed_wal_descendants_leave_zero_sidecars_or_tmp() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli = home.join(".gemini/antigravity-cli");
    let conv_dir = cli.join("conversations");
    let cache_dir = home.join("cache/agy-statusline");
    fs::create_dir_all(&cache_dir).unwrap();

    seed_alpha_rate(home);
    fs::create_dir_all(&cli).unwrap();
    fs::write(
        cli.join("settings.json"),
        serde_json::json!({
            "model": "Orchestrator (Neon)",
            "orchestrator": {
                "planner": "Gemini 4 Carbon (High)",
                "executor": "Claude Sonnet 5.5 (Medium)"
            }
        })
        .to_string(),
    )
    .unwrap();

    // Seed parent DB with USER_INPUT + Plan mode is off + 100 [swarm] board messages + Executor gen.
    let parent_id = "aaaa0000-0000-4000-8000-000000000001";
    let worker_id = "aaaa0000-0000-4000-8000-000000000002";
    let exec_sys = build_step_system_payload_blob("Plan mode is off. Execute.");
    let mut pdb = ConvDbBuilder::open(&cli, parent_id);
    pdb.wal()
        .step_type_index()
        .step(1, 14, None, None)
        .step(2, 101, None, Some(&exec_sys))
        .gen(
            1,
            TestGenSpec {
                step_idx: 3,
                resp_model: "model-alpha",
                disp_name: "Claude Sonnet 5.5 (Medium)",
                input_tok: 200_000,
                output_tok: 100,
                dur_secs: 2,
                ..Default::default()
            },
        );
    pdb.conn()
        .execute(
            "WITH RECURSIVE cnt(x) AS (VALUES(3) UNION ALL SELECT x + 1 FROM cnt WHERE x <= 102)
             INSERT INTO steps (idx, step_type, metadata, step_payload)
             SELECT x, 101, NULL, ?1 FROM cnt",
            [build_step_system_payload_blob(
                "[swarm] new board message #42",
            )],
        )
        .unwrap();
    drop(pdb);

    // Seed closed WAL-mode descendant worker DB (closing unlinks -wal/-shm).
    ConvDbBuilder::open(&cli, worker_id).wal().gen(
        1,
        TestGenSpec {
            step_idx: 1,
            resp_model: "model-alpha",
            disp_name: "Model Alpha",
            input_tok: 300_000,
            dur_secs: 1,
            ..Default::default()
        },
    );
    assert!(!conv_dir.join(format!("{worker_id}.db-wal")).exists());
    assert!(!conv_dir.join(format!("{worker_id}.db-shm")).exists());

    seed_summaries_db(&cli, &[(worker_id, "", parent_id, "")]);

    let payload = serde_json::json!({
        "agent_state": "working",
        "conversation_id": parent_id,
        "plan_tier": "Google AI Ultra",
        "email": "dev@example.com",
        "terminal_width": 240,
        "model": { "id": "gemini-pro-orchestrator-neon", "display_name": "Orchestrator (Neon)" },
        "quota": {
            "gemini-5h": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 },
            "3p-5h": { "remaining_fraction": 0.76, "reset_in_seconds": 7200 },
            "3p-weekly": { "remaining_fraction": 0.11, "reset_time": "2020-01-01T00:00:00Z" }
        }
    })
    .to_string();

    let stdout = run_statusline_stdin(home, &["--full"], &payload);
    assert!(
        stdout.contains("Orch·E · Claude Sonnet 5.5 · medium"),
        "{stdout:?}"
    );
    assert!(stdout.contains("~$0.50 (sub $0.30)"), "{stdout:?}");
    assert!(stdout.contains("3p 5h 76%"), "{stdout:?}");
    assert!(!stdout.contains("3p 7d 11%"), "{stdout:?}");
    assert!(
        !conv_dir.join(format!("{worker_id}.db-wal")).exists(),
        "immutable=1 open must not create worker -wal sidecar"
    );
    assert!(
        !conv_dir.join(format!("{worker_id}.db-shm")).exists(),
        "immutable=1 open must not create worker -shm sidecar"
    );
    assert!(cache_dir.join(format!("cost_{parent_id}.pb")).is_file());
    assert!(!cache_dir.join("conv_cost_cache.json").exists());
    assert!(!cache_has_tmp_files(&cache_dir));
}
