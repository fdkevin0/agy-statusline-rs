//! Full-screen historical conversation browser powered by `tui-input` and `nucleo-matcher`.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Cell, Paragraph, Row, Scrollbar, ScrollbarOrientation, ScrollbarState, Table, TableState,
};
use ratatui::Frame;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;

use super::{
    compute_header_hits, render_footer_bar, right_cell, sort_header_cell, ClickRegions, HeaderHits,
    Palette, SpanBar, TableChrome, TableHit,
};
use crate::stats::metric::{
    format_pct, format_usd_short, ConversationSort, ConversationSortField, SortDir,
};
use crate::stats::query::{
    filter_and_rank_conversations, group_conversations_by_workspace, SourceFilter,
};
use crate::stats::render::{
    format_conversation_cost, format_conversation_display_title, format_diagnostics_compact,
};
use crate::stats::{ConversationListItem, ConversationStatus, ConversationsViewOptions};
use crate::sys::fmt::{
    format_duration_compact, format_tokens_string as fmt_tok, truncate_to_width,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PickerAction {
    Continue,
    Reload,
    Select(String),
    CopyId(String),
    Back,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerClick {
    StartSearch,
    ExitSearch,
    ClearQuery,
    CycleSource,
    ToggleCwd,
    ToggleGroup,
    OpenSelected,
    CopyId,
    CycleSortField,
    ToggleSubagents,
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

fn cmp_opt_str_ci(a: Option<&str>, b: Option<&str>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.to_ascii_lowercase().cmp(&vb.to_ascii_lowercase())),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_opt_f64(a: Option<f64>, b: Option<f64>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.total_cmp(&vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_opt_u64(a: Option<u64>, b: Option<u64>, dir: SortDir) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => dir.apply(va.cmp(&vb)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_conversations(
    a: &ConversationListItem,
    b: &ConversationListItem,
    sort: ConversationSort,
) -> Ordering {
    let ord = match sort.field {
        ConversationSortField::Modified => sort
            .dir
            .apply(a.last_modified_secs.cmp(&b.last_modified_secs)),
        ConversationSortField::Id => sort.dir.apply(a.conversation_id.cmp(&b.conversation_id)),
        ConversationSortField::Title => {
            cmp_opt_str_ci(a.title.as_deref(), b.title.as_deref(), sort.dir)
        }
        ConversationSortField::Model => {
            cmp_opt_str_ci(a.model.as_deref(), b.model.as_deref(), sort.dir)
        }
        ConversationSortField::Workspace => {
            cmp_opt_str_ci(a.workspace.as_deref(), b.workspace.as_deref(), sort.dir)
        }
        ConversationSortField::Turns => sort.dir.apply(a.turns.cmp(&b.turns)),
        ConversationSortField::Tokens => sort.dir.apply(a.total_tokens.cmp(&b.total_tokens)),
        ConversationSortField::CacheHit => cmp_opt_f64(a.cache_hit_pct, b.cache_hit_pct, sort.dir),
        ConversationSortField::Cost => cmp_opt_f64(a.priced_usd, b.priced_usd, sort.dir),
        ConversationSortField::Duration => cmp_opt_u64(a.duration_secs, b.duration_secs, sort.dir),
        ConversationSortField::Steps => match (a.step_count, b.step_count) {
            (Some(sa), Some(sb)) => sort.dir.apply(sa.cmp(&sb)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => sort.dir.apply(a.db_size_bytes.cmp(&b.db_size_bytes)),
        },
        ConversationSortField::Subagents => sort.dir.apply(a.subagent_count.cmp(&b.subagent_count)),
        ConversationSortField::Source => sort.dir.apply(a.source.cmp(&b.source)),
    };
    ord.then_with(|| b.last_modified_secs.cmp(&a.last_modified_secs))
        .then_with(|| a.conversation_id.cmp(&b.conversation_id))
}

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
    search_hits: ClickRegions<PickerClick>,
    footer_hits: ClickRegions<PickerClick>,
    table_hit: TableHit,
    header_hits: HeaderHits<Option<ConversationSortField>>,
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
            items: Vec::new(),
            filtered: Vec::new(),
            display_rows: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            input: Input::new(view.query.unwrap_or("").trim().to_string()),
            searching: false,
            show_subagents: view.show_subagents,
            source_filter: SourceFilter::All,
            cwd_only: view.cwd_only && current_dir.is_some(),
            current_dir,
            grouped: view.group_by_workspace,
            sort,
            has_cli: false,
            has_desktop: false,
            has_cost: false,
            has_diag: false,
            active_id: active_id.map(str::to_ascii_lowercase),
            status_msg: None,
            search_bar: Rect::default(),
            search_hits: ClickRegions::default(),
            footer_hits: ClickRegions::default(),
            table_hit: TableHit::default(),
            header_hits: HeaderHits::default(),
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

    fn selected_item_idx(&self) -> Option<usize> {
        match self.display_rows.get(self.selected) {
            Some(PickerRow::Conversation(idx)) => Some(*idx),
            _ => None,
        }
    }

    fn selected_conversation_id(&self) -> Option<String> {
        self.selected_item_idx()
            .map(|idx| self.items[idx].conversation_id.clone())
    }

    fn first_selectable_row(&self) -> usize {
        self.display_rows
            .iter()
            .position(|r| matches!(r, PickerRow::Conversation(_)))
            .unwrap_or(0)
    }

    fn last_selectable_row(&self) -> usize {
        self.display_rows
            .iter()
            .rposition(|r| matches!(r, PickerRow::Conversation(_)))
            .unwrap_or(0)
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.display_rows.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let target = if delta >= 0 {
            self.selected.saturating_add(delta as usize).min(len - 1)
        } else {
            self.selected.saturating_sub(delta.unsigned_abs())
        };
        if matches!(self.display_rows[target], PickerRow::Conversation(_)) {
            self.selected = target;
            return;
        }
        if delta >= 0 {
            if let Some(pos) =
                (target..len).find(|&i| matches!(self.display_rows[i], PickerRow::Conversation(_)))
            {
                self.selected = pos;
            } else if let Some(pos) = (0..target)
                .rev()
                .find(|&i| matches!(self.display_rows[i], PickerRow::Conversation(_)))
            {
                self.selected = pos;
            }
        } else if let Some(pos) = (0..=target)
            .rev()
            .find(|&i| matches!(self.display_rows[i], PickerRow::Conversation(_)))
        {
            self.selected = pos;
        } else if let Some(pos) =
            (target..len).find(|&i| matches!(self.display_rows[i], PickerRow::Conversation(_)))
        {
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

    fn cwd_label(&self) -> Option<String> {
        let dir = self.current_dir.as_deref()?;
        Some(
            dir.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(".")
                .to_string(),
        )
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
        let cwd_filter: Option<&Path> = if self.cwd_only {
            self.current_dir.as_deref()
        } else {
            None
        };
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
                for idx in g.indices {
                    rows.push(PickerRow::Conversation(idx));
                }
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
            self.selected = 0;
            self.scroll_offset = 0;
        } else {
            if self.selected >= self.display_rows.len() {
                self.selected = self.last_selectable_row();
            }
            if !matches!(self.display_rows[self.selected], PickerRow::Conversation(_)) {
                self.selected = self.first_selectable_row();
            }
        }
    }

    fn cycle_sort_field(&mut self) {
        let fields: Vec<ConversationSortField> = if self.header_hits.cols.is_empty() {
            let mut all = vec![
                ConversationSortField::Modified,
                ConversationSortField::Id,
                ConversationSortField::Title,
                ConversationSortField::Model,
                ConversationSortField::Workspace,
                ConversationSortField::Turns,
                ConversationSortField::Tokens,
                ConversationSortField::CacheHit,
                ConversationSortField::Cost,
                ConversationSortField::Duration,
                ConversationSortField::Subagents,
            ];
            if self.has_cli && self.has_desktop {
                all.push(ConversationSortField::Source);
            }
            all
        } else {
            self.header_hits.cols.iter().filter_map(|c| c.col).collect()
        };
        let next_field = fields
            .iter()
            .position(|&f| f == self.sort.field)
            .map_or(ConversationSortField::Modified, |idx| {
                fields[(idx + 1) % fields.len()]
            });
        self.sort = ConversationSort {
            field: next_field,
            dir: next_field.default_dir(),
        };
        self.selected = 0;
        self.recompute_filtered();
    }

    fn click_sort_field(&mut self, field: ConversationSortField) {
        self.sort = self.sort.click(field);
        self.selected = 0;
        self.recompute_filtered();
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> PickerAction {
        self.status_msg = None;
        let page = self.table_hit.data_rows.max(5) as isize;

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c' | 'C') => return PickerAction::Quit,
                KeyCode::Char('n' | 'j') => {
                    self.move_selection(1);
                    return PickerAction::Continue;
                }
                KeyCode::Char('p' | 'k') => {
                    self.move_selection(-1);
                    return PickerAction::Continue;
                }
                _ => {}
            }
        }

        if self.searching {
            match key.code {
                KeyCode::Esc => self.searching = false,
                KeyCode::Enter => {
                    if let Some(id) = self.selected_conversation_id() {
                        return PickerAction::Select(id);
                    }
                    self.searching = false;
                }
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down => self.move_selection(1),
                KeyCode::PageUp => self.move_selection(-page),
                KeyCode::PageDown => self.move_selection(page),
                _ => {
                    if let Some(changed) = self.input.handle_event(&Event::Key(key)) {
                        if changed.value {
                            self.selected = 0;
                            self.scroll_offset = 0;
                            self.recompute_filtered();
                        }
                    }
                }
            }
            return PickerAction::Continue;
        }

        match key.code {
            KeyCode::Char('q') => return PickerAction::Quit,
            KeyCode::Char('b') => return PickerAction::Back,
            KeyCode::Esc => {
                if !self.input.value().is_empty()
                    || self.source_filter != SourceFilter::All
                    || self.cwd_only
                {
                    self.input.reset();
                    self.source_filter = SourceFilter::All;
                    self.cwd_only = false;
                    self.selected = 0;
                    self.scroll_offset = 0;
                    self.recompute_filtered();
                } else {
                    return PickerAction::Back;
                }
            }
            KeyCode::Char('/') => self.searching = true,
            KeyCode::Char('a') => {
                self.show_subagents = !self.show_subagents;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            KeyCode::Char('w') if self.current_dir.is_some() => {
                self.cwd_only = !self.cwd_only;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            KeyCode::Char('W') => {
                let pinned = self.selected_conversation_id();
                self.grouped = !self.grouped;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
                if let Some(id) = pinned.as_deref() {
                    self.select_conversation_id(id);
                }
            }
            KeyCode::Char('f') if self.has_cli && self.has_desktop => {
                self.source_filter = self.source_filter.next();
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            KeyCode::Char('s') => self.cycle_sort_field(),
            KeyCode::Char('S') => {
                self.sort = self.sort.toggle_dir();
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            KeyCode::Char('r') => return PickerAction::Reload,
            KeyCode::Char('y') => {
                if let Some(id) = self.selected_conversation_id() {
                    return PickerAction::CopyId(id);
                }
            }
            KeyCode::Enter => {
                if let Some(id) = self.selected_conversation_id() {
                    return PickerAction::Select(id);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-page),
            KeyCode::PageDown => self.move_selection(page),
            KeyCode::Home | KeyCode::Char('g') => {
                self.selected = self.first_selectable_row();
                self.scroll_offset = 0;
            }
            KeyCode::End | KeyCode::Char('G') => self.selected = self.last_selectable_row(),
            _ => {}
        }
        PickerAction::Continue
    }

    fn apply_click(&mut self, click: PickerClick, has_back: bool) -> PickerAction {
        match click {
            PickerClick::StartSearch => self.searching = true,
            PickerClick::ExitSearch => self.searching = false,
            PickerClick::ClearQuery => {
                self.input.reset();
                self.searching = false;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            PickerClick::CycleSource => {
                if self.has_cli && self.has_desktop || self.source_filter != SourceFilter::All {
                    self.source_filter = self.source_filter.next();
                    self.searching = false;
                    self.selected = 0;
                    self.scroll_offset = 0;
                    self.recompute_filtered();
                }
            }
            PickerClick::ToggleCwd => {
                if self.current_dir.is_some() {
                    self.cwd_only = !self.cwd_only;
                    self.searching = false;
                    self.selected = 0;
                    self.scroll_offset = 0;
                    self.recompute_filtered();
                }
            }
            PickerClick::ToggleGroup => {
                let pinned = self.selected_conversation_id();
                self.grouped = !self.grouped;
                self.searching = false;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
                if let Some(id) = pinned.as_deref() {
                    self.select_conversation_id(id);
                }
            }
            PickerClick::OpenSelected => {
                if let Some(id) = self.selected_conversation_id() {
                    return PickerAction::Select(id);
                }
            }
            PickerClick::CopyId => {
                if let Some(id) = self.selected_conversation_id() {
                    return PickerAction::CopyId(id);
                }
            }
            PickerClick::CycleSortField => {
                self.searching = false;
                self.cycle_sort_field();
            }
            PickerClick::ToggleSubagents => {
                self.searching = false;
                self.show_subagents = !self.show_subagents;
                self.selected = 0;
                self.scroll_offset = 0;
                self.recompute_filtered();
            }
            PickerClick::Reload => {
                self.searching = false;
                return PickerAction::Reload;
            }
            PickerClick::Back if has_back => return PickerAction::Back,
            PickerClick::Back => {}
            PickerClick::Quit => return PickerAction::Quit,
        }
        PickerAction::Continue
    }

    pub(super) fn handle_mouse(&mut self, mouse: MouseEvent, has_back: bool) -> PickerAction {
        let pos = Position::new(mouse.column, mouse.row);
        let len = self.display_rows.len();
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.status_msg = None;
                self.move_selection(-3);
            }
            MouseEventKind::ScrollDown => {
                self.status_msg = None;
                self.move_selection(3);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_msg = None;
                if let Some(click) = self
                    .search_hits
                    .hit(pos)
                    .or_else(|| self.footer_hits.hit(pos))
                {
                    return self.apply_click(click, has_back);
                }
                if self.search_bar.contains(pos) {
                    self.searching = true;
                    return PickerAction::Continue;
                }
                if let Some(Some(col)) = self.header_hits.col_at(pos) {
                    self.searching = false;
                    self.click_sort_field(col);
                    return PickerAction::Continue;
                }
                if let Some(target) = self.table_hit.row_at(pos, self.scroll_offset, len) {
                    if let PickerRow::Conversation(item_idx) = self.display_rows[target] {
                        if self.selected == target && !self.searching {
                            return PickerAction::Select(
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
        PickerAction::Continue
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
        let live_mark = if pal.ascii { "* Live" } else { "● Live" };
        let title = format!(
            " agy-statusline conversations {sep} {}/{}{sub_tag}{grp_tag} {sep} {} {sep} {timezone} {sep} {live_mark} ",
            self.filtered.len(),
            self.items.len(),
            self.sort.label(pal.ascii),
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

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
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
                y: area.y,
                width: area.width.saturating_sub(prefix_w),
                height: area.height,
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
        let src_badge = (self.source_filter != SourceFilter::All)
            .then(|| format!("[Src:{}]", self.source_filter.label()));
        let cwd_badge = if self.cwd_only {
            self.cwd_label().map(|name| format!("[Cwd:{name}]"))
        } else {
            None
        };
        if query_val.is_empty() {
            let _ = bar.push_click(
                " Press / to fuzzy-search by title, model, workspace, or ID",
                pal.dim(),
                PickerClick::StartSearch,
            );
        } else {
            let ellipsis = pal.ellipsis();
            let clear_label = "(Esc clear)";
            let reserved = 3
                + 2
                + clear_label.len()
                + src_badge.as_ref().map_or(0, |s| 2 + s.len())
                + cwd_badge.as_ref().map_or(0, |s| 2 + s.len());
            let total_w = usize::from(area.width);
            let query_budget = total_w
                .checked_sub(reserved)
                .filter(|&b| b > 0)
                .unwrap_or_else(|| total_w.saturating_sub(3));
            let shown_query = truncate_to_width(query_val, query_budget, ellipsis);
            let _ = bar.push_click(" / ", pal.bold(Color::Yellow), PickerClick::StartSearch);
            let _ = bar.push_click(
                shown_query,
                pal.bold(Color::Yellow),
                PickerClick::StartSearch,
            );
            let _ = bar.push("  ", Style::default());
            let _ = bar.push_click(clear_label, pal.dim(), PickerClick::ClearQuery);
        }
        if let Some(badge) = cwd_badge {
            let _ = bar.push("  ", Style::default());
            let _ = bar.push_click(badge, pal.bold(Color::Green), PickerClick::ToggleCwd);
        }
        if let Some(badge) = src_badge {
            let _ = bar.push("  ", Style::default());
            let _ = bar.push_click(badge, pal.bold(Color::Yellow), PickerClick::CycleSource);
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
            frame.render_widget(Paragraph::new(Line::styled(msg, pal.dim())), list_area);
            self.table_hit = TableHit {
                pane: list_area,
                ..Default::default()
            };
            self.header_hits = HeaderHits::default();
            return;
        }

        let inner_w = usize::from(list_area.width);
        let show_full_time = inner_w >= 82;
        let show_tokens = inner_w >= 64;
        let show_cost = self.has_cost && inner_w >= 74;
        let show_model = inner_w >= 88;
        let show_ws = !self.grouped && inner_w >= 102;
        let show_turns = inner_w >= 112;
        let show_hit = inner_w >= 120;
        let show_dur = inner_w >= 128;
        let show_sub_col = inner_w >= 134;
        let show_src_col = self.has_cli && self.has_desktop && inner_w >= 140;
        let show_diag = self.has_diag && inner_w >= 150;
        let ellipsis = pal.ellipsis();
        let active_mark = if pal.ascii { "*" } else { "●" };

        let mut cols: Vec<Option<ConversationSortField>> = vec![
            Some(ConversationSortField::Modified),
            Some(ConversationSortField::Id),
            Some(ConversationSortField::Title),
        ];
        let mut widths = vec![
            Constraint::Length(if show_full_time { 16 } else { 11 }),
            Constraint::Length(10),
            Constraint::Min(14),
        ];
        if show_model {
            cols.push(Some(ConversationSortField::Model));
            widths.push(Constraint::Length(14));
        }
        if show_ws {
            cols.push(Some(ConversationSortField::Workspace));
            widths.push(Constraint::Length(14));
        }
        if show_turns {
            cols.push(Some(ConversationSortField::Turns));
            widths.push(Constraint::Length(5));
        }
        if show_tokens {
            cols.push(Some(ConversationSortField::Tokens));
            widths.push(Constraint::Length(7));
        }
        if show_hit {
            cols.push(Some(ConversationSortField::CacheHit));
            widths.push(Constraint::Length(6));
        }
        if show_cost {
            cols.push(Some(ConversationSortField::Cost));
            widths.push(Constraint::Length(7));
        }
        if show_dur {
            cols.push(Some(ConversationSortField::Duration));
            widths.push(Constraint::Length(6));
        }
        if show_sub_col {
            cols.push(Some(ConversationSortField::Subagents));
            widths.push(Constraint::Length(4));
        }
        if show_src_col {
            cols.push(Some(ConversationSortField::Source));
            widths.push(Constraint::Length(4));
        }
        if show_diag {
            cols.push(None);
            widths.push(Constraint::Length(10));
        }
        let hdr_cells: Vec<Cell<'static>> = cols
            .iter()
            .map(|&col_opt| match col_opt {
                Some(col) => sort_header_cell(
                    col.header_label(),
                    self.sort.field == col,
                    self.sort.dir,
                    matches!(
                        col,
                        ConversationSortField::Turns
                            | ConversationSortField::Tokens
                            | ConversationSortField::CacheHit
                            | ConversationSortField::Cost
                            | ConversationSortField::Duration
                            | ConversationSortField::Steps
                            | ConversationSortField::Subagents
                    ),
                    pal,
                ),
                None => Cell::from("Diag").style(pal.dim()),
            })
            .collect();
        let chrome = TableChrome {
            highlight: true,
            header: true,
            footer: false,
            border: false,
        };
        self.header_hits = compute_header_hits(list_area, &cols, &widths, chrome, 2);

        let total_rows = self.display_rows.len();
        let visible_rows = usize::from(list_area.height).saturating_sub(1).max(1);
        let max_offset = total_rows.saturating_sub(visible_rows);
        let mut offset = self.scroll_offset.min(max_offset);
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
        let col_count = cols.len();
        let group_arrow = if pal.ascii { ">" } else { "▸" };
        let sep = pal.sep();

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
                        fmt_tok(*total_tokens),
                    );
                    let hdr_style = if pal.no_color {
                        Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                    } else {
                        pal.bold(Color::Blue)
                    };
                    let mut cells = Vec::with_capacity(col_count);
                    cells.push(Cell::from("").style(hdr_style));
                    cells.push(Cell::from("").style(hdr_style));
                    cells.push(Cell::from(summary).style(hdr_style));
                    while cells.len() < col_count {
                        cells.push(Cell::from("").style(hdr_style));
                    }
                    Row::new(cells)
                }
                PickerRow::Conversation(idx) => {
                    let it = &self.items[*idx];
                    let is_active = self.active_id.as_deref() == Some(it.conversation_id.as_str());
                    let is_running = it.status == Some(ConversationStatus::Running);
                    let is_killed = it.status == Some(ConversationStatus::Killed);
                    let is_sub = it.parent_conversation_id.is_some();
                    let time_str = if it.last_modified_local.is_empty() {
                        "-".to_string()
                    } else if show_full_time {
                        it.last_modified_local.clone()
                    } else {
                        it.last_modified_local
                            .get(5..16)
                            .unwrap_or(&it.last_modified_local)
                            .to_string()
                    };
                    let short_id: String = it.conversation_id.chars().take(8).collect();
                    let id_cell = if is_running {
                        Cell::from(format!("{active_mark} {short_id}"))
                            .style(pal.bold(Color::Green))
                    } else if is_active {
                        Cell::from(format!("{active_mark} {short_id}")).style(pal.bold(Color::Cyan))
                    } else {
                        Cell::from(format!("  {short_id}")).style(pal.dim())
                    };

                    let title_style = if is_running {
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

                    let mut cells = vec![
                        Cell::from(time_str).style(pal.dim()),
                        id_cell,
                        Cell::from(format_conversation_display_title(it)).style(title_style),
                    ];
                    if show_model {
                        let model = it.model.as_deref().map_or_else(
                            || "-".to_string(),
                            |m| truncate_to_width(m, 14, ellipsis),
                        );
                        let style = if it.model.is_some() {
                            pal.fg(Color::Cyan)
                        } else {
                            pal.dim()
                        };
                        cells.push(Cell::from(model).style(style));
                    }
                    if show_ws {
                        let ws = it.workspace.as_deref().map_or_else(
                            || "-".to_string(),
                            |w| truncate_to_width(w, 14, ellipsis),
                        );
                        cells.push(Cell::from(ws).style(pal.fg(Color::Blue)));
                    }
                    if show_turns {
                        let turns_str = if it.turns > 0 {
                            it.turns.to_string()
                        } else if let Some(steps) = it.step_count {
                            format!("{steps}st")
                        } else {
                            "-".to_string()
                        };
                        cells.push(right_cell(turns_str, pal.dim()));
                    }
                    if show_tokens {
                        let tok_str = if it.total_tokens > 0 {
                            fmt_tok(it.total_tokens)
                        } else {
                            "-".to_string()
                        };
                        cells.push(right_cell(
                            tok_str,
                            if it.total_tokens > 0 {
                                Style::default()
                            } else {
                                pal.dim()
                            },
                        ));
                    }
                    if show_hit {
                        cells.push(right_cell(
                            format_pct(it.cache_hit_pct),
                            pal.cache_hit_style(it.cache_hit_pct),
                        ));
                    }
                    if show_cost {
                        let cost_str = format_conversation_cost(it);
                        let cost_style = match it.priced_usd {
                            Some(c) if c >= 1.0 => pal.fg(Color::Yellow),
                            Some(_) => Style::default(),
                            None => pal.dim(),
                        };
                        cells.push(right_cell(cost_str, cost_style));
                    }
                    if show_dur {
                        let dur_str = it
                            .duration_secs
                            .filter(|&s| s > 0)
                            .map_or_else(|| "-".to_string(), format_duration_compact);
                        cells.push(right_cell(dur_str, pal.dim()));
                    }
                    if show_sub_col {
                        let sub_str = if it.subagent_count > 0 {
                            format!("+{}", it.subagent_count)
                        } else {
                            "-".to_string()
                        };
                        let sub_style = if it.subagent_count > 0 {
                            pal.fg(Color::Magenta)
                        } else {
                            pal.dim()
                        };
                        cells.push(right_cell(sub_str, sub_style));
                    }
                    if show_src_col {
                        let tag = if it.source == "desktop" { "app" } else { "cli" };
                        cells.push(Cell::from(tag).style(pal.dim()));
                    }
                    if show_diag {
                        let diag = format_diagnostics_compact(&it.diagnostics, pal.ascii)
                            .map_or_else(
                                || "-".to_string(),
                                |d| truncate_to_width(&d, 10, ellipsis),
                            );
                        let diag_style = if it.diagnostics.is_empty() {
                            pal.dim()
                        } else {
                            pal.fg(Color::Yellow)
                        };
                        cells.push(Cell::from(diag).style(diag_style));
                    }
                    Row::new(cells)
                }
            })
            .collect();

        let table = Table::new(rows, widths)
            .header(Row::new(hdr_cells).style(pal.dim()))
            .column_spacing(1)
            .row_highlight_style(pal.selected_row(true))
            .highlight_symbol(pal.highlight_symbol());

        let mut local_state = TableState::default();
        if self.selected >= offset && self.selected < window_end {
            local_state.select(Some(self.selected - offset));
        }
        frame.render_stateful_widget(table, list_area, &mut local_state);

        let sb_area = Rect::new(
            outer_area.x,
            list_area.y,
            outer_area.width,
            list_area.height,
        );
        if total_rows > visible_rows && sb_area.height > 1 {
            let mut sb = ScrollbarState::new(total_rows).position(self.selected);
            let sb_rect = Rect::new(
                sb_area.x,
                sb_area.y.saturating_add(1),
                sb_area.width,
                sb_area.height.saturating_sub(1),
            );
            frame.render_stateful_widget(
                Scrollbar::new(ScrollbarOrientation::VerticalRight)
                    .begin_symbol(None)
                    .end_symbol(None),
                sb_rect,
                &mut sb,
            );
        }
        self.table_hit = TableHit {
            pane: list_area,
            data_y0: list_area.y.saturating_add(1),
            data_rows: visible_rows,
        };
    }

    fn draw_footer(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        has_back: bool,
        pal: &Palette,
    ) -> ClickRegions<PickerClick> {
        render_footer_bar(
            frame,
            area,
            self.status_msg.as_deref(),
            pal,
            |bar, sep, dim| {
                if self.searching {
                    let nav = if pal.ascii { "Up/Dn" } else { "↑↓" };
                    let _ = bar.push(format!("Type to search{sep}{nav} Select"), dim);
                    let _ =
                        bar.push_sep_click(sep, dim, "Enter Open", dim, PickerClick::OpenSelected);
                    let _ = bar.push_sep_click(sep, dim, "Esc Done", dim, PickerClick::ExitSearch);
                } else {
                    let nav = if pal.ascii { "j/k" } else { "↑↓/jk" };
                    let _ = bar.push(format!("{nav} Select"), dim);
                    let _ = bar.push_sep_click(sep, dim, "/ Search", dim, PickerClick::StartSearch);
                    let _ =
                        bar.push_sep_click(sep, dim, "Enter Open", dim, PickerClick::OpenSelected);
                    let _ = bar.push_sep_click(sep, dim, "y Copy", dim, PickerClick::CopyId);
                    let _ =
                        bar.push_sep_click(sep, dim, "s/S Sort", dim, PickerClick::CycleSortField);
                    if self.current_dir.is_some() {
                        let _ = bar.push_sep_click(sep, dim, "w Cwd", dim, PickerClick::ToggleCwd);
                    }
                    let _ = bar.push_sep_click(sep, dim, "W Group", dim, PickerClick::ToggleGroup);
                    let _ =
                        bar.push_sep_click(sep, dim, "a Sub", dim, PickerClick::ToggleSubagents);
                    if self.has_cli && self.has_desktop {
                        let _ =
                            bar.push_sep_click(sep, dim, "f Src", dim, PickerClick::CycleSource);
                    }
                    let _ = bar.push_sep_click(sep, dim, "r Reload", dim, PickerClick::Reload);
                    if has_back {
                        let _ = bar.push_sep_click(sep, dim, "b Back", dim, PickerClick::Back);
                    }
                    let _ = bar.push_sep_click(sep, dim, "q Quit", dim, PickerClick::Quit);
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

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
                "8d0371e1-5a05-423b-a8bc-ed75995f9a8b",
                "cli",
                "Cache Hit Investigation",
                Some("agy-statusline"),
                None,
                None,
                1_795_500_000,
            ),
            item(
                "9a1482f2-6b16-434c-99cd-fe86aa60ab9c",
                "cli",
                "Subagent Research",
                None,
                Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b"),
                Some("research"),
                1_795_499_900,
            ),
            item(
                "deadbeef-1111-4111-8111-111111111111",
                "desktop",
                "Desktop UI Polish",
                Some("frontend-app"),
                None,
                None,
                1_795_490_000,
            ),
        ]
    }

    #[test]
    fn picker_supports_fuzzy_search_tui_input_editing_and_mouse_actions() {
        let mut p = PickerScreen::new(
            sample_items(),
            Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b"),
            &ConversationsViewOptions::default(),
            ConversationSort::default(),
        );
        // Subagents hidden by default -> 2 top-level rows.
        assert_eq!(p.filtered.len(), 2);

        // Toggle subagents ('a') and cycle source ('f').
        p.handle_key(key(KeyCode::Char('a')));
        assert_eq!(p.filtered.len(), 3);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 2);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 1);
        p.handle_key(key(KeyCode::Char('f')));
        assert_eq!(p.filtered.len(), 3);

        // Fuzzy query via tui-input: "frnt pol" matches "frontend-app" + "Desktop UI Polish".
        p.handle_key(key(KeyCode::Char('/')));
        assert!(p.searching);
        p.handle_key(key(KeyCode::Char('f')));
        p.handle_key(key(KeyCode::Char('r')));
        p.handle_key(key(KeyCode::Char('n')));
        p.handle_key(key(KeyCode::Char('t')));
        p.handle_key(key(KeyCode::Char(' ')));
        p.handle_key(key(KeyCode::Char('p')));
        p.handle_key(key(KeyCode::Char('o')));
        p.handle_key(key(KeyCode::Char('l')));
        assert_eq!(p.filtered.len(), 1);
        assert_eq!(
            p.handle_key(key(KeyCode::Enter)),
            PickerAction::Select("deadbeef-1111-4111-8111-111111111111".to_string())
        );

        // tui-input cursor editing: Left + Backspace + Esc chain.
        p.handle_key(key(KeyCode::Left));
        p.handle_key(key(KeyCode::Backspace));
        assert_eq!(p.input.value(), "frnt pl");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickerAction::Continue);
        assert!(!p.searching);
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickerAction::Continue);
        assert_eq!(p.input.value(), "");
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickerAction::Back);

        // Render and verify mouse wheel + click-to-select + click-selected-to-open.
        let pal = Palette {
            no_color: true,
            ascii: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(
            rendered.contains(
                "agy-statusline conversations · 3/3 · +Sub · Modified ↓ · UTC+08:00 · ● Live"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("b Back"));

        let m = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        p.handle_mouse(m(MouseEventKind::ScrollDown, 20, 10), true);
        assert_eq!(p.selected, 2);
        p.handle_mouse(m(MouseEventKind::ScrollUp, 20, 10), true);
        assert_eq!(p.selected, 0);

        let row1_y = p.table_hit.data_y0 + 1;
        let list_x = p.table_hit.pane.x + 2;
        assert_eq!(
            p.handle_mouse(
                m(MouseEventKind::Down(MouseButton::Left), list_x, row1_y),
                true
            ),
            PickerAction::Continue
        );
        assert_eq!(p.selected, 1);
        assert_eq!(
            p.handle_mouse(
                m(MouseEventKind::Down(MouseButton::Left), list_x, row1_y),
                true
            ),
            PickerAction::Select("9a1482f2-6b16-434c-99cd-fe86aa60ab9c".to_string())
        );

        // Clicking Title header sorts alphabetically by title and toggles asc/desc on repeat click.
        let title_hit = p
            .header_hits
            .cols
            .iter()
            .find(|c| c.col == Some(ConversationSortField::Title))
            .copied()
            .unwrap();
        let title_hdr: String = (title_hit.x0..title_hit.x1)
            .map(|x| terminal.backend().buffer()[(x, p.header_hits.y)].symbol())
            .collect();
        assert!(title_hdr.contains("Title"), "{title_hdr:?}");
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                title_hit.x0 + 1,
                p.header_hits.y,
            ),
            true,
        );
        assert_eq!(
            p.sort,
            ConversationSort {
                field: ConversationSortField::Title,
                dir: SortDir::Asc,
            }
        );
        assert_eq!(
            p.items[p.filtered[0]].title.as_deref(),
            Some("Cache Hit Investigation")
        );
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                title_hit.x0 + 1,
                p.header_hits.y,
            ),
            true,
        );
        assert_eq!(
            p.sort,
            ConversationSort {
                field: ConversationSortField::Title,
                dir: SortDir::Desc,
            }
        );
        assert_eq!(
            p.items[p.filtered[0]].title.as_deref(),
            Some("Subagent Research")
        );

        // 's' cycles sort columns across visible headers (Title -> Model), then 'y' copies selected ID.
        p.handle_key(key(KeyCode::Char('s')));
        assert_eq!(
            p.sort,
            ConversationSort {
                field: ConversationSortField::Model,
                dir: SortDir::Asc,
            }
        );
        let expected_copy_id = p.items[p.filtered[p.selected]].conversation_id.clone();
        assert_eq!(
            p.handle_key(key(KeyCode::Char('y'))),
            PickerAction::CopyId(expected_copy_id.clone())
        );
        let copy_rect = p
            .footer_hits
            .find(|c| *c == PickerClick::CopyId)
            .expect("footer should have clickable Copy ID");
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    copy_rect.x + 1,
                    copy_rect.y
                ),
                true
            ),
            PickerAction::CopyId(expected_copy_id)
        );

        // Live refresh preserves highlighted conversation and active search mode.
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

        // Search-mode footer uses pure ASCII labels under --ascii.
        let ascii_pal = Palette {
            no_color: true,
            ascii: true,
        };
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &ascii_pal))
            .unwrap();
        let footer_row: String = (1..119)
            .map(|x| terminal.backend().buffer()[(x, 30)].symbol())
            .collect();
        assert!(footer_row.contains("Up/Dn Select"), "{footer_row}");
        assert!(footer_row.is_ascii(), "{footer_row}");
    }

    #[test]
    fn picker_mouse_clicks_search_badges_and_footer_actions() {
        let m = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let rect_text = |buf: &ratatui::buffer::Buffer, r: Rect| -> String {
            (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect()
        };
        let mut p = PickerScreen::new(
            sample_items(),
            None,
            &ConversationsViewOptions {
                query: Some("Cache"),
                ..Default::default()
            },
            ConversationSort::default(),
        );
        let pal = Palette {
            no_color: true,
            ascii: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        assert_eq!(p.filtered.len(), 1);

        // Clicking "(Esc clear)" in search bar clears the active query.
        let clear_rect = p
            .search_hits
            .find(|c| *c == PickerClick::ClearQuery)
            .unwrap();
        assert_eq!(
            rect_text(terminal.backend().buffer(), clear_rect),
            "(Esc clear)"
        );
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    clear_rect.x + 1,
                    clear_rect.y
                ),
                true,
            ),
            PickerAction::Continue
        );
        assert_eq!(p.input.value(), "");
        assert_eq!(p.filtered.len(), 2);

        // Footer toggles: Subagents and Source filter.
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        let sub_btn = p
            .footer_hits
            .find(|c| *c == PickerClick::ToggleSubagents)
            .unwrap();
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                sub_btn.x + 1,
                sub_btn.y,
            ),
            true,
        );
        assert!(p.show_subagents);
        assert_eq!(p.filtered.len(), 3);

        let src_btn = p
            .footer_hits
            .find(|c| *c == PickerClick::CycleSource)
            .unwrap();
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                src_btn.x + 1,
                src_btn.y,
            ),
            true,
        );
        assert_eq!(p.source_filter, SourceFilter::Cli);
        assert_eq!(p.filtered.len(), 2);

        // Clicking "[Src:CLI]" badge in search bar cycles to Desktop.
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        let src_badge = p
            .search_hits
            .find(|c| *c == PickerClick::CycleSource)
            .unwrap();
        assert_eq!(
            rect_text(terminal.backend().buffer(), src_badge),
            "[Src:CLI]"
        );
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                src_badge.x + 1,
                src_badge.y,
            ),
            true,
        );
        assert_eq!(p.source_filter, SourceFilter::Desktop);
        assert_eq!(p.filtered.len(), 1);

        // Footer "Enter Open" opens selected Desktop conversation.
        let open_btn = p
            .footer_hits
            .find(|c| *c == PickerClick::OpenSelected)
            .unwrap();
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    open_btn.x + 1,
                    open_btn.y
                ),
                true,
            ),
            PickerAction::Select("deadbeef-1111-4111-8111-111111111111".to_string())
        );

        // Footer "/ Search" enters search mode; "Esc Done" exits search mode.
        let search_btn = p
            .footer_hits
            .find(|c| *c == PickerClick::StartSearch)
            .unwrap();
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                search_btn.x + 1,
                search_btn.y,
            ),
            true,
        );
        assert!(p.searching);

        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        let done_btn = p
            .footer_hits
            .find(|c| *c == PickerClick::ExitSearch)
            .unwrap();
        assert_eq!(rect_text(terminal.backend().buffer(), done_btn), "Esc Done");
        p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                done_btn.x + 1,
                done_btn.y,
            ),
            true,
        );
        assert!(!p.searching);

        // Footer Reload, Back, Quit; and Back hidden when has_back is false.
        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", true, &pal))
            .unwrap();
        let reload_btn = p.footer_hits.find(|c| *c == PickerClick::Reload).unwrap();
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    reload_btn.x + 1,
                    reload_btn.y,
                ),
                true,
            ),
            PickerAction::Reload
        );
        let back_btn = p.footer_hits.find(|c| *c == PickerClick::Back).unwrap();
        assert_eq!(rect_text(terminal.backend().buffer(), back_btn), "b Back");
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    back_btn.x + 1,
                    back_btn.y
                ),
                true,
            ),
            PickerAction::Back
        );
        let quit_btn = p.footer_hits.find(|c| *c == PickerClick::Quit).unwrap();
        assert_eq!(
            p.handle_mouse(
                m(
                    MouseEventKind::Down(MouseButton::Left),
                    quit_btn.x + 1,
                    quit_btn.y
                ),
                true,
            ),
            PickerAction::Quit
        );

        terminal
            .draw(|frame| p.draw(frame, frame.area(), "UTC+08:00", false, &pal))
            .unwrap();
        assert!(p.footer_hits.find(|c| *c == PickerClick::Back).is_none());

        // Long query on a narrow viewport truncates cleanly so both query and "(Esc clear)" stay visible/clickable.
        let mut narrow_p = PickerScreen::new(
            sample_items(),
            None,
            &ConversationsViewOptions {
                query: Some("super-long-search-query-that-exceeds-narrow-terminal-width-by-far"),
                ..Default::default()
            },
            ConversationSort::default(),
        );
        let mut narrow_term = Terminal::new(TestBackend::new(40, 16)).unwrap();
        narrow_term
            .draw(|frame| narrow_p.draw(frame, frame.area(), "UTC+08:00", false, &pal))
            .unwrap();
        let search_line = rect_text(narrow_term.backend().buffer(), narrow_p.search_bar);
        assert!(search_line.contains("super-long"), "{search_line}");
        assert!(search_line.contains("(Esc clear)"), "{search_line}");
        let narrow_clear = narrow_p
            .search_hits
            .find(|c| *c == PickerClick::ClearQuery)
            .unwrap();
        narrow_p.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                narrow_clear.x + 1,
                narrow_clear.y,
            ),
            false,
        );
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

        // 'w' filters to conversations matching current directory (including subdirs).
        p.handle_key(key(KeyCode::Char('w')));
        assert!(p.cwd_only);
        assert_eq!(p.filtered.len(), 1);
        assert_eq!(
            p.selected_conversation_id().as_deref(),
            Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b")
        );

        // 'Esc' clears cwd filter.
        assert_eq!(p.handle_key(key(KeyCode::Esc)), PickerAction::Continue);
        assert!(!p.cwd_only);
        assert_eq!(p.filtered.len(), 2);

        // 'W' enables workspace grouping; display_rows includes group headers and navigation skips them.
        p.handle_key(key(KeyCode::Char('W')));
        assert!(p.grouped);
        assert_eq!(p.display_rows.len(), 4);
        assert_eq!(p.selected, 1);
        assert_eq!(
            p.selected_conversation_id().as_deref(),
            Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b")
        );
        p.handle_key(key(KeyCode::Char('j')));
        assert_eq!(p.selected, 3);
        assert_eq!(
            p.selected_conversation_id().as_deref(),
            Some("deadbeef-1111-4111-8111-111111111111")
        );
        p.handle_key(key(KeyCode::Char('k')));
        assert_eq!(p.selected, 1);
    }
}
