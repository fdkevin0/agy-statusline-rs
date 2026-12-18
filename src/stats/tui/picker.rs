//! Full-screen historical conversation browser powered by `tui-input` and `nucleo-matcher`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Cell, Paragraph, Row, TableState};
use ratatui::Frame;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::{
    cmp_opt_by, cmp_opt_f64, compute_header_hits, render_empty_pane, render_footer_items,
    right_cell, sort_header_cell, step_cycle, step_idx, ClickRegions, HeaderHits, Palette,
    PaneTable, ScreenAction, SpanBar, TableHit,
};
use crate::stats::metric::{format_pct, format_usd_short, ConversationSort, ConversationSortField};
use crate::stats::query::{
    filter_and_rank_conversations, group_conversations_by_workspace, SourceFilter,
};
use crate::stats::render::{
    format_conversation_cost, format_conversation_display_title, format_conversation_duration,
    format_conversation_source_tag, format_conversation_subagents, format_conversation_tokens,
    format_conversation_turns, format_diagnostics_compact,
};
use crate::stats::{ConversationListItem, ConversationStatus, ConversationsViewOptions};
use crate::sys::fmt::{format_tokens_string as fmt_tok, truncate_to_width};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerCmd {
    StartSearch,
    ExitSearch,
    ClearQuery,
    Esc,
    CycleSource,
    ToggleCwd,
    ToggleGroup,
    OpenSelected,
    CopyId,
    CycleSortField,
    ToggleSortDir,
    ToggleSubagents,
    Move(isize),
    JumpHome,
    JumpEnd,
    Reload,
    Back,
    Quit,
}

#[derive(Debug, Clone)]
enum PickerRow {
    GroupHeader {
        label: String,
        count: usize,
        total_tokens: u64,
        priced_usd: f64,
        has_priced: bool,
    },
    Conversation(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerCol {
    Sort(ConversationSortField),
    Diag,
}

impl PickerCol {
    const fn sort_field(self) -> Option<ConversationSortField> {
        match self {
            Self::Sort(field) => Some(field),
            Self::Diag => None,
        }
    }

    fn spec(self, show_full_time: bool) -> (Constraint, bool) {
        use ConversationSortField as F;
        match self {
            Self::Sort(F::Modified) => (
                Constraint::Length(if show_full_time { 16 } else { 11 }),
                false,
            ),
            Self::Sort(F::Id) | Self::Diag => (Constraint::Length(10), false),
            Self::Sort(F::Title) => (Constraint::Min(14), false),
            Self::Sort(F::Model | F::Workspace) => (Constraint::Length(14), false),
            Self::Sort(F::Turns) => (Constraint::Length(5), true),
            Self::Sort(F::Tokens | F::Cost) => (Constraint::Length(7), true),
            Self::Sort(F::CacheHit | F::Duration) => (Constraint::Length(6), true),
            Self::Sort(F::Subagents) => (Constraint::Length(4), true),
            Self::Sort(F::Source) => (Constraint::Length(4), false),
        }
    }

    fn header(self, sort: ConversationSort, right: bool, pal: &Palette) -> Cell<'static> {
        match self {
            Self::Sort(field) => sort_header_cell(
                field.header_label(),
                sort.field == field,
                sort.dir,
                right,
                pal,
            ),
            Self::Diag => Cell::from("Diag").style(pal.dim()),
        }
    }
}

fn cmp_conversations(
    a: &ConversationListItem,
    b: &ConversationListItem,
    sort: ConversationSort,
) -> Ordering {
    let ci = |x: &&str, y: &&str| x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
    let ord = match sort.field {
        ConversationSortField::Modified => sort
            .dir
            .apply(a.last_modified_secs.cmp(&b.last_modified_secs)),
        ConversationSortField::Id => sort.dir.apply(a.conversation_id.cmp(&b.conversation_id)),
        ConversationSortField::Title => {
            cmp_opt_by(a.title.as_deref(), b.title.as_deref(), sort.dir, ci)
        }
        ConversationSortField::Model => {
            cmp_opt_by(a.model.as_deref(), b.model.as_deref(), sort.dir, ci)
        }
        ConversationSortField::Workspace => {
            cmp_opt_by(a.workspace.as_deref(), b.workspace.as_deref(), sort.dir, ci)
        }
        ConversationSortField::Turns => sort.dir.apply(a.turns.cmp(&b.turns)),
        ConversationSortField::Tokens => sort.dir.apply(a.total_tokens.cmp(&b.total_tokens)),
        ConversationSortField::CacheHit => cmp_opt_f64(a.cache_hit_pct, b.cache_hit_pct, sort.dir),
        ConversationSortField::Cost => cmp_opt_f64(a.priced_usd, b.priced_usd, sort.dir),
        ConversationSortField::Duration => {
            cmp_opt_by(a.duration_secs, b.duration_secs, sort.dir, Ord::cmp)
        }
        ConversationSortField::Subagents => sort.dir.apply(a.subagent_count.cmp(&b.subagent_count)),
        ConversationSortField::Source => sort.dir.apply(a.source.cmp(&b.source)),
    };
    ord.then_with(|| b.last_modified_secs.cmp(&a.last_modified_secs))
        .then_with(|| a.conversation_id.cmp(&b.conversation_id))
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "TUI screen state with independent filter toggles and column-presence flags"
)]
pub(super) struct PickerScreen {
    items: Vec<ConversationListItem>,
    filtered: Vec<usize>,
    display_rows: Vec<PickerRow>,
    selected: usize,
    scroll_offset: usize,
    input: Input,
    searching: bool,
    show_subagents: bool,
    source_filter: SourceFilter,
    current_dir: Option<PathBuf>,
    cwd_only: bool,
    grouped: bool,
    sort: ConversationSort,
    has_cli: bool,
    has_desktop: bool,
    has_cost: bool,
    has_diag: bool,
    active_id: Option<String>,
    status_msg: Option<String>,
    search_bar: Rect,
    search_hits: ClickRegions<PickerCmd>,
    footer_hits: ClickRegions<PickerCmd>,
    table_hit: TableHit,
    header_hits: HeaderHits<Option<ConversationSortField>>,
    last_list_width: Option<usize>,
}

