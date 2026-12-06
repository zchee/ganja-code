//! `ganja serve` — the whole engine behind a socket, headless, until a
//! signal ends it.
//!
//! Spec: upstream `packages/opencode/src/cli/cmd/serve.ts` and
//! `cli/network.ts`. What is ported: the two flags a headless server needs
//! (`--port`, `--hostname`), the unsecured-server warning when no password is
//! configured (`serve.ts:15-17`), and the address line (`serve.ts:20`) — on
//! stdout, because it is the one thing a script consumes, where the warning
//! and every other diagnostic go to stderr the way every subcommand here
//! writes (deviation: serve-warning-is-stderr). Upstream's mDNS and CORS
//! options name features this build does not have and are not carried
//! (deviation: serve-carries-the-flags-ganja-can-honor).
//!
//! The engine is assembled exactly the way `run` assembles one — same
//! config, provider, tools, permissions, agents, instructions, storage — with
//! two differences that follow from being a server rather than a one-shot
//! turn: the file watcher runs, because later turns must distrust files that
//! moved between them, and `run`'s auto-refuse permission rules are **not**
//! installed, because a serve client is a person at a distance — dialogs
//! travel out on `/event` and answers come back on
//! `POST /permission/{id}/reply` (deviation:
//! serve-keeps-interactive-permissions).
//!
//! SIGTERM and SIGINT handlers are registered before engine HTTP service
//! starts and before serve prints its address line. Ordinary serve also
//! registers them before binding. An inherited worker listener is already
//! TCP-reachable during assembly: a signal before registration takes its
//! default disposition and does not run orderly engine shutdown. TCP connect
//! success alone therefore does not imply registered handlers or HTTP
//! readiness. `tests/serve.rs` pins registration before the address line.

use std::io::Write as _;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use clap::Args;
use ganja_core::config::Overrides;

use crate::assemble::{Judging, assemble};

/// `ganja serve`'s flags — upstream's network options, minus what this build
/// has no feature behind (see the module docs).
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Port to listen on: taken exactly, or refused. Absent tries 4096
    /// first, then any free port.
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
    /// Hostname to listen on: an IP address, or "localhost". Anything that
    /// is not loopback requires GANJA_SERVER_PASSWORD to be set.
    #[arg(long, value_name = "HOST", default_value = ganja_serve::DEFAULT_HOSTNAME)]
    hostname: String,
    /// The one listening socket retained by worker init across exec.
    /// The hostname must be an IP address literal equal to the socket's bound
    /// address, or localhost (case-insensitive), meaning IPv4 loopback.
    /// Other names or nonmatching addresses are refused before adoption.
    #[cfg(unix)]
    #[arg(long, hide = true, value_name = "FD", requires = "port", allow_hyphen_values = true)]
    listen_fd: Option<std::os::fd::RawFd>,
}

