//! The Streamable HTTP transport: every JSON-RPC message is its own `POST /mcp`.
//!
//! A request of the stateless revision (2026-07-28) has the headers that mirror it held to its
//! body, and a refusal is told by its HTTP status. `subscriptions/listen` is answered with an
//! event stream that stays open, and a connection dropped while a call runs stops the call. The
//! revisions that open with `initialize` are served without sessions: no session id is issued,
//! and there is no stream to `GET`.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

use crate::server::{
    FacetMcpHandler, Refusal, Reply, HANDSHAKE_REVISIONS, META_CLIENT_INFO, META_PROTOCOL_VERSION,
    NOTIFICATION_POLL_INTERVAL, STATELESS_REVISIONS,
};
use crate::session::SessionCtx;

/// JSON-RPC: the body is not JSON.
const PARSE_ERROR: i32 = -32700;
/// JSON-RPC: the body is JSON, and not a message this endpoint takes.
const INVALID_REQUEST: i32 = -32600;
/// JSON-RPC: a required part of the request is missing.
const INVALID_PARAMS: i32 = -32602;
/// JSON-RPC: the server failed while it served the request.
const INTERNAL_ERROR: i32 = -32603;
/// MCP: a header that mirrors the body is missing, or says something else than the body.
const HEADER_MISMATCH: i32 = -32020;
/// MCP: the revision the request names is not one this server speaks.
const UNSUPPORTED_VERSION: i32 = -32022;
/// The one revision whose clients could send several messages in one body. A request that
/// names no revision in a header is taken for it, as the revisions after it ask.
const BATCH_REVISION: &str = "2025-03-26";
/// How many clients are told apart by their name before the rest share one session.
const MAX_CLIENT_SESSIONS: usize = 256;

/// Runs the Streamable HTTP endpoint (`POST /mcp`) on `bind_addr`.
pub async fn serve_http(bind_addr: &str, handler: FacetMcpHandler) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("failed to bind `{bind_addr}`: {e}"))?;
    serve_http_on(listener, handler).await
}

/// Runs the Streamable HTTP endpoint (`POST /mcp`) on a listener that is already bound.
pub async fn serve_http_on(
    listener: tokio::net::TcpListener,
    handler: FacetMcpHandler,
) -> Result<(), String> {
    let addr = listener
        .local_addr()
        .map_err(|e| format!("the listener has no local address: {e}"))?;
    let endpoint = Endpoint {
        handler: handler.without_push(),
        hosts: own_hosts(addr),
        sessions: Arc::default(),
    };
    let app = Router::new()
        .route("/mcp", post(post_message))
        .with_state(endpoint);
    axum::serve(listener, app)
        .await
        .map_err(|e| format!("MCP HTTP server error: {e}"))
}

#[derive(Clone)]
struct Endpoint {
    handler: FacetMcpHandler,
    /// The host names, in lower case and without a port, that this server answers to. `None`
    /// when it is bound to a wildcard address, where the names it is reached by cannot be known.
    hosts: Option<Arc<HashSet<String>>>,
    /// The session of each client that names itself, by that name. The stateless revision has
    /// no connection to tell clients apart by; their names keep the transactions of one from
    /// being taken for another's.
    sessions: Arc<Mutex<HashMap<String, Arc<SessionCtx>>>>,
}

/// The host names a server bound to `addr` is reached by, when they can be known.
fn own_hosts(addr: SocketAddr) -> Option<Arc<HashSet<String>>> {
    if addr.ip().is_unspecified() {
        return None;
    }
    let mut hosts: HashSet<String> = ["127.0.0.1", "localhost", "[::1]"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    hosts.insert(match addr.ip() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => format!("[{v6}]"),
    });
    Some(Arc::new(hosts))
}

/// A `Host` header value in lower case and without its port (`[::1]:7421` is `[::1]`).
fn host_without_port(host: &str) -> String {
    let host = host.trim();
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    name.to_ascii_lowercase()
}

