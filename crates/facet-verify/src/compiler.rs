use facet_core::PhysicalChangeKind;
use facet_core::{
    AccessMode, AnchorUri, DiagnosticItem, DiagnosticSeverity, ExpandedAnchor, OutcomeStatus,
    SliceBlock, SliceDocument, SliceHeader, SliceMode, SliceReason, StageResponse, StructuralHash,
};
use facet_cst::literals::LiteralSyntax;
use facet_cst::parse_file;
use facet_cst::splice::extract_dedented_block;
use facet_graph::PolyglotGraph;
use facet_lens::putback::PutbackFileChange;
use facet_lens::{file_anchor, ProjectedSlice};
use facet_policy::PolicyEngine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::context::TxVerifyContext;
use crate::expand::ExpansionAnalysis;
use crate::shadow::{shadow_home, write_if_changed, ShadowWorkspace};
use crate::test_runner::{run_with_timeout, CancelScope, RunFailure};

/// Parsed raw compiler diagnostic from `tsc --noEmit` or `cargo check --message-format=json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCompilerDiag {
    pub file_path: String,
    pub line: usize,
    pub column: usize,
    pub code: String,
    pub message: String,
}

/// How a requested compiler check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilerCheckOutcome {
    /// The compiler ran on the staged result and reported no errors.
    Passed,
    /// The compiler ran and reported errors.
    Failed,
    /// No staged file belongs to a project this check can compile.
    NotApplicable,
    /// The compiler should have run but could not, so nothing was verified.
    Unavailable,
}

/// What a write response reports about the compiler check it was asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompilerCheckSummary {
    pub outcome: CompilerCheckOutcome,
    pub compiler: String,
    pub duration_ms: u64,
    pub errors: usize,
    /// Compiler warnings newly introduced by the staged edit (pre-existing warnings excluded).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<RawCompilerDiag>,
    /// Why the check did not run, or what it could not cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Output of running real compiler verification inside an ephemeral `.facet/shadow-check/` overlay.
#[derive(Debug, Clone)]
pub struct CompilerCheckResult {
    pub outcome: CompilerCheckOutcome,
    pub compiler: String,
    pub duration_ms: u64,
    pub raw_diagnostics: Vec<RawCompilerDiag>,
    /// Compiler warnings newly introduced by the staged edit (pre-existing warnings excluded).
    pub warnings: Vec<RawCompilerDiag>,
    pub in_slice_diagnostics: Vec<DiagnosticItem>,
    pub expansion: ExpansionAnalysis,
    /// Errors on lines that belong to no anchor: imports, re-exports, files that are not indexed.
    pub unattributed_diagnostics: Vec<DiagnosticItem>,
    pub detail: Option<String>,
}

impl CompilerCheckResult {
    /// A check that produced no diagnostics: it passed, did not apply, or could not run.
    fn without_diagnostics(
        outcome: CompilerCheckOutcome,
        compiler: &str,
        started: Instant,
        detail: Option<String>,
    ) -> Self {
        Self {
            outcome,
            compiler: compiler.to_owned(),
            duration_ms: started.elapsed().as_millis() as u64,
            raw_diagnostics: Vec::new(),
            warnings: Vec::new(),
            in_slice_diagnostics: Vec::new(),
            expansion: ExpansionAnalysis::Clean,
            unattributed_diagnostics: Vec::new(),
            detail,
        }
    }

    #[must_use]
    pub fn summary(&self) -> CompilerCheckSummary {
        CompilerCheckSummary {
            outcome: self.outcome,
            compiler: self.compiler.clone(),
            duration_ms: self.duration_ms,
            errors: self.raw_diagnostics.len(),
            warnings: self.warnings.clone(),
            detail: self.detail.clone(),
        }
    }

    /// Folds a failed check into a stage response. Returns `true` when it blocks the commit.
    pub fn apply_to(self, resp: &mut StageResponse) -> bool {
        if self.outcome != CompilerCheckOutcome::Failed {
            return false;
        }
        let compiler = self.compiler;
        let mut unattributed = self.unattributed_diagnostics;
        if !self.in_slice_diagnostics.is_empty() {
            resp.status = OutcomeStatus::VerifyFailed;
            resp.diagnostics = self.in_slice_diagnostics;
            resp.diagnostics.append(&mut unattributed);
            resp.message = Some(format!(
                "`{compiler}` reported error(s) in the code this transaction edits."
            ));
            return true;
        }
        if self.expansion.apply_to(resp) {
            resp.diagnostics.append(&mut unattributed);
            return true;
        }
        resp.status = OutcomeStatus::VerifyFailed;
        resp.diagnostics = unattributed;
        resp.message = Some(format!(
            "`{compiler}` reported error(s) on lines outside every anchor (imports, re-exports, or files that are not indexed)."
        ));
        true
    }
}

/// Longest a compiler may run before the check is reported as unavailable.
pub(crate) const COMPILER_TIMEOUT: Duration = Duration::from_secs(600);

/// Parses standard TypeScript compiler (`tsc --noEmit --pretty false`) error lines:
/// `path/to/file.ts(line,col): error TS2554: Expected 3 arguments, but got 2.`
#[must_use]
pub fn parse_tsc_diagnostics(raw_output: &str) -> Vec<RawCompilerDiag> {
    let mut out = Vec::new();
    for line in raw_output.lines() {
        let trimmed = line.trim();
        let Some((loc_part, msg_part)) = trimmed.split_once("): error ") else {
            continue;
        };
        let Some((file_raw, coords)) = loc_part.rsplit_once('(') else {
            continue;
        };
        let Some((line_str, col_str)) = coords.split_once(',') else {
            continue;
        };
        let (Ok(line_num), Ok(col_num)) = (
            line_str.trim().parse::<usize>(),
            col_str.trim().parse::<usize>(),
        ) else {
            continue;
        };
        let (code, message) = msg_part
            .split_once(':')
            .map_or(("TS_ERROR", msg_part.trim()), |(c, m)| (c.trim(), m.trim()));
        out.push(RawCompilerDiag {
            file_path: normalize_diag_path(file_raw),
            line: line_num,
            column: col_num,
            code: code.to_owned(),
            message: message.to_owned(),
        });
    }
    out
}

/// Parses Rust `cargo check --message-format=json` NDJSON error diagnostics.
#[must_use]
pub fn parse_cargo_json_diagnostics(raw_output: &str) -> Vec<RawCompilerDiag> {
    parse_cargo_json_all(raw_output).0
}

/// Parses Rust `cargo check --message-format=json` NDJSON diagnostics, separating errors and
/// warnings that carry a source span (skipping spanless Cargo summary lines).
#[must_use]
pub fn parse_cargo_json_all(raw_output: &str) -> (Vec<RawCompilerDiag>, Vec<RawCompilerDiag>) {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    for line in raw_output.lines() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg_obj) = val.get("message") else {
            continue;
        };
        let level = match msg_obj.get("level").and_then(Value::as_str) {
            Some("error") => "error",
            Some("warning") => "warning",
            _ => continue,
        };
        let default_code = if level == "error" {
            "RUSTC_ERROR"
        } else {
            "RUSTC_WARNING"
        };
        let default_msg = if level == "error" {
            "compiler error"
        } else {
            "compiler warning"
        };
        let code = msg_obj
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .unwrap_or(default_code)
            .to_owned();
        let message = msg_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(default_msg)
            .to_owned();

        let primary_span = msg_obj
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| spans.first())
            });

        if let Some(span) = primary_span {
            if let Some(file_name) = span.get("file_name").and_then(Value::as_str) {
                let line_num = span.get("line_start").and_then(Value::as_u64).unwrap_or(1) as usize;
                let col_num = span
                    .get("column_start")
                    .and_then(Value::as_u64)
                    .unwrap_or(1) as usize;
                let diag = RawCompilerDiag {
                    file_path: normalize_diag_path(file_name),
                    line: line_num,
                    column: col_num,
                    code,
                    message,
                };
                if level == "error" {
                    errors.push(diag);
                } else {
                    warnings.push(diag);
                }
            }
        }
    }
    (errors, warnings)
}

