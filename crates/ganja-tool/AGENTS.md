<!-- Parent: ../AGENTS.md -->
# ganja-tool

The tools the model can call: the `Tool` trait, `ToolCtx`, the `Registry`, the read-before-write log (`FileTimes`) and the stale-read watcher. It must never depend on `ganja-core`.

It also holds three non-tool modules: the session-socket scheme (`socket.rs`), the session-name registry grammar (`registry.rs`) and the refusal sentences (`permission_text.rs`). The engine, `ganja-serve`, `ganja-provider`, `ganja-tui` and `ganja-cli` need the same answers, and this is the lowest crate they share.

## Boundary

- `depgate.toml`: `[rules."ganja-tool"] internal = ["ganja-permission"]`. The internal dependency set is exactly `ganja-permission`, so no `ganja-core`, and no `ganja-protocol` either.
- `ganja-core`, `ganja-provider` and `ganja-teammate-local` list `ganja-tool` in their `internal` allowlists.
- `ganja-core` re-exports it as `ganja_core::tool` and `ganja_core::watch` (`crates/ganja-core/src/lib.rs`).

## Tool roster

"Asks" means the id is in `ASK_BY_DEFAULT` (`crates/ganja-permission/src/permission.rs`); an agent's ruleset can override it.

| Tool | Module | Registered by | Asks |
|---|---|---|---|
| `read` | `read.rs` | `Registry::with_builtins()` | no |
| `edit` | `edit.rs` | `with_builtins()` | yes |
| `write` | `write.rs` | `with_builtins()` | yes |
| `glob` | `glob.rs` | `with_builtins()` | no |
| `grep` | `grep.rs` | `with_builtins()` | no |
| `bash` | `shell.rs` | `with_builtins()` | yes |
| `todowrite` | `todo.rs` | `with_builtins()` | no |
| `webfetch` | `webfetch.rs` | `with_builtins()` | yes |
| `websearch` | `websearch.rs` | `with_builtins()` | yes |
| `skill` | `skill.rs` | `with_builtins()` holds an empty one; each frontend overlays `SkillTool::over(roots)` | no |
| `question` | `question.rs` | `with_builtins()` | no |
| `bash_output` | `bash_output.rs` | `with_builtins()` | no |
| `kill_shell` | `kill_shell.rs` | `with_builtins()` | no |
| `task` | `task.rs` | engine, `install` in `ganja-core/src/engine.rs`, when the engine holds an agent roster | yes |
| `plan_exit` | `plan.rs` | engine `install`, when the roster has the build agent | no |
| `plan_enter` | `plan.rs` | engine `install`, when the roster has the plan agent | no |
| `send_message` | `send_message.rs` | engine `team_messaging` | no |
| `task_create` | `tasklist.rs` | engine `team_tasks`, when a team task list is installed | no |
| `task_update` | `tasklist.rs` | engine `team_tasks` | no |
| `task_list` | `tasklist.rs` | engine `team_tasks` | no |
| `task_get` | `tasklist.rs` | engine `team_tasks` | no |
| `list_sessions` | `list_sessions.rs` | engine `session_listing` | no |
| `tool_search` | `deferral.rs` | engine `compose_deferral`, when MCP tools are deferred | no |
| `evaluate` | `evaluate.rs` | frontend overlay (`ganja-tui/src/lib.rs`, `ganja-tui/src/app.rs`, `ganja-cli/src/assemble.rs`) when `EvaluateTool::configured()` returns `Some`; its client (`typesafe.rs`) also serves the engine's judge behind `[evaluate] screen` (D567) | yes |

A subagent gets the lent registry, which has no `task`, `send_message` or `task_*` tools.

## Layout

