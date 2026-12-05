use facet_core::{
    AccessMode, AnchorUri, DiagnosticItem, DiagnosticSeverity, ExpandedAnchor, OutcomeStatus,
    SliceBlock, SliceDocument, SliceHeader, SliceMode, SliceReason, StageResponse, StructuralHash,
};
use facet_cst::literals::{code_only, LiteralSyntax};
use facet_cst::splice::extract_dedented_block;
use facet_cst::SymbolKind;
use facet_graph::{EdgeKind, PolyglotGraph};
use facet_lens::{ProjectedSlice, PutbackFileChange, PutbackOutput};
use facet_policy::PolicyEngine;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The files a transaction rewrites with whole-file ops, as they will read once it commits.
struct RewrittenFiles {
    /// Paths written or deleted by a file op.
    paths: HashSet<String>,
    /// Source text of every symbol those files define after the commit.
    symbols: HashMap<AnchorUri, String>,
}

impl RewrittenFiles {
    fn of(staged: &PutbackOutput) -> Self {
        let mut paths = HashSet::new();
        let mut symbols = HashMap::new();
        for file in &staged.file_undo {
            let Some(after) = file.after.as_deref() else {
                paths.insert(file.path.clone());
                continue;
            };
            // A file that cannot be parsed is judged by its committed symbols instead.
            let parsed = staged
                .file_changes
                .get(&file.path)
                .filter(|change| change.after_content == after)
                .and_then(PutbackFileChange::parsed_after)
                .or_else(|| facet_cst::parse_file(&file.path, after).ok().map(Arc::new));
            let Some(parsed) = parsed else {
                continue;
            };
            paths.insert(file.path.clone());
            for symbol in &parsed.symbols {
                if let Some(text) = after.get(symbol.byte_span.clone()) {
                    symbols.insert(symbol.anchor.clone(), text.to_owned());
                }
            }
        }
        Self { paths, symbols }
    }

    fn covers(&self, anchor: &AnchorUri) -> bool {
        self.paths.contains(anchor.path())
    }

    /// The symbol's text after the commit; `None` when its file no longer defines it.
    fn body(&self, anchor: &AnchorUri) -> Option<&str> {
        self.symbols.get(anchor).map(String::as_str)
    }
}

/// One symbol whose contract this transaction changes, before and after.
struct ContractChange<'a> {
    anchor: &'a AnchorUri,
    before: &'a str,
    after: &'a str,
}

/// Every contract change staged in the transaction: anchor patches first, in the order they
/// were staged, then symbols whose contract changed only through a whole-file op.
fn contract_changes<'a>(
    graph: &'a PolyglotGraph,
    staged: &'a PutbackOutput,
    rewritten: &'a RewrittenFiles,
) -> Vec<ContractChange<'a>> {
    let is_contract = |anchor: &AnchorUri| staged.contract_mutated.get(anchor) == Some(&true);
    let mut changes: Vec<ContractChange<'a>> = Vec::new();
    for entry in &staged.mutated_anchors {
        if !is_contract(&entry.anchor) {
            continue;
        }
        // A file op staged after the patch decides how the symbol finally reads.
        let after = if rewritten.covers(&entry.anchor) {
            rewritten.body(&entry.anchor).unwrap_or("")
        } else {
            entry.after_body.as_str()
        };
        changes.push(ContractChange {
            anchor: &entry.anchor,
            before: entry.before_body.as_str(),
            after,
        });
    }
    let patched: HashSet<&AnchorUri> = changes.iter().map(|change| change.anchor).collect();
    for anchor in staged.contract_mutated.keys() {
        if !is_contract(anchor) || patched.contains(anchor) || !rewritten.covers(anchor) {
            continue;
        }
        // A symbol the file op introduces has no callers to break.
        let Some(node) = graph.nodes.get(anchor) else {
            continue;
        };
        changes.push(ContractChange {
            anchor,
            before: node.full_body.as_str(),
            after: rewritten.body(anchor).unwrap_or(""),
        });
    }
    changes
}

/// Outcome of inspecting staged contract mutations against out-of-slice callers.
#[derive(Debug, Clone)]
pub enum ExpansionAnalysis {
    Clean,
    ExpansionRequired {
        reason: String,
        expanded_anchors: Vec<ExpandedAnchor>,
        diagnostics: Vec<DiagnosticItem>,
    },
    BlastRadiusExceeded {
        total_broken: usize,
        affected_files: Vec<String>,
        advice: String,
    },
    PolicyBlocked {
        anchor: AnchorUri,
        reason: String,
    },
    /// Callers that are already part of the slice still do not match the changed contract.
    CallersUnfixed {
        reason: String,
        diagnostics: Vec<DiagnosticItem>,
    },
}

