use facet_mcp::{daemon_request, read_daemon_info};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt as _;

const MAX_STDIN_BYTES: u64 = 1_048_576;
const DEFAULT_DEADLINE_MS: u64 = 1_500;
const MIN_DEADLINE_MS: u64 = 50;
const MAX_DEADLINE_MS: u64 = 10_000;
const DEFAULT_READ_MIN_TOKENS: usize = 1_500;
const MAX_CONTEXT_CHARS: usize = 1_500;

#[derive(Debug, Default, Serialize, Deserialize)]
struct HookSessionState {
    searches_since_facet: u64,
}

#[derive(Debug, PartialEq, Eq)]
enum HookAction {
    Read { path: String },
    Search { pattern: String },
    ResetFacetCounter,
}

/// Fail-open hook entrypoint for `facet hook-augment`.
///
/// Always exits silently with status 0 on any error, timeout, missing daemon, or non-matching
/// payload. Never spawns a daemon and writes at most one JSON line to stdout.
pub async fn run() {
    let deadline_ms = read_deadline_ms();
    let budget = Duration::from_millis(deadline_ms);
    let started = Instant::now();

    std::thread::spawn(move || {
        std::thread::sleep(budget);
        std::process::exit(0);
    });

    let _ = run_inner(started, budget).await;
}

async fn run_inner(started: Instant, budget: Duration) -> Option<()> {
    let remaining = budget.checked_sub(started.elapsed())?;
    let mut raw = Vec::new();
    let mut stdin = tokio::io::stdin().take(MAX_STDIN_BYTES);
    tokio::time::timeout(remaining, stdin.read_to_end(&mut raw))
        .await
        .ok()?
        .ok()?;
    if raw.is_empty() {
        return None;
    }

    let payload: Value = serde_json::from_slice(&raw).ok()?;
    let event_name = payload.get("hook_event_name").and_then(Value::as_str)?;
    let tool_name = payload.get("tool_name").and_then(Value::as_str)?;
    let tool_input = payload.get("tool_input").unwrap_or(&Value::Null);
    let session_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(sanitize_session_id);

    let start_dir = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;

    let repo_root = find_repo_with_daemon(&start_dir)?;
    let daemon_info = read_daemon_info(&repo_root)?;

    let action = classify_event(event_name, tool_name, tool_input, &repo_root)?;
    let context_text = match action {
        HookAction::ResetFacetCounter => {
            if let Some(sid) = session_id.as_deref() {
                save_session_count(&repo_root, sid, 0);
            }
            return None;
        }
        HookAction::Read { path } => {
            let rem = budget.checked_sub(started.elapsed())?;
            let resp = tokio::time::timeout(
                rem,
                daemon_request(
                    &daemon_info,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "facet/hookContext",
                        "params": { "kind": "read", "path": path }
                    }),
                ),
            )
            .await
            .ok()?
            .ok()?;
            let result = resp.get("result")?;
            format_read_context(result, read_min_tokens())?
        }
        HookAction::Search { pattern } => {
            let search_count = session_id
                .as_deref()
                .map(|sid| increment_session_count(&repo_root, sid));
            let reminder = search_count
                .filter(|&n| n >= 3 && n % 3 == 0)
                .map(|n| {
                    format!(
                        "[facet] {n} searches without a Facet call — try facet_mount(intent: \"<task>\") to get the cross-file slice in one call."
                    )
                });

            let mut lines = Vec::new();
            if let Some(ident) = extract_identifier(&pattern) {
                let rem = budget.checked_sub(started.elapsed())?;
                let resp = tokio::time::timeout(
                    rem,
                    daemon_request(
                        &daemon_info,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "facet/hookContext",
                            "params": { "kind": "search", "pattern": ident }
                        }),
                    ),
                )
                .await
                .ok()?
                .ok()?;
                let result = resp.get("result")?;
                if let Some(search_lines) = format_search_lines(result, &ident) {
                    lines.extend(search_lines);
                }
            }

            if lines.is_empty() && reminder.is_none() {
                return None;
            }
            join_with_budget(lines, reminder.as_deref(), MAX_CONTEXT_CHARS)?
        }
    };

    let output_line = build_hook_output_json(event_name, &context_text);
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{output_line}");
    let _ = stdout.flush();
    Some(())
}

fn read_deadline_ms() -> u64 {
    std::env::var("FACET_HOOK_DEADLINE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(DEFAULT_DEADLINE_MS, |v| {
            v.clamp(MIN_DEADLINE_MS, MAX_DEADLINE_MS)
        })
}

