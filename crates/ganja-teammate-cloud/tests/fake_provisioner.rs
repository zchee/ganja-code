//! The control-plane contract is independent of the worker's HTTP listener.

use std::sync::Arc;

use ganja_team::MemberName;
use ganja_teammate_cloud::provisioner::{
    Author, Bootstrap, Endpoint, Provisioner, WorkerSpec, WorkerState,
};
use ganja_testkit::provisioner::FakeProvisioner;
use http::HeaderMap;
use secrecy::SecretString;
use tokio::sync::Notify;

#[path = "fake_provisioner/health_record.rs"]
mod health_record;

fn fixture(name: &str) -> (FakeProvisioner, WorkerSpec) {
    let endpoint = Endpoint {
        base_url: "http://127.0.0.1:1".to_owned(),
        headers: HeaderMap::new(),
        username: "ganja".to_owned(),
        password: SecretString::from("synthetic-password"),
    };
    let spec = WorkerSpec {
        name: MemberName::parse(name).expect("member name"),
        lead: MemberName::parse("team-lead").expect("lead name"),
        bootstrap: Bootstrap {
            repository: "https://example.invalid/repo.git".to_owned(),
            reference: "main".to_owned(),
            branch: format!("workers/{name}"),
            author: Author { name: name.to_owned(), email: "worker@example.invalid".to_owned() },
            deadline_secs: 180,
        },
        git_host: "example.invalid".to_owned(),
    };
    (FakeProvisioner::from_endpoint(endpoint), spec)
}

#[cfg(unix)]
struct HeldInbox {
    path: std::path::PathBuf,
    paired: tokio::sync::oneshot::Receiver<()>,
    release: std::sync::mpsc::Sender<Vec<u8>>,
    writer: std::thread::JoinHandle<()>,
}

#[cfg(unix)]
impl HeldInbox {
    fn install(path: std::path::PathBuf) -> Self {
        std::fs::remove_file(&path).expect("remove inbox before installing FIFO");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .args(["-m", "600"])
                .arg(&path)
                .status()
                .expect("mkfifo")
                .success()
        );
        let (paired, reader) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<Vec<u8>>();
        let fifo = path.clone();
        let runtime = tokio::runtime::Handle::current();
        let writer = std::thread::spawn(move || {
            use std::io::Write as _;
            use std::time::{Duration, Instant};

            let _runtime = runtime.enter();
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut file = loop {
                if paired.is_closed() {
                    return;
                }
                // A blocking FIFO open would strand this thread if no read starts.
                match tokio::net::unix::pipe::OpenOptions::new().open_sender(&fifo) {
                    Ok(sender) => {
                        break std::fs::File::from(sender.into_blocking_fd().expect("FIFO file"));
                    }
                    Err(error) => {
                        assert!(Instant::now() < deadline, "FIFO reader never paired: {error}");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
            };
            if paired.send(()).is_ok()
                && let Ok(contents) = released.recv()
            {
                file.write_all(&contents).expect("deliver inbox contents");
            }
        });
        Self { path, paired: reader, release, writer }
    }

    fn finish(self, observed: Vec<u8>, on_disk: &[u8]) {
        std::fs::remove_file(&self.path).expect("unlink paired FIFO");
        std::fs::write(&self.path, on_disk).expect("restore regular inbox");
        self.release.send(observed).expect("release native operation");
        self.writer.join().expect("FIFO writer joins");
    }

    async fn wait_paired(&mut self) {
        use tokio::sync::oneshot::error::TryRecvError;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match self.paired.try_recv() {
                Ok(()) => return,
                Err(TryRecvError::Closed) => panic!("FIFO writer exited before opening"),
                Err(TryRecvError::Empty) => {
                    assert!(std::time::Instant::now() < deadline, "runner never opened FIFO");
                    tokio::task::yield_now().await;
                }
            }
        }
    }
}

#[cfg(unix)]
async fn blocked_runner_read(hosted: &Hosted) -> HeldInbox {
    let mut inbox = HeldInbox::install(hosted.inbox());
    inbox.wait_paired().await;
    inbox
}

#[cfg(unix)]
#[tokio::test]
async fn a_cloud_runner_exits_without_retaining_its_registry() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_finished().await;
    let weak = Arc::downgrade(&hosted.registry);
    let HeldInbox { release, writer, .. } = blocked_runner_read(&hosted).await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker before deletion");
    tokio::time::timeout(std::time::Duration::from_secs(3), hosted.registry.shutdown())
        .await
        .expect("registry shutdown while native read remains blocked");
    assert_eq!(hosted.provisioner.current(&worker), WorkerState::Gone);
    let Hosted { home, registry, door, server, .. } = hosted;
    drop((door, registry));
    assert!(weak.upgrade().is_none(), "blocked payload must not retain registry");
    release.send(Vec::new()).expect("release FIFO");
    writer.join().expect("writer");
    server.close().await.expect("server close");
    drop(home);
}

#[cfg(unix)]
#[test]
fn the_process_exits_after_bounded_cloud_cleanup() {
    const CHILD: &str = "GANJA_TEST_CLOUD_EXIT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let hosted = Hosted::new().await;
            hosted.start().await;
            hosted.wait_finished().await;
            let HeldInbox { release, writer, .. } = blocked_runner_read(&hosted).await;
            std::mem::forget(release);
            drop(writer);
            let worker = hosted.provisioner.worker(&hosted.name).expect("worker before deletion");
            tokio::time::timeout(std::time::Duration::from_secs(3), hosted.registry.shutdown()).await.expect("registry and runners return");
            assert_eq!(hosted.provisioner.current(&worker), WorkerState::Gone);
            hosted.server.close().await.expect("server close");
            println!("kill attempted; Gone confirmed; registry and runner returned; FIFO delivery pending");
        });
        drop(runtime);
        println!("ordinary runtime destruction returned");
        return;
    }
    let home = tempfile::tempdir().expect("child isolation");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "the_process_exits_after_bounded_cloud_cleanup", "--nocapture"])
        .env(CHILD, "1")
        .env("XDG_DATA_HOME", home.path())
        .env("GANJA_CONFIG_HOME", home.path())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("child");
    // The launch allowance is separate from the fixture's one-second cleanup budget.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if child.try_wait().expect("child status").is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().expect("kill timed-out child");
            let output = child.wait_with_output().expect("reap timed-out child");
            panic!(
                "normal process exit exceeded the bound: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("actual process wait");
    assert!(output.status.success(), "child failed: {}", String::from_utf8_lossy(&output.stderr));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("ordinary runtime destruction returned")
    );
}

#[tokio::test]
async fn creation_returns_suspended_and_delete_accepts_running_workers() {
    let (provisioner, spec) = fixture("worker");
    let worker = provisioner.spawn(&spec).await.expect("spawn");
    assert_eq!(provisioner.current(&worker), WorkerState::Suspended);
    assert!(provisioner.resume(&worker).await.expect("resume").was_suspended);
    assert!(!provisioner.resume(&worker).await.expect("resume again").was_suspended);
    assert_eq!(
        provisioner.suspend(&worker).await.expect("suspend"),
        ganja_teammate_cloud::provisioner::SuspendOutcome::Suspended
    );
    assert_eq!(
        provisioner.suspend(&worker).await.expect("suspend again"),
        ganja_teammate_cloud::provisioner::SuspendOutcome::AlreadySuspended
    );
    provisioner.resume(&worker).await.expect("running before delete");
    provisioner.kill(&worker).await.expect("delete running");
    assert_eq!(provisioner.state(&worker).await.expect("state"), WorkerState::Gone);
    assert!(provisioner.spawn(&spec).await.is_err(), "an old identity must not be reused");
}

#[tokio::test]
async fn owner_recovery_does_not_fence_an_independent_router_wake() {
    let (provisioner, spec) = fixture("worker");
    let worker = provisioner.spawn(&spec).await.expect("spawn");
    provisioner.resume(&worker).await.expect("resume");
    let release = Arc::new(Notify::new());
    let wake = provisioner.delayed_wake(&worker, Arc::clone(&release));
    provisioner.owner_recover(&worker);
    assert_eq!(provisioner.current(&worker), WorkerState::Suspended);
    release.notify_one();
    wake.await.expect("delayed router task");
    assert_eq!(provisioner.current(&worker), WorkerState::Running);
}

#[tokio::test]
async fn a_late_dispatch_cannot_recreate_a_retired_identity_or_wake_its_replacement() {
    let (provisioner, spec) = fixture("worker");
    let worker = provisioner.spawn(&spec).await.expect("spawn");
    let release = Arc::new(Notify::new());
    let wake = provisioner.delayed_wake(&worker, Arc::clone(&release));
    provisioner.kill(&worker).await.expect("delete");
    let mut replacement = spec;
    replacement.name = MemberName::parse("replacement").expect("new member name");
    let replacement = provisioner.spawn(&replacement).await.expect("replacement");
    release.notify_one();
    wake.await.expect("delayed router task");
    assert_eq!(provisioner.current(&worker), WorkerState::Gone);
    assert_eq!(provisioner.current(&replacement), WorkerState::Suspended);
}

#[derive(Debug)]
struct InitHealthProxy {
    provisioner: Arc<FakeProvisioner>,
    address: std::net::SocketAddr,
    target: Arc<std::sync::Mutex<Option<std::net::SocketAddr>>>,
}

#[async_trait::async_trait]
impl Provisioner for InitHealthProxy {
    async fn spawn(
        &self,
        spec: &WorkerSpec,
    ) -> Result<
        ganja_teammate_cloud::provisioner::Worker,
        ganja_teammate_cloud::provisioner::ProvisionError,
    > {
        let mut worker = self.provisioner.spawn(spec).await?;
        let target = url::Url::parse(&worker.endpoint.base_url).expect("fake router URL");
        *self.target.lock().expect("proxy target") = Some(std::net::SocketAddr::new(
            target.host_str().expect("fake router host").parse().expect("loopback IP"),
            target.port().expect("fake router port"),
        ));
        worker.endpoint.base_url = format!("http://{}", self.address);
        Ok(worker)
    }

    async fn resume(
        &self,
        worker: &ganja_teammate_cloud::provisioner::Worker,
    ) -> Result<
        ganja_teammate_cloud::provisioner::Resumed,
        ganja_teammate_cloud::provisioner::ProvisionError,
    > {
        self.provisioner.resume(worker).await
    }

    async fn suspend(
        &self,
        worker: &ganja_teammate_cloud::provisioner::Worker,
    ) -> Result<
        ganja_teammate_cloud::provisioner::SuspendOutcome,
        ganja_teammate_cloud::provisioner::ProvisionError,
    > {
        self.provisioner.suspend(worker).await
    }

    async fn state(
        &self,
        worker: &ganja_teammate_cloud::provisioner::Worker,
    ) -> Result<WorkerState, ganja_teammate_cloud::provisioner::ProvisionError> {
        self.provisioner.state(worker).await
    }

    async fn kill(
        &self,
        worker: &ganja_teammate_cloud::provisioner::Worker,
    ) -> Result<(), ganja_teammate_cloud::provisioner::ProvisionError> {
        self.provisioner.kill(worker).await
    }

    fn describe(&self, worker: &ganja_teammate_cloud::provisioner::Worker) -> String {
        self.provisioner.describe(worker)
    }
}

#[derive(Clone, Copy)]
enum LaunchHealthFault {
    InitRefusal,
    ConnectionFailure,
    Refused,
    Reset,
    Decode,
    Deadline,
}

struct InitHealthWire {
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
    health_requests: Arc<std::sync::atomic::AtomicUsize>,
    dropped_health_requests: Arc<std::sync::atomic::AtomicUsize>,
}

impl InitHealthWire {
    async fn new(
        provisioner: Arc<FakeProvisioner>,
        fault: LaunchHealthFault,
    ) -> (Arc<InitHealthProxy>, Self) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("proxy listener");
        let address = listener.local_addr().expect("proxy address");
        let (outage, mut outages) =
            tokio::sync::mpsc::channel::<tokio::sync::oneshot::Sender<()>>(1);
        let target = Arc::new(std::sync::Mutex::new(None));
        let cancel = tokio_util::sync::CancellationToken::new();
        let health_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dropped_health_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let task = tokio::spawn({
            let target = Arc::clone(&target);
            let cancel = cancel.clone();
            let health_requests = Arc::clone(&health_requests);
            let dropped_health_requests = Arc::clone(&dropped_health_requests);
            async move {
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        Some(result) = connections.join_next() => result.expect("proxy connection"),
                        Some(closed) = outages.recv() => {
                            drop(listener);
                            closed.send(()).expect("listener outage begins");
                            // Keep refusing until teardown; bootstrap forwarding runs
                            // in its own task and can still complete after this close.
                            cancel.cancelled().await;
                            break;
                        }
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.expect("proxy accept");
                            let target = *target.lock().expect("proxy target");
                            let health_requests = Arc::clone(&health_requests);
                            let dropped_health_requests = Arc::clone(&dropped_health_requests);
                            let outage = outage.clone();
                            connections.spawn(async move {
                                let mut reader = tokio::io::BufReader::new(socket);
                                let mut head = String::new();
                                let received = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                                    loop {
                                        let mut line = String::new();
                                        if reader.read_line(&mut line).await.expect("request head") == 0 {
                                            return false;
                                        }
                                        assert!(head.len() + line.len() <= 16_384, "bounded fixture head");
                                        if line == "\r\n" { break; }
                                        if !line.to_ascii_lowercase().starts_with("connection:") {
                                            head.push_str(&line);
                                        }
                                    }
                                    true
                                }).await.expect("proxy receives request head");
                                if !received { return; }
                                if matches!(fault, LaunchHealthFault::Refused) && head.starts_with("POST /bootstrap ") {
                                    let (closed, acknowledged) = tokio::sync::oneshot::channel();
                                    outage.send(closed).await.expect("request listener outage");
                                    acknowledged.await.expect("listener closed before bootstrap returns");
                                }
                                if head.starts_with("GET /global/health ") {
                                    let attempt = health_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    if matches!(fault, LaunchHealthFault::ConnectionFailure) && attempt == 0 {
                                        dropped_health_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                        return;
                                    }
                                    if matches!(fault, LaunchHealthFault::Reset) && attempt == 0 {
                                        reader.get_ref().set_zero_linger().expect("reset on close");
                                        return;
                                    }
                                    if matches!(fault, LaunchHealthFault::Deadline) {
                                        std::future::pending::<()>().await;
                                    }
                                    let reply = match (fault, attempt) {
                                        (LaunchHealthFault::Decode, 0) => Some("HTTP/1.1 200 OK\r\nContent-Length: 21\r\nX-Canary: header-canary-9c81\r\nConnection: close\r\n\r\nbody-canary-4f32-json"),
                                        (LaunchHealthFault::InitRefusal, 0) => Some("HTTP/1.1 404 Not Found\r\nganja-serve-epoch: 01900000-0000-7000-8000-000000000001\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                                        (LaunchHealthFault::InitRefusal, 1) => Some("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                                        _ => None,
                                    };
                                    if let Some(reply) = reply {
                                        reader.get_mut().write_all(reply.as_bytes()).await.expect("health refusal");
                                        return;
                                    }
                                }
                                // One request per connection keeps the scripted health boundary observable;
                                // Tokio supplies streaming forwarding, including the event response.
                                head.push_str("Connection: close\r\n\r\n");
                                let mut upstream = tokio::net::TcpStream::connect(target.expect("spawn set target")).await.expect("fake router connection");
                                upstream.write_all(head.as_bytes()).await.expect("forward head");
                                upstream.write_all(reader.buffer()).await.expect("forward buffered body");
                                let mut socket = reader.into_inner();
                                let _closed = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
                            });
                        }
                    }
                }
                connections.abort_all();
                while let Some(result) = connections.join_next().await {
                    if let Err(error) = result {
                        assert!(error.is_cancelled(), "proxy task: {error}");
                    }
                }
            }
        });
        (
            Arc::new(InitHealthProxy { provisioner, address, target }),
            Self { cancel, task, health_requests, dropped_health_requests },
        )
    }

    async fn close(self) {
        self.cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(3), self.task)
            .await
            .expect("proxy joins")
            .expect("proxy task");
    }
}

