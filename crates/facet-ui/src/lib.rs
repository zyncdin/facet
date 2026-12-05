//! Embedded zero-dependency Live Visual HUD (`facet ui`, `127.0.0.1:7421`) and standalone
//! interactive HTML architecture / benchmark report generators (`facet slice --html`,
//! `facet bench --html`).

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use facet_core::SliceMode;
use facet_graph::query::{run_repo_benchmark, BenchReport};
use facet_graph::{
    is_probable_intent_phrase, plan_slice, plan_slice_from_seeds, resolve_intent_seeds,
    PolyglotGraph, SlicePlan, SliceRequest,
};
use facet_lens::project_slice;
use facet_mvcc::MvccCoordinator;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

const INDEX_HTML: &str = include_str!("index.html");
/// The page of the city view, and its script: `web/src` bundled by `bun run build`. The
/// bundle is committed, so building Facet needs no JavaScript tooling.
const CITY_HTML: &str = include_str!("city.html");
const CITY_SCRIPT: &str = include_str!("assets/city.min.js");

/// The name of this build of the HUD, made from the pages and the script the binary carries.
/// A page is tied to it: a browser never runs the script of one build of Facet in the page
/// of another, and a page left open notices that the daemon behind it was replaced.
#[must_use]
pub fn build() -> &'static str {
    static BUILD: LazyLock<String> =
        LazyLock::new(|| build_of(&[CITY_HTML, CITY_SCRIPT, INDEX_HTML]));
    &BUILD
}

/// A name for `parts` that changes when any of them does (FNV-1a). Each part is closed by a
/// byte no text holds, so text that moves from one part to the next changes the name too.
fn build_of(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0xff)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{hash:016x}")
}

/// The city page as it is served: it asks for its script by the name of this build.
fn city_page() -> &'static str {
    static PAGE: LazyLock<String> = LazyLock::new(|| {
        CITY_HTML.replace(
            "src=\"/assets/city.js\"",
            &format!("src=\"/assets/city.js?v={}\"", build()),
        )
    });
    &PAGE
}

/// What a browser is told about an answer of the HUD: keep no copy. The copy it would show
/// for a restored tab or for the Back button is, after an upgrade, the page of the Facet that
/// was replaced, and a copy of the state is the repository as it was.
const KEEP_NO_COPY: &str = "no-store";

/// Tells the browser to keep no copy of an answer, unless the answer says itself how long it
/// holds: a font does, and so does the script asked for by the name of its build.
async fn keep_no_copy(req: Request, next: Next) -> Response {
    let mut answer = next.run(req).await;
    answer
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static(KEEP_NO_COPY));
    answer
}

/// Most symbols, or linked files, the answer about one file of the city lists.
const MAX_FILE_DETAILS: usize = 80;

#[derive(Clone)]
pub struct UiState {
    pub coord: Arc<Mutex<MvccCoordinator>>,
    bench: Arc<Mutex<BenchCache>>,
    viewers: Viewers,
    /// The name the repository is shown under, when it is not the name of its directory.
    shown_as: Option<String>,
}

/// Counts the pages that have opened the live stream of a HUD's events: whoever starts a
/// HUD to show something can wait until somebody is there to see it.
#[derive(Clone, Default)]
pub struct Viewers(Arc<std::sync::atomic::AtomicUsize>);

