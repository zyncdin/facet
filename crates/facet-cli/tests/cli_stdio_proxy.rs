//! The stdio server a client launches hands its connection to a shared daemon, and starts one
//! when none is running. That daemon must not keep the client's pipes: once the client hangs
//! up and the proxy has exited, the client has to see its end of the conversation close.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn facet(repo: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_facet"));
    command.arg("--repo").arg(repo);
    command
}

#[test]
fn the_clients_pipe_closes_after_it_hangs_up_on_a_proxy_that_started_the_daemon() {
    let repo = tempfile::tempdir().expect("tempdir");
    std::fs::write(repo.path().join("lib.ts"), "export const one = 1\n").expect("write source");

    let mut proxy = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut to_server = proxy.stdin.take().expect("stdin");
    let mut from_server = BufReader::new(proxy.stdout.take().expect("stdout"));

    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    });
    writeln!(to_server, "{request}").expect("send initialize");
    let mut answer = String::new();
    from_server.read_line(&mut answer).expect("read the answer");

    // The client hangs up.
    drop(to_server);
    let deadline = Instant::now() + Duration::from_secs(20);
    let exited = loop {
        match proxy.try_wait().expect("poll the stdio server") {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    // What is left of the pipe is read on another thread, so that a pipe which never closes
    // fails the test instead of hanging it.
    let (report, closed) = mpsc::channel();
    std::thread::spawn(move || {
        let mut rest = String::new();
        let _ = from_server.read_to_string(&mut rest);
        let _ = report.send(());
    });
    let saw_the_end = closed.recv_timeout(Duration::from_secs(10)).is_ok();

    // The daemon holds files in the temporary repository until it is stopped.
    let _ = proxy.kill();
    let _ = facet(repo.path()).args(["daemon", "stop"]).output();

    assert!(answer.contains("2025-11-25"), "{answer}");
    assert!(
        exited.is_some_and(|status| status.success()),
        "the stdio server did not exit cleanly after its input closed: {exited:?}"
    );
    assert!(
        saw_the_end,
        "the daemon kept the client's pipe open after the stdio server exited"
    );
}

/// A client of the stdio server: it sends a call and waits for the answer that carries its id.
struct Client {
    to_server: std::process::ChildStdin,
    answers: mpsc::Receiver<String>,
}

impl Client {
    fn of(server: &mut std::process::Child) -> Self {
        let to_server = server.stdin.take().expect("stdin");
        let from_server = BufReader::new(server.stdout.take().expect("stdout"));
        let (send, answers) = mpsc::channel();
        // Answers are read on a thread of their own, so that one that never comes fails the
        // test instead of hanging it.
        std::thread::spawn(move || {
            for line in from_server.lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { to_server, answers }
    }

    fn ask(&mut self, id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
        let call =
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.to_server, "{call}").expect("send the call");
        loop {
            let line = self
                .answers
                .recv_timeout(Duration::from_secs(120))
                .unwrap_or_else(|_| panic!("no answer to `{method}` (id {id})"));
            let answer: serde_json::Value = serde_json::from_str(&line).expect("an answer in JSON");
            if answer["id"] == id {
                return answer;
            }
        }
    }
}

#[test]
fn the_stdio_server_outlives_its_daemon_and_starts_another_for_the_next_call() {
    let repo = tempfile::tempdir().expect("tempdir");
    std::fs::write(repo.path().join("lib.ts"), "export const one = 1\n").expect("write source");
    let mut server = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut client = Client::of(&mut server);
    let find_one = serde_json::json!({ "name": "facet_query", "arguments": { "pattern": "one" } });

    let hello = client.ask(
        0,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }),
    );
    let before = client.ask(1, "tools/call", find_one.clone());

    // The daemon is stopped behind the client's back, as installing a new version does.
    let stopped = facet(repo.path())
        .args(["daemon", "stop"])
        .output()
        .expect("stop the daemon");

    // The next call is answered all the same, by a daemon started for it.
    let after = client.ask(2, "tools/call", find_one);
    let still_running = server.try_wait().expect("poll the stdio server").is_none();

    drop(client);
    let _ = server.kill();
    let _ = facet(repo.path()).args(["daemon", "stop"]).output();

    assert_eq!(hello["result"]["protocolVersion"], "2025-11-25", "{hello}");
    assert!(stopped.status.success(), "{stopped:?}");
    let found = |answer: &serde_json::Value| {
        answer["result"]["structuredContent"]["hits"][0]["anchor"].clone()
    };
    assert_eq!(found(&before), "ts:lib.ts#one", "{before}");
    assert_eq!(found(&after), "ts:lib.ts#one", "{after}");
    assert!(still_running, "the stdio server exited with its daemon");
}

