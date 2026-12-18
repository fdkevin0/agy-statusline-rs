//! Configuration, runtime environment, AGY hook, storage, and live preview diagnostics (`doctor`).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::agy::db::list_safe_conversation_dbs_in_dir;
use crate::agy::hub::{
    agy_usage_fallback_for, fetch_or_load_quota_snapshot_with, inspect_cli_server, is_pid_alive,
    CliServerState,
};
use crate::agy::paths;
use crate::agy::quota::view::{
    classify_credit_severity, summarize_quota_snapshot, CreditSeverity, QuotaWindowView,
};
use crate::agy::quota::{
    active_non_consumer_auth, inspect_quota_snapshot_file, is_primary_ai_credits_key,
    SnapshotFileState,
};
use crate::agy::settings::read_settings_object;
use crate::config::layout::{try_load_layout_config, LayoutConfig};
use crate::stats::{inspect_pricing_cache, MODELS_DEV_CACHE_FILE};
use crate::statusline::render::write_statusline;
use crate::statusline::{sample_preview_git, sample_preview_metadata, sample_preview_payload};
use crate::sys::fmt::{format_duration_compact, sanitize_inline_text};
use crate::sys::fs::canonical_or_self;
use crate::sys::process::{run_command_stdout_bounded, BoundedCommandError};
use crate::sys::time::unix_now_secs;

const AGY_VERSION_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_AGY_VERSION_BYTES: u64 = 4096;
const DEFAULT_PREVIEW_WIDTH: usize = 100;

#[derive(Debug, Default)]
struct DoctorEnv<'a> {
    roots: Vec<(&'static str, PathBuf)>,
    daemon_dirs: Vec<PathBuf>,
    cache_dir: Option<&'a Path>,
    path_env: Option<&'a OsStr>,
    non_consumer_auth: Option<&'static str>,
    now_unix_secs: u64,
    preview_width: usize,
    no_color: bool,
}

fn find_in_path(bin: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    path_env.and_then(|paths| which::which_in(bin, Some(paths), ".").ok())
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.is_file() && meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            meta.is_file()
        }
    })
}

fn extract_command_executable(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let valid_boundary = |after: &str| after.is_empty() || after.starts_with(char::is_whitespace);
    if let Some(rest) = trimmed.strip_prefix('"') {
        let (mut out, mut escaped) = (String::new(), false);
        for (idx, ch) in rest.char_indices() {
            if std::mem::take(&mut escaped) {
                if ch != '"' && ch != '\\' {
                    out.push('\\');
                }
                out.push(ch);
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                return (!out.is_empty() && valid_boundary(&rest[idx + 1..])).then_some(out);
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let (quoted, after) = rest.split_once('\'')?;
        return (!quoted.is_empty() && valid_boundary(after)).then(|| quoted.to_string());
    }
    let path = Path::new(trimmed);
    if path.components().count() > 1 && is_executable_file(path) {
        return Some(trimmed.to_string());
    }
    trimmed.split_whitespace().next().map(str::to_string)
}

fn command_executable_exists_in_path(cmd: &str, path_env: Option<&OsStr>) -> bool {
    let Some(exe) = extract_command_executable(cmd) else {
        return false;
    };
    let exe_path = Path::new(&exe);
    if exe_path.components().count() > 1 {
        is_executable_file(exe_path)
    } else {
        find_in_path(&exe, path_env).is_some()
    }
}

fn format_version_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(sanitize_inline_text)
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| "unknown (empty output)".to_string())
}

fn probe_agy_version(path_env: Option<&OsStr>, timeout: Duration) -> String {
    let Some(agy_bin) = find_in_path("agy", path_env) else {
        return "not found".to_string();
    };
    let mut cmd = Command::new(&agy_bin);
    cmd.arg("--version");
    match run_command_stdout_bounded(&mut cmd, timeout, MAX_AGY_VERSION_BYTES) {
        Ok(out)
            if out.status.is_some_and(|s| s.success())
                || (out.truncated && !out.stdout.is_empty()) =>
        {
            format_version_output(&out.stdout)
        }
        Ok(out) => match out.status {
            Some(status) => format!("unavailable ({status})"),
            None => "unavailable (truncated)".to_string(),
        },
        Err(BoundedCommandError::TimedOut) => "unavailable (timed out)".to_string(),
        Err(BoundedCommandError::Io(e)) => format!("unavailable ({e})"),
    }
}

