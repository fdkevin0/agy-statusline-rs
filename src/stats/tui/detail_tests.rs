use ratatui::backend::TestBackend;
use ratatui::Terminal;

use super::*;
use crate::stats::metric::cache_hit_pct;
use crate::stats::{ModelStats, SqliteStats, SubagentConversationStats};

#[expect(
    clippy::too_many_arguments,
    reason = "test fixture builder for ConversationTurnStats"
)]
fn make_turn(
    index: usize,
    conv_id: &str,
    is_subagent: bool,
    ts: &str,
    model: &str,
    input: u64,
    cache_r: u64,
    out: u64,
    usd: f64,
) -> ConversationTurnStats {
    ConversationTurnStats {
        index,
        conversation_id: conv_id.to_string(),
        is_subagent,
        timestamp_local: Some(ts.to_string()),
        model: model.to_string(),
        input_tokens: input,
        cache_read_tokens: cache_r,
        cache_write_tokens: 0,
        output_tokens: out,
        thinking_tokens: out / 3,
        total_tokens: input + cache_r + out,
        cache_hit_pct: cache_hit_pct(input, cache_r, 0),
        priced_usd: Some(usd),
        tok_per_sec: Some(220.0),
        ttft_secs: Some(1.4),
    }
}

fn sample_report() -> ConversationStatsReport {
    let root_id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    let sub_id = "9a1482f2-6b16-434c-99cd-fe86aa60ab9c";
    ConversationStatsReport {
        conversation_id: root_id.to_string(),
        title: Some("Cache Hit Investigation".to_string()),
        source: "cli".to_string(),
        timezone: "UTC+08:00".to_string(),
        first_turn_local: Some("2026-11-24 10:00:00".to_string()),
        last_turn_local: Some("2026-11-24 10:12:30".to_string()),
        duration_secs: Some(750),
        peak_context_tokens: Some(150_000),
        mid_session_misses: 1,
        mid_session_miss_usd: 0.62,
        totals: PeriodSummary {
            requests: 3,
            input_tokens: 162_000,
            cache_read_tokens: 118_000,
            output_tokens: 3_500,
            thinking_tokens: 1_100,
            total_tokens: 283_500,
            priced_usd: 0.74,
            priced_requests: 3,
            ..Default::default()
        },
        models: vec![
            ModelStats {
                model: "Model Alpha".to_string(),
                requests: 2,
                input_tokens: 160_000,
                cache_read_tokens: 110_000,
                total_tokens: 273_000,
                priced_usd: 0.72,
                ..Default::default()
            },
            ModelStats {
                model: "Model Beta".to_string(),
                requests: 1,
                input_tokens: 2_000,
                cache_read_tokens: 8_000,
                total_tokens: 10_500,
                priced_usd: 0.02,
                ..Default::default()
            },
        ],
        subagents: vec![SubagentConversationStats {
            conversation_id: sub_id.to_string(),
            agent_name: Some("research".to_string()),
            summary: PeriodSummary {
                requests: 1,
                input_tokens: 2_000,
                cache_read_tokens: 8_000,
                total_tokens: 10_500,
                priced_usd: 0.02,
                priced_requests: 1,
                ..Default::default()
            },
            ..Default::default()
        }],
        turns: vec![
            make_turn(
                1,
                root_id,
                false,
                "2026-11-24 10:00:00",
                "Model Alpha",
                10_000,
                110_000,
                1_500,
                0.10,
            ),
            make_turn(
                2,
                sub_id,
                true,
                "2026-11-24 10:05:00",
                "Model Beta",
                2_000,
                8_000,
                500,
                0.02,
            ),
            make_turn(
                3,
                root_id,
                false,
                "2026-11-24 10:12:30",
                "Model Alpha",
                150_000,
                0,
                1_500,
                0.62,
            ),
        ],
        sqlite: SqliteStats {
            db_files: 2,
            completed_turns: 3,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn detail_screen_handles_sort_filters_render_and_mouse() {
    let mut screen = DetailScreen::new(sample_report(), TurnSort::default());
    assert_eq!(screen.sort, TurnSort::default());
    assert_eq!(screen.view.turn_indices, vec![0, 1, 2]);

    // 'S' reverses current sort direction (# ↑ -> # ↓); 's' cycles visible columns.
    screen.handle_key(KeyCode::Char('S'), KeyModifiers::NONE, false);
    assert_eq!(
        screen.sort,
        TurnSort {
            field: TurnSortField::Turn,
            dir: SortDir::Desc,
        }
    );
    assert_eq!(screen.view.turn_indices, vec![2, 1, 0]);
    screen.handle_key(KeyCode::Char('s'), KeyModifiers::NONE, false);
    assert_eq!(
        screen.sort,
        TurnSort {
            field: TurnSortField::Time,
            dir: SortDir::Asc,
        }
    );
    screen.click_sort_field(TurnSortField::Turn);
    assert_eq!(screen.sort, TurnSort::default());
    assert_eq!(screen.view.turn_indices, vec![0, 1, 2]);

    // 'm' filters to cache anomalies (<50%) -> turn #3 only; Esc clears filters before quitting.
    screen.handle_key(KeyCode::Char('m'), KeyModifiers::NONE, false);
    assert_eq!(screen.view.turn_indices, vec![2]);
    assert_eq!(
        screen.handle_key(KeyCode::Esc, KeyModifiers::NONE, false),
        DetailAction::Continue
    );
    assert_eq!(screen.view.turn_indices.len(), 3);

    // Render wide viewport and verify exact mouse column-header click sorting + row clicks.
    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();
    let wide: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(wide.contains("Conversation 8d0371e1"), "{wide}");
    assert!(wide.contains("● Live"), "{wide}");
    assert!(wide.contains("1 miss (~$0.62)"), "{wide}");
    assert!(wide.contains("sub:Model Beta"), "{wide}");
    assert!(wide.contains("b Back"), "{wide}");

    // Verify computed Cost header hit box actually contains the rendered "Cost" text.
    let header_y = screen.turns_header_hits.y;
    let cost_hit = screen
        .turns_header_hits
        .cols
        .iter()
        .find(|c| c.col == TurnSortField::Cost)
        .copied()
        .unwrap();
    let cost_header_text: String = (cost_hit.x0..cost_hit.x1)
        .map(|x| terminal.backend().buffer()[(x, header_y)].symbol())
        .collect();
    assert!(cost_header_text.contains("Cost"), "{cost_header_text:?}");

    let m = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // Click Cost header -> sorts Cost descending (turn #3 $0.62, #1 $0.10, #2 $0.02).
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            cost_hit.x0 + 1,
            header_y,
        ),
        true,
    );
    assert_eq!(
        screen.sort,
        TurnSort {
            field: TurnSortField::Cost,
            dir: SortDir::Desc,
        }
    );
    assert_eq!(screen.view.turn_indices, vec![2, 0, 1]);

    // Click Cost header again -> toggles to Cost ascending (turn #2 $0.02, #1 $0.10, #3 $0.62).
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            cost_hit.x0 + 1,
            header_y,
        ),
        true,
    );
    assert_eq!(
        screen.sort,
        TurnSort {
            field: TurnSortField::Cost,
            dir: SortDir::Asc,
        }
    );
    assert_eq!(screen.view.turn_indices, vec![1, 0, 2]);

    // Click '#' header -> restores default turn ascending.
    let idx_hit = screen
        .turns_header_hits
        .cols
        .iter()
        .find(|c| c.col == TurnSortField::Turn)
        .copied()
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            idx_hit.x0,
            header_y,
        ),
        true,
    );
    assert_eq!(screen.sort, TurnSort::default());
    assert_eq!(screen.view.turn_indices, vec![0, 1, 2]);

    let tx = screen.turns_hit.pane.x + 4;
    let t2_y = screen.turns_hit.data_y0 + 2;
    screen.handle_mouse(m(MouseEventKind::Down(MouseButton::Left), tx, t2_y), true);
    assert_eq!(screen.turn_idx, 2);
    screen.handle_mouse(m(MouseEventKind::ScrollUp, tx, t2_y), true);
    assert_eq!(screen.turn_idx, 0);

    let bx = screen.breakdown_hit.pane.x + 3;
    let b0_y = screen.breakdown_hit.data_y0;
    screen.handle_mouse(m(MouseEventKind::Down(MouseButton::Left), bx, b0_y), true);
    assert_eq!(screen.active_pane, DetailPane::Breakdown);
    assert!(screen.model_filter.is_none());
    screen.handle_mouse(m(MouseEventKind::Down(MouseButton::Left), bx, b0_y), true);
    assert_eq!(screen.model_filter.as_deref(), Some("Model Alpha"));

    // Clicking breakdown title toggles Models -> Subagents.
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            bx,
            screen.breakdown_hit.pane.y,
        ),
        true,
    );
    assert_eq!(screen.right_tab, RightTab::Subagents);
}