/// Ends a process the test started, whatever becomes of the test.
struct Ended(std::process::Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_stdio_server_uses_a_daemon_that_was_started_without_it() {
    let repo = tempfile::tempdir().expect("tempdir");
    let _stop = StopDaemon(repo.path().to_path_buf());
    std::fs::write(repo.path().join("lib.ts"), "export const one = 1\n").expect("write source");
    let mut server = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut client = Client::of(&mut server);
    let find_one = serde_json::json!({ "name": "facet_query", "arguments": { "pattern": "one" } });
    client.ask(
        0,
        "initialize",
        serde_json::json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }),
    );
    let before = client.ask(1, "tools/call", find_one.clone());

    // The daemon is stopped and another is started by hand, as `facet ui` starts one.
    let stopped = facet(repo.path())
        .args(["daemon", "stop"])
        .output()
        .expect("stop the daemon");
    let mut by_hand = Ended(
        facet(repo.path())
            .args(["daemon", "run"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start a daemon by hand"),
    );
    let made_known = repo.path().join(".facet").join("daemon.json");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !made_known.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let known_as = std::fs::read_to_string(&made_known).expect("the daemon made itself known");

    // The next call goes to that daemon. It is not replaced, and it stays known.
    let after = client.ask(2, "tools/call", find_one);
    let still_known_as = std::fs::read_to_string(&made_known).unwrap_or_default();
    let still_runs = by_hand.0.try_wait().expect("poll the daemon").is_none();

    drop(client);
    let _ = server.kill();
    let _ = server.wait();

    assert!(stopped.status.success(), "{stopped:?}");
    let found = |answer: &serde_json::Value| {
        answer["result"]["structuredContent"]["hits"][0]["anchor"].clone()
    };
    assert_eq!(found(&before), "ts:lib.ts#one", "{before}");
    assert_eq!(found(&after), "ts:lib.ts#one", "{after}");
    assert_eq!(
        still_known_as, known_as,
        "the daemon started by hand lost its place to another"
    );
    assert!(still_runs, "the daemon started by hand was stopped");
}

/// Stops the daemon of a test's repository whatever becomes of the test, so that one that
/// fails does not leave a daemon running.
struct StopDaemon(std::path::PathBuf);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        let _ = facet(&self.0).args(["daemon", "stop"]).output();
    }
}

#[test]
fn a_client_that_sends_many_calls_before_reading_any_answer_is_not_stalled() {
    const CALLS: u64 = 300;
    let repo = tempfile::tempdir().expect("tempdir");
    let _stop = StopDaemon(repo.path().to_path_buf());
    // Enough symbols for every answer to be tens of kilobytes.
    let source: String = (0..300)
        .map(|n| format!("export function step{n}(): number {{\n  return {n};\n}}\n\n"))
        .collect();
    std::fs::write(repo.path().join("lib.ts"), source).expect("write source");
    let mut server = facet(repo.path())
        .args(["mcp", "serve", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the stdio server");
    let mut to_server = server.stdin.take().expect("stdin");
    let from_server = BufReader::new(server.stdout.take().expect("stdout"));

    // Megabytes of calls are written before one answer is read, and their answers are
    // megabytes too: more than any pipe holds. A server that stopped taking calls while its
    // answers wait to be read would never let this thread finish.
    let (wrote, written) = mpsc::channel();
    std::thread::spawn(move || {
        let padding = "x".repeat(8 * 1024);
        for id in 0..CALLS {
            let call = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "facet_query",
                    "arguments": { "pattern": "step", "limit": 300, "padding": padding }
                }
            });
            if writeln!(to_server, "{call}").is_err() {
                return;
            }
        }
        // The pipe is handed back still open: closing it is not what is under test.
        let _ = wrote.send(to_server);
    });
    let still_open = written.recv_timeout(Duration::from_secs(45));

    let (send, answers) = mpsc::channel();
    std::thread::spawn(move || {
        for line in from_server.lines() {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let mut answered = std::collections::BTreeSet::new();
    let mut sent_back = 0;
    while still_open.is_ok() && answered.len() < CALLS as usize {
        let Ok(line) = answers.recv_timeout(Duration::from_secs(90)) else {
            break;
        };
        sent_back += line.len();
        let answer: serde_json::Value = serde_json::from_str(&line).expect("an answer in JSON");
        answered.extend(answer["id"].as_u64());
    }

    let _ = server.kill();
    let _ = server.wait();

    assert!(
        still_open.is_ok(),
        "the stdio server stopped taking calls while its answers waited to be read"
    );
    assert_eq!(answered.len(), CALLS as usize, "every call is answered");
    assert!(
        sent_back > 2 * 1024 * 1024,
        "only {sent_back} bytes of answers"
    );
}
