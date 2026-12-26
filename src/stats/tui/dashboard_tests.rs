use super::*;
use crate::stats::query::ModelScope;
use crate::stats::test_util::{
    buf_text, click, click_rect, hit_rect, mouse, rclick_rect, rect_text, sample_dashboard_dataset,
    test_term, ASCII_PAL, PLAIN_PAL,
};
use crate::stats::{
    QuotaCapacity, QuotaPoolReport, QuotaWindowReport, ScanDiagnostics, StatsQuotaReport,
};

fn make_screen_with(ds: StatsDataset, days: Option<u32>, metric: StatsMetric) -> DashboardScreen {
    let mut screen = DashboardScreen::init(days, metric);
    screen.dataset = Some(ds);
    screen.loading = false;
    screen.view_dirty = true;
    screen.poll_scan();
    screen
}

fn make_screen(ds: StatsDataset) -> DashboardScreen {
    make_screen_with(ds, None, StatsMetric::Total)
}

fn draw_screen(
    term: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
    screen: &mut DashboardScreen,
    pal: &Palette,
) -> String {
    term.draw(|frame| screen.draw(frame, pal)).unwrap();
    buf_text(term.backend().buffer())
}

fn render_buffer_text(width: u16, height: u16, metric: StatsMetric, ascii: bool) -> String {
    let mut screen = make_screen_with(sample_dashboard_dataset(false), None, metric);
    let pal = if ascii { ASCII_PAL } else { PLAIN_PAL };
    let mut term = test_term(width, height);
    draw_screen(&mut term, &mut screen, &pal)
}

fn press(screen: &mut DashboardScreen, code: KeyCode) -> ScreenAction {
    screen.handle_key(code, KeyModifiers::NONE, 36)
}

fn daily_hdr_rect(screen: &DashboardScreen, col: DailyCol) -> Rect {
    let c = screen
        .hit_map
        .daily_headers
        .cols
        .iter()
        .find(|c| c.col == col)
        .copied()
        .unwrap();
    Rect::new(c.x0, screen.hit_map.daily_headers.y, c.x1 - c.x0, 1)
}

fn qwin(label: &str, remaining_pct: f64, reset: &str) -> QuotaWindowReport {
    QuotaWindowReport {
        label: label.to_string(),
        window_short: None,
        capacity: QuotaCapacity::Percent {
            remaining_pct,
            pace_behind: false,
            burn_rate_pct_per_hr: None,
            eta_secs: None,
            will_exhaust_before_reset: false,
        },
        reset_compact: Some(reset.to_string()),
    }
}

#[test]
fn keyboard_controls_switch_metrics_range_sort_and_model_filter() {
    let mut screen = make_screen_with(
        sample_dashboard_dataset(false),
        Some(10),
        StatsMetric::Total,
    );

    assert_eq!(
        screen.range_options,
        vec![
            RangePreset::Days(7),
            RangePreset::Days(10),
            RangePreset::Days(14),
            RangePreset::Days(30),
            RangePreset::Days(90),
            RangePreset::All,
        ]
    );
    assert_eq!(screen.query.range, RangePreset::Days(10));

    press(&mut screen, KeyCode::Char('2'));
    assert_eq!(screen.query.metric, StatsMetric::Cost);
    press(&mut screen, KeyCode::Char('4'));
    assert_eq!(screen.query.metric, StatsMetric::Output);
    press(&mut screen, KeyCode::Char(']'));
    assert_eq!(screen.query.metric, StatsMetric::Turns);

    press(&mut screen, KeyCode::Char('s'));
    assert_eq!(screen.query.sort, DailySort::DateAsc);
    press(&mut screen, KeyCode::Char('s'));
    assert_eq!(screen.query.sort, DailySort::MetricDesc);
    press(&mut screen, KeyCode::Char('s'));
    assert_eq!(screen.query.sort, DailySort::CacheHitAsc);
    press(&mut screen, KeyCode::Char('s'));
    assert_eq!(screen.query.sort, DailySort::DateDesc);

    press(&mut screen, KeyCode::Down);
    assert_eq!(screen.daily_idx, 1);
    assert_eq!(screen.selected_date.as_deref(), Some("2026-11-19"));
    screen.poll_scan();

    press(&mut screen, KeyCode::Tab);
    assert_eq!(screen.active_pane, StatsPane::Models);
    press(&mut screen, KeyCode::Enter);
    assert_eq!(screen.query.model_filter.as_deref(), Some("Gemini 4 Neon"));
    assert_eq!(press(&mut screen, KeyCode::Esc), ScreenAction::Continue);
    assert_eq!(screen.query.model_filter, None);
    assert_eq!(press(&mut screen, KeyCode::Esc), ScreenAction::Quit);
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
    let mut screen = make_screen(sample_dashboard_dataset(false));
    *screen.models_table.offset_mut() = 10;

    let mut term = test_term(120, 36);
    draw_screen(&mut term, &mut screen, &PLAIN_PAL);
    assert_eq!(screen.models_table.offset(), 0);

    let (daily_x, daily_y) = (
        screen.hit_map.daily.pane.x + 4,
        screen.hit_map.daily.data_y0,
    );
    screen.handle_mouse(mouse(MouseEventKind::ScrollDown, daily_x, daily_y), 36);
    assert_eq!(screen.daily_idx, 1);
    screen.handle_mouse(click(daily_x, daily_y), 36);
    assert_eq!(screen.daily_idx, 0);

    let models_x = screen.hit_map.models.pane.x + 3;
    screen.handle_mouse(click(models_x, screen.hit_map.models.pane.y), 36);
    assert_eq!(screen.query.model_scope, ModelScope::Window);

    let model0_y = screen.hit_map.models.data_y0;
    screen.handle_mouse(click(models_x, model0_y), 36);
    assert_eq!(screen.active_pane, StatsPane::Models);
    assert!(screen.query.model_filter.is_none());
    screen.handle_mouse(click(models_x, model0_y), 36);
    assert!(screen.query.model_filter.is_some());
}

