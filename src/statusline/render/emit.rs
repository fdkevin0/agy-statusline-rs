//! Style geometry calculation and ANSI/mono terminal emission (`Plain`, `Pill`, `Powerline`).

use std::borrow::Cow;
use std::io::{self, Write as IoWrite};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use crate::config::layout::{GlyphMode, LayoutConfig, ThemeStyle, VisualStyle};
use crate::statusline::theme::GlyphSet;

use super::{Renderer, Segment};

#[derive(Debug, Clone, Copy)]
pub(super) struct StyleGeometry {
    pub(super) pad_per_seg: usize,
    pub(super) sep_w: usize,
    pub(super) slice_trail_w: usize,
    pub(super) mono: bool,
    pub(super) sep_str: &'static str,
}

impl StyleGeometry {
    pub(super) fn slice_visible_width(self, segments: &[Segment]) -> usize {
        if segments.is_empty() {
            return 0;
        }
        let body: usize = segments
            .iter()
            .enumerate()
            .map(|(i, s)| s.text.width() + self.pad_per_seg + if i > 0 { self.sep_w } else { 0 })
            .sum();
        body + self.slice_trail_w
    }
}

pub(super) fn compute_geometry(cfg: &LayoutConfig, glyphs: &GlyphSet) -> StyleGeometry {
    let mono = cfg.theme == ThemeStyle::Mono || cfg.no_color;
    let sep_str = if cfg.glyph_mode == GlyphMode::Ascii {
        cfg.separator.as_ascii_str()
    } else {
        cfg.separator.as_str()
    };
    match (mono, cfg.style) {
        (true, _) | (false, VisualStyle::Plain) => StyleGeometry {
            pad_per_seg: 0,
            sep_w: sep_str.width(),
            slice_trail_w: 0,
            mono,
            sep_str,
        },
        (false, VisualStyle::Pill) => {
            let pad = match glyphs.pill_caps {
                Some((l, r)) => l.width() + r.width(),
                None => 2,
            };
            StyleGeometry {
                pad_per_seg: pad,
                sep_w: 1,
                slice_trail_w: 0,
                mono: false,
                sep_str,
            }
        }
        (false, VisualStyle::Powerline) => {
            let arrow_w = glyphs.pl_right.width();
            StyleGeometry {
                pad_per_seg: 2,
                sep_w: arrow_w,
                slice_trail_w: arrow_w,
                mono: false,
                sep_str,
            }
        }
    }
}

fn write_sgr<W: IoWrite>(idx: u8, base: u8, ansi16: bool, out: &mut W) -> io::Result<()> {
    if ansi16 && idx < 16 {
        let code = if idx < 8 { base + idx } else { base + 52 + idx };
        write!(out, "\x1b[{code}m")
    } else {
        write!(out, "\x1b[{};5;{idx}m", base + 8)
    }
}

fn ansi_color(idx: u8, ansi16: bool) -> Color {
    use Color::*;
    const ANSI16: [Color; 16] = [
        Black,
        Red,
        Green,
        Yellow,
        Blue,
        Magenta,
        Cyan,
        Gray,
        DarkGray,
        LightRed,
        LightGreen,
        LightYellow,
        LightBlue,
        LightMagenta,
        LightCyan,
        White,
    ];
    if ansi16 && idx < 16 {
        ANSI16[usize::from(idx)]
    } else {
        Indexed(idx)
    }
}

/// Backend-independent styled text run shared by ANSI terminal and `ratatui` renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StyledRun {
    text: Cow<'static, str>,
    fg: Option<u8>,
    bg: Option<u8>,
    bold: bool,
    reversed: bool,
}

impl StyledRun {
    fn raw(text: impl Into<Cow<'static, str>>) -> Self {
        Self {
            text: text.into(),
            fg: None,
            bg: None,
            bold: false,
            reversed: false,
        }
    }

    fn styled(text: impl Into<Cow<'static, str>>, fg: u8, bg: Option<u8>, bold: bool) -> Self {
        Self {
            text: text.into(),
            fg: Some(fg),
            bg,
            bold,
            reversed: false,
        }
    }

    fn reversed(mut self) -> Self {
        self.reversed = true;
        self
    }

