use facet_core::{
    AnchorPatch, AnchorUri, FileOp, NewBlockSpec, OutcomeStatus, SliceMode, SliceReason,
    StageResponse, TestFailureItem, TestRunResponse, TestRunStatus, TextReplace,
};
use facet_graph::query::{query_symbols, query_text, trace_call_chain, TraceDirection};
use facet_graph::{
    file_outlines, is_probable_intent_phrase, resolve_git_diff_anchors, resolve_intent_seeds,
    SliceRequest,
};
use facet_mvcc::{CheckKind, CheckOutcome, EventKind, MvccCoordinator};
use facet_verify::{
    analyze_contract_expansion, run_scoped_tests, run_shadow_compiler_check_with_options,
    CompilerCheckOutcome, TxVerifyContext,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinSet;

use crate::schemas::tool_definitions;
use crate::session::SessionCtx;
use crate::tasks::{TaskStore, REQUEST_CANCELLED, TASKS_EXTENSION};

/// `[slicing]` settings applied when a mount request leaves depth or budget unspecified.
#[derive(Debug, Clone, Copy)]
struct SliceDefaults {
    default_depth: usize,
    default_token_budget: usize,
    max_token_budget: usize,
}

/// Verification and commit options for one stage call.
#[derive(Debug, Clone, Copy)]
struct StageGates {
    /// Discard everything staged earlier in the transaction before applying this call.
    reset: bool,
    verify: bool,
    compiler_check: bool,
    deny_warnings: bool,
    run_tests: bool,
    auto_commit: bool,
}

/// Marks `tx_id` as blocked from committing because the output staged at `stage_generation`
/// failed the gate described by `resp`.
///
/// Returns `false` when the transaction is gone or was staged again in the meantime.
fn record_gate_failure(
    coord: &mut MvccCoordinator,
    tx_id: &str,
    stage_generation: u64,
    resp: &StageResponse,
) -> bool {
    let reason = match (&resp.message, &resp.test_summary) {
        (Some(message), _) => message.clone(),
        (None, Some(tests)) => format!("{} scoped test(s) failed", tests.failed),
        (None, None) => "verification failed".to_owned(),
    };
    coord.block_commit(tx_id, stage_generation, resp.status, reason)
}

/// Adds the callers reported under `EXPANSION_REQUIRED` to the transaction, so the anchor ids
/// in the response can be patched in the next call. The response is updated to the ids the
/// transaction actually assigned.
fn adopt_expanded_anchors(coord: &mut MvccCoordinator, tx_id: &str, resp: &mut StageResponse) {
    let anchors: Vec<AnchorUri> = resp
        .auto_expanded_anchors
        .iter()
        .map(|expanded| expanded.anchor.clone())
        .collect();
    if anchors.is_empty() {
        return;
    }
    let Ok(tx) = coord.expand(tx_id, &anchors) else {
        return;
    };
    for expanded in &mut resp.auto_expanded_anchors {
        let Some(meta) = tx
            .projected
            .manifest
            .values()
            .find(|m| m.anchor == expanded.anchor)
        else {
            continue;
        };
        if meta.id != expanded.id {
            for tag in ["@id", "@end"] {
                expanded.slice_block = expanded.slice_block.replace(
                    &format!("{tag}({})", expanded.id),
                    &format!("{tag}({})", meta.id),
                );
            }
            expanded.id = meta.id.clone();
        }
        expanded.diagnostic.anchor_id = Some(meta.id.clone());
        expanded.access_mode = meta.access_mode;
        expanded.hash = meta.hash.clone();
        for diagnostic in &mut resp.diagnostics {
            if diagnostic.anchor == expanded.anchor {
                diagnostic.anchor_id = Some(meta.id.clone());
            }
        }
    }
}

/// Serializes a stage response, adding the `compiler_check` report when a check was requested.
fn stage_json(resp: &StageResponse, compiler_check: Option<Value>) -> Result<Value, (i32, String)> {
    let mut value = serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()))?;
    if let (Some(report), Some(obj)) = (compiler_check, value.as_object_mut()) {
        obj.insert("compiler_check".to_owned(), report);
    }
    Ok(value)
}

/// How many anchors outside the slice a mount response names per file.
const MAX_OUTLINE_SIBLINGS: usize = 12;

/// Most anchors a mount lists of those that did not fit its budget. They come closest first
/// and the rest are counted: the whole list has run to several times the slice it came with.
const MAX_OMITTED_LISTED: usize = 12;

/// Largest diff preview returned inline with a response.
const MAX_INLINE_DIFF_BYTES: usize = 8 * 1024;

/// Caps a diff preview, pointing at the resource that holds the rest.
fn truncate_diff(diff: &str, tx_id: &str) -> String {
    if diff.len() <= MAX_INLINE_DIFF_BYTES {
        return diff.to_owned();
    }
    let mut cut = MAX_INLINE_DIFF_BYTES;
    while !diff.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n... diff truncated; read facet://tx/{tx_id}/diff for the rest",
        &diff[..cut]
    )
}

/// How a run of tests ended, as an event says it. A run that was stopped has no verdict.
fn tests_outcome(run: &TestRunResponse, stopped: bool) -> CheckOutcome {
    if stopped {
        CheckOutcome::NotRun
    } else if run.failed > 0 {
        CheckOutcome::Failed
    } else if run.status == TestRunStatus::TestPassed {
        CheckOutcome::Passed
    } else {
        CheckOutcome::NotRun
    }
}

