use ratatui::backend::TestBackend;
use ratatui::Terminal;

use super::*;
use crate::stats::query::ModelScope;
use crate::stats::scan::{UsageEvent, UsageSource};
use crate::stats::SqliteStats;
use crate::sys::time::unix_day_from_civil_date;

fn test_dataset() -> StatsDataset {
    let d1 = unix_day_from_civil_date("2026-11-19".parse().unwrap());
    let d2 = unix_day_from_civil_date("2026-11-20".parse().unwrap());
    StatsDataset::for_tests(
        d2,
        "2026-11-20",
        "UTC+08:00",
        "2026-11-20",
        Some("2026-11-19".to_string()),
        SqliteStats::default(),
        true,
        false,
        vec![
            UsageEvent {
                source: UsageSource::Cli,
                local_day: d1,
                model_group: "Gemini 4 Neon".to_string(),
                pricing_key: Some("gemini-4-neon".to_string()),
                input_tokens: 20_000,
                cache_read_tokens: 80_000,
                cache_write_tokens: 5_000,
                output_tokens: 4_000,
                thinking_tokens: 2_000,
                total_tokens: 109_000,
                cost_usd: Some(1.50),
                decode_speed: Some(180.0),
                ttft_secs: Some(1.2),
            },
            UsageEvent {
                source: UsageSource::Cli,
                local_day: d2,
                model_group: "Gemini 4 Hydrogen".to_string(),
                pricing_key: Some("gemini-4-hydrogen".to_string()),
                input_tokens: 5_000,
                cache_read_tokens: 45_000,
                cache_write_tokens: 0,
                output_tokens: 1_000,
                thinking_tokens: 400,
                total_tokens: 51_000,
                cost_usd: Some(0.25),
                decode_speed: Some(320.0),
                ttft_secs: Some(0.6),
            },
        ],
    )
}

fn render_buffer_text(width: u16, height: u16, metric: StatsMetric, ascii: bool) -> String {
    let ds = test_dataset();
    let mut st = StatsTuiState::new(None, metric);
    let mut tables = DashboardTables::default();
    st.finish_scan(None);
    let view = ds.compute_view(st.query(), None);
    st.sync_with_view(&view);
    let pal = Palette {
        no_color: true,
        ascii,
    };
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            draw_stats_ui(frame, &st, &mut tables, Some(&ds), Some(&view), &pal);
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

#[test]
fn tui_renders_wide_medium_and_compact_dashboards_with_cache_rates() {
    let wide = render_buffer_text(120, 36, StatsMetric::Cost, false);
    assert!(wide.contains("agy-statusline stats"));
    assert!(wide.contains("Activity (20w · Cost ($))"));
    assert!(wide.contains("1. Daily Usage"));
    assert!(wide.contains("90.0%"));
    assert!(wide.contains("76.2%"));
    assert!(wide.contains("80.6%"));
    assert!(wide.contains("~$1.50"));
    assert!(wide.contains("2. Day: 2026-11-20"));

    let med = render_buffer_text(96, 30, StatsMetric::Cost, true);
    assert!(med.contains("Cache%"));
    assert!(med.contains("80.6%"));

    let compact = render_buffer_text(80, 24, StatsMetric::InputOutput, true);
    assert!(compact.contains("Summary (All | In+Out)"));
    assert!(compact.contains("Hit 80.6%"));
    assert!(!compact.contains("Active|"));
}

#[test]
fn dashboard_handles_mouse_wheel_pane_clicks_and_offset_recovery() {
    let mouse = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let ds = test_dataset();
    let mut screen = DashboardScreen {
        state: StatsTuiState::new(None, StatsMetric::Total),
        dataset: Some(ds),
        view: None,
        tables: DashboardTables::default(),
        hit_map: DashboardHitMap::default(),
        pending_scan: None,
    };
    screen.state.finish_scan(None);
    screen.poll_scan();
    *screen.tables.models.offset_mut() = 10;

    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();
    assert_eq!(screen.tables.models.offset(), 0);

    let daily_x = screen.hit_map.daily.pane.x + 4;
    let daily_y = screen.hit_map.daily.data_y0;
    screen.handle_mouse(mouse(MouseEventKind::ScrollDown, daily_x, daily_y), 36);
    assert_eq!(screen.state.daily_idx(), 1);

    screen.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), daily_x, daily_y),
        36,
    );
    assert_eq!(screen.state.daily_idx(), 0);

    let models_x = screen.hit_map.models.pane.x + 3;
    screen.handle_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            models_x,
            screen.hit_map.models.pane.y,
        ),
        36,
    );
    assert_eq!(screen.state.query().model_scope, ModelScope::Window);

    let model0_y = screen.hit_map.models.data_y0;
    screen.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), models_x, model0_y),
        36,
    );
    assert_eq!(screen.state.active_pane(), StatsPane::Models);
    assert!(screen.state.query().model_filter.is_none());
    screen.handle_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), models_x, model0_y),
        36,
    );
    assert!(screen.state.query().model_filter.is_some());
}