    fn write_ansi<W: IoWrite>(&self, ansi16: bool, out: &mut W) -> io::Result<()> {
        if self.fg.is_none() && self.bg.is_none() && !self.bold && !self.reversed {
            return write!(out, "{}", self.text);
        }
        if let Some(bg) = self.bg {
            write_sgr(bg, 40, ansi16, out)?;
        }
        if self.bold {
            write!(out, "\x1b[1m")?;
        }
        if self.reversed {
            write!(out, "\x1b[7m")?;
        }
        if let Some(fg) = self.fg {
            write_sgr(fg, 30, ansi16, out)?;
        }
        write!(out, "{}\x1b[0m", self.text)
    }

    fn into_span(self, ansi16: bool) -> Span<'static> {
        if self.fg.is_none() && self.bg.is_none() && !self.bold && !self.reversed {
            return Span::raw(self.text);
        }
        let mut style = Style::default();
        if let Some(fg) = self.fg {
            style = style.fg(ansi_color(fg, ansi16));
        }
        if let Some(bg) = self.bg {
            style = style.bg(ansi_color(bg, ansi16));
        }
        if self.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.reversed {
            style = style.add_modifier(Modifier::REVERSED);
        }
        Span::styled(self.text, style)
    }
}

fn push_space_runs(runs: &mut Vec<StyledRun>, mut count: usize) {
    const SPACES: &str = "                                                                ";
    while count > 0 {
        let chunk = count.min(SPACES.len());
        runs.push(StyledRun::raw(&SPACES[..chunk]));
        count -= chunk;
    }
}

