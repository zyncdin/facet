use facet_core::patch::apply_surgical_replaces;
use facet_core::{
    AccessMode, AnchorEdit, AnchorPatch, AnchorUri, FacetError, ImpactedFile, NewBlockSpec,
    PhysicalChangeKind, StructuralHash,
};
use facet_cst::jsonc::putback_json_keys;
use facet_cst::splice::{apply_disjoint_splices, reindent_block, SpanReplacement};
use facet_cst::sql::synthesize_additive_migration;
use facet_cst::{parse_file, validate_and_parse, ParsedFile, ParsedSymbol};
use facet_graph::{FileDelta, PolyglotGraph};
use facet_policy::PolicyEngine;
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use crate::imports::reconcile_ts_imports;
use crate::projector::{AnchorProjectionMeta, ProjectedSlice};

/// Materialized physical file mutation computed during `putback()` (kept in-memory during `stage`,
/// flushed atomically during `commit`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutbackFileChange {
    pub path: String,
    pub change_kind: PhysicalChangeKind,
    pub before_content: Option<String>,
    pub after_content: String,
    pub imports_reconciled: usize,
    /// The parse of `after_content` made when the change was checked, so that verification and
    /// commit reuse it instead of parsing the file again. Read it through [`Self::parsed_after`].
    #[serde(skip)]
    pub parsed: Option<Arc<ParsedFile>>,
}

impl PutbackFileChange {
    /// The parse of `after_content`, when one was made for exactly this text.
    #[must_use]
    pub fn parsed_after(&self) -> Option<Arc<ParsedFile>> {
        self.parsed
            .as_ref()
            .filter(|parsed| {
                parsed.content_hash == StructuralHash::from_str_content(&self.after_content)
            })
            .cloned()
    }
}

/// Per-anchor inverse record stored on commit so `facet undo <tx_id>` can selectively revert
/// only this transaction's anchors while preserving later disjoint peer commits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnchorUndoEntry {
    pub anchor: AnchorUri,
    pub file_path: String,
    pub before_body: String,
    pub after_body: String,
    pub before_hash: StructuralHash,
    pub after_hash: StructuralHash,
    pub is_json_i18n: bool,
    pub grouped_i18n_keys: Vec<String>,
}

/// Whole-file inverse record stored on commit so `facet undo <tx_id>` can cleanly restore
/// created, modified, deleted, or renamed files touched by `FileOp` mutations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileUndoEntry {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// Complete undo metadata persisted per committed transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoRecord {
    pub tx_id: String,
    pub commit_lsn: u64,
    pub anchors: Vec<AnchorUndoEntry>,
    pub synthesized_files: Vec<String>,
    #[serde(default)]
    pub files: Vec<FileUndoEntry>,
}

/// Deterministic output of `putback_edits()`.
#[derive(Debug, Clone)]
pub struct PutbackOutput {
    pub file_changes: BTreeMap<String, PutbackFileChange>,
    pub impacted_files: Vec<ImpactedFile>,
    pub mutated_anchors: Vec<AnchorUndoEntry>,
    pub synthesized_files: Vec<String>,
    #[allow(dead_code)]
    pub file_undo: Vec<FileUndoEntry>,
    /// Tracks whether each mutated anchor changed its exported contract/signature vs body only.
    pub contract_mutated: BTreeMap<AnchorUri, bool>,
}

impl PutbackOutput {
    /// The index updates that turn a graph of the repository into the graph of the repository
    /// with these file changes applied: a removal for each deleted file, the re-parsed content
    /// for every other one. Files under a `[forbidden]` path keep their text but are not parsed.
    #[must_use]
    pub fn file_deltas(&self, policy: &PolicyEngine) -> Vec<FileDelta> {
        self.file_changes
            .iter()
            .map(|(path, change)| {
                if change.change_kind == PhysicalChangeKind::Deleted {
                    return FileDelta {
                        path: path.clone(),
                        content: None,
                        parsed: None,
                    };
                }
                let parsed = if policy.is_path_forbidden(path) {
                    None
                } else {
                    change
                        .parsed_after()
                        .or_else(|| parse_file(path, &change.after_content).ok().map(Arc::new))
                };
                FileDelta {
                    path: path.clone(),
                    content: Some(Arc::from(change.after_content.as_str())),
                    parsed,
                }
            })
            .collect()
    }
}

