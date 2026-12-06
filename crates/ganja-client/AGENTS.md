<!-- Parent: ../AGENTS.md -->
# ganja-client

A typed client for `ganja-serve`'s REST routes and SSE event stream. `ganja run --attach <URL>` drives a served engine through it, and `ganja sessions --live` probes every session socket through it. It never contains engine logic and never links `ganja-core` or `ganja-serve`.

## Boundary

- `depgate.toml` `[rules."ganja-client"]`: `internal = ["ganja-protocol"]`, `deny = ["axum*"]`. Linking `ganja-core` would make this a second frontend; linking `ganja-serve` would pull `axum` into every build that only talks to a server. CI runs `cargo depgate check --config depgate.toml`.
- Six external dependencies: `reqwest`, `serde`, `serde_json`, `futures`, `thiserror`, and `tokio` for the event stream's per-read timer (already in the graph under `reqwest`: an edge, not a crate). Each carries its reason in `Cargo.toml`.

## Layout

| Path | Holds |
|---|---|
| `src/lib.rs` | `Client` (`health`, `create_session`, `sessions`, `messages`, `messages_after`, `prompt`, `shell`, `abort`, `events`, `events_from`, `permissions`, `reply_permission`), address constructors, `with_headers`, `Bounds`, `Credentials`, `ClientError`, bounded bodies and the `Events` stream. |
| `src/sse.rs` | Frame vocabulary (`FRAMES`), `EventId`, `Connected`, `Replay`, `EvictedNotice`, `Frame`, and `Frames`. |
| `src/resumable.rs` | Pull-driven `Resumable`, acknowledged hold/release control, and `Resumed::{Event, Gap}`. |
| `src/bootstrap.rs` | Strict bootstrap request/status types and bounded one-POST initialization with status-only reconciliation. |
| `tests/wire.rs` | Every surface against a stub answering real bytes, including malformed and silent ones. |
| `tests/socket.rs` | The Unix-socket form: health with no credential, a dead socket, an oversized answer. |
| `tests/support/` | Hand-rolled loopback HTTP stub on a port or a Unix socket (a directory module, not a binary). |

## Commands

```sh
cargo nextest run -p ganja-client
cargo nextest run -p ganja-cli --test frames   # the frame vocabulary against a real ganja-serve
cargo nextest run -p ganja-cli --test attach   # one turn in-process and attached, compared
cargo depgate check --config depgate.toml
```

The `frames`, `client_routes`, `attach_resume`, and `attach` tests live in `ganja-cli/tests/`, which links both the client and the server. `ganja-testkit` also links the server for its hosted-worker fixture, used by `ganja-teammate-cloud` tests; the cloud crate links the server only as a dev-dependency.

## Conventions

- Two address forms. `Client::new(address, credentials)` takes an absolute `http` or `https` URL; a bare `host:port` is `ClientError::Address`, and so is one carrying a user name or password (`reqwest` would send it as a credential and every error would print it), a query or a fragment (every route is spelled after the address, so none would be reached), or a control character anywhere or a space at either end or before a trailing slash (the parser does not read those as written, so the text routes and errors are spelled from would differ from what it read; a space inside is accepted). A refusal repeats the address only as the URL parser read it, user name, password, query and fragment cleared through `Url`'s setters, and not at all when it does not parse as a URL with a host, because then nothing says which part is the password. `Client::on_socket(path)` binds one client to one session socket, takes no credential, and names the address `uds:<path>` in every error; an empty path or one with a NUL is `ClientError::SocketPath` (`src/lib.rs`).
- Never share a socket-bound `Client` across paths. `reqwest`'s `unix_socket` routes every request of that client through one path, so each socket path gets its own `Client::on_socket` (`src/lib.rs`).
- The frame vocabulary serve writes is declared in `src/sse.rs` as `FRAMES` = `connected`, `message`, `heartbeat`, `evicted`. Changing it on either side needs the pin in `ganja-cli/tests/frames.rs` updated.
- Every shape this crate cannot read (unknown event `type`, undeclared body field, frame outside `FRAMES`) becomes one `ClientError::Skew`, and a stream that hits one ends. Do not add unknown-variant tolerance (pinned by `tests/wire.rs`).
- `PendingPermission` and `Health` reject unknown fields. After attaching, `Client::permissions()` returns each pending request's `asker` (the project file) and `learned` (the rules an always reply would remember). When omitted, they decode as `None` and an empty list. `SessionRow` is deliberately partial and must not copy `ganja-core`'s `SessionInfo`.
- Error messages name the address, route or variable that would fix the problem.
- `Credentials`, `Client`, and `Bootstrap` implement `Debug` by hand; passwords and bootstrap repository URLs are never rendered (pinned by `no_rendering_of_a_client_or_its_credential_shows_the_password` in `src/lib_tests.rs` and `bootstrap_debug_never_prints_repository_userinfo` in `src/bootstrap_tests.rs`).

## Gotchas

