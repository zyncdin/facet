use std::path::Path;

pub const RULES_START: &str = "<!-- facet:start -->";
pub const RULES_END: &str = "<!-- facet:end -->";
pub const GITIGNORE_START: &str = "# facet:start";
pub const GITIGNORE_END: &str = "# facet:end";

const MDC_FRONTMATTER: &str =
    "---\ndescription: Prefer Facet MCP slices over reading full files\nalwaysApply: true\n---";

const GITIGNORE_BLOCK: &str =
    "# facet:start\n# Facet local index cache & transaction state\n.facet/\n# facet:end";

/// Outcome of ensuring `.facet/` is listed in `.gitignore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitignoreOutcome {
    Added,
    /// The ignore block is already there as it would be written: nothing changed.
    Unchanged,
    AlreadyIgnored,
    NotGitRepo,
}

/// Marker-delimited agent instruction block injected into `AGENTS.md`, `CLAUDE.md`,
/// and `.cursor/rules/facet.mdc`.
#[must_use]
pub fn rules_block() -> String {
    format!(
        "{RULES_START}\n\
## Facet MCP: prefer slices over full files\n\n\
This repository is wired with the `facet` MCP server. Prefer Facet slices over reading or grepping full files:\n\n\
1. **Discover** with `facet_query` (`pattern` or `trace_target`) instead of grepping or opening whole files: it finds names first, then text inside code (`text_hits`, each with its line and anchor).\n\
2. **Read** with `facet_mount` (route, symbol, `model:`/`event:`/`job:`/`sql:`/`file:` target, `targets`, natural-language `intent`, or `diff_ref`) to mount one compact cross-layer slice. The response says how complete it is: `files` lists what else lives in each file, `omitted_frontier` the closest of what did not fit the budget (`omitted_more` counts the rest), `unresolved_refs` what the linker could not follow, and `unresolved_unchecked` the files it could not check. Pull anything you need with `facet_expand`; read a file directly only for what those fields point at.\n\
3. **Edit one thing** with `facet_patch` (`target` + `replace: [{{ old, new }}]` or `new_body`): one call mounts, verifies and commits. `old` has to occur exactly once in what is edited; `{{ old, new, all: true }}` replaces every occurrence. Add `compiler_check: true` (also accepted by `facet_stage` and `facet_edit`) to compile the result with `cargo check` or `tsc` first: nothing is written unless it passes.\n\
4. **Edit several things** with `facet_stage` and patches `{{ id, replace: [{{ old, new }}] }}` or `{{ id, new_body }}`, where `id` is the slice id (`a3`), the anchor URI, or the selector. Staging is cumulative: each call adds to what is staged, and a later patch on an anchor edits the earlier result. Pass `reset: true` to start over. Add a symbol next to one in the slice with `new_blocks: [{{ anchor, insert_after, body }}]`. Finish with `facet_commit`, or pass `auto_commit: true`. Use `facet_edit` (`create`/`write`/`replace`/`delete`/`rename`) for new files, docs, config, or anything outside mounted anchors, so every write stays inside the same transaction rules.\n\
5. **Follow `next_step`**: every write response says what to call next and previews the pending `diff`. On `EXPANSION_REQUIRED` the broken callers are already added to your transaction under the ids in the response: patch them and commit. On `SSI_CONFLICT` call `facet_rebase`. Never edit `[readonly:*]` anchors. Abandon with `facet_abort`; revert a commit with `facet_undo`.\n\
{RULES_END}"
    )
}

/// Replaces an existing marker-delimited block in-place or appends it separated by a blank line.
/// Preserves CRLF line endings when `existing` uses them.
#[must_use]
pub fn upsert_marker_block(existing: &str, start: &str, end: &str, block: &str) -> String {
    let nl = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let normalized_block = block
        .replace("\r\n", "\n")
        .trim_end_matches('\n')
        .replace('\n', nl);

    if let Some((start_idx, end_after)) = find_marker_span(existing, start, end) {
        let before = &existing[..start_idx];
        let after = &existing[end_after..];
        let mut out =
            String::with_capacity(before.len() + normalized_block.len() + after.len() + 2);
        out.push_str(before);
        out.push_str(&normalized_block);
        out.push_str(after);
        if !out.ends_with('\n') {
            out.push_str(nl);
        }
        return out;
    }

    if existing.trim().is_empty() {
        return format!("{normalized_block}{nl}");
    }

    let trimmed_before = trim_trailing_newlines(existing);
    format!("{trimmed_before}{nl}{nl}{normalized_block}{nl}")
}