fn inspect_conversations_dir(conv_dir: &Path) -> String {
    match fs::symlink_metadata(conv_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => "not found".to_string(),
        Err(e) => format!("error: {e}"),
        Ok(m) if m.file_type().is_symlink() => "symlink (ignored)".to_string(),
        Ok(m) if !m.file_type().is_dir() => "not a directory".to_string(),
        Ok(_) => match list_safe_conversation_dbs_in_dir(conv_dir) {
            Ok(dbs) => format!(
                "found, {} conversation .db {}",
                dbs.len(),
                if dbs.len() == 1 { "file" } else { "files" }
            ),
            Err(e) => format!("unreadable: {e}"),
        },
    }
}

fn format_quota_window_brief(view: &QuotaWindowView) -> String {
    let metric = view.format_remaining();
    match view.reset_compact.as_deref() {
        Some(reset) => format!("{} {metric} ({reset})", view.label),
        None => format!("{} {metric}", view.label),
    }
}

fn format_credit_severity_tag(severity: CreditSeverity) -> &'static str {
    match severity {
        CreditSeverity::Ok => "",
        CreditSeverity::Low => " [low]",
        CreditSeverity::Critical => " [empty]",
    }
}

fn format_cli_server_state(state: &CliServerState, cli_version: &str) -> String {
    match state {
        CliServerState::Stale(pid) => format!("stale · pid {pid} not running"),
        CliServerState::Running {
            pid,
            port,
            version,
            mode,
        } => {
            let mut parts = vec!["running".into()];
            parts.extend((*pid > 0).then(|| format!("pid {pid}")));
            parts.push(format!("port {port}"));
            parts.extend(mode.clone());
            parts.extend(version.as_deref().map(|v| {
                let s = v.trim_start_matches(['v', 'V']);
                let c = cli_version.trim_start_matches(['v', 'V']);
                if c.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && !s.eq_ignore_ascii_case(c)
                {
                    format!("v{s} [skew vs CLI {c}]")
                } else {
                    format!("v{s}")
                }
            }));
            parts.join(" · ")
        }
    }
}

fn write_quota_section<W: Write>(env: &DoctorEnv<'_>, out: &mut W) -> io::Result<()> {
    let hub_result =
        (!env.daemon_dirs.is_empty() || env.cache_dir.is_some() || env.path_env.is_some())
            .then(|| {
                fetch_or_load_quota_snapshot_with(
                    &env.daemon_dirs,
                    env.cache_dir,
                    env.now_unix_secs,
                    false,
                    agy_usage_fallback_for(env.non_consumer_auth, env.path_env),
                )
            })
            .flatten();

    let Some(res) = hub_result else {
        let prefix = match env.non_consumer_auth {
            Some(env_var) => format!("skipped agy usage ({env_var} active)"),
            None => "no active Hub daemon".to_string(),
        };
        let detail = match env.cache_dir.map(inspect_quota_snapshot_file) {
            Some(SnapshotFileState::Symlink) => "snapshot symlink (ignored)".to_string(),
            Some(SnapshotFileState::NotAFile) => "snapshot not a file".to_string(),
            Some(SnapshotFileState::Oversized(n)) => format!("snapshot oversized ({n}B)"),
            Some(SnapshotFileState::Invalid(msg)) => {
                format!("snapshot invalid: {}", sanitize_inline_text(&msg))
            }
            Some(SnapshotFileState::Missing | SnapshotFileState::Loaded(_)) => {
                format!("{prefix}, no cached snapshot")
            }
            None => format!("{prefix}, cache dir unavailable"),
        };
        return writeln!(out, "Quota:    unavailable [{detail}]");
    };

    let snap = &res.snapshot;
    let age_secs = env.now_unix_secs.saturating_sub(snap.updated_at);
    let source_desc = if res.from_cache {
        format!(
            "cached {} ({} ago)",
            snap.source.label(),
            format_duration_compact(age_secs)
        )
    } else {
        format!("live {} (fresh)", snap.source.live_label())
    };
    let mut header_parts = vec![source_desc];
    if let Some(tier) = snap.display_plan_tier() {
        header_parts.push(format!("tier={}", sanitize_inline_text(&tier)));
    }
    if let Some(credits) = snap.ai_credits {
        header_parts.push(format!(
            "credits={credits}{}",
            format_credit_severity_tag(classify_credit_severity(credits))
        ));
    }
    writeln!(out, "Quota:    {}", header_parts.join(" · "))?;

    let summary = summarize_quota_snapshot(snap, env.now_unix_secs);
    let mut pool_parts: Vec<String> = summary
        .pools
        .iter()
        .filter_map(|pool| {
            let windows: Vec<String> = [pool.short_window.as_ref(), pool.long_window.as_ref()]
                .into_iter()
                .flatten()
                .map(format_quota_window_brief)
                .collect();
            (!windows.is_empty()).then(|| format!("{} {}", pool.name, windows.join(", ")))
        })
        .collect();
    for credit in &summary.credits {
        // Avoid duplicating `google_one_ai`/`ai_credits` when already displayed in the `Quota:` header.
        if !(snap.ai_credits.is_some() && is_primary_ai_credits_key(&credit.key)) {
            pool_parts.push(format!(
                "{} {}{}",
                credit.label,
                credit.remaining_amount,
                format_credit_severity_tag(credit.severity)
            ));
        }
    }
    if !pool_parts.is_empty() {
        writeln!(out, "Pools:    {}", pool_parts.join(" · "))?;
    }
    Ok(())
}