#[test]
fn dashboard_mouse_clicks_controls_heatmap_headers_and_footer() {
    let m = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let rect_text = |buf: &ratatui::buffer::Buffer, r: Rect| -> String {
        (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect()
    };
    let d1 = unix_day_from_civil_date("2026-11-19".parse().unwrap());
    let d2 = unix_day_from_civil_date("2026-11-20".parse().unwrap());
    let ds = StatsDataset::for_tests(
        d2,
        "2026-11-20",
        "UTC+08:00",
        "2026-11-20",
        Some("2026-11-19".to_string()),
        SqliteStats::default(),
        true,
        true,
        vec![
            UsageEvent {
                source: UsageSource::Cli,
                local_day: d1,
                model_group: "Gemini 4 Neon".to_string(),
                pricing_key: Some("gemini-4-neon".to_string()),
                input_tokens: 20_000,
                cache_read_tokens: 80_000,
                cache_write_tokens: 5_000,
                output_tokens: 4_000,
                thinking_tokens: 2_000,
                total_tokens: 109_000,
                cost_usd: Some(1.50),
                decode_speed: Some(180.0),
                ttft_secs: Some(1.2),
            },
            UsageEvent {
                source: UsageSource::Desktop,
                local_day: d2,
                model_group: "Gemini 4 Hydrogen".to_string(),
                pricing_key: Some("gemini-4-hydrogen".to_string()),
                input_tokens: 5_000,
                cache_read_tokens: 45_000,
                cache_write_tokens: 0,
                output_tokens: 1_000,
                thinking_tokens: 400,
                total_tokens: 51_000,
                cost_usd: Some(0.25),
                decode_speed: Some(320.0),
                ttft_secs: Some(0.6),
            },
        ],
    );
    let mut screen = DashboardScreen {
        state: StatsTuiState::new(None, StatsMetric::Total),
        dataset: Some(ds),
        view: None,
        tables: DashboardTables::default(),
        hit_map: DashboardHitMap::default(),
        pending_scan: None,
    };
    screen.state.finish_scan(None);
    screen.poll_scan();
    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();

    // Top control bar: Metric pill, Range pill, Source filter pill.
    let cost_pill = screen
        .hit_map
        .controls
        .find(|c| *c == DashboardClick::Metric(StatsMetric::Cost))
        .unwrap();
    assert!(rect_text(terminal.backend().buffer(), cost_pill).contains("2:Cost ($)"));
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                cost_pill.x + 1,
                cost_pill.y
            ),
            36,
        ),
        StatsAction::Continue
    );
    assert_eq!(screen.state.query().metric, StatsMetric::Cost);

    let range_7d = screen
        .hit_map
        .controls
        .find(|c| *c == DashboardClick::Range(RangePreset::Days(7)))
        .unwrap();
    assert_eq!(rect_text(terminal.backend().buffer(), range_7d), "7d");
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            range_7d.x,
            range_7d.y,
        ),
        36,
    );
    assert_eq!(screen.state.query().range, RangePreset::Days(7));

    let src_pill = screen
        .hit_map
        .controls
        .find(|c| *c == DashboardClick::CycleSource)
        .unwrap();
    assert!(rect_text(terminal.backend().buffer(), src_pill).contains("Src:All"));
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            src_pill.x + 1,
            src_pill.y,
        ),
        36,
    );
    assert_eq!(screen.state.query().source_filter, SourceFilter::Cli);
    screen.state.cycle_source();
    screen.state.cycle_source();
    assert_eq!(screen.state.query().source_filter, SourceFilter::All);
    screen.poll_scan();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();

    // Heatmap cell click selects exact date 2026-11-19.
    let hm_cell = screen
        .hit_map
        .heatmap
        .iter()
        .find(|c| c.date == "2026-11-19")
        .unwrap()
        .rect;
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            hm_cell.x,
            hm_cell.y,
        ),
        36,
    );
    assert_eq!(screen.state.selected_date(), Some("2026-11-19"));
    assert_eq!(screen.state.daily_idx(), 1);

    // Daily table sortable column headers: Date, Cache%, Metric.
    let hdr_y = screen.hit_map.daily_headers.y;
    let date_hdr = screen
        .hit_map
        .daily_headers
        .cols
        .iter()
        .find(|c| c.col == DailyCol::Date)
        .copied()
        .unwrap();
    assert!(rect_text(
        terminal.backend().buffer(),
        Rect::new(date_hdr.x0, hdr_y, date_hdr.x1 - date_hdr.x0, 1)
    )
    .contains("Date"));
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            date_hdr.x0 + 1,
            hdr_y,
        ),
        36,
    );
    assert_eq!(screen.state.query().sort, DailySort::DateAsc);

    let hit_hdr = screen
        .hit_map
        .daily_headers
        .cols
        .iter()
        .find(|c| c.col == DailyCol::CacheHit)
        .copied()
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            hit_hdr.x0 + 1,
            hdr_y,
        ),
        36,
    );
    assert_eq!(screen.state.query().sort, DailySort::CacheHitAsc);

    let metric_hdr = screen
        .hit_map
        .daily_headers
        .cols
        .iter()
        .find(|c| c.col == DailyCol::Metric)
        .copied()
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            metric_hdr.x0 + 1,
            hdr_y,
        ),
        36,
    );
    assert_eq!(screen.state.query().sort, DailySort::MetricDesc);

    // Cross-filter model and clear via top-bar yellow dismiss pill.
    let view_ref = screen.view.clone().unwrap();
    screen.state.toggle_model_filter(0, &view_ref);
    assert!(screen.state.query().model_filter.is_some());
    screen.poll_scan();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();
    let clear_pill = screen
        .hit_map
        .controls
        .find(|c| *c == DashboardClick::ClearModelFilter)
        .unwrap();
    assert!(rect_text(terminal.backend().buffer(), clear_pill).contains("×"));
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            clear_pill.x + 1,
            clear_pill.y,
        ),
        36,
    );
    assert_eq!(screen.state.query().model_filter, None);

    // Footer actions: OpenConversations, ToggleHeatmap, Refresh, Quit.
    screen.poll_scan();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();
    let convs_btn = screen
        .hit_map
        .footer
        .find(|c| *c == DashboardClick::OpenConversations)
        .unwrap();
    assert_eq!(rect_text(terminal.backend().buffer(), convs_btn), "c Convs");
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                convs_btn.x + 1,
                convs_btn.y
            ),
            36,
        ),
        StatsAction::OpenConversations
    );
    let hm_btn = screen
        .hit_map
        .footer
        .find(|c| *c == DashboardClick::ToggleHeatmap)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            hm_btn.x + 1,
            hm_btn.y,
        ),
        36,
    );
    assert!(!screen.state.is_heatmap_visible(36));
    let ref_btn = screen
        .hit_map
        .footer
        .find(|c| *c == DashboardClick::Refresh)
        .unwrap();
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                ref_btn.x + 1,
                ref_btn.y
            ),
            36,
        ),
        StatsAction::Refresh
    );
    let quit_btn = screen
        .hit_map
        .footer
        .find(|c| *c == DashboardClick::Quit)
        .unwrap();
    assert_eq!(
        screen.handle_mouse(
            m(
                MouseEventKind::Down(MouseButton::Left),
                quit_btn.x + 1,
                quit_btn.y
            ),
            36,
        ),
        StatsAction::Quit
    );

    // Compact control bar: left-click cycles range forward, right-click cycles backward.
    let mut narrow_term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow_term.draw(|frame| screen.draw(frame, &pal)).unwrap();
    let compact_range = screen
        .hit_map
        .controls
        .find(|c| *c == DashboardClick::CycleRange)
        .unwrap();
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Left),
            compact_range.x + 1,
            compact_range.y,
        ),
        24,
    );
    assert_eq!(screen.state.query().range, RangePreset::Days(14));
    screen.handle_mouse(
        m(
            MouseEventKind::Down(MouseButton::Right),
            compact_range.x + 1,
            compact_range.y,
        ),
        24,
    );
    assert_eq!(screen.state.query().range, RangePreset::Days(7));
}

