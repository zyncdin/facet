use facet_core::{
    estimate_tokens, AccessMode, AnchorScheme, AnchorUri, LineRange, SliceBlock, SliceDocument,
    SliceHeader, SliceMode, SliceReason, StructuralHash,
};
use facet_cst::jsonc::project_json_keys;
use facet_cst::literals::LiteralSyntax;
use facet_cst::splice::{extract_dedented_block, AnchorFormatMeta};
use facet_cst::SymbolKind;
use facet_graph::{slice_notes, PolyglotGraph, SlicePlan};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};

/// Server-side metadata bound to `(tx_id, short_id)` so MCP callers never have to manually
/// echo BLAKE3 hashes and `putback()` restores exact original trivia/indentation.
#[derive(Debug, Clone)]
pub struct AnchorProjectionMeta {
    pub id: String,
    pub anchor: AnchorUri,
    pub file_path: String,
    pub access_mode: AccessMode,
    pub reason: SliceReason,
    pub hash: StructuralHash,
    pub contract_hash: StructuralHash,
    pub current_body: String,
    pub format_meta: Option<AnchorFormatMeta>,
    /// Populated when multiple i18n keys from one locale file were merged into one JSON slice block.
    pub grouped_i18n_keys: Vec<String>,
    /// Populated when this block is a folded `[writable:additive]` SQL table.
    pub sql_table_name: Option<String>,
}

/// Result of the forward `get()` lens pass.
#[derive(Debug, Clone)]
pub struct ProjectedSlice {
    pub document: SliceDocument,
    pub manifest: BTreeMap<String, AnchorProjectionMeta>,
}

/// Forward lens pass (`get`): compiles a [`SlicePlan`] over a [`PolyglotGraph`] snapshot
/// into a dense, self-contained [`ProjectedSlice`].
#[must_use]
pub fn project_slice(
    graph: &PolyglotGraph,
    plan: &SlicePlan,
    tx_id: impl Into<String>,
    snapshot_lsn: u64,
    mode: SliceMode,
) -> ProjectedSlice {
    let full_ulid = ulid::Ulid::new().to_string();
    let slice_id = format!("slc_{}", full_ulid[14..].to_ascii_lowercase());
    let tx_id = tx_id.into();

    // Group i18n keys from the same physical locale file into one cohesive JSON object block.
    let mut i18n_groups: BTreeMap<String, Vec<(AccessMode, String)>> = BTreeMap::new();
    let mut non_i18n_entries = Vec::new();
    for entry in &plan.entries {
        if let Some(node) = graph.nodes.get(&entry.anchor) {
            if node.kind == SymbolKind::I18nKey {
                i18n_groups
                    .entry(node.file_path.clone())
                    .or_default()
                    .push((entry.access_mode, node.name.clone()));
                continue;
            }
        }
        non_i18n_entries.push(entry);
    }

    let mut blocks = Vec::new();
    let mut manifest = BTreeMap::new();
    let mut next_idx = 1usize;

    // Helper to allocate sequential short IDs (`a1`, `a2`, ...).
    let mut alloc_id = || {
        let id = format!("a{next_idx}");
        next_idx += 1;
        id
    };

    // Each file is read once per slice, however many of its anchors the slice holds: a graph
    // opened from the warm cache reads its files from disk.
    let mut sources: HashMap<&str, Option<Cow<'_, str>>> = HashMap::new();

    // Emit non-i18n entries first, inserting grouped i18n blocks right at the i18n render rank.
    let mut emitted_i18n = false;
    for entry in non_i18n_entries {
        if !emitted_i18n && entry.reason.render_rank() > SliceReason::I18n.render_rank() {
            emit_i18n_groups(
                graph,
                &i18n_groups,
                &mut alloc_id,
                &mut blocks,
                &mut manifest,
            );
            emitted_i18n = true;
        }

        let Some(node) = graph.nodes.get(&entry.anchor) else {
            continue;
        };

        let id = alloc_id();
        let physical_src = sources
            .entry(node.file_path.as_str())
            .or_insert_with(|| graph.read_file_text(&node.file_path))
            .as_deref();
        let lines = physical_src.and_then(|src| byte_span_to_line_range(src, &node.byte_span));

        // Whatever is shown reads the same way: without the indentation of its place in the
        // file and without the file's carriage returns.
        let literals = LiteralSyntax::of_path(&node.file_path);
        let as_shown = |text: &str| extract_dedented_block(text, 0..text.len(), literals).0;
        let (body, format_meta, sql_table_name) = if entry.use_stub {
            (as_shown(&node.signature_stub), None, None)
        } else if node.kind == SymbolKind::SqlTable && node.anchor.scheme() == AnchorScheme::Sql {
            (as_shown(&node.full_body), None, Some(node.name.clone()))
        } else if node.kind == SymbolKind::SqlPolicy && node.anchor.scheme() == AnchorScheme::Sql {
            (as_shown(&node.full_body), None, None)
        } else if let Some(physical_src) = physical_src {
            if node.byte_span.end <= physical_src.len()
                && node.byte_span.start <= node.byte_span.end
            {
                let (dedented, fmt) =
                    extract_dedented_block(physical_src, node.byte_span.clone(), literals);
                (dedented, Some(fmt), None)
            } else {
                (as_shown(&node.full_body), None, None)
            }
        } else {
            (as_shown(&node.full_body), None, None)
        };

        let hash = StructuralHash::from_str_content(&body);
        let callers_count = graph.caller_count(&entry.anchor);
        let callers_sample = graph.caller_sample(&entry.anchor, 3);

        manifest.insert(
            id.clone(),
            AnchorProjectionMeta {
                id: id.clone(),
                anchor: entry.anchor.clone(),
                file_path: node.file_path.clone(),
                access_mode: entry.access_mode,
                reason: entry.reason,
                hash: hash.clone(),
                contract_hash: node.contract_hash.clone(),
                current_body: body.clone(),
                format_meta,
                grouped_i18n_keys: Vec::new(),
                sql_table_name,
            },
        );

        blocks.push(SliceBlock {
            id,
            anchor: entry.anchor.clone(),
            access_mode: entry.access_mode,
            hash,
            reason: entry.reason,
            lines,
            callers_count: (callers_count > 0).then_some(callers_count),
            callers_sample,
            invariants: None,
            folded_range: node.folded_range.clone(),
            stale: None,
            body,
        });
    }

    if !emitted_i18n {
        emit_i18n_groups(
            graph,
            &i18n_groups,
            &mut alloc_id,
            &mut blocks,
            &mut manifest,
        );
    }

    let notes = slice_notes(plan);

    let mut document = SliceDocument {
        header: SliceHeader {
            slice_id,
            lsn: snapshot_lsn,
            tx_id,
            target: plan.target.clone(),
            tokens_used: 0,
            token_budget: plan.token_budget,
            mode,
            predicates: plan.predicates.clone(),
            notes,
        },
        blocks,
    };
    // The size a slice states is the size of what is sent: the code and the lines around it.
    document.header.tokens_used = estimate_tokens(&document.render());
    ProjectedSlice { document, manifest }
}

