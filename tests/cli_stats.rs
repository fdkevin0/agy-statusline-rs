//! Tier 2 CLI binary tests for `agy-statusline stats` and `conversations`.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use agy_statusline::agy::quota::{save_quota_snapshot, QuotaSnapshot, QuotaSource};
use agy_statusline::stats::{ConversationListItem, ConversationStatsReport, StatsReport};
use agy_statusline::statusline::QuotaBucket;
use agy_statusline::sys::time::unix_secs_to_utc_date;

#[cfg(target_os = "linux")]
use common::run_pty;
use common::{
    assert_stdout, isolated_agy_cmd, run_agy, run_agy_err, run_agy_json, run_statusline_stdin,
    seed_alpha_rate, seed_summaries_db, unix_now_secs, ConvDbBuilder, TestGenSpec, TestRetrySpec,
};

const ROOT_UUID: &str = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
const SUB_UUID: &str = "9a1482f2-6b16-434c-99cd-fe86aa60ab9c";

fn seed_sqlite_fixtures(cli_root: &Path, today_secs: u64, old_secs: u64) {
    ConvDbBuilder::open(cli_root, ROOT_UUID)
        .step_ts(1, today_secs)
        .step_ts(2, old_secs)
        .gen(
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
}

#[test]
fn cli_stats_renders_empty_text_no_color_and_json_in_isolated_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();

    // Empty home reports zero requests and zero DB files.
    let empty: StatsReport = run_agy_json(home, &["stats", "--json"]);
    assert_eq!(empty.totals.requests, 0);
    assert_eq!(empty.sqlite.db_files, 0);

    let now_secs = unix_now_secs();
    seed_sqlite_fixtures(
        &home.join(".gemini/antigravity-cli"),
        now_secs,
        now_secs.saturating_sub(15 * 86_400),
    );

    let text = run_agy(home, &["stats", "--ascii"]);
    assert!(!text.contains('\x1b'));
    assert!(text.is_ascii(), "expected pure 7-bit ASCII:\n{text}");
    assert!(text.contains("agy-statusline stats | Local"));
    assert!(text.contains("(UTC)"));
    assert!(text.contains("Model Alpha"));
    assert!(text.contains("Model Beta"));
    assert!(!text.contains("Est. Cost"));
    assert!(!text.contains("unpriced"));
    assert!(text.contains("SQLite Turns: 2 turns across 1 DBs"));
    assert!(text.contains("Activity (20w): peak"));
    assert!(text.contains("Less .. == -- ## ** More"));
    assert!(text.contains("  Mon  "));

    let report: StatsReport = run_agy_json(home, &["stats", "--days", "7", "--json"]);
    assert_eq!(report.filter_days, Some(7));
    assert_eq!(report.totals.requests, 1);
    assert_eq!(report.totals.thinking_tokens, 120);
    assert_eq!(report.windows.all_time.requests, 2);
    assert_eq!(report.weekly.len(), 20);
    assert_eq!(report.models.len(), 1);
    assert_eq!(report.models[0].model, "Model Alpha");
    assert_eq!(report.sqlite.completed_turns, 2);
}

#[test]
fn cli_stats_prices_custom_cli_home_from_cache() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let custom_cli = home.join("custom-agy-cli");
    let now_secs = unix_now_secs();
    seed_sqlite_fixtures(&custom_cli, now_secs, now_secs.saturating_sub(15 * 86_400));
    seed_alpha_rate(home);

    let out = assert_stdout(
        isolated_agy_cmd(home)
            .env("ANTIGRAVITY_CLI_HOME", &custom_cli)
            .args(["stats", "--json"])
            .output()
            .unwrap(),
    );
    let report: StatsReport = serde_json::from_str(&out).unwrap();
    assert_eq!(report.totals.priced_usd, 0.01);
    assert_eq!(report.totals.unpriced_requests, 1);
}

