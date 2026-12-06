//! Configuration, runtime environment, AGY hook, storage, and live preview diagnostics (`doctor`).

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::agy::db::{is_safe_sqlite_file, is_valid_uuid};
use crate::agy::hub::{agy_usage_fallback_for, fetch_or_load_quota_snapshot_with, HubQuotaResult};
use crate::agy::paths::{resolve_agy_daemon_dirs, resolve_agy_roots};
use crate::agy::quota::view::{
    classify_credit_severity, format_quota_pct, summarize_quota_snapshot, CreditSeverity,
    QuotaCapacity, QuotaView,
};
use crate::agy::quota::{
    inspect_quota_snapshot_file, is_primary_ai_credits_key, SnapshotFileState,
};
use crate::agy::settings::read_settings_object;
use crate::config::layout::{try_load_layout_config, LayoutConfig};
use crate::stats::{inspect_pricing_cache, MODELS_DEV_CACHE_FILE};
use crate::statusline::render::write_statusline;
use crate::statusline::{sample_preview_git, sample_preview_metadata, sample_preview_payload};
use crate::sys::fmt::{format_duration_compact, sanitize_inline_text};
use crate::sys::process::{run_command_stdout_bounded, BoundedCommandError};
use crate::sys::time::unix_now_secs;

const AGY_VERSION_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_AGY_VERSION_BYTES: u64 = 4096;
const DEFAULT_PREVIEW_WIDTH: usize = 100;

#[derive(Debug)]
struct DoctorEnv<'a> {
    roots: Vec<(&'static str, PathBuf)>,
    daemon_dirs: Vec<PathBuf>,
    cache_dir: Option<&'a Path>,
    path_env: Option<&'a OsStr>,
    gemini_api_key_set: bool,
    now_unix_secs: u64,
    preview_width: usize,
    no_color: bool,
}

impl Default for DoctorEnv<'_> {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            daemon_dirs: Vec::new(),
            cache_dir: None,
            path_env: None,
            gemini_api_key_set: false,
            now_unix_secs: 0,
            preview_width: DEFAULT_PREVIEW_WIDTH,
            no_color: false,
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| {
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

fn extract_command_executable(cmd: &str) -> Option<String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for (idx, ch) in rest.char_indices() {
            if escaped {
                if ch != '"' && ch != '\\' {
                    out.push('\\');
                }
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                let after = &rest[idx + 1..];
                if !after.is_empty() && !after.starts_with(char::is_whitespace) {
                    return None;
                }
                return (!out.is_empty()).then_some(out);
            } else {
                out.push(ch);
            }
        }
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let (quoted, after) = rest.split_once('\'')?;
        if quoted.is_empty() || (!after.is_empty() && !after.starts_with(char::is_whitespace)) {
            return None;
        }
        return Some(quoted.to_string());
    }
    let trimmed_path = Path::new(trimmed);
    if trimmed_path.components().count() > 1 && is_executable_file(trimmed_path) {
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
        return is_executable_file(exe_path);
    }
    path_env.is_some_and(|paths| which::which_in(&exe, Some(paths), ".").is_ok())
}

fn format_version_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(sanitize_inline_text)
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| "unknown (empty output)".to_string())
}

fn probe_agy_version(path_env: Option<&OsStr>, timeout: Duration) -> String {
    let Some(paths) = path_env else {
        return "not found".to_string();
    };
    let Ok(agy_bin) = which::which_in("agy", Some(paths), ".") else {
        return "not found".to_string();
    };

    let mut cmd = Command::new(&agy_bin);
    cmd.arg("--version");
    match run_command_stdout_bounded(&mut cmd, timeout, MAX_AGY_VERSION_BYTES) {
        Ok(out) if out.status.is_some_and(|s| s.success()) => format_version_output(&out.stdout),
        Ok(out) if out.truncated && !out.stdout.is_empty() => format_version_output(&out.stdout),
        Ok(out) => match out.status {
            Some(status) => format!("unavailable ({status})"),
            None => "unavailable (truncated)".to_string(),
        },
        Err(BoundedCommandError::TimedOut) => "unavailable (timed out)".to_string(),
        Err(BoundedCommandError::Io(e)) => format!("unavailable ({e})"),
    }
}

