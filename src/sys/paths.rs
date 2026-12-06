//! XDG and user home directory resolution for `agy-statusline`.

use std::env;
use std::ffi::OsString;
use std::io;
use std::path::PathBuf;

fn non_empty_path(val: Option<OsString>) -> Option<PathBuf> {
    val.filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn home_dir_from(home: Option<OsString>, userprofile: Option<OsString>) -> Option<PathBuf> {
    non_empty_path(home).or_else(|| non_empty_path(userprofile))
}

fn xdg_config_dir_from(
    xdg_config_home: Option<OsString>,
    home: Option<PathBuf>,
) -> io::Result<PathBuf> {
    if let Some(xdg) = non_empty_path(xdg_config_home) {
        return Ok(xdg.join("agy-statusline"));
    }
    let home = home.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither XDG_CONFIG_HOME nor HOME/USERPROFILE is set",
        )
    })?;
    Ok(home.join(".config").join("agy-statusline"))
}

fn xdg_cache_dir_from(xdg_cache_home: Option<OsString>, home: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(xdg) = non_empty_path(xdg_cache_home) {
        return Some(xdg.join("agy-statusline"));
    }
    home.map(|h| h.join(".cache").join("agy-statusline"))
}

/// Resolves the user's home directory from `HOME` or `USERPROFILE`.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_from(env::var_os("HOME"), env::var_os("USERPROFILE"))
}

/// Resolves `$XDG_CONFIG_HOME/agy-statusline` or `<home>/.config/agy-statusline`.
pub fn xdg_config_dir() -> io::Result<PathBuf> {
    xdg_config_dir_from(env::var_os("XDG_CONFIG_HOME"), home_dir())
}

/// Resolves `$XDG_CACHE_HOME/agy-statusline` or `<home>/.cache/agy-statusline`.
pub fn xdg_cache_dir() -> Option<PathBuf> {
    xdg_cache_dir_from(env::var_os("XDG_CACHE_HOME"), home_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn resolves_home_with_fallback_and_ignores_empty() {
        assert_eq!(
            home_dir_from(Some(os("/home/alice")), Some(os("/Users/alice"))),
            Some(PathBuf::from("/home/alice")),
            "HOME takes precedence over USERPROFILE"
        );
        assert_eq!(
            home_dir_from(Some(os("")), Some(os("/Users/alice"))),
            Some(PathBuf::from("/Users/alice")),
            "empty HOME falls back to USERPROFILE"
        );
        assert_eq!(
            home_dir_from(Some(os("")), Some(os(""))),
            None,
            "empty HOME and USERPROFILE resolve to None"
        );
        assert_eq!(
            home_dir_from(None, None),
            None,
            "unset HOME and USERPROFILE resolve to None"
        );
    }

    #[test]
    fn resolves_xdg_config_and_cache_dirs() {
        let home = Some(PathBuf::from("/home/alice"));
        assert_eq!(
            xdg_config_dir_from(Some(os("/xdg/cfg")), home.clone()).unwrap(),
            PathBuf::from("/xdg/cfg/agy-statusline"),
            "explicit XDG_CONFIG_HOME should be honored"
        );
        assert_eq!(
            xdg_config_dir_from(Some(os("")), home.clone()).unwrap(),
            PathBuf::from("/home/alice/.config/agy-statusline"),
            "empty XDG_CONFIG_HOME falls back to <home>/.config"
        );
        assert_eq!(
            xdg_config_dir_from(None, None).unwrap_err().kind(),
            io::ErrorKind::NotFound,
            "missing both XDG_CONFIG_HOME and HOME returns NotFound"
        );

        assert_eq!(
            xdg_cache_dir_from(Some(os("/xdg/cache")), home.clone()),
            Some(PathBuf::from("/xdg/cache/agy-statusline")),
            "explicit XDG_CACHE_HOME should be honored"
        );
        assert_eq!(
            xdg_cache_dir_from(Some(os("")), home),
            Some(PathBuf::from("/home/alice/.cache/agy-statusline")),
            "empty XDG_CACHE_HOME falls back to <home>/.cache"
        );
        assert_eq!(
            xdg_cache_dir_from(None, None),
            None,
            "missing both XDG_CACHE_HOME and HOME returns None"
        );
    }
}
