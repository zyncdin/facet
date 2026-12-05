use serde::{Deserialize, Serialize};

use crate::access::AccessMode;
use crate::anchor::{AnchorUri, StructuralHash};
use crate::error::OutcomeStatus;
use crate::predicate::PredicateDiff;

/// Single surgical search/replace operation scoped strictly to one anchor body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextReplace {
    pub old: String,
    pub new: String,
    /// Replace every occurrence of `old`. Without it `old` has to occur exactly once, so an
    /// edit cannot land somewhere its author did not look.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// Mutation payload for an existing slice anchor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnchorEdit {
    /// Surgical search/replace pairs inside the anchor body (preferred for large functions).
    Replace(Vec<TextReplace>),
    /// Full replacement of the anchor body.
    FullBody(String),
    /// Delete the anchored symbol (fails closed if external callers still depend on it).
    Delete,
}

/// Wire patch submitted to `facet_stage` or `facet_patch`.
///
/// Inside an active `tx_id`, anchor identity and snapshot hash are bound server-side,
/// so `expected_hash` is optional and omitted by default in MCP calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnchorPatch {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Vec<TextReplace>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_body: Option<String>,
    #[serde(default)]
    pub delete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_hash: Option<StructuralHash>,
}

impl AnchorPatch {
    /// Converts wire fields into a validated [`AnchorEdit`].
    pub fn into_edit(self) -> Result<(String, AnchorEdit, Option<StructuralHash>), String> {
        let id = self.id;
        let expected_hash = self.expected_hash;
        if self.delete {
            return Ok((id, AnchorEdit::Delete, expected_hash));
        }
        match (self.replace, self.new_body) {
            (Some(reps), None) if !reps.is_empty() => {
                Ok((id, AnchorEdit::Replace(reps), expected_hash))
            }
            (None, Some(body)) => Ok((id, AnchorEdit::FullBody(body), expected_hash)),
            (Some(_), Some(_)) => {
                Err("specify either `replace` or `new_body`, not both".to_owned())
            }
            _ => Err(
                "patch must specify non-empty `replace`, `new_body`, or `delete: true`".to_owned(),
            ),
        }
    }
}

/// Specification for inserting a brand-new symbol or file inside a slice transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBlockSpec {
    pub anchor: AnchorUri,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insert_after: Option<String>,
    pub body: String,
}

/// Whole-file transactional operation executed inside MVCC/SSI (`facet_edit` / `facet_stage`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileOp {
    Create {
        path: String,
        content: String,
    },
    Write {
        path: String,
        content: String,
    },
    Replace {
        path: String,
        replace: Vec<TextReplace>,
    },
    Delete {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
}

