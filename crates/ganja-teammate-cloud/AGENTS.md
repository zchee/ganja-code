<!-- Parent: ../AGENTS.md -->
# ganja-teammate-cloud

Hosted teammate lifecycle above `ganja-core`. The engine never imports this crate, and the server must never include a provisioner in its dependency closure.

## Boundary

- `Provisioner` is vendor-neutral. Its `spawn` returns a suspended worker with
  policy installed and endpoint known; the member owns resume and bootstrap.
- Vendor-specific resource names, credentials and routing stay in a provisioner; `ganja-testkit` holds the fake provisioner (dev-only reverse dependency).
- `depgate.toml` permits exactly `ganja-client`, `ganja-core`, and the six crates
  below core; neither `axum*` nor `ratatui*` may enter the production closure.

## Lifecycle

Separate stream and REST doors gate worker requests, except bounded launch health probes after bootstrap through the first decoded health.
The member attempts automatic suspend at the end of queued turns, without idle linger. A late extra read or failed prune can start settlement sooner; a later phase write voids pending suspend. A turn can enter Turning or publish a result only while it owns its phase; a revert clears terminal marks without retracting mail already submitted.
Quiesce closes both doors; the stream hold acknowledges after interrupting any active read or attempt and dropping the stream and its permit.
Then quiesce drains REST and checks the permanent uncertainty latch.
Each health wait emits one INFO event `launch health wait ended`: member, attempts, failures, unfinished, nine fixed kind counters, elapsed ms and outcome.
Ordinary logs: `$XDG_DATA_HOME/ganja/log/ganja.<local-date>.log`, default `~/.local/share/ganja/log/` on every platform, including macOS.
`attempts = failures + unfinished + (outcome == ready ? 1 : 0)`; the nine kind counters sum to failures.
`http_status` is an extra aggregate of `http_3xx`, `http_4xx`, `http_5xx` and `http_other`, not a tenth kind.
Only observed health/launch deadlines yield `deadline_reached` and count a pending probe as timed out; unmarked drop is `cancelled`.
Caller/member cancellation, abort and unwind leave a pending probe `unfinished=1`, not failed; `GANJA_CLOUD_TRACE` stays event frames.

A drain timeout defers suspend. Except for those launch probes, an unclassified
routed attempt permanently disables automatic suspend for that worker identity:
a later health answer, including through another router, cannot fence an earlier
dispatch. This independent gate latch is not a lifecycle phase. Only reconciled
deletion and a distinctly named replacement recover that identity boundary.

Launch and cleanup have finite independent deadlines; ambiguous mutations are reconciled,
never resent blindly. Terminal decisions are deduplicated per assistant message id;
mail is best effort. Four native filesystem workers plus one supervisor serve two lane
identities per member: inbound own-inbox reads/prunes and outbound lead-inbox writes.
FIFO applies within each direction only, one executing job per lane; a late head cannot
be overtaken there. Limits: eight outstanding jobs per lane (eight plus eight per member),
64 globally including running/unconsumed finals, 1 MiB write/prune payloads, 1 s queued expiry.
Read/prune observation and standalone event interruption use 250 ms budgets; cancellation
interrupts observation, not a running syscall. The inbox loop prunes shutdown requests without stopping.
A confirmed owner shutdown waits for the current turn, cleans up, then acknowledges the request id. If the worker was already found gone, cleanup does not acknowledge shutdown.
Both lanes seal, inbound then outbound, before the final-observation early return;
receipts from both share 250 ms total outside the transition lock.
Delivered/Failed mean success/error within observation; PendingQueued means observation
ended before execution. Work executing after observation is late (LateSucceeded/LateFailed);
Dropped means no execution, including queued expiry. Late writes can land after return.
Two members with both lanes stuck exhaust all workers and stop hosted mailbox delivery
for every member; external Retire stays bounded. Default launch/quiesce/cleanup: 420/60/60 s;
bootstrap/health 180/90 s are inside launch. Preceding-holder formulas: `CloudControl::admit`,
`docs/decisions/ledger.md`. These await budgets assume scheduler progress and returning
synchronous calls, not arbitrary-kernel-stall exit guarantees. Native payload work retains
no member/registry; delivery, runner return, ordinary Tokio shutdown and Gone are separate.

With `[cloud] liveness_watch = true`, each member reads only the control plane once per 30-second interval, staggered by member. The default is off. Two matching contradictions in the same phase epoch can interrupt a turn: outside suspension invalidates history, a crash requires recovery, and absence ends the member through its exit notice. A suspended worker reported running or crashed gets one advisory per epoch.
A state read cannot wake the worker. Applying an observation closes admission before publishing the phase; interrupting an already admitted stream connection can set the uncertainty latch. A failed or unidentified read does not establish absence.
Report worker reverts: a transcript read cannot detect an unannounced restore. Reverts clear the cursor and history mark; read all on a missing mark, empty suffix or gap and keep the turn floor fixed.

