//! What a slice is compared with is the files somebody would have had to read instead. For a
//! table that is the migrations that make it, from the one that creates it to the last one
//! that changes it, and not every migration that happens to lie in the same directory.

use facet_graph::{plan_slice, PolyglotGraph, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn graph() -> (PolyglotGraph, PolicyEngine) {
    let mut files = BTreeMap::new();
    files.insert(
        "db/migrations/0001_orders.sql".to_owned(),
        "CREATE TABLE shop.orders (id uuid PRIMARY KEY, total integer NOT NULL);\n".to_owned(),
    );
    files.insert(
        "db/migrations/0002_parcels.sql".to_owned(),
        "CREATE TABLE shop.parcels (id uuid PRIMARY KEY, weight integer NOT NULL);\n".to_owned(),
    );
    files.insert(
        "db/migrations/0003_orders_note.sql".to_owned(),
        "ALTER TABLE shop.orders ADD COLUMN note text;\n".to_owned(),
    );
    files.insert(
        "db/migrations/0004_refunds.sql".to_owned(),
        "CREATE TABLE shop.refunds (id uuid PRIMARY KEY, amount integer NOT NULL);\n".to_owned(),
    );
    files.insert(
        "src/parcels.ts".to_owned(),
        "export async function listParcels(db: any) {\n  return db.selectFrom(\"shop.parcels\").selectAll().execute();\n}\n"
            .to_owned(),
    );
    files.insert(
        "src/orders.ts".to_owned(),
        "export async function listOrders(db: any) {\n  return db.selectFrom(\"shop.orders\").selectAll().execute();\n}\n"
            .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    (graph, policy)
}

fn files_behind(target: &str) -> usize {
    let (graph, policy) = graph();
    let request = SliceRequest {
        target: target.to_owned(),
        depth: 2,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let plan = plan_slice(&graph, &policy, &request);
    assert!(
        plan.entries
            .iter()
            .any(|entry| entry.anchor.selector().starts_with("table:")),
        "the table `{target}` reads is part of its slice"
    );
    plan.physical_files_touched
}

#[test]
fn a_table_made_by_one_migration_counts_that_migration() {
    // The function's own file, and the one migration that creates `shop.parcels`.
    assert_eq!(files_behind("listParcels"), 2);
}

#[test]
fn a_table_changed_later_counts_the_migrations_from_its_first_to_its_last() {
    // The function's own file, and migrations 0001 to 0003: the table is created in the first
    // and changed in the third, and what lies between has to be read to know it does not.
    assert_eq!(files_behind("listOrders"), 4);
}
