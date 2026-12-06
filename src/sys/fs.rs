//! Symlink-safe bounded file reads, metadata helpers, and atomic file writes.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Error returned by symlink-safe, size-bounded regular-file inspection and reads.
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    /// Target file (or its parent directory) does not exist.
    Missing,
    /// Target file or its immediate parent directory is a symlink.
    Symlink,
    /// Target is not a regular file (or its immediate parent is not a directory).
    NotAFile,
    /// Regular file size exceeded the caller-supplied byte cap.
    Oversized(u64),
    /// Underlying filesystem I/O error.
    Io(io::Error),
}

/// Returns `fs::canonicalize(path)` when resolvable, falling back to `path` unchanged.
pub(crate) fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Returns `true` when `path` is an existing non-symlink directory.
pub(crate) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| {
        let ft = meta.file_type();
        !ft.is_symlink() && ft.is_dir()
    })
}

/// Returns `true` when `path` is absent or an existing non-symlink regular file.
pub(crate) fn is_absent_or_real_file(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let ft = meta.file_type();
            !ft.is_symlink() && ft.is_file()
        }
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    }
}

/// Returns `true` when `path`'s immediate parent (if any) is absent or a non-symlink directory,
/// and `path` itself is absent or a non-symlink regular file.
pub(crate) fn is_safe_cache_target(path: &Path) -> bool {
    matches!(
        safe_regular_metadata(path),
        Ok(_) | Err(BoundedReadError::Missing)
    )
}

/// Inspects `path` via `symlink_metadata`, rejecting symlinked immediate parent directories,
/// symlinked files, and non-regular files.
pub(crate) fn safe_regular_metadata(path: &Path) -> Result<fs::Metadata, BoundedReadError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(parent) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return Err(BoundedReadError::Symlink);
                }
                if !ft.is_dir() {
                    return Err(BoundedReadError::NotAFile);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(BoundedReadError::Missing);
            }
            Err(err) => return Err(BoundedReadError::Io(err)),
        }
    }

    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(BoundedReadError::Missing),
        Err(err) => return Err(BoundedReadError::Io(err)),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(BoundedReadError::Symlink);
    }
    if !ft.is_file() {
        return Err(BoundedReadError::NotAFile);
    }
    Ok(meta)
}

fn read_open_bounded(
    path: &Path,
    meta: &fs::Metadata,
    max_bytes: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    if meta.len() > max_bytes {
        return Err(BoundedReadError::Oversized(meta.len()));
    }
    let file = fs::File::open(path).map_err(BoundedReadError::Io)?;
    let cap = meta.len().min(max_bytes).min(64 * 1024) as usize;
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(BoundedReadError::Oversized(bytes.len() as u64));
    }
    Ok(bytes)
}

/// Reads a non-symlink regular file under a non-symlink parent directory up to `max_bytes`,
/// enforcing the size cap both via `symlink_metadata` and a bounded `Read::take(max_bytes + 1)`.
pub(crate) fn read_bounded_regular_file(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, fs::Metadata), BoundedReadError> {
    let meta = safe_regular_metadata(path)?;
    let bytes = read_open_bounded(path, &meta, max_bytes)?;
    Ok((bytes, meta))
}

/// Reads a regular file (following symlinks, e.g. Stow/Nix dotfiles) up to `max_bytes`
/// into a UTF-8 string.
///
/// Rejects non-regular targets (directories, FIFOs, sockets, devices) before opening
/// and enforces `max_bytes` via both `fs::metadata` and `Read::take(max_bytes + 1)`.
pub(crate) fn read_bounded_file_to_string(path: &Path, max_bytes: u64) -> io::Result<String> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let bytes = read_open_bounded(path, &meta, max_bytes).map_err(|err| match err {
        BoundedReadError::Oversized(size) => io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exceeds size limit ({size} > {max_bytes} bytes)",
                path.display(),
            ),
        ),
        BoundedReadError::Io(e) => e,
        BoundedReadError::Missing => io::Error::new(io::ErrorKind::NotFound, "file not found"),
        BoundedReadError::Symlink | BoundedReadError::NotAFile => io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ),
    })?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Extracts a file's modification time as signed Unix `(secs, nanos)`.
