//! Loopback control-plane fixtures never use the operator's cluster or credentials.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ganja_teammate_cloud::provisioner::ProvisionError;
use ganja_teammate_cloud::provisioner::substrate::SubstrateProvisioner;
use ganja_teammate_cloud::provisioner::substrate::ateapi_v1::*;
use ganja_teammate_cloud::provisioner::substrate::kube::KubeTunnel;
use ganja_teammate_cloud::provisioner::substrate::settings::{Settings, TunnelMode};
use ganja_teammate_cloud::provisioner::substrate::tunnel::{ActorProxy, Tunnel, TunnelIo};
use http::{Method, StatusCode, Uri};
use rcgen::{CertificateParams, CertificateSigningRequestParams, IsCa, Issuer, KeyPair, SanType};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

// The lifecycle fixture shares this binary's fake Kubernetes control plane.
#[path = "ateapi_stub/lifecycle.rs"]
mod lifecycle;

const CERT_CANARY: &str = "synthetic-router-certificate-private-key-canary";
const TOKEN_CANARY: &str = "synthetic-ateapi-bearer-canary";

#[derive(Clone, Debug, PartialEq, Eq)]
enum CertificateEvent {
    Created(String),
    Pending(String),
    Cancelled(String),
    DeleteReceived(String),
    Removed(String, bool),
}

#[derive(Clone)]
struct Pause {
    entered: Arc<Semaphore>,
    release: watch::Receiver<bool>,
}

impl Pause {
    fn new() -> (Self, watch::Sender<bool>) {
        let (release, wait) = watch::channel(false);
        (Self { entered: Arc::new(Semaphore::new(0)), release: wait }, release)
    }

    async fn entered(&self, barrier: &str) {
        watchdog(barrier, self.entered.acquire())
            .await
            .expect("fixture pause remains open")
            .forget();
    }

    async fn wait(mut self) {
        self.entered.add_permits(1);
        let _ = self.release.wait_for(|released| *released).await;
    }
}

#[derive(Clone, Default)]
struct RouterBehavior {
    gone: bool,
    upgrade_pause: Option<Pause>,
    fail_tls: bool,
    connect_pause: Option<Pause>,
    connect_reply: Option<&'static [u8]>,
    ingress_exchange: bool,
    captured: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

struct CertificateDiscovery {
    trust_version: Option<&'static str>,
    request_version: Option<&'static str>,
    refuse_stable: bool,
}

struct KubeState {
    discovery: CertificateDiscovery,
    bearer_pause: Mutex<Option<Pause>>,
    discovery_pause: Mutex<Option<Pause>>,
    beta_discovery_pause: Mutex<Option<Pause>>,
    create_pause: Mutex<Option<Pause>>,
    pending_reads: AtomicUsize,
    status_reads: Mutex<Vec<tokio::time::Instant>>,
    mode: AtomicU8,
    requests: AtomicUsize,
    deletes: AtomicUsize,
    issuer: Issuer<'static, KeyPair>,
    ca_pem: String,
    objects: Mutex<BTreeMap<String, Value>>,
    certificate_events: watch::Sender<Vec<CertificateEvent>>,
    router_enabled: AtomicBool,
    control_target: Mutex<Option<(SocketAddr, CancellationToken)>>,
    pod_lookups: AtomicUsize,
    service_lookups: AtomicUsize,
    next_router_lookup: Mutex<Option<(Pause, bool)>>,
    port_forwards: AtomicUsize,
    discoveries: AtomicUsize,
    forwarded_pods: Mutex<Vec<String>>,
    actor_target_port: AtomicU16,
    actor_listen_port: AtomicU16,
    router_behaviors: Mutex<BTreeMap<String, RouterBehavior>>,
    connect_headers: Mutex<Vec<String>>,
    inner_requests: AtomicUsize,
    tokens: AtomicUsize,
    token_mode: AtomicU8,
    token_ttl: AtomicUsize,
}

struct KubeFixture {
    client: kube::Client,
    state: Arc<KubeState>,
    server: JoinHandle<()>,
}

impl Drop for KubeFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl KubeFixture {
    async fn start(version: &'static str, mode: u8) -> Self {
        let discovery = CertificateDiscovery {
            trust_version: Some(version),
            request_version: Some(version),
            refuse_stable: false,
        };
        Self::with_discovery(discovery, mode).await
    }

    async fn with_discovery(discovery: CertificateDiscovery, mode: u8) -> Self {
        let key = KeyPair::generate().expect("generate local CA");
        let mut parameters = CertificateParams::default();
        parameters.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = parameters.self_signed(&key).expect("issue local CA");
        let state = Arc::new(KubeState {
            discovery,
            bearer_pause: Mutex::new(None),
            discovery_pause: Mutex::new(None),
            beta_discovery_pause: Mutex::new(None),
            create_pause: Mutex::new(None),
            pending_reads: AtomicUsize::new(0),
            status_reads: Mutex::new(Vec::new()),
            mode: AtomicU8::new(mode),
            requests: AtomicUsize::new(0),
            deletes: AtomicUsize::new(0),
            issuer: Issuer::new(parameters, key),
            ca_pem: ca.pem(),
            objects: Mutex::new(BTreeMap::new()),
            certificate_events: watch::channel(Vec::new()).0,
            router_enabled: AtomicBool::new(false),
            control_target: Mutex::new(None),
            pod_lookups: AtomicUsize::new(0),
            service_lookups: AtomicUsize::new(0),
            next_router_lookup: Mutex::new(None),
            port_forwards: AtomicUsize::new(0),
            discoveries: AtomicUsize::new(0),
            forwarded_pods: Mutex::new(Vec::new()),
            actor_target_port: AtomicU16::new(8444),
            actor_listen_port: AtomicU16::new(8444),
            router_behaviors: Mutex::new(BTreeMap::new()),
            connect_headers: Mutex::new(Vec::new()),
            inner_requests: AtomicUsize::new(0),
            tokens: AtomicUsize::new(0),
            token_mode: AtomicU8::new(0),
            token_ttl: AtomicUsize::new(3600),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake Kubernetes API");
        let address = listener.local_addr().expect("Kubernetes fixture address");
        let router = axum::Router::new()
            .route(
                "/api/v1/namespaces/ate-system/pods/{pod}/portforward",
                axum::routing::get(router_upgrade),
            )
            .fallback(kube_request)
            .with_state(Arc::clone(&state));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve fake Kubernetes API");
        });
        let config = kube::Config::new(format!("http://{address}").parse().expect("loopback URI"));
        let client = ganja_teammate_cloud::provisioner::substrate::kube::client_from_config(config)
            .expect("loopback Kubernetes client");
        Self { client, state, server }
    }

    fn in_process_client(&self) -> kube::Client {
        // Drive the real Kubernetes request and response code without socket scheduling
        // while stepping a held response or using the paused clock.
        let service =
            axum::Router::new().fallback(kube_request).with_state(Arc::clone(&self.state));
        kube::Client::new(service, "default")
    }

    fn set_router_behavior(&self, pod: &str, behavior: RouterBehavior) {
        self.state
            .router_behaviors
            .lock()
            .expect("router behaviors lock")
            .insert(pod.to_owned(), behavior);
    }

    fn pause_next_router_lookup(&self, fail: bool) -> (Pause, watch::Sender<bool>) {
        let (pause, release) = Pause::new();
        *self.state.next_router_lookup.lock().expect("router lookup lock") =
            Some((pause.clone(), fail));
        (pause, release)
    }

    async fn wait_for_certificate_event(
        &self,
        predicate: impl Fn(&CertificateEvent) -> bool,
    ) -> CertificateEvent {
        let mut events = self.state.certificate_events.subscribe();
        // Allow five seconds beyond detached cleanup's 30-second cap to report missing events.
        // This watchdog preserves their history; it does not assert a timing guarantee.
        tokio::time::timeout(Duration::from_secs(35), async {
            loop {
                let found =
                    events.borrow_and_update().iter().find(|event| predicate(event)).cloned();
                if let Some(event) = found {
                    return event;
                }
                events.changed().await.expect("fixture retains event sender");
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "certificate event not observed; events: {:?}; remaining requests: {:?}",
                self.state.certificate_events.borrow(),
                self.state.objects.lock().expect("objects lock").keys().collect::<Vec<_>>()
            )
        })
    }

