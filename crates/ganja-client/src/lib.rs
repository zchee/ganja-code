//! A typed client for the ganja engine served over HTTP + SSE.
//!
//! Spec: `ganja-serve`'s route surface (`crates/ganja-serve/src/routes.rs`)
//! and its SSE framing (`crates/ganja-serve/src/sse.rs`) — the frame
//! vocabulary is declared in [`sse`] and pinned against a real server's bytes,
//! because a `ganja-client → ganja-serve` dependency would drag the HTTP
//! server into every consumer of the client (see the workspace manifest's
//! entry for this crate).
//!
//! What this crate is for: `ganja run --attach` drives a session on a server
//! somebody else is running, through the same four surfaces a frontend drives
//! in-process — a prompt, the event stream, the pending dialogs, and the reply
//! to one. Its internal dependency list is exactly `ganja-protocol`, and CI
//! asserts it: a client that linked the engine would quietly become a second
//! frontend instead of a consumer of the served one.
//!
//! # Two address forms, one wire (**D505**)
//!
//! A server is reached at a TCP base ([`Client::new`]) or at a session's own
//! Unix socket ([`Client::on_socket`]), and everything above the connection is
//! the same bytes — one wire, spoken by one client. What differs is *which
//! routes answer*: `ganja-serve`'s socket serves exactly four — `GET
//! /global/health`, `GET /team`, `POST /team/{name}/message`, `POST /peer/receipt` — and every
//! other route this client declares is TCP's alone, `404` over a socket.
//! The socket form rides `reqwest`'s own
//! `ClientBuilder::unix_socket`, which routes **every** request of that
//! `reqwest::Client` through the one path, so a [`Client`] is bound to
//! exactly one socket for its whole life and never switches: one client per
//! socket path, which is also why the form takes no credential — a same-uid
//! socket is authorized by the filesystem, and the server's guard asks it for
//! none. Of the four, this crate declares [`Client::health`] alone: it is
//! what `ganja sessions --live` maps a live socket back to its session with.
//! The engine calls the team and receipt routes directly because its
//! dependency rules forbid `ganja-core → ganja-client`.
//!
//! # Version skew is unsupported, and refused readably
//!
//! [`Event`] is internally tagged with no unknown-variant tolerance, so a
//! server one version ahead sends frames this build cannot name. That is not
//! something to paper over: a client that skipped the events it did not
//! recognize would render a transcript that is missing exactly the parts the
//! two builds disagree about. **Every** shape this crate cannot read — an
//! event `type` it has no variant for, a body field nobody declared, an SSE
//! frame outside [`sse::FRAMES`] — becomes one [`ClientError::Skew`] naming
//! the mismatch, and a stream that hits one ends. Run the same version on both
//! ends; there is no compatibility window and this says so.
//!
//! # What is declared here
//!
//! A client declares the request bodies it sends and the response bodies it
//! reads — that is what a client *is*. Two of them are worth naming: the frame
//! vocabulary (pinned; see [`sse`]) and [`PendingPermission`], which is
//! serve's own projection of `Event::PermissionRequested` and is declared
//! whole with `deny_unknown_fields`, so the skew posture above catches a drift
//! rather than a hand-written pin having to. [`SessionRow`] is deliberately
//! *not* whole: the listing is `ganja-core`'s `SessionInfo`, a type this crate
//! has no business duplicating, so it reads the two fields it acts on and
//! tolerates the rest.

mod bootstrap;
mod resumable;
pub mod sse;

#[cfg(unix)]
use std::path::Path;

pub use bootstrap::{
    Bootstrap, BootstrapAuthor, BootstrapOutcome, BootstrapStage, BootstrapStatus,
};
use futures::stream::BoxStream;
use futures::{Stream, StreamExt as _};
pub use ganja_protocol::{Event, Mention, PermissionId, PermissionReply, SessionId};
pub use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
pub use resumable::{AttemptOutcome, ConnectPolicy, ConnectionPermit, Resumable, Resumed};
use serde::{Deserialize, Serialize};
pub use sse::EventId;

/// The credential a password-protected server requires on every route.
///
/// Held as plain text rather than in a `SecretString`: this crate's dependency
/// list is load-bearing (CI asserts the internal half, and the external half
/// is six crates on purpose), and the credential lives for one process's
/// lifetime. What is *not* left to chance is rendering — [`Debug`] is written
/// by hand here and in [`Client`] so no formatter can put a password in a log
/// line.
#[derive(Clone)]
pub struct Credentials {
    username: String,
    password: String,
}

