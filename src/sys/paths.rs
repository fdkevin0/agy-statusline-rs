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

fn xdg_dir_from(
    xdg_home: Option<OsString>,
    home: Option<PathBuf>,
    fallback: &str,
) -> Option<PathBuf> {
    non_empty_path(xdg_home)
        .or_else(|| home.map(|h| h.join(fallback)))
        .map(|base| base.join("agy-statusline"))
}

fn xdg_config_dir_from(xdg: Option<OsString>, home: Option<PathBuf>) -> io::Result<PathBuf> {
    xdg_dir_from(xdg, home, ".config").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither XDG_CONFIG_HOME nor HOME/USERPROFILE is set",
        )
    })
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
    xdg_dir_from(env::var_os("XDG_CACHE_HOME"), home_dir(), ".cache")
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
            Some("/home/alice".into())
        );
        assert_eq!(
            home_dir_from(Some(os("")), Some(os("/Users/alice"))),
            Some("/Users/alice".into())
        );
        assert_eq!(home_dir_from(Some(os("")), Some(os(""))), None);
        assert_eq!(home_dir_from(None, None), None);
    }

    #[test]
    fn resolves_xdg_config_and_cache_dirs() {
        let home = Some(PathBuf::from("/home/alice"));
        let cfg = |v, h| xdg_config_dir_from(v, h).unwrap();
        assert_eq!(
            cfg(Some(os("/xdg/cfg")), home.clone()),
            PathBuf::from("/xdg/cfg/agy-statusline")
        );
        assert_eq!(
            cfg(Some(os("")), home.clone()),
            PathBuf::from("/home/alice/.config/agy-statusline")
        );
        assert_eq!(
            xdg_config_dir_from(None, None).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        assert_eq!(
            xdg_dir_from(Some(os("/xdg/cache")), home.clone(), ".cache"),
            Some("/xdg/cache/agy-statusline".into())
        );
        assert_eq!(
            xdg_dir_from(Some(os("")), home, ".cache"),
            Some("/home/alice/.cache/agy-statusline".into())
        );
        assert_eq!(xdg_dir_from(None, None, ".cache"), None);
    }
}
