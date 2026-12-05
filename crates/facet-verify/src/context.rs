use facet_graph::PolyglotGraph;
use facet_mvcc::{ActiveTransaction, MvccCoordinator};
use facet_policy::PolicyEngine;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Owned snapshot of transaction and repository state captured under the coordinator lock so
/// slow external verification (`tsc`, `cargo check`, `bun test`, `pytest`) can run lock-free.
#[derive(Debug, Clone)]
pub struct TxVerifyContext {
    pub head_graph: Arc<PolyglotGraph>,
    pub policy: PolicyEngine,
    pub tx: ActiveTransaction,
    /// Raised by the caller to stop the verification: the compiler or test runner it is
    /// waiting for is killed and the check reports that it did not run.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl TxVerifyContext {
    /// Captures a lock-free verification snapshot for `tx_id` from `coord`.
    #[must_use]
    pub fn capture(coord: &MvccCoordinator, tx_id: &str) -> Option<Self> {
        let tx = coord.get_transaction(tx_id)?.clone();
        Some(Self {
            head_graph: coord.head_graph_arc(),
            policy: coord.policy().clone(),
            tx,
            cancel: None,
        })
    }
}