fn read_min_tokens() -> usize {
    std::env::var("FACET_HOOK_READ_MIN_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_READ_MIN_TOKENS)
}

fn find_repo_with_daemon(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        if dir.join(".facet").join("daemon.json").is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn classify_event(
    event_name: &str,
    tool_name: &str,
    tool_input: &Value,
    repo_root: &Path,
) -> Option<HookAction> {
    match (event_name, tool_name) {
        ("PostToolUse", "Read") => {
            let file_path = tool_input.get("file_path").and_then(Value::as_str)?;
            let rel = relativize_to_repo(file_path, repo_root)?;
            Some(HookAction::Read { path: rel })
        }
        ("PostToolUse", name) if name.starts_with("mcp__facet__") => {
            Some(HookAction::ResetFacetCounter)
        }
        ("PreToolUse", "Grep") | ("PreToolUse", "Glob") => {
            let pattern = tool_input.get("pattern").and_then(Value::as_str)?;
            Some(HookAction::Search {
                pattern: pattern.to_owned(),
            })
        }
        ("PreToolUse", "Bash") => {
            let cmd = tool_input.get("command").and_then(Value::as_str)?;
            let pattern = extract_bash_grep_pattern(cmd)?;
            Some(HookAction::Search { pattern })
        }
        _ => None,
    }
}

fn relativize_to_repo(raw_path: &str, repo_root: &Path) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rel) = relativize_paths_str(trimmed, &repo_root.to_string_lossy(), cfg!(windows)) {
        return Some(rel);
    }

    if let (Ok(canon_file), Ok(canon_root)) = (
        std::fs::canonicalize(trimmed),
        std::fs::canonicalize(repo_root),
    ) {
        return relativize_paths_str(
            &canon_file.to_string_lossy(),
            &canon_root.to_string_lossy(),
            cfg!(windows),
        );
    }

    None
}

fn relativize_paths_str(raw_path: &str, repo_root: &str, case_insensitive: bool) -> Option<String> {
    let clean_path = raw_path
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(raw_path.trim())
        .replace('\\', "/");
    let clean_root = repo_root
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(repo_root.trim())
        .replace('\\', "/");
    let root_trimmed = clean_root.trim_end_matches('/');

    let is_abs = clean_path.starts_with('/')
        || (clean_path.len() >= 2
            && clean_path.as_bytes()[0].is_ascii_alphabetic()
            && clean_path.as_bytes()[1] == b':');

    let rel = if is_abs {
        if root_trimmed.is_empty() {
            return None;
        }
        let prefix = format!("{root_trimmed}/");
        if case_insensitive {
            let path_lower = clean_path.to_ascii_lowercase();
            let prefix_lower = prefix.to_ascii_lowercase();
            if !path_lower.starts_with(&prefix_lower) {
                return None;
            }
            clean_path[prefix.len()..].to_owned()
        } else {
            clean_path.strip_prefix(&prefix)?.to_owned()
        }
    } else {
        clean_path
            .strip_prefix("./")
            .unwrap_or(&clean_path)
            .to_owned()
    };

    if rel.is_empty()
        || rel.starts_with('/')
        || rel.split('/').any(|seg| seg.is_empty() || seg == "..")
    {
        return None;
    }
    Some(rel)
}

fn tokenize_shell(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push(chars.next().unwrap());
                    } else {
                        cur.push(c);
                    }
                } else {
                    cur.push(c);
                }
            } else {
                cur.push(c);
            }
            continue;
        }

        match c {
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }

    if in_token {
        tokens.push(cur);
    }
    tokens
}

fn command_basename(tok: &str) -> String {
    let base = tok.rsplit(['/', '\\']).next().unwrap_or(tok);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base)
        .to_ascii_lowercase()
}