struct Hosted {
    home: tempfile::TempDir,
    storage: ganja_core::Storage,
    session: ganja_protocol::SessionId,
    root: ganja_team::TeamsRoot,
    team: ganja_team::TeamName,
    name: String,
    registry: Arc<ganja_core::teammate::TeammateRegistry>,
    door: ganja_core::Teammates,
    backend: Arc<ganja_teammate_cloud::CloudBackend>,
    provisioner: Arc<FakeProvisioner>,
    server: ganja_testkit::provisioner::FakeServer,
    init_health_wire: Option<InitHealthWire>,
}

impl Hosted {
    async fn new() -> Self {
        Self::with_deadline(std::time::Duration::from_secs(5)).await
    }

    async fn with_deadline(launch: std::time::Duration) -> Self {
        Self::configured(launch, None).await
    }

    async fn configured(
        launch: std::time::Duration,
        health_fault: Option<LaunchHealthFault>,
    ) -> Self {
        let (provider, _) = ganja_testkit::ScriptedProvider::new(vec![
            ganja_testkit::says("first answer"),
            ganja_testkit::says("second answer"),
            ganja_testkit::says("third answer"),
        ]);
        Self::with_provider(launch, health_fault, provider, ganja_serve::EventJournal::default())
            .await
    }

    async fn with_provider(
        launch: std::time::Duration,
        health_fault: Option<LaunchHealthFault>,
        provider: Arc<dyn ganja_core::provider::Provider>,
        journal: ganja_serve::EventJournal,
    ) -> Self {
        Self::with_watch(launch, health_fault, provider, journal, false).await
    }

    async fn with_watch(
        launch: std::time::Duration,
        health_fault: Option<LaunchHealthFault>,
        provider: Arc<dyn ganja_core::provider::Provider>,
        journal: ganja_serve::EventJournal,
        liveness_watch: bool,
    ) -> Self {
        Self::delivery_log();
        let home = tempfile::tempdir().expect("fixture home");
        let storage = ganja_core::Storage::open(home.path().join("storage"));
        let session = ganja_testkit::seed_session(&storage, 0);
        let engine = Arc::new(ganja_core::Engine::persistent(
            provider,
            "fake",
            Arc::new(ganja_core::tool::Registry::new(Vec::new())),
            ganja_core::permission::Permissions::default(),
            storage.clone(),
        ));
        engine.resume(&session).await.expect("seeded session resumes");
        let mut config = ganja_testkit::provisioner::ServeConfig::in_directory(
            home.path().to_owned(),
            ganja_testkit::provisioner::worker_listen("ganja", "test-password"),
        );
        config.storage = Some(storage.clone());
        config.journal = journal;
        let (provisioner, server) =
            FakeProvisioner::serving(engine, config, "ganja", "test-password")
                .await
                .expect("two phase fake");
        let provisioner = Arc::new(provisioner);
        let (backend_provisioner, init_health_wire): (Arc<dyn Provisioner>, _) =
            if let Some(fault) = health_fault {
                let (proxy, wire) = InitHealthWire::new(Arc::clone(&provisioner), fault).await;
                (proxy, Some(wire))
            } else {
                (provisioner.clone(), None)
            };
        let root = ganja_team::TeamsRoot::new(home.path().join("teams"));
        let team = ganja_team::TeamName::parse("cloud-test").expect("team");
        let name = format!("worker-{}", ganja_protocol::SessionId::ascending().as_str());
        let registry = Arc::new(ganja_core::teammate::TeammateRegistry::new(
            root.clone(),
            team.clone(),
            "lead-session",
            home.path(),
        ));
        let cloud = ganja_teammate_cloud::CloudBackend::configured(
            ganja_core::config::CloudConfig {
                liveness_watch,
                provisioner: "fake".to_owned(),
                username: "ganja".to_owned(),
                no_reply_email: "test@example.invalid".to_owned(),
                git_host: "example.invalid".to_owned(),
                bootstrap: ganja_core::config::CloudBootstrap {
                    repository: "https://example.invalid/repo.git".to_owned(),
                    reference: "main".to_owned(),
                    branch_prefix: "workers".to_owned(),
                },
            },
            backend_provisioner,
            Some(SecretString::from("test-password")),
            ganja_teammate_cloud::state::Deadlines {
                launch,
                bootstrap: std::time::Duration::from_secs(5),
                health: std::time::Duration::from_secs(3),
                quiesce: std::time::Duration::from_millis(200),
                cleanup: std::time::Duration::from_secs(1),
                // A held turn must outlive the two control-plane observations.
                terminal: if liveness_watch {
                    ganja_teammate_cloud::state::TERMINAL_RECONCILE_DEADLINE
                } else {
                    std::time::Duration::from_secs(2)
                },
            },
        );
        let backend = Arc::new(cloud);
        let door = ganja_core::Teammates::new(
            Arc::clone(&registry),
            ganja_core::Backends::new().with(backend.clone()),
        );
        Self {
            home,
            storage,
            session,
            root,
            team,
            name,
            registry,
            door,
            backend,
            provisioner,
            server,
            init_health_wire,
        }
    }

    async fn start(&self) {
        self.door
            .start(
                ganja_testkit::spawn_with_prompt(&self.name, Some("cloud"), "first request"),
                &ganja_testkit::caller(self.home.path()),
                &ganja_testkit::AllowSpawn,
            )
            .await
            .expect("cloud spawn");
    }

    async fn start_with_queue(&self, queued: &[&str]) {
        use ganja_testkit::provisioner::ProvisionOperation;

        let release = self.provisioner.hold_next(ProvisionOperation::Resume);
        let mut launch = Box::pin(self.start());
        tokio::select! {
            () = &mut launch => panic!("launch must remain held"),
            () = self.wait_for("launch reaches resume", || self.resumes() == 1) => {},
        }
        for text in queued {
            self.send(text);
        }
        release.notify_one();
        launch.await;
    }

    async fn start_with_held_prompt(&self, queued: &[&str]) -> Arc<Notify> {
        let release =
            self.server.hold_next(&format!("/session/{}/prompt_async", self.session.as_str()));
        self.start_with_queue(queued).await;
        self.wait_for("first prompt reaches the fixture", || self.prompts() == 1).await;
        release
    }

    async fn wait_for(&self, reason: &str, satisfied: impl Fn() -> bool) {
        // Native mailbox workers and the OS network are not on Tokio's clock.
        let watchdog = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !satisfied() {
            assert!(
                std::time::Instant::now() < watchdog,
                "{reason}: {}",
                self.boundary_diagnostics()
            );
            tokio::task::yield_now().await;
        }
    }

    fn prompts(&self) -> usize {
        self.server
            .requests()
            .iter()
            .filter(|request| request.path.ends_with("/prompt_async"))
            .count()
    }

    fn history_and_prompt_requests(&self) -> Vec<(&'static str, Option<usize>)> {
        let message_path = format!("/session/{}/message", self.session.as_str());
        let prompt_path = format!("/session/{}/prompt_async", self.session.as_str());
        self.server
            .requests()
            .iter()
            .filter_map(|request| match request.method.as_str() {
                "GET" if request.path == message_path => Some(("GET", request.message_records)),
                "POST" if request.path == prompt_path => Some(("POST", request.message_records)),
                _ => None,
            })
            .collect()
    }

    fn message_request_counts(&self) -> Vec<Option<usize>> {
        let path = format!("/session/{}/message", self.session.as_str());
        self.server
            .requests()
            .iter()
            .filter(|request| request.method == "GET" && request.path == path)
            .map(|request| request.message_records)
            .collect()
    }

    fn cut_back_after(&self, kept: &ganja_protocol::MessageId) {
        for message in self.storage.load_transcript(&self.session).expect("transcript") {
            if message.id > *kept {
                self.storage.delete_message(&self.session, &message.id).expect("cut back history");
            }
        }
    }

    fn resumes(&self) -> usize {
        self.provisioner
            .calls()
            .iter()
            .filter(|(op, _)| *op == ganja_testkit::provisioner::ProvisionOperation::Resume)
            .count()
    }

    fn phase(&self) -> ganja_teammate_cloud::state::Phase {
        ganja_teammate_cloud::control(&self.registry, &self.name).expect("cloud control").phase()
    }

    fn mail_containing(&self, text: &str) -> usize {
        ganja_team::mailbox::read(&self.registry.lead_inbox())
            .expect("lead mail")
            .valid
            .iter()
            .filter(|row| row.text.contains(text))
            .count()
    }

    fn idle_count(&self) -> usize {
        ganja_team::mailbox::read(&self.registry.lead_inbox())
            .expect("lead inbox")
            .valid
            .iter()
            .filter(|message| {
                matches!(
                    serde_json::from_str::<ganja_protocol::team::Frame>(&message.text),
                    Ok(ganja_protocol::team::Frame::IdleNotification(_))
                )
            })
            .count()
    }

    fn delivery_log() -> &'static ganja_testkit::LogCapture {
        static LOG: std::sync::OnceLock<ganja_testkit::LogCapture> = std::sync::OnceLock::new();
        LOG.get_or_init(|| {
            let capture = ganja_testkit::LogCapture::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::fmt()
                    .with_writer(capture.clone())
                    .with_ansi(false)
                    .with_env_filter(
                        "info,ganja_teammate_cloud::delivery=debug,ganja_serve::bootstrap=debug",
                    )
                    .finish(),
            )
            .expect("delivery diagnostics");
            capture
        })
    }

    fn boundary_diagnostics(&self) -> String {
        let worker = self.provisioner.worker(&self.name);
        let state = worker.as_ref().map(|worker| self.provisioner.current(worker));
        let control = ganja_teammate_cloud::control(&self.registry, &self.name);
        let phase = control.as_ref().map(|control| control.phase());
        let mail = ganja_team::mailbox::read(&self.registry.lead_inbox())
            .map(|mail| mail.valid.into_iter().map(|message| message.text).collect::<Vec<_>>());
        let delivery = Self::delivery_log().logged();
        let outcomes = delivery
            .lines()
            .filter(|line| !line.contains("kind=\"read\""))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "worker={state:?}; phase={phase:?}; control={control:?}; members={:?}; lead inbox={mail:?}; calls={:?}; requests={:?}; delivery={outcomes}",
            self.registry.view(),
            self.provisioner.calls(),
            self.server.requests(),
        )
    }

    async fn wait_finished(&self) {
        // Completion is durable; neither automatic suspension nor best-effort idle mail
        // is required to prove that the runner can leave a blocked inbox read.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if self.storage.load_transcript(&self.session).expect("transcript").iter().any(
                    |message| {
                        message.role == ganja_protocol::Role::Assistant
                            && message.time.completed.is_some()
                    },
                ) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!("first turn finishes: {error:?}; {}", self.boundary_diagnostics())
        });
    }

    async fn wait_suspended(&self, idle: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(worker) = self.provisioner.worker(&self.name)
                    && self.provisioner.current(&worker) == WorkerState::Suspended
                    && self.idle_count() == idle
                {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!("member reaches suspended boundary: {error:?}; {}", self.boundary_diagnostics())
        });
    }

    fn inbox(&self) -> std::path::PathBuf {
        let name = MemberName::parse(&self.name).expect("member");
        self.root.inbox_path(&self.team, &name)
    }

    fn send(&self, text: &str) {
        ganja_team::mailbox::write(
            &self.inbox(),
            ganja_team::MailboxMessage::new("team-lead", text, ganja_team::record::now_iso8601()),
        )
        .expect("inbox delivery");
    }

    async fn wait_idle(&self, idle: usize) {
        let control =
            ganja_teammate_cloud::control(&self.registry, &self.name).expect("cloud control");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while self.idle_count() != idle
                || control.phase() != ganja_teammate_cloud::state::Phase::Idle
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("member reaches idle boundary");
    }

    fn suspends(&self) -> usize {
        self.provisioner
            .calls()
            .iter()
            .filter(|(operation, _)| {
                *operation == ganja_testkit::provisioner::ProvisionOperation::Suspend
            })
            .count()
    }

    async fn assert_launch_health_recovers(self, expected_probes: usize, expected_drops: usize) {
        let started = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            self.door.start(
                ganja_testkit::spawn_with_prompt(&self.name, Some("cloud"), "first request"),
                &ganja_testkit::caller(self.home.path()),
                &ganja_testkit::AllowSpawn,
            ),
        )
        .await;
        let suspended = if matches!(started, Ok(Ok(_))) {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Some(worker) = self.provisioner.worker(&self.name)
                        && self.provisioner.current(&worker) == WorkerState::Suspended
                        && self.idle_count() == 1
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .is_ok()
        } else {
            false
        };
        let diagnostics = self.boundary_diagnostics();
        let suspends = self.suspends();
        let probes = self.init_health_wire.as_ref().map_or_else(
            || {
                self.server
                    .requests()
                    .iter()
                    .filter(|request| request.path == "/global/health")
                    .count()
            },
            |wire| wire.health_requests.load(std::sync::atomic::Ordering::SeqCst),
        );
        let drops = self.init_health_wire.as_ref().map_or(0, |wire| {
            wire.dropped_health_requests.load(std::sync::atomic::Ordering::SeqCst)
        });
        let inbox = self.registry.lead_inbox();
        let _home = self.close().await;
        let mail = ganja_team::mailbox::read(&inbox).expect("joined member mail");
        assert_eq!(drops, expected_drops, "scripted health connection drops; {diagnostics}");
        assert!(matches!(started, Ok(Ok(_))), "launch completes: {started:?}; {diagnostics}");
        assert!(suspended, "first suspend follows the launch health retry; {diagnostics}");
        assert_eq!(suspends, 1, "exactly one first suspension; {diagnostics}");
        assert!(probes >= expected_probes, "health retries observed: {probes}; {diagnostics}");
        assert!(!diagnostics.contains("uncertain; automatic suspend"), "{diagnostics}");
        assert!(
            !mail.valid.iter().any(|message| message.text.contains("earlier request")),
            "startup probes must not report uncertainty: {mail:?}"
        );
    }

    async fn close(self) -> tempfile::TempDir {
        self.registry.shutdown().await;
        let server_closed = self.server.close().await;
        if let Some(wire) = self.init_health_wire {
            wire.close().await;
        }
        server_closed.expect("all fake servers stop");
        self.home
    }
}

