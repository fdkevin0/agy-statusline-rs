//! Pure-Rust Git branch/worktree probing, VCS common-root resolution, and bounded, cached diff statistics.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::sys::fs::{
    atomic_write_cache, canonical_or_self, collect_regular_files_with_mtime, evict_oldest_files,
    is_real_dir, modified_timestamp, read_bounded_file_to_string, read_bounded_regular_file,
};
use crate::sys::process::run_command_stdout_bounded;
use crate::sys::time::{unix_now_secs, SECS_PER_DAY, SECS_PER_HOUR};

const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_millis(250);
const DEFAULT_DIFF_CACHE_TTL_SECS: u64 = 3;
const MAX_GIT_METADATA_FILE_BYTES: u64 = 8 * 1024;
const MAX_DIFF_CACHE_FILE_BYTES: u64 = 256;
const DIFF_CACHE_STALE_SECS: u64 = SECS_PER_DAY as u64;
const TMP_ORPHAN_STALE_SECS: u64 = SECS_PER_HOUR;
const DIFF_CACHE_PRUNE_INTERVAL_SECS: u64 = SECS_PER_HOUR;
const MAX_DIFF_CACHE_FILES: usize = 32;
const MAX_DIFF_PRUNE_SCAN: usize = 128;

/// Git metadata probed from the active workspace directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitInfo {
    /// Branch name or `@<short_sha>` resolved from `.git/HEAD`.
    pub branch: Option<String>,
    /// Linked worktree name when inside `git worktree` (e.g. `"feat-auth"`), `None` for main repo.
    pub worktree: Option<String>,
    /// Inserted lines in working tree vs `HEAD`.
    pub added: u64,
    /// Deleted lines in working tree vs `HEAD`.
    pub deleted: u64,
}

/// Trait abstracting Git probes for deterministic offline testing.
pub trait GitProbe {
    /// Probes branch, worktree name, and (optionally) diff line stats for `dir`.
    fn probe(&self, dir: &Path, include_diff: bool) -> GitInfo;
}

/// Production [`GitProbe`] using pure-Rust `.git/HEAD` + worktree detection and bounded `git diff`.
#[derive(Debug, Clone, Default)]
pub struct SystemGitProbe {
    /// Optional directory for caching `git diff --numstat` results across rapid state ticks.
    pub cache_dir: Option<PathBuf>,
}

impl GitProbe for SystemGitProbe {
    fn probe(&self, dir: &Path, include_diff: bool) -> GitInfo {
        let Some((gitdir, worktree)) = resolve_git_repo(dir) else {
            return GitInfo::default();
        };
        let branch = read_head_branch(&gitdir);
        let (added, deleted) = match (include_diff, &self.cache_dir) {
            (false, _) => (0, 0),
            (true, Some(cache_dir)) => probe_diff_cached(
                dir,
                &gitdir,
                cache_dir,
                unix_now_secs(),
                DEFAULT_DIFF_CACHE_TTL_SECS,
                || run_git_diff_bounded(dir, DEFAULT_GIT_TIMEOUT),
            ),
            (true, None) => run_git_diff_bounded(dir, DEFAULT_GIT_TIMEOUT).unwrap_or((0, 0)),
        };
        GitInfo {
            branch,
            worktree,
            added,
            deleted,
        }
    }
}

fn probe_dot_git_at(d: &Path) -> Option<Result<(PathBuf, Option<String>), ()>> {
    let dot_git = d.join(".git");
    if dot_git.is_dir() {
        return Some(Ok((dot_git, None)));
    }
    dot_git.is_file().then(|| {
        let g = read_bounded_file_to_string(&dot_git, MAX_GIT_METADATA_FILE_BYTES)
            .ok()
            .and_then(|c| {
                let rel = c.trim().strip_prefix("gitdir:")?.trim();
                (!rel.is_empty()).then(|| d.join(rel))
            })
            .ok_or(())?;
        let wt = extract_worktree_name(&g);
        Ok((g, wt))
    })
}

/// Resolves the `.git` directory path and optional linked worktree name for `dir`.
fn resolve_git_repo(dir: &Path) -> Option<(PathBuf, Option<String>)> {
    dir.ancestors().find_map(probe_dot_git_at)?.ok()
}