impl Credentials {
    /// The pair a server started with.
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self { username: username.into(), password: password.into() }
    }
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Why a call to the served engine did not produce an answer.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The address is not one this client can drive.
    #[error(
        "{} is not a server address: {reason}; expected something like http://127.0.0.1:4096",
        .address.as_deref().unwrap_or("the address given")
    )]
    Address {
        /// What was given, as the URL parser read it with any user name,
        /// password, query and fragment cleared. [`None`] when it did not
        /// parse as a URL with a host: nothing then says which part of the
        /// text is a password, so none of it is repeated.
        address: Option<String>,
        /// Why it cannot be used.
        reason: String,
    },
    /// The server answered more than this client reads. Every route here
    /// answers a bounded document — a health line, a listing, a receipt — and a
    /// body past [`BODY_CAP`] is not one of them, whatever it says it is; it
    /// is refused rather than buffered, because a socket's far end is
    /// another process's word.
    #[error("the ganja server answered {method} {path} with more than {cap} bytes; refused unread")]
    Oversized {
        /// The method that was answered.
        method: &'static str,
        /// The route that was answered.
        path: String,
        /// The most this client reads.
        cap: usize,
    },
    /// The socket path is not one a client can be bound to.
    #[error("{path} is not a socket path this client can be bound to: {reason}")]
    SocketPath {
        /// What was given.
        path: String,
        /// Why it cannot be used.
        reason: String,
    },
    /// A bound [`Client::with_bounds`] was given that it does not keep:
    /// zero, which would end every call before it began, or past
    /// [`LONGEST_BOUND`].
    #[error(
        "a {which} bound of {given:?} is not one this client keeps: it must be more than zero \
         and at most {LONGEST_BOUND:?}"
    )]
    Bound {
        /// Which bound: `connect` or `read`.
        which: &'static str,
        /// What was given.
        given: std::time::Duration,
    },
    /// The initializer only accepts relative budgets between five and 600 seconds.
    #[error("a bootstrap deadline of {given:?} must be between 5 and 600 seconds")]
    BootstrapDeadline {
        /// The rejected budget.
        given: std::time::Duration,
    },
    /// Nothing answered, the connection failed part-way through, or a bound
    /// ran out: a connect past the connect bound, or a read not answered in
    /// full within the read bound — every silence but the event stream's,
    /// which is [`ClientError::Silent`].
    #[error("failed to reach the ganja server at {address}")]
    Transport {
        /// The server that was being reached.
        address: String,
        /// What the transport said.
        #[source]
        source: reqwest::Error,
    },
    /// The event connection closed before its registration acknowledgement.
    #[error("the ganja server at {address} closed GET /event before registration")]
    Disconnected {
        /// The server that closed the connection.
        address: String,
    },
    /// `GET /event` gave nothing this client could read within a read bound
    /// ([`Bounds::read`]): no head and `connected` frame while the stream
    /// opened, or no bytes on one read of it after that. Its own variant
    /// because no transport failed: the connection may be whole, and the
    /// bound is this client's, kept by [`Client::events`] and per read by
    /// [`Events`].
    #[error(
        "the ganja server at {address} said nothing on GET {EVENT_PATH} for {bound:?}; \
         gave up on the event stream"
    )]
    Silent {
        /// The server that went silent.
        address: String,
        /// How long one read waited.
        bound: std::time::Duration,
    },
    /// The server has a password and this client did not present it, or
    /// presented the wrong one.
    #[error(
        "the ganja server at {address} refused the credential; set GANJA_SERVER_PASSWORD \
         (and GANJA_SERVER_USERNAME, if it is not the default) to what it was started with"
    )]
    Unauthorized {
        /// The server that refused.
        address: String,
        /// Whether the response carried a well-formed server epoch.
        from_serve: bool,
    },
    /// The server answered, and the answer was a refusal.
    #[error("the ganja server refused {method} {path} with {status}: {body}")]
    Refused {
        /// The method that was refused.
        method: &'static str,
        /// The route that was refused.
        path: String,
        /// The status it carried.
        status: u16,
        /// Whether the response carried a well-formed server epoch.
        from_serve: bool,
        /// What the server said, which for this server is a JSON message.
        body: String,
    },
    /// The server speaks a wire this build cannot read — the declared posture
    /// for version skew; see the crate documentation.
    #[error(
        "the ganja server speaks a wire this build does not understand: {detail}. \
         The server and this client are different versions of ganja"
    )]
    Skew {
        /// What could not be read, and why.
        detail: String,
    },
    /// This subscriber fell behind and the engine dropped it. Everything read
    /// before this is real and in order; everything after it was never queued,
    /// which is why it is an error and not a quiet end of stream.
    #[error("the ganja server dropped this event stream: {notice}")]
    Evicted {
        /// The engine's own account of the eviction.
        notice: String,
    },
}

/// What `GET /global/health` answers.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Health {
    /// Always true when the server answers at all; carried because the route
    /// carries it.
    pub healthy: bool,
    /// The server's own version, which is the first thing to compare when
    /// [`ClientError::Skew`] shows up.
    pub version: String,
    /// The session the server is serving right now (**D505**) — what maps a
    /// live socket, named by a prefix of its session's id, back to the one
    /// session it belongs to. Required, as this crate requires every field
    /// it declares: a server that omits it is a version this build does not
    /// speak to.
    pub session_id: SessionId,
}

/// One row of `GET /session`, narrowed to what a client acts on.
///
/// Deliberately partial: the listing is `ganja-core`'s `SessionInfo`, and
/// duplicating a ten-field type belonging to a crate this one must not link
/// would be a maintenance debt for no gain. `--continue` needs an id and
/// whether the session has a parent; those are read, and the rest is left
/// alone.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SessionRow {
    /// Names the session.
    pub id: SessionId,
    /// The session that spawned this one, when a `task` call did. A run
    /// continues roots only, exactly as `ganja sessions` lists them.
    #[serde(default)]
    pub parent: Option<SessionId>,
}

