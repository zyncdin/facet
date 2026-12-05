use crate::agent_rules::{
    remove_gitignore_block, remove_rules_file, upsert_gitignore, upsert_rules_file,
    GitignoreOutcome,
};
use crate::workspace_init::{ensure_facet_toml, load_config_with_ref_roots, FacetTomlOutcome};
use facet_mcp::{daemon_request, probe_daemon, FacetMcpHandler};
use facet_mvcc::MvccCoordinator;
use facet_policy::PolicyEngine;
use jsonc_parser::cst::{CstInputValue, CstRootNode};
use jsonc_parser::ParseOptions;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Parameters for the one-command `facet install` onboarding flow.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub global: bool,
    pub command: String,
    pub rules: bool,
    pub hooks: bool,
    pub gitignore: bool,
    pub home: Option<PathBuf>,
    pub ref_roots: Vec<String>,
}

/// Summary of files updated, skipped, warnings, and notes from `facet install` / `facet uninstall`.
#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub updated: Vec<String>,
    pub skipped: Vec<String>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

/// Summary of index pre-warming and in-process MCP smoke verification.
#[derive(Debug, Clone, Serialize)]
pub struct WarmReport {
    pub files: usize,
    pub symbols: usize,
    pub tools: usize,
    pub elapsed_ms: u128,
}