/// Request payload for `facet_stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageRequest {
    pub tx_id: String,
    #[serde(default)]
    pub patches: Vec<AnchorPatch>,
    #[serde(default)]
    pub new_blocks: Vec<NewBlockSpec>,
    #[serde(default = "default_true")]
    pub verify: bool,
    #[serde(default)]
    pub run_tests: bool,
    #[serde(default)]
    pub auto_commit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalChangeKind {
    Modified,
    SynthesizedMigration,
    Created,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedFile {
    pub path: String,
    pub change_kind: PhysicalChangeKind,
    pub imports_reconciled: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Hint,
}

/// Condensed 1-line anchor-relative compiler or linter diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_id: Option<String>,
    pub anchor: AnchorUri,
    pub severity: DiagnosticSeverity,
    pub code: String,
    pub offset_line: usize,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Automatically projected external caller anchor returned under `EXPANSION_REQUIRED`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandedAnchor {
    pub id: String,
    pub anchor: AnchorUri,
    pub access_mode: AccessMode,
    pub hash: StructuralHash,
    pub diagnostic: DiagnosticItem,
    pub slice_block: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConflictKind {
    WriteWrite,
    DangerousStructure,
    PredicateWriteSkew,
    ExternalHumanEdit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AffectedBoundaryAnchor {
    pub id: String,
    pub anchor: AnchorUri,
    pub previous_hash: StructuralHash,
    pub current_hash: StructuralHash,
    pub signature_diff: String,
}

/// Structured explanation of an SSI or write-write collision with exact rebase guidance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictWitness {
    pub tx_id: String,
    pub conflict_kind: ConflictKind,
    pub conflicting_tx: String,
    pub conflicting_lsn: u64,
    #[serde(default)]
    pub violated_predicates: Vec<PredicateDiff>,
    #[serde(default)]
    pub affected_anchors: Vec<AffectedBoundaryAnchor>,
    pub recommended_action: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TestRunStatus {
    TestPassed,
    TestFailed,
    NoLinkedTests,
    RunnerTimeout,
    /// Linked test files exist, but none is in a language a test runner here covers.
    NoRunner,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestFailureItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_id: Option<String>,
    pub test_name: String,
    pub offset_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received: Option<String>,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_anchor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunResponse {
    pub status: TestRunStatus,
    pub tx_id: String,
    pub runner: String,
    pub passed: usize,
    pub failed: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub failures: Vec<TestFailureItem>,
    /// Linked test files that were not run because no test runner here covers their language.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
}

/// Unified response emitted by `facet_stage`, `facet_patch`, and `facet_commit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageResponse {
    pub status: OutcomeStatus,
    pub tx_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_lsn: Option<u64>,
    #[serde(default)]
    pub physical_files_impacted: Vec<ImpactedFile>,
    #[serde(default)]
    pub diagnostics: Vec<DiagnosticItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_summary: Option<TestRunResponse>,
    #[serde(default)]
    pub auto_expanded_anchors: Vec<ExpandedAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_witness: Option<ConflictWitness>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Applies a sequence of unique surgical search/replace edits strictly within `body`.
pub fn apply_surgical_replaces(
    anchor_label: &str,
    body: &str,
    replaces: &[TextReplace],
) -> Result<String, crate::error::FacetError> {
    let mut current = body.to_owned();
    for (idx, rep) in replaces.iter().enumerate() {
        if rep.old.is_empty() {
            return Err(crate::error::FacetError::SurgicalReplaceFailed {
                anchor: anchor_label.to_owned(),
                reason: format!("replace[{idx}].old cannot be empty"),
            });
        }
        // An edit takes the line endings of the text it lands in: one written with `\n` line
        // breaks applies to text that uses `\r\n`, and the other way round.
        let in_line_endings_of_text = |edit: &str| {
            let unix = edit.replace("\r\n", "\n");
            if current.contains("\r\n") {
                unix.replace('\n', "\r\n")
            } else {
                unix
            }
        };
        let old = if current.contains(&rep.old) {
            rep.old.clone()
        } else {
            in_line_endings_of_text(&rep.old)
        };
        let new = in_line_endings_of_text(&rep.new);
        let matches: Vec<_> = current.match_indices(&old).collect();
        match matches.len() {
            found if found > 0 && rep.all => current = current.replace(&old, &new),
            0 => {
                let mut reason = format!("replace[{idx}].old not found inside anchor body");
                if let Some(columns) = columns_too_deep(&current, &old) {
                    reason.push_str(&format!(
                        ": it is indented {columns} columns deeper than the body. An anchor is shown, and edited, without the indentation of its place in the file"
                    ));
                }
                return Err(crate::error::FacetError::SurgicalReplaceFailed {
                    anchor: anchor_label.to_owned(),
                    reason,
                });
            }
            1 => {
                let (pos, _) = matches[0];
                let mut next = String::with_capacity(current.len() - old.len() + new.len());
                next.push_str(&current[..pos]);
                next.push_str(&new);
                next.push_str(&current[pos + old.len()..]);
                current = next;
            }
            n => {
                return Err(crate::error::FacetError::SurgicalReplaceFailed {
                    anchor: anchor_label.to_owned(),
                    reason: format!(
                        "replace[{idx}].old matched {n} times inside anchor; add surrounding lines for uniqueness, or pass `all: true` to replace every one"
                    ),
                });
            }
        }
    }
    Ok(current)
}

/// By how many columns every line of `old` has to lose its indentation for `old` to occur in
/// `body`: the mark of text that was copied out of the file, where an anchor nested in another
/// is indented, and not out of the slice.
fn columns_too_deep(body: &str, old: &str) -> Option<usize> {
    let is_blank = |line: &str| line.trim().is_empty();
    let indent_of = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let deepest = old
        .split('\n')
        .filter(|line| !is_blank(line))
        .map(indent_of)
        .min()?;
    (1..=deepest).find(|&columns| {
        let dedented: Vec<&str> = old
            .split('\n')
            .map(|line| {
                if is_blank(line) {
                    line
                } else {
                    &line[columns..]
                }
            })
            .collect();
        body.contains(&dedented.join("\n"))
    })
}

#[cfg(test)]
mod tests {
    use super::{apply_surgical_replaces, TextReplace};

    #[test]
    fn surgical_replace_succeeds_for_unique_match() {
        let src = "fn add(a: i32, b: i32) -> i32 {\n    a + b\n}";
        let out = apply_surgical_replaces(
            "a1",
            src,
            &[TextReplace {
                old: "a + b".to_owned(),
                new: "a.saturating_add(b)".to_owned(),
                all: false,
            }],
        )
        .expect("unique replacement");
        assert!(out.contains("a.saturating_add(b)"));
    }

    #[test]
    fn surgical_replace_rejects_ambiguous_match() {
        let src = "let x = 1;\nlet y = 1;\n";
        let err = apply_surgical_replaces(
            "a1",
            src,
            &[TextReplace {
                old: "= 1;".to_owned(),
                new: "= 2;".to_owned(),
                all: false,
            }],
        );
        assert!(err.is_err());
    }

    #[test]
    fn a_replace_indented_like_the_file_is_told_how_far_off_it_is() {
        let body = "fn bump(&mut self) {\n    self.hits += 1;\n}";
        let replace = |old: &str| {
            let edit = TextReplace {
                old: old.to_owned(),
                new: String::new(),
                all: false,
            };
            apply_surgical_replaces("a1", body, &[edit])
                .expect_err("the text is not in the body")
                .to_string()
        };

        // Each line sits four columns deeper than in the body, blank lines aside.
        let said = replace("    fn bump(&mut self) {\n        self.hits += 1;\n    }");
        assert!(said.contains("4 columns deeper"), "{said}");
        // The least indentation that makes one line fit is the one reported.
        let said = replace("          self.hits += 1;");
        assert!(said.contains("6 columns deeper"), "{said}");
        // Text that is not there at any indentation is only not found.
        let said = replace("    self.misses += 1;");
        assert!(said.ends_with("not found inside anchor body"), "{said}");
    }

    #[test]
    fn a_replace_marked_all_changes_every_occurrence() {
        let body = "let a = total(x);\nlet b = total(y);\n";
        let every = |old: &str| TextReplace {
            old: old.to_owned(),
            new: "sum(".to_owned(),
            all: true,
        };

        let edited = apply_surgical_replaces("a1", body, &[every("total(")]).expect("applies");
        assert_eq!(edited, "let a = sum(x);\nlet b = sum(y);\n");

        // What it replaces still has to be there.
        let said = apply_surgical_replaces("a1", body, &[every("count(")])
            .expect_err("the text is not in the body")
            .to_string();
        assert!(said.contains("not found"), "{said}");
    }
}
