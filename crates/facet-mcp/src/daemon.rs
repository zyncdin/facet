use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

use crate::server::{serve_lines, FacetMcpHandler};
use crate::session::SessionCtx;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const STALE_SPAWN_LOCK_AGE: Duration = Duration::from_secs(120);
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_secs(30);
/// How often a daemon checks that the file by which it is found still names it.
const STAY_KNOWN_INTERVAL: Duration = Duration::from_secs(2);

/// Discovery metadata written atomically to `<repo>/.facet/daemon.json` by the shared daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub version: String,
    pub repo_root: String,
    pub started_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_addr: Option<String>,
}

/// Configuration for [`run_daemon`].
#[derive(Debug, Clone, Default)]
pub struct DaemonOptions {
    pub idle_timeout: Option<Duration>,
    pub ui_addr: Option<String>,
}

/// Canonical path to the per-repository daemon discovery file (`<repo>/.facet/daemon.json`).
#[must_use]
pub fn daemon_info_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".facet").join("daemon.json")
}

/// Directory tracking all running Facet daemons for the current user (`<pid>.json`), used by
/// `facet daemon stop --all` to drain running daemons cleanly before upgrading the binary.
#[must_use]
pub fn daemon_registry_dir() -> PathBuf {
    if let Some(override_dir) = std::env::var_os("FACET_DAEMON_REGISTRY_DIR") {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("facet").join("daemons")
}

fn write_registry_entry(info: &DaemonInfo) -> Option<PathBuf> {
    let dir = daemon_registry_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("{}.json", info.pid));
    let tmp = dir.join(format!("{}.json.tmp", info.pid));
    let json_text = serde_json::to_string_pretty(info).ok()?;
    std::fs::write(&tmp, &json_text).ok()?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(&path, &json_text).ok()?;
    }
    Some(path)
}

fn read_daemon_info_file(path: &Path) -> Option<DaemonInfo> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn spawn_lock_path(repo_root: &Path) -> PathBuf {
    repo_root.join(".facet").join("daemon.spawn.lock")
}

