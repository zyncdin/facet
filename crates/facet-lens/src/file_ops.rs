use facet_core::patch::apply_surgical_replaces;
use facet_core::{
    AccessMode, AnchorScheme, AnchorUri, FacetError, FileOp, ImpactedFile, PhysicalChangeKind,
    StructuralHash,
};
use facet_cst::{parse_file, validate_and_parse, ParsedSymbol};
use facet_graph::PolyglotGraph;
use facet_policy::PolicyEngine;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::putback::{FileUndoEntry, PutbackFileChange, PutbackOutput};

const MAX_FILE_OP_BYTES: usize = 2 * 1024 * 1024;

/// Builds the canonical whole-file `@file` anchor for a workspace-relative path, rejecting
/// empty paths, traversal (`..`), absolute paths, and read-only `@ext/` external roots.
pub fn file_anchor(path: &str) -> Result<AnchorUri, FacetError> {
    let norm = path.trim().replace('\\', "/");
    if norm.is_empty() {
        return Err(FacetError::InvalidAnchorUri {
            uri: path.to_owned(),
            reason: "file path must be non-empty".to_owned(),
        });
    }
    let stripped = norm.strip_prefix("./").unwrap_or(&norm);
    if stripped.starts_with("@ext/") {
        return Err(FacetError::PolicyViolation {
            anchor: norm,
            mode: AccessMode::ReadonlyBoundary.to_string(),
            reason: "external roots are read-only".to_owned(),
        });
    }
    AnchorUri::new(AnchorScheme::from_path(stripped), stripped, "@file")
}

