//! A token budget bounds what is sent for a slice: the code, and the lines that frame each
//! anchor. A budget that counted the code alone let a slice arrive half as large again as
//! the budget it was given, and state a size it did not have.

use facet_core::{estimate_tokens, SliceMode};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

/// One function that calls forty small ones.
fn hub_and_its_steps() -> String {
    let calls: Vec<String> = (0..40).map(|n| format!("step{n}()")).collect();
    let mut source = format!(
        "export function hub(): number {{\n  return {};\n}}\n",
        calls.join(" + ")
    );
    for n in 0..40 {
        source.push_str(&format!(
            "\nexport function step{n}(x: number = {n}): number {{\n  const doubled = x * 2;\n  const squared = doubled * doubled;\n  return squared + {n};\n}}\n"
        ));
    }
    source
}

/// One function that reports thirty errors, each by a key of one message catalogue: the
/// function, then the catalogue.
fn checker_and_its_messages() -> (String, String) {
    let names: Vec<String> = (0..30)
        .map(|n| format!("payment_method_declined_for_reason_{n}"))
        .collect();
    let messages: Vec<String> = names
        .iter()
        .map(|name| format!("\"{name}\": \"Declined ({name}).\""))
        .collect();
    let catalogue = format!(
        "{{ \"billing\": {{ \"errors\": {{ {} }} }} }}\n",
        messages.join(", ")
    );
    let checks: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(n, name)| format!("  if (code === {n}) throw billingError('billing.{name}')\n"))
        .collect();
    let checker = format!(
        "export function check(code: number) {{\n{}}}\n",
        checks.concat()
    );
    (checker, catalogue)
}

/// The keys of one catalogue are shown as one anchor, whose opening line names every key.
#[test]
fn the_keys_of_one_catalogue_are_counted_as_the_document_names_them() {
    const BUDGET: usize = 4000;
    let (checker, catalogue) = checker_and_its_messages();
    let mut files = BTreeMap::new();
    files.insert("src/check.ts".to_owned(), checker);
    files.insert("messages/en.json".to_owned(), catalogue);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let request = SliceRequest {
        target: "check".to_owned(),
        depth: 1,
        token_budget: BUDGET,
        ..SliceRequest::default()
    };

    let tx = coord
        .mount(&request, "agent-a", SliceMode::Interactive)
        .expect("mount");
    let document = tx.projected.document.render();
    let sent = estimate_tokens(&document);
    let planned = tx.slice_plan.tokens_used;

    assert!(
        document.contains("payment_method_declined_for_reason_29\": \"Declined"),
        "the catalogue's keys are in the slice:\n{document}"
    );
    assert!(
        planned.abs_diff(sent) <= sent / 20,
        "the plan counts {planned} tokens and {sent} were sent"
    );
}

/// One function that reads twelve tables, each created in one migration and changed in
/// another: the function, the first migration, the second.
fn reader_and_its_tables() -> (String, String, String) {
    let tables: Vec<String> = (0..12).map(|n| format!("ledger_{n}")).collect();
    let created: Vec<String> = tables
        .iter()
        .map(|table| format!("CREATE TABLE public.{table} (id uuid PRIMARY KEY);\n"))
        .collect();
    let changed: Vec<String> = tables
        .iter()
        .map(|table| format!("ALTER TABLE public.{table} ADD COLUMN note text;\n"))
        .collect();
    let reads: Vec<String> = tables
        .iter()
        .map(|table| format!("  await db.selectFrom('{table}').selectAll().execute()\n"))
        .collect();
    let reader = format!(
        "export async function readLedgers(db: any) {{\n{}}}\n",
        reads.concat()
    );
    (reader, created.concat(), changed.concat())
}

/// A table that several migrations make is shown once, and the line that opens it names
/// the migrations it is folded from.
#[test]
fn the_migrations_a_table_is_folded_from_are_counted() {
    const BUDGET: usize = 4000;
    let (reader, created, changed) = reader_and_its_tables();
    let mut files = BTreeMap::new();
    files.insert("src/read.ts".to_owned(), reader);
    files.insert(
        "db/migrations/0001_create_the_tables_of_the_ledger.sql".to_owned(),
        created,
    );
    files.insert(
        "db/migrations/0002_add_a_note_to_every_table_of_the_ledger.sql".to_owned(),
        changed,
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let request = SliceRequest {
        target: "readLedgers".to_owned(),
        depth: 1,
        token_budget: BUDGET,
        ..SliceRequest::default()
    };

    let tx = coord
        .mount(&request, "agent-a", SliceMode::Interactive)
        .expect("mount");
    let document = tx.projected.document.render();
    let sent = estimate_tokens(&document);
    let planned = tx.slice_plan.tokens_used;

    assert!(
        document.contains("@folded(db/migrations/0001_create_the_tables_of_the_ledger.sql..db/migrations/0002_add_a_note_to_every_table_of_the_ledger.sql)"),
        "the tables are in the slice, folded:\n{document}"
    );
    assert!(
        planned.abs_diff(sent) <= sent / 20,
        "the plan counts {planned} tokens and {sent} were sent"
    );
}

#[test]
fn what_is_sent_for_a_slice_fits_its_budget_and_says_its_size() {
    const BUDGET: usize = 1500;
    let mut files = BTreeMap::new();
    files.insert("src/hub.ts".to_owned(), hub_and_its_steps());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let request = SliceRequest {
        target: "hub".to_owned(),
        depth: 1,
        token_budget: BUDGET,
        ..SliceRequest::default()
    };

    let tx = coord
        .mount(&request, "agent-a", SliceMode::Interactive)
        .expect("mount");
    let sent = estimate_tokens(&tx.projected.document.render());

    // All of it counts: the code, the lines that frame each anchor, and the lines that open
    // the document.
    assert!(
        sent <= BUDGET,
        "{sent} tokens were sent for a budget of {BUDGET}"
    );
    // The budget is used: counting the framing does not leave half of it empty.
    assert!(
        sent >= BUDGET * 3 / 4,
        "only {sent} tokens of {BUDGET} were used"
    );
    assert!(!tx.slice_plan.omitted_frontier.is_empty());

    // The plan, which the benchmark reports, counts the same to within what it cannot know
    // of a framing line before the document is made: the width of its line numbers.
    let planned = tx.slice_plan.tokens_used;
    assert!(
        planned.abs_diff(sent) <= sent / 20,
        "the plan counts {planned} tokens and {sent} were sent"
    );

    // The size the slice states is the size of what is sent.
    let stated = tx.projected.document.header.tokens_used;
    assert!(
        stated.abs_diff(sent) <= 2,
        "the slice says {stated} tokens and is {sent}"
    );
}