- Credentials: this crate reads no environment. A client given a credential requires HTTPS unless its HTTP host is a loopback IP literal (`127.0.0.0/8` or `::1`); `localhost` is not a literal. A `401` is `ClientError::Unauthorized`, whose message names `GANJA_SERVER_PASSWORD` and `GANJA_SERVER_USERNAME`.
- `events()` returns only after the strict `connected { head, replay }` frame, so a caller subscribes first and prompts second without losing events. `events_from(Some(cursor))` sends `Last-Event-ID`. Every frame requires a canonical UUID epoch plus decimal sequence id; malformed ids and acknowledgements are `Skew`. An `evicted` frame ends the stream as `ClientError::Evicted`.
- `Events::cursor()` commits the fresh registration head, then only ids of yielded events. Heartbeats and eviction never advance it. `Resumable::next()` reconnects after transport loss or live eviction with the last yielded cursor and 100 ms–5 s backoff; a declared gap drops buffered frames and the cursor, yields one `Resumed::Gap`, and connects fresh next. `connect()` provides the registration acknowledgement before the caller reads REST projections. Never splice post-gap deltas into a stored transcript.
- `Resumable::hold().await` uses a separate control notification to cancel a pending connect/read and returns after that future and any response body are dropped. It does not prove a remote router cancelled its work. No reconnect runs while held; `release()` permits it again. `invalidate().await` clears the cursor and leaves the consumer held. Production `run --attach` still uses `events()`, not reconnects.
- `messages` reads the stored transcript; in-progress text may lag streamed deltas. `shell` accepts the route's 204 response; `abort` decodes the 200 JSON boolean, including idle cancellation. `with_headers` attaches fixed headers without embedding routing policy in the client; explicit credentials, JSON content type, stream accept type and replay cursor override fixed values (including removing a fixed cursor on fresh registration).
- `messages_after` sends a form-encoded exclusive id bound. It strictly decodes the entire reply before filtering it locally, so an older server that ignores the bound still yields the right suffix.
- Every body is read under `BODY_CAP` (8 MiB); a longer one is `ClientError::Oversized`, refused unread.
- Bounds. A socket client times out a connect after 2 s and any read silent for 30 s (`SOCKET_CONNECT_DEADLINE`, `READ_DEADLINE`). A TCP client (`Bounds::default`) times out a connect after 10 s and a read `GET` not answered in full within 30 s (a whole-answer bound, so a server trickling bytes cannot hold one), each a `ClientError::Transport`; its engine `POST` routes have no read bound, because a prompt runs the session's `UserPromptSubmit` hooks before it answers. `Client::with_bounds` refuses a bound of zero or longer than `LONGEST_BOUND` (an hour) as `ClientError::Bound`, and its read bound must stay well above serve's 10 s heartbeat.
- The event stream is opened on the unbounded client and bounded per read by `Events` itself (`ClientError::Silent`, naming `GET /event`), counted from when each read starts: `reqwest`'s read bound counts from the last bytes it delivered, so a caller away longer than the bound (on a slow `POST`, or a blocked stdout) came back to a dead stream. The head and the `connected` frame share one bound, which serve meets at once. The bound is safe only while serve heartbeats well inside it (10 s); `ganja-cli/tests/frames.rs` pins that.
- The bounds catch a silent server, not a stalled engine. `POST /session` and `prompt_async` wait as long as their handler does, and an engine that stops after accepting a prompt leaves serve heartbeating, so a reader waits as long as the server lives.
- `Resumable::with_policy(Arc<dyn ConnectPolicy>)` gates every connect attempt, including reconnects, through `admit()` and reports one `AttemptOutcome` through `observe()` after an admitted request. A successful `ConnectionPermit` lives until its stream is dropped; failed attempts release it after classification. Hold cancels blocked admission without a request, and classifies an already started attempt as `Cancelled` before acknowledging. A 503 without valid server provenance is `Shed`, retried with backoff; failed transport and timeout are distinct outcomes. Observation is synchronous and must not block.
- Non-2xx `Refused` and `Unauthorized` errors carry `from_serve`, true only when `ganja-serve-epoch` is a canonical UUIDv7. Missing/malformed headers remain ordinary errors with false provenance. `AttemptOutcome::Http` preserves that flag; only a 503 without provenance is `Shed`. Provenance is a wire-origin hint, not authentication.
- `bootstrap(&Bootstrap, deadline)` is the sole POST with a read deadline. It sends one request with a relative `deadline_secs` (5–600), then on a lost response polls `bootstrap_status` within the remaining budget; it never resends, even after `Idle`. Statuses are strict; failed status/outcome values preserve `cleanup_in_progress` (false if absent), so a reported deadline never implies cleanup has ended. A 404 means `AlreadyServing`. An unresolved idle attempt is `AmbiguousStartup`, not permission to retry. Engine POST routes retain their patient-read behavior.
- Of the four socket routes, this crate declares only `health`. The team and receipt routes are called from the engine side, which may not link this crate.

## Tests

Unit tests live in sibling `*_tests.rs` files through `#[path]`. The integration tests use `tests/support/`, not `ganja-serve`, so `axum` stays out of this crate's graph; no binary needs setup beyond a loopback port or a temp socket path.

In `tests/wire.rs`, silence, trickle, and prompt-only slow-acceptance tests use `Client::with_bounds` with a real 3 s read bound; heartbeat tests, including the stream left unread during slow prompt acceptance, use a real 5 s read bound beside a 1 s stub heartbeat. `a_connection_timeout_is_reported_once` uses a real 100 ms read bound. The bootstrap tests `bootstrap_reconciles_a_timed_out_post_without_sending_it_again` and `an_idle_status_after_an_ambiguous_post_never_authorizes_resending` use the shared 30 s `DEADLINE` for connect and read bounds, pause and advance the clock only after observing POST receipt, and resume it before reconciliation I/O; the idle-status test also observes the second GET before advancing past the bootstrap budget. `Client::new`'s own bounds are pinned in `src/lib_tests.rs`.

## History

Decisions before 2026-09-23 (D-numbers, phase ledgers): `docs/decisions/ganja-client.md`, frozen from commit 35d1720. New decisions go in `docs/decisions/ledger.md`, not here.