#[tokio::test]
async fn a_disabled_watch_makes_no_state_call() {
    use ganja_testkit::provisioner::ProvisionOperation::{Kill, Resume, Spawn, State, Suspend};

    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    assert_eq!(hosted.prompts(), 1);
    let clock = ManualClock::pause();
    for _ in 0..4 {
        tokio::time::advance(std::time::Duration::from_secs(30)).await;
    }
    drop(clock);
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    control.resume_for_inspection().await.expect("resume for inspection");
    let request = control.request_shutdown().expect("confirmed shutdown");
    hosted.wait_for("shutdown acknowledged", || hosted.mail_containing(&request) == 1).await;
    let provisioner = Arc::clone(&hosted.provisioner);
    hosted.close().await;
    let calls: Vec<_> = provisioner.calls().into_iter().map(|(op, _)| op).collect();
    assert_eq!(calls, [Spawn, Resume, Suspend, State, Resume, Kill, State]);
}

#[tokio::test]
async fn watch_reads_reach_only_the_control_plane() {
    use std::time::Duration;

    use ganja_teammate_cloud::state::Phase;
    use ganja_testkit::provisioner::ProvisionOperation;

    let (provider, _) = ganja_testkit::ScriptedProvider::new(vec![ganja_testkit::says("answer")]);
    let hosted =
        Hosted::with_watch(Duration::from_secs(5), None, provider, Default::default(), true).await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let clock = ManualClock::pause();
    let worker = hosted.provisioner.worker(&hosted.name).expect("registered worker");
    let before = hosted.provisioner.calls().len();
    let requests = hosted.server.requests().len();
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    assert!(format!("{control:?}").contains("uncertain: false"), "{control:?}");
    for tick in 1..=3 {
        tokio::time::advance(Duration::from_secs(30)).await;
        hosted.wait_for("watch read", || hosted.provisioner.calls().len() >= before + tick).await;
        assert_eq!(hosted.phase(), Phase::Suspended);
        assert_eq!(hosted.provisioner.current(&worker), WorkerState::Suspended);
    }
    let calls = hosted.provisioner.calls();
    assert_eq!(calls[before..].len(), 3);
    assert!(calls[before..].iter().all(|(op, _)| *op == ProvisionOperation::State));
    assert!(format!("{control:?}").contains("uncertain: false"), "{control:?}");
    assert_eq!(hosted.server.requests().len(), requests);
    drop(clock);
    hosted.close().await;
}

#[tokio::test]
async fn a_stale_state_reply_is_dropped() {
    use std::time::Duration;

    use ganja_teammate_cloud::state::Phase;

    for begin_prompt in [false, true] {
        let (provider, _) =
            ganja_testkit::ScriptedProvider::new(vec![ganja_testkit::says("answer")]);
        let hosted =
            Hosted::with_watch(Duration::from_secs(5), None, provider, Default::default(), true)
                .await;
        hosted.start().await;
        hosted.wait_suspended(1).await;
        let control =
            ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
        control.resume_for_inspection().await.expect("resume idle worker");
        assert_eq!(control.phase(), Phase::Idle);
        let prompt =
            hosted.server.hold_next(&format!("/session/{}/prompt_async", hosted.session.as_str()));
        let mut clock = Some(ManualClock::pause());
        let worker = hosted.provisioner.worker(&hosted.name).expect("registered worker");
        hosted.provisioner.owner_recover(&worker);
        for second in [false, true] {
            let (sampled, release) = hosted.provisioner.hold_next_state_sample();
            tokio::time::advance(Duration::from_secs(30)).await;
            sampled.notified().await;
            if second {
                if begin_prompt {
                    hosted.provisioner.resume(&worker).await.expect("worker running again");
                    // A native inbox read can finish after a manual clock advance and only
                    // then arm the next poll. Let the poll run while the state reply is held.
                    drop(clock.take());
                    hosted.send("next turn");
                    hosted.wait_for("prompt admitted after sample", || hosted.prompts() == 2).await;
                    assert!(Arc::strong_count(&release) > 1, "state reply is still held");
                    assert_eq!(hosted.phase(), Phase::Prompting);
                } else {
                    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name)
                        .expect("cloud control");
                    control.report_external_revert().await;
                }
            }
            release.notify_one();
            hosted.wait_for("held state read returned", || Arc::strong_count(&release) == 1).await;
        }
        if !begin_prompt {
            // The next read cannot start until the watch has disposed of the stale reply.
            let (sampled, release) = hosted.provisioner.hold_next_state_sample();
            tokio::time::advance(Duration::from_secs(30)).await;
            sampled.notified().await;
            let view = hosted.registry.view();
            let member = view.members.iter().find(|m| m.name == hosted.name).expect("member");
            assert!(
                !member
                    .recent_calls
                    .iter()
                    .any(|line| line.contains("worker suspended outside ganja"))
            );
            release.notify_one();
        }
        assert_eq!(hosted.phase(), if begin_prompt { Phase::Prompting } else { Phase::Suspended });
        assert_eq!(hosted.mail_containing("worker suspended outside ganja"), 0);
        prompt.notify_one();
        drop(clock);
        hosted.close().await;
    }
}

#[tokio::test]
async fn an_advisory_held_past_a_retire_or_resume_is_not_published() {
    use std::time::Duration;

    use ganja_teammate_cloud::state::Phase;

    for retire in [false, true] {
        let (provider, _) =
            ganja_testkit::ScriptedProvider::new(vec![ganja_testkit::says("answer")]);
        let hosted =
            Hosted::with_watch(Duration::from_secs(5), None, provider, Default::default(), true)
                .await;
        hosted.start().await;
        hosted.wait_suspended(1).await;
        let control =
            ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
        let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
        let clock = ManualClock::pause();
        hosted.provisioner.resume(&worker).await.expect("external resume");
        for second in [false, true] {
            let (sampled, release) = hosted.provisioner.hold_next_state_sample();
            tokio::time::advance(Duration::from_secs(30)).await;
            sampled.notified().await;
            if second {
                if retire {
                    control.retire().await.expect("retire during held watch read");
                    // The reply is still held: retirement, not its delivery, ends the watch.
                    hosted
                        .wait_for("retirement drops the held state read", || {
                            Arc::strong_count(&release) == 1
                        })
                        .await;
                    hosted.registry.shutdown().await; // Joins the registered watch and inbox tasks.
                } else {
                    hosted.provisioner.owner_recover(&worker);
                    control.resume_for_inspection().await.expect("resume during held watch read");
                }
            }
            release.notify_one();
            hosted.wait_for("watch drops sampled reply", || Arc::strong_count(&release) == 1).await;
        }
        assert_eq!(control.phase(), if retire { Phase::Gone } else { Phase::Idle });
        assert_eq!(hosted.mail_containing("suspended worker reported running"), 0);
        let view = hosted.registry.view();
        assert!(!view.members.iter().any(|m| {
            m.recent_calls.iter().any(|line| line.contains("suspended worker reported running"))
        }));
        drop(clock);
        hosted.close().await;
    }
}

#[tokio::test]
async fn a_held_state_read_does_not_delay_an_owner_action() {
    use std::time::Duration;

    let (provider, _) = ganja_testkit::ScriptedProvider::new(vec![ganja_testkit::says("answer")]);
    let hosted =
        Hosted::with_watch(Duration::from_secs(5), None, provider, Default::default(), true).await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let clock = ManualClock::pause();
    let (sampled, release) = hosted.provisioner.hold_next_state_sample();
    tokio::time::advance(Duration::from_secs(30)).await;
    sampled.notified().await;
    let before = tokio::time::Instant::now();
    control.resume_for_inspection().await.expect("owner receives outcome with watch held");
    assert_eq!(control.phase(), ganja_teammate_cloud::state::Phase::Idle);
    assert_eq!(before.elapsed(), Duration::ZERO);
    assert!(Arc::strong_count(&release) > 1, "read is still held");
    release.notify_one();
    drop(clock);
    hosted.close().await;
}

async fn watched_turn() -> Hosted {
    let hosted = Hosted::with_watch(
        std::time::Duration::from_secs(5),
        None,
        Arc::new(HeldProvider),
        Default::default(),
        true,
    )
    .await;
    hosted.start().await;
    hosted
        .wait_for("held turn", || hosted.phase() == ganja_teammate_cloud::state::Phase::Turning)
        .await;
    hosted
}

async fn advance_two_watch_reads(hosted: &Hosted) {
    use ganja_testkit::provisioner::ProvisionOperation;
    let reads = || {
        hosted.provisioner.calls().iter().filter(|(op, _)| *op == ProvisionOperation::State).count()
    };
    let before = reads();
    for _ in 0..61 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        if reads() >= before + 2 {
            return;
        }
    }
    panic!("watch did not read twice: {}", hosted.boundary_diagnostics());
}

#[tokio::test]
async fn a_crash_during_a_turn_ends_the_turn_and_keeps_recovery_required() {
    use ganja_teammate_cloud::state::Phase;
    let hosted = watched_turn().await;
    let mail_count = || {
        ganja_team::mailbox::read(&hosted.registry.lead_inbox()).expect("lead inbox").valid.len()
    };
    let before = mail_count();
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    let clock = ManualClock::pause();
    hosted.provisioner.crash(&worker);
    advance_two_watch_reads(&hosted).await;
    hosted
        .wait_for("crash and interrupted turn", || {
            hosted.mail_containing("worker crashed") == 1
                && hosted.mail_containing("outcome unknown") == 1
        })
        .await;
    assert_eq!(hosted.phase(), Phase::RecoveryRequired);
    assert_eq!(hosted.idle_count(), 0);
    assert_eq!(mail_count() - before, 2, "only the crash and interrupted-turn notices");
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    hosted.provisioner.owner_recover(&worker);
    hosted.provisioner.resume(&worker).await.expect("owner restarted the worker");
    let resumes = hosted.resumes();
    assert!(control.resume_for_inspection().await.is_err());
    assert_eq!(hosted.phase(), Phase::RecoveryRequired);
    assert_eq!(hosted.resumes(), resumes, "inspection must report the observed crash first");
    control.resume_for_inspection().await.expect("explicit recovery retry");
    assert_eq!(hosted.phase(), Phase::Idle);
    assert_eq!(hosted.resumes(), resumes + 1);
    assert_eq!(hosted.mail_containing("outcome unknown"), 1);
    drop(clock);
    hosted.close().await;
}

async fn assert_watch_retires_gone_turn(confirm: bool) {
    use ganja_testkit::provisioner::ProvisionOperation;
    let (delivery, _capture) = ganja_testkit::LogCapture::install(tracing::Level::DEBUG);
    let hosted = watched_turn().await;
    let writes = || {
        delivery
            .logged()
            .lines()
            .filter(|line| {
                line.contains("cloud delivery admitted") && line.contains("kind=\"write\"")
            })
            .count()
    };
    let before_writes = writes();
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = confirm.then(|| control.request_shutdown().expect("confirmed"));
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    let clock = ManualClock::pause();
    hosted.provisioner.kill(&worker).await.expect("outside deletion");
    let requests = hosted.server.requests().len();
    advance_two_watch_reads(&hosted).await;
    hosted.wait_for("gone notification", || hosted.mail_containing("worker is gone") == 1).await;
    assert_eq!(hosted.mail_containing("outcome unknown"), 0);
    assert_eq!(hosted.idle_count(), 0);
    let before = hosted.provisioner.calls().len();
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    let pass = lead.poll().await;
    assert_eq!(pass.exited.len(), 1);
    assert_eq!(pass.retired.len(), 1);
    assert!(hosted.registry.view().members.iter().all(|member| member.name != hosted.name));
    assert_eq!(
        hosted.provisioner.calls()[before..].iter().map(|(op, _)| *op).collect::<Vec<_>>(),
        [ProvisionOperation::Kill, ProvisionOperation::State]
    );
    assert_eq!(hosted.server.requests().len(), requests);
    assert_eq!(writes() - before_writes, 1, "only the gone notice was submitted");
    if let Some(id) = request {
        assert_eq!(hosted.mail_containing(&id), 0);
    }
    drop(clock);
    hosted.close().await;
}