/// Sets `0` when it is dropped: the flag a call watches to learn that its caller is gone.
struct StopWhenDropped(Arc<AtomicBool>);

impl Drop for StopWhenDropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Endpoint {
    /// Whether the request comes from where this server may be called from. A browser names
    /// the page that sent a request in `Origin`: it has to be a page of this server's own
    /// address, which no page of another site is. A site whose name was pointed at this machine
    /// (DNS rebinding) is told by the `Host` it asks for, or, where the names of this server
    /// are not known, by asking for a name at all.
    fn trusts_the_sender(&self, headers: &HeaderMap) -> bool {
        let host = headers.get(HOST).and_then(|value| value.to_str().ok());
        if let Some(own) = &self.hosts {
            if !host.is_some_and(|host| own.contains(&host_without_port(host))) {
                return false;
            }
        }
        let Some(origin) = headers.get(ORIGIN) else {
            return true;
        };
        let (Ok(origin), Some(host)) = (origin.to_str(), host) else {
            return false;
        };
        let own_page = origin
            .split_once("://")
            .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host.trim()));
        let name = host_without_port(host);
        let is_an_address =
            name == "localhost" || name.trim_matches(['[', ']']).parse::<IpAddr>().is_ok();
        own_page && (self.hosts.is_some() || is_an_address)
    }

    /// The session a request is served in: its client's own when the client names itself.
    fn session_of(&self, message: &Value) -> Arc<SessionCtx> {
        let name = message
            .get("params")
            .and_then(|params| params.get("_meta"))
            .and_then(|meta| meta.get(META_CLIENT_INFO))
            .and_then(|info| info.get("name"))
            .and_then(Value::as_str);
        let (Some(name), Ok(mut sessions)) = (name, self.sessions.lock()) else {
            return self.handler.default_session();
        };
        if let Some(session) = sessions.get(name) {
            return Arc::clone(session);
        }
        if sessions.len() >= MAX_CLIENT_SESSIONS {
            return self.handler.default_session();
        }
        let session = Arc::new(SessionCtx::new());
        sessions.insert(name.to_owned(), Arc::clone(&session));
        session
    }

    /// Runs one request and answers it. When the client drops the connection first, this
    /// future is dropped with it, and the call is told to stop.
    async fn call(&self, message: Value, id: Value) -> Response {
        let caller_gone = Arc::new(AtomicBool::new(false));
        let _caller = StopWhenDropped(Arc::clone(&caller_gone));
        let handler = self.handler.cancelled_by(caller_gone);
        let session = self.session_of(&message);
        let reply =
            tokio::task::spawn_blocking(move || handler.reply_in_session(&message, &session)).await;
        match reply {
            Ok(Some(reply)) => answer(reply),
            Ok(None) => StatusCode::ACCEPTED.into_response(),
            Err(_) => failed(id),
        }
    }

    /// Answers the batch of messages a client of revision 2025-03-26 sent in one body.
    async fn answer_batch(&self, batch: Value) -> Response {
        let handler = self.handler.clone();
        let session = self.handler.default_session();
        let answers = tokio::task::spawn_blocking(move || {
            handler.handle_message_in_session(&batch, &session)
        })
        .await;
        match answers {
            Ok(Some(answers)) => Json(answers).into_response(),
            Ok(None) => StatusCode::ACCEPTED.into_response(),
            Err(_) => failed(Value::Null),
        }
    }

    /// Answers `subscriptions/listen` with an event stream: the acknowledgment first, then every
    /// notification of the subscription, until the client closes the stream.
    async fn listen(&self, message: Value, id: Value) -> Response {
        // The subscription belongs to this stream alone, and ends with it.
        let session = Arc::new(SessionCtx::new());
        let handler = self.handler.clone();
        let (opener, opened_in) = (handler.clone(), Arc::clone(&session));
        let opened = tokio::task::spawn_blocking(move || {
            // Read before the subscription exists, so that nothing after it is missed.
            let cursor = opener.event_cursor();
            (cursor, opener.reply_in_session(&message, &opened_in))
        })
        .await;
        let (mut cursor, acknowledged) = match opened {
            // Anything but the acknowledgment is the refusal of the request.
            Ok((_, Some(reply))) if reply.body.get("method").is_none() => return answer(reply),
            Ok((cursor, Some(reply))) => (cursor, reply.body),
            _ => return failed(id),
        };

        let (events, stream) = mpsc::channel::<Value>(64);
        tokio::spawn(async move {
            if events.send(acknowledged).await.is_err() {
                return;
            }
            loop {
                tokio::select! {
                    () = events.closed() => return,
                    () = tokio::time::sleep(NOTIFICATION_POLL_INTERVAL) => {}
                }
                let (poller, subscriber) = (handler.clone(), Arc::clone(&session));
                let polled = tokio::task::spawn_blocking(move || {
                    poller.collect_notifications(&subscriber, cursor)
                })
                .await;
                let Ok((next, notifications)) = polled else {
                    return;
                };
                cursor = next;
                for notification in notifications {
                    if events.send(notification).await.is_err() {
                        return;
                    }
                }
            }
        });

        let stream = ReceiverStream::new(stream).map(|message| {
            Ok::<_, Infallible>(Event::default().event("message").data(message.to_string()))
        });
        let mut response = Sse::new(stream)
            .keep_alive(KeepAlive::default())
            .into_response();
        // Asks a proxy in between to pass each event on as it comes.
        response
            .headers_mut()
            .insert("x-accel-buffering", HeaderValue::from_static("no"));
        response
    }
}

