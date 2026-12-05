use facet_core::AnchorUri;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use crate::index::{GraphNode, PolyglotGraph};

/// Changed line ranges extracted from `git diff --unified=0` for a single file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiffHunks {
    pub rel_path: String,
    /// 1-based inclusive `(start_line, end_line)` changed ranges in the working tree / target ref.
    pub line_ranges: Vec<(usize, usize)>,
}

/// Summary returned when resolving a `git diff` into exact modified CST anchors.
#[derive(Debug, Clone)]
pub struct DiffSliceSeeds {
    pub diff_label: String,
    pub changed_files: Vec<String>,
    pub anchors: Vec<AnchorUri>,
}

/// Parses `git diff --unified=0` stdout into per-file changed 1-based inclusive line ranges.
#[must_use]
pub fn parse_unified_zero_diff(raw_diff: &str) -> Vec<FileDiffHunks> {
    let mut by_file: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    let mut current_file: Option<String> = None;

    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let clean = rest.trim().replace('\\', "/");
            current_file = Some(clean.clone());
            by_file.entry(clean).or_default();
            continue;
        }
        if line.starts_with("+++ /dev/null") {
            current_file = None;
            continue;
        }
        if let Some(hunk_rest) = line.strip_prefix("@@ ") {
            if let Some(file) = &current_file {
                if let Some(plus_idx) = hunk_rest.find('+') {
                    let after_plus = &hunk_rest[plus_idx + 1..];
                    let spec = after_plus
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_end_matches("@@");
                    let (start_s, count_s) = spec.split_once(',').unwrap_or((spec, "1"));
                    if let Ok(start) = start_s.parse::<usize>() {
                        let count = count_s.parse::<usize>().unwrap_or(1);
                        let start_1 = start.max(1);
                        let end_1 = if count == 0 {
                            start_1
                        } else {
                            start_1 + count - 1
                        };
                        by_file
                            .entry(file.clone())
                            .or_default()
                            .push((start_1, end_1));
                    }
                }
            }
        }
    }

    by_file
        .into_iter()
        .map(|(rel_path, line_ranges)| FileDiffHunks {
            rel_path,
            line_ranges,
        })
        .collect()
}

/// Runs `git diff --unified=0` against `diff_ref` (or uncommitted working tree + staged
/// changes against `HEAD` when `diff_ref` is `None`) and resolves every modified line range
/// directly to its tightest overlapping CST `@anchor` in `graph` (excluding untouched siblings).
pub fn resolve_git_diff_anchors(
    repo_root: &Path,
    graph: &PolyglotGraph,
    diff_ref: Option<&str>,
) -> Result<DiffSliceSeeds, String> {
    let label = diff_ref.unwrap_or("working-tree").to_owned();
    let mut cmd = Command::new("git");
    cmd.arg("diff")
        .arg("--unified=0")
        .arg("--no-color")
        .current_dir(repo_root);
    if let Some(r) = diff_ref {
        if !r.trim().is_empty() {
            cmd.arg(r.trim());
        }
    } else {
        // Include both staged and unstaged changes relative to HEAD when HEAD exists.
        let head_ok = Command::new("git")
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(repo_root)
            .output()
            .is_ok_and(|o| o.status.success());
        if head_ok {
            cmd.arg("HEAD");
        }
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run `git diff`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`git diff` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }

    let raw_diff = String::from_utf8_lossy(&out.stdout);
    let mut file_hunks = parse_unified_zero_diff(&raw_diff);

    // When slicing the uncommitted working tree, also include untracked indexable files!
    if diff_ref.is_none() {
        if let Ok(untracked_out) = Command::new("git")
            .args(["ls-files", "--others", "--exclude-standard"])
            .current_dir(repo_root)
            .output()
        {
            if untracked_out.status.success() {
                for line in String::from_utf8_lossy(&untracked_out.stdout).lines() {
                    let rel = line.trim().replace('\\', "/");
                    if !rel.is_empty() && !file_hunks.iter().any(|h| h.rel_path == rel) {
                        file_hunks.push(FileDiffHunks {
                            rel_path: rel,
                            line_ranges: vec![(1, usize::MAX / 2)],
                        });
                    }
                }
            }
        }
    }

    let mut changed_files = Vec::new();
    let mut selected: BTreeSet<AnchorUri> = BTreeSet::new();

    for fh in file_hunks {
        let nodes_in_file: Vec<&GraphNode> = graph
            .nodes
            .values()
            .map(std::sync::Arc::as_ref)
            .filter(|n| n.file_path == fh.rel_path)
            .collect();
        if nodes_in_file.is_empty() {
            continue;
        }
        changed_files.push(fh.rel_path.clone());

        let Some(src) = graph.read_file_text(&fh.rel_path) else {
            continue;
        };
        let line_starts = compute_line_starts(&src);

        for (start_line, end_line) in fh.line_ranges {
            let byte_start = line_to_byte(&line_starts, src.len(), start_line);
            let byte_end =
                line_to_byte(&line_starts, src.len(), end_line.saturating_add(1)).max(byte_start);

            let overlapping: Vec<&GraphNode> = nodes_in_file
                .iter()
                .copied()
                .filter(|n| n.byte_span.start <= byte_end && n.byte_span.end >= byte_start)
                .collect();

            // Prefer fine-grained inner anchors (e.g. a specific route link or factory method)
            // over their enclosing outer container (e.g. `consoleRoutes` or `createAccountsService`)
            // so untouched sibling methods do not bloat the diff slice!
            for node in &overlapping {
                let has_more_specific_child = overlapping.iter().any(|other| {
                    other.anchor != node.anchor
                        && other.byte_span.start >= node.byte_span.start
                        && other.byte_span.end <= node.byte_span.end
                        && (other.byte_span.end - other.byte_span.start)
                            < (node.byte_span.end - node.byte_span.start)
                });
                if !has_more_specific_child {
                    selected.insert(node.anchor.clone());
                }
            }
        }
    }

    Ok(DiffSliceSeeds {
        diff_label: label,
        changed_files,
        anchors: selected.into_iter().collect(),
    })
}

