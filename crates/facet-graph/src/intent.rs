use facet_core::AnchorUri;
use facet_cst::SymbolKind;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::index::{GraphNode, PolyglotGraph};

/// Single auto-selected seed anchor produced by BM25 + Graph-Proximity intent slicing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentSeedHit {
    pub anchor: AnchorUri,
    pub name: String,
    pub file_path: String,
    pub kind: SymbolKind,
    pub bm25_score: f64,
    pub graph_proximity_score: f64,
    pub total_score: f64,
    pub matched_terms: Vec<String>,
}

/// Complete explainable result of resolving a natural-language task phrase to connected seeds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntentResolution {
    pub query: String,
    pub query_terms: Vec<String>,
    pub seeds: Vec<IntentSeedHit>,
}

impl IntentResolution {
    #[must_use]
    pub fn seed_anchors(&self) -> Vec<AnchorUri> {
        self.seeds.iter().map(|s| s.anchor.clone()).collect()
    }
}

/// Returns `true` when `raw` looks like a natural-language intent phrase (e.g.
/// `"validate currency on tax IDs"`) rather than an explicit route, anchor URI, or file path.
#[must_use]
pub fn is_probable_intent_phrase(raw: &str) -> bool {
    let q = raw.trim();
    if !q.contains(char::is_whitespace) {
        return false;
    }
    let first = q.split_whitespace().next().unwrap_or("");
    let is_http_route = matches!(
        first.to_ascii_uppercase().as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
    ) && q[first.len()..].trim_start().starts_with('/');
    !is_http_route && !q.contains('#')
}