#[tokio::test]
async fn a_worker_observed_gone_ends_the_member_like_an_inspection_does() {
    assert_watch_retires_gone_turn(false).await;
}

#[tokio::test]
async fn a_crash_that_interrupts_a_held_turn_allows_confirmed_shutdown_to_finish() {
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = watched_turn().await;
    let clock = ManualClock::pause();
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("confirmed shutdown");
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    hosted.provisioner.crash(&worker);
    advance_two_watch_reads(&hosted).await;
    hosted.wait_for("graceful shutdown approval", || hosted.mail_containing(&request) == 1).await;
    assert_eq!(hosted.mail_containing("outcome unknown"), 1);
    assert_eq!(hosted.mail_containing("worker crashed"), 1);
    let pass =
        ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry)).poll().await;
    assert_eq!(pass.exited.len(), 1);
    assert_eq!(pass.retired.len(), 1);
    assert_eq!(
        hosted.provisioner.calls().iter().filter(|(op, _)| *op == ProvisionOperation::Kill).count(),
        1
    );
    drop(clock);
    hosted.close().await;
}

#[tokio::test]
async fn a_worker_found_gone_during_confirmed_shutdown_exits_without_approval() {
    assert_watch_retires_gone_turn(true).await;
}

#[tokio::test]
async fn three_queued_turns_suspend_once_without_resuming_between_turns() {
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = Hosted::new().await;
    let release = hosted.provisioner.hold_next(ProvisionOperation::Resume);
    let mut starting = Box::pin(hosted.start());
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            tokio::select! {
                () = &mut starting => panic!("launch must remain held"),
                () = tokio::task::yield_now() => {
                    if hosted.provisioner.calls().iter().any(|(operation, _)| *operation == ProvisionOperation::Resume) {
                        break;
                    }
                }
            }
        }
    }).await.expect("launch reaches held resume");
    hosted.send("second request");
    hosted.send("third request");
    let calls_before = hosted.provisioner.calls().len();
    release.notify_one();
    starting.await;
    hosted.wait_suspended(3).await;
    let calls = hosted.provisioner.calls();
    let turns = &calls[calls_before..];
    let operations: Vec<_> = turns
        .iter()
        .map(|(operation, _)| *operation)
        .filter(|operation| {
            matches!(operation, ProvisionOperation::Suspend | ProvisionOperation::Resume)
        })
        .collect();
    assert_eq!(operations, [ProvisionOperation::Suspend], "only the final queued turn suspends");
    let transcript = hosted.storage.load_transcript(&hosted.session).expect("stored transcript");
    let prompts: Vec<_> = transcript
        .iter()
        .filter(|message| message.role == ganja_protocol::Role::User)
        .flat_map(|message| message.parts.iter())
        .filter_map(|part| match &part.body {
            ganja_protocol::PartBody::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts.len(), 3, "stored user prompt count");
    assert!(prompts[0].ends_with("first request"), "first inbox prompt: {:?}", prompts);
    assert!(prompts[1].ends_with("second request"), "second inbox prompt: {:?}", prompts);
    assert!(prompts[2].ends_with("third request"), "third inbox prompt: {:?}", prompts);
    let mail = ganja_team::mailbox::read(&hosted.registry.lead_inbox()).expect("lead inbox");
    let reasons: Vec<_> = mail
        .valid
        .iter()
        .filter_map(|message| {
            match serde_json::from_str::<ganja_protocol::team::Frame>(&message.text) {
                Ok(ganja_protocol::team::Frame::IdleNotification(idle)) => Some(idle.idle_reason),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        reasons,
        [Some(ganja_protocol::team::IdleReason::Available); 3],
        "successful idle reasons"
    );
    assert_eq!(
        turns.iter().filter(|(operation, _)| *operation == ProvisionOperation::Suspend).count(),
        1,
        "confirmed suspend for three queued turns"
    );
    assert_eq!(
        turns.iter().filter(|(operation, _)| *operation == ProvisionOperation::Resume).count(),
        0,
        "resumes between queued turns"
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_deferred_suspend_logs_only_the_count_of_queued_turns() {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    #[derive(Default)]
    struct Fields(BTreeMap<String, String>);

    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.record_str(field, &format!("{value:?}"));
        }
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<(Level, Fields)>>>);

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.0.lock().expect("event capture").push((*event.metadata().level(), fields));
        }
    }

    const CANARY: &str = "queued-row-body-tracing-canary";
    const DEFERRED: &str = "cloud suspend deferred for queued turns";
    let capture = Capture::default();
    // The current-thread runtime runs the member task under this subscriber too.
    let _subscriber =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let hosted = Hosted::new().await;
    let second = format!("second request {CANARY}");
    let third = format!(r#"{{"request":"third request {CANARY}"}}"#);
    hosted.start_with_queue(&[&second, CONTROL_ROW, &third]).await;
    hosted.wait_suspended(3).await;
    hosted.close().await;

    let events = capture.0.lock().expect("captured events");
    let deferred: Vec<_> = events
        .iter()
        .filter(|(_, event)| event.0.get("message").is_some_and(|message| message == DEFERRED))
        .collect();
    assert_eq!(deferred.len(), 2);
    for ((level, event), count) in deferred.into_iter().zip(["2", "1"]) {
        assert_eq!(*level, Level::DEBUG);
        assert_eq!(
            event.0,
            BTreeMap::from([
                ("message".to_owned(), DEFERRED.to_owned()),
                ("queued_turns".to_owned(), count.to_owned()),
            ])
        );
    }
    assert!(
        events.iter().all(|(_, fields)| fields
            .0
            .iter()
            .all(|(name, value)| !name.contains(CANARY) && !value.contains(CANARY))),
        "captured events must never contain queued row bodies"
    );
}

fn shutdown_frame(request_id: &str) -> String {
    serde_json::to_string(&ganja_protocol::team::Frame::ShutdownRequest(
        ganja_protocol::team::ShutdownRequest {
            request_id: request_id.to_owned(),
            from: "team-lead".to_owned(),
            reason: None,
            timestamp: ganja_team::record::now_iso8601(),
        },
    ))
    .expect("shutdown frame")
}

#[tokio::test]
async fn a_shutdown_request_in_a_hosted_inbox_starts_nothing() {
    use ganja_testkit::provisioner::ProvisionOperation;

    for sender in ["peer", "team-lead"] {
        let hosted = Hosted::new().await;
        hosted.start().await;
        hosted.wait_suspended(1).await;
        let message = ganja_team::MailboxMessage::new(
            sender,
            shutdown_frame(sender),
            ganja_team::record::now_iso8601(),
        );
        ganja_team::mailbox::write(&hosted.inbox(), message).expect("deliver shutdown row");
        hosted
            .wait_for("shutdown row pruned and recorded", || {
                let view = hosted.registry.view();
                let member = view
                    .members
                    .iter()
                    .find(|member| member.name == hosted.name)
                    .expect("worker remains registered");
                member
                    .recent_calls
                    .iter()
                    .filter(|line| line.contains("ignored inbox shutdown request"))
                    .count()
                    == 1
                    && ganja_team::mailbox::read(&hosted.inbox())
                        .expect("worker inbox")
                        .valid
                        .is_empty()
            })
            .await;
        assert_eq!(hosted.prompts(), 1);
        assert_eq!(hosted.resumes(), 1);
        assert!(!hosted.provisioner.calls().iter().any(|(op, _)| *op == ProvisionOperation::Kill));
        hosted.close().await;
    }
}

const CONTROL_ROW: &str = r#"{"type":"fixture_control"}"#;

#[tokio::test]
async fn a_row_arriving_during_the_turn_runs_once_before_suspend() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&[]).await;
    hosted.send("arrived during the first turn");
    let second =
        hosted.server.hold_next(&format!("/session/{}/prompt_async", hosted.session.as_str()));
    let clock = ManualClock::pause();
    first.notify_one();
    hosted
        .wait_for("carried row reaches the router without a poll sleep", || hosted.prompts() == 2)
        .await;
    assert_eq!(hosted.suspends(), 0, "the burst has not finished");
    second.notify_one();
    drop(clock);
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.resumes(), 1, "only launch resumes the worker");
    assert!(ganja_team::mailbox::read(&hosted.inbox()).expect("worker inbox").valid.is_empty());
    hosted.close().await;
}

#[tokio::test]
async fn a_confirmed_shutdown_is_honoured_before_a_message_already_read() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&["must not run before shutdown"]).await;
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("owner shutdown admitted");
    first.notify_one();
    hosted.wait_for("shutdown acknowledged", || hosted.mail_containing(&request) == 1).await;
    assert_eq!(hosted.suspends(), 0);
    assert_eq!(hosted.resumes(), 1, "shutdown never resumes the worker");
    assert_eq!(hosted.prompts(), 1, "even an earlier row does not start a turn");
    let lead_inbox = hosted.registry.lead_inbox();
    let _home = hosted.close().await;
    let mail = ganja_team::mailbox::read(&lead_inbox).expect("final lead mail");
    assert_eq!(mail.valid.iter().filter(|row| matches!(row.frame(), Some(ganja_protocol::team::Frame::ShutdownApproved(ref approved)) if approved.request_id == request)).count(), 1);
}

#[tokio::test]
async fn control_mail_found_after_a_turn_does_not_keep_the_worker_awake() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&[]).await;
    hosted.send(CONTROL_ROW);
    let suspend =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Suspend);
    let clock = ManualClock::pause();
    first.notify_one();
    hosted
        .wait_for("suspend starts after the control-only lookahead", || hosted.suspends() == 1)
        .await;
    let contents = ganja_team::mailbox::read(&hosted.inbox()).expect("worker inbox");
    assert_eq!(contents.valid.len(), 1, "lookahead must not prune control-only mail");
    assert_eq!(contents.valid[0].text, CONTROL_ROW);
    suspend.notify_one();
    drop(clock);
    hosted.wait_suspended(1).await;
    hosted
        .wait_for("normal poll eventually consumes control mail", || {
            ganja_team::mailbox::read(&hosted.inbox()).expect("worker inbox").valid.is_empty()
        })
        .await;
    assert_eq!(hosted.prompts(), 1);
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.resumes(), 1);
    hosted.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_failed_prune_pays_the_debt_before_the_next_poll_retries_the_row() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&["prune must succeed before this turn"]).await;
    let queued = std::fs::read(hosted.inbox()).expect("saved queued row");
    let mut prune = HeldInbox::install(hosted.inbox());
    first.notify_one();
    prune.wait_paired().await;
    assert_eq!(hosted.prompts(), 1);
    prune.finish(vec![0xff], &queued);
    hosted.wait_suspended(1).await;
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.prompts(), 2, "failed prune did not dispatch; retry did");
    assert_eq!(hosted.suspends(), 2);
    assert_eq!(hosted.resumes(), 2, "the retry resumes only after the debt is paid");
    hosted.close().await;
}

#[tokio::test]
async fn a_rejected_prune_ends_the_snapshot_and_pays_the_debt_before_polling() {
    let (delivery, _log_scope) = ganja_testkit::LogCapture::install(tracing::Level::DEBUG);
    let hosted = Hosted::new().await;
    // The file mailbox accepts this row; the member's delivery lane cannot
    // admit its over-capacity prune payload.
    let oversized = "x".repeat(2 << 20);
    let first = hosted.start_with_held_prompt(&[&oversized, "must remain queued"]).await;
    let clock = ManualClock::pause();
    first.notify_one();
    hosted
        .wait_for("the rejected prune is followed by a confirmed suspend", || {
            hosted.phase() == ganja_teammate_cloud::state::Phase::Suspended
        })
        .await;
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.prompts(), 1, "neither remaining row was dispatched");
    let log = delivery.logged();
    assert!(
        log.lines().any(|line| line.contains("cloud delivery dropped before admission")
            && line.contains("kind=\"prune\"")
            && line.contains("reason=Oversize")),
        "the prune itself was not admitted"
    );
    assert_eq!(
        log.lines()
            .filter(
                |line| line.contains("cloud delivery admitted") && line.contains("kind=\"read\"")
            )
            .count(),
        1,
        "the ordinary poll has not started"
    );
    let remaining = ganja_team::mailbox::read(&hosted.inbox()).expect("worker inbox").valid;
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].text.len(), oversized.len());
    assert_eq!(remaining[1].text, "must remain queued");
    drop(clock);
    hosted.close().await;
}

#[tokio::test]
async fn a_failed_middle_turn_reports_recovery_once_and_the_next_row_recovers() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&["second request", "third request"]).await;
    let message_path = format!("/session/{}/message", hosted.session.as_str());
    hosted.server.reply_next(&message_path, 502);
    let resume =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Resume);
    first.notify_one();
    hosted.wait_for("recovery for the third row enters resume", || hosted.resumes() == 2).await;
    assert_eq!(hosted.prompts(), 1, "the failed history read sent no prompt");
    assert_eq!(hosted.suspends(), 0, "the failed turn never pays a prior debt");
    hosted
        .wait_for("one recovery mail", || hosted.mail_containing("recovery required:") == 1)
        .await;
    resume.notify_one();
    hosted.wait_idle(2).await;
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.suspends(), 0, "bare 502 permanently latched uncertainty");
    assert_eq!(hosted.mail_containing("recovery required:"), 1);
    hosted.close().await;
}