impl ExpansionAnalysis {
    /// Folds this verdict into a stage response. Returns `true` when it blocks the commit.
    pub fn apply_to(self, resp: &mut StageResponse) -> bool {
        match self {
            Self::Clean => false,
            Self::ExpansionRequired {
                reason,
                expanded_anchors,
                diagnostics,
            } => {
                resp.status = OutcomeStatus::ExpansionRequired;
                resp.diagnostics = diagnostics;
                resp.auto_expanded_anchors = expanded_anchors;
                resp.message = Some(reason);
                true
            }
            Self::BlastRadiusExceeded { advice, .. } => {
                resp.status = OutcomeStatus::BlastRadiusExceeded;
                resp.message = Some(advice);
                true
            }
            Self::PolicyBlocked { reason, .. } => {
                resp.status = OutcomeStatus::PolicyViolation;
                resp.message = Some(reason);
                true
            }
            Self::CallersUnfixed {
                reason,
                diagnostics,
            } => {
                resp.status = OutcomeStatus::VerifyFailed;
                resp.diagnostics = diagnostics;
                resp.message = Some(reason);
                true
            }
        }
    }
}

/// Inspects staged function/enum contract changes for out-of-slice caller arity or
/// exhaustiveness breakage, compiling minimal ready-to-adopt [`ExpandedAnchor`] blocks
/// while respecting `max_auto_expand` blast-radius caps and `[readonly:policy]`/`[forbidden]` walls.
#[must_use]
pub fn analyze_contract_expansion(
    graph: &PolyglotGraph,
    projected: &ProjectedSlice,
    staged: &PutbackOutput,
    policy: &PolicyEngine,
    agent_role: Option<&str>,
) -> ExpansionAnalysis {
    let max_expand = policy.config().verify.max_auto_expand;
    let in_slice_ids: HashMap<&AnchorUri, &str> = projected
        .manifest
        .values()
        .map(|m| (&m.anchor, m.id.as_str()))
        .collect();
    // What each edited anchor will contain once this transaction commits.
    let staged_bodies: HashMap<&AnchorUri, &str> = staged
        .mutated_anchors
        .iter()
        .map(|m| (&m.anchor, m.after_body.as_str()))
        .collect();

    let rewritten = RewrittenFiles::of(staged);

    let mut broken_external: Vec<(AnchorUri, DiagnosticItem)> = Vec::new();
    // Broken callers the transaction already holds: in its slice, or in a file it rewrites.
    let mut broken_in_slice: Vec<DiagnosticItem> = Vec::new();

    for entry in contract_changes(graph, staged, &rewritten) {
        // Check required parameter count increase on functions (`createInvoice(a, b)` -> `createInvoice(a, b, currency)`).
        let old_req_arity = count_required_params(entry.before);
        let new_req_arity = count_required_params(entry.after);
        let fn_name = entry.anchor.selector();
        let callee = Callee::of(fn_name, entry.after);

        let Some(rev_edges) = graph.reverse.get(entry.anchor) else {
            continue;
        };

        for edge in rev_edges.iter() {
            if !matches!(edge.kind, EdgeKind::Calls | EdgeKind::ReferencesType) {
                continue;
            }
            let Some(caller_node) = graph.nodes.get(&edge.from) else {
                continue;
            };
            // A caller the transaction already holds is judged by its staged text: holding
            // it does not fix it, editing it does.
            let in_slice_id = in_slice_ids.get(&edge.from).copied();
            let in_rewritten_file = rewritten.covers(&edge.from);
            let caller_body = if in_rewritten_file {
                // A caller the file op removed can no longer break.
                let Some(body) = rewritten.body(&edge.from) else {
                    continue;
                };
                body
            } else {
                staged_bodies
                    .get(&edge.from)
                    .copied()
                    .unwrap_or(caller_node.full_body.as_str())
            };
            let mut report = |diagnostic: DiagnosticItem| {
                match in_slice_id {
                Some(id) => broken_in_slice.push(DiagnosticItem {
                    anchor_id: Some(id.to_owned()),
                    ..diagnostic
                }),
                // An anchor patch here would be overwritten by the file op, so the caller is
                // not expanded: the fix belongs in the file op.
                None if in_rewritten_file => broken_in_slice.push(DiagnosticItem {
                    hint: Some(format!(
                        "`{}` is in `{}`, which this transaction rewrites with a file op; correct the call with another file op on that file.",
                        caller_node.name,
                        edge.from.path()
                    )),
                    ..diagnostic
                }),
                None => broken_external.push((edge.from.clone(), diagnostic)),
            }
            };

            // Detect arity mismatch at external call site.
            if let (Some(old_n), Some(new_n)) = (old_req_arity, new_req_arity) {
                if new_n > old_n {
                    let syntax = LiteralSyntax::of_path(edge.from.path());
                    if let Some(call) = callee.short_call_in(caller_body, syntax, new_n) {
                        report(DiagnosticItem {
                            anchor_id: None,
                            anchor: edge.from.clone(),
                            severity: DiagnosticSeverity::Error,
                            code: "CONTRACT_ARITY_MISMATCH".to_owned(),
                            offset_line: call.offset_line,
                            message: format!(
                                "call to `{fn_name}` passes {} arg(s), but updated signature requires {new_n}",
                                call.args
                            ),
                            hint: Some(format!(
                                "Update `{}` to pass the newly required argument(s) or make the parameter optional.",
                                caller_node.name
                            )),
                        });
                    }
                }
            }

            // Detect newly added enum members when an external caller uses `switch (...)`.
            if caller_node.kind == SymbolKind::Function
                && entry.before.contains("export type ")
                && caller_body.contains("switch")
            {
                let old_members = extract_quoted_union_members(entry.before);
                let new_members = extract_quoted_union_members(entry.after);
                let added: Vec<String> = new_members
                    .into_iter()
                    .filter(|m| !old_members.contains(m))
                    .collect();
                for added_member in added {
                    let needle = format!("\"{added_member}\"");
                    let single_needle = format!("'{added_member}'");
                    if !caller_body.contains(&needle) && !caller_body.contains(&single_needle) {
                        report(
                            DiagnosticItem {
                                anchor_id: None,
                                anchor: edge.from.clone(),
                                severity: DiagnosticSeverity::Error,
                                code: "CONTRACT_EXHAUSTIVE_SWITCH".to_owned(),
                                offset_line: 1,
                                message: format!(
                                    "switch over `{fn_name}` in `{}` does not handle newly added member `{added_member}`",
                                    caller_node.name
                                ),
                                hint: Some(format!("Add `case \"{added_member}\":` branch.")),
                            },
                        );
                    }
                }
            }
        }
    }

    if broken_external.is_empty() {
        if broken_in_slice.is_empty() {
            return ExpansionAnalysis::Clean;
        }
        return ExpansionAnalysis::CallersUnfixed {
            reason: format!(
                "Contract change still breaks {} caller(s) this transaction already holds; update them to match.",
                broken_in_slice.len()
            ),
            diagnostics: broken_in_slice,
        };
    }

    // Blast-radius guard: prevent context explosion when a core helper breaks > max_auto_expand callers.
    if broken_external.len() > max_expand {
        let mut files: Vec<String> = broken_external
            .iter()
            .map(|(a, _)| a.path().to_owned())
            .collect();
        files.sort();
        files.dedup();
        return ExpansionAnalysis::BlastRadiusExceeded {
            total_broken: broken_external.len(),
            affected_files: files.into_iter().take(10).collect(),
            advice: format!(
                "Contract change broke {} external callers (exceeds max_auto_expand={max_expand}). Consider a backward-compatible optional parameter/overload or request batched expansion.",
                broken_external.len()
            ),
        };
    }

    // Policy check: fail closed if a broken external caller sits behind [readonly:policy] or [forbidden].
    let mut expanded_anchors = Vec::new();
    let mut diagnostics = Vec::new();
    let base_idx = projected.manifest.len();

    for (i, (caller_uri, mut diag)) in broken_external.into_iter().enumerate() {
        let eval = policy.evaluate_anchor(&caller_uri, agent_role, AccessMode::Writable);
        if !eval.access_mode.is_writable() {
            return ExpansionAnalysis::PolicyBlocked {
                anchor: caller_uri,
                reason: format!(
                    "Signature change broke policy-protected caller ({}); restore backward compatibility inside your slice.",
                    eval.access_mode
                ),
            };
        }
        let Some(node) = graph.nodes.get(&caller_uri) else {
            continue;
        };
        let id = format!("a{}", base_idx + i + 1);
        diag.anchor_id = Some(id.clone());

        let body = graph
            .files
            .get(&node.file_path)
            .and_then(|src| {
                (node.byte_span.end <= src.len()).then(|| {
                    let literals = LiteralSyntax::of_path(&node.file_path);
                    extract_dedented_block(src, node.byte_span.clone(), literals).0
                })
            })
            .unwrap_or_else(|| node.full_body.clone());
        let hash = StructuralHash::from_str_content(&body);

        let block_doc = SliceDocument {
            header: SliceHeader {
                slice_id: "expand".to_owned(),
                lsn: projected.document.header.lsn,
                tx_id: projected.document.header.tx_id.clone(),
                target: caller_uri.to_string(),
                tokens_used: node.token_cost_full,
                token_budget: projected.document.header.token_budget,
                mode: SliceMode::Interactive,
                predicates: Vec::new(),
                notes: None,
            },
            blocks: vec![SliceBlock {
                id: id.clone(),
                anchor: caller_uri.clone(),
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
            }],
        };
        let rendered_full = block_doc.render();
        let slice_block = rendered_full
            .find("/// @anchor(")
            .map_or(rendered_full.clone(), |pos| {
                rendered_full[pos..].trim_end().to_owned()
            });

        diagnostics.push(diag.clone());
        expanded_anchors.push(ExpandedAnchor {
            id,
            anchor: caller_uri,
            access_mode: eval.access_mode,
            hash,
            diagnostic: diag,
            slice_block,
        });
    }

    // Callers inside the slice that are still broken are reported alongside the new ones.
    diagnostics.extend(broken_in_slice);

    ExpansionAnalysis::ExpansionRequired {
        reason: format!(
            "Contract change broke {} external caller(s); exact broken blocks auto-projected.",
            expanded_anchors.len()
        ),
        expanded_anchors,
        diagnostics,
    }
}

