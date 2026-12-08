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
        let sanitize = |v: Option<&str>| v.map(sanitize_inline_text).filter(|s| !s.is_empty());
        let cleaned = sanitize(raw_model)?;
        let explicit = sanitize(raw_effort).map(|e| canonicalize_effort_label(&e));
        let (model, embedded) = split_sanitized_model_and_effort(&cleaned);
        (!model.is_empty()).then(|| Self {
            model,
            effort: explicit.or(embedded),
        })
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
        let (Some(p), Some(e)) = (&self.planner, &self.executor) else {
            return false;
        };
        !p.model.is_empty()
            && p.model.eq_ignore_ascii_case(&e.model)
            && match (p.effort.as_deref(), e.effort.as_deref()) {
                (Some(a), Some(b)) => normalize_effort_words(a) == normalize_effort_words(b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Deserialize)]
struct OrchestratorOnlySettings {
    #[serde(default)]
    orchestrator: Option<Value>,
}

fn extract_orchestrator_value(val: &Value) -> Option<OrchestratorSettings> {
    let obj = val.as_object()?;
    let str_key = |k| obj.get(k).and_then(Value::as_str);
    let planner = RoleSpec::from_raw(str_key("planner"), str_key("plannerEffort"));
    let executor = RoleSpec::from_raw(str_key("executor"), str_key("executorEffort"));
    (planner.is_some() || executor.is_some()).then_some(OrchestratorSettings { planner, executor })
}

fn read_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let content = read_bounded_file_to_string(path, MAX_SETTINGS_FILE_BYTES)?;
    let trimmed = content.strip_prefix('\u{feff}').unwrap_or(&content);
    if trimmed.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(trimmed).map(Some).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid JSON in {}: {e}", path.display()),
        )
    })
}

pub(crate) fn read_orchestrator_settings(cli_dir: &Path) -> Option<OrchestratorSettings> {
    read_json_file::<OrchestratorOnlySettings>(&cli_dir.join("settings.json"))
        .ok()
        .flatten()?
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
    map.extend([
        ("type".into(), Value::String("command".into())),
        (
            "command".into(),
            Value::String(command_path.to_string_lossy().into_owned()),
        ),
        ("enabled".into(), Value::Bool(true)),
        ("stack_with_default".into(), Value::Bool(stack_with_default)),
    ]);
}

pub(crate) fn read_settings_object(
    settings_path: &Path,
    allow_missing: bool,
) -> io::Result<Map<String, Value>> {
    match read_json_file::<Value>(settings_path) {
        Ok(None) => Ok(Map::new()),
        Ok(Some(Value::Object(map))) => Ok(map),
        Ok(Some(_)) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} must contain a top-level JSON object",
                settings_path.display()
            ),
        )),
        Err(e) if allow_missing && e.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e),
    }
}

fn update_statusline(
    settings_path: &Path,
    allow_missing: bool,
    mutate: impl FnOnce(&mut Map<String, Value>),
) -> io::Result<()> {
    let mut root = read_settings_object(settings_path, allow_missing)?;
    let mut sl_map = match root.remove("statusLine") {
        Some(Value::Object(existing)) => existing,
        _ if allow_missing => Map::new(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no statusLine block found in {}", settings_path.display()),
            ));
        }
    };
    mutate(&mut sl_map);
    root.insert("statusLine".into(), Value::Object(sl_map));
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
    update_statusline(settings_path, true, |sl| {
        set_statusline_fields(sl, command_path, stack_with_default);
    })
}