fn extract_bash_grep_pattern(cmd: &str) -> Option<String> {
    let tokens = tokenize_shell(cmd);
    if tokens.is_empty() {
        return None;
    }

    let first = command_basename(&tokens[0]);
    let arg_start = if matches!(first.as_str(), "rg" | "grep" | "egrep") {
        1
    } else if first == "git" && tokens.get(1).is_some_and(|t| t == "grep") {
        2
    } else {
        return None;
    };

    let args = &tokens[arg_start..];
    let mut i = 0;
    while i < args.len() {
        let tok = args[i].as_str();
        if tok == "-e" || tok == "--regexp" {
            return args.get(i + 1).filter(|s| !s.is_empty()).cloned();
        }
        if let Some(val) = tok.strip_prefix("--regexp=") {
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
        if let Some(val) = tok.strip_prefix("-e") {
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
        i += 1;
    }

    let mut after_double_dash = false;
    for tok in args {
        if !after_double_dash && tok == "--" {
            after_double_dash = true;
            continue;
        }
        if (after_double_dash || !tok.starts_with('-')) && !tok.is_empty() {
            return Some(tok.clone());
        }
    }

    None
}

fn extract_identifier(pattern: &str) -> Option<String> {
    let mut best: Option<&str> = None;
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let run = &pattern[start..i];
            if run.len() >= 3
                && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_')
                && best.is_none_or(|b| run.len() > b.len())
            {
                best = Some(run);
            }
        } else {
            i += 1;
        }
    }
    best.map(ToOwned::to_owned)
}

fn sanitize_session_id(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn session_state_path(repo_root: &Path, sanitized_sid: &str) -> PathBuf {
    repo_root
        .join(".facet")
        .join("hooks")
        .join(format!("{sanitized_sid}.json"))
}

fn increment_session_count(repo_root: &Path, sanitized_sid: &str) -> u64 {
    let path = session_state_path(repo_root, sanitized_sid);
    let prev = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<HookSessionState>(&s).ok())
        .map_or(0, |st| st.searches_since_facet);
    let next = prev.saturating_add(1);
    save_session_count(repo_root, sanitized_sid, next);
    next
}

fn save_session_count(repo_root: &Path, sanitized_sid: &str, count: u64) {
    let path = session_state_path(repo_root, sanitized_sid);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let state = HookSessionState {
        searches_since_facet: count,
    };
    if let Ok(json_text) = serde_json::to_string(&state) {
        let _ = std::fs::write(&path, json_text);
    }
}