    async fn wait_for_cleanup(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while self.state.deletes.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("every created certificate request is deleted");
    }
}

async fn kube_request(
    State(state): State<Arc<KubeState>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let missing = || {
        (
            StatusCode::NOT_FOUND,
            Json(
                json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"NotFound","code":404,"message":CERT_CANARY}),
            ),
        )
    };
    let path = uri.path();
    if path == "/api/v1/namespaces/ate-users/serviceaccounts/ganja/token" {
        assert_eq!(method, Method::POST);
        let request: Value = serde_json::from_slice(&body).expect("TokenRequest JSON");
        assert_eq!(request["spec"]["audiences"], json!(["api.ate-system.svc"]));
        assert_eq!(request["spec"]["expirationSeconds"], 3600);
        let count = state.tokens.fetch_add(1, Ordering::SeqCst) + 1;
        let pause = state.bearer_pause.lock().expect("bearer pause lock").take();
        if let Some(pause) = pause {
            pause.wait().await;
        }
        let mode = state.token_mode.load(Ordering::SeqCst);
        if mode == 1 {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"Forbidden","code":403,"message":TOKEN_CANARY}),
                ),
            );
        }
        let expiry = if mode == 2 {
            "2000-01-01T00:00:00Z".to_owned()
        } else {
            jiff::Timestamp::now()
                .checked_add(Duration::from_secs(state.token_ttl.load(Ordering::SeqCst) as u64))
                .expect("token expiry")
                .to_string()
        };
        return (
            StatusCode::CREATED,
            Json(
                json!({"apiVersion":"authentication.k8s.io/v1","kind":"TokenRequest","metadata":{},"status":{"token":format!("{TOKEN_CANARY}-{count}"),"expirationTimestamp":expiry}}),
            ),
        );
    }
    if state.router_enabled.load(Ordering::SeqCst) {
        if path == "/api/v1/namespaces/ate-system/services/api"
            && state.control_target.lock().expect("control target lock").is_some()
        {
            state.service_lookups.fetch_add(1, Ordering::SeqCst);
            return (
                StatusCode::OK,
                Json(
                    json!({"apiVersion":"v1","kind":"Service","metadata":{"name":"api"},"spec":{"selector":{"app":"api"},"ports":[{"port":443}]}}),
                ),
            );
        }
        if path == "/api/v1/namespaces/ate-system/services/atenet-router" {
            state.service_lookups.fetch_add(1, Ordering::SeqCst);
            let pause = state.next_router_lookup.lock().expect("router lookup lock").take();
            if let Some((pause, fail)) = pause {
                pause.wait().await;
                if fail {
                    return missing();
                }
            }
            let target = state.actor_target_port.load(Ordering::SeqCst);
            return (
                StatusCode::OK,
                Json(
                    json!({"apiVersion":"v1","kind":"Service","metadata":{"name":"atenet-router"},"spec":{"selector":{"app":"router"},"ports":[{"port":8444,"targetPort":target}]}}),
                ),
            );
        }
        if path == "/api/v1/namespaces/ate-system/pods" {
            let index = state.pod_lookups.fetch_add(1, Ordering::SeqCst) + 1;
            return (
                StatusCode::OK,
                Json(
                    json!({"apiVersion":"v1","kind":"PodList","metadata":{},"items":[{"metadata":{"name":format!("router-{index}")},"spec":{"containers":[]},"status":{"conditions":[{"type":"Ready","status":"True"}]}}]}),
                ),
            );
        }
    }
    let Some(suffix) = path.strip_prefix("/apis/certificates.k8s.io/") else {
        return missing();
    };
    let (version, resource_path) = suffix.split_once('/').unwrap_or((suffix, ""));
    let group_version = format!("certificates.k8s.io/{version}");
    let has_trust = state.discovery.trust_version == Some(version);
    let has_requests = state.discovery.request_version == Some(version);
    if resource_path.is_empty() {
        state.discoveries.fetch_add(1, Ordering::SeqCst);
        let pause =
            if version == "v1beta1" { &state.beta_discovery_pause } else { &state.discovery_pause };
        let pause = pause.lock().expect("discovery pause lock").take();
        if let Some(pause) = pause {
            pause.wait().await;
        }
        if version == "v1" && state.discovery.refuse_stable {
            return (
                StatusCode::FORBIDDEN,
                Json(
                    json!({"apiVersion":"v1","kind":"Status","status":"Failure","reason":"Forbidden","code":403,"message":CERT_CANARY}),
                ),
            );
        }
        let mut resources = Vec::new();
        if has_trust {
            resources.push(json!({"name":"clustertrustbundles","kind":"ClusterTrustBundle","namespaced":false,"verbs":["list"]}));
        }
        if has_requests {
            resources.push(json!({"name":"podcertificaterequests","kind":"PodCertificateRequest","namespaced":true,"verbs":["create","get","delete"]}));
        }
        if resources.is_empty() {
            return missing();
        }
        return (
            StatusCode::OK,
            Json(
                json!({"apiVersion":"v1","kind":"APIResourceList","groupVersion":group_version,"resources":resources}),
            ),
        );
    }
    if has_trust && resource_path == "clustertrustbundles" {
        assert!(uri.query().is_some_and(|query| query.contains("labelSelector=")));
        return (
            StatusCode::OK,
            Json(
                json!({"apiVersion":group_version,"kind":"ClusterTrustBundleList","metadata":{},"items":[
                    {"apiVersion":group_version,"kind":"ClusterTrustBundle","metadata":{"name":"serving"},"spec":{"signerName":"servicedns.podcert.ate.dev/identity","trustBundle":state.ca_pem}}
                ]}),
            ),
        );
    }
    if !has_requests || !resource_path.starts_with("namespaces/ate-system/podcertificaterequests") {
        return missing();
    }
    if method == Method::POST {
        state.requests.fetch_add(1, Ordering::SeqCst);
        let mut object: Value = serde_json::from_slice(&body).expect("typed certificate request");
        assert_eq!(object["spec"]["signerName"], "podidentity.podcert.ate.dev/identity");
        assert_eq!(object["spec"]["serviceAccountName"], "atenet-client");
        assert_eq!(object["spec"]["maxExpirationSeconds"], 86400);
        assert!(object["spec"].get("privateKey").is_none());
        let mode = state.mode.load(Ordering::SeqCst);
        if mode == 1 || mode == 2 {
            object["status"] = json!({"conditions":[{"type":if mode == 1 { "Denied" } else { "Failed" },"status":"True","message":CERT_CANARY}]});
        } else if mode == 3 {
            object["status"] = json!({"conditions":[]});
        } else {
            let csr = STANDARD
                .decode(object["spec"]["stubPKCS10Request"].as_str().expect("CSR field"))
                .expect("CSR base64");
            let mut request =
                CertificateSigningRequestParams::from_der(&csr.into()).expect("valid signed CSR");
            request.params.subject_alt_names = vec![SanType::URI(
                "spiffe://cluster.local/ns/ate-system/sa/atenet-client"
                    .try_into()
                    .expect("SPIFFE URI"),
            )];
            let year = i32::from(jiff::ZonedDateTime::now().year());
            request.params.not_before = rcgen::date_time_ymd(year - 20, 1, 1);
            request.params.not_after =
                rcgen::date_time_ymd(if mode == 4 { year - 1 } else { year + 1 }, 1, 1);
            let certificate = request.signed_by(&state.issuer).expect("issue requested public key");
            object["status"] = json!({"conditions":[{"type":"Issued","status":"True"}],"certificateChain":format!("{}{}",certificate.pem(),state.ca_pem)});
        }
        let name = object["metadata"]["name"].as_str().expect("request name").to_owned();
        state.objects.lock().expect("objects lock").insert(name.clone(), object.clone());
        state.certificate_events.send_modify(|events| events.push(CertificateEvent::Created(name)));
        let pause = state.create_pause.lock().expect("create pause lock").take();
        if let Some(pause) = pause {
            pause.wait().await;
        }
        return (StatusCode::CREATED, Json(object));
    }
    let name = path.rsplit('/').next().expect("last path component");
    if method == Method::GET {
        state.status_reads.lock().expect("status reads lock").push(tokio::time::Instant::now());
        let mut object = state.objects.lock().expect("objects lock").get(name).cloned();
        if state
            .pending_reads
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
            .is_ok()
            && let Some(object) = object.as_mut()
        {
            object["status"] = json!({"conditions":[]});
        }
        if object.as_ref().is_some_and(|object| object["status"]["conditions"] == json!([])) {
            state
                .certificate_events
                .send_modify(|events| events.push(CertificateEvent::Pending(name.to_owned())));
        }
        return object.map(|object| (StatusCode::OK, Json(object))).unwrap_or_else(missing);
    }
    if method == Method::DELETE {
        state
            .certificate_events
            .send_modify(|events| events.push(CertificateEvent::DeleteReceived(name.to_owned())));
        let removed = state.objects.lock().expect("objects lock").remove(name).is_some();
        state
            .certificate_events
            .send_modify(|events| events.push(CertificateEvent::Removed(name.to_owned(), removed)));
        state.deletes.fetch_add(1, Ordering::SeqCst);
        return (
            StatusCode::OK,
            Json(json!({"apiVersion":"v1","kind":"Status","status":"Success"})),
        );
    }
    missing()
}