/// One request the engine is waiting on, as `GET /permission` lists it.
///
/// Mirrors serve's pending projection of [`Event::PermissionRequested`].
/// An unknown field signals a server this build does not understand.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PendingPermission {
    /// Session whose turn is waiting.
    pub session_id: SessionId,
    /// What a reply names.
    pub id: PermissionId,
    /// The tool call waiting on the decision.
    pub call_id: String,
    /// Tool asking to run.
    pub tool: String,
    /// One line saying what would run.
    pub title: String,
    /// The arguments it would run with.
    pub args: serde_json::Value,
    /// Directories outside the project the call would touch. Serve omits the
    /// field when there are none.
    #[serde(default)]
    pub directories: Vec<String>,
    /// Rules an always reply would remember.
    #[serde(default)]
    pub learned: Vec<ganja_protocol::LearnedPermission>,
    /// Project file whose rule requested confirmation.
    #[serde(default)]
    pub asker: Option<String>,
}

/// What a prompt carries, the body both prompt routes take
/// (`ganja-serve/src/routes.rs:336-344`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct Prompt {
    /// What to ask.
    pub text: String,
    /// Files named in the message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Mention>,
    /// Run this turn as this agent instead of the session's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Ask this model instead of the session's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Prompt {
    /// A plain prompt: text, and nothing switched.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), ..Self::default() }
    }

    /// Runs the turn as `agent`, when one was named.
    #[must_use]
    pub fn as_agent(mut self, agent: Option<String>) -> Self {
        self.agent = agent;
        self
    }

    /// Asks `model`, when one was named.
    #[must_use]
    pub fn asking(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }
}

/// The scheme and host every socket request is spelled under. `reqwest`
/// resolves nothing once a client is bound to a socket, so the host is a
/// label the URL needs and the server's router never reads.
const SOCKET_URL: &str = "http://ganja";

/// How long a socket-bound client waits to connect: a Unix socket connects
/// in microseconds or fails at once, so this bounds only a peer that
/// accepted the connection and then went silent before its first byte.
#[cfg(unix)]
const SOCKET_CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a TCP client waits to connect, TLS handshake included. Longer
/// than a socket's because the server may be across a network, where a lost
/// SYN is retried after a second and a handshake can take a few round trips;
/// a connect still pending after this is a server that is not there, named
/// in seconds rather than after the kernel's own give-up well past a minute.
const TCP_CONNECT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// [`Bounds::default`]'s read bound, and every socket client's. On a socket
/// it bounds the wait between bytes of any answer. Over TCP it bounds each
/// read `GET` whole, from its connect to the last byte of its answer, and the
/// event stream per read (see [`Client::new`] for why not the `POST` routes).
///
/// Per read on the event stream, deliberately: `GET /event`'s body is
/// endless by design, and a total deadline would end a healthy stream. Serve
/// writes a heartbeat frame on that stream every ten seconds whatever else it
/// carries — while a turn streams and while a session waits minutes on a
/// person's dialog alike — so a live stream is never silent for this long
/// while it is read, and only a peer that missed three heartbeats is cut.
/// `ganja-cli/tests/frames.rs` pins serve's heartbeat inside this bound.
pub const READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);

/// The event stream's route, which [`ClientError::Silent`] names.
const EVENT_PATH: &str = "/event";

/// The longest bound [`Client::with_bounds`] keeps, to connect or to read:
/// an hour.
///
/// A bound is there to turn a silent server into a named error while
/// somebody still waits for the answer, and nobody waits an hour on a server
/// that says nothing: [`Bounds::default`] is ten seconds and thirty. A longer
/// one is far likelier a mistaken unit, or [`std::time::Duration::MAX`]
/// meant as "never", than a wait anyone wants, and "never" is the hang the
/// bounds exist to end.
pub const LONGEST_BOUND: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// How long a TCP [`Client`] waits on a server before it gives the server
/// up, each bound a named error rather than a wait with no end.
///
/// [`Client::new`] takes [`Bounds::default`]: ten seconds to connect and
/// [`READ_DEADLINE`] to read. [`Client::with_bounds`] takes others, each more
/// than zero and at most [`LONGEST_BOUND`], and the read bound then carries
/// [`READ_DEADLINE`]'s one rule: it must stay well above the server's
/// heartbeat on the event stream (serve's is ten seconds, and
/// `ganja-cli/tests/frames.rs` pins three of them inside the default),
/// because a stream carries nothing else while a session waits on a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// How long a connect may take, TLS handshake included.
    pub connect: std::time::Duration,
    /// How long a read `GET` may take in all, from its connect to the last
    /// byte of its answer; how long the event stream may take to open and
    /// say `connected`; and how long one read of the stream waits for its
    /// next bytes after that, counted from when that read starts.
    pub read: std::time::Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self { connect: TCP_CONNECT_DEADLINE, read: READ_DEADLINE }
    }
}

/// The most of any answer this client reads into memory, in bytes — a
/// refusal's envelope included. Every route here answers a bounded document;
/// the event stream is read frame by frame and never through this. Past it,
/// [`ClientError::Oversized`].
pub const BODY_CAP: usize = 8 << 20;

/// The scheme a socket address is *shown* under — §5.6's own spelling of a
/// Unix-socket address, so an error about one reads the way a `send_message`
/// call would have written it.
const SOCKET_SCHEME: &str = "uds:";