#[test]
fn cli_stats_plain_lists_daily_usage_switches_metrics_and_rejects_tui_without_tty() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let now_secs = unix_now_secs();
    let old_secs = now_secs.saturating_sub(3 * 86_400);
    seed_sqlite_fixtures(&home.join(".gemini/antigravity-cli"), now_secs, old_secs);
    seed_alpha_rate(home);

    let today_date = unix_secs_to_utc_date(i64::try_from(now_secs).unwrap_or(i64::MAX));
    let old_date = unix_secs_to_utc_date(i64::try_from(old_secs).unwrap_or(i64::MAX));

    let io_text = run_agy(home, &["stats", "--plain", "--ascii", "--metric", "io"]);
    assert!(io_text.contains("Metric In+Out"), "{io_text}");
    assert!(io_text.contains("Activity (20w | In+Out):"), "{io_text}");
    assert!(io_text.contains("Daily (2d | In+Out):"), "{io_text}");
    assert!(io_text.contains(&today_date), "{io_text}");
    assert!(io_text.contains(&old_date), "{io_text}");

    let cost_text = run_agy(home, &["stats", "--plain", "--ascii", "--metric", "cost"]);
    assert!(cost_text.contains("Daily (2d | Cost ($)):"), "{cost_text}");
    assert!(cost_text.contains("~$0.01"), "{cost_text}");
    assert!(cost_text.contains("66.7%"), "{cost_text}");
    assert!(cost_text.contains("0.0%"), "{cost_text}");

    let stderr = run_agy_err(home, &["stats", "--tui"]);
    assert!(stderr.contains("requires a TTY"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_stats_tui_persists_selected_metric_in_config_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let now_secs = unix_now_secs();
    seed_sqlite_fixtures(
        &home.join(".gemini/antigravity-cli"),
        now_secs,
        now_secs.saturating_sub(2 * 86_400),
    );
    seed_alpha_rate(&home);

    // '2' selects Cost ($), 'q' exits.
    run_pty(&home, &["stats", "--ascii"], b"2q");

    let cfg_raw = fs::read_to_string(home.join("config/agy-statusline/config.json")).unwrap();
    assert!(cfg_raw.contains("\"stats_metric\": \"cost\""), "{cfg_raw}");

    // Subsequent `stats --plain` without `--metric` remembers the saved `cost` metric.
    let next_text = run_agy(&home, &["stats", "--plain", "--ascii"]);
    assert!(next_text.contains("Metric Cost ($)"), "{next_text}");
    assert!(next_text.contains("Daily (2d | Cost ($)):"), "{next_text}");
}

#[test]
fn cli_stats_conversation_positional_reports_parent_subagent_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_root = home.join(".gemini/antigravity-cli");
    let now_secs = unix_now_secs();

    seed_sqlite_fixtures(&cli_root, now_secs, now_secs.saturating_sub(120));
    seed_alpha_rate(home);

    ConvDbBuilder::open(&cli_root, SUB_UUID)
        .step_ts(1, now_secs.saturating_sub(60))
        .gen(
            1,
            TestGenSpec {
                step_idx: 1,
                model_enum: 1526,
                resp_model: "model-alpha",
                disp_name: "Model Alpha (Medium)",
                input_tok: 2_000,
                cache_read_tok: 8_000,
                output_tok: 150,
                thinking_tok: 50,
                dur_secs: 1,
                ttft_ms: 300,
                ..Default::default()
            },
        );
    seed_summaries_db(
        &cli_root,
        &[
            (ROOT_UUID, "Cache Rate Investigation", "", ""),
            (SUB_UUID, "", ROOT_UUID, "research"),
        ],
    );

    // Full UUID positional argument (plain ASCII output).
    let text = run_agy(home, &["stats", ROOT_UUID, "--ascii"]);
    assert!(
        text.contains(&format!("Conversation {ROOT_UUID} | cli | UTC")),
        "{text}"
    );
    assert!(text.contains("Cache Rate Investigation"), "{text}");
    assert!(text.contains("peak ctx 30K"), "{text}");
    assert!(text.contains("Sub (1)"), "{text}");
    assert!(text.contains("Subagents (1):"), "{text}");
    assert!(text.contains("9a1482f2 [research]"), "{text}");
    assert!(text.contains("Models (2):"), "{text}");
    assert!(text.contains("Turns (3):"), "{text}");
    assert!(text.contains("sub:Model Alpha"), "{text}");
    assert!(
        text.contains("SQLite: 3 speed samples across 2 DBs"),
        "{text}"
    );

    // Unique prefix positional argument (JSON output).
    let report: ConversationStatsReport = run_agy_json(home, &["stats", "8D0371E1", "--json"]);
    assert_eq!(report.conversation_id, ROOT_UUID);
    assert_eq!(report.title.as_deref(), Some("Cache Rate Investigation"));
    assert_eq!(report.duration_secs, Some(120));
    assert_eq!(report.peak_context_tokens, Some(30_000));
    assert_eq!(report.mid_session_misses, 0);
    assert_eq!(report.totals.requests, 3);
    assert_eq!(report.main.requests, 2);
    assert_eq!(report.subagents_summary.requests, 1);
    assert_eq!(report.subagents.len(), 1);
    assert_eq!(report.subagents[0].agent_name.as_deref(), Some("research"));
    assert_eq!(report.turns.len(), 3);
    assert!(!report.turns[0].is_subagent);
    assert!(report.turns[1].is_subagent);
    assert!(!report.turns[2].is_subagent);
    assert_eq!(report.totals.cache_read_tokens, 28_000);
    assert_eq!(report.totals.input_tokens, 17_000);
    assert_eq!(report.totals.priced_usd, 0.012);

    // Missing conversation and non-TTY `--tui` return clean non-zero errors.
    let missing_err = run_agy_err(home, &["stats", "00000000-0000-4000-8000-000000000000"]);
    assert!(missing_err.contains("not found"), "{missing_err}");
    let tui_err = run_agy_err(home, &["stats", "8d0371e1", "--tui"]);
    assert!(tui_err.contains("requires a TTY"), "{tui_err}");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_stats_conversation_tui_renders_and_exits_cleanly_in_pty() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let now_secs = unix_now_secs();
    seed_sqlite_fixtures(
        &home.join(".gemini/antigravity-cli"),
        now_secs,
        now_secs.saturating_sub(120),
    );
    seed_alpha_rate(&home);

    // 1) Detail view: 's' cycles sort, 'c' opens picker, Enter selects, 'q' exits.
    let detail = run_pty(&home, &["stats", "8d0371e1", "--ascii"], b"sc\rq");
    assert!(detail.contains("Conversation 8d0371e1"), "{detail}");
    assert!(detail.contains("1. Turns"), "{detail}");

    // 2) Global stats TUI: 'c' opens picker, Enter drills in, 'b' returns, 'q' exits.
    let global = run_pty(&home, &["stats", "--ascii"], b"c\rbq");
    assert!(
        global.contains("agy-statusline conversations | 1/1"),
        "{global}"
    );
    assert!(global.contains("1. Turns (2"), "{global}");
    assert!(global.contains("b Back"), "{global}");

    // 3) Direct `conv` entry: Enter drills in -> 'b' returns -> 'q' exits.
    let conv = run_pty(&home, &["conv", "--ascii"], b"\rbq");
    assert!(
        conv.contains("agy-statusline conversations | 1/1"),
        "{conv}"
    );
    assert!(conv.contains("1. Turns (2"), "{conv}");
    assert!(conv.contains("Loaded 8d0371e1"), "{conv}");
    assert!(conv.contains("* 8d0371e1"), "{conv}");
}

