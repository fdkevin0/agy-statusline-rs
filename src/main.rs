//! CLI entrypoint for `agy-statusline`.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, CommandFactory, Parser, Subcommand};

use agy_statusline::agy::paths::{
    agy_settings_path, resolve_agy_cli_dir, resolve_agy_daemon_dirs, resolve_agy_roots,
    xdg_cache_dir, xdg_config_dir,
};
use agy_statusline::agy::settings::{resolve_invoked_binary_path, set_statusline_enabled};
use agy_statusline::cli::apply::run_apply_command;
use agy_statusline::cli::config::run_tui_config;
use agy_statusline::cli::doctor::run_doctor;
use agy_statusline::config::layout::{
    load_layout_config, load_saved_stats_tui_prefs, save_layout_config, save_stats_tui_prefs,
    LayoutConfig, Preset,
};
use agy_statusline::stats::{
    run_clean_empty_conversations_command, run_conversation_stats_command,
    run_conversation_stats_tui, run_conversations_command, run_conversations_tui,
    run_pricing_command, run_stats_command, run_stats_tui, CleanEmptyMode, CleanEmptyOptions,
    ConversationsViewOptions, PricingAction, ScanBudget, StatsMetric, StatsOptions, StatsTuiPrefs,
    SyncMode, DEFAULT_CLEAN_EMPTY_MIN_AGE_SECS,
};
use agy_statusline::statusline::{
    process_statusline, PricingSource, QuotaFallbackMode, SessionSource, StatuslineRuntime,
};
use agy_statusline::sys::git::SystemGitProbe;
use agy_statusline::unix_now_secs;

const MAX_STDIN_BYTES: u64 = 1024 * 1024;
const STATUSLINE_COST_SCAN_BUDGET: Duration = Duration::from_millis(120);

#[derive(Debug, Parser)]
#[command(
    name = "agy-statusline",
    version,
    about = "Safe Rust statusline for Antigravity CLI (agy)",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Render with the built-in full preset (overrides saved config)
    #[arg(long, conflicts_with = "preset")]
    full: bool,

    /// Render with a built-in preset (overrides saved config)
    #[arg(long, value_enum, value_name = "NAME")]
    preset: Option<Preset>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum Command {
    /// Configure statusline layout (launches 3-pane interactive TUI when no flag is given)
    Config(ConfigArgs),

    /// Register or disable statusLine in AGY settings.json
    Apply(ApplyArgs),

    /// Check configuration, AGY CLI/hook, local storage, and render a live sample preview
    Doctor,

    /// Show local daily & model token usage, estimated API cost, and speed stats (launches interactive TUI on a TTY)
    Stats {
        /// Inspect a single conversation by UUID or unique prefix
        #[arg(value_name = "CONVERSATION_ID", conflicts_with = "days")]
        conversation: Option<String>,

        /// Show all turns for a single conversation in static output (implies non-interactive)
        #[arg(long, requires = "conversation", conflicts_with_all = ["tui", "json"])]
        all: bool,

        /// Restrict summary and daily usage to the last N days (>= 1)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
        days: Option<u32>,

        /// Primary aggregation metric (total, cost, io, output, turns)
        #[arg(long, value_name = "METRIC", conflicts_with = "json")]
        metric: Option<StatsMetric>,

        #[command(flatten)]
        output: OutputModeArgs,
    },

    /// Browse and search historical conversations, then inspect per-turn stats (launches interactive TUI on a TTY)
    #[command(
        visible_aliases = ["conv", "sessions"],
        args_conflicts_with_subcommands = true
    )]
    Conversations {
        #[command(subcommand)]
        action: Option<ConversationsCommand>,

        /// Optional initial search query (matches title, model, workspace, status, or ID)
        #[arg(value_name = "QUERY")]
        query: Option<String>,

        /// Include descendant subagent conversations
        #[arg(long)]
        subagents: bool,

        /// Restrict to conversations associated with the current directory (or its Git worktrees)
        #[arg(long)]
        cwd: bool,

        /// Group conversations by workspace directory
        #[arg(long)]
        group: bool,

        /// Maximum number of conversations to print in static/JSON output (implies non-interactive)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..), conflicts_with = "tui")]
        limit: Option<u32>,

        #[command(flatten)]
        output: OutputModeArgs,
    },

    /// Show or force-refresh cached models.dev pricing (24h TTL)
    Pricing {
        #[command(subcommand)]
        action: Option<PricingCommand>,
    },

    /// Print version information
    Version,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat clap CLI flag struct resolved immediately into ApplyAction"
)]
struct ApplyArgs {
    /// Skip confirmation prompt
    #[arg(short = 'y', long = "yes")]
    yes: bool,

