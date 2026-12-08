//! Substrate lifecycle operations and their read-after-write reconciliation.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::{HeaderMap, HeaderValue};
use secrecy::SecretString;
use tonic::transport::Channel;
use tonic::{Code, Status};

use super::ateapi_v1::control_client::ControlClient;
use super::ateapi_v1::{
    Actor, ActorState, ActorTemplate, Atespace, CreateActorEgressPolicyRequest, CreateActorRequest,
    CreateActorTemplateRequest, CredentialHeader, DeleteActorRequest, DeleteOptions,
    DurabilityMode, EgressPolicy, EgressRule, GetActorEgressPolicyRequest, GetActorRequest,
    GetActorTemplateRequest, GetAtespaceRequest, HttpRuleEffects, HttpsRule,
    ListActorTemplatesRequest, ListActorTemplatesResponse, ListOptions, ObjectRef,
    ResourceMetadata, ResumeActorRequest, RevertActorRequest, Selector, SuspendActorRequest,
    SuspendOptions, UpdateActorEgressPolicyRequest,
};
use super::identity::AteapiIdentity;
use super::kube::{CertificateDiscovery, KubeTunnel, client_from_config, control_channel};
use super::kubectl::KubectlTunnel;
use super::settings::{Settings, TunnelMode};
use super::tunnel::{ActorProxy, TOKEN_HEADER, Tunnel, failure, parse_actor};
use crate::provisioner::{
    Endpoint, ProvisionError, ProvisionErrorKind, Provisioner, Resumed, SuspendOutcome, Worker,
    WorkerHandle, WorkerSpec, WorkerState,
};

/// Provisioner for the released Agent Substrate control plane.
///
/// Router admission and control authorization are deliberately distinct members;
/// the worker endpoint contains neither kind of control-plane credential.
pub struct SubstrateProvisioner {
    settings: Settings,
    control: ControlClient<Channel>,
    identity: Arc<AteapiIdentity>,
    proxy: Arc<ActorProxy>,
    username: String,
    password: SecretString,
}

struct SpawnCleanup {
    control: ControlClient<Channel>,
    identity: Arc<AteapiIdentity>,
    proxy: Arc<ActorProxy>,
    actor: Option<ObjectRef>,
    uid: String,
    cause: &'static str,
    code: Option<Code>,
}

impl SpawnCleanup {
    fn disarm(&mut self) {
        self.actor = None;
    }

    async fn cleanup(mut self) -> Result<(), ProvisionError> {
        self.cause = "cleanup";
        match self.start() {
            Some(task) => task
                .await
                .map_err(|_| failure("spawn cleanup unconfirmed", ProvisionErrorKind::Ambiguous))?,
            None => Ok(()),
        }
    }

    fn start(&mut self) -> Option<tokio::task::JoinHandle<Result<(), ProvisionError>>> {
        let actor = self.actor.take()?;
        let control = self.control.clone();
        let identity = Arc::clone(&self.identity);
        let proxy = Arc::clone(&self.proxy);
        let uid = self.uid.clone();
        let cause = self.cause;
        let code = self.code;
        // Tokio owns the bounded cleanup because Drop cannot await; cancellation
        // must not discard either an in-flight creation or its later deletion.
        Some(tokio::spawn(async move {
            proxy.retire(&actor).await;
            let operation = async {
                if uid.is_empty() {
                    // A later object with the same name does not prove ownership.
                    return Err(failure(
                        "spawn cleanup unconfirmed",
                        ProvisionErrorKind::Ambiguous,
                    ));
                }
                delete_actor(control, &identity, &actor, &uid).await
            };
            let result =
                tokio::time::timeout(Duration::from_secs(30), operation).await.unwrap_or_else(
                    |_| Err(failure("spawn cleanup unconfirmed", ProvisionErrorKind::Ambiguous)),
                );
            if let Err(error) = &result {
                if let Some(code) = code {
                    tracing::warn!(atespace = %actor.atespace, actor = %actor.name, outcome = ?error.kind, cause, code = ?code, "spawn cleanup unconfirmed");
                } else {
                    tracing::warn!(atespace = %actor.atespace, actor = %actor.name, outcome = ?error.kind, cause, "spawn cleanup unconfirmed");
                }
            }
            result
        }))
    }
}