#[tokio::test]
async fn ateapi_tokens_use_the_scoped_audience_and_renew_from_the_returned_expiry() {
    use ganja_teammate_cloud::provisioner::substrate::identity::AteapiIdentity;

    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.token_ttl.store(3, Ordering::SeqCst);
    let identity =
        AteapiIdentity::new(fixture.client.clone()).await.expect("request initial token");
    let first = identity.authorize(()).await.expect("authenticate control request");
    assert_eq!(
        first.metadata().get("authorization").expect("bearer").to_str().expect("ASCII"),
        format!("Bearer {TOKEN_CANARY}-1")
    );
    assert!(first.metadata().get("authorization").expect("bearer").is_sensitive());
    assert!(!format!("{identity:?} {first:?}").contains(TOKEN_CANARY));
    assert_eq!(fixture.state.tokens.load(Ordering::SeqCst), 1);
    fixture.state.token_ttl.store(3600, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let second = identity.authorize(()).await.expect("renew expired token");
    assert_eq!(
        second.metadata().get("authorization").expect("bearer").to_str().expect("ASCII"),
        format!("Bearer {TOKEN_CANARY}-2")
    );
    assert!(second.metadata().get("authorization").expect("renewed bearer").is_sensitive());
    let cached = identity.authorize(()).await.expect("reuse unexpired token");
    assert!(cached.metadata().get("authorization").expect("cached bearer").is_sensitive());
    assert!(!format!("{cached:?}").contains(TOKEN_CANARY));
    assert_eq!(fixture.state.tokens.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_and_expired_ateapi_credentials_fail_closed_without_exposing_tokens() {
    use ganja_teammate_cloud::provisioner::substrate::identity::AteapiIdentity;

    for mode in [1, 2] {
        let fixture = KubeFixture::start("v1", 0).await;
        fixture.state.token_mode.store(mode, Ordering::SeqCst);
        let error =
            AteapiIdentity::new(fixture.client.clone()).await.expect_err("refuse invalid identity");
        assert!(!format!("{error:?} {error}").contains(TOKEN_CANARY));
    }
    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.token_ttl.store(3, Ordering::SeqCst);
    let identity = AteapiIdentity::new(fixture.client.clone()).await.expect("initial identity");
    fixture.state.token_mode.store(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(3)).await;
    let error =
        identity.authorize(()).await.expect_err("failed renewal does not send cached bearer");
    assert!(!format!("{error:?} {error}").contains(TOKEN_CANARY));
}

#[tokio::test]
async fn selecting_the_command_proxy_warns_once_about_its_unprotected_ports() {
    let capture = ganja_testkit::LogCapture::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt().with_writer(capture.clone()).with_ansi(false).finish(),
    )
    .expect("log capture");
    let fixture = KubeFixture::start("v1", 0).await;
    let _tunnel = ganja_teammate_cloud::provisioner::substrate::kubectl::KubectlTunnel::connect(
        fixture.client.clone(),
        "/operator/kubectl".into(),
        "/operator/config".into(),
        None,
        "api",
    )
    .await
    .expect("command connector");
    assert_eq!(capture.logged().matches("local ports cannot be token-protected").count(), 1);
}

#[tokio::test]
async fn certificate_renewal_fetches_a_fresh_inventory_after_half_life() {
    for (version, discoveries_per_lookup) in [("v1", 1), ("v1beta1", 2)] {
        let fixture = KubeFixture::start(version, 0).await;
        let tunnel = KubeTunnel::connect(fixture.client.clone())
            .await
            .expect("initial certificate issuance");
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 1);
        let actor = ObjectRef { atespace: "ganja".to_owned(), name: "worker".to_owned() };
        // No fake pods exist: the actor dial fails after exercising renewal.
        assert!(tunnel.actor(&actor).await.is_err());
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 2 * discoveries_per_lookup);
        fixture.state.mode.store(1, Ordering::SeqCst);
        assert!(tunnel.actor(&actor).await.is_err());
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 3);
        assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 3 * discoveries_per_lookup);
        fixture.wait_for_cleanup(3).await;
    }
}

#[tokio::test]
async fn denied_failed_and_expired_certificates_are_redacted_and_cleaned_up() {
    for mode in [1, 2, 4] {
        let fixture = KubeFixture::start("v1", mode).await;
        let error = KubeTunnel::connect(fixture.client.clone())
            .await
            .expect_err("invalid certificate must fail closed");
        assert!(!format!("{error:?} {error}").contains(CERT_CANARY));
        fixture.wait_for_cleanup(1).await;
    }
}

#[tokio::test]
async fn cancelled_issuance_deletes_the_request_without_waiting_for_the_signer() {
    let fixture = KubeFixture::start("v1", 3).await;
    let mut connect = Box::pin(start_substrate(fixture.client.clone(), TunnelMode::InProcess));
    let pending = tokio::select! {
        result = &mut connect => panic!("pending signer unexpectedly completed: {result:?}"),
        event = fixture.wait_for_certificate_event(|event| matches!(event, CertificateEvent::Pending(_))) => event,
    };
    let CertificateEvent::Pending(name) = pending else {
        unreachable!("wait selected a pending request");
    };
    assert!(fixture.state.objects.lock().expect("objects lock").contains_key(&name));
    let cancelled = CertificateEvent::Cancelled(name.clone());
    let deleted = CertificateEvent::DeleteReceived(name.clone());
    fixture.state.certificate_events.send_modify(|events| events.push(cancelled.clone()));
    drop(connect);
    fixture
        .wait_for_certificate_event(|event| *event == CertificateEvent::Removed(name.clone(), true))
        .await;
    let events = fixture.state.certificate_events.borrow();
    let cancelled_at =
        events.iter().position(|event| *event == cancelled).expect("cancellation recorded");
    let deleted_at = events.iter().position(|event| *event == deleted).expect("delete recorded");
    assert!(cancelled_at < deleted_at, "cleanup must follow cancellation: {events:?}");
    assert!(
        fixture.state.objects.lock().expect("objects lock").is_empty(),
        "request remains after cleanup; events: {:?}",
        fixture.state.certificate_events.borrow()
    );
}

async fn router_upgrade(
    State(state): State<Arc<KubeState>>,
    Path(pod): Path<String>,
    Query(query): Query<BTreeMap<String, u16>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    state.port_forwards.fetch_add(1, Ordering::SeqCst);
    let mut behavior = state
        .router_behaviors
        .lock()
        .expect("router behaviors lock")
        .get(&pod)
        .cloned()
        .unwrap_or_default();
    state.forwarded_pods.lock().expect("forwarded pods lock").push(pod);
    if query.get("ports") == Some(&443) {
        let target = state.control_target.lock().expect("control target lock").clone();
        let Some((target, disconnect)) = target else {
            return StatusCode::NOT_FOUND.into_response();
        };
        return upgrade
            .protocols(["v4.channel.k8s.io"])
            .on_upgrade(move |socket| async move {
                let stream = TcpStream::connect(target).await.expect("dial loopback control");
                tokio::select! {
                    () = disconnect.cancelled() => {},
                    () = bridge_port_forward(socket, stream, 443, false) => {},
                }
            })
            .into_response();
    }
    if let Some(pause) = behavior.upgrade_pause.take() {
        pause.wait().await;
    }
    if behavior.gone {
        return StatusCode::NOT_FOUND.into_response();
    }
    let port = state.actor_listen_port.load(Ordering::SeqCst);
    if query.get("ports") != Some(&port) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    upgrade
        .protocols(["v4.channel.k8s.io"])
        .on_upgrade(move |socket| router_socket(socket, state, behavior, port))
        .into_response()
}

