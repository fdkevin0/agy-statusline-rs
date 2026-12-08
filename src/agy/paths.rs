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
    Some(
        raw.to_str()
            .map_or_else(|| PathBuf::from(raw), |s| expand_tilde(s, home)),
    )
}

fn parse_data_dir_entries(raw: Option<&OsStr>, home: Option<&Path>) -> Vec<PathBuf> {
    let Some(raw) = raw.filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    raw.to_str().map_or_else(
        || vec![PathBuf::from(raw)],
        |s| {
            s.split(',')
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .map(|e| expand_tilde(e, home))
                .collect()
        },
    )
}

fn walk_priority_roots(
    home: Option<&Path>,
    data_dir: Option<&OsStr>,
    cli_home: Option<&OsStr>,
    default_subs: &[(&'static str, &'static str)],
    skip_default_cli: bool,
    suffix: Option<&str>,
) -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |tag: &'static str, mut path: PathBuf| {
        if let Some(sub) = suffix {
            path = path.join(sub);
        }
        if seen.insert(canonical_or_self(&path)) {
            out.push((tag, path));
        }
    };

    let explicit_cli = expand_tilde_os(cli_home, home);
    let has_explicit_cli = explicit_cli.is_some();
    if let Some(p) = explicit_cli {
        push("cli", p);
    }
    for p in parse_data_dir_entries(data_dir, home) {
        let tag = match p.file_name().and_then(OsStr::to_str) {
            Some("antigravity") => "desktop",
            _ => "cli",
        };
        push(tag, p);
    }
    if let Some(gemini) = home.map(|h| h.join(".gemini")) {
        for &(tag, sub) in default_subs {
            if !(skip_default_cli && has_explicit_cli && sub == "antigravity-cli") {
                push(tag, gemini.join(sub));
            }
        }
    }
    out
}

fn with_env_inputs<T>(f: impl FnOnce(Option<&Path>, Option<&OsStr>, Option<&OsStr>) -> T) -> T {
    let (home, data_dir, cli_home) = (
        home_dir(),
        env::var_os("ANTIGRAVITY_DATA_DIR"),
        env::var_os("ANTIGRAVITY_CLI_HOME"),
    );
    f(home.as_deref(), data_dir.as_deref(), cli_home.as_deref())
}

/// Resolves all official AGY CLI, Desktop, and explicit custom data roots from explicit inputs,
/// deduplicating canonical/identical paths while preserving first-seen source priority
/// (`"cli"` before `"desktop"`).
fn roots_from(
    home: Option<&Path>,
    antigravity_data_dir: Option<&OsStr>,
    antigravity_cli_home: Option<&OsStr>,
) -> Vec<(&'static str, PathBuf)> {
    walk_priority_roots(
        home,
        antigravity_data_dir,
        antigravity_cli_home,
        &[("cli", "antigravity-cli"), ("desktop", "antigravity")],
        true,
        None,
    )
}

/// Resolves all AGY data roots from `HOME`/`USERPROFILE`, `ANTIGRAVITY_CLI_HOME`,
/// and `ANTIGRAVITY_DATA_DIR`.
pub fn roots() -> Vec<(&'static str, PathBuf)> {
    with_env_inputs(roots_from)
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
    walk_priority_roots(
        home,
        antigravity_data_dir,
        antigravity_cli_home,
        &[
            ("cli", "antigravity-cli"),
            ("desktop", "antigravity"),
            ("cli", "antigravity-ide"),
        ],
        false,
        Some("daemon"),
    )
    .into_iter()
    .map(|(_, p)| p)
    .collect()
}

/// Resolves all candidate AGY `daemon/` directories from `HOME`/`USERPROFILE`,
/// `ANTIGRAVITY_CLI_HOME`, and `ANTIGRAVITY_DATA_DIR`.
pub fn daemon_dirs() -> Vec<PathBuf> {
    with_env_inputs(daemon_dirs_from)
}

fn cli_dir_from(antigravity_cli_home: Option<&OsStr>, home: Option<PathBuf>) -> Option<PathBuf> {
    expand_tilde_os(antigravity_cli_home, home.as_deref())
        .or_else(|| home.map(|h| h.join(".gemini").join("antigravity-cli")))
}