/// Attributes raw compiler `(file, line)` diagnostics back to exact enclosing `@anchor` URIs
/// in `graph`, separating in-slice errors from out-of-slice callers that require
/// Demand-Driven Contract Expansion (`ExpansionAnalysis::ExpansionRequired`).
#[must_use]
pub fn attribute_diagnostics_to_anchors(
    graph: &PolyglotGraph,
    projected: &ProjectedSlice,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    raw_diags: &[RawCompilerDiag],
) -> (Vec<DiagnosticItem>, ExpansionAnalysis) {
    let located = raw_diags
        .iter()
        .filter_map(|d| {
            resolve_enclosing_anchor(graph, &d.file_path, d.line)
                .map(|(anchor, offset_line)| (anchor, offset_line, d))
        })
        .collect();
    attribute_located(graph, projected, policy, agent_role, located)
}

/// Sorts diagnostics whose anchor is already known into errors inside the slice and broken
/// anchors outside it.
fn attribute_located(
    graph: &PolyglotGraph,
    projected: &ProjectedSlice,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    located: Vec<(AnchorUri, usize, &RawCompilerDiag)>,
) -> (Vec<DiagnosticItem>, ExpansionAnalysis) {
    let max_expand = policy.config().verify.max_auto_expand;
    let in_slice_map: HashMap<&AnchorUri, &str> = projected
        .manifest
        .values()
        .map(|m| (&m.anchor, m.id.as_str()))
        .collect();

    let mut in_slice_diags = Vec::new();
    let mut external_broken: Vec<(AnchorUri, DiagnosticItem)> = Vec::new();

    for (anchor, offset_line, d) in located {
        if let Some(&anchor_id) = in_slice_map.get(&anchor) {
            in_slice_diags.push(DiagnosticItem {
                anchor_id: Some(anchor_id.to_owned()),
                anchor,
                severity: DiagnosticSeverity::Error,
                code: d.code.clone(),
                offset_line,
                message: d.message.clone(),
                hint: None,
            });
            continue;
        }

        if external_broken.iter().any(|(a, _)| a == &anchor) {
            continue;
        }
        external_broken.push((
            anchor.clone(),
            DiagnosticItem {
                anchor_id: None,
                anchor,
                severity: DiagnosticSeverity::Error,
                code: d.code.clone(),
                offset_line,
                message: d.message.clone(),
                hint: Some(format!(
                    "Compiler `{}` reported an error outside your slice; auto-expanded for repair.",
                    d.code
                )),
            },
        ));
    }

    if external_broken.is_empty() {
        return (in_slice_diags, ExpansionAnalysis::Clean);
    }

    if external_broken.len() > max_expand {
        let affected_files: Vec<String> = external_broken
            .iter()
            .map(|(a, _)| a.path().to_owned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        return (
            in_slice_diags,
            ExpansionAnalysis::BlastRadiusExceeded {
                total_broken: external_broken.len(),
                affected_files,
                advice: format!(
                    "Compiler reported {} broken external anchors (> max_auto_expand={max_expand}). Make the change backwards-compatible or request a broader refactor slice.",
                    external_broken.len()
                ),
            },
        );
    }

    let mut expanded_anchors = Vec::new();
    let mut ext_diags = Vec::new();
    let mut next_idx = projected.manifest.len() + 1;

    for (anchor, diag) in external_broken {
        let eval = policy.evaluate_anchor(&anchor, agent_role, AccessMode::Writable);
        if !eval.access_mode.is_writable() {
            return (
                in_slice_diags,
                ExpansionAnalysis::PolicyBlocked {
                    anchor: anchor.clone(),
                    reason: format!(
                        "compiler error in `{anchor}`, which is `{}` ({:?}) and cannot be auto-expanded for mutation",
                        eval.access_mode, eval.matched_rule
                    ),
                },
            );
        }

        let Some(node) = graph.nodes.get(&anchor) else {
            continue;
        };
        let body = graph
            .read_file_text(&node.file_path)
            .map(|src| {
                if node.byte_span.end <= src.len() && node.byte_span.start <= node.byte_span.end {
                    let literals = LiteralSyntax::of_path(&node.file_path);
                    extract_dedented_block(&src, node.byte_span.clone(), literals).0
                } else {
                    node.full_body.clone()
                }
            })
            .unwrap_or_else(|| node.full_body.clone());

        let new_id = format!("a{next_idx}");
        next_idx += 1;
        let hash = StructuralHash::from_str_content(&body);
        let block = SliceBlock {
            id: new_id.clone(),
            anchor: anchor.clone(),
            access_mode: eval.access_mode,
            hash: hash.clone(),
            reason: SliceReason::ExpandedDiagnostic,
            lines: None,
            callers_count: None,
            callers_sample: None,
            invariants: None,
            folded_range: None,
            stale: None,
            body,
        };
        let snippet_doc = SliceDocument {
            header: SliceHeader {
                slice_id: projected.document.header.slice_id.clone(),
                lsn: projected.document.header.lsn,
                tx_id: projected.document.header.tx_id.clone(),
                target: anchor.to_string(),
                tokens_used: node.token_cost_full,
                token_budget: projected.document.header.token_budget,
                mode: SliceMode::Interactive,
                predicates: Vec::new(),
                notes: None,
            },
            blocks: vec![block],
        };
        let rendered_block = snippet_doc
            .render()
            .lines()
            .skip_while(|l| l.starts_with("/// FACET") || l.is_empty())
            .collect::<Vec<_>>()
            .join("\n");

        ext_diags.push(diag.clone());
        expanded_anchors.push(ExpandedAnchor {
            id: new_id,
            anchor,
            access_mode: eval.access_mode,
            hash,
            diagnostic: diag,
            slice_block: rendered_block,
        });
    }

    (
        in_slice_diags,
        ExpansionAnalysis::ExpansionRequired {
            reason: format!(
                "Real compiler verification detected {} broken caller(s) outside the initial slice; auto-expanded.",
                expanded_anchors.len()
            ),
            expanded_anchors,
            diagnostics: ext_diags,
        },
    )
}

/// Most TypeScript projects one check compiles.
const MAX_TS_PROJECTS: usize = 4;

/// Type-checks TypeScript projects in place with staged files overlaid; run with node or bun.
const TSC_OVERLAY_SCRIPT: &str = include_str!("tsc_overlay.cjs");

/// What the compiler of one language found.
#[derive(Default)]
struct Findings {
    /// Errors the staged edit introduces.
    diagnostics: Vec<RawCompilerDiag>,
    /// Errors that are there without the edit too, and so are not held against it.
    existing: usize,
    /// Compiler warnings newly introduced by the staged edit.
    warnings: Vec<RawCompilerDiag>,
    /// Whether the compiler compiled staged code at all.
    verified: bool,
    /// What the check could not cover.
    notes: Vec<String>,
}

/// Compiles the transaction's staged result with the real compiler of every project it touches
/// (`cargo check` for Rust, `tsc` for TypeScript) without writing to the repository, and
/// attributes each error the edit introduces back to its `@anchor` URI. Errors and warnings
/// that are there without the edit are not held against it.
pub fn run_shadow_compiler_check(repo_root: &Path, ctx: &TxVerifyContext) -> CompilerCheckResult {
    run_shadow_compiler_check_with_options(repo_root, ctx, false)
}

/// Same as [`run_shadow_compiler_check`], with `deny_warnings` controlling whether newly
/// introduced compiler warnings are promoted into blocking errors.
pub fn run_shadow_compiler_check_with_options(
    repo_root: &Path,
    ctx: &TxVerifyContext,
    deny_warnings: bool,
) -> CompilerCheckResult {
    let started = Instant::now();
    let _cancel = CancelScope::enter(ctx.cancel.clone());
    let tree = StagedTree::new(repo_root, ctx);
    let manifests = tree.cargo_manifests();
    let typescript = tree.typescript_projects(ctx);

    let mut parts: Vec<(&str, Result<Findings, String>)> = Vec::new();
    if !manifests.is_empty() {
        parts.push(("cargo check", check_rust(repo_root, ctx, &manifests)));
    }
    if !typescript.projects.is_empty() {
        parts.push(("tsc", check_typescript(repo_root, ctx, &typescript)));
    }
    if parts.is_empty() {
        return CompilerCheckResult::without_diagnostics(
            CompilerCheckOutcome::NotApplicable,
            "none",
            started,
            Some(format!(
                "no Rust or TypeScript project covers {}",
                tree.describe_staged()
            )),
        );
    }
    let compiler = parts
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(" + ");

    let mut diagnostics: Vec<RawCompilerDiag> = Vec::new();
    let mut warnings: Vec<RawCompilerDiag> = Vec::new();
    let mut existing = 0;
    let mut verified = false;
    let mut notes: Vec<String> = Vec::new();
    let mut unavailable: Vec<String> = Vec::new();
    for (_, result) in parts {
        match result {
            Ok(found) => {
                diagnostics.extend(found.diagnostics);
                warnings.extend(found.warnings);
                existing += found.existing;
                verified |= found.verified;
                notes.extend(found.notes);
            }
            Err(reason) => unavailable.push(reason),
        }
    }
    if deny_warnings && !warnings.is_empty() {
        diagnostics.extend(warnings.iter().cloned());
    }
    if existing > 0 {
        notes.push(format!(
            "{existing} error(s) that are there without this edit were not counted"
        ));
    }
    let detail = |parts: Vec<String>| (!parts.is_empty()).then(|| parts.join("; "));

    if diagnostics.is_empty() {
        let (outcome, said) = if !unavailable.is_empty() {
            (CompilerCheckOutcome::Unavailable, unavailable)
        } else if verified {
            (CompilerCheckOutcome::Passed, notes)
        } else {
            (CompilerCheckOutcome::NotApplicable, notes)
        };
        let mut res =
            CompilerCheckResult::without_diagnostics(outcome, &compiler, started, detail(said));
        res.warnings = warnings;
        return res;
    }
    notes.extend(unavailable);

    // Sort each error into: inside the slice, in an anchor outside it, or in no anchor at all.
    let tx = &ctx.tx;
    let in_slice: HashSet<&AnchorUri> = tx.projected.manifest.values().map(|m| &m.anchor).collect();
    let mut located: Vec<(AnchorUri, usize, &RawCompilerDiag)> = Vec::new();
    let mut unattributed_diagnostics: Vec<DiagnosticItem> = Vec::new();
    for diag in &diagnostics {
        let place = match tree.staged_text(&diag.file_path) {
            // Lines of a file this transaction changes are counted in its staged text. An
            // anchor outside the slice can be handed over for repair only while it still
            // reads as it does at HEAD.
            Some(text) => enclosing_symbol(&diag.file_path, text, diag.line)
                .filter(|(anchor, _, body)| {
                    in_slice.contains(anchor) || head_body(&ctx.head_graph, anchor) == Some(*body)
                })
                .map(|(anchor, offset_line, _)| (anchor, offset_line)),
            None => resolve_enclosing_anchor(&ctx.head_graph, &diag.file_path, diag.line),
        };
        match place {
            Some((anchor, offset_line)) => located.push((anchor, offset_line, diag)),
            None => unattributed_diagnostics.extend(file_diagnostic(diag, tree.first_staged())),
        }
    }
    let (in_slice_diagnostics, expansion) = attribute_located(
        &ctx.head_graph,
        &tx.projected,
        &ctx.policy,
        tx.agent_role.as_deref(),
        located,
    );

    CompilerCheckResult {
        outcome: CompilerCheckOutcome::Failed,
        compiler,
        duration_ms: started.elapsed().as_millis() as u64,
        in_slice_diagnostics,
        expansion,
        unattributed_diagnostics,
        detail: detail(notes),
        raw_diagnostics: diagnostics,
        warnings,
    }
}

/// The repository as it will be once the transaction commits.
struct StagedTree<'a> {
    repo_root: &'a Path,
    changes: Option<&'a BTreeMap<String, PutbackFileChange>>,
}

