//! A real attached CLI reads a real server's event journal through a loopback relay.

#![cfg(unix)]

use std::collections::HashSet;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Disconnect,
    ReplayFailure,
    RestartBeforeEvent,
    RestartDuringText,
    RefuseReply,
    InterruptReply,
}

impl Fault {
    fn restarts(self) -> bool {
        matches!(self, Self::RestartBeforeEvent | Self::RestartDuringText)
    }
}

#[derive(Clone)]
struct Relay {
    upstream: tokio::sync::watch::Receiver<String>,
    resume_requested: Arc<tokio::sync::Notify>,
    fault: Fault,
    http: reqwest::Client,
    cut: Arc<AtomicBool>,
    counts: Arc<Counts>,
}

#[derive(Default)]
struct Counts {
    prompts: AtomicUsize,
    replies: AtomicUsize,
    resumes: AtomicUsize,
}

async fn forward(State(relay): State<Relay>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let events = parts.uri.path() == "/event";
    if parts.uri.path().ends_with("/prompt_async") {
        relay.counts.prompts.fetch_add(1, Ordering::SeqCst);
    }
    if events && parts.headers.contains_key("last-event-id") {
        relay.counts.resumes.fetch_add(1, Ordering::SeqCst);
    }
    if parts.uri.path().ends_with("/reply") {
        relay.counts.replies.fetch_add(1, Ordering::SeqCst);
        match relay.fault {
            Fault::RefuseReply => {
                return Response::builder().status(409).body(Body::empty()).unwrap();
            }
            Fault::InterruptReply => {
                let interrupted = futures::stream::once(async {
                    Err::<&str, _>(std::io::Error::from(std::io::ErrorKind::ConnectionReset))
                });
                return Response::builder()
                    .status(503)
                    .body(Body::from_stream(interrupted))
                    .unwrap();
            }
            _ => {}
        }
    }
    let mut upstream = relay.upstream.clone();
    if events && relay.fault.restarts() && parts.headers.contains_key("last-event-id") {
        // A cursor-bearing read proves the child received the prompt acknowledgement.
        relay.resume_requested.notify_one();
        upstream.changed().await.expect("replacement server announced");
    }
    let address = upstream.borrow().clone();
    let response = relay
        .http
        .request(parts.method, format!("{address}{}", parts.uri))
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
    let body = if events {
        relay_events(Body::from_stream(response.bytes_stream()), relay)
    } else {
        Body::from_stream(response.bytes_stream())
    };
    builder.body(body).expect("forward response")
}

fn relay_events(body: Body, relay: Relay) -> Body {
    if !relay.cut.load(Ordering::SeqCst) {
        return body;
    }
    let state = (body.into_data_stream(), Vec::<u8>::new(), relay, false);
    Body::from_stream(futures::stream::try_unfold(
        state,
        |(mut chunks, mut buffer, relay, closed)| async move {
            if closed {
                return Ok(None);
            }
            let mut scan = 0;
            let end = loop {
                if let Some(i) = buffer[scan..].windows(2).position(|w| w == b"\n\n") {
                    break scan + i + 2;
                }
                scan = buffer.len().saturating_sub(1);
                let Some(chunk) = chunks.next().await else { return Ok(None) };
                buffer.extend_from_slice(&chunk?);
            };
            let bytes: Vec<_> = buffer.drain(..end).collect();
            let mut frames = Frames::new();
            frames.push(&bytes);
            let cut = match frames.pop().expect("complete frame").expect("server frame") {
                Frame::Message(_, event) => match relay.fault {
                    Fault::Disconnect | Fault::RestartDuringText => {
                        matches!(*event, Event::PartDelta { .. })
                    }
                    Fault::ReplayFailure => matches!(*event, Event::MessageFinished { .. }),
                    Fault::RestartBeforeEvent => true,
                    Fault::RefuseReply | Fault::InterruptReply => {
                        matches!(*event, Event::PermissionRequested { .. })
                    }
                    Fault::None => false,
                },
                _ => false,
            } && relay.cut.swap(false, Ordering::SeqCst);
            if cut && relay.fault != Fault::RestartDuringText {
                return Ok(None);
            }
            Ok::<_, axum::Error>(Some((bytes, (chunks, buffer, relay, cut))))
        },
    ))
}

#[tokio::test]
async fn a_cut_after_text_does_not_forward_another_frame_in_the_same_chunk() {
    let delta = Event::PartDelta {
        session_id: "ses_peer".to_owned().into(),
        message_id: "msg_answer".to_owned().into(),
        part_id: "prt_text".to_owned().into(),
        delta: "first".into(),
    };
    let frame = format!(
        "id: 00000000-0000-7000-8000-000000000000-1\nevent: message\ndata: {}\n\n",
        serde_json::to_string(&delta).expect("delta")
    );
    let relay = Relay {
        upstream: tokio::sync::watch::channel(String::new()).1,
        resume_requested: Arc::default(),
        fault: Fault::RestartDuringText,
        http: reqwest::Client::new(),
        cut: Arc::new(AtomicBool::new(true)),
        counts: Arc::default(),
    };
    let restart = relay.resume_requested.clone();
    let bytes = to_bytes(relay_events(Body::from(frame.repeat(2)), relay), 8192)
        .await
        .expect("relayed events");
    assert!(
        futures::poll!(Box::pin(restart.notified())).is_pending(),
        "the cut alone cannot trigger the restart"
    );
    assert_eq!(bytes.as_ref(), frame.as_bytes(), "forward exactly the first text delta");
}