/// Reads and deserializes `<repo>/.facet/daemon.json` if present and valid.
#[must_use]
pub fn read_daemon_info(repo_root: &Path) -> Option<DaemonInfo> {
    let raw = std::fs::read_to_string(daemon_info_path(repo_root)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Runs the shared per-repository Facet MCP daemon on an ephemeral loopback TCP port.
///
/// Multiple agent processes connect concurrently over authenticated newline-delimited JSON-RPC,
/// sharing one `MvccCoordinator`, one `state.redb` handle, and one Cahill SSI lock table.
pub async fn run_daemon(
    repo_root: PathBuf,
    handler: FacetMcpHandler,
    opts: DaemonOptions,
) -> Result<(), String> {
    let facet_dir = repo_root.join(".facet");
    std::fs::create_dir_all(&facet_dir)
        .map_err(|e| format!("failed to create .facet directory: {e}"))?;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind daemon loopback listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect daemon port: {e}"))?
        .port();
    let token = format!("{}{}", ulid::Ulid::new(), ulid::Ulid::new());
    let started_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let info = DaemonInfo {
        pid: std::process::id(),
        port,
        token: token.clone(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        repo_root: repo_root.display().to_string(),
        started_at_unix,
        ui_addr: opts.ui_addr.clone(),
    };

    write_daemon_info_atomic(&repo_root, &info)?;
    let registry_entry_path = write_registry_entry(&info);
    let _ = std::fs::remove_file(spawn_lock_path(&repo_root));

    let shutdown = Arc::new(Notify::new());
    let active_conns = Arc::new(AtomicUsize::new(0));
    let last_activity = Arc::new(Mutex::new(Instant::now()));

    let mut housekeeping = tokio::time::interval(HOUSEKEEPING_INTERVAL);
    housekeeping.tick().await;
    let mut known = tokio::time::interval(STAY_KNOWN_INTERVAL);
    known.tick().await;

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        let _ = stream.set_nodelay(true);
                        let expected_token = token.clone();
                        let h = handler.clone();
                        let notify = Arc::clone(&shutdown);
                        let conns = Arc::clone(&active_conns);
                        let activity = Arc::clone(&last_activity);
                        tokio::spawn(async move {
                            handle_daemon_connection(
                                stream,
                                expected_token,
                                h,
                                notify,
                                conns,
                                activity,
                            )
                            .await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown.notified() => {
                break;
            }
            _ = &mut ctrl_c => {
                break;
            }
            _ = known.tick() => {
                // The file by which this daemon is found can be lost under it: deleted by a
                // tool, or by somebody who took the daemon for dead. It holds the state of
                // the repository, so no other can run here: it says again where it is.
                if !read_daemon_info(&repo_root).is_some_and(|existing| existing.token == token) {
                    let _ = write_daemon_info_atomic(&repo_root, &info);
                }
            }
            _ = housekeeping.tick() => {
                let coord = Arc::clone(&handler.coord);
                let active_txs = tokio::task::spawn_blocking(move || {
                    if let Ok(mut guard) = coord.lock() {
                        let ttl = Duration::from_secs(guard.policy().config().ssi.tx_lease_ttl_secs);
                        guard.reap_idle_transactions(ttl);
                        guard.active_transactions().len()
                    } else {
                        0
                    }
                })
                .await
                .unwrap_or(0);

                if let Some(idle_limit) = opts.idle_timeout {
                    let conn_count = active_conns.load(Ordering::SeqCst);
                    let idle_elapsed = last_activity
                        .lock()
                        .map_or(Duration::ZERO, |t| t.elapsed());
                    if conn_count == 0 && active_txs == 0 && idle_elapsed >= idle_limit {
                        break;
                    }
                }
            }
        }
    }

    // Release the listening socket and `.facet/state.redb` lock BEFORE removing `daemon.json`,
    // so callers waiting on `daemon.json` disappearing (like `facet daemon stop`) can start a
    // replacement daemon immediately without hitting `DatabaseAlreadyOpen` during teardown.
    drop(listener);
    if let Ok(mut guard) = handler.coord.lock() {
        guard.close_state_store();
    }

    // Only remove daemon.json / registry entry if they still belong to this daemon instance.
    if read_daemon_info(&repo_root).is_some_and(|existing| existing.token == token) {
        let _ = std::fs::remove_file(daemon_info_path(&repo_root));
    }
    if let Some(reg_path) = registry_entry_path {
        if read_daemon_info_file(&reg_path).is_some_and(|existing| existing.token == token) {
            let _ = std::fs::remove_file(&reg_path);
        }
    }

    Ok(())
}

struct ConnGuard {
    conns: Arc<AtomicUsize>,
    last_activity: Arc<Mutex<Instant>>,
}

impl ConnGuard {
    fn new(conns: Arc<AtomicUsize>, last_activity: Arc<Mutex<Instant>>) -> Self {
        conns.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut ts) = last_activity.lock() {
            *ts = Instant::now();
        }
        Self {
            conns,
            last_activity,
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.conns.fetch_sub(1, Ordering::SeqCst);
        if let Ok(mut ts) = self.last_activity.lock() {
            *ts = Instant::now();
        }
    }
}

async fn handle_daemon_connection(
    stream: TcpStream,
    expected_token: String,
    handler: FacetMcpHandler,
    shutdown: Arc<Notify>,
    active_conns: Arc<AtomicUsize>,
    last_activity: Arc<Mutex<Instant>>,
) {
    let _guard = ConnGuard::new(active_conns, last_activity);
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut auth_line = String::new();
    let auth_ok =
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_line(&mut auth_line)).await {
            Ok(Ok(n)) if n > 0 => serde_json::from_str::<Value>(auth_line.trim())
                .ok()
                .and_then(|v| {
                    v.get("facet_auth")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .is_some_and(|tok| tok == expected_token),
            _ => false,
        };

    if !auth_ok {
        return;
    }

    let session = Arc::new(SessionCtx::new());
    let ack = format!("{}\n", json!({ "facet_session": session.session_id }));
    let write_ack = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        write_half.write_all(ack.as_bytes()).await?;
        write_half.flush().await
    })
    .await;
    if !matches!(write_ack, Ok(Ok(()))) {
        return;
    }

    let _ = serve_lines(reader, write_half, handler, session, Some(shutdown)).await;
}

fn write_daemon_info_atomic(repo_root: &Path, info: &DaemonInfo) -> Result<(), String> {
    let path = daemon_info_path(repo_root);
    let tmp = repo_root.join(".facet").join("daemon.json.tmp");
    let json_text =
        serde_json::to_string_pretty(info).map_err(|e| format!("serialize daemon.json: {e}"))?;
    std::fs::write(&tmp, json_text).map_err(|e| format!("write daemon.json.tmp: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename daemon.json.tmp: {e}"))?;
    Ok(())
}

/// Connects to an active daemon over loopback TCP and performs the token handshake.
pub async fn connect_daemon(
    info: &DaemonInfo,
) -> Result<(BufReader<OwnedReadHalf>, OwnedWriteHalf, String), String> {
    let addr = format!("127.0.0.1:{}", info.port);
    let stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("timed out connecting to Facet daemon at {addr}"))?
        .map_err(|e| format!("failed to connect to Facet daemon at {addr}: {e}"))?;
    let _ = stream.set_nodelay(true);

    let (read_half, mut write_half) = stream.into_split();
    let auth_msg = format!("{}\n", json!({ "facet_auth": info.token }));
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        write_half.write_all(auth_msg.as_bytes()).await?;
        write_half.flush().await
    })
    .await
    .map_err(|_| "timed out sending daemon auth handshake".to_owned())?
    .map_err(|e| format!("failed writing daemon auth handshake: {e}"))?;

    let mut reader = BufReader::new(read_half);
    let mut ack_line = String::new();
    let n = tokio::time::timeout(HANDSHAKE_TIMEOUT, reader.read_line(&mut ack_line))
        .await
        .map_err(|_| "timed out reading daemon session handshake".to_owned())?
        .map_err(|e| format!("failed reading daemon session handshake: {e}"))?;
    if n == 0 {
        return Err("daemon rejected handshake or closed connection".to_owned());
    }

    let ack_val: Value = serde_json::from_str(ack_line.trim())
        .map_err(|e| format!("invalid daemon handshake response: {e}"))?;
    let session_id = ack_val
        .get("facet_session")
        .and_then(Value::as_str)
        .ok_or_else(|| "daemon handshake missing `facet_session`".to_owned())?
        .to_owned();

    Ok((reader, write_half, session_id))
}

