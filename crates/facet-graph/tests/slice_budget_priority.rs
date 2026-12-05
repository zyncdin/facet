//! When the budget cannot hold everything, a slice keeps what sits closest to the target:
//! the helpers and types of its own file come before definitions from elsewhere.

use facet_graph::{plan_slice, PolyglotGraph, SlicePlan, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

/// Eight unrelated types in another package, each a few dozen tokens.
fn far_types() -> String {
    (1..=8)
        .map(|n| {
            format!(
                "export interface Shape{n} {{\n  readonly identifier: string;\n  readonly displayLabel: string;\n  readonly createdAtEpochMillis: number;\n  readonly updatedAtEpochMillis: number;\n  readonly ownerAccountIdentifier: string;\n}}\n\n"
            )
        })
        .collect()
}

const SERVICE: &str = r#"import { Shape1, Shape2, Shape3, Shape4, Shape5, Shape6, Shape7, Shape8 } from "../shapes/types";

export interface Receipt {
  readonly total: number;
  readonly taxed: number;
}

function roundAmount(amount: number): number {
  const scaled = Math.round(amount * 100);
  const rounded = scaled / 100;
  return Number.isFinite(rounded) ? rounded : 0;
}

function applyTax(amount: number, rate: number): number {
  const tax = amount * rate;
  const total = amount + tax;
  return total > 0 ? total : 0;
}

export function settle(
  a: Shape1, b: Shape2, c: Shape3, d: Shape4, e: Shape5, f: Shape6, g: Shape7, h: Shape8,
  amount: number,
): Receipt {
  const taxed = applyTax(amount, 0.2);
  return { total: roundAmount(amount), taxed: roundAmount(taxed) };
}
"#;

fn plan(budget: usize) -> SlicePlan {
    let mut files = BTreeMap::new();
    files.insert("packages/shapes/types.ts".to_owned(), far_types());
    files.insert("packages/billing/service.ts".to_owned(), SERVICE.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    plan_slice(
        &graph,
        &policy,
        &SliceRequest {
            target: "settle".to_owned(),
            depth: 2,
            token_budget: budget,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        },
    )
}

/// `(selector, shown in full)` for every entry of the plan.
fn shown(plan: &SlicePlan) -> Vec<(String, bool)> {
    plan.entries
        .iter()
        .map(|e| (e.anchor.selector().to_owned(), !e.use_stub))
        .collect()
}

#[test]
fn everything_fits_when_the_budget_allows() {
    let plan = plan(4000);

    assert!(
        plan.omitted_frontier.is_empty(),
        "{:?}",
        plan.omitted_frontier
    );
    assert_eq!(plan.entries.len(), 12, "{:?}", shown(&plan));
}

#[test]
fn a_tight_budget_keeps_the_targets_own_file_ahead_of_distant_types() {
    // Room for the target and its own file's helpers, but not for all eight distant types.
    let plan = plan(520);
    let shown = shown(&plan);

    for near in ["Receipt", "roundAmount", "applyTax"] {
        assert!(
            shown.contains(&(near.to_owned(), true)),
            "`{near}` is not shown in full: {shown:?}\nomitted: {:?}",
            plan.omitted_frontier
        );
    }
    // What had to give way is the distant material, and the plan says so.
    assert!(
        plan.omitted_frontier
            .iter()
            .all(|item| item.anchor.selector().starts_with("Shape")),
        "{:?}",
        plan.omitted_frontier
    );
    assert!(!plan.omitted_frontier.is_empty(), "{shown:?}");
}
