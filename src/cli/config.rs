//! 3-pane `ratatui` + `crossterm` interactive TUI configurator with true-color live preview.

mod editor;

use std::io::{self, IsTerminal};
use std::path::Path;

use crossterm::event::{self, Event, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::agy::paths as agy_paths;
use crate::agy::settings::{apply_statusline_config, resolve_invoked_binary_path};
use crate::config::layout::{load_layout_config, save_layout_config, WidgetId, MAX_ROWS};
use crate::stats::tui::{step_idx, styled_block, ClickRegions, SpanBar};
use crate::statusline::render::render_statusline_lines;
use crate::statusline::{sample_preview_git, sample_preview_metadata, sample_preview_payload};
use crate::sys::terminal::enter_tui;
use editor::{ActivePane, ExitOutcome, PreviewWidth, SettingField, TuiEditorState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigFooterClick {
    NextPane,
    CyclePreset,
    CycleWidth,
    SaveAndApply,
    Quit,
    DropGrabbed,
}

#[derive(Default)]
struct UiHitMap {
    preview: Rect,
    canvas: Rect,
    catalog: Rect,
    catalog_inner: Rect,
    catalog_offset: usize,
    settings: Rect,
    settings_inner: Rect,
    settings_offset: usize,
    settings_dec_pos: Option<Position>,
    canvas_row_ys: Vec<(u16, usize)>,
    canvas_pills: ClickRegions<(usize, usize)>,
    footer_hits: ClickRegions<ConfigFooterClick>,
}

/// Launches the 3-pane interactive TUI layout configurator.
pub fn run_config_tui(config_path: &Path) -> io::Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "interactive config requires a TTY (use --show, --reset, or --preset)",
        ));
    }

    // An upgrade can replace the running executable while the editor is open.
    let launcher = resolve_invoked_binary_path();
    let mut state = TuiEditorState::new(load_layout_config(config_path));

    let (guard, mut terminal) = enter_tui()?;
    let mut outcome = ExitOutcome::Continue;
    let mut hit_map = UiHitMap::default();

    while outcome == ExitOutcome::Continue {
        terminal.draw(|frame| hit_map = draw_ui(frame, &state))?;
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                outcome = state.handle_key(key.code, key.modifiers);
            }
            Event::Mouse(mouse) => outcome = handle_mouse(&mut state, mouse, &hit_map),
            _ => {}
        }
    }

    drop(terminal);
    drop(guard);

    match outcome {
        ExitOutcome::SaveOnly => {
            save_layout_config(config_path, &state.config)?;
            println!("Saved layout config to {}", config_path.display());
        }
        ExitOutcome::SaveAndApply => {
            save_layout_config(config_path, &state.config)?;
            let settings_path = agy_paths::settings_path()?;
            apply_statusline_config(&settings_path, &launcher?, state.config.stack_with_default)?;
            println!("Saved layout config to {}", config_path.display());
            println!(
                "Applied statusLine (stack_with_default={}) to {}",
                state.config.stack_with_default,
                settings_path.display()
            );
        }
        ExitOutcome::Quit | ExitOutcome::Continue => println!("Cancelled without saving."),
    }
    Ok(())
}

fn build_preview_lines(state: &TuiEditorState, box_inner: u16) -> (Vec<Line<'static>>, usize) {
    let width = state.preview_width.resolve(box_inner);
    let lines = render_statusline_lines(
        &sample_preview_payload(width),
        &sample_preview_metadata(),
        &sample_preview_git(),
        &state.config,
    );
    (lines, width)
}

fn pane_block(title: impl Into<String>, active: bool, grabbed: bool) -> Block<'static> {
    let border = if active && grabbed {
        Color::Yellow
    } else if active {
        Color::Cyan
    } else {
        Color::DarkGray
    };
    let tstyle = Style::default()
        .fg(if active { border } else { Color::Gray })
        .add_modifier(Modifier::BOLD);
    styled_block(
        Some((title.into(), tstyle)),
        Style::default().fg(border),
        false,
    )
}