/// Applies transactional whole-file operations (`Create`, `Write`, `Replace`, `Delete`, `Rename`)
/// on top of an existing [`PutbackOutput`], enforcing policy gates, syntax validation, undo
/// tracking, and symbol-level SSI conflict sets.
pub fn apply_file_ops(
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    mut output: PutbackOutput,
    ops: &[FileOp],
) -> Result<PutbackOutput, FacetError> {
    if ops.is_empty() {
        return Ok(output);
    }

    // Track `path -> (initial_before_content, is_structural_create_delete_rename)`.
    let mut touched: BTreeMap<String, (Option<String>, bool)> = BTreeMap::new();

    for op in ops {
        match op {
            FileOp::Create { path, content } => {
                apply_create(
                    path,
                    content,
                    graph,
                    policy,
                    agent_role,
                    &mut output,
                    &mut touched,
                )?;
            }
            FileOp::Write { path, content } => {
                let anchor = check_file_policy(path, false, policy, agent_role)?;
                let norm = anchor.path().to_owned();
                check_size(&norm, content)?;
                if current_view(&norm, graph, &output).is_none() {
                    return Err(FacetError::AnchorCorrupted {
                        anchor: norm,
                        reason: "file does not exist".to_owned(),
                    });
                }
                let parsed = validate_and_parse(&norm, AnchorScheme::from_path(&norm), content)?
                    .map(Arc::new);

                let before = original_content(&norm, graph, &output);
                record_touched(&mut touched, &norm, before.clone(), false);
                let kind = if before.is_none() {
                    PhysicalChangeKind::Created
                } else {
                    PhysicalChangeKind::Modified
                };
                output.file_changes.insert(
                    norm.clone(),
                    PutbackFileChange {
                        path: norm,
                        change_kind: kind,
                        before_content: before,
                        after_content: content.clone(),
                        imports_reconciled: 0,
                        parsed,
                    },
                );
            }
            FileOp::Replace { path, replace } => {
                let anchor = check_file_policy(path, false, policy, agent_role)?;
                let norm = anchor.path().to_owned();
                let Some(cur) = current_view(&norm, graph, &output) else {
                    return Err(FacetError::AnchorCorrupted {
                        anchor: norm,
                        reason: "file does not exist".to_owned(),
                    });
                };
                if replace.is_empty() {
                    return Err(FacetError::AnchorCorrupted {
                        anchor: norm,
                        reason: "replace list must be non-empty".to_owned(),
                    });
                }
                let updated = apply_surgical_replaces(&norm, &cur, replace)?;
                check_size(&norm, &updated)?;
                let parsed = validate_and_parse(&norm, AnchorScheme::from_path(&norm), &updated)?
                    .map(Arc::new);

                let before = original_content(&norm, graph, &output);
                record_touched(&mut touched, &norm, before.clone(), false);
                let kind = if before.is_none() {
                    PhysicalChangeKind::Created
                } else {
                    PhysicalChangeKind::Modified
                };
                output.file_changes.insert(
                    norm.clone(),
                    PutbackFileChange {
                        path: norm,
                        change_kind: kind,
                        before_content: before,
                        after_content: updated,
                        imports_reconciled: 0,
                        parsed,
                    },
                );
            }
            FileOp::Delete { path } => {
                apply_delete(path, graph, policy, agent_role, &mut output, &mut touched)?;
            }
            FileOp::Rename { from, to } => {
                let from_anchor = file_anchor(from)?;
                let to_anchor = file_anchor(to)?;
                let Some(content) = current_view(from_anchor.path(), graph, &output) else {
                    return Err(FacetError::AnchorCorrupted {
                        anchor: from_anchor.path().to_owned(),
                        reason: "source file does not exist".to_owned(),
                    });
                };
                if from_anchor.path() == to_anchor.path() {
                    check_file_policy(from, false, policy, agent_role)?;
                    continue;
                }
                apply_delete(from, graph, policy, agent_role, &mut output, &mut touched)?;
                apply_create(
                    to,
                    &content,
                    graph,
                    policy,
                    agent_role,
                    &mut output,
                    &mut touched,
                )?;
            }
        }
    }

    // Record FileUndoEntry and compute @file + symbol-level SSI write sets for each touched path.
    for (path, (initial_before, is_structural)) in touched {
        let final_after = output.file_changes.get(&path).and_then(|fc| {
            if fc.change_kind == PhysicalChangeKind::Deleted {
                None
            } else {
                Some(fc.after_content.clone())
            }
        });

        if initial_before.is_none() && final_after.is_none() {
            continue;
        }

        if let Some(existing) = output.file_undo.iter_mut().find(|u| u.path == path) {
            existing.after = final_after.clone();
        } else {
            output.file_undo.push(FileUndoEntry {
                path: path.clone(),
                before: initial_before.clone(),
                after: final_after.clone(),
            });
        }

        let f_anchor = file_anchor(&path)?;
        output
            .contract_mutated
            .entry(f_anchor)
            .and_modify(|v| *v |= is_structural)
            .or_insert(is_structural);

        // Symbol-level SSI diff: compare old vs new CST symbols so concurrent anchor edits
        // on the same symbol collide under Cahill SSI / First-Committer-Wins!
        let old_syms = collect_old_symbols(graph, &path, initial_before.as_deref());
        let new_syms = final_after
            .as_deref()
            .and_then(|src| {
                output
                    .file_changes
                    .get(&path)
                    .and_then(PutbackFileChange::parsed_after)
                    .or_else(|| parse_file(&path, src).ok().map(Arc::new))
            })
            .map(|pf| index_symbols(&pf.symbols))
            .unwrap_or_default();

        let all_anchors: BTreeSet<AnchorUri> =
            old_syms.keys().chain(new_syms.keys()).cloned().collect();

        for anchor in all_anchors {
            match (old_syms.get(&anchor), new_syms.get(&anchor)) {
                (Some(_), None) | (None, Some(_)) => {
                    output
                        .contract_mutated
                        .entry(anchor)
                        .and_modify(|v| *v = true)
                        .or_insert(true);
                }
                (Some((old_hash, old_contract)), Some((new_hash, new_contract))) => {
                    if old_hash != new_hash {
                        let contract_changed = old_contract != new_contract;
                        output
                            .contract_mutated
                            .entry(anchor)
                            .and_modify(|v| *v |= contract_changed)
                            .or_insert(contract_changed);
                    }
                }
                (None, None) => {}
            }
        }
    }

    output.impacted_files = output
        .file_changes
        .values()
        .map(|fc| ImpactedFile {
            path: fc.path.clone(),
            change_kind: fc.change_kind,
            imports_reconciled: fc.imports_reconciled,
        })
        .collect();

    Ok(output)
}

