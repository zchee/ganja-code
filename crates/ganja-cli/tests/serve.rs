//! `ganja serve` end to end: the real binary comes up, says where it
//! listens on stdout, reports its per-launch token path on stderr, answers a real
//! socket, and a SIGTERM ends it cleanly — and the engine behind that socket
//! is assembled the way the other two frontends assemble theirs.
//!
//! Unix-only because the clean-shutdown half *is* the SIGTERM half; the
//! signal a supervisor sends is the thing under test.

#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command as Spawn;
use std::time::Instant;

use assert_cmd::Command;
use ganja_testkit::temp_dir as temporary;
use tempfile::TempDir;

mod served_child;

use served_child::{DEADLINE, Reaped};

/// A real `ganja serve` child, listening on a port the kernel picked.
struct Served {
    child: Reaped,
    address: std::net::SocketAddr,
    data: TempDir,
    attach_data: TempDir,
    _config: TempDir,
}

impl Served {
    /// Spawns the server in `project` and waits for it to announce itself.
    ///
    /// The child sets its own home and never inherits the developer's password,
    /// so this exercises the per-launch credential by default.
    fn in_project(project: &Path) -> Self {
        Self::on(project, "127.0.0.1", 0)
    }

    fn on(project: &Path, host: &str, port: u16) -> Self {
        Self::with_password(project, host, port, None)
    }

    fn with_password(project: &Path, host: &str, port: u16, password: Option<&str>) -> Self {
        let data = temporary();
        let config = temporary();
        let mut command = served_child::serve_command(
            project,
            data.path(),
            config.path(),
            config.path(),
            &project.join("script.json"),
        );
        if let Some(password) = password {
            command.env("GANJA_SERVER_PASSWORD", password);
        }
        command.env("RUST_LOG", "ganja=trace").args([
            "--hostname",
            host,
            "--port",
            &port.to_string(),
        ]);
        let mut child = Reaped::new(command.spawn().expect("start test server"));
        let line = child.announcement("the server's address line");
        let address: std::net::SocketAddr = line
            .trim()
            .strip_prefix("ganja server listening on http://")
            .expect("announced HTTP listener")
            .parse()
            .expect("bound socket address");
        assert_eq!(address.ip(), host.parse::<std::net::IpAddr>().expect("test IP"));
        if port != 0 {
            assert_eq!(address.port(), port);
        }
        Self { child, address, data, attach_data: temporary(), _config: config }
    }

    /// One `ganja run --attach` against this server, answering its stdout.
    ///
    /// Run from a directory that holds nothing, and with every home of its
    /// own: an attached run assembles no engine, no config and no tool
    /// registry, so anything the turn reflects came off the server's side of
    /// the socket rather than this process's.
    fn attached_run(&mut self, arguments: &[&str]) -> String {
        String::from_utf8(self.attached_output(arguments).stdout).expect("the output is text")
    }