#[test]
fn detail_mouse_clicks_header_badges_kpi_miss_and_footer_actions() {
    let m = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let rect_text = |buf: &ratatui::buffer::Buffer, r: Rect| -> String {
        (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect()
    };
    let mut screen = DetailScreen::new(sample_report(), TurnSort::default());
    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 32)).unwrap();
    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();

    // Click red KPI "1 miss" badge to filter cache anomalies.
    let miss_kpi = screen
        .kpi_hits
        .find(|c| *c == DetailClick::ToggleMisses)
        .unwrap();
    assert!(rect_text(terminal.backend().buffer(), miss_kpi).contains("1 miss"));
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                miss_kpi.x + 1,
                miss_kpi.y
            ),
            true,
        ),
        DetailAction::Continue
    );
    assert!(screen.misses_only);
    assert_eq!(screen.view.turn_indices, vec![2]);

    // Redraw and click red header "Misses" pill to clear misses_only.
    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();
    let miss_pill = screen
        .header_hits
        .find(|c| *c == DetailClick::ToggleMisses)
        .unwrap();
    assert!(rect_text(terminal.backend().buffer(), miss_pill).contains("Misses"));
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            miss_pill.x + 1,
            miss_pill.y,
        ),
        true,
    );
    assert!(!screen.misses_only);
    assert_eq!(screen.view.turn_indices, vec![0, 1, 2]);

    // Left-click header sort pill flips direction; right-click cycles sort field.
    let sort_pill = screen
        .header_hits
        .find(|c| *c == DetailClick::ToggleSortDir)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            sort_pill.x + 1,
            sort_pill.y,
        ),
        true,
    );
    assert_eq!(screen.sort.dir, SortDir::Desc);
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Right),
            sort_pill.x + 1,
            sort_pill.y,
        ),
        true,
    );
    assert_eq!(screen.sort.field, TurnSortField::Time);

    // Clear model & subagent filter badges individually via header clicks.
    screen.model_filter = Some("Model Alpha".to_string());
    screen.subagent_filter = Some("9a1482f2-6b16-434c-99cd-fe86aa60ab9c".to_string());
    screen.recompute_view();
    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();
    let clear_model = screen
        .header_hits
        .find(|c| *c == DetailClick::ClearModelFilter)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            clear_model.x + 1,
            clear_model.y,
        ),
        true,
    );
    assert_eq!(screen.model_filter, None);
    assert!(screen.subagent_filter.is_some());

    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();
    let clear_sub = screen
        .header_hits
        .find(|c| *c == DetailClick::ClearSubagentFilter)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            clear_sub.x + 1,
            clear_sub.y,
        ),
        true,
    );
    assert_eq!(screen.subagent_filter, None);

    // Footer actions: TogglePane, ToggleRightTab, OpenConversations, Refresh, Back, Quit.
    terminal
        .draw(|frame| screen.draw(frame, true, &pal))
        .unwrap();
    let pane_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::TogglePane)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            pane_btn.x + 1,
            pane_btn.y,
        ),
        true,
    );
    assert_eq!(screen.active_pane, DetailPane::Breakdown);

    let tab_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::ToggleRightTab)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            tab_btn.x + 1,
            tab_btn.y,
        ),
        true,
    );
    assert_eq!(screen.right_tab, RightTab::Subagents);

    let convs_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::OpenConversations)
        .unwrap();
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                convs_btn.x + 1,
                convs_btn.y
            ),
            true,
        ),
        DetailAction::OpenConversations
    );

    let ref_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::Refresh)
        .unwrap();
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                ref_btn.x + 1,
                ref_btn.y
            ),
            true,
        ),
        DetailAction::Refresh
    );

    let back_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::Back)
        .unwrap();
    assert_eq!(rect_text(terminal.backend().buffer(), back_btn), "b Back");
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                back_btn.x + 1,
                back_btn.y
            ),
            true,
        ),
        DetailAction::Back
    );

    let quit_btn = screen
        .footer_hits
        .find(|c| *c == DetailClick::Quit)
        .unwrap();
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                quit_btn.x + 1,
                quit_btn.y
            ),
            true,
        ),
        DetailAction::Quit
    );

    // When has_back is false, no Back button region is emitted.
    terminal
        .draw(|frame| screen.draw(frame, false, &pal))
        .unwrap();
    assert!(screen
        .footer_hits
        .find(|c| *c == DetailClick::Back)
        .is_none());
}