/// A connection to a served engine.
///
/// Nothing here holds a session: the server does, and every call names the one
/// it acts on — which is what lets one client drive a session another client
/// started.
///
/// Two fields carry the address, on purpose: `address` is what a person reads
/// in every error and every `Debug`, and `base` is what the requests are
/// spelled under. They are one string for a TCP client and differ for a
/// socket-bound one, whose requests need an `http://` base the socket does
/// not have and whose errors should name the socket, not the label.
#[derive(Clone)]
pub struct Client {
    /// Every `GET` but the event stream: the reads, each under the read
    /// bound, kept by `reqwest` — whole over TCP, per read on a socket.
    http: reqwest::Client,
    /// Every `POST`, and the event stream. The same client as `http` on a
    /// socket; over TCP, one without a read bound — see [`Client::new`] and
    /// [`Client::events`].
    patient: reqwest::Client,
    /// What this client was built with; [`Events`] keeps the read bound.
    bounds: Bounds,
    address: String,
    base: String,
    credentials: Option<Credentials>,
    headers: HeaderMap,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Client")
            .field("address", &self.address)
            .field("credentials", &self.credentials)
            .finish()
    }
}

impl Client {
    /// A client for the server at `address`, presenting `credentials` when the
    /// server has a password.
    ///
    /// Bounded in time as far as that is safe over TCP ([`Bounds::default`]),
    /// and every bound it hits is an error naming the address rather than a
    /// wait with no end: a connect that has not completed inside ten seconds
    /// and a read `GET` not answered in full within [`READ_DEADLINE`] are
    /// [`ClientError::Transport`]; the event stream silent that long while it
    /// is read is [`ClientError::Silent`]. The `POST` routes are bounded at
    /// the connect only, because their handlers may wait on the engine before
    /// they answer: a prompt runs the session's `UserPromptSubmit` hooks, each
    /// under a minute of its own by default, and a new session or a reply
    /// waits for another client's prompt to finish starting. A read bound
    /// there would cut a request the server was still honouring.
    ///
    /// These bound a silent server, not a stalled engine: an engine that
    /// stops after accepting a prompt leaves serve heartbeating the stream,
    /// and a caller reading it waits as long as the server lives.
    ///
    /// # Errors
    ///
    /// [`ClientError::Address`] when `address` is not an absolute `http` or
    /// `https` URL — a bare host and port is refused rather than guessed at,
    /// because guessing the scheme is guessing whether the credential travels
    /// in the clear — or when it carries a user name or password, which
    /// `reqwest` would send as a credential and every error would repeat.
    /// Also when it carries a query or a fragment, a control character
    /// anywhere, or a space at either end or before a trailing slash (the
    /// slashes are dropped from the text kept): every route and every error
    /// is spelled from that text, so a query or a fragment would stand in
    /// front of each route and no request would reach one, and the URL
    /// parser does not read the others as written, so the text routes and
    /// errors are spelled from would differ from the address it read.
    /// [`ClientError::Transport`] when the HTTP client itself cannot be
    /// built, which is a TLS backend that would not initialize.
    pub fn new(address: &str, credentials: Option<Credentials>) -> Result<Self, ClientError> {
        Self::with_bounds(address, credentials, Bounds::default())
    }

