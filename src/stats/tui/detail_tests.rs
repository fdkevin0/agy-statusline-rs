use super::*;
use crate::stats::metric::{cache_hit_pct, SortDir};
use crate::stats::test_util::{
    buf_text, click, click_rect, hit_rect, mouse, rclick_rect, rect_text, test_term, tsort,
    PLAIN_PAL,
};
use crate::stats::{
    ConversationDiagnostics, ModelStats, ScanDiagnostics, SqliteStats, SubagentConversationStats,
};

const ROOT_ID: &str = "8d0371e1-5a05-423b-a8bc-ed75995f9a8b";
const SUB_ID: &str = "9a1482f2-6b16-434c-99cd-fe86aa60ab9c";

fn make_turn(
    index: usize,
    is_subagent: bool,
    ts: &str,
    model: &str,
    (input_tokens, cache_read_tokens, output_tokens): (u64, u64, u64),
    usd: f64,
) -> ConversationTurnStats {
    ConversationTurnStats {
        index,
        conversation_id: if is_subagent { SUB_ID } else { ROOT_ID }.to_string(),
        is_subagent,
        timestamp_local: Some(ts.to_string()),
        model: model.to_string(),
        input_tokens,
        cache_read_tokens,
        cache_write_tokens: 0,
        output_tokens,
        thinking_tokens: output_tokens / 3,
        total_tokens: input_tokens + cache_read_tokens + output_tokens,
        cache_hit_pct: cache_hit_pct(input_tokens, cache_read_tokens, 0),
        priced_usd: Some(usd),
        tok_per_sec: Some(220.0),
        ttft_secs: Some(1.4),
    }
}

fn sample_report() -> ConversationStatsReport {
    ConversationStatsReport {
        conversation_id: ROOT_ID.to_string(),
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
            conversation_id: SUB_ID.to_string(),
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
                false,
                "2026-11-24 10:00:00",
                "Model Alpha",
                (10_000, 110_000, 1_500),
                0.10,
            ),
            make_turn(
                2,
                true,
                "2026-11-24 10:05:00",
                "Model Beta",
                (2_000, 8_000, 500),
                0.02,
            ),
            make_turn(
                3,
                false,
                "2026-11-24 10:12:30",
                "Model Alpha",
                (150_000, 0, 1_500),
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

fn draw_detail(
    term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    screen: &mut DetailScreen,
    has_back: bool,
) -> String {
    term.draw(|f| screen.draw(f, has_back, &PLAIN_PAL)).unwrap();
    buf_text(term.backend().buffer())
}

fn turn_hdr_rect(screen: &DetailScreen, field: TurnSortField) -> Rect {
    let c = screen
        .turns_header_hits
        .cols
        .iter()
        .find(|c| c.col == field)
        .copied()
        .unwrap();
    Rect::new(c.x0, screen.turns_header_hits.y, c.x1 - c.x0, 1)
}

fn click_hdr(screen: &mut DetailScreen, target: DetailCmd, has_back: bool) -> ScreenAction {
    let r = hit_rect(&screen.header_hits, target);
    screen.handle_mouse(click_rect(r), has_back)
}

fn click_ftr(screen: &mut DetailScreen, target: DetailCmd, has_back: bool) -> ScreenAction {
    let r = hit_rect(&screen.footer_hits, target);
    screen.handle_mouse(click_rect(r), has_back)
}

#[test]
fn detail_screen_handles_sort_filters_render_and_mouse() {
    let mut s = DetailScreen::new(sample_report(), TurnSort::default());
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (TurnSort::default(), &[0, 1, 2][..])
    );

    // 'S' reverses sort; 's' cycles visible columns; clicking Turn restores default.
    s.handle_key(KeyCode::Char('S'), KeyModifiers::NONE, false);
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (tsort(TurnSortField::Turn, SortDir::Desc), &[2, 1, 0][..])
    );
    s.handle_key(KeyCode::Char('s'), KeyModifiers::NONE, false);
    assert_eq!(s.sort, tsort(TurnSortField::Time, SortDir::Asc));
    s.click_sort_field(TurnSortField::Turn);
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (TurnSort::default(), &[0, 1, 2][..])
    );

    // 'm' filters cache anomalies (<50%); Esc clears filters before quitting.
    s.handle_key(KeyCode::Char('m'), KeyModifiers::NONE, false);
    assert_eq!(s.view.turn_indices, vec![2]);
    assert_eq!(
        s.handle_key(KeyCode::Esc, KeyModifiers::NONE, false),
        ScreenAction::Continue
    );
    assert_eq!(s.view.turn_indices.len(), 3);

    let mut term = test_term(120, 32);
    let wide = draw_detail(&mut term, &mut s, true);
    assert!(wide.contains("Conversation 8d0371e1"), "{wide}");
    assert!(wide.contains("● Live"), "{wide}");
    assert!(wide.contains("1 miss (~$0.62)"), "{wide}");
    assert!(wide.contains("sub:Model Beta"), "{wide}");
    assert!(wide.contains("b Back"), "{wide}");

    let cost_hdr = turn_hdr_rect(&s, TurnSortField::Cost);
    assert!(rect_text(term.backend().buffer(), cost_hdr).contains("Cost"));

    s.handle_mouse(click_rect(cost_hdr), true);
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (tsort(TurnSortField::Cost, SortDir::Desc), &[2, 0, 1][..])
    );
    s.handle_mouse(click_rect(cost_hdr), true);
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (tsort(TurnSortField::Cost, SortDir::Asc), &[1, 0, 2][..])
    );

    let idx_hdr = turn_hdr_rect(&s, TurnSortField::Turn);
    s.handle_mouse(click(idx_hdr.x, idx_hdr.y), true);
    assert_eq!(
        (s.sort, s.view.turn_indices.as_slice()),
        (TurnSort::default(), &[0, 1, 2][..])
    );

    let (tx, t2_y) = (s.turns_hit.pane.x + 4, s.turns_hit.data_y0 + 2);
    s.handle_mouse(click(tx, t2_y), true);
    assert_eq!(s.turn_idx, 2);
    s.handle_mouse(mouse(MouseEventKind::ScrollUp, tx, t2_y), true);
    assert_eq!(s.turn_idx, 0);

    let (bx, b0_y) = (s.breakdown_hit.pane.x + 3, s.breakdown_hit.data_y0);
    s.handle_mouse(click(bx, b0_y), true);
    assert_eq!(
        (s.active_pane, s.model_filter.as_deref()),
        (DetailPane::Breakdown, None)
    );
    s.handle_mouse(click(bx, b0_y), true);
    assert_eq!(s.model_filter.as_deref(), Some("Model Alpha"));

    s.handle_mouse(click(bx, s.breakdown_hit.pane.y), true);
    assert_eq!(s.right_tab, RightTab::Subagents);
}

