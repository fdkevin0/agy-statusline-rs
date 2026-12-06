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

/// Backend-independent styled text run shared by ANSI terminal and `ratatui` renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StyledRun {
    text: Cow<'static, str>,
    fg: Option<u8>,
    bg: Option<u8>,
    bold: bool,
}

impl StyledRun {
    fn raw(text: impl Into<Cow<'static, str>>) -> Self {
        Self {
            text: text.into(),
            fg: None,
            bg: None,
            bold: false,
        }
    }

    fn styled(text: impl Into<Cow<'static, str>>, fg: u8, bg: Option<u8>, bold: bool) -> Self {
        Self {
            text: text.into(),
            fg: Some(fg),
            bg,
            bold,
        }
    }

    fn write_ansi<W: IoWrite>(&self, out: &mut W) -> io::Result<()> {
        if self.fg.is_none() && self.bg.is_none() && !self.bold {
            return write!(out, "{}", self.text);
        }
        if let Some(bg) = self.bg {
            write!(out, "\x1b[48;5;{bg}m")?;
        }
        if self.bold {
            write!(out, "\x1b[1m")?;
        }
        if let Some(fg) = self.fg {
            write!(out, "\x1b[38;5;{fg}m")?;
        }
        write!(out, "{}\x1b[0m", self.text)
    }

