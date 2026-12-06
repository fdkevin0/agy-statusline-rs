//! Centralized Antigravity (AGY) data, daemon, CLI, and settings path resolution.

use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use crate::sys::fs::canonical_or_self;
use crate::sys::paths::home_dir;

/// Expands a leading `~` or `~/` (and `~\` on Windows) against `home`.
///
/// Leaves empty strings, `~user/...` paths, and inputs with `home == None` unchanged.
fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return PathBuf::from(raw);
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest.trim_start_matches('/'));
    }
    #[cfg(windows)]
    if let Some(rest) = raw.strip_prefix("~\\") {
        return home.join(rest.trim_start_matches(['/', '\\']));
    }
    PathBuf::from(raw)
}

fn expand_tilde_os(raw: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let raw = raw.filter(|v| !v.is_empty())?;
    match raw.to_str() {
        Some(s) => Some(expand_tilde(s, home)),
        None => Some(PathBuf::from(raw)),
    }
}

fn classify_data_dir_source(path: &Path) -> &'static str {
    match path.file_name().and_then(OsStr::to_str) {
        Some("antigravity") => "desktop",
        _ => "cli",
    }
}

fn parse_data_dir_entries(raw: Option<&OsStr>, home: Option<&Path>) -> Vec<PathBuf> {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    match raw.to_str() {
        Some(s) => s
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| expand_tilde(entry, home))
            .collect(),
        None => vec![PathBuf::from(raw)],
    }
}

fn push_unique<T>(
    out: &mut Vec<T>,
    seen: &mut HashSet<PathBuf>,
    path: PathBuf,
    wrap: impl FnOnce(PathBuf) -> T,
) {
    if seen.insert(canonical_or_self(&path)) {
        out.push(wrap(path));
    }
}

/// Resolves all official AGY CLI, Desktop, and explicit custom data roots from explicit inputs,
/// deduplicating canonical/identical paths while preserving first-seen source priority
/// (`"cli"` before `"desktop"`).
fn roots_from(
    home: Option<&Path>,
    antigravity_data_dir: Option<&OsStr>,
    antigravity_cli_home: Option<&OsStr>,
) -> Vec<(&'static str, PathBuf)> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    let explicit_cli_home = expand_tilde_os(antigravity_cli_home, home);
    let has_explicit_cli_home = explicit_cli_home.is_some();

    if let Some(path) = explicit_cli_home {
        push_unique(&mut roots, &mut seen, path, |p| ("cli", p));
    }
    for path in parse_data_dir_entries(antigravity_data_dir, home) {
        let source = classify_data_dir_source(&path);
        push_unique(&mut roots, &mut seen, path, |p| (source, p));
    }
    if let Some(h) = home {
        let gemini = h.join(".gemini");
        if !has_explicit_cli_home {
            push_unique(&mut roots, &mut seen, gemini.join("antigravity-cli"), |p| {
                ("cli", p)
            });
        }
        push_unique(&mut roots, &mut seen, gemini.join("antigravity"), |p| {
            ("desktop", p)
        });
    }

    roots
}

/// Resolves all AGY data roots from `HOME`/`USERPROFILE`, `ANTIGRAVITY_CLI_HOME`,
/// and `ANTIGRAVITY_DATA_DIR`.
pub fn roots() -> Vec<(&'static str, PathBuf)> {
    let resolved_home = home_dir();
    let data_dir = env::var_os("ANTIGRAVITY_DATA_DIR");
    let cli_home = env::var_os("ANTIGRAVITY_CLI_HOME");
    roots_from(
        resolved_home.as_deref(),
        data_dir.as_deref(),
        cli_home.as_deref(),
    )
}

/// Resolves all candidate AGY `daemon/` directories from explicit environment inputs,
/// deduplicating canonical/identical paths while preserving priority order:
/// `$ANTIGRAVITY_CLI_HOME/daemon`, `$ANTIGRAVITY_DATA_DIR/*/daemon`, and
/// `<home>/.gemini/{antigravity-cli,antigravity,antigravity-ide}/daemon`.
pub fn daemon_dirs_from(
    home: Option<&Path>,
    antigravity_data_dir: Option<&OsStr>,
    antigravity_cli_home: Option<&OsStr>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();

    if let Some(cli_dir) = expand_tilde_os(antigravity_cli_home, home) {
        push_unique(&mut dirs, &mut seen, cli_dir.join("daemon"), |p| p);
    }
    for base in parse_data_dir_entries(antigravity_data_dir, home) {
        push_unique(&mut dirs, &mut seen, base.join("daemon"), |p| p);
    }
    if let Some(h) = home {
        let gemini = h.join(".gemini");
        for sub in ["antigravity-cli", "antigravity", "antigravity-ide"] {
            push_unique(&mut dirs, &mut seen, gemini.join(sub).join("daemon"), |p| p);
        }
    }

    dirs
}

/// Resolves all candidate AGY `daemon/` directories from `HOME`/`USERPROFILE`,
/// `ANTIGRAVITY_CLI_HOME`, and `ANTIGRAVITY_DATA_DIR`.
pub fn daemon_dirs() -> Vec<PathBuf> {
    let resolved_home = home_dir();
    let data_dir = env::var_os("ANTIGRAVITY_DATA_DIR");
    let cli_home = env::var_os("ANTIGRAVITY_CLI_HOME");
    daemon_dirs_from(
        resolved_home.as_deref(),
        data_dir.as_deref(),
        cli_home.as_deref(),
    )
}

fn cli_dir_from(antigravity_cli_home: Option<&OsStr>, home: Option<PathBuf>) -> Option<PathBuf> {
    expand_tilde_os(antigravity_cli_home, home.as_deref())
        .or_else(|| home.map(|h| h.join(".gemini").join("antigravity-cli")))
}