async fn post_message(
    State(endpoint): State<Endpoint>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !endpoint.trusts_the_sender(&headers) {
        return refuse(
            StatusCode::FORBIDDEN,
            Value::Null,
            INVALID_REQUEST,
            "the `Origin` or `Host` header names another site than this server",
        );
    }
    let sends_json = header_text(&headers, "content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    if !sends_json {
        return refuse(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Value::Null,
            INVALID_REQUEST,
            "the body must be sent as `application/json`",
        );
    }
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(e) => {
            let said = format!("parse error: {e}");
            return refuse(StatusCode::BAD_REQUEST, Value::Null, PARSE_ERROR, &said);
        }
    };

    let version = header_text(&headers, "mcp-protocol-version");
    match &message {
        Value::Object(_) => {}
        Value::Array(batch) if !batch.is_empty() && version.is_none_or(|v| v == BATCH_REVISION) => {
            return endpoint.answer_batch(message).await;
        }
        _ => {
            return refuse(
                StatusCode::BAD_REQUEST,
                Value::Null,
                INVALID_REQUEST,
                "the body must be one JSON-RPC message",
            );
        }
    }
    let id = message.get("id").cloned();
    let claims_stateless = version.is_some_and(|version| STATELESS_REVISIONS.contains(&version));
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        // An answer to a request this server sent. It sends none, so there is nothing to do
        // with one, and the stateless revision has no such request at all.
        if claims_stateless {
            return refuse(
                StatusCode::BAD_REQUEST,
                id.unwrap_or(Value::Null),
                INVALID_REQUEST,
                "a client of this revision sends requests and notifications only",
            );
        }
        return StatusCode::ACCEPTED.into_response();
    };
    let Some(id) = id else {
        // A notification: accepted, and never answered.
        return StatusCode::ACCEPTED.into_response();
    };

    let named_version = message
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str);
    let stateless = claims_stateless || named_version.is_some() || method == "server/discover";
    if stateless {
        if let Err((code, said)) = check_mirrored_headers(&headers, &message, method, named_version)
        {
            return refuse(StatusCode::BAD_REQUEST, id, code, &said);
        }
    } else if let Some(version) = version.filter(|version| !HANDSHAKE_REVISIONS.contains(version)) {
        return unsupported_version(id, version);
    }

    if stateless && method == "subscriptions/listen" {
        return endpoint.listen(message.clone(), id).await;
    }
    endpoint.call(message.clone(), id).await
}

