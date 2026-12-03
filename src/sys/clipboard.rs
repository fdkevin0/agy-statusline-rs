//! Zero-dependency hybrid clipboard writer (OSC 52 + native OS clipboard tools).
//!
//! Always emits an OSC 52 escape sequence (with tmux DCS passthrough when `$TMUX` is set)
//! so remote SSH sessions copy cleanly to the local terminal, and opportunistically invokes
//! the local OS clipboard tool (`wl-copy`, `xclip`, `xsel`, `pbcopy`, `clip.exe`) with a
//! bounded timeout for desktop terminals that ignore OSC 52.

use std::env;
use std::io::Write;
use std::process::Command;
use std::time::Duration;

use super::process::run_command_stdin_bounded;

const CLIPBOARD_CMD_TIMEOUT: Duration = Duration::from_millis(500);
const BASE64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Result of attempting to copy text via OSC 52 and native clipboard utilities.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClipboardOutcome {
    /// Name of the native OS clipboard command that succeeded, if any.
    pub(crate) native_backend: Option<&'static str>,
    /// Whether the OSC 52 escape sequence was written and flushed to the terminal.
    pub(crate) osc52_sent: bool,
}

impl ClipboardOutcome {
    pub(crate) fn any_succeeded(self) -> bool {
        self.native_backend.is_some() || self.osc52_sent
    }
}

/// Encodes `bytes` into standard RFC 4648 base64 without line wrapping.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(BASE64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Formats an OSC 52 clipboard write escape sequence (wrapping in tmux DCS passthrough when `in_tmux`).
pub(crate) fn osc52_sequence(text: &str, in_tmux: bool) -> String {
    let encoded = base64_encode(text.as_bytes());
    if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    }
}

fn try_run_clipboard_cmd(bin: &'static str, args: &[&str], text: &str) -> bool {
    let Ok(path) = which::which(bin) else {
        return false;
    };
    let mut cmd = Command::new(path);
    cmd.args(args);
    run_command_stdin_bounded(&mut cmd, text.as_bytes(), CLIPBOARD_CMD_TIMEOUT)
        .is_ok_and(|status| status.success())
}

fn try_native_clipboard(text: &str) -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        if try_run_clipboard_cmd("pbcopy", &[], text) {
            return Some("pbcopy");
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        if try_run_clipboard_cmd("clip.exe", &[], text) {
            return Some("clip.exe");
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_wayland = env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        if has_wayland && try_run_clipboard_cmd("wl-copy", &["--type", "text/plain"], text) {
            return Some("wl-copy");
        }
        let has_x11 = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if has_x11 {
            if try_run_clipboard_cmd("xclip", &["-selection", "clipboard"], text) {
                return Some("xclip");
            }
            if try_run_clipboard_cmd("xsel", &["--clipboard", "--input"], text) {
                return Some("xsel");
            }
        }
        let is_wsl = env::var_os("WSL_DISTRO_NAME").is_some_and(|v| !v.is_empty());
        if is_wsl && try_run_clipboard_cmd("clip.exe", &[], text) {
            return Some("clip.exe");
        }
        None
    }
}

/// Copies `text` to the clipboard using both OSC 52 (written to `terminal_out`) and any
/// available local OS clipboard utility.
pub(crate) fn copy_to_clipboard<W: Write>(text: &str, terminal_out: &mut W) -> ClipboardOutcome {
    let in_tmux = env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let seq = osc52_sequence(text, in_tmux);
    let osc52_sent = terminal_out.write_all(seq.as_bytes()).is_ok() && terminal_out.flush().is_ok();
    let native_backend = try_native_clipboard(text);
    ClipboardOutcome {
        native_backend,
        osc52_sent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn osc52_formats_standard_and_tmux_passthrough_sequences() {
        let id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
        let expected_b64 = "OGQwMzcxZTEtNWEwNS00MjNiLWE4YmMtZWQ3NTk5NWY5YThi";

        assert_eq!(
            osc52_sequence(id, false),
            format!("\x1b]52;c;{expected_b64}\x07")
        );
        assert_eq!(
            osc52_sequence(id, true),
            format!("\x1bPtmux;\x1b\x1b]52;c;{expected_b64}\x07\x1b\\")
        );
    }
}
