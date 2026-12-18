//! Color palettes and glyph sets (`Unicode`, `Nerd Font`, `ASCII`).

use crate::config::layout::{GlyphMode, ThemeStyle};

macro_rules! table_struct {
    ($(#[$doc:meta])* $vis:vis struct $name:ident { $($field:ident : $ty:ty),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy)]
        $vis struct $name {
            $($vis $field: $ty,)+
        }

        impl $name {
            #[expect(
                clippy::too_many_arguments,
                reason = "positional const constructor for static palette and glyph tables"
            )]
            const fn new($($field: $ty),+) -> Self {
                Self { $($field),+ }
            }
        }
    };
}

table_struct! {
    /// ANSI palette indices (`0..=255`, or `0..=15` for [`ThemeStyle::Terminal`]) for statusline segments and surfaces.
    ///
    /// Semantic aliases: `ready` = ok, `thinking` = warn, `error` = crit / `vcs_dirty`.
    pub(super) struct Palette {
        ready: u8,
        thinking: u8,
        working: u8,
        tool: u8,
        review: u8,
        error: u8,
        model: u8,
        dir: u8,
        vcs_clean: u8,
        cache: u8,
        speed_ok: u8,
        speed_slow: u8,
        cost: u8,
        muted: u8,
        sep: u8,
        pill_bg: u8,
        pl_bg_a: u8,
        pl_bg_b: u8,
        pl_accent_fg: u8,
    }
}

const PALETTE_DEFAULT: Palette = Palette::new(
    78, 220, 81, 177, 141, 203, 183, 117, 75, 111, 80, 214, 150, 245, 240, 236, 237, 235, 232,
);
const PALETTE_NORD: Palette = Palette::new(
    108, 222, 110, 139, 139, 174, 110, 109, 74, 110, 109, 215, 151, 244, 239, 236, 238, 235, 233,
);
const PALETTE_CATPPUCCIN: Palette = Palette::new(
    114, 223, 117, 183, 183, 210, 183, 117, 111, 147, 116, 216, 151, 245, 240, 237, 238, 236, 232,
);
const PALETTE_TOKYO_NIGHT: Palette = Palette::new(
    114, 221, 111, 141, 183, 204, 147, 110, 111, 117, 80, 215, 150, 244, 239, 235, 236, 234, 232,
);
const PALETTE_GRUVBOX: Palette = Palette::new(
    142, 214, 108, 175, 175, 167, 175, 109, 109, 108, 142, 208, 142, 245, 240, 236, 237, 235, 234,
);
const PALETTE_LIGHT: Palette = Palette::new(
    28, 130, 25, 90, 91, 160, 54, 24, 25, 31, 29, 166, 28, 242, 248, 254, 254, 252, 255,
);

// Standard ANSI 16-color slots (`0..=8`; avoids bright `9..=15` hues that wash out on light/Solarized themes).
const PALETTE_TERMINAL: Palette =
    Palette::new(2, 3, 6, 5, 5, 1, 5, 6, 4, 4, 6, 3, 2, 8, 8, 8, 8, 0, 0);

/// Returns the static palette for `theme` (256-color indices, or ANSI 16-color `0..=15` for [`ThemeStyle::Terminal`]).
///
/// `ThemeStyle::Mono` short-circuits ANSI color emission in the renderer, so it
/// falls back to [`PALETTE_DEFAULT`] rather than duplicating a dummy table.
pub(super) const fn palette_for(theme: ThemeStyle) -> &'static Palette {
    match theme {
        ThemeStyle::Default | ThemeStyle::Mono => &PALETTE_DEFAULT,
        ThemeStyle::Nord => &PALETTE_NORD,
        ThemeStyle::Catppuccin => &PALETTE_CATPPUCCIN,
        ThemeStyle::TokyoNight => &PALETTE_TOKYO_NIGHT,
        ThemeStyle::Gruvbox => &PALETTE_GRUVBOX,
        ThemeStyle::Light => &PALETTE_LIGHT,
        ThemeStyle::Terminal => &PALETTE_TERMINAL,
    }
}

table_struct! {
    /// Glyph set selected by [`GlyphMode`].
    pub(super) struct GlyphSet {
        ready: &'static str,
        thinking: &'static str,
        working: &'static str,
        tool: &'static str,
        review: &'static str,
        error: &'static str,
        other: &'static str,
        dir: &'static str,
        branch: &'static str,
        cache_label: &'static str,
        cache_read: &'static str,
        reset: &'static str,
        speed: &'static str,
        ttft: &'static str,
        mode: &'static str,
        ellipsis: &'static str,
        bar_chars: [char; 5],
        pl_right: &'static str,
        pill_caps: Option<(&'static str, &'static str)>,
    }
}

const UNICODE_BAR: [char; 5] = ['█', '▓', '▒', '░', '·'];

const GLYPHS_UNICODE: GlyphSet = GlyphSet::new(
    "●",
    "◆",
    "⚙",
    "✦",
    "◎",
    "✖",
    "◌",
    "⌂",
    "⎇",
    "◈ cache",
    "↻",
    "↻",
    "⚡",
    "⏱",
    "◇",
    "…",
    UNICODE_BAR,
    "\u{e0b0}",
    None,
);

const GLYPHS_NERD: GlyphSet = GlyphSet::new(
    "\u{f111}",
    "\u{f0eb}",
    "\u{f085}",
    "\u{f0ad}",
    "\u{f06e}",
    "\u{f057}",
    "\u{f254}",
    "\u{f07c}",
    "\u{e0a0}",
    "\u{f1c0} cache",
    "\u{f021}",
    "\u{f021}",
    "\u{f0e7}",
    "\u{f017}",
    "\u{f0e8}",
    "…",
    UNICODE_BAR,
    "\u{e0b0}",
    Some(("\u{e0b6}", "\u{e0b4}")),
);

const GLYPHS_ASCII: GlyphSet = GlyphSet::new(
    "*",
    "~",
    ">",
    "#",
    "@",
    "!",
    ".",
    "dir:",
    "git:",
    "cache",
    "cr:",
    "r:",
    "spd",
    "ttft",
    "mode:",
    "..",
    ['#', '=', '-', '.', '.'],
    ">",
    None,
);

/// Returns the static glyph table for `mode`.
pub(super) const fn glyphs_for(mode: GlyphMode) -> &'static GlyphSet {
    match mode {
        GlyphMode::Unicode => &GLYPHS_UNICODE,
        GlyphMode::Nerd => &GLYPHS_NERD,
        GlyphMode::Ascii => &GLYPHS_ASCII,
    }
}