#[test]
fn detail_screen_live_update_follows_tail_in_default_asc_and_pins_mid_selection() {
    let root_id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    let mut screen = DetailScreen::new(sample_report(), TurnSort::default());
    // Select the last turn (#3) while in default `# ↑` mode.
    screen.turn_idx = 2;

    let mut updated = sample_report();
    updated.turns.push(make_turn(
        4,
        root_id,
        false,
        "2026-11-24 10:15:00",
        "Model Alpha",
        8_000,
        92_000,
        900,
        0.05,
    ));
    screen.apply_live_report(updated.clone());
    assert_eq!(screen.view.turn_indices.len(), 4);
    assert_eq!(screen.turn_idx, 3);

    // Selecting an earlier turn (#1) stays pinned when another turn arrives.
    screen.turn_idx = 0;
    updated.turns.push(make_turn(
        5,
        root_id,
        false,
        "2026-11-24 10:16:00",
        "Model Alpha",
        9_000,
        95_000,
        1_000,
        0.06,
    ));
    screen.apply_live_report(updated);
    assert_eq!(screen.view.turn_indices.len(), 5);
    assert_eq!(screen.turn_idx, 0);
}

#[test]
fn detail_screen_aligns_miss_filter_with_mid_session_misses_and_renders_diagnostics() {
    use crate::stats::{ConversationDiagnostics, ScanDiagnostics};

    let root_id = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
    let report = ConversationStatsReport {
        conversation_id: root_id.to_string(),
        title: Some("Diagnostics & Miss Alignment".to_string()),
        source: "cli".to_string(),
        timezone: "UTC".to_string(),
        first_turn_local: Some("2026-11-24 10:00:00".to_string()),
        last_turn_local: Some("2026-11-24 10:15:00".to_string()),
        duration_secs: Some(900),
        peak_context_tokens: Some(20_000),
        mid_session_misses: 1,
        mid_session_miss_usd: 0.40,
        totals: PeriodSummary {
            requests: 4,
            input_tokens: 47_000,
            cache_read_tokens: 23_000,
            output_tokens: 2_000,
            total_tokens: 72_000,
            priced_usd: 0.85,
            priced_requests: 4,
            ..Default::default()
        },
        turns: vec![
            // Turn #1: initial cold turn (0% hit) -> NOT a mid-session miss.
            make_turn(
                1,
                root_id,
                false,
                "2026-11-24 10:00:00",
                "Model Alpha",
                10_000,
                0,
                500,
                0.20,
            ),
            // Turn #2: warm cache hit (90% hit).
            make_turn(
                2,
                root_id,
                false,
                "2026-11-24 10:05:00",
                "Model Alpha",
                2_000,
                18_000,
                500,
                0.05,
            ),
            // Turn #3: partial cache read (25% hit < 50%) -> NOT a mid-session miss.
            make_turn(
                3,
                root_id,
                false,
                "2026-11-24 10:10:00",
                "Model Alpha",
                15_000,
                5_000,
                500,
                0.20,
            ),
            // Turn #4: true mid-session cache miss (0% hit after earlier prompt).
            make_turn(
                4,
                root_id,
                false,
                "2026-11-24 10:15:00",
                "Model Alpha",
                20_000,
                0,
                500,
                0.40,
            ),
        ],
        diagnostics: ConversationDiagnostics {
            total: ScanDiagnostics {
                retry_count: 3,
                retries_429: 2,
                retries_503: 1,
                total_retry_delay_secs: 12.0,
                error_steps: 1,
                compaction_steps: 2,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };

    let mut screen = DetailScreen::new(report, TurnSort::default());
    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
    terminal
        .draw(|frame| screen.draw(frame, false, &pal))
        .unwrap();
    let rendered: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(rendered.contains("1 miss (~$0.40)"), "{rendered}");
    assert!(rendered.contains("2 compact"), "{rendered}");
    assert!(rendered.contains("2×429 1×503 (12s)"), "{rendered}");
    assert!(rendered.contains("1 err"), "{rendered}");

    // Clicking KPI "1 miss" badge filters strictly to Turn #4 (index 3), matching count == 1.
    let miss_kpi = screen
        .kpi_hits
        .find(|c| *c == DetailClick::ToggleMisses)
        .unwrap();
    screen.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: miss_kpi.x + 1,
            row: miss_kpi.y,
            modifiers: KeyModifiers::NONE,
        },
        false,
    );
    assert!(screen.misses_only);
    assert_eq!(screen.view.turn_indices, vec![3]);
}

