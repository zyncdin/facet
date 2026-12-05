//! `facet demo` shows what Facet does on a repository it brings along. In a terminal it tells
//! the story at once. With `--ui` the story is for somebody watching the city, so it starts
//! when somebody watches, and is played as it happens.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn facet() -> Command {
    Command::new(env!("CARGO_BIN_EXE_facet"))
}

/// Ends the demo whatever becomes of the test.
struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A port nothing listens on.
fn free_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
    probe.local_addr().expect("local addr").port()
}

/// The body of what the HUD on `port` answers to `GET path`, once it answers at all.
fn get_json(port: u16, path: &str) -> serde_json::Value {
    let started = Instant::now();
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
            let asked = write!(
                stream,
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            );
            let mut answer = String::new();
            if asked.is_ok() && stream.read_to_string(&mut answer).is_ok() {
                if let Some((head, body)) = answer.split_once("\r\n\r\n") {
                    if head.starts_with("HTTP/1.1 200") {
                        return serde_json::from_str(body).expect("an answer in JSON");
                    }
                }
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the HUD on port {port} never answered `{path}`"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Follows the HUD's events as a page does, and returns their kinds up to the first `last`.
fn watch_until(port: u16, last: &str) -> Vec<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to the HUD");
    stream
        .set_read_timeout(Some(Duration::from_secs(60)))
        .expect("read timeout");
    write!(
        stream,
        "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
    )
    .expect("ask for the events");
    let mut kinds = Vec::new();
    for line in BufReader::new(stream).lines() {
        let line = line.expect("the stream of events ended before the story did");
        let Some(event) = line.strip_prefix("data:") else {
            continue;
        };
        let event: serde_json::Value = serde_json::from_str(event.trim()).expect("an event");
        let kind = event["kind"].as_str().expect("a kind").to_owned();
        let done = kind == last;
        kinds.push(kind);
        if done {
            break;
        }
    }
    kinds
}

#[test]
fn the_demo_told_in_a_terminal_ends_well() {
    let told = facet()
        .args(["demo", "swarm"])
        .output()
        .expect("run the demo");

    let said = String::from_utf8_lossy(&told.stdout);
    assert!(told.status.success(), "{told:?}");
    for beat in [
        "reads the code behind POST /v1/invoices",
        "refused",
        "no conflict",
        "stopped",
        "is undone on its own",
        "hash chain verified",
    ] {
        assert!(
            said.contains(beat),
            "the story does not say `{beat}`:\n{said}"
        );
    }
}

#[test]
fn the_demo_in_the_city_waits_for_somebody_to_watch_and_plays_as_it_happens() {
    let port = free_port();
    let demo = facet()
        .args(["demo", "swarm", "--ui", "--no-open", "--pace", "0.02"])
        .args(["--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the demo");
    let _end = Ended(demo);

    // The city is there: a repository large enough to look like one, with nothing going on.
    let city = get_json(port, "/api/city");
    let files = city["files"].as_array().expect("files").len();
    assert!(files >= 80, "a city of {files} files");
    assert_eq!(
        city["active"],
        serde_json::json!([]),
        "the story began unwatched"
    );

    // Somebody watches, and sees the story from its first event to its last.
    let kinds = watch_until(port, "TX_UNDONE");
    let mut story = [
        "TX_MOUNTED",
        "POLICY_BLOCKED",
        "TX_COMMITTED",
        "SSI_CONFLICT",
        "TX_REBASED",
        "TX_COMMITTED",
        "TX_UNDONE",
    ]
    .into_iter()
    .peekable();
    for kind in &kinds {
        if story.peek() == Some(&kind.as_str()) {
            story.next();
        }
    }
    assert_eq!(story.next(), None, "the watcher saw {kinds:?}");
}