async fn router_socket(
    mut socket: WebSocket,
    state: Arc<KubeState>,
    behavior: RouterBehavior,
    port: u16,
) {
    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

    if behavior.fail_tls {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }
    let key = KeyPair::generate().expect("router serving key");
    let certificate = CertificateParams::new(vec!["atenet-router.ate-system.svc".to_owned()])
        .expect("router SAN")
        .signed_by(&key, &state.issuer)
        .expect("router certificate");
    let mut roots = rustls::RootCertStore::empty();
    for root in CertificateDer::pem_slice_iter(state.ca_pem.as_bytes()) {
        roots.add(root.expect("fixture root")).expect("valid root");
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::clone(&provider),
    )
    .build()
    .expect("router client verifier");
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .expect("router serving configuration");
    let (tls_side, bridge_side) = tokio::io::duplex(16 * 1024);
    let serve = async move {
        let mut stream = tokio_rustls::TlsAcceptor::from(Arc::new(config))
            .accept(tls_side)
            .await
            .expect("router mutual TLS");
        let mut header = Vec::new();
        while !header.ends_with(b"\r\n\r\n") {
            assert!(header.len() < 4096);
            header.push(stream.read_u8().await.expect("read CONNECT"));
        }
        let header = String::from_utf8(header).expect("CONNECT header");
        assert_eq!(
            header,
            "CONNECT worker:8080 HTTP/1.1\r\nHost: worker:8080\r\nate-target-actor: ganja/worker\r\n\r\n"
        );
        state.connect_headers.lock().expect("CONNECT headers lock").push(header);
        if let Some(pause) = behavior.connect_pause {
            pause.wait().await;
        }
        let mut received = Vec::new();
        if let Some(reply) = behavior.connect_reply {
            let _ = stream.write_all(reply).await;
        } else {
            let (answer, expected, reply): (&[u8], &[u8], &[u8]) = if behavior.ingress_exchange {
                (
                    b"HTTP/1.1 200 Connection Established\r\n\r\n",
                    INGRESS_INNER_REQUEST,
                    INGRESS_REPLY,
                )
            } else {
                (b"HTTP/1.1 200 Connection Established\r\n\r\nbuffered", b"inner", b"reply")
            };
            stream.write_all(answer).await.expect("accept CONNECT");
            received.resize(expected.len(), 0);
            stream.read_exact(&mut received).await.expect("read inner bytes");
            assert_eq!(received, expected);
            state.inner_requests.fetch_add(1, Ordering::SeqCst);
            stream.write_all(reply).await.expect("write inner response");
        }
        let _ = stream.shutdown().await;
        // Port-forward drop does not send a TLS close-notify. The TLS reader
        // still returns all decrypted bytes delivered before the transport EOF.
        let drained =
            watchdog("router reading until client disconnect", stream.read_to_end(&mut received))
                .await;
        if let Err(error) = drained {
            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        }
        if let Some(captured) = behavior.captured {
            let _ = captured.send(received);
        }
    };
    tokio::join!(serve, bridge_port_forward(socket, bridge_side, port, true));
}

async fn bridge_port_forward(
    mut socket: WebSocket,
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    port: u16,
    drain_client: bool,
) {
    // kube's port-forward protocol initializes both data and error channels.
    let port = port.to_le_bytes();
    for channel in [0, 1] {
        socket
            .send(Message::Binary(vec![channel, port[0], port[1]].into()))
            .await
            .expect("initialize port-forward channel");
    }
    let (mut read, mut write) = tokio::io::split(stream);
    let mut response_open = true;
    let mut bytes = [0; 4096];
    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(data))) if data.first() == Some(&0) => {
                    if write.write_all(&data[1..]).await.is_err() { break; }
                },
                Some(Ok(Message::Ping(data))) => { let _ = socket.send(Message::Pong(data)).await; },
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                _ => {},
            },
            length = read.read(&mut bytes), if response_open => {
                let Ok(length) = length else { break };
                if length == 0 {
                    if !drain_client {
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }
                    // TLS close-notify ended the response, not the incoming byte capture.
                    response_open = false;
                    continue;
                }
                let mut data = Vec::with_capacity(length + 1);
                data.push(0);
                data.extend_from_slice(&bytes[..length]);
                if socket.send(Message::Binary(data.into())).await.is_err() { break; }
            }
        }
    }
}