/// The text between the parentheses of a function's parameter list. Doc comments, attributes
/// and decorators above the signature are skipped, and nested parentheses are matched.
fn signature_params(fn_source: &str) -> Option<&str> {
    let mut signature_at = 0usize;
    for line in fn_source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let is_preamble = trimmed.trim_end().is_empty()
            || ["//", "/*", "*", "#", "@"]
                .iter()
                .any(|prefix| trimmed.starts_with(prefix));
        if !is_preamble {
            break;
        }
        signature_at += line.len();
    }
    let signature = &fn_source[signature_at..];
    let open = parameter_list_at(signature)?;
    let close = matching_close(signature, open)?;
    Some(&signature[open + 1..close])
}

/// Where the parameter list of `signature` opens. Parentheses that come before it are passed
/// over: Rust's `pub(crate)`, the receiver of a Go method, and the bounds of type parameters
/// (`fn map<F: Fn(u32) -> u32>(f: F)`).
fn parameter_list_at(signature: &str) -> Option<usize> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let after_keyword = ["fn ", "fun ", "func ", "function ", "def "]
        .iter()
        .filter_map(|keyword| {
            let at = signature.find(keyword)?;
            let starts_a_word = !signature[..at].chars().next_back().is_some_and(is_ident);
            starts_a_word.then_some(at + keyword.len())
        })
        .min();
    let Some(mut at) = after_keyword else {
        return signature.find('(');
    };
    let skip = |at: usize, wanted: &dyn Fn(char) -> bool| -> usize {
        let skipped: usize = signature[at..]
            .chars()
            .take_while(|c| wanted(*c))
            .map(char::len_utf8)
            .sum();
        at + skipped
    };
    at = skip(at, &char::is_whitespace);
    if signature[at..].starts_with('(') {
        // The receiver of a Go method, or the parameters of a function without a name.
        match matching_close(signature, at) {
            Some(close) => at = skip(close + 1, &char::is_whitespace),
            None => return Some(at),
        }
    }
    at = skip(at, &|c| is_ident(c) || c == '*');
    if signature[at..].starts_with('<') {
        at = type_parameters_end(signature, at)?;
    }
    at = skip(at, &char::is_whitespace);
    if signature[at..].starts_with('(') {
        Some(at)
    } else {
        signature.find('(')
    }
}