/// Says, in one or two sentences, what the caller should do after a write-path response.
fn next_step_for(structured: &Value) -> Option<String> {
    // `facet_rebase` responses carry no `status`.
    if structured.get("updated_slice_document").is_some() {
        let dropped = structured.get("dropped_staged_edits").is_some();
        let preserved = structured
            .get("preserved_staged_patches")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return Some(if dropped {
            "Your staged edits no longer apply to the new snapshot and were discarded. Read updated_slice_document and stage them again with facet_stage.".to_owned()
        } else if preserved > 0 {
            "Your staged edits were replayed on the new snapshot. Check updated_slice_document for changed boundaries, then call facet_commit.".to_owned()
        } else {
            "The slice now shows HEAD. Stage edits against updated_slice_document with facet_stage."
                .to_owned()
        });
    }

    let closed = structured.get("transaction_closed") == Some(&Value::Bool(true));
    let compiled = structured
        .pointer("/compiler_check/outcome")
        .and_then(Value::as_str);
    let mut step = match structured.get("status").and_then(Value::as_str)? {
        "READY_TO_COMMIT" if compiled == Some("unavailable") => "The compiler check could not run (see compiler_check.detail), so nothing was committed. Fix that and call facet_stage with this tx_id and compiler_check: true to try again, or call facet_commit to commit without the check.".to_owned(),
        "READY_TO_COMMIT" => "Call facet_commit with this tx_id to write the files. To change more first, call facet_stage again: each call adds to what is already staged.".to_owned(),
        "COMMITTED" => {
            let wrote_files = structured
                .get("physical_files_impacted")
                .and_then(Value::as_array)
                .is_some_and(|files| !files.is_empty());
            if wrote_files {
                "Done: the files are written. facet_undo with this tx_id reverts exactly this commit.".to_owned()
            } else {
                "Nothing was staged, so nothing was written.".to_owned()
            }
        }
        "EXPANSION_REQUIRED" => {
            let ids: Vec<&str> = structured
                .get("auto_expanded_anchors")
                .and_then(Value::as_array)
                .map(|anchors| {
                    anchors
                        .iter()
                        .filter_map(|a| a.get("id").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            format!(
                "Your edit breaks callers outside the slice. They were added to this transaction as {}: stage fixes for them with facet_stage (your earlier edit stays staged), then call facet_commit. To drop your edit instead, call facet_stage with reset: true.",
                ids.join(", ")
            )
        }
        "BLAST_RADIUS_EXCEEDED" => "Too many callers break to fix in one slice. Make the change backward compatible (optional parameter or overload) and stage it with reset: true, or stage with verify: false if every caller is handled elsewhere.".to_owned(),
        "VERIFY_FAILED" => "Fix the errors listed in diagnostics and stage the fix: facet_stage for an anchor, or facet_edit with this tx_id for a file you changed with file_ops. What you staged so far is kept.".to_owned(),
        "TEST_FAILED" => "Fix the failures listed in test_summary and call facet_stage again; what you staged so far is kept.".to_owned(),
        "SSI_CONFLICT" => "A concurrent commit changed code this transaction read or wrote. Call facet_rebase with this tx_id, review the refreshed slice, then commit again.".to_owned(),
        "POLICY_VIOLATION" if closed => "That anchor or path is not writable for your role, so nothing was changed and the transaction was closed. Do not retry the same edit.".to_owned(),
        "POLICY_VIOLATION" => "That anchor or path is not writable for your role. Nothing from this call was staged; do not retry the same edit.".to_owned(),
        "ANCHOR_CORRUPTED" if closed => "The edit could not be applied (see message), so nothing was changed and the transaction was closed. Correct the edit and call facet_patch again.".to_owned(),
        "ANCHOR_CORRUPTED" => "The edit could not be applied (see message). Nothing from this call was staged and earlier staged edits are unchanged. Correct the patch and call facet_stage again.".to_owned(),
        "UNDO_CONFLICT" => "A later commit changed the same code. Inspect the current code, or call facet_undo with force: true to revert anyway.".to_owned(),
        _ => return None,
    };
    if compiled == Some("failed") {
        step.push_str(" Pass compiler_check: true on that call to compile the fix.");
    }
    Some(step)
}

/// Lets a patch name its anchor by full URI (`ts:src/a.ts#charge`) or by selector (`charge`)
/// instead of the slice-local id, rewriting it to that id.
fn resolve_patch_ids(
    coord: &MvccCoordinator,
    tx_id: &str,
    patches: &mut [AnchorPatch],
) -> Result<(), (i32, String)> {
    let Some(tx) = coord.get_transaction(tx_id) else {
        return Ok(());
    };
    let manifest = &tx.projected.manifest;
    for patch in patches {
        if manifest.contains_key(&patch.id) {
            continue;
        }
        if let Some(meta) = manifest.values().find(|m| m.anchor.to_string() == patch.id) {
            patch.id = meta.id.clone();
            continue;
        }
        let by_selector: Vec<_> = manifest
            .values()
            .filter(|m| m.anchor.selector() == patch.id)
            .collect();
        match by_selector.as_slice() {
            // Unknown names are reported by the stage itself.
            [] => {}
            [only] => patch.id = only.id.clone(),
            several => {
                let names: Vec<String> = several
                    .iter()
                    .map(|m| format!("{} = {}", m.id, m.anchor))
                    .collect();
                return Err((
                    -32602,
                    format!(
                        "`{}` names {} anchors in this slice ({}); use the anchor id or the full anchor URI",
                        patch.id,
                        several.len(),
                        names.join(", ")
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Picks the anchor a one-call `facet_patch` should edit from the writable anchors its
/// target resolved to. With several candidates, the one whose body contains the text to
/// replace is chosen; if that does not single one out, the candidates are listed.
fn choose_patch_anchor(
    target: &str,
    candidates: &[(String, String, String)],
    replace: Option<&[TextReplace]>,
) -> Result<String, String> {
    match candidates {
        [] => Err(format!("no writable anchor matched `{target}`")),
        [(id, _, _)] => Ok(id.clone()),
        several => {
            let needle = replace.and_then(|r| r.first()).map(|r| r.old.as_str());
            let containing: Vec<&(String, String, String)> = several
                .iter()
                .filter(|(_, _, body)| needle.is_some_and(|old| body.contains(old)))
                .collect();
            if let [(id, _, _)] = containing.as_slice() {
                return Ok(id.clone());
            }
            let names: Vec<&str> = several
                .iter()
                .map(|(_, anchor, _)| anchor.as_str())
                .collect();
            Err(format!(
                "`{target}` matches {} writable anchors ({}); pass the exact anchor as `target`, for example `{}`",
                several.len(),
                names.join(", "),
                names[0]
            ))
        }
    }
}

/// One edit of a `facet_patch` call: the anchor its target names, and what to write there.
struct PatchEdit {
    target: String,
    replace: Option<Vec<TextReplace>>,
    new_body: Option<String>,
}

/// The edits a `facet_patch` call asks for: its `edits` list, or else the one edit that its
/// `target`, `replace` and `new_body` describe.
fn patch_edits(args: &Value) -> Result<Vec<PatchEdit>, (i32, String)> {
    let one = |value: &Value| -> Result<PatchEdit, (i32, String)> {
        let target = value
            .get("target")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `target`".to_owned()))?
            .to_owned();
        let replace = value
            .get("replace")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|e| (-32602, format!("invalid replace: {e}")))?;
        let new_body = value
            .get("new_body")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        Ok(PatchEdit {
            target,
            replace,
            new_body,
        })
    };
    match args.get("edits") {
        None | Some(Value::Null) => Ok(vec![one(args)?]),
        Some(Value::Array(list)) if !list.is_empty() => {
            if args.get("target").is_some() {
                return Err((
                    -32602,
                    "pass either `target` or `edits`, not both".to_owned(),
                ));
            }
            list.iter().map(one).collect()
        }
        Some(_) => Err((
            -32602,
            "`edits` must be a non-empty list of { target, replace | new_body }".to_owned(),
        )),
    }
}

/// The protocol revisions that open with the `initialize` handshake and that this server
/// speaks, newest first.
pub(crate) const HANDSHAKE_REVISIONS: [&str; 4] =
    ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The stateless protocol revisions this server speaks: no handshake, every request names its
/// revision in `_meta`, and `server/discover` lists these.
pub(crate) const STATELESS_REVISIONS: [&str; 1] = ["2026-07-28"];

pub(crate) const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub(crate) const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// What the model is told about this server when a client connects.
const INSTRUCTIONS: &str = "Facet serves this repository as compact slices of code instead of whole files. \
Find things with facet_query, and read with facet_mount (a symbol, route, `file:` path, `intent` phrase or `diff_ref`): \
the response says what else each file holds and what was left out, and facet_expand pulls more in. \
Edit one thing with facet_patch, several with facet_stage then facet_commit (its `new_blocks` adds a symbol next to one in the slice), and whole files with facet_edit; \
pass `compiler_check: true` to compile the result before anything is written. \
Every write response carries `next_step`: do what it says.";

/// Whether the request comes from a client that declared, on this request, that it handles
/// a task in place of a result.
fn declares_tasks(meta: Option<&Value>) -> bool {
    meta.and_then(|meta| meta.get(META_CLIENT_CAPABILITIES))
        .and_then(|capabilities| capabilities.get("extensions"))
        .is_some_and(|extensions| extensions.get(TASKS_EXTENSION).is_some())
}

/// Whether a `tools/call` may run a compiler or a test runner, and so take long.
fn may_run_long(params: &Value) -> bool {
    let asks_for = |gate: &str| {
        params
            .get("arguments")
            .and_then(|arguments| arguments.get(gate))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    match params.get("name").and_then(Value::as_str) {
        Some("facet_test") => true,
        Some("facet_stage" | "facet_patch" | "facet_edit") => {
            asks_for("compiler_check") || asks_for("run_tests")
        }
        _ => false,
    }
}

fn task_id_of(params: &Value) -> Option<&str> {
    params.get("taskId").and_then(Value::as_str)
}

fn unknown_task() -> (i32, String) {
    (-32602, "Failed to retrieve task: Task not found".to_owned())
}

/// What a tool call ends with when its task was cancelled before it could finish.
fn cancelled_call() -> (i32, String) {
    (REQUEST_CANCELLED, "the call was cancelled".to_owned())
}

fn server_info() -> Value {
    json!({ "name": "facet", "version": env!("CARGO_PKG_VERSION") })
}

/// Checks the `_meta` every request of a stateless revision must carry. The error is the
/// JSON-RPC error object to answer with: malformed when a required field is missing, and for a
/// revision this server does not speak, the list of the ones it does.
fn check_request_metadata(meta: Option<&Value>) -> Result<(), Value> {
    let missing = |field: &str| {
        json!({
            "code": -32602,
            "message": format!("the request is missing the required `_meta` field `{field}`")
        })
    };
    let Some(requested) = meta
        .and_then(|meta| meta.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str)
    else {
        return Err(missing(META_PROTOCOL_VERSION));
    };
    if !STATELESS_REVISIONS.contains(&requested) {
        let supported: Vec<&str> = STATELESS_REVISIONS
            .iter()
            .chain(&HANDSHAKE_REVISIONS)
            .copied()
            .collect();
        return Err(json!({
            "code": -32022,
            "message": "Unsupported protocol version",
            "data": { "supported": supported, "requested": requested }
        }));
    }
    if meta
        .and_then(|meta| meta.get(META_CLIENT_CAPABILITIES))
        .is_none()
    {
        return Err(missing(META_CLIENT_CAPABILITIES));
    }
    Ok(())
}

/// Adds what a stateless revision requires on a result: that it is complete, who served it,
/// and for the cacheable ones how long it stays fresh and whom it may be shared with.
fn finish_stateless_result(method: &str, result: &mut Value) {
    let Some(fields) = result.as_object_mut() else {
        return;
    };
    fields
        .entry("resultType")
        .or_insert_with(|| json!("complete"));
    let meta = fields.entry("_meta").or_insert_with(|| json!({}));
    if let Some(meta) = meta.as_object_mut() {
        meta.entry(META_SERVER_INFO).or_insert_with(server_info);
    }
    // The tool catalog is the same for every caller and fixed while the process runs. A
    // resource is one transaction's state: it can change at any moment and is its owner's.
    let freshness = match method {
        "server/discover" => Some((3_600_000, "public")),
        "tools/list" => Some((300_000, "public")),
        "resources/list" | "resources/read" => Some((0, "private")),
        _ => None,
    };
    if let Some((ttl_ms, scope)) = freshness {
        fields.insert("ttlMs".to_owned(), json!(ttl_ms));
        fields.insert("cacheScope".to_owned(), json!(scope));
    }
}

/// How a request was refused before any handler ran. The stateless revisions tell this apart
/// from what a handler refuses: over HTTP it is the status of the response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The request is not one the server can take: its `_meta` is incomplete, or it names a
    /// revision the server does not speak or needs a capability the client did not declare.
    BadRequest,
    /// The server has no such method.
    UnknownMethod,
}

/// The answer to one JSON-RPC request.
pub(crate) struct Reply {
    /// The message to send back.
    pub body: Value,
    /// Set where a request of a stateless revision was refused before any handler ran.
    pub refusal: Option<Refusal>,
}

/// Starts the HUD on a port of this machine and returns the address it listens on. The
/// process that runs the server provides it: this crate knows nothing of the HUD.
pub type UiStarter = Arc<dyn Fn(u16) -> Result<String, String> + Send + Sync>;

/// Shared stateful handler backing the stdio, daemon TCP and Streamable HTTP transports.
#[derive(Clone)]
pub struct FacetMcpHandler {
    pub repo_root: PathBuf,
    pub coord: Arc<Mutex<MvccCoordinator>>,
    default_session: Arc<SessionCtx>,
    /// The tool calls that were handed back to their clients as tasks.
    tasks: Arc<TaskStore>,
    /// Set only on the copy of the handler that runs one tool call as a task: the flag the
    /// client raises by cancelling that task.
    cancel: Option<Arc<AtomicBool>>,
    /// Whether the transport can send a client a notification outside the answer to a
    /// request; see [`Self::without_push`].
    pushes: bool,
    /// How to start the HUD in this process when a client asks for it, if the process can.
    ui_starter: Option<UiStarter>,
    /// Where the HUD of this process listens, once it does. Every copy shares it.
    ui_addr: Arc<Mutex<Option<String>>>,
}

impl FacetMcpHandler {
    #[must_use]
    pub fn new(repo_root: PathBuf, coord: Arc<Mutex<MvccCoordinator>>) -> Self {
        Self {
            repo_root,
            coord,
            default_session: Arc::new(SessionCtx::new()),
            tasks: Arc::new(TaskStore::default()),
            cancel: None,
            pushes: true,
            ui_starter: None,
            ui_addr: Arc::new(Mutex::new(None)),
        }
    }

    /// Lets this handler start the HUD when a client asks for it (`facet/ui`). `running` is
    /// where the HUD already listens, when the process started it on its own.
    #[must_use]
    pub fn with_ui(mut self, running: Option<String>, starter: UiStarter) -> Self {
        self.ui_addr = Arc::new(Mutex::new(running));
        self.ui_starter = Some(starter);
        self
    }

    /// Starts the HUD in this process, or says where it already listens. Whoever wants to
    /// look at a repository that agents are working in asks the daemon they are connected
    /// to, instead of stopping it to start another.
    fn start_ui(&self, params: &Value) -> Result<Value, (i32, String)> {
        let mut listening = self
            .ui_addr
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        if let Some(addr) = listening.as_ref() {
            return Ok(json!({ "ui_addr": addr, "started": false }));
        }
        let Some(start) = &self.ui_starter else {
            return Err((-32601, "this server cannot start the HUD".to_owned()));
        };
        let port = params
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or(7421);
        let addr = start(port).map_err(|e| (-32603, e))?;
        *listening = Some(addr.clone());
        Ok(json!({ "ui_addr": addr, "started": true }))
    }

    /// Processes a single JSON-RPC 2.0 MCP request using the handler's default session.
    pub fn handle_rpc(&self, req: &Value) -> Option<Value> {
        self.handle_rpc_in_session(req, &self.default_session)
    }

    /// Processes a single JSON-RPC 2.0 MCP request bound to a specific client [`SessionCtx`].
    pub fn handle_rpc_in_session(&self, req: &Value, session: &Arc<SessionCtx>) -> Option<Value> {
        self.reply_in_session(req, session).map(|reply| reply.body)
    }

    /// Answers what one line or one POST carried: a message, or the batch of them that revision
    /// 2025-03-26 allowed. `None` when nothing in it asks for an answer.
    pub fn handle_message_in_session(
        &self,
        sent: &Value,
        session: &Arc<SessionCtx>,
    ) -> Option<Value> {
        let Value::Array(batch) = sent else {
            return self.handle_rpc_in_session(sent, session);
        };
        if batch.is_empty() {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32600, "message": "a batch without a message is not a request" }
            }));
        }
        let answers: Vec<Value> = batch
            .iter()
            .filter_map(|message| self.handle_rpc_in_session(message, session))
            .collect();
        (!answers.is_empty()).then_some(Value::Array(answers))
    }

    /// The session of a caller that has none of its own.
    pub(crate) fn default_session(&self) -> Arc<SessionCtx> {
        Arc::clone(&self.default_session)
    }

    /// A copy of the handler for one request, which stops what it runs once `flag` is raised.
    pub(crate) fn cancelled_by(&self, flag: Arc<AtomicBool>) -> Self {
        Self {
            cancel: Some(flag),
            ..self.clone()
        }
    }

    /// A copy of the handler for a transport that can send a client nothing but the answer to a
    /// request. A client of a revision with a handshake is not offered `resources/subscribe`
    /// there: the notifications of a subscription would have no way to reach it.
    pub(crate) fn without_push(&self) -> Self {
        Self {
            pushes: false,
            ..self.clone()
        }
    }

    /// Answers one JSON-RPC message in `session`, and says how it was refused where that happened
    /// before any handler ran. `None` for a message that is not answered.
    pub(crate) fn reply_in_session(&self, req: &Value, session: &Arc<SessionCtx>) -> Option<Reply> {
        // A message without an id is a notification, whatever method it names: it is never
        // answered, and nothing a client can notify this server of is acted on here.
        let resp_id = req.get("id").cloned()?;
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // A request that names its protocol revision is served statelessly, the way revision
        // 2026-07-28 defines, and `server/discover` exists only there. Any other request
        // belongs to a connection that opened with `initialize`.
        let meta = params.get("_meta");
        let stateless = method == "server/discover"
            || meta.is_some_and(|meta| meta.get(META_PROTOCOL_VERSION).is_some());
        let refused = |error: Value| {
            Some(Reply {
                body: json!({ "jsonrpc": "2.0", "id": resp_id, "error": error }),
                refusal: Some(Refusal::BadRequest),
            })
        };
        if stateless {
            if let Err(error) = check_request_metadata(meta) {
                return refused(error);
            }
        }
        let client_info = if stateless {
            meta.and_then(|meta| meta.get(META_CLIENT_INFO))
        } else {
            params.get("clientInfo")
        };
        if let Some(client_name) = client_info
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str)
        {
            session.set_client_name(client_name);
        }

        // The task methods belong to a client that declared the tasks extension on the request.
        if stateless && method.starts_with("tasks/") && !declares_tasks(meta) {
            return refused(json!({
                "code": -32021,
                "message": format!("`{method}` needs a client that declares the tasks extension"),
                "data": {
                    "requiredCapabilities": { "extensions": { TASKS_EXTENSION: {} } }
                }
            }));
        }

        let mut unknown_method = false;
        let result = match method {
            // The stateless revisions have neither this handshake nor `ping`.
            "initialize" if !stateless => {
                // The handshake of the revisions up to 2025-11-25. The client names the
                // revision it wants; it is answered in that one when the server speaks it,
                // and in the newest of them otherwise.
                let protocol_version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|version| HANDSHAKE_REVISIONS.contains(version))
                    .unwrap_or(HANDSHAKE_REVISIONS[0]);
                Ok(json!({
                    "protocolVersion": protocol_version,
                    "serverInfo": server_info(),
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "resources": { "listChanged": false, "subscribe": self.pushes }
                    },
                    "instructions": INSTRUCTIONS
                }))
            }
            "server/discover" => Ok(json!({
                "supportedVersions": STATELESS_REVISIONS,
                "capabilities": {
                    "tools": {},
                    "resources": { "subscribe": true },
                    "extensions": { TASKS_EXTENSION: {} }
                },
                "instructions": INSTRUCTIONS
            })),
            "subscriptions/listen" if stateless => {
                // The request stays open for as long as the connection does. It is
                // acknowledged by a notification, and every later notification of the
                // subscription carries the request's id.
                let uris: Vec<String> = params
                    .get("notifications")
                    .and_then(|n| n.get("resourceSubscriptions"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                session.subscribe(&resp_id, uris.clone());
                return Some(Reply {
                    body: json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/subscriptions/acknowledged",
                        "params": {
                            "_meta": { META_SUBSCRIPTION_ID: resp_id },
                            "notifications": { "resourceSubscriptions": uris }
                        }
                    }),
                    refusal: None,
                });
            }
            "ping" if !stateless => Ok(json!({})),
            "facet/hookContext" => self.hook_context(&params),
            "facet/ui" => self.start_ui(&params),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" if stateless && declares_tasks(meta) && may_run_long(&params) => {
                self.call_tool_as_task(&params, session)
            }
            "tools/call" => self.dispatch_tool(&params, session),
            "tasks/get" if stateless => task_id_of(&params)
                .and_then(|task_id| self.tasks.report(task_id))
                .ok_or_else(unknown_task),
            // No call of this server ever waits for input, so there is nothing to apply.
            "tasks/update" if stateless => task_id_of(&params)
                .filter(|task_id| self.tasks.exists(task_id))
                .map(|_| json!({}))
                .ok_or_else(unknown_task),
            "tasks/cancel" if stateless => task_id_of(&params)
                .filter(|task_id| self.tasks.cancel(task_id))
                .map(|_| json!({}))
                .ok_or_else(unknown_task),
            "resources/list" => self.list_resources(),
            "resources/read" => self.read_resource(&params),
            // How the revisions with a handshake subscribe: one resource a request, known by its
            // URI alone.
            "resources/subscribe" | "resources/unsubscribe" if !stateless && self.pushes => {
                match params.get("uri").and_then(Value::as_str) {
                    Some(uri) if method == "resources/subscribe" => {
                        session.subscribe(&json!(uri), [uri.to_owned()]);
                        Ok(json!({}))
                    }
                    Some(uri) => {
                        session.unsubscribe(uri);
                        Ok(json!({}))
                    }
                    None => Err((-32602, "missing `uri`".to_owned())),
                }
            }
            "subscriptions/listen" => {
                let sub_id = format!("sub_{}", ulid::Ulid::new());
                let uris: Vec<String> = params
                    .get("notifications")
                    .and_then(|n| n.get("resourceSubscriptions"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                session.subscribe(&json!(sub_id), uris);
                Ok(json!({
                    "method": "notifications/subscriptions/acknowledged",
                    "_meta": { "io.modelcontextprotocol/subscriptionId": sub_id },
                    "subscribed": params.get("notifications").cloned().unwrap_or(json!({}))
                }))
            }
            other => {
                unknown_method = true;
                Err((-32601, format!("method not found: `{other}`")))
            }
        };

        match result {
            Ok(mut val) => {
                if stateless {
                    finish_stateless_result(method, &mut val);
                }
                Some(Reply {
                    body: json!({ "jsonrpc": "2.0", "id": resp_id, "result": val }),
                    refusal: None,
                })
            }
            Err((code, msg)) => {
                // A resource that does not exist is an invalid parameter in the stateless
                // revisions; the older ones had a code of their own for it.
                let code = if stateless && code == -32002 {
                    -32602
                } else {
                    code
                };
                Some(Reply {
                    body: json!({
                        "jsonrpc": "2.0",
                        "id": resp_id,
                        "error": { "code": code, "message": msg }
                    }),
                    refusal: (stateless && unknown_method).then_some(Refusal::UnknownMethod),
                })
            }
        }
    }

    /// Whether the client cancelled the task this copy of the handler is running a call for.
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Runs a tool call that may take long. It is answered directly when it finishes within
    /// `verify.task_after_ms`. Otherwise the client is given a task in place of the result,
    /// and the call goes on running on its own thread until it ends or the task is cancelled.
    fn call_tool_as_task(
        &self,
        params: &Value,
        session: &Arc<SessionCtx>,
    ) -> Result<Value, (i32, String)> {
        let wait_ms = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?
            .policy()
            .config()
            .verify
            .task_after_ms;

        let (task_id, cancel) = self.tasks.create();
        let (finished, done) = std::sync::mpsc::channel::<()>();
        let worker = Self {
            cancel: Some(cancel),
            ..self.clone()
        };
        let (call, caller, id) = (params.clone(), Arc::clone(session), task_id.clone());
        std::thread::spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| worker.dispatch_tool(&call, &caller));
            let outcome = std::panic::catch_unwind(run)
                .unwrap_or_else(|_| Err((-32603, "the tool call panicked".to_owned())));
            worker.tasks.finish(&id, outcome);
            let _ = finished.send(());
        });

        // The request itself can be cancelled while it waits: its caller hung up, or said that
        // it no longer waits. Nobody is left to ask for the task then, so the call is stopped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
        loop {
            if self.cancelled() {
                self.tasks.cancel(&task_id);
                return Err(cancelled_call());
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match done.recv_timeout(left.min(std::time::Duration::from_millis(50))) {
                Ok(()) => {
                    if let Some(outcome) = self.tasks.take_if_finished(&task_id) {
                        return outcome;
                    }
                    break;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !left.is_zero() => {}
                Err(_) => break,
            }
        }
        self.tasks
            .created(&task_id)
            .ok_or((-32603, "the task was lost".to_owned()))
    }

    /// The `[slicing]` defaults and limits from the workspace configuration.
    fn slicing_config(&self) -> Result<SliceDefaults, (i32, String)> {
        let coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let slicing = &coord.policy().config().slicing;
        Ok(SliceDefaults {
            default_depth: slicing.default_depth,
            default_token_budget: slicing.default_token_budget,
            max_token_budget: slicing.max_token_budget,
        })
    }

    /// Number of coordinator events recorded so far; the starting cursor for
    /// [`Self::collect_notifications`].
    #[must_use]
    pub fn event_cursor(&self) -> usize {
        self.coord.lock().map_or(0, |coord| coord.events().len())
    }

    /// Builds the `notifications/resources/updated` messages owed to `session` for coordinator
    /// events recorded since `cursor`, and returns the advanced cursor.
    ///
    /// A `BoundaryInvalidated` event for a transaction notifies subscriptions to that
    /// transaction's slice (`facet://slice/<slice_id>`) and to its `facet://tx/<tx_id>/...`
    /// resources: a peer commit or a human edit changed something the slice had read.
    #[must_use]
    pub fn collect_notifications(
        &self,
        session: &SessionCtx,
        cursor: usize,
    ) -> (usize, Vec<Value>) {
        let Ok(coord) = self.coord.lock() else {
            return (cursor, Vec::new());
        };
        let events = coord.events();
        let subscriptions = session.subscriptions();
        let mut notifications = Vec::new();

        for event in events.get(cursor..).unwrap_or_default() {
            if event.kind != EventKind::BoundaryInvalidated {
                continue;
            }
            let slice_uri = coord
                .get_transaction(&event.tx_id)
                .map(|tx| format!("facet://slice/{}", tx.projected.document.header.slice_id));
            let tx_prefix = format!("facet://tx/{}/", event.tx_id);
            for (uri, subscription_id) in &subscriptions {
                if slice_uri.as_deref() != Some(uri.as_str()) && !uri.starts_with(&tx_prefix) {
                    continue;
                }
                notifications.push(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": {
                        "uri": uri,
                        "summary": event.summary,
                        "_meta": {
                            "io.modelcontextprotocol/subscriptionId": subscription_id,
                            "io.facet/txId": event.tx_id,
                            "io.facet/lsn": event.lsn
                        }
                    }
                }));
            }
        }
        (events.len().max(cursor), notifications)
    }

    fn dispatch_tool(&self, params: &Value, session: &SessionCtx) -> Result<Value, (i32, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing tool `name`".to_owned()))?;
        let mut args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let has_existing_tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());

        // Enforce per-session transaction ownership on tx-scoped mutations (explicit takeover
        // allowed by supplying the owning transaction's `agent_id`).
        let requires_ownership = matches!(
            name,
            "facet_expand"
                | "facet_stage"
                | "facet_test"
                | "facet_commit"
                | "facet_rebase"
                | "facet_abort"
        ) || (name == "facet_edit" && has_existing_tx_id);

        if requires_ownership {
            if let Some(tx_id) = args.get("tx_id").and_then(Value::as_str) {
                if !session.owns(tx_id) {
                    let owner = {
                        let coord = self
                            .coord
                            .lock()
                            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
                        coord.get_transaction(tx_id).map(|tx| tx.agent_id.clone())
                    };
                    if let Some(owner_agent) = owner {
                        let supplied = args.get("agent_id").and_then(Value::as_str);
                        if supplied == Some(owner_agent.as_str()) {
                            session.track_tx(tx_id);
                        } else {
                            return Err((
                                -32602,
                                format!(
                                    "transaction `{tx_id}` is owned by agent `{owner_agent}`; pass its `agent_id` to take it over"
                                ),
                            ));
                        }
                    }
                }
            }
        }

        if matches!(name, "facet_mount" | "facet_patch")
            || (name == "facet_edit" && !has_existing_tx_id)
        {
            if let Some(obj) = args.as_object_mut() {
                let missing_agent_id = obj
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none();
                if missing_agent_id {
                    obj.insert("agent_id".to_owned(), Value::String(session.agent_label()));
                }
            }
        }

        let mut structured = match name {
            "facet_query" => self.tool_query(&args)?,
            "facet_mount" => self.tool_mount(&args)?,
            "facet_expand" => self.tool_expand(&args)?,
            "facet_stage" => self.tool_stage(&args)?,
            "facet_patch" => self.tool_patch(&args)?,
            "facet_edit" => self.tool_edit(&args)?,
            "facet_test" => self.tool_test(&args)?,
            "facet_commit" => self.tool_commit(&args)?,
            "facet_rebase" => self.tool_rebase(&args)?,
            "facet_abort" => self.tool_abort(&args)?,
            "facet_undo" => self.tool_undo(&args)?,
            "facet_audit" => self.tool_audit(&args)?,
            "facet_status" => self.tool_status()?,
            other => return Err((-32602, format!("unknown tool `{other}`"))),
        };
        self.decorate_write_response(name, &mut structured);

        if let Some(tx_id) = structured.get("tx_id").and_then(Value::as_str) {
            let status = structured.get("status").and_then(Value::as_str);
            let closed = structured.get("transaction_closed") == Some(&Value::Bool(true));
            match name {
                "facet_mount" => session.track_tx(tx_id),
                "facet_patch" | "facet_edit" => {
                    if status == Some("COMMITTED") || closed {
                        session.untrack_tx(tx_id);
                    } else {
                        session.track_tx(tx_id);
                    }
                }
                "facet_commit" | "facet_stage" => {
                    if status == Some("COMMITTED") {
                        session.untrack_tx(tx_id);
                    }
                }
                "facet_abort" => session.untrack_tx(tx_id),
                _ => {}
            }
        }

        // MCP 2026-07-28: return BOTH typed `structuredContent` AND compact text fallback!
        let text_fallback =
            if let Some(slice_doc) = structured.get("slice_document").and_then(Value::as_str) {
                slice_doc.to_owned()
            } else {
                // Compact: whitespace a model reads is tokens it pays for.
                serde_json::to_string(&structured).unwrap_or_default()
            };

        Ok(json!({
            "content": [{ "type": "text", "text": text_fallback }],
            "structuredContent": structured,
            "isError": false
        }))
    }

    fn hook_context(&self, params: &Value) -> Result<Value, (i32, String)> {
        let graph = {
            let coord = self
                .coord
                .lock()
                .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
            coord.head_graph_arc()
        };

        let kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
        match kind {
            "read" => {
                let raw_path = params.get("path").and_then(Value::as_str).unwrap_or("");
                let norm = raw_path.trim().replace('\\', "/");
                let path = norm.strip_prefix("./").unwrap_or(&norm).to_owned();
                let (file_lines, file_tokens) =
                    graph.file_stats.get(&path).copied().unwrap_or((0, 0));

                let file_nodes: Vec<&facet_graph::GraphNode> = graph.nodes_in_file(&path).collect();

                let fine: Vec<&facet_graph::GraphNode> = file_nodes
                    .iter()
                    .copied()
                    .filter(|n| {
                        !file_nodes.iter().any(|other| {
                            other.anchor != n.anchor
                                && other.byte_span.start >= n.byte_span.start
                                && other.byte_span.end <= n.byte_span.end
                                && (other.byte_span.end - other.byte_span.start)
                                    < (n.byte_span.end - n.byte_span.start)
                        })
                    })
                    .collect();

                let src = graph.read_file_text(&path);
                let line_starts = src.as_deref().map(build_line_starts);

                let mut entries: Vec<(&facet_graph::GraphNode, Option<(usize, usize)>)> = fine
                    .into_iter()
                    .map(|n| {
                        let lines = match (src.as_deref(), line_starts.as_deref()) {
                            (Some(text), Some(starts)) => span_to_lines(text, starts, &n.byte_span),
                            _ => None,
                        };
                        (n, lines)
                    })
                    .collect();

                entries.sort_by(|a, b| {
                    let a_line = a.1.map_or(usize::MAX, |(s, _)| s);
                    let b_line = b.1.map_or(usize::MAX, |(s, _)| s);
                    a_line
                        .cmp(&b_line)
                        .then_with(|| a.0.byte_span.start.cmp(&b.0.byte_span.start))
                        .then_with(|| a.0.anchor.cmp(&b.0.anchor))
                });
                entries.truncate(15);

                let anchors: Vec<Value> = entries
                    .into_iter()
                    .map(|(n, lines)| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("anchor".to_owned(), json!(n.anchor.to_string()));
                        obj.insert("selector".to_owned(), json!(n.anchor.selector()));
                        obj.insert("kind".to_owned(), json!(format!("{:?}", n.kind)));
                        if let Some((start, end)) = lines {
                            obj.insert("start_line".to_owned(), json!(start));
                            obj.insert("end_line".to_owned(), json!(end));
                        }
                        obj.insert("tokens".to_owned(), json!(n.token_cost_full));
                        Value::Object(obj)
                    })
                    .collect();

                Ok(json!({
                    "path": path,
                    "file_tokens": file_tokens,
                    "file_lines": file_lines,
                    "anchors": anchors,
                }))
            }
            "search" => {
                let pattern = params
                    .get("pattern")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();

                let mut selected: Vec<AnchorUri> = Vec::new();
                if !pattern.is_empty() {
                    if let Some(exact) = graph.name_index.get(pattern) {
                        let mut exact_scored: Vec<(&AnchorUri, usize)> =
                            exact.iter().map(|a| (a, graph.caller_count(a))).collect();
                        exact_scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                        for (anchor, _) in exact_scored {
                            if selected.len() >= 5 {
                                break;
                            }
                            if !selected.contains(anchor) {
                                selected.push(anchor.clone());
                            }
                        }
                    }

                    if selected.len() < 5 {
                        for hit in query_symbols(&graph, pattern, 5) {
                            if selected.len() >= 5 {
                                break;
                            }
                            if !selected.contains(&hit.anchor) {
                                selected.push(hit.anchor);
                            }
                        }
                    }
                }

                let mut file_cache: HashMap<String, Option<(String, Vec<usize>)>> = HashMap::new();
                let mut hits = Vec::with_capacity(selected.len());
                for anchor in selected {
                    let Some(node) = graph.nodes.get(&anchor) else {
                        continue;
                    };
                    let lines = file_cache
                        .entry(node.file_path.clone())
                        .or_insert_with(|| {
                            graph.read_file_text(&node.file_path).map(|cow| {
                                let text = cow.into_owned();
                                let starts = build_line_starts(&text);
                                (text, starts)
                            })
                        })
                        .as_ref()
                        .and_then(|(text, starts)| span_to_lines(text, starts, &node.byte_span));

                    let mut obj = serde_json::Map::new();
                    obj.insert("anchor".to_owned(), json!(node.anchor.to_string()));
                    obj.insert("name".to_owned(), json!(node.name));
                    obj.insert("kind".to_owned(), json!(format!("{:?}", node.kind)));
                    obj.insert("file_path".to_owned(), json!(node.file_path));
                    if let Some((start, end)) = lines {
                        obj.insert("start_line".to_owned(), json!(start));
                        obj.insert("end_line".to_owned(), json!(end));
                    }
                    obj.insert("tokens".to_owned(), json!(node.token_cost_full));
                    obj.insert("callers".to_owned(), json!(graph.caller_count(&anchor)));
                    hits.push(Value::Object(obj));
                }

                Ok(json!({ "hits": hits }))
            }
            other => Err((-32602, format!("unknown hookContext kind `{other}`"))),
        }
    }

    fn tool_query(&self, args: &Value) -> Result<Value, (i32, String)> {
        let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let mode = args.get("mode").and_then(Value::as_str).unwrap_or("auto");
        if !matches!(mode, "auto" | "symbols" | "text") {
            return Err((
                -32602,
                format!("invalid mode `{mode}`: expected `auto`, `symbols`, or `text`"),
            ));
        }
        // The search runs on a snapshot, outside the coordinator's lock: a text search reads
        // files.
        let graph = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?
            .head_graph_arc();
        let (hits, text_hits) = match mode {
            "symbols" => (query_symbols(&graph, pattern, limit), Vec::new()),
            "text" => (Vec::new(), query_text(&graph, pattern, limit)),
            _ => {
                // Names come first: text fills what they leave of the limit.
                let hits = query_symbols(&graph, pattern, limit);
                let text_hits = query_text(&graph, pattern, limit.saturating_sub(hits.len()));
                (hits, text_hits)
            }
        };
        let trace = args
            .get("trace_target")
            .and_then(Value::as_str)
            .and_then(|target| {
                let dir = match args
                    .get("direction")
                    .and_then(Value::as_str)
                    .unwrap_or("both")
                {
                    "inbound" => TraceDirection::Inbound,
                    "outbound" => TraceDirection::Outbound,
                    _ => TraceDirection::Both,
                };
                let depth = args.get("depth").and_then(Value::as_u64).unwrap_or(2) as usize;
                trace_call_chain(&graph, target, dir, depth)
            });
        let mut found = json!({ "hits": hits, "trace": trace });
        if !text_hits.is_empty() || mode == "text" {
            found["text_hits"] = json!(text_hits);
        }
        Ok(found)
    }

    fn tool_mount(&self, args: &Value) -> Result<Value, (i32, String)> {
        let mut combined_targets: Vec<String> = Vec::new();
        if let Some(t) = args.get("target").and_then(Value::as_str) {
            if !t.trim().is_empty() {
                combined_targets.push(t.trim().to_owned());
            }
        }
        if let Some(arr) = args.get("targets").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        combined_targets.push(s.trim().to_owned());
                    }
                }
            }
        }
        let diff_ref = args.get("diff_ref").and_then(Value::as_str).map(str::trim);
        let intent_arg = args
            .get("intent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let max_seeds = args
            .get("max_seeds")
            .and_then(Value::as_u64)
            .unwrap_or(3)
            .clamp(1, 8) as usize;
        // An outline shows every anchor by its signature, read-only, for a fraction of the tokens.
        let mode = if args.get("outline").and_then(Value::as_bool) == Some(true) {
            SliceMode::Outline
        } else {
            SliceMode::Interactive
        };

        if combined_targets.is_empty() && diff_ref.is_none() && intent_arg.is_none() {
            return Err((
                -32602,
                "provide `target`, `targets`, `intent`, or `diff_ref`".to_owned(),
            ));
        }

        let target_label = if let Some(dr) = diff_ref {
            if combined_targets.is_empty() {
                format!("diff:{}", if dr.is_empty() { "working-tree" } else { dr })
            } else {
                format!("diff:{dr}, {}", combined_targets.join(", "))
            }
        } else if let Some(iq) = intent_arg {
            format!("intent:{iq}")
        } else {
            combined_targets.join(", ")
        };

        let slicing = self.slicing_config()?;
        let req = SliceRequest {
            target: target_label,
            depth: args
                .get("depth")
                .and_then(Value::as_u64)
                .map_or(slicing.default_depth, |d| d as usize),
            token_budget: args
                .get("token_budget")
                .and_then(Value::as_u64)
                .map_or(slicing.default_token_budget, |b| b as usize)
                .min(slicing.max_token_budget),
            include_callers: args
                .get("include_callers")
                .and_then(Value::as_bool)
                .unwrap_or(diff_ref.is_some()),
            include_tests: args
                .get("include_tests")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            agent_role: args
                .get("agent_role")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        };
        let agent_id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or("mcp-agent");

        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;

        let mut intent_resolution = None;
        let tx = if let Some(dr) = diff_ref {
            let git_ref = if dr.is_empty() || dr == "working-tree" {
                None
            } else {
                Some(dr)
            };
            let diff_seeds = resolve_git_diff_anchors(&self.repo_root, coord.head_graph(), git_ref)
                .map_err(|e| (-32603, e))?;
            let mut seeds = diff_seeds.anchors;
            for extra in &combined_targets {
                for s in coord.head_graph().resolve_target_seeds(extra) {
                    if !seeds.contains(&s) {
                        seeds.push(s);
                    }
                }
            }
            coord
                .mount_with_seeds(&req, seeds, agent_id, mode)
                .map_err(|e| (-32603, e.to_string()))?
        } else if let Some(iq) = intent_arg {
            let res = resolve_intent_seeds(coord.head_graph(), iq, max_seeds);
            let mut seeds = res.seed_anchors();
            for extra in &combined_targets {
                for s in coord.head_graph().resolve_target_seeds(extra) {
                    if !seeds.contains(&s) {
                        seeds.push(s);
                    }
                }
            }
            intent_resolution = Some(res);
            coord
                .mount_with_seeds(&req, seeds, agent_id, mode)
                .map_err(|e| (-32603, e.to_string()))?
        } else if combined_targets.len() == 1
            && is_probable_intent_phrase(&combined_targets[0])
            && coord
                .head_graph()
                .resolve_target_seeds(&combined_targets[0])
                .is_empty()
        {
            let res = resolve_intent_seeds(coord.head_graph(), &combined_targets[0], max_seeds);
            let seeds = res.seed_anchors();
            intent_resolution = Some(res);
            coord
                .mount_with_seeds(&req, seeds, agent_id, mode)
                .map_err(|e| (-32603, e.to_string()))?
        } else {
            coord
                .mount(&req, agent_id, mode)
                .map_err(|e| (-32603, e.to_string()))?
        };

        // Re-borrow the transaction immutably so the head graph can be read alongside it.
        let tx_id = tx.tx_id.clone();
        let tx = coord
            .get_transaction(&tx_id)
            .ok_or((-32603, format!("transaction `{tx_id}` vanished")))?;

        let slice_id = tx.projected.document.header.slice_id.clone();
        let slice_doc = tx.projected.document.render();
        // Listed in the order the slice document shows them (`a9` before `a10`), with what a
        // caller needs to name one. The document says the rest where each anchor opens.
        let anchors: Vec<Value> = tx
            .projected
            .document
            .blocks
            .iter()
            .filter_map(|block| tx.projected.manifest.get(&block.id))
            .map(|m| {
                json!({
                    "id": m.id,
                    "anchor": m.anchor.to_string(),
                    "access_mode": m.access_mode
                })
            })
            .collect();
        let omitted = &tx.slice_plan.omitted_frontier;
        let listed = omitted.len().min(MAX_OMITTED_LISTED);

        let mut mounted = json!({
            "tx_id": tx.tx_id,
            "slice_id": slice_id,
            "slice_uri": format!("facet://slice/{slice_id}"),
            "snapshot_lsn": tx.snapshot_lsn,
            "tokens_used": tx.projected.document.header.tokens_used,
            "physical_tokens_total": tx.slice_plan.physical_tokens_total,
            "predicates_locked": tx.siread_predicates.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "omitted_frontier": &omitted[..listed],
            "unresolved_refs": tx.slice_plan.unresolved_refs,
            "unresolved_unchecked": tx.slice_plan.unresolved_unchecked,
            "files": file_outlines(coord.head_graph(), &tx.slice_plan, MAX_OUTLINE_SIBLINGS),
            "intent_seeds": intent_resolution.as_ref().map(|r| &r.seeds),
            "anchors": anchors,
            "slice_document": slice_doc
        });
        if let [_, ..] = &omitted[listed..] {
            let rest = &omitted[listed..];
            mounted["omitted_more"] = json!({
                "count": rest.len(),
                "tokens": rest.iter().map(|left_out| left_out.token_cost).sum::<usize>()
            });
        }
        // What a mount saved is counted against all that is sent, not the slice alone.
        coord.note_response_tokens(&tx_id, facet_core::estimate_tokens(&mounted.to_string()));
        Ok(mounted)
    }

    fn tool_expand(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let raw_anchors: Vec<String> = args
            .get("anchors")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let mut parsed = Vec::new();
        for a in raw_anchors {
            parsed.push(
                a.parse::<AnchorUri>()
                    .map_err(|e| (-32602, e.to_string()))?,
            );
        }
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        // What the slice holds already: the caller has it, so only what is added is sent.
        let held: Vec<(String, AnchorUri)> = coord
            .get_transaction(tx_id)
            .map(|tx| {
                let blocks = tx.projected.document.blocks.iter();
                blocks
                    .map(|block| (block.id.clone(), block.anchor.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let tx = coord
            .expand(tx_id, &parsed)
            .map_err(|e| (-32603, e.to_string()))?;
        let mut added = tx.projected.document.clone();
        added
            .blocks
            .retain(|block| !held.iter().any(|(id, _)| *id == block.id));
        let listed: Vec<Value> = added
            .blocks
            .iter()
            .map(|block| json!({ "id": block.id, "anchor": block.anchor.to_string() }))
            .collect();
        let not_added: Vec<Value> = parsed
            .iter()
            .filter(|anchor| !added.blocks.iter().any(|block| block.anchor == **anchor))
            .map(|anchor| {
                let reason = match held.iter().find(|(_, held)| held == anchor) {
                    Some((id, _)) => format!("already in the slice as `{id}`"),
                    None => "no such anchor, or none this agent may see".to_owned(),
                };
                json!({ "anchor": anchor.to_string(), "reason": reason })
            })
            .collect();
        Ok(json!({
            "tx_id": tx.tx_id,
            "added": listed,
            "not_added": not_added,
            "slice_document": added.render()
        }))
    }

    fn tool_stage(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let patches: Vec<AnchorPatch> = args
            .get("patches")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|e| (-32602, format!("invalid patches: {e}")))?
            .unwrap_or_default();
        let new_blocks: Vec<NewBlockSpec> = args
            .get("new_blocks")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|e| (-32602, format!("invalid new_blocks: {e}")))?
            .unwrap_or_default();
        let file_ops: Vec<FileOp> = args
            .get("file_ops")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|e| (-32602, format!("invalid file_ops: {e}")))?
            .unwrap_or_default();
        let verify = args.get("verify").and_then(Value::as_bool).unwrap_or(true);
        let compiler_check = args
            .get("compiler_check")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let deny_warnings = args
            .get("deny_warnings")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let run_tests = args
            .get("run_tests")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let auto_commit = args
            .get("auto_commit")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reset = args.get("reset").and_then(Value::as_bool).unwrap_or(false);

        self.stage_with_gates(
            tx_id,
            patches,
            new_blocks,
            file_ops,
            StageGates {
                reset,
                verify,
                compiler_check,
                deny_warnings,
                run_tests,
                auto_commit,
            },
        )
    }

    /// Stages edits into `tx_id`, runs the requested verification gates, and commits when
    /// `auto_commit` is set and every gate passes. A failed gate is recorded on the
    /// transaction so no later commit path can land the rejected output.
    fn stage_with_gates(
        &self,
        tx_id: &str,
        mut patches: Vec<AnchorPatch>,
        new_blocks: Vec<NewBlockSpec>,
        file_ops: Vec<FileOp>,
        gates: StageGates,
    ) -> Result<Value, (i32, String)> {
        let StageGates {
            reset,
            verify,
            compiler_check,
            deny_warnings,
            run_tests,
            auto_commit,
        } = gates;

        let (mut resp, mut verify_ctx, expected_gen) = {
            let mut coord = self
                .coord
                .lock()
                .map_err(|_| (-32603, "lock poisoned".to_owned()))?;

            resolve_patch_ids(&coord, tx_id, &mut patches)?;
            if reset {
                coord
                    .reset_staged(tx_id)
                    .map_err(|e| (-32602, e.to_string()))?;
            }

            // Stage first without committing so contract expansion & shadow tests can gate auto_commit!
            let mut resp = coord.stage_with_file_ops(tx_id, patches, new_blocks, file_ops, false);
            if resp.status != OutcomeStatus::ReadyToCommit {
                return serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()));
            }
            let staged_gen = coord
                .get_transaction(tx_id)
                .map_or(0, |tx| tx.stage_generation);

            if verify {
                let analysis = coord.get_transaction(tx_id).and_then(|tx| {
                    tx.staged_output.as_ref().map(|staged| {
                        analyze_contract_expansion(
                            coord.head_graph(),
                            &tx.projected,
                            staged,
                            coord.policy(),
                            tx.agent_role.as_deref(),
                        )
                    })
                });
                if analysis.is_some_and(|a| a.apply_to(&mut resp)) {
                    record_gate_failure(&mut coord, tx_id, staged_gen, &resp);
                    adopt_expanded_anchors(&mut coord, tx_id, &mut resp);
                    return serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()));
                }
            }

            if !compiler_check && !run_tests {
                if auto_commit {
                    let committed = coord.commit(tx_id);
                    return serde_json::to_value(committed).map_err(|e| (-32603, e.to_string()));
                }
                return serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()));
            }

            let ctx = TxVerifyContext::capture(&coord, tx_id).ok_or_else(|| {
                (
                    -32603,
                    format!("transaction `{tx_id}` vanished before verification"),
                )
            })?;
            let gen = ctx.tx.stage_generation;
            (resp, ctx, gen)
        };

        // Lock is now released while slow external compiler checks and shadow tests run.
        // Cancelling the task this call runs for stops them, and nothing is committed after.
        verify_ctx.cancel.clone_from(&self.cancel);
        let mut compiler_report = None;
        if compiler_check {
            self.note_check(tx_id, CheckKind::Compiler, None);
            let check =
                run_shadow_compiler_check_with_options(&self.repo_root, &verify_ctx, deny_warnings);
            let ended = match check.outcome {
                _ if self.cancelled() => CheckOutcome::NotRun,
                CompilerCheckOutcome::Passed => CheckOutcome::Passed,
                CompilerCheckOutcome::Failed => CheckOutcome::Failed,
                _ => CheckOutcome::NotRun,
            };
            self.note_check(tx_id, CheckKind::Compiler, Some(ended));
            if self.cancelled() {
                return Err(cancelled_call());
            }
            let outcome = check.outcome;
            compiler_report = serde_json::to_value(check.summary()).ok();
            if check.apply_to(&mut resp) {
                self.record_gate_failure_unlocked(tx_id, expected_gen, &mut resp)?;
                return stage_json(&resp, compiler_report);
            }
            if outcome == CompilerCheckOutcome::Unavailable {
                // Nothing was verified, so the edit stays staged instead of being committed.
                return stage_json(&resp, compiler_report);
            }
        }

        if run_tests {
            self.note_check(tx_id, CheckKind::Tests, None);
            let test_res = run_scoped_tests(&self.repo_root, &verify_ctx, None);
            let ended = tests_outcome(&test_res, self.cancelled());
            self.note_check(tx_id, CheckKind::Tests, Some(ended));
            if self.cancelled() {
                return Err(cancelled_call());
            }
            let failed = test_res.failed > 0;
            resp.test_summary = Some(test_res);
            if failed {
                resp.status = OutcomeStatus::TestFailed;
                self.record_gate_failure_unlocked(tx_id, expected_gen, &mut resp)?;
                return stage_json(&resp, compiler_report);
            }
        }

        if auto_commit {
            let mut coord = self
                .coord
                .lock()
                .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
            let still_same_gen = coord
                .get_transaction(tx_id)
                .is_some_and(|tx| tx.stage_generation == expected_gen);
            if !still_same_gen {
                resp.status = OutcomeStatus::AnchorCorrupted;
                resp.message =
                    Some("transaction was re-staged or aborted concurrently; retry".to_owned());
                return stage_json(&resp, compiler_report);
            }
            let committed = coord.commit(tx_id);
            return stage_json(&committed, compiler_report);
        }

        stage_json(&resp, compiler_report)
    }

    fn tool_patch(&self, args: &Value) -> Result<Value, (i32, String)> {
        let edits = patch_edits(args)?;
        let agent_id = args
            .get("agent_id")
            .and_then(Value::as_str)
            .unwrap_or("mcp-agent");
        let auto_commit = args
            .get("auto_commit")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let compiler_check = args
            .get("compiler_check")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let deny_warnings = args
            .get("deny_warnings")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let slicing = self.slicing_config()?;
        let request = |target: String| SliceRequest {
            target,
            depth: 0,
            token_budget: slicing.default_token_budget.min(slicing.max_token_budget),
            include_callers: false,
            include_tests: false,
            agent_role: None,
        };
        let (tx_id, patches) = {
            let mut coord = self
                .coord
                .lock()
                .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
            let (tx_id, chosen): (String, Vec<Result<String, String>>) = if let [edit] =
                edits.as_slice()
            {
                let tx = coord
                    .mount(
                        &request(edit.target.clone()),
                        agent_id,
                        SliceMode::Interactive,
                    )
                    .map_err(|e| (-32603, e.to_string()))?;
                let writable: Vec<_> = tx
                    .projected
                    .manifest
                    .values()
                    .filter(|m| m.access_mode.is_writable())
                    .collect();
                // Prefer the anchors the target itself resolved to over ones pulled in around it.
                let targets: Vec<_> = writable
                    .iter()
                    .copied()
                    .filter(|m| m.reason == SliceReason::Target)
                    .collect();
                let candidates: Vec<(String, String, String)> = if targets.is_empty() {
                    writable
                } else {
                    targets
                }
                .into_iter()
                .map(|m| (m.id.clone(), m.anchor.to_string(), m.current_body.clone()))
                .collect();
                let chosen =
                    choose_patch_anchor(&edit.target, &candidates, edit.replace.as_deref());
                (tx.tx_id.clone(), vec![chosen])
            } else {
                // One slice holds the anchors of every edit, and each edit picks among its own.
                let per_edit: Vec<Vec<AnchorUri>> = edits
                    .iter()
                    .map(|edit| coord.head_graph().resolve_target_seeds(&edit.target))
                    .collect();
                let mut seeds: Vec<AnchorUri> = Vec::new();
                for anchor in per_edit.iter().flatten() {
                    if !seeds.contains(anchor) {
                        seeds.push(anchor.clone());
                    }
                }
                let joined = edits
                    .iter()
                    .map(|edit| edit.target.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let tx = coord
                    .mount_with_seeds(&request(joined), seeds, agent_id, SliceMode::Interactive)
                    .map_err(|e| (-32603, e.to_string()))?;
                let chosen = edits
                    .iter()
                    .zip(&per_edit)
                    .map(|(edit, own)| {
                        let candidates: Vec<(String, String, String)> = tx
                            .projected
                            .manifest
                            .values()
                            .filter(|m| m.access_mode.is_writable() && own.contains(&m.anchor))
                            .map(|m| (m.id.clone(), m.anchor.to_string(), m.current_body.clone()))
                            .collect();
                        choose_patch_anchor(&edit.target, &candidates, edit.replace.as_deref())
                    })
                    .collect();
                (tx.tx_id.clone(), chosen)
            };
            match chosen.into_iter().collect::<Result<Vec<String>, String>>() {
                Ok(ids) => {
                    let patches: Vec<Value> = edits
                        .iter()
                        .zip(ids)
                        .map(|(edit, id)| {
                            json!({ "id": id, "replace": edit.replace, "new_body": edit.new_body })
                        })
                        .collect();
                    (tx_id, patches)
                }
                Err(message) => {
                    // Nothing was staged, so the transaction opened for this call is closed.
                    let _ = coord.abort(&tx_id);
                    return Err((-32602, message));
                }
            }
        };

        let stage_args = json!({
            "tx_id": tx_id,
            "patches": patches,
            "verify": true,
            "compiler_check": compiler_check,
            "deny_warnings": deny_warnings,
            "auto_commit": auto_commit
        });
        let mut staged = match self.tool_stage(&stage_args) {
            Ok(staged) => staged,
            Err(error) => {
                // A cancelled call leaves nothing behind: the transaction it opened is closed.
                if error.0 == REQUEST_CANCELLED {
                    if let Ok(mut coord) = self.coord.lock() {
                        let _ = coord.abort(&tx_id);
                    }
                }
                return Err(error);
            }
        };

        // A patch that could not be applied staged nothing, so there is nothing to continue
        // with: close the transaction this call opened instead of leaving it behind.
        let nothing_staged = matches!(
            staged.get("status").and_then(Value::as_str),
            Some("ANCHOR_CORRUPTED" | "POLICY_VIOLATION")
        );
        if nothing_staged {
            if let Ok(mut coord) = self.coord.lock() {
                let _ = coord.abort(&tx_id);
            }
            if let Some(obj) = staged.as_object_mut() {
                obj.insert("transaction_closed".to_owned(), Value::Bool(true));
            }
        }
        Ok(staged)
    }

    /// Adds `next_step` (what to call now, in plain words) to every write-path response and,
    /// while a transaction holds staged edits, a `diff` preview of what a commit would write.
    fn decorate_write_response(&self, tool: &str, structured: &mut Value) {
        if !matches!(
            tool,
            "facet_stage" | "facet_patch" | "facet_edit" | "facet_commit" | "facet_rebase"
        ) {
            return;
        }
        let next_step = next_step_for(structured);
        let diff = structured
            .get("tx_id")
            .and_then(Value::as_str)
            .filter(|_| tool != "facet_commit")
            .and_then(|tx_id| {
                let coord = self.coord.lock().ok()?;
                let diff = coord.diff_summary(tx_id).ok()?;
                (!diff.is_empty()).then(|| truncate_diff(&diff, tx_id))
            });
        let Some(obj) = structured.as_object_mut() else {
            return;
        };
        if let Some(next_step) = next_step {
            obj.insert("next_step".to_owned(), Value::String(next_step));
        }
        if let Some(diff) = diff {
            obj.insert("diff".to_owned(), Value::String(diff));
        }
    }

    fn tool_edit(&self, args: &Value) -> Result<Value, (i32, String)> {
        let file_ops: Vec<FileOp> = args
            .get("file_ops")
            .map(|v| serde_json::from_value(v.clone()))
            .transpose()
            .map_err(|e| (-32602, format!("invalid file_ops: {e}")))?
            .unwrap_or_default();
        if file_ops.is_empty() {
            return Err((-32602, "`file_ops` must be a non-empty array".to_owned()));
        }
        let auto_commit = args
            .get("auto_commit")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let compiler_check = args
            .get("compiler_check")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let deny_warnings = args
            .get("deny_warnings")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let existing_tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let tx_id = match existing_tx_id {
            Some(tx_id) => tx_id.to_owned(),
            None => {
                let agent_id = args
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp-agent");
                let agent_role = args
                    .get("agent_role")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                self.coord
                    .lock()
                    .map_err(|_| (-32603, "lock poisoned".to_owned()))?
                    .begin_transaction(agent_id, agent_role)
                    .map_err(|e| (-32603, e.to_string()))?
            }
        };

        // Staging is cumulative, so the transaction's earlier anchor patches are staged again
        // with these file ops and go through the same verification gates before any auto-commit.
        let staged = self.stage_with_gates(
            &tx_id,
            Vec::new(),
            Vec::new(),
            file_ops,
            StageGates {
                reset: false,
                verify: true,
                compiler_check,
                deny_warnings,
                run_tests: false,
                auto_commit,
            },
        );
        // A cancelled call leaves nothing behind: the transaction it opened is closed.
        let cancelled = matches!(&staged, Err((code, _)) if *code == REQUEST_CANCELLED);
        if cancelled && existing_tx_id.is_none() {
            if let Ok(mut coord) = self.coord.lock() {
                let _ = coord.abort(&tx_id);
            }
        }
        staged
    }

    /// Records a gate failure found after the coordinator lock was released.
    /// Tells the coordinator that a check of `tx_id` started (`None`) or how it ended, so that
    /// whoever watches the repository sees it happen.
    fn note_check(&self, tx_id: &str, kind: CheckKind, outcome: Option<CheckOutcome>) {
        if let Ok(mut coord) = self.coord.lock() {
            coord.note_check(tx_id, kind, outcome);
        }
    }

    fn record_gate_failure_unlocked(
        &self,
        tx_id: &str,
        stage_generation: u64,
        resp: &mut StageResponse,
    ) -> Result<(), (i32, String)> {
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        if record_gate_failure(&mut coord, tx_id, stage_generation, resp) {
            adopt_expanded_anchors(&mut coord, tx_id, resp);
        }
        Ok(())
    }

    fn tool_test(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let filter = args.get("filter").and_then(Value::as_str);
        let maybe_ctx = {
            let coord = self
                .coord
                .lock()
                .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
            TxVerifyContext::capture(&coord, tx_id)
        };
        let res = match maybe_ctx {
            Some(mut ctx) => {
                ctx.cancel.clone_from(&self.cancel);
                self.note_check(tx_id, CheckKind::Tests, None);
                let res = run_scoped_tests(&self.repo_root, &ctx, filter);
                let ended = tests_outcome(&res, self.cancelled());
                self.note_check(tx_id, CheckKind::Tests, Some(ended));
                res
            }
            None => TestRunResponse {
                status: TestRunStatus::TestFailed,
                tx_id: tx_id.to_owned(),
                runner: "none".to_owned(),
                passed: 0,
                failed: 1,
                duration_ms: 0,
                failures: vec![TestFailureItem {
                    anchor_id: None,
                    test_name: "transaction".to_owned(),
                    offset_line: 0,
                    expected: None,
                    received: None,
                    error: format!("unknown transaction `{tx_id}`"),
                    origin_anchor: None,
                }],
                not_run: Vec::new(),
            },
        };
        if self.cancelled() {
            return Err(cancelled_call());
        }
        serde_json::to_value(res).map_err(|e| (-32603, e.to_string()))
    }

    fn tool_commit(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let resp: StageResponse = coord.commit(tx_id);
        serde_json::to_value(resp).map_err(|e| (-32603, e.to_string()))
    }

    fn tool_rebase(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let res = coord.rebase(tx_id).map_err(|e| (-32603, e.to_string()))?;
        serde_json::to_value(res).map_err(|e| (-32603, e.to_string()))
    }

    fn tool_abort(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        coord.abort(tx_id).map_err(|e| (-32603, e.to_string()))?;
        Ok(json!({ "status": "ABORTED", "tx_id": tx_id }))
    }

    fn tool_undo(&self, args: &Value) -> Result<Value, (i32, String)> {
        let tx_id = args
            .get("tx_id")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing `tx_id`".to_owned()))?;
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        match coord.undo(tx_id, force) {
            Ok(res) => Ok(json!({
                "status": "UNDONE",
                "undone_tx_id": res.undone_tx_id,
                "new_lsn": res.new_lsn,
                "reverted_files": res.reverted_files,
                "removed_synthesized_files": res.removed_synthesized_files
            })),
            Err(err) => Ok(json!({
                "status": "UNDO_CONFLICT",
                "tx_id": tx_id,
                "message": err.to_string()
            })),
        }
    }

    fn tool_audit(&self, args: &Value) -> Result<Value, (i32, String)> {
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
        let coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let ledger = coord.audit_ledger();
        let entries: Vec<_> = ledger.entries().iter().rev().take(limit).cloned().collect();
        Ok(json!({
            "chain_valid": ledger.verify_chain(),
            "total": ledger.entries().len(),
            "entries": entries
        }))
    }

    fn tool_status(&self) -> Result<Value, (i32, String)> {
        let coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let head = coord.head_graph();
        Ok(json!({
            "current_lsn": coord.current_lsn(),
            "indexed_files": head.total_files,
            "indexed_symbols": head.nodes.len(),
            "sql_tables": head.sql_catalog.tables.len(),
            "rls_policies": head.sql_catalog.policies.len(),
            "active_transactions": coord.active_transactions(),
            "ssi_edges": coord.ssi_table().edges
        }))
    }

    fn list_resources(&self) -> Result<Value, (i32, String)> {
        let coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;
        let mut resources = vec![json!({
            "uri": "facet://graph/entrypoints",
            "name": "Repository Entrypoints",
            "mimeType": "application/json"
        })];
        for tx in coord.active_transactions() {
            resources.push(json!({
                "uri": format!("facet://slice/{}", tx.slice_id),
                "name": format!("Virtual Slice ({})", tx.target),
                "mimeType": "text/x-facet-slice"
            }));
            resources.push(json!({
                "uri": format!("facet://tx/{}/diff", tx.tx_id),
                "name": format!("Staged Physical Diff ({})", tx.tx_id),
                "mimeType": "text/x-diff"
            }));
        }
        Ok(json!({ "resources": resources }))
    }

    fn read_resource(&self, params: &Value) -> Result<Value, (i32, String)> {
        let uri = params
            .get("uri")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing resource `uri`".to_owned()))?;
        let coord = self
            .coord
            .lock()
            .map_err(|_| (-32603, "lock poisoned".to_owned()))?;

        if uri == "facet://graph/entrypoints" {
            let routes: Vec<String> = coord.head_graph().route_index.keys().cloned().collect();
            let tables: Vec<String> = coord
                .head_graph()
                .sql_catalog
                .tables
                .keys()
                .cloned()
                .collect();
            return Ok(json!({
                "contents": [{
                    "uri": uri,
                    "mimeType": "application/json",
                    "text": serde_json::to_string_pretty(&json!({ "routes": routes, "tables": tables })).unwrap_or_default()
                }]
            }));
        }

        if let Some(slice_id) = uri.strip_prefix("facet://slice/") {
            for tx_info in coord.active_transactions() {
                if tx_info.slice_id == slice_id {
                    if let Some(tx) = coord.get_transaction(&tx_info.tx_id) {
                        return Ok(json!({
                            "contents": [{
                                "uri": uri,
                                "mimeType": "text/x-facet-slice",
                                "text": tx.projected.document.render()
                            }]
                        }));
                    }
                }
            }
        }

        if let Some(rest) = uri.strip_prefix("facet://tx/") {
            if let Some(tx_id) = rest.strip_suffix("/diff") {
                let diff = coord.diff_preview(tx_id).unwrap_or_default();
                return Ok(json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/x-diff",
                        "text": diff
                    }]
                }));
            }
        }

        Err((-32002, format!("resource not found: `{uri}`")))
    }
}

