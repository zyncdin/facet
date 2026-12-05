//! The HUD serves source code and can undo commits. A web page the developer happens to have
//! open must not be able to read it or trigger an undo.

use facet_graph::PolyglotGraph;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Starts the HUD on an ephemeral loopback port and returns that port.
async fn start_hud() -> u16 {
    let mut files = BTreeMap::new();
    files.insert(
        "src/a.ts".to_owned(),
        "export function alpha(): number { return 1; }\n".to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("local addr").port();
    tokio::spawn(async move {
        let _ = facet_ui::serve_ui_on(listener, coord).await;
    });
    port
}

/// Sends one raw HTTP/1.1 request and returns the response status code.
async fn status_of(port: u16, method: &str, path: &str, headers: &[(&str, String)]) -> u16 {
    let mut raw = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: 0\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("\r\n");

    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect");
    stream.write_all(raw.as_bytes()).await.expect("write");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.expect("read");
    let text = String::from_utf8_lossy(&response);
    text.split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status line in response: {text}"))
}

fn local_host(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

#[tokio::test]
async fn undo_from_the_hud_page_itself_is_accepted() {
    let port = start_hud().await;
    let status = status_of(
        port,
        "POST",
        "/api/undo/tx_unknown",
        &[
            ("Host", local_host(port)),
            ("Origin", format!("http://127.0.0.1:{port}")),
            ("X-Facet-HUD", "1".to_owned()),
        ],
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn undo_without_the_hud_header_is_refused() {
    let port = start_hud().await;
    let status = status_of(
        port,
        "POST",
        "/api/undo/tx_unknown",
        &[("Host", local_host(port))],
    )
    .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn undo_from_another_origin_is_refused() {
    let port = start_hud().await;
    let status = status_of(
        port,
        "POST",
        "/api/undo/tx_unknown",
        &[
            ("Host", local_host(port)),
            ("Origin", "http://evil.example".to_owned()),
            ("X-Facet-HUD", "1".to_owned()),
        ],
    )
    .await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn requests_addressed_to_a_foreign_host_name_are_refused() {
    let port = start_hud().await;
    let rebound = status_of(
        port,
        "GET",
        "/api/state",
        &[("Host", format!("evil.example:{port}"))],
    )
    .await;
    assert_eq!(rebound, 403);

    let direct = status_of(port, "GET", "/api/state", &[("Host", local_host(port))]).await;
    assert_eq!(direct, 200);

    let by_name = status_of(
        port,
        "GET",
        "/api/state",
        &[("Host", format!("localhost:{port}"))],
    )
    .await;
    assert_eq!(by_name, 200);
}