fn apply_create(
    path: &str,
    content: &str,
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    output: &mut PutbackOutput,
    touched: &mut BTreeMap<String, (Option<String>, bool)>,
) -> Result<(), FacetError> {
    let anchor = check_file_policy(path, true, policy, agent_role)?;
    let norm = anchor.path().to_owned();
    check_size(&norm, content)?;

    let was_deleted_in_tx = output
        .file_changes
        .get(&norm)
        .is_some_and(|fc| fc.change_kind == PhysicalChangeKind::Deleted);
    let already_exists = current_view(&norm, graph, output).is_some()
        || (!was_deleted_in_tx && exists_on_disk(&norm, graph));
    if already_exists {
        return Err(FacetError::AnchorCorrupted {
            anchor: norm,
            reason: "file already exists".to_owned(),
        });
    }

    let parsed = validate_and_parse(&norm, AnchorScheme::from_path(&norm), content)?.map(Arc::new);

    let initial_before = if was_deleted_in_tx {
        output
            .file_changes
            .get(&norm)
            .and_then(|fc| fc.before_content.clone())
    } else {
        None
    };
    record_touched(touched, &norm, initial_before.clone(), true);

    if let Some(existing_fc) = output.file_changes.get_mut(&norm) {
        if existing_fc.change_kind == PhysicalChangeKind::Deleted {
            existing_fc.change_kind = PhysicalChangeKind::Modified;
            existing_fc.after_content = content.to_owned();
            existing_fc.parsed = parsed;
            return Ok(());
        }
    }

    output.file_changes.insert(
        norm.clone(),
        PutbackFileChange {
            path: norm,
            change_kind: PhysicalChangeKind::Created,
            before_content: None,
            after_content: content.to_owned(),
            imports_reconciled: 0,
            parsed,
        },
    );
    Ok(())
}

fn apply_delete(
    path: &str,
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
    output: &mut PutbackOutput,
    touched: &mut BTreeMap<String, (Option<String>, bool)>,
) -> Result<(), FacetError> {
    let anchor = check_file_policy(path, false, policy, agent_role)?;
    let norm = anchor.path().to_owned();

    if current_view(&norm, graph, output).is_none() {
        return Err(FacetError::AnchorCorrupted {
            anchor: norm,
            reason: "file does not exist".to_owned(),
        });
    }
    if output.mutated_anchors.iter().any(|m| m.file_path == norm) {
        return Err(FacetError::AnchorCorrupted {
            anchor: norm,
            reason: "cannot delete a file with staged anchor edits".to_owned(),
        });
    }

    let before = original_content(&norm, graph, output);
    record_touched(touched, &norm, before.clone(), true);

    if output
        .file_changes
        .get(&norm)
        .is_some_and(|fc| fc.change_kind == PhysicalChangeKind::Created)
    {
        output.file_changes.remove(&norm);
    } else {
        output.file_changes.insert(
            norm.clone(),
            PutbackFileChange {
                path: norm,
                change_kind: PhysicalChangeKind::Deleted,
                before_content: before,
                after_content: String::new(),
                imports_reconciled: 0,
                parsed: None,
            },
        );
    }
    Ok(())
}

fn check_file_policy(
    path: &str,
    is_create_target: bool,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
) -> Result<AnchorUri, FacetError> {
    let anchor = file_anchor(path)?;
    let eval = policy.evaluate_anchor(&anchor, agent_role, AccessMode::Writable);
    if eval.access_mode == AccessMode::WritableAdditive {
        if !is_create_target {
            return Err(FacetError::PolicyViolation {
                anchor: anchor.to_string(),
                mode: eval.access_mode.to_string(),
                reason: "append-only path: existing files are immutable".to_owned(),
            });
        }
        return Ok(anchor);
    }
    policy.enforce_writable(&anchor, eval.access_mode, agent_role)?;
    Ok(anchor)
}

