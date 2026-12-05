//! Pre-commit incremental verification, Demand-Driven Contract Expansion (static AST +
//! real compiler-backed `tsc` / `cargo check`), and ephemeral shadow-workspace scoped test
//! execution (`facet_test`).

pub mod compiler;
pub mod context;
pub mod expand;
mod shadow;
pub mod test_runner;

pub use compiler::{
    attribute_diagnostics_to_anchors, parse_cargo_json_all, parse_cargo_json_diagnostics,
    parse_tsc_diagnostics, run_shadow_compiler_check, run_shadow_compiler_check_with_options,
    CompilerCheckOutcome, CompilerCheckResult, CompilerCheckSummary, RawCompilerDiag,
};
pub use context::TxVerifyContext;
pub use expand::{analyze_contract_expansion, ExpansionAnalysis};
pub use test_runner::run_scoped_tests;
