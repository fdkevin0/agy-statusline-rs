//! Symlink-safe bounded file reads, metadata helpers, and atomic file writes.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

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

fn check_non_symlink(
    path: &Path,
    valid_type: fn(&fs::FileType) -> bool,
) -> Result<fs::Metadata, BoundedReadError> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            BoundedReadError::Missing
        } else {
            BoundedReadError::Io(err)
        }
    })?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        Err(BoundedReadError::Symlink)
    } else if !valid_type(&ft) {
        Err(BoundedReadError::NotAFile)
    } else {
        Ok(meta)
    }
}

/// Returns `true` when `path` is an existing non-symlink directory.
pub(crate) fn is_real_dir(path: &Path) -> bool {
    check_non_symlink(path, fs::FileType::is_dir).is_ok()
}

/// Returns `true` when `path` is absent or an existing non-symlink regular file.
pub(crate) fn is_absent_or_real_file(path: &Path) -> bool {
    matches!(
        check_non_symlink(path, fs::FileType::is_file),
        Ok(_) | Err(BoundedReadError::Missing)
    )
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
        check_non_symlink(parent, fs::FileType::is_dir)?;
    }
    check_non_symlink(path, fs::FileType::is_file)
}

fn read_open_bounded(
    path: &Path,
    meta: &fs::Metadata,
    max_bytes: u64,
) -> io::Result<Result<Vec<u8>, u64>> {
    if meta.len() > max_bytes {
        return Ok(Err(meta.len()));
    }
    let file = fs::File::open(path)?;
    let cap = meta.len().min(max_bytes).min(64 * 1024) as usize;
    let mut bytes = Vec::with_capacity(cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Ok(Err(bytes.len() as u64));
    }
    Ok(Ok(bytes))
}

/// Reads a non-symlink regular file under a non-symlink parent directory up to `max_bytes`,
/// enforcing the size cap both via `symlink_metadata` and a bounded `Read::take(max_bytes + 1)`.
pub(crate) fn read_bounded_regular_file(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, fs::Metadata), BoundedReadError> {
    let meta = safe_regular_metadata(path)?;
    let bytes = read_open_bounded(path, &meta, max_bytes)
        .map_err(BoundedReadError::Io)?
        .map_err(BoundedReadError::Oversized)?;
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
    let bytes = read_open_bounded(path, &meta, max_bytes)?.map_err(|size| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} exceeds size limit ({size} > {max_bytes} bytes)",
                path.display(),
            ),
        )
    })?;
    String::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Extracts a file's modification time as signed Unix `(secs, nanos)`.