## The Substrate provisioner

`src/provisioner/substrate/` talks to the installed Agent Substrate release.

- The checked-in wire is a verbatim v1.0.0 `ateapi.proto` plus Rust from `buf.gen.yaml`'s pinned plugins.
  Hash and regenerate-and-compare tests refuse drift; `buf generate` rewrites, not hand edits.
- Separate credential boundaries: the `ate-users/ganja` TokenRequest bearer (audience
  `api.ate-system.svc`) goes only to ateapi. A locally keyed PodCertificateRequest certificate
  for `atenet-client` admits the router mTLS CONNECT. Neither the control bearer nor the router client key
  enters an Actor. The template installs the worker Basic password in the Actor; it travels
  inside the tunnel. Credentials stay out of ganja's logs, mail and errors under the shipped
  `info` and `info,ganja=debug` filters. Third-party HTTP/Kubernetes debug is unsupported:
  those targets can print remote response bodies containing credentials.
- Settings are `<config home>/cloud/substrate.toml`, strict against `schema/ganja-cloud-substrate.schema.json`;
  a shared fixture corpus pins loader/schema parity. The serve password comes only from
  `GANJA_CLOUD_PASSWORD`. As with main configuration, the operator owns permissions on
  location-only settings and the selected kubectl executable; ganja adds no owner/mode check.
- After configuration checks, startup overlaps the control bearer request and read-only serving-trust discovery.
  Bearer failure drops discovery; only bearer success lets the trust result be used or its error returned.
  After both succeed, in-process startup reuses each discovered certificate API inventory for issuance
  (one read when both are on stable, two on beta-only); renewal discovers afresh. Kubectl needs no issuance resource.
  Issuance reads status immediately, then waits 100, 200, 400, then 500 ms after pending reads only.
  Cancellation after create starts triggers bounded, best-effort deletion even without a create reply.
- The in-process kube tunnel caches the actor router route for 3 s; it resolves the control route on every new connection.
  The explicitly selected `tunnel = "kubectl"` uses the released `kubectl ate proxy actor`
  child. The latter requires an absolute executable path and `router_service = "atenet-router"`;
  it is not an automatic fallback. `--kubeconfig=...` and optional `--context=...`
  follow the plugin name; plugin startup has a 120-second budget and bounded child reaping.
  Readiness is its own stderr line, never a probe connection, which would wake a suspended actor.
  The child receives only absolute entries from operator-owned `PATH`, `HOME`,
  and the explicit settings `KUBECONFIG`, with `/` as its neutral working
  directory; credential and kubectl plugins resolve through those trusted
  paths, so pinning kubectl does not pin plugin resolution. Selecting this
  mode warns that its local ports cannot be token-protected.
  The shared ingress requires a sensitive process-local token and admits only
  issued, unretired actors in the configured atespace. It consumes the token
  before forwarding one request per connection, bounded by `Content-Length`
  (or no body); upgrades and transfer-encoded request bodies are refused.
  Responses, including event streams, remain streaming. The plugin owns its separate unauthenticated socket and
  has no header-authentication hook; it is bound explicitly to `127.0.0.1`,
  targets only its fixed actor, and still requires the worker's Basic auth.
  Other local processes can reach that plugin socket; use in-process mode
  when local users or processes are outside the trust boundary.
- State and policy mutations are reconciled by reads (`GetActor`,
  `GetActorEgressPolicy`), never blindly resent; deletion carries the known
  Actor UID and succeeds only on a confirmed `NOT_FOUND`. Creation ownership
  requires a matching successful create reply: an unknown UID leaves the name
  logged for owner reconciliation and is never adopted from a later read.
  After that warning, the owner must look up the named actor in the logged
  atespace and delete it if it exists.
  A cancelled policy installation schedules bounded, UID-guarded cleanup
  independently of the cancelled caller.
- Live cases in `tests/substrate_live.rs` are `#[ignore]` and inert without
  `GANJA_LIVE_TEST=1`; with it set, missing `GANJA_SUBSTRATE_CONFIG_HOME`
  (or `GANJA_CLOUD_PASSWORD` for `actor_lifecycle`) fails naming the variable.
  `control_plane_authorized_reads` requires the complete strict settings file
  but never looks up its named template or reads a worker password; it proves
  control reads and trust, not a spawned-actor proxy connection.

## Environment

`CloudBackend::new` reads `GANJA_CLOUD_PASSWORD` once as the worker template's
Basic-auth password. If it is unset, empty, or not Unicode, cloud spawn is refused;
it does not fall back to `GANJA_SERVER_PASSWORD`. The backend installs this value
as the client's password for the worker endpoint; provisioner routing headers
cannot override that authentication. `[cloud].username` is the Basic user the
control side sends; the worker's `GANJA_SERVER_USERNAME` must match it (serve's
default is `ganja`). Git author and committer use `ganja-cloud-<member>` with
`[cloud].no_reply_email`, not that username. The checkout branch is
`<branch_prefix>/<member>-<epoch milliseconds>`, not a formatted date.