/// Strips a marker-delimited block and the one blank separator line adjacent to it.
/// Returns `None` if the markers are not present.
#[must_use]
pub fn strip_marker_block(existing: &str, start: &str, end: &str) -> Option<String> {
    let (start_idx, end_after) = find_marker_span(existing, start, end)?;
    let before = &existing[..start_idx];
    let after_raw = &existing[end_after..];
    let after = strip_one_leading_newline(after_raw);

    if before.trim().is_empty() && after.trim().is_empty() {
        return Some(String::new());
    }

    if after.trim().is_empty() {
        let cleaned_before = strip_one_blank_line_end(before);
        return Some(cleaned_before.to_owned());
    }

    if before.trim().is_empty() {
        let cleaned_after = strip_one_leading_newline(after);
        return Some(cleaned_after.to_owned());
    }

    let cleaned_before = strip_one_blank_line_end(before);
    let mut out = String::with_capacity(cleaned_before.len() + after.len());
    out.push_str(cleaned_before);
    out.push_str(after);
    Some(out)
}

/// Injects or refreshes the Facet MCP rules block in `path`.
/// Returns `Ok(true)` if the file was created or modified, `Ok(false)` if already up to date.
pub fn upsert_rules_file(path: &Path, mdc_frontmatter: bool) -> Result<bool, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }

    let existing = if path.is_file() {
        Some(std::fs::read_to_string(path).map_err(|e| e.to_string())?)
    } else {
        None
    };

    let seed = match &existing {
        Some(text) => text.clone(),
        None if mdc_frontmatter => format!("{MDC_FRONTMATTER}\n"),
        None => String::new(),
    };

    let updated = upsert_marker_block(&seed, RULES_START, RULES_END, &rules_block());
    if existing.as_deref() == Some(updated.as_str()) {
        return Ok(false);
    }

    std::fs::write(path, updated).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Removes the Facet MCP rules block from `path`, deleting the file if nothing meaningful remains.
/// Returns `Ok(true)` if the file was modified or removed.
pub fn remove_rules_file(path: &Path, mdc_frontmatter: bool) -> Result<bool, String> {
    if !path.is_file() {
        return Ok(false);
    }

    let existing = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let Some(remainder) = strip_marker_block(&existing, RULES_START, RULES_END) else {
        return Ok(false);
    };

    let normalized = remainder.replace("\r\n", "\n");
    let only_frontmatter = mdc_frontmatter && normalized.trim() == MDC_FRONTMATTER.trim();
    if remainder.trim().is_empty() || only_frontmatter {
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
    } else {
        std::fs::write(path, remainder).map_err(|e| e.to_string())?;
    }

    Ok(true)
}

/// Adds a marker-delimited `.facet/` ignore block to `.gitignore` when inside a Git repository.
pub fn upsert_gitignore(repo_root: &Path) -> Result<GitignoreOutcome, String> {
    if !repo_root.join(".git").exists() {
        return Ok(GitignoreOutcome::NotGitRepo);
    }

    let path = repo_root.join(".gitignore");
    let existing = if path.is_file() {
        std::fs::read_to_string(&path).map_err(|e| e.to_string())?
    } else {
        String::new()
    };

    let outside_block = strip_marker_block(&existing, GITIGNORE_START, GITIGNORE_END)
        .unwrap_or_else(|| existing.clone());
    if outside_block.lines().any(|line| {
        matches!(
            line.trim(),
            ".facet" | ".facet/" | "/.facet" | "/.facet/" | ".facet/**"
        )
    }) {
        return Ok(GitignoreOutcome::AlreadyIgnored);
    }

    let updated = upsert_marker_block(&existing, GITIGNORE_START, GITIGNORE_END, GITIGNORE_BLOCK);
    if updated == existing {
        return Ok(GitignoreOutcome::Unchanged);
    }
    std::fs::write(&path, updated).map_err(|e| e.to_string())?;
    Ok(GitignoreOutcome::Added)
}