/// The TypeScript projects one check compiles.
struct TypeScriptProjects {
    /// `tsconfig.json` paths, the ones that hold staged files first.
    projects: Vec<String>,
    /// Staged source files TypeScript is expected to cover.
    sources: Vec<String>,
    /// Projects that reference the edited code but were left out to bound the run.
    skipped: usize,
}

impl<'a> StagedTree<'a> {
    fn new(repo_root: &'a Path, ctx: &'a TxVerifyContext) -> Self {
        Self {
            repo_root,
            changes: ctx.tx.staged_output.as_ref().map(|s| &s.file_changes),
        }
    }

    /// The transaction's changes to files of the repository itself.
    fn staged(&self) -> impl Iterator<Item = (&'a str, &'a PutbackFileChange)> {
        self.changes
            .into_iter()
            .flatten()
            .map(|(path, change)| (path.as_str(), change))
            .filter(|(path, _)| !path.starts_with("@ext/"))
    }

    fn first_staged(&self) -> Option<&'a str> {
        self.staged().map(|(path, _)| path).next()
    }

    fn describe_staged(&self) -> String {
        let paths: Vec<&str> = self.staged().map(|(path, _)| path).collect();
        match paths.as_slice() {
            [] => "the staged changes".to_owned(),
            [one] => format!("`{one}`"),
            [first, rest @ ..] => format!("`{first}` and {} more file(s)", rest.len()),
        }
    }

    /// The content `rel` will have, if this transaction changes it and it still exists.
    fn staged_text(&self, rel: &str) -> Option<&'a str> {
        let change = self.changes?.get(rel)?;
        (change.change_kind != PhysicalChangeKind::Deleted).then_some(change.after_content.as_str())
    }

    /// Whether `rel` will be a file once the transaction commits.
    fn has_file(&self, rel: &str) -> bool {
        match self.changes.and_then(|changes| changes.get(rel)) {
            Some(change) => change.change_kind != PhysicalChangeKind::Deleted,
            None => self.repo_root.join(rel).is_file(),
        }
    }

    /// The closest file called `name` in the directory of `rel` or above it.
    fn nearest(&self, rel: &str, name: &str) -> Option<String> {
        let mut dir = parent_dir(rel);
        loop {
            let candidate = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            if self.has_file(&candidate) {
                return Some(candidate);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent_dir(dir);
        }
    }

    /// The manifest of every Rust package the transaction changes.
    fn cargo_manifests(&self) -> BTreeSet<String> {
        self.staged()
            .map(|(path, _)| path)
            .filter(|path| path.ends_with(".rs") || file_name(path) == "Cargo.toml")
            .filter_map(|path| self.nearest(path, "Cargo.toml"))
            .collect()
    }

    /// The TypeScript projects that hold the staged files, then the ones elsewhere in the
    /// repository whose code references what was edited.
    fn typescript_projects(&self, ctx: &TxVerifyContext) -> TypeScriptProjects {
        let mut found = TypeScriptProjects {
            projects: Vec::new(),
            sources: Vec::new(),
            skipped: 0,
        };
        for (path, change) in self.staged() {
            let Some(tsconfig) = self.nearest(path, "tsconfig.json") else {
                continue;
            };
            let is_source = is_typescript_path(path)
                || (is_javascript_path(path) && self.checks_javascript(&tsconfig));
            if !is_source && file_name(path) != "tsconfig.json" {
                continue;
            }
            if is_source && change.change_kind != PhysicalChangeKind::Deleted {
                found.sources.push(path.to_owned());
            }
            if !found.projects.contains(&tsconfig) {
                found.projects.push(tsconfig);
            }
        }
        if found.projects.is_empty() {
            return found;
        }

        let mut skipped: BTreeSet<String> = BTreeSet::new();
        let edited = ctx.tx.staged_output.iter().flat_map(|s| &s.mutated_anchors);
        for entry in edited {
            let Some(referrers) = ctx.head_graph.reverse.get(&entry.anchor) else {
                continue;
            };
            for edge in referrers.iter() {
                let Some(node) = ctx.head_graph.nodes.get(&edge.from) else {
                    continue;
                };
                if !is_typescript_path(&node.file_path) {
                    continue;
                }
                let Some(tsconfig) = self.nearest(&node.file_path, "tsconfig.json") else {
                    continue;
                };
                if found.projects.contains(&tsconfig) {
                    continue;
                }
                if found.projects.len() < MAX_TS_PROJECTS {
                    found.projects.push(tsconfig);
                } else {
                    skipped.insert(tsconfig);
                }
            }
        }
        found.skipped = skipped.len();
        found
    }

    /// Whether the project at `tsconfig` asks TypeScript to look at JavaScript files.
    fn checks_javascript(&self, tsconfig: &str) -> bool {
        let text = match self.staged_text(tsconfig) {
            Some(text) => text.to_owned(),
            None => std::fs::read_to_string(self.repo_root.join(tsconfig)).unwrap_or_default(),
        };
        text.contains("allowJs") || text.contains("checkJs")
    }
}