#[tokio::test]
async fn router_fixture_can_fail_before_or_after_receiving_connect() {
    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.router_enabled.store(true, Ordering::SeqCst);
    let actor = worker_ref();
    let connect = async || {
        let tunnel = KubeTunnel::connect(fixture.client.clone()).await.expect("create tunnel");
        tunnel.actor(&actor).await
    };
    fixture.set_router_behavior("router-1", RouterBehavior { gone: true, ..Default::default() });
    fixture
        .set_router_behavior("router-2", RouterBehavior { fail_tls: true, ..Default::default() });
    fixture.set_router_behavior(
        "router-3",
        RouterBehavior {
            connect_reply: Some(b"HTTP/1.1 403 Forbidden\r\n\r\n"),
            ..Default::default()
        },
    );
    let (paused, release) = Pause::new();
    fixture.set_router_behavior(
        "router-4",
        RouterBehavior {
            connect_pause: Some(paused.clone()),
            connect_reply: Some(b"HTTP/1.1 200 Connection Established\r\n"),
            ..Default::default()
        },
    );
    assert!(connect().await.is_err(), "gone pod");
    assert!(connect().await.is_err(), "TLS failure");
    assert!(connect().await.is_err(), "CONNECT refusal");
    let (response, ()) = tokio::join!(connect(), async {
        paused.entered("fixture receives truncated CONNECT").await;
        release.send_replace(true);
    });
    assert!(response.is_err(), "truncated CONNECT answer");
    fixture.state.actor_target_port.store(8445, Ordering::SeqCst);
    assert!(connect().await.is_err(), "wrong target port");
    assert_eq!(fixture.state.port_forwards.load(Ordering::SeqCst), 5);
    assert_eq!(fixture.state.connect_headers.lock().expect("CONNECT headers lock").len(), 2);
    assert_eq!(fixture.state.inner_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn startup_fetches_each_certificate_inventory_at_most_once() {
    for (version, expected) in [("v1", 1), ("v1beta1", 2)] {
        let fixture = KubeFixture::start(version, 0).await;
        let _provisioner = start_substrate(fixture.client.clone(), TunnelMode::InProcess)
            .await
            .expect("start in-process provisioner");
        assert_eq!(
            fixture.state.discoveries.load(Ordering::SeqCst),
            expected,
            "{version} inventories at startup"
        );
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn startup_selects_certificate_resources_in_different_versions() {
    for (trust_version, request_version) in [("v1", "v1beta1"), ("v1beta1", "v1")] {
        let fixture = KubeFixture::with_discovery(
            CertificateDiscovery {
                trust_version: Some(trust_version),
                request_version: Some(request_version),
                refuse_stable: false,
            },
            0,
        )
        .await;
        let _provisioner = start_substrate(fixture.client.clone(), TunnelMode::InProcess)
            .await
            .expect("start with split certificate API versions");
        assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn startup_refuses_a_missing_certificate_request_resource_but_kubectl_does_not_need_it() {
    let fixture = KubeFixture::with_discovery(
        CertificateDiscovery {
            trust_version: Some("v1"),
            request_version: None,
            refuse_stable: false,
        },
        0,
    )
    .await;
    let error = start_substrate(fixture.client.clone(), TunnelMode::InProcess)
        .await
        .expect_err("no issuance resource");
    assert!(error.to_string().contains("router certificate"));
    assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 2);
    let _provisioner = start_substrate(fixture.client.clone(), TunnelMode::Kubectl)
        .await
        .expect("kubectl requires only serving trust");
    assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn startup_does_not_fall_back_to_beta_after_stable_discovery_is_refused() {
    let fixture = KubeFixture::with_discovery(
        CertificateDiscovery {
            trust_version: Some("v1beta1"),
            request_version: Some("v1beta1"),
            refuse_stable: true,
        },
        0,
    )
    .await;
    let error = start_substrate(fixture.client.clone(), TunnelMode::InProcess)
        .await
        .expect_err("forbidden is not missing");
    assert!(error.to_string().contains("certificate discovery"));
    assert!(!format!("{error:?} {error}").contains(CERT_CANARY));
    assert_eq!(fixture.state.discoveries.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
}

fn start_substrate(
    client: kube::Client,
    mode: TunnelMode,
) -> impl Future<Output = Result<SubstrateProvisioner, ProvisionError>> {
    let mut settings = Settings::parse("kubeconfig = '/operator/config'\ntemplate = 'worker'\ngit_credential_uri = 'ate-secret://kubernetes/ganja-cloud/git/token'\n").expect("startup settings");
    settings.tunnel = mode;
    if mode == TunnelMode::Kubectl {
        settings.kubectl = Some("/operator/kubectl".into());
    }
    SubstrateProvisioner::with_kubernetes_client(
        settings,
        "ganja".to_owned(),
        "stub-worker-password".into(),
        client,
    )
}

fn pause_request(slot: &Mutex<Option<Pause>>) -> (Pause, watch::Sender<bool>) {
    let (pause, release) = Pause::new();
    let mut slot = slot.lock().expect("request pause lock");
    assert!(slot.is_none(), "request already paused");
    *slot = Some(pause.clone());
    (pause, release)
}

async fn await_startup_requests(
    mut startup: Pin<&mut impl Future<Output = Result<SubstrateProvisioner, ProvisionError>>>,
    bearer: &Pause,
    discovery: &Pause,
) {
    tokio::select! {
        result = &mut startup => panic!("startup returned before the requests were released: {result:?}"),
        () = async {
            tokio::join!(bearer.entered("startup bearer"), discovery.entered("startup serving trust discovery"));
        } => {}
    }
}

#[tokio::test]
async fn startup_enters_both_requests_before_either_completes_in_both_tunnel_modes() {
    for mode in [TunnelMode::InProcess, TunnelMode::Kubectl] {
        let fixture = KubeFixture::start("v1", 0).await;
        let (bearer, release_bearer) = pause_request(&fixture.state.bearer_pause);
        let (discovery, release_discovery) = pause_request(&fixture.state.discovery_pause);
        let mut startup = Box::pin(start_substrate(fixture.client.clone(), mode));
        await_startup_requests(startup.as_mut(), &bearer, &discovery).await;
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
        release_bearer.send(true).expect("release entered bearer request");
        assert!(futures::poll!(&mut startup).is_pending(), "startup must wait for trust");
        assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
        release_discovery.send(true).expect("release entered serving trust discovery");
        watchdog("startup finished", startup).await.expect("start configured tunnel");
        assert_eq!(
            fixture.state.requests.load(Ordering::SeqCst),
            usize::from(mode == TunnelMode::InProcess)
        );
    }
}

#[tokio::test]
async fn a_failed_bearer_drops_held_discovery_without_creating_a_certificate_request() {
    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.token_mode.store(1, Ordering::SeqCst);
    let (bearer, release_bearer) = pause_request(&fixture.state.bearer_pause);
    let (discovery, release_discovery) = pause_request(&fixture.state.discovery_pause);
    let mut startup = Box::pin(start_substrate(fixture.in_process_client(), TunnelMode::InProcess));
    await_startup_requests(startup.as_mut(), &bearer, &discovery).await;
    drop(discovery);
    release_bearer.send(true).expect("release entered bearer request");
    let error = watchdog("bearer error while discovery is held", startup)
        .await
        .expect_err("bearer refused");
    assert!(error.to_string().contains("ateapi identity"));
    assert!(!format!("{error:?} {error}").contains(TOKEN_CANARY));
    assert_eq!(release_discovery.receiver_count(), 0, "held discovery must be dropped");
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_trust_failure_is_held_until_the_bearer_succeeds() {
    let fixture = KubeFixture::with_discovery(
        CertificateDiscovery {
            trust_version: Some("v1beta1"),
            request_version: Some("v1beta1"),
            refuse_stable: true,
        },
        0,
    )
    .await;
    let (bearer, release_bearer) = pause_request(&fixture.state.bearer_pause);
    let (discovery, release_discovery) = pause_request(&fixture.state.discovery_pause);
    let mut startup = Box::pin(start_substrate(fixture.in_process_client(), TunnelMode::InProcess));
    await_startup_requests(startup.as_mut(), &bearer, &discovery).await;
    drop(discovery);
    release_discovery.send(true).expect("release entered serving trust discovery");
    // The in-process response becomes ready in this poll, with the bearer still held.
    assert!(futures::poll!(&mut startup).is_pending(), "trust failure must wait for the bearer");
    assert_eq!(release_discovery.receiver_count(), 0, "discovery produced its refusal");
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
    release_bearer.send(true).expect("release entered bearer request");
    let error = watchdog("held trust failure", startup).await.expect_err("discovery refused");
    assert!(error.to_string().contains("certificate discovery"));
    assert!(!format!("{error:?} {error}").contains(CERT_CANARY));
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn cancelling_before_create_drops_issuance_discovery_without_scheduling_cleanup() {
    // Trust uses v1, so only issuance can enter the held beta discovery.
    let fixture = KubeFixture::with_discovery(
        CertificateDiscovery {
            trust_version: Some("v1"),
            request_version: Some("v1beta1"),
            refuse_stable: false,
        },
        0,
    )
    .await;
    let (discovery, release_discovery) = pause_request(&fixture.state.beta_discovery_pause);
    let mut startup = Box::pin(start_substrate(fixture.in_process_client(), TunnelMode::InProcess));
    tokio::select! {
        result = &mut startup => panic!("startup returned before issuance discovery: {result:?}"),
        () = discovery.entered("issuance discovery held") => {}
    }
    drop(discovery);

    // Spawn registers a task immediately even though it cannot run on this thread yet.
    let metrics = tokio::runtime::Handle::current().metrics();
    let tasks = metrics.num_alive_tasks();
    drop(startup);
    assert_eq!(metrics.num_alive_tasks(), tasks, "cancellation spawned a task before create");
    assert_eq!(release_discovery.receiver_count(), 0, "issuance discovery was dropped");
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.state.deletes.load(Ordering::SeqCst), 0);
    assert!(fixture.state.certificate_events.borrow().is_empty());
}

#[tokio::test]
async fn cancelling_with_a_create_reply_held_still_deletes_the_request() {
    let fixture = KubeFixture::start("v1", 0).await;
    let (create, release_create) = pause_request(&fixture.state.create_pause);
    let mut startup = Box::pin(start_substrate(fixture.in_process_client(), TunnelMode::InProcess));
    tokio::select! {
        result = &mut startup => panic!("startup returned before the create reply: {result:?}"),
        () = create.entered("create reply held") => {}
    }
    let name = {
        let events = fixture.state.certificate_events.borrow();
        let [CertificateEvent::Created(name)] = events.as_slice() else {
            panic!("expected exactly one created request");
        };
        name.clone()
    };
    assert!(fixture.state.status_reads.lock().expect("status reads lock").is_empty());
    drop(create);
    drop(startup);
    assert_eq!(release_create.receiver_count(), 0, "create reply was never delivered");
    fixture
        .wait_for_certificate_event(|event| *event == CertificateEvent::Removed(name.clone(), true))
        .await;
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 1);
    assert!(fixture.state.objects.lock().expect("objects lock").is_empty());
}

#[tokio::test(start_paused = true)]
async fn pending_certificate_issuance_backs_off_and_then_polls_at_the_cap() {
    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.pending_reads.store(5, Ordering::SeqCst);
    let start = tokio::time::Instant::now();
    let _provisioner = start_substrate(fixture.in_process_client(), TunnelMode::InProcess)
        .await
        .expect("signer issues after five pending reads");
    let reads = fixture.state.status_reads.lock().expect("status reads lock");
    assert_eq!(reads.first(), Some(&start), "the first status read is immediate");
    assert_eq!(
        reads.windows(2).map(|pair| pair[1] - pair[0]).collect::<Vec<_>>(),
        [100, 200, 400, 500, 500].map(Duration::from_millis),
    );
    assert_eq!(reads.last().copied(), Some(tokio::time::Instant::now()), "no wait after issuance");
}

#[tokio::test(start_paused = true)]
async fn a_terminal_certificate_status_on_the_first_read_never_waits() {
    for mode in [0, 1] {
        let fixture = KubeFixture::start("v1", mode).await;
        let start = tokio::time::Instant::now();
        let result = start_substrate(fixture.in_process_client(), TunnelMode::InProcess).await;
        if mode == 0 {
            result.expect("signer issues immediately");
        } else {
            let error = result.expect_err("signer denies immediately");
            assert!(error.to_string().contains("router certificate"));
        }
        let reads = fixture.state.status_reads.lock().expect("status reads lock");
        assert_eq!(reads.as_slice(), &[start]);
        assert_eq!(tokio::time::Instant::now(), start);
    }
}

#[tokio::test(start_paused = true)]
async fn an_outer_startup_deadline_stops_pending_issuance_and_cleans_up() {
    let fixture = KubeFixture::start("v1", 3).await;
    let start = tokio::time::Instant::now();
    let budget = Duration::from_millis(250);
    tokio::time::timeout(
        budget,
        start_substrate(fixture.in_process_client(), TunnelMode::InProcess),
    )
    .await
    .expect_err("outer deadline must expire before certificate issuance does");
    assert_eq!(tokio::time::Instant::now(), start + budget);
    assert_eq!(
        fixture.state.status_reads.lock().expect("status reads lock").as_slice(),
        &[start, start + Duration::from_millis(100)],
    );
    fixture
        .wait_for_certificate_event(|event| matches!(event, CertificateEvent::Removed(_, true)))
        .await;
    assert_eq!(fixture.state.requests.load(Ordering::SeqCst), 1);
    assert!(fixture.state.objects.lock().expect("objects lock").is_empty());
}

async fn actor_tunnel() -> (KubeFixture, KubeTunnel) {
    let fixture = KubeFixture::start("v1", 0).await;
    fixture.state.router_enabled.store(true, Ordering::SeqCst);
    let tunnel = KubeTunnel::connect(fixture.client.clone()).await.expect("create actor tunnel");
    (fixture, tunnel)
}

fn worker_ref() -> ObjectRef {
    ObjectRef { atespace: "ganja".to_owned(), name: "worker".to_owned() }
}

async fn exchange_actor(tunnel: &KubeTunnel) {
    let mut stream = tunnel.actor(&worker_ref()).await.expect("mTLS CONNECT through Kubernetes");
    let mut prefix = [0; 8];
    stream.read_exact(&mut prefix).await.expect("read buffered CONNECT bytes");
    assert_eq!(&prefix, b"buffered");
    stream.write_all(b"inner").await.expect("send inner HTTP bytes");
    let mut response = [0; 5];
    stream.read_exact(&mut response).await.expect("read inner response");
    assert_eq!(&response, b"reply");
}

impl KubeFixture {
    fn assert_routing_counts(
        &self,
        lookups_and_dials: (usize, usize, usize),
        writes: (usize, usize),
    ) {
        assert_eq!(
            (
                self.state.service_lookups.load(Ordering::SeqCst),
                self.state.pod_lookups.load(Ordering::SeqCst),
                self.state.port_forwards.load(Ordering::SeqCst),
            ),
            lookups_and_dials,
            "service GETs, pod LISTs, port-forward attempts",
        );
        assert_eq!(
            (
                self.state.connect_headers.lock().expect("CONNECT headers lock").len(),
                self.state.inner_requests.load(Ordering::SeqCst),
            ),
            writes,
            "CONNECT lines, inner requests",
        );
    }
}

async fn watchdog<T>(barrier: &str, future: impl Future<Output = T>) -> T {
    let (stop, timer) = std::sync::mpsc::channel::<()>();
    let expired = tokio::task::spawn_blocking(move || timer.recv_timeout(Duration::from_secs(10)));
    tokio::select! {
        result = future => {
            drop(stop);
            result
        }
        _ = expired => panic!("fixture watchdog: {barrier}"),
    }
}

// Loopback I/O waits must not advance Tokio's clock to unrelated timers.
async fn inhibit_clock_auto_advance() -> oneshot::Sender<()> {
    let (started, ready) = oneshot::channel();
    let (keep_running, stop) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = started.send(());
        let _ = stop.blocking_recv();
    });
    ready.await.expect("clock blocker started");
    keep_running
}

#[tokio::test(start_paused = true)]
async fn an_actor_cache_hit_skips_both_lookups_and_preserves_connect_bytes() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((1, 1, 1), (1, 1));
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((1, 1, 2), (2, 2));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-1"],
    );
}

#[tokio::test(start_paused = true)]
async fn actor_route_expires_after_three_seconds_even_with_sustained_hits() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    let (lookup, release_lookup) = fixture.pause_next_router_lookup(false);
    let (connect, release_connect) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior { connect_pause: Some(connect.clone()), ..Default::default() },
    );
    let coordinator = async {
        lookup.entered("expiry test holds Service GET").await;
        tokio::time::advance(Duration::from_secs(2)).await;
        release_lookup.send_replace(true);
        connect.entered("expiry test holds first CONNECT response").await;
        tokio::time::advance(Duration::from_secs(1)).await;
        release_connect.send_replace(true);
    };
    watchdog("first exchange completes after the lookup and CONNECT barriers", async {
        tokio::join!(exchange_actor(&tunnel), coordinator);
    })
    .await;
    fixture.set_router_behavior("router-1", RouterBehavior::default());
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((1, 1, 2), (2, 2));
    tokio::time::advance(Duration::from_secs(1)).await;
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((1, 1, 3), (3, 3));
    tokio::time::advance(Duration::from_secs(1)).await;
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 4), (4, 4));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-1", "router-1", "router-2"],
    );
}

