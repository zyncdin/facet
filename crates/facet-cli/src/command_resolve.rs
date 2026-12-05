use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;

/// How the MCP server command written into harness configs was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandSource {
    Override,
    Path(PathBuf),
    CurrentExe(PathBuf),
}

/// Resolved command string plus provenance and optional PATH warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCommand {
    pub command: String,
    pub source: CommandSource,
    pub warning: Option<String>,
}

/// Searches `path_var` for executable `bin`, honoring `pathext` on Windows.
#[must_use]
pub fn find_on_path(
    bin: &str,
    path_var: Option<OsString>,
    pathext: Option<OsString>,
) -> Option<PathBuf> {
    let path_val = path_var?;
    if path_val.is_empty() || bin.is_empty() {
        return None;
    }

    let extensions: Vec<String> = if cfg!(windows) {
        let raw = pathext
            .and_then(|v| v.into_string().ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ".EXE;.CMD;.BAT;.COM".to_owned());
        raw.split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|ext| {
                if ext.starts_with('.') {
                    ext.to_ascii_lowercase()
                } else {
                    format!(".{}", ext.to_ascii_lowercase())
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    let bin_lower = bin.to_ascii_lowercase();

    for dir in std::env::split_paths(&path_val) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let direct = dir.join(bin);
        if direct.is_file() {
            return Some(direct);
        }
        if cfg!(windows) {
            for ext in &extensions {
                if bin_lower.ends_with(ext) {
                    continue;
                }
                let candidate = dir.join(format!("{bin}{ext}"));
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Resolves the command string to write into MCP client configs.
///
/// 1. Explicit `--command` override is used verbatim.
/// 2. If `facet` is resolvable on `PATH`, writes portable `"facet"` (with a macOS Dock note
///    when resolved from `~/.cargo/bin`).
/// 3. Otherwise falls back to `std::env::current_exe()` without canonicalizing (preserving
///    clean Windows paths without `\\?\`) and emits an actionable warning.
#[must_use]
pub fn resolve_mcp_command(override_cmd: Option<&str>) -> ResolvedCommand {
    if let Some(raw) = override_cmd.map(str::trim).filter(|s| !s.is_empty()) {
        return ResolvedCommand {
            command: raw.to_owned(),
            source: CommandSource::Override,
            warning: None,
        };
    }

    if let Some(found) = find_on_path(
        "facet",
        std::env::var_os("PATH"),
        std::env::var_os("PATHEXT"),
    ) {
        let warning = if cfg!(target_os = "macos") && found.to_string_lossy().contains(".cargo/bin")
        {
            Some(format!(
                "GUI apps launched from the Dock may not inherit ~/.cargo/bin; re-run with `--command \"{}\"` if the server fails to start.",
                found.display()
            ))
        } else {
            None
        };
        return ResolvedCommand {
            command: "facet".to_owned(),
            source: CommandSource::Path(found),
            warning,
        };
    }

    match std::env::current_exe() {
        Ok(exe) => {
            let display = exe.display().to_string();
            ResolvedCommand {
                command: display.clone(),
                source: CommandSource::CurrentExe(exe),
                warning: Some(format!(
                    "`facet` is not on PATH; wrote absolute path {display}. Add facet to PATH for portable configs (see README)"
                )),
            }
        }
        Err(_) => ResolvedCommand {
            command: "facet".to_owned(),
            source: CommandSource::CurrentExe(PathBuf::from("facet")),
            warning: Some(
                "`facet` is not on PATH and current executable path could not be determined; add facet to PATH or pass `--command <path>`."
                    .to_owned(),
            ),
        },
    }
}

/// Verifies that `command --version` spawns and exits cleanly.
#[must_use]
pub fn verify_spawn(command: &str) -> bool {
    Command::new(command)
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

#[cfg(test)]
mod tests {
    use super::{find_on_path, resolve_mcp_command, CommandSource};
    use std::ffi::OsString;

    #[test]
    fn find_on_path_locates_binary_and_returns_none_for_empty_path() {
        assert!(find_on_path("facet", None, None).is_none());
        assert!(find_on_path("facet", Some(OsString::new()), None).is_none());

        let dir = tempfile::tempdir().expect("tempdir");
        let bin_name = if cfg!(windows) { "facet.exe" } else { "facet" };
        let bin_path = dir.path().join(bin_name);
        std::fs::write(&bin_path, b"binary").expect("write mock binary");

        let path_var = std::env::join_paths([dir.path()]).expect("join paths");
        let pathext = Some(OsString::from(".COM;.EXE;.BAT;.CMD"));
        let found = find_on_path("facet", Some(path_var), pathext).expect("should find facet");
        assert_eq!(found, bin_path);
    }

    #[test]
    fn resolve_mcp_command_honors_override() {
        let resolved = resolve_mcp_command(Some("/custom/bin/facet"));
        assert_eq!(resolved.command, "/custom/bin/facet");
        assert_eq!(resolved.source, CommandSource::Override);
        assert!(resolved.warning.is_none());
    }
}