/// Resolves a natural-language task phrase (e.g. `"validate currency on tax IDs"`) into
/// the top `1..=max_seeds` graph-connected seed anchors using two-stage field-weighted
/// Okapi BM25 + 2-hop graph-proximity cluster synergy.
#[must_use]
pub fn resolve_intent_seeds(
    graph: &PolyglotGraph,
    query: &str,
    max_seeds: usize,
) -> IntentResolution {
    let query_terms = tokenize_code_terms(query);
    if query_terms.is_empty() || max_seeds == 0 || graph.nodes.is_empty() {
        return IntentResolution {
            query: query.to_owned(),
            query_terms,
            seeds: Vec::new(),
        };
    }

    let query_term_set: HashSet<&str> = query_terms.iter().map(String::as_str).collect();
    // Fast prefilter needles (first 4 chars or full short term, lowercase) so we skip ~96%
    // of 190k+ symbols with zero heap allocations in Stage 1!
    // `rollback` answers "roll back": an identifier that writes two adjacent words of the
    // phrase as one counts for the query terms those words gave.
    let compounds = compound_terms(query, &query_term_set);
    let prefilter_needles: Vec<String> = query_terms
        .iter()
        .chain(compounds.keys())
        .map(|t| {
            if t.len() >= 4 {
                t[..t.len().min(5)].to_owned()
            } else {
                t.clone()
            }
        })
        .collect();
    let mut doc_freq: HashMap<&str, usize> = HashMap::new();

    // Stage 1: RAM-only field-weighted document index over every candidate graph vertex.
    struct Stage1Doc<'a> {
        anchor: &'a AnchorUri,
        node: &'a GraphNode,
        weighted_tf: HashMap<&'a str, f64>,
        doc_len: f64,
    }

    let mut docs: Vec<Stage1Doc<'_>> = Vec::new();
    let mut total_doc_len = 0.0f64;
    let mut eligible_docs = 0usize;

    for (anchor, node) in &graph.nodes {
        if matches!(
            node.kind,
            SymbolKind::ImportsBlock | SymbolKind::JsonSection | SymbolKind::TomlSection
        ) {
            continue;
        }
        eligible_docs += 1;

        // Zero-allocation ASCII case-insensitive prefilter across indexed fields.
        let maybe_matches = contains_any_ascii_ci(&node.name, &prefilter_needles)
            || contains_any_ascii_ci(anchor.selector(), &prefilter_needles)
            || contains_any_ascii_ci(&node.file_path, &prefilter_needles)
            || contains_any_ascii_ci(&node.signature_stub, &prefilter_needles)
            || node
                .enum_members
                .iter()
                .any(|m| contains_any_ascii_ci(m, &prefilter_needles));

        if !maybe_matches {
            // Approximate unweighted field length without allocating tokens.
            total_doc_len += 28.0;
            continue;
        }

        let mut tf: HashMap<&str, f64> = HashMap::new();
        let mut doc_len = 0.0f64;

        let mut add_field = |text: &str, weight: f64| {
            for tok in tokenize_code_terms(text) {
                doc_len += weight;
                if let Some(&qterm) = query_term_set.get(tok.as_str()) {
                    *tf.entry(qterm).or_insert(0.0) += weight;
                } else if let Some(parts) = compounds.get(tok.as_str()) {
                    for &qterm in parts {
                        *tf.entry(qterm).or_insert(0.0) += weight;
                    }
                }
            }
        };

        add_field(&node.name, 4.5);
        add_field(anchor.selector(), 3.0);
        add_field(&node.file_path, 2.2);
        if is_type_declaration(node.kind) {
            // A type's stub is its whole definition. Only its head line says what it is; the
            // members below it are content, scored with the body in stage 2 as a function's
            // body is.
            add_field(declaration_head(&node.signature_stub), 1.8);
        } else {
            add_field(&node.signature_stub, 1.8);
            for member in &node.enum_members {
                add_field(member, 1.6);
            }
        }

        total_doc_len += doc_len.max(1.0);
        if !tf.is_empty() {
            for &term in tf.keys() {
                *doc_freq.entry(term).or_insert(0) += 1;
            }
            docs.push(Stage1Doc {
                anchor,
                node,
                weighted_tf: tf,
                doc_len: doc_len.max(1.0),
            });
        }
    }

    if docs.is_empty() {
        return IntentResolution {
            query: query.to_owned(),
            query_terms,
            seeds: Vec::new(),
        };
    }

    let n_docs = eligible_docs.max(1) as f64;
    let avg_dl = (total_doc_len / n_docs).max(1.0);
    let idf = |term: &str| -> f64 {
        let df = *doc_freq.get(term).unwrap_or(&0) as f64;
        ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1)
    };

    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    let mut stage1_scores: HashMap<&AnchorUri, (f64, BTreeSet<String>)> =
        HashMap::with_capacity(docs.len());
    let mut ranked: Vec<(&AnchorUri, f64)> = Vec::with_capacity(docs.len());

    for doc in &docs {
        let mut score = 0.0f64;
        let mut matched = BTreeSet::new();
        for (&term, &raw_tf) in &doc.weighted_tf {
            let term_idf = idf(term);
            let denom = raw_tf + K1 * (1.0 - B + B * (doc.doc_len / avg_dl));
            score += term_idf * ((raw_tf * (K1 + 1.0)) / denom);
            matched.insert(term.to_owned());
        }
        // Coverage multiplier: strongly reward matching multiple distinct query terms!
        let coverage = matched.len() as f64 / query_terms.len() as f64;
        score *= 0.65 + 0.70 * coverage;
        score *= seed_kind_multiplier(doc.node);

        stage1_scores.insert(doc.anchor, (score, matched));
        ranked.push((doc.anchor, score));
    }

    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| a.0.to_string().cmp(&b.0.to_string()))
    });
    ranked.truncate(80);

    // Stage 2: Enrich top 80 candidates with body-term matches (lazy read from disk when cached)
    // and compute 1-hop / 2-hop graph-proximity cluster synergy!
    let mut file_cache: HashMap<String, String> = HashMap::new();
    let mut enriched_bm25: HashMap<&AnchorUri, (f64, BTreeSet<String>)> = HashMap::new();

    for &(anchor, base_score) in &ranked {
        let (mut score, mut matched) = stage1_scores
            .get(anchor)
            .cloned()
            .unwrap_or_else(|| (base_score, BTreeSet::new()));

        if let Some(node) = graph.nodes.get(anchor) {
            let snippet = extract_node_body_snippet(graph, node, &mut file_cache);
            if !snippet.is_empty() {
                let mut body_tf: HashMap<&str, usize> = HashMap::new();
                for tok in tokenize_code_terms(&snippet) {
                    if let Some(&qt) = query_term_set.get(tok.as_str()) {
                        *body_tf.entry(qt).or_insert(0) += 1;
                    } else if let Some(parts) = compounds.get(tok.as_str()) {
                        for &qt in parts {
                            *body_tf.entry(qt).or_insert(0) += 1;
                        }
                    }
                }
                let mut body_bonus = 0.0f64;
                for (&term, &cnt) in &body_tf {
                    let tf_capped = (cnt as f64).min(6.0);
                    body_bonus += idf(term) * (tf_capped / (tf_capped + 2.0)) * 0.85;
                    matched.insert(term.to_owned());
                }
                // Extra reward when body fills in query terms absent from the symbol name!
                let new_cov = matched.len() as f64 / query_terms.len() as f64;
                score += body_bonus * (0.7 + 0.6 * new_cov) * seed_kind_multiplier(node);
            }
        }

        enriched_bm25.insert(anchor, (score, matched));
    }

    // Graph-proximity synergy: reward candidates whose 1-hop and 2-hop graph neighbors
    // ALSO match the task phrase (cohesive vertical feature clusters beat isolated utility helpers!).
    let mut candidates: Vec<IntentSeedHit> = Vec::with_capacity(ranked.len());
    for &(anchor, _) in &ranked {
        let Some(node) = graph.nodes.get(anchor) else {
            continue;
        };
        let (bm25, matched_set) = enriched_bm25
            .get(anchor)
            .cloned()
            .unwrap_or_else(|| (0.0, BTreeSet::new()));

        let mut prox = 0.0f64;
        let mut hop1_seen: HashSet<&AnchorUri> = HashSet::new();
        let mut hop2_seen: HashSet<&AnchorUri> = HashSet::new();

        for neighbor in immediate_neighbors(graph, anchor) {
            if neighbor == anchor || !hop1_seen.insert(neighbor) {
                continue;
            }
            let n_score = enriched_bm25
                .get(neighbor)
                .map(|(s, _)| *s)
                .or_else(|| stage1_scores.get(neighbor).map(|(s, _)| *s))
                .unwrap_or(0.0);
            if n_score > 0.0 {
                prox += 0.35 * n_score;
            }
            for n2 in immediate_neighbors(graph, neighbor) {
                if n2 != anchor && !hop1_seen.contains(n2) && hop2_seen.insert(n2) {
                    if let Some((n2_score, _)) = enriched_bm25.get(n2) {
                        prox += 0.12 * n2_score;
                    }
                }
            }
        }

        // Cap proximity boost so hub nodes cannot overwhelm specific matching symbols.
        let capped_prox = prox.min(bm25 * 1.25);
        let total_score = bm25 + capped_prox;

        candidates.push(IntentSeedHit {
            anchor: anchor.clone(),
            name: node.name.clone(),
            file_path: node.file_path.clone(),
            kind: node.kind,
            bm25_score: round3(bm25),
            graph_proximity_score: round3(capped_prox),
            total_score: round3(total_score),
            matched_terms: matched_set.into_iter().collect(),
        });
    }

    candidates.sort_by(|a, b| {
        b.total_score
            .total_cmp(&a.total_score)
            .then_with(|| a.anchor.to_string().cmp(&b.anchor.to_string()))
    });

    // Greedy cohesive selection: avoid overlapping parent/child spans in the same file,
    // and reward seeds that either connect within 2 hops OR cover uncovered query terms!
    let mut selected: Vec<IntentSeedHit> = Vec::new();
    let mut covered_terms: HashSet<String> = HashSet::new();

    if let Some(first) = candidates.first().cloned() {
        for t in &first.matched_terms {
            covered_terms.insert(t.clone());
        }
        selected.push(first);
    }

    let top_score = selected.first().map_or(0.0, |s| s.total_score);
    let min_keep = top_score * 0.42;

    while selected.len() < max_seeds {
        let mut best_next: Option<(usize, f64)> = None;
        for (idx, cand) in candidates.iter().enumerate() {
            if selected.iter().any(|s| s.anchor == cand.anchor) {
                continue;
            }
            if cand.total_score < min_keep {
                continue;
            }
            // Skip enclosing/enclosed span duplicates in the same file (e.g., class + its method).
            if overlaps_selected_span(graph, &selected, &cand.anchor) {
                continue;
            }

            let new_terms = cand
                .matched_terms
                .iter()
                .filter(|t| !covered_terms.contains(*t))
                .count();
            let connected = selected
                .iter()
                .any(|s| are_within_two_hops(graph, &s.anchor, &cand.anchor));

            let mut adjusted = cand.total_score;
            if connected {
                adjusted *= 1.18;
            }
            if new_terms > 0 {
                adjusted *= 1.0 + 0.15 * (new_terms as f64);
            }

            if best_next.is_none_or(|(_, best_s)| adjusted > best_s) {
                best_next = Some((idx, adjusted));
            }
        }

        let Some((pick_idx, _)) = best_next else {
            break;
        };
        let picked = candidates[pick_idx].clone();
        for t in &picked.matched_terms {
            covered_terms.insert(t.clone());
        }
        selected.push(picked);
    }

    IntentResolution {
        query: query.to_owned(),
        query_terms,
        seeds: selected,
    }
}