/// Resolves the current user's home directory from environment variables.
#[must_use]
pub fn default_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Runs the full one-command repository onboarding flow:
/// 1. Auto-initializes `facet.toml` (or losslessly merges `--ref-root` entries).
/// 2. Adds `.facet/` to `.gitignore` when inside a Git repository.
/// 3. Wires `facet mcp serve --stdio` into Claude Code, Cursor, VS Code / Copilot, and
///    (with `--global`) Codex CLI, Gemini CLI, and Antigravity using lossless CST edits.
/// 4. Injects marker-delimited agent rules into `AGENTS.md`, `CLAUDE.md`, and `.cursor/rules/facet.mdc`.
pub fn install_harnesses(repo_root: &Path, opts: &InstallOptions) -> Result<InstallReport, String> {
    let mut updated = Vec::new();
    let mut skipped = Vec::new();
    let warnings = Vec::new();
    let mut notes = Vec::new();

    // 1. Ensure facet.toml exists (and persist any --ref-root flags).
    let toml_path = repo_root.join("facet.toml");
    match ensure_facet_toml(repo_root, &opts.ref_roots, false)? {
        FacetTomlOutcome::Created { extra_roots } => {
            if extra_roots.is_empty() {
                updated.push(format!("Config ({})", toml_path.display()));
            } else {
                updated.push(format!(
                    "Config ({}; extra_roots: {})",
                    toml_path.display(),
                    extra_roots.join(", ")
                ));
            }
        }
        FacetTomlOutcome::Overwritten { extra_roots } => {
            updated.push(format!(
                "Config overwritten ({}; extra_roots: {})",
                toml_path.display(),
                extra_roots.join(", ")
            ));
        }
        FacetTomlOutcome::Merged { added } => {
            updated.push(format!(
                "Config ({}; added extra_roots: {})",
                toml_path.display(),
                added.join(", ")
            ));
        }
        FacetTomlOutcome::Unchanged => {
            notes.push(format!(
                "facet.toml already exists ({}); preserved.",
                toml_path.display()
            ));
        }
    }

    // 2. Auto-gitignore `.facet/` when inside a Git repository.
    if opts.gitignore {
        let gi_path = repo_root.join(".gitignore");
        match upsert_gitignore(repo_root)? {
            GitignoreOutcome::Added => {
                updated.push(format!("Git ignore ({})", gi_path.display()));
            }
            GitignoreOutcome::Unchanged => {
                notes.push(format!(
                    ".facet/ ignore block already in {}",
                    gi_path.display()
                ));
            }
            GitignoreOutcome::AlreadyIgnored => {
                notes.push(format!(".facet/ already ignored in {}", gi_path.display()));
            }
            GitignoreOutcome::NotGitRepo => {
                skipped.push(".gitignore (not a git repository)".to_owned());
            }
        }
    } else {
        skipped.push(".gitignore (--no-gitignore)".to_owned());
    }

    // 3. Project MCP configs (always written).
    let claude_path = repo_root.join(".mcp.json");
    upsert_json_mcp_entry(
        &claude_path,
        "mcpServers",
        "facet",
        mcp_entry(&opts.command, false),
    )?;
    updated.push(format!("Claude Code ({})", claude_path.display()));

    let cursor_path = repo_root.join(".cursor").join("mcp.json");
    upsert_json_mcp_entry(
        &cursor_path,
        "mcpServers",
        "facet",
        mcp_entry(&opts.command, false),
    )?;
    updated.push(format!("Cursor ({})", cursor_path.display()));

    let vscode_path = repo_root.join(".vscode").join("mcp.json");
    upsert_json_mcp_entry(
        &vscode_path,
        "servers",
        "facet",
        mcp_entry(&opts.command, true),
    )?;
    updated.push(format!("VS Code / Copilot ({})", vscode_path.display()));

    // 3b. Fail-open Claude Code hooks (`.claude/settings.json`).
    if opts.hooks {
        let claude_settings = repo_root.join(".claude").join("settings.json");
        upsert_claude_hooks(&claude_settings, &opts.command)?;
        updated.push(format!("Claude Code hooks ({})", claude_settings.display()));
    } else {
        skipped.push("Claude Code hooks (--no-hooks)".to_owned());
    }

    // 4. Optional global harnesses (`--global`), or detect installed global clients for a hint.
    if opts.global {
        if let Some(home) = &opts.home {
            // Codex CLI (`~/.codex/config.toml`)
            let codex_dir = home.join(".codex");
            if codex_dir.is_dir() {
                let codex_cfg = codex_dir.join("config.toml");
                upsert_toml_mcp_entry(&codex_cfg, "facet", &opts.command)?;
                updated.push(format!("Codex CLI ({})", codex_cfg.display()));
            } else {
                skipped.push("Codex CLI (~/.codex not found)".to_owned());
            }

            // Gemini CLI (`~/.gemini/settings.json`)
            let gemini_settings = home.join(".gemini").join("settings.json");
            if gemini_settings.is_file() {
                upsert_json_mcp_entry(
                    &gemini_settings,
                    "mcpServers",
                    "facet",
                    mcp_entry(&opts.command, false),
                )?;
                updated.push(format!("Gemini CLI ({})", gemini_settings.display()));
            } else {
                skipped.push("Gemini CLI (~/.gemini/settings.json not found)".to_owned());
            }

            // Antigravity (`~/.gemini/config/mcp_config.json`)
            let gemini_dir = home.join(".gemini");
            let agy_present = gemini_dir.join("antigravity").exists()
                || gemini_dir.join("antigravity-cli").exists()
                || gemini_dir.join("config").exists();
            if agy_present {
                let agy_cfg = gemini_dir.join("config").join("mcp_config.json");
                upsert_json_mcp_entry(
                    &agy_cfg,
                    "mcpServers",
                    "facet",
                    mcp_entry(&opts.command, false),
                )?;
                updated.push(format!("Antigravity ({})", agy_cfg.display()));
            } else {
                skipped.push("Antigravity (~/.gemini/antigravity not found)".to_owned());
            }

            // Windsurf (`~/.codeium/windsurf/mcp_config.json`)
            let windsurf_dir = home.join(".codeium").join("windsurf");
            if windsurf_dir.is_dir() {
                let windsurf_cfg = windsurf_dir.join("mcp_config.json");
                upsert_json_mcp_entry(
                    &windsurf_cfg,
                    "mcpServers",
                    "facet",
                    mcp_entry(&opts.command, false),
                )?;
                updated.push(format!("Windsurf ({})", windsurf_cfg.display()));
            } else {
                skipped.push("Windsurf (~/.codeium/windsurf not found)".to_owned());
            }

            // Zed (`%APPDATA%/Zed/settings.json` on Windows, `~/.config/zed/settings.json` elsewhere)
            let zed_cfg = zed_settings_path(home);
            if zed_cfg.is_file() {
                upsert_json_mcp_entry(
                    &zed_cfg,
                    "context_servers",
                    "facet",
                    zed_context_server_entry(&opts.command),
                )?;
                updated.push(format!("Zed ({})", zed_cfg.display()));
            } else {
                skipped.push("Zed (settings.json not found)".to_owned());
            }
        } else {
            skipped.push("Global harnesses (home directory not detected)".to_owned());
        }
    } else if let Some(home) = &opts.home {
        let detected = detect_global_clients(home);
        if !detected.is_empty() {
            notes.push(format!(
                "Detected {}; re-run with --global to wire them.",
                detected.join(", ")
            ));
        }
    }

    // 5. Marker-delimited agent instruction rules.
    if opts.rules {
        for (label, path, mdc) in [
            ("Agent rules", repo_root.join("AGENTS.md"), false),
            ("Claude rules", repo_root.join("CLAUDE.md"), false),
            (
                "Cursor rules",
                repo_root.join(".cursor").join("rules").join("facet.mdc"),
                true,
            ),
        ] {
            // Claude Code reads AGENTS.md through the import, so a copy here would only load
            // the same rules twice. A copy left by an earlier install is removed.
            if !mdc && imports_agents_md(&path) {
                if remove_rules_file(&path, false)? {
                    updated.push(format!("{label} ({})", path.display()));
                }
                notes.push(format!(
                    "{label}: {} imports AGENTS.md, which carries the rules",
                    path.display()
                ));
                continue;
            }
            if upsert_rules_file(&path, mdc)? {
                updated.push(format!("{label} ({})", path.display()));
            } else {
                notes.push(format!("{label} already up to date ({})", path.display()));
            }
        }
    } else {
        skipped.push("Agent rules (--no-rules)".to_owned());
    }

    Ok(InstallReport {
        updated,
        skipped,
        warnings,
        notes,
    })
}

