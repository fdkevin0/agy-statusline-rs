//! Pure AGY `settings.json` statusLine read/write helpers and launcher binary path resolution.

use std::env;
use std::io;
use std::path::{self, Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::agy::model::{
    canonicalize_effort_label, normalize_effort_words, split_sanitized_model_and_effort,
};
use crate::sys::fmt::sanitize_inline_text;
use crate::sys::fs::{atomic_write_preserving_mode, read_bounded_file_to_string};

/// Maximum size accepted when loading AGY `settings.json`.
const MAX_SETTINGS_FILE_BYTES: u64 = 1024 * 1024;

/// Structured Orchestrator role model and optional thinking effort parsed once from `settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RoleSpec {
    /// Sanitized base model display label or slug with any embedded effort suffix stripped.
    pub(crate) model: String,
    /// Optional thinking/reasoning effort tier (from `*Effort` or trailing parenthetical/slug suffix).
    pub(crate) effort: Option<String>,
}

impl RoleSpec {
    pub(crate) fn from_raw(raw_model: Option<&str>, raw_effort: Option<&str>) -> Option<Self> {
        let cleaned_model = sanitize_optional_setting(raw_model)?;
        let explicit_effort =
            sanitize_optional_setting(raw_effort).map(|e| canonicalize_effort_label(&e));
        let (model, embedded_effort) = split_sanitized_model_and_effort(&cleaned_model);
        if model.is_empty() {
            return None;
        }
        let effort = explicit_effort.or(embedded_effort);
        Some(Self { model, effort })
    }
}

/// Custom Orchestrator role configuration persisted in AGY `settings.json` (`>= 1.5.14`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OrchestratorSettings {
    /// Custom planner role spec (omitted when using AGY's default).
    pub(crate) planner: Option<RoleSpec>,
    /// Custom executor role spec (omitted when using AGY's default).
    pub(crate) executor: Option<RoleSpec>,
}

impl OrchestratorSettings {
    /// Returns `true` when both `planner` and `executor` resolve to the same model and
    /// thinking effort (`AGY >= 1.5.17` single-agent direct execution).
    pub(crate) fn is_degenerate_single_agent(&self) -> bool {
        let (Some(planner), Some(executor)) = (&self.planner, &self.executor) else {
            return false;
        };
        !planner.model.is_empty()
            && planner.model.eq_ignore_ascii_case(&executor.model)
            && match (planner.effort.as_deref(), executor.effort.as_deref()) {
                (Some(a), Some(b)) => normalize_effort_words(a) == normalize_effort_words(b),
                (None, None) => true,
                _ => false,
            }
    }
}

fn sanitize_optional_setting(raw: Option<&str>) -> Option<String> {
    raw.map(sanitize_inline_text).filter(|s| !s.is_empty())
}

#[derive(Deserialize)]
struct OrchestratorOnlySettings {
    #[serde(default)]
    orchestrator: Option<Value>,
}

fn extract_orchestrator_value(val: &Value) -> Option<OrchestratorSettings> {
    let obj = val.as_object()?;
    let planner = RoleSpec::from_raw(
        obj.get("planner").and_then(Value::as_str),
        obj.get("plannerEffort").and_then(Value::as_str),
    );
    let executor = RoleSpec::from_raw(
        obj.get("executor").and_then(Value::as_str),
        obj.get("executorEffort").and_then(Value::as_str),
    );
    (planner.is_some() || executor.is_some()).then_some(OrchestratorSettings { planner, executor })
}

pub(crate) fn read_orchestrator_settings(cli_dir: &Path) -> Option<OrchestratorSettings> {
    let content =
        read_bounded_file_to_string(&cli_dir.join("settings.json"), MAX_SETTINGS_FILE_BYTES)
            .ok()?;
    let trimmed_bom = content.strip_prefix('\u{feff}').unwrap_or(&content);
    if trimmed_bom.trim().is_empty() {
        return None;
    }
    let parsed: OrchestratorOnlySettings = serde_json::from_str(trimmed_bom).ok()?;
    parsed
        .orchestrator
        .as_ref()
        .and_then(extract_orchestrator_value)
}

/// Resolves the preferred binary path to register in AGY `settings.json`.
///
/// Preserves the launcher path for explicit invocations and bare names on `PATH`.
pub fn resolve_invoked_binary_path() -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    let (Some(arg0), Ok(target)) = (env::args_os().next(), exe.canonicalize()) else {
        return Ok(exe);
    };
    let arg0 = Path::new(&arg0);
    let matches_target = |candidate: PathBuf| {
        path::absolute(candidate)
            .ok()
            .filter(|abs| abs.canonicalize().is_ok_and(|p| p == target))
    };

    let resolved = if arg0.components().count() > 1 {
        let with_exe =
            (cfg!(windows) && arg0.extension().is_none()).then(|| arg0.with_extension("exe"));
        std::iter::once(arg0.to_owned())
            .chain(with_exe)
            .find_map(matches_target)
    } else {
        which::which_all(arg0)
            .ok()
            .and_then(|mut iter| iter.find_map(matches_target))
    };
    Ok(resolved.unwrap_or(exe))
}