/// Code-aware tokenizer: splits CamelCase, PascalCase, snake_case, kebab-case, and paths,
/// removes stop-words, and applies lightweight singularization so `"tax IDs"` matches `tax_id`.
#[must_use]
pub fn tokenize_code_terms(input: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut cur = String::new();

    let flush = |buf: &mut String, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            let norm = stem_term(&buf.to_ascii_lowercase());
            if norm.len() >= 2 && !is_stop_word(&norm) {
                out.push(norm);
            }
        }
        buf.clear();
    };

    for i in 0..chars.len() {
        let c = chars[i];
        if !c.is_ascii_alphanumeric() {
            flush(&mut cur, &mut terms);
            continue;
        }
        // Split CamelCase boundaries: `deleteTaxId` -> `delete`, `Tax`, `Id`; `IDs` -> `IDs`.
        let prev_lower = i > 0 && chars[i - 1].is_ascii_lowercase();
        let next_lower = i + 1 < chars.len() && chars[i + 1].is_ascii_lowercase();
        if c.is_ascii_uppercase()
            && !cur.is_empty()
            && (prev_lower || (cur.len() > 1 && next_lower))
        {
            flush(&mut cur, &mut terms);
        }
        cur.push(c);
    }
    flush(&mut cur, &mut terms);

    terms
}