/// Whether the instruction file at `path` pulls in `AGENTS.md` with an `@AGENTS.md` import.
fn imports_agents_md(path: &Path) -> bool {
    if path.file_name().is_some_and(|name| name == "AGENTS.md") {
        return false;
    }
    std::fs::read_to_string(path).is_ok_and(|text| {
        text.split_whitespace()
            .any(|word| matches!(word, "@AGENTS.md" | "@./AGENTS.md"))
    })
}

/// Cleanly removes Facet MCP entries, marker-delimited agent rules, and the `.gitignore` block
/// via lossless CST edits while keeping `facet.toml` and `.facet/` intact.
pub fn uninstall_harnesses(
    repo_root: &Path,
    global: bool,
    home: Option<&Path>,
) -> Result<InstallReport, String> {
    let mut updated = Vec::new();
    let skipped = Vec::new();
    let warnings = Vec::new();
    let mut notes = Vec::new();

    for (path, root_key) in [
        (repo_root.join(".mcp.json"), "mcpServers"),
        (repo_root.join(".cursor").join("mcp.json"), "mcpServers"),
        (repo_root.join(".vscode").join("mcp.json"), "servers"),
    ] {
        if path.is_file() && remove_json_mcp_entry(&path, root_key, "facet")? {
            updated.push(path.display().to_string());
        }
    }

    let claude_settings = repo_root.join(".claude").join("settings.json");
    if claude_settings.is_file() && remove_claude_hooks(&claude_settings)? {
        updated.push(claude_settings.display().to_string());
    }

    if global {
        if let Some(home) = home {
            let codex_cfg = home.join(".codex").join("config.toml");
            if codex_cfg.is_file() && remove_toml_mcp_entry(&codex_cfg, "facet")? {
                updated.push(codex_cfg.display().to_string());
            }

            for (path, root_key) in [
                (home.join(".gemini").join("settings.json"), "mcpServers"),
                (
                    home.join(".gemini").join("config").join("mcp_config.json"),
                    "mcpServers",
                ),
                (
                    home.join(".codeium")
                        .join("windsurf")
                        .join("mcp_config.json"),
                    "mcpServers",
                ),
                (zed_settings_path(home), "context_servers"),
            ] {
                if path.is_file() && remove_json_mcp_entry(&path, root_key, "facet")? {
                    updated.push(path.display().to_string());
                }
            }
        }
    }

    for (path, mdc) in [
        (repo_root.join("AGENTS.md"), false),
        (repo_root.join("CLAUDE.md"), false),
        (
            repo_root.join(".cursor").join("rules").join("facet.mdc"),
            true,
        ),
    ] {
        if remove_rules_file(&path, mdc)? {
            updated.push(path.display().to_string());
        }
    }

    if remove_gitignore_block(repo_root)? {
        updated.push(repo_root.join(".gitignore").display().to_string());
    }

    notes.push(
        "Kept facet.toml and .facet/ (delete them manually to purge config and index cache)."
            .to_owned(),
    );

    Ok(InstallReport {
        updated,
        skipped,
        warnings,
        notes,
    })
}

/// Pre-warms `.facet/index.redb` and `.facet/state.redb` via the exact MCP server startup path
/// (or smoke-checks an already-running per-repository daemon) and runs JSON-RPC verification
/// (`initialize` + `tools/list`).
pub async fn prewarm_and_smoke_test(
    repo_root: &Path,
    ref_roots: &[String],
) -> Result<WarmReport, String> {
    let started = Instant::now();

    if let Some(info) = probe_daemon(repo_root).await {
        let init_resp = daemon_request(
            &info,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }),
        )
        .await?;
        if init_resp.get("result").is_none() {
            return Err(format!(
                "MCP smoke test failed: daemon initialize returned error: {init_resp}"
            ));
        }

        let list_resp = daemon_request(
            &info,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }),
        )
        .await?;
        let tools = list_resp
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                format!("MCP smoke test failed: invalid daemon tools/list response: {list_resp}")
            })?
            .len();

        let status_resp = daemon_request(
            &info,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "facet_status", "arguments": {} }
            }),
        )
        .await?;
        let structured = status_resp
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .ok_or_else(|| {
                format!(
                    "MCP smoke test failed: invalid daemon facet_status response: {status_resp}"
                )
            })?;
        let files = structured
            .get("indexed_files")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let symbols = structured
            .get("indexed_symbols")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;

        return Ok(WarmReport {
            files,
            symbols,
            tools,
            elapsed_ms: started.elapsed().as_millis(),
        });
    }

    let root = repo_root.to_path_buf();
    let refs = ref_roots.to_vec();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(root.join(".facet"))
            .map_err(|e| format!("failed to create .facet directory: {e}"))?;

        let cfg = load_config_with_ref_roots(&root, &refs)?;
        let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
        let coord = MvccCoordinator::open_repo(root.clone(), policy).map_err(|e| e.to_string())?;

        let files = coord.head_graph().total_files;
        let symbols = coord.head_graph().nodes.len();

        let handler = FacetMcpHandler::new(root, Arc::new(Mutex::new(coord)));

        let init_resp = handler
            .handle_rpc(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {}
            }))
            .ok_or_else(|| "MCP smoke test failed: initialize returned no response".to_owned())?;
        if init_resp.get("result").is_none() {
            return Err(format!(
                "MCP smoke test failed: initialize returned error: {init_resp}"
            ));
        }

        let list_resp = handler
            .handle_rpc(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }))
            .ok_or_else(|| "MCP smoke test failed: tools/list returned no response".to_owned())?;
        let tools = list_resp
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                format!("MCP smoke test failed: invalid tools/list response: {list_resp}")
            })?
            .len();

        Ok(WarmReport {
            files,
            symbols,
            tools,
            elapsed_ms: started.elapsed().as_millis(),
        })
    })
    .await
    .map_err(|e| format!("prewarm task failed: {e}"))?
}

