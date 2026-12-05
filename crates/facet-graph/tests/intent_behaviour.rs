//! A task phrase describes something the code does, so the seeds it resolves to are the code
//! that does it, not a type that happens to list the same words as fields.

use facet_cst::SymbolKind;
use facet_graph::{resolve_intent_seeds, PolyglotGraph};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const PORTS: &str = r#"export interface AuditRuntimePorts {
  readonly audit: AuditWriter;
  readonly events: EventBus;
  readonly settings: SettingsReader;
  readonly record: (entry: AuditEntry) => void;
  readonly module: string;
  readonly changes: ChangeLog;
}
"#;

const SETTINGS: &str = r#"import { AuditRuntimePorts } from "./ports";

export function onSettingUpdated(ports: AuditRuntimePorts, module: string, key: string): void {
  ports.audit.record({ event: "setting.changed", module, key });
  ports.events.publish("settings.changed", { module, key });
}

export interface InvoiceStatus {
  readonly state: "draft" | "paid" | "void";
}
"#;

fn graph() -> PolyglotGraph {
    let mut files = BTreeMap::new();
    files.insert("modules/audit/ports.ts".to_owned(), PORTS.to_owned());
    files.insert("modules/audit/settings.ts".to_owned(), SETTINGS.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

#[test]
fn a_phrase_about_behaviour_seeds_the_function_that_does_it() {
    let resolution = resolve_intent_seeds(
        &graph(),
        "record an audit event when a module setting changes",
        3,
    );

    let top = resolution.seeds.first().expect("a seed");
    assert_eq!(
        (top.name.as_str(), top.kind),
        ("onSettingUpdated", SymbolKind::Function),
        "{:#?}",
        resolution.seeds
    );
}

fn graph_of(files: &[(&str, &str)]) -> PolyglotGraph {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
        .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

#[test]
fn two_words_in_a_phrase_match_an_identifier_that_writes_them_as_one() {
    let graph = graph_of(&[(
        "src/journal.ts",
        concat!(
            "export function rollback(paths: string[]): void {\n  paths.reverse();\n}\n\n",
            "export function rollForward(paths: string[]): void {\n  paths.sort();\n}\n\n",
            "export function shutdown(): void {}\n",
        ),
    )]);

    let rolled = resolve_intent_seeds(&graph, "roll back the journal", 1);
    assert_eq!(rolled.seeds[0].name, "rollback", "{:#?}", rolled.seeds);

    let stopped = resolve_intent_seeds(&graph, "shut down the journal", 1);
    assert_eq!(stopped.seeds[0].name, "shutdown", "{:#?}", stopped.seeds);
}

#[test]
fn production_code_is_seeded_ahead_of_a_test_helper_with_a_closer_name() {
    let graph = graph_of(&[
        (
            "crates/mvcc/src/ssi.rs",
            "pub fn abort_on_stale_read(tx: u64) -> bool {\n    tx > 0\n}\n",
        ),
        (
            "crates/mvcc/tests/ssi_scenarios.rs",
            "pub fn stale_read() -> u64 {\n    7\n}\n",
        ),
    ]);

    let resolution = resolve_intent_seeds(&graph, "stale read", 1);

    assert_eq!(
        resolution.seeds[0].file_path, "crates/mvcc/src/ssi.rs",
        "{:#?}",
        resolution.seeds
    );
}

#[test]
fn a_phrase_that_names_a_type_still_seeds_that_type() {
    let resolution = resolve_intent_seeds(&graph(), "invoice status", 3);

    let top = resolution.seeds.first().expect("a seed");
    assert_eq!(top.name, "InvoiceStatus", "{:#?}", resolution.seeds);
}