    /// [`Client::new`], waiting on the server as long as `bounds` says
    /// rather than [`Bounds::default`]'s.
    ///
    /// # Errors
    ///
    /// As [`Client::new`], and [`ClientError::Bound`] when a bound is zero
    /// or longer than [`LONGEST_BOUND`].
    pub fn with_bounds(
        address: &str,
        credentials: Option<Credentials>,
        bounds: Bounds,
    ) -> Result<Self, ClientError> {
        for (which, given) in [("connect", bounds.connect), ("read", bounds.read)] {
            if given.is_zero() || given > LONGEST_BOUND {
                return Err(ClientError::Bound { which, given });
            }
        }

        let parsed = reqwest::Url::parse(address)
            .map_err(|error| ClientError::Address { address: None, reason: error.to_string() })?;
        let refused = |reason: &str| ClientError::Address {
            address: shown(&parsed),
            reason: reason.to_owned(),
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(refused("it is not an http or https URL"));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(refused(
                "it carries a user name or password; a credential goes in GANJA_SERVER_PASSWORD \
                 (and GANJA_SERVER_USERNAME), never in an address every error repeats",
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(refused(
                "it carries a query or a fragment, and every route is spelled after the \
                 address, so no request would reach its route; give the address without them",
            ));
        }
        if credentials.is_some() && parsed.scheme() == "http" {
            let loopback = parsed.host_str().is_some_and(|host| {
                let host =
                    host.strip_prefix('[').and_then(|ip| ip.strip_suffix(']')).unwrap_or(host);
                host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
            });
            if !loopback {
                return Err(refused(
                    "a credential requires HTTPS or a loopback IP literal; use 127.0.0.1 instead of localhost",
                ));
            }
        }
        // Trailing slashes are stripped so every route below can be written
        // the way the router spells it.
        let address = address.trim_end_matches('/').to_owned();
        // Routes and errors are spelled from this text, and the parser does
        // not read these as written: it trims a space or any character below
        // it from either end, drops a tab, LF or CR wherever it is, and
        // percent-encodes any other control character. The text would differ
        // from the address it read, and an error could print a raw control
        // character. Checked after the slashes are stripped, so the text kept
        // never ends in a space that stood before one. A space inside is
        // kept: the parser encodes it the same way in the address and in
        // every route.
        if address.contains(char::is_control) || address.starts_with(' ') || address.ends_with(' ')
        {
            return Err(refused(
                "it has a control character in it, or a space at either end or before a \
                 trailing slash; give the address without them",
            ));
        }

        let build = |builder: reqwest::ClientBuilder| {
            builder
                .connect_timeout(bounds.connect)
                .build()
                .map_err(|source| ClientError::Transport { address: address.clone(), source })
        };
        // A read's whole answer, not each gap in it: every read route answers
        // a small document, and a per-read bound would let a server trickling
        // one byte inside each bound hold the call as long as it liked.
        let http = build(reqwest::Client::builder().timeout(bounds.read))?;
        let patient = build(reqwest::Client::builder())?;

        Ok(Self {
            http,
            patient,
            bounds,
            base: address.clone(),
            address,
            credentials,
            headers: HeaderMap::new(),
        })
    }

    /// A client bound to the session socket at `path` (**D505**).
    ///
    /// One `reqwest::Client` per socket path, and this is where that rule is
    /// kept: `unix_socket` routes every request of the client it is set on
    /// through that path, so a client that switched addresses would be
    /// sending to the wrong session. No credential, because the server's
    /// transport-aware guard asks a same-uid socket for none — the
    /// filesystem already answered who may connect.
    ///
    /// Bounded in time as well as in bytes: a connect that does not complete
    /// inside two seconds and a read that stalls past thirty are transport
    /// failures rather than hangs, and every body is read under [`BODY_CAP`]. The far end of a socket is
    /// another process's word, and a client that would wait on it forever or
    /// buffer whatever it sent is a client a hostile listener could stall or
    /// bloat — `ganja sessions --live` walks every socket in the directory
    /// through this.
    ///
    /// Available on Unix only, where the socket is; the type is not.
    ///
    /// # Errors
    ///
    /// [`ClientError::SocketPath`] when `path` is empty or carries a NUL,
    /// neither of which any socket can be bound at — refused here in words
    /// rather than at the first request as an OS error about a name.
    #[cfg(unix)]
    pub fn on_socket(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let shown = path.display().to_string();
        if shown.is_empty() {
            return Err(ClientError::SocketPath { path: shown, reason: "it is empty".to_owned() });
        }
        if path.as_os_str().as_encoded_bytes().contains(&0) {
            return Err(ClientError::SocketPath {
                path: shown,
                reason: "it carries a NUL byte".to_owned(),
            });
        }
        let bounds = Bounds { connect: SOCKET_CONNECT_DEADLINE, read: READ_DEADLINE };
        let http = reqwest::Client::builder()
            .unix_socket(path)
            .connect_timeout(bounds.connect)
            .read_timeout(bounds.read)
            .build()
            .map_err(|error| ClientError::SocketPath {
                path: shown.clone(),
                reason: error.to_string(),
            })?;

        Ok(Self {
            // Every socket route answers from what the server already holds,
            // so one read-bounded client serves them all.
            patient: http.clone(),
            http,
            bounds,
            address: format!("{SOCKET_SCHEME}{shown}"),
            base: SOCKET_URL.to_owned(),
            credentials: None,
            headers: HeaderMap::new(),
        })
    }

    /// Attaches fixed headers to every request this client sends.
    ///
    /// Explicit protocol headers and credentials take precedence: content type
    /// and replay cursor are reserved, as is the event stream's accept type.
    /// Fixed authorization is used only when no credentials are configured.
    #[must_use]
    pub fn with_headers(mut self, headers: HeaderMap) -> Self {
        self.headers = headers;
        self
    }

    /// The address this client drives, as it will appear in every error.
    #[cfg(test)]
    #[must_use]
    fn address(&self) -> &str {
        &self.address
    }

    /// `GET /global/health`: whether anything is there, and what version it is.
    ///
    /// Driven first by everything that attaches, so a typo'd address or a
    /// missing password is one readable sentence rather than a failure three
    /// calls later.
    ///
    /// # Errors
    ///
    /// The transport, credential and skew refusals above.
    pub async fn health(&self) -> Result<Health, ClientError> {
        self.get("/global/health").await
    }

    /// `POST /session`: points the server's engine at a fresh session and
    /// answers its id.
    ///
    /// # Errors
    ///
    /// As [`Client::health`], plus [`ClientError::Refused`] when the engine
    /// would not take the command — a turn already streaming, most of all.
    pub async fn create_session(&self) -> Result<SessionId, ClientError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Created {
            id: SessionId,
        }

        let created: Created = self.send("POST", "/session", None).await?;

        Ok(created.id)
    }

    /// `GET /session`: every stored session, newest first.
    ///
    /// # Errors
    ///
    /// As [`Client::health`].
    pub async fn sessions(&self) -> Result<Vec<SessionRow>, ClientError> {
        self.get("/session").await
    }

    /// `POST /session/{id}/prompt_async`: accepted, and the turn reports
    /// itself on the event stream.
    ///
    /// # Errors
    ///
    /// As [`Client::health`], plus [`ClientError::Refused`] carrying `404`
    /// when nothing stored answers to `session` and `409` when a turn is
    /// already streaming.
    pub async fn prompt(&self, session: &SessionId, prompt: &Prompt) -> Result<(), ClientError> {
        let body = serde_json::to_value(prompt).map_err(|error| ClientError::Skew {
            detail: format!("a prompt does not serialize: {error}"),
        })?;
        self.send_empty("POST", &format!("/session/{}/prompt_async", session.as_str()), Some(body))
            .await
    }

    /// Reads the stored transcript, oldest message first.
    ///
    /// # Errors
    ///
    /// As [`Client::health`]. In-progress text may lag the event stream.
    pub async fn messages(
        &self,
        session: &SessionId,
    ) -> Result<Vec<ganja_protocol::Message>, ClientError> {
        self.read_messages(session, None).await
    }

    /// Reads stored messages whose ids sort strictly after `after`, in server order.
    ///
    /// Older servers may return the full transcript; the same bound is always
    /// applied locally, after decoding the entire reply.
    ///
    /// # Errors
    ///
    /// As [`Client::messages`].
    pub async fn messages_after(
        &self,
        session: &SessionId,
        after: &ganja_protocol::MessageId,
    ) -> Result<Vec<ganja_protocol::Message>, ClientError> {
        self.read_messages(session, Some(after)).await
    }

    async fn read_messages(
        &self,
        session: &SessionId,
        after: Option<&ganja_protocol::MessageId>,
    ) -> Result<Vec<ganja_protocol::Message>, ClientError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StoredMessage {
            id: ganja_protocol::MessageId,
            role: ganja_protocol::Role,
            parts: Vec<ganja_protocol::Part>,
            time: ganja_protocol::MessageTime,
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            usage: Option<ganja_protocol::Usage>,
            #[serde(default)]
            request_only: bool,
            #[serde(default)]
            compaction_summary: bool,
            #[serde(default)]
            command: Option<String>,
        }
        let path = format!("/session/{}/message", session.as_str());
        let messages: Vec<StoredMessage> = if let Some(after) = after {
            let (http, request) = self.request(reqwest::Method::GET, &path).build_split();
            let mut request = request.map_err(|source| self.transport(source))?;
            request.url_mut().query_pairs_mut().append_pair("after", after.as_str());
            let response = http.execute(request).await.map_err(|source| self.transport(source))?;
            let mut messages: Vec<StoredMessage> = self.read_json("GET", &path, response).await?;
            messages.retain(|message| message.id > *after);
            messages
        } else {
            self.get(&path).await?
        };
        Ok(messages
            .into_iter()
            .map(|message| ganja_protocol::Message {
                id: message.id,
                role: message.role,
                parts: message.parts,
                time: message.time,
                model: message.model,
                usage: message.usage,
                request_only: message.request_only,
                compaction_summary: message.compaction_summary,
                command: message.command,
            })
            .collect())
    }