/// How often a connection with subscriptions checks the coordinator for events to push.
pub(crate) const NOTIFICATION_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(200);

/// Serves newline-delimited JSON-RPC 2.0 MCP traffic concurrently over any async reader/writer
/// pair, pushing `notifications/resources/updated` for the session's subscriptions and
/// automatically aborting any transactions owned by `session` when the connection ends.
pub async fn serve_lines<R, W>(
    reader: R,
    writer: W,
    handler: FacetMcpHandler,
    session: Arc<SessionCtx>,
    control: Option<Arc<Notify>>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        let mut out = writer;
        while let Some(payload) = rx.recv().await {
            if let Err(e) = out.write_all(payload.as_bytes()).await {
                return Err(e.to_string());
            }
            if let Err(e) = out.flush().await {
                return Err(e.to_string());
            }
        }
        Ok::<(), String>(())
    });

    // Push `notifications/resources/updated` for this connection's subscriptions.
    let notifier = {
        let h = handler.clone();
        let s = Arc::clone(&session);
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let start = h.clone();
            let Ok(mut cursor) = tokio::task::spawn_blocking(move || start.event_cursor()).await
            else {
                return;
            };
            loop {
                tokio::time::sleep(NOTIFICATION_POLL_INTERVAL).await;
                if !s.has_subscriptions() {
                    continue;
                }
                let (poll_handler, poll_session) = (h.clone(), Arc::clone(&s));
                let Ok((next, notifications)) = tokio::task::spawn_blocking(move || {
                    poll_handler.collect_notifications(&poll_session, cursor)
                })
                .await
                else {
                    return;
                };
                cursor = next;
                for notification in notifications {
                    let payload = format!(
                        "{}\n",
                        serde_json::to_string(&notification).unwrap_or_default()
                    );
                    if tx_out.send(payload).is_err() {
                        return;
                    }
                }
            }
        })
    };

    let mut lines = BufReader::new(reader).lines();
    let mut inflight: JoinSet<()> = JoinSet::new();
    // The flag that stops what each request still being served runs, by the request's id.
    let running: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> = Arc::default();
    let mut shutdown_requested = false;
    let mut read_err: Option<String> = None;

    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let req: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = json!({
                            "jsonrpc": "2.0",
                            "id": null,
                            "error": { "code": -32700, "message": format!("parse error: {e}") }
                        });
                        let payload =
                            format!("{}\n", serde_json::to_string(&err).unwrap_or_default());
                        let _ = tx.send(payload);
                        continue;
                    }
                };

                if control.is_some()
                    && req.get("method").and_then(Value::as_str) == Some("facet/shutdown")
                {
                    let id = req.get("id").cloned().unwrap_or(Value::Null);
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "status": "shutting_down" }
                    });
                    let payload = format!("{}\n", serde_json::to_string(&resp).unwrap_or_default());
                    let _ = tx.send(payload);
                    shutdown_requested = true;
                    break;
                }

                while inflight.try_join_next().is_some() {}

                // A client that no longer waits for a request says so, and what the request
                // runs is told to stop.
                if req.get("method").and_then(Value::as_str) == Some("notifications/cancelled") {
                    let request = req.get("params").and_then(|params| params.get("requestId"));
                    let stop = request.and_then(|id| {
                        let running = running.lock().ok()?;
                        running.get(&id.to_string()).cloned()
                    });
                    if let Some(stop) = stop {
                        stop.store(true, Ordering::Relaxed);
                    }
                    continue;
                }

                let stop = Arc::new(AtomicBool::new(false));
                let request_id = req.get("id").map(Value::to_string);
                if let (Some(id), Ok(mut running)) = (&request_id, running.lock()) {
                    running.insert(id.clone(), Arc::clone(&stop));
                }
                let h = handler.cancelled_by(Arc::clone(&stop));
                let s = Arc::clone(&session);
                let tx_out = tx.clone();
                let still_running = Arc::clone(&running);
                inflight.spawn(async move {
                    let answered =
                        tokio::task::spawn_blocking(move || h.handle_message_in_session(&req, &s))
                            .await;
                    if let (Some(id), Ok(mut running)) = (&request_id, still_running.lock()) {
                        running.remove(id);
                    }
                    // A cancelled request is not answered: nobody waits for it any more.
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Ok(Some(resp)) = answered {
                        let payload =
                            format!("{}\n", serde_json::to_string(&resp).unwrap_or_default());
                        let _ = tx_out.send(payload);
                    }
                });
            }
            Ok(None) => break,
            Err(e) => {
                read_err = Some(e.to_string());
                break;
            }
        }
    }

    while inflight.join_next().await.is_some() {}
    notifier.abort();
    let _ = notifier.await;
    drop(tx);
    let write_res = writer_task
        .await
        .map_err(|e| e.to_string())
        .and_then(|inner| inner);

    // Always abort orphaned transactions owned by this session on disconnect.
    let owned = session.owned_txs();
    if !owned.is_empty() {
        let coord = Arc::clone(&handler.coord);
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = coord.lock() {
                guard.abort_many(&owned);
            }
        })
        .await;
    }

    if shutdown_requested {
        if let Some(ctrl) = control {
            ctrl.notify_one();
        }
    }

    if let Some(err) = read_err {
        return Err(err);
    }
    write_res
}