fn count_safe_session_dbs(conv_dir: &Path) -> io::Result<usize> {
    let mut count = 0usize;
    for entry in fs::read_dir(conv_dir)?.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(stem) = name_str.strip_suffix(".db") else {
            continue;
        };
        if !is_valid_uuid(stem) {
            continue;
        }
        let path = entry.path();
        if entry
            .file_type()
            .is_ok_and(|ft| !ft.is_symlink() && ft.is_file())
            && is_safe_sqlite_file(&path)
        {
            count += 1;
        }
    }
    Ok(count)
}

fn inspect_conversations_dir(conv_dir: &Path) -> String {
    let meta = match fs::symlink_metadata(conv_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return "not found".to_string(),
        Err(e) => return format!("error: {e}"),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return "symlink (ignored)".to_string();
    }
    if !ft.is_dir() {
        return "not a directory".to_string();
    }
    let db_count = match count_safe_session_dbs(conv_dir) {
        Ok(count) => count,
        Err(e) => return format!("unreadable: {e}"),
    };
    let noun = if db_count == 1 { "file" } else { "files" };
    format!("found, {db_count} session .db {noun}")
}

fn probe_tool_presence(tool: &str, path_env: Option<&OsStr>) -> &'static str {
    if path_env.is_some_and(|paths| which::which_in(tool, Some(paths), ".").is_ok()) {
        "found"
    } else {
        "not found"
    }
}

fn format_quota_window_brief(view: &QuotaView) -> String {
    let metric = match view.capacity {
        QuotaCapacity::Credits(amt) => amt.to_string(),
        QuotaCapacity::Percent { remaining_pct, .. } => format_quota_pct(remaining_pct),
    };
    let mut out = format!("{} {metric}", view.label);
    if let Some(ref reset) = view.reset_compact {
        out.push_str(" (");
        out.push_str(reset);
        out.push(')');
    }
    out
}

fn format_credit_severity_tag(severity: CreditSeverity) -> &'static str {
    match severity {
        CreditSeverity::Ok => "",
        CreditSeverity::Low => " [low]",
        CreditSeverity::Critical => " [empty]",
    }
}

fn write_quota_section<W: Write>(env: &DoctorEnv<'_>, out: &mut W) -> io::Result<()> {
    let usage_fallback = agy_usage_fallback_for(env.gemini_api_key_set, env.path_env);
    let hub_result: Option<HubQuotaResult> =
        if !env.daemon_dirs.is_empty() || env.cache_dir.is_some() || env.path_env.is_some() {
            fetch_or_load_quota_snapshot_with(
                &env.daemon_dirs,
                env.cache_dir,
                env.now_unix_secs,
                false,
                usage_fallback,
            )
        } else {
            None
        };

    let Some(res) = hub_result else {
        let missing_msg = if env.gemini_api_key_set {
            "skipped agy usage (GEMINI_API_KEY active), no cached snapshot"
        } else {
            "no active Hub daemon, no cached snapshot"
        };
        let detail = match env.cache_dir.map(inspect_quota_snapshot_file) {
            Some(SnapshotFileState::Symlink) => "snapshot symlink (ignored)".to_string(),
            Some(SnapshotFileState::NotAFile) => "snapshot not a file".to_string(),
            Some(SnapshotFileState::Oversized(n)) => format!("snapshot oversized ({n}B)"),
            Some(SnapshotFileState::Invalid(msg)) => {
                format!("snapshot invalid: {}", sanitize_inline_text(&msg))
            }
            Some(SnapshotFileState::Missing | SnapshotFileState::Loaded(_)) => {
                missing_msg.to_string()
            }
            None if env.gemini_api_key_set => {
                "skipped agy usage (GEMINI_API_KEY active), cache dir unavailable".to_string()
            }
            None => "no active Hub daemon, cache dir unavailable".to_string(),
        };
        writeln!(out, "Quota:    unavailable [{detail}]")?;
        return Ok(());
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
        let sev = classify_credit_severity(credits);
        header_parts.push(format!(
            "credits={credits}{}",
            format_credit_severity_tag(sev)
        ));
    }
    writeln!(out, "Quota:    {}", header_parts.join(" · "))?;

    let summary = summarize_quota_snapshot(snap, env.now_unix_secs);
    let mut pool_parts = Vec::new();
    for pool in &summary.pools {
        let mut windows = Vec::new();
        if let Some(ref short) = pool.short_window {
            windows.push(format_quota_window_brief(short));
        }
        if let Some(ref long) = pool.long_window {
            windows.push(format_quota_window_brief(long));
        }
        if !windows.is_empty() {
            pool_parts.push(format!("{} {}", pool.name, windows.join(", ")));
        }
    }
    for credit in &summary.credits {
        // Avoid duplicating `google_one_ai`/`ai_credits` when already displayed in the `Quota:` header.
        if snap.ai_credits.is_some() && is_primary_ai_credits_key(&credit.key) {
            continue;
        }
        pool_parts.push(format!(
            "{} {}{}",
            credit.label,
            credit.remaining_amount,
            format_credit_severity_tag(credit.severity)
        ));
    }

    if !pool_parts.is_empty() {
        writeln!(out, "Pools:    {}", pool_parts.join(" · "))?;
    }
    Ok(())
}