fn parent_dir(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn file_name(rel: &str) -> &str {
    rel.rsplit_once('/').map_or(rel, |(_, name)| name)
}

fn has_extension(path: &str, extensions: &[&str]) -> bool {
    let lower = path.to_ascii_lowercase();
    extensions.iter().any(|ext| lower.ends_with(ext))
}

fn is_typescript_path(path: &str) -> bool {
    has_extension(path, &[".ts", ".tsx", ".mts", ".cts"])
}

fn is_javascript_path(path: &str) -> bool {
    has_extension(path, &[".js", ".jsx", ".mjs", ".cjs"])
}

/// Runs `cargo check` on the staged tree in the shadow workspace.
fn check_rust(
    repo_root: &Path,
    ctx: &TxVerifyContext,
    manifests: &BTreeSet<String>,
) -> Result<Findings, String> {
    let shadow = ShadowWorkspace::open(repo_root, &ctx.policy)?;
    shadow.mirror(repo_root, ctx, true)?;
    let roots = cargo_workspace_roots(&shadow, manifests)?;
    let (staged_errors, staged_warnings) = cargo_check(&shadow, &roots)?;
    if staged_errors.is_empty() && staged_warnings.is_empty() {
        return Ok(Findings {
            verified: true,
            ..Findings::default()
        });
    }

    // Compile HEAD the same way to learn which errors and warnings were there before the edit.
    let (before_errors, before_warnings) = match shadow.mirror(repo_root, ctx, false) {
        Ok(()) => cargo_check(&shadow, &roots).unwrap_or_default(),
        Err(_) => (Vec::new(), Vec::new()),
    };
    let (diagnostics, existing) = subtract_existing(staged_errors, &before_errors);
    let (warnings, _) = subtract_existing(staged_warnings, &before_warnings);
    Ok(Findings {
        diagnostics,
        existing,
        warnings,
        verified: true,
        notes: Vec::new(),
    })
}

/// The workspace each manifest belongs to, as a directory relative to the shadow root (empty
/// for the root itself).
fn cargo_workspace_roots(
    shadow: &ShadowWorkspace,
    manifests: &BTreeSet<String>,
) -> Result<BTreeSet<String>, String> {
    let mut roots = BTreeSet::new();
    for manifest in manifests {
        let out = ask_again_if_silent(
            || {
                let mut cmd = Command::new(cargo_program());
                cmd.args(["locate-project", "--workspace", "--message-format", "plain"])
                    .arg("--manifest-path")
                    .arg(shadow.root.join(manifest))
                    .current_dir(&shadow.root)
                    .env("CARGO_TERM_COLOR", "never");
                run_compiler(cmd, "cargo")
            },
            Duration::from_millis(400),
        )?;
        if !out.status.success() {
            return Err(format!(
                "`cargo` could not read `{manifest}`: {}",
                what_it_said(&out)
            ));
        }
        let located = String::from_utf8_lossy(&out.stdout);
        let root = Path::new(located.trim())
            .parent()
            .and_then(|dir| relative_to(dir, &shadow.root))
            .unwrap_or_else(|| parent_dir(manifest).to_owned());
        roots.insert(root);
    }
    Ok(roots)
}

/// Runs `cargo check` over every target of each workspace and returns `(errors, warnings)`
/// with paths relative to the repository root.
fn cargo_check(
    shadow: &ShadowWorkspace,
    roots: &BTreeSet<String>,
) -> Result<(Vec<RawCompilerDiag>, Vec<RawCompilerDiag>), String> {
    let mut diagnostics = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        let mut cmd = Command::new(cargo_program());
        cmd.args([
            "check",
            "--workspace",
            "--all-targets",
            "--message-format=json",
            "--offline",
        ])
        .current_dir(shadow.root.join(root))
        .env("CARGO_TARGET_DIR", &shadow.target_dir)
        .env("CARGO_TERM_COLOR", "never");
        let out = run_compiler(cmd, "cargo")?;
        let (found_errors, found_warnings) =
            parse_cargo_json_all(&String::from_utf8_lossy(&out.stdout));
        if found_errors.is_empty() && !out.status.success() {
            // Cargo stopped without naming an error in the code, so nothing was verified.
            return Err(format!(
                "`cargo check` stopped before checking the code: {}",
                what_it_said(&out)
            ));
        }
        diagnostics.extend(found_errors.into_iter().map(|mut diag| {
            diag.file_path = repo_relative_path(root, &diag.file_path, &shadow.root);
            diag
        }));
        warnings.extend(found_warnings.into_iter().map(|mut diag| {
            diag.file_path = repo_relative_path(root, &diag.file_path, &shadow.root);
            diag
        }));
    }
    Ok((without_repeats(diagnostics), without_repeats(warnings)))
}

