//! Persisted interactive TUI preference types (`StatsMetric`, table sort orders, `TuiPrefs`).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::layout::impl_cycle_enum;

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

impl_cycle_enum!(StatsMetric, pub ALL => [Total, Cost, InputOutput, Output, Turns]);

impl StatsMetric {
    const fn meta(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Total => ("total", "Total", "Tot"),
            Self::Cost => ("cost", "Cost ($)", "Cost"),
            Self::InputOutput => ("io", "In+Out", "I+O"),
            Self::Output => ("output", "Output", "Out"),
            Self::Turns => ("turns", "Turns", "Trn"),
        }
    }

    /// Canonical CLI/config slug.
    pub const fn as_str(self) -> &'static str {
        self.meta().0
    }

    /// Concise display label shown in pills, table headers, and pane titles.
    pub const fn label(self) -> &'static str {
        self.meta().1
    }

    /// Ultra-short label for narrow terminals.
    pub const fn compact_label(self) -> &'static str {
        self.meta().2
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
        serializer.serialize_str(self.as_str())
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

/// Column metadata shared by [`TableSort`] field enums.
pub trait SortField: Copy + Eq + Default + fmt::Display + FromStr<Err = String> {
    /// Natural initial sort direction when selecting this column.
    fn default_dir(self) -> SortDir;
    /// Column header text shown in the interactive table.
    fn header_label(self) -> &'static str;
}

/// Active sort column and direction for an interactive table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableSort<F> {
    pub field: F,
    pub dir: SortDir,
}

impl<F: SortField> Default for TableSort<F> {
    fn default() -> Self {
        let field = F::default();
        Self {
            field,
            dir: field.default_dir(),
        }
    }
}

impl<F: SortField> TableSort<F> {
    /// Selects `field` with its natural direction, or toggles direction if already active.
    #[must_use]
    pub fn click(self, field: F) -> Self {
        Self {
            field,
            dir: if self.field == field {
                self.dir.toggle()
            } else {
                field.default_dir()
            },
        }
    }

    #[must_use]
    pub fn toggle_dir(self) -> Self {
        Self {
            field: self.field,
            dir: self.dir.toggle(),
        }
    }

    pub fn label(self, ascii: bool) -> String {
        format!("{} {}", self.field.header_label(), self.dir.arrow(ascii))
    }
}

impl<F: fmt::Display> fmt::Display for TableSort<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.field, self.dir)
    }
}

impl<F: SortField> FromStr for TableSort<F> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        let (field_raw, dir_raw) = trimmed
            .split_once(':')
            .map_or((trimmed, None), |(f, d)| (f, Some(d)));
        let field = field_raw.parse::<F>()?;
        let dir = match dir_raw {
            Some(d) => d.parse::<SortDir>()?,
            None => field.default_dir(),
        };
        Ok(Self { field, dir })
    }
}

impl<F: fmt::Display> Serialize for TableSort<F> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de, F: SortField> Deserialize<'de> for TableSort<F> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

macro_rules! define_sort_fields {
    (
        $(#[$doc:meta])*
        pub enum $name:ident ($err_kind:literal) {
            $(
                $(#[$vmeta:meta])*
                $variant:ident => $slug:literal $(| $alias:literal)*, $header:literal, $dir:ident
            ),+ $(,)?
        }
    ) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                $(#[$vmeta])*
                $variant,
            )+
        }

        impl $name {
            /// Natural initial sort direction when switching to this column.
            pub const fn default_dir(self) -> SortDir {
                match self {
                    $(Self::$variant => SortDir::$dir,)+
                }
            }

            /// Canonical config/CLI slug.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $slug,)+
                }
            }

            /// Column header text shown in the table.
            pub const fn header_label(self) -> &'static str {
                match self {
                    $(Self::$variant => $header,)+
                }
            }
        }

        impl SortField for $name {
            fn default_dir(self) -> SortDir {
                self.default_dir()
            }

            fn header_label(self) -> &'static str {
                self.header_label()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                match raw.trim().to_ascii_lowercase().as_str() {
                    $($slug $(| $alias)* => Ok(Self::$variant),)+
                    _ => Err(format!("unknown {} '{raw}'", $err_kind)),
                }
            }
        }
    };
}

define_sort_fields! {
    /// Sortable column in the single-conversation Turns table.
    pub enum TurnSortField ("turn sort field") {
        #[default]
        Turn => "turn" | "index" | "#", "#", Asc,
        Time => "time", "Time", Asc,
        Model => "model", "Model", Asc,
        Context => "ctx" | "context", "Ctx", Desc,
        Input => "input", "Input", Desc,
        Cache => "cache", "Cache", Desc,
        Output => "output" | "out", "Out", Desc,
        CacheHit => "cache_hit" | "hit", "Hit%", Asc,
        Speed => "speed" | "tok/s", "tok/s", Desc,
        Ttft => "ttft", "TTFT", Desc,
        Cost => "cost", "Cost", Desc,
    }
}

/// Active sort column and direction for the single-conversation Turns table (defaults to `# ↑`).
pub type TurnSort = TableSort<TurnSortField>;

define_sort_fields! {
    /// Sortable column in the historical conversations list table.
    pub enum ConversationSortField ("conversation sort field") {
        #[default]
        Modified => "modified" | "time", "Modified", Desc,
        Id => "id", "ID", Asc,
        Title => "title", "Title", Asc,
        Model => "model", "Model", Asc,
        Workspace => "workspace" | "ws", "Workspace", Asc,
        Turns => "turns" | "req", "Turns", Desc,
        Tokens => "tokens" | "tok", "Tokens", Desc,
        CacheHit => "cache_hit" | "hit" | "cache", "Hit%", Desc,
        Cost => "cost" | "usd", "Cost", Desc,
        Duration => "duration" | "dur", "Dur", Desc,
        Subagents => "subagents" | "sub", "Sub", Desc,
        Source => "source" | "src", "Src", Asc,
    }
}

/// Active sort column and direction for the conversations picker (defaults to `Modified ↓`).
pub type ConversationSort = TableSort<ConversationSortField>;

/// Persisted interactive TUI preferences shared across `stats` and `conversations`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TuiPrefs {
    pub metric: StatsMetric,
    pub turn_sort: TurnSort,
    pub conv_sort: ConversationSort,
}