#[test]
fn detail_y_copies_root_or_focused_subagent_conversation_id() {
    let mut screen = DetailScreen::new(sample_report(), TurnSort::default());
    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(140, 32)).unwrap();
    terminal
        .draw(|frame| screen.draw(frame, false, &pal))
        .unwrap();

    // Default focus (Turns pane) copies the root conversation ID.
    assert_eq!(
        screen.handle_key(KeyCode::Char('y'), KeyModifiers::NONE, false),
        DetailAction::CopyId {
            id: "8d0371e1-5a05-423b-a8bc-ed75995f9a8b".to_string(),
            is_subagent: false,
        }
    );

    // Footer Copy ID click also copies the active target.
    let copy_rect = screen
        .footer_hits
        .find(|c| *c == DetailClick::CopyId)
        .expect("footer should contain clickable Copy ID");
    assert_eq!(
        screen.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: copy_rect.x + 1,
                row: copy_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            false,
        ),
        DetailAction::CopyId {
            id: "8d0371e1-5a05-423b-a8bc-ed75995f9a8b".to_string(),
            is_subagent: false,
        }
    );

    // Switching focus to Breakdown pane + Subagents tab copies the selected subagent ID.
    screen.handle_key(KeyCode::Tab, KeyModifiers::NONE, false);
    screen.handle_key(KeyCode::Char('v'), KeyModifiers::NONE, false);
    assert_eq!(
        screen.handle_key(KeyCode::Char('y'), KeyModifiers::NONE, false),
        DetailAction::CopyId {
            id: "9a1482f2-6b16-434c-99cd-fe86aa60ab9c".to_string(),
            is_subagent: true,
        }
    );
}
