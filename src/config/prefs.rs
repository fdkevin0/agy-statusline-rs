//! Persisted interactive TUI preference types (`StatsMetric`, table sort orders, `TuiPrefs`).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Active additive aggregation metric for daily usage, heatmap, KPIs, and model rankings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum StatsMetric {
    #[default]
    Total,
    Cost,
    InputOutput,
    Output,
    Turns,
}

impl StatsMetric {
    /// All 5 metrics in canonical shortcut key (`1`–`5`) order.
    pub const ALL: &'static [Self] = &[
        Self::Total,
        Self::Cost,
        Self::InputOutput,
        Self::Output,
        Self::Turns,
    ];

    /// Cycles forward (`dir = 1`) or backward (`dir = -1`) across [`Self::ALL`].
    #[must_use]
    pub fn step(self, dir: isize) -> Self {
        let idx = Self::ALL.iter().position(|&m| m == self).unwrap_or(0) as isize;
        let len = Self::ALL.len() as isize;
        let next = (idx + dir.rem_euclid(len)).rem_euclid(len) as usize;
        Self::ALL[next]
    }

    /// Canonical CLI/config slug.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Cost => "cost",
            Self::InputOutput => "io",
            Self::Output => "output",
            Self::Turns => "turns",
        }
    }

    /// Concise display label shown in pills, table headers, and pane titles.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Total => "Total",
            Self::Cost => "Cost ($)",
            Self::InputOutput => "In+Out",
            Self::Output => "Output",
            Self::Turns => "Turns",
        }
    }

    /// Ultra-short label for narrow terminals.
    pub const fn compact_label(self) -> &'static str {
        match self {
            Self::Total => "Tot",
            Self::Cost => "Cost",
            Self::InputOutput => "I+O",
            Self::Output => "Out",
            Self::Turns => "Trn",
        }
    }
}

impl fmt::Display for StatsMetric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StatsMetric {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "total" | "all" => Ok(Self::Total),
            "cost" | "usd" | "price" => Ok(Self::Cost),
            "io" | "in+out" | "input+output" => Ok(Self::InputOutput),
            "output" | "out" => Ok(Self::Output),
            "turns" | "requests" | "req" => Ok(Self::Turns),
            "" => Err("metric cannot be empty".to_string()),
            _ => Err(format!(
                "unknown metric '{raw}'; expected total, cost, io, output, or turns"
            )),
        }
    }
}

impl Serialize for StatsMetric {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for StatsMetric {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Sort direction for interactive conversation tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SortDir {
    #[default]
    Asc,
    Desc,
}

impl SortDir {
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }

    pub(crate) const fn apply(self, ord: Ordering) -> Ordering {
        match self {
            Self::Asc => ord,
            Self::Desc => ord.reverse(),
        }
    }

    /// Canonical config/CLI slug.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    pub const fn arrow(self, ascii: bool) -> &'static str {
        match (self, ascii) {
            (Self::Asc, false) => "↑",
            (Self::Asc, true) => "^",
            (Self::Desc, false) => "↓",
            (Self::Desc, true) => "v",
        }
    }
}

impl fmt::Display for SortDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SortDir {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "asc" => Ok(Self::Asc),
            "desc" => Ok(Self::Desc),
            _ => Err(format!(
                "unknown sort direction '{raw}'; expected asc or desc"
            )),
        }
    }
}

/// Sortable column in the single-conversation Turns table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TurnSortField {
    #[default]
    Turn,
    Time,
    Model,
    Context,
    Input,
    Cache,
    Output,
    CacheHit,
    Speed,
    Ttft,
    Cost,
}

impl TurnSortField {
    /// Natural initial sort direction when switching to this column.
    pub const fn default_dir(self) -> SortDir {
        match self {
            Self::Turn | Self::Time | Self::Model | Self::CacheHit => SortDir::Asc,
            Self::Context
            | Self::Input
            | Self::Cache
            | Self::Output
            | Self::Speed
            | Self::Ttft
            | Self::Cost => SortDir::Desc,
        }
    }

    /// Canonical config/CLI slug.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Time => "time",
            Self::Model => "model",
            Self::Context => "ctx",
            Self::Input => "input",
            Self::Cache => "cache",
            Self::Output => "output",
            Self::CacheHit => "cache_hit",
            Self::Speed => "speed",
            Self::Ttft => "ttft",
            Self::Cost => "cost",
        }
    }

    /// Column header text shown in the Turns table.
    pub const fn header_label(self) -> &'static str {
        match self {
            Self::Turn => "#",
            Self::Time => "Time",
            Self::Model => "Model",
            Self::Context => "Ctx",
            Self::Input => "Input",
            Self::Cache => "Cache",
            Self::Output => "Out",
            Self::CacheHit => "Hit%",
            Self::Speed => "tok/s",
            Self::Ttft => "TTFT",
            Self::Cost => "Cost",
        }
    }
}