struct ManualClock(tokio::task::JoinHandle<()>);

impl ManualClock {
    fn pause() -> Self {
        tokio::time::pause();
        // Native FIFO and socket work cannot wake Tokio until the OS schedules
        // it. Do not let Tokio advance past a receipt observation while waiting.
        Self(tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        }))
    }
    #[cfg(unix)]
    async fn almost_finish_observation(&self) {
        tokio::time::advance(std::time::Duration::from_millis(249)).await;
        tokio::task::yield_now().await;
    }

    #[cfg(unix)]
    async fn finish_observation(&self) {
        // Tokio rounds a timer deadline up to the next millisecond tick.
        tokio::time::advance(std::time::Duration::from_millis(2)).await;
    }
}

impl Drop for ManualClock {
    fn drop(&mut self) {
        self.0.abort();
        tokio::time::resume();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_stalled_extra_read_starts_quiesce_without_waiting_for_the_receipt() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&[]).await;
    let mut read = HeldInbox::install(hosted.inbox());
    let suspended =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Suspend);
    let clock = ManualClock::pause();
    first.notify_one();
    read.wait_paired().await;
    clock.almost_finish_observation().await;
    assert_eq!(
        hosted.phase(),
        ganja_teammate_cloud::state::Phase::Idle,
        "quiesce cannot start before a full observation period"
    );
    assert_eq!(hosted.suspends(), 0, "the receipt has not used its observation period");
    clock.finish_observation().await;
    hosted
        .wait_for("held suspend begins before extra read completes", || hosted.suspends() == 1)
        .await;
    assert_eq!(hosted.phase(), ganja_teammate_cloud::state::Phase::Suspending);
    suspended.notify_one();
    hosted
        .wait_for("suspend confirmed", || {
            hosted.phase() == ganja_teammate_cloud::state::Phase::Suspended
        })
        .await;
    read.finish(b"[]".to_vec(), b"[]");
    drop(clock);
    hosted.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_stalled_control_prune_starts_quiesce_when_no_turn_is_queued() {
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&[CONTROL_ROW]).await;
    let queued = std::fs::read(hosted.inbox()).expect("saved control row");
    let mut prune = HeldInbox::install(hosted.inbox());
    let suspended =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Suspend);
    let clock = ManualClock::pause();
    first.notify_one();
    prune.wait_paired().await;
    clock.almost_finish_observation().await;
    assert_eq!(
        hosted.phase(),
        ganja_teammate_cloud::state::Phase::Idle,
        "quiesce cannot start before a full observation period"
    );
    assert_eq!(hosted.suspends(), 0);
    clock.finish_observation().await;
    hosted
        .wait_for("held suspend begins before control prune completes", || hosted.suspends() == 1)
        .await;
    assert_eq!(hosted.phase(), ganja_teammate_cloud::state::Phase::Suspending);
    suspended.notify_one();
    hosted
        .wait_for("suspend confirmed", || {
            hosted.phase() == ganja_teammate_cloud::state::Phase::Suspended
        })
        .await;
    prune.finish(queued.clone(), &queued);
    drop(clock);
    hosted
        .wait_for("same prune finishes", || {
            ganja_team::mailbox::read(&hosted.inbox()).expect("worker inbox").valid.is_empty()
        })
        .await;
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.prompts(), 1);
    hosted.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_stalled_turn_prune_neither_suspends_nor_dispatches_until_the_same_prune_finishes() {
    // Only this fixture's runner submits mailbox work on this test thread.
    let (delivery, _log_scope) = ganja_testkit::LogCapture::install(tracing::Level::DEBUG);
    let hosted = Hosted::new().await;
    let first = hosted.start_with_held_prompt(&["second request"]).await;
    let queued = std::fs::read(hosted.inbox()).expect("saved turn row");
    let mut prune = HeldInbox::install(hosted.inbox());
    let clock = ManualClock::pause();
    first.notify_one();
    prune.wait_paired().await;
    let observed_late = || {
        delivery.logged().lines().any(|line| {
            line.contains("cloud delivery observation")
                && line.contains("kind=\"prune\"")
                && line.contains("outcome=\"Late\"")
        })
    };
    clock.almost_finish_observation().await;
    assert!(!observed_late(), "prune cannot be late before a full observation period");
    clock.finish_observation().await;
    hosted.wait_for("the native prune is observed late", observed_late).await;
    assert_eq!(hosted.suspends(), 0);
    assert_eq!(hosted.prompts(), 1);
    prune.finish(queued.clone(), &queued);
    drop(clock);
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.resumes(), 1);
    let log = delivery.logged();
    assert_eq!(
        log.lines()
            .filter(
                |line| line.contains("cloud delivery admitted") && line.contains("kind=\"prune\"")
            )
            .count(),
        2,
        "one prune receipt admitted per row: {log}"
    );
    hosted.close().await;
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum Lookahead {
    Carry,
    Empty,
    Failed,
}

