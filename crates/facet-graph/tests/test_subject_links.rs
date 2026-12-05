//! A test is linked to the code it calls, so a slice of that code shows the test and
//! `facet_test` runs it, whatever the test happens to be called.

use facet_graph::{EdgeKind, PolyglotGraph};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn graph(files: &[(&str, &str)]) -> PolyglotGraph {
    graph_with_qa_scripts(files, &[])
}

/// The graph of `files` in a project whose `verify.qa_scripts` holds `qa_scripts`.
fn graph_with_qa_scripts(files: &[(&str, &str)], qa_scripts: &[&str]) -> PolyglotGraph {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
        .collect();
    let mut config = FacetConfig::default();
    config.verify.qa_scripts = qa_scripts.iter().map(|glob| (*glob).to_owned()).collect();
    let policy = PolicyEngine::new(config).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

/// The files whose tests are linked to the symbol `selector` of `path`.
fn test_files_of(graph: &PolyglotGraph, path: &str, selector: &str) -> Vec<String> {
    let mut files: Vec<String> = graph
        .reverse
        .iter()
        .filter(|(to, _)| to.path() == path && to.selector() == selector)
        .flat_map(|(_, edges)| edges.iter())
        .filter(|edge| edge.kind == EdgeKind::TestsSubject)
        .map(|edge| edge.from.path().to_owned())
        .collect();
    files.sort();
    files.dedup();
    files
}

const CART: &str = "export function total(n: number) {\n  return n + 1\n}\n";

#[test]
fn a_test_named_after_the_function_it_calls_is_linked_to_it() {
    let graph = graph(&[
        ("src/cart.ts", CART),
        (
            "test/cart.test.ts",
            "import { expect, test } from 'bun:test'\nimport { total } from '../src/cart'\n\ntest('total', () => {\n  expect(total(2)).toBe(3)\n})\n",
        ),
    ]);

    assert_eq!(
        test_files_of(&graph, "src/cart.ts", "total"),
        ["test/cart.test.ts"]
    );
}

#[test]
fn a_test_with_a_descriptive_name_is_linked_to_the_function_it_calls() {
    let graph = graph(&[
        ("src/cart.ts", CART),
        (
            "test/cart.test.ts",
            "import { expect, test } from 'bun:test'\nimport { total } from '../src/cart'\n\ntest('total adds one', () => {\n  expect(total(2)).toBe(3)\n})\n",
        ),
    ]);

    assert_eq!(
        test_files_of(&graph, "src/cart.ts", "total"),
        ["test/cart.test.ts"]
    );
}

#[test]
fn a_python_test_is_linked_to_the_function_it_calls() {
    let graph = graph(&[
        ("app/pricing.py", "def price(n):\n    return n * 2\n"),
        (
            "tests/test_pricing.py",
            "from app.pricing import price\n\n\ndef test_price():\n    assert price(2) == 4\n",
        ),
    ]);

    assert_eq!(
        test_files_of(&graph, "app/pricing.py", "price"),
        ["tests/test_pricing.py"]
    );
}

#[test]
fn a_function_that_calls_itself_is_not_linked_to_a_namesake_in_another_file() {
    // The recursive call is to `walk` in the same file; `src/other.ts` only shares the name.
    let graph = graph(&[
        (
            "src/tree.ts",
            "function walk(depth: number): number {\n  return depth === 0 ? 0 : walk(depth - 1)\n}\n\nexport const start = () => walk(3)\n",
        ),
        (
            "src/other.ts",
            "export function walk(path: string) {\n  return path.length\n}\n",
        ),
    ]);

    let calls_into_other: Vec<String> = graph
        .reverse
        .iter()
        .filter(|(to, _)| to.path() == "src/other.ts")
        .flat_map(|(_, edges)| edges.iter())
        .map(|edge| edge.from.to_string())
        .collect();
    assert!(calls_into_other.is_empty(), "{calls_into_other:?}");
}

#[test]
fn a_rust_test_in_an_inline_module_is_linked_to_the_function_it_calls() {
    let graph = graph(&[(
        "src/lib.rs",
        "pub fn double(n: i32) -> i32 {\n    n * 2\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn doubles() {\n        assert_eq!(double(2), 4);\n    }\n}\n",
    )]);

    assert_eq!(
        test_files_of(&graph, "src/lib.rs", "double"),
        ["src/lib.rs"]
    );
}

const MODEL: &str =
    "export function isModelBuilding(kind: string) {\n  return kind === 'building'\n}\n";

const CHECK_SITE: &str = "import { isModelBuilding } from '../src/model'\n\nexport function checkSite(kinds: string[]) {\n  return kinds.every((kind) => isModelBuilding(kind))\n}\n";

#[test]
fn a_file_named_like_a_check_script_is_ordinary_code_unless_the_project_says_otherwise() {
    let graph = graph(&[("src/model.ts", MODEL), ("tools/check-site.ts", CHECK_SITE)]);

    assert!(test_files_of(&graph, "src/model.ts", "isModelBuilding").is_empty());
    let callers: Vec<&str> = graph
        .reverse
        .iter()
        .filter(|(to, _)| to.selector() == "isModelBuilding")
        .flat_map(|(_, edges)| edges.iter())
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .map(|edge| edge.from.path())
        .collect();
    assert_eq!(callers, ["tools/check-site.ts"]);
}

#[test]
fn a_qa_script_the_project_names_counts_as_a_test_of_the_code_it_calls() {
    let graph = graph_with_qa_scripts(
        &[("src/model.ts", MODEL), ("tools/check-site.ts", CHECK_SITE)],
        &["tools/check-*.ts"],
    );

    assert_eq!(
        test_files_of(&graph, "src/model.ts", "isModelBuilding"),
        ["tools/check-site.ts"]
    );
}