async fn run(project: &tempfile::TempDir, format: &str, fault: Fault) -> Output {
    let data = ganja_testkit::temp_dir();
    let config = ganja_testkit::temp_dir();
    let script = project.path().join("script.json");
    std::fs::write(project.path().join("note.txt"), "contents").expect("write note");
    if matches!(fault, Fault::RefuseReply | Fault::InterruptReply) {
        std::fs::write(project.path().join("ganja.toml"), "[permission]\nread = \"ask\"\n")
            .expect("require permission to read fixture");
    }
    let turns = serde_json::json!({"cadence_ms": 1, "turns":[
        {"text": FIRST, "tool_calls":[{"name":"read", "args":{"filePath":"note.txt"}}]},
        {"text": LAST}
    ]});
    if fault != Fault::ReplayFailure {
        std::fs::write(&script, turns.to_string()).expect("write script");
    }
    let start = || {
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
        let port: u16 = announcement
            .trim()
            .rsplit(':')
            .next()
            .expect("server port")
            .parse()
            .expect("numeric port");
        (server, format!("http://127.0.0.1:{port}"))
    };
    let (server, upstream) = start();
    let (replace, upstream) = tokio::sync::watch::channel(upstream);
    let resume_requested = Arc::new(tokio::sync::Notify::new());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind relay");
    let address = listener.local_addr().expect("relay address");
    let cut = Arc::new(AtomicBool::new(fault != Fault::None));
    let counts = Arc::new(Counts::default());
    let app = Router::new().fallback(forward).with_state(Relay {
        counts: counts.clone(),
        upstream,
        resume_requested: resume_requested.clone(),
        fault,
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
    let restart = async {
        if fault.restarts() {
            resume_requested.notified().await;
            drop(server);
            let (replacement, address) = start();
            replace.send_replace(address);
            Some(replacement)
        } else {
            Some(server)
        }
    };
    let (output, _server) = tokio::time::timeout(served_child::DEADLINE, async {
        tokio::join!(child.output(), restart)
    })
    .await
    .expect("attached process exited");
    let output = output.expect("run attached child");
    relay.abort();
    assert!(!cut.load(Ordering::SeqCst), "server never delivered the delta that triggers the cut");
    if matches!(fault, Fault::RefuseReply | Fault::InterruptReply) {
        assert_eq!(counts.prompts.load(Ordering::SeqCst), 1, "one submitted prompt");
        assert_eq!(
            counts.resumes.load(Ordering::SeqCst),
            1,
            "the permission must arrive over replay"
        );
        assert_eq!(counts.replies.load(Ordering::SeqCst), 1, "the reply is never resent");
    }
    output
}

#[tokio::test]
async fn a_replayed_failure_is_reported_as_a_failure() {
    let project = ganja_testkit::temp_dir();
    let output = run(&project, "json", Fault::ReplayFailure).await;
    assert_eq!(output.status.code(), Some(1), "replayed finish must fail");
    let rows = records(&output.stdout);
    let errors: Vec<_> = rows.iter().filter(|row| row["type"] == "error").collect();
    assert_eq!(errors.len(), 1, "stdout: {rows:?}");
    assert!(errors[0]["error"].as_str().expect("failure detail").contains("cannot be read"));
}

#[tokio::test]
async fn a_failed_permission_reply_fails_the_run() {
    let message = "The permission reply was not acknowledged; the turn's outcome is unknown.";
    for fault in [Fault::RefuseReply, Fault::InterruptReply] {
        for format in ["json", "default"] {
            let project = ganja_testkit::temp_dir();
            let output = run(&project, format, fault).await;
            assert_eq!(output.status.code(), Some(1));
            if format == "json" {
                let records = records(&output.stdout);
                let errors: Vec<_> = records.iter().filter(|row| row["type"] == "error").collect();
                assert_eq!(errors.len(), 1, "stdout records: {records:?}");
                assert_eq!(errors[0]["error"], message);
            } else {
                let stderr = std::str::from_utf8(&output.stderr).expect("text diagnostics");
                assert_eq!(
                    stderr.lines().filter(|line| line.contains(message)).count(),
                    1,
                    "stderr: {stderr}"
                );
            }
        }
    }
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
async fn an_attached_run_fails_when_event_history_is_lost() {
    let message = "Event history was lost; the turn's outcome is unknown.";
    for fault in [Fault::RestartBeforeEvent, Fault::RestartDuringText] {
        for format in ["default", "json"] {
            let project = ganja_testkit::temp_dir();
            let output = run(&project, format, fault).await;
            assert_eq!(
                output.status.code(),
                Some(1),
                "lost history must not look like a completed turn"
            );
            let stdout = std::str::from_utf8(&output.stdout).expect("text output");
            if format == "json" {
                let records = records(&output.stdout);
                let errors: Vec<_> = records.iter().filter(|row| row["type"] == "error").collect();
                assert_eq!(errors.len(), 1, "stdout: {stdout}");
                assert_eq!(errors[0]["error"], message);
                assert!(
                    records.iter().all(|row| row["type"] != "text"),
                    "partial text on stdout: {stdout}"
                );
                assert_eq!(records.last(), Some(errors[0]));
            } else {
                let stderr = String::from_utf8(output.stderr).expect("text diagnostics");
                assert_eq!(
                    stderr.lines().filter(|line| line.contains(message)).count(),
                    1,
                    "stderr: {stderr}"
                );
                assert!(
                    !stdout.contains("first") && !stdout.contains("last"),
                    "partial text on stdout: {stdout}"
                );
            }
        }
    }
}

#[tokio::test]
async fn an_attached_run_survives_a_severed_connection() {
    for format in ["default", "json"] {
        let project = ganja_testkit::temp_dir();
        let baseline = run(&project, format, Fault::None).await;
        let interrupted = run(&project, format, Fault::Disconnect).await;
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