#[test]
fn dashboard_renders_quota_strip_diagnostics_and_preserves_mouse_hit_alignment() {
    use crate::stats::{QuotaPoolReport, QuotaWindowReport, ScanDiagnostics, StatsQuotaReport};

    let mut ds = test_dataset();
    ds.quota = Some(StatsQuotaReport {
        source: "hub_rpc".to_string(),
        from_cache: false,
        updated_at: 1_700_000_000,
        age_secs: 0,
        plan_tier: Some("Ultra 20x".to_string()),
        ai_credits: Some(1250),
        pools: vec![
            QuotaPoolReport {
                name: "Gemini".to_string(),
                short_window: Some(QuotaWindowReport {
                    label: "5h".to_string(),
                    remaining_pct: 65.0,
                    reset_compact: Some("2h10m".to_string()),
                    ..Default::default()
                }),
                long_window: Some(QuotaWindowReport {
                    label: "7d".to_string(),
                    remaining_pct: 90.0,
                    reset_compact: Some("4d".to_string()),
                    ..Default::default()
                }),
            },
            QuotaPoolReport {
                name: "Argon".to_string(),
                short_window: None,
                long_window: Some(QuotaWindowReport {
                    label: "argon".to_string(),
                    remaining_pct: 55.0,
                    reset_compact: Some("5d".to_string()),
                    ..Default::default()
                }),
            },
            QuotaPoolReport {
                name: "Claude/3P".to_string(),
                short_window: Some(QuotaWindowReport {
                    label: "3p 5h".to_string(),
                    remaining_pct: 40.0,
                    reset_compact: Some("1h".to_string()),
                    ..Default::default()
                }),
                long_window: None,
            },
        ],
        credits: Vec::new(),
    });
    ds.diagnostics = ScanDiagnostics {
        retry_count: 3,
        retries_429: 2,
        retries_503: 1,
        total_retry_delay_secs: 12.0,
        compaction_steps: 2,
        ..Default::default()
    };

    let mut screen = DashboardScreen {
        state: StatsTuiState::new(None, StatsMetric::Total),
        dataset: Some(ds),
        view: None,
        tables: DashboardTables::default(),
        hit_map: DashboardHitMap::default(),
        pending_scan: None,
    };
    screen.state.finish_scan(None);
    screen.poll_scan();

    let pal = Palette {
        no_color: true,
        ascii: false,
    };
    let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
    terminal.draw(|frame| screen.draw(frame, &pal)).unwrap();
    let wide: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        wide.contains("Quota (Ultra 20x · AI credits 1250 · live)"),
        "{wide}"
    );
    assert!(
        wide.contains("Gemini 5h 65% (2h10m), 7d 90% (4d)"),
        "{wide}"
    );
    assert!(wide.contains("Argon 7d 55% (5d)"), "{wide}");
    assert!(wide.contains("Claude/3P 5h 40% (1h)"), "{wide}");
    assert!(wide.contains("2×429 1×503 (12s) · 2 cmp"), "{wide}");

    // Verify mouse hit-testing remains aligned below the 3-row quota strip.
    let m = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let daily_y = screen.hit_map.daily.data_y0 + 1;
    let daily_x = screen.hit_map.daily.pane.x + 3;
    screen.handle_mouse(
        m(MouseEventKind::Down(MouseButton::Left), daily_x, daily_y),
        36,
    );
    assert_eq!(screen.state.daily_idx(), 1);
    assert_eq!(screen.state.selected_date(), Some("2026-11-19"));

    // Verify compact 80x24 viewport renders the 1-line borderless quota strip cleanly.
    let mut narrow = Terminal::new(TestBackend::new(80, 24)).unwrap();
    narrow.draw(|frame| screen.draw(frame, &pal)).unwrap();
    let compact: String = narrow
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        compact.contains("Quota Ultra 20x cr:1250 [live]"),
        "{compact}"
    );
    assert!(compact.contains("Gemini 5h 65% (2h10m)"), "{compact}");
}