/// Serves the engine until SIGINT or SIGTERM, then shuts everything down in
/// the order `run` does: the server first, then the MCP server processes,
/// then the language servers.
///
/// # Errors
///
/// Exit 1 when the engine cannot be assembled, and for the serve layer's
/// startup refusals — an unresolvable hostname, a taken explicit port, and
/// the deliberate one: a non-loopback bind with no password configured. Also
/// when SIGINT cannot be listened for (see [`Shutdown::listen`]).
pub async fn serve(args: ServeArgs) -> Result<()> {
    #[cfg(unix)]
    let inherited = if let Some(number) = args.listen_fd {
        let ip = if args.hostname.eq_ignore_ascii_case("localhost") {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        } else {
            args.hostname
                .parse()
                .context("inherited listener requires an IP address or localhost")?
        };
        let port = args.port.context("inherited listener requires its expected port")?;
        Some(crate::inherited_listener::take(number, std::net::SocketAddr::new(ip, port))?)
    } else {
        None
    };
    let ip = ganja_serve::resolve_hostname(&args.hostname)?;
    let configured = ganja_serve::Credentials::from_env();
    let (credentials, generated) = match configured {
        Some(credentials) => (credentials, false),
        None if ip.is_loopback() => (launch_credential()?, true),
        None => anyhow::bail!(
            "set GANJA_SERVER_PASSWORD to a long random value (for example, openssl rand -hex 32) before binding {ip}"
        ),
    };
    if !ip.is_loopback() {
        eprintln!(
            "Basic credentials cross this listener in cleartext; use a TLS terminator for network access."
        );
    }
    let cwd = std::env::current_dir().context("failed to read the working directory")?;
    // No judge here, whatever the config names (**D567**): a served engine
    // runs turns for clients that were never told what it screens or where
    // the text goes, and until a session can be told that on its own, the
    // only honest amount to send is none.
    let assembled = assemble(&cwd, &Overrides::default(), Judging::Withhold).await?;
    // Dialled in the background, exactly as the UI dials them: a server that
    // never answers costs its tools rather than the listener.
    assembled.engine.connect_mcp();
    // A listener is a session too, and its hooks open it the same way.
    assembled.engine.session_start().await;
    // And it starts under the configured effort the same way, for the session
    // this process minted; a route that resumes another one restores that
    // row's own effort and this yields to it.
    assembled.engine.seed_effort(assembled.config.effort.clone()).await;

    #[cfg(unix)]
    let publish = generated.then(|| credentials.password.clone());
    let host_check =
        if generated { ganja_serve::HostCheck::Loopback } else { ganja_serve::HostCheck::Off };

    let engine = Arc::new(assembled.engine);
    // A server outlives many turns, so a file that moves between them must be
    // flagged before the next turn trusts it — the same reason the UI
    // watches and one-shot `run` does not.
    engine.watch_files();

    // Before starting HTTP service and announcing its address: see the module docs.
    let shutdown = Shutdown::listen()?;

    let config = ganja_serve::ServeConfig {
        listen: ganja_serve::Listen::Tcp {
            hostname: args.hostname,
            port: args.port,
            credentials,
            host_check,
        },
        directory: cwd,
        root: assembled.root,
        data: Some(assembled.data),
        storage: Some(assembled.storage),
        config: Some(assembled.config),
        heartbeat: ganja_serve::HEARTBEAT,
        journal: ganja_serve::EventJournal::default(),
    };
    #[cfg(unix)]
    let handle = match inherited {
        Some(listener) => ganja_serve::serve_on_tcp(Arc::clone(&engine), config, listener).await?,
        None => ganja_serve::serve(Arc::clone(&engine), config).await?,
    };
    #[cfg(not(unix))]
    let handle = ganja_serve::serve(Arc::clone(&engine), config).await?;

    // Upstream's line (`serve.ts:20`) under this build's name: the payload a
    // script parses, so stdout, flushed before anything waits. This
    // subcommand asks for TCP, so the truth is a port; a socket, should the
    // ask ever be one, is named as itself rather than dressed as a URL.
    let bound = handle.address().tcp().expect("TCP serve has a socket address");
    #[cfg(unix)]
    let token = match publish.map(|password| TokenFile::publish(bound, &password)).transpose() {
        Ok(token) => token,
        Err(error) => {
            handle
                .shutdown()
                .await
                .context("could not shut down after token publication failed")?;
            return Err(error);
        }
    };
    #[cfg(unix)]
    if let Some(token) = &token {
        eprintln!("Server credential file: {}", token.0.display());
    }
    let announced = writeln!(std::io::stdout(), "ganja server listening on http://{bound}")
        .and_then(|()| std::io::stdout().flush());
    if announced.is_ok() {
        shutdown.wait().await;
    }
    // Retire this address's token while we still own its port.
    #[cfg(unix)]
    drop(token);
    handle.shutdown().await.context("the server did not stop cleanly")?;
    announced.context("failed to write the address line")?;
    engine.session_end(ganja_core::hook::EXIT_REASON).await;
    assembled.servers.shutdown().await;
    engine.shutdown_lsp();
    engine.shutdown_jobs().await;
    engine.shutdown_provider().await; // D556

    Ok(())
}

#[cfg(unix)]
fn launch_credential() -> Result<ganja_serve::Credentials> {
    let directory = ganja_tool::socket::directory();
    ganja_tool::socket::prepare_directory(&directory).with_context(|| {
        format!("cannot prepare {}; set GANJA_SERVER_PASSWORD instead", directory.display())
    })?;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("could not generate the server credential: {error}"))?;
    let password = bytes
        .chunks_exact(16)
        .map(|chunk| {
            let word = u128::from_be_bytes(chunk.try_into().expect("exactly sixteen bytes"));
            format!("{word:032x}")
        })
        .collect::<String>();
    Ok(token_credentials(password))
}

#[cfg(not(unix))]
fn launch_credential() -> Result<ganja_serve::Credentials> {
    anyhow::bail!(
        "set GANJA_SERVER_PASSWORD; private per-launch credentials are unavailable on this platform"
    )
}

#[cfg(unix)]
fn token_credentials(password: String) -> ganja_serve::Credentials {
    ganja_serve::Credentials {
        username: std::env::var("GANJA_SERVER_USERNAME").unwrap_or_else(|_| "ganja".into()),
        password: password.into(),
    }
}

