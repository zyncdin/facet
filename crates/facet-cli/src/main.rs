mod agent_rules;
mod command_resolve;
mod demo;
mod hook_augment;
mod install;
mod workspace_init;

use clap::{Parser, Subcommand};
use facet_core::{OutcomeStatus, SliceMode, StageResponse};
use facet_graph::query::{
    query_symbols, query_text, run_repo_benchmark, trace_call_chain, TraceDirection,
};
use facet_graph::{
    index_directory_cached, is_probable_intent_phrase, plan_slice, plan_slice_from_seeds,
    resolve_git_diff_anchors, resolve_intent_seeds, CacheStats, PolyglotGraph, SliceRequest,
};
use facet_lens::project_slice;
use facet_mcp::daemon::DaemonInfo;
use facet_mcp::{
    daemon_info_path, daemon_request, probe_daemon, run_daemon, run_stdio_proxy, serve_http,
    serve_stdio, stop_all_daemons, DaemonOptions, FacetMcpHandler, UiStarter,
};
use facet_mvcc::{
    run_commit_benchmark, spawn_workspace_watcher, CommitBenchConfig, MvccCoordinator, UndoResult,
};
use facet_policy::{AuditEntry, FacetConfig, PolicyEngine};
use facet_ui::{
    render_bench_markdown, render_standalone_bench_html, render_standalone_slice_html, serve_ui,
    serve_ui_on, serve_ui_watched, Viewers,
};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use workspace_init::{ensure_facet_toml, load_config_with_ref_roots, FacetTomlOutcome};

#[derive(Parser)]
#[command(
    name = "facet",
    version,
    about = "Bidirectional, writable codebase projections and AST-level Cahill SSI for AI coding agents"
)]
struct Cli {
    /// Repository root directory (defaults to current working directory).
    #[arg(long, global = true)]
    repo: Option<PathBuf>,

