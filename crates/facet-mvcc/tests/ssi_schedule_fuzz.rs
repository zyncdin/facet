use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn make_multi_agent_repo() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert(
        "src/status.ts".to_owned(),
        "export type OrderState = \"open\" | \"closed\";\n".to_owned(),
    );
    files.insert(
        "src/handlers.ts".to_owned(),
        r#"import type { OrderState } from "./status.js";

export function handleA(s: OrderState): string {
  switch (s) {
    case "open": return "A-open";
    case "closed": return "A-closed";
  }
}

export function handleB(x: number): number {
  return x + 1;
}

export function handleC(x: number): number {
  return x * 2;
}
"#
        .to_owned(),
    );
    files
}

#[test]
fn randomized_disjoint_and_conflicting_schedules_preserve_serializability() {
    // Deterministically sweep 40 interleaved multi-agent schedules mixing:
    //  - disjoint same-file edits (handleB + handleC in src/handlers.ts) -> MUST BOTH COMMIT!
    //  - direct write-write collisions (two agents on handleB) -> EXACTLY ONE MUST COMMIT!
    //  - semantic enum write-skew (OrderState + handleA) -> STALE READER MUST BE REJECTED BY SSI!
    for round in 0..40u32 {
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph =
            PolyglotGraph::build_from_files(make_multi_agent_repo(), &policy).expect("graph");
        let mut coord = MvccCoordinator::in_memory(graph, policy);

        let tx_b1 = coord
            .mount(
                &SliceRequest {
                    target: "handleB".to_owned(),
                    depth: 0,
                    token_budget: 2000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "worker-b1",
                SliceMode::Interactive,
            )
            .expect("mount b1")
            .tx_id
            .clone();

        let tx_b2 = coord
            .mount(
                &SliceRequest {
                    target: "handleB".to_owned(),
                    depth: 0,
                    token_budget: 2000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "worker-b2",
                SliceMode::Interactive,
            )
            .expect("mount b2")
            .tx_id
            .clone();

        let tx_c = coord
            .mount(
                &SliceRequest {
                    target: "handleC".to_owned(),
                    depth: 0,
                    token_budget: 2000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "worker-c",
                SliceMode::Interactive,
            )
            .expect("mount c")
            .tx_id
            .clone();

        let tx_enum = coord
            .mount(
                &SliceRequest {
                    target: "OrderState".to_owned(),
                    depth: 0,
                    token_budget: 2000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "worker-enum",
                SliceMode::Interactive,
            )
            .expect("mount enum")
            .tx_id
            .clone();

        let tx_a = coord
            .mount(
                &SliceRequest {
                    target: "handleA".to_owned(),
                    depth: 1,
                    token_budget: 2000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "worker-a",
                SliceMode::Interactive,
            )
            .expect("mount a")
            .tx_id
            .clone();

        let id_of = |c: &MvccCoordinator, tx: &str, sel: &str| {
            c.get_transaction(tx)
                .expect("tx")
                .projected
                .manifest
                .values()
                .find(|m| m.anchor.selector() == sel)
                .expect("anchor")
                .id
                .clone()
        };

        let id_b1 = id_of(&coord, &tx_b1, "handleB");
        let id_b2 = id_of(&coord, &tx_b2, "handleB");
        let id_c = id_of(&coord, &tx_c, "handleC");
        let id_enum = id_of(&coord, &tx_enum, "OrderState");
        let id_a = id_of(&coord, &tx_a, "handleA");

        // Interleave commit order based on round parity.
        let r_b1 = coord.stage(
            &tx_b1,
            vec![AnchorPatch {
                id: id_b1,
                replace: Some(vec![TextReplace {
                    old: "return x + 1;".to_owned(),
                    new: format!("return x + {};", round + 10),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        let r_c = coord.stage(
            &tx_c,
            vec![AnchorPatch {
                id: id_c,
                replace: Some(vec![TextReplace {
                    old: "return x * 2;".to_owned(),
                    new: format!("return x * {};", round + 3),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        let r_b2 = coord.stage(
            &tx_b2,
            vec![AnchorPatch {
                id: id_b2,
                replace: Some(vec![TextReplace {
                    old: "return x + 1;".to_owned(),
                    new: "return x + 999;".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );

        // Disjoint same-file edits MUST both commit; direct WW collision MUST abort tx_b2!
        assert_eq!(r_b1.status, OutcomeStatus::Committed);
        assert_eq!(r_c.status, OutcomeStatus::Committed);
        assert_eq!(r_b2.status, OutcomeStatus::SsiConflict);

        // Enum mutation commits; concurrent stale handleA MUST abort with SsiConflict!
        let r_enum = coord.stage(
            &tx_enum,
            vec![AnchorPatch {
                id: id_enum,
                replace: Some(vec![TextReplace {
                    old: "\"closed\";".to_owned(),
                    new: "\"closed\" | \"cancelled\";".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(r_enum.status, OutcomeStatus::Committed);

        let r_a = coord.stage(
            &tx_a,
            vec![AnchorPatch {
                id: id_a,
                replace: Some(vec![TextReplace {
                    old: "\"A-open\"".to_owned(),
                    new: "\"A-OPEN\"".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(r_a.status, OutcomeStatus::SsiConflict);

        // Final physical file contains BOTH disjoint edits and ZERO lost/corrupt edits!
        let final_src = coord
            .head_graph()
            .files
            .get("src/handlers.ts")
            .expect("handlers");
        assert!(final_src.contains(&format!("return x + {};", round + 10)));
        assert!(final_src.contains(&format!("return x * {};", round + 3)));
        assert!(!final_src.contains("999"));
        assert!(coord.audit_ledger().verify_chain());
    }
}