#[cfg(unix)]
struct TokenFile(std::path::PathBuf);

#[cfg(unix)]
impl TokenFile {
    fn path(bound: std::net::SocketAddr) -> std::path::PathBuf {
        let ip = bound.ip().to_string().replace(':', "_");
        ganja_tool::socket::directory().join(format!("serve-{ip}-{}.token", bound.port()))
    }

    fn publish(bound: std::net::SocketAddr, password: &secrecy::SecretString) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt as _;

        use secrecy::ExposeSecret as _;
        let path = Self::path(bound);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("cannot retire {}", path.display()));
            }
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let token = Self(path);
        file.write_all(password.expose_secret().as_bytes())
            .with_context(|| format!("cannot write {}", token.0.display()))?;
        Ok(token)
    }
}

#[cfg(unix)]
impl Drop for TokenFile {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("Could not remove {}: {error}", self.0.display());
        }
    }
}

pub(crate) fn attach_credentials(address: &str) -> Result<ganja_serve::Credentials> {
    if let Some(configured) = ganja_serve::Credentials::from_env() {
        return Ok(configured);
    }
    #[cfg(unix)]
    {
        use std::io::Read as _;
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let parsed = url::Url::parse(address).context("invalid attach URL")?;
        let ip = match parsed.host() {
            Some(url::Host::Ipv4(ip)) if ip.is_loopback() => std::net::IpAddr::V4(ip),
            Some(url::Host::Ipv6(ip)) if ip.is_loopback() => std::net::IpAddr::V6(ip),
            _ => anyhow::bail!(
                "set GANJA_SERVER_PASSWORD, or attach to a loopback IP literal such as 127.0.0.1"
            ),
        };
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https"),
            "attach requires an HTTP or HTTPS URL"
        );
        let port = parsed.port_or_known_default().context("attach URL has no port")?;
        let bound = std::net::SocketAddr::new(ip, port);
        let scheme = parsed.scheme();
        let directory = ganja_tool::socket::directory();
        ganja_tool::socket::vet_directory(&directory).with_context(|| {
            format!(
                "cannot use {} for {scheme}://{bound}; set GANJA_SERVER_PASSWORD",
                directory.display()
            )
        })?;
        let path = TokenFile::path(bound);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| {
                format!(
                    "cannot open {} for {scheme}://{bound}; set GANJA_SERVER_PASSWORD",
                    path.display()
                )
            })?;
        let metadata = file.metadata()?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.uid() == ganja_tool::socket::uid()
                && metadata.mode() & 0o777 == 0o600,
            "invalid token file {}; set GANJA_SERVER_PASSWORD",
            path.display()
        );
        let mut password = String::new();
        file.take(65)
            .read_to_string(&mut password)
            .context("cannot read token file; set GANJA_SERVER_PASSWORD")?;
        anyhow::ensure!(
            password.len() == 64 && password.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid token file {}; set GANJA_SERVER_PASSWORD",
            path.display()
        );
        Ok(token_credentials(password))
    }
    #[cfg(not(unix))]
    {
        let _ = address;
        anyhow::bail!("set GANJA_SERVER_PASSWORD to attach on this platform")
    }
}

/// SIGINT and SIGTERM, the two ways a supervisor or a terminal ends a server
/// it started, listened for from the moment this value exists.
///
/// A value rather than one `async fn` because registering and waiting have to
/// happen at two different points: a tokio listener installs its handler when
/// it is created, not when it is first polled, and a signal that arrives in
/// between is still delivered to it.
struct Shutdown {
    /// `None` when SIGTERM could not be registered: a process that cannot
    /// still stops on ^C.
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl Shutdown {
    /// Registers both listeners.
    ///
    /// # Errors
    ///
    /// When SIGINT cannot be registered. That is the fallback SIGTERM's own
    /// failure leans on, so a server with neither would be stoppable by no
    /// signal it handles — refused before the bind rather than announced.
    fn listen() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Ok(Self {
                terminate: signal(SignalKind::terminate()).ok(),
                interrupt: signal(SignalKind::interrupt())
                    .context("failed to listen for SIGINT")?,
            })
        }
        // No compile signal here (windows is parked): `ctrl_c` registers on
        // its first poll, so the early registration is unix's alone.
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// The first of the two.
    async fn wait(self) {
        #[cfg(unix)]
        {
            let Self { terminate, mut interrupt } = self;
            match terminate {
                Some(mut terminate) => {
                    tokio::select! {
                        _ = interrupt.recv() => {}
                        _ = terminate.recv() => {}
                    }
                }
                None => {
                    interrupt.recv().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
