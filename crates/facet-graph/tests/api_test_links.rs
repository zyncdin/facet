//! Tests that exercise a route over HTTP are linked to that route's handler in every language
//! with a tree-sitter grammar, so slices show them and `facet_test` can run them.

use facet_graph::{plan_slice, EdgeKind, PolyglotGraph, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn graph(files: &[(&str, &str)]) -> (PolyglotGraph, PolicyEngine) {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
        .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    (graph, policy)
}

fn edge_kinds(graph: &PolyglotGraph, from_sel: &str, to_sel: &str) -> Vec<EdgeKind> {
    graph
        .forward
        .iter()
        .filter(|(from, _)| from.selector() == from_sel)
        .flat_map(|(_, edges)| edges.iter())
        .filter(|e| e.to.selector() == to_sel)
        .map(|e| e.kind)
        .collect()
}

const PY_ROUTES: &str = r#"from fastapi import APIRouter

router = APIRouter()


@router.get("/v1/invoices/{invoice_id}")
def get_invoice(invoice_id: str):
    return {"id": invoice_id}


@router.post("/v1/invoices")
def create_invoice(payload: dict):
    return payload
"#;

const PY_TESTS: &str = r#"def test_get_invoice(client):
    response = client.get("/v1/invoices/123")
    assert response.status_code == 200


def test_create_invoice(client):
    response = client.post("/v1/invoices", json={"amount": 1})
    assert response.status_code == 200
"#;

#[test]
fn a_python_api_test_is_linked_to_the_route_it_calls() {
    let (graph, _) = graph(&[
        ("app/routes.py", PY_ROUTES),
        ("tests/test_invoices.py", PY_TESTS),
    ]);

    assert_eq!(
        edge_kinds(&graph, "test_create_invoice", "create_invoice"),
        vec![EdgeKind::TestsSubject]
    );
    // A concrete id in the test matches the route's path parameter.
    assert_eq!(
        edge_kinds(&graph, "test_get_invoice", "get_invoice"),
        vec![EdgeKind::TestsSubject]
    );
    // And never the sibling route with a different method.
    assert!(edge_kinds(&graph, "test_get_invoice", "create_invoice").is_empty());
}

#[test]
fn slicing_a_python_route_brings_in_its_api_test() {
    let (graph, policy) = graph(&[
        ("app/routes.py", PY_ROUTES),
        ("tests/test_invoices.py", PY_TESTS),
    ]);

    let plan = plan_slice(
        &graph,
        &policy,
        &SliceRequest {
            target: "get_invoice".to_owned(),
            depth: 1,
            token_budget: 4000,
            include_callers: false,
            include_tests: true,
            agent_role: None,
        },
    );

    let selectors: Vec<&str> = plan.entries.iter().map(|e| e.anchor.selector()).collect();
    assert!(selectors.contains(&"test_get_invoice"), "{selectors:?}");
}

#[test]
fn a_go_httptest_request_is_linked_to_the_route_it_calls() {
    let (graph, _) = graph(&[
        (
            "api/routes.go",
            r#"package api

func RegisterRoutes(r *gin.Engine) {
	r.GET("/v1/ledger/:id", GetLedger)
}

func GetLedger(c *gin.Context) {
	c.JSON(200, nil)
}
"#,
        ),
        (
            "api/routes_test.go",
            r#"package api

import (
	"net/http/httptest"
	"testing"
)

func TestGetLedger(t *testing.T) {
	req := httptest.NewRequest("GET", "/v1/ledger/42", nil)
	_ = req
}
"#,
        ),
    ]);

    assert_eq!(
        edge_kinds(&graph, "TestGetLedger", "GetLedger"),
        vec![EdgeKind::TestsSubject]
    );
}

#[test]
fn a_go_client_call_is_linked_to_the_route_instead_of_registering_one() {
    let (graph, _) = graph(&[
        (
            "api/routes.go",
            r#"package api

func RegisterRoutes(r *gin.Engine) {
	r.GET("/v1/ledger/:id", GetLedger)
}

func GetLedger(c *gin.Context) {
	c.JSON(200, nil)
}
"#,
        ),
        (
            "api/client_test.go",
            r#"package api

import "testing"

func TestGetLedgerOverHTTP(t *testing.T) {
	resp, err := client.Get("/v1/ledger/42")
	_, _ = resp, err
}
"#,
        ),
    ]);

    assert_eq!(
        edge_kinds(&graph, "TestGetLedgerOverHTTP", "GetLedger"),
        vec![EdgeKind::TestsSubject]
    );
}

#[test]
fn a_java_mockmvc_test_is_linked_to_the_route_it_calls() {
    let (graph, _) = graph(&[
        (
            "src/main/java/billing/RefundController.java",
            r#"package billing;

@RestController
public class RefundController {
    @GetMapping("/v1/refunds/{id}")
    public Refund getRefund(@PathVariable String id) {
        return null;
    }
}
"#,
        ),
        (
            "src/test/java/billing/RefundControllerTest.java",
            r#"package billing;

public class RefundControllerTest {
    @Test
    public void returnsRefund() throws Exception {
        mockMvc.perform(get("/v1/refunds/7")).andExpect(status().isOk());
    }
}
"#,
        ),
    ]);

    assert_eq!(
        edge_kinds(
            &graph,
            "RefundControllerTest.returnsRefund",
            "RefundController.getRefund"
        ),
        vec![EdgeKind::TestsSubject]
    );
}

#[test]
fn ordinary_method_calls_with_path_like_strings_are_not_api_calls() {
    let (graph, _) = graph(&[
        ("app/routes.py", PY_ROUTES),
        (
            "app/cache.py",
            r#"def warm(cache, registry):
    cache.get("/v1/invoices/123")
    registry.post("/v1/invoices")
"#,
        ),
    ]);

    assert!(edge_kinds(&graph, "warm", "get_invoice").is_empty());
    assert!(edge_kinds(&graph, "warm", "create_invoice").is_empty());
}