fn handle_mouse(state: &mut TuiEditorState, mouse: MouseEvent, map: &UiHitMap) -> ExitOutcome {
    let pos = Position::new(mouse.column, mouse.row);
    let inner_idx = |inner: Rect, off: usize| off + usize::from(mouse.row.saturating_sub(inner.y));
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(action) = map.footer_hits.hit(pos) {
                match action {
                    ConfigFooterClick::NextPane => state.focus_pane(state.active_pane.next()),
                    ConfigFooterClick::CyclePreset => state.apply_preset(state.preset.step(1)),
                    ConfigFooterClick::CycleWidth => {
                        state.preview_width = state.preview_width.next();
                    }
                    ConfigFooterClick::SaveAndApply => return ExitOutcome::SaveAndApply,
                    ConfigFooterClick::Quit => return ExitOutcome::Quit,
                    ConfigFooterClick::DropGrabbed => state.drop_grabbed(),
                }
                return ExitOutcome::Continue;
            }
            if map.preview.contains(pos) {
                state.preview_width = state.preview_width.next();
            } else if map.canvas.contains(pos) {
                if let Some((r, c)) = map.canvas_pills.hit(pos) {
                    state.click_canvas(r, Some(c));
                } else if let Some(&(_, r)) =
                    map.canvas_row_ys.iter().find(|&&(y, _)| y == mouse.row)
                {
                    state.click_canvas(r, None);
                } else {
                    state.focus_pane(ActivePane::Canvas { grabbed: false });
                }
            } else if map.catalog.contains(pos) {
                if map.catalog_inner.contains(pos) {
                    state.click_catalog(inner_idx(map.catalog_inner, map.catalog_offset));
                } else {
                    state.focus_pane(ActivePane::Catalog);
                }
            } else if map.settings.contains(pos) {
                if map.settings_inner.contains(pos) {
                    let dir = if map.settings_dec_pos == Some(pos) {
                        -1
                    } else {
                        1
                    };
                    state
                        .adjust_setting_at(inner_idx(map.settings_inner, map.settings_offset), dir);
                } else {
                    state.focus_pane(ActivePane::Settings);
                }
            }
        }
        MouseEventKind::Down(MouseButton::Right) => {
            if map.canvas.contains(pos) {
                if let Some((r, c)) = map.canvas_pills.hit(pos) {
                    state.remove_canvas_pill(r, c);
                }
            } else if map.settings_inner.contains(pos) {
                state.adjust_setting_at(inner_idx(map.settings_inner, map.settings_offset), -1);
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let delta = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                -1
            } else {
                1
            };
            if map.catalog.contains(pos) {
                state.scroll_catalog(delta);
            } else if map.settings.contains(pos) {
                state.scroll_settings(delta);
            } else if map.canvas.contains(pos) {
                state.scroll_canvas(delta);
            }
        }
        _ => {}
    }
    ExitOutcome::Continue
}

fn draw_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiEditorState,
) -> ClickRegions<ConfigFooterClick> {
    use ConfigFooterClick as F;
    let block = styled_block(None, Style::default().fg(Color::DarkGray), false);
    let style = Style::default().fg(if state.is_grabbed() {
        Color::Yellow
    } else {
        Color::Gray
    });
    let segments: &[(&str, Option<F>)] = if state.is_grabbed() {
        &[
            (
                "MOVE MODE:  ←/→ Swap on line  ·  ↑/↓ Move between Line 1–3  ·  ",
                None,
            ),
            ("Enter/Esc Drop", Some(F::DropGrabbed)),
        ]
    } else {
        &[
            ("Tab/Click Pane", Some(F::NextPane)),
            (
                "  ·  ↑↓←→/Scroll Nav  ·  Enter/Click Grab/Toggle  ·  RightClick Remove  ·  ",
                None,
            ),
            ("1-4 Preset", Some(F::CyclePreset)),
            ("  ·  ", None),
            ("w Width", Some(F::CycleWidth)),
            ("  ·  ", None),
            ("s Save+Apply", Some(F::SaveAndApply)),
            ("  ·  ", None),
            ("q Quit", Some(F::Quit)),
        ]
    };

    let mut bar = SpanBar::new(block.inner(area));
    for &(text, action) in segments {
        bar.push_clipped(text, style, action);
    }
    let (line, hits) = bar.finish();
    frame.render_widget(Paragraph::new(line).block(block), area);
    hits
}