#[tokio::test(start_paused = true)]
async fn concurrent_misses_share_resolution_but_only_the_waiter_retries() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    let (lookup, release_lookup) = fixture.pause_next_router_lookup(false);
    let (upgrade, release_upgrade) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior { gone: true, upgrade_pause: Some(upgrade.clone()), ..Default::default() },
    );
    let actor = worker_ref();
    let resolver = tunnel.actor(&actor);
    let second = async {
        lookup.entered("cold resolver reaches Service GET").await;
        let mut waiter = Box::pin(exchange_actor(&tunnel));
        assert!(futures::poll!(&mut waiter).is_pending(), "queue behind the active resolution");
        fixture.assert_routing_counts((1, 0, 0), (0, 0));
        release_lookup.send_replace(true);
        waiter.await;
    };
    let coordinator = async {
        upgrade.entered("first cold upgrade reaches the barrier").await;
        upgrade.entered("second cold upgrade reaches the barrier before the first finishes").await;
        fixture.assert_routing_counts((1, 1, 2), (0, 0));
        release_upgrade.send_replace(true);
    };
    let (first, (), ()) =
        watchdog("cold resolver and waiter finish after the upgrade barrier", async {
            tokio::join!(resolver, second, coordinator)
        })
        .await;
    assert!(first.is_err(), "the resolving caller cannot retry");
    fixture.assert_routing_counts((2, 2, 3), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_waiting_actor_call_resolves_for_itself_after_a_failed_lookup() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    let (lookup, release) = fixture.pause_next_router_lookup(true);
    let actor = worker_ref();
    let second = async {
        lookup.entered("Service GET enters the fixture").await;
        let mut waiter = Box::pin(exchange_actor(&tunnel));
        assert!(futures::poll!(&mut waiter).is_pending(), "wait for the active resolution");
        release.send_replace(true);
        waiter.await;
    };
    let (first, ()) = watchdog("queued caller finishes after the failed lookup", async {
        tokio::join!(tunnel.actor(&actor), second)
    })
    .await;
    assert!(first.is_err(), "the failed lookup belongs only to the resolving caller");
    fixture.assert_routing_counts((2, 1, 1), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn dropping_the_resolver_allows_an_actor_waiter_to_resolve() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    let (lookup, release) = fixture.pause_next_router_lookup(false);
    let mut resolver = Box::pin(exchange_actor(&tunnel));
    tokio::select! {
        () = lookup.entered("Service GET enters the fixture") => {},
        () = &mut resolver => panic!("the resolver finished before the blocked lookup"),
    }
    let mut waiter = Box::pin(exchange_actor(&tunnel));
    assert!(futures::poll!(&mut waiter).is_pending(), "wait for the active resolution");
    drop(resolver);
    watchdog("queued actor proceeds after the resolver is dropped", waiter).await;
    release.send_replace(true);
    fixture.assert_routing_counts((2, 1, 1), (1, 1));
}

const CONNECT_REFUSED: &[u8] = b"HTTP/1.1 403 Forbidden\r\n\r\n";
const INGRESS_INNER_REQUEST: &[u8] =
    b"POST /session HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\nturn";
const INGRESS_REPLY: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

#[tokio::test(start_paused = true)]
async fn a_cached_pod_that_is_gone_is_replaced_before_connect() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    fixture.set_router_behavior("router-1", RouterBehavior { gone: true, ..Default::default() });
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (2, 2));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-1", "router-2"],
    );
}