impl Drop for SpawnCleanup {
    fn drop(&mut self) {
        self.start();
    }
}

impl fmt::Debug for SubstrateProvisioner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SubstrateProvisioner(<redacted>)")
    }
}

impl SubstrateProvisioner {
    /// Loads operator settings and the template password, without creating an actor.
    ///
    /// # Errors
    /// Refuses invalid settings, missing `GANJA_CLOUD_PASSWORD`, or unavailable identities.
    pub async fn connect(config_home: &Path, username: &str) -> Result<Self, ProvisionError> {
        let settings = Settings::load(config_home)?;
        let kubeconfig = ::kube::config::Kubeconfig::read_from(&settings.kubeconfig)
            .map_err(|_| failure("kubeconfig", ProvisionErrorKind::Refused))?;
        let options = ::kube::config::KubeConfigOptions {
            context: settings.context.clone(),
            ..Default::default()
        };
        let config = ::kube::Config::from_custom_kubeconfig(kubeconfig, &options)
            .await
            .map_err(|_| failure("kubeconfig", ProvisionErrorKind::Refused))?;
        if config.accept_invalid_certs {
            return Err(failure("insecure-skip-tls-verify", ProvisionErrorKind::Refused));
        }
        if config.cluster_url.scheme_str() != Some("https") {
            return Err(failure("server", ProvisionErrorKind::Refused));
        }
        let password = std::env::var("GANJA_CLOUD_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty())
            .map(SecretString::from)
            .ok_or_else(|| failure("GANJA_CLOUD_PASSWORD", ProvisionErrorKind::Refused))?;
        let client = client_from_config(config)?;
        Self::with_kubernetes_client(settings, username.to_owned(), password, client).await
    }

    /// Starts the configured tunnel for a caller that already has a Kubernetes client.
    ///
    /// [`Self::connect`] delegates here after loading and validating settings, reading
    /// kubeconfig and selecting its context, disallowing `insecure-skip-tls-verify`,
    /// requiring an HTTPS server and nonempty `GANJA_CLOUD_PASSWORD`, and building the client.
    /// Callers supplying their own client must enforce those two kubeconfig TLS checks;
    /// this constructor does not repeat them.
    ///
    /// Before requesting the bearer or serving trust, this constructor validates the
    /// settings and checks the service names in in-process mode. Kubectl mode requires
    /// absolute paths to the kubectl executable and kubeconfig, and the `atenet-router`
    /// router service.
    ///
    /// # Errors
    /// Refuses invalid settings or endpoint credentials, unavailable identities, missing
    /// serving trust, or a failed local bind.
    pub async fn with_kubernetes_client(
        settings: Settings,
        username: String,
        password: SecretString,
        client: ::kube::Client,
    ) -> Result<Self, ProvisionError> {
        settings.validate()?;
        let executable = match settings.tunnel {
            TunnelMode::InProcess => {
                KubeTunnel::check_services(&settings.api_service, &settings.router_service)?;
                None
            }
            TunnelMode::Kubectl => {
                let executable = settings
                    .kubectl
                    .clone()
                    .ok_or_else(|| failure("kubectl", ProvisionErrorKind::Refused))?;
                KubectlTunnel::check_paths(&executable, &settings.kubeconfig)?;
                Some(executable)
            }
        };
        let discovery = CertificateDiscovery::new(&client);
        // Trust is read-only. Hold its result until the bearer succeeds, but drop it on bearer failure.
        let (identity, trust) = tokio::try_join!(
            biased;
            AteapiIdentity::new(client.clone()),
            async { Ok(discovery.serving_trust().await) },
        )?;
        let trust = trust?;
        let tunnel: Arc<dyn Tunnel> = if let Some(executable) = executable {
            let channel = control_channel(client, &trust, &settings.api_service).await?;
            Arc::new(KubectlTunnel::from_channel(
                channel,
                executable,
                settings.kubeconfig.clone(),
                settings.context.clone(),
            ))
        } else {
            Arc::new(
                KubeTunnel::from_trust(
                    &discovery,
                    &settings.api_service,
                    &settings.router_service,
                    trust,
                )
                .await?,
            )
        };
        Self::with_tunnel(settings, username, password, tunnel, identity).await
    }

    /// Assembles a provisioner over an explicit tunnel and scoped API identity.
    ///
    /// # Errors
    /// Refuses invalid settings or endpoint credentials, or a failed local bind.
    pub async fn with_tunnel(
        settings: Settings,
        username: String,
        password: SecretString,
        tunnel: Arc<dyn Tunnel>,
        identity: AteapiIdentity,
    ) -> Result<Self, ProvisionError> {
        use secrecy::ExposeSecret as _;
        settings.validate()?;
        if username.is_empty() || password.expose_secret().is_empty() {
            return Err(failure("worker credentials", ProvisionErrorKind::Refused));
        }
        let control = ControlClient::new(tunnel.control().await?);
        let proxy = Arc::new(ActorProxy::bind(&settings.atespace, tunnel).await?);
        Ok(Self { settings, control, identity: Arc::new(identity), proxy, username, password })
    }

    /// Reads the provisioner's atespace without requiring global-owner permission.
    ///
    /// # Errors
    /// Returns a sanitized control-plane status.
    pub async fn get_atespace(&self) -> Result<Atespace, ProvisionError> {
        let request = GetAtespaceRequest {
            atespace: Some(ObjectRef {
                atespace: String::new(),
                name: self.settings.atespace.clone(),
            }),
        };
        self.control
            .clone()
            .get_atespace(self.identity.authorize(request).await?)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| rpc_error("get atespace", &status, false))
    }

