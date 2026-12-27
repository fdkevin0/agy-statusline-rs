//! Bounded subprocess execution helpers (strict byte caps and wall-clock timeout).

use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Captured stdout and exit metadata returned by [`run_command_stdout_bounded`].
#[derive(Debug)]
pub(crate) struct BoundedStdout {
    pub(crate) stdout: Vec<u8>,
    pub(crate) status: Option<ExitStatus>,
    pub(crate) truncated: bool,
}

/// Error returned by bounded subprocess execution helpers.
#[derive(Debug)]
pub(crate) enum BoundedCommandError {
    Io(io::Error),
    TimedOut,
}

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_child_bounded(
    child: &mut Child,
    deadline: Instant,
) -> Result<ExitStatus, BoundedCommandError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
            Err(_) => break,
        }
    }
    kill_and_reap(child);
    Err(BoundedCommandError::TimedOut)
}

/// Spawns `cmd` with null stdin/stderr and a bounded stdout pipe, enforcing a strict
/// byte cap and wall-clock `timeout`.
///
/// When stdout exceeds `max_bytes`, the child is killed and reaped immediately and
/// `Ok(BoundedStdout { status: None, truncated: true, .. })` is returned with the
/// truncated prefix so callers avoid `SIGPIPE` false-failures and slow draining.
pub(crate) fn run_command_stdout_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_bytes: u64,
) -> Result<BoundedStdout, BoundedCommandError> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(BoundedCommandError::Io)?;

    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(&mut child);
        return Err(BoundedCommandError::Io(io::Error::other(
            "child stdout pipe unavailable",
        )));
    };

    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut buf)
            .map(|_| {
                let truncated = (buf.len() as u64) > max_bytes;
                if truncated {
                    buf.truncate(max_bytes as usize);
                }
                (buf, truncated)
            });
        let _ = tx.send(res);
    });

    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(Ok((stdout, true))) => {
            // Kill and reap immediately to avoid SIGPIPE false-failures or slow
            // draining of unbounded output after hitting the byte cap.
            kill_and_reap(&mut child);
            Ok(BoundedStdout {
                stdout,
                status: None,
                truncated: true,
            })
        }
        Ok(Ok((stdout, false))) => Ok(BoundedStdout {
            stdout,
            status: Some(wait_child_bounded(&mut child, deadline)?),
            truncated: false,
        }),
        Ok(Err(err)) => {
            kill_and_reap(&mut child);
            Err(BoundedCommandError::Io(err))
        }
        Err(_) => {
            kill_and_reap(&mut child);
            Err(BoundedCommandError::TimedOut)
        }
    }
}

/// Spawns `cmd` with piped stdin and null stdout/stderr, writes `stdin_bytes`, closes stdin,
/// and waits up to `timeout` for the child to exit.
///
/// Note: `stdin_bytes` is written synchronously before the timeout loop and is intended for
/// small payloads well below the OS pipe buffer.
pub(crate) fn run_command_stdin_bounded(
    cmd: &mut Command,
    stdin_bytes: &[u8],
    timeout: Duration,
) -> Result<ExitStatus, BoundedCommandError> {
    let deadline = Instant::now() + timeout;
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(BoundedCommandError::Io)?;

    if let Some(mut stdin) = child.stdin.take() {
        if let Err(err) = stdin.write_all(stdin_bytes) {
            kill_and_reap(&mut child);
            return Err(BoundedCommandError::Io(err));
        }
    }

    wait_child_bounded(&mut child, deadline)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh_cmd(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["-c", script]);
        cmd
    }

    fn run_sh(
        script: &str,
        timeout: Duration,
        max: u64,
    ) -> Result<BoundedStdout, BoundedCommandError> {
        let mut cmd = sh_cmd(script);
        run_command_stdout_bounded(&mut cmd, timeout, max)
    }

    #[test]
    fn captures_stdout_on_normal_exit() {
        let out = run_sh("printf 'hello bounded'", Duration::from_secs(5), 1024).unwrap();
        assert_eq!(out.stdout, b"hello bounded");
        assert!(!out.truncated && out.status.unwrap().success());
    }

    #[test]
    fn returns_nonzero_exit_status() {
        let out = run_sh("printf 'out-body'; exit 7", Duration::from_secs(5), 1024).unwrap();
        assert_eq!(out.stdout, b"out-body");
        assert!(!out.truncated);
        assert_eq!(out.status.unwrap().code(), Some(7));
    }

    #[test]
    fn truncates_stdout_without_sigpipe_error_and_allows_exact_cap() {
        let exact = run_sh("printf '12345'", Duration::from_secs(5), 5).unwrap();
        assert_eq!(exact.stdout, b"12345");
        assert!(!exact.truncated && exact.status.unwrap().success());

        let flood = "while printf '0123456789abcdef'; do :; done";
        let trunc = run_sh(flood, Duration::from_secs(5), 32).unwrap();
        assert_eq!(trunc.stdout, b"0123456789abcdef0123456789abcdef");
        assert!(trunc.truncated && trunc.status.is_none());
    }

    #[test]
    fn kills_and_times_out_stalled_command() {
        let err = run_sh("exec sleep 30", Duration::from_millis(50), 64).unwrap_err();
        assert!(matches!(err, BoundedCommandError::TimedOut));
    }

    #[test]
    fn delivers_stdin_and_enforces_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("captured.txt");
        let mut cmd = sh_cmd("cat > \"$1\"");
        cmd.args(["_", out_path.to_str().unwrap()]);
        let id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
        let status =
            run_command_stdin_bounded(&mut cmd, id.as_bytes(), Duration::from_secs(5)).unwrap();
        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&out_path).unwrap(), id);

        let mut slow = sh_cmd("exec sleep 30");
        let err =
            run_command_stdin_bounded(&mut slow, b"hello", Duration::from_millis(50)).unwrap_err();
        assert!(matches!(err, BoundedCommandError::TimedOut));
    }
}