#[tokio::test(start_paused = true)]
async fn a_cached_route_with_failed_tls_is_replaced_before_connect() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    fixture
        .set_router_behavior("router-1", RouterBehavior { fail_tls: true, ..Default::default() });
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (2, 2));
}

#[tokio::test(start_paused = true)]
async fn actor_route_decision_events_carry_only_the_service_name() {
    use tracing::field::{Field, Visit};
    use tracing::instrument::WithSubscriber as _;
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
    struct Capture(Arc<Mutex<Vec<Fields>>>);

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let metadata = event.metadata();
            if metadata.target() == "ganja_teammate_cloud::provisioner::substrate::kube"
                && *metadata.level() == Level::DEBUG
            {
                let mut fields = Fields::default();
                event.record(&mut fields);
                self.0.lock().expect("route decision capture").push(fields);
            }
        }
    }

    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    let capture = Capture::default();
    async {
        exchange_actor(&tunnel).await;
        exchange_actor(&tunnel).await;
        fixture
            .set_router_behavior("router-1", RouterBehavior { gone: true, ..Default::default() });
        exchange_actor(&tunnel).await;
    }
    .with_subscriber(tracing_subscriber::registry().with(capture.clone()))
    .await;
    fixture.assert_routing_counts((2, 2, 4), (3, 3));

    let events = capture.0.lock().expect("captured route decisions");
    let expected = [
        "actor route resolved",
        "actor route cached",
        "actor route cached",
        "actor route invalidated",
        "actor route resolved",
        "second actor route dial",
    ];
    assert_eq!(events.len(), expected.len());
    for (event, message) in events.iter().zip(expected) {
        assert_eq!(
            event.0,
            BTreeMap::from([
                ("message".to_owned(), message.to_owned()),
                ("service".to_owned(), "atenet-router".to_owned()),
            ]),
            "a route decision must carry no other fields",
        );
    }
}

async fn assert_connect_failure_invalidates_without_retry(reply: &'static [u8]) {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (captured, mut wire) = mpsc::unbounded_channel();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior {
            connect_reply: Some(reply),
            captured: Some(captured),
            ..Default::default()
        },
    );
    assert!(tunnel.actor(&worker_ref()).await.is_err(), "the CONNECT failure must surface");
    let trailing =
        watchdog("failed CONNECT stream drained", wire.recv()).await.expect("router wire capture");
    assert!(trailing.is_empty(), "the failed stream must carry only its CONNECT header");
    fixture.assert_routing_counts((1, 1, 2), (2, 1));
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (3, 2));
}

#[tokio::test(start_paused = true)]
async fn a_refused_connect_invalidates_the_route_without_retry() {
    assert_connect_failure_invalidates_without_retry(CONNECT_REFUSED).await;
}

#[tokio::test(start_paused = true)]
async fn a_truncated_connect_invalidates_the_route_without_retry() {
    assert_connect_failure_invalidates_without_retry(b"HTTP/1.1 200 Connection Established\r\n")
        .await;
}

#[tokio::test(start_paused = true)]
async fn a_newly_resolved_route_that_fails_is_invalidated_without_retry() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    fixture.set_router_behavior("router-1", RouterBehavior { gone: true, ..Default::default() });
    assert!(tunnel.actor(&worker_ref()).await.is_err(), "the first attempt used a fresh route");
    fixture.assert_routing_counts((1, 1, 1), (0, 0));
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 2), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn two_cached_transport_failures_do_not_send_connect_or_try_a_third_dial() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (upgrade, release) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior { gone: true, upgrade_pause: Some(upgrade.clone()), ..Default::default() },
    );
    let actor = worker_ref();
    let mut parked = Box::pin(tunnel.actor(&actor));
    tokio::select! {
        () = upgrade.entered("parked caller reaches its first cached upgrade") => {},
        _ = &mut parked => panic!("the first upgrade escaped the barrier"),
    }
    fixture.set_router_behavior("router-1", RouterBehavior { gone: true, ..Default::default() });
    watchdog("another caller replaces the parked route", exchange_actor(&tunnel)).await;
    fixture.assert_routing_counts((2, 2, 4), (2, 2));
    fixture.set_router_behavior("router-2", RouterBehavior { gone: true, ..Default::default() });
    release.send_replace(true);
    let result = watchdog("parked caller finishes its second cached dial", parked).await;
    assert!(result.is_err(), "two cached failures must not lead to a third dial");
    fixture.assert_routing_counts((2, 2, 5), (2, 2));
    watchdog("next caller resolves after the failed second dial", exchange_actor(&tunnel)).await;
    fixture.assert_routing_counts((3, 3, 6), (3, 3));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-1", "router-1", "router-2", "router-2", "router-3"],
    );
}

#[tokio::test(start_paused = true)]
async fn a_caller_deadline_invalidates_the_stalled_route_without_a_second_connect() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (connect, _release) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior {
            connect_pause: Some(connect.clone()),
            connect_reply: Some(CONNECT_REFUSED),
            ..Default::default()
        },
    );
    let actor = worker_ref();
    let mut attempt = Box::pin(tokio::time::timeout(Duration::from_secs(1), tunnel.actor(&actor)));
    tokio::select! {
        () = connect.entered("router receives the stalled CONNECT line") => {},
        _ = &mut attempt => panic!("the dial finished before receiving CONNECT"),
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(attempt.await.is_err(), "the caller's deadline expires before the route lifetime");
    fixture.assert_routing_counts((1, 1, 2), (2, 1));
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (3, 2));
}

#[tokio::test(start_paused = true)]
async fn a_late_failure_does_not_invalidate_a_newer_route() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (connect, release) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior {
            connect_pause: Some(connect.clone()),
            connect_reply: Some(CONNECT_REFUSED),
            ..Default::default()
        },
    );
    let actor = worker_ref();
    let mut old = Box::pin(tunnel.actor(&actor));
    tokio::select! {
        () = connect.entered("router receives the stalled CONNECT line") => {},
        _ = &mut old => panic!("the old dial finished before receiving CONNECT"),
    }
    tokio::time::advance(Duration::from_secs(3)).await;
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (3, 2));
    release.send_replace(true);
    assert!(old.await.is_err(), "the old route refused CONNECT");
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 4), (4, 3));
}

#[tokio::test(start_paused = true)]
async fn concurrent_failures_on_the_same_cached_route_share_one_replacement() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (upgrade, release) = Pause::new();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior { gone: true, upgrade_pause: Some(upgrade.clone()), ..Default::default() },
    );
    let coordinator = async {
        upgrade.entered("first cached upgrade enters the fixture").await;
        upgrade.entered("second cached upgrade enters the fixture").await;
        fixture.assert_routing_counts((1, 1, 3), (1, 1));
        release.send_replace(true);
    };
    watchdog("both cached callers finish after the shared upgrade barrier", async {
        tokio::join!(exchange_actor(&tunnel), exchange_actor(&tunnel), coordinator);
    })
    .await;
    fixture.assert_routing_counts((2, 2, 5), (3, 3));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-1", "router-1", "router-2", "router-2"],
    );
}

#[tokio::test(start_paused = true)]
async fn a_stale_target_port_is_replaced_with_the_resolved_service_target() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    fixture.state.actor_listen_port.store(8445, Ordering::SeqCst);
    fixture.state.actor_target_port.store(8445, Ordering::SeqCst);
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((2, 2, 3), (2, 2));
}

async fn start_control_listener(
    fixture: &KubeFixture,
    disconnect: CancellationToken,
    pending_rpc: Arc<Semaphore>,
) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind control fixture");
    *fixture.state.control_target.lock().expect("control target lock") =
        Some((listener.local_addr().expect("control fixture address"), disconnect));
    let key = KeyPair::generate().expect("control serving key");
    let certificate = CertificateParams::new(vec!["api.ate-system.svc".to_owned()])
        .expect("control SAN")
        .signed_by(&key, &fixture.state.issuer)
        .expect("control certificate");
    let identity = tonic::transport::Identity::from_pem(certificate.pem(), key.serialize_pem());
    let incoming = futures::stream::unfold(listener, |listener| async {
        let connection = listener.accept().await.map(|(stream, _)| stream);
        Some((connection, listener))
    });
    let (shutdown, wait) = oneshot::channel();
    let task = tokio::spawn(async move {
        let service = axum::Router::new().fallback(move |uri: Uri| {
            let pending_rpc = Arc::clone(&pending_rpc);
            async move {
                if uri.path().ends_with("/GetActorTemplate") {
                    pending_rpc.add_permits(1);
                    std::future::pending::<()>().await;
                }
                [("content-type", "application/grpc"), ("grpc-status", "12")]
            }
        });
        tonic::transport::Server::builder()
            .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
            .expect("control serving TLS")
            .serve_with_incoming_shutdown(service, incoming, async {
                let _ = wait.await;
            })
            .await
            .expect("serve control fixture");
    });
    (shutdown, task)
}