    /// Additional read-only reference root(s) mounted under `@ext/<alias>/...` (`ALIAS=PATH` or `PATH`, repeatable).
    #[arg(long = "ref-root", global = true)]
    ref_roots: Vec<String>,

    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Auto-detect workspace stack and write or update `facet.toml` (persists `--ref-root` flags; use `--force` to regenerate).
    Init {
        /// Overwrite an existing `facet.toml` with freshly auto-detected settings.
        #[arg(long)]
        force: bool,
    },
    /// One-command repo onboarding: auto-init `facet.toml`, ignore `.facet/`, wire MCP configs
    /// (Claude Code, Cursor, VS Code; plus `--global` Codex/Gemini/Antigravity), inject agent rules, and pre-warm the index.
    Install {
        /// Also wire global user-level harnesses (Codex CLI, Gemini CLI, Antigravity).
        #[arg(long)]
        global: bool,
        /// Override the `command` written into MCP configs (e.g. `facet` or an absolute binary path).
        #[arg(long)]
        command: Option<String>,
        /// Skip injecting marker-delimited agent rules into `AGENTS.md`, `CLAUDE.md`, and `.cursor/rules/facet.mdc`.
        #[arg(long)]
        no_rules: bool,
        /// Skip wiring fail-open Claude Code hooks into `.claude/settings.json`.
        #[arg(long)]
        no_hooks: bool,
        /// Skip adding `.facet/` to `.gitignore`.
        #[arg(long)]
        no_gitignore: bool,
        /// Skip index pre-warming and MCP smoke verification.
        #[arg(long)]
        no_warm: bool,
    },
    /// Cleanly remove Facet MCP entries, injected agent rules, and `.gitignore` block via lossless CST edits.
    Uninstall {
        /// Also remove entries from global user-level harnesses (Codex CLI, Gemini CLI, Antigravity).
        #[arg(long)]
        global: bool,
    },
    /// Compile and inspect a read-only Virtual Slice (route, symbol, natural-language `--intent`,
    /// `event:`, `job:`, `model:`, `graphql:`, `rpc:`, `openapi:`, `sql:`, `file:`, `--also`, or `--diff [ref]`).
    Slice {
        #[arg(default_value = "")]
        target: String,
        /// Natural-language task intent phrase (e.g. `"validate currency on tax IDs"`).
        #[arg(long)]
        intent: Option<String>,
        /// Maximum auto-selected seeds when using BM25 + graph-proximity intent slicing.
        #[arg(long, default_value_t = 3)]
        max_seeds: usize,
        /// Additional seed targets merged into the same vertical slice (repeatable).
        #[arg(long = "also")]
        also: Vec<String>,
        /// Slice all CST anchors modified in `git diff` (omit value for working tree, or pass e.g. `main` / `HEAD~1`).
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        diff: Option<String>,
        /// Traversal depth (defaults to `slicing.default_depth` from `facet.toml`, normally 2).
        #[arg(long)]
        depth: Option<usize>,
        /// Token budget (defaults to `slicing.default_token_budget`, normally 4000; capped at
        /// `slicing.max_token_budget`).
        #[arg(long)]
        budget: Option<usize>,
        #[arg(long)]
        callers: bool,
        #[arg(long)]
        html: Option<PathBuf>,
    },
    /// Run a fast local coupling, token-density, SNR, and hotspot scorecard on the repo,
    /// or run synthetic engine microbenchmarks (`facet bench commit`).
    #[command(args_conflicts_with_subcommands = true)]
    Bench {
        #[command(subcommand)]
        action: Option<BenchCommands>,
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Write a standalone interactive dark-mode HTML scorecard report.
        #[arg(long)]
        html: Option<PathBuf>,
        /// Print a copy-pasteable GitHub Markdown scorecard table.
        #[arg(long)]
        markdown: bool,
    },
    /// Search routes, symbols, and SQL tables or trace inbound/outbound call chains.
    Query {
        #[arg(default_value = "")]
        pattern: String,
        #[arg(long)]
        trace: Option<String>,
        #[arg(long, default_value = "both")]
        direction: String,
        #[arg(long, default_value_t = 2)]
        depth: usize,
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// 1-call surgical patch fast path (mounts, stages, checks contracts + SSI, commits atomically).
    Patch {
        target: String,
        #[arg(long)]
        old: Option<String>,
        #[arg(long)]
        new: Option<String>,
        /// Replace every occurrence of `--old` in the anchor, where one is otherwise required.
        #[arg(long, requires = "old")]
        all: bool,
        #[arg(long)]
        dry_run: bool,
        /// Compile the staged result (`cargo check` or `tsc`) and commit only if it passes.
        #[arg(long)]
        compiler_check: bool,
    },
    /// Selective inverse-CST rollback of a committed transaction (preserves later peer commits).
    Undo {
        tx_id: String,
        #[arg(long)]
        force: bool,
    },
    /// Inspect the hash-chained immutable audit ledger.
    Audit {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Start the MCP 2026-07-28 server (`--stdio` via shared per-repo daemon, `--standalone`, or `--http 127.0.0.1:7420`).
    Mcp {
        #[command(subcommand)]
        action: McpCommands,
    },
    /// Manage the shared per-repository Facet MCP daemon (`run`, `status`, `stop`).
    Daemon {
        #[command(subcommand)]
        action: DaemonCommands,
    },
    /// Launch the embedded live Slice Fold & Swarm SSI HUD on 127.0.0.1.
    Ui {
        #[arg(long, default_value_t = 7421)]
        port: u16,
    },
    /// Watch a swarm of agents work in a repository Facet brings along. Needs no setup:
    /// `facet demo` opens the city in the browser and tells the story as it happens.
    Demo {
        #[command(subcommand)]
        action: Option<DemoCommands>,
    },
    /// Verify CST parsers, external language verifiers, and policy integrity.
    Doctor,
    /// Fail-open PreToolUse / PostToolUse hook context augmenter (invoked by agent harnesses).
    #[command(hide = true)]
    HookAugment,
}

#[derive(Subcommand)]
enum BenchCommands {
    /// Measure in-memory MVCC commit latency on a synthetic TypeScript repository.
    Commit {
        /// Number of generated TypeScript modules.
        #[arg(long, default_value_t = 2000)]
        files: usize,
        /// Number of exported functions per file.
        #[arg(long, default_value_t = 100)]
        fns: usize,
        /// Number of sequential commits timed per scenario.
        #[arg(long, default_value_t = 50)]
        commits: usize,
        /// Number of concurrent pinned reader transactions held at HEAD during the second scenario.
        #[arg(long, default_value_t = 4)]
        pinned: usize,
    },
}

#[derive(Subcommand)]
enum McpCommands {
    Serve {
        #[arg(long)]
        stdio: bool,
        #[arg(long)]
        http: Option<String>,
        /// Run in-process over stdio instead of proxying to the shared per-repository daemon.
        #[arg(long)]
        standalone: bool,
    },
}

#[derive(Subcommand)]
enum DaemonCommands {
    /// Run the shared per-repository Facet MCP daemon in the foreground (auto-spawned by `facet mcp serve`).
    Run {
        /// Idle shutdown timeout in seconds (0 disables idle shutdown).
        #[arg(long, default_value_t = 1800)]
        idle_secs: u64,
        /// Optional bind address to also host the live HUD (e.g. `127.0.0.1:7421`).
        #[arg(long)]
        ui: Option<String>,
    },
    /// Inspect the running per-repository Facet daemon and active swarm transactions.
    Status,
    /// Gracefully shut down the running per-repository Facet daemon (or all daemons with `--all`).
    Stop {
        /// Stop every running Facet daemon recorded in the local registry and prune stale entries.
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum DemoCommands {
    /// Six agents in one repository: a slice across the layers, a refused edit of a security
    /// policy, two agents in one file, a stopped stale commit, a rebase and a selective undo.
    /// Without `--ui` the story is told at once in the terminal.
    Swarm {
        /// Show it in the city: the story waits until the page is open, then plays as it happens.
        #[arg(long)]
        ui: bool,
        /// The port of the city. If it is taken, the next free one is used.
        #[arg(long, default_value_t = 7421)]
        port: u16,
        /// With `--ui`: print the address instead of opening the browser.
        #[arg(long)]
        no_open: bool,
        /// With `--ui`: how long the pauses between the steps are, as a share of the usual.
        #[arg(long, default_value_t = 1.0, hide = true)]
        pace: f32,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let repo_root = cli
        .repo
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // A path that is not a directory is a mistake in the command, not a repository to create.
    if !repo_root.is_dir() {
        let problem = if repo_root.exists() {
            "is not a directory"
        } else {
            "does not exist"
        };
        eprintln!(
            "facet error: the repository path `{}` {problem}",
            repo_root.display()
        );
        std::process::exit(2);
    }

    let code = match run(cli.command, repo_root, cli.ref_roots, cli.json).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("facet error: {e}");
            1
        }
    };
    if code != 0 {
        std::process::exit(code);
    }
}

/// One line saying which compiler ran for a write and how it ended, from the response's
/// `compiler_check` report.
fn compiler_check_line(report: &serde_json::Value) -> Option<String> {
    let outcome = report.get("outcome")?.as_str()?;
    let compiler = report.get("compiler")?.as_str()?;
    let outcome = outcome.replace('_', " ");
    let mut line = if compiler == "none" {
        format!("compiler check: {outcome}")
    } else {
        format!("{compiler}: {outcome}")
    };
    let errors = report.get("errors").and_then(serde_json::Value::as_u64);
    if let Some(errors) = errors.filter(|n| *n > 0) {
        line.push_str(&format!(", {errors} error(s)"));
    }
    if let Some(ms) = report
        .get("duration_ms")
        .and_then(serde_json::Value::as_u64)
    {
        line.push_str(&format!(" in {:.1} s", ms as f64 / 1000.0));
    }
    if let Some(detail) = report.get("detail").and_then(serde_json::Value::as_str) {
        line.push_str(&format!(" ({detail})"));
    }
    Some(line)
}

/// Where a one-shot command sends its tool calls: the repository's running daemon, or a
/// handler opened in this process when no daemon is up.
enum ToolEndpoint {
    Daemon(DaemonInfo),
    Local(FacetMcpHandler),
}

impl ToolEndpoint {
    async fn open(repo_root: &Path, ref_roots: &[String]) -> Result<Self, String> {
        if let Some(info) = probe_daemon(repo_root).await {
            return Ok(Self::Daemon(info));
        }
        let cfg = load_config_with_ref_roots(repo_root, ref_roots)?;
        let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
        let coord = MvccCoordinator::open_repo(repo_root.to_path_buf(), policy)
            .map_err(|e| e.to_string())?;
        Ok(Self::Local(FacetMcpHandler::new(
            repo_root.to_path_buf(),
            Arc::new(Mutex::new(coord)),
        )))
    }

    /// Calls one MCP tool and returns its structured result. A tool error becomes `Err` with
    /// the tool's own message.
    async fn call(
        &self,
        tool: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let response = match self {
            Self::Daemon(info) => daemon_request(info, &request).await?,
            Self::Local(handler) => handler
                .handle_rpc(&request)
                .ok_or_else(|| format!("`{tool}` returned no response"))?,
        };
        if let Some(err) = response.get("error") {
            return Err(err
                .get("message")
                .and_then(|m| m.as_str())
                .map_or_else(|| err.to_string(), ToOwned::to_owned));
        }
        response
            .get("result")
            .and_then(|r| r.get("structuredContent"))
            .cloned()
            .ok_or_else(|| format!("invalid `{tool}` response: {response}"))
    }
}

async fn run(
    cmd: Commands,
    repo_root: PathBuf,
    ref_roots: Vec<String>,
    json_out: bool,
) -> Result<i32, String> {
    match cmd {
        Commands::Init { force } => {
            let path = repo_root.join("facet.toml");
            match ensure_facet_toml(&repo_root, &ref_roots, force)? {
                FacetTomlOutcome::Created { extra_roots } => {
                    if extra_roots.is_empty() {
                        println!("Created {}", path.display());
                    } else {
                        println!(
                            "Created {} (extra_roots: {})",
                            path.display(),
                            extra_roots.join(", ")
                        );
                    }
                }
                FacetTomlOutcome::Overwritten { extra_roots } => {
                    if extra_roots.is_empty() {
                        println!("Overwritten {}", path.display());
                    } else {
                        println!(
                            "Overwritten {} (extra_roots: {})",
                            path.display(),
                            extra_roots.join(", ")
                        );
                    }
                }
                FacetTomlOutcome::Merged { added } => {
                    println!("Merged {} (added: {})", path.display(), added.join(", "));
                }
                FacetTomlOutcome::Unchanged => {
                    println!(
                        "facet.toml already exists; use --force to regenerate (or pass --ref-root to add roots)"
                    );
                }
            }
            Ok(0)
        }
        Commands::Install {
            global,
            command,
            no_rules,
            no_hooks,
            no_gitignore,
            no_warm,
        } => {
            let resolved = command_resolve::resolve_mcp_command(command.as_deref());
            let opts = install::InstallOptions {
                global,
                command: resolved.command.clone(),
                rules: !no_rules,
                hooks: !no_hooks,
                gitignore: !no_gitignore,
                home: install::default_home_dir(),
                ref_roots: ref_roots.clone(),
            };
            let mut rep = install::install_harnesses(&repo_root, &opts)?;
            if let Some(warning) = resolved.warning {
                rep.warnings.push(warning);
            }
            if command_resolve::verify_spawn(&resolved.command) {
                rep.notes.push(format!(
                    "MCP command `{}` verified (`--version` OK)",
                    resolved.command
                ));
            } else {
                rep.warnings.push(format!(
                    "MCP command `{}` could not be spawned (`--version` failed); ensure it is installed or pass `--command <path>`",
                    resolved.command
                ));
            }

            let mut exit_code = 0;
            let mut warm_error: Option<String> = None;
            let warm = if no_warm {
                None
            } else {
                match install::prewarm_and_smoke_test(&repo_root, &ref_roots).await {
                    Ok(w) => Some(w),
                    Err(e) => {
                        exit_code = 1;
                        warm_error = Some(e);
                        None
                    }
                }
            };

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "updated": rep.updated,
                        "skipped": rep.skipped,
                        "warnings": rep.warnings,
                        "notes": rep.notes,
                        "command": resolved.command,
                        "warm": warm,
                    }))
                    .unwrap_or_default()
                );
                if let Some(err) = warm_error {
                    eprintln!("facet error: {err}");
                }
            } else {
                println!("Installed Facet MCP cleanly:");
                for item in &rep.updated {
                    println!("  + {item}");
                }
                for item in &rep.skipped {
                    println!("  - skipped: {item}");
                }
                for item in &rep.warnings {
                    println!("  ! warning: {item}");
                }
                for item in &rep.notes {
                    println!("  * {item}");
                }
                if let Some(w) = &warm {
                    println!(
                        "Index: {} files · {} symbols in {:.2}s · MCP server ready ({} tools)",
                        w.files,
                        w.symbols,
                        (w.elapsed_ms as f64) / 1000.0,
                        w.tools
                    );
                }
                if let Some(err) = warm_error {
                    eprintln!("facet error: pre-warm / MCP smoke check failed: {err}");
                } else {
                    println!(
                        "Next: reload your editor/agent so it picks up the facet MCP server (see README → Step 3)."
                    );
                }
            }
            Ok(exit_code)
        }
        Commands::Uninstall { global } => {
            let home = install::default_home_dir();
            let rep = install::uninstall_harnesses(&repo_root, global, home.as_deref())?;
            if json_out {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
            } else {
                println!(
                    "Removed Facet integrations from {} file(s):",
                    rep.updated.len()
                );
                for item in &rep.updated {
                    println!("  - {item}");
                }
                for note in &rep.notes {
                    println!("  * {note}");
                }
            }
            Ok(0)
        }
        Commands::Slice {
            target,
            intent,
            max_seeds,
            also,
            diff,
            depth,
            budget,
            callers,
            html,
        } => {
            let clean_intent = intent
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            if target.trim().is_empty()
                && also.is_empty()
                && diff.is_none()
                && clean_intent.is_none()
            {
                return Err(
                    "provide a slice target (route, symbol, --intent \"...\", event:<name>, job:<name>, model:<Name>, graphql:<Op>, rpc:<Svc.Method>, openapi:<METHOD /path>, sql:<table>, file:<path>) or `--diff [ref]`"
                        .to_owned(),
                );
            }
            let started = Instant::now();
            let (graph, policy, cache_stats) = load_graph(&repo_root, &ref_roots)?;
            let slicing = &policy.config().slicing;
            let depth = depth.unwrap_or(slicing.default_depth);
            let budget = budget
                .unwrap_or(slicing.default_token_budget)
                .min(slicing.max_token_budget);

            let mut target_parts: Vec<String> = Vec::new();
            if !target.trim().is_empty() {
                target_parts.push(target.trim().to_owned());
            }
            for extra in &also {
                if !extra.trim().is_empty() {
                    target_parts.push(extra.trim().to_owned());
                }
            }

            let mut intent_res = None;
            let (display_target, plan) = if let Some(diff_spec) = diff {
                let git_ref = if diff_spec.trim().is_empty() {
                    None
                } else {
                    Some(diff_spec.trim())
                };
                let diff_seeds = resolve_git_diff_anchors(&repo_root, &graph, git_ref)?;
                let mut seeds = diff_seeds.anchors;
                for extra in &target_parts {
                    for s in graph.resolve_target_seeds(extra) {
                        if !seeds.contains(&s) {
                            seeds.push(s);
                        }
                    }
                }
                let label = format!(
                    "diff:{} ({} files)",
                    diff_seeds.diff_label,
                    diff_seeds.changed_files.len()
                );
                let plan = plan_slice_from_seeds(
                    &graph,
                    &policy,
                    &SliceRequest {
                        target: label.clone(),
                        depth,
                        token_budget: budget,
                        include_callers: true,
                        include_tests: true,
                        agent_role: None,
                    },
                    seeds,
                );
                (label, plan)
            } else if let Some(iq) = clean_intent {
                let res = resolve_intent_seeds(&graph, &iq, max_seeds.clamp(1, 8));
                let mut seeds = res.seed_anchors();
                for extra in &target_parts {
                    for s in graph.resolve_target_seeds(extra) {
                        if !seeds.contains(&s) {
                            seeds.push(s);
                        }
                    }
                }
                let label = format!("intent:{iq}");
                let plan = plan_slice_from_seeds(
                    &graph,
                    &policy,
                    &SliceRequest {
                        target: label.clone(),
                        depth,
                        token_budget: budget,
                        include_callers: callers,
                        include_tests: true,
                        agent_role: None,
                    },
                    seeds,
                );
                intent_res = Some(res);
                (label, plan)
            } else if target_parts.len() == 1
                && is_probable_intent_phrase(&target_parts[0])
                && graph.resolve_target_seeds(&target_parts[0]).is_empty()
            {
                let iq = target_parts[0].clone();
                let res = resolve_intent_seeds(&graph, &iq, max_seeds.clamp(1, 8));
                let seeds = res.seed_anchors();
                let label = format!("intent:{iq}");
                let plan = plan_slice_from_seeds(
                    &graph,
                    &policy,
                    &SliceRequest {
                        target: label.clone(),
                        depth,
                        token_budget: budget,
                        include_callers: callers,
                        include_tests: true,
                        agent_role: None,
                    },
                    seeds,
                );
                intent_res = Some(res);
                (label, plan)
            } else {
                let combined = target_parts.join(", ");
                let plan = plan_slice(
                    &graph,
                    &policy,
                    &SliceRequest {
                        target: combined.clone(),
                        depth,
                        token_budget: budget,
                        include_callers: callers,
                        include_tests: true,
                        agent_role: None,
                    },
                );
                (combined, plan)
            };

            let target = display_target;
            let projected = project_slice(&graph, &plan, "preview", 1, SliceMode::Interactive);
            let rendered = projected.document.render();
            let elapsed = started.elapsed().as_millis();

            if let Some(html_path) = html {
                let page = render_standalone_slice_html(&target, &graph, &plan, &rendered);
                std::fs::write(&html_path, page).map_err(|e| e.to_string())?;
                eprintln!("Wrote interactive slice report to {}", html_path.display());
            }

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "elapsed_ms": elapsed,
                        "intent": intent_res,
                        "plan": plan,
                        "slice_document": rendered
                    }))
                    .unwrap_or_default()
                );
            } else {
                // What is compared with the whole files is the document that is sent.
                let sent = projected.document.header.tokens_used;
                let ratio = if sent > 0 {
                    plan.physical_tokens_total as f64 / sent as f64
                } else {
                    1.0
                };
                let cut_pct = if plan.physical_tokens_total > 0 {
                    (1.0 - (sent as f64 / plan.physical_tokens_total as f64)) * 100.0
                } else {
                    0.0
                };
                eprintln!(
                    "FACET SLICE  target={target:?}  compile={elapsed}ms  cache={:?} (reparsed={})\n  Physical footprint : {} files · {} lines · ~{} tokens\n  Projected slice    : {} anchors · ~{} tokens  ({:.1}% noise cut · {:.1}x denser)\n  SIREAD predicates  : {}",
                    cache_stats.kind,
                    cache_stats.reparsed_files,
                    plan.physical_files_touched,
                    plan.physical_lines_total,
                    plan.physical_tokens_total,
                    plan.entries.len(),
                    sent,
                    cut_pct.max(0.0),
                    ratio,
                    plan.predicates.len()
                );
                if let Some(ir) = &intent_res {
                    eprintln!("  Intent seeds (BM25 + graph proximity):");
                    for s in &ir.seeds {
                        eprintln!(
                            "    • {}  (score={:.2} = bm25:{:.2} + prox:{:.2}, terms=[{}])",
                            s.anchor,
                            s.total_score,
                            s.bm25_score,
                            s.graph_proximity_score,
                            s.matched_terms.join(", ")
                        );
                    }
                }
                eprintln!();
                print!("{rendered}");
            }
            Ok(0)
        }
        Commands::Bench {
            action:
                Some(BenchCommands::Commit {
                    files,
                    fns,
                    commits,
                    pinned,
                }),
            ..
        } => {
            let unpinned = run_commit_benchmark(&CommitBenchConfig {
                files,
                fns_per_file: fns,
                commits,
                pinned_readers: 0,
            })
            .map_err(|e| e.to_string())?;
            let with_pinned = run_commit_benchmark(&CommitBenchConfig {
                files,
                fns_per_file: fns,
                commits,
                pinned_readers: pinned,
            })
            .map_err(|e| e.to_string())?;
            let reports = [unpinned, with_pinned];
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&reports).unwrap_or_default()
                );
            } else {
                println!(
                    "FACET COMMIT BENCHMARK  ({} files · {} symbols · {} edges · in-memory engine, excludes disk fsync)\n",
                    reports[0].files, reports[0].symbols, reports[0].edges
                );
                println!(
                    "  {:<18} {:>8} {:>10} {:>10} {:>10} {:>10} {:>10}",
                    "Scenario", "Commits", "Index ms", "P50 ms", "P95 ms", "Mean ms", "Max ms"
                );
                println!("  ────────────────────────────────────────────────────────────────────────────────");
                for rep in &reports {
                    let label = format!("pinned_readers={}", rep.pinned_readers);
                    println!(
                        "  {:<18} {:>8} {:>10} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
                        label,
                        rep.commits,
                        rep.index_ms,
                        rep.p50_ms,
                        rep.p95_ms,
                        rep.mean_ms,
                        rep.max_ms
                    );
                }
            }
            Ok(0)
        }
        Commands::Bench {
            action: None,
            top,
            html,
            markdown,
        } => {
            let started = Instant::now();
            let (graph, policy, cache_stats) = load_graph(&repo_root, &ref_roots)?;
            let elapsed_s = started.elapsed().as_secs_f64();
            let report = run_repo_benchmark(&graph, &policy, top);
            let cache_label = format!("{:?}", cache_stats.kind);

            if let Some(html_path) = html {
                let page = render_standalone_bench_html(&report, elapsed_s, &cache_label);
                std::fs::write(&html_path, page).map_err(|e| e.to_string())?;
                eprintln!(
                    "Wrote interactive benchmark scorecard to {}",
                    html_path.display()
                );
            }

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else if markdown {
                print!(
                    "{}",
                    render_bench_markdown(&report, elapsed_s, &cache_label)
                );
            } else {
                println!(
                    "FACET BENCHMARK  repo={} ({} LOC · {} files · {} symbols · indexed in {:.2}s · cache={:?}, reparsed={})\n",
                    report.repo_name,
                    report.total_lines,
                    report.total_files,
                    report.total_symbols,
                    elapsed_s,
                    cache_stats.kind,
                    cache_stats.reparsed_files
                );
                println!(
                    "  Metric                          Raw Physical Files   Facet Slices    Delta"
                );
                println!("  ────────────────────────────────────────────────────────────────────────────");
                println!(
                    "  Avg coupled files / target      {:<20} {:<15} vertical fold",
                    format!("{:.1} files", report.avg_coupled_files),
                    "1 slice"
                );
                println!(
                    "  Avg context tokens / target     {:<20} {:<15} {:.1}x denser",
                    format!("{} tok", report.avg_physical_tokens),
                    format!("{} tok", report.avg_slice_tokens),
                    report.avg_compression_ratio
                );
                println!(
                    "  Folded SQL / Forced RLS         {} migrations -> {} tables, {} RLS policies\n",
                    report.sql_migrations, report.sql_tables, report.rls_policies
                );
                if !report.top_entrypoints.is_empty() {
                    println!("  Top Vertical Slices:");
                    for (idx, row) in report.top_entrypoints.iter().enumerate() {
                        let mut tags = Vec::new();
                        if row.has_sql {
                            tags.push("+SQL");
                        }
                        if row.has_rls {
                            tags.push("+RLS");
                        }
                        if row.has_i18n {
                            tags.push("+i18n");
                        }
                        if row.has_tests {
                            tags.push("+test");
                        }
                        println!(
                            "    {:>2}. {:<34} {:>2} files ({:>6} tok) -> {:>5} tok  [{:>4.1}x]  {}",
                            idx + 1,
                            truncate(&row.target, 34),
                            row.physical_files,
                            row.physical_tokens,
                            row.slice_tokens,
                            row.compression_ratio,
                            tags.join(" ")
                        );
                    }
                    println!();
                }
                if !report.swarm_hotspots.is_empty() {
                    let hs: Vec<String> = report
                        .swarm_hotspots
                        .iter()
                        .map(|(f, n)| format!("{f} ({n} symbols)"))
                        .collect();
                    println!("  Swarm Contention Hotspots: {}", hs.join(", "));
                }
            }
            Ok(0)
        }
        Commands::Query {
            pattern,
            trace,
            direction,
            depth,
            limit,
        } => {
            let (graph, _policy, _cache_stats) = load_graph(&repo_root, &ref_roots)?;
            let hits = query_symbols(&graph, &pattern, limit);
            let text_hits = query_text(&graph, &pattern, limit.saturating_sub(hits.len()));
            let trace_res = trace.as_deref().and_then(|t| {
                let dir = match direction.as_str() {
                    "inbound" => TraceDirection::Inbound,
                    "outbound" => TraceDirection::Outbound,
                    _ => TraceDirection::Both,
                };
                trace_call_chain(&graph, t, dir, depth)
            });

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "hits": hits,
                        "text_hits": text_hits,
                        "trace": trace_res
                    }))
                    .unwrap_or_default()
                );
            } else {
                for h in &hits {
                    println!(
                        "{:<54} {:?}  callers={:<3}  ~{} tok",
                        h.anchor, h.kind, h.caller_count, h.token_cost_full
                    );
                }
                for hit in &text_hits {
                    let anchor = hit.anchor.as_ref().map(ToString::to_string);
                    println!(
                        "{}:{}  {}  [{}]",
                        hit.file_path,
                        hit.line,
                        hit.text,
                        anchor.as_deref().unwrap_or("no anchor")
                    );
                }
                if let Some(tr) = trace_res {
                    println!("\nCall Chain Trace from {}:", tr.root);
                    for n in tr.nodes {
                        println!(
                            "  [d={} {:<8} {:<8}] {} (callers={})",
                            n.depth, n.direction, n.risk_label, n.anchor, n.caller_count
                        );
                    }
                }
            }
            Ok(0)
        }
        Commands::Patch {
            target,
            old,
            new,
            all,
            dry_run,
            compiler_check,
        } => {
            let mut arguments = serde_json::Map::new();
            arguments.insert("target".to_owned(), serde_json::Value::String(target));
            arguments.insert("auto_commit".to_owned(), serde_json::Value::Bool(!dry_run));
            arguments.insert(
                "compiler_check".to_owned(),
                serde_json::Value::Bool(compiler_check),
            );
            arguments.insert(
                "agent_id".to_owned(),
                serde_json::Value::String("cli-user".to_owned()),
            );
            match (old, new) {
                (Some(o), Some(n)) => {
                    arguments.insert(
                        "replace".to_owned(),
                        serde_json::json!([{ "old": o, "new": n, "all": all }]),
                    );
                }
                (None, Some(n)) => {
                    arguments.insert("new_body".to_owned(), serde_json::Value::String(n));
                }
                _ => return Err("provide `--new <text>` (and optional `--old <text>`)".to_owned()),
            }

            // With or without a daemon, the patch runs through the `facet_patch` tool, so both
            // paths choose the anchor and gate the commit the same way.
            let endpoint = ToolEndpoint::open(&repo_root, &ref_roots).await?;
            let structured = endpoint
                .call("facet_patch", serde_json::Value::Object(arguments))
                .await?;
            let resp: StageResponse = serde_json::from_value(structured.clone())
                .map_err(|e| format!("failed to decode patch response: {e}"))?;

            // A requested compiler check that could not run verified nothing, so the edit is
            // not committed on its strength.
            let compiler = structured.get("compiler_check");
            let unverified = compiler
                .and_then(|c| c.get("outcome"))
                .and_then(|o| o.as_str())
                == Some("unavailable");

            if dry_run || unverified {
                // Nothing is to be written: close the transaction this call opened.
                let _ = endpoint
                    .call("facet_abort", serde_json::json!({ "tx_id": resp.tx_id }))
                    .await;
            }

            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&structured).unwrap_or_default()
                );
            } else {
                if dry_run {
                    if let Some(diff) = structured.get("diff").and_then(|d| d.as_str()) {
                        print!("{diff}");
                    }
                }
                println!(
                    "status={:?} tx_id={} lsn={:?}",
                    resp.status, resp.tx_id, resp.commit_lsn
                );
                if let Some(m) = &resp.message {
                    println!("  {m}");
                }
                if let Some(line) = compiler.and_then(compiler_check_line) {
                    println!("  {line}");
                }
                for diagnostic in &resp.diagnostics {
                    println!(
                        "  {} {}: {}",
                        diagnostic.anchor, diagnostic.code, diagnostic.message
                    );
                }
                if unverified && !dry_run {
                    println!("  The compiler check could not run, so nothing was committed.");
                }
            }
            if unverified {
                return Ok(OutcomeStatus::VerifyFailed.exit_code());
            }
            Ok(resp.status.exit_code())
        }
        Commands::Undo { tx_id, force } => {
            if let Some(info) = probe_daemon(&repo_root).await {
                let rpc_resp = daemon_request(
                    &info,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "facet_undo",
                            "arguments": { "tx_id": tx_id, "force": force }
                        }
                    }),
                )
                .await?;
                if let Some(err) = rpc_resp.get("error") {
                    return Err(format!("daemon undo error: {err}"));
                }
                let structured = rpc_resp
                    .get("result")
                    .and_then(|r| r.get("structuredContent"))
                    .cloned()
                    .ok_or_else(|| format!("invalid daemon undo response: {rpc_resp}"))?;
                if structured.get("status").and_then(|v| v.as_str()) == Some("UNDONE") {
                    let res: UndoResult = serde_json::from_value(structured)
                        .map_err(|e| format!("failed to decode daemon undo response: {e}"))?;
                    if json_out {
                        println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
                    } else {
                        println!(
                            "Undid `{}` at lsn={} (reverted {:?}, removed {:?})",
                            res.undone_tx_id,
                            res.new_lsn,
                            res.reverted_files,
                            res.removed_synthesized_files
                        );
                    }
                    return Ok(0);
                }
                let msg = structured
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("undo conflict");
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&structured).unwrap_or_default()
                    );
                } else {
                    eprintln!("undo failed: {msg}");
                }
                return Ok(OutcomeStatus::UndoConflict.exit_code());
            }
            let cfg = FacetConfig::load_or_detect(&repo_root)?;
            let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
            let mut coord =
                MvccCoordinator::open_repo(repo_root, policy).map_err(|e| e.to_string())?;
            match coord.undo(&tx_id, force) {
                Ok(res) => {
                    if json_out {
                        println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
                    } else {
                        println!(
                            "Undid `{}` at lsn={} (reverted {:?}, removed {:?})",
                            res.undone_tx_id,
                            res.new_lsn,
                            res.reverted_files,
                            res.removed_synthesized_files
                        );
                    }
                    Ok(0)
                }
                Err(e) => {
                    eprintln!("undo failed: {e}");
                    Ok(OutcomeStatus::UndoConflict.exit_code())
                }
            }
        }
        Commands::Audit { limit } => {
            if let Some(info) = probe_daemon(&repo_root).await {
                let rpc_resp = daemon_request(
                    &info,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": "facet_audit",
                            "arguments": { "limit": limit }
                        }
                    }),
                )
                .await?;
                if let Some(err) = rpc_resp.get("error") {
                    return Err(format!("daemon audit error: {err}"));
                }
                let structured = rpc_resp
                    .get("result")
                    .and_then(|r| r.get("structuredContent"))
                    .cloned()
                    .ok_or_else(|| format!("invalid daemon audit response: {rpc_resp}"))?;
                let chain_valid = structured
                    .get("chain_valid")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let total = structured
                    .get("total")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let entries: Vec<AuditEntry> = structured
                    .get("entries")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| format!("failed to decode daemon audit entries: {e}"))?
                    .unwrap_or_default();
                if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&entries).unwrap_or_default()
                    );
                } else {
                    println!("Audit Ledger ({total} total, chain_valid={chain_valid}):");
                    for e in &entries {
                        println!(
                            "  #{} {:?} tx={} agent={} lsn={:?} hash={}",
                            e.seq, e.event, e.tx_id, e.agent_id, e.commit_lsn, e.entry_hash
                        );
                    }
                }
                return Ok(0);
            }
            let cfg = FacetConfig::load_or_detect(&repo_root)?;
            let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
            let coord = MvccCoordinator::open_repo(repo_root, policy).map_err(|e| e.to_string())?;
            let entries: Vec<_> = coord
                .audit_ledger()
                .entries()
                .iter()
                .rev()
                .take(limit)
                .collect();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&entries).unwrap_or_default()
                );
            } else {
                println!(
                    "Audit Ledger ({} total, chain_valid={}):",
                    coord.audit_ledger().entries().len(),
                    coord.audit_ledger().verify_chain()
                );
                for e in entries {
                    println!(
                        "  #{} {:?} tx={} agent={} lsn={:?} hash={}",
                        e.seq, e.event, e.tx_id, e.agent_id, e.commit_lsn, e.entry_hash
                    );
                }
            }
            Ok(0)
        }
        Commands::Mcp { action } => match action {
            McpCommands::Serve {
                stdio,
                http,
                standalone,
            } => {
                if let Some(addr) = http {
                    let cfg = load_config_with_ref_roots(&repo_root, &ref_roots)?;
                    let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
                    let coord = Arc::new(Mutex::new(
                        MvccCoordinator::open_repo(repo_root.clone(), policy)
                            .map_err(|e| e.to_string())?,
                    ));
                    let _watcher = spawn_workspace_watcher(repo_root.clone(), coord.clone()).ok();
                    let handler = FacetMcpHandler::new(repo_root, coord);
                    eprintln!(
                        "Facet MCP 2026-07-28 Streamable HTTP listening on http://{addr}/mcp (live OS watcher active)"
                    );
                    serve_http(&addr, handler).await?;
                } else if standalone {
                    let _ = stdio;
                    let cfg = load_config_with_ref_roots(&repo_root, &ref_roots)?;
                    let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
                    let coord = Arc::new(Mutex::new(
                        MvccCoordinator::open_repo(repo_root.clone(), policy)
                            .map_err(|e| e.to_string())?,
                    ));
                    let _watcher = spawn_workspace_watcher(repo_root.clone(), coord.clone()).ok();
                    let handler = FacetMcpHandler::new(repo_root, coord);
                    serve_stdio(handler).await?;
                } else {
                    let _ = stdio;
                    let root_for_spawn = repo_root.clone();
                    let refs_for_spawn = ref_roots.clone();
                    // The binary under the name it has now. A daemon started later is the one
                    // installed under that name by then, whatever became of this file.
                    let exe_for_spawn = std::env::current_exe()
                        .map_err(|e| format!("failed to locate facet binary: {e}"))?;
                    run_stdio_proxy(
                        &repo_root,
                        move || {
                            spawn_detached_daemon(&exe_for_spawn, &root_for_spawn, &refs_for_spawn)
                        },
                        Duration::from_secs(180),
                    )
                    .await?;
                }
                Ok(0)
            }
        },
        Commands::Daemon { action } => match action {
            DaemonCommands::Run { idle_secs, ui } => {
                let cfg = load_config_with_ref_roots(&repo_root, &ref_roots)?;
                let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
                let coord = Arc::new(Mutex::new(
                    MvccCoordinator::open_repo(repo_root.clone(), policy)
                        .map_err(|e| e.to_string())?,
                ));
                let _watcher = spawn_workspace_watcher(repo_root.clone(), coord.clone()).ok();
                if let Some(addr) = ui.clone() {
                    let ui_coord = Arc::clone(&coord);
                    tokio::spawn(async move {
                        if let Err(e) = serve_ui(&addr, ui_coord).await {
                            eprintln!("Facet UI error: {e}");
                        }
                    });
                }
                let handler = FacetMcpHandler::new(repo_root.clone(), Arc::clone(&coord))
                    .with_ui(ui.clone(), hud_starter(&coord));
                let opts = DaemonOptions {
                    idle_timeout: (idle_secs > 0).then(|| Duration::from_secs(idle_secs)),
                    ui_addr: ui,
                };
                run_daemon(repo_root, handler, opts).await?;
                Ok(0)
            }
            DaemonCommands::Status => {
                if let Some(info) = probe_daemon(&repo_root).await {
                    let status_resp = daemon_request(
                        &info,
                        &serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "tools/call",
                            "params": { "name": "facet_status", "arguments": {} }
                        }),
                    )
                    .await
                    .ok();
                    let structured = status_resp
                        .as_ref()
                        .and_then(|r| r.get("result"))
                        .and_then(|r| r.get("structuredContent"))
                        .cloned();
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "running": true,
                                "daemon": info,
                                "status": structured,
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Facet daemon running (pid={}, port={}, version={})",
                            info.pid, info.port, info.version
                        );
                        if let Some(ui) = &info.ui_addr {
                            println!("  HUD          : http://{ui}");
                        }
                        if let Some(st) = &structured {
                            let lsn = st.get("current_lsn").and_then(|v| v.as_u64()).unwrap_or(0);
                            let files = st
                                .get("indexed_files")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let symbols = st
                                .get("indexed_symbols")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            let active_count = st
                                .get("active_transactions")
                                .and_then(|v| v.as_array())
                                .map_or(0, Vec::len);
                            println!(
                                "  Index        : {files} files · {symbols} symbols (lsn={lsn})"
                            );
                            println!("  Active txs   : {active_count}");
                        }
                    }
                } else if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "running": false }))
                            .unwrap_or_default()
                    );
                } else {
                    println!("No daemon running for {}", repo_root.display());
                }
                Ok(0)
            }
            DaemonCommands::Stop { all } => {
                if all {
                    let (stopped, stale_removed) = stop_all_daemons().await;
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "stopped": stopped,
                                "stale_removed": stale_removed
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Stopped {stopped} daemon(s); removed {stale_removed} stale registry entr(ies)."
                        );
                    }
                    return Ok(0);
                }
                if let Some(info) = probe_daemon(&repo_root).await {
                    let _ = daemon_request(
                        &info,
                        &serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "method": "facet/shutdown",
                            "params": {}
                        }),
                    )
                    .await;
                    let info_path = daemon_info_path(&repo_root);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while info_path.exists() && Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    if json_out {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "stopped": !info_path.exists(),
                                "pid": info.pid
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!("Stopped Facet daemon (pid={}).", info.pid);
                    }
                } else if json_out {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({ "stopped": false }))
                            .unwrap_or_default()
                    );
                } else {
                    println!("No daemon running.");
                }
                Ok(0)
            }
        },
        Commands::Ui { port } => {
            if let Some(info) = probe_daemon(&repo_root).await {
                if let Some(ui_addr) = info.ui_addr {
                    println!(
                        "Facet Live HUD already running at http://{ui_addr} (daemon pid={})",
                        info.pid
                    );
                } else {
                    // The daemon that runs is asked to serve the HUD: stopping it to start
                    // another would drop every session connected to it.
                    let ask = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "facet/ui",
                        "params": { "port": port }
                    });
                    let answer = daemon_request(&info, &ask).await?;
                    let Some(addr) = answer["result"]["ui_addr"].as_str() else {
                        let why = answer["error"]["message"].as_str();
                        return Err(format!(
                            "the running daemon (pid={}) did not start the HUD: {}. If it is an older version, run `facet daemon stop`, then `facet ui`.",
                            info.pid,
                            why.unwrap_or("it gave no reason")
                        ));
                    };
                    println!(
                        "Facet Live HUD running at http://{addr} (daemon pid={})",
                        info.pid
                    );
                }
                return Ok(0);
            }
            let cfg = load_config_with_ref_roots(&repo_root, &ref_roots)?;
            let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
            let coord = Arc::new(Mutex::new(
                MvccCoordinator::open_repo(repo_root.clone(), policy).map_err(|e| e.to_string())?,
            ));
            let _watcher = spawn_workspace_watcher(repo_root.clone(), coord.clone()).ok();
            let addr = format!("127.0.0.1:{port}");
            println!("Facet Live HUD listening on http://{addr} (shared daemon + live OS watcher active)");
            let ui_coord = Arc::clone(&coord);
            let ui_addr = addr.clone();
            tokio::spawn(async move {
                if let Err(e) = serve_ui(&ui_addr, ui_coord).await {
                    eprintln!("Facet UI error: {e}");
                }
            });
            let handler = FacetMcpHandler::new(repo_root.clone(), Arc::clone(&coord))
                .with_ui(Some(addr.clone()), hud_starter(&coord));
            run_daemon(
                repo_root,
                handler,
                DaemonOptions {
                    idle_timeout: None,
                    ui_addr: Some(addr),
                },
            )
            .await?;
            Ok(0)
        }
        Commands::Demo { action } => {
            // `facet demo` alone is the demo as it is meant to be seen.
            let DemoCommands::Swarm {
                ui,
                port,
                no_open,
                pace,
            } = action.unwrap_or(DemoCommands::Swarm {
                ui: true,
                port: 7421,
                no_open: false,
                pace: 1.0,
            });
            if !ui {
                demo::run_swarm_demo()?;
                return Ok(0);
            }
            watch_swarm_demo(port, no_open, pace).await?;
            Ok(0)
        }
        Commands::Doctor => {
            let cfg = load_config_with_ref_roots(&repo_root, &ref_roots)?;
            let policy = PolicyEngine::new(cfg.clone()).map_err(|e| e.to_string())?;
            println!("Facet Doctor — repo: {}", repo_root.display());
            println!("  [OK] Core CST backends: oxc_parser (TS/JS + Drizzle + procedural sections), syn (Rust), tree-sitter LangSpec (Python + sections, Go, Java, C#, C, C++, Ruby, PHP, Kotlin, Swift, Bash, HCL, HTML, CSS, Prisma, GraphQL, Protobuf, YAML/OpenAPI), sqlparser (PG DDL/RLS), jsonc-parser (i18n/OpenAPI/3D scene entities), toml_edit");
            println!(
                "  [OK] Policy rules compiled: forbidden={}, readonly_policy={}, additive_only={}, extra_roots={}",
                cfg.policy.forbidden.len(),
                cfg.policy.readonly_policy.len(),
                cfg.policy.additive_only.len(),
                cfg.workspace.extra_roots.len()
            );
            for ext in &cfg.workspace.extra_roots {
                println!(
                    "       • @ext/{} -> {} ({})",
                    ext.alias,
                    ext.path,
                    if ext.readonly {
                        "readonly:boundary"
                    } else {
                        "writable"
                    }
                );
            }
            println!(
                "  [OK] SQL migrations dir: {}",
                cfg.linkers.sql.migrations_dir
            );
            println!(
                "  [OK] Primary i18n file : {}",
                cfg.linkers.i18n.primary_locale
            );
            if let Some(facet_bin) = command_resolve::find_on_path(
                "facet",
                std::env::var_os("PATH"),
                std::env::var_os("PATHEXT"),
            ) {
                println!("  [OK] facet on PATH: {}", facet_bin.display());
            } else {
                println!(
                    "  [--] facet not on PATH (MCP hosts need an absolute path or PATH entry; run facet install)"
                );
            }
            if let Some(info) = probe_daemon(&repo_root).await {
                println!(
                    "  [OK] daemon running (pid={}, port={})",
                    info.pid, info.port
                );
            } else {
                println!("  [--] no daemon running (starts automatically on first MCP connection)");
            }
            for (label, bin) in [
                ("TypeScript (`tsc`)", "tsc"),
                ("Bun test runner (`bun`)", "bun"),
                ("Python Pyrefly (`pyrefly`)", "pyrefly"),
                ("Python ty (`ty`)", "ty"),
                ("Rust Analyzer (`rust-analyzer`)", "rust-analyzer"),
                ("Go LSP (`gopls`)", "gopls"),
            ] {
                let found = Command::new(bin).arg("--version").output().is_ok();
                println!("  [{}] {}", if found { "OK" } else { "--" }, label);
            }
            let _ = policy;
            Ok(0)
        }
        Commands::HookAugment => {
            hook_augment::run().await;
            Ok(0)
        }
    }
}