fn git_common_dir(gitdir: &Path, worktree: Option<&str>) -> PathBuf {
    if let Ok(raw) =
        read_bounded_file_to_string(&gitdir.join("commondir"), MAX_GIT_METADATA_FILE_BYTES)
    {
        let rel = raw.trim();
        if !rel.is_empty() {
            return canonical_or_self(&gitdir.join(rel));
        }
    }
    let common = worktree
        .and_then(|_| gitdir.parent().and_then(Path::parent))
        .unwrap_or(gitdir);
    canonical_or_self(common)
}

/// Resolves the canonical `.jj/repo` directory when `d` is a Jujutsu workspace root.
fn probe_dot_jj_at(d: &Path) -> Option<Result<PathBuf, ()>> {
    let dot_jj = d.join(".jj");
    match fs::symlink_metadata(&dot_jj) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Ok(m) if !m.file_type().is_symlink() && m.file_type().is_dir() => {}
        _ => return Some(Err(())),
    }
    let entry = dot_jj.join("repo");
    let target = if is_real_dir(&entry) {
        Some(entry)
    } else {
        read_bounded_regular_file(&entry, MAX_GIT_METADATA_FILE_BYTES)
            .ok()
            .and_then(|(b, _)| {
                let rel = std::str::from_utf8(&b)
                    .ok()?
                    .trim()
                    .trim_end_matches(['/', '\\']);
                (!rel.is_empty()).then(|| dot_jj.join(rel))
            })
            .filter(|p| is_real_dir(p))
    };
    Some(target.map(|p| canonical_or_self(&p)).ok_or(()))
}

/// Resolves the canonical shared repository directory (`.jj/repo` or `.git`) for `dir`,
/// matching main repositories with linked Git worktrees or Jujutsu workspaces.
pub(crate) fn resolve_vcs_common_dir(dir: &Path) -> Option<PathBuf> {
    // Check `.jj` before `.git` at each ancestor so colocated repos match secondary `jj` workspaces.
    dir.ancestors()
        .find_map(|d| {
            probe_dot_jj_at(d).or_else(|| {
                probe_dot_git_at(d).map(|git| git.map(|(g, wt)| git_common_dir(&g, wt.as_deref())))
            })
        })?
        .ok()
}

fn extract_worktree_name(gitdir: &Path) -> Option<String> {
    let name = gitdir.file_name()?.to_str()?;
    let parent = gitdir.parent()?.file_name()?.to_str()?;
    (parent == "worktrees" && !name.is_empty()).then(|| name.to_string())
}

/// Reads the current branch or detached `@<short_sha>` directly from `<gitdir>/HEAD`.
fn read_head_branch(gitdir: &Path) -> Option<String> {
    let raw =
        read_bounded_file_to_string(&gitdir.join("HEAD"), MAX_GIT_METADATA_FILE_BYTES).ok()?;
    let head = raw.trim();
    if let Some(rest) = head.strip_prefix("ref:") {
        let target = rest.trim();
        let branch = target
            .strip_prefix("refs/heads/")
            .or_else(|| target.strip_prefix("refs/"))
            .unwrap_or(target);
        return (!branch.is_empty()).then(|| branch.to_string());
    }
    if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("@{}", &head[..7]));
    }
    None
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn index_mtime_nanos(gitdir: &Path) -> u128 {
    fs::metadata(gitdir.join("index"))
        .ok()
        .map(|m| modified_timestamp(&m))
        .filter(|&(secs, _)| secs >= 0)
        .map_or(0, |(secs, nanos)| {
            u128::from(secs as u64) * 1_000_000_000 + u128::from(nanos)
        })
}

