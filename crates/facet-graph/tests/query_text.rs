//! A search finds what no symbol is named after: the lines a field, a flag or a message is
//! written on, each with the anchor that holds it.

use facet_graph::query::{query_symbols, query_text};
use facet_graph::PolyglotGraph;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const CART: &str = concat!(
    "import { round } from './money';\n",
    "\n",
    "export interface Cart {\n",
    "  items: string[];\n",
    "  couponCode?: string;\n",
    "}\n",
    "\n",
    "export class Checkout {\n",
    "  total(cart: Cart): number {\n",
    "    const discounted = cart.couponCode ? 0.9 : 1;\n",
    "    return round(cart.items.length * discounted);\n",
    "  }\n",
    "}\n",
);

fn graph_of(files: &[(&str, &str)]) -> PolyglotGraph {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
        .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

/// Each hit as `(anchor, line, text)`.
fn found(graph: &PolyglotGraph, pattern: &str, limit: usize) -> Vec<(String, usize, String)> {
    query_text(graph, pattern, limit)
        .into_iter()
        .map(|hit| {
            let anchor = hit.anchor.map(|anchor| anchor.to_string());
            (anchor.unwrap_or_default(), hit.line, hit.text)
        })
        .collect()
}

#[test]
fn a_field_no_symbol_is_named_after_is_found_on_the_lines_that_write_it() {
    let graph = graph_of(&[("src/cart.ts", CART)]);

    // No anchor is called `couponCode`.
    assert!(query_symbols(&graph, "couponCode", 20).is_empty());

    // Two lines write it: each is reported with the innermost anchor that holds it, whatever
    // the letter case of the search.
    assert_eq!(
        found(&graph, "couponcode", 20),
        [
            (
                "ts:src/cart.ts#Cart".to_owned(),
                5,
                "couponCode?: string;".to_owned()
            ),
            (
                "ts:src/cart.ts#Checkout.total".to_owned(),
                10,
                "const discounted = cart.couponCode ? 0.9 : 1;".to_owned()
            ),
        ]
    );
}

#[test]
fn hits_come_file_by_file_and_stop_at_the_limit() {
    let graph = graph_of(&[("src/b.ts", CART), ("src/a.ts", CART)]);

    let lines: Vec<(String, usize)> = query_text(&graph, "discounted", 3)
        .into_iter()
        .map(|hit| (hit.file_path, hit.line))
        .collect();
    assert_eq!(
        lines,
        [
            ("src/a.ts".to_owned(), 10),
            ("src/a.ts".to_owned(), 11),
            ("src/b.ts".to_owned(), 10),
        ]
    );

    assert!(query_text(&graph, "discounted", 0).is_empty());
    assert!(query_text(&graph, "  ", 20).is_empty());
    assert!(query_text(&graph, "no such text", 20).is_empty());
}

#[test]
fn a_long_line_is_quoted_in_part() {
    let long = format!(
        "export const WORDS = [{}];\n",
        "'lorem', ".repeat(60).trim_end()
    );
    let graph = graph_of(&[("src/words.ts", long.as_str())]);

    let hits = query_text(&graph, "lorem", 20);
    assert_eq!(hits.len(), 1, "one hit a line: {hits:?}");
    assert!(hits[0].text.starts_with("export const WORDS = ['lorem',"));
    assert!(hits[0].text.ends_with('\u{2026}'), "{}", hits[0].text);
    assert!(hits[0].text.chars().count() <= 161, "{}", hits[0].text);
}

#[test]
fn letter_case_is_ignored_and_each_line_is_reported_once() {
    let graph = graph_of(&[(
        "src/flags.ts",
        "export const FLAGS = { BetaMode: true, note: 'BETAMODE betamode' };\n\
         export function isBeta(): boolean { return FLAGS.BetaMode; }\n\
         export const NOTE = '\u{fc}ber betaMode';\n",
    )]);

    let lines = |pattern: &str| -> Vec<usize> {
        query_text(&graph, pattern, 20)
            .iter()
            .map(|hit| hit.line)
            .collect()
    };
    assert_eq!(lines("betamode"), vec![1, 2, 3]);
    assert_eq!(lines("BETAMODE"), vec![1, 2, 3]);
    // Letters outside ASCII are matched as written.
    assert_eq!(lines("\u{fc}ber"), vec![3]);
    assert_eq!(lines("isbeta("), vec![2]);
}