fn collect_doctor_roots(settings_path: &Path) -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();

    if let Some(parent) = settings_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let owned = parent.to_path_buf();
        let key = fs::canonicalize(&owned).unwrap_or_else(|_| owned.clone());
        if seen.insert(key) {
            roots.push(("cli", owned));
        }
    }

    for (source, root) in resolve_agy_roots() {
        let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        if seen.insert(key) {
            roots.push((source, root));
        }
    }

    roots
}

fn run_doctor_with<W: Write>(
    config_path: &Path,
    settings_path: &Path,
    env: &DoctorEnv<'_>,
    out: &mut W,
) -> io::Result<()> {
    writeln!(out, "agy-statusline v{}", env!("CARGO_PKG_VERSION"))?;

    let (mut cfg, cfg_state) = match try_load_layout_config(config_path) {
        Ok(cfg) => (cfg, "custom file".into()),
        Err(e) => {
            let state = match e.kind() {
                io::ErrorKind::NotFound => "not found (using built-in defaults)".into(),
                io::ErrorKind::InvalidData => {
                    format!("invalid config: {e} (using built-in defaults)")
                }
                _ => format!("unreadable config: {e} (using built-in defaults)"),
            };
            (LayoutConfig::default(), state)
        }
    };
    cfg.no_color = env.no_color;
    writeln!(out, "Config:   {} [{cfg_state}]", config_path.display())?;
    writeln!(
        out,
        "Active:   style={} · theme={} · glyphs={} · stack={}",
        cfg.style.name(),
        cfg.theme.name(),
        cfg.glyph_mode.name(),
        cfg.stack_with_default
    )?;
    writeln!(
        out,
        "NO_COLOR: {}",
        if env.no_color { "active" } else { "unset" }
    )?;

    writeln!(
        out,
        "AGY CLI:  {}",
        probe_agy_version(env.path_env, AGY_VERSION_TIMEOUT)
    )?;
    writeln!(
        out,
        "Tools:    git={} · curl={}",
        probe_tool_presence("git", env.path_env),
        probe_tool_presence("curl", env.path_env)
    )?;

    match read_settings_object(settings_path, false) {
        Ok(root) => match root.get("statusLine").and_then(Value::as_object) {
            Some(sl) => {
                let cmd_opt = sl.get("command").and_then(Value::as_str);
                let cmd = cmd_opt.unwrap_or("<missing>");
                let enabled = sl.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                let stack = sl
                    .get("stack_with_default")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cmd_exists =
                    cmd_opt.is_some_and(|c| command_executable_exists_in_path(c, env.path_env));
                writeln!(
                    out,
                    "AGY Hook: {} [enabled={enabled}, stack={stack}, bin_exists={cmd_exists}]",
                    settings_path.display()
                )?;
                writeln!(out, "Command:  {cmd}")?;
            }
            None => {
                writeln!(
                    out,
                    "AGY Hook: {} [missing statusLine entry — run `agy-statusline apply`]",
                    settings_path.display()
                )?;
            }
        },
        Err(e) => {
            writeln!(out, "AGY Hook: {} [error: {e}]", settings_path.display())?;
        }
    }

    if env.roots.is_empty() {
        writeln!(out, "Sessions: unavailable [AGY data roots unresolved]")?;
    } else {
        for (source, root) in &env.roots {
            let conv_dir = root.join("conversations");
            let state = inspect_conversations_dir(&conv_dir);
            writeln!(out, "Sessions ({source}): {} [{state}]", conv_dir.display())?;
        }
    }

    match env.cache_dir {
        Some(dir) => {
            let pricing_path = dir.join(MODELS_DEV_CACHE_FILE);
            let pricing_state = inspect_pricing_cache(dir, env.now_unix_secs);
            writeln!(
                out,
                "Pricing:  {} [{pricing_state}]",
                pricing_path.display()
            )?;
        }
        None => {
            writeln!(
                out,
                "Pricing:  unavailable [neither XDG_CACHE_HOME nor HOME is set]"
            )?;
        }
    }

    write_quota_section(env, out)?;

    writeln!(out, "Preview:")?;
    let sample = sample_preview_payload(env.preview_width);
    let meta = sample_preview_metadata();
    let git = sample_preview_git();
    write_statusline(&sample, &meta, &git, &cfg, out)?;
    Ok(())
}