impl Renderer<'_> {
    fn segment_run(
        &self,
        seg: &Segment,
        default_bg: u8,
        text: impl Into<Cow<'static, str>>,
    ) -> (u8, StyledRun) {
        if self.cfg.theme == ThemeStyle::Terminal {
            // Reversing the semantic ANSI 16-color against the terminal default bg
            // preserves contrast on both dark and light themes.
            let bg = seg.accent_bg.unwrap_or(seg.fg);
            let bold = seg.accent_bg.is_some() || seg.bold;
            return (bg, StyledRun::styled(text, bg, None, bold).reversed());
        }
        let (bg, fg, bold) = match seg.accent_bg {
            Some(bg) => (bg, self.pal.pl_accent_fg, true),
            None => (default_bg, seg.fg, seg.bold),
        };
        (bg, StyledRun::styled(text, fg, Some(bg), bold))
    }

    fn lower_row_groups(
        &self,
        groups: &[Vec<Segment>],
        term_width: Option<usize>,
    ) -> Vec<StyledRun> {
        let mut runs = Vec::new();
        let [first, rest @ ..] = groups else {
            return runs;
        };
        self.lower_slice(first, &mut runs);
        if rest.is_empty() {
            return runs;
        }
        let used: usize = groups
            .iter()
            .take(3)
            .map(|g| self.geom.slice_visible_width(g))
            .sum();
        let rem = term_width.unwrap_or(0).saturating_sub(used);
        match rest {
            [right] => {
                push_space_runs(&mut runs, rem.max(1));
                self.lower_slice(right, &mut runs);
            }
            [center, right, ..] => {
                let gap1 = (rem / 2).max(1);
                push_space_runs(&mut runs, gap1);
                self.lower_slice(center, &mut runs);
                push_space_runs(&mut runs, rem.saturating_sub(gap1).max(1));
                self.lower_slice(right, &mut runs);
            }
            [] => {}
        }
        runs
    }

    fn lower_slice(&self, segments: &[Segment], runs: &mut Vec<StyledRun>) {
        if self.geom.mono {
            for (i, seg) in segments.iter().enumerate() {
                if i > 0 {
                    runs.push(StyledRun::raw(self.geom.sep_str));
                }
                runs.push(StyledRun::raw(seg.text.clone()));
            }
            return;
        }

        let pal = self.pal;
        let glyphs = self.glyphs;

        match self.cfg.style {
            VisualStyle::Plain => {
                for (i, seg) in segments.iter().enumerate() {
                    if i > 0 {
                        runs.push(StyledRun::styled(self.geom.sep_str, pal.sep, None, false));
                    }
                    runs.push(StyledRun::styled(seg.text.clone(), seg.fg, None, seg.bold));
                }
            }
            VisualStyle::Pill => {
                for (i, seg) in segments.iter().enumerate() {
                    if i > 0 {
                        runs.push(StyledRun::raw(" "));
                    }
                    if let Some((cap_l, cap_r)) = glyphs.pill_caps {
                        let (bg, body) = self.segment_run(seg, pal.pill_bg, seg.text.clone());
                        runs.push(StyledRun::styled(cap_l, bg, None, false));
                        runs.push(body);
                        runs.push(StyledRun::styled(cap_r, bg, None, false));
                    } else {
                        let (_, body) =
                            self.segment_run(seg, pal.pill_bg, format!(" {} ", seg.text));
                        runs.push(body);
                    }
                }
            }
            VisualStyle::Powerline => {
                let mut prev_bg = None;
                for (i, seg) in segments.iter().enumerate() {
                    let default_bg = if i.is_multiple_of(2) {
                        pal.pl_bg_a
                    } else {
                        pal.pl_bg_b
                    };
                    let (bg, body) = self.segment_run(seg, default_bg, format!(" {} ", seg.text));
                    if let Some(p_bg) = prev_bg {
                        if body.reversed && p_bg == bg {
                            let thin = if glyphs.pl_right == "\u{e0b0}" {
                                "\u{e0b1}"
                            } else {
                                glyphs.pl_right
                            };
                            runs.push(StyledRun::styled(thin, bg, None, false).reversed());
                        } else {
                            runs.push(StyledRun::styled(glyphs.pl_right, p_bg, Some(bg), false));
                        }
                    }
                    runs.push(body);
                    prev_bg = Some(bg);
                }
                if let Some(last_bg) = prev_bg {
                    runs.push(StyledRun::styled(glyphs.pl_right, last_bg, None, false));
                }
            }
        }
    }

    pub(super) fn write_row_groups<W: IoWrite>(
        &self,
        groups: &[Vec<Segment>],
        term_width: Option<usize>,
        out: &mut W,
    ) -> io::Result<()> {
        if groups.is_empty() {
            return Ok(());
        }
        let ansi16 = self.cfg.theme == ThemeStyle::Terminal;
        for run in self.lower_row_groups(groups, term_width) {
            run.write_ansi(ansi16, out)?;
        }
        writeln!(out)
    }

    pub(super) fn render_row_groups_line(
        &self,
        groups: &[Vec<Segment>],
        term_width: Option<usize>,
    ) -> Option<Line<'static>> {
        if groups.is_empty() {
            return None;
        }
        let ansi16 = self.cfg.theme == ThemeStyle::Terminal;
        let spans: Vec<Span<'static>> = self
            .lower_row_groups(groups, term_width)
            .into_iter()
            .map(|r| r.into_span(ansi16))
            .collect();
        Some(Line::from(spans))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::layout::{GlyphMode, LayoutConfig, ThemeStyle, VisualStyle, WidgetId};
    use crate::statusline::render::{Renderer, Segment};
    use crate::statusline::theme::palette_for;

    fn sample_groups(theme: ThemeStyle) -> Vec<Vec<Segment>> {
        let pal = palette_for(theme);
        vec![
            vec![
                Segment::accent(WidgetId::State, "THINKING".to_string(), pal.thinking),
                Segment::plain(WidgetId::CtxPct, "ctx 42%".to_string(), pal.ready, false),
            ],
            vec![Segment::plain(
                WidgetId::Vcs,
                "main".to_string(),
                pal.vcs_clean,
                false,
            )],
            vec![Segment::plain(
                WidgetId::Cost,
                "$0.42".to_string(),
                pal.cost,
                true,
            )],
        ]
    }

    fn assert_group_slice_parity(renderer: &Renderer<'_>, groups: &[Vec<Segment>], label: &str) {
        let runs = renderer.lower_row_groups(groups, Some(80));
        let mut ansi_buf = Vec::new();
        renderer
            .write_row_groups(groups, Some(80), &mut ansi_buf)
            .unwrap();
        let stripped = strip_ansi_escapes::strip_str(String::from_utf8(ansi_buf).unwrap());
        let line = renderer.render_row_groups_line(groups, Some(80)).unwrap();
        let line_text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            stripped.trim_end_matches('\n'),
            line_text,
            "visible text mismatch for {label}"
        );

        let span_styles: Vec<_> = line
            .spans
            .iter()
            .map(|s| {
                (
                    s.content.as_ref(),
                    s.style.fg,
                    s.style.bg,
                    s.style.add_modifier.contains(Modifier::BOLD),
                    s.style.add_modifier.contains(Modifier::REVERSED),
                )
            })
            .collect();
        let ansi16 = renderer.cfg.theme == ThemeStyle::Terminal;
        let run_styles: Vec<_> = runs
            .iter()
            .map(|r| {
                (
                    r.text.as_ref(),
                    r.fg.map(|c| ansi_color(c, ansi16)),
                    r.bg.map(|c| ansi_color(c, ansi16)),
                    r.bold,
                    r.reversed,
                )
            })
            .collect();
        assert_eq!(span_styles, run_styles, "span styles mismatch for {label}");
        assert!(
            !ansi16
                || line.spans.iter().all(|s| {
                    !matches!(s.style.fg, Some(Color::Indexed(_)))
                        && !matches!(s.style.bg, Some(Color::Indexed(_)))
                }),
            "Terminal theme emitted indexed ratatui color for {label}"
        );
    }

    fn assert_ansi_ratatui_parity(style: VisualStyle, theme: ThemeStyle, glyph_mode: GlyphMode) {
        let mut cfg = LayoutConfig::preset_minimal();
        cfg.style = style;
        cfg.theme = theme;
        cfg.glyph_mode = glyph_mode;
        cfg.no_color = false;

        let renderer = Renderer::new(&cfg);
        let groups = sample_groups(theme);
        let prefix = format!("{style:?}/{theme:?}/{glyph_mode:?}");
        for n in 1..=3 {
            assert_group_slice_parity(&renderer, &groups[..n], &format!("{prefix} ({n} groups)"));
        }
    }

    #[test]
    fn ansi_and_ratatui_emit_identical_styled_runs_across_all_visual_styles() {
        assert_ansi_ratatui_parity(VisualStyle::Plain, ThemeStyle::Mono, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Plain, ThemeStyle::Default, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Pill, ThemeStyle::Default, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Pill, ThemeStyle::Default, GlyphMode::Nerd);
        assert_ansi_ratatui_parity(VisualStyle::Powerline, ThemeStyle::Default, GlyphMode::Nerd);
        assert_ansi_ratatui_parity(VisualStyle::Plain, ThemeStyle::Terminal, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Pill, ThemeStyle::Terminal, GlyphMode::Nerd);
        assert_ansi_ratatui_parity(
            VisualStyle::Powerline,
            ThemeStyle::Terminal,
            GlyphMode::Nerd,
        );
    }

    #[test]
    fn terminal_theme_emits_ansi16_sgr_and_thin_chevron() {
        let chk = |style, groups: &[Vec<Segment>], sgr: &str| {
            let mut cfg = LayoutConfig::preset_minimal();
            (cfg.style, cfg.theme, cfg.glyph_mode) = (style, ThemeStyle::Terminal, GlyphMode::Nerd);
            let mut out = Vec::new();
            Renderer::new(&cfg)
                .write_row_groups(groups, Some(80), &mut out)
                .unwrap();
            let ansi = String::from_utf8(out).unwrap();
            assert!(
                !ansi.contains("\x1b[38;5;") && !ansi.contains("\x1b[48;5;") && ansi.contains(sgr),
                "{style:?}: expected {sgr:?} without 256-color SGR: {ansi:?}"
            );
        };
        let g = sample_groups(ThemeStyle::Terminal);
        chk(
            VisualStyle::Plain,
            &g[..1],
            "\x1b[1m\x1b[33mTHINKING\x1b[0m\x1b[90m · \x1b[0m",
        );
        chk(
            VisualStyle::Pill,
            &g[..1],
            "\x1b[33m\u{e0b6}\x1b[0m\x1b[1m\x1b[7m\x1b[33mTHINKING\x1b[0m\x1b[33m\u{e0b4}\x1b[0m",
        );
        chk(
            VisualStyle::Powerline,
            &g[..1],
            "\x1b[42m\x1b[33m\u{e0b0}\x1b[0m",
        );
        let pal = palette_for(ThemeStyle::Terminal);
        let same = vec![vec![
            Segment::plain(WidgetId::Cost, "$0.14".into(), pal.cost, false),
            Segment::plain(WidgetId::Quota5h, "5h 84%".into(), pal.ready, false),
        ]];
        chk(
            VisualStyle::Powerline,
            &same,
            "\x1b[7m\x1b[32m\u{e0b1}\x1b[0m",
        );
    }

    #[test]
    fn lower_row_groups_empty_returns_none_and_writes_nothing() {
        let cfg = LayoutConfig::preset_minimal();
        let renderer = Renderer::new(&cfg);
        let mut out = Vec::new();
        renderer.write_row_groups(&[], Some(80), &mut out).unwrap();
        assert_eq!(out, Vec::<u8>::new());
        assert!(renderer.render_row_groups_line(&[], Some(80)).is_none());
    }
}