| Path | Holds |
|---|---|
| `src/lib.rs` | `Tool`, `ToolCtx`, `ToolOutput`, `ToolError`, `Registry`, `FileTimes`, `ToolCtx::is_credential_store`. |
| `src/anchor.rs` | Private. Directory-descriptor file I/O for `write` and `edit`. |
| `src/watch.rs` | The stale-read watcher: non-recursive watches on each read file's directory. |
| `src/truncate.rs` | Output clamping (`MAX_LINES` 2,000, `MAX_CHARS` 50 KiB), spill files, the spill sweep. |
| `src/socket.rs` | Session socket paths under `/tmp/ganja-<uid>/`, `vet_directory`, `vet_address`. |
| `src/registry.rs` | The session-name record beside a lead's socket; `vet_name`, `same_name`. |
| `src/permission_text.rs` | `REJECTED`, `DENIED_PREFIX`, `HOOK_REFUSED_PREFIX`, `is_refusal`. |
| `src/typesafe.rs` | The TypeSafe client shared by `evaluate`, `ganja evaluate` and the engine's judge. The exchange is `decision-model-sdk`'s (D573): from crates.io, pinned exactly so a new version is a reviewed manifest edit, with every default feature off and the opt-in `sonic` off too. It encodes the body, applies the 10 s deadline and the 1 MiB response cap, decodes the answers and classifies failures. `Error::Rejected` carries `credential`, true for a 401 and for a 403 whose `detail.error_type` is `authentication_error`: `evaluate` and `ganja evaluate` never read it, so their sentence and exit 4 do not depend on it, and the judge reads it to decide which 403 it confirms before turning off (D570). This file keeps ganja's policy: the base-URL and model-id rules, the question schema and limits, the 422 reduction, the frame of every sentence the model reads (a transport or malformed failure carries the SDK's fixed clause for its kind inside it), and the one place the SDK is configured (`Client::new`). The bytes go through this crate's `reqwest` client (`Transport`: system proxy, no redirects). One attempt (`RetryPolicy::none()`). The vendor receives `User-Agent: ganja-code/<version> decision-model-sdk/0.1.0` and `X-TypeSafe-SDK: decision-model-sdk/0.1.0`, never `X-TypeSafe-Runtime`. |
| `src/job.rs`, `src/team.rs` | The `Jobs` and `Postbox` traits the engine implements. |
| `src/frontmatter.rs` | `SKILL.md` frontmatter parsing. |
| `src/*.txt` | Tool descriptions. |

## Commands

```sh
cargo nextest run -p ganja-tool
cargo nextest run -p ganja-tool -E 'binary(websearch_keys)'   # one integration binary
cargo depgate check --config depgate.toml                     # the internal-set rule, from the repo root
GANJA_LIVE_TEST=1 cargo test -p ganja-tool --test evaluate_live -- --ignored --nocapture
```

## Conventions

- Anything a tool needs from its caller goes into `ToolCtx` as a value or a trait object the caller implements (`task::Subagents`, `team::Postbox`, `tasklist::TaskList`, `question::Asker`, `plan::Switcher`, `job::Jobs`), never a handle to the engine. Doc comments that refer to `ganja-core` use prose, not intra-doc links.
- Read-before-write: `FileTimes` refuses `write`/`edit` on an existing file not read this session or that changed after the read; the error text tells the model to "read it first" or "read it again" (`src/lib.rs`). `watch.rs` marks a moved file `Stale` in the same log.
- `write` and `edit` reach the disk only through `anchor.rs`: the parent opened with `O_NOFOLLOW` one component at a time, then `openat`/`mkdirat` relative to that descriptor (pinned by `src/anchor_tests.rs`).
- Argument schemas are generated by `schemars` from each tool's argument struct. Never hand-write one. Argument names are upstream's camelCase (`filePath`, `oldString`), which `ganja-core/tests/golden.rs` compares against upstream.
- Large output goes through `truncate::clamp` or `clamp_bytes`, which spill the full text to a file the notice names.
- The tool id is the permission key: `shell.rs` registers `bash`, `todo.rs` registers `todowrite`. Renaming an id breaks stored permission rules.
- `*.txt` descriptions are upstream prompt text; `THIRD_PARTY_NOTICES.md` records each one and its adaptation. Do not reword them. New text of ganja's own is a Rust constant, as in `send_message.rs` and `evaluate.rs`.
- `edit.rs` tries its nine replacers in a fixed order (`simple` through `multi-occurrence`); order changes behavior, and `src/edit_tests.rs` exercises all nine.
- A new tool goes into `with_builtins()` only if it needs no session state; otherwise the engine or a frontend registers it. Either way, decide its default in `ASK_BY_DEFAULT`.

## Gotchas