The served engine binds all interfaces so the platform router can reach its pod
address; this relies on one tenant per worker sandbox and mandatory Basic auth.
The worker image supplies `GIT_CONFIG_GLOBAL` and the platform projects
`GIT_SSL_CAINFO`; these trusted paths are followed, including projection symlinks.

### Acceptance image

`worker/Dockerfile` defines a fake-provider acceptance image, not a real-provider worker.
First acceptance is one owner/team and one hosted fake worker in a reviewed disposable checkout.
The owner must build/push the image and prove the live run; no repository test does so.

- Build context: Linux `ganja`, `ganja.toml`, `gitconfig`, `acceptance-script.json`;
  `.dockerignore` excludes unrelated files. Required inputs: digest-pinned `BASE_IMAGE`,
  matching binary `GANJA_SHA256`, and `GIT_HOST`. Apt packages remain unpinned.
- The image declares `USER 10001:10001`, starts `ganja worker init --port 8080`
  in empty `/work`, and leaves only `/work`, `/var/lib/ganja` and `/home/ganja`
  writable by that user. Binary/config are root-owned and read-only, shared temp
  is not writable, and the build clears/checks setuid/setgid files.
- Both transports target 8080. Templates commanding/probing port 80 are incompatible;
  migrate template/image/client together, or keep the old trio together for rollback.
- The Basic password is not in the image; supplied by the platform template as a
  disposable literal, it must match `GANJA_CLOUD_PASSWORD`. Retire it and the Git
  token after acceptance. Username defaults to `ganja` and must match `[cloud].username`.
  `GIT_HOST` scopes the placeholder HTTPS header; the platform supplies real Git auth.
  `gitconfig` disables signing. Child filtering is not isolation: the template and
  parent environments still hold plaintext readable by same-user processes.
- The platform must project its CA bundle at `/run/ate/egress-trust-bundle/trust-bundle.pem`
  for `SSL_CERT_FILE` and `GIT_SSL_CAINFO`. Owner proof must cover actual uid, all five
  zero capability sets (drop all/add none), mounts, CA, bind, work/data writes, failed
  binary/config writes, and no unintended service-account material or template overrides.
- The image policy grants only the fixed script's whole append/stage/unsigned-commit/push
  commands, not unrelated `git -c` or alias forms. Project config still merges permission
  rules, hooks, MCP entries and shell settings over it: the narrow grant requires an
  owner-reviewed checkout. The reviewed fake script is primary; grants are defense in depth,
  not isolation. First/resumed messages use two/one requests; policy and commit/push need owner proof.
- Init's `/readyz` proves only a listener; the backend separately awaits authenticated
  engine health. Authentication, actor/tag storage disposal and credential retirement remain owner proof.

### Child environments

`ganja worker init` clears inherited environment for both child types and copies
only the corresponding allowlist:

- Served engine: `PATH`, `HOME`, `GANJA_SERVER_PASSWORD`, `GANJA_SERVER_USERNAME`,
  `GANJA_CONFIG_HOME`, `XDG_DATA_HOME`, `SSL_CERT_FILE`, `GIT_CONFIG_GLOBAL`,
  `GIT_SSL_CAINFO`, `GANJA_PROVIDER`, `GANJA_FAKE_SCRIPT`,
  `GANJA_DISABLE_MODELS_FETCH`, `GANJA_DISABLE_TERM_PROBE`.
  These image/template inputs supply engine configuration, authentication and
  non-secret Git trust paths needed by commands run through the engine's tools.
- Git: `PATH`, `HOME`, `GIT_CONFIG_GLOBAL`, `GIT_SSL_CAINFO`.
  These image/platform inputs supply binary lookup, home, Git policy and the
  projected CA bundle; Git needs no server credentials or engine configuration.
  The child also sets `GIT_TERMINAL_PROMPT=0` and `GIT_CONFIG_NOSYSTEM=1` explicitly.

Every other inherited variable is cleared; the two Git overrides above are not copied from the parent.

### Worker endpoints

A worker endpoint must use HTTPS with a host, or HTTP with a loopback IP literal
(not `localhost`). It must name only the origin: parsed path `/`, spelled with no
path or one trailing slash, and no userinfo (including empty userinfo), query or
fragment. Backslashes and original nonempty paths, including dot-segments that
URL parsing would normalize, are refused. Provisioner headers named
`Authorization` or `Proxy-Authorization` are refused case-insensitively.

## Code and tests

- `src/provisioner.rs`: lifecycle types and trait; `src/gate.rs`: request admission and completion accounting.
- Unit tests are sibling `*_tests.rs` files; socket/process fixtures live in `tests/`.
- Credentials never enter ganja's `Debug`, `Display`, ring rows, mail or own tracing fields; shipped filters disable third-party debug bodies.
- Commands run from the repository root; never create operational directories in this member.
