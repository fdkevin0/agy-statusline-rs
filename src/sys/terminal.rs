//! RAII terminal mode guard and shared TUI bootstrap restoring raw mode, alternate screen,
//! and mouse capture cleanly on normal exit or panic.

use std::io;
use std::sync::Once;

use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use ratatui::DefaultTerminal;

fn restore_terminal() {
    let _ = ratatui::try_restore();
    let _ = execute!(io::stdout(), DisableMouseCapture, Show);
}

/// Restores terminal state when dropped.
#[derive(Debug)]
pub(crate) struct TerminalGuard(());

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

/// Enters raw mode, alternate screen, and mouse capture, returning a drop guard and terminal.
pub(crate) fn enter_tui() -> io::Result<(TerminalGuard, DefaultTerminal)> {
    static HOOK: Once = Once::new();
    let guard = TerminalGuard(());
    let terminal = ratatui::try_init()?;
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(io::stdout(), DisableMouseCapture, Show);
            prev(info);
        }));
    });
    execute!(io::stdout(), EnableMouseCapture)?;
    Ok((guard, terminal))
}