    /// Starts a shell turn; output arrives on the event stream.
    ///
    /// # Errors
    ///
    /// As [`Client::prompt`].
    pub async fn shell(&self, session: &SessionId, command: &str) -> Result<(), ClientError> {
        self.send_empty(
            "POST",
            &format!("/session/{}/shell", session.as_str()),
            Some(serde_json::json!({"command": command})),
        )
        .await
    }

    /// Cancels the current turn, returning the server's acknowledgement.
    ///
    /// # Errors
    ///
    /// As [`Client::prompt`]; a non-boolean response is version skew.
    pub async fn abort(&self, session: &SessionId) -> Result<bool, ClientError> {
        self.send("POST", &format!("/session/{}/abort", session.as_str()), None).await
    }

    /// `GET /permission`: every request the engine is waiting on, oldest
    /// first — what a client that just connected reads before it can answer
    /// anything.
    ///
    /// # Errors
    ///
    /// As [`Client::health`].
    pub async fn permissions(&self) -> Result<Vec<PendingPermission>, ClientError> {
        self.get("/permission").await
    }

    /// `POST /permission/{id}/reply`: answers one dialog.
    ///
    /// A reply nothing is waiting for is defined to be ignored — which is what
    /// a reply racing a cancelled turn becomes — so this does not fail on a
    /// race.
    ///
    /// # Errors
    ///
    /// As [`Client::health`].
    pub async fn reply_permission(
        &self,
        id: &PermissionId,
        reply: PermissionReply,
    ) -> Result<(), ClientError> {
        self.send_empty(
            "POST",
            &format!("/permission/{}/reply", id.as_str()),
            Some(serde_json::json!({"response": reply})),
        )
        .await
    }

    /// `GET /event`: the engine's events, in order, as they happen.
    ///
    /// Returns once the server's `connected` frame has been read, which is the
    /// registration guarantee: serve claims its subscription before the
    /// response exists, so everything the engine emits after this call returns
    /// is either in the stream or after it — never lost between. Prompt
    /// *after* this returns, exactly as a frontend subscribes before it sends.
    ///
    /// Heartbeats are swallowed; they say the connection is alive and nothing
    /// about the conversation.
    ///
    /// Opened on the client with no read bound of its own, because
    /// `reqwest`'s counts from the last bytes it delivered: a caller busy
    /// elsewhere between two reads — an attached run waiting on its prompt's
    /// acceptance, or on a slow stdout — would come back to a stream already
    /// given up on, though serve had heartbeated all along. The bound is kept
    /// here and in [`Events`] instead, one per read and counted from when that
    /// read starts, so only the server's silence while somebody listens is
    /// counted. The head, a refusal's body and the `connected` frame answer
    /// inside one bound together: serve writes `connected` as soon as it has
    /// registered the subscriber, so a server that is there meets it at once,
    /// and one trickling its hello a byte at a time cannot stretch it.
    ///
    /// # Errors
    ///
    /// As [`Client::health`], plus [`ClientError::Skew`] when the stream opens
    /// with anything but `connected`, and [`ClientError::Silent`] when the
    /// head and the `connected` frame have not both come within a read bound.
    pub async fn events(&self) -> Result<Events, ClientError> {
        self.events_from(None).await
    }