fn emit_i18n_groups<F>(
    graph: &PolyglotGraph,
    groups: &BTreeMap<String, Vec<(AccessMode, String)>>,
    alloc_id: &mut F,
    blocks: &mut Vec<SliceBlock>,
    manifest: &mut BTreeMap<String, AnchorProjectionMeta>,
) where
    F: FnMut() -> String,
{
    for (file_path, items) in groups {
        let Some(physical_src) = graph.read_file_text(file_path) else {
            continue;
        };
        let mut keys: Vec<String> = items.iter().map(|(_, k)| k.clone()).collect();
        keys.sort();
        keys.dedup();
        let mode = items
            .iter()
            .fold(AccessMode::Writable, |acc, (m, _)| acc.strictest(*m));

        let Ok(body) = project_json_keys(&physical_src, &keys) else {
            continue;
        };
        let selector = format!("keys:{}", keys.join(","));
        let Ok(anchor) = AnchorUri::new(AnchorScheme::I18n, file_path, selector) else {
            continue;
        };
        let id = alloc_id();
        let hash = StructuralHash::from_str_content(&body);

        manifest.insert(
            id.clone(),
            AnchorProjectionMeta {
                id: id.clone(),
                anchor: anchor.clone(),
                file_path: file_path.clone(),
                access_mode: mode,
                reason: SliceReason::I18n,
                hash: hash.clone(),
                contract_hash: hash.clone(),
                current_body: body.clone(),
                format_meta: None,
                grouped_i18n_keys: keys,
                sql_table_name: None,
            },
        );

        blocks.push(SliceBlock {
            id,
            anchor,
            access_mode: mode,
            hash,
            reason: SliceReason::I18n,
            lines: None,
            callers_count: None,
            callers_sample: None,
            invariants: None,
            folded_range: None,
            stale: None,
            body,
        });
    }
}

fn byte_span_to_line_range(src: &str, span: &std::ops::Range<usize>) -> Option<LineRange> {
    if span.is_empty() || span.end > src.len() || span.start > span.end {
        return None;
    }
    let start = src[..span.start].bytes().filter(|&b| b == b'\n').count() + 1;
    let slice = &src[span.start..span.end];
    let trimmed = slice.strip_suffix('\n').unwrap_or(slice);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
    let end = start + trimmed.bytes().filter(|&b| b == b'\n').count();
    Some(LineRange { start, end })
}