    fn attached_output(&mut self, arguments: &[&str]) -> std::process::Output {
        let elsewhere = temporary();
        let config = temporary();

        let mut command = Command::new(env!("CARGO_BIN_EXE_ganja"));
        command
            .args(["run", "--attach", &format!("http://{}", self.address)])
            .args(arguments)
            .current_dir(elsewhere.path())
            .env("XDG_DATA_HOME", self.attach_data.path())
            .env("RUST_LOG", "trace")
            .env("XDG_CONFIG_HOME", config.path())
            .env("HOME", config.path())
            // A closed pipe: `run` reads standard input whole when it is not
            // a terminal, and `assert_cmd` pipes it whether or not it is fed.
            .write_stdin("");
        for name in served_child::UNINHERITED {
            command.env_remove(name);
        }
        let started = Instant::now();
        // Bounded like every other wait in this file: a run that never ends
        // otherwise holds the suite until nextest's own kill, with nothing
        // said about which side stopped.
        let output = command.timeout(DEADLINE).output().expect("the attached run runs");
        // Both sides of the socket, because either can be the one that broke:
        // the client's own diagnostics, and what the server had said by then.
        // The shape `attach.rs` fails with, for the same reasons.
        assert!(
            output.status.success(),
            "the attached run exits zero: it exited {} after {:?}; {}\n\
             its own standard output:\n{}\n\
             its own standard error:\n{}",
            output.status,
            started.elapsed(),
            self.child.state(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        output
    }

    /// Ends the server the way a supervisor would, and answers its stderr.
    fn stop(&mut self) -> String {
        let killed = Spawn::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(killed.success(), "the signal was delivered");

        let status = self.child.wait_for_exit("the server to exit on SIGTERM");
        assert!(status.success(), "a clean shutdown exits 0: {status}; {}", self.child.state());

        self.child.diagnostics()
    }
}

/// A script whose only turn says something and nothing else.
fn one_word() -> serde_json::Value {
    serde_json::json!({"cadence_ms": 1, "turns": [{"text": "script-finished-zarquon"}]})
}

#[tokio::test]
async fn readiness_accepts_a_foreign_host_only_with_a_configured_password() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string()).expect("script");
    let client = reqwest::Client::builder().no_proxy().timeout(DEADLINE).build().expect("client");
    for (password, expected) in [
        (None, reqwest::StatusCode::FORBIDDEN),
        (Some("fixture-password"), reqwest::StatusCode::OK),
    ] {
        let mut server = Served::with_password(project.path(), "127.0.0.1", 0, password);
        let response = client
            .get(format!("http://{}/readyz", server.address))
            .header(reqwest::header::HOST, "example.invalid")
            .send()
            .await;
        server.stop();
        assert_eq!(response.expect("readiness response").status(), expected);
    }
}

#[test]
fn a_non_loopback_serve_without_a_password_is_still_refused() {
    let project = temporary();
    let data = temporary();
    let config = temporary();
    let mut command = served_child::serve_command(
        project.path(),
        data.path(),
        config.path(),
        config.path(),
        &project.path().join("script.json"),
    );
    let reservation = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .expect("reserve a fixture port");
    let port = reservation.local_addr().expect("reserved port").port();
    let token = ganja_tool::socket::directory().join(format!("serve-0.0.0.0-{port}.token"));
    assert!(!token.try_exists().expect("check token before launch"));
    drop(reservation);
    command.args(["--hostname", "0.0.0.0", "--port", &port.to_string()]);
    let mut child = Reaped::new(command.spawn().expect("start CLI"));
    assert!(!child.wait_for_exit("credential refusal").success());
    let message = child.diagnostics();
    assert!(
        message.contains("GANJA_SERVER_PASSWORD") && message.contains("long random"),
        "{message}"
    );
    assert!(!message.contains("Server credential file:"));
    assert!(!token.try_exists().expect("check token after refusal"));
}

#[test]
fn serve_refuses_a_runtime_directory_it_does_not_own() {
    use std::os::unix::fs::PermissionsExt as _;

    let parent = temporary();
    let directory = parent.path().join("runtime");
    std::fs::create_dir(&directory).expect("create fixture directory");
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777))
        .expect("set fixture mode independently of the umask");
    let refusal = ganja_serve::socket::prepare_directory(&directory)
        .expect_err("the existing directory is not private");
    assert!(refusal.to_string().contains(directory.to_str().expect("temporary path")));
    assert!(matches!(
        refusal,
        ganja_serve::ServeError::UnsafeSocketDirectory {
            path,
            reason: ganja_serve::socket::DirectoryRefusal::Permissions { mode: 0o777 },
        } if path == directory
    ));
    assert_eq!(std::fs::read_dir(&directory).expect("read fixture").count(), 0);
}

