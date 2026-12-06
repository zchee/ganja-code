//! What every socket-driving suite in this directory rebuilds otherwise: an
//! engine on a scripted provider, a server bound to an OS-assigned loopback
//! port, and an SSE frame parser.
//!
//! Not a test binary — `tests/support/` is a directory module, compiled only
//! into the binaries that declare `mod support;`.

// Compiled once per binary, and each binary uses its own subset; what one
// leaves unused another is built on, so the per-binary dead-code lint has
// nothing useful to say here.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use ganja_core::Engine;
use ganja_core::permission::Permissions;
use ganja_core::provider::ProviderEvent;
use ganja_core::tool::Registry;
use ganja_serve::{Credentials, DEFAULT_HOSTNAME, Handle, Listen, ServeConfig};
use ganja_testkit::{ScriptedProvider, says};
use secrecy::SecretString;

/// Run a server fixture on its own runtime, ending every async task before
/// returning its saved result to the test's assertions.
///
/// Call from a synchronous test: runtime shutdown must not block another runtime.
/// The fixtures use cooperative async server tasks, not unbounded blocking work.
/// Panics still drop this runtime after `block_on` has unwound.
pub fn server_fixture<F: std::future::Future>(exercise: impl FnOnce() -> F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    let outcome = runtime.block_on(exercise());
    // Aborting a shutdown wrapper detaches its inner accept task. Ending the
    // owning runtime also drops that task and every accepted connection task.
    runtime.shutdown_timeout(Duration::from_secs(5));
    outcome
}

/// A heartbeat quick enough that a suite sees one without waiting ten
/// seconds.
pub const FAST_HEARTBEAT: Duration = Duration::from_millis(50);

/// How long any single wait in these suites may take before the fixture is
/// declared broken.
pub const DEADLINE: Duration = Duration::from_secs(30);

/// An ephemeral engine playing `scripts`, with `tools` registered and every
/// call allowed or asked exactly as `permissions` says.
pub fn scripted_engine(
    scripts: Vec<Vec<ProviderEvent>>,
    tools: Registry,
    permissions: Permissions,
) -> Arc<Engine> {
    let (provider, _requests) = ScriptedProvider::new(scripts);

    Arc::new(Engine::new(provider, "scripted-model", Arc::new(tools), permissions))
}

/// The one-turn engine most suites open with: a scripted "hi", no tools, and
/// default permissions.
pub fn engine() -> Arc<Engine> {
    scripted_engine(vec![says("hi")], Registry::new(Vec::new()), Permissions::default())
}

/// A loopback config for the working directory, on an OS-assigned port so
/// parallel suites cannot collide, heartbeating fast.
pub fn loopback_config() -> ServeConfig {
    let directory = std::env::current_dir().expect("the working directory resolves");
    let mut config = ServeConfig::in_directory(directory, tcp(Some(0)));
    config.heartbeat = FAST_HEARTBEAT;

    config
}

/// A loopback TCP ask on `port` — the shape every suite here but the socket
/// one binds.
pub fn tcp(port: Option<u16>) -> Listen {
    Listen::Tcp {
        hostname: DEFAULT_HOSTNAME.to_owned(),
        port,
        credentials: credentials(),
        host_check: ganja_serve::HostCheck::Off,
    }
}

/// The loopback fixture with its listen swapped for `listen` — the same
/// directory, the same fast heartbeat, bound wherever the suite says.
pub fn with_listen(listen: Listen) -> ServeConfig {
    let mut config = loopback_config();
    config.listen = listen;

    config
}

/// Method/path pairs registered by the private TCP router. Fail on an unknown
/// registration shape rather than silently omitting a route from either suite.
pub fn tcp_routes() -> Vec<(reqwest::Method, &'static str)> {
    let (_, source) =
        include_str!("../../src/routes.rs").split_once("fn tcp_routes()").expect("TCP router");
    let (body, _) = source.split_once("\n}").expect("end of TCP router");
    let (_, registrations) = body.split_once("axum::Router::new()\n").expect("route registrations");
    let mut routes = Vec::new();
    for line in registrations
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
    {
        let (path, methods) = line
            .strip_prefix(".route(\"")
            .and_then(|line| line.strip_suffix("))"))
            .and_then(|line| line.split_once("\", "))
            .unwrap_or_else(|| panic!("unrecognized TCP route: {line}"));
        for handler in methods.split(").") {
            let (verb, _) = handler.split_once('(').expect("method with handler");
            let method = match verb {
                "get" => reqwest::Method::GET,
                "post" => reqwest::Method::POST,
                _ => panic!("unrecognized TCP method: {handler}"),
            };
            routes.push((method, path));
        }
    }
    assert!(!routes.is_empty(), "expected registered TCP routes");
    routes
}

/// The URL a socket-bound client is given: the host is a label, unread by
/// the router, because `reqwest` resolves nothing once a socket is set.
pub const SOCKET_URL: &str = "http://ganja";

/// A client bound to `path` and nothing else — one per socket, the rule
/// every caller of `unix_socket` in this workspace keeps.
pub fn socket_client(path: &Path) -> reqwest::Client {
    reqwest::Client::builder().unix_socket(path).build().expect("a socket-bound client builds")
}

/// The credential a `GANJA_SERVER_PASSWORD` export resolves to
/// (`Credentials::from_env`), built directly so no suite here mutates the
/// process environment.
pub fn credentials() -> Credentials {
    Credentials { username: "ganja".to_owned(), password: SecretString::from("hunter2".to_owned()) }
}

/// The `Authorization` header for [`credentials`].
pub fn basic() -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode("ganja:hunter2"))
}

/// A client for routes on a TCP fixture using [`credentials`].
pub fn tcp_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::AUTHORIZATION, basic().parse().expect("fixture header"));
    reqwest::Client::builder().default_headers(headers).build().expect("TCP fixture client")
}

/// An authenticated GET against a TCP fixture.
pub async fn get(url: String) -> reqwest::Result<reqwest::Response> {
    tcp_client().get(url).send().await
}

/// The base URL a suite drives `handle` at — a TCP one; the socket suite
/// speaks through a client bound to the path instead.
pub fn base_url(handle: &Handle) -> String {
    format!("http://{}", handle.address().tcp().expect("these suites bind tcp"))
}

/// One SSE frame: the event name and the data line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: String,
    pub event: String,
    pub data: String,
}

/// Every complete frame at the front of `buffer`, drained out of it; a
/// partial frame stays for the next read to finish.
pub fn drain_frames(buffer: &mut Vec<u8>) -> Vec<Frame> {
    let mut frames = Vec::new();

    while let Some(end) = find_blank_line(buffer) {
        let raw: Vec<u8> = buffer.drain(..end + 2).collect();
        let text = String::from_utf8_lossy(&raw);
        let mut event = String::new();
        let mut data = String::new();
        let mut id = String::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("event: ") {
                event = rest.to_owned();
            } else if let Some(rest) = line.strip_prefix("id: ") {
                id = rest.to_owned();
            } else if let Some(rest) = line.strip_prefix("data: ") {
                data = rest.to_owned();
            }
        }
        frames.push(Frame { id, event, data });
    }

    frames
}

fn find_blank_line(buffer: &[u8]) -> Option<usize> {
    buffer.windows(2).position(|pair| pair == b"\n\n")
}