fn collect_doctor_roots(settings_path: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut seen = HashSet::new();
    settings_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| ("cli", p.to_path_buf()))
        .into_iter()
        .chain(paths::roots())
        .filter(|(_, root)| seen.insert(canonical_or_self(root)))
        .collect()
}

fn run_doctor_with<W: Write>(
    config_path: &Path,
    settings_path: &Path,
    env: &DoctorEnv<'_>,
    out: &mut W,
) -> io::Result<()> {
    let (mut cfg, cfg_state) = match try_load_layout_config(config_path) {
        Ok(cfg) => (cfg, "custom file".to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (
            LayoutConfig::default(),
            "not found (using built-in defaults)".to_string(),
        ),
        Err(e) => {
            let kind = if e.kind() == io::ErrorKind::InvalidData {
                "invalid"
            } else {
                "unreadable"
            };
            (
                LayoutConfig::default(),
                format!("{kind} config: {e} (using built-in defaults)"),
            )
        }
    };
    cfg.no_color = env.no_color;
    let tool = |bin| {
        if find_in_path(bin, env.path_env).is_some() {
            "found"
        } else {
            "not found"
        }
    };
    let agy_version = probe_agy_version(env.path_env, AGY_VERSION_TIMEOUT);
    let server_line = inspect_cli_server(&env.daemon_dirs, is_pid_alive)
        .map_or_default(|s| format!("\nServer:   {}", format_cli_server_state(&s, &agy_version)));
    writeln!(
        out,
        "agy-statusline v{}\nConfig:   {} [{cfg_state}]\nActive:   style={} · theme={} · glyphs={} · stack={}\nNO_COLOR: {}\nAGY CLI:  {}{server_line}\nTools:    git={} · curl={}",
        env!("CARGO_PKG_VERSION"),
        config_path.display(),
        cfg.style.label(),
        cfg.theme.label(),
        cfg.glyph_mode.label(),
        cfg.stack_with_default,
        if env.no_color { "active" } else { "unset" },
        agy_version,
        tool("git"),
        tool("curl"),
    )?;

    let (hook_state, hook_cmd) = match read_settings_object(settings_path, false) {
        Ok(root) => match root.get("statusLine").and_then(Value::as_object) {
            Some(sl) => {
                let cmd = sl.get("command").and_then(Value::as_str);
                let enabled = sl.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let stack = sl
                    .get("stack_with_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let bin_exists =
                    cmd.is_some_and(|c| command_executable_exists_in_path(c, env.path_env));
                (
                    format!("enabled={enabled}, stack={stack}, bin_exists={bin_exists}"),
                    Some(cmd.unwrap_or("<missing>").to_string()),
                )
            }
            None => (
                "missing statusLine entry — run `agy-statusline apply`".to_string(),
                None,
            ),
        },
        Err(e) => (format!("error: {e}"), None),
    };
    writeln!(out, "AGY Hook: {} [{hook_state}]", settings_path.display())?;
    if let Some(cmd) = hook_cmd {
        writeln!(out, "Command:  {cmd}")?;
    }

    if env.roots.is_empty() {
        writeln!(
            out,
            "Conversations: unavailable [AGY data roots unresolved]"
        )?;
    } else {
        for (source, root) in &env.roots {
            let conv_dir = root.join("conversations");
            writeln!(
                out,
                "Conversations ({source}): {} [{}]",
                conv_dir.display(),
                inspect_conversations_dir(&conv_dir)
            )?;
        }
    }

    match env.cache_dir {
        Some(dir) => writeln!(
            out,
            "Pricing:  {} [{}]",
            dir.join(MODELS_DEV_CACHE_FILE).display(),
            inspect_pricing_cache(dir, env.now_unix_secs)
        )?,
        None => writeln!(
            out,
            "Pricing:  unavailable [neither XDG_CACHE_HOME nor HOME is set]"
        )?,
    }

    write_quota_section(env, out)?;

    writeln!(out, "Preview:")?;
    let preview_width = if env.preview_width == 0 {
        DEFAULT_PREVIEW_WIDTH
    } else {
        env.preview_width
    };
    write_statusline(
        &sample_preview_payload(preview_width),
        &sample_preview_metadata(),
        &sample_preview_git(),
        &cfg,
        out,
    )
}

/// Inspects XDG config, runtime environment, AGY `settings.json` wiring, local
/// AGY/cache storage, optional `agy --version`, `git`/`curl`, live Hub RPC / cached
/// quota status, and prints a live sample preview.
pub fn run_doctor_command<W: Write>(
    config_path: &Path,
    settings_path: &Path,
    cache_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    no_color: bool,
    out: &mut W,
) -> io::Result<()> {
    let preview_width = crossterm::terminal::size().map_or(DEFAULT_PREVIEW_WIDTH, |(w, _)| {
        usize::from(w).clamp(40, 120)
    });
    let doctor_env = DoctorEnv {
        roots: collect_doctor_roots(settings_path),
        daemon_dirs: paths::daemon_dirs(),
        cache_dir,
        path_env,
        non_consumer_auth: active_non_consumer_auth(),
        now_unix_secs: unix_now_secs(),
        preview_width,
        no_color,
    };
    run_doctor_with(config_path, settings_path, &doctor_env, out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::env;

    use super::*;
    use crate::agy::paths::settings_path_for_home;
    use crate::agy::quota::{save_quota_snapshot, QuotaSnapshot, QuotaSource};
    use crate::agy::settings::apply_statusline_config;
    use crate::stats::DEFAULT_PRICING_TTL_SECS;
    use crate::statusline::QuotaBucket;

    #[cfg(windows)]
    const FAKE_BIN_NAME: &str = "agy-statusline-fake.exe";
    #[cfg(not(windows))]
    const FAKE_BIN_NAME: &str = "agy-statusline-fake";

    fn write_exec(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn doctor_env<'a>(
        roots: Vec<(&'static str, PathBuf)>,
        cache_dir: Option<&'a Path>,
        path_env: Option<&'a OsStr>,
        now: u64,
    ) -> DoctorEnv<'a> {
        DoctorEnv {
            roots,
            cache_dir,
            path_env,
            now_unix_secs: now,
            no_color: true,
            ..Default::default()
        }
    }

    fn run_doctor(cfg_path: &Path, settings: &Path, env: &DoctorEnv<'_>) -> String {
        let mut out = Vec::new();
        run_doctor_with(cfg_path, settings, env, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn doctor_reports_config_settings_and_preview() {
        let home = tempfile::tempdir().unwrap();
        let cfg_path = home.path().join("config.json");
        let settings = settings_path_for_home(home.path());
        let cache_dir = home.path().join("cache");
        apply_statusline_config(&settings, Path::new("/nonexistent/agy-statusline"), false)
            .unwrap();

        let env = doctor_env(
            vec![("cli", settings.parent().unwrap().to_path_buf())],
            Some(&cache_dir),
            None,
            1_700_000_000,
        );
        let text = run_doctor(&cfg_path, &settings, &env);
        assert!(text.contains("NO_COLOR: active"));
        assert!(text.contains("Tools:    git=not found · curl=not found"));
        assert!(text.contains("enabled=true"));
        assert!(text.contains("bin_exists=false"));
        assert!(text.contains("Pricing:"));
        assert!(text.contains("Quota:    unavailable"));
        assert!(text.contains("Preview:"));
        assert!(!text.contains('\x1b'));
    }

    #[test]
    fn command_executable_lookup_handles_args_spaces_and_bare_path_names() {
        let home = tempfile::tempdir().unwrap();
        let bin_dir = home.path().join("bin");
        let bin_path = bin_dir.join(FAKE_BIN_NAME);
        let spaced_path = home
            .path()
            .join("dir with spaces")
            .join("agy-statusline-spaced");
        write_exec(&bin_path, b"");
        write_exec(&spaced_path, b"");
        let path_env = env::join_paths([&bin_dir]).unwrap();

        let with_args = format!("{} --no-color --style minimal", bin_path.display());
        assert!(command_executable_exists_in_path(&with_args, None));
        assert!(command_executable_exists_in_path(
            &spaced_path.to_string_lossy(),
            None
        ));
        assert!(command_executable_exists_in_path(
            "agy-statusline-fake",
            Some(path_env.as_os_str())
        ));
        assert!(command_executable_exists_in_path(
            "agy-statusline-fake --no-color",
            Some(path_env.as_os_str())
        ));
        assert!(!command_executable_exists_in_path(
            "definitely-nonexistent-bin",
            Some(path_env.as_os_str())
        ));
        assert!(!command_executable_exists_in_path(
            "/nonexistent/agy-statusline --no-color",
            Some(path_env.as_os_str())
        ));

        // Also verify run_doctor_with reports bin_exists=true for command-with-args.
        let settings = settings_path_for_home(home.path());
        apply_statusline_config(&settings, Path::new(&with_args), false).unwrap();
        let env = doctor_env(
            vec![("cli", settings.parent().unwrap().to_path_buf())],
            None,
            Some(path_env.as_os_str()),
            1_700_000_000,
        );
        assert!(
            run_doctor(&home.path().join("config.json"), &settings, &env)
                .contains("bin_exists=true")
        );
    }

    #[test]
    fn inspect_conversations_and_version_output_handle_edge_cases() {
        let dir = tempfile::tempdir().unwrap();
        let file_as_dir = dir.path().join("conversations");
        fs::write(&file_as_dir, b"not a dir").unwrap();
        assert_eq!(inspect_conversations_dir(&file_as_dir), "not a directory");
        assert_eq!(
            format_version_output(b"\n\x1b[32m1.5.16\x07\x1b[0m\nignored line\n"),
            "1.5.16"
        );
        assert_eq!(
            format_version_output(b"   \n\t\r\n"),
            "unknown (empty output)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspect_conversations_ignores_symlinked_dir_and_symlinked_dbs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_conv = dir.path().join("real_conv");
        let external = dir.path().join("external.db");
        fs::create_dir_all(&real_conv).unwrap();
        fs::write(&external, b"db").unwrap();
        fs::write(
            real_conv.join("11111111-1111-4111-8111-111111111111.db"),
            b"real",
        )
        .unwrap();
        symlink(
            &external,
            real_conv.join("22222222-2222-4222-8222-222222222222.db"),
        )
        .unwrap();
        // Real .db with symlinked -wal sidecar is also excluded, matching db/stats policy.
        fs::write(
            real_conv.join("33333333-3333-4333-8333-333333333333.db"),
            b"real-with-sym-wal",
        )
        .unwrap();
        symlink(
            &external,
            real_conv.join("33333333-3333-4333-8333-333333333333.db-wal"),
        )
        .unwrap();
        assert_eq!(
            inspect_conversations_dir(&real_conv),
            "found, 1 conversation .db file"
        );

        let sym_conv = dir.path().join("sym_conv");
        symlink(&real_conv, &sym_conv).unwrap();
        assert_eq!(inspect_conversations_dir(&sym_conv), "symlink (ignored)");
    }

    #[test]
    fn command_executable_lookup_supports_quoted_paths_with_spaces_and_args() {
        let dir = tempfile::tempdir().unwrap();
        let spaced_bin = dir.path().join("my tools").join(FAKE_BIN_NAME);
        write_exec(&spaced_bin, b"");

        assert!(command_executable_exists_in_path(
            &format!("\"{}\" --no-color", spaced_bin.display()),
            None
        ));
        assert!(command_executable_exists_in_path(
            &format!("'{}' --style minimal", spaced_bin.display()),
            None
        ));
        assert_eq!(
            extract_command_executable(r#""/tmp/a \"b\" \\c/bin" --flag"#).as_deref(),
            Some(r#"/tmp/a "b" \c/bin"#)
        );
        assert_eq!(extract_command_executable("\"/unterminated"), None);
        assert_eq!(extract_command_executable("'/unterminated"), None);
        assert_eq!(extract_command_executable("\"\" --flag"), None);
    }

    #[cfg(unix)]
    #[test]
    fn command_executable_lookup_rejects_non_executable_files_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plain_file = dir.path().join("dir with spaces").join("not-executable");
        fs::create_dir_all(plain_file.parent().unwrap()).unwrap();
        fs::write(&plain_file, b"data").unwrap();
        fs::set_permissions(&plain_file, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(!command_executable_exists_in_path(
            &plain_file.to_string_lossy(),
            None
        ));
        assert!(!command_executable_exists_in_path(
            &format!("\"{}\" --no-color", plain_file.display()),
            None
        ));
    }

    #[cfg(unix)]
    #[test]
    fn probe_agy_version_extracts_first_line_when_output_exceeds_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        write_exec(
            &dir.path().join("agy"),
            b"#!/bin/sh\nprintf '1.9.9\\n'\nwhile printf '0123456789abcdef'; do :; done\n",
        );
        let path_env = env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            probe_agy_version(Some(path_env.as_os_str()), Duration::from_secs(5)),
            "1.9.9"
        );
    }

    #[test]
    fn inspect_pricing_cache_reports_missing_fresh_stale_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_700_100_000u64;
        assert_eq!(inspect_pricing_cache(dir.path(), now), "not found");

        let path = dir.path().join(MODELS_DEV_CACHE_FILE);
        fs::write(
            &path,
            format!(r#"{{"fetched_at": {}, "models": {{"gemini-2.5-pro": {{}}, "claude-sonnet": {{}}}}}}"#, now - 60),
        )
        .unwrap();
        assert_eq!(
            inspect_pricing_cache(dir.path(), now),
            "found, 2 models (fresh)"
        );

        fs::write(
            &path,
            format!(
                r#"{{"fetched_at": {}, "models": {{"gemini-2.5-pro": {{}}}}}}"#,
                now - DEFAULT_PRICING_TTL_SECS - 1
            ),
        )
        .unwrap();
        assert_eq!(
            inspect_pricing_cache(dir.path(), now),
            "found, 1 models (stale)"
        );

        fs::write(&path, b"{not valid json").unwrap();
        assert!(inspect_pricing_cache(dir.path(), now).starts_with("corrupt ("));
    }

    #[test]
    fn doctor_reports_multi_root_sessions_tools_and_cached_quota_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (cli_root, desk_root) = (dir.path().join("cli_root"), dir.path().join("desk_root"));
        let (cache_dir, bin_dir) = (dir.path().join("cache"), dir.path().join("bin"));
        fs::create_dir_all(cli_root.join("conversations")).unwrap();
        fs::create_dir_all(desk_root.join("conversations")).unwrap();
        fs::write(
            desk_root.join("conversations/11111111-1111-4111-8111-111111111111.db"),
            b"db",
        )
        .unwrap();
        write_exec(&bin_dir.join("git"), b"");

        let snap = QuotaSnapshot {
            updated_at: 1_700_000_000 - 120,
            source: QuotaSource::HubRpc,
            plan_tier: Some("Ultra".to_string()),
            ultra_tier_label: Some("5x".to_string()),
            email: Some("dev@example.com".to_string()),
            ai_credits: Some(25),
            quota: BTreeMap::from([
                (
                    "gemini-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.80),
                        reset_in_seconds: Some(7_200),
                        ..Default::default()
                    },
                ),
                (
                    "3p-5h".to_string(),
                    QuotaBucket {
                        remaining_fraction: Some(0.50),
                        reset_in_seconds: Some(3_600),
                        ..Default::default()
                    },
                ),
                (
                    "google_one_ai".to_string(),
                    QuotaBucket {
                        remaining_amount: Some(25),
                        ..Default::default()
                    },
                ),
            ]),
            history: BTreeMap::new(),
        };
        save_quota_snapshot(&cache_dir, &snap).unwrap();

        let path_env = env::join_paths([&bin_dir]).unwrap();
        let env = doctor_env(
            vec![("cli", cli_root), ("desktop", desk_root)],
            Some(&cache_dir),
            Some(path_env.as_os_str()),
            1_700_000_000,
        );
        let text = run_doctor(
            &dir.path().join("config.json"),
            &dir.path().join("settings.json"),
            &env,
        );
        assert!(
            text.contains("Tools:    git=found · curl=not found"),
            "text: {text}"
        );
        assert!(text.contains("Conversations (cli):"), "text: {text}");
        assert!(text.contains("Conversations (desktop):"), "text: {text}");
        assert!(
            text.contains("found, 1 conversation .db file"),
            "text: {text}"
        );
        assert!(
            text.contains("Quota:    cached hub rpc (2m ago) · tier=Ultra 5x · credits=25 [low]"),
            "text: {text}"
        );
        assert!(
            text.contains("Pools:    Gemini 5h 80% (1h58m) · Claude/3P 3p 5h 50% (58m)"),
            "text: {text}"
        );
    }

    #[test]
    fn doctor_prefers_live_reset_time_over_stale_reset_in_seconds_and_skips_agy_usage_for_api_key()
    {
        // 2026-11-18T12:00:00Z == 1_795_003_200.
        let now = 1_795_003_200u64 - 3_600;
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let snap = QuotaSnapshot {
            updated_at: now - 3_600,
            source: QuotaSource::Stdin,
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.75),
                    reset_in_seconds: Some(18_000),
                    reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        save_quota_snapshot(&cache_dir, &snap).unwrap();

        let (cfg_path, settings_path) = (
            dir.path().join("config.json"),
            dir.path().join("settings.json"),
        );
        let env = doctor_env(Vec::new(), Some(&cache_dir), None, now);
        let text = run_doctor(&cfg_path, &settings_path, &env);
        assert!(
            text.contains("Pools:    Gemini 5h 75% (1h)"),
            "text: {text}"
        );

        let empty_cache = dir.path().join("empty_cache");
        let mut api_key_env = doctor_env(Vec::new(), Some(&empty_cache), None, now);
        api_key_env.non_consumer_auth = Some("GEMINI_API_KEY");
        let text_api = run_doctor(&cfg_path, &settings_path, &api_key_env);
        assert!(
            text_api.contains("skipped agy usage (GEMINI_API_KEY active)"),
            "text_api: {text_api}"
        );
    }

    #[test]
    fn format_cli_server_state_reports_running_skew_and_stale() {
        let run = |v: &str| CliServerState::Running {
            pid: 4242,
            port: 39923,
            version: Some(v.into()),
            mode: Some("local".into()),
        };
        let fmt = |s| format_cli_server_state(&s, "1.6.0");
        let base = "running · pid 4242 · port 39923 · local · ";
        assert_eq!(
            fmt(run("1.5.29")),
            format!("{base}v1.5.29 [skew vs CLI 1.6.0]")
        );
        assert_eq!(fmt(run("1.6.0")), format!("{base}v1.6.0"));
        assert_eq!(
            fmt(CliServerState::Stale(12345)),
            "stale · pid 12345 not running"
        );
    }
}