pub(crate) fn modified_timestamp(meta: &fs::Metadata) -> (i64, u32) {
    let Some(ts) = meta
        .modified()
        .ok()
        .and_then(|t| jiff::Timestamp::try_from(t).ok())
    else {
        return (0, 0);
    };
    let (secs, nanos) = (ts.as_second(), ts.subsec_nanosecond());
    // Convert jiff's truncated-toward-zero pre-epoch nanos to floored `(secs, 0..1e9)`.
    if nanos < 0 {
        (secs - 1, (1_000_000_000 + nanos) as u32)
    } else {
        (secs, nanos as u32)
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
    entries
        .flatten()
        .take(max_scan)
        .filter_map(|entry| {
            let name = entry.file_name();
            predicate(name.to_str()?).then_some(())?;
            let path = entry.path();
            let meta = check_non_symlink(&path, fs::FileType::is_file).ok()?;
            Some((modified_timestamp(&meta), path))
        })
        .collect()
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
/// Rejects non-regular targets (including symlinks resolving to directories or special files).
/// Reserved for authoritative user configuration (`settings.json`).
pub(crate) fn atomic_write_preserving_mode(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (target, meta) = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = fs::canonicalize(path)?;
            let meta = fs::metadata(&target)?;
            (target, Some(meta))
        }
        Ok(meta) => (path.to_path_buf(), Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (path.to_path_buf(), None),
        Err(e) => return Err(e),
    };
    if meta.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let perms = meta.as_ref().map(fs::Metadata::permissions);
    atomic_write_impl(&target, bytes, perms, true)
}

/// Atomically writes a regenerable cache file (`NamedTempFile` + `rename`, no `fsync`) to `path`,
/// preserving existing regular-file permissions and rejecting symlinked parents/targets or non-files.
pub(crate) fn atomic_write_cache(path: &Path, bytes: &[u8]) -> io::Result<()> {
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
pub(crate) fn set_file_mtime(path: &Path, unix_secs: u64) {
    use std::time::{Duration, UNIX_EPOCH};
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
        .unwrap();
}

#[cfg(test)]
pub(crate) fn bump_file_mtime(path: &Path, secs: u64) {
    let meta = fs::metadata(path).unwrap();
    let mtime = meta.modified().unwrap();
    let file = if meta.is_dir() {
        fs::File::open(path).unwrap()
    } else {
        fs::File::options().write(true).open(path).unwrap()
    };
    file.set_modified(mtime + std::time::Duration::from_secs(secs))
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_err_kind<T: std::fmt::Debug>(res: io::Result<T>, kind: io::ErrorKind) {
        assert_eq!(res.unwrap_err().kind(), kind);
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn atomic_write_creates_parents_and_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested/config.json");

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
        assert_eq!((bytes.as_slice(), meta.len()), (&b"12345"[..], 5));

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
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.json");
        fs::write(&target, b"old").unwrap();
        set_mode(&target, 0o600);

        atomic_write_preserving_mode(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(file_mode(&target), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_preserving_mode_replaces_symlink_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real_target = dotfiles.join("settings.json");
        fs::write(&real_target, b"initial").unwrap();
        set_mode(&real_target, 0o640);

        let link_path = dir.path().join("linked_settings.json");
        symlink(&real_target, &link_path).unwrap();

        atomic_write_preserving_mode(&link_path, b"updated").unwrap();
        assert!(fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&real_target).unwrap(), b"updated");
        assert_eq!(fs::read(&link_path).unwrap(), b"updated");
        assert_eq!(file_mode(&real_target), 0o640);

        let (bad_dir, bad_link) = (dotfiles.join("dir"), dir.path().join("link_dir"));
        fs::create_dir(&bad_dir).unwrap();
        symlink(&bad_dir, &bad_link).unwrap();
        let err = |p| atomic_write_preserving_mode(p, b"x").unwrap_err().kind();
        assert_eq!(err(&bad_dir), io::ErrorKind::InvalidInput);
        assert_eq!(err(&bad_link), io::ErrorKind::InvalidInput);
        assert!(bad_dir.is_dir());
    }

    #[test]
    fn read_bounded_file_to_string_enforces_size_missing_utf8_and_non_file_guards() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("cfg.json");
        fs::write(&file, "hello").unwrap();

        assert_eq!(read_bounded_file_to_string(&file, 5).unwrap(), "hello");
        assert_err_kind(
            read_bounded_file_to_string(&file, 4),
            io::ErrorKind::InvalidData,
        );
        assert_err_kind(
            read_bounded_file_to_string(&dir.path().join("missing.json"), 64),
            io::ErrorKind::NotFound,
        );

        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert_err_kind(
            read_bounded_file_to_string(&sub, 64),
            io::ErrorKind::InvalidInput,
        );

        let invalid_utf8 = dir.path().join("bad.bin");
        fs::write(&invalid_utf8, [0xff, 0xfe]).unwrap();
        assert_err_kind(
            read_bounded_file_to_string(&invalid_utf8, 64),
            io::ErrorKind::InvalidData,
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
        assert_err_kind(
            read_bounded_file_to_string(&link, 4),
            io::ErrorKind::InvalidData,
        );
    }

    #[test]
    fn atomic_write_cache_overwrites_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested/cache.json");

        atomic_write_cache(&target, b"v1").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v1");
        atomic_write_cache(&target, b"v2").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_cache_rejects_symlinks_and_preserves_mode_on_regular_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        fs::create_dir_all(&real_dir).unwrap();
        let regular = real_dir.join("cache.json");
        fs::write(&regular, b"old").unwrap();
        set_mode(&regular, 0o600);

        atomic_write_cache(&regular, b"new").unwrap();
        assert_eq!(fs::read(&regular).unwrap(), b"new");
        assert_eq!(file_mode(&regular), 0o600);

        let sentinel = dir.path().join("sentinel.json");
        fs::write(&sentinel, b"keep").unwrap();
        let link_file = real_dir.join("link.json");
        symlink(&sentinel, &link_file).unwrap();
        assert_err_kind(
            atomic_write_cache(&link_file, b"clobber"),
            io::ErrorKind::InvalidInput,
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");

        let link_dir = dir.path().join("sym_dir");
        symlink(&real_dir, &link_dir).unwrap();
        assert_err_kind(
            atomic_write_cache(&link_dir.join("new.json"), b"clobber"),
            io::ErrorKind::InvalidInput,
        );
    }
}