fn format_read_context(result: &Value, min_tokens: usize) -> Option<String> {
    let file_tokens = result.get("file_tokens").and_then(Value::as_u64)? as usize;
    let file_lines = result
        .get("file_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let path = result.get("path").and_then(Value::as_str)?;
    let anchors = result.get("anchors").and_then(Value::as_array)?;

    if file_tokens < min_tokens || anchors.len() < 2 {
        return None;
    }

    let first_selector = anchors[0]
        .get("selector")
        .and_then(Value::as_str)
        .unwrap_or("symbol");

    let mut lines = Vec::with_capacity(anchors.len().min(15) + 2);
    lines.push(format!(
        "[facet] {path} is ~{file_tokens} tokens ({file_lines} lines); Facet indexes {} anchors.",
        anchors.len()
    ));
    lines.push(format!(
        "[facet] Prefer facet_mount(target: \"{path}#{first_selector}\") (writable, SSI-safe) and edit via facet_stage / facet_edit instead of rewriting the file."
    ));

    for item in anchors.iter().take(15) {
        let selector = item.get("selector").and_then(Value::as_str).unwrap_or("?");
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("Symbol");
        let tokens = item.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let line_part = match (
            item.get("start_line").and_then(Value::as_u64),
            item.get("end_line").and_then(Value::as_u64),
        ) {
            (Some(s), Some(e)) => format!(" L{s}-{e}"),
            _ => String::new(),
        };
        lines.push(format!(
            "[facet] - {selector} [{kind}]{line_part} ~{tokens} tok"
        ));
    }

    join_with_budget(lines, None, MAX_CONTEXT_CHARS)
}

fn format_search_lines(result: &Value, ident: &str) -> Option<Vec<String>> {
    let hits = result.get("hits").and_then(Value::as_array)?;
    if hits.is_empty() {
        return None;
    }
    let first_anchor = hits[0]
        .get("anchor")
        .and_then(Value::as_str)
        .unwrap_or(ident);
    let mut lines = Vec::with_capacity(hits.len() + 1);
    lines.push(format!(
        "[facet] Graph matches for `{ident}` — use facet_mount(target: \"{first_anchor}\") or facet_query(pattern: \"{ident}\") instead of grep + whole-file reads:"
    ));
    for hit in hits.iter().take(5) {
        let anchor = hit.get("anchor").and_then(Value::as_str).unwrap_or("?");
        let callers = hit.get("callers").and_then(Value::as_u64).unwrap_or(0);
        let tokens = hit.get("tokens").and_then(Value::as_u64).unwrap_or(0);
        let line_part = match (
            hit.get("start_line").and_then(Value::as_u64),
            hit.get("end_line").and_then(Value::as_u64),
        ) {
            (Some(s), Some(e)) => format!(" L{s}-{e}"),
            _ => String::new(),
        };
        lines.push(format!(
            "[facet] - {anchor}{line_part} ({callers} callers, ~{tokens} tok)"
        ));
    }
    Some(lines)
}

fn join_with_budget(lines: Vec<String>, tail: Option<&str>, max_chars: usize) -> Option<String> {
    let tail_reserve = tail.map_or(0, |t| t.len() + 1);
    let body_budget = max_chars.saturating_sub(tail_reserve);
    let mut out = String::new();

    for line in lines {
        let needed = if out.is_empty() {
            line.len()
        } else {
            line.len() + 1
        };
        if out.len() + needed > body_budget {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }

    if let Some(t) = tail {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(t);
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn build_hook_output_json(event_name: &str, additional_context: &str) -> String {
    serde_json::to_string(&json!({
        "hookSpecificOutput": {
            "hookEventName": event_name,
            "additionalContext": additional_context,
        }
    }))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        build_hook_output_json, extract_bash_grep_pattern, extract_identifier,
        relativize_paths_str, sanitize_session_id,
    };
    use serde_json::Value;

    #[test]
    fn extracts_longest_valid_identifier_from_patterns() {
        assert_eq!(
            extract_identifier("compute_invoice_total\\("),
            Some("compute_invoice_total".to_owned())
        );
        assert_eq!(
            extract_identifier("fn.*PolyglotGraph::apply_file_deltas"),
            Some("apply_file_deltas".to_owned())
        );
        assert_eq!(extract_identifier("123456"), None);
        assert_eq!(extract_identifier("ab"), None);
        assert_eq!(extract_identifier("_ok"), Some("_ok".to_owned()));
        assert_eq!(
            extract_identifier("123abc foo_bar"),
            Some("foo_bar".to_owned())
        );
    }

    #[test]
    fn parses_bash_grep_commands_and_ignores_non_grep_commands() {
        assert_eq!(
            extract_bash_grep_pattern("rg -n 'computeInvoiceTotal' src/"),
            Some("computeInvoiceTotal".to_owned())
        );
        assert_eq!(
            extract_bash_grep_pattern(r#"grep -rn -e "handle_rpc" crates/"#),
            Some("handle_rpc".to_owned())
        );
        assert_eq!(
            extract_bash_grep_pattern("git grep --regexp=apply_file_deltas"),
            Some("apply_file_deltas".to_owned())
        );
        assert_eq!(
            extract_bash_grep_pattern("git grep -i PolyglotGraph"),
            Some("PolyglotGraph".to_owned())
        );
        assert_eq!(
            extract_bash_grep_pattern("egrep -l \"foo_bar\" src/"),
            Some("foo_bar".to_owned())
        );
        assert_eq!(extract_bash_grep_pattern("cargo test --workspace"), None);
        assert_eq!(extract_bash_grep_pattern("git status"), None);
    }

    #[test]
    fn relativizes_windows_and_posix_paths_and_rejects_outside_repo() {
        assert_eq!(
            relativize_paths_str(r"D:\Facet\src\core\calc.ts", r"d:\facet", true),
            Some("src/core/calc.ts".to_owned())
        );
        assert_eq!(
            relativize_paths_str(r"C:\other\file.ts", r"D:\facet", true),
            None
        );
        assert_eq!(
            relativize_paths_str("/home/dev/repo/src/app.ts", "/home/dev/repo", false),
            Some("src/app.ts".to_owned())
        );
        assert_eq!(
            relativize_paths_str("/home/dev/other/app.ts", "/home/dev/repo", false),
            None
        );
        assert_eq!(
            relativize_paths_str("./src/app.ts", "/home/dev/repo", false),
            Some("src/app.ts".to_owned())
        );
        assert_eq!(
            relativize_paths_str("../secret.ts", "/home/dev/repo", false),
            None
        );
    }

    #[test]
    fn sanitizes_session_ids_safely() {
        assert_eq!(
            sanitize_session_id("../sess_123-abc/../../evil"),
            Some("sess_123-abcevil".to_owned())
        );
        assert_eq!(sanitize_session_id("///..."), None);
    }

    #[test]
    fn formats_valid_claude_hook_output_json_line() {
        let line = build_hook_output_json("PreToolUse", "[facet] hello");
        assert!(!line.contains('\n'));
        let parsed: Value = serde_json::from_str(&line).expect("valid json");
        assert_eq!(parsed["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(
            parsed["hookSpecificOutput"]["additionalContext"],
            "[facet] hello"
        );
    }
}