/// Sends a single JSON-RPC request to the running daemon and returns the parsed JSON response.
pub async fn daemon_request(info: &DaemonInfo, req: &Value) -> Result<Value, String> {
    let (mut reader, mut writer, _session) = connect_daemon(info).await?;
    let payload = format!(
        "{}\n",
        serde_json::to_string(req).map_err(|e| e.to_string())?
    );
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        writer.write_all(payload.as_bytes()).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| "timed out sending request to daemon".to_owned())?
    .map_err(|e| format!("failed writing request to daemon: {e}"))?;

    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("failed reading daemon response: {e}"))?;
    let _ = writer.shutdown().await;
    if n == 0 {
        return Err("daemon closed connection before replying".to_owned());
    }
    serde_json::from_str(line.trim()).map_err(|e| format!("invalid daemon JSON response: {e}"))
}

/// Probes whether a live Facet daemon is listening for `repo_root` by issuing a `ping`.
pub async fn probe_daemon(repo_root: &Path) -> Option<DaemonInfo> {
    let info = read_daemon_info(repo_root)?;
    let ping = json!({ "jsonrpc": "2.0", "id": 0, "method": "ping" });
    match tokio::time::timeout(PROBE_TIMEOUT, daemon_request(&info, &ping)).await {
        Ok(Ok(resp)) if resp.get("result").is_some() => Some(info),
        _ => None,
    }
}