/// Maps each identifier that writes two adjacent words of `query` as one (`rollback` for
/// "roll back", `shutdown` for "shut down") to the query terms those two words produced.
fn compound_terms<'a>(
    query: &str,
    query_terms: &HashSet<&'a str>,
) -> HashMap<String, Vec<&'a str>> {
    let words: Vec<String> = query
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut compounds = HashMap::new();
    for pair in words.windows(2) {
        let joined = tokenize_code_terms(&format!("{}{}", pair[0], pair[1]));
        let [compound] = joined.as_slice() else {
            continue;
        };
        if query_terms.contains(compound.as_str()) {
            continue;
        }
        let parts: Vec<&'a str> = pair
            .iter()
            .flat_map(|word| tokenize_code_terms(word))
            .filter_map(|term| query_terms.get(term.as_str()).copied())
            .collect();
        if !parts.is_empty() {
            compounds.insert(compound.clone(), parts);
        }
    }
    compounds
}

fn stem_term(w: &str) -> String {
    if w.len() > 4 && w.ends_with("ies") {
        format!("{}y", &w[..w.len() - 3])
    } else if w.len() > 4 && (w.ends_with("xes") || w.ends_with("ses") || w.ends_with("ches")) {
        w[..w.len() - 2].to_owned()
    } else if w.len() >= 3 && w.ends_with('s') && !w.ends_with("ss") && !w.ends_with("us") {
        w[..w.len() - 1].to_owned()
    } else {
        w.to_owned()
    }
}