#[cfg(unix)]
async fn assert_owner_transition_survives_lookahead(
    lookahead: Lookahead,
    inspect: bool,
    fail_suspend: bool,
    uncertain: bool,
) {
    use ganja_teammate_cloud::provisioner::ProvisionErrorKind;
    use ganja_teammate_cloud::state::Phase;
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = Hosted::new().await;
    let prompt_path = format!("/session/{}/prompt_async", hosted.session.as_str());
    let first = if uncertain {
        let response = hosted.server.hold_next_response(&prompt_path, 502);
        hosted.start().await;
        hosted.wait_for("first prompt reached", || hosted.prompts() == 1).await;
        response
    } else {
        hosted.start_with_held_prompt(&[]).await
    };
    hosted.send("second request");
    let queued = std::fs::read(hosted.inbox()).expect("saved queued row");
    let mut read = HeldInbox::install(hosted.inbox());
    let next_prompt = hosted.server.hold_next(&prompt_path);
    let clock = ManualClock::pause();
    first.notify_one();
    read.wait_paired().await;
    assert_eq!(hosted.phase(), Phase::Idle, "successful turn earned suspend debt");
    if uncertain {
        hosted
            .wait_for("uncertainty was reported before the read", || {
                hosted.mail_containing("earlier request") == 1
            })
            .await;
    }
    let worker = hosted.provisioner.worker(&hosted.name).expect("running worker");
    hosted.provisioner.owner_recover(&worker);
    if fail_suspend {
        hosted.provisioner.fail_next(ProvisionOperation::Suspend, ProvisionErrorKind::Transient);
    }
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    if inspect {
        assert!(
            control.resume_for_inspection().await.is_err(),
            "inspection observes unexpected suspension"
        );
    } else {
        control.report_external_revert().await;
    }
    assert_eq!(hosted.phase(), Phase::Suspended);
    let observed = match lookahead {
        Lookahead::Carry => queued.clone(),
        Lookahead::Empty => b"[]".to_vec(),
        Lookahead::Failed => vec![0xff],
    };
    read.finish(observed, &queued);
    drop(clock);
    hosted
        .wait_for("owner-suspended worker resumes and starts the next turn", || {
            hosted.prompts() == 2
        })
        .await;
    assert_eq!(hosted.suspends(), 0, "owner action voided the old suspend");
    assert_eq!(hosted.resumes(), 2, "closed owner admission was not reopened by old debt");
    assert_eq!(hosted.mail_containing("suspension was not confirmed"), 0);
    if fail_suspend {
        next_prompt.notify_one();
        hosted
            .wait_for("next turn gets its own suspend attempt", || {
                hosted.mail_containing("suspension was not confirmed") == 1
            })
            .await;
        assert_eq!(hosted.suspends(), 1, "next turn, not old debt, used the failure");
    }
    hosted.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_owner_revert_voids_old_debt_when_the_extra_read_carries_a_turn() {
    assert_owner_transition_survives_lookahead(Lookahead::Carry, false, false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_owner_revert_voids_old_debt_on_an_empty_extra_read_even_if_suspend_would_fail() {
    assert_owner_transition_survives_lookahead(Lookahead::Empty, false, true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_owner_revert_voids_old_debt_on_a_failed_extra_read_with_uncertainty_latched() {
    assert_owner_transition_survives_lookahead(Lookahead::Failed, false, false, true).await;
}

#[cfg(unix)]
#[tokio::test]
async fn inspection_that_observes_an_outside_transition_voids_old_suspend_debt() {
    assert_owner_transition_survives_lookahead(Lookahead::Empty, true, false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_bare_502_on_an_accepted_prompt_reports_uncertainty_before_waiting_on_the_extra_read() {
    let (delivery, _log_scope) = ganja_testkit::LogCapture::install(tracing::Level::DEBUG);
    let hosted = Hosted::new().await;
    let path = format!("/session/{}/prompt_async", hosted.session.as_str());
    let first = hosted.server.hold_next_response(&path, 502);
    let second = hosted.server.hold_next(&path);
    hosted.start().await;
    hosted.wait_for("first request reaches the router", || hosted.prompts() == 1).await;
    hosted.send("second request");
    let queued = std::fs::read(hosted.inbox()).expect("saved turn row");
    let mut read = HeldInbox::install(hosted.inbox());
    let clock = ManualClock::pause();
    first.notify_one();
    read.wait_paired().await;
    hosted
        .wait_for("first turn reports the latch before the read completes", || {
            hosted.mail_containing("earlier request") == 1
        })
        .await;
    let log = delivery.logged();
    let admitted: Vec<_> =
        log.lines().filter(|line| line.contains("cloud delivery admitted")).collect();
    let read_admission = admitted
        .iter()
        .rposition(|line| line.contains("kind=\"read\""))
        .expect("extra read admitted");
    assert_eq!(
        admitted[..read_admission].iter().filter(|line| line.contains("kind=\"write\"")).count(),
        3,
        "reply, idle, and uncertainty notice all precede the extra read: {log}"
    );
    assert_eq!(hosted.suspends(), 0);
    assert_eq!(hosted.prompts(), 1, "FIFO still holds the extra read");
    read.finish(queued.clone(), &queued);
    drop(clock);
    hosted.wait_for("second prompt enters its hold", || hosted.prompts() == 2).await;
    second.notify_one();
    hosted.wait_idle(2).await;
    assert_eq!(hosted.mail_containing("earlier request"), 1);
    assert_eq!(hosted.suspends(), 0);
    assert_eq!(hosted.resumes(), 1);
    hosted.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn uncertainty_is_reported_while_the_next_already_queued_turn_waits_for_its_prune() {
    let hosted = Hosted::new().await;
    let path = format!("/session/{}/prompt_async", hosted.session.as_str());
    let first = hosted.server.hold_next_response(&path, 502);
    hosted.start_with_queue(&["second request"]).await;
    hosted.wait_for("first request reaches the router", || hosted.prompts() == 1).await;
    let queued = std::fs::read(hosted.inbox()).expect("saved turn row");
    let mut prune = HeldInbox::install(hosted.inbox());
    let clock = ManualClock::pause();
    first.notify_one();
    prune.wait_paired().await;
    hosted
        .wait_for("uncertainty notice arrives before the queued prune is released", || {
            hosted.mail_containing("earlier request") == 1
        })
        .await;
    assert_eq!(hosted.prompts(), 1, "the second row's prune has not finished");
    assert_eq!(hosted.suspends(), 0);
    prune.finish(queued.clone(), &queued);
    drop(clock);
    hosted.wait_idle(2).await;
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.mail_containing("earlier request"), 1);
    assert_eq!(hosted.suspends(), 0);
    hosted.close().await;
}

#[tokio::test]
async fn an_owner_revert_survives_a_turn_failure_before_the_prompt_is_sent() {
    let hosted = Hosted::new().await;
    let path = format!("/session/{}/message", hosted.session.as_str());
    let history = hosted.server.hold_next_response(&path, 502);
    hosted.start().await;
    hosted
        .wait_for("history request reaches router", || {
            hosted.server.requests().iter().any(|request| request.path == path)
        })
        .await;
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    hosted.provisioner.owner_recover(&worker);
    control.report_external_revert().await;
    history.notify_one();
    hosted
        .wait_for("owner gets honest failure", || {
            hosted.mail_containing("message was not completed (nothing was sent)") == 1
        })
        .await;
    assert_eq!(hosted.phase(), ganja_teammate_cloud::state::Phase::Suspended);
    assert_eq!(hosted.mail_containing("recovery required:"), 0);
    assert_eq!(hosted.prompts(), 0);
    assert_eq!(hosted.suspends(), 0);
    hosted.close().await;
}

async fn assert_owner_action_during_prompt(
    action: ganja_teammate_cloud::ControlAction,
    confirm_by_read: bool,
) {
    use ganja_teammate_cloud::state::Phase;
    use ganja_teammate_cloud::{ControlAction, ControlOutcome};

    let hosted = Hosted::new().await;
    let prompt = format!("/session/{}/prompt_async", hosted.session.as_str());
    let reply = hosted.server.hold_next_response(&prompt, if confirm_by_read { 502 } else { 204 });
    hosted.start().await;
    hosted.wait_finished().await;
    let release = if confirm_by_read {
        let history = format!("/session/{}/message", hosted.session.as_str());
        let reads =
            || hosted.server.requests().iter().filter(|request| request.path == history).count();
        let previous = reads();
        let read = hosted.server.hold_next(&history);
        reply.notify_one();
        hosted.wait_for("acceptance read admitted", || reads() == previous + 1).await;
        read
    } else {
        reply
    };
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    if action != ControlAction::Retire {
        hosted.provisioner.owner_recover(&worker);
    }
    let outcome = control.admit(action).expect("owner action admitted").wait().await;
    assert_eq!(
        outcome,
        if action == ControlAction::ResumeForInspection {
            ControlOutcome::Unsupported
        } else {
            ControlOutcome::Completed
        }
    );
    let expected = if action == ControlAction::Retire { Phase::Gone } else { Phase::Suspended };
    assert_eq!(control.phase(), expected);
    release.notify_one();
    if action == ControlAction::Retire {
        hosted.registry.shutdown().await;
        assert_eq!(hosted.mail_containing("message was not completed"), 0);
    } else {
        hosted
            .wait_for("turn reports its outcome", || {
                hosted.mail_containing("message was not completed")
                    + hosted.mail_containing("recovery required:")
                    > 0
            })
            .await;
        assert_eq!(
            hosted.mail_containing("message was not completed (prompt sent; outcome unknown)"),
            1
        );
    }
    assert_eq!(control.phase(), expected);
    assert_eq!(hosted.mail_containing("recovery required:"), 0);
    assert_eq!(hosted.prompts(), 1);
    assert_eq!(hosted.suspends(), 0);
    hosted.close().await;
}

#[tokio::test]
async fn an_owner_revert_during_the_prompt_is_not_overwritten_by_the_turn() {
    assert_owner_action_during_prompt(
        ganja_teammate_cloud::ControlAction::ReportExternalRevert,
        false,
    )
    .await;
}

#[tokio::test]
async fn a_prompt_confirmed_by_reading_does_not_overwrite_an_owner_revert() {
    assert_owner_action_during_prompt(
        ganja_teammate_cloud::ControlAction::ReportExternalRevert,
        true,
    )
    .await;
}

#[tokio::test]
async fn an_inspection_that_finds_the_worker_changed_during_the_prompt_keeps_its_phase() {
    assert_owner_action_during_prompt(
        ganja_teammate_cloud::ControlAction::ResumeForInspection,
        false,
    )
    .await;
}

#[tokio::test]
async fn a_retire_during_the_prompt_ends_the_turn_silently() {
    assert_owner_action_during_prompt(ganja_teammate_cloud::ControlAction::Retire, false).await;
}

struct HeldProvider;

#[async_trait::async_trait]
impl ganja_core::provider::Provider for HeldProvider {
    fn id(&self) -> &str {
        "held"
    }

    async fn stream(
        &self,
        _: ganja_core::provider::ChatRequest,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<
        futures::stream::BoxStream<'static, ganja_core::provider::ProviderEvent>,
        ganja_core::provider::ProviderError,
    > {
        Ok(Box::pin(futures::stream::pending()))
    }
}

#[tokio::test]
async fn an_owner_revert_survives_a_turn_failure_after_the_prompt_is_sent() {
    let hosted = Hosted::with_provider(
        std::time::Duration::from_secs(5),
        None,
        Arc::new(HeldProvider),
        ganja_serve::EventJournal::default(),
    )
    .await;
    hosted.start().await;
    hosted
        .wait_for("prompt was sent and turn owns Turning", || {
            hosted.phase() == ganja_teammate_cloud::state::Phase::Turning
        })
        .await;
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    hosted.provisioner.owner_recover(&worker);
    control.report_external_revert().await;
    hosted
        .wait_for("owner gets honest failure", || {
            hosted.mail_containing("message was not completed (prompt sent; outcome unknown)") == 1
        })
        .await;
    assert_eq!(hosted.phase(), ganja_teammate_cloud::state::Phase::Suspended);
    assert_eq!(hosted.mail_containing("recovery required:"), 0);
    assert_eq!(hosted.prompts(), 1);
    assert_eq!(hosted.suspends(), 0);
    hosted.close().await;
}

#[tokio::test]
async fn a_stream_gap_inside_a_burst_is_reconciled_before_the_worker_suspends() {
    use std::num::NonZeroUsize;

    let journal = ganja_serve::EventJournal::with_limits(
        NonZeroUsize::new(512).expect("nonzero frames"),
        NonZeroUsize::new(4096).expect("nonzero bytes"),
    );
    // The second answer's single delta cannot fit in the journal. It is
    // removed before any stream reader can get it, regardless of scheduling.
    let text = "recovered second answer ".repeat(512);
    let (provider, _) = ganja_testkit::ScriptedProvider::new(vec![
        ganja_testkit::says("first answer"),
        ganja_testkit::says(&text),
    ]);
    let hosted =
        Hosted::with_provider(std::time::Duration::from_secs(5), None, provider, journal).await;
    hosted.start_with_queue(&["second request"]).await;
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.mail_containing("final text may be incomplete"), 1);
    assert_eq!(hosted.mail_containing(&text), 1, "gap recovery reads the durable reply");
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.suspends(), 1);
    assert_eq!(hosted.resumes(), 1);
    hosted.close().await;
}

#[tokio::test]
async fn the_first_turn_reads_all_history_and_the_next_reads_only_the_suffix() {
    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    for _ in 0..200 {
        ganja_testkit::seed_message(
            &hosted.storage,
            &hosted.session,
            &ganja_protocol::Message::user("stored history"),
        );
    }
    hosted.start().await;
    hosted.wait_suspended(1).await;
    hosted.send("second request");
    hosted.wait_suspended(2).await;

    assert_eq!(
        hosted.history_and_prompt_requests(),
        [("GET", Some(200)), ("POST", None), ("GET", Some(2)), ("POST", None)],
        "the two warm records are the first turn's user message and assistant reply"
    );
    hosted.close().await;
}

#[tokio::test]
async fn an_empty_history_suffix_is_followed_by_a_full_read_before_prompting() {
    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    let kept = ganja_protocol::Message::user("retained history");
    ganja_testkit::seed_message(&hosted.storage, &hosted.session, &kept);
    hosted.start().await;
    hosted.wait_suspended(1).await;

    hosted.cut_back_after(&kept.id);
    hosted.send("second request");
    hosted.wait_suspended(2).await;
    assert_eq!(
        hosted.history_and_prompt_requests(),
        [("GET", Some(1)), ("POST", None), ("GET", Some(0)), ("GET", Some(1)), ("POST", None)],
        "the empty suffix and full history read both precede the next prompt"
    );
    hosted.close().await;
}

#[tokio::test]
async fn an_ambiguous_prompt_is_found_after_the_turn_floor_without_resending() {
    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("earlier history"),
    );
    hosted.start().await;
    hosted.wait_suspended(1).await;

    let path = format!("/session/{}/prompt_async", hosted.session.as_str());
    let reply = hosted.server.hold_next_response(&path, 502);
    hosted.send("second request");
    hosted
        .wait_for(
            "the second assistant reply is durable before the prompt response is lost",
            || {
                hosted.storage.load_transcript(&hosted.session).expect("transcript").iter().any(
                    |message| {
                        message.time.completed.is_some()
                            && message
                                .parts
                                .iter()
                                .any(|part| part.as_text() == Some("second answer"))
                    },
                )
            },
        )
        .await;
    reply.notify_one();
    hosted.wait_idle(2).await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(2), Some(2)]);
    assert_eq!(hosted.prompts(), 2, "the accepted prompt was never resent");
    assert_eq!(hosted.mail_containing("second answer"), 1);
    hosted.close().await;
}

struct HeldFinish {
    text: String,
    begin: Option<Arc<Notify>>,
    finish: Arc<Notify>,
}

#[async_trait::async_trait]
impl ganja_core::provider::Provider for HeldFinish {
    fn id(&self) -> &str {
        "held-finish"
    }

    async fn stream(
        &self,
        request: ganja_core::provider::ChatRequest,
        _: tokio_util::sync::CancellationToken,
    ) -> Result<
        futures::stream::BoxStream<'static, ganja_core::provider::ProviderEvent>,
        ganja_core::provider::ProviderError,
    > {
        use futures::StreamExt as _;
        use ganja_core::provider::ProviderEvent;

        if ganja_testkit::transcript(&request).contains("a warm request after the gap") {
            return Ok(futures::stream::iter(ganja_testkit::says("warm reply")).boxed());
        }
        let finish = Arc::clone(&self.finish);
        let begin = self.begin.clone();
        let text = self.text.clone();
        let delta = futures::stream::once(async move {
            if let Some(begin) = begin {
                begin.notified().await;
            }
            ProviderEvent::TextDelta(text)
        });
        Ok(delta
            .chain(futures::stream::once(async move {
                finish.notified().await;
                ProviderEvent::Finish(ganja_protocol::FinishReason::Completed)
            }))
            .boxed())
    }
}

#[tokio::test]
async fn applying_a_row_during_a_stream_connect_sets_the_latch_once() {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use ganja_teammate_cloud::state::Phase;

    let begin = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let provider = Arc::new(HeldFinish {
        text: "evicted delta ".repeat(512),
        begin: Some(begin.clone()),
        finish: finish.clone(),
    });
    let journal = ganja_serve::EventJournal::with_limits(
        NonZeroUsize::new(512).unwrap(),
        NonZeroUsize::new(4096).unwrap(),
    );
    let hosted = Hosted::with_watch(Duration::from_secs(5), None, provider, journal, true).await;
    hosted.start().await;
    hosted
        .wait_for("initial stream connected and turn active", || hosted.phase() == Phase::Turning)
        .await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    let clock = ManualClock::pause();
    hosted.provisioner.owner_recover(&worker);
    let (first, release_first) = hosted.provisioner.hold_next_state_sample();
    tokio::time::advance(Duration::from_secs(30)).await;
    first.notified().await;
    release_first.notify_one();
    hosted.wait_for("first observation processed", || Arc::strong_count(&release_first) == 1).await;
    let (second, release_second) = hosted.provisioner.hold_next_state_sample();
    tokio::time::advance(Duration::from_secs(30)).await;
    second.notified().await;

    let connections =
        || hosted.server.requests().iter().filter(|request| request.path == "/event").count();
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    assert!(format!("{control:?}").contains("uncertain: false"), "{control:?}");
    let previous = connections();
    let reconnect = hosted.server.hold_next("/event");
    hosted.provisioner.resume(&worker).await.expect("external resume");
    begin.notify_one();
    // Drive only reconnect backoff; the held watch reply must not time out.
    for _ in 0..80 {
        if connections() > previous {
            break;
        }
        tokio::time::advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
    }
    hosted.wait_for("reconnect reached the router", || connections() > previous).await;
    release_second.notify_one();
    hosted
        .wait_for("watch interrupted the stream", || {
            hosted.phase() == Phase::Suspended && hosted.mail_containing("outcome unknown") == 1
        })
        .await;
    assert!(format!("{control:?}").contains("uncertain: true"), "{control:?}");
    reconnect.notify_one();
    finish.notify_one();
    drop(clock);
    for n in 1..=2 {
        hosted.send("a warm request after the gap");
        // Gap recovery can also publish an interrupted idle for the old turn.
        hosted.wait_for("warm turn completed and became idle", || {
            use ganja_protocol::team::{Frame, IdleReason};

            let mail = ganja_team::mailbox::read(&hosted.registry.lead_inbox()).expect("lead inbox");
            let available = mail.valid.iter().filter(|row| matches!(row.frame(),
                Some(Frame::IdleNotification(idle)) if idle.idle_reason == Some(IdleReason::Available)
            )).count();
            available == n && mail.valid.iter().filter(|row| row.text == "warm reply").count() == n
                && control.phase() == Phase::Idle
        }).await;
        hosted
            .wait_for("uncertainty notice reached the lead inbox", || {
                hosted.mail_containing("an earlier request may still wake") != 0
            })
            .await;
        assert_eq!(hosted.mail_containing("an earlier request may still wake"), 1);
        assert_eq!(hosted.suspends(), 0);
    }
    // Approval follows both turns on the ordered outbound queue.
    let id = control.request_shutdown().expect("confirmed shutdown");
    hosted
        .wait_for("shutdown approval reached the lead inbox", || hosted.mail_containing(&id) == 1)
        .await;
    assert_eq!(hosted.mail_containing("an earlier request may still wake"), 1);
    hosted.close().await;
}

#[tokio::test]
async fn a_finish_after_a_gap_recovers_the_assistant_already_found_by_resync() {
    use std::num::NonZeroUsize;

    let journal = ganja_serve::EventJournal::with_limits(
        NonZeroUsize::new(512).expect("nonzero frames"),
        NonZeroUsize::new(4096).expect("nonzero bytes"),
    );
    // A delta too large to enter the journal forces a gap while the assistant is still open.
    let text = "recover the exact assistant ".repeat(512);
    let finish = Arc::new(Notify::new());
    let provider =
        Arc::new(HeldFinish { text: text.clone(), begin: None, finish: Arc::clone(&finish) });
    let hosted =
        Hosted::with_provider(std::time::Duration::from_secs(5), None, provider, journal).await;
    hosted.server.count_message_records();
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("earlier history"),
    );
    hosted.start().await;
    hosted
        .wait_for("the gap resync reads the full history including the pending assistant", || {
            hosted.message_request_counts() == [Some(1), Some(3)]
        })
        .await;
    finish.notify_one();
    hosted.wait_suspended(1).await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(3), Some(2)]);
    assert_eq!(hosted.mail_containing(&text), 1, "the exact assistant is recovered once");

    hosted.send("a warm request after the gap");
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(3), Some(2), Some(3)]);
    assert_eq!(hosted.prompts(), 2);
    assert_eq!(hosted.mail_containing("warm reply"), 1);
    hosted.close().await;
}

#[tokio::test]
async fn an_owner_revert_between_turns_forces_a_full_pre_prompt_read() {
    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    let kept = ganja_protocol::Message::user("retained history");
    ganja_testkit::seed_message(&hosted.storage, &hosted.session, &kept);
    hosted.start().await;
    hosted.wait_suspended(1).await;

    hosted.cut_back_after(&kept.id);
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("history written after the revert"),
    );
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    control.report_external_revert().await;
    hosted.send("second request");
    hosted.wait_suspended(2).await;
    assert_eq!(
        hosted.message_request_counts(),
        [Some(1), Some(2), Some(2)],
        "both gap resync and the next pre-prompt read see both retained records"
    );
    assert_eq!(hosted.prompts(), 2);
    hosted.close().await;
}