/// Past the `>` that closes the type parameters opening at `open`.
fn type_parameters_end(signature: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut previous = ' ';
    for (at, ch) in signature[open..].char_indices() {
        // The `>` of `->` or `=>` closes nothing.
        let arrow = ch == '>' && matches!(previous, '-' | '=');
        previous = ch;
        match ch {
            '<' => depth += 1,
            '>' if !arrow => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The parenthesis that closes the one at `open`.
fn matching_close(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, ch) in text[open..].char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits a parameter list at its top-level commas.
fn split_params(params: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut previous = ' ';
    for (at, ch) in params.char_indices() {
        let closes_arrow = ch == '>' && matches!(previous, '=' | '-');
        previous = ch;
        match ch {
            // The `>` of `=>` or `->` closes nothing.
            _ if closes_arrow => {}
            '<' | '{' | '[' | '(' => depth += 1,
            '>' | '}' | ']' | ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&params[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    out.push(&params[start..]);
    out
}

/// How many arguments a call must pass. The receiver of a method (`self`, `&mut self`,
/// Python's `self`/`cls`) is not one of them: `value.method(..)` supplies it.
fn count_required_params(fn_source: &str) -> Option<usize> {
    let params = signature_params(fn_source)?;
    Some(
        split_params(params)
            .into_iter()
            .filter(|param| is_required_param(param) && !is_receiver_param(param))
            .count(),
    )
}

fn is_required_param(param: &str) -> bool {
    let p = param.trim();
    // A default value makes a parameter optional; the `=>` of a callback type is not one.
    if p.is_empty() || p.starts_with("...") || p.replace("=>", "").contains('=') {
        return false;
    }
    let name_part = p.split(':').next().unwrap_or(p).trim();
    !name_part.ends_with('?')
}

fn is_receiver_param(param: &str) -> bool {
    let name_part = param.split(':').next().unwrap_or(param);
    matches!(
        name_part
            .trim()
            .trim_start_matches('&')
            .split_whitespace()
            .last(),
        Some("self" | "cls")
    )
}

/// How a call site names the function it calls.
#[derive(Debug, PartialEq, Eq)]
enum CallForm<'a> {
    /// `name(..)`
    Bare,
    /// `value.name(..)`
    Dot,
    /// `Qualifier::name(..)`
    Path(&'a str),
}

#[derive(Debug)]
struct CallSite<'a> {
    offset_line: usize,
    args: usize,
    form: CallForm<'a>,
}

/// Every call to something named `name` in `body`, with how many arguments it passes.
/// `code` is `body` with its comments and literals masked ([`code_only`]): a call written
/// in a string is not a call.
fn call_sites<'a>(body: &'a str, code: &str, name: &str) -> Vec<CallSite<'a>> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let needle = format!("{name}(");
    let mut sites = Vec::new();
    let mut from = 0usize;
    while let Some(found) = code[from..].find(&needle) {
        let at = from + found;
        from = at + needle.len();
        let before = &code[..at];
        // `recharge(` is not a call to `charge`.
        if before.chars().next_back().is_some_and(is_ident) {
            continue;
        }
        let lead = before.trim_end();
        let form = if let Some(path) = lead.strip_suffix("::") {
            let qualifier_at = path.rfind(|c: char| !is_ident(c)).map_or(0, |p| {
                p + path[p..].chars().next().map_or(1, char::len_utf8)
            });
            // The mask keeps every byte in place, so the qualifier is read from the body.
            CallForm::Path(&body[qualifier_at..path.len()])
        } else if lead.ends_with('.') {
            CallForm::Dot
        } else if ["fn", "function", "def", "func"]
            .iter()
            .any(|keyword| lead.ends_with(keyword))
        {
            // The definition itself, not a call.
            continue;
        } else {
            CallForm::Bare
        };
        let Some(args) = count_call_args(&code[from..]) else {
            continue;
        };
        sites.push(CallSite {
            offset_line: before.lines().count().max(1),
            args,
            form,
        });
    }
    sites
}

/// Counts the arguments of a call whose text starts right after its opening parenthesis.
fn count_call_args(after_open: &str) -> Option<usize> {
    let mut depth = 1i32;
    let mut arg_count = 0usize;
    let mut seen_non_ws = false;
    for ch in after_open.chars() {
        match ch {
            '(' | '{' | '[' => {
                depth += 1;
                seen_non_ws = true;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    if seen_non_ws {
                        arg_count += 1;
                    }
                    return Some(arg_count);
                }
            }
            '}' | ']' => depth = (depth - 1).max(1),
            ',' if depth == 1 => {
                arg_count += 1;
                seen_non_ws = false;
            }
            c if !c.is_whitespace() => seen_non_ws = true,
            _ => {}
        }
    }
    None
}

/// The function or method whose signature changed, as callers refer to it.
struct Callee<'a> {
    /// The bare name a call site uses (`post` for `Ledger.post`).
    name: &'a str,
    /// The type that owns a method (`Ledger`); `None` for a free function.
    owner: Option<&'a str>,
    /// Whether the signature starts with a receiver, which a path call passes explicitly.
    has_receiver: bool,
}

impl<'a> Callee<'a> {
    fn of(selector: &'a str, signature: &str) -> Self {
        let (owner, name) = match selector.rsplit_once('.') {
            Some((owner_path, name)) => (owner_path.rsplit('.').next(), name),
            None => (None, selector),
        };
        let has_receiver = signature_params(signature)
            .and_then(|params| split_params(params).into_iter().next())
            .is_some_and(is_receiver_param);
        Self {
            name,
            owner,
            has_receiver,
        }
    }

    /// A call in `caller_body` that passes fewer than `required` arguments.
    ///
    /// A free function is judged by its direct and path-qualified calls. A method is judged
    /// by path calls that name its type; `value.method(..)` calls cannot be told apart from
    /// another type's method of the same name, so they count only when every one is short.
    fn short_call_in<'b>(
        &self,
        caller_body: &'b str,
        syntax: LiteralSyntax,
        required: usize,
    ) -> Option<CallSite<'b>> {
        let code = code_only(caller_body, syntax);
        let sites = call_sites(caller_body, &code, self.name);
        let is_short = |site: &CallSite<'_>| site.args < required;
        let Some(owner) = self.owner else {
            let (direct, dotted): (Vec<_>, Vec<_>) =
                sites.into_iter().partition(|s| s.form != CallForm::Dot);
            let judged = if direct.is_empty() { dotted } else { direct };
            return judged.into_iter().find(is_short);
        };

        let receiver = usize::from(self.has_receiver);
        let (dotted, others): (Vec<_>, Vec<_>) =
            sites.into_iter().partition(|s| s.form == CallForm::Dot);
        let short_path_call = others.into_iter().find(|site| {
            matches!(site.form, CallForm::Path(q) if q == owner || q == "Self")
                && site.args < required + receiver
        });
        if short_path_call.is_some() {
            return short_path_call;
        }
        if !dotted.is_empty() && dotted.iter().all(is_short) {
            return dotted.into_iter().next();
        }
        None
    }
}