/// The CLI mints the per-launch token, so this exercises the real server and attaching process.
#[test]
fn serve_without_a_password_writes_a_private_token_and_attach_reads_it() {
    use std::os::unix::fs::PermissionsExt as _;

    use base64::Engine as _;

    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string()).expect("script");
    let mut served = Served::in_project(project.path());
    let directory = ganja_tool::socket::directory();
    let path = directory.join(format!("serve-127.0.0.1-{}.token", served.address.port()));
    assert_eq!(
        std::fs::metadata(&directory).expect("runtime directory").permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(&path).expect("token file").permissions().mode() & 0o777,
        0o600
    );
    let token = std::fs::read_to_string(&path).expect("read this server's token");
    assert!(!token.trim().is_empty());
    let attached = served.attached_output(&["hi"]);
    assert!(String::from_utf8_lossy(&attached.stdout).contains("script-finished-zarquon"));
    let server_stderr = served.stop();
    assert!(server_stderr.contains(path.to_str().expect("runtime path is ASCII")));
    let attach_stderr = String::from_utf8_lossy(&attached.stderr);
    let encoded =
        base64::engine::general_purpose::STANDARD.encode(format!("ganja:{}", token.trim()));
    for (process, stderr) in
        [("server", server_stderr.as_str()), ("attach", attach_stderr.as_ref())]
    {
        assert!(!stderr.contains(token.trim()), "the launch token reached {process} stderr");
        assert!(!stderr.contains(&encoded), "the Basic credential reached {process} stderr");
    }
    for (process, data) in [("server", &served.data), ("attach", &served.attach_data)] {
        let mut logged = false;
        let mut logged_request = false;
        for entry in
            std::fs::read_dir(data.path().join("ganja/log")).expect("process log directory")
        {
            let log =
                std::fs::read_to_string(entry.expect("daily log entry").path()).expect("daily log");
            assert!(!log.contains(token.trim()), "the launch token reached a {process} log");
            assert!(!log.contains(&encoded), "the Basic credential reached a {process} log");
            logged |= !log.is_empty();
            logged_request |= log
                .lines()
                .any(|line| line.contains("ganja_serve::routes") && line.contains("serving"));
        }
        assert!(logged, "expected a nonempty {process} log");
        if process == "server" {
            assert!(logged_request, "the server must have logged an attach request");
        }
    }
}

#[test]
fn serve_comes_up_answers_health_and_dies_cleanly_on_sigterm() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string())
        .expect("the script is writable");
    let mut served = Served::in_project(project.path());

    // The reported address answers: one raw HTTP request, closed after.
    let mut socket = TcpStream::connect(("127.0.0.1", served.address.port()))
        .expect("the reported address accepts");
    socket.set_read_timeout(Some(DEADLINE)).expect("a read timeout installs");
    socket
        .write_all(b"GET /global/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("the request writes");
    let mut answer = String::new();
    socket.read_to_string(&mut answer).expect("the response reads");
    assert!(answer.starts_with("HTTP/1.1 401"), "health requires a credential: {answer:?}");
    assert!(answer.to_ascii_lowercase().contains("www-authenticate: basic"));
    assert!(served.stop().contains("Server credential file:"));
}

/// A supervisor may signal the moment it reads the address line, and the
/// server must already be listening for that signal when it says the line.
///
/// No health round trip first, which is the difference from the test above:
/// that one gives the server a whole HTTP exchange to finish starting before
/// the TERM, and still failed on a loaded CI runner (bead `0dj9`) because the
/// listener was registered *after* the line was flushed — a TERM landing in
/// between took the default disposition and killed the process outright,
/// `signal: 15` where a clean shutdown exits 0. Signalling on the line itself
/// is the narrowest a supervisor can be, so it is the case that pins the
/// order: register first, announce second.
#[test]
fn a_sigterm_sent_the_instant_the_address_line_appears_still_exits_cleanly() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string())
        .expect("the script is writable");

    Served::in_project(project.path()).stop();
}

#[test]
fn the_token_file_is_removed_on_orderly_exit() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string()).expect("script");
    let mut server = Served::in_project(project.path());
    let path = ganja_tool::socket::directory()
        .join(format!("serve-127.0.0.1-{}.token", server.address.port()));
    let port = server.address.port();
    let published = path.is_file();
    server.stop();
    assert!(published, "the token file must exist when the address is announced");
    assert!(!path.try_exists().expect("check after shutdown"));

    // A read-only stdout makes the announcement fail after the token is published.
    let data = temporary();
    let config = temporary();
    let mut command = served_child::serve_command(
        project.path(),
        data.path(),
        config.path(),
        config.path(),
        &project.path().join("script.json"),
    );
    command
        .args(["--port", &port.to_string()])
        .stdout(std::fs::File::open("/dev/null").expect("open read-only stdout"));
    let mut child = Reaped::new(command.spawn().expect("start fixture"));
    assert!(!child.wait_for_exit("announcement failure").success());
    let stderr = child.diagnostics();
    assert!(
        stderr.contains(path.to_str().expect("ASCII path"))
            && stderr.contains("failed to write the address line")
    );
    assert!(!path.try_exists().expect("check after error"));
}