fn draw_ui(frame: &mut Frame<'_>, state: &TuiEditorState) -> UiHitMap {
    let chunks = Layout::vertical([
        Constraint::Length(6),
        Constraint::Min(10),
        Constraint::Length(3),
    ])
    .split(frame.area());

    let (preview_lines, eff_w) = build_preview_lines(state, chunks[0].width.saturating_sub(4));
    let preview_title = match state.preview_width {
        PreviewWidth::Auto => format!(" Live Preview [Auto · {eff_w}col] "),
        _ => format!(" Live Preview [{}] ", state.preview_width.label()),
    };
    let preview_block = styled_block(
        Some((
            preview_title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )),
        Style::default().fg(Color::DarkGray),
        false,
    );
    frame.render_widget(
        Paragraph::new(preview_lines)
            .block(preview_block)
            .wrap(Wrap { trim: false }),
        chunks[0],
    );

    let mid = Layout::horizontal([
        Constraint::Percentage(46),
        Constraint::Percentage(27),
        Constraint::Percentage(27),
    ])
    .split(chunks[1]);

    let footer_hits = draw_footer(frame, chunks[2], state);
    let (canvas_row_ys, canvas_pills) = draw_canvas_pane(frame, mid[0], state);
    let (catalog_inner, catalog_offset) = draw_catalog_pane(frame, mid[1], state);
    let (settings_inner, settings_offset, settings_dec_pos) =
        draw_settings_pane(frame, mid[2], state);
    UiHitMap {
        preview: chunks[0],
        canvas: mid[0],
        catalog: mid[1],
        catalog_inner,
        catalog_offset,
        settings: mid[2],
        settings_inner,
        settings_offset,
        settings_dec_pos,
        canvas_row_ys,
        canvas_pills,
        footer_hits,
    }
}

struct CanvasLayout {
    lines: Vec<Line<'static>>,
    row_ys: Vec<(u16, usize)>,
    pills: ClickRegions<(usize, usize)>,
}