/// Sends `facet/shutdown` to every daemon recorded in [`daemon_registry_dir`] and prunes stale
/// or corrupt entries, returning `(stopped, stale_removed)`.
pub async fn stop_all_daemons() -> (usize, usize) {
    let dir = daemon_registry_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (0, 0);
    };

    let mut stopped = 0usize;
    let mut stale_removed = 0usize;
    let shutdown_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "facet/shutdown",
        "params": {}
    });

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(info) = read_daemon_info_file(&path) else {
            let _ = std::fs::remove_file(&path);
            stale_removed += 1;
            continue;
        };

        match tokio::time::timeout(Duration::from_secs(2), daemon_request(&info, &shutdown_req))
            .await
        {
            Ok(Ok(_)) => {
                let deadline = Instant::now() + Duration::from_secs(5);
                while path.exists() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                stopped += 1;
            }
            _ => {
                let _ = std::fs::remove_file(&path);
                stale_removed += 1;
            }
        }
    }

    (stopped, stale_removed)
}

fn daemon_needs_restart(running_version: &str, own_version: &str) -> bool {
    running_version != own_version
}

/// Bridges MCP stdio traffic to the shared per-repository daemon, auto-spawning one if none
/// is running (or restarting if the running daemon's binary version differs).
/// Writes ONLY proxied protocol bytes to stdout.
///
/// The bridge outlives its daemon. When the daemon goes away (it was stopped, or a new
/// version was installed), every call still waiting is answered with an error that says to
/// call again, and the next thing the client sends starts a daemon to answer it.
pub async fn run_stdio_proxy<F>(
    repo_root: &Path,
    spawn_daemon: F,
    ready_timeout: Duration,
) -> Result<(), String>
where
    F: Fn() -> Result<(), String>,
{
    let info = match probe_daemon(repo_root).await {
        Some(live) if daemon_needs_restart(&live.version, env!("CARGO_PKG_VERSION")) => {
            let shutdown_req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "facet/shutdown",
                "params": {}
            });
            let _ =
                tokio::time::timeout(Duration::from_secs(2), daemon_request(&live, &shutdown_req))
                    .await;
            let info_path = daemon_info_path(repo_root);
            let deadline = Instant::now() + Duration::from_secs(5);
            while info_path.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            ensure_daemon_started(repo_root, &spawn_daemon, ready_timeout).await?
        }
        Some(live) => live,
        None => ensure_daemon_started(repo_root, &spawn_daemon, ready_timeout).await?,
    };

    // Each side is written to from a task of its own, so that one that is slow to read
    // never keeps the other from being read.
    let (to_client, printer) = pump(tokio::io::stdout());
    let (reader, writer, _session) = connect_daemon(&info).await?;
    let mut answers = Some(reader.lines());
    let mut to_daemon = Some(pump(writer).0);
    let mut requests = BufReader::new(tokio::io::stdin()).lines();
    let mut handshake = Handshake::default();
    // The ids of the calls the daemon has yet to answer.
    let mut waiting: Vec<Value> = Vec::new();

    loop {
        tokio::select! {
            request = requests.next_line() => {
                // The client hung up, or its pipe broke.
                let Ok(Some(request)) = request else {
                    break;
                };
                if to_daemon.is_none() {
                    // The daemon went away since the last call. The one that runs now is
                    // used, or else one is started, and it is told who the client is.
                    let info =
                        ensure_daemon_started(repo_root, &spawn_daemon, ready_timeout).await?;
                    let (reader, writer, _session) = connect_daemon(&info).await?;
                    let fresh = pump(writer).0;
                    let mut reader = reader.lines();
                    introduce(&handshake, &fresh, &mut reader).await?;
                    answers = Some(reader);
                    to_daemon = Some(fresh);
                }
                note_handshake(&mut handshake, &request);
                waiting.extend(request_id(&request));
                let sent = to_daemon
                    .as_ref()
                    .is_some_and(|daemon| daemon.send(request).is_ok());
                if !sent {
                    lose_calls(&mut waiting, &to_client);
                    to_daemon = None;
                    answers = None;
                }
            }
            answer = next_answer(&mut answers) => match answer {
                Some(answer) => {
                    if let Some(id) = answered_id(&answer) {
                        waiting.retain(|waited| *waited != id);
                    }
                    if to_client.send(answer).is_err() {
                        // Nothing takes what is written to the client any more.
                        break;
                    }
                }
                None => {
                    // The daemon closed the connection: it stopped, or was replaced.
                    lose_calls(&mut waiting, &to_client);
                    to_daemon = None;
                    answers = None;
                }
            },
        }
    }

    // The daemon is told the client is gone, and what it still has to say is passed on.
    drop(to_daemon);
    if let Some(mut answers) = answers {
        while let Ok(Some(answer)) = answers.next_line().await {
            if to_client.send(answer).is_err() {
                break;
            }
        }
    }
    // What is still on its way to the client is written before the bridge ends.
    drop(to_client);
    let _ = printer.await;
    Ok(())
}

