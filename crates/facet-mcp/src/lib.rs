//! Model Context Protocol (2026-07-28 revision) server for Facet over **stdio**
//! and **Streamable HTTP** (`axum`), exposing typed `outputSchema` / `structuredContent`,
//! stateless `server/discover`, resources, and `subscriptions/listen`.

// The tool catalog in `schemas.rs` is one large `json!` literal.
#![recursion_limit = "512"]

pub mod daemon;
mod http;
pub mod schemas;
pub mod server;
pub mod session;
mod tasks;

pub use daemon::{
    connect_daemon, daemon_info_path, daemon_registry_dir, daemon_request, probe_daemon,
    read_daemon_info, run_daemon, run_stdio_proxy, stop_all_daemons, DaemonInfo, DaemonOptions,
};
pub use http::{serve_http, serve_http_on};
pub use server::{serve_lines, serve_stdio, FacetMcpHandler, UiStarter};
pub use session::SessionCtx;