fn compute_line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn line_to_byte(line_starts: &[usize], total_len: usize, one_based_line: usize) -> usize {
    if one_based_line <= 1 {
        return 0;
    }
    line_starts
        .get(one_based_line - 1)
        .copied()
        .unwrap_or(total_len)
}

#[cfg(test)]
mod tests {
    use super::{parse_unified_zero_diff, resolve_git_diff_anchors};
    use crate::PolyglotGraph;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::process::Command;

    #[test]
    fn parses_unified_zero_hunks_cleanly() {
        let diff = r#"diff --git a/src/a.ts b/src/a.ts
index 111..222 100644
--- a/src/a.ts
+++ b/src/a.ts
@@ -4,0 +5,3 @@ export function alpha() {
+  const x = 1;
+  const y = 2;
+  return x + y;
@@ -20 +23 @@ export function beta() {
-  return 0;
+  return 1;
"#;
        let parsed = parse_unified_zero_diff(diff);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].rel_path, "src/a.ts");
        assert_eq!(parsed[0].line_ranges, vec![(5, 7), (23, 23)]);
    }

    #[test]
    fn resolves_only_mutated_factory_method_from_real_git_diff() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).expect("mkdir");
        let svc_path = root.join("src/accounts.ts");
        std::fs::write(
            &svc_path,
            r#"export function createAccountsService() {
  return {
    async addTaxId(v: string) {
      return v.trim()
    },
    async deleteTaxId(id: string) {
      return id
    },
  }
}
"#,
        )
        .expect("write");

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {:?} failed", args);
        };
        git(&["init"]);
        git(&["config", "user.email", "test@facet.local"]);
        git(&["config", "user.name", "Facet"]);
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        // Edit ONLY `deleteTaxId`, leaving `addTaxId` untouched!
        std::fs::write(
            &svc_path,
            r#"export function createAccountsService() {
  return {
    async addTaxId(v: string) {
      return v.trim()
    },
    async deleteTaxId(id: string) {
      return id.trim()
    },
  }
}
"#,
        )
        .expect("edit");

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::index_directory(root, &policy).expect("graph");
        let seeds = resolve_git_diff_anchors(root, &graph, None).expect("diff seeds");

        assert_eq!(seeds.changed_files, vec!["src/accounts.ts"]);
        assert_eq!(seeds.anchors.len(), 1);
        assert_eq!(
            seeds.anchors[0].selector(),
            "createAccountsService.deleteTaxId"
        );
    }
}