/// Strips the marker-delimited `.facet/` block from `.gitignore`, deleting `.gitignore` if empty.
pub fn remove_gitignore_block(repo_root: &Path) -> Result<bool, String> {
    let path = repo_root.join(".gitignore");
    if !path.is_file() {
        return Ok(false);
    }

    let existing = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let Some(remainder) = strip_marker_block(&existing, GITIGNORE_START, GITIGNORE_END) else {
        return Ok(false);
    };

    if remainder.trim().is_empty() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    } else {
        std::fs::write(&path, remainder).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

fn find_marker_span(text: &str, start: &str, end: &str) -> Option<(usize, usize)> {
    let start_idx = text.find(start)?;
    let search_from = start_idx + start.len();
    let rel_end = text[search_from..].find(end)?;
    let end_after = search_from + rel_end + end.len();
    Some((start_idx, end_after))
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

fn strip_one_leading_newline(text: &str) -> &str {
    if let Some(rest) = text.strip_prefix("\r\n") {
        rest
    } else if let Some(rest) = text.strip_prefix('\n') {
        rest
    } else {
        text
    }
}

fn strip_one_blank_line_end(text: &str) -> &str {
    if let Some(rest) = text.strip_suffix("\r\n\r\n") {
        // Keep one trailing CRLF from the preceding line.
        &text[..rest.len() + 2]
    } else if let Some(rest) = text.strip_suffix("\n\n") {
        // Keep one trailing LF from the preceding line.
        &text[..rest.len() + 1]
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::{
        remove_gitignore_block, remove_rules_file, rules_block, strip_marker_block,
        upsert_gitignore, upsert_marker_block, upsert_rules_file, GitignoreOutcome, RULES_END,
        RULES_START,
    };

    #[test]
    fn marker_block_is_idempotent_and_preserves_surrounding_content_and_crlf() {
        let block = rules_block();
        let initial = "# Team Rules\n\nKeep commits small.\n";
        let once = upsert_marker_block(initial, RULES_START, RULES_END, &block);
        let twice = upsert_marker_block(&once, RULES_START, RULES_END, &block);
        assert_eq!(once, twice);
        assert_eq!(twice.matches(RULES_START).count(), 1);
        assert!(twice.contains("# Team Rules"));
        assert!(twice.contains("Keep commits small."));

        // Content before and after an existing block survives replacement.
        let sandwiched = format!("# Top\n\n{RULES_START}\nold\n{RULES_END}\n\n# Bottom\n");
        let replaced = upsert_marker_block(&sandwiched, RULES_START, RULES_END, &block);
        assert!(replaced.starts_with("# Top\n\n"));
        assert!(replaced.ends_with("\n\n# Bottom\n"));
        assert!(!replaced.contains("\nold\n"));

        // Stripping restores the original text cleanly.
        let restored = strip_marker_block(&once, RULES_START, RULES_END).expect("stripped");
        assert_eq!(restored, initial);

        // CRLF line endings are preserved.
        let crlf_initial = "# Team Rules\r\n\r\nKeep commits small.\r\n";
        let crlf_with = upsert_marker_block(crlf_initial, RULES_START, RULES_END, &block);
        assert!(crlf_with.contains("\r\n<!-- facet:start -->\r\n"));
        let stripped_crlf =
            strip_marker_block(&crlf_with, RULES_START, RULES_END).expect("stripped crlf");
        assert_eq!(stripped_crlf, crlf_initial);
    }

    #[test]
    fn mdc_rules_file_creates_with_frontmatter_and_deletes_on_remove() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mdc = dir.path().join(".cursor").join("rules").join("facet.mdc");

        assert!(upsert_rules_file(&mdc, true).expect("create mdc"));
        let content = std::fs::read_to_string(&mdc).expect("read mdc");
        assert!(content.starts_with("---\ndescription:"));
        assert!(content.contains("alwaysApply: true"));
        assert!(content.contains(RULES_START));

        assert!(!upsert_rules_file(&mdc, true).expect("idempotent mdc"));
        assert!(remove_rules_file(&mdc, true).expect("remove mdc"));
        assert!(
            !mdc.exists(),
            "mdc file with only facet frontmatter should be deleted"
        );
    }

    #[test]
    fn gitignore_handles_non_git_already_ignored_idempotent_add_and_remove() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            upsert_gitignore(dir.path()).expect("non-git"),
            GitignoreOutcome::NotGitRepo
        );

        std::fs::create_dir(dir.path().join(".git")).expect("create .git");
        std::fs::write(dir.path().join(".gitignore"), "/target/\n/.facet/\n").expect("write");
        assert_eq!(
            upsert_gitignore(dir.path()).expect("already ignored"),
            GitignoreOutcome::AlreadyIgnored
        );

        std::fs::remove_file(dir.path().join(".gitignore")).expect("remove");
        assert_eq!(
            upsert_gitignore(dir.path()).expect("add first"),
            GitignoreOutcome::Added
        );
        assert_eq!(
            upsert_gitignore(dir.path()).expect("add second"),
            GitignoreOutcome::Unchanged
        );
        let gi = std::fs::read_to_string(dir.path().join(".gitignore")).expect("read .gitignore");
        assert_eq!(gi.matches("# facet:start").count(), 1);
        assert!(gi.contains(".facet/"));

        assert!(remove_gitignore_block(dir.path()).expect("remove block"));
        assert!(!dir.path().join(".gitignore").exists());
    }
}