#[cfg(target_os = "linux")]
#[test]
fn cli_conv_tui_persists_sort_prefs_and_restores_on_next_launch() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let now_secs = unix_now_secs();
    seed_sqlite_fixtures(
        &home.join(".gemini/antigravity-cli"),
        now_secs,
        now_secs.saturating_sub(120),
    );
    seed_alpha_rate(&home);

    // 'S' flips conv list sort, Enter opens detail, 'S' flips turn sort (# ^ -> # v), 'q' quits.
    run_pty(&home, &["conv", "--ascii"], b"S\rSq");
    let cfg_raw = fs::read_to_string(home.join("config/agy-statusline/config.json")).unwrap();
    assert!(
        cfg_raw.contains("\"conv_list_sort\": \"modified:asc\""),
        "{cfg_raw}"
    );
    assert!(
        cfg_raw.contains("\"conv_turn_sort\": \"turn:desc\""),
        "{cfg_raw}"
    );

    // Re-opening conversation restores remembered `# v` sort order and Live indicator.
    let restored =
        strip_ansi_escapes::strip_str(run_pty(&home, &["stats", "8d0371e1", "--ascii"], b"q"));
    assert!(restored.contains("# v"), "{restored}");
    assert!(restored.contains("* Live"), "{restored}");
}