    /// Stack statusline below AGY's built-in bar
    #[arg(long, conflicts_with = "replace")]
    stack: bool,

    /// Replace AGY's built-in statusline
    #[arg(long, conflicts_with = "stack")]
    replace: bool,

    /// Disable statusLine in settings.json while retaining hook configuration
    #[arg(long, conflicts_with_all = ["yes", "stack", "replace"])]
    disable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyAction {
    Disable,
    Install {
        yes: bool,
        stack_override: Option<bool>,
    },
}

impl ApplyArgs {
    const fn into_action(self) -> ApplyAction {
        if self.disable {
            ApplyAction::Disable
        } else {
            let stack_override = if self.stack {
                Some(true)
            } else if self.replace {
                Some(false)
            } else {
                None
            };
            ApplyAction::Install {
                yes: self.yes,
                stack_override,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Tui,
    Plain,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat clap CLI flag struct resolved immediately into OutputMode"
)]
struct OutputModeArgs {
    /// Force interactive TUI (requires a TTY)
    #[arg(long, conflicts_with_all = ["plain", "json"])]
    tui: bool,

    /// Print static terminal output instead of launching interactive TUI
    #[arg(long, conflicts_with_all = ["tui", "json"])]
    plain: bool,

    /// Output machine-readable JSON
    #[arg(long, conflicts_with_all = ["tui", "plain"])]
    json: bool,

    /// Use pure 7-bit ASCII characters
    #[arg(long)]
    ascii: bool,
}

impl OutputModeArgs {
    fn resolve(self, force_static: bool) -> OutputMode {
        self.resolve_for_tty(
            force_static,
            io::stdin().is_terminal() && io::stdout().is_terminal(),
        )
    }

    const fn resolve_for_tty(self, force_static: bool, is_tty: bool) -> OutputMode {
        if self.json {
            OutputMode::Json
        } else if self.tui {
            OutputMode::Tui
        } else if self.plain || force_static || !is_tty {
            OutputMode::Plain
        } else {
            OutputMode::Tui
        }
    }
}

struct StatsContext {
    roots: Vec<(&'static str, std::path::PathBuf)>,
    daemon_dirs: Vec<std::path::PathBuf>,
    cache_dir: Option<std::path::PathBuf>,
    config_path: Option<std::path::PathBuf>,
    prefs: StatsTuiPrefs,
}

fn resolve_stats_context(metric_override: Option<StatsMetric>) -> io::Result<StatsContext> {
    let roots = resolve_agy_roots();
    if roots.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no AGY data roots found (set HOME, USERPROFILE, ANTIGRAVITY_CLI_HOME, or ANTIGRAVITY_DATA_DIR)",
        ));
    }
    let daemon_dirs = resolve_agy_daemon_dirs();
    let cache_dir = xdg_cache_dir();
    let config_path = xdg_config_dir().ok().map(|d| d.join("config.json"));
    let mut prefs = config_path
        .as_deref()
        .map_or_default(load_saved_stats_tui_prefs);
    if let Some(m) = metric_override {
        prefs.metric = m;
    }
    Ok(StatsContext {
        roots,
        daemon_dirs,
        cache_dir,
        config_path,
        prefs,
    })
}

fn make_prefs_saver(
    config_path: Option<std::path::PathBuf>,
) -> impl FnMut(
    Option<StatsMetric>,
    Option<agy_statusline::stats::TurnSort>,
    Option<agy_statusline::stats::ConversationSort>,
) + 'static {
    move |metric, turn_sort, conv_sort| {
        if let Some(path) = config_path.as_deref() {
            let _ = save_stats_tui_prefs(path, metric, turn_sort, conv_sort);
        }
    }
}