/// Stops this process's own standard streams from being handed to the processes it starts.
///
/// Windows gives a child every inheritable handle of its parent, not only the three the child
/// is told to use. A daemon started from the stdio server would therefore hold the MCP
/// client's pipes for as long as it lives, and the client would never see its connection
/// close after the stdio server has gone.
#[cfg(windows)]
fn keep_standard_streams_out_of_children() {
    use std::os::windows::io::AsRawHandle;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 0x1;

    let streams = [
        std::io::stdin().as_raw_handle(),
        std::io::stdout().as_raw_handle(),
        std::io::stderr().as_raw_handle(),
    ];
    for handle in streams {
        // SAFETY: each handle is one of this process's own standard streams, valid for as
        // long as the process runs. The call clears the handle's inherit flag and touches
        // no memory; on a stream that is not there it fails and changes nothing.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Shows the swarm demo in the city: serves the demo's repository, waits for a page to follow
/// it, tells the story at the pace of somebody watching, and then keeps the agents at work
/// until the command is stopped.
async fn watch_swarm_demo(port: u16, no_open: bool, pace: f32) -> Result<(), String> {
    let coord = Arc::new(Mutex::new(demo::demo_repository()?));
    // The port asked for, or the next free one: a HUD may well be running on it already.
    let mut listener = None;
    for candidate in port..=port.saturating_add(20) {
        if let Ok(bound) = tokio::net::TcpListener::bind(("127.0.0.1", candidate)).await {
            listener = Some(bound);
            break;
        }
    }
    let listener =
        listener.ok_or_else(|| format!("no free port for the city from {port} upwards"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("the city has no address: {e}"))?;
    let url = format!("http://{addr}/");
    let viewers = Viewers::default();
    let hud = tokio::spawn(serve_ui_watched(
        listener,
        Arc::clone(&coord),
        viewers.clone(),
        Some("shop (demo)".to_owned()),
    ));

    if no_open || !open_in_browser(&url) {
        println!("Open {url} to watch the demo.\n");
    } else {
        println!("The city is open at {url}\n");
    }
    // The story is for somebody watching: it waits for a page, though not for ever.
    let waiting = Instant::now();
    while viewers.seen() == 0 && waiting.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if viewers.seen() > 0 {
        // Long enough for the city to have risen in front of them.
        tokio::time::sleep(Duration::from_secs_f32(3.8 * pace)).await;
    }

    // The story sleeps between its steps, so it is told on a thread of its own.
    let (ended, mut failed) = tokio::sync::mpsc::channel::<String>(1);
    std::thread::spawn(move || {
        let pause = |seconds: f32| std::thread::sleep(Duration::from_secs_f32(seconds * pace));
        let told = demo::play_swarm_demo(&coord, &pause).and_then(|()| {
            println!("\nThe agents keep working. Press Ctrl+C to stop.");
            let mut round = 0;
            loop {
                demo::keep_busy(&coord, &pause, round)?;
                round += 1;
            }
        });
        if let Err::<(), String>(problem) = told {
            let _ = ended.blocking_send(problem);
        }
    });

    tokio::select! {
        served = hud => match served {
            Ok(outcome) => outcome,
            Err(e) => Err(format!("the city stopped: {e}")),
        },
        Some(problem) = failed.recv() => Err(problem),
    }
}

/// Opens `url` in the person's browser. `false` when no way to do that was found.
fn open_in_browser(url: &str) -> bool {
    let mut opener = if cfg!(target_os = "windows") {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    } else if cfg!(target_os = "macos") {
        let mut command = Command::new("open");
        command.arg(url);
        command
    } else {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };
    opener
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// What lets a daemon start the HUD when `facet ui` asks it to. The port is bound at once,
/// so that one already in use is reported to whoever asked; the HUD is served from then on.
fn hud_starter(coord: &Arc<Mutex<MvccCoordinator>>) -> UiStarter {
    let coord = Arc::clone(coord);
    let runtime = tokio::runtime::Handle::current();
    Arc::new(move |port| {
        let addr = format!("127.0.0.1:{port}");
        let listener = std::net::TcpListener::bind(&addr)
            .map_err(|e| format!("failed to bind HUD `{addr}`: {e}"))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("failed to prepare HUD `{addr}`: {e}"))?;
        let coord = Arc::clone(&coord);
        runtime.spawn(async move {
            let served = match tokio::net::TcpListener::from_std(listener) {
                Ok(listener) => serve_ui_on(listener, coord).await,
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = served {
                eprintln!("Facet UI error: {e}");
            }
        });
        Ok(addr)
    })
}

fn spawn_detached_daemon(exe: &Path, repo_root: &Path, ref_roots: &[String]) -> Result<(), String> {
    let facet_dir = repo_root.join(".facet");
    std::fs::create_dir_all(&facet_dir)
        .map_err(|e| format!("failed to create .facet directory: {e}"))?;
    let log_path = facet_dir.join("daemon.log");
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| format!("failed to open {}: {e}", log_path.display()))?;

    let mut cmd = Command::new(exe);
    cmd.arg("--repo").arg(repo_root);
    for spec in ref_roots {
        cmd.arg("--ref-root").arg(spec);
    }
    cmd.args(["daemon", "run"]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_file));

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000);
        keep_standard_streams_out_of_children();
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn()
        .map_err(|e| format!("failed to spawn Facet daemon: {e}"))?;
    Ok(())
}

fn load_graph(
    repo_root: &Path,
    ref_roots: &[String],
) -> Result<(PolyglotGraph, PolicyEngine, CacheStats), String> {
    let cfg = load_config_with_ref_roots(repo_root, ref_roots)?;
    let policy = PolicyEngine::new(cfg).map_err(|e| e.to_string())?;
    let (graph, stats) =
        index_directory_cached(repo_root, &policy, false).map_err(|e| e.to_string())?;
    Ok((graph, policy, stats))
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_owned()
    } else {
        format!("{}...", &s[..max.saturating_sub(3)])
    }
}