pub(crate) fn modified_timestamp(meta: &fs::Metadata) -> (i64, u32) {
    match meta.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => (
                i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
                d.subsec_nanos(),
            ),
            Err(e) => {
                let d = e.duration();
                let secs = i64::try_from(d.as_secs()).unwrap_or(i64::MAX);
                if d.subsec_nanos() == 0 {
                    (-secs, 0)
                } else {
                    (-secs.saturating_add(1), 1_000_000_000 - d.subsec_nanos())
                }
            }
        },
        Err(_) => (0, 0),
    }
}

/// Collects up to `max_scan` non-symlink regular files in `dir` whose UTF-8 filename matches
/// `predicate`, returning `(modified_timestamp, path)` pairs.
pub(crate) fn collect_regular_files_with_mtime(
    dir: &Path,
    max_scan: usize,
    mut predicate: impl FnMut(&str) -> bool,
) -> Vec<((i64, u32), PathBuf)> {
    if !is_real_dir(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for entry in entries.flatten().take(max_scan) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !predicate(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        matched.push((modified_timestamp(&meta), path));
    }
    matched
}

/// Removes the oldest files (ascending by mtime key) so at most `max_keep` remain.
pub(crate) fn evict_oldest_files<K: Ord>(mut files: Vec<(K, PathBuf)>, max_keep: usize) {
    if files.len() > max_keep {
        files.sort_by(|(a, _), (b, _)| a.cmp(b));
        let remove_count = files.len() - max_keep;
        for (_, path) in files.into_iter().take(remove_count) {
            let _ = fs::remove_file(path);
        }
    }
}

fn atomic_write_impl(
    target: &Path,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
    durable: bool,
) -> io::Result<()> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    if let Some(perms) = permissions {
        tmp.as_file().set_permissions(perms)?;
    }
    if durable {
        tmp.as_file().sync_all()?;
    }
    tmp.persist(target).map_err(|e| e.error)?;
    Ok(())
}

/// Durably and atomically writes `bytes` to `path` (`fsync` + `rename`), creating parent
/// directories as needed. Reserved for authoritative user configuration (`config.json`).
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_impl(path, bytes, None, true)
}

/// Durably and atomically writes `bytes` to `path` (`fsync` + `rename`), preserving existing
/// file permissions and replacing the canonical target when `path` is a symlink.
/// Reserved for authoritative user configuration (`settings.json`).
pub(crate) fn atomic_write_preserving_mode(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (target, permissions) = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = fs::canonicalize(path)?;
            let perms = fs::metadata(&target)?.permissions();
            (target, Some(perms))
        }
        Ok(meta) => (path.to_path_buf(), Some(meta.permissions())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (path.to_path_buf(), None),
        Err(e) => return Err(e),
    };
    atomic_write_impl(&target, bytes, permissions, true)
}

/// Atomically writes a regenerable cache file (`NamedTempFile` + `rename`, no `fsync`) to `path`,
/// rejecting symlinked parent directories, symlinked targets, and non-regular files.
pub(crate) fn atomic_write_cache(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if !is_safe_cache_target(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to write cache to unsafe target {}",
                path.display()
            ),
        ));
    }
    atomic_write_impl(path, bytes, None, false)
}