    fn into_span(self) -> Span<'static> {
        if self.fg.is_none() && self.bg.is_none() && !self.bold {
            return Span::raw(self.text);
        }
        let mut style = Style::default();
        if let Some(fg) = self.fg {
            style = style.fg(Color::Indexed(fg));
        }
        if let Some(bg) = self.bg {
            style = style.bg(Color::Indexed(bg));
        }
        if self.bold {
            style = style.add_modifier(Modifier::BOLD);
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
    fn pill_colors(&self, seg: &Segment) -> (u8, u8, bool) {
        match seg.accent_bg {
            Some(abg) => (abg, self.pal.pl_accent_fg, true),
            None => (self.pal.pill_bg, seg.fg, seg.bold),
        }
    }

    fn powerline_colors(&self, idx: usize, seg: &Segment) -> (u8, u8, bool) {
        match seg.accent_bg {
            Some(accent) => (accent, self.pal.pl_accent_fg, true),
            None => (
                if idx.is_multiple_of(2) {
                    self.pal.pl_bg_a
                } else {
                    self.pal.pl_bg_b
                },
                seg.fg,
                seg.bold,
            ),
        }
    }

    fn two_group_gap(
        &self,
        left: &[Segment],
        right: &[Segment],
        term_width: Option<usize>,
    ) -> usize {
        let w = self.geom.slice_visible_width(left) + self.geom.slice_visible_width(right);
        term_width.unwrap_or(0).saturating_sub(w).max(1)
    }

    fn three_group_gaps(
        &self,
        left: &[Segment],
        center: &[Segment],
        right: &[Segment],
        term_width: Option<usize>,
    ) -> (usize, usize) {
        let w = self.geom.slice_visible_width(left)
            + self.geom.slice_visible_width(center)
            + self.geom.slice_visible_width(right);
        let rem = term_width.unwrap_or(0).saturating_sub(w);
        let gap1 = (rem / 2).max(1);
        let gap2 = rem.saturating_sub(gap1).max(1);
        (gap1, gap2)
    }

    fn lower_row_groups(
        &self,
        groups: &[Vec<Segment>],
        term_width: Option<usize>,
    ) -> Vec<StyledRun> {
        let mut runs = Vec::new();
        match groups {
            [] => {}
            [only] => self.lower_slice(only, &mut runs),
            [left, right] => {
                let gap = self.two_group_gap(left, right, term_width);
                self.lower_slice(left, &mut runs);
                push_space_runs(&mut runs, gap);
                self.lower_slice(right, &mut runs);
            }
            [left, center, right, ..] => {
                let (gap1, gap2) = self.three_group_gaps(left, center, right, term_width);
                self.lower_slice(left, &mut runs);
                push_space_runs(&mut runs, gap1);
                self.lower_slice(center, &mut runs);
                push_space_runs(&mut runs, gap2);
                self.lower_slice(right, &mut runs);
            }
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
                    let (bg, fg, bold) = self.pill_colors(seg);
                    if let Some((cap_l, cap_r)) = glyphs.pill_caps {
                        runs.push(StyledRun::styled(cap_l, bg, None, false));
                        runs.push(StyledRun::styled(seg.text.clone(), fg, Some(bg), bold));
                        runs.push(StyledRun::styled(cap_r, bg, None, false));
                    } else {
                        runs.push(StyledRun::styled(
                            format!(" {} ", seg.text),
                            fg,
                            Some(bg),
                            bold,
                        ));
                    }
                }
            }
            VisualStyle::Powerline => {
                let mut prev_bg: Option<u8> = None;
                for (i, seg) in segments.iter().enumerate() {
                    let (bg, fg, bold) = self.powerline_colors(i, seg);
                    if let Some(p_bg) = prev_bg {
                        runs.push(StyledRun::styled(glyphs.pl_right, p_bg, Some(bg), false));
                    }
                    runs.push(StyledRun::styled(
                        format!(" {} ", seg.text),
                        fg,
                        Some(bg),
                        bold,
                    ));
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
        for run in self.lower_row_groups(groups, term_width) {
            run.write_ansi(out)?;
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
        let spans: Vec<Span<'static>> = self
            .lower_row_groups(groups, term_width)
            .into_iter()
            .map(StyledRun::into_span)
            .collect();
        Some(Line::from(spans))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::layout::{GlyphMode, LayoutConfig, ThemeStyle, VisualStyle, WidgetId};
    use crate::statusline::render::{Renderer, Segment};

    fn sample_groups() -> Vec<Vec<Segment>> {
        vec![
            vec![
                Segment::accent(WidgetId::State, "THINKING".to_string(), 24),
                Segment::plain(WidgetId::CtxPct, "ctx 42%".to_string(), 78, false),
            ],
            vec![Segment::plain(
                WidgetId::Vcs,
                "main".to_string(),
                111,
                false,
            )],
            vec![Segment::plain(
                WidgetId::Cost,
                "$0.42".to_string(),
                220,
                true,
            )],
        ]
    }

    fn assert_group_slice_parity(
        renderer: &Renderer<'_>,
        active_groups: &[Vec<Segment>],
        label: &str,
    ) {
        let runs = renderer.lower_row_groups(active_groups, Some(80));
        let mut ansi_buf = Vec::new();
        renderer
            .write_row_groups(active_groups, Some(80), &mut ansi_buf)
            .expect("writing ANSI row groups succeeds");
        let ansi_str = String::from_utf8(ansi_buf).expect("ANSI output is valid UTF-8");
        let stripped = strip_ansi_escapes::strip_str(&ansi_str);
        let line = renderer
            .render_row_groups_line(active_groups, Some(80))
            .expect("non-empty groups yield a ratatui Line");
        let line_text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();

        assert_eq!(
            stripped.trim_end_matches('\n'),
            line_text,
            "ANSI and ratatui visible text match for {label}"
        );
        let span_styles: Vec<(&str, Option<Color>, Option<Color>, bool)> = line
            .spans
            .iter()
            .map(|span| {
                (
                    span.content.as_ref(),
                    span.style.fg,
                    span.style.bg,
                    span.style.add_modifier.contains(Modifier::BOLD),
                )
            })
            .collect();
        let run_styles: Vec<(&str, Option<Color>, Option<Color>, bool)> = runs
            .iter()
            .map(|run| {
                (
                    run.text.as_ref(),
                    run.fg.map(Color::Indexed),
                    run.bg.map(Color::Indexed),
                    run.bold,
                )
            })
            .collect();
        assert_eq!(
            span_styles, run_styles,
            "ratatui spans match lowered StyledRuns for {label}"
        );
    }

    fn assert_ansi_ratatui_parity(style: VisualStyle, theme: ThemeStyle, glyph_mode: GlyphMode) {
        let mut cfg = LayoutConfig::preset_minimal();
        cfg.style = style;
        cfg.theme = theme;
        cfg.glyph_mode = glyph_mode;
        cfg.no_color = false;

        let renderer = Renderer::new(&cfg);
        let groups = sample_groups();
        let prefix = format!("{style:?}/{theme:?}/{glyph_mode:?}");
        assert_group_slice_parity(&renderer, &groups[..1], &format!("{prefix} (1 group)"));
        assert_group_slice_parity(&renderer, &groups[..2], &format!("{prefix} (2 groups)"));
        assert_group_slice_parity(&renderer, &groups[..3], &format!("{prefix} (3 groups)"));
    }

    #[test]
    fn ansi_and_ratatui_emit_identical_styled_runs_across_all_visual_styles() {
        assert_ansi_ratatui_parity(VisualStyle::Plain, ThemeStyle::Mono, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Plain, ThemeStyle::Default, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Pill, ThemeStyle::Default, GlyphMode::Unicode);
        assert_ansi_ratatui_parity(VisualStyle::Pill, ThemeStyle::Default, GlyphMode::Nerd);
        assert_ansi_ratatui_parity(VisualStyle::Powerline, ThemeStyle::Default, GlyphMode::Nerd);
    }

    #[test]
    fn lower_row_groups_empty_returns_none_and_writes_nothing() {
        let cfg = LayoutConfig::preset_minimal();
        let renderer = Renderer::new(&cfg);
        let mut out = Vec::new();
        renderer
            .write_row_groups(&[], Some(80), &mut out)
            .expect("empty groups write cleanly");
        assert!(out.is_empty(), "empty groups write zero bytes");
        assert!(
            renderer.render_row_groups_line(&[], Some(80)).is_none(),
            "empty groups yield None line"
        );
    }
}