fn zed_settings_path(home: &Path) -> PathBuf {
    if cfg!(windows) {
        home.join("AppData")
            .join("Roaming")
            .join("Zed")
            .join("settings.json")
    } else {
        home.join(".config").join("zed").join("settings.json")
    }
}

fn zed_context_server_entry(command: &str) -> CstInputValue {
    CstInputValue::Object(vec![
        ("source".to_owned(), json_cst_string("custom")),
        ("command".to_owned(), json_cst_string(command)),
        (
            "args".to_owned(),
            CstInputValue::Array(vec![
                json_cst_string("mcp"),
                json_cst_string("serve"),
                json_cst_string("--stdio"),
            ]),
        ),
        ("env".to_owned(), CstInputValue::Object(Vec::new())),
    ])
}

fn detect_global_clients(home: &Path) -> Vec<&'static str> {
    let mut detected = Vec::new();
    if home.join(".codex").is_dir() {
        detected.push("Codex CLI");
    }
    let gemini_dir = home.join(".gemini");
    if gemini_dir.join("settings.json").is_file() {
        detected.push("Gemini CLI");
    }
    if gemini_dir.join("antigravity").exists()
        || gemini_dir.join("antigravity-cli").exists()
        || gemini_dir.join("config").exists()
    {
        detected.push("Antigravity");
    }
    if home.join(".codeium").join("windsurf").is_dir() {
        detected.push("Windsurf");
    }
    if zed_settings_path(home).is_file() {
        detected.push("Zed");
    }
    detected
}

fn format_hook_command(command: &str) -> String {
    let normalized = command.replace('\\', "/");
    if normalized.contains(' ') {
        format!("\"{normalized}\" hook-augment")
    } else {
        format!("{normalized} hook-augment")
    }
}

fn is_owned_hook_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("facet") && lower.contains("hook-augment")
}

fn remove_owned_hooks_from_event(event_arr: &jsonc_parser::cst::CstArray) -> bool {
    let mut removed_any = false;
    for group_node in event_arr.elements() {
        let Some(group_obj) = group_node.as_object() else {
            continue;
        };
        let Some(hooks_arr) = group_obj.array_value("hooks") else {
            continue;
        };
        let mut removed_in_group = false;
        for hook_node in hooks_arr.elements() {
            let is_owned = hook_node
                .as_object()
                .and_then(|obj| obj.get("command"))
                .and_then(|prop| prop.value())
                .and_then(|val| val.as_string_lit())
                .and_then(|lit| lit.decoded_value().ok())
                .is_some_and(|cmd| is_owned_hook_command(&cmd));
            if is_owned {
                hook_node.remove();
                removed_in_group = true;
                removed_any = true;
            }
        }
        if removed_in_group && hooks_arr.elements().is_empty() {
            group_node.remove();
        }
    }
    removed_any
}

fn upsert_claude_hooks(path: &Path, command: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let existing = if path.is_file() {
        std::fs::read_to_string(path).map_err(|e| e.to_string())?
    } else {
        "{\n}\n".to_owned()
    };

    let root = CstRootNode::parse(&existing, &ParseOptions::default())
        .map_err(|e| format!("failed to parse `{}`: {e}", path.display()))?;
    let root_obj = root.object_value_or_set();
    let hooks_obj = root_obj.object_value_or_set("hooks");
    let hook_cmd = format_hook_command(command);

    for (event_name, matcher) in [
        ("PreToolUse", "Grep|Glob|Bash"),
        ("PostToolUse", "Read|mcp__facet__.*"),
    ] {
        let event_arr = hooks_obj.array_value_or_set(event_name);
        let _ = remove_owned_hooks_from_event(&event_arr);
        let group = CstInputValue::Object(vec![
            ("matcher".to_owned(), json_cst_string(matcher)),
            (
                "hooks".to_owned(),
                CstInputValue::Array(vec![CstInputValue::Object(vec![
                    ("type".to_owned(), json_cst_string("command")),
                    ("command".to_owned(), json_cst_string(&hook_cmd)),
                    ("timeout".to_owned(), CstInputValue::Number("5".to_owned())),
                ])]),
            ),
        ]);
        event_arr.append(group);
    }

    std::fs::write(path, root.to_string()).map_err(|e| e.to_string())
}