    /// Creates a template in the configured atespace; actor creation remains separate.
    ///
    /// # Errors
    /// Refuses a template for another atespace or an unconfirmed control mutation.
    pub async fn create_actor_template(
        &self,
        template: ActorTemplate,
    ) -> Result<ActorTemplate, ProvisionError> {
        if template
            .metadata
            .as_ref()
            .is_none_or(|metadata| metadata.atespace != self.settings.atespace)
        {
            return Err(failure("create template", ProvisionErrorKind::Refused));
        }
        self.control
            .clone()
            .create_actor_template(
                self.identity
                    .authorize(CreateActorTemplateRequest { actor_template: Some(template) })
                    .await?,
            )
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| rpc_error("create template", &status, true))
    }

    /// Reads the configured template and its golden-snapshot status.
    ///
    /// # Errors
    /// Returns a sanitized unavailable, refused or missing-template result.
    pub async fn get_actor_template(&self) -> Result<ActorTemplate, ProvisionError> {
        self.control
            .clone()
            .get_actor_template(
                self.identity
                    .authorize(GetActorTemplateRequest {
                        actor_template: Some(self.template_ref()),
                    })
                    .await?,
            )
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| rpc_error("get template", &status, false))
    }

    /// Lists one page of templates only in the configured atespace.
    ///
    /// # Errors
    /// Returns a sanitized control-plane status; the caller owns page traversal.
    pub async fn list_actor_templates(
        &self,
        page_token: String,
    ) -> Result<ListActorTemplatesResponse, ProvisionError> {
        let request = ListActorTemplatesRequest {
            atespace: self.settings.atespace.clone(),
            options: Some(ListOptions { page_size: 100, page_token }),
        };
        self.control
            .clone()
            .list_actor_templates(self.identity.authorize(request).await?)
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| rpc_error("list templates", &status, false))
    }

    /// Reverts an actor only when the owner explicitly requests recovery.
    ///
    /// # Errors
    /// Returns an unconfirmed mutation rather than retrying a revert.
    pub async fn revert(&self, worker: &Worker) -> Result<(), ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        let before = self.checked_actor(&actor, &uid).await?;
        let response = self
            .control
            .clone()
            .revert_actor(
                self.identity.authorize(RevertActorRequest { actor: Some(actor.clone()) }).await?,
            )
            .await
            // The wire carries no revert operation ID. An unchanged suspended
            // read cannot establish that a lost response applied this mutation.
            .map_err(|status| rpc_error("revert", &status, true))?
            .into_inner();
        if response.actor.is_some_and(|value| {
            actor_state(&value) == WorkerState::Suspended
                && value.status != before.status
                && value.metadata.as_ref().is_some_and(|metadata| {
                    metadata.uid == uid
                        && metadata.atespace == actor.atespace
                        && metadata.name == actor.name
                })
        }) {
            Ok(())
        } else {
            Err(failure("revert", ProvisionErrorKind::Ambiguous))
        }
    }

    /// Replaces a worker policy using the server's current UID and version guards.
    ///
    /// # Errors
    /// Refuses a missing worker or unconfirmed policy mutation, without retrying it.
    pub async fn update_egress_policy(
        &self,
        worker: &Worker,
        rules: Vec<EgressRule>,
    ) -> Result<(), ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        self.checked_actor(&actor, &uid).await?;
        let mut policy = self.read_policy(&actor).await?;
        policy.rules = rules;
        self.control
            .clone()
            .update_actor_egress_policy(
                self.identity
                    .authorize(UpdateActorEgressPolicyRequest {
                        actor: Some(actor),
                        egress_policy: Some(policy),
                    })
                    .await?,
            )
            .await
            .map(|_| ())
            .map_err(|status| rpc_error("update policy", &status, true))
    }

    fn template_ref(&self) -> ObjectRef {
        ObjectRef { atespace: self.settings.atespace.clone(), name: self.settings.template.clone() }
    }

    fn worker_ref(&self, worker: &Worker) -> Result<(ObjectRef, String), ProvisionError> {
        let (reference, uid) = worker
            .handle
            .as_str()
            .rsplit_once('/')
            .ok_or_else(|| failure("worker identity", ProvisionErrorKind::Refused))?;
        let actor = parse_actor(reference)?;
        if actor.atespace != self.settings.atespace || uid.is_empty() {
            return Err(failure("worker identity", ProvisionErrorKind::Refused));
        }
        Ok((actor, uid.to_owned()))
    }

    fn worker(&self, actor: &Actor) -> Result<Worker, ProvisionError> {
        let metadata = actor
            .metadata
            .as_ref()
            .filter(|metadata| !metadata.uid.is_empty())
            .ok_or_else(|| failure("created identity", ProvisionErrorKind::Ambiguous))?;
        parse_actor(&format!("{}/{}", metadata.atespace, metadata.name))?;
        let mut headers = HeaderMap::new();
        headers.insert(
            "ate-target-actor",
            HeaderValue::try_from(format!("{}/{}", metadata.atespace, metadata.name))
                .map_err(|_| failure("worker route", ProvisionErrorKind::Refused))?,
        );
        headers.insert(TOKEN_HEADER, self.proxy.token_header());
        Ok(Worker {
            handle: WorkerHandle::new(format!(
                "{}/{}/{}",
                metadata.atespace, metadata.name, metadata.uid
            )),
            endpoint: Endpoint {
                base_url: self.proxy.base_url(),
                headers,
                username: self.username.clone(),
                password: self.password.clone(),
            },
        })
    }

    async fn read_actor(&self, actor: &ObjectRef) -> Result<Actor, ProvisionError> {
        read_actor(self.control.clone(), &self.identity, actor).await
    }

    async fn checked_actor(&self, actor: &ObjectRef, uid: &str) -> Result<Actor, ProvisionError> {
        let value = self.read_actor(actor).await?;
        if value.metadata.as_ref().is_none_or(|metadata| metadata.uid != uid) {
            return Err(failure("state", ProvisionErrorKind::Gone));
        }
        Ok(value)
    }

    async fn read_policy(&self, actor: &ObjectRef) -> Result<EgressPolicy, ProvisionError> {
        self.control
            .clone()
            .get_actor_egress_policy(
                self.identity
                    .authorize(GetActorEgressPolicyRequest {
                        actor: Some(actor.clone()),
                        name: "default".to_owned(),
                    })
                    .await?,
            )
            .await
            .map(tonic::Response::into_inner)
            .map_err(|status| rpc_error("get policy", &status, false))
    }

    async fn delete_actor(&self, actor: &ObjectRef, uid: &str) -> Result<(), ProvisionError> {
        delete_actor(self.control.clone(), &self.identity, actor, uid).await
    }

    fn initial_policy(&self, git_host: &str) -> Result<EgressPolicy, ProvisionError> {
        let url = url::Url::parse(&format!("https://{git_host}"))
            .map_err(|_| failure("git host", ProvisionErrorKind::Refused))?;
        if url.host_str() != Some(git_host)
            || url.port().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(failure("git host", ProvisionErrorKind::Refused));
        }
        Ok(EgressPolicy {
            metadata: Some(ResourceMetadata {
                atespace: self.settings.atespace.clone(),
                name: "default".to_owned(),
                ..Default::default()
            }),
            rules: vec![EgressRule {
                https: Some(HttpsRule {
                    hostnames: vec![git_host.to_owned()],
                    effects: Some(HttpRuleEffects {
                        replace_headers: vec![CredentialHeader {
                            header: "Authorization".to_owned(),
                            prefix: self.settings.git_credential_prefix.clone(),
                            credential_uri: self.settings.git_credential_uri.clone(),
                            actor_jwt: None,
                        }],
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        })
    }
}

#[async_trait]
impl Provisioner for SubstrateProvisioner {
    async fn spawn(&self, spec: &WorkerSpec) -> Result<Worker, ProvisionError> {
        let policy = self.initial_policy(&spec.git_host)?;
        let template = self.get_actor_template().await?;
        let golden = template
            .status
            .and_then(|status| status.golden_snapshot_status)
            .filter(|status| status.error_message.is_empty())
            .and_then(|status| status.golden_tag)
            .ok_or_else(|| failure("template readiness", ProvisionErrorKind::Refused))?;
        parse_actor(&format!("{}/{}", golden.atespace, golden.name))?;
        let actor_ref = ObjectRef {
            atespace: self.settings.atespace.clone(),
            name: format!("ganja-{}", uuid::Uuid::now_v7()),
        };
        let actor = Actor {
            metadata: Some(ResourceMetadata {
                atespace: actor_ref.atespace.clone(),
                name: actor_ref.name.clone(),
                ..Default::default()
            }),
            actor_template: Some(self.template_ref()),
            source_tag: Some(golden),
            worker_selector: (!self.settings.worker_selector.is_empty()).then(|| Selector {
                match_labels: self.settings.worker_selector.clone().into_iter().collect(),
            }),
            ..Default::default()
        };
        let creation_control = self.control.clone();
        let creation_identity = Arc::clone(&self.identity);
        let creation_ref = actor_ref.clone();
        let creation_proxy = Arc::clone(&self.proxy);
        // The task's result owns the armed guard. If the caller disappears before
        // receiving it, Tokio drops that result and the guard schedules cleanup.
        let (created, mut cleanup) = tokio::spawn(async move {
            create_actor(creation_control, creation_identity, actor, creation_ref, creation_proxy)
                .await
        })
        .await
        .map_err(|_| failure("create", ProvisionErrorKind::Ambiguous))??;
        let worker = match self.worker(&created) {
            Ok(worker) => worker,
            Err(error) => {
                cleanup.cleanup().await.map_err(|_| {
                    failure("spawn cleanup unconfirmed", ProvisionErrorKind::Ambiguous)
                })?;
                return Err(error);
            }
        };
        if actor_state(&created) != WorkerState::Suspended {
            cleanup.cleanup().await?;
            return Err(failure("created state", ProvisionErrorKind::Ambiguous));
        }
        let request = match self
            .identity
            .authorize(CreateActorEgressPolicyRequest {
                actor: Some(actor_ref.clone()),
                egress_policy: Some(policy.clone()),
            })
            .await
        {
            Ok(request) => request,
            Err(error) => {
                cleanup.cleanup().await.map_err(|_| {
                    failure("spawn cleanup unconfirmed", ProvisionErrorKind::Ambiguous)
                })?;
                return Err(error);
            }
        };
        let result = self.control.clone().create_actor_egress_policy(request).await;
        if let Err(status) = result {
            if self.read_policy(&actor_ref).await.is_ok_and(|value| value.rules == policy.rules) {
                self.proxy.admit(&actor_ref)?;
                cleanup.disarm();
                return Ok(worker);
            }
            cleanup
                .cleanup()
                .await
                .map_err(|_| failure("spawn cleanup unconfirmed", ProvisionErrorKind::Ambiguous))?;
            return Err(rpc_error("create policy", &status, true));
        }
        self.proxy.admit(&actor_ref)?;
        cleanup.disarm();
        Ok(worker)
    }

    async fn resume(&self, worker: &Worker) -> Result<Resumed, ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        let before = actor_state(&self.checked_actor(&actor, &uid).await?);
        if before == WorkerState::Crashed {
            return Err(failure("resume", ProvisionErrorKind::Crashed));
        }
        let result = self
            .control
            .clone()
            .resume_actor(
                self.identity.authorize(ResumeActorRequest { actor: Some(actor.clone()) }).await?,
            )
            .await;
        match result {
            Ok(response) => {
                let response = response.into_inner();
                if response.actor.as_ref().is_some_and(|value| {
                    actor_state(value) == WorkerState::Running
                        && value.metadata.as_ref().is_some_and(|metadata| metadata.uid == uid)
                }) || self
                    .checked_actor(&actor, &uid)
                    .await
                    .is_ok_and(|value| actor_state(&value) == WorkerState::Running)
                {
                    Ok(Resumed { was_suspended: response.resumed })
                } else {
                    Err(failure("resume", ProvisionErrorKind::Ambiguous))
                }
            }
            Err(status) => {
                if rpc_error("resume", &status, true).kind == ProvisionErrorKind::Ambiguous
                    && matches!(before, WorkerState::Suspended | WorkerState::Running)
                    && self
                        .checked_actor(&actor, &uid)
                        .await
                        .is_ok_and(|value| actor_state(&value) == WorkerState::Running)
                {
                    Ok(Resumed { was_suspended: before == WorkerState::Suspended })
                } else {
                    Err(rpc_error("resume", &status, true))
                }
            }
        }
    }

    async fn suspend(&self, worker: &Worker) -> Result<SuspendOutcome, ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        match actor_state(&self.checked_actor(&actor, &uid).await?) {
            WorkerState::Suspended => return Ok(SuspendOutcome::AlreadySuspended),
            WorkerState::Crashed => return Err(failure("suspend", ProvisionErrorKind::Crashed)),
            _ => {}
        }
        let request = SuspendActorRequest {
            actor: Some(actor.clone()),
            options: Some(SuspendOptions { mode: DurabilityMode::Asynchronous.into() }),
        };
        let result =
            self.control.clone().suspend_actor(self.identity.authorize(request).await?).await;
        if self
            .checked_actor(&actor, &uid)
            .await
            .is_ok_and(|value| actor_state(&value) == WorkerState::Suspended)
        {
            return Ok(SuspendOutcome::Suspended);
        }
        Err(result.err().map_or_else(
            || failure("suspend", ProvisionErrorKind::Ambiguous),
            |status| rpc_error("suspend", &status, true),
        ))
    }

    async fn state(&self, worker: &Worker) -> Result<WorkerState, ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        let observed = match self.read_actor(&actor).await {
            Ok(value) => value,
            Err(error) if error.kind == ProvisionErrorKind::Gone => return Ok(WorkerState::Gone),
            Err(error) => return Err(error),
        };
        let identity = observed
            .metadata
            .as_ref()
            .filter(|metadata| !metadata.uid.is_empty())
            .ok_or_else(|| failure("state", ProvisionErrorKind::Ambiguous))?;
        Ok(if identity.uid == uid { actor_state(&observed) } else { WorkerState::Gone })
    }

    async fn kill(&self, worker: &Worker) -> Result<(), ProvisionError> {
        let (actor, uid) = self.worker_ref(worker)?;
        self.proxy.retire(&actor).await;
        self.delete_actor(&actor, &uid).await
    }

    fn describe(&self, worker: &Worker) -> String {
        self.worker_ref(worker).map_or_else(
            |_| "Substrate Actor (<invalid identity>)".to_owned(),
            |(actor, _)| format!("Substrate Actor {}/{}", actor.atespace, actor.name),
        )
    }
}

async fn create_actor(
    mut control: ControlClient<Channel>,
    identity: Arc<AteapiIdentity>,
    actor: Actor,
    actor_ref: ObjectRef,
    proxy: Arc<ActorProxy>,
) -> Result<(Actor, SpawnCleanup), ProvisionError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let request = tokio::time::timeout_at(
        deadline,
        identity.authorize(CreateActorRequest { actor: Some(actor) }),
    )
    .await
    .map_err(|_| failure("create authorization", ProvisionErrorKind::Transient))??;
    let mut cleanup = SpawnCleanup {
        control: control.clone(),
        identity: Arc::clone(&identity),
        proxy,
        actor: Some(actor_ref.clone()),
        uid: String::new(),
        cause: "cancelled",
        code: None,
    };
    let response = match tokio::time::timeout_at(deadline, control.create_actor(request)).await {
        Ok(response) => response,
        Err(_) => {
            cleanup.cause = "deadline";
            return Err(failure("create", ProvisionErrorKind::Ambiguous));
        }
    };
    let created = match response {
        Ok(response) => response.into_inner(),
        Err(status) => {
            // PermissionDenied/Unauthenticated reject access, InvalidArgument
            // rejects input, and Unimplemented has no handler. Only these
            // prove no creation; AlreadyExists can follow duplicate delivery.
            if matches!(
                status.code(),
                Code::PermissionDenied
                    | Code::Unauthenticated
                    | Code::InvalidArgument
                    | Code::Unimplemented
            ) {
                cleanup.disarm();
                return Err(rpc_error("create", &status, true));
            }
            cleanup.code = Some(status.code());
            cleanup.cause = match status.code() {
                Code::Unavailable | Code::Unknown | Code::Cancelled | Code::DeadlineExceeded => {
                    "transport"
                }
                _ => "rpc",
            };
            return Err(failure("create", ProvisionErrorKind::Ambiguous));
        }
    };
    let expected_identity = |value: &Actor| {
        value.metadata.as_ref().is_some_and(|metadata| {
            metadata.atespace == actor_ref.atespace
                && metadata.name == actor_ref.name
                && !metadata.uid.is_empty()
        })
    };
    // The wire has no create-operation identifier for a later ownership read.
    if !expected_identity(&created) {
        cleanup.cause = "malformed_reply";
        return Err(failure("created identity", ProvisionErrorKind::Ambiguous));
    }
    cleanup.uid =
        created.metadata.as_ref().map(|metadata| metadata.uid.clone()).unwrap_or_default();
    Ok((created, cleanup))
}

