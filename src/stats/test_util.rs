//! Shared `#[cfg(test)]` fixtures and builders for `crate::stats` unit tests.

use std::fs;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::Terminal;
use rusqlite::Connection;

use crate::agy::protobuf::{
    encode_gen_blob, encode_step_blob, encode_step_meta_blob, encode_trajectory_meta_blob,
    GenBlobSpec, RetrySpec, StepBlobSpec,
};
use crate::stats::metric::{
    ConversationSort, ConversationSortField, SortDir, TurnSort, TurnSortField,
};
use crate::stats::pricing::{
    PricingCatalog, SyncMode, DEFAULT_PRICING_TTL_SECS, MODELS_DEV_CACHE_FILE,
};
use crate::stats::query::StatsDataset;
use crate::stats::scan::{UsageEvent, UsageSource};
use crate::stats::tui::{ClickRegions, Palette};
use crate::stats::SqliteStats;
use crate::sys::time::{parse_rfc3339_unix_secs, unix_day_from_civil_date};

pub(super) const PLAIN_PAL: Palette = Palette {
    no_color: true,
    ascii: false,
};
pub(super) const ASCII_PAL: Palette = Palette {
    no_color: true,
    ascii: true,
};

pub(super) fn day(iso: &str) -> i64 {
    unix_day_from_civil_date(iso.parse().unwrap())
}

pub(super) fn rfc3339(s: &str) -> i64 {
    parse_rfc3339_unix_secs(s).unwrap()
}

pub(super) fn tsort(field: TurnSortField, dir: SortDir) -> TurnSort {
    TurnSort { field, dir }
}

pub(super) fn csort(field: ConversationSortField, dir: SortDir) -> ConversationSort {
    ConversationSort { field, dir }
}

pub(super) fn set_file_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

pub(super) fn seed_pricing_json(cache_dir: &Path, json: &str) -> PricingCatalog {
    fs::create_dir_all(cache_dir).unwrap();
    fs::write(cache_dir.join(MODELS_DEV_CACHE_FILE), json).unwrap();
    PricingCatalog::load_effective_with(
        Some(cache_dir),
        SyncMode::Offline,
        1_000,
        DEFAULT_PRICING_TTL_SECS,
        |_| unreachable!(),
    )
}

pub(super) fn test_pricing_catalog(cache_dir: &Path) -> PricingCatalog {
    seed_pricing_json(
        cache_dir,
        r#"{"fetched_at":1000,"models":{
          "gemini-4-hydrogen":{"input_per_mtok":1.5,"output_per_mtok":7.5},
          "gemini-4-carbon":{"input_per_mtok":2.0,"output_per_mtok":10.0},
          "gemini-4-argon":{"input_per_mtok":4.0,"output_per_mtok":20.0}
        }}"#,
    )
}

pub(super) fn gen_spec<'a>(
    step: u64,
    model_enum: u64,
    resp: &'a str,
    disp: &'a str,
    toks: (u64, u64, u64),
) -> GenBlobSpec<'a> {
    GenBlobSpec {
        step_indices: if step == 0 { vec![] } else { vec![step] },
        model_enum,
        resp_model: (!resp.is_empty()).then_some(resp),
        disp_name: (!disp.is_empty()).then_some(disp),
        input_tok: toks.0,
        cache_read_tok: toks.1,
        output_tok: toks.2,
        ..Default::default()
    }
}

pub(super) fn step_origin(ts: i64, origin: Option<&str>) -> StepBlobSpec<'_> {
    StepBlobSpec {
        created_at_secs: Some(ts),
        origin_cascade_id: origin,
        ..Default::default()
    }
}

pub(super) fn retry_spec(error: &str, reason_code: u32, delay_secs: i64) -> RetrySpec<'_> {
    RetrySpec {
        error: Some(error),
        reason_code,
        delay_secs,
        ..Default::default()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper mirrors GenBlobSpec fields"
)]
pub(super) fn build_gen_blob(
    step_idx: Option<u64>,
    model_enum: u64,
    resp_model: &str,
    disp_name: &str,
    input_tok: u64,
    cache_read_tok: u64,
    output_tok: u64,
    thinking_tok: u64,
    dur_secs: u64,
    ttft_ms: u64,
    model_cost: Option<f32>,
) -> Vec<u8> {
    encode_gen_blob(GenBlobSpec {
        step_indices: step_idx.into_iter().collect(),
        model_enum,
        resp_model: Some(resp_model).filter(|s| !s.is_empty()),
        disp_name: Some(disp_name).filter(|s| !s.is_empty()),
        model_cost,
        input_tok,
        output_tok,
        cache_read_tok,
        thinking_tok,
        ttft_secs: (ttft_ms / 1_000) as i64,
        ttft_nanos: ((ttft_ms % 1_000) * 1_000_000) as i64,
        dur_secs: dur_secs as i64,
        ..Default::default()
    })
}