#[test]
fn cli_conversations_lists_filters_json_and_rejects_non_tty_tui() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_root = home.join(".gemini/antigravity-cli");
    let now_secs = unix_now_secs();

    seed_sqlite_fixtures(&cli_root, now_secs, now_secs.saturating_sub(120));
    ConvDbBuilder::open(&cli_root, SUB_UUID);
    seed_summaries_db(
        &cli_root,
        &[
            (ROOT_UUID, "Cache Rate Audit", "", ""),
            (SUB_UUID, "Helper", ROOT_UUID, "research"),
        ],
    );

    // Default static/piped listing hides subagents and prints clean ASCII table.
    let plain = run_agy(home, &["conversations", "--ascii"]);
    assert!(
        plain.contains("agy-statusline conversations | 1 found"),
        "{plain}"
    );
    assert!(plain.contains("8d0371e1"), "{plain}");
    assert!(plain.contains("Cache Rate Audit"), "{plain}");
    assert!(plain.contains("+1"), "{plain}");
    assert!(!plain.contains("9a1482f2"), "{plain}");

    // Alias `sessions --subagents --json` includes subagents; `conv research` filters to subagent.
    let items: Vec<ConversationListItem> =
        run_agy_json(home, &["sessions", "--subagents", "--json"]);
    assert_eq!(items.len(), 2);

    let filtered: Vec<ConversationListItem> =
        run_agy_json(home, &["conv", "research", "--subagents", "--json"]);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].conversation_id, SUB_UUID);

    let stderr = run_agy_err(home, &["conversations", "--tui"]);
    assert!(stderr.contains("requires a TTY"), "{stderr}");
}

#[test]
fn cli_stats_json_distinguishes_zero_count_from_zero_percent_in_one_quota_pool() {
    let dir = tempfile::tempdir().unwrap();
    run_statusline_stdin(
        dir.path(),
        &[],
        r#"{"quota":{"3p-5h":{"remaining_amount":0},"3p-weekly":{"remaining_fraction":0.0}}}"#,
    );

    let report: serde_json::Value = run_agy_json(dir.path(), &["stats", "--json"]);
    assert_eq!(
        report["quota"]["pools"],
        serde_json::json!([{
            "name": "Claude/3P",
            "short_window": {"label": "3p 5h", "remaining_amount": 0},
            "long_window": {
                "label": "3p 7d",
                "remaining_pct": 0.0,
                "pace_behind": false,
                "will_exhaust_before_reset": false
            }
        }])
    );
}