fn check_size(path: &str, content: &str) -> Result<(), FacetError> {
    if content.len() > MAX_FILE_OP_BYTES {
        return Err(FacetError::AnchorCorrupted {
            anchor: path.to_owned(),
            reason: format!("file content ({} bytes) exceeds 2 MiB limit", content.len()),
        });
    }
    Ok(())
}

fn current_view(path: &str, graph: &PolyglotGraph, output: &PutbackOutput) -> Option<String> {
    if let Some(fc) = output.file_changes.get(path) {
        if fc.change_kind == PhysicalChangeKind::Deleted {
            return None;
        }
        return Some(fc.after_content.clone());
    }
    graph.read_file_text(path).map(Cow::into_owned)
}

fn original_content(path: &str, graph: &PolyglotGraph, output: &PutbackOutput) -> Option<String> {
    if let Some(fc) = output.file_changes.get(path) {
        return fc.before_content.clone();
    }
    graph.read_file_text(path).map(Cow::into_owned)
}

fn exists_on_disk(path: &str, graph: &PolyglotGraph) -> bool {
    graph
        .repo_root
        .as_ref()
        .is_some_and(|root| root.join(path).exists())
}

fn record_touched(
    touched: &mut BTreeMap<String, (Option<String>, bool)>,
    path: &str,
    initial_before: Option<String>,
    structural: bool,
) {
    touched
        .entry(path.to_owned())
        .and_modify(|(_, flag)| *flag |= structural)
        .or_insert((initial_before, structural));
}

fn collect_old_symbols(
    graph: &PolyglotGraph,
    path: &str,
    before: Option<&str>,
) -> BTreeMap<AnchorUri, (StructuralHash, StructuralHash)> {
    if let Some(pf) = graph.parsed_files.get(path) {
        return index_symbols(&pf.symbols);
    }
    before
        .and_then(|src| parse_file(path, src).ok())
        .map(|pf| index_symbols(&pf.symbols))
        .unwrap_or_default()
}