pub(super) fn touch_empty_dbs(cli_root: &Path, ids: &[&str]) {
    let conv_dir = cli_root.join("conversations");
    fs::create_dir_all(&conv_dir).unwrap();
    for id in ids {
        let _ = Connection::open(conv_dir.join(format!("{id}.db"))).unwrap();
    }
}

pub(super) struct ConvDbBuilder(Connection);

impl ConvDbBuilder {
    pub(super) fn open(db_path: &Path) -> Self {
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, step_type INTEGER, metadata BLOB);
             CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB);",
        )
        .unwrap();
        Self(conn)
    }

    pub(super) fn open_in(cli_dir: &Path, uuid: &str) -> Self {
        Self::open(&cli_dir.join("conversations").join(format!("{uuid}.db")))
    }

    pub(super) fn gen_only(db_path: &Path) -> Self {
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let conn = Connection::open(db_path).unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
            [],
        )
        .unwrap();
        Self(conn)
    }

    pub(super) fn gen_only_in(cli_dir: &Path, uuid: &str) -> Self {
        Self::gen_only(&cli_dir.join("conversations").join(format!("{uuid}.db")))
    }

    pub(super) fn wal(self) -> Self {
        self.0.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        self
    }

    pub(super) fn trajectory_meta(self, created_at: i64) -> Self {
        self.0
            .execute(
                "CREATE TABLE IF NOT EXISTS trajectory_metadata_blob (data BLOB)",
                [],
            )
            .unwrap();
        self.0
            .execute(
                "INSERT INTO trajectory_metadata_blob (data) VALUES (?1)",
                [encode_trajectory_meta_blob(created_at)],
            )
            .unwrap();
        self
    }

    pub(super) fn step(self, idx: i64, created_at_secs: i64) -> Self {
        self.0
            .execute(
                "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, 0, ?2)",
                rusqlite::params![idx, encode_step_meta_blob(created_at_secs)],
            )
            .unwrap();
        self
    }

    pub(super) fn step_spec(self, idx: i64, step_type: i64, spec: StepBlobSpec<'_>) -> Self {
        self.0
            .execute(
                "INSERT INTO steps (idx, step_type, metadata) VALUES (?1, ?2, ?3)",
                rusqlite::params![idx, step_type, encode_step_blob(spec)],
            )
            .unwrap();
        self
    }

    pub(super) fn gen(self, idx: i64, spec: GenBlobSpec<'_>) -> Self {
        self.gen_blob(idx, encode_gen_blob(spec))
    }

    pub(super) fn gen_blob(self, idx: i64, blob: impl AsRef<[u8]>) -> Self {
        self.0
            .execute(
                "INSERT INTO gen_metadata (idx, data) VALUES (?1, ?2)",
                rusqlite::params![idx, blob.as_ref()],
            )
            .unwrap();
        self
    }

    pub(super) fn cost_turn(self, idx: i64, model: &str, cost: Option<f32>) -> Self {
        self.gen_blob(
            idx,
            build_gen_blob(None, 10, model, "", 100, 0, 50, 0, 1, 100, cost),
        )
    }

    pub(super) fn into_conn(self) -> Connection {
        self.0
    }
}

pub(super) struct SummariesDbBuilder(Connection);