#[tokio::test]
async fn a_successful_history_reply_after_an_owner_revert_cannot_send_a_prompt() {
    use ganja_teammate_cloud::state::Phase;

    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("prior history"),
    );
    hosted.start().await;
    hosted.wait_suspended(1).await;

    let path = format!("/session/{}/message", hosted.session.as_str());
    let history = hosted.server.hold_next(&path);
    hosted.send("must not be sent");
    hosted
        .wait_for("the next pre-prompt read is in flight", || {
            hosted.message_request_counts() == [Some(1), None]
        })
        .await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    hosted.provisioner.owner_recover(&worker);
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    control.report_external_revert().await;
    history.notify_one();
    hosted
        .wait_for("the owner is told the history changed before the prompt", || {
            hosted.mail_containing(
                "message was not completed (nothing was sent): worker history changed before the prompt",
            ) == 1
        })
        .await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(2)]);
    assert_eq!(hosted.phase(), Phase::Suspended);
    assert_eq!(hosted.prompts(), 1);
    assert_eq!(hosted.suspends(), 1);
    hosted.close().await;
}

#[tokio::test]
async fn an_inspection_that_finds_a_crash_deletes_nothing() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("registered worker");
    hosted.provisioner.crash(&worker);
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("owner control");
    assert!(control.resume_for_inspection().await.is_err());
    assert_eq!(control.phase(), ganja_teammate_cloud::state::Phase::RecoveryRequired);
    assert!(hosted.registry.take_exited().is_empty());
    assert!(
        !hosted
            .provisioner
            .calls()
            .iter()
            .any(|(op, _)| *op == ganja_testkit::provisioner::ProvisionOperation::Kill)
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_successful_history_reply_after_crash_inspection_cannot_send_a_prompt() {
    use ganja_teammate_cloud::state::Phase;

    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("prior history"),
    );
    hosted.start().await;
    hosted.wait_suspended(1).await;

    let path = format!("/session/{}/message", hosted.session.as_str());
    let history = hosted.server.hold_next(&path);
    hosted.send("must not be sent");
    hosted
        .wait_for("the pre-prompt read is in flight", || {
            hosted.message_request_counts() == [Some(1), None]
        })
        .await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    hosted.provisioner.crash(&worker);
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("cloud control");
    assert!(control.resume_for_inspection().await.is_err());
    assert_eq!(hosted.phase(), Phase::RecoveryRequired);
    history.notify_one();
    hosted
        .wait_for("the owner is told the phase changed before the prompt", || {
            hosted.mail_containing(
                "message was not completed (nothing was sent): worker phase changed before the prompt",
            ) == 1
        })
        .await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(2)]);
    assert_eq!(hosted.phase(), Phase::RecoveryRequired);
    assert_eq!(hosted.prompts(), 1);
    hosted.close().await;
}

#[tokio::test]
async fn a_worker_that_ignores_the_bound_still_triggers_fallback_for_an_empty_suffix() {
    let hosted = Hosted::new().await;
    hosted.server.count_message_records();
    hosted.server.ignore_message_after();
    ganja_testkit::seed_message(
        &hosted.storage,
        &hosted.session,
        &ganja_protocol::Message::user("retained history"),
    );
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let first_turn_end = hosted
        .storage
        .load_transcript(&hosted.session)
        .expect("transcript")
        .pop()
        .expect("finished first turn")
        .id;

    hosted.send("second request");
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.message_request_counts(), [Some(1), Some(3)]);

    hosted.cut_back_after(&first_turn_end);
    hosted.send("third request");
    hosted.wait_suspended(3).await;
    assert_eq!(
        hosted.message_request_counts(),
        [Some(1), Some(3), Some(3), Some(3)],
        "the unbounded reply is filtered to empty locally, so the full read follows it"
    );
    assert_eq!(hosted.prompts(), 3);
    hosted.close().await;
}

#[tokio::test]
async fn a_launch_health_gap_does_not_disable_the_first_suspend() {
    let hosted = Hosted::new().await;
    hosted.server.reply_next("/global/health", 502);
    hosted.assert_launch_health_recovers(2, 0).await;
}

#[tokio::test]
async fn a_launch_health_connection_failure_does_not_disable_the_first_suspend() {
    let hosted = Hosted::configured(
        std::time::Duration::from_secs(5),
        Some(LaunchHealthFault::ConnectionFailure),
    )
    .await;
    hosted.assert_launch_health_recovers(2, 1).await;
}

#[tokio::test]
async fn an_init_health_refusal_does_not_end_the_launch_probe_exception() {
    let hosted =
        Hosted::configured(std::time::Duration::from_secs(5), Some(LaunchHealthFault::InitRefusal))
            .await;
    hosted.assert_launch_health_recovers(3, 0).await;
}

