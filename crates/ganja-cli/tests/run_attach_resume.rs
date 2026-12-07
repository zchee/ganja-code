//! A real attached CLI reads a real server's event journal through a loopback relay.

#![cfg(unix)]

use std::collections::HashSet;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use futures::StreamExt as _;
use ganja_client::Event;
use ganja_client::sse::{Frame, Frames};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::process::Command;

mod served_child;

const PASSWORD: &str = "local-relay-test";
const FIRST: &str = "first attached response";
const LAST: &str = "last attached response";

#[derive(Clone)]
struct Relay {
    upstream: String,
    http: reqwest::Client,
    cut: Arc<AtomicBool>,
}

async fn forward(State(relay): State<Relay>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let events = parts.uri.path() == "/event";
    let response = relay
        .http
        .request(parts.method, format!("{}{}", relay.upstream, parts.uri))
        .headers(parts.headers)
        .body(to_bytes(body, 1024 * 1024).await.expect("small request"))
        .send()
        .await
        .expect("server responds");
    let mut builder = Response::builder().status(response.status());
    for (key, value) in response.headers() {
        if !matches!(key.as_str(), "connection" | "transfer-encoding" | "content-length") {
            builder = builder.header(key, value);
        }
    }
    let mut frames = Frames::new();
    let bytes = response.bytes_stream().take_while(move |chunk| {
        let mut keep = true;
        if events && relay.cut.load(Ordering::SeqCst) && let Ok(bytes) = chunk {
            frames.push(bytes);
            while let Some(frame) = frames.pop() {
                if matches!(frame.expect("server frame"), Frame::Message(_, event) if matches!(*event, Event::PartDelta { .. })) {
                    keep = !relay.cut.swap(false, Ordering::SeqCst);
                    break;
                }
            }
        }
        futures::future::ready(keep)
    });
    builder.body(Body::from_stream(bytes)).expect("forward response")
}

async fn run(project: &tempfile::TempDir, format: &str, cut: bool) -> Output {
    let data = ganja_testkit::temp_dir();
    let config = ganja_testkit::temp_dir();
    let script = project.path().join("script.json");
    std::fs::write(project.path().join("note.txt"), "contents").expect("write note");
    let turns = serde_json::json!({"cadence_ms": 1, "turns":[
        {"text": FIRST, "tool_calls":[{"name":"read", "args":{"filePath":"note.txt"}}]},
        {"text": LAST}
    ]});
    std::fs::write(&script, turns.to_string()).expect("write script");
    let mut server = served_child::spawn_with(
        project.path(),
        data.path(),
        config.path(),
        data.path(),
        &script,
        &[
            ("GANJA_SERVER_PASSWORD", PASSWORD),
            ("GANJA_DISABLE_MODELS_FETCH", "1"),
            ("GANJA_PROVIDER", "fake"),
        ],
    );
    let announcement = server.announcement("server address");
    let port: u16 =
        announcement.trim().rsplit(':').next().expect("server port").parse().expect("numeric port");
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind relay");
    let address = listener.local_addr().expect("relay address");
    let cut = Arc::new(AtomicBool::new(cut));
    let app = Router::new().fallback(forward).with_state(Relay {
        upstream: format!("http://127.0.0.1:{port}"),
        http: reqwest::Client::builder().no_proxy().build().expect("upstream client"),
        cut: cut.clone(),
    });
    let relay = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut child = Command::new(env!("CARGO_BIN_EXE_ganja"));
    for name in served_child::UNINHERITED {
        child.env_remove(name);
    }
    child
        .current_dir(project.path())
        .env("HOME", data.path())
        .env("XDG_CONFIG_HOME", config.path())
        .env("XDG_DATA_HOME", data.path())
        .env("GANJA_SERVER_PASSWORD", PASSWORD)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .args([
            "run",
            "--attach",
            &format!("http://{address}"),
            "--format",
            format,
            "--agent",
            "build",
            "hello",
        ]);
    let output = tokio::time::timeout(served_child::DEADLINE, child.output())
        .await
        .expect("attached process exited")
        .expect("run attached child");
    relay.abort();
    assert!(!cut.load(Ordering::SeqCst), "server never delivered the delta that triggers the cut");
    output
}

fn records(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .expect("UTF-8 stdout")
        .lines()
        .map(|line| serde_json::from_str(line).expect("nd-JSON record"))
        .collect()
}

fn normalize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if matches!(
                    key.as_str(),
                    "sessionID" | "timestamp" | "id" | "call_id" | "started" | "completed"
                ) {
                    *child = Value::from("<minted>");
                } else {
                    normalize(child);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}

#[tokio::test]
async fn an_attached_run_survives_a_severed_connection() {
    for format in ["default", "json"] {
        let project = ganja_testkit::temp_dir();
        let baseline = run(&project, format, false).await;
        let interrupted = run(&project, format, true).await;
        for output in [&baseline, &interrupted] {
            assert!(
                output.status.success(),
                "{format}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(interrupted.stderr, baseline.stderr);
        if format == "json" {
            let mut raw = records(&interrupted.stdout);
            let mut uninterrupted = records(&baseline.stdout);
            for records in [&raw, &uninterrupted] {
                let mut ids = HashSet::new();
                for part in records.iter().filter_map(|record| record.get("part")) {
                    let id = part["id"].as_str().expect("part id");
                    assert!(ids.insert(id), "part emitted twice: {id}");
                }
                assert!(ids.len() >= 2, "multiple parts must have reached the reporter");
            }
            raw.iter_mut().chain(&mut uninterrupted).for_each(normalize);
            assert_eq!(raw, uninterrupted);
        } else {
            for output in [&baseline, &interrupted] {
                let stdout = std::str::from_utf8(&output.stdout).expect("UTF-8 text");
                for text in [FIRST, LAST] {
                    assert_eq!(stdout.matches(text).count(), 1, "{stdout:?}");
                }
            }
            assert_eq!(interrupted.stdout, baseline.stdout);
        }
    }
}