impl SummariesDbBuilder {
    pub(super) fn open(cli_dir: &Path, schema_sql: &str) -> Self {
        fs::create_dir_all(cli_dir).unwrap();
        let conn = Connection::open(cli_dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(schema_sql).unwrap();
        Self(conn)
    }

    pub(super) fn minimal(cli_dir: &Path) -> Self {
        Self::open(
            cli_dir,
            "CREATE TABLE IF NOT EXISTS conversation_summaries (conversation_id TEXT, parent_conversation_id TEXT, nesting_depth INTEGER);",
        )
    }

    pub(super) fn with_parents_table(self) -> Self {
        self.0
            .execute_batch("CREATE TABLE IF NOT EXISTS conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;")
            .unwrap();
        self
    }

    pub(super) fn link(self, child: &str, parent: Option<&str>, depth: i64) -> Self {
        self.0
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3)",
                rusqlite::params![child, parent, depth],
            )
            .unwrap();
        self
    }

    pub(super) fn parent_link(self, child: &str, parent: &str) -> Self {
        self.0
            .execute(
                "INSERT INTO conversation_parents VALUES (?1, ?2)",
                [child, parent],
            )
            .unwrap();
        self
    }

    pub(super) fn exec(self, sql: &str, params: impl rusqlite::Params) -> Self {
        self.0.execute(sql, params).unwrap();
        self
    }
}

pub(super) fn usage_event(
    source: UsageSource,
    local_day: i64,
    model_group: &str,
    pricing_key: &str,
    tokens: (u64, u64, u64, u64, u64),
    perf: (Option<f64>, Option<f64>, Option<f64>),
) -> UsageEvent {
    let (input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, thinking_tokens) =
        tokens;
    let (cost_usd, decode_speed, ttft_secs) = perf;
    UsageEvent {
        source,
        local_day,
        model_group: model_group.to_string(),
        pricing_key: Some(pricing_key.to_string()),
        input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
        thinking_tokens,
        total_tokens: input_tokens + cache_read_tokens + cache_write_tokens + output_tokens,
        cost_usd,
        decode_speed,
        ttft_secs,
    }
}

pub(super) fn sample_dashboard_dataset(has_desktop: bool) -> StatsDataset {
    let (d1, d2) = (day("2026-11-19"), day("2026-11-20"));
    let src2 = if has_desktop {
        UsageSource::Desktop
    } else {
        UsageSource::Cli
    };
    StatsDataset::for_tests(
        d2,
        "2026-11-20",
        "UTC+08:00",
        "2026-11-20",
        Some("2026-11-19".to_string()),
        SqliteStats::default(),
        true,
        has_desktop,
        vec![
            usage_event(
                UsageSource::Cli,
                d1,
                "Gemini 4 Neon",
                "gemini-4-neon",
                (20_000, 80_000, 5_000, 4_000, 2_000),
                (Some(1.50), Some(180.0), Some(1.2)),
            ),
            usage_event(
                src2,
                d2,
                "Gemini 4 Hydrogen",
                "gemini-4-hydrogen",
                (5_000, 45_000, 0, 1_000, 400),
                (Some(0.25), Some(320.0), Some(0.6)),
            ),
        ],
    )
}

pub(super) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

pub(super) fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

pub(super) fn click(column: u16, row: u16) -> MouseEvent {
    mouse(MouseEventKind::Down(MouseButton::Left), column, row)
}

pub(super) fn rclick(column: u16, row: u16) -> MouseEvent {
    mouse(MouseEventKind::Down(MouseButton::Right), column, row)
}

pub(super) fn click_rect(r: Rect) -> MouseEvent {
    click(r.x + u16::from(r.width > 1), r.y)
}

pub(super) fn rclick_rect(r: Rect) -> MouseEvent {
    rclick(r.x + u16::from(r.width > 1), r.y)
}

pub(super) fn hit_rect<A: Copy + PartialEq>(regions: &ClickRegions<A>, target: A) -> Rect {
    regions.find(|c| *c == target).unwrap()
}

pub(super) fn rect_text(buf: &Buffer, r: Rect) -> String {
    (r.x..r.right()).map(|x| buf[(x, r.y)].symbol()).collect()
}

pub(super) fn buf_text(buf: &Buffer) -> String {
    buf.content().iter().map(Cell::symbol).collect()
}

pub(super) fn test_term(w: u16, h: u16) -> Terminal<TestBackend> {
    Terminal::new(TestBackend::new(w, h)).unwrap()
}

pub(super) fn type_str(s: &str, mut send: impl FnMut(KeyEvent)) {
    for ch in s.chars() {
        send(key(KeyCode::Char(ch)));
    }
}