fn is_diff_cache_filename(name: &str) -> bool {
    name.strip_prefix("diff_")
        .and_then(|rest| rest.strip_suffix(".txt"))
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Opportunistically removes stale or excess `diff_*.txt` cache files and aged `.tmp*`
/// orphans (left by `SIGKILL`-interrupted `NamedTempFile` writes) on cold/hourly misses
/// without scanning the directory on hot cache hits or normal 3s TTL refreshes.
fn prune_stale_diff_caches(cache_dir: &Path, current_file: &str, now_unix_secs: u64) {
    let mut active = Vec::new();
    for (mtime, path) in collect_regular_files_with_mtime(cache_dir, MAX_DIFF_PRUNE_SCAN, |n| {
        n != current_file && (n.starts_with(".tmp") || is_diff_cache_filename(n))
    }) {
        let is_tmp = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".tmp"));
        let max_age = if is_tmp {
            TMP_ORPHAN_STALE_SECS
        } else {
            DIFF_CACHE_STALE_SECS
        };
        if mtime.0 >= 0 && now_unix_secs.saturating_sub(mtime.0 as u64) >= max_age {
            let _ = fs::remove_file(&path);
        } else if !is_tmp {
            active.push((mtime, path));
        }
    }
    evict_oldest_files(active, MAX_DIFF_CACHE_FILES.saturating_sub(1));
}

/// Reads or refreshes cached diff stats keyed by repo path, `.git/index` mtime, and `ttl_secs`.
fn probe_diff_cached<F>(
    dir: &Path,
    gitdir: &Path,
    cache_dir: &Path,
    now_unix_secs: u64,
    ttl_secs: u64,
    runner: F,
) -> (u64, u64)
where
    F: FnOnce() -> Option<(u64, u64)>,
{
    let hash = fnv1a_64(dir.to_string_lossy().as_bytes());
    let file_name = format!("diff_{hash:016x}.txt");
    let cache_path = cache_dir.join(&file_name);
    let idx_mtime = index_mtime_nanos(gitdir);

    let cached = read_bounded_regular_file(&cache_path, MAX_DIFF_CACHE_FILE_BYTES)
        .ok()
        .and_then(|(bytes, _)| {
            let mut parts = std::str::from_utf8(&bytes).ok()?.split_whitespace();
            let m: u128 = parts.next()?.parse().ok()?;
            let t: u64 = parts.next()?.parse().ok()?;
            let val = match parts.next()? {
                "timeout" => Some((0, 0)),
                a => a
                    .parse()
                    .ok()
                    .zip(parts.next().and_then(|s| s.parse().ok())),
            };
            Some((m, t, val))
        });
    if let Some((m, t, Some(val))) = cached {
        if m == idx_mtime && now_unix_secs.saturating_sub(t) < ttl_secs {
            return val;
        }
    }

    let should_prune = cached
        .is_none_or(|(_, t, _)| now_unix_secs.saturating_sub(t) >= DIFF_CACHE_PRUNE_INTERVAL_SECS);
    let (payload, result) = match runner() {
        Some((a, d)) => (format!("{idx_mtime} {now_unix_secs} {a} {d}\n"), (a, d)),
        None => (format!("{idx_mtime} {now_unix_secs} timeout\n"), (0, 0)),
    };
    if atomic_write_cache(&cache_path, payload.as_bytes()).is_ok() && should_prune {
        prune_stale_diff_caches(cache_dir, &file_name, now_unix_secs);
    }
    result
}

fn parse_numstat(bytes: &[u8]) -> (u64, u64) {
    String::from_utf8_lossy(bytes)
        .lines()
        .fold((0u64, 0u64), |(added, deleted), line| {
            let mut parts = line.split('\t').map(|s| s.parse::<u64>().unwrap_or(0));
            (
                added.saturating_add(parts.next().unwrap_or(0)),
                deleted.saturating_add(parts.next().unwrap_or(0)),
            )
        })
}