fn is_stop_word(w: &str) -> bool {
    matches!(
        w,
        "on" | "in"
            | "of"
            | "to"
            | "by"
            | "at"
            | "as"
            | "or"
            | "is"
            | "be"
            | "an"
            | "do"
            | "no"
            | "if"
            | "it"
            | "up"
            | "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "into"
            | "that"
            | "this"
            | "when"
            | "where"
            | "across"
            | "between"
            | "under"
            | "over"
            | "after"
            | "before"
            | "about"
            | "should"
            | "must"
            | "only"
            | "also"
            | "have"
            | "make"
            | "add"
            | "fix"
            | "update"
            | "change"
            | "prevent"
            | "allow"
            | "ensure"
            | "src"
            | "api"
            | "ts"
            | "tsx"
            | "js"
            | "rs"
            | "py"
            | "go"
            | "sql"
            | "json"
            | "index"
    )
}

/// Kinds whose stub is a whole data definition rather than a callable signature.
const fn is_type_declaration(kind: SymbolKind) -> bool {
    matches!(
        kind,
        SymbolKind::Interface | SymbolKind::TypeAlias | SymbolKind::Enum | SymbolKind::Class
    )
}

/// The head of a declaration (`export interface AuditEntry`), without its members.
fn declaration_head(stub: &str) -> &str {
    let head_end = stub.find(['{', '=', '\n']).unwrap_or(stub.len());
    &stub[..head_end]
}

fn contains_any_ascii_ci(haystack: &str, needles: &[String]) -> bool {
    let hb = haystack.as_bytes();
    for needle in needles {
        let nb = needle.as_bytes();
        if nb.is_empty() || nb.len() > hb.len() {
            continue;
        }
        if hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb)) {
            return true;
        }
    }
    false
}

fn seed_kind_multiplier(node: &GraphNode) -> f64 {
    let kind_mult = match node.kind {
        SymbolKind::CodeSection => {
            if node.anchor.selector().ends_with("::preamble") {
                0.35
            } else {
                1.08
            }
        }
        SymbolKind::Function => {
            if node.signature_stub.contains("procedural sections")
                || node.signature_stub.contains(" sections")
            {
                0.42
            } else {
                1.0
            }
        }
        SymbolKind::Method
        | SymbolKind::JobHandler
        | SymbolKind::EventConsumer
        | SymbolKind::EventSchema
        | SymbolKind::ContractOperation => 1.0,
        SymbolKind::Class => 0.88,
        // A task phrase says what code should do; a data shape is context for the code that
        // does it and arrives with that code through the graph.
        SymbolKind::Interface | SymbolKind::TypeAlias | SymbolKind::Enum => 0.72,
        SymbolKind::SchemaModel | SymbolKind::SceneEntity => 0.85,
        SymbolKind::SqlTable => 0.72,
        SymbolKind::Const | SymbolKind::Module => 0.68,
        SymbolKind::TestCase | SymbolKind::I18nKey | SymbolKind::SqlPolicy => 0.40,
        SymbolKind::ImportsBlock | SymbolKind::JsonSection | SymbolKind::TomlSection => 0.1,
    };

    let lower_path = node.file_path.to_ascii_lowercase();
    let path_mult = if lower_path.starts_with("@ext/") {
        0.55
    } else if lower_path.contains(".generated.") || is_test_path(&lower_path) {
        0.35
    } else {
        1.0
    };

    kind_mult * path_mult
}

/// Whether a lower-cased path holds tests or test support code, in any language's layout.
fn is_test_path(lower_path: &str) -> bool {
    let (dirs, file) = lower_path.rsplit_once('/').unwrap_or(("", lower_path));
    dirs.split('/').any(|dir| {
        matches!(
            dir,
            "tests" | "test" | "__tests__" | "e2e" | "spec" | "testdata" | "fixtures"
        )
    }) || file.contains(".test.")
        || file.contains(".spec.")
        || file.starts_with("test_")
        || ["_test.go", "_test.py", "_test.rs", "_spec.rb", "tests.rs"]
            .iter()
            .any(|suffix| file.ends_with(suffix))
}