/// Holds the headers that mirror a stateless request to its body: a gateway in between may
/// have routed on them. The error is the JSON-RPC code and message to refuse the request with.
fn check_mirrored_headers(
    headers: &HeaderMap,
    message: &Value,
    method: &str,
    named_version: Option<&str>,
) -> Result<(), (i32, String)> {
    let Some(named_version) = named_version else {
        let said =
            format!("the request is missing the required `_meta` field `{META_PROTOCOL_VERSION}`");
        return Err((INVALID_PARAMS, said));
    };
    let agrees = |header: &str, sent: Option<String>, in_body: &str| {
        match sent {
        Some(sent) if sent == in_body => Ok(()),
        Some(sent) => Err((
            HEADER_MISMATCH,
            format!("Header mismatch: {header} header value '{sent}' does not match body value '{in_body}'"),
        )),
        None => Err((
            HEADER_MISMATCH,
            format!("Header mismatch: the required {header} header is missing or malformed"),
        )),
    }
    };
    let plain = |name: &str| header_text(headers, name).map(str::to_owned);

    agrees(
        "MCP-Protocol-Version",
        plain("mcp-protocol-version"),
        named_version,
    )?;
    agrees("Mcp-Method", plain("mcp-method"), method)?;
    let named_by = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    };
    let named = named_by
        .and_then(|field| message.get("params")?.get(field))
        .and_then(Value::as_str);
    // A request without the name it is about is refused for that by whoever serves it.
    if let Some(named) = named {
        let sent = header_text(headers, "mcp-name").and_then(decoded_header_value);
        agrees("Mcp-Name", sent, named)?;
    }
    Ok(())
}

/// The value a header carries, out of the `=?base64?...?=` form a value takes when it does not
/// fit a header as it is. `None` for a value in that form that does not decode.
fn decoded_header_value(sent: &str) -> Option<String> {
    let encoded = sent
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="));
    match encoded {
        Some(encoded) => String::from_utf8(base64_decoded(encoded)?).ok(),
        None => Some(sent.to_owned()),
    }
}

/// Decodes standard Base64, with or without its padding.
fn base64_decoded(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut held) = (0u32, 0u32);
    for digit in text.trim_end_matches('=').bytes() {
        let value = match digit {
            b'A'..=b'Z' => digit - b'A',
            b'a'..=b'z' => digit - b'a' + 26,
            b'0'..=b'9' => digit - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            bytes.push(u8::try_from((bits >> held) & 0xff).ok()?);
        }
    }
    Some(bytes)
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok().map(str::trim)
}

/// The response to a request that was answered: its HTTP status says how it was refused, where
/// it was refused before any handler ran.
fn answer(reply: Reply) -> Response {
    let status = match reply.refusal {
        None => StatusCode::OK,
        Some(Refusal::BadRequest) => StatusCode::BAD_REQUEST,
        Some(Refusal::UnknownMethod) => StatusCode::NOT_FOUND,
    };
    (status, Json(reply.body)).into_response()
}

/// Refuses a request with an HTTP status and the JSON-RPC error that says why.
fn refuse(status: StatusCode, id: Value, code: i32, said: &str) -> Response {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": said }
    });
    (status, Json(body)).into_response()
}

fn failed(id: Value) -> Response {
    refuse(
        StatusCode::INTERNAL_SERVER_ERROR,
        id,
        INTERNAL_ERROR,
        "the request could not be served",
    )
}

/// Refuses a request of a revision with a handshake that names, in its header, a revision this
/// server does not speak, and lists the ones it does.
fn unsupported_version(id: Value, requested: &str) -> Response {
    let supported: Vec<&str> = STATELESS_REVISIONS
        .iter()
        .chain(&HANDSHAKE_REVISIONS)
        .copied()
        .collect();
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": UNSUPPORTED_VERSION,
            "message": "Unsupported protocol version",
            "data": { "supported": supported, "requested": requested }
        }
    });
    (StatusCode::BAD_REQUEST, Json(body)).into_response()
}