/// Inspects XDG config, runtime environment, AGY `settings.json` wiring, local
/// AGY/cache storage, optional `agy --version`, `git`/`curl`, live Hub RPC / cached
/// quota status, and prints a live sample preview.
pub fn run_doctor<W: Write>(
    config_path: &Path,
    settings_path: &Path,
    cache_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    no_color: bool,
    out: &mut W,
) -> io::Result<()> {
    let preview_width = crossterm::terminal::size()
        .ok()
        .map_or(DEFAULT_PREVIEW_WIDTH, |(w, _)| {
            usize::from(w).clamp(40, 120)
        });
    let gemini_api_key_set =
        std::env::var_os("GEMINI_API_KEY").is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let doctor_env = DoctorEnv {
        roots: collect_doctor_roots(settings_path),
        daemon_dirs: resolve_agy_daemon_dirs(),
        cache_dir,
        path_env,
        gemini_api_key_set,
        now_unix_secs: unix_now_secs(),
        preview_width,
        no_color,
    };
    run_doctor_with(config_path, settings_path, &doctor_env, out)
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    use crate::agy::paths::agy_settings_path_for_home;
    use crate::agy::settings::apply_statusline_config;
    use crate::stats::DEFAULT_PRICING_TTL_SECS;

    #[cfg(windows)]
    const FAKE_BIN_NAME: &str = "agy-statusline-fake.exe";
    #[cfg(not(windows))]
    const FAKE_BIN_NAME: &str = "agy-statusline-fake";

    #[test]
    fn doctor_reports_config_settings_and_preview() {
        let home = tempfile::tempdir().unwrap();
        let cfg_path = home.path().join("config.json");
        let settings = agy_settings_path_for_home(home.path());
        let cache_dir = home.path().join("cache");
        apply_statusline_config(&settings, Path::new("/nonexistent/agy-statusline"), false)
            .unwrap();

        let doctor_env = DoctorEnv {
            roots: vec![("cli", settings.parent().unwrap().to_path_buf())],
            daemon_dirs: Vec::new(),
            cache_dir: Some(&cache_dir),
            path_env: None,
            gemini_api_key_set: false,
            now_unix_secs: 1_700_000_000,
            preview_width: DEFAULT_PREVIEW_WIDTH,
            no_color: true,
        };
        let mut out = Vec::new();
        run_doctor_with(&cfg_path, &settings, &doctor_env, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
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
        let space_dir = home.path().join("dir with spaces");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&space_dir).unwrap();

        let bin_path = bin_dir.join(FAKE_BIN_NAME);
        let spaced_path = space_dir.join("agy-statusline-spaced");
        fs::write(&bin_path, b"").unwrap();
        fs::write(&spaced_path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&spaced_path, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let path_env = env::join_paths([&bin_dir]).unwrap();

        // Explicit path with CLI arguments.
        let with_args = format!("{} --no-color --style minimal", bin_path.display());
        assert!(command_executable_exists_in_path(&with_args, None));

        // Direct path containing spaces.
        assert!(command_executable_exists_in_path(
            &spaced_path.to_string_lossy(),
            None
        ));

        // Bare command resolved via PATH (with and without args).
        assert!(command_executable_exists_in_path(
            "agy-statusline-fake",
            Some(path_env.as_os_str())
        ));
        assert!(command_executable_exists_in_path(
            "agy-statusline-fake --no-color",
            Some(path_env.as_os_str())
        ));

        // Missing bare command and missing explicit path.
        assert!(!command_executable_exists_in_path(
            "definitely-nonexistent-bin",
            Some(path_env.as_os_str())
        ));
        assert!(!command_executable_exists_in_path(
            "/nonexistent/agy-statusline --no-color",
            Some(path_env.as_os_str())
        ));

        // Also verify run_doctor_with reports bin_exists=true for command-with-args.
        let cfg_path = home.path().join("config.json");
        let settings = agy_settings_path_for_home(home.path());
        apply_statusline_config(&settings, Path::new(&with_args), false).unwrap();
        let doctor_env = DoctorEnv {
            roots: vec![("cli", settings.parent().unwrap().to_path_buf())],
            daemon_dirs: Vec::new(),
            cache_dir: None,
            path_env: Some(path_env.as_os_str()),
            gemini_api_key_set: false,
            now_unix_secs: 1_700_000_000,
            preview_width: DEFAULT_PREVIEW_WIDTH,
            no_color: true,
        };
        let mut out = Vec::new();
        run_doctor_with(&cfg_path, &settings, &doctor_env, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("bin_exists=true"));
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
            "found, 1 session .db file"
        );

        let sym_conv = dir.path().join("sym_conv");
        symlink(&real_conv, &sym_conv).unwrap();
        assert_eq!(inspect_conversations_dir(&sym_conv), "symlink (ignored)");
    }

    #[test]
    fn command_executable_lookup_supports_quoted_paths_with_spaces_and_args() {
        let dir = tempfile::tempdir().unwrap();
        let space_dir = dir.path().join("my tools");
        fs::create_dir_all(&space_dir).unwrap();
        let spaced_bin = space_dir.join(FAKE_BIN_NAME);
        fs::write(&spaced_bin, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&spaced_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let double_quoted = format!("\"{}\" --no-color", spaced_bin.display());
        let single_quoted = format!("'{}' --style minimal", spaced_bin.display());
        assert!(command_executable_exists_in_path(&double_quoted, None));
        assert!(command_executable_exists_in_path(&single_quoted, None));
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
        let space_dir = dir.path().join("dir with spaces");
        fs::create_dir_all(&space_dir).unwrap();
        let plain_file = space_dir.join("not-executable");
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
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let agy_bin = dir.path().join("agy");
        fs::write(
            &agy_bin,
            "#!/bin/sh\nprintf '1.9.9\\n'\nwhile printf '0123456789abcdef'; do :; done\n",
        )
        .unwrap();
        fs::set_permissions(&agy_bin, fs::Permissions::from_mode(0o755)).unwrap();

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
            format!(
                r#"{{"fetched_at": {}, "models": {{"gemini-2.5-pro": {{}}, "claude-sonnet": {{}}}}}}"#,
                now - 60
            ),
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

    #[cfg(unix)]
    #[test]
    fn inspect_pricing_cache_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        fs::write(&target, r#"{"fetched_at": 100, "models": {}}"#).unwrap();
        symlink(&target, dir.path().join(MODELS_DEV_CACHE_FILE)).unwrap();

        assert_eq!(inspect_pricing_cache(dir.path(), 100), "symlink (ignored)");
    }

    #[test]
    fn doctor_reports_multi_root_sessions_tools_and_cached_quota_snapshot() {
        use std::collections::BTreeMap;

        use crate::agy::quota::{save_quota_snapshot, QuotaSnapshot, QuotaSource};
        use crate::statusline::QuotaBucket;

        let dir = tempfile::tempdir().unwrap();
        let cli_root = dir.path().join("cli_root");
        let desk_root = dir.path().join("desk_root");
        let cache_dir = dir.path().join("cache");
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(cli_root.join("conversations")).unwrap();
        fs::create_dir_all(desk_root.join("conversations")).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(
            desk_root
                .join("conversations")
                .join("11111111-1111-4111-8111-111111111111.db"),
            b"db",
        )
        .unwrap();

        let git_bin = bin_dir.join("git");
        fs::write(&git_bin, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&git_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }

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
        let doctor_env = DoctorEnv {
            roots: vec![("cli", cli_root), ("desktop", desk_root)],
            daemon_dirs: Vec::new(),
            cache_dir: Some(&cache_dir),
            path_env: Some(path_env.as_os_str()),
            gemini_api_key_set: false,
            now_unix_secs: 1_700_000_000,
            preview_width: DEFAULT_PREVIEW_WIDTH,
            no_color: true,
        };
        let mut out = Vec::new();
        run_doctor_with(
            &dir.path().join("config.json"),
            &dir.path().join("settings.json"),
            &doctor_env,
            &mut out,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("Tools:    git=found · curl=not found"),
            "missing tools summary: {text}"
        );
        assert!(
            text.contains("Sessions (cli):"),
            "missing cli sessions line: {text}"
        );
        assert!(
            text.contains("Sessions (desktop):"),
            "missing desktop sessions line: {text}"
        );
        assert!(
            text.contains("found, 1 session .db file"),
            "missing session db count: {text}"
        );
        assert!(
            text.contains("Quota:    cached hub rpc (2m ago) · tier=Ultra 5x · credits=25 [low]"),
            "missing quota header: {text}"
        );
        assert!(
            text.contains("Pools:    Gemini 5h 80% (1h58m) · Claude/3P 3p 5h 50% (58m)"),
            "expected snapshot-aged countdowns in pools line: {text}"
        );
    }

    #[test]
    fn doctor_prefers_live_reset_time_over_stale_reset_in_seconds_and_skips_agy_usage_for_api_key()
    {
        use std::collections::BTreeMap;

        use crate::agy::quota::{save_quota_snapshot, QuotaSnapshot, QuotaSource};
        use crate::statusline::QuotaBucket;

        // 2026-11-18T12:00:00Z == 1_795_003_200.
        let now = 1_795_003_200u64 - 3_600;
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("cache");
        let snap = QuotaSnapshot {
            updated_at: now - 3_600,
            source: QuotaSource::Stdin,
            quota: BTreeMap::from([(
                "gemini-5h".to_string(),
                QuotaBucket {
                    remaining_fraction: Some(0.75),
                    // Stale 5h countdown captured earlier; absolute reset_time is only 1h from now.
                    reset_in_seconds: Some(18_000),
                    reset_time: Some("2026-11-18T12:00:00Z".to_string()),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        };
        save_quota_snapshot(&cache_dir, &snap).expect("save snapshot");

        let doctor_env = DoctorEnv {
            cache_dir: Some(&cache_dir),
            now_unix_secs: now,
            no_color: true,
            ..Default::default()
        };
        let mut out = Vec::new();
        run_doctor_with(
            &dir.path().join("config.json"),
            &dir.path().join("settings.json"),
            &doctor_env,
            &mut out,
        )
        .expect("run_doctor_with");
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("Pools:    Gemini 5h 75% (1h)"),
            "doctor must compute live countdown from reset_time rather than frozen reset_in_seconds: {text}"
        );

        // With GEMINI_API_KEY active and no cached snapshot, doctor reports skipped agy usage cleanly.
        let empty_cache = dir.path().join("empty_cache");
        let api_key_env = DoctorEnv {
            cache_dir: Some(&empty_cache),
            gemini_api_key_set: true,
            now_unix_secs: now,
            no_color: true,
            ..Default::default()
        };
        let mut out_api = Vec::new();
        run_doctor_with(
            &dir.path().join("config.json"),
            &dir.path().join("settings.json"),
            &api_key_env,
            &mut out_api,
        )
        .expect("run_doctor_with under GEMINI_API_KEY");
        let text_api = String::from_utf8(out_api).expect("utf8");
        assert!(
            text_api.contains("skipped agy usage (GEMINI_API_KEY active)"),
            "doctor should note skipped agy usage when GEMINI_API_KEY is active: {text_api}"
        );
    }
}