/// Atomically writes a regenerable cache file (`NamedTempFile` + `rename`, no `fsync`) while
/// preserving existing regular-file permissions and rejecting symlinks or non-regular files.
pub(crate) fn atomic_write_cache_preserving_mode(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let permissions = match safe_regular_metadata(path) {
        Ok(meta) => Some(meta.permissions()),
        Err(BoundedReadError::Missing | BoundedReadError::Oversized(_)) => None,
        Err(BoundedReadError::Symlink | BoundedReadError::NotAFile) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to write cache to unsafe target {}",
                    path.display()
                ),
            ));
        }
        Err(BoundedReadError::Io(err)) => return Err(err),
    };
    atomic_write_impl(path, bytes, permissions, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_creates_parents_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("config.json");

        atomic_write(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        atomic_write(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
    }

    #[test]
    fn read_bounded_regular_file_enforces_size_missing_and_non_file_guards() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.json");
        fs::write(&file, b"12345").unwrap();

        let (bytes, meta) = read_bounded_regular_file(&file, 5).unwrap();
        assert_eq!(bytes, b"12345");
        assert_eq!(meta.len(), 5);

        assert!(matches!(
            read_bounded_regular_file(&file, 4),
            Err(BoundedReadError::Oversized(5))
        ));
        assert!(matches!(
            read_bounded_regular_file(&dir.path().join("absent.json"), 64),
            Err(BoundedReadError::Missing)
        ));
        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(matches!(
            read_bounded_regular_file(&sub, 64),
            Err(BoundedReadError::NotAFile)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn safe_regular_metadata_and_read_reject_symlinked_file_and_parent() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let real_file = real_dir.join("cache.json");
        fs::write(&real_file, b"{}").unwrap();

        let link_file = real_dir.join("link.json");
        symlink(&real_file, &link_file).unwrap();
        assert!(matches!(
            safe_regular_metadata(&link_file),
            Err(BoundedReadError::Symlink)
        ));
        assert!(matches!(
            read_bounded_regular_file(&link_file, 64),
            Err(BoundedReadError::Symlink)
        ));
        assert!(!is_safe_cache_target(&link_file));

        let link_dir = dir.path().join("sym_dir");
        symlink(&real_dir, &link_dir).unwrap();
        let via_link_dir = link_dir.join("cache.json");
        assert!(matches!(
            safe_regular_metadata(&via_link_dir),
            Err(BoundedReadError::Symlink)
        ));
        assert!(matches!(
            read_bounded_regular_file(&via_link_dir, 64),
            Err(BoundedReadError::Symlink)
        ));
        assert!(!is_safe_cache_target(&via_link_dir));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserving_mode_keeps_existing_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, b"old").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();

        atomic_write_preserving_mode(&target, b"new").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"new");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserving_mode_replaces_symlink_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real_target = dotfiles.join("settings.json");
        fs::write(&real_target, b"initial").unwrap();
        fs::set_permissions(&real_target, fs::Permissions::from_mode(0o640)).unwrap();

        let link_path = dir.path().join("linked_settings.json");
        symlink(&real_target, &link_path).unwrap();

        atomic_write_preserving_mode(&link_path, b"updated").unwrap();

        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&real_target).unwrap(), b"updated");
        assert_eq!(fs::read(&link_path).unwrap(), b"updated");
        let mode = fs::metadata(&real_target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[test]
    fn read_bounded_file_to_string_enforces_size_missing_utf8_and_non_file_guards() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cfg.json");
        fs::write(&file, "hello").unwrap();

        assert_eq!(read_bounded_file_to_string(&file, 5).unwrap(), "hello");
        assert_eq!(
            read_bounded_file_to_string(&file, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_bounded_file_to_string(&dir.path().join("missing.json"), 64)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );

        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert_eq!(
            read_bounded_file_to_string(&sub, 64).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let invalid_utf8 = dir.path().join("bad.bin");
        fs::write(&invalid_utf8, [0xff, 0xfe]).unwrap();
        assert_eq!(
            read_bounded_file_to_string(&invalid_utf8, 64)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_bounded_file_to_string_follows_symlinks_and_enforces_cap() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        fs::write(&real, "{\"ok\":true}").unwrap();
        let link = dir.path().join("link.json");
        symlink(&real, &link).unwrap();

        assert_eq!(
            read_bounded_file_to_string(&link, 64).unwrap(),
            "{\"ok\":true}"
        );
        assert_eq!(
            read_bounded_file_to_string(&link, 4).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn atomic_write_cache_overwrites_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("cache.json");

        atomic_write_cache(&target, b"v1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");

        atomic_write_cache(&target, b"v2").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_cache_rejects_symlinks_and_preserves_mode_on_regular_file() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let regular = real_dir.join("cache.json");
        fs::write(&regular, b"old").unwrap();
        fs::set_permissions(&regular, fs::Permissions::from_mode(0o600)).unwrap();

        atomic_write_cache_preserving_mode(&regular, b"new").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&regular).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let sentinel = dir.path().join("sentinel.json");
        fs::write(&sentinel, b"keep").unwrap();
        let link_file = real_dir.join("link.json");
        symlink(&sentinel, &link_file).unwrap();
        assert_eq!(
            atomic_write_cache(&link_file, b"clobber")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            atomic_write_cache_preserving_mode(&link_file, b"clobber")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");

        let link_dir = dir.path().join("sym_dir");
        symlink(&real_dir, &link_dir).unwrap();
        assert_eq!(
            atomic_write_cache(&link_dir.join("new.json"), b"clobber")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            atomic_write_cache_preserving_mode(&link_dir.join("new.json"), b"clobber")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