/// The id under which the bridge introduces a client to a daemon that has not met it. No
/// client sends it, so its answer is never taken for one of the client's.
const INTRODUCTION_ID: &str = "facet-bridge-introduction";

/// What a client said when it first connected, kept to say it again to the next daemon.
#[derive(Debug, Default)]
struct Handshake {
    initialize: Option<Value>,
    initialized: Option<String>,
}

/// Keeps `line` if it is part of the client's handshake.
fn note_handshake(handshake: &mut Handshake, line: &str) {
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return;
    };
    match message.get("method").and_then(Value::as_str) {
        Some("initialize") => handshake.initialize = Some(message),
        Some("notifications/initialized") => handshake.initialized = Some(line.to_owned()),
        _ => {}
    }
}

/// The client's `initialize` as the bridge sends it to a new daemon: under an id of its own.
fn introduction(handshake: &Handshake) -> Option<Value> {
    let mut again = handshake.initialize.clone()?;
    again["id"] = json!(INTRODUCTION_ID);
    Some(again)
}

/// Says to a daemon that has just started what the client said to the one before it. A
/// client of the stateless revision never shook hands, and has nothing to say again.
async fn introduce(
    handshake: &Handshake,
    to_daemon: &tokio::sync::mpsc::UnboundedSender<String>,
    answers: &mut tokio::io::Lines<BufReader<OwnedReadHalf>>,
) -> Result<(), String> {
    let Some(again) = introduction(handshake) else {
        return Ok(());
    };
    let gone = |_| "the new Facet daemon closed the connection".to_owned();
    to_daemon.send(again.to_string()).map_err(gone)?;
    loop {
        let answer = tokio::time::timeout(HANDSHAKE_TIMEOUT, answers.next_line())
            .await
            .map_err(|_| "timed out introducing the client to the new Facet daemon".to_owned())?
            .map_err(|e| format!("failed reading from the new Facet daemon: {e}"))?
            .ok_or_else(|| "the new Facet daemon closed the connection".to_owned())?;
        if answered_id(&answer) == Some(json!(INTRODUCTION_ID)) {
            break;
        }
    }
    if let Some(initialized) = &handshake.initialized {
        to_daemon.send(initialized.clone()).map_err(gone)?;
    }
    Ok(())
}

/// The id of the call `line` makes, if it makes one: a notification does not.
fn request_id(line: &str) -> Option<Value> {
    let message: Value = serde_json::from_str(line).ok()?;
    message.get("method")?;
    message.get("id").filter(|id| !id.is_null()).cloned()
}

/// The id of the call `line` answers, if it is an answer.
fn answered_id(line: &str) -> Option<Value> {
    let message: Value = serde_json::from_str(line).ok()?;
    if message.get("method").is_some() {
        return None;
    }
    message.get("id").filter(|id| !id.is_null()).cloned()
}

/// What the client is told about a call the daemon took with it.
fn lost_call_reply(id: &Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32000,
            "message": "The Facet daemon stopped while this call was running. Call again: the next call starts a daemon, and a transaction that was open has to be mounted again."
        }
    })
    .to_string()
}

/// Answers every call still waiting for a daemon that is gone.
fn lose_calls(waiting: &mut Vec<Value>, to_client: &tokio::sync::mpsc::UnboundedSender<String>) {
    for id in waiting.drain(..) {
        // A client that is gone is not waiting for it.
        let _ = to_client.send(lost_call_reply(&id));
    }
}

