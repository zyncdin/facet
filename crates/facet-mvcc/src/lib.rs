//! Multiversion Concrete Syntax Tree (CST) forest, Cahill Serializable Snapshot
//! Isolation (SSI) coordinator, and live OS filesystem watcher for concurrent AI
//! coding agent swarms.

pub mod commit_bench;
pub mod coordinator;
pub mod ssi;
pub mod watcher;

pub use commit_bench::{run_commit_benchmark, CommitBenchConfig, CommitBenchReport};
pub use coordinator::{
    ActiveTransaction, CheckEvent, CheckKind, CheckOutcome, CommitBlock, CoordinatorEvent,
    EventKind, ExternalEditReport, MvccCoordinator, RebaseResult, SliceTokens, TxSnapshotInfo,
    UndoResult,
};
pub use ssi::{CommittedWriteSummary, RwEdge, SsiTable, WriteKind};
pub use watcher::{spawn_workspace_watcher, WorkspaceWatcherHandle};
