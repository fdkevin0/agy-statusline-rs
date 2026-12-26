//! Low-level OS, filesystem, path, formatting, subprocess, terminal, and civil-time primitives.

pub(crate) mod clipboard;
pub mod fmt;
pub(crate) mod fs;
pub mod git;
pub mod paths;
pub(crate) mod process;
pub(crate) mod terminal;
pub mod time;

/// Updates `slot` when `val` is `Some` and differs from the current value, returning `true` if changed.
pub(crate) fn update_opt<T: PartialEq>(slot: &mut Option<T>, val: Option<T>) -> bool {
    let Some(v) = val.filter(|v| slot.as_ref() != Some(v)) else {
        return false;
    };
    *slot = Some(v);
    true
}