impl Viewers {
    /// How many pages have started to follow the events so far.
    #[must_use]
    pub fn seen(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn arrived(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The benchmark of the repository as it stood at one change. It is costly and the classic
/// view asks for the state every few seconds, so it is measured again only once the
/// repository has moved.
#[derive(Default)]
struct BenchCache {
    at: Option<(u64, BenchReport)>,
}

impl BenchCache {
    /// The benchmark at `lsn`: the one kept, or else what `measure` finds now.
    fn at_lsn(&mut self, lsn: u64, measure: impl FnOnce() -> BenchReport) -> BenchReport {
        match &self.at {
            Some((measured_at, report)) if *measured_at == lsn => report.clone(),
            _ => {
                let report = measure();
                self.at = Some((lsn, report.clone()));
                report
            }
        }
    }
}

#[derive(Deserialize)]
struct SliceQuery {
    target: String,
    depth: Option<usize>,
    budget: Option<usize>,
}

/// Visual node descriptor sent to the interactive SVG layered graph renderer.
#[derive(Debug, Clone, Serialize)]
pub struct VisualSliceNode {
    pub id: String,
    pub anchor: String,
    pub label: String,
    pub file_path: String,
    pub kind: String,
    pub reason: String,
    pub access_mode: String,
    pub token_cost: usize,
    pub layer: u8,
}

/// Directed edge between two visual nodes in the slice subgraph.
#[derive(Debug, Clone, Serialize)]
pub struct VisualSliceEdge {
    pub from: String,
    pub to: String,
    pub kind: String,
}

/// Starts the local embedded live HUD server on `bind_addr` (normally `127.0.0.1:<port>`).
pub async fn serve_ui(bind_addr: &str, coord: Arc<Mutex<MvccCoordinator>>) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("failed to bind HUD `{bind_addr}`: {e}"))?;
    serve_ui_on(listener, coord).await
}

/// Serves the HUD on an already bound listener.
pub async fn serve_ui_on(
    listener: tokio::net::TcpListener,
    coord: Arc<Mutex<MvccCoordinator>>,
) -> Result<(), String> {
    serve_ui_watched(listener, coord, Viewers::default(), None).await
}

/// Serves the HUD on an already bound listener and counts in `viewers` the pages that
/// follow its events. `shown_as` names a repository that is on no disk, such as the demo's.
pub async fn serve_ui_watched(
    listener: tokio::net::TcpListener,
    coord: Arc<Mutex<MvccCoordinator>>,
    viewers: Viewers,
    shown_as: Option<String>,
) -> Result<(), String> {
    let guard = HudGuard::for_bind(
        listener
            .local_addr()
            .map_err(|e| format!("HUD listener has no local address: {e}"))?,
    );
    let state = UiState {
        coord,
        bench: Arc::default(),
        viewers,
        shown_as,
    };
    let app = Router::new()
        .route("/", get(serve_city))
        .route("/hud", get(serve_index))
        .route("/assets/city.js", get(serve_city_script))
        .route("/assets/fonts/{name}", get(serve_font))
        .route("/api/city", get(api_city))
        .route("/api/city/file", get(api_city_file))
        .route("/api/state", get(api_state))
        .route("/api/slice", get(api_slice))
        .route("/api/events", get(api_events))
        .route("/api/undo/{tx_id}", post(api_undo))
        .layer(middleware::from_fn_with_state(guard, guard_request))
        .layer(middleware::from_fn(keep_no_copy))
        .with_state(state);

    axum::serve(listener, app)
        .await
        .map_err(|e| format!("HUD server error: {e}"))
}

/// Header the HUD page sends with every state-changing request. Browsers refuse to attach a
/// custom header to a cross-origin request without a CORS preflight, which the HUD never grants.
const HUD_REQUEST_HEADER: &str = "x-facet-hud";

/// Request checks that keep other web pages away from the HUD: the `Host` header must name
/// this server (blocks DNS rebinding), and state-changing requests must come from the HUD
/// page itself.
#[derive(Clone)]
struct HudGuard {
    /// Lowercase host names without port that this server answers to. `None` when bound to a
    /// wildcard address, where the reachable names cannot be known.
    allowed_hosts: Option<Arc<HashSet<String>>>,
}

impl HudGuard {
    fn for_bind(addr: SocketAddr) -> Self {
        if addr.ip().is_unspecified() {
            return Self {
                allowed_hosts: None,
            };
        }
        let mut hosts: HashSet<String> = ["127.0.0.1", "localhost", "[::1]"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        hosts.insert(match addr.ip() {
            IpAddr::V4(v4) => v4.to_string(),
            IpAddr::V6(v6) => format!("[{v6}]"),
        });
        Self {
            allowed_hosts: Some(Arc::new(hosts)),
        }
    }

    fn host_allowed(&self, host_header: Option<&str>) -> bool {
        match (&self.allowed_hosts, host_header) {
            (None, _) => true,
            (Some(allowed), Some(host)) => allowed.contains(&host_without_port(host)),
            (Some(_), None) => false,
        }
    }
}

/// Lowercases a `Host` header value and strips its port (`[::1]:7421` -> `[::1]`).
fn host_without_port(host: &str) -> String {
    let host = host.trim();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    name.to_ascii_lowercase()
}

/// True when a state-changing request carries the HUD header and, if the browser sent an
/// `Origin`, that origin is the HUD's own address.
fn is_hud_page_request(headers: &HeaderMap, host_header: Option<&str>) -> bool {
    if !headers.contains_key(HUD_REQUEST_HEADER) {
        return false;
    }
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let (Ok(origin), Some(host)) = (origin.to_str(), host_header) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host.trim()))
}

async fn guard_request(State(guard): State<HudGuard>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if !guard.host_allowed(host) {
        return (
            StatusCode::FORBIDDEN,
            "facet HUD: refused, unexpected Host header",
        )
            .into_response();
    }
    let read_only = req.method() == Method::GET || req.method() == Method::HEAD;
    if !read_only && !is_hud_page_request(headers, host) {
        return (
            StatusCode::FORBIDDEN,
            "facet HUD: refused, state-changing requests must come from the HUD page",
        )
            .into_response();
    }
    next.run(req).await
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_city() -> Html<&'static str> {
    Html(city_page())
}

#[derive(Deserialize)]
struct ScriptQuery {
    /// The build whose script is asked for.
    v: Option<String>,
}

async fn serve_city_script(Query(asked): Query<ScriptQuery>) -> impl IntoResponse {
    // Asked for by the name of this build, the script never changes and may be kept for good.
    // Under another name, or none, the answer is still this build's script, which is not
    // what that name stands for.
    let kept = if asked.v.as_deref() == Some(build()) {
        "public, max-age=31536000, immutable"
    } else {
        KEEP_NO_COPY
    };
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, kept),
        ],
        CITY_SCRIPT,
    )
}

/// The typeface of the city page (Barlow, under the SIL Open Font License): the page asks
/// nothing of the network, so its fonts are part of the binary like the rest of it.
const FONTS: [(&str, &[u8]); 5] = [
    (
        "barlow-400.woff2",
        include_bytes!("assets/fonts/barlow-400.woff2"),
    ),
    (
        "barlow-500.woff2",
        include_bytes!("assets/fonts/barlow-500.woff2"),
    ),
    (
        "barlow-600.woff2",
        include_bytes!("assets/fonts/barlow-600.woff2"),
    ),
    (
        "barlow-semi-condensed-500.woff2",
        include_bytes!("assets/fonts/barlow-semi-condensed-500.woff2"),
    ),
    (
        "barlow-semi-condensed-600.woff2",
        include_bytes!("assets/fonts/barlow-semi-condensed-600.woff2"),
    ),
];