fn extract_quoted_union_members(src: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != q {
                i += 1;
            }
            if i < bytes.len() {
                out.push(src[start..i].to_owned());
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{analyze_contract_expansion, ExpansionAnalysis};
    use facet_core::{AnchorPatch, SliceMode, TextReplace};
    use facet_graph::{plan_slice, PolyglotGraph, SliceRequest};
    use facet_lens::{project_slice, putback_edits};
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    #[test]
    fn auto_expands_unprojected_caller_when_required_param_added() {
        let mut files = BTreeMap::new();
        files.insert(
            "packages/billing/src/service.ts".to_owned(),
            "export async function createInvoice(db: DB, amount: number) {\n  return { amount };\n}\n"
                .to_owned(),
        );
        files.insert(
            "packages/billing/src/cron.ts".to_owned(),
            "import { createInvoice } from \"./service.js\";\nexport async function runRecurring(db: DB) {\n  return createInvoice(db, 1000);\n}\n"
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
        let svc_id = projected.manifest.keys().next().expect("a1").clone();

        let staged = putback_edits(
            &graph,
            &projected,
            &policy,
            None,
            &[AnchorPatch {
                id: svc_id,
                replace: Some(vec![TextReplace {
                    old: "(db: DB, amount: number)".to_owned(),
                    new: "(db: DB, amount: number, currency: string)".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            &[],
        )
        .expect("putback");

        match analyze_contract_expansion(&graph, &projected, &staged, &policy, None) {
            ExpansionAnalysis::ExpansionRequired {
                expanded_anchors, ..
            } => {
                assert_eq!(expanded_anchors.len(), 1);
                assert_eq!(
                    expanded_anchors[0].anchor.to_string(),
                    "ts:packages/billing/src/cron.ts#runRecurring"
                );
                assert_eq!(
                    expanded_anchors[0].diagnostic.code,
                    "CONTRACT_ARITY_MISMATCH"
                );
            }
            other => panic!("expected ExpansionRequired, got {other:?}"),
        }
    }

    /// Mounts the service and its caller together, stages `patches`, and returns the verdict
    /// with the caller's slice id.
    fn verdict_with_caller_in_slice(
        patches: impl Fn(&str, &str) -> Vec<AnchorPatch>,
    ) -> (ExpansionAnalysis, String) {
        let mut files = BTreeMap::new();
        files.insert(
            "packages/billing/src/service.ts".to_owned(),
            "export async function createInvoice(db: DB, amount: number) {
  return { amount };
}
"
            .to_owned(),
        );
        files.insert(
            "packages/billing/src/cron.ts".to_owned(),
            "import { createInvoice } from \"./service.js\";
export async function runRecurring(db: DB) {
  return createInvoice(db, 1000);
}
"
            .to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "createInvoice, runRecurring".to_owned(),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let projected = project_slice(&graph, &plan, "tx_1", 1, SliceMode::Interactive);
        let id_of = |selector: &str| {
            projected
                .manifest
                .values()
                .find(|m| m.anchor.selector() == selector)
                .unwrap_or_else(|| panic!("`{selector}` not in slice"))
                .id
                .clone()
        };
        let (service_id, caller_id) = (id_of("createInvoice"), id_of("runRecurring"));
        let staged = putback_edits(
            &graph,
            &projected,
            &policy,
            None,
            &patches(&service_id, &caller_id),
            &[],
        )
        .expect("putback");
        (
            analyze_contract_expansion(&graph, &projected, &staged, &policy, None),
            caller_id,
        )
    }

    fn replace(id: &str, old: &str, new: &str) -> AnchorPatch {
        AnchorPatch {
            id: id.to_owned(),
            replace: Some(vec![TextReplace {
                old: old.to_owned(),
                new: new.to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        }
    }

    /// Mounts `target` (comma-separated selectors) from `files`, stages `patches` given as
    /// `(selector, old, new)`, and returns the verdict.
    fn verdict_for(
        files: &[(&str, &str)],
        target: &str,
        patches: &[(&str, &str, &str)],
    ) -> ExpansionAnalysis {
        let files: BTreeMap<String, String> = files
            .iter()
            .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
            .collect();
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: target.to_owned(),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let projected = project_slice(&graph, &plan, "tx_1", 1, SliceMode::Interactive);
        let patches: Vec<AnchorPatch> = patches
            .iter()
            .map(|(selector, old, new)| {
                let id = projected
                    .manifest
                    .values()
                    .find(|m| m.anchor.selector() == *selector)
                    .unwrap_or_else(|| panic!("`{selector}` not in slice"))
                    .id
                    .clone();
                replace(&id, old, new)
            })
            .collect();
        let staged =
            putback_edits(&graph, &projected, &policy, None, &patches, &[]).expect("putback");
        analyze_contract_expansion(&graph, &projected, &staged, &policy, None)
    }

    /// Anchors of the callers a verdict reports as broken, whatever its kind.
    fn broken_callers(verdict: &ExpansionAnalysis) -> Vec<String> {
        match verdict {
            ExpansionAnalysis::ExpansionRequired { diagnostics, .. }
            | ExpansionAnalysis::CallersUnfixed { diagnostics, .. } => {
                diagnostics.iter().map(|d| d.anchor.to_string()).collect()
            }
            _ => Vec::new(),
        }
    }

    const LEDGER: &str = concat!(
        "pub struct Ledger;\n\n",
        "impl Ledger {\n",
        "    pub fn open(path: &str) -> Self {\n        Ledger\n    }\n\n",
        "    pub fn post(&self, amount: u64) -> u64 {\n        amount\n    }\n",
        "}\n",
    );
    const LEDGER_PATH: &str = "crates/core/src/ledger.rs";
    const APP_PATH: &str = "crates/app/src/main.rs";
    const POST_OLD: &str = "(&self, amount: u64)";
    const POST_NEW: &str = "(&self, amount: u64, memo: &str)";

    #[test]
    fn a_rust_method_signature_change_reports_a_caller_in_another_file() {
        let app = "use core::ledger::Ledger;\n\nfn settle(ledger: &Ledger) -> u64 {\n    ledger.post(10)\n}\n";

        let verdict = verdict_for(
            &[(LEDGER_PATH, LEDGER), (APP_PATH, app)],
            "Ledger.post",
            &[("Ledger.post", POST_OLD, POST_NEW)],
        );

        assert_eq!(
            broken_callers(&verdict),
            vec!["rs:crates/app/src/main.rs#settle"],
            "{verdict:?}"
        );
    }

    #[test]
    fn a_method_caller_that_passes_the_new_argument_is_accepted() {
        let app = "use core::ledger::Ledger;\n\nfn settle(ledger: &Ledger) -> u64 {\n    ledger.post(10)\n}\n";

        let verdict = verdict_for(
            &[(LEDGER_PATH, LEDGER), (APP_PATH, app)],
            "Ledger.post, settle",
            &[
                ("Ledger.post", POST_OLD, POST_NEW),
                ("settle", "ledger.post(10)", "ledger.post(10, \"rent\")"),
            ],
        );

        assert!(matches!(verdict, ExpansionAnalysis::Clean), "{verdict:?}");
    }

    #[test]
    fn an_associated_function_signature_change_reports_its_path_caller() {
        let app =
            "use core::ledger::Ledger;\n\nfn start() -> Ledger {\n    Ledger::open(\".\")\n}\n";

        let verdict = verdict_for(
            &[(LEDGER_PATH, LEDGER), (APP_PATH, app)],
            "Ledger.open",
            &[("Ledger.open", "(path: &str)", "(path: &str, create: bool)")],
        );

        assert_eq!(
            broken_callers(&verdict),
            vec!["rs:crates/app/src/main.rs#start"],
            "{verdict:?}"
        );
    }

    #[test]
    fn a_shorter_call_to_another_objects_method_of_the_same_name_is_not_blamed() {
        // `queue.post(1)` is some other type's method; the ledger call is already updated.
        let app = concat!(
            "use core::ledger::Ledger;\n\n",
            "fn settle(ledger: &Ledger, queue: &Queue) -> u64 {\n",
            "    queue.post(1);\n    ledger.post(10)\n}\n",
        );

        let verdict = verdict_for(
            &[(LEDGER_PATH, LEDGER), (APP_PATH, app)],
            "Ledger.post, settle",
            &[
                ("Ledger.post", POST_OLD, POST_NEW),
                ("settle", "ledger.post(10)", "ledger.post(10, \"rent\")"),
            ],
        );

        assert!(matches!(verdict, ExpansionAnalysis::Clean), "{verdict:?}");
    }

    #[test]
    fn a_longer_name_that_ends_with_the_function_name_is_not_its_call() {
        let files = [
            (
                "src/billing.ts",
                "export function charge(amount: number): number {\n  return amount;\n}\n",
            ),
            (
                "src/checkout.ts",
                concat!(
                    "import { charge } from \"./billing\";\n\n",
                    "export function checkout(total: number): number {\n",
                    "  recharge(1);\n  return charge(total, \"USD\");\n}\n",
                ),
            ),
        ];

        let verdict = verdict_for(
            &files,
            "charge",
            &[(
                "charge",
                "(amount: number)",
                "(amount: number, currency: string)",
            )],
        );

        assert!(matches!(verdict, ExpansionAnalysis::Clean), "{verdict:?}");
    }

    #[test]
    fn the_parameter_list_is_found_past_doc_comments_and_nested_parentheses() {
        assert_eq!(
            super::count_required_params(
                "/// Opens (or creates) the ledger.\n#[must_use]\npub fn open(path: &str) -> Self {"
            ),
            Some(1)
        );
        assert_eq!(
            super::count_required_params("function on(cb: (x: number) => void, tag: string) {"),
            Some(2)
        );
    }

    #[test]
    fn the_parameter_list_is_found_past_parentheses_that_come_before_it() {
        // A visibility, the receiver of a Go method and a bound each have parentheses.
        assert_eq!(
            super::count_required_params("pub(crate) fn open(path: &str, mode: Mode) -> Self {"),
            Some(2)
        );
        assert_eq!(
            super::count_required_params("pub(in crate::fs) fn sync() {"),
            Some(0)
        );
        assert_eq!(
            super::count_required_params(
                "func (s *Server) Handle(w http.ResponseWriter, r *http.Request) {"
            ),
            Some(2)
        );
        assert_eq!(
            super::count_required_params(
                "fn apply<F: Fn(u32) -> u32>(f: F, x: u32, y: u32) -> u32 {"
            ),
            Some(3)
        );
        assert_eq!(
            super::count_required_params("const on = function (event, handler) {"),
            Some(2)
        );
    }

    #[test]
    fn a_call_written_in_a_string_or_a_comment_is_not_a_call() {
        let callee = super::Callee::of(
            "Runner.execute",
            "fn execute(&self, root: &Path, limit: u64) {",
        );
        let rust = super::LiteralSyntax::Rust;

        // The fixture of a test: the only `execute()` is in the code it writes to disk.
        let fixture = "fn seed() {\n    // then execute()\n    let sql = r#\"db.insert(row).execute()\"#;\n    write(sql);\n}";
        assert!(callee.short_call_in(fixture, rust, 2).is_none());

        let caller = "fn go(run: &Runner) {\n    let note = \"execute(a, b)\";\n    run.execute(\"a, b\");\n}";
        let call = callee
            .short_call_in(caller, rust, 2)
            .expect("the call that passes one argument");
        assert_eq!((call.offset_line, call.args), (3, 1));
    }

    #[test]
    fn a_receiver_is_not_counted_as_a_required_parameter() {
        assert_eq!(
            super::count_required_params("fn post(&self, amount: u64) {"),
            Some(1)
        );
        assert_eq!(super::count_required_params("fn take(mut self) {"), Some(0));
        assert_eq!(
            super::count_required_params("def post(self, amount, memo=None):"),
            Some(1)
        );
        assert_eq!(
            super::count_required_params("fn open(path: &str) {"),
            Some(1)
        );
    }

    const OLD_PARAMS: &str = "(db: DB, amount: number)";
    const NEW_PARAMS: &str = "(db: DB, amount: number, currency: string)";

    #[test]
    fn a_caller_inside_the_slice_that_was_not_updated_still_blocks() {
        let (verdict, caller_id) = verdict_with_caller_in_slice(|service, _| {
            vec![replace(service, OLD_PARAMS, NEW_PARAMS)]
        });

        match verdict {
            ExpansionAnalysis::CallersUnfixed { diagnostics, .. } => {
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].code, "CONTRACT_ARITY_MISMATCH");
                assert_eq!(
                    diagnostics[0].anchor_id.as_deref(),
                    Some(caller_id.as_str())
                );
            }
            other => panic!("expected CallersUnfixed, got {other:?}"),
        }
    }

    #[test]
    fn a_caller_inside_the_slice_that_was_updated_is_accepted() {
        let (verdict, _) = verdict_with_caller_in_slice(|service, caller| {
            vec![
                replace(service, OLD_PARAMS, NEW_PARAMS),
                replace(
                    caller,
                    "createInvoice(db, 1000)",
                    "createInvoice(db, 1000, \"USD\")",
                ),
            ]
        });

        assert!(matches!(verdict, ExpansionAnalysis::Clean), "{verdict:?}");
    }
}