/// Drops reports of the same error at the same place (a library is compiled once on its own
/// and once for its tests).
fn without_repeats(diagnostics: Vec<RawCompilerDiag>) -> Vec<RawCompilerDiag> {
    let mut kept: Vec<RawCompilerDiag> = Vec::with_capacity(diagnostics.len());
    for diag in diagnostics {
        if !kept.contains(&diag) {
            kept.push(diag);
        }
    }
    kept
}

/// Splits `staged` into the errors that are new and a count of those `before` already has.
/// An error is the same error wherever its line moved to.
fn subtract_existing(
    staged: Vec<RawCompilerDiag>,
    before: &[RawCompilerDiag],
) -> (Vec<RawCompilerDiag>, usize) {
    let identity = |d: &RawCompilerDiag| (d.file_path.clone(), d.code.clone(), d.message.clone());
    let mut left: HashMap<(String, String, String), usize> = HashMap::new();
    for diag in before {
        *left.entry(identity(diag)).or_default() += 1;
    }
    let mut fresh = Vec::new();
    let mut existing = 0;
    for diag in staged {
        match left.get_mut(&identity(&diag)) {
            Some(count) if *count > 0 => {
                *count -= 1;
                existing += 1;
            }
            _ => fresh.push(diag),
        }
    }
    (fresh, existing)
}

/// `path` relative to `base`, when it lies inside it.
fn relative_to(path: &Path, base: &Path) -> Option<String> {
    let normalize = |p: &Path| {
        let text = p.to_string_lossy().replace('\\', "/");
        let text = text.strip_prefix("//?/").unwrap_or(&text).to_owned();
        text.trim_end_matches('/').to_owned()
    };
    let (path, base) = (normalize(path), normalize(base));
    let same_start = if cfg!(windows) {
        path.get(..base.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(&base))
    } else {
        path.starts_with(&base)
    };
    if !same_start {
        return None;
    }
    match &path[base.len()..] {
        "" => Some(String::new()),
        rest => rest.strip_prefix('/').map(str::to_owned),
    }
}

/// Turns a path cargo reported while running in `root_dir` of the shadow workspace into a
/// repository-relative one.
fn repo_relative_path(root_dir: &str, file: &str, shadow_root: &Path) -> String {
    let file = file.replace('\\', "/");
    if Path::new(&file).is_absolute() {
        return relative_to(Path::new(&file), shadow_root).unwrap_or(file);
    }
    let mut parts: Vec<&str> = root_dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in file.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// One project's part of the overlay script's answer.
#[derive(Deserialize)]
struct TsProjectReport {
    tsconfig: String,
    #[serde(default)]
    covered: Vec<String>,
    #[serde(default)]
    diagnostics: Vec<RawCompilerDiag>,
    #[serde(default)]
    existing: usize,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct TsReport {
    #[serde(default)]
    projects: Vec<TsProjectReport>,
    /// Why nothing could be checked at all.
    #[serde(default)]
    error: Option<String>,
}

/// Type-checks the TypeScript projects where they are, with the project's own `typescript`
/// reading staged files from memory. Nothing is copied and nothing is written.
fn check_typescript(
    repo_root: &Path,
    ctx: &TxVerifyContext,
    ts: &TypeScriptProjects,
) -> Result<Findings, String> {
    let repo_root = std::path::absolute(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let typescript = find_typescript(&repo_root, &ts.projects).ok_or_else(|| {
        format!(
            "TypeScript is not installed: no `node_modules/typescript` at or above `{}`",
            ts.projects[0]
        )
    })?;

    let scratch = shadow_home(&repo_root, &ctx.policy);
    let script = scratch.join("tsc-overlay.cjs");
    write_if_changed(&script, TSC_OVERLAY_SCRIPT.as_bytes())?;

    let mut overlay = serde_json::Map::new();
    for (rel, change) in ctx.tx.staged_output.iter().flat_map(|s| &s.file_changes) {
        let content = match change.change_kind {
            PhysicalChangeKind::Deleted => Value::Null,
            _ => Value::String(change.after_content.clone()),
        };
        overlay.insert(repo_root.join(rel).to_string_lossy().into_owned(), content);
    }
    let request = serde_json::json!({
        "repoRoot": repo_root.to_string_lossy(),
        "typescript": typescript.to_string_lossy(),
        "projects": ts.projects,
        "overlay": overlay,
    });
    let request_path = scratch.join(format!("tsc-request-{}.json", ctx.tx.tx_id));
    std::fs::write(&request_path, request.to_string())
        .map_err(|e| format!("could not write {}: {e}", request_path.display()))?;
    let out = run_typescript_script(&repo_root, &script, &request_path);
    let _ = std::fs::remove_file(&request_path);
    let out = out?;

    let report: TsReport = serde_json::from_slice(&out.stdout).map_err(|_| {
        format!(
            "the TypeScript check stopped: {}",
            first_error_text(&String::from_utf8_lossy(&out.stderr))
        )
    })?;

    if let Some(error) = report.error {
        return Err(format!("TypeScript could not run: {error}"));
    }

    let mut findings = Findings::default();
    let mut covered: HashSet<String> = HashSet::new();
    let mut failed: Vec<String> = Vec::new();
    for project in report.projects {
        covered.extend(project.covered);
        findings.existing += project.existing;
        findings.diagnostics.extend(project.diagnostics);
        if let Some(error) = project.error {
            failed.push(format!("`{}` ({error})", project.tsconfig));
        }
    }
    findings.diagnostics = without_repeats(std::mem::take(&mut findings.diagnostics));
    if !failed.is_empty() {
        let reason = format!("TypeScript could not check {}", failed.join(", "));
        if findings.diagnostics.is_empty() {
            return Err(reason);
        }
        findings.notes.push(reason);
    }

    let uncovered: Vec<&String> = ts
        .sources
        .iter()
        .filter(|source| !covered.contains(*source))
        .collect();
    findings.verified = ts.sources.is_empty() || uncovered.len() < ts.sources.len();
    if let Some(first) = uncovered.first() {
        let more = match uncovered.len() - 1 {
            0 => String::new(),
            n => format!(" and {n} more file(s)"),
        };
        findings.notes.push(format!(
            "`{first}`{more} is not part of the TypeScript project that `{}` describes",
            ts.projects[0]
        ));
    }
    if ts.skipped > 0 {
        findings.notes.push(format!(
            "{} more project(s) that reference the edited code were not compiled",
            ts.skipped
        ));
    }
    Ok(findings)
}

/// The `typescript` package the first project that has one would resolve.
fn find_typescript(repo_root: &Path, tsconfigs: &[String]) -> Option<PathBuf> {
    tsconfigs.iter().find_map(|tsconfig| {
        repo_root
            .join(tsconfig)
            .ancestors()
            .skip(1)
            .map(|dir| dir.join("node_modules").join("typescript"))
            .find(|package| package.join("package.json").is_file())
    })
}

/// Runs the overlay script with the JavaScript runtime the project uses, or the other one.
fn run_typescript_script(
    repo_root: &Path,
    script: &Path,
    request: &Path,
) -> Result<Output, String> {
    let prefers_bun = ["bun.lock", "bun.lockb"]
        .iter()
        .any(|lock| repo_root.join(lock).is_file());
    let runtimes = if prefers_bun {
        ["bun", "node"]
    } else {
        ["node", "bun"]
    };
    for runtime in runtimes {
        let mut cmd = Command::new(javascript_runtime(runtime));
        cmd.arg(script).arg(request).current_dir(repo_root);
        match run_with_timeout(cmd, COMPILER_TIMEOUT) {
            Ok(out) => return Ok(out),
            Err(RunFailure::Launch(_)) => {}
            Err(RunFailure::TimedOut) => {
                return Err(format!(
                    "TypeScript did not finish within {} s",
                    COMPILER_TIMEOUT.as_secs()
                ))
            }
            Err(RunFailure::Cancelled) => {
                return Err("TypeScript was stopped: the call was cancelled".to_owned())
            }
        }
    }
    Err("neither `node` nor `bun` could be started to run TypeScript".to_owned())
}

/// The program to start for `name`: the bare name when a directory on `path` holds it, else
/// the copy in the first of `usual_places` that has one. Editors and agent harnesses are often
/// started without the directories that installers add to the PATH of a login shell.
fn locate_program(name: &str, path: Option<&OsStr>, usual_places: &[PathBuf]) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let holds = |dir: &Path| dir.join(&file).is_file();
    if path.is_some_and(|path| std::env::split_paths(path).any(|dir| holds(&dir))) {
        return PathBuf::from(name);
    }
    usual_places
        .iter()
        .find(|dir| holds(dir))
        .map_or_else(|| PathBuf::from(name), |dir| dir.join(&file))
}

/// The user's home directory, as the environment names it.
fn home_dir() -> Option<PathBuf> {
    ["USERPROFILE", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// `cargo`, wherever rustup put it.
pub(crate) fn cargo_program() -> PathBuf {
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(".cargo")));
    let usual_places: Vec<PathBuf> = cargo_home.iter().map(|home| home.join("bin")).collect();
    locate_program("cargo", std::env::var_os("PATH").as_deref(), &usual_places)
}

/// The JavaScript runtime called `name` (`node` or `bun`), wherever its installer put it.
fn javascript_runtime(name: &str) -> PathBuf {
    let mut usual_places = Vec::new();
    if name == "bun" {
        let bun_home = std::env::var_os("BUN_INSTALL")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".bun")));
        usual_places.extend(bun_home.map(|home| home.join("bin")));
    }
    locate_program(name, std::env::var_os("PATH").as_deref(), &usual_places)
}