fn layout_canvas_lines(area: Rect, state: &TuiEditorState) -> CanvasLayout {
    let active = state.active_pane.is_canvas();
    let (mut lines, mut row_ys, mut pills) = (Vec::new(), Vec::new(), ClickRegions::default());
    let (inner_x, max_x) = (
        area.x.saturating_add(1),
        area.x.saturating_add(area.width.saturating_sub(1)),
    );
    let max_y = area.y.saturating_add(area.height.saturating_sub(1));
    let mut cur_y = area.y.saturating_add(1);

    for r in 0..MAX_ROWS {
        if cur_y < max_y {
            row_ys.push((cur_y, r));
        }
        let row_focused = active && state.canvas_row == r;
        let label_style = if row_focused {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mut spans = vec![Span::styled(format!("Line {}  ", r + 1), label_style)];
        let mut cur_x = inner_x.saturating_add(8);
        let items = &state.config.rows[r];
        if items.is_empty() {
            spans.push(Span::styled(
                "(empty)",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
        } else {
            for (c, w) in items.iter().enumerate() {
                let is_cur = row_focused && c == state.canvas_col;
                let grabbed = is_cur && state.is_grabbed();
                let text = format!(" {}{} ", if grabbed { "⇄ " } else { "" }, w.as_str());
                let style = if is_cur {
                    Style::default()
                        .bg(if grabbed { Color::Yellow } else { Color::Cyan })
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().bg(Color::DarkGray).fg(Color::White)
                };
                let pw = u16::try_from(text.width()).unwrap_or(u16::MAX);
                if c > 0 && cur_x.saturating_add(pw) > max_x {
                    lines.push(Line::from(spans));
                    cur_y = cur_y.saturating_add(1);
                    if cur_y < max_y {
                        row_ys.push((cur_y, r));
                    }
                    spans = vec![Span::raw("        ")];
                    cur_x = inner_x.saturating_add(8);
                }
                if cur_y < max_y {
                    pills.push(Rect::new(cur_x, cur_y, pw, 1), (r, c));
                }
                cur_x = cur_x.saturating_add(pw).saturating_add(1);
                spans.extend([Span::styled(text, style), Span::raw(" ")]);
            }
        }
        lines.extend([Line::from(spans), Line::raw("")]);
        cur_y = cur_y.saturating_add(2);
    }

    CanvasLayout {
        lines,
        row_ys,
        pills,
    }
}

type CanvasHits = (Vec<(u16, usize)>, ClickRegions<(usize, usize)>);

fn draw_canvas_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiEditorState) -> CanvasHits {
    let layout = layout_canvas_lines(area, state);
    frame.render_widget(
        Paragraph::new(layout.lines).block(pane_block(
            " 1. Layout Lines ",
            state.active_pane.is_canvas(),
            state.is_grabbed(),
        )),
        area,
    );
    (layout.row_ys, layout.pills)
}

fn draw_catalog_pane(frame: &mut Frame<'_>, area: Rect, state: &TuiEditorState) -> (Rect, usize) {
    let active = state.active_pane == ActivePane::Catalog;
    let block = pane_block(
        format!(" 2. Catalog (→ L{}) ", state.canvas_row + 1),
        active,
        false,
    );
    let inner = block.inner(area);
    let inner_h = usize::from(inner.height).max(1);
    let offset = state.catalog_idx.saturating_sub(inner_h.saturating_sub(1));
    let lines: Vec<Line<'static>> = WidgetId::ALL
        .iter()
        .enumerate()
        .skip(offset)
        .take(inner_h)
        .map(|(idx, &w)| {
            let placed = state
                .config
                .locate_widget_preferring_row(w, state.canvas_row);
            let badge =
                placed.map_or_else(|| "[    ]".to_string(), |(r, _)| format!("[✓ L{}]", r + 1));
            let style = if active && idx == state.catalog_idx {
                Style::default()
                    .bg(Color::Cyan)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(if placed.is_some() {
                    Color::White
                } else {
                    Color::DarkGray
                })
            };
            Line::styled(format!("{badge} {}", w.label()), style)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), area);
    (inner, offset)
}

fn draw_settings_pane(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiEditorState,
) -> (Rect, usize, Option<Position>) {
    let active = state.active_pane == ActivePane::Settings;
    let block = pane_block(" 3. Style & AGY ", active, false);
    let inner = block.inner(area);
    let inner_h = usize::from(inner.height).max(1);
    let offset = state.settings_idx.saturating_sub(inner_h.saturating_sub(1));
    let mut dec_pos = None;
    let lines: Vec<Line<'static>> = SettingField::ALL
        .iter()
        .enumerate()
        .skip(offset)
        .take(inner_h)
        .enumerate()
        .map(|(vis_row, (idx, &field))| {
            let (k, v) = field.row(state);
            if active && idx == state.settings_idx {
                let prefix = format!("▸ {k:<10} ");
                let dec_x = inner
                    .x
                    .saturating_add(u16::try_from(prefix.width()).unwrap_or(u16::MAX));
                let row_y = inner.y.saturating_add(vis_row as u16);
                if dec_x < inner.right() && row_y < inner.bottom() {
                    dec_pos = Some(Position::new(dec_x, row_y));
                }
                Line::styled(
                    format!("{prefix}< {v} >"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Line::from(vec![
                    Span::styled(format!("  {k:<10} "), Style::default().fg(Color::Gray)),
                    Span::styled(v, Style::default().fg(Color::Yellow)),
                ])
            }
        })
        .collect();

    frame.render_widget(Paragraph::new(lines).block(block), area);
    (inner, offset, dec_pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::layout::{LayoutConfig, Preset, SpeedMode, VisualStyle};

    fn send_mouse(
        state: &mut TuiEditorState,
        map: &UiHitMap,
        kind: MouseEventKind,
        column: u16,
        row: u16,
    ) -> ExitOutcome {
        let ev = MouseEvent {
            kind,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };
        handle_mouse(state, ev, map)
    }

    fn click(state: &mut TuiEditorState, map: &UiHitMap, col: u16, row: u16) -> ExitOutcome {
        send_mouse(
            state,
            map,
            MouseEventKind::Down(MouseButton::Left),
            col,
            row,
        )
    }

    fn click_footer(
        state: &mut TuiEditorState,
        map: &UiHitMap,
        action: ConfigFooterClick,
    ) -> ExitOutcome {
        let r = map.footer_hits.find(|a| *a == action).unwrap();
        click(state, map, r.x + 1, r.y)
    }

    fn pill_rect(map: &UiHitMap, row: usize, col: usize) -> Rect {
        map.canvas_pills.find(|&rc| rc == (row, col)).unwrap()
    }

    #[test]
    fn canvas_wrapping_updates_line_y_and_pill_hit_coordinates() {
        let state = TuiEditorState::new(LayoutConfig::preset_full());
        let layout = layout_canvas_lines(Rect::new(0, 0, 48, 18), &state);

        let line0_y = layout.row_ys.iter().find(|&&(_, r)| r == 0).unwrap().0;
        let line1_y = layout.row_ys.iter().find(|&&(_, r)| r == 1).unwrap().0;
        let last_row0 = layout.pills.iter().rfind(|p| p.action.0 == 0).unwrap().rect;
        let row1_pill = layout.pills.iter().find(|p| p.action.0 == 1).unwrap().rect;
        assert!(last_row0.y > line0_y);
        assert_eq!(line1_y, last_row0.y + 2);
        assert_eq!(row1_pill.y, line1_y);
        assert!(layout.row_ys.contains(&(last_row0.y, 0)));
    }

    #[test]
    fn config_mouse_clicks_move_mode_drop_setting_arrows_and_footer_actions() {
        let mut state = TuiEditorState::new(LayoutConfig::preset_minimal());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(150, 28)).unwrap();
        let mut map = UiHitMap::default();
        let redraw = |term: &mut ratatui::Terminal<_>, st: &TuiEditorState, m: &mut UiHitMap| {
            term.draw(|frame| *m = draw_ui(frame, st)).unwrap();
        };

        // Click already-selected pill (0, 0) to grab, then click footer Drop to release.
        redraw(&mut terminal, &state, &mut map);
        let p0 = pill_rect(&map, 0, 0);
        assert_eq!(
            click(&mut state, &map, p0.x + 1, p0.y),
            ExitOutcome::Continue
        );
        assert!(state.is_grabbed(), "clicking selected pill grabs it");
        redraw(&mut terminal, &state, &mut map);
        click_footer(&mut state, &map, ConfigFooterClick::DropGrabbed);
        assert!(!state.is_grabbed(), "clicking footer drop releases grab");

        // Grab pill (0, 0) ("State") and click pill (0, 2) to reorder on the same line.
        redraw(&mut terminal, &state, &mut map);
        let (p0, p2) = (pill_rect(&map, 0, 0), pill_rect(&map, 0, 2));
        click(&mut state, &map, p0.x + 1, p0.y);
        assert!(state.is_grabbed(), "re-grabbing p0 enters Move Mode");
        click(&mut state, &map, p2.x + 1, p2.y);
        assert!(!state.is_grabbed(), "dropping onto p2 exits Move Mode");
        assert_eq!(state.config.rows[0][2], WidgetId::State);

        // Grab pill (0, 2) ("State") and click Line 3 to move it across rows.
        redraw(&mut terminal, &state, &mut map);
        let moved = pill_rect(&map, 0, 2);
        let line3_y = map.canvas_row_ys.iter().find(|&&(_, r)| r == 2).unwrap().0;
        click(&mut state, &map, moved.x + 1, moved.y);
        assert!(state.is_grabbed());
        click(&mut state, &map, map.canvas.x + 2, line3_y);
        assert!(!state.is_grabbed());
        assert_eq!(state.canvas_row, 2);
        assert_eq!(state.config.rows[2], vec![WidgetId::State]);

        // Leaving Canvas while grabbed (Settings click, Catalog/Settings scroll, blank Canvas click) drops Move Mode.
        redraw(&mut terminal, &state, &mut map);
        let line3_pill = pill_rect(&map, 2, 0);
        click(&mut state, &map, line3_pill.x + 1, line3_pill.y);
        assert!(state.is_grabbed());
        click(&mut state, &map, map.settings.x + 1, map.settings.y);
        assert_eq!(
            (state.active_pane, state.is_grabbed()),
            (ActivePane::Settings, false)
        );

        state.click_canvas(2, Some(0));
        state.click_canvas(2, Some(0));
        assert!(state.is_grabbed());
        send_mouse(
            &mut state,
            &map,
            MouseEventKind::ScrollDown,
            map.catalog.x + 2,
            map.catalog.y + 2,
        );
        assert_eq!(
            (state.active_pane, state.is_grabbed()),
            (ActivePane::Catalog, false)
        );

        state.click_canvas(2, Some(0));
        state.click_canvas(2, Some(0));
        assert!(state.is_grabbed());
        send_mouse(
            &mut state,
            &map,
            MouseEventKind::ScrollDown,
            map.settings.x + 2,
            map.settings.y + 2,
        );
        assert_eq!(
            (state.active_pane, state.is_grabbed()),
            (ActivePane::Settings, false)
        );

        state.click_canvas(2, Some(0));
        state.click_canvas(2, Some(0));
        assert!(state.is_grabbed());
        click(&mut state, &map, map.canvas.x + 2, map.canvas.bottom() - 2);
        assert_eq!(
            (state.active_pane, state.is_grabbed()),
            (ActivePane::Canvas { grabbed: false }, false)
        );

        // Settings pane: clicking '<' on active Style row steps backward; clicking right steps forward.
        state.active_pane = ActivePane::Settings;
        state.settings_idx = 1;
        redraw(&mut terminal, &state, &mut map);
        let dec = map.settings_dec_pos.unwrap();
        assert_eq!(terminal.backend().buffer()[(dec.x, dec.y)].symbol(), "<");
        click(&mut state, &map, dec.x, dec.y);
        assert_eq!(state.config.style, VisualStyle::Powerline);
        click(&mut state, &map, dec.x + 3, dec.y);
        assert_eq!(state.config.style, VisualStyle::Plain);

        // Footer actions: NextPane, CycleWidth, CyclePreset, SaveAndApply, Quit.
        click_footer(&mut state, &map, ConfigFooterClick::NextPane);
        assert_eq!(state.active_pane, ActivePane::Canvas { grabbed: false });
        click_footer(&mut state, &map, ConfigFooterClick::CycleWidth);
        assert_eq!(state.preview_width, PreviewWidth::Wide120);
        click_footer(&mut state, &map, ConfigFooterClick::CyclePreset);
        assert_eq!(state.preset, Preset::Addon);
        assert_eq!(
            click_footer(&mut state, &map, ConfigFooterClick::SaveAndApply),
            ExitOutcome::SaveAndApply
        );
        assert_eq!(
            click_footer(&mut state, &map, ConfigFooterClick::Quit),
            ExitOutcome::Quit
        );
    }

    #[test]
    fn settings_pane_and_preview_reflect_median_speed_mode() {
        let mut cfg = LayoutConfig::preset_minimal();
        cfg.speed_mode = SpeedMode::Median;
        let state = TuiEditorState::new(cfg);

        let (preview_lines, _) = build_preview_lines(&state, 80);
        let preview_text: String = preview_lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(preview_text.contains("68 tok/s"));

        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 24)).unwrap();
        terminal
            .draw(|frame| {
                draw_settings_pane(frame, frame.area(), &state);
            })
            .unwrap();
        let buffer_text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(buffer_text.contains("Median"));
    }
}