- `socket.rs` fixes the socket path as literal `/tmp/ganja-<uid>/<hex>.sock`, never `temp_dir()`, because macOS's temp path can overflow `sun_path`. `ganja-serve`, the engine and `ganja sessions --live` all read it from here.
- `permission_text::is_refusal` is the only list of refusal sentences. Wires (cursor) use it to tell a refused call from a failed one, so a new refusal sentence is added there.
- `evaluate` is not offered at all when `TYPESAFE_API_KEY` is unset or blank or `TYPESAFE_BASE_URL` is not https or loopback: `EvaluateTool::configured()` returns `None` (pinned by `tests/evaluate_keys.rs`). The same holds for a base URL carrying userinfo, a query or a fragment, a host an HTTP request cannot carry or more than 2,048 bytes once parsed, and for a key the SDK will not send (blank once U+001C to U+001F are trimmed too, or holding whitespace, a control character or anything outside ASCII): `Error::RefusedKey`, whose sentence names `TYPESAFE_API_KEY`, and which `ganja evaluate` answers with exit 3 before it reads any argument (pinned by `tests/evaluate_refused_key.rs`).
- Behaviours the SDK decides and `typesafe.rs` accepts: an answer of a `type` it does not model is skipped, and `typesafe.rs` reads it back out of the raw body as `Answer::Other`, from raw text, so nothing the SDK passed over unread can fail there. An answer of a known type whose payload does not decode fails the whole response as `Malformed`. A 401, 403 or 404 whose body breaks off mid-read loses its status and is `Transport`: exit 5 rather than 4, and the judge counts it as unanswered, so a truncated 401 or 404 does not switch the judge off and a truncated 403 advances the breaker. An answer nested deeper than the SDK's 16 levels fails the response as `Malformed`. A failure below HTTP reaches the model as the SDK's fixed sentence for its kind, never as the transport's error chain.
- `websearch` is always registered and refuses without `EXA_API_KEY` or `PARALLEL_API_KEY`, naming the variables, before any request (`GANJA_WEBSEARCH_PROVIDER` picks the service; pinned by `tests/websearch_keys.rs`).
- `send_message` refuses permission and mode decisions in text and structured messages. A plan approval without `permissionMode` and a shutdown request can still be sent as structured messages.
- `read` and `grep` refuse ganja's credential store; the store path arrives in `ToolCtx`, and the comparison is by file identity.
- `question` is not in `ASK_BY_DEFAULT`; `ganja run` refuses it with a rule instead. `ASK_BY_DEFAULT` also names `apply_patch` and `shell`, upstream ids no tool here registers; they stay on purpose.
- A frontend-registered tool (`evaluate` today) must be added at all three overlay sites: `ganja-tui/src/lib.rs`, `ganja-tui/src/app.rs` (the `/plugin` reload) and `ganja-cli/src/assemble.rs`.
- `webfetch` follows at most ten redirects, reqwest's own default; `typesafe.rs` refuses them. An error the HTTP client raised reaches the model without the URL it failed on, which can carry a token.
- `webfetch` refuses, unless the session set `webfetch.allow_private`, a host that is or resolves to an address on this machine, on a private network or in a reserved range: loopback, unspecified, RFC 1918 and `fc00::/7`, link-local, `100.64.0.0/10`, the benchmarking, reserved and multicast ranges, and the rest of `::/8`; an IPv6 address that carries an IPv4 one is judged as that address (`blocked()` in `src/webfetch.rs` lists them all). Every answer of every lookup of a name a fetch is pointed at is checked, before each hop and again at the connection's own lookup; a configured proxy's own name resolves unchecked.
- The engine's judge (D567: experimental, a marker, not a defense) screens a result by its metadata. `webfetch` writes `private_allowed` on every result: `true` when the guard was lifted, `false` only when the page came from an address and port the guard checked, and `null` otherwise. The judge screens `webfetch` only on `false`, so `null` means not screened (expect it behind a proxy that carries every hop), and `false` means no answer fell in a known non-global range, not that the page is not an internal one. `webfetch`, `websearch` and MCP results write `truncated`, and `hint_len` when it is true: the bytes the clamp appended after its notice, counted from the end of the tool's own output (`Truncated::stamp`).

## Tests

Unit tests are sibling `<module>_tests.rs` files attached with `#[cfg(test)] #[path = "…"] mod tests;` (for example `src/read.rs` and `src/read_tests.rs`). Put a new test there unless it mutates process-wide state.

`tests/` holds six binaries with one test each. Five mutate the environment, and `evaluate_log`, `evaluate_refusal` and `evaluate_refused_key` also install the process-wide tracing subscriber, writing to the one `Capture` in `tests/support/mod.rs` (a module each declares, not a binary); the `// SAFETY:` comment on each `set_var` relies on the binary holding one test, so do not add a second.

- `evaluate_keys.rs`, `evaluate_log.rs`: the `TYPESAFE_*` variables, against no endpoint or a loopback one.
- `evaluate_refusal.rs`: which variable the warning names when `EvaluateTool::configured()` refuses the `TYPESAFE_*` settings, and that a refused base URL's warning lists every rule rather than naming one.
- `evaluate_refused_key.rs`: a key the TypeSafe client will not send leaves the tool unoffered, and the warning names the variable and none of the key.
- `websearch_keys.rs`: `EXA_API_KEY`, `PARALLEL_API_KEY`, `GANJA_WEBSEARCH_PROVIDER`.
- `evaluate_live.rs`: `#[ignore]` and inert without `GANJA_LIVE_TEST=1`; it sends one request to `https://api.typesafe.ai`.

Fixtures rule: a test must never write into the real data directory (`~/.local/share`). Tests that spill output pass a temp directory through `ShellTool::spilling_into` or `TaskListTool::spilling_into` (both `#[cfg(test)]`). Network fixtures bind loopback only.

## History

Decisions before 2026-09-23 (D-numbers, phase ledgers): `docs/decisions/ganja-tool.md`, `docs/decisions/ganja-tool-src.md`, `docs/decisions/ganja-tool-tests.md`, frozen from commit 35d1720. New decisions go in `docs/decisions/ledger.md`, not here.