impl PickerScreen {
    pub(super) fn new(
        items: Vec<ConversationListItem>,
        active_id: Option<&str>,
        view: &ConversationsViewOptions<'_>,
        sort: ConversationSort,
    ) -> Self {
        let current_dir = view.current_dir.map(Path::to_path_buf);
        let mut screen = Self {
            input: Input::new(view.query.unwrap_or("").trim().to_string()),
            show_subagents: view.show_subagents,
            cwd_only: view.cwd_only && current_dir.is_some(),
            current_dir,
            grouped: view.group_by_workspace,
            sort,
            active_id: active_id.map(str::to_ascii_lowercase),
            ..Default::default()
        };
        screen.replace_items(items, active_id);
        screen
    }

    fn sync_item_flags(&mut self) {
        self.has_cli = self.items.iter().any(|it| it.source == "cli");
        self.has_desktop = self.items.iter().any(|it| it.source == "desktop");
        self.has_cost = self.items.iter().any(|it| it.priced_usd.is_some());
        self.has_diag = self.items.iter().any(|it| !it.diagnostics.is_empty());
    }

    fn selected_conversation_id(&self) -> Option<String> {
        match self.display_rows.get(self.selected) {
            Some(PickerRow::Conversation(idx)) => Some(self.items[*idx].conversation_id.clone()),
            _ => None,
        }
    }

    fn edge_selectable_row(&self, last: bool) -> usize {
        let is_conv = |r: &PickerRow| matches!(r, PickerRow::Conversation(_));
        if last {
            self.display_rows.iter().rposition(is_conv)
        } else {
            self.display_rows.iter().position(is_conv)
        }
        .unwrap_or(0)
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.display_rows.len();
        let target = step_idx(self.selected, delta, len);
        let is_conv = |&i: &usize| matches!(self.display_rows[i], PickerRow::Conversation(_));
        if len == 0 {
            self.selected = 0;
        } else if is_conv(&target) {
            self.selected = target;
        } else if let Some(pos) = if delta >= 0 {
            (target..len)
                .find(is_conv)
                .or_else(|| (0..target).rev().find(is_conv))
        } else {
            (0..=target)
                .rev()
                .find(is_conv)
                .or_else(|| (target..len).find(is_conv))
        } {
            self.selected = pos;
        }
    }

    fn select_conversation_id(&mut self, id: &str) {
        if let Some(pos) = self.display_rows.iter().position(|row| {
            matches!(row, PickerRow::Conversation(idx) if self.items[*idx].conversation_id == id)
        }) {
            self.selected = pos;
        }
    }

    pub(super) fn active_id(&self) -> Option<&str> {
        self.active_id.as_deref()
    }

    pub(super) fn sort(&self) -> ConversationSort {
        self.sort
    }

    pub(super) fn set_active_id(&mut self, active_id: Option<&str>) {
        self.active_id = active_id.map(str::to_ascii_lowercase);
    }

    pub(super) fn set_status_msg(&mut self, msg: impl Into<String>) {
        self.status_msg = Some(msg.into());
    }

    fn reset_and_recompute(&mut self) {
        (self.selected, self.scroll_offset) = (0, 0);
        self.recompute_filtered();
    }

    pub(super) fn replace_items(
        &mut self,
        items: Vec<ConversationListItem>,
        active_id: Option<&str>,
    ) {
        self.active_id = active_id.map(str::to_ascii_lowercase);
        self.items = items;
        self.sync_item_flags();
        if let Some(active) = self.active_id.as_deref() {
            if self
                .items
                .iter()
                .any(|it| it.conversation_id == active && it.parent_conversation_id.is_some())
            {
                self.show_subagents = true;
            }
        }
        self.recompute_filtered();
        if let Some(active) = self.active_id.clone() {
            self.select_conversation_id(&active);
        }
    }

    /// Updates the conversation list on a live watch tick without interrupting search
    /// input or losing the currently highlighted conversation.
    pub(super) fn refresh_items_live(&mut self, items: Vec<ConversationListItem>) {
        let selected_id = self.selected_conversation_id();
        self.items = items;
        self.sync_item_flags();
        self.recompute_filtered();
        if let Some(sel_id) = selected_id.as_deref() {
            self.select_conversation_id(sel_id);
        }
    }

    fn recompute_filtered(&mut self) {
        let cwd_filter = self
            .cwd_only
            .then_some(self.current_dir.as_deref())
            .flatten();
        self.filtered = filter_and_rank_conversations(
            &self.items,
            self.input.value(),
            self.show_subagents,
            self.source_filter,
            cwd_filter,
        );
        if self.input.value().trim().is_empty() || self.sort != ConversationSort::default() {
            self.filtered
                .sort_by(|&a, &b| cmp_conversations(&self.items[a], &self.items[b], self.sort));
        }

        if self.grouped {
            let groups = group_conversations_by_workspace(&self.items, &self.filtered);
            let mut rows = Vec::with_capacity(self.filtered.len() + groups.len());
            for g in groups {
                rows.push(PickerRow::GroupHeader {
                    label: g.label,
                    count: g.indices.len(),
                    total_tokens: g.total_tokens,
                    priced_usd: g.priced_usd,
                    has_priced: g.has_priced,
                });
                rows.extend(g.indices.into_iter().map(PickerRow::Conversation));
            }
            self.display_rows = rows;
        } else {
            self.display_rows = self
                .filtered
                .iter()
                .copied()
                .map(PickerRow::Conversation)
                .collect();
        }

        if self.display_rows.is_empty() {
            (self.selected, self.scroll_offset) = (0, 0);
        } else {
            if self.selected >= self.display_rows.len() {
                self.selected = self.edge_selectable_row(true);
            }
            if !matches!(self.display_rows[self.selected], PickerRow::Conversation(_)) {
                self.selected = self.edge_selectable_row(false);
            }
        }
    }