#[derive(Debug, PartialEq, Eq, Args)]
#[group(multiple = false)]
struct ConfigArgs {
    /// Print current XDG layout config
    #[arg(long)]
    show: bool,

    /// Remove XDG layout config (restore defaults)
    #[arg(long)]
    reset: bool,

    /// Apply a built-in preset non-interactively
    #[arg(long, value_enum, value_name = "NAME")]
    preset: Option<Preset>,
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum ConversationsCommand {
    /// Delete empty saved conversations (0 steps and 0 generation turns)
    #[command(visible_alias = "prune")]
    CleanEmpty {
        /// Preview matched empty conversations without modifying disk
        #[arg(long, conflicts_with = "yes")]
        dry_run: bool,

        /// Skip confirmation prompt
        #[arg(short = 'y', long = "yes", conflicts_with = "dry_run")]
        yes: bool,

        /// Minimum age in seconds before an empty conversation is eligible for deletion
        #[arg(long, value_name = "SECS", default_value_t = DEFAULT_CLEAN_EMPTY_MIN_AGE_SECS)]
        min_age: u64,

        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Subcommand)]
enum PricingCommand {
    /// Show current pricing cache status (default)
    Status,

    /// Force-refresh cached models.dev pricing
    Sync {
        /// Only refresh if the cache is missing or past its 24h TTL
        #[arg(long)]
        if_stale: bool,
    },
}

fn run_subcommand(command: Command, no_color: bool) -> io::Result<()> {
    match command {
        Command::Apply(args) => {
            let settings_path = agy_settings_path()?;
            match args.into_action() {
                ApplyAction::Disable => {
                    set_statusline_enabled(&settings_path, false)?;
                    println!("Disabled statusLine in {}", settings_path.display());
                    Ok(())
                }
                ApplyAction::Install {
                    yes,
                    stack_override,
                } => {
                    let stack_with_default = stack_override.unwrap_or_else(|| {
                        xdg_config_dir().is_ok_and(|d| {
                            load_layout_config(&d.join("config.json")).stack_with_default
                        })
                    });
                    let command_path = resolve_invoked_binary_path()?;
                    let mut stdin = io::stdin().lock();
                    let mut stdout = io::stdout().lock();
                    run_apply_command(
                        yes,
                        stack_with_default,
                        &settings_path,
                        &command_path,
                        &mut stdin,
                        &mut stdout,
                    )
                }
            }
        }
        Command::Doctor => {
            let config_path = xdg_config_dir()?.join("config.json");
            let settings_path = agy_settings_path()?;
            let cache_dir = xdg_cache_dir();
            let path_env = env::var_os("PATH");
            let mut stdout = io::stdout().lock();
            run_doctor(
                &config_path,
                &settings_path,
                cache_dir.as_deref(),
                path_env.as_deref(),
                no_color,
                &mut stdout,
            )
        }
        Command::Stats {
            conversation,
            all,
            days,
            metric,
            output,
        } => {
            let ctx = resolve_stats_context(metric)?;
            let opts = StatsOptions {
                cache_dir: ctx.cache_dir.as_deref(),
                daemon_dirs: &ctx.daemon_dirs,
                days,
                metric: ctx.prefs.metric,
                no_color,
                ascii: output.ascii,
                now_unix_secs: unix_now_secs(),
            };
            if let Some(conv_id) = conversation.as_deref() {
                return match output.resolve(all) {
                    OutputMode::Tui => run_conversation_stats_tui(
                        &ctx.roots,
                        conv_id,
                        &opts,
                        ctx.prefs,
                        make_prefs_saver(ctx.config_path),
                    )
                    .map(|_| ()),
                    mode @ (OutputMode::Plain | OutputMode::Json) => {
                        let mut stdout = io::stdout().lock();
                        run_conversation_stats_command(
                            &ctx.roots,
                            conv_id,
                            all,
                            &opts,
                            mode == OutputMode::Json,
                            &mut stdout,
                        )
                    }
                };
            }
            match output.resolve(false) {
                OutputMode::Tui => run_stats_tui(
                    ctx.roots,
                    &opts,
                    ctx.prefs,
                    make_prefs_saver(ctx.config_path),
                )
                .map(|_| ()),
                mode @ (OutputMode::Plain | OutputMode::Json) => {
                    let mut stdout = io::stdout().lock();
                    run_stats_command(&ctx.roots, &opts, mode == OutputMode::Json, &mut stdout)
                }
            }
        }
        Command::Conversations {
            action:
                Some(ConversationsCommand::CleanEmpty {
                    dry_run,
                    yes,
                    min_age,
                    json,
                }),
            ..
        } => {
            let mode = if dry_run {
                CleanEmptyMode::DryRun
            } else if yes {
                CleanEmptyMode::Yes
            } else if json || !io::stdin().is_terminal() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing to delete without confirmation on non-interactive stdin or --json (pass --yes or --dry-run)",
                ));
            } else {
                CleanEmptyMode::Interactive
            };
            let roots = resolve_agy_roots();
            let cache_dir = xdg_cache_dir();
            let mut stdin = io::stdin().lock();
            let mut stdout = io::stdout().lock();
            run_clean_empty_conversations_command(
                &roots,
                cache_dir.as_deref(),
                unix_now_secs(),
                CleanEmptyOptions {
                    mode,
                    min_age_secs: min_age,
                    json,
                },
                &mut stdin,
                &mut stdout,
            )
        }
        Command::Conversations {
            action: None,
            query,
            subagents,
            cwd,
            group,
            limit,
            output,
        } => {
            let ctx = resolve_stats_context(None)?;
            let current_dir = if cwd {
                Some(env::current_dir()?)
            } else {
                env::current_dir().ok()
            };
            let opts = StatsOptions {
                cache_dir: ctx.cache_dir.as_deref(),
                daemon_dirs: &ctx.daemon_dirs,
                days: None,
                metric: ctx.prefs.metric,
                no_color,
                ascii: output.ascii,
                now_unix_secs: unix_now_secs(),
            };
            let view = ConversationsViewOptions {
                query: query.as_deref(),
                show_subagents: subagents,
                current_dir: current_dir.as_deref(),
                cwd_only: cwd,
                group_by_workspace: group,
                limit: limit.map(|n| n as usize),
            };
            match output.resolve(limit.is_some()) {
                OutputMode::Tui => run_conversations_tui(
                    &ctx.roots,
                    &view,
                    &opts,
                    ctx.prefs,
                    make_prefs_saver(ctx.config_path),
                )
                .map(|_| ()),
                mode @ (OutputMode::Plain | OutputMode::Json) => {
                    let mut stdout = io::stdout().lock();
                    run_conversations_command(
                        &ctx.roots,
                        &view,
                        &opts,
                        mode == OutputMode::Json,
                        &mut stdout,
                    )
                }
            }
        }
        Command::Config(args) => {
            let config_path = xdg_config_dir()?.join("config.json");
            if args.show {
                let cfg = load_layout_config(&config_path);
                let json = serde_json::to_string_pretty(&cfg).map_err(io::Error::other)?;
                println!("{json}");
                return Ok(());
            }
            if args.reset {
                match fs::remove_file(&config_path) {
                    Ok(()) => println!("Removed {}", config_path.display()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        println!("No config file at {}", config_path.display());
                    }
                    Err(e) => return Err(e),
                }
                return Ok(());
            }
            if let Some(preset) = args.preset {
                let layout = load_layout_config(&config_path).with_preset_preserving_prefs(preset);
                save_layout_config(&config_path, &layout)?;
                println!(
                    "Applied preset '{}' to {}",
                    preset.name(),
                    config_path.display()
                );
                return Ok(());
            }
            run_tui_config(&config_path)
        }
        Command::Pricing { action } => {
            let cache_dir = xdg_cache_dir().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "unable to resolve pricing cache directory",
                )
            })?;
            let pricing_action = match action {
                None | Some(PricingCommand::Status) => PricingAction::Status,
                Some(PricingCommand::Sync { if_stale: true }) => PricingAction::SyncIfStale,
                Some(PricingCommand::Sync { if_stale: false }) => PricingAction::Sync,
            };
            let mut stdout = io::stdout().lock();
            run_pricing_command(&cache_dir, pricing_action, &mut stdout)
        }
        Command::Version => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