pub(crate) fn set_statusline_fields(
    map: &mut Map<String, Value>,
    command_path: &Path,
    stack_with_default: bool,
) {
    map.insert("type".to_string(), Value::String("command".to_string()));
    map.insert(
        "command".to_string(),
        Value::String(command_path.to_string_lossy().into_owned()),
    );
    map.insert("enabled".to_string(), Value::Bool(true));
    map.insert(
        "stack_with_default".to_string(),
        Value::Bool(stack_with_default),
    );
}

pub(crate) fn read_settings_object(
    settings_path: &Path,
    allow_missing: bool,
) -> io::Result<Map<String, Value>> {
    match read_bounded_file_to_string(settings_path, MAX_SETTINGS_FILE_BYTES) {
        Ok(content) => {
            let trimmed_bom = content.strip_prefix('\u{feff}').unwrap_or(&content);
            if trimmed_bom.trim().is_empty() {
                return Ok(Map::new());
            }
            let parsed: Value = serde_json::from_str(trimmed_bom).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid JSON in {}: {e}", settings_path.display()),
                )
            })?;
            match parsed {
                Value::Object(map) => Ok(map),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} must contain a top-level JSON object",
                        settings_path.display()
                    ),
                )),
            }
        }
        Err(e) if allow_missing && e.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e),
    }
}

fn write_settings_object(settings_path: &Path, root: Map<String, Value>) -> io::Result<()> {
    let mut formatted = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| io::Error::other(format!("failed to serialize settings: {e}")))?;
    formatted.push('\n');
    atomic_write_preserving_mode(settings_path, formatted.as_bytes())
}

/// Updates `settings_path` in-place (preserving existing top-level keys and custom
/// `statusLine` properties such as `padding`) to configure `statusLine` for `command_path`.
pub(crate) fn apply_statusline_config(
    settings_path: &Path,
    command_path: &Path,
    stack_with_default: bool,
) -> io::Result<()> {
    let mut root = read_settings_object(settings_path, true)?;
    let mut sl_map = match root.remove("statusLine") {
        Some(Value::Object(existing)) => existing,
        _ => Map::new(),
    };
    set_statusline_fields(&mut sl_map, command_path, stack_with_default);
    root.insert("statusLine".to_string(), Value::Object(sl_map));

    write_settings_object(settings_path, root)
}