/// Resolves the AGY CLI data directory (`ANTIGRAVITY_CLI_HOME`
/// or `<home>/.gemini/antigravity-cli`).
pub fn cli_dir() -> Option<PathBuf> {
    cli_dir_from(env::var_os("ANTIGRAVITY_CLI_HOME").as_deref(), home_dir())
}

/// Returns the default AGY settings path (`<agy_cli_dir>/settings.json`).
///
/// Honors `ANTIGRAVITY_CLI_HOME` or `<home>/.gemini/antigravity-cli`.
pub fn settings_path() -> io::Result<PathBuf> {
    cli_dir()
        .map(|dir| dir.join("settings.json"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither ANTIGRAVITY_CLI_HOME, HOME, nor USERPROFILE environment variable is set",
            )
        })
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

    fn pb(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn mkdir(base: &Path, rel: &str) -> PathBuf {
        let p = base.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn resolves_cli_dir_precedence() {
        let home = Some(pb("/home/alice"));
        assert_eq!(
            cli_dir_from(Some(OsStr::new("/custom/cli")), home.clone()),
            Some(pb("/custom/cli"))
        );
        assert_eq!(
            cli_dir_from(Some(OsStr::new("~/custom-cli")), home.clone()),
            Some(pb("/home/alice/custom-cli"))
        );
        assert_eq!(
            cli_dir_from(Some(OsStr::new("")), home),
            Some(pb("/home/alice/.gemini/antigravity-cli"))
        );
        assert_eq!(cli_dir_from(None, None), None);
    }

    #[test]
    fn expands_tilde_only_for_exact_or_separator_prefix() {
        let home = Path::new("/home/alice");
        assert_eq!(expand_tilde("~", Some(home)), pb("/home/alice"));
        assert_eq!(
            expand_tilde("~/sub/dir", Some(home)),
            pb("/home/alice/sub/dir")
        );
        assert_eq!(expand_tilde("~/", Some(home)), pb("/home/alice"));
        assert_eq!(expand_tilde("~bob/sub", Some(home)), pb("~bob/sub"));
        assert_eq!(expand_tilde("", Some(home)), pb(""));
        assert_eq!(expand_tilde("/abs/path", Some(home)), pb("/abs/path"));
        assert_eq!(expand_tilde("~/sub/dir", None), pb("~/sub/dir"));
    }

    #[test]
    fn roots_from_expands_env_deduplicates_and_discovers_official_roots() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let data_cli = mkdir(home, "extra-data");
        let data_desk = mkdir(home, "extra/antigravity");

        let data_dir_val = OsStr::new(" ~/extra-data , , ~/extra/antigravity , ~/extra-data ");
        assert_eq!(
            roots_from(Some(home), Some(data_dir_val), None),
            vec![
                ("cli", data_cli),
                ("desktop", data_desk),
                ("cli", home.join(".gemini/antigravity-cli")),
                ("desktop", home.join(".gemini/antigravity")),
            ]
        );

        // Explicit ANTIGRAVITY_CLI_HOME replaces the default `.gemini/antigravity-cli`
        // and wins `"cli"` priority over a matching desktop data dir.
        let shared_ag = mkdir(home, "shared/antigravity");
        assert_eq!(
            roots_from(
                Some(home),
                Some(OsStr::new("~/shared/antigravity")),
                Some(shared_ag.as_os_str())
            ),
            vec![
                ("cli", shared_ag),
                ("desktop", home.join(".gemini/antigravity"))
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
        let cli_dir = mkdir(home, ".gemini/antigravity-cli");
        symlink(&cli_dir, home.join(".gemini/antigravity")).unwrap();

        assert_eq!(roots_from(Some(home), None, None), vec![("cli", cli_dir)]);
    }

    #[test]
    fn daemon_dirs_from_discovers_and_deduplicates_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();

        let custom_daemon = mkdir(home, "custom-cli/daemon");
        let extra_daemon = mkdir(home, "extra-data/daemon");
        let custom_cli = home.join("custom-cli");

        let data_val = OsStr::new(" ~/extra-data , , ~/custom-cli ");
        assert_eq!(
            daemon_dirs_from(Some(home), Some(data_val), Some(custom_cli.as_os_str())),
            vec![
                custom_daemon,
                extra_daemon,
                home.join(".gemini/antigravity-cli/daemon"),
                home.join(".gemini/antigravity/daemon"),
                home.join(".gemini/antigravity-ide/daemon"),
            ]
        );
    }
}