fn remove_claude_hooks(path: &Path) -> Result<bool, String> {
    let existing = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let root = CstRootNode::parse(&existing, &ParseOptions::default())
        .map_err(|e| format!("failed to parse `{}`: {e}", path.display()))?;
    let mut removed = false;
    if let Some(root_obj) = root.object_value() {
        if let Some(hooks_obj) = root_obj.object_value("hooks") {
            for event_name in ["PreToolUse", "PostToolUse"] {
                if let Some(event_arr) = hooks_obj.array_value(event_name) {
                    if remove_owned_hooks_from_event(&event_arr) {
                        removed = true;
                    }
                }
            }
        }
    }
    if removed {
        std::fs::write(path, root.to_string()).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

fn json_cst_string(raw: &str) -> CstInputValue {
    // `jsonc_parser::cst::CstStringLit::new_escaped` only replaces `"` with `\"` and does NOT
    // escape backslashes or control characters. Escape everything except `"` via `serde_json`,
    // then unescape `\"` back to `"` so `jsonc-parser` emits valid JSON for both Windows paths
    // and embedded quotes.
    let quoted = serde_json::to_string(raw).unwrap_or_else(|_| format!("\"{raw}\""));
    let inner = quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let mut adjusted = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.peek() {
                Some('"') => {
                    chars.next();
                    adjusted.push('"');
                }
                Some(next) => {
                    adjusted.push('\\');
                    adjusted.push(*next);
                    chars.next();
                }
                None => adjusted.push('\\'),
            }
        } else {
            adjusted.push(c);
        }
    }
    CstInputValue::String(adjusted)
}

fn mcp_entry(command: &str, with_type: bool) -> CstInputValue {
    let mut fields = Vec::with_capacity(if with_type { 3 } else { 2 });
    if with_type {
        fields.push(("type".to_owned(), json_cst_string("stdio")));
    }
    fields.push(("command".to_owned(), json_cst_string(command)));
    fields.push((
        "args".to_owned(),
        CstInputValue::Array(vec![
            json_cst_string("mcp"),
            json_cst_string("serve"),
            json_cst_string("--stdio"),
        ]),
    ));
    CstInputValue::Object(fields)
}

fn upsert_json_mcp_entry(
    path: &Path,
    root_key: &str,
    server_name: &str,
    entry: CstInputValue,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let existing = if path.is_file() {
        std::fs::read_to_string(path).map_err(|e| e.to_string())?
    } else {
        "{\n}\n".to_owned()
    };

    let root = CstRootNode::parse(&existing, &ParseOptions::default())
        .map_err(|e| format!("failed to parse `{}`: {e}", path.display()))?;
    let root_obj = root.object_value_or_set();
    let servers_obj = root_obj.object_value_or_set(root_key);

    if let Some(prop) = servers_obj.get(server_name) {
        prop.set_value(entry);
    } else {
        servers_obj.append(server_name, entry);
    }

    std::fs::write(path, root.to_string()).map_err(|e| e.to_string())
}