/// Runs the MCP 2026-07-28 server over newline-delimited JSON-RPC stdio.
pub async fn serve_stdio(handler: FacetMcpHandler) -> Result<(), String> {
    let session = Arc::clone(&handler.default_session);
    serve_lines(
        tokio::io::stdin(),
        tokio::io::stdout(),
        handler,
        session,
        None,
    )
    .await
}

fn build_line_starts(src: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn span_to_lines(
    src: &str,
    line_starts: &[usize],
    span: &std::ops::Range<usize>,
) -> Option<(usize, usize)> {
    if span.is_empty() || span.end > src.len() || span.start > span.end {
        return None;
    }
    let start_line = line_starts.partition_point(|&off| off <= span.start);
    let mut end_offset = span.end;
    if end_offset > span.start && src.as_bytes()[end_offset - 1] == b'\n' {
        end_offset -= 1;
        if end_offset > span.start && src.as_bytes()[end_offset - 1] == b'\r' {
            end_offset -= 1;
        }
    }
    let last_byte = end_offset.saturating_sub(1).max(span.start);
    let end_line = line_starts
        .partition_point(|&off| off <= last_byte)
        .max(start_line);
    Some((start_line, end_line))
}

#[cfg(test)]
mod tests {
    use super::tests_outcome;
    use facet_core::{TestRunResponse, TestRunStatus};
    use facet_mvcc::CheckOutcome;

    fn run(status: TestRunStatus, failed: usize) -> TestRunResponse {
        TestRunResponse {
            status,
            tx_id: "tx".to_owned(),
            runner: "bun test".to_owned(),
            passed: 1,
            failed,
            duration_ms: 1,
            failures: Vec::new(),
            not_run: Vec::new(),
        }
    }

    #[test]
    fn a_run_of_tests_ends_as_its_verdict_says() {
        let passed = run(TestRunStatus::TestPassed, 0);
        let failed = run(TestRunStatus::TestFailed, 2);
        assert_eq!(tests_outcome(&passed, false), CheckOutcome::Passed);
        assert_eq!(tests_outcome(&failed, false), CheckOutcome::Failed);

        // Where nothing ran there is no verdict.
        let nothing = run(TestRunStatus::NoLinkedTests, 0);
        assert_eq!(tests_outcome(&nothing, false), CheckOutcome::NotRun);

        // A run that was stopped has none either, whatever it had counted by then.
        assert_eq!(tests_outcome(&passed, true), CheckOutcome::NotRun);
        assert_eq!(tests_outcome(&failed, true), CheckOutcome::NotRun);
    }
}