/// Whether a program ended in failure without a word on either stream. That is not how a
/// compiler reports anything: it is what a process leaves behind that the system could not
/// start properly or that was killed, which happens on a machine under load, and passes.
fn died_silently(out: &Output) -> bool {
    !out.status.success()
        && out.stdout.trim_ascii().is_empty()
        && out.stderr.trim_ascii().is_empty()
}

/// Asks a short question again, up to twice, when the program that was to answer it died
/// silently. An answer that says what is wrong is believed at once.
fn ask_again_if_silent(
    mut ask: impl FnMut() -> Result<Output, String>,
    pause: Duration,
) -> Result<Output, String> {
    let mut out = ask()?;
    for _ in 0..2 {
        if !died_silently(&out) {
            break;
        }
        std::thread::sleep(pause);
        out = ask()?;
    }
    Ok(out)
}

/// What a program that failed said about it, in a line. One that said nothing found no
/// problem to report, and is described as what it is: a program that did not run.
fn what_it_said(out: &Output) -> String {
    if died_silently(out) {
        return format!(
            "it ended with {} and printed nothing, so it did not run properly. That is a problem of this machine at this moment (too many processes, a toolchain being updated), not of the code. Call again",
            out.status
        );
    }
    first_error_text(&String::from_utf8_lossy(&out.stderr))
}

/// Runs a compiler to completion, or explains why it produced no result.
fn run_compiler(cmd: Command, program: &str) -> Result<Output, String> {
    run_with_timeout(cmd, COMPILER_TIMEOUT).map_err(|failure| match failure {
        RunFailure::Launch(e) => format!("`{program}` could not be started: {e}"),
        RunFailure::TimedOut => format!(
            "`{program}` did not finish within {} s",
            COMPILER_TIMEOUT.as_secs()
        ),
        RunFailure::Cancelled => format!("`{program}` was stopped: the call was cancelled"),
    })
}

/// Removes ANSI CSI escape sequences (such as `\x1b[1;31m`) so colored stderr from tools
/// running under `CARGO_TERM_COLOR=always` still matches plain prefixes and stays readable.
fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// The first error a tool printed, or its last lines when it printed none.
pub(crate) fn first_error_text(output: &str) -> String {
    const MAX_CHARS: usize = 400;
    let plain = strip_ansi_escapes(output);
    let lines: Vec<&str> = plain
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let picked: Vec<&str> = match lines
        .iter()
        .position(|l| l.trim_start().starts_with("error"))
    {
        Some(first) => lines[first..].iter().take(4).copied().collect(),
        None => lines.iter().rev().take(3).rev().copied().collect(),
    };
    let text = picked.join(" ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        "it exited with an error and printed nothing".to_owned()
    } else {
        text.chars().take(MAX_CHARS).collect()
    }
}

/// Reports a compiler error that no patchable anchor contains against its file, or against
/// `fallback` when the file lies outside the repository.
fn file_diagnostic(diag: &RawCompilerDiag, fallback: Option<&str>) -> Option<DiagnosticItem> {
    let anchor = file_anchor(&diag.file_path)
        .ok()
        .or_else(|| file_anchor(fallback?).ok())?;
    Some(DiagnosticItem {
        anchor_id: None,
        anchor,
        severity: DiagnosticSeverity::Error,
        code: diag.code.clone(),
        offset_line: diag.line,
        message: format!("{}:{}: {}", diag.file_path, diag.line, diag.message),
        hint: Some(
            "No anchor in this transaction contains this line. Fix it with facet_edit and this tx_id."
                .to_owned(),
        ),
    })
}

/// The innermost symbol of `text` (the content `rel_path` will have) that contains
/// `one_based_line`: its anchor, the line counted from the symbol's first line, and its text.
fn enclosing_symbol<'t>(
    rel_path: &str,
    text: &'t str,
    one_based_line: usize,
) -> Option<(AnchorUri, usize, &'t str)> {
    let parsed = parse_file(rel_path, text).ok()?;
    let offset = line_to_byte_offset(text, one_based_line);
    let symbol = parsed
        .symbols
        .iter()
        .filter(|s| s.byte_span.start <= offset && offset <= s.byte_span.end)
        .min_by_key(|s| s.byte_span.end - s.byte_span.start)?;
    let first_line = text[..symbol.byte_span.start].lines().count() + 1;
    Some((
        symbol.anchor.clone(),
        one_based_line.saturating_sub(first_line) + 1,
        text.get(symbol.byte_span.clone())?,
    ))
}

/// The text `anchor` spans at HEAD.
fn head_body<'g>(graph: &'g PolyglotGraph, anchor: &AnchorUri) -> Option<&'g str> {
    let node = graph.nodes.get(anchor)?;
    graph
        .files
        .get(&node.file_path)?
        .get(node.byte_span.clone())
}