fn index_symbols(
    symbols: &[ParsedSymbol],
) -> BTreeMap<AnchorUri, (StructuralHash, StructuralHash)> {
    symbols
        .iter()
        .map(|s| (s.anchor.clone(), (s.hash.clone(), s.contract_hash.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{apply_file_ops, file_anchor};
    use crate::putback::PutbackOutput;
    use facet_core::{FacetError, FileOp, PhysicalChangeKind, TextReplace};
    use facet_graph::PolyglotGraph;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    fn empty_output() -> PutbackOutput {
        PutbackOutput {
            file_changes: BTreeMap::new(),
            impacted_files: Vec::new(),
            mutated_anchors: Vec::new(),
            synthesized_files: Vec::new(),
            file_undo: Vec::new(),
            contract_mutated: BTreeMap::new(),
        }
    }

    fn fixture() -> (PolyglotGraph, PolicyEngine) {
        let mut files = BTreeMap::new();
        files.insert(
            "src/a.ts".to_owned(),
            "export function f1(): number { return 1; }\nexport function f2(): number { return 2; }\n"
                .to_owned(),
        );
        files.insert(
            "db/migrations/0001_init.sql".to_owned(),
            "CREATE TABLE items (id int PRIMARY KEY);\n".to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        (graph, policy)
    }

    #[test]
    fn file_ops_cover_create_replace_delete_rename_policy_and_syntax_gates() {
        let (graph, policy) = fixture();

        // 1. Create new file.
        let created = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: "src/new.ts".to_owned(),
                content: "export function made(): number { return 7; }\n".to_owned(),
            }],
        )
        .expect("create");
        assert_eq!(
            created.file_changes["src/new.ts"].change_kind,
            PhysicalChangeKind::Created
        );
        assert_eq!(
            created
                .contract_mutated
                .get(&file_anchor("src/new.ts").unwrap()),
            Some(&true)
        );

        // 2. Replace body of f1 -> Modified, contract_mutated has ts:src/a.ts#f1 = false and @file.
        let replaced = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Replace {
                path: "src/a.ts".to_owned(),
                replace: vec![TextReplace {
                    old: "return 1;".to_owned(),
                    new: "return 10;".to_owned(),
                    all: false,
                }],
            }],
        )
        .expect("replace");
        assert_eq!(
            replaced.file_changes["src/a.ts"].change_kind,
            PhysicalChangeKind::Modified
        );
        let f1_anchor = "ts:src/a.ts#f1".parse().expect("f1 anchor");
        assert_eq!(replaced.contract_mutated.get(&f1_anchor), Some(&false));
        assert_eq!(
            replaced
                .contract_mutated
                .get(&file_anchor("src/a.ts").unwrap()),
            Some(&false)
        );
        assert!(replaced.mutated_anchors.is_empty());

        // 3. Ambiguous replace errors.
        let ambig = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Replace {
                path: "src/a.ts".to_owned(),
                replace: vec![TextReplace {
                    old: "return".to_owned(),
                    new: "yield".to_owned(),
                    all: false,
                }],
            }],
        );
        assert!(ambig.is_err());

        // 4. Delete.
        let deleted = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Delete {
                path: "src/a.ts".to_owned(),
            }],
        )
        .expect("delete");
        assert_eq!(
            deleted.file_changes["src/a.ts"].change_kind,
            PhysicalChangeKind::Deleted
        );

        // 5. Rename -> source Deleted, target Created, both @file anchors present.
        let renamed = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Rename {
                from: "src/a.ts".to_owned(),
                to: "src/b.ts".to_owned(),
            }],
        )
        .expect("rename");
        assert_eq!(
            renamed.file_changes["src/a.ts"].change_kind,
            PhysicalChangeKind::Deleted
        );
        assert_eq!(
            renamed.file_changes["src/b.ts"].change_kind,
            PhysicalChangeKind::Created
        );
        assert_eq!(
            renamed
                .contract_mutated
                .get(&file_anchor("src/a.ts").unwrap()),
            Some(&true)
        );
        assert_eq!(
            renamed
                .contract_mutated
                .get(&file_anchor("src/b.ts").unwrap()),
            Some(&true)
        );

        // 6. Policy blocks `.env` creation.
        let env_err = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: ".env".to_owned(),
                content: "SECRET=1\n".to_owned(),
            }],
        );
        assert!(matches!(env_err, Err(FacetError::PolicyViolation { .. })));

        // 7. Traversal `../evil.ts` rejected.
        let trav_err = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: "../evil.ts".to_owned(),
                content: "export const x = 1;\n".to_owned(),
            }],
        );
        assert!(trav_err.is_err());

        // 8. Additive SQL migrations allow new file creation, block mutating existing migration.
        let mig_create = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: "db/migrations/0002_x.sql".to_owned(),
                content: "ALTER TABLE items ADD COLUMN name TEXT;\n".to_owned(),
            }],
        );
        assert!(mig_create.is_ok());
        let mig_edit = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Replace {
                path: "db/migrations/0001_init.sql".to_owned(),
                replace: vec![TextReplace {
                    old: "items".to_owned(),
                    new: "things".to_owned(),
                    all: false,
                }],
            }],
        );
        assert!(matches!(mig_edit, Err(FacetError::PolicyViolation { .. })));

        // 9. Syntax error on create rejected.
        let syntax_err = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: "src/bad.ts".to_owned(),
                content: "export function (".to_owned(),
            }],
        );
        assert!(syntax_err.is_err());

        // 10. Creating on an existing path rejected.
        let exists_err = apply_file_ops(
            &graph,
            &policy,
            None,
            empty_output(),
            &[FileOp::Create {
                path: "src/a.ts".to_owned(),
                content: "export const dup = 1;\n".to_owned(),
            }],
        );
        assert!(exists_err.is_err());
    }
}