fn settings_path_from(cli_dir: Option<PathBuf>) -> io::Result<PathBuf> {
    let dir = cli_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither ANTIGRAVITY_CLI_HOME, HOME, nor USERPROFILE environment variable is set",
        )
    })?;
    Ok(dir.join("settings.json"))
}

/// Resolves the AGY CLI data directory (`ANTIGRAVITY_CLI_HOME`
/// or `<home>/.gemini/antigravity-cli`).
pub fn cli_dir() -> Option<PathBuf> {
    let cli_home = env::var_os("ANTIGRAVITY_CLI_HOME");
    cli_dir_from(cli_home.as_deref(), home_dir())
}

/// Returns the default AGY settings path (`<agy_cli_dir>/settings.json`).
///
/// Honors `ANTIGRAVITY_CLI_HOME` or `<home>/.gemini/antigravity-cli`.
pub fn settings_path() -> io::Result<PathBuf> {
    settings_path_from(cli_dir())
}

/// Returns `<home>/.gemini/antigravity-cli/settings.json` for a given home directory.
#[cfg(test)]
pub(crate) fn settings_path_for_home(home: &std::path::Path) -> PathBuf {
    home.join(".gemini")
        .join("antigravity-cli")
        .join("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn resolves_cli_dir_precedence() {
        let home = Some(PathBuf::from("/home/alice"));
        assert_eq!(
            cli_dir_from(Some(OsStr::new("/custom/cli")), home.clone()),
            Some(PathBuf::from("/custom/cli"))
        );
        assert_eq!(
            cli_dir_from(Some(OsStr::new("~/custom-cli")), home.clone()),
            Some(PathBuf::from("/home/alice/custom-cli"))
        );
        assert_eq!(
            cli_dir_from(Some(OsStr::new("")), home),
            Some(PathBuf::from("/home/alice/.gemini/antigravity-cli"))
        );
        assert_eq!(cli_dir_from(None, None), None);
    }

    #[test]
    fn expands_tilde_only_for_exact_or_separator_prefix() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde("~", Some(home)), PathBuf::from("/home/alice"));
        assert_eq!(
            expand_tilde("~/sub/dir", Some(home)),
            PathBuf::from("/home/alice/sub/dir")
        );
        assert_eq!(expand_tilde("~/", Some(home)), PathBuf::from("/home/alice"));
        assert_eq!(
            expand_tilde("~bob/sub", Some(home)),
            PathBuf::from("~bob/sub")
        );
        assert_eq!(expand_tilde("", Some(home)), PathBuf::from(""));
        assert_eq!(
            expand_tilde("/abs/path", Some(home)),
            PathBuf::from("/abs/path")
        );
        assert_eq!(expand_tilde("~/sub/dir", None), PathBuf::from("~/sub/dir"));
    }

    #[test]
    fn roots_from_expands_env_deduplicates_and_discovers_official_roots() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let data_cli = home.join("extra-data");
        let data_desk = home.join("extra").join("antigravity");
        fs::create_dir_all(&data_cli).unwrap();
        fs::create_dir_all(&data_desk).unwrap();

        let data_dir_val = OsStr::new(" ~/extra-data , , ~/extra/antigravity , ~/extra-data ");
        let roots = roots_from(Some(home), Some(data_dir_val), None);
        assert_eq!(
            roots,
            vec![
                ("cli", data_cli),
                ("desktop", data_desk),
                ("cli", home.join(".gemini").join("antigravity-cli")),
                ("desktop", home.join(".gemini").join("antigravity")),
            ]
        );

        // Explicit ANTIGRAVITY_CLI_HOME replaces the default `.gemini/antigravity-cli`
        // and wins `"cli"` priority over a matching desktop data dir.
        let shared_ag = home.join("shared").join("antigravity");
        fs::create_dir_all(&shared_ag).unwrap();

        let explicit_roots = roots_from(
            Some(home),
            Some(OsStr::new("~/shared/antigravity")),
            Some(shared_ag.as_os_str()),
        );
        assert_eq!(
            explicit_roots,
            vec![
                ("cli", shared_ag),
                ("desktop", home.join(".gemini").join("antigravity")),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn roots_from_deduplicates_canonical_targets_with_cli_priority() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        // Symlinked `.gemini/antigravity` pointing to `.gemini/antigravity-cli` deduplicates
        // to the canonical target while preserving `"cli"` source priority.
        let cli_dir = home.join(".gemini").join("antigravity-cli");
        let desk_dir = home.join(".gemini").join("antigravity");
        fs::create_dir_all(&cli_dir).unwrap();
        symlink(&cli_dir, &desk_dir).unwrap();

        let roots = roots_from(Some(home), None, None);
        assert_eq!(roots, vec![("cli", cli_dir)]);
    }

    #[test]
    fn daemon_dirs_from_discovers_and_deduplicates_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let custom_cli = home.join("custom-cli");
        let extra_data = home.join("extra-data");
        fs::create_dir_all(custom_cli.join("daemon")).unwrap();
        fs::create_dir_all(extra_data.join("daemon")).unwrap();

        let data_val = OsStr::new(" ~/extra-data , , ~/custom-cli ");
        let dirs = daemon_dirs_from(Some(home), Some(data_val), Some(custom_cli.as_os_str()));
        assert_eq!(
            dirs,
            vec![
                custom_cli.join("daemon"),
                extra_data.join("daemon"),
                home.join(".gemini").join("antigravity-cli").join("daemon"),
                home.join(".gemini").join("antigravity").join("daemon"),
                home.join(".gemini").join("antigravity-ide").join("daemon"),
            ]
        );
    }
}