fn resolve_enclosing_anchor(
    graph: &PolyglotGraph,
    rel_path: &str,
    one_based_line: usize,
) -> Option<(AnchorUri, usize)> {
    let src = graph.read_file_text(rel_path)?;
    let byte_off = line_to_byte_offset(&src, one_based_line);

    let mut best: Option<(&facet_graph::GraphNode, usize)> = None;
    for node in graph.nodes_in_file(rel_path) {
        if node.byte_span.start <= byte_off && byte_off <= node.byte_span.end {
            let span_len = node.byte_span.end - node.byte_span.start;
            if best.is_none_or(|(_, best_len)| span_len < best_len) {
                best = Some((node, span_len));
            }
        }
    }

    let (node, _) = best?;
    let anchor_start_line = src[..node.byte_span.start].lines().count() + 1;
    let offset_line = one_based_line.saturating_sub(anchor_start_line) + 1;
    Some((node.anchor.clone(), offset_line))
}

fn line_to_byte_offset(src: &str, one_based_line: usize) -> usize {
    if one_based_line <= 1 {
        return 0;
    }
    let mut line = 1usize;
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            line += 1;
            if line == one_based_line {
                return (idx + 1).min(src.len());
            }
        }
    }
    src.len()
}

fn normalize_diag_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{ask_again_if_silent, what_it_said};
    use super::{
        attribute_diagnostics_to_anchors, locate_program, parse_cargo_json_diagnostics,
        parse_tsc_diagnostics, run_shadow_compiler_check,
    };
    use crate::ExpansionAnalysis;
    use facet_core::{AnchorPatch, SliceMode, TextReplace};
    use facet_graph::{plan_slice, PolyglotGraph, SliceRequest};
    use std::process::{ExitStatus, Output};
    use std::time::Duration;

    /// What a program left behind that ended with `code`.
    fn ended(code: i32, stdout: &str, stderr: &str) -> Output {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            ExitStatus::from_raw(code << 8)
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            ExitStatus::from_raw(code as u32)
        };
        Output {
            status,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_cargo_that_dies_without_a_word_is_asked_again() {
        // On a machine under load a process can fail to start and leave nothing but a code.
        let mut asked = 0;
        let answer = ask_again_if_silent(
            || {
                asked += 1;
                Ok(if asked == 1 {
                    ended(1, "", "\n")
                } else {
                    ended(0, "/repo/Cargo.toml\n", "")
                })
            },
            Duration::ZERO,
        )
        .expect("an answer");

        assert!(answer.status.success());
        assert_eq!(asked, 2);
    }

    #[test]
    fn a_cargo_that_says_what_is_wrong_is_believed_at_once() {
        let mut asked = 0;
        let answer = ask_again_if_silent(
            || {
                asked += 1;
                Ok(ended(101, "", "error: failed to parse manifest\n"))
            },
            Duration::ZERO,
        )
        .expect("an answer");

        assert!(!answer.status.success());
        assert_eq!(asked, 1);
        assert_eq!(what_it_said(&answer), "error: failed to parse manifest");
    }

    #[test]
    fn a_cargo_that_keeps_dying_is_given_up_on_and_the_report_says_so() {
        let mut asked = 0;
        let answer = ask_again_if_silent(
            || {
                asked += 1;
                Ok(ended(3, "", ""))
            },
            Duration::ZERO,
        )
        .expect("an answer");

        assert_eq!(asked, 3);
        let said = what_it_said(&answer);
        // Not a problem cargo found in the manifest: the report must not read as one.
        assert!(said.contains("printed nothing"), "{said}");
        assert!(
            said.contains('3'),
            "the code it ended with is missing: {said}"
        );
        assert!(said.contains("did not run properly"), "{said}");
    }
    use facet_lens::project_slice;
    use facet_mvcc::MvccCoordinator;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    #[test]
    fn parses_tsc_and_cargo_json_and_auto_expands_broken_external_anchor() {
        let tsc_out = "packages/billing/src/report.ts(4,10): error TS2554: Expected 3 arguments, but got 2.\n";
        let diags = parse_tsc_diagnostics(tsc_out);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, "TS2554");
        assert_eq!(diags[0].line, 4);

        let mut files = BTreeMap::new();
        files.insert(
            "packages/billing/src/service.ts".to_owned(),
            "export function createInvoice(id: string, amount: number) { return id; }\n".to_owned(),
        );
        files.insert(
            "packages/billing/src/report.ts".to_owned(),
            "import { createInvoice } from './service.js';\n\nexport function runReport() {\n  return createInvoice('inv_1', 100);\n}\n"
                .to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "createInvoice".to_owned(),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let projected = project_slice(&graph, &plan, "tx_1", 1, SliceMode::Interactive);

        let (in_slice, exp) =
            attribute_diagnostics_to_anchors(&graph, &projected, &policy, None, &diags);
        assert!(in_slice.is_empty());
        match exp {
            ExpansionAnalysis::ExpansionRequired {
                expanded_anchors, ..
            } => {
                assert_eq!(expanded_anchors.len(), 1);
                assert_eq!(
                    expanded_anchors[0].anchor.to_string(),
                    "ts:packages/billing/src/report.ts#runReport"
                );
                assert_eq!(expanded_anchors[0].diagnostic.code, "TS2554");
            }
            other => panic!("expected ExpansionRequired, got {other:?}"),
        }

        // Also validate cargo JSON parsing cleanly.
        let cargo_json = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0004"},"message":"non-exhaustive patterns: `InvoiceStatus::Disputed` not covered","spans":[{"file_name":"src/report.rs","line_start":4,"column_start":11,"is_primary":true}]}}"#;
        let rust_diags = parse_cargo_json_diagnostics(cargo_json);
        assert_eq!(rust_diags.len(), 1);
        assert_eq!(rust_diags[0].code, "E0004");
        assert_eq!(rust_diags[0].file_path, "src/report.rs");
    }

    #[test]
    fn a_tool_missing_from_the_path_is_found_where_its_installer_puts_it() {
        let exe = format!("cargo{}", std::env::consts::EXE_SUFFIX);
        let on_path = tempfile::tempdir().expect("tempdir");
        let cargo_home = tempfile::tempdir().expect("tempdir");
        let installed = cargo_home.path().join("bin").join(&exe);
        std::fs::create_dir_all(installed.parent().expect("bin dir")).expect("mkdir");
        std::fs::write(&installed, b"").expect("fake cargo");
        let usual_places = [cargo_home.path().join("bin")];

        // Not on the PATH: the installer's directory is used.
        let empty_path = std::env::join_paths([on_path.path()]).expect("path");
        assert_eq!(
            locate_program("cargo", Some(&empty_path), &usual_places),
            installed
        );

        // On the PATH: the bare name is kept, so the PATH decides which one runs.
        std::fs::write(on_path.path().join(&exe), b"").expect("fake cargo on path");
        assert_eq!(
            locate_program("cargo", Some(&empty_path), &usual_places),
            std::path::PathBuf::from("cargo")
        );

        // Nowhere: the bare name is kept and starting it reports the failure.
        assert_eq!(
            locate_program(
                "rustfmt-that-is-not-installed",
                Some(&empty_path),
                &usual_places
            ),
            std::path::PathBuf::from("rustfmt-that-is-not-installed")
        );
    }

    #[test]
    fn real_shadow_cargo_check_auto_expands_non_exhaustive_rust_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"shadow_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        std::fs::write(
            root.join("src/lib.rs"),
            r#"pub enum InvoiceStatus {
    Draft,
    Paid,
}