#[test]
fn two_loopback_servers_on_one_port_keep_separate_tokens() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string()).expect("script");
    let mut v4 = Served::on(project.path(), "127.0.0.1", 0);
    let port = v4.address.port();
    let mut v6 = Served::on(project.path(), "::1", port);
    let directory = ganja_tool::socket::directory();
    let first =
        std::fs::read(directory.join(format!("serve-127.0.0.1-{port}.token"))).expect("IPv4 token");
    let second =
        std::fs::read(directory.join(format!("serve-__1-{port}.token"))).expect("IPv6 token");
    assert!(first != second, "independent launches must not share a token");
    assert!(v4.attached_run(&["hi"]).contains("script-finished-zarquon"));
    assert!(v6.attached_run(&["hi"]).contains("script-finished-zarquon"));
    v4.stop();
    v6.stop();
}

#[test]
fn a_token_file_left_by_a_killed_server_is_replaced_on_the_next_bind() {
    let project = temporary();
    std::fs::write(project.path().join("script.json"), one_word().to_string()).expect("script");
    let first = Served::in_project(project.path());
    let port = first.address.port();
    let path = ganja_tool::socket::directory().join(format!("serve-127.0.0.1-{port}.token"));
    let original = std::fs::read(&path).expect("first launch token");
    drop(first); // Reaped kills and waits for the child.
    assert!(path.is_file(), "abrupt exit leaves the file behind");
    let mut next = Served::on(project.path(), "127.0.0.1", port);
    assert!(std::fs::read(&path).expect("second launch token") != original, "token did not rotate");
    assert!(next.attached_run(&["hi"]).contains("script-finished-zarquon"));
    next.stop();
    assert!(!path.try_exists().expect("check retired token"));
}

/// What the prompt offers, a call over the socket can load.
///
/// `serve` assembles its engine the way `run` and the UI assemble theirs, so
/// the skill tool it installs has to hold the roots its own prompt was
/// composed from. A server that advertised a skill and then refused to load it
/// would be lying to the model about what it can do, and this is the one
/// frontend no in-process test reaches — the client here is the binary itself,
/// which renders whatever the server's event stream carried and nothing of its
/// own.
#[test]
fn a_skill_beside_the_served_project_loads_over_the_socket() {
    let project = temporary();
    std::fs::write(
        project.path().join("script.json"),
        serde_json::json!({
            "cadence_ms": 1,
            "turns": [
                {
                    "text": "loading it",
                    "tool_calls": [{"name": "skill", "args": {"name": "porting"}}],
                },
                {"text": "script-finished-zarquon"},
            ],
        })
        .to_string(),
    )
    .expect("the script is writable");
    let skill = project.path().join(".ganja").join("skills").join("porting");
    std::fs::create_dir_all(&skill).expect("the skill's directory is creatable");
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: porting\ndescription: How to port a module.\n---\nRead the upstream file first.\n",
    )
    .expect("the skill is writable");

    let mut served = Served::in_project(project.path());
    let stdout = served.attached_run(&["--format", "json", "load the porting skill"]);

    assert!(
        stdout.contains("script-finished-zarquon"),
        "the whole script has to have run: {stdout:?}"
    );
    assert!(
        stdout.contains("<skill_content name=\\\"porting\\\">")
            && stdout.contains("Read the upstream file first."),
        "the call is handed the skill's own instructions: {stdout:?}"
    );
    // The failure this exists to catch spells itself out, so name it: a tool
    // holding no roots answers every call with this sentence, whatever the
    // prompt beside it offered.
    assert!(
        !stdout.contains("Available skills: none"),
        "and the tool was handed the roots the prompt was composed from: {stdout:?}"
    );

    served.stop();
}