#[test]
fn dashboard_mouse_clicks_controls_heatmap_headers_and_footer() {
    let mut screen = make_screen(sample_dashboard_dataset(true));
    let mut term = test_term(120, 36);
    draw_screen(&mut term, &mut screen, &PLAIN_PAL);

    // Top control bar: Metric pill, Range pill, Source filter pill.
    let cost_pill = hit_rect(
        &screen.hit_map.controls,
        DashboardCmd::Metric(StatsMetric::Cost),
    );
    assert!(rect_text(term.backend().buffer(), cost_pill).contains("2:Cost ($)"));
    assert_eq!(
        screen.handle_mouse(click_rect(cost_pill), 36),
        ScreenAction::Continue
    );
    assert_eq!(screen.query.metric, StatsMetric::Cost);

    let range_7d = hit_rect(
        &screen.hit_map.controls,
        DashboardCmd::Range(RangePreset::Days(7)),
    );
    assert_eq!(rect_text(term.backend().buffer(), range_7d), "7d");
    screen.handle_mouse(click(range_7d.x, range_7d.y), 36);
    assert_eq!(screen.query.range, RangePreset::Days(7));

    let src_pill = hit_rect(&screen.hit_map.controls, DashboardCmd::CycleSource);
    assert!(rect_text(term.backend().buffer(), src_pill).contains("Src:All"));
    screen.handle_mouse(click_rect(src_pill), 36);
    assert_eq!(screen.query.source_filter, SourceFilter::Cli);
    screen.apply_cmd(DashboardCmd::CycleSource, 36);
    screen.apply_cmd(DashboardCmd::CycleSource, 36);
    assert_eq!(screen.query.source_filter, SourceFilter::All);
    screen.poll_scan();
    draw_screen(&mut term, &mut screen, &PLAIN_PAL);

    // Heatmap cell click selects exact date 2026-11-19.
    let hm_cell = screen
        .hit_map
        .heatmap
        .iter()
        .find(|c| c.date == "2026-11-19")
        .unwrap()
        .rect;
    screen.handle_mouse(click(hm_cell.x, hm_cell.y), 36);
    assert_eq!(screen.selected_date.as_deref(), Some("2026-11-19"));
    assert_eq!(screen.daily_idx, 1);

    // Daily table sortable column headers: Date, Cache%, Metric.
    let date_hdr = daily_hdr_rect(&screen, DailyCol::Date);
    assert!(rect_text(term.backend().buffer(), date_hdr).contains("Date"));
    screen.handle_mouse(click_rect(date_hdr), 36);
    assert_eq!(screen.query.sort, DailySort::DateAsc);

    screen.handle_mouse(click_rect(daily_hdr_rect(&screen, DailyCol::CacheHit)), 36);
    assert_eq!(screen.query.sort, DailySort::CacheHitAsc);

    screen.handle_mouse(click_rect(daily_hdr_rect(&screen, DailyCol::Metric)), 36);
    assert_eq!(screen.query.sort, DailySort::MetricDesc);

    // Cross-filter model and clear via top-bar yellow dismiss pill.
    screen.toggle_model_filter(0);
    assert!(screen.query.model_filter.is_some());
    screen.poll_scan();
    draw_screen(&mut term, &mut screen, &PLAIN_PAL);
    let clear_pill = hit_rect(&screen.hit_map.controls, DashboardCmd::ClearModelFilter);
    assert!(rect_text(term.backend().buffer(), clear_pill).contains("×"));
    screen.handle_mouse(click_rect(clear_pill), 36);
    assert_eq!(screen.query.model_filter, None);

    // Footer actions: OpenConversations, ToggleHeatmap, Refresh, Quit.
    screen.poll_scan();
    draw_screen(&mut term, &mut screen, &PLAIN_PAL);
    let convs_btn = hit_rect(&screen.hit_map.footer, DashboardCmd::OpenConversations);
    assert_eq!(rect_text(term.backend().buffer(), convs_btn), "c Convs");
    assert_eq!(
        screen.handle_mouse(click_rect(convs_btn), 36),
        ScreenAction::OpenConversations
    );
    let hm_btn = hit_rect(&screen.hit_map.footer, DashboardCmd::ToggleHeatmap);
    screen.handle_mouse(click_rect(hm_btn), 36);
    assert!(!screen.is_heatmap_visible(36));
    let ref_btn = hit_rect(&screen.hit_map.footer, DashboardCmd::Refresh);
    assert_eq!(
        screen.handle_mouse(click_rect(ref_btn), 36),
        ScreenAction::Refresh
    );
    let quit_btn = hit_rect(&screen.hit_map.footer, DashboardCmd::Quit);
    assert_eq!(
        screen.handle_mouse(click_rect(quit_btn), 36),
        ScreenAction::Quit
    );

    // Compact control bar: left-click cycles range forward, right-click cycles backward.
    let mut narrow_term = test_term(80, 24);
    draw_screen(&mut narrow_term, &mut screen, &PLAIN_PAL);
    let compact_range = hit_rect(&screen.hit_map.controls, DashboardCmd::CycleRange(1));
    screen.handle_mouse(click_rect(compact_range), 24);
    assert_eq!(screen.query.range, RangePreset::Days(14));
    screen.handle_mouse(rclick_rect(compact_range), 24);
    assert_eq!(screen.query.range, RangePreset::Days(7));
}