fn remove_json_mcp_entry(path: &Path, root_key: &str, server_name: &str) -> Result<bool, String> {
    let existing = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let root = CstRootNode::parse(&existing, &ParseOptions::default())
        .map_err(|e| format!("failed to parse `{}`: {e}", path.display()))?;
    let removed = if let Some(obj) = root.object_value() {
        if let Some(servers) = obj.get(root_key).and_then(|p| p.object_value()) {
            if let Some(prop) = servers.get(server_name) {
                prop.remove();
                true
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };
    if removed {
        std::fs::write(path, root.to_string()).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

fn upsert_toml_mcp_entry(path: &Path, server_name: &str, command: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let existing = if path.is_file() {
        std::fs::read_to_string(path).map_err(|e| e.to_string())?
    } else {
        String::new()
    };
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|e| format!("invalid TOML `{}`: {e}", path.display()))?;

    let mut tbl = toml_edit::Table::new();
    tbl["command"] = toml_edit::value(command);
    let mut args = toml_edit::Array::new();
    args.push("mcp");
    args.push("serve");
    args.push("--stdio");
    tbl["args"] = toml_edit::value(args);

    if !doc.contains_key("mcp_servers") {
        doc["mcp_servers"] = toml_edit::table();
    }
    doc["mcp_servers"][server_name] = toml_edit::Item::Table(tbl);

    std::fs::write(path, doc.to_string()).map_err(|e| e.to_string())
}

fn remove_toml_mcp_entry(path: &Path, server_name: &str) -> Result<bool, String> {
    let existing = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut doc: toml_edit::DocumentMut = existing
        .parse()
        .map_err(|e| format!("invalid TOML `{}`: {e}", path.display()))?;
    let removed = doc
        .get_mut("mcp_servers")
        .and_then(|v| v.as_table_mut())
        .and_then(|t| t.remove(server_name))
        .is_some();
    if removed {
        std::fs::write(path, doc.to_string()).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::{install_harnesses, prewarm_and_smoke_test, uninstall_harnesses, InstallOptions};
    use crate::agent_rules::RULES_START;
    use jsonc_parser::ParseOptions;

    #[test]
    fn rules_are_not_repeated_in_a_claude_md_that_imports_agents_md() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let claude_md = "@AGENTS.md\n\n## Claude Code specifics\n\n- Load the matching skill.\n";
        std::fs::write(root.join("AGENTS.md"), "# Project rules\n").expect("write AGENTS.md");
        std::fs::write(root.join("CLAUDE.md"), claude_md).expect("write CLAUDE.md");

        let opts = InstallOptions {
            global: false,
            command: "facet".to_owned(),
            rules: true,
            hooks: false,
            gitignore: false,
            home: None,
            ref_roots: Vec::new(),
        };
        install_harnesses(root, &opts).expect("install");

        let agents = std::fs::read_to_string(root.join("AGENTS.md")).expect("read AGENTS.md");
        assert!(agents.contains(RULES_START), "{agents}");
        // Claude Code already reads the rules through the import.
        let claude = std::fs::read_to_string(root.join("CLAUDE.md")).expect("read CLAUDE.md");
        assert_eq!(claude, claude_md);
    }

    #[test]
    fn install_and_uninstall_preserve_existing_mcp_servers_and_comments() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let mcp_path = root.join(".mcp.json");
        std::fs::write(
            &mcp_path,
            "{\n  // Existing user servers\n  \"mcpServers\": {\n    \"postgres\": {\n      \"command\": \"npx\"\n    }\n  }\n}\n",
        )
        .expect("write .mcp.json");

        let opts = InstallOptions {
            global: false,
            command: "facet".to_owned(),
            rules: true,
            hooks: true,
            gitignore: true,
            home: None,
            ref_roots: Vec::new(),
        };
        let installed = install_harnesses(root, &opts).expect("install");
        assert!(installed.updated.len() >= 3);
        let after_install = std::fs::read_to_string(&mcp_path).expect("read");
        assert!(after_install.contains("// Existing user servers"));
        assert!(after_install.contains("\"postgres\""));
        assert!(after_install.contains("\"facet\""));
        assert!(root.join(".cursor/mcp.json").is_file());
        assert!(root.join(".vscode/mcp.json").is_file());

        let removed = uninstall_harnesses(root, false, None).expect("uninstall");
        assert!(removed.updated.len() >= 3);
        let after_uninstall = std::fs::read_to_string(&mcp_path).expect("read");
        assert!(after_uninstall.contains("// Existing user servers"));
        assert!(after_uninstall.contains("\"postgres\""));
        assert!(!after_uninstall.contains("\"facet\""));
    }

    #[test]
    fn a_second_install_does_not_list_an_unchanged_gitignore_as_updated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir(root.join(".git")).expect("create .git");
        let opts = InstallOptions {
            global: false,
            command: "facet".to_owned(),
            rules: false,
            hooks: false,
            gitignore: true,
            home: None,
            ref_roots: Vec::new(),
        };
        let lists_gitignore =
            |items: &[String]| items.iter().any(|item| item.contains(".gitignore"));

        let first = install_harnesses(root, &opts).expect("first install");
        assert!(lists_gitignore(&first.updated), "{:?}", first.updated);

        let second = install_harnesses(root, &opts).expect("second install");
        assert!(!lists_gitignore(&second.updated), "{:?}", second.updated);
        assert!(lists_gitignore(&second.notes), "{:?}", second.notes);
    }

    #[test]
    fn full_onboarding_round_trip_with_windows_path_global_harnesses_rules_and_gitignore() {
        let repo_dir = tempfile::tempdir().expect("repo tempdir");
        let home_dir = tempfile::tempdir().expect("home tempdir");
        let root = repo_dir.path();
        let home = home_dir.path();

        // Prepare git repo + existing AGENTS.md + mock global harness dirs.
        std::fs::create_dir(root.join(".git")).expect("create .git");
        std::fs::write(root.join("AGENTS.md"), "# Team rules\n").expect("write AGENTS.md");
        std::fs::create_dir(home.join(".codex")).expect("create .codex");
        std::fs::create_dir_all(home.join(".gemini").join("antigravity-cli"))
            .expect("create antigravity-cli");
        std::fs::write(home.join(".gemini").join("settings.json"), "{}\n")
            .expect("write gemini settings.json");

        let win_cmd = r"C:\Tools\facet.exe";
        let opts = InstallOptions {
            global: true,
            command: win_cmd.to_owned(),
            rules: true,
            hooks: true,
            gitignore: true,
            home: Some(home.to_path_buf()),
            ref_roots: vec!["kit=../kit".to_owned()],
        };

        install_harnesses(root, &opts).expect("first install");

        // Verify all 5 JSON MCP files parse cleanly with serde_json and preserve Windows backslashes.
        let json_targets: Vec<(std::path::PathBuf, &str)> = vec![
            (root.join(".mcp.json"), "mcpServers"),
            (root.join(".cursor/mcp.json"), "mcpServers"),
            (root.join(".vscode/mcp.json"), "servers"),
            (home.join(".gemini/settings.json"), "mcpServers"),
            (home.join(".gemini/config/mcp_config.json"), "mcpServers"),
        ];
        for (path, key) in &json_targets {
            assert!(path.is_file(), "expected {} to exist", path.display());
            let raw = std::fs::read_to_string(path).expect("read json");
            let val: serde_json::Value = serde_json::from_str(&raw).expect("valid json escaping");
            assert_eq!(val[key]["facet"]["command"], win_cmd);
        }

        // VS Code entry has `"type": "stdio"`.
        let vscode_val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join(".vscode/mcp.json")).unwrap())
                .unwrap();
        assert_eq!(vscode_val["servers"]["facet"]["type"], "stdio");

        // Codex TOML has `[mcp_servers.facet]` with matching command.
        let codex_raw =
            std::fs::read_to_string(home.join(".codex/config.toml")).expect("read codex toml");
        assert!(codex_raw.contains("[mcp_servers.facet]"));
        let codex_doc: toml::Value = toml::from_str(&codex_raw).expect("valid codex toml");
        assert_eq!(
            codex_doc["mcp_servers"]["facet"]["command"].as_str(),
            Some(win_cmd)
        );

        // Rules injected and existing AGENTS.md preserved.
        let agents_md = std::fs::read_to_string(root.join("AGENTS.md")).expect("read AGENTS.md");
        assert!(agents_md.starts_with("# Team rules\n"));
        assert!(agents_md.contains(RULES_START));
        assert!(root.join("CLAUDE.md").is_file());
        assert!(root.join(".cursor/rules/facet.mdc").is_file());

        // .gitignore and facet.toml updated.
        let gitignore = std::fs::read_to_string(root.join(".gitignore")).expect("read .gitignore");
        assert!(gitignore.contains(".facet/"));
        let facet_toml = std::fs::read_to_string(root.join("facet.toml")).expect("read facet.toml");
        assert!(facet_toml.contains("alias = \"kit\""));

        // Second install is idempotent.
        install_harnesses(root, &opts).expect("second install");
        let agents_after = std::fs::read_to_string(root.join("AGENTS.md")).expect("read AGENTS.md");
        assert_eq!(agents_after.matches(RULES_START).count(), 1);

        // Uninstall cleanly reverses all MCP entries, rules, and gitignore block.
        uninstall_harnesses(root, true, Some(home)).expect("uninstall");

        for (path, key) in &json_targets {
            let val: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert!(
                val[key].get("facet").is_none(),
                "expected facet removed from {}",
                path.display()
            );
        }
        let codex_after = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(!codex_after.contains("mcp_servers.facet"));

        let agents_restored = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
        assert_eq!(agents_restored, "# Team rules\n");
        assert!(!root.join("CLAUDE.md").exists());
        assert!(!root.join(".cursor/rules/facet.mdc").exists());
        assert!(!root.join(".gitignore").exists());
        assert!(
            root.join("facet.toml").is_file(),
            "facet.toml should be kept"
        );
    }

    #[test]
    fn claude_hooks_upsert_is_idempotent_and_preserves_user_hooks_across_uninstall() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let settings_path = root.join(".claude").join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).expect("mkdir .claude");
        std::fs::write(
            &settings_path,
            r#"{
  // Existing user hooks
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "echo hi" }
        ]
      }
    ]
  }
}
"#,
        )
        .expect("write settings.json");

        let opts = InstallOptions {
            global: false,
            command: r"C:\Program Files\Facet\facet.exe".to_owned(),
            rules: false,
            hooks: true,
            gitignore: false,
            home: None,
            ref_roots: Vec::new(),
        };
        install_harnesses(root, &opts).expect("first install");
        // Re-install with updated command path should replace, not duplicate.
        let mut opts2 = opts.clone();
        opts2.command = "facet".to_owned();
        install_harnesses(root, &opts2).expect("second install");

        let raw = std::fs::read_to_string(&settings_path).expect("read settings");
        assert!(raw.contains("// Existing user hooks"));
        let parsed = jsonc_parser::parse_to_serde_value(&raw, &ParseOptions::default())
            .expect("valid jsonc")
            .expect("value");

        let pre = parsed["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse");
        assert_eq!(pre.len(), 2, "expected user group + 1 facet group: {pre:?}");
        assert_eq!(pre[0]["hooks"][0]["command"], "echo hi");
        assert_eq!(pre[1]["matcher"], "Grep|Glob|Bash");
        assert_eq!(pre[1]["hooks"][0]["command"], "facet hook-augment");
        assert_eq!(pre[1]["hooks"][0]["timeout"], 5);

        let post = parsed["hooks"]["PostToolUse"]
            .as_array()
            .expect("PostToolUse");
        assert_eq!(
            post.len(),
            1,
            "expected 1 facet PostToolUse group: {post:?}"
        );
        assert_eq!(post[0]["matcher"], "Read|mcp__facet__.*");
        assert_eq!(post[0]["hooks"][0]["command"], "facet hook-augment");

        // Uninstall removes Facet hooks and preserves user hook + comment.
        uninstall_harnesses(root, false, None).expect("uninstall");
        let after = std::fs::read_to_string(&settings_path).expect("read after uninstall");
        assert!(after.contains("// Existing user hooks"));
        let parsed_after = jsonc_parser::parse_to_serde_value(&after, &ParseOptions::default())
            .expect("valid jsonc after uninstall")
            .expect("value");
        let pre_after = parsed_after["hooks"]["PreToolUse"]
            .as_array()
            .expect("PreToolUse");
        assert_eq!(pre_after.len(), 1);
        assert_eq!(pre_after[0]["hooks"][0]["command"], "echo hi");
        let post_after = parsed_after["hooks"]["PostToolUse"]
            .as_array()
            .expect("PostToolUse");
        assert!(post_after.is_empty());
    }

    #[test]
    fn windsurf_zed_global_install_uninstall_and_detection_note() {
        let repo_dir = tempfile::tempdir().expect("repo");
        let home_dir = tempfile::tempdir().expect("home");
        let root = repo_dir.path();
        let home = home_dir.path();

        let windsurf_dir = home.join(".codeium").join("windsurf");
        std::fs::create_dir_all(&windsurf_dir).expect("mkdir windsurf");

        let zed_cfg = super::zed_settings_path(home);
        std::fs::create_dir_all(zed_cfg.parent().unwrap()).expect("mkdir zed");
        std::fs::write(
            &zed_cfg,
            "{\n  // Keep my Zed theme\n  \"theme\": \"One Dark\"\n}\n",
        )
        .expect("write zed settings");

        // Local-only install emits detection note for installed global clients.
        let local_rep = install_harnesses(
            root,
            &InstallOptions {
                global: false,
                command: "facet".to_owned(),
                rules: false,
                hooks: false,
                gitignore: false,
                home: Some(home.to_path_buf()),
                ref_roots: Vec::new(),
            },
        )
        .expect("local install");
        assert!(
            local_rep
                .notes
                .iter()
                .any(|n| n.contains("Windsurf") && n.contains("Zed") && n.contains("--global")),
            "expected detection note, got {:?}",
            local_rep.notes
        );

        // Global install wires both Windsurf and Zed while preserving JSONC comments.
        install_harnesses(
            root,
            &InstallOptions {
                global: true,
                command: "facet".to_owned(),
                rules: false,
                hooks: false,
                gitignore: false,
                home: Some(home.to_path_buf()),
                ref_roots: Vec::new(),
            },
        )
        .expect("global install");

        let ws_raw =
            std::fs::read_to_string(windsurf_dir.join("mcp_config.json")).expect("read windsurf");
        let ws_val: serde_json::Value = serde_json::from_str(&ws_raw).expect("valid windsurf json");
        assert_eq!(ws_val["mcpServers"]["facet"]["command"], "facet");

        let zed_raw = std::fs::read_to_string(&zed_cfg).expect("read zed");
        assert!(zed_raw.contains("// Keep my Zed theme"));
        let zed_val = jsonc_parser::parse_to_serde_value(&zed_raw, &ParseOptions::default())
            .expect("valid zed jsonc")
            .expect("value");
        assert_eq!(zed_val["context_servers"]["facet"]["source"], "custom");
        assert_eq!(zed_val["context_servers"]["facet"]["command"], "facet");
        assert_eq!(
            zed_val["context_servers"]["facet"]["env"],
            serde_json::json!({})
        );

        // Global uninstall removes both entries and preserves Zed comment.
        uninstall_harnesses(root, true, Some(home)).expect("global uninstall");
        let ws_after: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(windsurf_dir.join("mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert!(ws_after["mcpServers"].get("facet").is_none());

        let zed_after_raw = std::fs::read_to_string(&zed_cfg).expect("read zed after");
        assert!(zed_after_raw.contains("// Keep my Zed theme"));
        let zed_after =
            jsonc_parser::parse_to_serde_value(&zed_after_raw, &ParseOptions::default())
                .expect("valid zed jsonc after")
                .expect("value");
        assert!(zed_after["context_servers"].get("facet").is_none());
    }

    #[tokio::test]
    async fn prewarm_and_smoke_test_indexes_repo_and_serves_mcp_tools() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).expect("mkdir src");
        std::fs::write(src.join("a.ts"), "export function hello() { return 1; }\n")
            .expect("write a.ts");

        let report = prewarm_and_smoke_test(dir.path(), &[])
            .await
            .expect("prewarm");
        assert!(report.files >= 1, "expected at least 1 indexed file");
        assert!(report.symbols >= 1, "expected at least 1 indexed symbol");
        assert!(report.tools >= 10, "expected at least 10 MCP tools");
        assert!(dir.path().join(".facet/index.redb").is_file());
        assert!(dir.path().join(".facet/state.redb").is_file());
    }
}
