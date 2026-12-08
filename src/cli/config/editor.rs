//! Pure 3-pane TUI editor state machine for `agy-statusline config`.

use crossterm::event::{KeyCode, KeyModifiers};

use super::step_idx;
use crate::config::layout::{
    LayoutConfig, Preset, WidgetId, MAX_BAR_LENGTH, MAX_ROWS, MAX_SPEED_WARN_THRESHOLD,
    MIN_BAR_LENGTH, MIN_SPEED_WARN_THRESHOLD, SPEED_WARN_STEP,
};

const fn on_off(v: bool) -> &'static str {
    if v {
        "ON"
    } else {
        "OFF"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SettingField {
    Preset,
    Style,
    Theme,
    Separator,
    SpeedMode,
    CtxMode,
    SmartHide,
    GitDiff,
    BarWidth,
    AgyMode,
    Glyphs,
    Responsive,
    SpeedWarn,
}

impl SettingField {
    pub(super) const ALL: &'static [Self] = &[
        Self::Preset,
        Self::Style,
        Self::Theme,
        Self::Separator,
        Self::SpeedMode,
        Self::CtxMode,
        Self::SmartHide,
        Self::GitDiff,
        Self::BarWidth,
        Self::AgyMode,
        Self::Glyphs,
        Self::Responsive,
        Self::SpeedWarn,
    ];

    pub(super) fn row(self, state: &TuiEditorState) -> (&'static str, String) {
        let c = &state.config;
        let (label, val) = match self {
            Self::Preset => {
                let star = if c.matching_preset().is_none() {
                    "*"
                } else {
                    ""
                };
                ("Preset", format!("{}{star}", state.preset.label()))
            }
            Self::Style => ("Style", c.style.label().into()),
            Self::Theme => ("Theme", c.theme.label().into()),
            Self::Separator => ("Separator", c.separator.label().into()),
            Self::SpeedMode => ("Speed mode", c.speed_mode.label().into()),
            Self::CtxMode => (
                "Ctx mode",
                if c.ctx_remaining {
                    "Remaining %"
                } else {
                    "Used %"
                }
                .into(),
            ),
            Self::SmartHide => ("Smart hide", on_off(c.smart_hide).into()),
            Self::GitDiff => ("Git diff", on_off(c.show_git_diff).into()),
            Self::BarWidth => ("Bar width", format!("{} cols", c.bar_length)),
            Self::AgyMode => (
                "AGY mode",
                if c.stack_with_default {
                    "Stack Below"
                } else {
                    "Replace Default"
                }
                .into(),
            ),
            Self::Glyphs => ("Glyphs", c.glyph_mode.label().into()),
            Self::Responsive => ("Responsive", on_off(c.responsive).into()),
            Self::SpeedWarn => (
                "Speed warn",
                if c.speed_warn_threshold <= 0.0 {
                    "OFF".into()
                } else {
                    format!("{:.0} tok/s", c.speed_warn_threshold)
                },
            ),
        };
        (label, val)
    }

    fn adjust(self, state: &mut TuiEditorState, dir: isize) {
        let c = &mut state.config;
        match self {
            Self::Preset => state.apply_preset(state.preset.step(dir)),
            Self::Style => c.style = c.style.step(dir),
            Self::Theme => c.theme = c.theme.step(dir),
            Self::Separator => c.separator = c.separator.step(dir),
            Self::SpeedMode => c.speed_mode = c.speed_mode.step(dir),
            Self::CtxMode => c.ctx_remaining = !c.ctx_remaining,
            Self::SmartHide => c.smart_hide = !c.smart_hide,
            Self::GitDiff => c.show_git_diff = !c.show_git_diff,
            Self::BarWidth => {
                c.bar_length = (c.bar_length as isize + dir)
                    .clamp(MIN_BAR_LENGTH as isize, MAX_BAR_LENGTH as isize)
                    as usize;
            }
            Self::AgyMode => c.stack_with_default = !c.stack_with_default,
            Self::Glyphs => c.glyph_mode = c.glyph_mode.step(dir),
            Self::Responsive => c.responsive = !c.responsive,
            Self::SpeedWarn => {
                c.speed_warn_threshold = (c.speed_warn_threshold + (dir as f64) * SPEED_WARN_STEP)
                    .clamp(MIN_SPEED_WARN_THRESHOLD, MAX_SPEED_WARN_THRESHOLD);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivePane {
    Canvas { grabbed: bool },
    Catalog,
    Settings,
}

impl ActivePane {
    pub(super) const fn next(self) -> Self {
        match self {
            Self::Canvas { .. } => Self::Catalog,
            Self::Catalog => Self::Settings,
            Self::Settings => Self::Canvas { grabbed: false },
        }
    }

    pub(super) const fn prev(self) -> Self {
        match self {
            Self::Canvas { .. } => Self::Settings,
            Self::Catalog => Self::Canvas { grabbed: false },
            Self::Settings => Self::Catalog,
        }
    }

    pub(super) const fn is_canvas(self) -> bool {
        matches!(self, Self::Canvas { .. })
    }

    pub(super) const fn is_grabbed(self) -> bool {
        matches!(self, Self::Canvas { grabbed: true })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreviewWidth {
    Auto,
    Wide120,
    Narrow72,
}

impl PreviewWidth {
    pub(super) const fn next(self) -> Self {
        match self {
            Self::Auto => Self::Wide120,
            Self::Wide120 => Self::Narrow72,
            Self::Narrow72 => Self::Auto,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Wide120 => "120col",
            Self::Narrow72 => "72col",
        }
    }

    pub(super) fn resolve(self, box_inner: u16) -> usize {
        match self {
            Self::Auto => usize::from(box_inner).max(40),
            Self::Wide120 => 120,
            Self::Narrow72 => 72,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitOutcome {
    Continue,
    Quit,
    SaveOnly,
    SaveAndApply,
}

#[derive(Debug, Clone)]
pub(super) struct TuiEditorState {
    pub(super) config: LayoutConfig,
    pub(super) active_pane: ActivePane,
    /// Active Canvas row (`0..MAX_ROWS`); also the target row when toggling in Catalog.
    pub(super) canvas_row: usize,
    pub(super) canvas_col: usize,
    pub(super) catalog_idx: usize,
    pub(super) settings_idx: usize,
    pub(super) preset: Preset,
    pub(super) preview_width: PreviewWidth,
}

impl TuiEditorState {
    pub(super) fn new(mut config: LayoutConfig) -> Self {
        config.normalize();
        let preset = config.matching_preset().unwrap_or(Preset::Full);
        Self {
            config,
            active_pane: ActivePane::Canvas { grabbed: false },
            canvas_row: 0,
            canvas_col: 0,
            catalog_idx: 0,
            settings_idx: 0,
            preset,
            preview_width: PreviewWidth::Auto,
        }
    }

    pub(super) const fn is_grabbed(&self) -> bool {
        self.active_pane.is_grabbed()
    }

    pub(super) fn drop_grabbed(&mut self) {
        if let ActivePane::Canvas { grabbed } = &mut self.active_pane {
            *grabbed = false;
        }
    }

    pub(super) fn apply_preset(&mut self, preset: Preset) {
        self.config = self.config.with_preset_preserving_prefs(preset);
        self.preset = preset;
        (self.canvas_row, self.canvas_col) = (0, 0);
        self.drop_grabbed();
    }

    fn clamp_canvas_col(&mut self) {
        self.canvas_col = self
            .canvas_col
            .min(self.config.rows[self.canvas_row].len().saturating_sub(1));
    }

    fn swap_canvas(&mut self, dir: isize) {
        let row = &mut self.config.rows[self.canvas_row];
        let target = self.canvas_col as isize + dir;
        if self.canvas_col < row.len() && (0..row.len() as isize).contains(&target) {
            row.swap(self.canvas_col, target as usize);
            self.canvas_col = target as usize;
        }
    }

    fn move_grabbed_row(&mut self, delta: isize) {
        let next = self.canvas_row as isize + delta;
        if (0..MAX_ROWS as isize).contains(&next)
            && self.canvas_col < self.config.rows[self.canvas_row].len()
        {
            let w = self.config.rows[self.canvas_row].remove(self.canvas_col);
            self.canvas_row = next as usize;
            self.config.rows[self.canvas_row].push(w);
            self.canvas_col = self.config.rows[self.canvas_row].len() - 1;
        }
    }

    pub(super) fn focus_pane(&mut self, pane: ActivePane) {
        self.active_pane = pane;
    }

    pub(super) fn adjust_setting_at(&mut self, idx: usize, dir: isize) {
        self.focus_pane(ActivePane::Settings);
        if let Some(&field) = SettingField::ALL.get(idx) {
            self.settings_idx = idx;
            field.adjust(self, dir);
        }
    }

    /// Selects `ActivePane::Canvas` row `row` and optional pill `col`.
    /// While a pill is grabbed in Move Mode, clicking another pill or row drops it there.
    pub(super) fn click_canvas(&mut self, row: usize, col: Option<usize>) {
        if row >= MAX_ROWS {
            return;
        }
        let was_canvas = self.active_pane.is_canvas();
        let was_grabbed = self.is_grabbed();
        self.active_pane = ActivePane::Canvas { grabbed: false };
        let same_pill = was_canvas && self.canvas_row == row && col == Some(self.canvas_col);
        if was_grabbed {
            if same_pill || (self.canvas_row == row && col.is_none()) {
                return;
            }
            if self.canvas_col < self.config.rows[self.canvas_row].len() {
                let w = self.config.rows[self.canvas_row].remove(self.canvas_col);
                let target_len = self.config.rows[row].len();
                let insert_idx = col.map_or(target_len, |c| c.min(target_len));
                self.config.rows[row].insert(insert_idx, w);
                (self.canvas_row, self.canvas_col) = (row, insert_idx);
            }
            return;
        }
        self.canvas_row = row;
        if let Some(c) = col.filter(|&c| c < self.config.rows[row].len()) {
            self.canvas_col = c;
            self.active_pane = ActivePane::Canvas { grabbed: same_pill };
        } else {
            self.clamp_canvas_col();
        }
    }

    pub(super) fn scroll_canvas(&mut self, delta: isize) {
        self.active_pane = ActivePane::Canvas { grabbed: false };
        self.canvas_row = step_idx(self.canvas_row, delta, MAX_ROWS);
        self.clamp_canvas_col();
    }

    pub(super) fn remove_canvas_pill(&mut self, row: usize, col: usize) {
        if row < MAX_ROWS && col < self.config.rows[row].len() {
            self.active_pane = ActivePane::Canvas { grabbed: false };
            self.canvas_row = row;
            self.config.rows[row].remove(col);
            self.clamp_canvas_col();
        }
    }

    pub(super) fn click_catalog(&mut self, idx: usize) {
        self.focus_pane(ActivePane::Catalog);
        if idx < WidgetId::ALL.len() {
            self.catalog_idx = idx;
            self.toggle_catalog_widget();
        }
    }

    pub(super) fn scroll_catalog(&mut self, delta: isize) {
        self.focus_pane(ActivePane::Catalog);
        self.catalog_idx = step_idx(self.catalog_idx, delta, WidgetId::ALL.len());
    }

    pub(super) fn scroll_settings(&mut self, delta: isize) {
        self.focus_pane(ActivePane::Settings);
        self.settings_idx = step_idx(self.settings_idx, delta, SettingField::ALL.len());
    }

    fn toggle_catalog_widget(&mut self) {
        let widget = WidgetId::ALL[self.catalog_idx];
        match self.config.toggle_widget_in_row(widget, self.canvas_row) {
            Some(col) => self.canvas_col = col,
            None => self.clamp_canvas_col(),
        }
    }

    fn handle_canvas_key(&mut self, code: KeyCode, grabbed: bool) {
        if grabbed {
            match code {
                KeyCode::Left | KeyCode::Char('h') => self.swap_canvas(-1),
                KeyCode::Right | KeyCode::Char('l') => self.swap_canvas(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_grabbed_row(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_grabbed_row(1),
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char(' ' | 'm') => self.drop_grabbed(),
                _ => {}
            }
            return;
        }
        let row_len = self.config.rows[self.canvas_row].len();
        match code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll_canvas(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll_canvas(1),
            KeyCode::Left | KeyCode::Char('h') => {
                self.canvas_col = step_idx(self.canvas_col, -1, row_len);
            }
            KeyCode::Right | KeyCode::Char('l') => {
                self.canvas_col = step_idx(self.canvas_col, 1, row_len);
            }
            KeyCode::Char('[') => self.swap_canvas(-1),
            KeyCode::Char(']') => self.swap_canvas(1),
            KeyCode::Enter | KeyCode::Char('m') => {
                self.active_pane = if row_len == 0 {
                    ActivePane::Catalog
                } else {
                    ActivePane::Canvas { grabbed: true }
                };
            }
            KeyCode::Char(' ' | 'x') | KeyCode::Backspace | KeyCode::Delete => {
                if row_len == 0 {
                    if matches!(code, KeyCode::Char(' ')) {
                        self.active_pane = ActivePane::Catalog;
                    }
                } else if self.canvas_col < row_len {
                    self.config.rows[self.canvas_row].remove(self.canvas_col);
                    self.clamp_canvas_col();
                }
            }
            _ => {}
        }
    }

    /// Dispatches a key press and returns the resulting [`ExitOutcome`].
    pub(super) fn handle_key(&mut self, code: KeyCode, mods: KeyModifiers) -> ExitOutcome {
        if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
            return ExitOutcome::Quit;
        }
        match code {
            KeyCode::Tab => {
                self.active_pane = self.active_pane.next();
                return ExitOutcome::Continue;
            }
            KeyCode::BackTab => {
                self.active_pane = self.active_pane.prev();
                return ExitOutcome::Continue;
            }
            _ => {}
        }

        if !self.is_grabbed() {
            match code {
                KeyCode::Char('S') => return ExitOutcome::SaveOnly,
                KeyCode::Char('s') if mods.contains(KeyModifiers::CONTROL) => {
                    return ExitOutcome::SaveOnly
                }
                KeyCode::Char('s') => return ExitOutcome::SaveAndApply,
                KeyCode::Char('q') | KeyCode::Esc => return ExitOutcome::Quit,
                KeyCode::Char('w') => {
                    self.preview_width = self.preview_width.next();
                    return ExitOutcome::Continue;
                }
                KeyCode::Char(c @ '1'..='4') => {
                    if let Some(&preset) = Preset::ALL.get((c as u8 - b'1') as usize) {
                        self.apply_preset(preset);
                    }
                    return ExitOutcome::Continue;
                }
                _ => {}
            }
        }

        match self.active_pane {
            ActivePane::Canvas { grabbed } => self.handle_canvas_key(code, grabbed),
            ActivePane::Catalog => match code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_catalog(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_catalog(1),
                KeyCode::Char(' ') | KeyCode::Enter => self.toggle_catalog_widget(),
                KeyCode::Char('+') if WidgetId::ALL[self.catalog_idx] == WidgetId::Spacer => {
                    if let Some(col) = self.config.add_extra_spacer(self.canvas_row) {
                        self.canvas_col = col;
                    }
                }
                _ => {}
            },
            ActivePane::Settings => match code {
                KeyCode::Up | KeyCode::Char('k') => self.scroll_settings(-1),
                KeyCode::Down | KeyCode::Char('j') => self.scroll_settings(1),
                KeyCode::Left | KeyCode::Char('h') => {
                    SettingField::ALL[self.settings_idx].adjust(self, -1);
                }
                KeyCode::Right | KeyCode::Char('l' | ' ') | KeyCode::Enter => {
                    SettingField::ALL[self.settings_idx].adjust(self, 1);
                }
                _ => {}
            },
        }
        ExitOutcome::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::layout::{GlyphMode, SpeedMode, ThemeStyle, VisualStyle};

    fn press(ed: &mut TuiEditorState, code: KeyCode) -> ExitOutcome {
        ed.handle_key(code, KeyModifiers::NONE)
    }

    #[test]
    fn move_mode_swaps_within_and_across_rows() {
        let mut ed = TuiEditorState::new(LayoutConfig::preset_full());
        assert_eq!(press(&mut ed, KeyCode::Enter), ExitOutcome::Continue);
        assert!(ed.is_grabbed());
        press(&mut ed, KeyCode::Right);
        assert_eq!(ed.config.rows[0][1], WidgetId::State);

        press(&mut ed, KeyCode::Down);
        assert_eq!(ed.canvas_row, 1);
        assert_eq!(ed.config.rows[1].last().copied(), Some(WidgetId::State));
        press(&mut ed, KeyCode::Enter);
        assert!(!ed.is_grabbed());
    }

    #[test]
    fn catalog_adds_to_selected_target_line_and_settings_cycle() {
        let mut ed = TuiEditorState::new(LayoutConfig::preset_minimal());
        assert_eq!(ed.preset, Preset::Minimal);
        assert!(ed.config.matching_preset().is_some());

        press(&mut ed, KeyCode::Down);
        press(&mut ed, KeyCode::Down);
        assert_eq!(ed.canvas_row, 2);
        press(&mut ed, KeyCode::Enter);
        assert_eq!(ed.active_pane, ActivePane::Catalog);

        press(&mut ed, KeyCode::Down);
        press(&mut ed, KeyCode::Down);
        press(&mut ed, KeyCode::Char(' '));
        assert_eq!(ed.config.rows[2], vec![WidgetId::Directory]);
        assert!(ed.config.matching_preset().is_none());

        press(&mut ed, KeyCode::Tab);
        assert_eq!(ed.active_pane, ActivePane::Settings);
        press(&mut ed, KeyCode::Down);
        press(&mut ed, KeyCode::Right);
        assert_eq!(ed.config.style, VisualStyle::Pill);
        press(&mut ed, KeyCode::Down);
        press(&mut ed, KeyCode::Right);
        assert_eq!(ed.config.theme, ThemeStyle::Nord);

        ed.adjust_setting_at(4, 1);
        assert_eq!(ed.config.speed_mode, SpeedMode::Median);
        ed.adjust_setting_at(4, 1);
        assert_eq!(ed.config.speed_mode, SpeedMode::Instant);
        ed.adjust_setting_at(4, 1);
        assert_eq!(ed.config.speed_mode, SpeedMode::E2e);
        ed.adjust_setting_at(4, 1);
        assert_eq!(ed.config.speed_mode, SpeedMode::Weighted);

        ed.adjust_setting_at(10, 1);
        assert_eq!(ed.config.glyph_mode, GlyphMode::Nerd);
        ed.adjust_setting_at(11, 1);
        assert!(!ed.config.responsive);
        ed.adjust_setting_at(12, 1);
        assert!((ed.config.speed_warn_threshold - 40.0).abs() < 1e-6);
        ed.config.speed_warn_threshold = 5.0;
        ed.adjust_setting_at(12, -1);
        assert_eq!(ed.config.speed_warn_threshold, 0.0);
        ed.adjust_setting_at(12, -1);
        assert_eq!(ed.config.speed_warn_threshold, 0.0);

        assert_eq!(
            press(&mut ed, KeyCode::Char('s')),
            ExitOutcome::SaveAndApply
        );
        // Ctrl+C always exits even while a pill is grabbed in Move Mode.
        ed.active_pane = ActivePane::Canvas { grabbed: true };
        assert_eq!(
            ed.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            ExitOutcome::Quit
        );
    }

    #[test]
    fn mouse_helpers_select_toggle_and_scroll() {
        let mut ed = TuiEditorState::new(LayoutConfig::preset_minimal());
        ed.click_canvas(0, Some(1));
        assert!(!ed.is_grabbed());
        ed.click_canvas(0, Some(1));
        assert!(ed.is_grabbed());
        ed.remove_canvas_pill(0, 1);
        assert!(!ed.is_grabbed());

        ed.click_catalog(2);
        assert_eq!(ed.active_pane, ActivePane::Catalog);
        assert!(ed.config.rows[0].contains(&WidgetId::Directory));

        ed.scroll_settings(1);
        assert_eq!(ed.settings_idx, 1);
        ed.adjust_setting_at(1, 1);
        assert_eq!(ed.config.style, VisualStyle::Pill);
    }

    #[test]
    fn spacer_toggles_independently_across_rows() {
        let mut ed = TuiEditorState::new(LayoutConfig::preset_minimal());
        let spacer_idx = WidgetId::ALL.len() - 1;
        ed.click_catalog(spacer_idx);
        assert!(ed.config.rows[0].contains(&WidgetId::Spacer));

        ed.click_canvas(1, None);
        ed.click_catalog(spacer_idx);
        assert!(ed.config.rows[0].contains(&WidgetId::Spacer));
        assert!(ed.config.rows[1].contains(&WidgetId::Spacer));

        ed.click_catalog(spacer_idx);
        assert!(ed.config.rows[0].contains(&WidgetId::Spacer));
        assert!(!ed.config.rows[1].contains(&WidgetId::Spacer));
    }
}
