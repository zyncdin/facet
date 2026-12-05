//! The city view draws the repository from two answers: every file with its size, and for one
//! file what it holds and what it is linked to.

use facet_core::SliceMode;
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const BILLING: &str = "export function charge(amount: number): number {\n  return amount;\n}\n";
const CHECKOUT: &str = concat!(
    "import { charge } from \"./billing\";\n",
    "\n",
    "export function checkout(total: number): number {\n",
    "  return charge(total);\n",
    "}\n",
);

/// Starts the HUD for a two-file repository and returns its port and its coordinator.
async fn start_hud() -> (u16, Arc<Mutex<MvccCoordinator>>) {
    let mut files = BTreeMap::new();
    files.insert("src/billing.ts".to_owned(), BILLING.to_owned());
    files.insert("src/checkout.ts".to_owned(), CHECKOUT.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let served = Arc::clone(&coord);
    tokio::spawn(async move {
        let _ = facet_ui::serve_ui_on(listener, served).await;
    });
    (port, coord)
}

struct Answer {
    status: u16,
    content_type: String,
    head: String,
    body: String,
}

impl Answer {
    /// What the answer's header `name` says, or nothing when it has none.
    fn header(&self, name: &str) -> String {
        self.head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

async fn get(port: u16, path: &str) -> Answer {
    let raw = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    let text = String::from_utf8_lossy(&response).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("a head and a body");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok());
    let content_type = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default();
    Answer {
        status: status.unwrap_or_else(|| panic!("no status in: {head}")),
        content_type,
        head: head.to_owned(),
        body: body.to_owned(),
    }
}

#[tokio::test]
async fn the_city_lists_every_file_with_its_size() {
    let (port, _coord) = start_hud().await;

    let city = get(port, "/api/city").await;
    assert_eq!(city.status, 200);
    let city = city.json();

    let files = city["files"].as_array().expect("files");
    let paths: Vec<&str> = files
        .iter()
        .filter_map(|file| file["path"].as_str())
        .collect();
    assert_eq!(paths, ["src/billing.ts", "src/checkout.ts"]);
    assert_eq!(files[0]["lines"], 3);
    assert_eq!(files[0]["anchors"], 1, "{}", files[0]);
    assert!(files[0]["tokens"].as_u64().expect("tokens") > 0);
    assert!(files[1]["anchors"].as_u64().expect("anchors") >= 1);
    assert!(files[1]["tokens"].as_u64() > files[0]["tokens"].as_u64());
    assert!(city["repo"].is_string(), "{city}");
    assert_eq!(city["active"], json!([]));
}

#[tokio::test]
async fn a_mounted_slice_is_listed_with_its_agent() {
    let (port, coord) = start_hud().await;
    let request = SliceRequest {
        target: "charge".to_owned(),
        depth: 0,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let tx_id = {
        let mut coord = coord.lock().expect("lock");
        let tx = coord.mount(&request, "agent-a", SliceMode::Interactive);
        tx.expect("mount").tx_id.clone()
    };

    let city = get(port, "/api/city").await.json();

    assert_eq!(
        city["active"],
        json!([{ "tx_id": tx_id, "agent_id": "agent-a", "target": "charge", "staged": false }])
    );
}

#[tokio::test]
async fn a_file_says_what_it_holds_and_what_it_is_linked_to() {
    let (port, _coord) = start_hud().await;

    let billing = get(port, "/api/city/file?path=src/billing.ts").await.json();
    let names: Vec<&str> = billing["symbols"]
        .as_array()
        .expect("symbols")
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect();
    assert_eq!(names, ["charge"]);
    assert_eq!(billing["symbols"][0]["kind"], "function");
    assert_eq!(billing["uses"], json!([]));
    assert_eq!(billing["used_by"], json!(["src/checkout.ts"]));

    let checkout = get(port, "/api/city/file?path=src/checkout.ts")
        .await
        .json();
    assert_eq!(checkout["uses"], json!(["src/billing.ts"]));
    assert_eq!(checkout["used_by"], json!([]));

    let missing = get(port, "/api/city/file?path=src/none.ts").await.json();
    assert!(missing["error"].is_string(), "{missing}");
}

#[tokio::test]
async fn the_city_is_the_first_page_and_the_classic_view_stays_reachable() {
    let (port, _coord) = start_hud().await;

    let city = get(port, "/").await;
    assert_eq!(city.status, 200);
    assert!(
        city.content_type.starts_with("text/html"),
        "{}",
        city.content_type
    );
    assert!(city.body.contains("src=\"/assets/city.js?v="));

    let script = get(port, "/assets/city.js").await;
    assert_eq!(script.status, 200);
    assert!(
        script.content_type.starts_with("text/javascript"),
        "{}",
        script.content_type
    );
    assert!(script.body.len() > 100_000, "{} bytes", script.body.len());

    let classic = get(port, "/hud").await;
    assert_eq!(classic.status, 200);
    assert!(classic.body.contains("FACET LIVE HUD"));
    assert!(
        classic.body.contains("href=\"/\""),
        "the classic view links back to the city"
    );
}

#[tokio::test]
async fn a_browser_is_told_to_keep_no_copy_of_a_page_or_of_the_state() {
    let (port, _coord) = start_hud().await;

    // A browser shows the copy it kept when a tab is restored or the Back button is used.
    // After an upgrade that copy is the page of the Facet that was replaced, and a copy of
    // the state is the repository as it was.
    for path in [
        "/",
        "/hud",
        "/api/city",
        "/api/city/file?path=src/billing.ts",
        "/api/state",
    ] {
        let answer = get(port, path).await;
        assert_eq!(answer.status, 200, "{path}");
        assert_eq!(answer.header("cache-control"), "no-store", "{path}");
    }

    // A font says itself how long it holds, and is left to.
    let font = get(port, "/assets/fonts/barlow-400.woff2").await;
    assert_eq!(font.header("cache-control"), "public, max-age=86400");
}

#[tokio::test]
async fn a_page_runs_the_script_of_the_facet_that_served_it() {
    let (port, _coord) = start_hud().await;

    let build = get(port, "/api/city").await.json()["build"]
        .as_str()
        .expect("the build of what is served")
        .to_owned();
    assert!(build.len() >= 8, "{build}");

    // The page names the script by that build, so a script kept from another build of Facet
    // is never the one it runs.
    let page = get(port, "/").await;
    let script = format!("/assets/city.js?v={build}");
    assert!(
        page.body.contains(&format!("src=\"{script}\"")),
        "the page does not ask for {script}"
    );

    // What is asked for by its build never changes, and may be kept for good.
    let own = get(port, &script).await;
    assert_eq!(own.status, 200);
    let kept = own.header("cache-control");
    assert!(kept.contains("immutable"), "{kept}");
    // Asked for under another build's name, or under none, the answer is this build's script
    // and not the one the name stands for: it is not to be kept.
    for other in ["/assets/city.js?v=0000000000000000", "/assets/city.js"] {
        let answer = get(port, other).await;
        assert_eq!(answer.status, 200, "{other}");
        assert_eq!(answer.header("cache-control"), "no-store", "{other}");
    }
}

#[tokio::test]
async fn the_page_brings_its_own_typeface() {
    let (port, _coord) = start_hud().await;

    // The HUD asks nothing of the network: its fonts come from the binary too.
    let city = get(port, "/").await;
    for name in [
        "barlow-400",
        "barlow-500",
        "barlow-600",
        "barlow-semi-condensed-500",
        "barlow-semi-condensed-600",
    ] {
        let path = format!("/assets/fonts/{name}.woff2");
        assert!(city.body.contains(&path), "the page does not use {path}");
        let font = get(port, &path).await;
        assert_eq!(font.status, 200, "{path}");
        assert_eq!(font.content_type, "font/woff2", "{path}");
        assert!(font.body.starts_with("wOF2"), "{path} is not a WOFF2 file");
    }
    assert!(
        !city.body.contains("https://"),
        "the page loads something from the network"
    );

    let unknown = get(port, "/assets/fonts/other.woff2").await;
    assert_eq!(unknown.status, 404);
}

#[tokio::test]
async fn a_page_that_follows_the_events_is_counted_as_a_viewer() {
    let mut files = BTreeMap::new();
    files.insert("src/billing.ts".to_owned(), BILLING.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    let viewers = facet_ui::Viewers::default();
    let counted = viewers.clone();
    tokio::spawn(async move {
        let shown_as = Some("shop".to_owned());
        let _ = facet_ui::serve_ui_watched(listener, coord, counted, shown_as).await;
    });

    // Loading the page is not watching it: only the stream of events is.
    get(port, "/").await;
    let city = get(port, "/api/city").await.json();
    assert_eq!(viewers.seen(), 0);
    // A repository that is on no disk is shown under the name it was given.
    assert_eq!(city["repo"], "shop");

    let raw = format!("GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    let mut head = [0u8; 64];
    let read = stream
        .read(&mut head)
        .await
        .expect("the head of the stream");
    assert!(String::from_utf8_lossy(&head[..read]).starts_with("HTTP/1.1 200"));
    assert_eq!(viewers.seen(), 1);
}
