//! `facet ui` shows the HUD of the daemon that already runs. Stopping that daemon to start
//! another one with a HUD would drop every agent session connected to it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn facet(repo: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_facet"));
    command.arg("--repo").arg(repo);
    command
}

/// Stops the daemon of a test's repository whatever becomes of the test.
struct StopDaemon(PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        let _ = facet(&self.0).args(["daemon", "stop"]).output();
    }
}

/// A port nothing listens on.
fn free_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
    probe.local_addr().expect("local addr").port()
}

/// What the HUD on `port` answers to `GET path`, head and body.
fn get(port: u16, path: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the HUD");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .expect("ask the HUD");
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    answer
}

/// The daemon as it has made itself known in the repository.
fn daemon_of(repo: &Path) -> serde_json::Value {
    let known = std::fs::read_to_string(repo.join(".facet").join("daemon.json"));
    serde_json::from_str(&known.expect("a daemon that made itself known")).expect("daemon.json")
}

#[test]
fn the_hud_is_started_in_the_daemon_that_already_runs() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _stop = StopDaemon(repo.path().to_path_buf());
    std::fs::write(repo.path().join("lib.ts"), "export const one = 1\n").expect("write source");

    // An agent session is connected: its stdio server started the daemon, without a HUD.
    let mut session = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut to_server = session.stdin.take().expect("stdin");
    let from_server = BufReader::new(session.stdout.take().expect("stdout"));
    let (send, answers) = mpsc::channel();
    std::thread::spawn(move || {
        for line in from_server.lines() {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let mut ask = |id: u64, method: &str, params: serde_json::Value| -> serde_json::Value {
        let call =
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(to_server, "{call}").expect("send the call");
        let line = answers
            .recv_timeout(Duration::from_secs(120))
            .unwrap_or_else(|_| panic!("no answer to `{method}`"));
        serde_json::from_str(&line).expect("an answer in JSON")
    };
    ask(
        0,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }),
    );
    let before = daemon_of(repo.path());

    let port = free_port();
    let shown = facet(repo.path())
        .args(["ui", "--port", &port.to_string()])
        .output()
        .expect("run facet ui");
    let said = String::from_utf8_lossy(&shown.stdout).into_owned();

    // The HUD is there, served by the daemon that was running.
    let city = get(port, "/api/city");
    let after = daemon_of(repo.path());
    // The session is still served.
    let find_one = serde_json::json!({ "name": "facet_query", "arguments": { "pattern": "one" } });
    let still = ask(1, "tools/call", find_one);
    // Asked again, it says where the HUD runs and starts nothing.
    let again = facet(repo.path())
        .args(["ui", "--port", &free_port().to_string()])
        .output()
        .expect("run facet ui again");
    let said_again = String::from_utf8_lossy(&again.stdout).into_owned();

    drop(ask);
    drop(to_server);
    let _ = session.kill();
    let _ = session.wait();

    let address = format!("http://127.0.0.1:{port}");
    assert!(shown.status.success(), "{shown:?}");
    assert!(said.contains(&address), "{said}");
    assert!(city.starts_with("HTTP/1.1 200"), "{city}");
    assert!(city.contains("\"files\""), "{city}");
    assert_eq!(after["pid"], before["pid"], "the daemon was replaced");
    assert_eq!(
        still["result"]["structuredContent"]["hits"][0]["anchor"], "ts:lib.ts#one",
        "{still}"
    );
    assert!(said_again.contains(&address), "{said_again}");
}

#[test]
fn a_daemon_makes_itself_known_again_when_its_discovery_file_is_lost() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _stop = StopDaemon(repo.path().to_path_buf());
    std::fs::write(repo.path().join("lib.ts"), "export const one = 1\n").expect("write source");
    let mut session = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut to_server = session.stdin.take().expect("stdin");
    let mut from_server = BufReader::new(session.stdout.take().expect("stdout"));
    writeln!(
        to_server,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0.0" }
            }
        })
    )
    .expect("send initialize");
    let mut answer = String::new();
    from_server
        .read_line(&mut answer)
        .expect("the answer to initialize");
    let before = daemon_of(repo.path());

    // The file by which the daemon is found is deleted under it: by a tool, or by somebody.
    let known = repo.path().join(".facet").join("daemon.json");
    std::fs::remove_file(&known).expect("delete daemon.json");

    // The daemon still holds the repository, and says so again before long.
    let waited = std::time::Instant::now();
    while !known.exists() && waited.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let found_again = known.exists().then(|| daemon_of(repo.path()));
    // A daemon that stayed unknown could not be stopped when this test ends, and would run
    // on with the test's pipes in its hands: it is made known again by hand.
    if found_again.is_none() {
        std::fs::write(&known, before.to_string()).expect("put daemon.json back");
    }

    drop(to_server);
    let _ = session.kill();
    let _ = session.wait();

    let after = found_again.expect("the daemon did not make itself known again");
    assert_eq!(after["pid"], before["pid"]);
    assert_eq!(after["port"], before["port"]);
    assert_eq!(after["token"], before["token"]);
}