/// Toggles `statusLine.enabled` inside `settings_path` while preserving all other fields.
pub fn set_statusline_enabled(settings_path: &Path, enabled: bool) -> io::Result<()> {
    let mut root = read_settings_object(settings_path, false)?;
    let Some(Value::Object(mut sl_map)) = root.remove("statusLine") else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no statusLine block found in {}", settings_path.display()),
        ));
    };
    sl_map.insert("enabled".to_string(), Value::Bool(enabled));
    root.insert("statusLine".to_string(), Value::Object(sl_map));
    write_settings_object(settings_path, root)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn oversized_settings_file_is_rejected_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let oversized = format!(
            "{}{}",
            " ".repeat(MAX_SETTINGS_FILE_BYTES as usize),
            r#"{"theme":"dark"}"#
        );
        fs::write(&path, &oversized).unwrap();

        assert_eq!(
            read_settings_object(&path, true).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            apply_statusline_config(&path, Path::new("/bin/agy-statusline"), false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), oversized.len() as u64);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_settings_file_reads_and_updates_target_in_place() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir_all(&dotfiles).unwrap();
        let real = dotfiles.join("settings.json");
        fs::write(&real, r#"{"existing":true}"#).unwrap();

        let link = dir.path().join("settings.json");
        symlink(&real, &link).unwrap();

        apply_statusline_config(&link, Path::new("/bin/agy-statusline"), true).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let obj = read_settings_object(&link, false).unwrap();
        assert_eq!(obj.get("existing"), Some(&Value::Bool(true)));
        assert_eq!(
            obj["statusLine"]["command"],
            Value::String("/bin/agy-statusline".to_string())
        );
        assert_eq!(obj["statusLine"]["stack_with_default"], Value::Bool(true));
    }

    #[test]
    fn extract_orchestrator_settings_sanitizes_and_preserves_on_apply() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        fs::write(
            &settings,
            "\u{feff}{\n  \"model\": \"Orchestrator (Neon)\",\n  \"orchestrator\": {\n    \"planner\": \"  Gemini 4 Carbon (High) \",\n    \"executor\": \"\"\n  },\n  \"effortByBase\": {\n    \"gemini-4-carbon\": \"high\"\n  }\n}",
        )
        .unwrap();

        assert_eq!(
            read_orchestrator_settings(dir.path()),
            Some(OrchestratorSettings {
                planner: Some(RoleSpec {
                    model: "Gemini 4 Carbon".to_string(),
                    effort: Some("high".to_string()),
                }),
                executor: None,
            }),
            "parsed structured planner RoleSpec"
        );

        let ansi_sanitized = serde_json::json!({
            "planner": "\x1b[31m  \x1b[0m",
            "executor": "\x1b[32mClaude Sonnet 5.5\t(Medium)\x1b[0m"
        });
        assert_eq!(
            extract_orchestrator_value(&ansi_sanitized),
            Some(OrchestratorSettings {
                planner: None,
                executor: Some(RoleSpec {
                    model: "Claude Sonnet 5.5".to_string(),
                    effort: Some("medium".to_string()),
                }),
            }),
            "ANSI-sanitized executor RoleSpec"
        );

        let empty = serde_json::json!({"planner": " \x1b[31m\x1b[0m ", "executor": ""});
        assert_eq!(extract_orchestrator_value(&empty), None);

        apply_statusline_config(&settings, Path::new("/bin/agy-statusline"), false).unwrap();
        let updated = read_settings_object(&settings, false).unwrap();
        assert_eq!(
            updated["orchestrator"],
            serde_json::json!({
                "planner": "  Gemini 4 Carbon (High) ",
                "executor": ""
            })
        );
        assert_eq!(
            updated["effortByBase"],
            serde_json::json!({"gemini-4-carbon": "high"})
        );
    }

    #[test]
    fn read_orchestrator_settings_projects_minimal_struct_with_bom_and_unrelated_keys() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            "\u{feff}{\"trustedWorkspaces\":[\"/a\",\"/b\"],\"orchestrator\":{\"planner\":\" Gemini 4 Carbon (High) \",\"executor\":123}}",
        )
        .unwrap();

        assert_eq!(
            read_orchestrator_settings(dir.path()),
            Some(OrchestratorSettings {
                planner: Some(RoleSpec {
                    model: "Gemini 4 Carbon".to_string(),
                    effort: Some("high".to_string()),
                }),
                executor: None,
            }),
            "BOM + unrelated keys parsed into RoleSpec"
        );

        fs::write(dir.path().join("settings.json"), r#"{"orchestrator":null}"#).unwrap();
        assert_eq!(
            read_orchestrator_settings(dir.path()),
            None,
            "null orchestrator yields None"
        );
    }

    #[test]
    fn orchestrator_detects_single_agent_degeneration_and_separate_effort_fields() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("settings.json"),
            r#"{"orchestrator":{"planner":"Gemini 4 Carbon","plannerEffort":"xhigh","executor":"Gemini 4 Carbon (Extra High)"}}"#,
        )
        .unwrap();
        let same = read_orchestrator_settings(dir.path()).unwrap();
        assert_eq!(
            same.planner,
            Some(RoleSpec {
                model: "Gemini 4 Carbon".to_string(),
                effort: Some("xhigh".to_string()),
            }),
            "planner parsed with separate plannerEffort"
        );
        assert!(
            same.is_degenerate_single_agent(),
            "xhigh and Extra High match as degenerate single agent"
        );

        fs::write(
            dir.path().join("settings.json"),
            r#"{"orchestrator":{"planner":"Gemini 4 Carbon (High)","executor":"Gemini 4 Carbon (Medium)"}}"#,
        )
        .unwrap();
        let diff_effort = read_orchestrator_settings(dir.path()).unwrap();
        assert!(
            !diff_effort.is_degenerate_single_agent(),
            "different efforts are not degenerate single agent"
        );

        let canonicalized = extract_orchestrator_value(&serde_json::json!({
            "planner": "Gemini 4 Carbon",
            "plannerEffort": "Extra High",
            "executor": "Claude Sonnet 5.5",
            "executorEffort": "Medium"
        }))
        .unwrap();
        assert_eq!(
            canonicalized,
            OrchestratorSettings {
                planner: Some(RoleSpec {
                    model: "Gemini 4 Carbon".to_string(),
                    effort: Some("extra high".to_string()),
                }),
                executor: Some(RoleSpec {
                    model: "Claude Sonnet 5.5".to_string(),
                    effort: Some("medium".to_string()),
                }),
            },
            "explicit *Effort fields canonicalize consistently with parenthetical suffixes"
        );

        let aliases = extract_orchestrator_value(&serde_json::json!({
            "planner": "Gemini 4 Carbon",
            "plannerEffort": "X-High",
            "executor": "DeepSeek R2",
            "executorEffort": "Turbo"
        }))
        .unwrap();
        assert_eq!(
            aliases,
            OrchestratorSettings {
                planner: Some(RoleSpec {
                    model: "Gemini 4 Carbon".to_string(),
                    effort: Some("xhigh".to_string()),
                }),
                executor: Some(RoleSpec {
                    model: "DeepSeek R2".to_string(),
                    effort: Some("Turbo".to_string()),
                }),
            },
            "known aliases canonicalize while novel effort tiers are preserved verbatim"
        );
    }
}