    /// Opens a stream strictly after `cursor`, or fresh when it is absent.
    ///
    /// A gap is reported in [`Events::connected`]; callers must discard that
    /// stream and register fresh before reading REST projections.
    ///
    /// # Errors
    ///
    /// As [`Client::events`], including malformed ids and acknowledgements.
    pub async fn events_from(&self, cursor: Option<EventId>) -> Result<Events, ClientError> {
        let path = EVENT_PATH;
        let bound = self.bounds.read;
        let (bytes, frames, connected) = tokio::time::timeout(bound, async {
            let mut request = self
                .request_on(&self.patient, reqwest::Method::GET, path)
                .header(reqwest::header::ACCEPT, "text/event-stream");
            if let Some(cursor) = &cursor {
                request = request.header("Last-Event-ID", cursor.to_string());
            }
            let response = request.send().await.map_err(|source| self.transport(source))?;
            let response = self.checked("GET", path, response).await?;

            let mut bytes = response.bytes_stream().boxed();
            let mut frames = sse::Frames::new();
            loop {
                if let Some(frame) = frames.pop() {
                    let frame = frame?;
                    if let sse::Frame::Connected(id, connected) = frame {
                        let valid = match (&cursor, connected.replay) {
                            (None, sse::Replay::Fresh) => id == connected.head,
                            (Some(cursor), sse::Replay::From | sse::Replay::Gap) => id == *cursor,
                            _ => false,
                        };
                        if !valid {
                            return Err(ClientError::Skew {
                                detail: "the connected cursor disagrees with the request"
                                    .to_owned(),
                            });
                        }
                        return Ok((bytes, frames, connected));
                    }
                    return Err(ClientError::Skew {
                        detail: format!(
                            "the event stream opened with {frame:?} rather than the \
                             {} frame that carries the registration guarantee",
                            sse::CONNECTED
                        ),
                    });
                }

                match bytes.next().await {
                    Some(Ok(chunk)) => frames.push(chunk.as_ref()),
                    Some(Err(source)) => return Err(self.transport(source)),
                    None => {
                        return Err(ClientError::Disconnected { address: self.address.clone() });
                    }
                }
            }
        })
        .await
        .map_err(|_| ClientError::Silent { address: self.address.clone(), bound })??;

        Ok(Events::new(self.address.clone(), bound, bytes, frames, connected, cursor))
    }

    /// A request on the client whose bounds fit its method (see
    /// [`Client::new`]).
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let http = if method == reqwest::Method::GET { &self.http } else { &self.patient };

        self.request_on(http, method, path)
    }

    /// A request on `http`, with the credential attached when there is one.
    fn request_on(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
    ) -> reqwest::RequestBuilder {
        let mut headers = self.headers.clone();
        headers.remove(reqwest::header::CONTENT_TYPE);
        headers.remove("last-event-id");
        if path == EVENT_PATH {
            headers.remove(reqwest::header::ACCEPT);
        }
        if self.credentials.is_some() {
            headers.remove(reqwest::header::AUTHORIZATION);
        }
        let builder = http.request(method, format!("{}{path}", self.base)).headers(headers);

        match &self.credentials {
            Some(credentials) => {
                builder.basic_auth(&credentials.username, Some(&credentials.password))
            }
            None => builder,
        }
    }

    fn transport(&self, source: reqwest::Error) -> ClientError {
        ClientError::Transport { address: self.address.clone(), source }
    }

    /// The status half every call shares: a credential refusal is named as
    /// one, and any other failure carries what the server said.
    async fn checked(
        &self,
        method: &'static str,
        path: &str,
        response: reqwest::Response,
    ) -> Result<reqwest::Response, ClientError> {
        let from_serve = response
            .headers()
            .get("ganja-serve-epoch")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|epoch| {
                epoch.len() == 36 && format!("{epoch}-0").parse::<EventId>().is_ok()
            });
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ClientError::Unauthorized { address: self.address.clone(), from_serve });
        }
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let body = self.bounded(method, path, response).await?;

            return Err(ClientError::Refused {
                method,
                path: path.to_owned(),
                status,
                from_serve,
                body,
            });
        }

        Ok(response)
    }

    /// The whole body, read under [`BODY_CAP`]: a declared length past the
    /// cap is refused before a byte, an undeclared or lying one the moment
    /// the cap is passed.
    async fn bounded(
        &self,
        method: &'static str,
        path: &str,
        mut response: reqwest::Response,
    ) -> Result<String, ClientError> {
        let oversized = || ClientError::Oversized { method, path: path.to_owned(), cap: BODY_CAP };
        if response.content_length().is_some_and(|length| length > BODY_CAP as u64) {
            return Err(oversized());
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|source| self.transport(source))? {
            if body.len() + chunk.len() > BODY_CAP {
                return Err(oversized());
            }
            body.extend_from_slice(&chunk);
        }

        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        self.send("GET", path, None).await
    }

    /// One request whose answer is a JSON document this build has a type for.
    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T, ClientError> {
        let verb = reqwest::Method::from_bytes(method.as_bytes())
            .expect("every method this crate sends is a valid one");
        let mut builder = self.request(verb, path);
        if let Some(body) = body {
            builder = builder.json(&body);
        }

        let response = builder.send().await.map_err(|source| self.transport(source))?;
        self.read_json(method, path, response).await
    }

    /// One request whose answer is a `204` nobody reads.
    async fn send_empty(
        &self,
        method: &'static str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> Result<(), ClientError> {
        let verb = reqwest::Method::from_bytes(method.as_bytes())
            .expect("every method this crate sends is a valid one");
        let mut request = self.request(verb, path);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.map_err(|source| self.transport(source))?;
        let response = self.checked(method, path, response).await?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(ClientError::Skew {
                detail: format!("{method} {path} did not answer 204"),
            });
        }
        Ok(())
    }

    async fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        method: &'static str,
        path: &str,
        response: reqwest::Response,
    ) -> Result<T, ClientError> {
        let response = self.checked(method, path, response).await?;
        let text = self.bounded(method, path, response).await?;

        serde_json::from_str(&text).map_err(|error| ClientError::Skew {
            detail: format!("{method} {path} answered a body this build cannot read: {error}"),
        })
    }
}