    fn visible_columns(&self, inner_w: usize) -> Vec<PickerCol> {
        use ConversationSortField as F;
        [
            (PickerCol::Sort(F::Modified), true),
            (PickerCol::Sort(F::Id), true),
            (PickerCol::Sort(F::Title), true),
            (PickerCol::Sort(F::Model), inner_w >= 88),
            (
                PickerCol::Sort(F::Workspace),
                !self.grouped && inner_w >= 102,
            ),
            (PickerCol::Sort(F::Turns), inner_w >= 112),
            (PickerCol::Sort(F::Tokens), inner_w >= 64),
            (PickerCol::Sort(F::CacheHit), inner_w >= 120),
            (PickerCol::Sort(F::Cost), self.has_cost && inner_w >= 74),
            (PickerCol::Sort(F::Duration), inner_w >= 128),
            (PickerCol::Sort(F::Subagents), inner_w >= 134),
            (
                PickerCol::Sort(F::Source),
                self.has_cli && self.has_desktop && inner_w >= 140,
            ),
            (PickerCol::Diag, self.has_diag && inner_w >= 150),
        ]
        .into_iter()
        .filter_map(|(col, visible)| visible.then_some(col))
        .collect()
    }

    fn apply_cmd(&mut self, cmd: PickerCmd, has_back: bool) -> ScreenAction {
        match cmd {
            PickerCmd::StartSearch => self.searching = true,
            PickerCmd::ExitSearch => self.searching = false,
            PickerCmd::ClearQuery => {
                self.input.reset();
                self.searching = false;
                self.reset_and_recompute();
            }
            PickerCmd::Esc => {
                if !self.input.value().is_empty()
                    || self.source_filter != SourceFilter::All
                    || self.cwd_only
                {
                    self.input.reset();
                    (self.source_filter, self.cwd_only) = (SourceFilter::All, false);
                    self.reset_and_recompute();
                } else {
                    return ScreenAction::Back;
                }
            }
            PickerCmd::CycleSource => {
                if (self.has_cli && self.has_desktop) || self.source_filter != SourceFilter::All {
                    self.source_filter = self.source_filter.next();
                    self.searching = false;
                    self.reset_and_recompute();
                }
            }
            PickerCmd::ToggleCwd => {
                if self.current_dir.is_some() {
                    self.cwd_only = !self.cwd_only;
                    self.searching = false;
                    self.reset_and_recompute();
                }
            }
            PickerCmd::ToggleGroup => {
                let pinned = self.selected_conversation_id();
                self.grouped = !self.grouped;
                self.searching = false;
                self.reset_and_recompute();
                if let Some(id) = pinned.as_deref() {
                    self.select_conversation_id(id);
                }
            }
            PickerCmd::OpenSelected => {
                if let Some(id) = self.selected_conversation_id() {
                    return ScreenAction::OpenConversation(id);
                }
                self.searching = false;
            }
            PickerCmd::CopyId => {
                if let Some(id) = self.selected_conversation_id() {
                    return ScreenAction::CopyId {
                        id,
                        is_subagent: false,
                    };
                }
            }
            PickerCmd::CycleSortField => {
                self.searching = false;
                let fields: Vec<_> = self
                    .visible_columns(self.last_list_width.unwrap_or(usize::MAX))
                    .into_iter()
                    .filter_map(PickerCol::sort_field)
                    .collect();
                let next_field =
                    step_cycle(&fields, self.sort.field, 1, ConversationSortField::Modified);
                self.sort = ConversationSort {
                    field: next_field,
                    dir: next_field.default_dir(),
                };
                self.reset_and_recompute();
            }
            PickerCmd::ToggleSortDir => {
                self.sort = self.sort.toggle_dir();
                self.reset_and_recompute();
            }
            PickerCmd::ToggleSubagents => {
                self.searching = false;
                self.show_subagents = !self.show_subagents;
                self.reset_and_recompute();
            }
            PickerCmd::Move(delta) => self.move_selection(delta),
            PickerCmd::JumpHome => {
                (self.selected, self.scroll_offset) = (self.edge_selectable_row(false), 0);
            }
            PickerCmd::JumpEnd => self.selected = self.edge_selectable_row(true),
            PickerCmd::Reload => {
                self.searching = false;
                return ScreenAction::Refresh;
            }
            PickerCmd::Back if has_back => return ScreenAction::Back,
            PickerCmd::Back => {}
            PickerCmd::Quit => return ScreenAction::Quit,
        }
        ScreenAction::Continue
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> ScreenAction {
        self.status_msg = None;
        let page = self.table_hit.data_rows.max(5) as isize;
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c' | 'C') => return ScreenAction::Quit,
                KeyCode::Char('n' | 'j') => return self.apply_cmd(PickerCmd::Move(1), true),
                KeyCode::Char('p' | 'k') => return self.apply_cmd(PickerCmd::Move(-1), true),
                _ => {}
            }
        }
        let cmd = if self.searching {
            match key.code {
                KeyCode::Esc => PickerCmd::ExitSearch,
                KeyCode::Enter => PickerCmd::OpenSelected,
                KeyCode::Up => PickerCmd::Move(-1),
                KeyCode::Down => PickerCmd::Move(1),
                KeyCode::PageUp => PickerCmd::Move(-page),
                KeyCode::PageDown => PickerCmd::Move(page),
                _ => {
                    if self
                        .input
                        .handle_event(&Event::Key(key))
                        .is_some_and(|c| c.value)
                    {
                        self.reset_and_recompute();
                    }
                    return ScreenAction::Continue;
                }
            }
        } else {
            match key.code {
                KeyCode::Char('q') => PickerCmd::Quit,
                KeyCode::Char('b') => PickerCmd::Back,
                KeyCode::Esc => PickerCmd::Esc,
                KeyCode::Char('/') => PickerCmd::StartSearch,
                KeyCode::Char('a') => PickerCmd::ToggleSubagents,
                KeyCode::Char('w') => PickerCmd::ToggleCwd,
                KeyCode::Char('W') => PickerCmd::ToggleGroup,
                KeyCode::Char('f') => PickerCmd::CycleSource,
                KeyCode::Char('s') => PickerCmd::CycleSortField,
                KeyCode::Char('S') => PickerCmd::ToggleSortDir,
                KeyCode::Char('r') => PickerCmd::Reload,
                KeyCode::Char('y') => PickerCmd::CopyId,
                KeyCode::Enter => PickerCmd::OpenSelected,
                KeyCode::Up | KeyCode::Char('k') => PickerCmd::Move(-1),
                KeyCode::Down | KeyCode::Char('j') => PickerCmd::Move(1),
                KeyCode::PageUp => PickerCmd::Move(-page),
                KeyCode::PageDown => PickerCmd::Move(page),
                KeyCode::Home | KeyCode::Char('g') => PickerCmd::JumpHome,
                KeyCode::End | KeyCode::Char('G') => PickerCmd::JumpEnd,
                _ => return ScreenAction::Continue,
            }
        };
        self.apply_cmd(cmd, true)
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, has_back: bool) -> ScreenAction {
        let pos = Position::new(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                self.status_msg = None;
                self.move_selection(if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    -3
                } else {
                    3
                });
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_msg = None;
                if let Some(cmd) = self
                    .search_hits
                    .hit(pos)
                    .or_else(|| self.footer_hits.hit(pos))
                {
                    return self.apply_cmd(cmd, has_back);
                }
                if self.search_bar.contains(pos) {
                    self.searching = true;
                } else if let Some(Some(col)) = self.header_hits.col_at(pos) {
                    self.searching = false;
                    self.sort = self.sort.click(col);
                    self.reset_and_recompute();
                } else if let Some(target) =
                    self.table_hit
                        .row_at(pos, self.scroll_offset, self.display_rows.len())
                {
                    if let PickerRow::Conversation(item_idx) = self.display_rows[target] {
                        if self.selected == target && !self.searching {
                            return ScreenAction::OpenConversation(
                                self.items[item_idx].conversation_id.clone(),
                            );
                        }
                        self.selected = target;
                    }
                    self.searching = false;
                } else {
                    self.searching = false;
                }
            }
            _ => {}
        }
        ScreenAction::Continue
    }

    pub(super) fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        timezone: &str,
        has_back: bool,
        pal: &Palette,
    ) {
        let sep = pal.sep();
        let sub_tag = if self.show_subagents {
            format!(" {sep} +Sub")
        } else {
            String::new()
        };
        let grp_tag = if self.grouped {
            format!(" {sep} Grouped")
        } else {
            String::new()
        };
        let title = format!(
            " agy-statusline conversations {sep} {}/{}{sub_tag}{grp_tag} {sep} {} {sep} {timezone} {sep} {} ",
            self.filtered.len(),
            self.items.len(),
            self.sort.label(pal.ascii),
            pal.sym("* Live", "● Live"),
        );
        let block = pal.pane_block(title, true);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 3 || inner.width < 16 {
            self.search_bar = Rect::default();
            self.search_hits = ClickRegions::default();
            self.footer_hits = ClickRegions::default();
            self.table_hit = TableHit::default();
            self.header_hits = HeaderHits::default();
            return;
        }

        let chunks = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
        self.draw_search_bar(frame, chunks[0], pal);
        self.draw_list(frame, chunks[1], area, pal);
        self.footer_hits = self.draw_footer(frame, chunks[2], has_back, pal);
    }

    fn draw_search_bar(&mut self, frame: &mut Frame<'_>, area: Rect, pal: &Palette) {
        self.search_bar = area;
        self.search_hits = ClickRegions::default();
        let query_val = self.input.value();
        if self.searching {
            let prefix_w = 3u16.min(area.width);
            let input_area = Rect {
                x: area.x.saturating_add(prefix_w),
                width: area.width.saturating_sub(prefix_w),
                ..area
            };
            frame.render_widget(
                Paragraph::new(Span::styled(" / ", pal.bold(Color::Cyan))),
                Rect {
                    width: prefix_w,
                    ..area
                },
            );
            let scroll = self
                .input
                .visual_scroll(usize::from(input_area.width.saturating_sub(1)).max(1));
            frame.render_widget(
                Paragraph::new(Span::styled(query_val.to_string(), pal.bold(Color::White)))
                    .scroll((0, scroll as u16)),
                input_area,
            );
            let cursor_x = input_area
                .x
                .saturating_add(self.input.visual_cursor().saturating_sub(scroll) as u16)
                .min(area.right().saturating_sub(1));
            frame.set_cursor_position(Position::new(cursor_x, area.y));
            return;
        }

        let mut bar = SpanBar::new(area);
        let cwd_badge = self
            .cwd_only
            .then(|| {
                self.current_dir.as_deref().map(|d| {
                    format!(
                        "[Cwd:{}]",
                        d.file_name().and_then(|n| n.to_str()).unwrap_or(".")
                    )
                })
            })
            .flatten();
        let src_badge = (self.source_filter != SourceFilter::All)
            .then(|| format!("[Src:{}]", self.source_filter.label()));

        if query_val.is_empty() {
            let _ = bar.push_click(
                " Press / to fuzzy-search by title, model, workspace, or ID",
                pal.dim(),
                PickerCmd::StartSearch,
            );
        } else {
            let clear_label = "(Esc clear)";
            let reserved = 5
                + clear_label.len()
                + src_badge.as_ref().map_or(0, |s| 2 + s.len())
                + cwd_badge.as_ref().map_or(0, |s| 2 + s.len());
            let total_w = usize::from(area.width);
            let budget = total_w
                .checked_sub(reserved)
                .filter(|&b| b > 0)
                .unwrap_or_else(|| total_w.saturating_sub(3));
            let _ = bar.push_click(" / ", pal.bold(Color::Yellow), PickerCmd::StartSearch);
            let _ = bar.push_click(
                truncate_to_width(query_val, budget, pal.ellipsis()),
                pal.bold(Color::Yellow),
                PickerCmd::StartSearch,
            );
            let _ = bar.push("  ", Style::default());
            let _ = bar.push_click(clear_label, pal.dim(), PickerCmd::ClearQuery);
        }
        for (badge, color, cmd) in [
            (cwd_badge, Color::Green, PickerCmd::ToggleCwd),
            (src_badge, Color::Yellow, PickerCmd::CycleSource),
        ] {
            if let Some(b) = badge {
                let _ = bar.push("  ", Style::default());
                let _ = bar.push_click(b, pal.bold(color), cmd);
            }
        }
        let (line, hits) = bar.finish();
        self.search_hits = hits;
        frame.render_widget(Paragraph::new(line), area);
    }

    fn draw_list(
        &mut self,
        frame: &mut Frame<'_>,
        list_area: Rect,
        outer_area: Rect,
        pal: &Palette,
    ) {
        if self.filtered.is_empty() {
            let msg = if self.items.is_empty() {
                "  No local conversation databases found."
            } else {
                "  No conversations match the current filter (press Esc to clear)."
            };
            self.table_hit = render_empty_pane(frame, list_area, None, msg, pal);
            self.header_hits = HeaderHits::default();
            return;
        }

        let inner_w = usize::from(list_area.width);
        self.last_list_width = Some(inner_w);
        let (show_full_time, ellipsis, active_mark) =
            (inner_w >= 82, pal.ellipsis(), pal.sym("*", "●"));
        let cols = self.visible_columns(inner_w);
        let specs: Vec<_> = cols.iter().map(|&col| col.spec(show_full_time)).collect();
        let widths: Vec<Constraint> = specs.iter().map(|s| s.0).collect();
        let header = Row::new(
            cols.iter()
                .zip(specs.iter())
                .map(|(&col, &(_, right))| col.header(self.sort, right, pal)),
        )
        .style(pal.dim());
        let hit_cols: Vec<_> = cols.iter().map(|&col| col.sort_field()).collect();
        self.header_hits = compute_header_hits(list_area, &hit_cols, &widths, false);

        let total_rows = self.display_rows.len();
        let visible_rows = usize::from(list_area.height).saturating_sub(1).max(1);
        let mut offset = self
            .scroll_offset
            .min(total_rows.saturating_sub(visible_rows));
        if self.selected < offset {
            offset = self.selected;
        } else if self.selected >= offset + visible_rows {
            offset = self.selected + 1 - visible_rows;
        }
        if self.grouped
            && offset > 0
            && self.selected == offset
            && matches!(
                self.display_rows.get(offset - 1),
                Some(PickerRow::GroupHeader { .. })
            )
        {
            offset -= 1;
        }
        self.scroll_offset = offset;
        let window_end = (offset + visible_rows).min(total_rows);
        let (group_arrow, sep) = (pal.sym(">", "▸"), pal.sep());
        let opt_trunc = |s: Option<&str>, max: usize| {
            s.map_or_else(|| "-".to_string(), |v| truncate_to_width(v, max, ellipsis))
        };

        // Viewport virtualization: build only the ~30-40 visible rows instead of all 1,000+ rows.
        let rows: Vec<Row<'static>> = self.display_rows[offset..window_end]
            .iter()
            .map(|row| match row {
                PickerRow::GroupHeader {
                    label,
                    count,
                    total_tokens,
                    priced_usd,
                    has_priced,
                } => {
                    let cost_part = if *has_priced {
                        format!(" {sep} {}", format_usd_short(*priced_usd))
                    } else {
                        String::new()
                    };
                    let summary = format!(
                        "{group_arrow} {label} ({count} {sep} {}{cost_part})",
                        fmt_tok(*total_tokens)
                    );
                    let hdr_style = if pal.no_color {
                        Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                    } else {
                        pal.bold(Color::Blue)
                    };
                    let mut cells = vec![Cell::from("").style(hdr_style); cols.len()];
                    cells[2] = Cell::from(summary).style(hdr_style);
                    Row::new(cells)
                }
                PickerRow::Conversation(idx) => {
                    let it = &self.items[*idx];
                    let is_active = self.active_id.as_deref() == Some(it.conversation_id.as_str());
                    let is_waiting = it.status == Some(ConversationStatus::Waiting);
                    let is_running = it.status == Some(ConversationStatus::Running);
                    let is_killed = it.status == Some(ConversationStatus::Killed);
                    let is_sub = it.parent_conversation_id.is_some();

                    let cells = cols.iter().map(|&col| match col {
                        PickerCol::Sort(ConversationSortField::Modified) => {
                            let s = if it.last_modified_local.is_empty() {
                                "-"
                            } else if show_full_time {
                                &it.last_modified_local
                            } else {
                                it.last_modified_local
                                    .get(5..16)
                                    .unwrap_or(&it.last_modified_local)
                            };
                            Cell::from(s.to_string()).style(pal.dim())
                        }
                        PickerCol::Sort(ConversationSortField::Id) => {
                            let short_id: String = it.conversation_id.chars().take(8).collect();
                            let (prefix, style) = if is_waiting {
                                (active_mark, pal.bold(Color::Yellow))
                            } else if is_running {
                                (active_mark, pal.bold(Color::Green))
                            } else if is_active {
                                (active_mark, pal.bold(Color::Cyan))
                            } else {
                                (" ", pal.dim())
                            };
                            Cell::from(format!("{prefix} {short_id}")).style(style)
                        }
                        PickerCol::Sort(ConversationSortField::Title) => {
                            let style = if is_waiting {
                                pal.bold(Color::Yellow)
                            } else if is_running {
                                pal.bold(Color::Green)
                            } else if is_active {
                                pal.bold(Color::White)
                            } else if is_sub {
                                pal.fg(Color::Magenta)
                            } else if it.title.is_none() || is_killed {
                                pal.dim()
                            } else {
                                Style::default()
                            };
                            Cell::from(format_conversation_display_title(it)).style(style)
                        }
                        PickerCol::Sort(ConversationSortField::Model) => {
                            Cell::from(opt_trunc(it.model.as_deref(), 14)).style(
                                if it.model.is_some() {
                                    pal.fg(Color::Cyan)
                                } else {
                                    pal.dim()
                                },
                            )
                        }
                        PickerCol::Sort(ConversationSortField::Workspace) => {
                            Cell::from(opt_trunc(it.workspace.as_deref(), 14))
                                .style(pal.fg(Color::Blue))
                        }
                        PickerCol::Sort(ConversationSortField::Turns) => {
                            right_cell(format_conversation_turns(it), pal.dim())
                        }
                        PickerCol::Sort(ConversationSortField::Tokens) => right_cell(
                            format_conversation_tokens(it),
                            if it.total_tokens > 0 {
                                Style::default()
                            } else {
                                pal.dim()
                            },
                        ),
                        PickerCol::Sort(ConversationSortField::CacheHit) => right_cell(
                            format_pct(it.cache_hit_pct),
                            pal.cache_hit_style(it.cache_hit_pct),
                        ),
                        PickerCol::Sort(ConversationSortField::Cost) => right_cell(
                            format_conversation_cost(it),
                            match it.priced_usd {
                                Some(c) if c >= 1.0 => pal.fg(Color::Yellow),
                                Some(_) => Style::default(),
                                None => pal.dim(),
                            },
                        ),
                        PickerCol::Sort(ConversationSortField::Duration) => {
                            right_cell(format_conversation_duration(it), pal.dim())
                        }
                        PickerCol::Sort(ConversationSortField::Subagents) => right_cell(
                            format_conversation_subagents(it),
                            if it.subagent_count > 0 {
                                pal.fg(Color::Magenta)
                            } else {
                                pal.dim()
                            },
                        ),
                        PickerCol::Sort(ConversationSortField::Source) => {
                            Cell::from(format_conversation_source_tag(it)).style(pal.dim())
                        }
                        PickerCol::Diag => {
                            let d = format_diagnostics_compact(&it.diagnostics, pal.ascii);
                            Cell::from(opt_trunc(d.as_deref(), 10)).style(
                                if it.diagnostics.is_empty() {
                                    pal.dim()
                                } else {
                                    pal.fg(Color::Yellow)
                                },
                            )
                        }
                    });
                    Row::new(cells)
                }
            })
            .collect();

        let sb_area = Rect::new(
            outer_area.x,
            list_area.y,
            outer_area.width,
            list_area.height,
        );
        let mut local_state = TableState::default();
        self.table_hit = PaneTable::new(rows, widths, self.selected, true)
            .header(header)
            .virtualized(offset, total_rows, sb_area)
            .render(frame, list_area, &mut local_state, pal);
    }

    fn draw_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        has_back: bool,
        pal: &Palette,
    ) -> ClickRegions<PickerCmd> {
        use PickerCmd as C;
        if self.searching {
            let prefix = format!(
                "Type to search {} {} Select",
                pal.sep(),
                pal.sym("Up/Dn", "↑↓")
            );
            return render_footer_items(
                frame,
                area,
                self.status_msg.as_deref(),
                pal,
                Some(&prefix),
                &[
                    (true, "Enter Open", C::OpenSelected),
                    (true, "Esc Done", C::ExitSearch),
                ],
            );
        }
        let items = [
            (true, "/ Search", C::StartSearch),
            (true, "Enter Open", C::OpenSelected),
            (true, "y Copy", C::CopyId),
            (true, "s/S Sort", C::CycleSortField),
            (self.current_dir.is_some(), "w Cwd", C::ToggleCwd),
            (true, "W Group", C::ToggleGroup),
            (true, "a Sub", C::ToggleSubagents),
            (self.has_cli && self.has_desktop, "f Src", C::CycleSource),
            (true, "r Reload", C::Reload),
            (has_back, "b Back", C::Back),
            (true, "q Quit", C::Quit),
        ];
        render_footer_items(
            frame,
            area,
            self.status_msg.as_deref(),
            pal,
            Some(pal.sym("j/k Select", "↑↓/jk Select")),
            &items,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::metric::SortDir;
    use crate::stats::test_util::{
        buf_text, click, click_rect, csort, hit_rect, key, mouse, rect_text, test_term, type_str,
        ASCII_PAL, PLAIN_PAL,
    };

    const ID_ROOT: &str = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    const ID_SUB: &str = "9a1482f2-6b16-434c-99cd-fe86aa60ab9c";
    const ID_DESK: &str = "deadbeef-1111-4111-8111-111111111111";

    fn item(
        id: &str,
        src: &str,
        title: &str,
        ws: Option<&str>,
        parent: Option<&str>,
        agent: Option<&str>,
        ts: i64,
    ) -> ConversationListItem {
        ConversationListItem {
            conversation_id: id.to_string(),
            source: src.to_string(),
            title: Some(title.to_string()),
            workspace: ws.map(str::to_string),
            workspace_paths: ws.map_or_else(Vec::new, |w| vec![format!("/work/{w}")]),
            agent_name: agent.map(str::to_string),
            parent_conversation_id: parent.map(str::to_string),
            subagent_count: usize::from(parent.is_none() && id.starts_with("8d03")),
            step_count: Some(20),
            last_modified_secs: ts,
            last_modified_local: "2026-11-24 18:00".to_string(),
            db_size_bytes: 32_000,
            model: Some("Gemini 4 Neon".to_string()),
            turns: 6,
            total_tokens: 120_000,
            cache_hit_pct: Some(82.5),
            priced_usd: Some(0.45),
            duration_secs: Some(300),
            ..Default::default()
        }
    }

    fn sample_items() -> Vec<ConversationListItem> {
        vec![
            item(
                ID_ROOT,
                "cli",
                "Cache Hit Investigation",
                Some("agy-statusline"),
                None,
                None,
                1_795_500_000,
            ),
            item(
                ID_SUB,
                "cli",
                "Subagent Research",
                None,
                Some(ID_ROOT),
                Some("research"),
                1_795_499_900,
            ),
            item(
                ID_DESK,
                "desktop",
                "Desktop UI Polish",
                Some("frontend-app"),
                None,
                None,
                1_795_490_000,
            ),
        ]
    }

    fn draw_picker(
        term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
        p: &mut PickerScreen,
        has_back: bool,
        pal: &Palette,
    ) -> String {
        term.draw(|f| p.draw(f, f.area(), "UTC+08:00", has_back, pal))
            .unwrap();
        buf_text(term.backend().buffer())
    }

    fn click_ftr(p: &mut PickerScreen, target: PickerCmd, has_back: bool) -> ScreenAction {
        let r = hit_rect(&p.footer_hits, target);
        p.handle_mouse(click_rect(r), has_back)
    }

    #[test]
    fn picker_supports_fuzzy_search_tui_input_editing_and_mouse_actions() {
        let mut p = PickerScreen::new(
            sample_items(),
            Some(ID_ROOT),
            &ConversationsViewOptions::default(),
            ConversationSort::default(),
        );
        assert_eq!(p.filtered.len(), 2);

        p.handle_key(key(KeyCode::Char('a')));
        assert_eq!(p.filtered.len(), 3);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 2);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 1);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 3);

        p.handle_key(key(KeyCode::Char('/')));
        assert!(p.searching);
        type_str("frnt pol", |k| {
            p.handle_key(k);
        });
        assert_eq!(p.filtered.len(), 1);
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            ScreenAction::OpenConversation(ID_DESK.to_string())
        );

        p.handle_key(key(KeyCode::Left));
        p.handle_key(key(KeyCode::Backspace));
        assert_eq!(p.input.value(), "frnt pl");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), ScreenAction::Continue);
        assert!(!p.searching);
        assert_eq!(p.handle_key(key(KeyCode::Esc)), ScreenAction::Continue);
        assert_eq!(p.input.value(), "");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), ScreenAction::Back);

        p.items[2].status = Some(ConversationStatus::Waiting);
        let mut term = test_term(120, 32);
        let pal = Palette {
            no_color: false,
            ascii: false,
        };
        let rendered = draw_picker(&mut term, &mut p, true, &pal);
        assert!(
            rendered.contains(
                "agy-statusline conversations · 3/3 · +Sub · Modified ↓ · UTC+08:00 · ● Live"
            ) && rendered.contains("● deadbeef")
                && rendered.contains("[wait] Desktop UI Polish"),
            "{rendered}"
        );
        assert!(rendered.contains("b Back"));

        p.handle_mouse(mouse(MouseEventKind::ScrollDown, 20, 10), true);
        assert_eq!(p.selected, 2);
        p.handle_mouse(mouse(MouseEventKind::ScrollUp, 20, 10), true);
        assert_eq!(p.selected, 0);

        let (list_x, row1_y) = (p.table_hit.pane.x + 2, p.table_hit.data_y0 + 1);
        assert_eq!(
            p.handle_mouse(click(list_x, row1_y), true),
            ScreenAction::Continue
        );
        assert_eq!(p.selected, 1);
        assert_eq!(
            p.handle_mouse(click(list_x, row1_y), true),
            ScreenAction::OpenConversation(ID_SUB.to_string())
        );

        let title_col = p
            .header_hits
            .cols
            .iter()
            .find(|c| c.col == Some(ConversationSortField::Title))
            .copied()
            .unwrap();
        let title_rect = Rect::new(
            title_col.x0,
            p.header_hits.y,
            title_col.x1 - title_col.x0,
            1,
        );
        let buf = term.backend().buffer();
        assert!(rect_text(buf, title_rect).contains("Title"));
        let wait_cell = buf.cell((title_col.x0, p.table_hit.data_y0 + 2)).unwrap();
        assert_eq!(wait_cell.fg, Color::Yellow);

        p.handle_mouse(click_rect(title_rect), true);
        assert_eq!(p.sort, csort(ConversationSortField::Title, SortDir::Asc));
        assert_eq!(
            p.items[p.filtered[0]].title.as_deref(),
            Some("Cache Hit Investigation")
        );
        p.handle_mouse(click_rect(title_rect), true);
        assert_eq!(p.sort, csort(ConversationSortField::Title, SortDir::Desc));
        assert_eq!(
            p.items[p.filtered[0]].title.as_deref(),
            Some("Subagent Research")
        );

        p.handle_key(key(KeyCode::Char('s')));
        assert_eq!(p.sort, csort(ConversationSortField::Model, SortDir::Asc));
        let expected_copy = ScreenAction::CopyId {
            id: p.items[p.filtered[p.selected]].conversation_id.clone(),
            is_subagent: false,
        };
        assert_eq!(p.handle_key(key(KeyCode::Char('y'))), expected_copy);
        assert_eq!(click_ftr(&mut p, PickerCmd::CopyId, true), expected_copy);

        p.selected = 1;
        let pinned_id = p.items[p.filtered[1]].conversation_id.clone();
        p.handle_key(key(KeyCode::Char('/')));
        let mut expanded = sample_items();
        expanded.push(item(
            "aaaa0000-1111-4111-8111-111111111111",
            "cli",
            "Zebra Live Session",
            Some("ws"),
            None,
            None,
            1_795_600_000,
        ));
        p.refresh_items_live(expanded);
        assert!(p.searching);
        assert_eq!(p.items[p.filtered[p.selected]].conversation_id, pinned_id);

        draw_picker(&mut term, &mut p, true, &ASCII_PAL);
        let footer_row = rect_text(term.backend().buffer(), Rect::new(1, 30, 118, 1));
        assert!(
            footer_row.contains("Up/Dn Select") && footer_row.is_ascii(),
            "{footer_row}"
        );
    }

    #[test]
    fn picker_mouse_clicks_search_badges_and_footer_actions() {
        let mut p = PickerScreen::new(
            sample_items(),
            None,
            &ConversationsViewOptions {
                query: Some("Cache"),
                ..Default::default()
            },
            ConversationSort::default(),
        );
        let mut term = test_term(120, 32);
        draw_picker(&mut term, &mut p, true, &PLAIN_PAL);
        assert_eq!(p.filtered.len(), 1);

        let clear_rect = hit_rect(&p.search_hits, PickerCmd::ClearQuery);
        assert_eq!(
            rect_text(term.backend().buffer(), clear_rect),
            "(Esc clear)"
        );
        assert_eq!(
            p.handle_mouse(click_rect(clear_rect), true),
            ScreenAction::Continue
        );
        assert_eq!((p.input.value(), p.filtered.len()), ("", 2));

        draw_picker(&mut term, &mut p, true, &PLAIN_PAL);
        click_ftr(&mut p, PickerCmd::ToggleSubagents, true);
        assert_eq!((p.show_subagents, p.filtered.len()), (true, 3));
        click_ftr(&mut p, PickerCmd::CycleSource, true);
        assert_eq!((p.source_filter, p.filtered.len()), (SourceFilter::Cli, 2));

        draw_picker(&mut term, &mut p, true, &PLAIN_PAL);
        let src_badge = hit_rect(&p.search_hits, PickerCmd::CycleSource);
        assert_eq!(rect_text(term.backend().buffer(), src_badge), "[Src:CLI]");
        p.handle_mouse(click_rect(src_badge), true);
        assert_eq!(
            (p.source_filter, p.filtered.len()),
            (SourceFilter::Desktop, 1)
        );

        assert_eq!(
            click_ftr(&mut p, PickerCmd::OpenSelected, true),
            ScreenAction::OpenConversation(ID_DESK.to_string())
        );
        click_ftr(&mut p, PickerCmd::StartSearch, true);
        assert!(p.searching);

        draw_picker(&mut term, &mut p, true, &PLAIN_PAL);
        let done_btn = hit_rect(&p.footer_hits, PickerCmd::ExitSearch);
        assert_eq!(rect_text(term.backend().buffer(), done_btn), "Esc Done");
        p.handle_mouse(click_rect(done_btn), true);
        assert!(!p.searching);

        draw_picker(&mut term, &mut p, true, &PLAIN_PAL);
        assert_eq!(
            click_ftr(&mut p, PickerCmd::Reload, true),
            ScreenAction::Refresh
        );
        let back_btn = hit_rect(&p.footer_hits, PickerCmd::Back);
        assert_eq!(rect_text(term.backend().buffer(), back_btn), "b Back");
        assert_eq!(
            p.handle_mouse(click_rect(back_btn), true),
            ScreenAction::Back
        );
        assert_eq!(click_ftr(&mut p, PickerCmd::Quit, true), ScreenAction::Quit);

        draw_picker(&mut term, &mut p, false, &PLAIN_PAL);
        assert!(p.footer_hits.find(|c| *c == PickerCmd::Back).is_none());

        let mut narrow_p = PickerScreen::new(
            sample_items(),
            None,
            &ConversationsViewOptions {
                query: Some("super-long-search-query-that-exceeds-narrow-terminal-width-by-far"),
                ..Default::default()
            },
            ConversationSort::default(),
        );
        let mut narrow_term = test_term(40, 16);
        draw_picker(&mut narrow_term, &mut narrow_p, false, &PLAIN_PAL);
        let search_line = rect_text(narrow_term.backend().buffer(), narrow_p.search_bar);
        assert!(
            search_line.contains("super-long") && search_line.contains("(Esc clear)"),
            "{search_line}"
        );
        let narrow_clear = hit_rect(&narrow_p.search_hits, PickerCmd::ClearQuery);
        narrow_p.handle_mouse(click_rect(narrow_clear), false);
        assert_eq!(narrow_p.input.value(), "");
    }

    #[test]
    fn picker_supports_cwd_toggle_and_workspace_grouping_navigation() {
        let cwd = PathBuf::from("/work/agy-statusline/src");
        let mut p = PickerScreen::new(
            sample_items(),
            None,
            &ConversationsViewOptions {
                current_dir: Some(&cwd),
                ..Default::default()
            },
            ConversationSort::default(),
        );
        assert_eq!(p.filtered.len(), 2);

        p.handle_key(key(KeyCode::Char('w')));
        assert_eq!(
            (
                p.cwd_only,
                p.filtered.len(),
                p.selected_conversation_id().as_deref()
            ),
            (true, 1, Some(ID_ROOT))
        );

        assert_eq!(p.handle_key(key(KeyCode::Esc)), ScreenAction::Continue);
        assert_eq!((p.cwd_only, p.filtered.len()), (false, 2));

        p.handle_key(key(KeyCode::Char('W')));
        assert_eq!(
            (
                p.grouped,
                p.display_rows.len(),
                p.selected,
                p.selected_conversation_id().as_deref()
            ),
            (true, 4, 1, Some(ID_ROOT))
        );
        p.handle_key(key(KeyCode::Char('j')));
        assert_eq!(
            (p.selected, p.selected_conversation_id().as_deref()),
            (3, Some(ID_DESK))
        );
        p.handle_key(key(KeyCode::Char('k')));
        assert_eq!(p.selected, 1);
    }
}