/// Toggles `statusLine.enabled` inside `settings_path` while preserving all other fields.
pub fn set_statusline_enabled(settings_path: &Path, enabled: bool) -> io::Result<()> {
    update_statusline(settings_path, false, |sl| {
        sl.insert("enabled".into(), Value::Bool(enabled));
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn role(model: &str, effort: Option<&str>) -> RoleSpec {
        RoleSpec {
            model: model.to_string(),
            effort: effort.map(str::to_string),
        }
    }

    fn orch(planner: Option<RoleSpec>, executor: Option<RoleSpec>) -> OrchestratorSettings {
        OrchestratorSettings { planner, executor }
    }

    fn write_settings(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("settings.json");
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn oversized_settings_file_is_rejected_without_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let oversized = format!(
            "{}{}",
            " ".repeat(MAX_SETTINGS_FILE_BYTES as usize),
            r#"{"theme":"dark"}"#
        );
        let path = write_settings(dir.path(), &oversized);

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
        let real = write_settings(&dotfiles, r#"{"existing":true}"#);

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
        let settings = write_settings(
            dir.path(),
            "\u{feff}{\n  \"model\": \"Orchestrator (Neon)\",\n  \"orchestrator\": {\n    \"planner\": \"  Gemini 4 Carbon (High) \",\n    \"executor\": \"\"\n  },\n  \"effortByBase\": {\n    \"gemini-4-carbon\": \"high\"\n  }\n}",
        );

        assert_eq!(
            read_orchestrator_settings(dir.path()),
            Some(orch(Some(role("Gemini 4 Carbon", Some("high"))), None)),
            "parsed structured planner RoleSpec"
        );

        let ansi_sanitized = serde_json::json!({
            "planner": "\x1b[31m  \x1b[0m",
            "executor": "\x1b[32mClaude Sonnet 5.5\t(Medium)\x1b[0m"
        });
        assert_eq!(
            extract_orchestrator_value(&ansi_sanitized),
            Some(orch(None, Some(role("Claude Sonnet 5.5", Some("medium"))))),
            "ANSI-sanitized executor RoleSpec"
        );

        let empty = serde_json::json!({"planner": " \x1b[31m\x1b[0m ", "executor": ""});
        assert_eq!(extract_orchestrator_value(&empty), None);

        apply_statusline_config(&settings, Path::new("/bin/agy-statusline"), false).unwrap();
        let updated = read_settings_object(&settings, false).unwrap();
        assert_eq!(
            updated["orchestrator"],
            serde_json::json!({ "planner": "  Gemini 4 Carbon (High) ", "executor": "" })
        );
        assert_eq!(
            updated["effortByBase"],
            serde_json::json!({"gemini-4-carbon": "high"})
        );
    }

    #[test]
    fn read_orchestrator_settings_projects_minimal_struct_with_bom_and_unrelated_keys() {
        let dir = tempfile::tempdir().unwrap();
        write_settings(
            dir.path(),
            "\u{feff}{\"trustedWorkspaces\":[\"/a\",\"/b\"],\"orchestrator\":{\"planner\":\" Gemini 4 Carbon (High) \",\"executor\":123}}",
        );

        assert_eq!(
            read_orchestrator_settings(dir.path()),
            Some(orch(Some(role("Gemini 4 Carbon", Some("high"))), None)),
            "BOM + unrelated keys parsed into RoleSpec"
        );

        write_settings(dir.path(), r#"{"orchestrator":null}"#);
        assert_eq!(
            read_orchestrator_settings(dir.path()),
            None,
            "null orchestrator yields None"
        );
    }

    #[test]
    fn orchestrator_detects_single_agent_degeneration_and_separate_effort_fields() {
        let dir = tempfile::tempdir().unwrap();
        write_settings(
            dir.path(),
            r#"{"orchestrator":{"planner":"Gemini 4 Carbon","plannerEffort":"xhigh","executor":"Gemini 4 Carbon (Extra High)"}}"#,
        );
        let same = read_orchestrator_settings(dir.path()).unwrap();
        assert_eq!(
            same.planner,
            Some(role("Gemini 4 Carbon", Some("xhigh"))),
            "planner parsed with separate plannerEffort"
        );
        assert!(
            same.is_degenerate_single_agent(),
            "xhigh and Extra High match as degenerate single agent"
        );

        write_settings(
            dir.path(),
            r#"{"orchestrator":{"planner":"Gemini 4 Carbon (High)","executor":"Gemini 4 Carbon (Medium)"}}"#,
        );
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
            orch(
                Some(role("Gemini 4 Carbon", Some("extra high"))),
                Some(role("Claude Sonnet 5.5", Some("medium"))),
            ),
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
            orch(
                Some(role("Gemini 4 Carbon", Some("xhigh"))),
                Some(role("DeepSeek R2", Some("Turbo"))),
            ),
            "known aliases canonicalize while novel effort tiers are preserved verbatim"
        );
    }
}