async fn read_actor(
    mut control: ControlClient<Channel>,
    identity: &AteapiIdentity,
    actor: &ObjectRef,
) -> Result<Actor, ProvisionError> {
    control
        .get_actor(identity.authorize(GetActorRequest { actor: Some(actor.clone()) }).await?)
        .await
        .map(tonic::Response::into_inner)
        .map_err(|status| rpc_error("state", &status, false))
}

async fn delete_actor(
    mut control: ControlClient<Channel>,
    identity: &AteapiIdentity,
    actor: &ObjectRef,
    uid: &str,
) -> Result<(), ProvisionError> {
    let request = DeleteActorRequest {
        actor: Some(actor.clone()),
        options: Some(DeleteOptions { uid: uid.to_owned(), version: 0 }),
    };
    let response = control.delete_actor(identity.authorize(request).await?).await;
    let observed = control
        .get_actor(identity.authorize(GetActorRequest { actor: Some(actor.clone()) }).await?)
        .await;
    match observed {
        Err(status) if status.code() == Code::NotFound => Ok(()),
        _ => Err(response.err().map_or_else(
            || failure("delete", ProvisionErrorKind::Ambiguous),
            |status| rpc_error("delete", &status, true),
        )),
    }
}

fn actor_state(actor: &Actor) -> WorkerState {
    match actor.status.as_ref().and_then(|status| ActorState::try_from(status.state).ok()) {
        Some(ActorState::Running) => WorkerState::Running,
        Some(ActorState::Suspended) => WorkerState::Suspended,
        Some(ActorState::Crashed) => WorkerState::Crashed,
        Some(
            ActorState::Resuming
            | ActorState::Suspending
            | ActorState::Deleting
            | ActorState::Reverting
            | ActorState::Unspecified,
        )
        | None => WorkerState::Transitioning,
    }
}

fn rpc_error(operation: &'static str, status: &Status, mutation: bool) -> ProvisionError {
    let kind = match status.code() {
        Code::NotFound => ProvisionErrorKind::Gone,
        Code::PermissionDenied
        | Code::Unauthenticated
        | Code::InvalidArgument
        | Code::FailedPrecondition
        | Code::AlreadyExists
        | Code::OutOfRange
        | Code::Unimplemented => ProvisionErrorKind::Refused,
        _ if mutation => ProvisionErrorKind::Ambiguous,
        _ => ProvisionErrorKind::Transient,
    };
    failure(operation, kind)
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