#[test]
fn dashboard_renders_quota_strip_diagnostics_and_preserves_mouse_hit_alignment() {
    let mut ds = sample_dashboard_dataset(false);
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
                short_window: Some(qwin("5h", 65.0, "2h10m")),
                long_window: Some(qwin("7d", 90.0, "4d")),
            },
            QuotaPoolReport {
                name: "Argon".to_string(),
                short_window: None,
                long_window: Some(qwin("argon", 55.0, "5d")),
            },
            QuotaPoolReport {
                name: "Claude/3P".to_string(),
                short_window: Some(qwin("3p 5h", 40.0, "1h")),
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

    let mut screen = make_screen(ds);
    let mut term = test_term(120, 36);
    let wide = draw_screen(&mut term, &mut screen, &PLAIN_PAL);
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

    // Mouse hit-testing remains aligned below the 3-row quota strip.
    let (daily_x, daily_y) = (
        screen.hit_map.daily.pane.x + 3,
        screen.hit_map.daily.data_y0 + 1,
    );
    screen.handle_mouse(click(daily_x, daily_y), 36);
    assert_eq!(screen.daily_idx, 1);
    assert_eq!(screen.selected_date.as_deref(), Some("2026-11-19"));

    // Compact 80x24 viewport renders the 1-line borderless quota strip cleanly.
    let mut narrow = test_term(80, 24);
    let compact = draw_screen(&mut narrow, &mut screen, &PLAIN_PAL);
    assert!(
        compact.contains("Quota Ultra 20x cr:1250 [live]"),
        "{compact}"
    );
    assert!(compact.contains("Gemini 5h 65% (2h10m)"), "{compact}");
}