async fn serve_font(Path(name): Path<String>) -> Response {
    match FONTS.iter().find(|(known, _)| *known == name) {
        Some((_, bytes)) => (
            [
                (header::CONTENT_TYPE, "font/woff2"),
                (header::CACHE_CONTROL, "public, max-age=86400"),
            ],
            *bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The repository as the city draws it: every file with its size, and the transactions that
/// hold a slice of it now.
async fn api_city(State(state): State<UiState>) -> Json<Value> {
    let Ok(coord) = state.coord.lock() else {
        return Json(json!({ "error": "coordinator lock poisoned" }));
    };
    let graph = coord.head_graph();
    let mut anchors: HashMap<&str, usize> = HashMap::new();
    for node in graph.nodes.values() {
        *anchors.entry(node.file_path.as_str()).or_default() += 1;
    }
    let files: Vec<Value> = graph
        .file_stats
        .iter()
        // A reference root is read from, never worked in: it is no part of the city.
        .filter(|(path, _)| !path.starts_with("@ext/"))
        .map(|(path, (lines, tokens))| {
            json!({
                "path": path,
                "lines": lines,
                "tokens": tokens,
                "anchors": anchors.get(path.as_str()).copied().unwrap_or(0)
            })
        })
        .collect();
    let active: Vec<Value> = coord
        .active_transactions()
        .iter()
        .map(|tx| {
            json!({
                "tx_id": tx.tx_id,
                "agent_id": tx.agent_id,
                "target": tx.target,
                "staged": tx.has_staged_edits
            })
        })
        .collect();
    let repo = state.shown_as.clone().unwrap_or_else(|| {
        graph
            .repo_root
            .as_deref()
            .and_then(std::path::Path::file_name)
            .map_or_else(
                || "repository".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
    });
    Json(json!({
        "repo": repo,
        "build": build(),
        "lsn": coord.current_lsn(),
        "files": files,
        "active": active
    }))
}

#[derive(Deserialize)]
struct CityFileQuery {
    path: String,
}

/// One file of the city: the symbols it holds, the files it uses and the files that use it.
async fn api_city_file(
    State(state): State<UiState>,
    Query(query): Query<CityFileQuery>,
) -> Json<Value> {
    let Ok(coord) = state.coord.lock() else {
        return Json(json!({ "error": "coordinator lock poisoned" }));
    };
    let graph = coord.head_graph();
    let mut nodes: Vec<_> = graph
        .nodes
        .values()
        .filter(|node| node.file_path == query.path)
        .collect();
    if nodes.is_empty() && !graph.file_stats.contains_key(&query.path) {
        return Json(json!({ "error": format!("no file `{}` in the index", query.path) }));
    }
    nodes.sort_by_key(|node| node.byte_span.start);

    let elsewhere = |path: &str| path != query.path && !path.starts_with("@ext/");
    let mut uses = BTreeSet::new();
    let mut used_by = BTreeSet::new();
    for node in &nodes {
        for edge in graph
            .forward
            .get(&node.anchor)
            .into_iter()
            .flat_map(|e| e.iter())
        {
            if elsewhere(edge.to.path()) {
                uses.insert(edge.to.path().to_owned());
            }
        }
        for edge in graph
            .reverse
            .get(&node.anchor)
            .into_iter()
            .flat_map(|e| e.iter())
        {
            if elsewhere(edge.from.path()) {
                used_by.insert(edge.from.path().to_owned());
            }
        }
    }
    let symbols: Vec<Value> = nodes
        .iter()
        .take(MAX_FILE_DETAILS)
        .map(|node| {
            json!({
                "name": node.anchor.selector(),
                "kind": node.kind,
                "tokens": node.token_cost_full
            })
        })
        .collect();
    let first =
        |paths: BTreeSet<String>| paths.into_iter().take(MAX_FILE_DETAILS).collect::<Vec<_>>();
    Json(json!({
        "path": query.path,
        "symbols": symbols,
        "uses": first(uses),
        "used_by": first(used_by)
    }))
}

async fn api_state(State(state): State<UiState>) -> Json<Value> {
    let Ok(coord) = state.coord.lock() else {
        return Json(json!({ "error": "coordinator lock poisoned" }));
    };
    let head = coord.head_graph();
    let measure = || run_repo_benchmark(head, coord.policy(), 10);
    let bench = match state.bench.lock() {
        Ok(mut kept) => kept.at_lsn(coord.current_lsn(), measure),
        Err(_) => measure(),
    };
    let routes: Vec<String> = head.route_index.keys().take(24).cloned().collect();
    let tables: Vec<String> = head.sql_catalog.tables.keys().take(16).cloned().collect();
    let events_catalog: Vec<String> = head.event_schema_index.keys().take(12).cloned().collect();
    let jobs_catalog: Vec<String> = head.job_index.keys().take(12).cloned().collect();
    let undos: Vec<Value> = coord
        .undo_records()
        .values()
        .rev()
        .take(20)
        .map(|u| {
            json!({
                "tx_id": u.tx_id,
                "commit_lsn": u.commit_lsn,
                "anchor_count": u.anchors.len(),
                "synthesized_files": u.synthesized_files
            })
        })
        .collect();

    Json(json!({
        "lsn": coord.current_lsn(),
        "repo_name": bench.repo_name,
        "bench": bench,
        "routes": routes,
        "tables": tables,
        "events_catalog": events_catalog,
        "jobs_catalog": jobs_catalog,
        "active_txs": coord.active_transactions(),
        "ssi_edges": coord.ssi_table().edges,
        "events": coord.events().iter().rev().take(50).collect::<Vec<_>>(),
        "undos": undos
    }))
}

async fn api_slice(State(state): State<UiState>, Query(q): Query<SliceQuery>) -> Json<Value> {
    let Ok(coord) = state.coord.lock() else {
        return Json(json!({ "error": "lock poisoned" }));
    };
    let head = coord.head_graph();
    let slicing = &coord.policy().config().slicing;
    let req = SliceRequest {
        target: q.target.clone(),
        depth: q.depth.unwrap_or(slicing.default_depth),
        token_budget: q
            .budget
            .unwrap_or(slicing.default_token_budget)
            .min(slicing.max_token_budget),
        include_callers: false,
        include_tests: true,
        agent_role: None,
    };
    let mut intent_res = None;
    let plan = if is_probable_intent_phrase(&q.target)
        && head.resolve_target_seeds(&q.target).is_empty()
    {
        let res = resolve_intent_seeds(head, &q.target, 3);
        let seeds = res.seed_anchors();
        intent_res = Some(res);
        plan_slice_from_seeds(head, coord.policy(), &req, seeds)
    } else {
        plan_slice(head, coord.policy(), &req)
    };
    let projected = project_slice(
        head,
        &plan,
        "preview",
        coord.current_lsn(),
        SliceMode::Interactive,
    );
    let (v_nodes, v_edges) = build_visual_subgraph(head, &plan);
    Json(json!({
        "plan": plan,
        "intent": intent_res,
        "rendered": projected.document.render(),
        "blocks": projected.document.blocks,
        "graph": { "nodes": v_nodes, "edges": v_edges }
    }))
}

async fn api_undo(State(state): State<UiState>, Path(tx_id): Path<String>) -> Json<Value> {
    let Ok(mut coord) = state.coord.lock() else {
        return Json(json!({ "error": "lock poisoned" }));
    };
    match coord.undo(&tx_id, false) {
        Ok(res) => Json(json!({ "ok": true, "result": res })),
        Err(e) => Json(json!({ "ok": false, "error": e.to_string() })),
    }
}

async fn api_events(State(state): State<UiState>) -> impl IntoResponse {
    state.viewers.arrived();
    let stream = async_stream_events(state);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn async_stream_events(
    state: UiState,
) -> impl tokio_stream::Stream<Item = Result<Event, Infallible>> {
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut last_seq = 0u64;
        loop {
            let new_events = {
                match state.coord.lock() {
                    Ok(c) => c
                        .events()
                        .iter()
                        .filter(|e| e.seq > last_seq)
                        .cloned()
                        .collect::<Vec<_>>(),
                    Err(_) => break,
                }
            };
            for ev in new_events {
                last_seq = ev.seq;
                let payload = serde_json::to_string(&ev).unwrap_or_default();
                if sender
                    .send(Ok(Event::default().data(payload)))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(receiver)
}

/// Extracts the interactive layered subgraph (nodes + semantic edges) for a [`SlicePlan`].
#[must_use]
pub fn build_visual_subgraph(
    graph: &PolyglotGraph,
    plan: &SlicePlan,
) -> (Vec<VisualSliceNode>, Vec<VisualSliceEdge>) {
    let mut nodes = Vec::new();
    let mut included = HashSet::new();
    let mut anchor_to_id = std::collections::HashMap::new();

    for entry in &plan.entries {
        included.insert(entry.anchor.clone());
        anchor_to_id.insert(entry.anchor.clone(), entry.id.clone());
        let gn = graph.nodes.get(&entry.anchor);
        let kind_str = gn
            .map(|n| format!("{:?}", n.kind))
            .unwrap_or_else(|| "Symbol".to_owned());
        let reason_str = entry.reason.to_string();
        let layer = match reason_str.as_str() {
            "target" => 0,
            "callee" | "type" | "caller" => 1,
            "schema" => 2,
            "policy" => 3,
            _ => 4,
        };
        let label = gn
            .map(|n| n.name.clone())
            .unwrap_or_else(|| entry.anchor.selector().to_owned());
        nodes.push(VisualSliceNode {
            id: entry.id.clone(),
            anchor: entry.anchor.to_string(),
            label,
            file_path: gn
                .map(|n| n.file_path.clone())
                .unwrap_or_else(|| entry.anchor.path().to_owned()),
            kind: kind_str,
            reason: reason_str,
            access_mode: entry.access_mode.to_string(),
            token_cost: entry.token_cost,
            layer,
        });
    }

    let mut edges = Vec::new();
    let mut seen_edges = HashSet::new();
    for entry in &plan.entries {
        if let Some(fwd) = graph.forward.get(&entry.anchor) {
            for e in fwd.iter() {
                if included.contains(&e.to) {
                    if let (Some(from_id), Some(to_id)) =
                        (anchor_to_id.get(&e.from), anchor_to_id.get(&e.to))
                    {
                        let key = (from_id.clone(), to_id.clone(), format!("{:?}", e.kind));
                        if seen_edges.insert(key.clone()) {
                            edges.push(VisualSliceEdge {
                                from: key.0,
                                to: key.1,
                                kind: key.2,
                            });
                        }
                    }
                }
            }
        }
    }

    (nodes, edges)
}

/// Renders a zero-CDN, offline, screenshot-worthy interactive HTML vertical-slice report
/// with an interactive layered SVG cross-layer dependency graph (`facet slice --html <out.html>`).
#[must_use]
pub fn render_standalone_slice_html(
    target: &str,
    graph: &PolyglotGraph,
    plan: &SlicePlan,
    rendered_ir: &str,
) -> String {
    let (v_nodes, v_edges) = build_visual_subgraph(graph, plan);
    let graph_json = serde_json::to_string(&json!({
        "nodes": v_nodes,
        "edges": v_edges,
        "predicates": plan.predicates.iter().map(ToString::to_string).collect::<Vec<_>>(),
    }))
    .unwrap_or_else(|_| "{}".to_owned())
    .replace("</", "<\\/");

    let escaped_target = html_escape(target);
    let escaped_ir = html_escape(rendered_ir);
    let ratio = if plan.tokens_used > 0 {
        plan.physical_tokens_total as f64 / plan.tokens_used as f64
    } else {
        1.0
    };
    let cut_pct = if plan.physical_tokens_total > 0 {
        ((1.0 - (plan.tokens_used as f64 / plan.physical_tokens_total as f64)) * 100.0).max(0.0)
    } else {
        0.0
    };
    let slice_bar_pct = if plan.physical_tokens_total > 0 {
        ((plan.tokens_used as f64 / plan.physical_tokens_total as f64) * 100.0).clamp(2.0, 100.0)
    } else {
        100.0
    };

    format!(
        r###"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Facet Vertical Slice — {escaped_target}</title>
<style>
  :root {{ --bg:#07080c; --panel:#0f1118; --panel2:#141722; --border:#232838; --text:#f4f4f7; --muted:#94a3b8; --cyan:#38bdf8; --indigo:#818cf8; --amber:#f59e0b; --rose:#f43f5e; --emerald:#10b981; }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; background:radial-gradient(circle at 18% 0%, rgba(16,185,129,0.09), transparent 45%), radial-gradient(circle at 85% 0%, rgba(56,189,248,0.08), transparent 42%), var(--bg); color:var(--text); padding:26px; }}
  .wrap {{ max-width:1440px; margin:0 auto; }}
  .hdr {{ display:flex; justify-content:space-between; align-items:center; gap:16px; border-bottom:1px solid var(--border); padding-bottom:18px; margin-bottom:20px; flex-wrap:wrap; }}
  .title {{ font-size:20px; font-weight:800; letter-spacing:-0.01em; display:flex; align-items:center; gap:10px; }}
  .dot {{ width:10px; height:10px; border-radius:50%; background:var(--emerald); box-shadow:0 0 14px var(--emerald); }}
  .badge {{ background:rgba(16,185,129,0.14); border:1px solid rgba(16,185,129,0.35); color:#6ee7b7; padding:6px 14px; border-radius:999px; font-weight:700; font-size:13px; }}
  .kpis {{ display:grid; grid-template-columns:repeat(4,1fr); gap:12px; margin-bottom:18px; }}
  .card {{ background:var(--panel); border:1px solid var(--border); border-radius:14px; padding:16px; }}
  .k {{ font-size:11px; color:var(--muted); text-transform:uppercase; letter-spacing:0.08em; }}
  .v {{ font-size:24px; font-weight:800; margin-top:4px; }}
  .meter {{ margin-top:10px; height:8px; background:#1c2130; border-radius:999px; overflow:hidden; }}
  .meter-fill {{ height:100%; background:linear-gradient(90deg, var(--emerald), var(--cyan)); border-radius:999px; }}
  .canvas-card {{ background:var(--panel); border:1px solid var(--border); border-radius:14px; padding:16px; margin-bottom:18px; }}
  .legend {{ display:flex; gap:14px; flex-wrap:wrap; font-size:12px; color:var(--muted); margin-bottom:10px; }}
  .legend span {{ display:inline-flex; align-items:center; gap:6px; }}
  .sw {{ width:10px; height:10px; border-radius:3px; display:inline-block; }}
  svg#sliceGraph {{ width:100%; min-height:360px; background:#090b11; border:1px solid #1b2030; border-radius:10px; display:block; }}
  .node-box {{ cursor:pointer; transition:opacity 0.15s; }}
  .node-box:hover rect {{ stroke-width:2.2; }}
  .inspector {{ margin-top:10px; font-size:12.5px; color:var(--muted); display:flex; justify-content:space-between; flex-wrap:wrap; gap:8px; }}
  .pred-pill {{ display:inline-block; background:rgba(56,189,248,0.12); border:1px solid rgba(56,189,248,0.3); color:#7dd3fc; padding:2px 9px; border-radius:999px; font-size:11px; margin:2px; font-family:ui-monospace, monospace; }}
  pre {{ background:#090b11; border:1px solid var(--border); border-radius:12px; padding:18px; overflow:auto; max-height:560px; font-size:12.5px; line-height:1.55; color:#e2e8f0; }}
  code {{ color:#a7f3d0; font-family:ui-monospace, SFMono-Regular, Menlo, monospace; }}
</style>
</head>
<body>
<div class="wrap">
  <div class="hdr">
    <div class="title"><span class="dot"></span> Facet Vertical Slice &middot; <code>{escaped_target}</code></div>
    <span class="badge">{ratio:.1}x denser &middot; {cut_pct:.1}% noise cut</span>
  </div>
  <div class="kpis">
    <div class="card"><div class="k">Physical Footprint</div><div class="v" style="color:var(--cyan);">{files} files</div><div style="font-size:12px;color:var(--muted);margin-top:2px;">{lines} lines &middot; ~{raw_tok} raw tokens</div></div>
    <div class="card"><div class="k">Projected Virtual Slice</div><div class="v" style="color:var(--emerald);">{slice_tok} tok</div><div class="meter"><div class="meter-fill" style="width:{slice_bar_pct:.1}%;"></div></div></div>
    <div class="card"><div class="k">Addressable CST Anchors</div><div class="v" style="color:var(--indigo);">{anchors}</div><div style="font-size:12px;color:var(--muted);margin-top:2px;">Strictly budgeted &amp; lossless</div></div>
    <div class="card"><div class="k">Cahill SSI Predicates</div><div class="v" style="color:var(--amber);">{preds}</div><div style="font-size:12px;color:var(--muted);margin-top:2px;">SIREAD write-skew guards</div></div>
  </div>
  <div class="canvas-card">
    <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px;flex-wrap:wrap;gap:8px;">
      <strong style="font-size:13px;letter-spacing:0.06em;text-transform:uppercase;color:var(--muted);">Interactive Cross-Layer Dependency Graph (Click any node)</strong>
      <div class="legend">
        <span><i class="sw" style="background:var(--cyan)"></i>Route / Target</span>
        <span><i class="sw" style="background:var(--indigo)"></i>Service / Type</span>
        <span><i class="sw" style="background:var(--amber)"></i>Folded SQL [writable:additive]</span>
        <span><i class="sw" style="background:var(--rose)"></i>Forced RLS [readonly:policy]</span>
        <span><i class="sw" style="background:var(--emerald)"></i>i18n / Tests</span>
      </div>
    </div>
    <svg id="sliceGraph"></svg>
    <div class="inspector">
      <div id="nodeDetail">Click a node above to inspect its anchor URI, access mode, and token footprint.</div>
      <div id="predList"></div>
    </div>
  </div>
  <div class="card">
    <div class="k" style="margin-bottom:10px;">Projected Bidirectional Slice IR</div>
    <pre id="irDoc">{escaped_ir}</pre>
  </div>
</div>
<script>
const GRAPH = {graph_json};
(function renderLayeredSvg() {{
  const svg = document.getElementById('sliceGraph');
  const preds = document.getElementById('predList');
  (GRAPH.predicates || []).forEach(p => {{
    const s = document.createElement('span');
    s.className = 'pred-pill';
    s.textContent = 'SIREAD ' + p;
    preds.appendChild(s);
  }});
  const layers = [[], [], [], [], []];
  (GRAPH.nodes || []).forEach(n => layers[Math.min(4, n.layer || 0)].push(n));
  const activeCols = layers.map((arr, i) => ({{ idx: i, nodes: arr }})).filter(c => c.nodes.length > 0);
  const colW = 245, gapX = 36, padX = 28, padY = 42, rowH = 54;
  const maxRows = Math.max(1, ...activeCols.map(c => c.nodes.length));
  const width = Math.max(920, padX * 2 + activeCols.length * colW + Math.max(0, activeCols.length - 1) * gapX);
  const height = Math.max(340, padY + maxRows * rowH + 30);
  svg.setAttribute('viewBox', `0 0 ${{width}} ${{height}}`);
  const colors = ['#38bdf8', '#818cf8', '#f59e0b', '#f43f5e', '#10b981'];
  const colTitles = ['TARGET / ROUTE', 'SERVICES & TYPES', 'FOLDED SQL', 'FORCED RLS SHIELD', 'I18N & TESTS'];
  const pos = {{}};
  let out = '<defs><marker id="arr" viewBox="0 0 10 10" refX="8" refY="5" markerWidth="6" markerHeight="6" orient="auto-start-reverse"><path d="M 0 1 L 10 5 L 0 9 z" fill="#475569"/></marker></defs>';
  activeCols.forEach((col, ci) => {{
    const x = padX + ci * (colW + gapX);
    out += `<text x="${{x}}" y="22" fill="${{colors[col.idx]}}" font-size="11" font-weight="700" letter-spacing="1">${{colTitles[col.idx]}}</text>`;
    col.nodes.forEach((n, ri) => {{
      const y = padY + ri * rowH;
      pos[n.id] = {{ x, y, cx: x + colW / 2, cy: y + 21, right: x + colW, left: x }};
    }});
  }});
  (GRAPH.edges || []).forEach(e => {{
    const a = pos[e.from], b = pos[e.to];
    if (!a || !b) return;
    const x1 = a.right, y1 = a.cy, x2 = b.left, y2 = b.cy;
    const mx = (x1 + x2) / 2;
    const stroke = e.kind === 'GovernsTable' ? '#f43f5e' : (e.kind === 'QueriesTable' ? '#f59e0b' : (e.kind === 'UsesI18nKey' ? '#10b981' : '#475569'));
    out += `<path d="M ${{x1}} ${{y1}} C ${{mx}} ${{y1}}, ${{mx}} ${{y2}}, ${{x2}} ${{y2}}" fill="none" stroke="${{stroke}}" stroke-opacity="0.65" stroke-width="1.6" marker-end="url(#arr)"/>`;
  }});
  activeCols.forEach((col) => {{
    col.nodes.forEach((n) => {{
      const p = pos[n.id];
      const stroke = colors[col.idx];
      const shortLbl = n.label.length > 26 ? n.label.slice(0, 24) + '..' : n.label;
      const lock = n.access_mode === 'readonly:policy' ? '🔒 ' : '';
      out += `<g class="node-box" data-id="${{n.id}}" onclick="selectNode('${{n.id}}')">
        <rect x="${{p.x}}" y="${{p.y}}" width="${{colW}}" height="42" rx="8" fill="#131722" stroke="${{stroke}}" stroke-width="1.2"/>
        <text x="${{p.x + 10}}" y="${{p.y + 18}}" fill="#f8fafc" font-size="12" font-weight="700">${{lock}}${{shortLbl.replace(/</g,'&lt;')}}</text>
        <text x="${{p.x + 10}}" y="${{p.y + 33}}" fill="#94a3b8" font-size="10">${{n.id}} &middot; ${{n.access_mode}} &middot; ${{n.token_cost}} tok</text>
      </g>`;
    }});
  }});
  svg.innerHTML = out;
}})();
window.selectNode = function(id) {{
  const n = (GRAPH.nodes || []).find(x => x.id === id);
  if (!n) return;
  document.getElementById('nodeDetail').innerHTML =
    `<strong>${{n.id}}</strong> &middot; <code>${{n.anchor}}</code> &middot; <span style="color:#6ee7b7">${{n.access_mode}}</span> &middot; ${{n.token_cost}} tokens`;
}};
</script>
</body>
</html>"###,
        files = plan.physical_files_touched,
        lines = plan.physical_lines_total,
        raw_tok = plan.physical_tokens_total,
        slice_tok = plan.tokens_used,
        anchors = plan.entries.len(),
        preds = plan.predicates.len()
    )
}

/// Renders a zero-CDN, shareable interactive HTML repository coupling & compression scorecard
/// for `facet bench --html <out.html>`.
#[must_use]
pub fn render_standalone_bench_html(
    report: &BenchReport,
    elapsed_s: f64,
    cache_label: &str,
) -> String {
    let repo_escaped = html_escape(&report.repo_name);
    let md_summary = render_bench_markdown(report, elapsed_s, cache_label);
    let md_json = serde_json::to_string(&md_summary)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/");
    let max_ratio = report
        .top_entrypoints
        .iter()
        .map(|e| e.compression_ratio)
        .fold(1.0_f64, f64::max);

    let mut rows_html = String::new();
    for (idx, ep) in report.top_entrypoints.iter().enumerate() {
        let bar_pct = ((ep.compression_ratio / max_ratio) * 100.0).clamp(4.0, 100.0);
        let mut tags = String::new();
        if ep.has_sql {
            tags.push_str("<span class=\"tag t-sql\">+SQL</span>");
        }
        if ep.has_rls {
            tags.push_str("<span class=\"tag t-rls\">+RLS</span>");
        }
        if ep.has_i18n {
            tags.push_str("<span class=\"tag t-i18n\">+i18n</span>");
        }
        if ep.has_tests {
            tags.push_str("<span class=\"tag t-test\">+tests</span>");
        }
        rows_html.push_str(&format!(
            r#"<div class="ep-row" data-sql="{has_sql}" data-rls="{has_rls}" data-i18n="{has_i18n}">
  <div class="ep-top">
    <div class="ep-name"><span class="rank">#{rank}</span> <code>{target}</code> {tags}</div>
    <div class="ep-stat">{files} files ({raw} tok) &rarr; <strong>{slice} tok</strong> <span class="ratio">{ratio:.1}x</span></div>
  </div>
  <div class="bar-bg"><div class="bar-fg" style="width:{bar_pct:.1}%;"></div></div>
</div>"#,
            has_sql = ep.has_sql,
            has_rls = ep.has_rls,
            has_i18n = ep.has_i18n,
            rank = idx + 1,
            target = html_escape(&ep.target),
            files = ep.physical_files,
            raw = ep.physical_tokens,
            slice = ep.slice_tokens,
            ratio = ep.compression_ratio,
        ));
    }

    let hotspots_html: String = report
        .swarm_hotspots
        .iter()
        .map(|(path, count)| {
            format!(
                "<div class=\"hs\"><code>{}</code><span class=\"hs-cnt\">{} symbols</span></div>",
                html_escape(path),
                count
            )
        })
        .collect();

    format!(
        r###"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width, initial-scale=1" />
<title>Facet Benchmark Scorecard — {repo_escaped}</title>
<style>
  :root {{ --bg:#07080c; --panel:#0f1118; --border:#232838; --text:#f4f4f7; --muted:#94a3b8; --emerald:#10b981; --cyan:#38bdf8; --amber:#f59e0b; --rose:#f43f5e; --indigo:#818cf8; }}
  * {{ box-sizing:border-box; }}
  body {{ margin:0; font-family: ui-sans-serif, system-ui, -apple-system, sans-serif; background:radial-gradient(circle at 15% 0%, rgba(16,185,129,0.11), transparent 45%), radial-gradient(circle at 85% 5%, rgba(56,189,248,0.09), transparent 40%), var(--bg); color:var(--text); padding:28px; }}
  .wrap {{ max-width:1280px; margin:0 auto; }}
  .hero {{ display:flex; justify-content:space-between; align-items:flex-end; gap:16px; border-bottom:1px solid var(--border); padding-bottom:18px; margin-bottom:22px; flex-wrap:wrap; }}
  h1 {{ margin:0; font-size:24px; font-weight:800; letter-spacing:-0.02em; }}
  .sub {{ font-size:13px; color:var(--muted); margin-top:6px; }}
  .btn {{ background:var(--emerald); color:#042f1c; border:none; border-radius:9px; padding:9px 15px; font-weight:700; cursor:pointer; font-size:13px; }}
  .btn.ghost {{ background:#151926; color:var(--text); border:1px solid var(--border); padding:5px 11px; font-size:12px; }}
  .btn.ghost.active {{ border-color:var(--emerald); color:#6ee7b7; }}
  .kpis {{ display:grid; grid-template-columns:repeat(5, 1fr); gap:12px; margin-bottom:20px; }}
  .card {{ background:var(--panel); border:1px solid var(--border); border-radius:14px; padding:16px; }}
  .k {{ font-size:11px; color:var(--muted); text-transform:uppercase; letter-spacing:0.08em; }}
  .v {{ font-size:26px; font-weight:800; margin-top:4px; }}
  .grid {{ display:grid; grid-template-columns:1.65fr 1fr; gap:16px; }}
  .ep-row {{ margin-bottom:14px; }}
  .ep-top {{ display:flex; justify-content:space-between; gap:10px; font-size:12.5px; margin-bottom:6px; flex-wrap:wrap; }}
  .rank {{ color:var(--muted); font-weight:700; margin-right:4px; }}
  code {{ color:#a7f3d0; font-family:ui-monospace, SFMono-Regular, Menlo, monospace; }}
  .ratio {{ display:inline-block; background:rgba(16,185,129,0.16); color:#6ee7b7; padding:1px 7px; border-radius:999px; font-weight:700; margin-left:6px; }}
  .bar-bg {{ height:7px; background:#191e2c; border-radius:999px; overflow:hidden; }}
  .bar-fg {{ height:100%; background:linear-gradient(90deg, var(--emerald), var(--cyan)); border-radius:999px; }}
  .tag {{ display:inline-block; font-size:10.5px; font-weight:700; padding:1px 7px; border-radius:999px; margin-left:4px; }}
  .t-sql {{ background:rgba(245,158,11,0.16); color:#fcd34d; }}
  .t-rls {{ background:rgba(244,63,94,0.18); color:#fda4af; }}
  .t-i18n {{ background:rgba(16,185,129,0.16); color:#6ee7b7; }}
  .t-test {{ background:rgba(129,140,248,0.18); color:#c7d2fe; }}
  .hs {{ display:flex; justify-content:space-between; padding:9px 0; border-bottom:1px solid #1a1f2e; font-size:12.5px; gap:10px; }}
  .hs:last-child {{ border-bottom:none; }}
  .hs-cnt {{ color:#fda4af; font-weight:700; white-space:nowrap; }}
</style>
</head>
<body>
<div class="wrap">
  <div class="hero">
    <div>
      <h1>Facet Repository Scorecard &middot; {repo_escaped}</h1>
      <div class="sub">{loc} LOC &middot; {files} files &middot; {syms} addressable CST symbols &middot; indexed in {elapsed_s:.2}s ({cache_label})</div>
    </div>
    <button class="btn" onclick="copyMd()">Copy Markdown Scorecard</button>
  </div>
  <div class="kpis">
    <div class="card"><div class="k">Avg Slice Compression</div><div class="v" style="color:var(--emerald);">{avg_ratio:.1}x</div><div class="sub">{avg_raw} &rarr; {avg_slice} tok</div></div>
    <div class="card"><div class="k">Vertical File Fold</div><div class="v" style="color:var(--cyan);">{avg_files:.1} &rarr; 1</div><div class="sub">coupled files per slice</div></div>
    <div class="card"><div class="k">Folded SQL Tables</div><div class="v" style="color:var(--amber);">{sql_tables}</div><div class="sub">from {sql_migs} migrations</div></div>
    <div class="card"><div class="k">Forced RLS Shields</div><div class="v" style="color:var(--rose);">{rls}</div><div class="sub">[readonly:policy] locked</div></div>
    <div class="card"><div class="k">Index Latency</div><div class="v" style="color:var(--indigo);">{elapsed_s:.2}s</div><div class="sub">{cache_label}</div></div>
  </div>
  <div class="grid">
    <div class="card">
      <div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:14px;flex-wrap:wrap;gap:8px;">
        <div class="k">Top Vertical Slices</div>
        <div style="display:flex;gap:6px;">
          <button class="btn ghost active" onclick="filterEps('all', this)">All</button>
          <button class="btn ghost" onclick="filterEps('sql', this)">+SQL</button>
          <button class="btn ghost" onclick="filterEps('rls', this)">+RLS</button>
          <button class="btn ghost" onclick="filterEps('i18n', this)">+i18n</button>
        </div>
      </div>
      {rows_html}
    </div>
    <div class="card">
      <div class="k" style="margin-bottom:10px;">Swarm Contention Hotspots</div>
      <div style="font-size:12px;color:var(--muted);margin-bottom:12px;">High-fanout physical files where concurrent agents collide on raw file edits without Facet AST-level Cahill SSI:</div>
      {hotspots_html}
    </div>
  </div>
</div>
<script>
const MD = {md_json};
window.copyMd = function() {{
  navigator.clipboard?.writeText(MD).then(() => alert('Copied GitHub Markdown scorecard!'));
}};
window.filterEps = function(mode, btn) {{
  document.querySelectorAll('.btn.ghost').forEach(b => b.classList.remove('active'));
  btn.classList.add('active');
  document.querySelectorAll('.ep-row').forEach(el => {{
    if (mode === 'all') el.style.display = '';
    else el.style.display = el.dataset[mode] === 'true' ? '' : 'none';
  }});
}};
</script>
</body>
</html>"###,
        loc = report.total_lines,
        files = report.total_files,
        syms = report.total_symbols,
        avg_ratio = report.avg_compression_ratio,
        avg_raw = report.avg_physical_tokens,
        avg_slice = report.avg_slice_tokens,
        avg_files = report.avg_coupled_files,
        sql_tables = report.sql_tables,
        sql_migs = report.sql_migrations,
        rls = report.rls_policies,
    )
}

/// Formats a ready-to-paste GitHub Markdown scorecard for `facet bench --markdown`.
#[must_use]
pub fn render_bench_markdown(report: &BenchReport, elapsed_s: f64, cache_label: &str) -> String {
    let mut out = format!(
        "### Facet Benchmark — `{}` ({} LOC · {} files · {} symbols · {:.2}s `{}`)\n\n\
| Metric | Raw Physical Files | Facet Virtual Slices | Delta |\n\
| --- | --- | --- | --- |\n\
| Avg coupled files / target | {:.1} files | **1 slice** | Vertical fold |\n\
| Avg context tokens / target | {} tok | **{} tok** | **{:.1}x denser** |\n\
| Folded PostgreSQL / RLS | {} migrations | **{} tables · {} RLS policies** | `[readonly:policy]` enforced |\n",
        report.repo_name,
        report.total_lines,
        report.total_files,
        report.total_symbols,
        elapsed_s,
        cache_label,
        report.avg_coupled_files,
        report.avg_physical_tokens,
        report.avg_slice_tokens,
        report.avg_compression_ratio,
        report.sql_migrations,
        report.sql_tables,
        report.rls_policies
    );

    if !report.top_entrypoints.is_empty() {
        out.push_str("\n| Top Vertical Slice | Raw Footprint | Facet Slice | Compression | Layers |\n| --- | --- | --- | --- | --- |\n");
        for ep in &report.top_entrypoints {
            let mut layers = Vec::new();
            if ep.has_sql {
                layers.push("+SQL");
            }
            if ep.has_rls {
                layers.push("+RLS");
            }
            if ep.has_i18n {
                layers.push("+i18n");
            }
            if ep.has_tests {
                layers.push("+tests");
            }
            out.push_str(&format!(
                "| `{}` | {} files ({} tok) | **{} tok** | **{:.1}x** | {} |\n",
                ep.target,
                ep.physical_files,
                ep.physical_tokens,
                ep.slice_tokens,
                ep.compression_ratio,
                if layers.is_empty() {
                    "-".to_owned()
                } else {
                    layers.join(" ")
                }
            ));
        }
    }
    out
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::{build_of, BenchCache};
    use facet_graph::query::run_repo_benchmark;
    use facet_graph::PolyglotGraph;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::cell::Cell;
    use std::collections::BTreeMap;

    #[test]
    fn a_build_is_named_after_what_it_carries() {
        let named = build_of(&["<page>", "script()"]);
        assert_eq!(named, build_of(&["<page>", "script()"]));
        assert_eq!(named.len(), 16, "{named}");
        // A change to a page or to the script gives the build another name.
        assert_ne!(named, build_of(&["<page>", "script(1)"]));
        assert_ne!(named, build_of(&["<page >", "script()"]));
        // So does text that moves from one part to the next.
        assert_ne!(named, build_of(&["<page>s", "cript()"]));
    }

    #[test]
    fn the_benchmark_is_measured_once_for_each_state_of_the_repository() {
        let mut files = BTreeMap::new();
        files.insert(
            "src/a.ts".to_owned(),
            "export function alpha(): number { return 1; }\n".to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let measured = Cell::new(0);
        let measure = || {
            measured.set(measured.get() + 1);
            run_repo_benchmark(&graph, &policy, 10)
        };
        let mut kept = BenchCache::default();

        let first = kept.at_lsn(4, measure);
        let again = kept.at_lsn(4, measure);
        assert_eq!(measured.get(), 1);
        assert_eq!(again.repo_name, first.repo_name);

        // The repository moved: what was measured is out of date, and stays so going back.
        kept.at_lsn(5, measure);
        assert_eq!(measured.get(), 2);
        kept.at_lsn(4, measure);
        assert_eq!(measured.get(), 3);
        kept.at_lsn(4, measure);
        assert_eq!(measured.get(), 3);
    }
}