fn run_git_diff_bounded(dir: &Path, timeout: Duration) -> Option<(u64, u64)> {
    let mut cmd = Command::new("git");
    cmd.args(["--no-optional-locks", "-C"]).arg(dir).args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--numstat",
        "HEAD",
    ]);
    let out = run_command_stdout_bounded(&mut cmd, timeout, 2 * 1024 * 1024).ok()?;
    (!out.truncated && out.status.is_some_and(|s| s.success())).then(|| parse_numstat(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::UNIX_EPOCH;

    fn set_mtime(path: &Path, unix_secs: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
            .unwrap();
    }

    fn setup_git_cache_env() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let gitdir = dir.path().join(".git");
        let cache_dir = dir.path().join("cache");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("index"), b"v1").unwrap();
        (dir, gitdir, cache_dir)
    }

    #[test]
    fn detects_linked_worktree_from_dot_git_file() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("nested/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            dir.path().join(".git"),
            "gitdir: /repo/.git/worktrees/feat-statusline\n",
        )
        .unwrap();

        assert_eq!(
            resolve_git_repo(&sub).and_then(|(_, wt)| wt),
            Some("feat-statusline".to_string())
        );
    }

    #[test]
    fn resolves_relative_worktree_and_head_branch_or_detached_sha() {
        let dir = tempfile::tempdir().unwrap();
        let wt_gitdir = dir.path().join("main_repo/.git/worktrees/wt-rel");
        let wt_dir = dir.path().join("wt_checkout");
        fs::create_dir_all(&wt_gitdir).unwrap();
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(
            wt_dir.join(".git"),
            "gitdir: ../main_repo/.git/worktrees/wt-rel\n",
        )
        .unwrap();
        fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/feat/awesome\n").unwrap();

        let (resolved, wt) = resolve_git_repo(&wt_dir).unwrap();
        assert_eq!(wt.as_deref(), Some("wt-rel"));
        assert_eq!(read_head_branch(&resolved).as_deref(), Some("feat/awesome"));

        fs::write(
            wt_gitdir.join("HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(read_head_branch(&resolved).as_deref(), Some("@0123456"));
    }

    #[test]
    fn main_worktree_dot_git_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        assert_eq!(resolve_git_repo(dir.path()).and_then(|(_, wt)| wt), None);
    }

    #[test]
    fn probe_diff_cached_respects_ttl_and_index_mtime() {
        let (dir, gitdir, cache_dir) = setup_git_cache_env();
        let root = dir.path();
        let calls = Cell::new(0usize);
        let run = |now, out| {
            probe_diff_cached(root, &gitdir, &cache_dir, now, 3, || {
                calls.set(calls.get() + 1);
                out
            })
        };

        assert_eq!((run(100, Some((12, 4))), calls.get()), ((12, 4), 1));
        // Cache hit within TTL does not invoke runner.
        assert_eq!((run(102, Some((99, 99))), calls.get()), ((12, 4), 1));
        // TTL expiry refreshes value.
        assert_eq!((run(103, Some((20, 5))), calls.get()), ((20, 5), 2));
        // Changing .git/index mtime invalidates cache even within TTL.
        set_mtime(&gitdir.join("index"), 500);
        assert_eq!((run(104, Some((7, 1))), calls.get()), ((7, 1), 3));
    }

    #[test]
    fn probe_diff_cached_negative_caches_timeout_within_ttl() {
        let (dir, gitdir, cache_dir) = setup_git_cache_env();
        let root = dir.path();
        let calls = Cell::new(0usize);
        let run = |now, out| {
            probe_diff_cached(root, &gitdir, &cache_dir, now, 3, || {
                calls.set(calls.get() + 1);
                out
            })
        };

        assert_eq!((run(200, None), calls.get()), ((0, 0), 1));
        // Within TTL, cached failure avoids re-running the probe.
        assert_eq!((run(202, Some((50, 10))), calls.get()), ((0, 0), 1));
        // After TTL expiry, probe runs again and succeeds.
        assert_eq!((run(203, Some((50, 10))), calls.get()), ((50, 10), 2));
    }

    #[test]
    fn probe_diff_cached_prunes_stale_diff_files_and_preserves_other_cache_files() {
        let (dir, gitdir, cache_dir) = setup_git_cache_env();
        fs::create_dir_all(&cache_dir).unwrap();

        let now_unix_secs = 200_000u64;
        let write_timed = |name: &str, body: &[u8], mtime: u64| {
            let p = cache_dir.join(name);
            fs::write(&p, body).unwrap();
            set_mtime(&p, mtime);
            p
        };
        let stale_diff = write_timed("diff_0000000000000001.txt", b"0 100 1 1\n", 100);
        let fresh_diff = write_timed(
            "diff_0000000000000002.txt",
            b"0 199990 2 2\n",
            now_unix_secs - 60,
        );
        let stale_tmp = write_timed(
            ".tmpOrphanOld",
            b"partial",
            now_unix_secs - SECS_PER_HOUR - 10,
        );
        let fresh_tmp = write_timed(".tmpInFlight", b"active", now_unix_secs - 60);
        let unrelated = write_timed("quota_snapshot.json", b"{}", 100);

        let got = probe_diff_cached(dir.path(), &gitdir, &cache_dir, now_unix_secs, 3, || {
            Some((3, 1))
        });
        assert_eq!(got, (3, 1));
        assert!(!stale_diff.exists());
        assert!(fresh_diff.exists());
        assert!(!stale_tmp.exists());
        assert!(fresh_tmp.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn oversized_dot_git_and_head_files_degrade_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let pad = " ".repeat(MAX_GIT_METADATA_FILE_BYTES as usize);

        let wt_dir = dir.path().join("oversized_wt");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: /repo/.git/worktrees/feat{pad}\n"),
        )
        .unwrap();
        assert_eq!(resolve_git_repo(&wt_dir), None);

        let repo_git = dir.path().join("repo/.git");
        fs::create_dir_all(&repo_git).unwrap();
        fs::write(
            repo_git.join("HEAD"),
            format!("ref: refs/heads/main{pad}\n"),
        )
        .unwrap();
        assert_eq!(read_head_branch(&repo_git), None);
    }

    #[cfg(unix)]
    #[test]
    fn probe_diff_cached_skips_writes_into_symlinked_cache_dir_or_file() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let gitdir = root.join(".git");
        fs::create_dir_all(&gitdir).unwrap();
        fs::write(gitdir.join("index"), b"v1").unwrap();

        let real_cache = dir.path().join("real_cache");
        fs::create_dir_all(&real_cache).unwrap();
        let sym_cache = dir.path().join("sym_cache");
        symlink(&real_cache, &sym_cache).unwrap();

        assert_eq!(
            probe_diff_cached(&root, &gitdir, &sym_cache, 100, 3, || Some((4, 2))),
            (4, 2)
        );
        assert_eq!(fs::read_dir(&real_cache).unwrap().count(), 0);

        let hash = fnv1a_64(root.to_string_lossy().as_bytes());
        let sentinel = dir.path().join("sentinel.txt");
        fs::write(&sentinel, b"sentinel").unwrap();
        symlink(&sentinel, real_cache.join(format!("diff_{hash:016x}.txt"))).unwrap();

        assert_eq!(
            probe_diff_cached(&root, &gitdir, &real_cache, 100, 3, || Some((6, 1))),
            (6, 1)
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"sentinel");
    }

    fn mk_dir(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn resolves_jj_workspaces_to_common_repo_dir() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        let (sub, repo) = (mk_dir(r, "m/src"), mk_dir(r, "m/.jj/repo"));
        let wr = |p: &str, s: &str| fs::write(mk_dir(r, p).join("repo"), s).unwrap();
        wr("rel/.jj", "../../m/.jj/repo\n");
        wr("abs/.jj", &format!("{}/\n", repo.display()));
        let pad = " ".repeat(MAX_GIT_METADATA_FILE_BYTES as usize + 1);
        wr("bad/.jj", &pad);

        let want = Some(canonical_or_self(&repo));
        assert_eq!(resolve_vcs_common_dir(&sub), want);
        assert_eq!(resolve_vcs_common_dir(&mk_dir(r, "rel/sub")), want);
        assert_eq!(resolve_vcs_common_dir(&r.join("abs")), want);
        assert_eq!(resolve_vcs_common_dir(&r.join("bad")), None);
        mk_dir(r, "m/.git");
        assert_eq!(resolve_vcs_common_dir(&r.join("m")), want);
    }

    #[cfg(unix)]
    #[test]
    fn jj_repo_resolution_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let d = tempfile::tempdir().unwrap();
        let (r, repo) = (d.path(), mk_dir(d.path(), "real/.jj/repo"));
        let (ptr, tgt) = (r.join("ptr"), r.join("s-tgt"));
        fs::write(&ptr, format!("{}\n", repo.display())).unwrap();
        symlink(r.join("real/.jj"), mk_dir(r, "s-jj").join(".jj")).unwrap();
        symlink(&ptr, mk_dir(r, "s-f/.jj").join("repo")).unwrap();
        symlink(&repo, &tgt).unwrap();
        let sd_repo = mk_dir(r, "s-d/.jj").join("repo");
        fs::write(sd_repo, format!("{}/\n", tgt.display())).unwrap();

        assert_eq!(
            ["s-jj", "s-f", "s-d"].map(|n| resolve_vcs_common_dir(&r.join(n))),
            [None, None, None]
        );
    }
}