impl fmt::Display for TurnSortField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TurnSortField {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "turn" | "index" | "#" => Ok(Self::Turn),
            "time" => Ok(Self::Time),
            "model" => Ok(Self::Model),
            "ctx" | "context" => Ok(Self::Context),
            "input" => Ok(Self::Input),
            "cache" => Ok(Self::Cache),
            "output" | "out" => Ok(Self::Output),
            "cache_hit" | "hit" => Ok(Self::CacheHit),
            "speed" | "tok/s" => Ok(Self::Speed),
            "ttft" => Ok(Self::Ttft),
            "cost" => Ok(Self::Cost),
            _ => Err(format!("unknown turn sort field '{raw}'")),
        }
    }
}

macro_rules! impl_table_sort {
    ($(#[$doc:meta])* $name:ident, $field_ty:ty, $default_field:expr, $default_dir:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name {
            pub field: $field_ty,
            pub dir: SortDir,
        }

        impl Default for $name {
            fn default() -> Self {
                Self {
                    field: $default_field,
                    dir: $default_dir,
                }
            }
        }

        impl $name {
            /// Selects `field` with its natural direction, or toggles direction if already active.
            #[must_use]
            pub const fn click(self, field: $field_ty) -> Self {
                if self.field as u8 == field as u8 {
                    Self {
                        field,
                        dir: self.dir.toggle(),
                    }
                } else {
                    Self {
                        field,
                        dir: field.default_dir(),
                    }
                }
            }

            #[must_use]
            pub const fn toggle_dir(self) -> Self {
                Self {
                    field: self.field,
                    dir: self.dir.toggle(),
                }
            }

            pub fn label(self, ascii: bool) -> String {
                format!("{} {}", self.field.header_label(), self.dir.arrow(ascii))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}:{}", self.field, self.dir)
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                let trimmed = raw.trim();
                let (field_raw, dir_raw) = match trimmed.split_once(':') {
                    Some((f, d)) => (f, Some(d)),
                    None => (trimmed, None),
                };
                let field = field_raw.parse::<$field_ty>()?;
                let dir = match dir_raw {
                    Some(d) => d.parse::<SortDir>()?,
                    None => field.default_dir(),
                };
                Ok(Self { field, dir })
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.to_string())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)?
                    .parse()
                    .map_err(serde::de::Error::custom)
            }
        }
    };
}

impl_table_sort!(
    /// Active sort column and direction for the single-conversation Turns table (defaults to `# ↑`).
    TurnSort,
    TurnSortField,
    TurnSortField::Turn,
    SortDir::Asc
);

/// Sortable column in the historical conversations list table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ConversationSortField {
    #[default]
    Modified,
    Id,
    Title,
    Model,
    Workspace,
    Turns,
    Tokens,
    CacheHit,
    Cost,
    Duration,
    Subagents,
    Source,
}

impl ConversationSortField {
    pub const fn default_dir(self) -> SortDir {
        match self {
            Self::Modified
            | Self::Turns
            | Self::Tokens
            | Self::CacheHit
            | Self::Cost
            | Self::Duration
            | Self::Subagents => SortDir::Desc,
            Self::Id | Self::Title | Self::Model | Self::Workspace | Self::Source => SortDir::Asc,
        }
    }

    /// Canonical config/CLI slug.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Id => "id",
            Self::Title => "title",
            Self::Model => "model",
            Self::Workspace => "workspace",
            Self::Turns => "turns",
            Self::Tokens => "tokens",
            Self::CacheHit => "cache_hit",
            Self::Cost => "cost",
            Self::Duration => "duration",
            Self::Subagents => "subagents",
            Self::Source => "source",
        }
    }

    pub const fn header_label(self) -> &'static str {
        match self {
            Self::Modified => "Modified",
            Self::Id => "ID",
            Self::Title => "Title",
            Self::Model => "Model",
            Self::Workspace => "Workspace",
            Self::Turns => "Turns",
            Self::Tokens => "Tokens",
            Self::CacheHit => "Hit%",
            Self::Cost => "Cost",
            Self::Duration => "Dur",
            Self::Subagents => "Sub",
            Self::Source => "Src",
        }
    }
}

impl fmt::Display for ConversationSortField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConversationSortField {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "modified" | "time" => Ok(Self::Modified),
            "id" => Ok(Self::Id),
            "title" => Ok(Self::Title),
            "model" => Ok(Self::Model),
            "workspace" | "ws" => Ok(Self::Workspace),
            "turns" | "req" => Ok(Self::Turns),
            "tokens" | "tok" => Ok(Self::Tokens),
            "cache_hit" | "hit" | "cache" => Ok(Self::CacheHit),
            "cost" | "usd" => Ok(Self::Cost),
            "duration" | "dur" => Ok(Self::Duration),
            "subagents" | "sub" => Ok(Self::Subagents),
            "source" | "src" => Ok(Self::Source),
            _ => Err(format!("unknown conversation sort field '{raw}'")),
        }
    }
}

impl_table_sort!(
    /// Active sort column and direction for the conversations picker (defaults to `Modified ↓`).
    ConversationSort,
    ConversationSortField,
    ConversationSortField::Modified,
    SortDir::Desc
);

/// Persisted interactive TUI preferences shared across `stats` and `conversations`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TuiPrefs {
    pub metric: StatsMetric,
    pub turn_sort: TurnSort,
    pub conv_sort: ConversationSort,
}