#[tokio::test]
async fn a_crashed_or_gone_worker_stops_once_without_an_idle_claim() {
    use ganja_teammate_cloud::provisioner::ProvisionErrorKind;
    use ganja_teammate_cloud::state::Phase;
    for (kind, phase, sentence) in [
        (ProvisionErrorKind::Crashed, Phase::Crashed, "worker crashed"),
        (ProvisionErrorKind::Gone, Phase::Gone, "worker is gone"),
    ] {
        let hosted = Hosted::new().await;
        hosted.start().await;
        hosted.wait_suspended(1).await;
        hosted.provisioner.fail_next(ganja_testkit::provisioner::ProvisionOperation::Resume, kind);
        let control =
            ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
        hosted.send("next request");
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while control.phase() != phase {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("terminal lifecycle state");
        assert_eq!(hosted.idle_count(), 1, "an interrupted resume is not another idle turn");
        let inbox = hosted.registry.lead_inbox();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let mail = ganja_team::mailbox::read(&inbox).expect("inbox");
                if mail.valid.iter().any(|message| message.text.contains(sentence)) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("terminal notice arrives");
        let mail = ganja_team::mailbox::read(&inbox).expect("inbox");
        assert_eq!(mail.valid.iter().filter(|message| message.text.contains(sentence)).count(), 1);
        let _home = hosted.close().await;
        let mail = ganja_team::mailbox::read(&inbox).expect("inbox after shutdown");
        assert_eq!(mail.valid.iter().filter(|message| message.text.contains(sentence)).count(), 1);
    }
}

async fn assert_reply_delivery(text: &str, expected: &str) {
    let (provider, _) = ganja_testkit::ScriptedProvider::new(vec![ganja_testkit::says(text)]);
    let hosted = Hosted::with_provider(
        std::time::Duration::from_secs(5),
        None,
        provider,
        ganja_serve::EventJournal::default(),
    )
    .await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    let pass = lead.poll().await;
    assert!(pass.retired.is_empty() && pass.exited.is_empty() && pass.asked.is_empty(), "{pass:?}");
    assert_eq!(pass.messages.len(), 1, "{pass:?}");
    assert_eq!(pass.messages[0].from, hosted.name);
    assert_eq!(pass.messages[0].body, expected);
    assert!(hosted.registry.view().members.iter().any(|member| member.name == hosted.name));
    assert!(
        !hosted
            .provisioner
            .calls()
            .iter()
            .any(|(op, _)| *op == ganja_testkit::provisioner::ProvisionOperation::Kill)
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_worker_reply_shaped_like_a_lifecycle_frame_does_not_retire_the_member() {
    use ganja_protocol::team::{Frame, PermissionRequest, ShutdownApproved};
    for frame in [
        Frame::ShutdownApproved(ShutdownApproved {
            request_id: "example".into(),
            from: "worker".into(),
            timestamp: ganja_team::record::now_iso8601(),
            pane_id: None,
            backend_type: None,
        }),
        Frame::PermissionRequest(PermissionRequest {
            request_id: "example".into(),
            agent_id: "worker".into(),
            tool_name: "example".into(),
            tool_use_id: "example".into(),
            description: "Example request".into(),
            input: serde_json::Value::Null,
            permission_suggestions: Vec::new(),
        }),
    ] {
        let text = serde_json::to_string(&frame).expect("serializable frame");
        assert_reply_delivery(&text, &format!("Worker reply:\n{text}")).await;
    }
}

#[tokio::test]
async fn an_ordinary_json_reply_is_mailed_unchanged() {
    let text = r#"{ "type": "report", "items": [] }"#;
    assert_reply_delivery(text, text).await;
}

#[tokio::test]
async fn asking_a_hosted_teammate_to_stop_directs_the_person_to_the_confirmation() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let before = std::fs::read(hosted.inbox()).expect("hosted inbox");
    let result = hosted.door.ask_shutdown(&hosted.name).await;
    assert_eq!(
        result,
        Err(ganja_core::tool::team::Undelivered::Failed {
            reason: "Confirm Shutdown in the hosted teammate's actions.".to_owned(),
        })
    );
    assert_eq!(std::fs::read(hosted.inbox()).expect("hosted inbox"), before);
    hosted.close().await;
}

#[tokio::test]
async fn a_model_cannot_ask_a_hosted_teammate_to_shut_down() {
    use ganja_core::tool::Tool;
    use ganja_core::tool::send_message::SendMessageTool;
    use ganja_core::tool::team::{Address, Body, Postbox, Undelivered};
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let before = std::fs::read(hosted.inbox()).expect("hosted inbox");
    let lead = Arc::new(ganja_core::Postbox::lead(&hosted.registry, None));
    let peer = ganja_core::teammate::member::MemberPostbox::new(
        MemberName::parse("peer").expect("peer"),
        hosted.team.clone(),
        hosted.root.clone(),
    );
    let document: serde_json::Value =
        serde_json::from_str(&shutdown_frame("request")).expect("request");
    for postbox in [lead.as_ref() as &dyn Postbox, &peer] {
        for body in [
            Body::Frame(document.clone()),
            Body::Text { text: document.to_string(), summary: None },
        ] {
            let result = postbox.deliver(Address::Local(hosted.name.clone()), body).await;
            assert_eq!(
                result,
                Err(Undelivered::Failed {
                    reason: "Shutting down a hosted teammate requires the owner's confirmation."
                        .to_owned()
                })
            );
            assert_eq!(std::fs::read(hosted.inbox()).expect("hosted inbox"), before);
        }
    }
    let (spawner, _) = ganja_testkit::ScriptedSubagents::new(Vec::new());
    let mut ctx = ganja_testkit::tool_ctx(spawner);
    let tool = SendMessageTool::new(&lead.roster());
    ctx.postbox = Some(lead);
    for message in [serde_json::Value::String(document.to_string()), document] {
        let result = tool.run(serde_json::json!({"to":hosted.name,"message":message}), &ctx).await;
        assert!(matches!(result, Err(ganja_core::tool::ToolError::Failed(_))), "{result:?}");
        assert_eq!(std::fs::read(hosted.inbox()).expect("hosted inbox"), before);
    }
    hosted.close().await;
}

#[tokio::test]
async fn a_confirmed_shutdown_ends_a_hosted_worker_after_its_turn() {
    let hosted = Hosted::new().await;
    let release = hosted.start_with_held_prompt(&[]).await;
    let kill = ganja_testkit::provisioner::ProvisionOperation::Kill;
    let release_kill = hosted.provisioner.hold_next(kill);
    let reached_kill = || hosted.provisioner.calls().iter().any(|(op, _)| *op == kill);
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("owner shutdown admitted");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(!reached_kill(), "deletion started before the active turn completed");
    assert!(hosted.provisioner.worker(&hosted.name).is_some());
    assert_eq!(hosted.mail_containing(&request), 0);
    release.notify_one();
    hosted.wait_for("deletion attempt", reached_kill).await;
    hosted
        .wait_for("turn result reaches lead before deletion completes", || {
            hosted.mail_containing("first answer") == 1
        })
        .await;
    assert!(hosted.provisioner.worker(&hosted.name).is_some());
    assert_eq!(hosted.mail_containing(&request), 0);
    release_kill.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let mail = ganja_team::mailbox::read(&hosted.registry.lead_inbox()).expect("inbox");
            if mail.valid.iter().any(|message| matches!(serde_json::from_str::<ganja_protocol::team::Frame>(&message.text), Ok(ganja_protocol::team::Frame::ShutdownApproved(ref approved)) if approved.request_id == request)) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.expect("shutdown acknowledgement");
    assert_eq!(
        hosted
            .provisioner
            .calls()
            .iter()
            .filter(|(operation, _)| *operation
                == ganja_testkit::provisioner::ProvisionOperation::Resume)
            .count(),
        1
    );
    assert!(hosted.provisioner.worker(&hosted.name).is_none());
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    let pass = lead.poll().await;
    assert_eq!(pass.exited.len(), 1);
    assert_eq!(pass.exited[0].name, hosted.name);
    assert_eq!(pass.retired.len(), 1);
    assert_eq!(pass.retired[0].name, hosted.name);
    assert_eq!(pass.retired[0].backend_type.as_deref(), Some("cloud"));
    assert_eq!(pass.retired[0].pane_id, None);
    assert!(hosted.registry.view().members.iter().all(|member| member.name != hosted.name));
    assert_eq!(
        hosted
            .provisioner
            .calls()
            .iter()
            .filter(|(op, _)| *op == ganja_testkit::provisioner::ProvisionOperation::Kill)
            .count(),
        1
    );
    hosted.close().await;
}

#[tokio::test]
async fn lead_teardown_does_not_approve_shutdown_of_a_held_turn() {
    use ganja_testkit::provisioner::ProvisionOperation;
    let hosted = Hosted::new().await;
    let release = hosted.start_with_held_prompt(&[]).await;
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("shutdown admitted");
    hosted.registry.shutdown().await;
    assert_eq!(hosted.mail_containing(&request), 0, "teardown did not enqueue an approval");
    assert_eq!(hosted.registry.take_exited().len(), 1);
    assert_eq!(
        hosted.provisioner.calls().iter().filter(|(op, _)| *op == ProvisionOperation::Kill).count(),
        1
    );
    assert_eq!(hosted.mail_containing(&request), 0);
    release.notify_one();
    hosted.close().await;
}

#[tokio::test]
async fn a_crash_during_resume_does_not_approve_pending_shutdown() {
    use ganja_testkit::provisioner::ProvisionOperation;
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker allocated");
    let release = hosted.provisioner.hold_next(ProvisionOperation::Resume);
    hosted.send("second turn");
    hosted.wait_for("resume is held", || hosted.resumes() == 2).await;
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("shutdown admitted");
    hosted.provisioner.crash(&worker);
    release.notify_one();
    hosted
        .wait_for("terminal crash reported", || hosted.mail_containing("worker crashed") == 1)
        .await;
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    assert_eq!(hosted.mail_containing(&request), 0, "no approval before the lead prunes mail");
    let pass = lead.poll().await;
    assert_eq!(pass.exited.len(), 1);
    assert_eq!(hosted.mail_containing(&request), 0);
    hosted.close().await;
}

#[tokio::test]
async fn retirement_can_overtake_shutdown_while_a_turn_is_held() {
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = Hosted::new().await;
    let release = hosted.start_with_held_prompt(&[]).await;
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("owner control");
    let request = control.request_shutdown().expect("shutdown confirmed");
    tokio::time::timeout(std::time::Duration::from_secs(3), control.retire())
        .await
        .expect("retirement must not wait for the held turn")
        .expect("retirement admitted");
    assert!(hosted.provisioner.worker(&hosted.name).is_none());
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    assert_eq!(
        hosted.mail_containing(&request),
        0,
        "retirement does not approve the superseded shutdown"
    );
    let first = lead.poll().await;
    assert_eq!(first.exited.len(), 1);
    assert_eq!(first.exited[0].name, hosted.name);
    assert_eq!(first.retired.len(), 1);
    assert!(hosted.registry.view().members.iter().all(|row| row.name != hosted.name));
    release.notify_one();
    let second = lead.poll().await;
    assert!(second.exited.is_empty() && second.retired.is_empty());
    assert_eq!(
        hosted.provisioner.calls().iter().filter(|(op, _)| *op == ProvisionOperation::Kill).count(),
        1
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_pending_shutdown_refuses_inspection_and_external_revert() {
    use ganja_teammate_cloud::{ControlAction, ControlAdmissionError};

    let hosted = Hosted::new().await;
    let release = hosted.start_with_held_prompt(&[]).await;
    let control =
        ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("owner control");
    let request = control.request_shutdown().expect("shutdown confirmed");
    let calls = hosted.provisioner.calls();
    let phase = control.phase();
    for action in [ControlAction::ResumeForInspection, ControlAction::ReportExternalRevert] {
        assert!(
            matches!(control.admit(action), Err(ControlAdmissionError::Cancelled)),
            "{action:?} must not start while stopping"
        );
        assert_eq!(control.phase(), phase);
        assert_eq!(hosted.provisioner.calls(), calls);
    }
    assert_eq!(hosted.mail_containing(&request), 0);
    release.notify_one();
    hosted
        .wait_for("the original shutdown completes", || hosted.mail_containing(&request) == 1)
        .await;
    hosted.close().await;
}

#[tokio::test]
async fn shutdown_of_a_suspended_member_delivers_approval_even_if_the_lead_reaps_it_first() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let resumes = hosted.resumes();
    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    lead.poll().await;
    let inbox = hosted.registry.lead_inbox();
    let hold = ganja_team::lock::acquire(&inbox).expect("hold acknowledgement delivery");
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    let request = control.request_shutdown().expect("confirmed shutdown");
    let pass = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let pass = lead.poll().await;
            if !pass.exited.is_empty() {
                break pass;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("lead reaps the worker before acknowledgement delivery");
    assert_eq!(pass.exited.len(), 1);
    assert_eq!(pass.exited[0].name, hosted.name);
    assert_eq!(pass.retired.len(), 1);
    assert!(hosted.registry.view().members.iter().all(|member| member.name != hosted.name));
    assert_eq!(hosted.resumes(), resumes, "shutdown must not wake a suspended worker");
    drop(hold);
    hosted.wait_for("acknowledgement survives concurrent retirement", || {
        ganja_team::mailbox::read(&inbox).expect("lead inbox").valid.iter().any(|row| matches!(row.frame(), Some(ganja_protocol::team::Frame::ShutdownApproved(approved)) if approved.request_id == request))
    }).await;
    let second = lead.poll().await;
    assert!(second.retired.is_empty() && second.exited.is_empty(), "{second:?}");
    assert_eq!(
        hosted
            .provisioner
            .calls()
            .iter()
            .filter(|(op, _)| *op == ganja_testkit::provisioner::ProvisionOperation::Kill)
            .count(),
        1
    );
    hosted.close().await;
}

#[tokio::test]
async fn abandoning_a_pending_launch_deletes_and_reconciles_the_worker() {
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = Hosted::new().await;
    let _release = hosted.provisioner.hold_next(ProvisionOperation::Resume);
    let mut starting = Box::pin(hosted.start());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            tokio::select! {
                () = &mut starting => panic!("launch should be held"),
                () = tokio::task::yield_now() => {
                    if hosted.provisioner.calls().iter().any(|(operation, _)| *operation == ProvisionOperation::Resume) {
                        break;
                    }
                }
            }
        }
    }).await.expect("allocated worker reaches resume");
    let worker = hosted.provisioner.worker(&hosted.name).expect("allocated worker");
    drop(starting);
    tokio::time::timeout(std::time::Duration::from_secs(3), hosted.registry.shutdown())
        .await
        .expect("pending launch cleanup is joined");
    assert_eq!(hosted.provisioner.current(&worker), WorkerState::Gone);
    let calls = hosted.provisioner.calls();
    assert_eq!(
        calls.iter().filter(|(operation, _)| *operation == ProvisionOperation::Kill).count(),
        1
    );
    assert!(calls.iter().any(|(operation, _)| *operation == ProvisionOperation::State));
    assert!(ganja_testkit::teammates_recorded(&hosted.root, &hosted.team).is_empty());
    let name = MemberName::parse(&hosted.name).expect("name");
    assert!(
        ganja_team::mailbox::read(&hosted.root.inbox_path(&hosted.team, &name))
            .expect("inbox")
            .valid
            .is_empty()
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_failed_launch_does_not_retire_the_retry_that_took_its_name() {
    use ganja_teammate_cloud::provisioner::ProvisionErrorKind;
    use ganja_testkit::provisioner::ProvisionOperation;

    let hosted = Hosted::new().await;
    // Each provisioner reserves its physical worker names permanently. Retry the
    // same registry name with a fresh provisioner, not a recycled worker identity.
    let failed = Hosted::new().await;
    failed.provisioner.fail_next(ProvisionOperation::Resume, ProvisionErrorKind::Refused);
    let first = ganja_core::Teammates::new(
        Arc::clone(&hosted.registry),
        ganja_core::Backends::new().with(failed.backend.clone()),
    );
    first
        .start(
            ganja_testkit::spawn_with_prompt(&hosted.name, Some("cloud"), "first request"),
            &ganja_testkit::caller(hosted.home.path()),
            &ganja_testkit::AllowSpawn,
        )
        .await
        .expect_err("the first launch is refused");
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let worker =
        hosted.provisioner.worker(&hosted.name).expect("retry allocated under the original name");
    let kills = |fixture: &Hosted| {
        fixture.provisioner.calls().iter().filter(|(op, _)| *op == ProvisionOperation::Kill).count()
    };
    assert_eq!(kills(&failed), 1, "only the failed launch has been rolled back");
    assert_eq!(kills(&hosted), 0);

    let lead = ganja_core::teammate::lead_inbox::LeadInbox::new(Arc::clone(&hosted.registry));
    let pass = lead.poll().await;
    assert!(pass.retired.is_empty() && pass.exited.is_empty(), "{pass:?}");
    assert_eq!(kills(&hosted), 0, "the retry must not be deleted");
    assert_eq!(hosted.provisioner.current(&worker), WorkerState::Suspended);
    assert!(ganja_teammate_cloud::control(&hosted.registry, &hosted.name).is_some());
    assert!(ganja_testkit::teammates_recorded(&hosted.root, &hosted.team).contains(&hosted.name));
    hosted.close().await;
    failed.close().await;
}

#[tokio::test]
async fn a_stalled_resume_releases_the_registry_name_and_record() {
    let hosted = Hosted::with_deadline(std::time::Duration::from_millis(150)).await;
    let _release =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Resume);
    let error = hosted
        .door
        .start(
            ganja_testkit::spawn_with_prompt(&hosted.name, Some("cloud"), "first request"),
            &ganja_testkit::caller(hosted.home.path()),
            &ganja_testkit::AllowSpawn,
        )
        .await
        .expect_err("resume times out");
    assert!(error.reason.contains("resuming"), "{error:?}");
    assert!(ganja_testkit::teammates_recorded(&hosted.root, &hosted.team).is_empty());
    assert!(hosted.provisioner.worker(&hosted.name).is_none());
    assert_eq!(
        hosted
            .provisioner
            .calls()
            .iter()
            .filter(
                |(operation, _)| *operation == ganja_testkit::provisioner::ProvisionOperation::Kill
            )
            .count(),
        1
    );
    hosted.close().await;
}

#[tokio::test]
async fn a_missing_first_connected_ack_times_out_and_unwinds() {
    let hosted = Hosted::with_deadline(std::time::Duration::from_secs(2)).await;
    let release = hosted.server.hold_next("/event");
    let error = hosted
        .door
        .start(
            ganja_testkit::spawn_with_prompt(&hosted.name, Some("cloud"), "first request"),
            &ganja_testkit::caller(hosted.home.path()),
            &ganja_testkit::AllowSpawn,
        )
        .await
        .expect_err("connect times out");
    assert!(error.reason.contains("event stream"), "{error:?}");
    assert!(ganja_testkit::teammates_recorded(&hosted.root, &hosted.team).is_empty());
    assert!(hosted.provisioner.worker(&hosted.name).is_none());
    release.notify_one();
    hosted.close().await;
}

#[tokio::test]
async fn a_stalled_delete_is_unconfirmed_and_mails_the_owner_exactly_once() {
    let hosted = Hosted::with_deadline(std::time::Duration::from_secs(2)).await;
    hosted.server.fail_bootstrap(ganja_testkit::provisioner::BootstrapStage::Dispatch);
    let _release =
        hosted.provisioner.hold_next(ganja_testkit::provisioner::ProvisionOperation::Kill);
    let _error = hosted
        .door
        .start(
            ganja_testkit::spawn_with_prompt(&hosted.name, Some("cloud"), "first request"),
            &ganja_testkit::caller(hosted.home.path()),
            &ganja_testkit::AllowSpawn,
        )
        .await
        .expect_err("bootstrap fails");
    assert!(ganja_testkit::teammates_recorded(&hosted.root, &hosted.team).is_empty());
    let mail = ganja_team::mailbox::read(&hosted.registry.lead_inbox()).expect("owner inbox");
    assert_eq!(
        mail.valid.iter().filter(|message| message.text.contains("owner action needed")).count(),
        1
    );
    let worker = hosted.provisioner.worker(&hosted.name).expect("unconfirmed worker remains");
    assert_eq!(hosted.provisioner.current(&worker), WorkerState::Running);
    hosted.provisioner.kill(&worker).await.expect("explicit cleanup");
    hosted.close().await;
}

#[tokio::test]
async fn a_failed_suspend_reopens_admission_for_the_next_turn() {
    let hosted = Hosted::new().await;
    hosted.provisioner.fail_next(
        ganja_testkit::provisioner::ProvisionOperation::Suspend,
        ganja_teammate_cloud::provisioner::ProvisionErrorKind::Transient,
    );
    hosted.start().await;
    hosted.wait_idle(1).await;
    hosted.send("second request");
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.suspends(), 2);
    hosted.close().await;
}

#[tokio::test]
async fn a_shed_attempt_and_an_owners_suspend_never_clear_the_uncertain_latch() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let worker = hosted.provisioner.worker(&hosted.name).expect("worker");
    let control = ganja_teammate_cloud::control(&hosted.registry, &hosted.name).expect("control");
    hosted.server.reply_next("/event", 503);
    assert!(control.resume_for_inspection().await.is_err(), "shed reconnect is not success");
    let first_release = Arc::new(Notify::new());
    let second_release = Arc::new(Notify::new());
    let first_wake = hosted.provisioner.delayed_wake(&worker, Arc::clone(&first_release));
    let second_wake = hosted.provisioner.delayed_wake(&worker, Arc::clone(&second_release));
    hosted.send("second request");
    hosted.wait_idle(2).await;
    assert_eq!(hosted.suspends(), 1, "a later typed connection did not clear uncertainty");
    hosted.provisioner.owner_recover(&worker);
    first_release.notify_one();
    first_wake.await.expect("first independent wake");
    hosted.send("third request");
    hosted.wait_idle(3).await;
    assert_eq!(hosted.suspends(), 1, "owner recovery of the same identity is not a fence");
    control.retire().await.expect("retire confirms absence");
    second_release.notify_one();
    second_wake.await.expect("second independent wake");
    assert_eq!(hosted.provisioner.current(&worker), WorkerState::Gone);
    hosted.close().await;
}

#[tokio::test]
async fn a_cloud_member_suspends_and_resumes_without_worker_requests_while_asleep() {
    let hosted = Hosted::new().await;
    hosted.start().await;
    hosted.wait_suspended(1).await;
    let count = hosted.server.requests().len();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        hosted.server.requests().len(),
        count,
        "no idle reconnect or health request wakes a suspended worker"
    );
    let name = MemberName::parse(&hosted.name).expect("member");
    ganja_team::mailbox::write(
        &hosted.root.inbox_path(&hosted.team, &name),
        ganja_team::MailboxMessage::new(
            "team-lead",
            "second request",
            ganja_team::record::now_iso8601(),
        ),
    )
    .expect("second message");
    hosted.wait_suspended(2).await;
    assert_eq!(hosted.server.bootstrap_calls(), 1, "resume never sends a second bootstrap POST");
    assert!(
        hosted.server.requests().iter().all(|request| request.state == WorkerState::Running),
        "every worker request was admitted only while running"
    );
    hosted.close().await;
}