/// Writes the lines it is sent to `writer`, one message each, on a task of its own: a reader
/// that is slow to take them then holds up nothing else. The task ends, closing the writer,
/// once the sender is dropped or the other side stops taking what is written.
fn pump<W>(
    mut writer: W,
) -> (
    tokio::sync::mpsc::UnboundedSender<String>,
    tokio::task::JoinHandle<()>,
)
where
    W: tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (lines, mut queued) = tokio::sync::mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        while let Some(line) = queued.recv().await {
            let written = async {
                writer.write_all(line.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await
            };
            if written.await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });
    (lines, task)
}

/// The next message of the daemon, or `None` once it has closed the connection. With no
/// daemon connected there is nothing to wait for, and this never returns.
async fn next_answer(
    answers: &mut Option<tokio::io::Lines<BufReader<OwnedReadHalf>>>,
) -> Option<String> {
    match answers {
        Some(answers) => answers.next_line().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

async fn ensure_daemon_started<F>(
    repo_root: &Path,
    spawn_daemon: F,
    ready_timeout: Duration,
) -> Result<DaemonInfo, String>
where
    F: Fn() -> Result<(), String>,
{
    // A daemon that answers is the one to use, whoever started it. Starting another would
    // take its place in the discovery file and then fail on the state the first one holds.
    if let Some(live) = probe_daemon(repo_root).await {
        return Ok(live);
    }
    let facet_dir = repo_root.join(".facet");
    std::fs::create_dir_all(&facet_dir)
        .map_err(|e| format!("failed to create .facet directory: {e}"))?;
    let lock_path = spawn_lock_path(repo_root);

    let acquired = match try_acquire_spawn_lock(&lock_path) {
        Ok(true) => true,
        Ok(false) => {
            // Check whether the existing lock is stale (> 120s old).
            let is_stale = std::fs::metadata(&lock_path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                .is_some_and(|age| age > STALE_SPAWN_LOCK_AGE);
            if is_stale {
                let _ = std::fs::remove_file(&lock_path);
                try_acquire_spawn_lock(&lock_path)?
            } else {
                false
            }
        }
        Err(e) => return Err(e),
    };

    if acquired {
        // The file that names a daemon is left alone: the one it names may be alive and only
        // slow to answer, and a daemon that starts writes its own over it.
        if let Err(err) = spawn_daemon() {
            let _ = std::fs::remove_file(&lock_path);
            return Err(err);
        }
    }

    let deadline = Instant::now() + ready_timeout;
    loop {
        if let Some(live) = probe_daemon(repo_root).await {
            return Ok(live);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for Facet daemon to become ready; inspect {}",
                facet_dir.join("daemon.log").display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn try_acquire_spawn_lock(lock_path: &Path) -> Result<bool, String> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(lock_path)
    {
        Ok(mut f) => {
            let _ = writeln!(f, "pid={}", std::process::id());
            Ok(true)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("failed creating daemon spawn lock: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        answered_id, daemon_needs_restart, introduction, lost_call_reply, note_handshake,
        request_id, stop_all_daemons, DaemonInfo, Handshake, INTRODUCTION_ID,
    };
    use serde_json::{json, Value};
    use std::net::TcpListener;

    #[test]
    fn a_call_is_told_from_an_answer_and_from_a_notification() {
        let call = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call" }).to_string();
        let notice = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
        let answer = json!({ "jsonrpc": "2.0", "id": "a", "result": {} }).to_string();

        assert_eq!(request_id(&call), Some(json!(7)));
        assert_eq!(request_id(&notice), None);
        assert_eq!(request_id(&answer), None);
        assert_eq!(request_id("not json"), None);

        assert_eq!(answered_id(&answer), Some(json!("a")));
        assert_eq!(answered_id(&call), None);
        assert_eq!(answered_id(&notice), None);
    }

    #[test]
    fn a_call_lost_with_the_daemon_is_answered_with_an_error_that_says_to_call_again() {
        let reply: Value = serde_json::from_str(&lost_call_reply(&json!(7))).expect("json");

        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32000);
        let said = reply["error"]["message"].as_str().expect("a message");
        assert!(said.contains("Call again"), "{said}");
        assert!(reply.get("result").is_none());
    }

    #[test]
    fn what_a_client_said_first_is_kept_to_say_to_the_next_daemon() {
        let initialize = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": { "protocolVersion": "2025-11-25" }
        });
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call" });
        let mut handshake = Handshake::default();
        // A client of the stateless revision says nothing first.
        assert_eq!(introduction(&handshake), None);

        for said in [&initialize, &initialized, &call] {
            note_handshake(&mut handshake, &said.to_string());
        }

        // It is said again under an id that is the bridge's own, so that the answer is not
        // taken for the answer to anything the client asked.
        let again = introduction(&handshake).expect("an introduction");
        assert_eq!(again["id"], INTRODUCTION_ID);
        assert_eq!(again["method"], "initialize");
        assert_eq!(again["params"], initialize["params"]);
        assert_eq!(handshake.initialized, Some(initialized.to_string()));
    }

    #[tokio::test]
    async fn a_daemon_that_does_not_answer_yet_keeps_its_place() {
        // A daemon has made itself known and is not answering: it is still starting, or busy.
        let repo = tempfile::tempdir().expect("tempdir");
        let unanswered_port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
            l.local_addr().expect("local_addr").port()
        };
        let known = DaemonInfo {
            pid: std::process::id(),
            port: unanswered_port,
            token: "the-token-of-the-daemon-that-runs".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            repo_root: repo.path().display().to_string(),
            started_at_unix: 0,
            ui_addr: None,
        };
        std::fs::create_dir_all(repo.path().join(".facet")).expect(".facet");
        std::fs::write(
            super::daemon_info_path(repo.path()),
            serde_json::to_string(&known).expect("serialize"),
        )
        .expect("write daemon.json");

        // Whoever wants a daemon meanwhile starts one, which fails on the state the first
        // one holds. It must not take the first one's place: nobody would find it again.
        let started = super::ensure_daemon_started(
            repo.path(),
            || Ok(()),
            std::time::Duration::from_millis(300),
        )
        .await;

        assert!(started.is_err(), "nothing answered, so nothing was found");
        let still = super::read_daemon_info(repo.path()).expect("the daemon is still known");
        assert_eq!(still.token, known.token);
    }

    #[test]
    fn daemon_needs_restart_detects_version_mismatch() {
        assert!(!daemon_needs_restart("0.1.0", "0.1.0"));
        assert!(daemon_needs_restart("0.1.0", "0.2.0"));
        assert!(daemon_needs_restart("", "0.1.0"));
    }

    #[tokio::test]
    async fn stop_all_daemons_removes_stale_and_corrupt_registry_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let prev = std::env::var_os("FACET_DAEMON_REGISTRY_DIR");
        std::env::set_var("FACET_DAEMON_REGISTRY_DIR", dir.path());

        // 1. Corrupt/garbage registry entry.
        let corrupt_path = dir.path().join("999991.json");
        std::fs::write(&corrupt_path, "{ not valid json").expect("write corrupt");

        // 2. Unreachable daemon entry (bind and immediately drop listener for an unused port).
        let unused_port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
            l.local_addr().expect("local_addr").port()
        };
        let stale_path = dir.path().join("999992.json");
        let stale_info = DaemonInfo {
            pid: 999_992,
            port: unused_port,
            token: "stale-token".to_owned(),
            version: "0.1.0".to_owned(),
            repo_root: ".".to_owned(),
            started_at_unix: 0,
            ui_addr: None,
        };
        std::fs::write(
            &stale_path,
            serde_json::to_string(&stale_info).expect("serialize"),
        )
        .expect("write stale");

        let (stopped, stale_removed) = stop_all_daemons().await;

        if let Some(old) = prev {
            std::env::set_var("FACET_DAEMON_REGISTRY_DIR", old);
        } else {
            std::env::remove_var("FACET_DAEMON_REGISTRY_DIR");
        }

        assert_eq!(stopped, 0);
        assert_eq!(stale_removed, 2);
        assert!(!corrupt_path.exists(), "corrupt entry must be pruned");
        assert!(!stale_path.exists(), "stale entry must be pruned");
    }
}