fn extract_node_body_snippet(
    graph: &PolyglotGraph,
    node: &GraphNode,
    file_cache: &mut HashMap<String, String>,
) -> String {
    if !node.full_body.is_empty() {
        return truncate_utf8(&node.full_body, 3072).to_owned();
    }
    if !file_cache.contains_key(&node.file_path) {
        if let Some(src) = graph.read_file_text(&node.file_path) {
            file_cache.insert(node.file_path.clone(), src.into_owned());
        }
    }
    if let Some(src) = file_cache.get(&node.file_path) {
        if node.byte_span.start <= node.byte_span.end && node.byte_span.end <= src.len() {
            return truncate_utf8(&src[node.byte_span.clone()], 3072).to_owned();
        }
    }
    String::new()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn immediate_neighbors<'a>(graph: &'a PolyglotGraph, anchor: &AnchorUri) -> Vec<&'a AnchorUri> {
    let mut out = Vec::new();
    if let Some(fwd) = graph.forward.get(anchor) {
        for e in fwd.iter() {
            out.push(&e.to);
        }
    }
    if let Some(rev) = graph.reverse.get(anchor) {
        for e in rev.iter() {
            out.push(&e.from);
        }
    }
    out
}

fn are_within_two_hops(graph: &PolyglotGraph, a: &AnchorUri, b: &AnchorUri) -> bool {
    if a == b {
        return true;
    }
    let n1 = immediate_neighbors(graph, a);
    if n1.contains(&b) {
        return true;
    }
    for mid in n1 {
        if immediate_neighbors(graph, mid).contains(&b) {
            return true;
        }
    }
    false
}

fn overlaps_selected_span(
    graph: &PolyglotGraph,
    selected: &[IntentSeedHit],
    cand: &AnchorUri,
) -> bool {
    let Some(c_node) = graph.nodes.get(cand) else {
        return false;
    };
    selected.iter().any(|s| {
        graph.nodes.get(&s.anchor).is_some_and(|s_node| {
            s_node.file_path == c_node.file_path
                && ((c_node.byte_span.start >= s_node.byte_span.start
                    && c_node.byte_span.end <= s_node.byte_span.end)
                    || (s_node.byte_span.start >= c_node.byte_span.start
                        && s_node.byte_span.end <= c_node.byte_span.end))
        })
    })
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::{is_probable_intent_phrase, resolve_intent_seeds, tokenize_code_terms};
    use crate::PolyglotGraph;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    #[test]
    fn tokenizes_camel_snake_and_plurals() {
        assert_eq!(
            tokenize_code_terms("validate currency on tax IDs"),
            vec!["validate", "currency", "tax", "id"]
        );
        assert_eq!(
            tokenize_code_terms("createAccountsService.deleteTaxId"),
            vec!["create", "account", "service", "delete", "tax", "id"]
        );
        assert!(is_probable_intent_phrase("validate currency on tax IDs"));
        assert!(!is_probable_intent_phrase("DELETE /account/tax-ids/:id"));
        assert!(!is_probable_intent_phrase("job:billing.tax-id-verify"));
    }

    #[test]
    fn bm25_and_graph_proximity_select_connected_feature_cluster() {
        let mut files = BTreeMap::new();
        files.insert(
            "prisma/schema.prisma".to_owned(),
            r#"model TaxId {
  id       String @id
  currency String
  value    String
}
"#
            .to_owned(),
        );
        files.insert(
            "src/billing/tax_ids.ts".to_owned(),
            r#"export function validateTaxIdCurrency(currency: string) {
  return currency === 'USD' || currency === 'EUR';
}
export async function createTaxId(prisma: any, value: string, currency: string) {
  if (!validateTaxIdCurrency(currency)) throw new Error('invalid currency');
  return prisma.taxId.create({ data: { value, currency } });
}
"#
            .to_owned(),
        );
        files.insert(
            "src/unrelated/format.ts".to_owned(),
            r#"export function formatDisplayCurrency(amount: number) {
  return `$${amount.toFixed(2)}`;
}
"#
            .to_owned(),
        );

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let res = resolve_intent_seeds(&graph, "validate currency on tax IDs", 3);

        assert!(!res.seeds.is_empty());
        let top_names: Vec<&str> = res.seeds.iter().map(|s| s.name.as_str()).collect();
        assert!(
            top_names.contains(&"validateTaxIdCurrency") || top_names.contains(&"createTaxId"),
            "expected tax ID currency validators at top, got {top_names:?}"
        );
        assert!(
            !top_names.contains(&"formatDisplayCurrency"),
            "unrelated currency helper should not outrank connected tax ID cluster: {top_names:?}"
        );
    }
}
