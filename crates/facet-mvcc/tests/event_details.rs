//! What an event says beyond its kind: whose it is, which files it is about and, for a mount,
//! how much of those files the slice is. A live view of the repository draws from nothing else.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::{
    CheckEvent, CheckKind, CheckOutcome, CoordinatorEvent, EventKind, MvccCoordinator,
};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const MATH: &str = concat!(
    "export function one(): number {\n",
    "  return 1;\n",
    "}\n",
    "\n",
    "export function two(): number {\n",
    "  return 2;\n",
    "}\n",
);
const TEXT: &str = "export function upper(s: string): string {\n  return s.toUpperCase();\n}\n";

/// `MATH` followed by enough other functions for the file to be far larger than one of them.
fn math_among_much_else() -> String {
    let mut source = MATH.to_owned();
    for n in 0..40 {
        source.push_str(&format!(
            "\nexport function other{n}(x: number): number {{\n  const doubled = x * 2;\n  return doubled * doubled + {n};\n}}\n"
        ));
    }
    source
}

fn coordinator() -> MvccCoordinator {
    let mut files = BTreeMap::new();
    files.insert("src/math.ts".to_owned(), math_among_much_else());
    files.insert("src/text.ts".to_owned(), TEXT.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    MvccCoordinator::in_memory(graph, policy)
}

/// Mounts `target` alone for `agent` and returns `(tx_id, slice id of the target)`.
fn mount(coord: &mut MvccCoordinator, target: &str, agent: &str) -> (String, String) {
    let request = SliceRequest {
        target: target.to_owned(),
        depth: 0,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let tx = coord
        .mount(&request, agent, SliceMode::Interactive)
        .expect("mount");
    let id = tx
        .projected
        .manifest
        .values()
        .find(|mounted| mounted.anchor.selector() == target)
        .unwrap_or_else(|| panic!("`{target}` not mounted"))
        .id
        .clone();
    (tx.tx_id.clone(), id)
}

fn last(coord: &MvccCoordinator, kind: EventKind) -> CoordinatorEvent {
    let found = coord.events().iter().rev().find(|event| event.kind == kind);
    found
        .cloned()
        .unwrap_or_else(|| panic!("no {kind:?} event"))
}

#[test]
fn events_say_whose_they_are_and_which_files_they_are_about() {
    let mut coord = coordinator();
    let (tx, id) = mount(&mut coord, "one", "agent-a");

    let mounted = last(&coord, EventKind::TxMounted);
    assert_eq!(mounted.agent_id.as_deref(), Some("agent-a"));
    assert_eq!(mounted.files, ["src/math.ts"]);
    // The slice is one function of a file that holds forty-two.
    let tokens = mounted.tokens.expect("the tokens of a mount");
    assert!(tokens.slice > 0, "{tokens:?}");
    assert!(tokens.slice < tokens.whole_files, "{tokens:?}");
    assert_eq!(tokens.response, None);

    let patch = AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "return 1;".to_owned(),
            new: "return 11;".to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    let staged = coord.stage(&tx, vec![patch], vec![], false);
    assert_eq!(staged.status, OutcomeStatus::ReadyToCommit, "{staged:?}");
    let staged = last(&coord, EventKind::TxStaged);
    assert_eq!(staged.agent_id.as_deref(), Some("agent-a"));
    assert_eq!(staged.files, ["src/math.ts"]);
    assert_eq!(staged.tokens, None);

    assert_eq!(coord.commit(&tx).status, OutcomeStatus::Committed);
    let committed = last(&coord, EventKind::TxCommitted);
    assert_eq!(committed.agent_id.as_deref(), Some("agent-a"));
    assert_eq!(committed.files, ["src/math.ts"]);
}

#[test]
fn the_size_of_the_response_that_carried_a_slice_is_kept_with_its_mount() {
    let mut coord = coordinator();
    let (first, _) = mount(&mut coord, "upper", "agent-b");
    let (second, _) = mount(&mut coord, "two", "agent-c");
    let response_of = |coord: &MvccCoordinator, tx: &str| {
        let events = coord.events().iter();
        let mut mounts = events.filter(|event| event.kind == EventKind::TxMounted);
        let mount = mounts.find(|event| event.tx_id == tx).expect("its mount");
        mount.tokens.expect("tokens").response
    };

    coord.note_response_tokens(&first, 321);
    assert_eq!(response_of(&coord, &first), Some(321));
    assert_eq!(response_of(&coord, &second), None);

    // A transaction that is not there changes nothing.
    coord.note_response_tokens("tx_unknown", 5);
    assert_eq!(response_of(&coord, &first), Some(321));
    assert_eq!(response_of(&coord, &second), None);
}

#[test]
fn an_event_with_no_details_is_written_without_them() {
    let mut coord = coordinator();
    let (tx, _) = mount(&mut coord, "one", "agent-a");
    coord.abort(&tx).expect("abort");

    let aborted = serde_json::to_value(last(&coord, EventKind::TxAborted)).expect("json");
    assert!(aborted.get("files").is_none(), "{aborted}");
    assert!(aborted.get("tokens").is_none(), "{aborted}");
    let mounted = serde_json::to_value(last(&coord, EventKind::TxMounted)).expect("json");
    assert_eq!(mounted["agent_id"], "agent-a");
    assert_eq!(mounted["files"], serde_json::json!(["src/math.ts"]));
}

#[test]
fn a_check_is_an_event_when_it_starts_and_when_it_ends() {
    let mut coord = coordinator();
    let (tx, id) = mount(&mut coord, "one", "agent-a");
    let patch = AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "return 1;".to_owned(),
            new: "return 11;".to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    let staged = coord.stage(&tx, vec![patch], vec![], false);
    assert_eq!(staged.status, OutcomeStatus::ReadyToCommit, "{staged:?}");

    coord.note_check(&tx, CheckKind::Compiler, None);
    let started = last(&coord, EventKind::CheckStarted);
    assert_eq!(started.tx_id, tx);
    assert_eq!(started.agent_id.as_deref(), Some("agent-a"));
    assert_eq!(started.files, ["src/math.ts"]);
    let compiler = |outcome| CheckEvent {
        kind: CheckKind::Compiler,
        outcome,
    };
    assert_eq!(started.check, Some(compiler(None)));

    coord.note_check(&tx, CheckKind::Compiler, Some(CheckOutcome::Failed));
    let finished = last(&coord, EventKind::CheckFinished);
    assert_eq!(finished.tx_id, tx);
    assert_eq!(finished.check, Some(compiler(Some(CheckOutcome::Failed))));
    let written = serde_json::to_value(&finished).expect("json");
    assert_eq!(written["kind"], "CHECK_FINISHED");
    assert_eq!(
        written["check"],
        serde_json::json!({ "kind": "compiler", "outcome": "failed" })
    );

    // Tests run for a slice with nothing staged are about the files of the slice.
    let (reading, _) = mount(&mut coord, "upper", "agent-b");
    coord.note_check(&reading, CheckKind::Tests, None);
    let testing = last(&coord, EventKind::CheckStarted);
    assert_eq!(testing.agent_id.as_deref(), Some("agent-b"));
    assert_eq!(testing.files, ["src/text.ts"]);

    // A transaction that is not there leaves no event.
    let before = coord.events().len();
    coord.note_check("tx_unknown", CheckKind::Tests, None);
    assert_eq!(coord.events().len(), before);
}

#[test]
fn a_conflict_says_who_ran_into_it_and_in_which_files() {
    let mut coord = coordinator();
    let (first, held_by_a) = mount(&mut coord, "one", "agent-a");
    let (second, held_by_b) = mount(&mut coord, "one", "agent-b");
    let edit = |id: String, new: &str| AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "return 1;".to_owned(),
            new: new.to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    let won = coord.stage(&first, vec![edit(held_by_a, "return 11;")], vec![], true);
    assert_eq!(won.status, OutcomeStatus::Committed, "{won:?}");
    let lost = coord.stage(&second, vec![edit(held_by_b, "return 12;")], vec![], true);
    assert_eq!(lost.status, OutcomeStatus::SsiConflict, "{lost:?}");

    let conflict = last(&coord, EventKind::SsiConflict);
    assert_eq!(conflict.tx_id, second);
    assert_eq!(conflict.agent_id.as_deref(), Some("agent-b"));
    assert_eq!(conflict.files, ["src/math.ts"]);
    let witness = conflict.conflict_witness.expect("the witness");
    assert_eq!(witness.conflicting_tx, first);
}

#[test]
fn an_undo_says_which_files_it_put_back() {
    let mut coord = coordinator();
    let (tx, id) = mount(&mut coord, "one", "agent-a");
    let patch = AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "return 1;".to_owned(),
            new: "return 11;".to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    let committed = coord.stage(&tx, vec![patch], vec![], true);
    assert_eq!(committed.status, OutcomeStatus::Committed, "{committed:?}");

    coord.undo(&tx, false).expect("undo");

    // Whoever watches is shown where the change was taken back.
    let undone = last(&coord, EventKind::TxUndone);
    assert_eq!(undone.files, ["src/math.ts"]);
}

#[test]
fn an_edit_that_policy_stops_says_who_tried_and_on_which_file() {
    let mut files = BTreeMap::new();
    files.insert(
        "db/migrations/0001_init.sql".to_owned(),
        concat!(
            "CREATE TABLE billing.invoices (id uuid PRIMARY KEY, tenant_id uuid NOT NULL);\n",
            "ALTER TABLE billing.invoices ENABLE ROW LEVEL SECURITY;\n",
            "CREATE POLICY tenant_isolation ON billing.invoices\n",
            "  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);\n",
        )
        .to_owned(),
    );
    files.insert(
        "src/invoices.ts".to_owned(),
        "export async function listInvoices(db: any) {\n  return db.selectFrom(\"billing.invoices\").selectAll().execute();\n}\n"
            .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let request = SliceRequest {
        target: "listInvoices".to_owned(),
        depth: 2,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let tx = coord
        .mount(&request, "agent-a", SliceMode::Interactive)
        .expect("mount");
    let tx_id = tx.tx_id.clone();
    let shield = tx
        .projected
        .manifest
        .values()
        .find(|mounted| mounted.anchor.selector().starts_with("policy:"))
        .expect("the policy of the table is part of the slice")
        .id
        .clone();

    let dropped = AnchorPatch {
        id: shield,
        replace: None,
        new_body: Some("DROP POLICY tenant_isolation ON billing.invoices;".to_owned()),
        delete: false,
        expected_hash: None,
    };
    let stopped = coord.stage(&tx_id, vec![dropped], vec![], false);
    assert_eq!(
        stopped.status,
        OutcomeStatus::PolicyViolation,
        "{stopped:?}"
    );

    let blocked = last(&coord, EventKind::PolicyBlocked);
    assert_eq!(blocked.agent_id.as_deref(), Some("agent-a"));
    assert_eq!(blocked.files, ["db/migrations/0001_init.sql"]);
}