#[tokio::test(start_paused = true)]
async fn control_resolves_on_each_physical_connection_without_using_the_actor_cache() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let channel = tunnel.control().await.expect("control channel");
    let mut control = control_client::ControlClient::new(channel);
    for connection in 1..=2 {
        let disconnect = CancellationToken::new();
        let pending_rpc = Arc::new(Semaphore::new(0));
        let (shutdown, server) =
            start_control_listener(&fixture, disconnect.clone(), Arc::clone(&pending_rpc)).await;
        let status = watchdog(
            "control listener answers the probe",
            control.get_actor(GetActorRequest::default()),
        )
        .await
        .expect_err("fixture status");
        assert_eq!(status.code(), tonic::Code::Unimplemented, "response from control listener");
        if connection == 1 {
            let probe = control.get_actor_template(GetActorTemplateRequest::default());
            let sever = async {
                watchdog("second RPC reaches the first control connection", pending_rpc.acquire())
                    .await
                    .expect("fixture semaphore remains open")
                    .forget();
                disconnect.cancel();
            };
            let (error, ()) =
                watchdog("client observes its in-flight control RPC disconnect", async {
                    tokio::join!(probe, sever)
                })
                .await;
            let error = error.expect_err("the in-flight RPC lost its physical connection");
            assert_ne!(error.code(), tonic::Code::Unimplemented, "the held RPC never got a reply");
        }
        fixture.assert_routing_counts((connection + 1, connection + 1, connection + 1), (1, 1));
        shutdown.send(()).expect("signal control listener to stop");
        watchdog("control listener shuts down", server).await.expect("control server exits");
    }
    exchange_actor(&tunnel).await;
    fixture.assert_routing_counts((3, 3, 4), (2, 2));
    assert_eq!(
        *fixture.state.forwarded_pods.lock().expect("forwarded pods lock"),
        ["router-1", "router-2", "router-3", "router-1"],
    );
}

async fn exchange_through_ingress(tunnel: KubeTunnel, body: &str) -> Vec<u8> {
    let proxy = ActorProxy::bind("ganja", Arc::new(tunnel)).await.expect("bind real ingress");
    proxy.admit(&worker_ref()).expect("admit test actor");
    let token = proxy.token_header();
    let token = token.to_str().expect("ASCII proxy token");
    let url = proxy.base_url();
    let address = url.strip_prefix("http://").expect("loopback ingress URL");
    let mut client = TcpStream::connect(address).await.expect("connect to ingress");
    client.write_all(format!(
        "POST /session HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nate-target-actor: ganja/worker\r\nx-ganja-proxy-token: {token}\r\n\r\n{body}", body.len()
    ).as_bytes()).await.expect("send one complete ingress request");
    client.shutdown().await.expect("finish sending the local request");
    let mut response = Vec::new();
    watchdog("ingress returns its final response", client.read_to_end(&mut response))
        .await
        .expect("read ingress response");
    response
}

#[tokio::test(start_paused = true)]
async fn a_cached_connect_refusal_returns_the_unchanged_bare_502_through_ingress() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (captured, mut wire) = mpsc::unbounded_channel();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior {
            connect_reply: Some(CONNECT_REFUSED),
            captured: Some(captured),
            ..Default::default()
        },
    );
    let response = exchange_through_ingress(tunnel, "").await;
    assert_eq!(
        response,
        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let trailing =
        watchdog("refused ingress stream drained", wire.recv()).await.expect("router wire capture");
    assert!(trailing.is_empty(), "CONNECT refusal must not forward any inner bytes");
    fixture.assert_routing_counts((1, 1, 2), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn a_cached_ingress_dial_writes_only_one_complete_inner_request() {
    let _clock = inhibit_clock_auto_advance().await;
    let (fixture, tunnel) = actor_tunnel().await;
    exchange_actor(&tunnel).await;
    let (captured, mut wire) = mpsc::unbounded_channel();
    fixture.set_router_behavior(
        "router-1",
        RouterBehavior { ingress_exchange: true, captured: Some(captured), ..Default::default() },
    );
    assert_eq!(exchange_through_ingress(tunnel, "turn").await, INGRESS_REPLY);
    let request = watchdog("successful ingress stream drained", wire.recv())
        .await
        .expect("router wire capture");
    assert_eq!(
        request, INGRESS_INNER_REQUEST,
        "one complete inner request, with no trailing bytes"
    );
    fixture.assert_routing_counts((1, 1, 2), (2, 2));
}

#[derive(Debug, Default)]
struct RecordingTunnel {
    actors: Mutex<Vec<ObjectRef>>,
    release: Arc<tokio::sync::Notify>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for RecordingTunnel {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().expect("tasks lock").drain(..) {
            task.abort();
        }
    }
}

#[async_trait::async_trait]
impl Tunnel for RecordingTunnel {
    async fn control(&self) -> Result<tonic::transport::Channel, ProvisionError> {
        Ok(tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy())
    }

    async fn actor(&self, actor: &ObjectRef) -> Result<TunnelIo, ProvisionError> {
        self.actors.lock().expect("actors lock").push(actor.clone());
        let (client, mut server) = tokio::io::duplex(4096);
        let release = Arc::clone(&self.release);
        let task = tokio::spawn(async move {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(server.read_u8().await.expect("read inner request"));
            }
            let request = String::from_utf8(request).expect("HTTP fixture headers");
            assert!(!request.to_ascii_lowercase().contains("x-ganja-proxy-token"));
            assert!(!request.contains("ate-target-actor"));
            assert!(request.contains("Authorization: Basic inner-canary"));
            if request.starts_with("GET /event") {
                server.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.expect("start event stream");
                release.notified().await;
            } else {
                server
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
                    .expect("answer POST");
            }
        });
        self.tasks.lock().expect("tasks lock").push(task);
        Ok(Box::new(client))
    }
}

#[tokio::test]
async fn a_long_lived_event_stream_does_not_block_a_separate_actor_post() {
    let tunnel = Arc::new(RecordingTunnel::default());
    let proxy = ActorProxy::bind("ganja", Arc::clone(&tunnel) as Arc<dyn Tunnel>)
        .await
        .expect("bind actor proxy");
    for name in ["first", "second"] {
        proxy
            .admit(&ObjectRef { atespace: "ganja".to_owned(), name: name.to_owned() })
            .expect("issued actor");
    }
    let token = proxy.token_header();
    let token = token.to_str().expect("ASCII token");
    let address = proxy.base_url().trim_start_matches("http://").to_owned();
    let mut stream = TcpStream::connect(&address).await.expect("connect event stream");
    stream.write_all(format!("GET /event HTTP/1.1\r\nHost: localhost\r\nate-target-actor: ganja/first\r\nx-ganja-proxy-token: {token}\r\nAuthorization: Basic inner-canary\r\n\r\n").as_bytes()).await.expect("request event stream");
    let mut first = [0; 128];
    let length = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut first))
        .await
        .expect("event stream is established")
        .expect("read event response");
    assert!(first[..length].starts_with(b"HTTP/1.1 200"));

    let mut post = TcpStream::connect(&address).await.expect("connect independent POST");
    post.write_all(format!("POST /session HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nate-target-actor: ganja/second\r\nx-ganja-proxy-token: {token}\r\nAuthorization: Basic inner-canary\r\n\r\n").as_bytes()).await.expect("request POST");
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), post.read_to_end(&mut response))
        .await
        .expect("POST is independent of event stream")
        .expect("read POST response");
    assert!(response.ends_with(b"ok"));
    assert_eq!(
        tunnel
            .actors
            .lock()
            .expect("actors lock")
            .iter()
            .map(|actor| actor.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    tunnel.release.notify_one();
}