pub fn format_status(s: InvoiceStatus) -> &'static str {
    match s {
        InvoiceStatus::Draft => "draft",
        InvoiceStatus::Paid => "paid",
    }
}
"#,
        )
        .expect("lib.rs");

        // The check works in a directory of its own instead of the user's cache.
        let shadow = tempfile::tempdir().expect("shadow tempdir");
        let mut config = FacetConfig::default();
        config.verify.shadow_dir = Some(shadow.path().to_string_lossy().into_owned());
        let policy = PolicyEngine::new(config).expect("policy");
        let mut coord = MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo");

        // Mount ONLY `InvoiceStatus` (depth=0, callers=false -> `format_status` is UNPROJECTED!)
        let (tx_id, enum_id) = {
            let tx = coord
                .mount(
                    &SliceRequest {
                        target: "InvoiceStatus".to_owned(),
                        depth: 0,
                        token_budget: 4000,
                        include_callers: false,
                        include_tests: false,
                        agent_role: None,
                    },
                    "agent-rust",
                    SliceMode::Interactive,
                )
                .expect("mount");
            let id = tx
                .projected
                .manifest
                .keys()
                .next()
                .expect("enum id")
                .clone();
            (tx.tx_id.clone(), id)
        };

        // Stage adding `Disputed,` variant without touching `format_status`.
        let _ = coord.stage(
            &tx_id,
            vec![AnchorPatch {
                id: enum_id,
                replace: Some(vec![TextReplace {
                    old: "    Paid,".to_owned(),
                    new: "    Paid,\n    Disputed,".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            false,
        );

        let ctx = super::TxVerifyContext::capture(&coord, &tx_id).expect("verify context");
        let check = run_shadow_compiler_check(root, &ctx);
        assert_eq!(check.compiler, "cargo check");
        match check.expansion {
            ExpansionAnalysis::ExpansionRequired {
                expanded_anchors, ..
            } => {
                assert_eq!(expanded_anchors.len(), 1);
                assert_eq!(
                    expanded_anchors[0].anchor.to_string(),
                    "rs:src/lib.rs#format_status"
                );
                assert_eq!(expanded_anchors[0].diagnostic.code, "E0004");
            }
            other => panic!("expected real cargo check E0004 expansion, got {other:?}"),
        }
    }

    #[test]
    fn parse_cargo_json_all_separates_errors_and_warnings_and_skips_summary_lines() {
        let ndjson = concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0425"},"message":"cannot find value `x`","spans":[{"file_name":"src/lib.rs","line_start":3,"column_start":5,"is_primary":true}]}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"warning","code":{"code":"unused_imports"},"message":"unused import: `std::fmt`","spans":[{"file_name":"src/lib.rs","line_start":1,"column_start":5,"is_primary":true}]}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"warning","code":null,"message":"`demo` (lib) generated 1 warning","spans":[]}}"#,
            "\n"
        );
        let (errors, warnings) = super::parse_cargo_json_all(ndjson);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].code, "E0425");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "unused_imports");
        assert_eq!(warnings[0].file_path, "src/lib.rs");
        assert_eq!(warnings[0].line, 1);
    }

    #[test]
    fn subtract_existing_drops_preexisting_warnings_and_keeps_new_ones() {
        let old = super::RawCompilerDiag {
            file_path: "src/lib.rs".to_owned(),
            line: 2,
            column: 5,
            code: "dead_code".to_owned(),
            message: "function `old_unused` is never used".to_owned(),
        };
        let fresh = super::RawCompilerDiag {
            file_path: "src/lib.rs".to_owned(),
            line: 10,
            column: 9,
            code: "unused_variables".to_owned(),
            message: "unused variable: `temp`".to_owned(),
        };
        let (kept, existing) = super::subtract_existing(vec![old.clone(), fresh.clone()], &[old]);
        assert_eq!(existing, 1);
        assert_eq!(kept, vec![fresh]);
    }

    #[test]
    fn real_shadow_cargo_check_reports_only_new_warnings_and_can_deny_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"warn_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        std::fs::write(
            root.join("src/lib.rs"),
            r#"fn preexisting_unused() -> i32 {
    42
}

pub fn compute(x: i32) -> i32 {
    x + 1
}
"#,
        )
        .expect("lib.rs");

        let shadow = tempfile::tempdir().expect("shadow tempdir");
        let mut config = FacetConfig::default();
        config.verify.shadow_dir = Some(shadow.path().to_string_lossy().into_owned());
        let policy = PolicyEngine::new(config).expect("policy");
        let mut coord = MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo");

        let (tx_id, fn_id) = {
            let tx = coord
                .mount(
                    &SliceRequest {
                        target: "compute".to_owned(),
                        depth: 0,
                        token_budget: 4000,
                        include_callers: false,
                        include_tests: false,
                        agent_role: None,
                    },
                    "agent-rust",
                    SliceMode::Interactive,
                )
                .expect("mount");
            let id = tx.projected.manifest.keys().next().expect("fn id").clone();
            (tx.tx_id.clone(), id)
        };

        let _ = coord.stage(
            &tx_id,
            vec![AnchorPatch {
                id: fn_id,
                replace: Some(vec![TextReplace {
                    old: "    x + 1".to_owned(),
                    new: "    let unused_local = 7;\n    x + 1".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            false,
        );

        let ctx = super::TxVerifyContext::capture(&coord, &tx_id).expect("verify context");

        // Default (`deny_warnings = false`): passes, subtracts `preexisting_unused`, reports only `unused_local`.
        let soft = super::run_shadow_compiler_check_with_options(root, &ctx, false);
        assert_eq!(soft.outcome, super::CompilerCheckOutcome::Passed);
        assert_eq!(soft.warnings.len(), 1, "warnings: {:?}", soft.warnings);
        assert_eq!(soft.warnings[0].code, "unused_variables");
        assert!(soft.warnings[0].message.contains("unused_local"));
        assert_eq!(soft.summary().warnings.len(), 1);

        // Strict (`deny_warnings = true`): fails and attributes the warning inside the slice.
        let strict = super::run_shadow_compiler_check_with_options(root, &ctx, true);
        assert_eq!(strict.outcome, super::CompilerCheckOutcome::Failed);
        assert_eq!(strict.warnings.len(), 1);
        assert!(
            !strict.in_slice_diagnostics.is_empty(),
            "expected in-slice diagnostic for denied warning"
        );
    }

    #[test]
    fn first_error_text_strips_ansi_color_codes() {
        let colored = concat!(
            "\x1b[1;31merror\x1b[0m: no matching package named `facet-test-crate-that-does-not-exist` found\n",
            "location searched: crates.io index\n",
            "required by package `shadow_demo v0.1.0 (/tmp/workspace)`\n",
            "note: offline mode (via `--offline`) can sometimes cause surprising resolution failures\n",
            "help: if this error is too confusing you may wish to retry without `--offline`\n"
        );
        let text = super::first_error_text(colored);
        assert!(
            text.starts_with(
                "error: no matching package named `facet-test-crate-that-does-not-exist` found"
            ),
            "unexpected text: {text}"
        );
        assert!(!text.contains('\x1b'), "ANSI escape leaked: {text}");
    }
}