#[test]
fn detail_mouse_clicks_header_badges_kpi_miss_and_footer_actions() {
    let mut s = DetailScreen::new(sample_report(), TurnSort::default());
    let mut term = test_term(120, 32);
    draw_detail(&mut term, &mut s, true);

    // Click red KPI "1 miss" badge -> filters anomalies; click header "Misses" pill -> clears.
    let miss_kpi = hit_rect(&s.kpi_hits, DetailCmd::ToggleMisses);
    assert!(rect_text(term.backend().buffer(), miss_kpi).contains("1 miss"));
    assert_eq!(
        s.handle_mouse(click_rect(miss_kpi), true),
        ScreenAction::Continue
    );
    assert_eq!(
        (s.misses_only, s.view.turn_indices.as_slice()),
        (true, &[2][..])
    );

    draw_detail(&mut term, &mut s, true);
    let miss_pill = hit_rect(&s.header_hits, DetailCmd::ToggleMisses);
    assert!(rect_text(term.backend().buffer(), miss_pill).contains("Misses"));
    s.handle_mouse(click_rect(miss_pill), true);
    assert_eq!(
        (s.misses_only, s.view.turn_indices.as_slice()),
        (false, &[0, 1, 2][..])
    );

    // Left-click sort pill flips dir; right-click cycles field.
    let sort_pill = hit_rect(&s.header_hits, DetailCmd::ToggleSortDir);
    s.handle_mouse(click_rect(sort_pill), true);
    assert_eq!(s.sort.dir, SortDir::Desc);
    s.handle_mouse(rclick_rect(sort_pill), true);
    assert_eq!(s.sort.field, TurnSortField::Time);

    // Clear model & subagent filter badges individually.
    s.model_filter = Some("Model Alpha".to_string());
    s.subagent_filter = Some(SUB_ID.to_string());
    s.recompute_view();
    draw_detail(&mut term, &mut s, true);
    click_hdr(&mut s, DetailCmd::ClearModelFilter, true);
    assert_eq!(
        (s.model_filter.as_deref(), s.subagent_filter.is_some()),
        (None, true)
    );

    draw_detail(&mut term, &mut s, true);
    click_hdr(&mut s, DetailCmd::ClearSubagentFilter, true);
    assert_eq!(s.subagent_filter, None);

    // Footer actions: TogglePane, ToggleRightTab, OpenConversations, Refresh, Back, Quit.
    draw_detail(&mut term, &mut s, true);
    click_ftr(&mut s, DetailCmd::TogglePane, true);
    assert_eq!(s.active_pane, DetailPane::Breakdown);
    click_ftr(&mut s, DetailCmd::ToggleRightTab, true);
    assert_eq!(s.right_tab, RightTab::Subagents);
    assert_eq!(
        click_ftr(&mut s, DetailCmd::OpenConversations, true),
        ScreenAction::OpenConversations
    );
    assert_eq!(
        click_ftr(&mut s, DetailCmd::Refresh, true),
        ScreenAction::Refresh
    );
    let back_btn = hit_rect(&s.footer_hits, DetailCmd::Back);
    assert_eq!(rect_text(term.backend().buffer(), back_btn), "b Back");
    assert_eq!(
        s.handle_mouse(click_rect(back_btn), true),
        ScreenAction::Back
    );
    assert_eq!(click_ftr(&mut s, DetailCmd::Quit, true), ScreenAction::Quit);

    draw_detail(&mut term, &mut s, false);
    assert!(s.footer_hits.find(|c| *c == DetailCmd::Back).is_none());
}