/// Renders the stdin statusline while absorbing transient I/O errors and always returning
/// `ExitCode::SUCCESS` (`0`) so `agy`'s 30-failure circuit breaker is never tripped.
fn run_statusline_guarded<W: Write>(
    input: &str,
    runtime: &StatuslineRuntime<'_>,
    cfg: &LayoutConfig,
    out: &mut W,
) -> ExitCode {
    let _ = process_statusline(input, runtime, cfg, out);
    let _ = out.flush();
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let no_color = env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());

    if let Some(command) = cli.command {
        return match run_subcommand(command, no_color) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    let preset_override: Option<LayoutConfig> = if cli.full {
        Some(LayoutConfig::preset_full())
    } else {
        cli.preset.map(Preset::to_layout)
    };

    if preset_override.is_none() && io::stdin().is_terminal() {
        let _ = Cli::command().print_help();
        return ExitCode::SUCCESS;
    }

    let mut cfg = match preset_override {
        Some(c) => c,
        None => xdg_config_dir().map_or_default(|d| load_layout_config(&d.join("config.json"))),
    };
    cfg.no_color = no_color;

    let mut input = String::new();
    let _ = io::stdin().take(MAX_STDIN_BYTES).read_to_string(&mut input);
    let cache_dir = xdg_cache_dir();
    let git_probe = SystemGitProbe {
        cache_dir: cache_dir.clone(),
    };
    let agy_cli_dir = resolve_agy_cli_dir();
    let auto_compact_override = env::var("AGY_CLI_AUTO_COMPACT_OVERRIDE").ok();
    let gemini_api_key_set =
        env::var_os("GEMINI_API_KEY").is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let runtime = StatuslineRuntime {
        session: agy_cli_dir
            .as_deref()
            .map_or(SessionSource::None, SessionSource::LocalDir),
        git_probe: &git_probe,
        cache_dir: cache_dir.as_deref(),
        pricing: PricingSource::Effective(SyncMode::SpawnIfStale),
        now_unix_secs: unix_now_secs(),
        cost_scan_budget: ScanBudget::Deadline(Instant::now() + STATUSLINE_COST_SCAN_BUDGET),
        auto_compact_override: auto_compact_override.as_deref(),
        quota_fallback: if gemini_api_key_set {
            QuotaFallbackMode::SuppressApiKeySession
        } else {
            QuotaFallbackMode::AllowCached
        },
    };
    let mut stdout = io::stdout().lock();
    run_statusline_guarded(&input, &runtime, &cfg, &mut stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_presets_subcommands_and_rejects_invalid_combinations() {
        let top_eq = Cli::try_parse_from(["agy-statusline", "--preset=minimal"]).unwrap();
        assert_eq!(top_eq.preset, Some(Preset::Minimal));
        assert!(!top_eq.full);
        assert!(top_eq.command.is_none());

        let cfg_eq =
            Cli::try_parse_from(["agy-statusline", "config", "--preset=powerline"]).unwrap();
        assert!(matches!(
            cfg_eq.command,
            Some(Command::Config(ConfigArgs {
                show: false,
                reset: false,
                preset: Some(Preset::Powerline),
            }))
        ));

        let pricing_default = Cli::try_parse_from(["agy-statusline", "pricing"]).unwrap();
        assert!(matches!(
            pricing_default.command,
            Some(Command::Pricing { action: None })
        ));

        let pricing_sync =
            Cli::try_parse_from(["agy-statusline", "pricing", "sync", "--if-stale"]).unwrap();
        assert!(matches!(
            pricing_sync.command,
            Some(Command::Pricing {
                action: Some(PricingCommand::Sync { if_stale: true }),
            })
        ));

        assert!(Cli::try_parse_from(["agy-statusline", "--full", "--preset", "minimal"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "--full", "doctor"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "--preset=minimal", "extra"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "config", "--show", "--reset"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "config", "--show", "extra"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "apply", "--stack", "--replace"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "apply", "--disable", "--yes"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "apply", "--disable", "--stack"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "apply", "--disable", "--replace"]).is_err()
        );
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--days", "0"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--tui", "--plain"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--tui", "--json"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--plain", "--json"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "stats", "--metric", "cost", "--json"]).is_err()
        );
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--metric", "bogus"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "stats", "8d0371e1", "--days", "7"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["agy-statusline", "stats", "8d0371e1", "--all", "--tui"]).is_err()
        );
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "8d0371e1", "extra"]).is_err());
        assert!(Cli::try_parse_from(["agy-statusline", "stats", "--all"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "stats", "8d0371e1", "--all", "--json"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["agy-statusline", "conversations", "--limit", "0"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "conversations", "--limit", "5", "--tui"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["agy-statusline", "conversations", "--tui", "--plain"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["agy-statusline", "conversations", "--plain", "--json"]).is_err()
        );
        let conv_alias = Cli::try_parse_from([
            "agy-statusline",
            "conv",
            "cache",
            "--subagents",
            "--cwd",
            "--group",
            "--limit",
            "10",
        ])
        .unwrap();
        assert_eq!(
            conv_alias.command,
            Some(Command::Conversations {
                action: None,
                query: Some("cache".to_string()),
                subagents: true,
                cwd: true,
                group: true,
                limit: Some(10),
                output: OutputModeArgs {
                    tui: false,
                    plain: false,
                    json: false,
                    ascii: false,
                },
            })
        );
        let sessions_alias = Cli::try_parse_from(["agy-statusline", "sessions", "--json"]).unwrap();
        assert_eq!(
            sessions_alias.command,
            Some(Command::Conversations {
                action: None,
                query: None,
                subagents: false,
                cwd: false,
                group: false,
                limit: None,
                output: OutputModeArgs {
                    tui: false,
                    plain: false,
                    json: true,
                    ascii: false,
                },
            })
        );
        let clean_empty = Cli::try_parse_from([
            "agy-statusline",
            "conv",
            "clean-empty",
            "--dry-run",
            "--min-age",
            "0",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            clean_empty.command,
            Some(Command::Conversations {
                action: Some(ConversationsCommand::CleanEmpty {
                    dry_run: true,
                    yes: false,
                    min_age: 0,
                    json: true,
                }),
                query: None,
                subagents: false,
                cwd: false,
                group: false,
                limit: None,
                output: OutputModeArgs {
                    tui: false,
                    plain: false,
                    json: false,
                    ascii: false,
                },
            })
        );
        let stats_conv_tui =
            Cli::try_parse_from(["agy-statusline", "stats", "8d0371e1", "--tui"]).unwrap();
        assert_eq!(
            stats_conv_tui.command,
            Some(Command::Stats {
                conversation: Some("8d0371e1".to_string()),
                all: false,
                days: None,
                metric: None,
                output: OutputModeArgs {
                    tui: true,
                    plain: false,
                    json: false,
                    ascii: false,
                },
            })
        );
        let stats_conv = Cli::try_parse_from([
            "agy-statusline",
            "stats",
            "8d0371e1-5a05-423b-a8bc-ed75995f9a8b",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            stats_conv.command,
            Some(Command::Stats {
                conversation: Some("8d0371e1-5a05-423b-a8bc-ed75995f9a8b".to_string()),
                all: false,
                days: None,
                metric: None,
                output: OutputModeArgs {
                    tui: false,
                    plain: false,
                    json: true,
                    ascii: false,
                },
            })
        );
        let stats_conv_prefix =
            Cli::try_parse_from(["agy-statusline", "stats", "--plain", "--all", "8d0371e1"])
                .unwrap();
        assert_eq!(
            stats_conv_prefix.command,
            Some(Command::Stats {
                conversation: Some("8d0371e1".to_string()),
                all: true,
                days: None,
                metric: None,
                output: OutputModeArgs {
                    tui: false,
                    plain: true,
                    json: false,
                    ascii: false,
                },
            })
        );
        let stats_custom = Cli::try_parse_from([
            "agy-statusline",
            "stats",
            "--days",
            "14",
            "--metric",
            "input+output",
            "--plain",
        ])
        .unwrap();
        assert!(matches!(
            stats_custom.command,
            Some(Command::Stats {
                conversation: None,
                all: false,
                days: Some(14),
                metric: Some(StatsMetric::InputOutput),
                output: OutputModeArgs {
                    tui: false,
                    plain: true,
                    json: false,
                    ascii: false,
                },
            })
        ));
        assert!(Cli::try_parse_from(["agy-statusline", "pricing", "--if-stale"]).is_err());
        assert!(
            Cli::try_parse_from(["agy-statusline", "pricing", "status", "--if-stale"]).is_err()
        );
    }

    struct FailingWriter;
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated broken pipe",
            ))
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "simulated flush failure",
            ))
        }
    }

    struct NoopGit;
    impl agy_statusline::sys::git::GitProbe for NoopGit {
        fn probe(
            &self,
            _dir: &std::path::Path,
            _include_diff: bool,
        ) -> agy_statusline::sys::git::GitInfo {
            agy_statusline::sys::git::GitInfo::default()
        }
    }

    struct NoopSpeed;
    impl agy_statusline::agy::db::SpeedReader for NoopSpeed {
        fn session_metadata(&self, _id: &str) -> agy_statusline::agy::db::SessionMetadata {
            agy_statusline::agy::db::SessionMetadata::default()
        }
    }

    #[test]
    fn statusline_exit_guard_absorbs_write_errors_and_returns_success() {
        let reader = NoopSpeed;
        let git = NoopGit;
        let runtime = StatuslineRuntime::minimal(&reader, &git);
        let cfg = LayoutConfig::preset_minimal();
        let mut failing_out = FailingWriter;
        let code = run_statusline_guarded(
            r#"{"agent_state":"idle"}"#,
            &runtime,
            &cfg,
            &mut failing_out,
        );
        assert_eq!(code, ExitCode::SUCCESS, "statusline exits 0 on write error");
    }

    #[test]
    fn cli_output_mode_and_apply_action_resolve_flags_at_boundary() {
        let default_out = OutputModeArgs {
            tui: false,
            plain: false,
            json: false,
            ascii: false,
        };
        assert_eq!(
            default_out.resolve_for_tty(false, true),
            OutputMode::Tui,
            "TTY without flags launches TUI"
        );
        assert_eq!(
            default_out.resolve_for_tty(false, false),
            OutputMode::Plain,
            "non-TTY without flags uses plain output"
        );
        assert_eq!(
            default_out.resolve_for_tty(true, true),
            OutputMode::Plain,
            "static override (--all/--limit) forces plain output on TTY"
        );
        assert_eq!(
            OutputModeArgs {
                tui: true,
                ..default_out
            }
            .resolve_for_tty(false, false),
            OutputMode::Tui,
            "--tui requests TUI even without TTY"
        );
        assert_eq!(
            OutputModeArgs {
                json: true,
                ..default_out
            }
            .resolve_for_tty(true, true),
            OutputMode::Json,
            "--json always resolves to Json"
        );

        assert_eq!(
            ApplyArgs {
                yes: false,
                stack: false,
                replace: false,
                disable: true,
            }
            .into_action(),
            ApplyAction::Disable,
            "--disable resolves to Disable"
        );
        assert_eq!(
            ApplyArgs {
                yes: true,
                stack: true,
                replace: false,
                disable: false,
            }
            .into_action(),
            ApplyAction::Install {
                yes: true,
                stack_override: Some(true),
            },
            "--stack resolves to Some(true)"
        );
        assert_eq!(
            ApplyArgs {
                yes: false,
                stack: false,
                replace: true,
                disable: false,
            }
            .into_action(),
            ApplyAction::Install {
                yes: false,
                stack_override: Some(false),
            },
            "--replace resolves to Some(false)"
        );
        assert_eq!(
            ApplyArgs {
                yes: false,
                stack: false,
                replace: false,
                disable: false,
            }
            .into_action(),
            ApplyAction::Install {
                yes: false,
                stack_override: None,
            },
            "default apply leaves stack_override as None"
        );
    }
}
