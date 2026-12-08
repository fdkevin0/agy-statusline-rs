//! Interactive `apply` CLI command delegating pure `settings.json` I/O to [`crate::agy::settings`].

use std::io::{self, BufRead, Write};
use std::path::Path;

use serde_json::{Map, Value};

use crate::agy::settings::{apply_statusline_config, set_statusline_fields};

/// Runs the `apply` CLI subcommand, prompting unless `assume_yes` is `true`.
pub fn run_apply_command<R: BufRead, W: Write>(
    assume_yes: bool,
    stack_with_default: bool,
    settings_path: &Path,
    command_path: &Path,
    stdin: &mut R,
    out: &mut W,
) -> io::Result<()> {
    if !assume_yes {
        let mut preview_map = Map::new();
        set_statusline_fields(&mut preview_map, command_path, stack_with_default);
        let preview =
            serde_json::to_string_pretty(&Value::Object(preview_map)).map_err(io::Error::other)?;
        writeln!(out, "Target: {}", settings_path.display())?;
        writeln!(out, "\"statusLine\": {preview}")?;
        write!(out, "Apply this configuration? [y/N] ")?;
        out.flush()?;

        let mut answer = String::new();
        stdin.read_line(&mut answer)?;
        let trimmed = answer.trim();
        if !trimmed.eq_ignore_ascii_case("y") && !trimmed.eq_ignore_ascii_case("yes") {
            writeln!(out, "Aborted.")?;
            return Ok(());
        }
    }

    apply_statusline_config(settings_path, command_path, stack_with_default)?;
    writeln!(
        out,
        "Configured statusLine (stack_with_default={stack_with_default}) in {} -> {}",
        settings_path.display(),
        command_path.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;

    use super::*;
    use crate::agy::paths::settings_path_for_home;
    use crate::agy::settings::set_statusline_enabled;

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    fn apply_and_read(yes: bool, stack: bool, settings: &Path, cmd: &str, input: &[u8]) -> Value {
        let mut out = Vec::new();
        run_apply_command(
            yes,
            stack,
            settings,
            &PathBuf::from(cmd),
            &mut Cursor::new(input),
            &mut out,
        )
        .unwrap();
        read_json(settings)
    }

    #[test]
    fn creates_new_settings_with_yes() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_path_for_home(home.path());
        let written = apply_and_read(true, false, &settings, "/usr/local/bin/agy-statusline", b"");
        let sl = &written["statusLine"];
        assert_eq!(sl["type"], "command");
        assert_eq!(sl["command"], "/usr/local/bin/agy-statusline");
        assert_eq!(sl["enabled"], true);
        assert_eq!(sl["stack_with_default"], false);
    }

    #[test]
    fn preserves_existing_keys_padding_and_supports_disable() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_path_for_home(home.path());
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"theme": "dark", "statusLine": {"padding": 1, "custom": "keep"}}"#,
        )
        .unwrap();

        let abort = apply_and_read(false, true, &settings, "/opt/agy-statusline", b"n\n");
        assert_eq!(abort["statusLine"]["padding"], 1);
        assert!(abort["statusLine"].get("command").is_none());

        let yes = apply_and_read(false, true, &settings, "/opt/agy-statusline", b"yes\n");
        assert_eq!(yes["theme"], "dark");
        assert_eq!(yes["statusLine"]["padding"], 1);
        assert_eq!(yes["statusLine"]["custom"], "keep");
        assert_eq!(yes["statusLine"]["command"], "/opt/agy-statusline");
        assert_eq!(yes["statusLine"]["enabled"], true);
        assert_eq!(yes["statusLine"]["stack_with_default"], true);

        set_statusline_enabled(&settings, false).unwrap();
        let disabled = read_json(&settings);
        assert_eq!(disabled["statusLine"]["enabled"], false);
        assert_eq!(disabled["statusLine"]["padding"], 1);
        assert_eq!(disabled["statusLine"]["command"], "/opt/agy-statusline");
    }

    #[test]
    fn rejects_invalid_existing_json() {
        let home = tempfile::tempdir().unwrap();
        let settings = settings_path_for_home(home.path());
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(&settings, "{not json").unwrap();

        let err = apply_statusline_config(&settings, Path::new("/bin/agy-statusline"), false)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