#[test]
fn detail_screen_live_update_follows_tail_in_default_asc_and_pins_mid_selection() {
    let mut s = DetailScreen::new(sample_report(), TurnSort::default());
    s.turn_idx = 2;

    let mut updated = sample_report();
    updated.turns.push(make_turn(
        4,
        false,
        "2026-11-24 10:15:00",
        "Model Alpha",
        (8_000, 92_000, 900),
        0.05,
    ));
    s.apply_live_report(updated.clone());
    assert_eq!((s.view.turn_indices.len(), s.turn_idx), (4, 3));

    s.turn_idx = 0;
    updated.turns.push(make_turn(
        5,
        false,
        "2026-11-24 10:16:00",
        "Model Alpha",
        (9_000, 95_000, 1_000),
        0.06,
    ));
    s.apply_live_report(updated);
    assert_eq!((s.view.turn_indices.len(), s.turn_idx), (5, 0));
}

#[test]
fn detail_screen_aligns_miss_filter_with_mid_session_misses_and_renders_diagnostics() {
    let report = ConversationStatsReport {
        conversation_id: ROOT_ID.to_string(),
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
            make_turn(
                1,
                false,
                "2026-11-24 10:00:00",
                "Model Alpha",
                (10_000, 0, 500),
                0.20,
            ),
            make_turn(
                2,
                false,
                "2026-11-24 10:05:00",
                "Model Alpha",
                (2_000, 18_000, 500),
                0.05,
            ),
            make_turn(
                3,
                false,
                "2026-11-24 10:10:00",
                "Model Alpha",
                (15_000, 5_000, 500),
                0.20,
            ),
            make_turn(
                4,
                false,
                "2026-11-24 10:15:00",
                "Model Alpha",
                (20_000, 0, 500),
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

    let mut s = DetailScreen::new(report, TurnSort::default());
    let mut term = test_term(140, 32);
    let rendered = draw_detail(&mut term, &mut s, false);
    assert!(rendered.contains("1 miss (~$0.40)"), "{rendered}");
    assert!(rendered.contains("2 compact"), "{rendered}");
    assert!(rendered.contains("2×429 1×503 (12s)"), "{rendered}");
    assert!(rendered.contains("1 err"), "{rendered}");

    let kpi = hit_rect(&s.kpi_hits, DetailCmd::ToggleMisses);
    s.handle_mouse(click_rect(kpi), false);
    assert_eq!(
        (s.misses_only, s.view.turn_indices.as_slice()),
        (true, &[3][..])
    );
}

#[test]
fn detail_y_copies_root_or_focused_subagent_conversation_id() {
    let mut s = DetailScreen::new(sample_report(), TurnSort::default());
    let mut term = test_term(140, 32);
    draw_detail(&mut term, &mut s, false);

    let root_copy = ScreenAction::CopyId {
        id: ROOT_ID.to_string(),
        is_subagent: false,
    };
    assert_eq!(
        s.handle_key(KeyCode::Char('y'), KeyModifiers::NONE, false),
        root_copy
    );
    assert_eq!(click_ftr(&mut s, DetailCmd::CopyId, false), root_copy);

    s.handle_key(KeyCode::Tab, KeyModifiers::NONE, false);
    s.handle_key(KeyCode::Char('v'), KeyModifiers::NONE, false);
    assert_eq!(
        s.handle_key(KeyCode::Char('y'), KeyModifiers::NONE, false),
        ScreenAction::CopyId {
            id: SUB_ID.to_string(),
            is_subagent: true
        }
    );
}