/// The engine's events as they arrive, one item per event.
///
/// Ends when the server's stream ends, and ends with
/// [`ClientError::Evicted`] when this subscriber was the one dropped — the
/// distinction the whole `evicted` frame exists to preserve. Ends with
/// [`ClientError::Silent`] when one read waits a whole [`Bounds::read`] for
/// its next bytes; the time a caller spends elsewhere between reads is not
/// counted, and what serve sent meanwhile is waiting when it reads again.
pub struct Events {
    inner: BoxStream<'static, Result<(EventId, Event), ClientError>>,
    connected: sse::Connected,
    cursor: Option<EventId>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Nothing inside is renderable, and the one thing that would be — the
        // buffered bytes — is a transcript, not a diagnostic.
        formatter.debug_struct("Events").finish_non_exhaustive()
    }
}

impl Events {
    /// The acknowledgement read before this stream was returned.
    #[must_use]
    pub fn connected(&self) -> &sse::Connected {
        &self.connected
    }

    /// The last position delivered to the caller, or the fresh registration head.
    #[must_use]
    pub fn cursor(&self) -> Option<&EventId> {
        self.cursor.as_ref()
    }

    fn new<S, B>(
        address: String,
        bound: std::time::Duration,
        bytes: S,
        frames: sse::Frames,
        connected: sse::Connected,
        cursor: Option<EventId>,
    ) -> Self
    where
        S: Stream<Item = reqwest::Result<B>> + Send + 'static,
        B: AsRef<[u8]>,
    {
        let state = Reading { address, bound, bytes: Box::pin(bytes), frames, done: false };

        Self {
            cursor: if connected.replay == sse::Replay::Fresh {
                Some(connected.head.clone())
            } else {
                cursor
            },
            connected,
            inner: futures::stream::unfold(state, |mut state| async move {
                if state.done {
                    return None;
                }

                loop {
                    if let Some(frame) = state.frames.pop() {
                        match frame {
                            Ok(sse::Frame::Message(id, event)) => {
                                return Some((Ok((id, *event)), state));
                            }
                            // Control frames do not acknowledge conversation events.
                            Ok(sse::Frame::Heartbeat(_)) => continue,
                            Ok(sse::Frame::Connected(_, _)) => {
                                state.done = true;
                                return Some((
                                    Err(ClientError::Skew {
                                        detail: "a second connected frame".to_owned(),
                                    }),
                                    state,
                                ));
                            }
                            Ok(sse::Frame::Evicted(_, notice)) => {
                                state.done = true;
                                let evicted = ClientError::Evicted { notice: notice.message };

                                return Some((Err(evicted), state));
                            }
                            // A frame this build cannot read leaves a
                            // transcript nobody should trust; it is the last
                            // thing this stream says.
                            Err(error) => {
                                state.done = true;

                                return Some((Err(error), state));
                            }
                        }
                    }

                    // A fresh bound per read, started here: `timeout` polls
                    // the body before its timer, so bytes that arrived while
                    // nobody read are taken, never timed out on.
                    match tokio::time::timeout(state.bound, state.bytes.next()).await {
                        Ok(Some(Ok(chunk))) => state.frames.push(chunk.as_ref()),
                        Ok(Some(Err(source))) => {
                            state.done = true;
                            let error =
                                ClientError::Transport { address: state.address.clone(), source };

                            return Some((Err(error), state));
                        }
                        Ok(None) => return None,
                        Err(_) => {
                            state.done = true;
                            let error = ClientError::Silent {
                                address: state.address.clone(),
                                bound: state.bound,
                            };

                            return Some((Err(error), state));
                        }
                    }
                }
            })
            .boxed(),
        }
    }
}

/// What [`Events`] carries between polls: the bytes still arriving, the
/// frame that may be half-read, and how long one read may wait.
struct Reading<S> {
    address: String,
    bound: std::time::Duration,
    bytes: std::pin::Pin<Box<S>>,
    frames: sse::Frames,
    done: bool,
}

/// `parsed` as a refusal may repeat it: with its user name and password
/// cleared through the URL's own setters, never by cutting at an `@` in the
/// text, where the parser and a reader can disagree about which `@` ends the
/// credential; and with its query and fragment cleared, because a refusal
/// never repeats what it refused and either may carry a token. [`None`] when
/// the setters refuse, which is a URL with no host: `user:password@host`
/// parses as a scheme and a path, and nothing in it is marked as a password.
fn shown(parsed: &reqwest::Url) -> Option<String> {
    let mut shown = parsed.clone();
    shown.set_username("").ok()?;
    shown.set_password(None).ok()?;
    shown.set_query(None);
    shown.set_fragment(None);

    Some(shown.into())
}

impl Stream for Events {
    type Item = Result<Event, ClientError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.inner.poll_next_unpin(context) {
            std::task::Poll::Ready(Some(Ok((id, event)))) => {
                self.cursor = Some(id);
                std::task::Poll::Ready(Some(Ok(event)))
            }
            std::task::Poll::Ready(Some(Err(error))) => std::task::Poll::Ready(Some(Err(error))),
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