/// Backward lens pass (`putback`): validates policy rules, applies surgical or full-block edits
/// against a [`ProjectedSlice`], splices modified CST blocks losslessly onto physical file content,
/// reconciles TS/JS imports, and synthesizes additive SQL migrations without mutating history.
pub fn putback_edits(
    graph: &PolyglotGraph,
    projected: &ProjectedSlice,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    patches: &[AnchorPatch],
    new_blocks: &[NewBlockSpec],
) -> Result<PutbackOutput, FacetError> {
    // Group span splices by physical file so multiple edited anchors in one file splice bottom-up cleanly.
    let mut span_splices_by_file: BTreeMap<String, Vec<SpanReplacement>> = BTreeMap::new();
    let mut span_edits_by_file: BTreeMap<String, Vec<SpanEdit>> = BTreeMap::new();
    let mut mutated_bodies_by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut file_changes: BTreeMap<String, PutbackFileChange> = BTreeMap::new();
    let mut mutated_anchors = Vec::new();
    let mut synthesized_files = Vec::new();
    let mut contract_mutated: BTreeMap<AnchorUri, bool> = BTreeMap::new();

    let slice_anchors: Vec<AnchorUri> = projected
        .manifest
        .values()
        .map(|m| m.anchor.clone())
        .collect();

    let mut folded: Vec<FoldedEdit> = Vec::new();
    for wire_patch in patches {
        let (id, edit, opt_expected_hash) =
            wire_patch
                .clone()
                .into_edit()
                .map_err(|reason| FacetError::AnchorCorrupted {
                    anchor: wire_patch.id.clone(),
                    reason,
                })?;

        let meta = projected
            .manifest
            .get(&id)
            .ok_or_else(|| FacetError::UnknownAnchorInTx {
                tx_id: projected.document.header.tx_id.clone(),
                anchor_id: id.clone(),
            })?;

        // Fail-closed write policy gate (blocks [readonly:boundary], [readonly:policy], [forbidden]).
        policy.enforce_writable(&meta.anchor, meta.access_mode, agent_role)?;

        // Optional optimistic hash verification when supplied by stateless/VFS callers.
        if let Some(expected) = opt_expected_hash {
            if expected != meta.hash {
                return Err(FacetError::AnchorCorrupted {
                    anchor: meta.anchor.to_string(),
                    reason: format!(
                        "hash mismatch: expected `{}`, snapshot has `{}`",
                        expected, meta.hash
                    ),
                });
            }
        }

        // Fold patches per anchor in order: a later patch on the same anchor edits the body the
        // earlier one produced, the way successive edits to a file build on each other.
        let slot = match folded.iter().position(|f| f.id == id) {
            Some(slot) => slot,
            None => {
                folded.push(FoldedEdit {
                    id: id.clone(),
                    new_body: meta.current_body.clone(),
                    rewrites_whole_anchor: false,
                });
                folded.len() - 1
            }
        };
        let entry = &mut folded[slot];
        match edit {
            AnchorEdit::Replace(replaces) => {
                // The error names the anchor: its id says nothing outside this slice.
                let named = format!("{} ({id})", meta.anchor);
                entry.new_body = apply_surgical_replaces(&named, &entry.new_body, &replaces)?;
            }
            // A full-body edit or delete asserts the anchor's entire text, nested anchors included.
            AnchorEdit::FullBody(body) => {
                entry.new_body = body;
                entry.rewrites_whole_anchor = true;
            }
            AnchorEdit::Delete => {
                entry.new_body = String::new();
                entry.rewrites_whole_anchor = true;
            }
        }
    }

    for FoldedEdit {
        id,
        new_body,
        rewrites_whole_anchor,
    } in folded
    {
        let Some(meta) = projected.manifest.get(&id) else {
            continue;
        };

        // Strict Hippocraticness (PutGet): skip byte mutation completely if content is unchanged!
        if new_body == meta.current_body {
            continue;
        }

        let after_hash = StructuralHash::from_str_content(&new_body);

        // Case A: Folded `[writable:additive]` PostgreSQL table -> synthesize next numbered migration!
        if meta.access_mode == AccessMode::WritableAdditive {
            if let Some(tbl_name) = &meta.sql_table_name {
                let baseline = graph.sql_catalog.tables.get(tbl_name).ok_or_else(|| {
                    FacetError::Internal(format!("missing folded table `{tbl_name}`"))
                })?;

                let role_allows_destructive = agent_role
                    .and_then(|r| policy.config().roles.get(r))
                    .is_some_and(|rc| rc.allow_destructive_sql);

                let target_migrations_dir = meta.anchor.path();
                let dir_prefix = format!("{}/", target_migrations_dir.trim_end_matches('/'));
                let dir_migrations: Vec<String> = graph
                    .sql_catalog
                    .migration_files
                    .iter()
                    .filter(|p| p.starts_with(&dir_prefix))
                    .cloned()
                    .collect();
                let existing_for_dir = if dir_migrations.is_empty() {
                    &graph.sql_catalog.migration_files
                } else {
                    &dir_migrations
                };

                let synth = synthesize_additive_migration(
                    baseline,
                    &new_body,
                    target_migrations_dir,
                    existing_for_dir,
                    &policy.config().policy.sql_migrations,
                    role_allows_destructive,
                )?;

                if let Some(first_v) = synth.violations.first() {
                    return Err(FacetError::PolicyViolation {
                        anchor: meta.anchor.to_string(),
                        mode: meta.access_mode.to_string(),
                        reason: format!(
                            "[{}] {} — {}",
                            first_v.code, first_v.message, first_v.hint
                        ),
                    });
                }

                if !synth.ops.is_empty() {
                    synthesized_files.push(synth.filename.clone());
                    file_changes.insert(
                        synth.filename.clone(),
                        PutbackFileChange {
                            path: synth.filename,
                            change_kind: PhysicalChangeKind::SynthesizedMigration,
                            before_content: None,
                            after_content: synth.sql,
                            imports_reconciled: 0,
                            parsed: None,
                        },
                    );
                    contract_mutated.insert(meta.anchor.clone(), true);
                    mutated_anchors.push(build_undo_entry(meta, &new_body, after_hash));
                }
                continue;
            }
        }

        // Case B: Grouped JSON / JSONC i18n keys -> lossless `jsonc-parser` CST splice!
        if !meta.grouped_i18n_keys.is_empty() {
            let physical = file_changes
                .get(&meta.file_path)
                .map(|fc| fc.after_content.as_str())
                .or_else(|| graph.files.get(&meta.file_path).map(std::sync::Arc::as_ref))
                .ok_or_else(|| {
                    FacetError::Internal(format!("missing physical file `{}`", meta.file_path))
                })?;
            let updated_json = putback_json_keys(physical, &meta.grouped_i18n_keys, &new_body)?;
            file_changes.insert(
                meta.file_path.clone(),
                PutbackFileChange {
                    path: meta.file_path.clone(),
                    change_kind: PhysicalChangeKind::Modified,
                    before_content: graph.files.get(&meta.file_path).map(|s| s.to_string()),
                    after_content: updated_json,
                    imports_reconciled: 0,
                    parsed: None,
                },
            );
            contract_mutated.insert(meta.anchor.clone(), true);
            mutated_anchors.push(build_undo_entry(meta, &new_body, after_hash));
            continue;
        }

        // Case C: Standard code/config CST span splice.
        let fmt = meta
            .format_meta
            .as_ref()
            .ok_or_else(|| FacetError::AnchorCorrupted {
                anchor: meta.anchor.to_string(),
                reason: "anchor has no physical CST span (read-only stub cannot be spliced)"
                    .to_owned(),
            })?;

        let reindented = if new_body.is_empty() {
            String::new()
        } else {
            reindent_block(&new_body, fmt)
        };

        span_splices_by_file
            .entry(meta.file_path.clone())
            .or_default()
            .push(SpanReplacement {
                span: fmt.byte_span.clone(),
                replacement: reindented,
            });
        span_edits_by_file
            .entry(meta.file_path.clone())
            .or_default()
            .push(SpanEdit {
                anchor: meta.anchor.clone(),
                span: fmt.byte_span.clone(),
                rewrites_whole_anchor,
            });
        mutated_bodies_by_file
            .entry(meta.file_path.clone())
            .or_default()
            .push(new_body.clone());

        // Classify whether the exported contract/signature changed vs. internal body only.
        let is_contract_change = detect_contract_change(&meta.current_body, &new_body);
        contract_mutated.insert(meta.anchor.clone(), is_contract_change);
        mutated_anchors.push(build_undo_entry(meta, &new_body, after_hash));
    }

    // A new block that names a sibling is written right after it, at the sibling's
    // indentation and in the file's line endings.
    for nb in new_blocks {
        let Some(sibling) = nb.insert_after.as_deref() else {
            continue;
        };
        let eval = policy.evaluate_anchor(&nb.anchor, agent_role, AccessMode::Writable);
        policy.enforce_writable(&nb.anchor, eval.access_mode, agent_role)?;

        let path = nb.anchor.path();
        let placement = projected
            .manifest
            .values()
            .filter(|meta| meta.file_path == path)
            .find(|meta| {
                meta.id == sibling
                    || meta.anchor.selector() == sibling
                    || meta.anchor.to_string() == sibling
            })
            .and_then(|meta| meta.format_meta.as_ref())
            .ok_or_else(|| FacetError::AnchorCorrupted {
                anchor: nb.anchor.to_string(),
                reason: format!(
                    "`insert_after` names `{sibling}`, which is not an anchor of `{path}` in this slice"
                ),
            })?;
        let newline = placement.newline_style;
        let block = reindent_block(nb.body.trim_end(), placement);
        let end = placement.byte_span.end;
        span_splices_by_file
            .entry(path.to_owned())
            .or_default()
            .push(SpanReplacement {
                span: end..end,
                replacement: format!("{newline}{newline}{block}"),
            });
        mutated_bodies_by_file
            .entry(path.to_owned())
            .or_default()
            .push(nb.body.clone());
        contract_mutated.insert(nb.anchor.clone(), true);
    }

    // Apply all collected bottom-up CST splices + import reconciliation + syntax verification.
    for (file_path, replacements) in span_splices_by_file {
        let original = graph
            .files
            .get(&file_path)
            .ok_or_else(|| FacetError::Internal(format!("missing physical file `{file_path}`")))?;
        let span_edits = span_edits_by_file
            .get(&file_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        reject_overlapping_span_edits(span_edits)?;
        let spliced = apply_disjoint_splices(original, replacements)?;
        let bodies = mutated_bodies_by_file
            .get(&file_path)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let rec = reconcile_ts_imports(
            &file_path,
            original,
            &spliced,
            bodies,
            &slice_anchors,
            graph,
        );
        let scheme = facet_core::AnchorScheme::from_path(&file_path);
        let parsed = validate_and_parse(&file_path, scheme, &rec.updated_source)?.map(Arc::new);

        // Anchors nested inside an edited anchor are written too, so SSI must see them.
        for (nested, contract_changed) in
            nested_anchor_writes(graph, &file_path, span_edits, parsed.as_deref())
        {
            contract_mutated
                .entry(nested)
                .and_modify(|v| *v |= contract_changed)
                .or_insert(contract_changed);
        }

        file_changes.insert(
            file_path.clone(),
            PutbackFileChange {
                path: file_path,
                change_kind: PhysicalChangeKind::Modified,
                before_content: Some(original.to_string()),
                after_content: rec.updated_source,
                imports_reconciled: rec.imports_added,
                parsed,
            },
        );
    }

    // Handle newly created blocks/files inside the transaction.
    // New blocks without `insert_after` append at EOF, except non-test Rust items which are
    // inserted before any trailing top-level `#[cfg(test)]` module.
    for nb in new_blocks.iter().filter(|nb| nb.insert_after.is_none()) {
        let eval = policy.evaluate_anchor(&nb.anchor, agent_role, AccessMode::Writable);
        policy.enforce_writable(&nb.anchor, eval.access_mode, agent_role)?;

        let path = nb.anchor.path().to_owned();
        if let Some(existing_fc) = file_changes.get_mut(&path) {
            existing_fc.after_content =
                append_new_block_text(&existing_fc.after_content, nb.anchor.scheme(), &nb.body);
            existing_fc.parsed =
                validate_and_parse(&path, nb.anchor.scheme(), &existing_fc.after_content)?
                    .map(Arc::new);
        } else if let Some(existing_src) = graph.files.get(&path) {
            let next = append_new_block_text(existing_src, nb.anchor.scheme(), &nb.body);
            let parsed = validate_and_parse(&path, nb.anchor.scheme(), &next)?.map(Arc::new);
            file_changes.insert(
                path.clone(),
                PutbackFileChange {
                    path,
                    change_kind: PhysicalChangeKind::Modified,
                    before_content: Some(existing_src.to_string()),
                    after_content: next,
                    imports_reconciled: 0,
                    parsed,
                },
            );
        } else {
            let content = if nb.body.ends_with('\n') {
                nb.body.clone()
            } else {
                format!("{}\n", nb.body)
            };
            let parsed = validate_and_parse(&path, nb.anchor.scheme(), &content)?.map(Arc::new);
            synthesized_files.push(path.clone());
            file_changes.insert(
                path.clone(),
                PutbackFileChange {
                    path,
                    change_kind: PhysicalChangeKind::Created,
                    before_content: None,
                    after_content: content,
                    imports_reconciled: 0,
                    parsed,
                },
            );
        }
        contract_mutated.insert(nb.anchor.clone(), true);
    }

    let impacted_files: Vec<ImpactedFile> = file_changes
        .values()
        .map(|fc| ImpactedFile {
            path: fc.path.clone(),
            change_kind: fc.change_kind,
            imports_reconciled: fc.imports_reconciled,
        })
        .collect();

    Ok(PutbackOutput {
        file_changes,
        impacted_files,
        mutated_anchors,
        synthesized_files,
        file_undo: Vec::new(),
        contract_mutated,
    })
}

/// Generates a clean standard unified diff preview across all files in [`PutbackOutput`].
#[must_use]
pub fn compute_unified_diff(output: &PutbackOutput) -> String {
    render_diff(output, false)
}

/// The diff as a write response shows it: every change to a file that stays. A file the
/// transaction creates or deletes is named with its size, since its lines are what the caller
/// sent or what is gone.
#[must_use]
pub fn compute_diff_summary(output: &PutbackOutput) -> String {
    render_diff(output, true)
}

fn render_diff(output: &PutbackOutput, whole_files_by_name: bool) -> String {
    let mut out = String::new();
    for fc in output.file_changes.values() {
        let before = fc.before_content.as_deref().unwrap_or("");
        let old_hdr = if fc.before_content.is_some() {
            format!("a/{}", fc.path)
        } else {
            "/dev/null".to_owned()
        };
        let new_hdr = if fc.change_kind == PhysicalChangeKind::Deleted {
            "/dev/null".to_owned()
        } else {
            format!("b/{}", fc.path)
        };
        let whole_file = match fc.change_kind {
            PhysicalChangeKind::Created => Some(("new", fc.after_content.as_str())),
            PhysicalChangeKind::Deleted => Some(("deleted", before)),
            PhysicalChangeKind::Modified | PhysicalChangeKind::SynthesizedMigration => None,
        };
        if let (true, Some((what, text))) = (whole_files_by_name, whole_file) {
            let lines = text.lines().count();
            let unit = if lines == 1 { "line" } else { "lines" };
            out.push_str(&format!(
                "--- {old_hdr}\n+++ {new_hdr}\n@@ {what} file, {lines} {unit} @@\n"
            ));
            continue;
        }
        let diff = TextDiff::from_lines(before, &fc.after_content);
        out.push_str(&format!(
            "{}",
            diff.unified_diff().header(&old_hdr, &new_hdr)
        ));
    }
    out
}

/// The net result of every staged patch on one anchor.
struct FoldedEdit {
    id: String,
    new_body: String,
    rewrites_whole_anchor: bool,
}

/// One staged span splice, kept alongside its anchor so nested anchors can be reasoned about.
struct SpanEdit {
    anchor: AnchorUri,
    span: Range<usize>,
    rewrites_whole_anchor: bool,
}

/// Anchors can contain one another (a class spans its methods). Two edits whose spans overlap
/// cannot be spliced independently, so the stage is rejected with both anchors named.
fn reject_overlapping_span_edits(edits: &[SpanEdit]) -> Result<(), FacetError> {
    let mut ordered: Vec<&SpanEdit> = edits.iter().collect();
    ordered.sort_by_key(|e| (e.span.start, std::cmp::Reverse(e.span.end)));
    for pair in ordered.windows(2) {
        let (outer, inner) = (pair[0], pair[1]);
        if inner.span.start < outer.span.end {
            return Err(FacetError::AnchorCorrupted {
                anchor: inner.anchor.to_string(),
                reason: format!(
                    "this edit overlaps the staged edit of enclosing anchor `{}`; anchors that contain one another cannot both be edited in one stage, so fold both changes into one of them",
                    outer.anchor
                ),
            });
        }
    }
    Ok(())
}

/// Returns the anchors nested inside an edited span that the edit also writes, each with
/// whether its contract changed. A surgical replace writes only the nested anchors whose text
/// changed; a whole-anchor rewrite writes all of them, because it replaces their text with
/// whatever the author last saw.
fn nested_anchor_writes(
    graph: &PolyglotGraph,
    file_path: &str,
    edits: &[SpanEdit],
    after: Option<&ParsedFile>,
) -> Vec<(AnchorUri, bool)> {
    let Some(before) = graph.parsed_files.get(file_path) else {
        return Vec::new();
    };
    let nested: Vec<(&ParsedSymbol, bool)> = before
        .symbols
        .iter()
        .filter_map(|sym| {
            let mut enclosing = edits.iter().filter(|e| {
                e.anchor != sym.anchor
                    && e.span.start <= sym.byte_span.start
                    && sym.byte_span.end <= e.span.end
            });
            let first = enclosing.next()?;
            let rewritten =
                first.rewrites_whole_anchor || enclosing.any(|e| e.rewrites_whole_anchor);
            Some((sym, rewritten))
        })
        .collect();
    if nested.is_empty() {
        return Vec::new();
    }

    // A file that no longer parses has none of its nested anchors left as they were.
    let after: BTreeMap<&AnchorUri, &ParsedSymbol> = after
        .map(|parsed| {
            parsed
                .symbols
                .iter()
                .map(|sym| (&sym.anchor, sym))
                .collect()
        })
        .unwrap_or_default();

    nested
        .into_iter()
        .filter_map(|(sym, rewritten)| match after.get(&sym.anchor) {
            None => Some((sym.anchor.clone(), true)),
            Some(now) if now.hash != sym.hash => {
                Some((sym.anchor.clone(), now.contract_hash != sym.contract_hash))
            }
            Some(_) => rewritten.then(|| (sym.anchor.clone(), false)),
        })
        .collect()
}

fn build_undo_entry(
    meta: &AnchorProjectionMeta,
    new_body: &str,
    after_hash: StructuralHash,
) -> AnchorUndoEntry {
    AnchorUndoEntry {
        anchor: meta.anchor.clone(),
        file_path: meta.file_path.clone(),
        before_body: meta.current_body.clone(),
        after_body: new_body.to_owned(),
        before_hash: meta.hash.clone(),
        after_hash,
        is_json_i18n: !meta.grouped_i18n_keys.is_empty(),
        grouped_i18n_keys: meta.grouped_i18n_keys.clone(),
    }
}

fn append_new_block_text(existing: &str, scheme: facet_core::AnchorScheme, body: &str) -> String {
    let nl = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let trimmed = body.trim_end_matches(['\r', '\n']);
    let normalized = if nl == "\r\n" {
        trimmed.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        trimmed.replace("\r\n", "\n")
    };

    if scheme == facet_core::AnchorScheme::Rs && !facet_cst::is_rust_test_module(body) {
        if let Some(offset) = facet_cst::rust_test_module_insert_offset(existing) {
            let prefix = existing[..offset].trim_end_matches([' ', '\t', '\r', '\n']);
            let suffix = &existing[offset..];
            return if prefix.is_empty() {
                format!("{normalized}{nl}{nl}{suffix}")
            } else {
                format!("{prefix}{nl}{nl}{normalized}{nl}{nl}{suffix}")
            };
        }
    }

    let prefix = existing.trim_end_matches(['\r', '\n']);
    if prefix.is_empty() {
        format!("{normalized}{nl}")
    } else {
        format!("{prefix}{nl}{nl}{normalized}{nl}")
    }
}

/// Compares the declaration header (up to the opening body `{`) between `old_body` and `new_body`
/// to distinguish `CONTRACT_MUTATION` from `INTERNAL_BODY_ONLY` edits for Cahill SSI.
fn detect_contract_change(old_body: &str, new_body: &str) -> bool {
    let old_sig = old_body.split('{').next().unwrap_or(old_body).trim();
    let new_sig = new_body.split('{').next().unwrap_or(new_body).trim();
    if old_sig != new_sig {
        return true;
    }
    // Type aliases / enums / interfaces have their contract inside the full body.
    let trimmed = new_body.trim_start();
    trimmed.starts_with("export type ")
        || trimmed.starts_with("export interface ")
        || trimmed.starts_with("export enum ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("pub enum ")
}