#[test]
fn cli_stats_persists_global_scan_cache_and_surfaces_quota_and_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_root = home.join(".gemini/antigravity-cli");
    let uuid = "77777777-7777-4777-8777-777777777777";
    let now_secs = unix_now_secs();

    let retries = [TestRetrySpec {
        error: Some("HTTP 429 RESOURCE_EXHAUSTED"),
        reason_code: 1,
        delay_ms: 8_000,
    }];
    ConvDbBuilder::open(&cli_root, uuid)
        .step_ts(1, now_secs)
        .step(2, 23, None, None)
        .step(3, 17, None, None)
        .gen(
            1,
            TestGenSpec {
                step_idx: 1,
                model_enum: 1526,
                resp_model: "model-alpha",
                disp_name: "Model Alpha",
                input_tok: 10_000,
                cache_read_tok: 30_000,
                output_tok: 400,
                dur_secs: 2,
                ttft_ms: 500,
                retries: &retries,
                ..Default::default()
            },
        );

    let cache_dir = home.join("cache/agy-statusline");
    fs::create_dir_all(&cache_dir).unwrap();
    let bucket = |frac, reset| QuotaBucket {
        remaining_fraction: Some(frac),
        reset_in_seconds: Some(reset),
        ..Default::default()
    };
    let snap = QuotaSnapshot {
        updated_at: now_secs.saturating_sub(180),
        source: QuotaSource::HubRpc,
        plan_tier: Some("Ultra".to_owned()),
        ultra_tier_label: Some("20x".to_owned()),
        email: Some("dev@example.com".to_owned()),
        ai_credits: Some(1250),
        quota: BTreeMap::from([
            ("gemini-5h".to_owned(), bucket(0.65, 7_200)),
            ("gemini-argon-weekly".to_owned(), bucket(0.55, 345_600)),
            ("3p-5h".to_owned(), bucket(0.40, 3_600)),
        ]),
        history: BTreeMap::new(),
    };
    save_quota_snapshot(&cache_dir, &snap).unwrap();

    // Global `stats --plain --ascii` and `--json`.
    let plain = run_agy(home, &["stats", "--plain", "--ascii"]);
    assert!(
        plain.contains("Quota (Ultra 20x | AI credits 1250 | cached "),
        "{plain}"
    );
    assert!(plain.contains("Gemini 5h 65%"), "{plain}");
    assert!(plain.contains("Argon 7d 55%"), "{plain}");
    assert!(plain.contains("Claude/3P 5h 40%"), "{plain}");
    assert!(
        plain.contains("Diagnostics:  1 retry (1x429, 8.0s delay) | 1 compaction | 1 error"),
        "{plain}"
    );
    assert!(cache_dir.join("stats_scan_cache.pb").is_file());

    let report: StatsReport = run_agy_json(home, &["stats", "--json"]);
    let quota = report.quota.expect("expected quota summary");
    assert_eq!(quota.plan_tier.as_deref(), Some("Ultra 20x"));
    assert_eq!(quota.ai_credits, Some(1250));
    assert!(quota.from_cache);
    assert_eq!(quota.pools.len(), 3);
    assert_eq!(report.diagnostics.retry_count, 1);
    assert_eq!(report.diagnostics.retries_429, 1);
    assert_eq!(report.diagnostics.compaction_steps, 1);
    assert_eq!(report.diagnostics.error_steps, 1);

    // Single-conversation `stats <uuid>` plain + JSON surfaces conversation diagnostics.
    let conv_text = run_agy(home, &["stats", uuid, "--plain", "--ascii"]);
    assert!(conv_text.contains("1 compaction"), "{conv_text}");
    assert!(
        conv_text.contains("1 retry (1x429, 8.0s delay)"),
        "{conv_text}"
    );
    assert!(conv_text.contains("1 error"), "{conv_text}");

    let conv_report: ConversationStatsReport = run_agy_json(home, &["stats", uuid, "--json"]);
    assert_eq!(conv_report.diagnostics.total.retries_429, 1);
    assert_eq!(conv_report.diagnostics.total.compaction_steps, 1);
    assert_eq!(conv_report.diagnostics.total.error_steps, 1);
}

#[test]
fn cli_conversations_clean_empty_previews_refuses_non_tty_and_deletes_with_yes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let cli_root = home.join(".gemini/antigravity-cli");
    let conv_dir = cli_root.join("conversations");
    let empty_id = "aaaaaaaa-1111-2222-3333-444444444444";
    let non_empty_id = "bbbbbbbb-1111-2222-3333-444444444444";

    ConvDbBuilder::open(&cli_root, empty_id);
    fs::create_dir_all(cli_root.join("brain").join(empty_id).join("scratch")).unwrap();
    ConvDbBuilder::open(&cli_root, non_empty_id).step(0, 1, Some(&[0x01]), None);

    // 1) Non-TTY without --yes or --dry-run refuses safely.
    let _ = run_agy_err(home, &["conversations", "clean-empty", "--min-age", "0"]);
    assert!(conv_dir.join(format!("{empty_id}.db")).exists());

    // 2) --dry-run --json previews without modifying disk.
    let dry: serde_json::Value = run_agy_json(
        home,
        &[
            "conv",
            "clean-empty",
            "--dry-run",
            "--min-age",
            "0",
            "--json",
        ],
    );
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["matched"], 1);
    assert_eq!(dry["deleted"], 0);
    assert!(conv_dir.join(format!("{empty_id}.db")).exists());

    // 3) --yes deletes empty DB + brain skeleton while preserving non-empty DB.
    let cleaned: serde_json::Value =
        run_agy_json(home, &["conv", "prune", "-y", "--min-age", "0", "--json"]);
    assert_eq!(cleaned["dry_run"], false);
    assert_eq!(cleaned["deleted"], 1);
    assert_eq!(cleaned["removed_brain_dirs"], 1);
    assert!(!conv_dir.join(format!("{empty_id}.db")).exists());
    assert!(!cli_root.join("brain").join(empty_id).exists());
    assert!(conv_dir.join(format!("{non_empty_id}.db")).exists());
}
