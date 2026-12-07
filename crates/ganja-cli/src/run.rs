//! `ganja run` — one turn, headless, and then the process is over.
//!
//! Spec: upstream `packages/opencode/src/cli/cmd/run.ts`, its non-interactive
//! branch (`run.ts:828-872`). Upstream's `--mini` split-footer interactive
//! branch is out of scope — ganja's interactive mode *is* the TUI (deviation:
//! run-drives-the-engine-directly). What is left is exactly what a script
//! wants: a message in, an ordered account of the turn out, and an exit code
//! that says whether it worked.
//!
//! The engine here is the same [`Engine`] the TUI drives, assembled the same
//! way and in the same order — upstream reaches its own engine through a
//! loopback HTTP client, and this build reaches it through the call it already
//! had. **`--attach` is the other half of that sentence**: given the address of
//! a running `ganja serve`, this command drives that engine instead, over the
//! four routes `ganja-client` wraps (`run.ts:938-941`, which swaps its SDK for
//! one bound to the remote base URL and otherwise runs the same loop). The
//! account of the turn is written by the same [`Reporter`] either way, which is
//! how the two transcripts stay identical rather than merely similar —
//! `ganja-cli/tests/attach.rs` holds them against each other frame for frame.
//!
//! Every observable rule of the loop below is upstream's:
//!
//! * **Subscribe before prompting.** Upstream's `client.event.subscribe()`
//!   precedes `client.session.prompt()` (`run.ts:829,859`); so does this. In
//!   ganja the queue exists from construction and is lossless, so a late
//!   subscriber loses nothing — it *wedges*, once the turn fills the queue
//!   nobody is draining. The ordering is therefore a liveness rule here rather
//!   than a correctness one, and it is kept for the same reason either way.
//! * **The session id is a local** (`run.ts:676`, read at `:684`), captured
//!   once and stamped on every emitted object. Upstream additionally filters
//!   other sessions out before emitting (`run.ts:717,790,798`). A local turn
//!   has a private event stream. An attached turn shares the server's stream
//!   and checks the session before reporting an event or replying to it.
//! * **Nothing here waits on a person.** A permission request is answered the
//!   moment it arrives: `once` under `--auto`, and otherwise a warning and a
//!   `reject` (`run.ts:800-815`). A headless run that opened a dialog would
//!   hang until it was killed. An attached run answers the same way over
//!   `POST /permission/{id}/reply`, and refuses [`REFUSED`] there itself: a
//!   `serve` engine deliberately keeps its dialogs interactive, so the rules
//!   that make a headless turn safe have to be applied where the person is
//!   absent — here — rather than on a server that is not this run's to
//!   reconfigure (deviation: an-attached-run-refuses-at-the-client).
//! * **Payload on stdout, diagnostics on stderr**, as every other subcommand
//!   here does it. Upstream mixes its warnings into stdout; doing that would
//!   corrupt `--format json`'s stream, so a warning and an error both go to
//!   stderr and an nd-JSON `error` object is emitted *beside* the stderr line
//!   rather than instead of it (deviation: run-reports-errors-on-both-channels).
//! * **An attached run does not invoke skills.** A local run scans its prompt
//!   for `$name` tokens (**D491**); `--attach` sends the text literal, because
//!   `ganja_client::Prompt` carries no `skills` field and the roster to
//!   validate a token against lives on the server this client did not
//!   assemble. The wire is ready — serve's prompt route accepts `skills` —
//!   so this is a recorded gap, not a stance; `ganja-code-80g` tracks it
//!   (deviation: an-attached-run-sends-dollar-tokens-literal).

use std::io::{self, IsTerminal as _, Read as _, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use futures::StreamExt as _;
use ganja_client::{ClientError, Prompt, Resumed};
use ganja_core::config::Overrides;
use ganja_core::{Engine, EngineError, SessionId};
use ganja_permission::permission;
use ganja_protocol::{
    Command as EngineCommand, Event, FinishReason, Message, Part, PartBody, PartId,
    PermissionReply, Role, ToolState,
};
use secrecy::ExposeSecret as _;
use serde_json::Value;

use crate::assemble::{Assembled, Judging, assemble};
use crate::{millis_now, printable};

/// Every `type` an nd-JSON object may carry: upstream's six and no seventh
/// (`run.ts:720`, `:741`, `:745`, `:749`, `:762`, `:784`).
///
/// All six have a source. `reasoning` was the one that did not: this build had
/// no readable-thinking part, and the slot was held open against the day it
/// grew one, "a build that later grows the part must fill this slot rather
/// than invent a seventh". `PartBody::ReasoningText` is that part and this is
/// that filling, so the `run-emits-no-reasoning` deviation is retired.
///
/// **`--format json` only.** The readable stream is the answer a person asked
/// for; thinking is the model's way to it and stays out of that stream, where
/// it would run together with the reply it precedes. A consumer parsing types
/// is told the difference and a reader watching stdout is not, so only the one
/// that can tell them apart is given both.
const TYPES: [&str; 6] = ["tool_use", "step_start", "step_finish", "text", "reasoning", "error"];

/// The entries of [`TYPES`] this build emits, discriminants being indexes into
/// it. There is no gap left: every name in the set has a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    ToolUse = 0,
    StepStart = 1,
    StepFinish = 2,
    Text = 3,
    Reasoning = 4,
    Error = 5,
}

impl Kind {
    /// What this kind is called on the wire.
    fn as_str(self) -> &'static str {
        TYPES[self as usize]
    }
}

/// The permissions a non-interactive turn refuses outright, at every pattern.
///
/// Upstream's non-interactive ruleset (`run.ts:430-448`), ported verbatim —
/// originally ahead of the tools it names, so that `question` would be safe
/// in `run` by construction rather than by whoever added it remembering. All
/// three have since landed — `question`, then `plan_exit`, and now
/// `plan_enter` (**D477**) — and the construction held for every one of them:
/// this list needed no edit as each arrived, which is the whole argument for
/// writing a refusal ahead of the thing it refuses. The set is still
/// upstream's own, `plan_enter` included: `run.ts:439` denies it headless
/// there too, so ganja's synthesized door inherits the same posture as the
/// ported one.
///
/// Two consumers, because a run reaches its engine two ways:
/// [`refuse_interactive_permissions`] installs them as standing rules on an
/// engine this process owns, and the attached loop applies the same set to the
/// dialogs a remote engine sends. Both refuse them **even under `--auto`** —
/// `--auto` answers the dialogs a person would have answered, and these are
/// the ones no answer from a script can mean anything for.
const REFUSED: [&str; 3] = ["question", "plan_enter", "plan_exit"];

/// How long a finished run waits for the turn's own tail before it ends the
/// session and exits.
///
/// Comfortably past the default hook budget, because what is being waited for
/// is at most one `Stop` hook of somebody's own, and each of those is already
/// bounded by [`ganja_core::hook::DEFAULT_TIMEOUT`] or by whatever its entry
/// asked for. A run that waits this long and still finds a turn in flight
/// leaves it: an exit code is what a script is here for.
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// What a completed tool call is marked with in the default format, matching
/// upstream's fallback glyph (`run.ts:103`).
const RAN: char = '\u{2699}';

/// What a failed one is marked with (`run.ts:113`).
const FAILED: char = '\u{2717}';

/// How the account of a turn is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// One readable line per thing that happened.
    #[default]
    Default,
    /// Newline-delimited JSON, one object per event, for a script to parse.
    Json,
}

/// `ganja run`'s flags.
///
/// A subset of upstream's, and deliberately so: `--mini`, `--interactive`,
/// `--demo` and `--replay*` are about the interactive branch this build does
/// not have, and `--share`, `--file`, `--title` and `--thinking` name features
/// ganja has no surface for — a session is titled by its first completed turn,
/// there is no share endpoint, and `--thinking` is a *request-side* knob this
/// build does not have: what a model was asked to think is the provider's to
/// decide, and what it did think this run already emits as
/// `PartBody::ReasoningText` under `--format json` (deviation:
/// run-carries-the-flags-ganja-can-honor). A flag that parsed and then did
/// nothing would be worse than one that is absent. `--effort` left that list
/// when catalog efforts landed: it now selects one for the turn, validated
/// against the same catalog row the interactive `/effort` picker reads.
///
/// `--attach` is here now; the three upstream flags that travel with it are
/// not, and each for its own reason. `--port` is upstream's *other* attach
/// spelling (a port on localhost) and says nothing an address does not.
/// `--password` and `--username` are read from the environment instead —
/// `GANJA_SERVER_PASSWORD` and `GANJA_SERVER_USERNAME`, the same two variables
/// the server was started with — because a password in `argv` is readable by
/// every process on the machine, and a flag that leaks the credential it
/// protects is worse than no flag (deviation:
/// attach-reads-the-password-from-the-environment).
#[derive(Debug, Args)]
pub struct RunArgs {
    /// What to ask. Every argument is one word of it; they are joined with
    /// spaces, and anything after `--` counts too.
    #[arg(value_name = "MESSAGE")]
    message: Vec<String>,
    /// Run this slash command instead, with the message as its arguments.
    #[arg(long, value_name = "NAME")]
    command: Option<String>,
    /// Continue this project's most recent root session.
    // Refused together with `--session` for the reason the UI's pair is: the
    // two name different sessions, and picking a winner would be inventing an
    // answer. Upstream lets `--session` quietly win.
    #[arg(long, short = 'c', conflicts_with = "session")]
    r#continue: bool,
    /// Continue the session with this id, as `ganja sessions` lists it.
    #[arg(long, short = 's', value_name = "ID")]
    session: Option<String>,
    /// Fork the session before continuing (requires --continue or --session).
    #[arg(long)]
    fork: bool,
    /// Ask this model, spelled "provider/model" the way the config's `model` key is.
    #[arg(long, value_name = "PROVIDER/MODEL")]
    model: Option<String>,
    /// Run as this agent instead of the roster's default.
    #[arg(long, value_name = "NAME")]
    agent: Option<String>,
    /// Run the model under this catalog effort, as `/effort` lists them.
    // Refused together with `--attach`: the client's surface carries no
    // effort route, and a flag that parsed and then decided nothing is the
    // one thing this table refuses to hold.
    #[arg(long, value_name = "NAME", conflicts_with = "attach")]
    effort: Option<String>,
    /// Tell the model how long it has, in `/deadline`'s grammar: a span
    /// (`90s`, `5m`, `1h30m`) or a clock time later today (`10:00`). Every
    /// request of the turn then carries the time left; nothing is cancelled.
    // Resolved at the clap boundary (`deadline_flag`), so a value the grammar
    // has not got, or a clock time already behind, is refused before any
    // engine is assembled — and resolved once, so the instant is the one this
    // reading of the clock names rather than a span re-added to a later one.
    // Held in the wire's own spelling, milliseconds since the epoch. Refused
    // together with `--attach` for `--effort`'s reason: the client's surface
    // carries no deadline route (**D557**, `ganja-code-qecz`).
    #[arg(
        long,
        value_name = "DURATION|HH:MM",
        value_parser = deadline_flag,
        conflicts_with = "attach"
    )]
    deadline: Option<u64>,
    /// Hold this turn's answer to a JSON Schema: a path to a `.json` file, or
    /// the document inline. Every request of the turn carries it as the
    /// Responses API's `text.format`, and the assistant's text is the document.
    /// It is sent strict, so every object in it must set
    /// `additionalProperties: false`.
    // Resolved at the clap boundary (`json_schema_flag`), `--deadline`'s own
    // precedent: a value that is neither a readable file nor JSON is refused
    // before any engine is assembled. The *provider* it needs cannot be
    // checked here — it is not known until `select` has run — so that refusal
    // is `json_schema_format`'s, below, and is still ahead of any session.
    // Refused together with `--attach` for `--effort`'s reason: the client's
    // surface carries no text-format route (**D563**).
    #[arg(
        long,
        value_name = "FILE|JSON",
        value_parser = json_schema_flag,
        conflicts_with = "attach"
    )]
    json_schema: Option<serde_json::Value>,
    /// Merge exactly this config file, outranking `GANJA_CONFIG` and discovery.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Drive a running `ganja serve` at this address instead of an engine in
    /// this process, e.g. http://127.0.0.1:4096.
    // Refused together with `--config`, which configures an engine this
    // process no longer builds, and with `--command`, whose route is not in
    // the attached client's surface: either would parse and then decide
    // nothing, which is the one thing this flag table refuses to do.
    #[arg(long, value_name = "URL", conflicts_with_all = ["config", "command"])]
    attach: Option<String>,
    /// How to write the account of the turn.
    #[arg(long, value_enum, default_value_t = Format::Default)]
    format: Format,
    /// Allow every permission request this turn instead of refusing it.
    ///
    /// Dangerous, and the reason it is spelled out: nobody is watching, so an
    /// "allow" here is an allow for whatever the model decided to run.
    #[arg(long)]
    auto: bool,
    // Two hidden spellings of `--auto`, carried because upstream carries them
    // and scripts written against it pass them (`run.ts:247-256`).
    #[arg(long, hide = true)]
    yolo: bool,
    #[arg(long = "dangerously-skip-permissions", hide = true)]
    dangerously_skip_permissions: bool,
}

/// Runs one turn and reports it, returning when the turn is over.
///
/// # Errors
///
/// Exit 1 for every one of upstream's refusals — an empty message with no
/// `--command` (`run.ts:420-423`), a `--fork` with nothing to fork
/// (`:425-428`), a `--session` the store does not hold (`:465-467`), a prompt
/// the engine would not accept (`:867-869`) and a turn that streamed an error
/// (`:836-838`) — and for a configuration, provider or storage failure that
/// leaves nothing to run.
pub async fn run(args: RunArgs) -> Result<()> {
    let auto = args.auto || args.yolo || args.dangerously_skip_permissions;
    let message = resolve_input(&args.message.join(" "), &piped_stdin()?);

    // Upstream's order, and it decides which refusal a run with two problems
    // reports: the message is checked first (`run.ts:420`), the fork second
    // (`:425`).
    if message.trim().is_empty() && args.command.is_none() {
        bail!("You must provide a message or a command");
    }
    if args.fork && !args.r#continue && args.session.is_none() {
        bail!("--fork requires --continue or --session");
    }
    // The validation above is upstream's and is worth keeping whole, because
    // it is the half that says what `--fork` *means*. The fork itself is not
    // portable: nothing in `ganja-core` copies a session, so the honest thing
    // is to refuse loudly here rather than continue into a run that silently
    // wrote to the session it was asked to leave alone (deviation:
    // run-cannot-fork).
    if args.fork {
        bail!("--fork is not available in this build: nothing here copies a session");
    }

    // Everything above is about the message and is true wherever the turn
    // runs; everything below assembles an engine, which an attached run does
    // not have and does not want.
    if let Some(address) = args.attach {
        return attached(Attached {
            address,
            message,
            resume_latest: args.r#continue,
            session: args.session,
            agent: args.agent,
            model: args.model,
            auto,
            format: args.format,
        })
        .await;
    }

    let cwd = std::env::current_dir().context("failed to read the working directory")?;
    let assembled = assemble(
        &cwd,
        &Overrides { model: args.model, agent: args.agent, config_file: args.config },
        // A local run is the person's own launch, and this line is where it
        // tells them what it screens (**D567**), so it may build a judge.
        Judging::Build,
    )
    .await?;
    let Assembled { engine, servers, config, provider, judge, .. } = assembled;
    // Before the session and before the hooks (**D563**): a flag the selected
    // provider cannot carry is a run that would answer in prose whatever the
    // schema said, and saying so costs nothing here where saying it later
    // costs a stored session and a spent request.
    let text_format = json_schema_format(args.json_schema, &provider)?;
    // The screen's opening line, on stderr (**D567**): a diagnostic about the
    // run rather than part of the account of it, so it can never land inside
    // `--format json`'s stream. After the refusal above, so a run that never
    // starts claims to screen nothing. The ` · screened` a call's title gains
    // stays on stdout by design — it is part of what the call did.
    if let Some(judge) = &judge {
        eprintln!("note: {}", judge.disclosure(config.webfetch_allows_private()));
    }
    // The D479 trio reaches the receiver classifier (D523): a `run --auto`
    // session is bypass-classed for cross-session admission, exactly as the
    // UI's `--yolo` session is. Classification only — what `auto` does to
    // dialogs stays `refuse_interactive_permissions`' below.
    let engine = engine.with_inbound_bypass(auto);
    refuse_interactive_permissions(&engine);
    // Dialled in the background, exactly as the UI dials them: a server that
    // never answers costs its tools rather than the run. No file watcher
    // beside it, though — the stale-read notice it feeds is delivered at the
    // top of a *later* turn, and a one-shot run has no later turn (deviation:
    // run-does-not-watch-files).
    engine.connect_mcp();
    // The same opening a screen gives a session, because the engine owns hooks
    // and a headless run is a session too. Before `select_session`, so a
    // `--continue` fires `startup` here and `resume` from inside the resume
    // itself, in that order.
    engine.session_start().await;

    let session = select_session(&engine, args.r#continue, args.session.as_deref()).await?;
    // After the session for the same reason the flag is, and before it because
    // it yields to both: a resumed row's own effort is already on the engine
    // here, and this seeds only a session that carries none.
    engine.seed_effort(config.effort).await;
    // Held on the engine before the prompt, so the turn's very first request
    // carries the schema. Not a command — nothing about it is session state a
    // resume would restore (**D563**), which is why it is the one door `run`
    // has and `/`-commands have none.
    engine.set_text_format(text_format);
    // After the session, so the flag outranks whatever effort a resumed row
    // restored; before the turn, so a bad name is this refusal — listing the
    // model's real names — and never a request built around it. The deadline
    // after it and before the prompt, so the turn's very first request
    // carries the block: a budget that bit from the second step on would
    // leave the step most likely to wander unhurried.
    let outcome = async {
        effort_switch(&engine, args.effort).await?;
        seed_deadline(&engine, args.deadline).await?;
        drive(&engine, session, &message, args.command.as_deref(), auto, args.format).await
    }
    .await;

    // Every local MCP server's process group ends here, whichever way the turn
    // went, and before the refusal below leaves the function.
    // The turn's own tail — the `Stop` hook above all — runs *after* the finish
    // event this loop stopped reading at, so a run that ended the session here
    // would end it while the turn it just watched was still finishing. Bounded:
    // a hook has its own timeout, and a script must be able to exit.
    engine.settle(SETTLE_LIMIT).await;
    engine.session_end(ganja_core::hook::EXIT_REASON).await;
    servers.shutdown().await;
    engine.shutdown_lsp();
    engine.shutdown_jobs().await;
    engine.shutdown_provider().await; // D556

    match outcome? {
        None => Ok(()),
        Some(error) => bail!("{error}"),
    }
}

/// Applies `--effort` to the engine before the turn, or does nothing when
/// the flag was not given.
///
/// The refusal is the engine's own — the catalog row's real names for a wrong
/// one, the no-catalog sentence for a provider without rows — surfaced
/// verbatim as this run's exit-1 message.
async fn effort_switch(engine: &Engine, effort: Option<String>) -> Result<()> {
    if effort.is_some() {
        engine.send(EngineCommand::SwitchEffort { effort }).await?;
    }

    Ok(())
}

/// Hands the engine `--deadline`'s instant, or does nothing when the flag was
/// not given.
///
/// The same [`EngineCommand::SetDeadline`] the TUI's `/deadline` sends, so a
/// headless turn is hurried by exactly the request-only block a screen's turn
/// is, and a run without the flag sends nothing — not even a clearing
/// command, since a fresh engine has nothing to clear.
async fn seed_deadline(engine: &Engine, until: Option<u64>) -> Result<()> {
    if until.is_some() {
        engine.send(EngineCommand::SetDeadline { until }).await?;
    }

    Ok(())
}

/// `--deadline`'s value parser: `/deadline`'s own resolver
/// ([`ganja_tui::command::resolve_deadline`]) read against the clock now, then
/// spelled the way [`EngineCommand::SetDeadline`] carries an instant.
///
/// # Errors
///
/// The resolver's reason, which clap prints after naming the flag and the
/// value. Deliberately without the slash command's usage sentence: that one
/// offers an `off` this flag does not take, and clap's own framing already
/// names `--deadline <DURATION|HH:MM>`.
fn deadline_flag(argument: &str) -> Result<u64, String> {
    let until = ganja_tui::command::resolve_deadline(argument, SystemTime::now())?;

    // A value parser hands clap a `u64`, so the arm the resolver's contract
    // rules out still needs a sentence; it refuses a run rather than send one
    // a deadline nobody chose.
    ganja_tui::command::wire_millis(until)
        .ok_or_else(|| format!("{argument:?} names an instant a deadline cannot carry"))
}

/// The name a `--json-schema` document is sent under (**D563**).
///
/// The Responses API takes a name beside the schema and echoes it back on the
/// item it produced. It names *this door* rather than the schema, because the
/// document is the caller's and nothing here knows what it describes.
const JSON_SCHEMA_NAME: &str = "ganja_run";

/// `--json-schema`'s value parser: the document, from a file at `argument` if
/// one is there, and otherwise from `argument` itself (**D563**).
///
/// The file is tried first, and the reason is which mistake each ordering
/// makes unreadable: a path is never valid JSON, so trying JSON first would
/// report a typo'd filename as a JSON syntax error at column 1.
///
/// A path that **exists** is read, rather than one that is a regular file: a
/// directory named here is a mistyped path, and the read that follows says so
/// in the same sentence a permission error does. Testing for a file instead
/// would send a directory down the inline branch and answer "no such file"
/// about something that is plainly there.
///
/// Whatever the source, the document must be a JSON **object**. A schema is one
/// by definition, and the three values this refuses — a number, a bare `true`,
/// an array — would otherwise travel all the way to the vendor and come back as
/// somebody else's error message about a request this build assembled.
///
/// # Errors
///
/// `E2` when `argument` is neither a file that is there nor a JSON document; a
/// sentence naming the file when one is there and could not be read or parsed —
/// which is **not** `E2`, because "no such file" would be false about exactly
/// the case a person most needs told apart from a missing one; a third naming
/// the JSON type that arrived when the document parsed and is not an object;
/// and a fourth, [`closed`]'s, naming the first object node that does not set
/// `additionalProperties: false`.
fn json_schema_flag(argument: &str) -> Result<serde_json::Value, String> {
    let path = std::path::Path::new(argument);
    if path.exists() {
        let text = std::fs::read_to_string(path)
            .map_err(|error| format!("--json-schema could not read {argument:?}: {error}"))?;
        let document: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
            format!("--json-schema could not read the JSON in {argument:?}: {error}")
        })?;

        return object(document, &format!("the JSON in {argument:?}")).and_then(closed);
    }

    let document: serde_json::Value = serde_json::from_str(argument).map_err(|error| {
        format!(
            "--json-schema takes a path to a JSON file or an inline JSON document; {argument:?} is neither: no such file, and not JSON ({error})"
        )
    })?;

    object(document, &format!("{argument:?}")).and_then(closed)
}

/// `document` when it is a JSON object, and otherwise the sentence saying what
/// arrived instead (**D563**), where `source` names where it came from — the
/// file, or the value typed on the command line.
///
/// The source is named rather than left implicit for [`json_schema_flag`]'s own
/// reason: a person who passed a path and is told `[] is not an object` has to
/// guess whether this build read their file or their filename.
fn object(document: serde_json::Value, source: &str) -> Result<serde_json::Value, String> {
    if document.is_object() {
        return Ok(document);
    }

    let kind = match &document {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => unreachable!("answered above"),
    };

    Err(format!("--json-schema takes a JSON Schema, which is an object; {source} is {kind}"))
}

/// `schema` when every object node in it sets `additionalProperties: false`,
/// and otherwise the sentence naming the first node that does not, by its JSON
/// path (**D563**, the fifth sentence).
///
/// The wrap in [`json_schema_format`] is `strict: true`, and strict mode needs
/// every object closed. Measured on the ChatGPT seat on 2026-09-17: AC-31's
/// own fixture, which left the key out, came back a 400 reading `Invalid
/// schema for response_format 'ganja_run': In context=(), 'additionalProperties'
/// is required to be supplied and to be false.` — and the same schema with the
/// key answered. Refused here rather than relaxed to `strict: false`, because a
/// best-effort shape hands the checking back to the script this flag serves,
/// and refused at the flag because the answer is already known before a
/// request is spent. The sentence ends in the vendor's own words so that
/// somebody who has met the 400 recognizes it.
///
/// An object node is one whose `type` is or includes `"object"`, or which has
/// `properties`. The walk follows the schema keywords that hold subschemas and
/// nothing else, so a `const`, an `enum` or a `default` whose *value* happens
/// to look like a schema is data, not a node.
fn closed(schema: serde_json::Value) -> Result<serde_json::Value, String> {
    match open_object(&schema, "$".to_owned()) {
        None => Ok(schema),
        Some(path) => Err(format!(
            "--json-schema is sent strict, so every object in it must close itself; the object at {path} does not: 'additionalProperties' is required to be supplied and to be false"
        )),
    }
}

/// The JSON path of the first object node at or under `node` that does not set
/// `additionalProperties: false`, walked in document order, or [`None`].
fn open_object(node: &Value, path: String) -> Option<String> {
    let Value::Object(members) = node else {
        return None;
    };

    let typed_object = match members.get("type") {
        Some(Value::String(kind)) => kind == "object",
        Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
        _ => false,
    };
    if (typed_object || members.contains_key("properties"))
        && members.get("additionalProperties") != Some(&Value::Bool(false))
    {
        return Some(path);
    }

    for (keyword, value) in members {
        let here = format!("{path}{}", segment(keyword));
        let in_list = || {
            value.as_array().and_then(|listed| {
                listed
                    .iter()
                    .enumerate()
                    .find_map(|(index, schema)| open_object(schema, format!("{here}[{index}]")))
            })
        };
        let found = match keyword.as_str() {
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                value.as_object().and_then(|named| {
                    named.iter().find_map(|(name, schema)| {
                        open_object(schema, format!("{here}{}", segment(name)))
                    })
                })
            }
            "anyOf" | "allOf" | "oneOf" | "prefixItems" => in_list(),
            // `items` was an array of schemas before draft 2020-12, and a
            // document written to an older draft is still somebody's schema.
            "items" if value.is_array() => in_list(),
            "items"
            | "additionalItems"
            | "additionalProperties"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "contains"
            | "propertyNames"
            | "not"
            | "if"
            | "then"
            | "else" => open_object(value, here),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }

    None
}

/// One step of a JSON path: `.name` for a key a reader could type bare, and
/// `["name"]` for one that needs quoting.
fn segment(key: &str) -> String {
    let bare = key
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == '$')
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '$'
        });
    if bare { format!(".{key}") } else { format!("[{key:?}]") }
}

/// The `text.format` document `--json-schema` rides as, or [`None`] when the
/// flag was not given (**D563**).
///
/// # Errors
///
/// `E3` on a provider that does not speak the Responses API. Refused rather
/// than ignored, for the reason every other unusable flag here is refused: a
/// run that quietly dropped it would answer in whatever prose the model felt
/// like and exit 0, and a script reading that answer as JSON is the failure
/// this sentence exists to prevent.
fn json_schema_format(schema: Option<serde_json::Value>, provider: &str) -> Result<Option<Value>> {
    let Some(schema) = schema else {
        return Ok(None);
    };
    if !ganja_core::provider::responses::options::speaks_options(provider) {
        bail!(
            "--json-schema rides the Responses API's text.format; the selected provider {provider} does not speak it"
        );
    }

    Ok(Some(serde_json::json!({
        "type": "json_schema",
        "name": JSON_SCHEMA_NAME,
        "schema": schema,
        // The vendor's own word for "answer exactly this or fail", which is
        // the only reading of a schema somebody passed on the command line:
        // a best-effort shape would put the burden of checking back on the
        // script this flag exists to serve.
        "strict": true,
    })))
}

/// Installs [`REFUSED`] as standing rules the engine re-applies itself.
///
/// Standing rules survive every baseline recomposition — an agent switch, a
/// `--command` naming its own agent, a resume, and the tool-set rebuild a
/// finishing MCP dial triggers — because the engine appends them after the
/// agent's own rules inside the one place a baseline is composed. That is
/// where last-match-wins needs them: a config that allowed `question` must
/// not outrank the refusal that makes a headless run safe, and no later
/// recomposition may quietly drop it.
fn refuse_interactive_permissions(engine: &Engine) {
    engine.append_standing_rules(
        REFUSED
            .iter()
            .map(|permission| permission::Rule {
                permission: (*permission).to_owned(),
                pattern: "*".to_owned(),
                action: permission::Action::Deny,
            })
            .collect(),
    );
}

/// What a run needs once `--attach` has taken the engine out of this process.
///
/// A struct rather than eight arguments, and a *narrow* one: what is missing
/// from it is the point. There is no config, no provider, no tool registry and
/// no storage here, because every one of those belongs to the server — this
/// process asks and renders, and nothing else.
struct Attached {
    address: String,
    message: String,
    resume_latest: bool,
    session: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    auto: bool,
    format: Format,
}

/// Runs one turn on a server somebody else is running.
///
/// Upstream's attach branch (`run.ts:938-941`) rebinds its SDK to the remote
/// base URL and re-enters the same `execute`; this does the same with
/// [`ganja_client::Client`] in place of the engine. One divergence is
/// deliberate: upstream's `finish()` returns early when attached
/// (`run.ts:835`), so an attached run does not take the turn's failure into its
/// exit code. Here it does — an exit code that means "the turn worked" locally
/// and "the request was accepted" remotely would be a trap for the one thing
/// this command exists for, which is scripts (deviation:
/// an-attached-run-exits-on-the-turn-not-the-request).
async fn attached(run: Attached) -> Result<()> {
    // The credential the *server* configured, read through the server's own
    // resolver so the two cannot disagree about which variables mean what.
    let configured = crate::serve::attach_credentials(&run.address)?;
    let credentials =
        ganja_client::Credentials::new(configured.username, configured.password.expose_secret());
    let client = ganja_client::Client::new(&run.address, Some(credentials))?;

    // Nothing is prompted before something answers: a mistyped address, a
    // server that is not running and a password that is wrong are one sentence
    // here instead of a failure three calls later.
    client.health().await?;

    let session = remote_session(&client, run.resume_latest, run.session.as_deref()).await?;

    match drive_attached(&client, &session, &run).await? {
        None => Ok(()),
        Some(error) => bail!("{error}"),
    }
}

/// The session an attached run drives.
///
/// Upstream resolves the same three cases through the attached SDK
/// (`run.ts:456-533`): the session that was named, the newest root under
/// `--continue`, or a fresh one. A named session is checked against the
/// listing before anything is printed, so the refusal keeps both its wording
/// and its place in the order the local path refuses in.
async fn remote_session(
    client: &ganja_client::Client,
    resume_latest: bool,
    named: Option<&str>,
) -> Result<SessionId> {
    if let Some(named) = named {
        let wanted = SessionId::from(named.to_owned());
        if !client.sessions().await?.iter().any(|row| row.id == wanted) {
            // Upstream's wording, because a script that greps for it is
            // greping for upstream's (`run.ts:465`).
            bail!("Session not found");
        }

        return Ok(wanted);
    }
    // A `--continue` with no root falls through to a fresh session exactly as
    // the local path does; the server mints it.
    if resume_latest
        && let Some(root) = client.sessions().await?.into_iter().find(|row| row.parent.is_none())
    {
        return Ok(root.id);
    }

    Ok(client.create_session().await?)
}

/// Subscribes, prompts, and reports the turn until it ends — [`drive`] with
/// the four routes in place of the four engine calls.
///
/// The same [`Reporter`], deliberately: the account of a turn is one format,
/// and two writers of it would drift on the first change to either.
async fn drive_attached(
    client: &ganja_client::Client,
    session: &SessionId,
    run: &Attached,
) -> Result<Option<String>> {
    let source = RemoteTurn { client, session, events: None };
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let reporter = Reporter::new(run.format, session.as_str().to_owned(), &mut out, &mut err);
    drive_remote_turn(source, run, reporter, Duration::from_secs(60)).await
}

type OutageSignal = tokio::sync::watch::Sender<Option<tokio::time::Instant>>;

/// A failed attempt drops its permit too; only the first drop starts an outage.
#[derive(Debug)]
struct AttachPolicy {
    outage: OutageSignal,
    budget: Duration,
}

struct AttachPermit(OutageSignal);

impl Drop for AttachPermit {
    fn drop(&mut self) {
        self.0.send_if_modified(|start| {
            if start.is_some() {
                return false;
            }
            *start = Some(tokio::time::Instant::now());
            true
        });
    }
}

impl ganja_client::ConnectPolicy for AttachPolicy {
    fn admit(&self) -> futures::future::BoxFuture<'_, Option<ganja_client::ConnectionPermit>> {
        Box::pin(async move {
            if self.outage.borrow().is_some_and(|start| start.elapsed() >= self.budget) {
                return None;
            }
            Some(Box::new(AttachPermit(self.outage.clone())) as ganja_client::ConnectionPermit)
        })
    }

    fn observe(&self, outcome: ganja_client::AttemptOutcome) {
        if matches!(outcome, ganja_client::AttemptOutcome::Connected(_)) {
            self.outage.send_if_modified(|start| {
                if start.is_some_and(|time| time.elapsed() < self.budget) {
                    *start = None;
                    return true;
                }
                false
            });
        }
    }
}

trait AttachedSource {
    async fn connect(
        &mut self,
        outage: OutageSignal,
        budget: Duration,
    ) -> Result<bool, ClientError>;
    async fn prompt(&self, prompt: &Prompt) -> Result<(), ClientError>;
    async fn next(&mut self) -> Option<Result<Resumed, ClientError>>;
    async fn reply(
        &self,
        id: &ganja_protocol::PermissionId,
        reply: PermissionReply,
    ) -> Result<(), ClientError>;
}

struct RemoteTurn<'a> {
    client: &'a ganja_client::Client,
    session: &'a SessionId,
    events: Option<ganja_client::Resumable>,
}

impl AttachedSource for RemoteTurn<'_> {
    async fn connect(
        &mut self,
        outage: OutageSignal,
        budget: Duration,
    ) -> Result<bool, ClientError> {
        let events = ganja_client::Resumable::new(self.client.clone())
            .with_policy(std::sync::Arc::new(AttachPolicy { outage, budget }));
        let registered = events.connect().await?.is_some();
        self.events = Some(events);
        Ok(registered)
    }

    async fn prompt(&self, prompt: &Prompt) -> Result<(), ClientError> {
        self.client.prompt(self.session, prompt).await
    }

    async fn next(&mut self) -> Option<Result<Resumed, ClientError>> {
        self.events.as_ref()?.next().await
    }

    async fn reply(
        &self,
        id: &ganja_protocol::PermissionId,
        reply: PermissionReply,
    ) -> Result<(), ClientError> {
        self.client.reply_permission(id, reply).await
    }
}

async fn outage_expired(
    outage: &mut tokio::sync::watch::Receiver<Option<tokio::time::Instant>>,
    budget: Duration,
) {
    loop {
        let start = *outage.borrow_and_update();
        if let Some(start) = start {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(start + budget) => {
                    // A reconnect can clear or replace this outage before the timer is polled.
                    if outage.borrow().is_some_and(|current| current.elapsed() >= budget) {
                        return;
                    }
                },
                Ok(()) = outage.changed() => {},
            }
        } else if outage.changed().await.is_err() {
            // Without an active outage or a sender, only the event source can end the turn.
            return std::future::pending().await;
        }
    }
}

async fn drive_remote_turn(
    mut source: impl AttachedSource,
    run: &Attached,
    mut reporter: Reporter<'_>,
    budget: Duration,
) -> Result<Option<String>> {
    // Registration must precede the prompt so opening events cannot be missed.
    let (signal, mut outage) = tokio::sync::watch::channel(None);
    let registered = source.connect(signal, budget).await.map_err(|error| {
        if error.to_string().contains(run.address.trim_end_matches('/')) {
            anyhow::Error::from(error)
        } else {
            anyhow::Error::from(error)
                .context(format!("Event stream registration failed at {}", run.address))
        }
    })?;
    if !registered {
        bail!("Event stream registration was refused at {}", run.address);
    }
    let started = source
        .prompt(
            &Prompt::new(run.message.clone()).as_agent(run.agent.clone()).asking(run.model.clone()),
        )
        .await;

    // With its causes: a transport error's own line names only the address,
    // and which route failed, and that a bound ended it, sit beneath it.
    if let Err(error) = started {
        reporter.failed(&format!("{:#}", anyhow::Error::from(error)));

        return reporter.finish();
    }

    loop {
        let event = tokio::select! {
            biased;
            () = outage_expired(&mut outage, budget) => {
                reporter.failed("The event stream did not reconnect before the outage deadline.");
                break;
            }
            event = source.next() => event,
        };
        if outage.borrow().is_some_and(|start| start.elapsed() >= budget) {
            reporter.failed("The event stream did not reconnect before the outage deadline.");
            break;
        }
        let Some(event) = event else {
            reporter.failed("The event stream ended before the turn finished.");
            break;
        };
        let event = match event {
            Ok(Resumed::Event(event)) => *event,
            Ok(Resumed::Gap { .. }) => {
                reporter.open.clear();
                reporter.failed("Event history was lost; the turn's outcome is unknown.");
                break;
            }
            // An eviction, a silent server or a wire this build cannot read
            // ends the stream; reporting it as a failed turn is honest,
            // because a transcript that stopped early is what the caller has.
            Err(error) => {
                reporter.failed(&format!("{:#}", anyhow::Error::from(error)));
                break;
            }
        };

        if event.session_id().as_str() != reporter.session {
            continue;
        }
        if let Event::PermissionRequested { id, tool, title, .. } = &event {
            let reply = if run.auto && !REFUSED.contains(&tool.as_str()) {
                PermissionReply::Once
            } else {
                reporter.rejecting(tool, title);
                PermissionReply::Reject
            };
            // A lost acknowledgement does not tell us whether the server acted.
            // Do not send the decision a second time or wait on an unanswered request.
            if !matches!(tokio::time::timeout(budget, source.reply(id, reply)).await, Ok(Ok(()))) {
                reporter.failed(
                    "The permission reply was not acknowledged; the turn's outcome is unknown.",
                );
                break;
            }

            continue;
        }
        if reporter.apply(&event, run.agent.as_deref()) {
            break;
        }
    }

    reporter.finish()
}

/// Installs the session this run continues, if it continues one.
///
/// Upstream's `session()` (`run.ts:456-533`) minus the fork branches. A
/// `--continue` that finds no root session falls through to a fresh one, which
/// is upstream's behaviour when its listing has no parentless entry
/// (`run.ts:492`, `:510`): the first prompt then mints the session.
async fn select_session(
    engine: &Engine,
    resume_latest: bool,
    named: Option<&str>,
) -> Result<Option<SessionId>> {
    if let Some(named) = named {
        let id = SessionId::from(named.to_owned());

        return match engine.resume(&id).await {
            Ok(_) => Ok(Some(id)),
            // Upstream's wording, because a script that greps for it is
            // greping for upstream's (`run.ts:465`).
            Err(EngineError::SessionNotFound { .. }) => bail!("Session not found"),
            Err(error) => Err(error).context("failed to resume the session"),
        };
    }
    if !resume_latest {
        return Ok(None);
    }

    let roots = engine.sessions().await.context("failed to list the stored sessions")?;
    // Roots only, as `ganja sessions` lists them: a session carrying a parent
    // belongs to the `task` call that spawned it.
    let Some(root) = roots.into_iter().find(|session| session.parent.is_none()) else {
        return Ok(None);
    };
    engine.resume(&root.id).await.context("failed to resume the session")?;

    Ok(Some(root.id))
}

/// Subscribes, prompts, and reports the turn until it ends.
///
/// Answers with what the turn failed with, or [`None`] when it did not — the
/// caller turns that into the exit code after it has closed everything down.
async fn drive(
    engine: &Engine,
    session: Option<SessionId>,
    message: &str,
    command: Option<&str>,
    auto: bool,
    format: Format,
) -> Result<Option<String>> {
    // Before the prompt, always. See the module documentation.
    let mut events = engine.subscribe().await.context("failed to subscribe to the engine")?;

    let started = match command {
        Some(name) => {
            engine
                .send(EngineCommand::RunCommand { name: name.to_owned(), args: message.to_owned() })
                .await
        }
        None => {
            // The composer's `$name` grammar works headless too: the scan is
            // the same `requested_in` the TUI submits through, over the same
            // roots the engine will expand from, so a token nothing answers
            // to stays literal here exactly as it does on a screen.
            let skills = {
                let roots = engine.skill_roots();
                ganja_core::tool::skill::requested_in(
                    message,
                    &ganja_core::tool::skill::discover(&roots),
                )
            };
            engine
                .send(EngineCommand::SendPrompt {
                    text: message.to_owned(),
                    mentions: Vec::new(),
                    skills,
                    session_mentions: Vec::new(),
                    peers: Vec::new(),
                })
                .await
        }
    };

    // Read *after* the prompt and not off an event: a fresh session is minted
    // synchronously inside the send (`engine.rs:1649-1666`), so by the time it
    // returns the id exists, and it is the id every emitted object carries for
    // the rest of the run.
    let id = session
        .map(|id| id.as_str().to_owned())
        .or_else(|| engine.current_session().map(|info| info.id.as_str().to_owned()))
        .unwrap_or_default();

    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let mut reporter = Reporter::new(format, id, &mut out, &mut err).with_effort(engine.effort());

    if let Err(error) = started {
        // Upstream reports a refused prompt and stops without waiting on a
        // turn that never began (`run.ts:866-870`). `failed` records what it
        // reported, so `finish` answers with exactly this error — there is no
        // fallback here, because a fallback would be a branch nothing can
        // reach and a silent exit 0 if that ever stopped being true.
        reporter.failed(&error.to_string());

        return reporter.finish();
    }

    let agent = engine.agent();
    while let Some(event) = events.next().await {
        // Answered here rather than in the reporter, because answering is a
        // command and the reporter only writes.
        if let Event::PermissionRequested { id, tool, title, .. } = &event {
            let reply = if auto {
                PermissionReply::Once
            } else {
                reporter.rejecting(tool, title);
                PermissionReply::Reject
            };
            // A reply nothing is waiting for is defined to be ignored, which
            // is what a reply racing a cancelled turn becomes.
            let _ = engine.send(EngineCommand::ReplyPermission { id: id.clone(), reply }).await;

            continue;
        }
        if reporter.apply(&event, agent.as_deref()) {
            break;
        }
    }

    reporter.finish()
}

/// Writes the account of a turn, in whichever format was asked for.
///
/// Both writers are borrowed rather than resolved here so the whole of what
/// this build emits is exercisable without a process: what an nd-JSON line
/// says, and which channel a warning lands on, are the two things `run` has to
/// get right.
struct Reporter<'a> {
    format: Format,
    /// The run's own session, stamped on every emitted object.
    session: String,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    /// Whether the `> agent · model` header has been written.
    announced: bool,
    /// The effort the turn runs under, which the readable header carries
    /// beside the model. [`None`] — every run before `--effort`, every json
    /// run — leaves the header exactly what it always was.
    effort: Option<String>,
    /// Text parts still streaming, in the order they opened. A text part has
    /// no completion event of its own — the step's `StepFinish` marker is what
    /// closes it (`session.rs`, "writing it also flushes the step's text
    /// part") — so the text is accumulated here and written when the step
    /// ends.
    open: Vec<(PartId, String, Kind)>,
    /// What the turn failed with, if it did.
    failure: Option<String>,
}

impl<'a> Reporter<'a> {
    fn new(
        format: Format,
        session: String,
        out: &'a mut dyn Write,
        err: &'a mut dyn Write,
    ) -> Self {
        Self {
            format,
            session,
            out,
            err,
            announced: false,
            effort: None,
            open: Vec::new(),
            failure: None,
        }
    }

    /// Names the effort the readable header carries beside the model.
    fn with_effort(mut self, effort: Option<String>) -> Self {
        self.effort = effort;

        self
    }

    /// Applies one event, answering whether the turn is over.
    fn apply(&mut self, event: &Event, agent: Option<&str>) -> bool {
        match event {
            // The event's own session is deliberately unread: the id this run
            // stamps on every emitted object is the local it captured before
            // the first event, which is the contract the format hangs on.
            Event::MessageStarted {
                session_id: _,
                message,
            } => self.announce(message, agent),
            Event::PartStarted { part, .. } => match &part.body {
                // Both are opened empty and grown by the deltas below, and
                // both are written when the step closes; which of the two a
                // row is decides the name it is emitted under.
                PartBody::Text { text } => {
                    self.open.push((part.id.clone(), text.clone(), Kind::Text));
                }
                PartBody::ReasoningText { text } => {
                    self.open
                        .push((part.id.clone(), text.clone(), Kind::Reasoning));
                }
                PartBody::StepStart => self.emit(Kind::StepStart, "part", part),
                // The marker that closes the step, so the step's text is
                // written first and this second.
                PartBody::StepFinish { .. } => {
                    self.flush();
                    self.emit(Kind::StepFinish, "part", part);
                }
                // A sealed blob is not thinking a reader could be shown, so it
                // is emitted under no name at all: saying `reasoning` of it
                // would tell a consumer the model said something printable.
                // A tool the *provider* ran (**D489**) arrives finished and
                // is never updated, so it is written here rather than from
                // `updated` — under the tool kind that already exists, because
                // it is an account of a tool that ran and a seventh name would
                // say it is something else. What kind of tool it was is in the
                // part's own body, where a consumer reading the payload finds
                // the `openrouter:` name it carries.
                PartBody::ServerTool { tool, .. } => {
                    self.flush();
                    self.emit(Kind::ToolUse, "part", part);
                    if self.format == Format::Default {
                        let _ = writeln!(self.out, "{RAN} {}", printable(tool));
                    }
                }
                // A teammate's message (**D495**) arrives whole out of a
                // mailbox rather than in deltas, so there is nothing here to
                // open and grow; and it is emitted under none of the six
                // names, for `EffortChanged`'s reason below — what a peer
                // said is not this run's own text, its thinking, or a tool it
                // ran, and a seventh name is a shape no consumer was
                // promised.
                PartBody::Peer { .. }
                | PartBody::Tool { .. }
                | PartBody::File { .. }
                | PartBody::Patch { .. }
                | PartBody::Reasoning { .. } => {}
            },
            Event::PartDelta { part_id, delta, .. } => {
                if let Some((_, text, _)) = self.open.iter_mut().find(|(id, ..)| id == part_id) {
                    text.push_str(delta);
                }
            }
            Event::PartUpdated { part, .. } => self.updated(part),
            Event::MessageFinished { reason, error, .. } => {
                // Whatever a step never closed still belongs to the reader.
                self.flush();
                if *reason == FinishReason::Failed {
                    let error = error
                        .clone()
                        .unwrap_or_else(|| "the turn failed".to_owned());
                    self.failed(&error);
                }

                return true;
            }
            // `run` has no mid-turn agent switch and refuses both plan doors
            // even under `--auto`, so an adoption announcement is unreachable
            // in its own turn; the arm keeps the protocol match honest without
            // inventing a seventh JSON kind for an event it cannot receive.
            Event::AgentChanged { .. } => {}
            Event::PermissionRequested { .. }
            | Event::PermissionReplied { .. }
            | Event::RevertChanged { .. }
            // Nothing steers a headless run: the one prompt is handed over
            // before the turn opens and there is no composer to type a second
            // one into, so the event exists here only to keep the match
            // honest. The steered message itself would render anyway — it
            // arrives as an ordinary `MessageStarted` above.
            | Event::SteerConsumed { .. }
            // An effort switch is session state, not an account of the turn,
            // and this run announced its own `--effort` before the turn
            // began — the same reasoning that leaves `AgentChanged` above
            // unrendered, and the "serialized generically" half of the flag:
            // the six nd-JSON type names have no room for a shape no consumer
            // was promised.
            | Event::EffortChanged { .. }
            // A service-tier choice (**D563**) is session state for the same
            // reason, and a headless run has no door that moves one: what
            // resolves the tier here is the configuration, read before the
            // turn opens.
            | Event::FastChanged { .. }
            // A permission-mode change (**D496**) is the same kind of thing
            // and unreachable besides: what sends one is a team's lead
            // answering a teammate mid-session, and a headless run holds no
            // mailbox anything could reach it through.
            | Event::PermissionModeChanged { .. }
            // Compaction progress is a strip's to draw and a headless run
            // has no strip; the summary it gauges arrives whole as the
            // `MessageStarted` above, which is the account the reader was
            // promised.
            | Event::CompactionProgress { .. }
            // The quad is a dialog's lifecycle, not an account of the turn:
            // a headless run refuses every question before one can be asked,
            // and `--format json`'s six type names have no room for a shape
            // no consumer was promised.
            | Event::QuestionAsked { .. }
            | Event::QuestionReplied { .. }
            // A hold, its settlement and a settlement receipt are a lead's
            // or a sender's surfaces, and a headless run leads no team and
            // sends no `uds:` message of its own — it installs no
            // teammates and binds no socket a peer could reach (the
            // engine's own shutdown docs say exactly that; the plan's M8
            // line) — so none of the three can arrive here. A permanent
            // honest ignore, not a bridge: the gate landed (D523–D525,
            // D534) and these rows keep the match exhaustive for a reader
            // this account never owed anything to.
            | Event::PeerHeld { .. }
            | Event::PeerHoldSettled { .. }
            | Event::PeerReceipt { .. }
            | Event::QuestionRejected { .. } => {}
        }

        false
    }

    /// Writes upstream's `> agent · model` header, once, above the first thing
    /// the model says (`run.ts:705-713`) — with the effort in parentheses
    /// beside the model when the turn runs under one, which is the readable
    /// announcement `--effort` promises.
    fn announce(&mut self, message: &Message, agent: Option<&str>) {
        if self.format == Format::Json || self.announced || message.role != Role::Assistant {
            return;
        }
        self.announced = true;

        let mut model = message.model.as_deref().unwrap_or_default().to_owned();
        if let Some(effort) = &self.effort {
            model = format!("{model} ({effort})");
        }
        let line = match agent {
            Some(agent) => format!("{agent} \u{b7} {model}"),
            None => model,
        };
        let _ = writeln!(self.out, "\n> {}\n", printable(&line));
    }

    /// Reports a tool call that has stopped running.
    ///
    /// Only the two terminal states, as upstream reports only them
    /// (`run.ts:719`): a pending or running call is still going to change.
    fn updated(&mut self, part: &Part) {
        let PartBody::Tool { tool, state, .. } = &part.body else {
            return;
        };

        match state {
            ToolState::Completed { title, .. } => {
                self.emit(Kind::ToolUse, "part", part);
                if self.format == Format::Default {
                    let _ = writeln!(self.out, "{RAN} {}", printable(described(title, tool)));
                }
            }
            ToolState::Error { error, .. } => {
                self.emit(Kind::ToolUse, "part", part);
                if self.format == Format::Default {
                    let _ = writeln!(self.out, "{FAILED} {} failed", printable(tool));
                    // The reason is a diagnostic; the account of what ran is
                    // the payload.
                    let _ = writeln!(self.err, "{}", printable(error));
                }
            }
            ToolState::Pending { .. } | ToolState::Running { .. } => {}
        }
    }

    /// Writes every text part that has finished streaming.
    fn flush(&mut self) {
        for (id, text, kind) in std::mem::take(&mut self.open) {
            if self.format == Format::Json {
                let body = if kind == Kind::Reasoning {
                    PartBody::ReasoningText { text }
                } else {
                    PartBody::Text { text }
                };
                self.emit(kind, "part", &Part { id, body });
                continue;
            }

            // The readable stream carries the answer and not the way to it;
            // see [`TYPES`].
            if kind == Kind::Reasoning {
                continue;
            }

            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let _ = writeln!(self.out, "{trimmed}");
        }
    }

    /// Records what failed the turn, and emits the object that says so.
    ///
    /// Upstream accumulates the same way (`run.ts:783`) and reports each
    /// failure to stderr where it happened; here the caller reports it once,
    /// on its way to the exit code. The two are the same account in the same
    /// order. In `run`'s world `MessageFinished` is still last because both
    /// plan doors are refused here, so no trailing `AgentChanged` can
    /// interleave with a failure; it is one line rather than the same sentence
    /// twice.
    fn failed(&mut self, error: &str) {
        self.emit_value(Kind::Error, "error", Value::from(error));
        self.failure = Some(match self.failure.take() {
            Some(first) => format!("{first}\n{error}"),
            None => error.to_owned(),
        });
    }

    /// Says a permission request was refused because nobody is here to answer
    /// it (`run.ts:806-810`).
    fn rejecting(&mut self, tool: &str, title: &str) {
        let _ = writeln!(
            self.err,
            "! permission requested: {} ({}); auto-rejecting",
            printable(tool),
            printable(title)
        );
    }

    /// Serializes `part` under `field` and writes the line.
    fn emit(&mut self, kind: Kind, field: &str, part: &Part) {
        if self.format != Format::Json {
            return;
        }
        // A `Part` is serde-derived and holds only data the engine put there,
        // so this cannot fail for any part that reached the stream.
        let Ok(value) = serde_json::to_value(part) else {
            return;
        };
        self.emit_value(kind, field, value);
    }

    fn emit_value(&mut self, kind: Kind, field: &str, value: Value) {
        if self.format != Format::Json {
            return;
        }

        let mut object = serde_json::Map::new();
        object.insert("type".to_owned(), Value::from(kind.as_str()));
        object.insert("timestamp".to_owned(), Value::from(millis_now()));
        object.insert("sessionID".to_owned(), Value::from(self.session.clone()));
        object.insert(field.to_owned(), value);

        let _ = writeln!(self.out, "{}", Value::Object(object));
    }

    /// Flushes both channels and hands back what the turn failed with.
    fn finish(mut self) -> Result<Option<String>> {
        self.flush();
        self.out.flush().context("failed to write the turn")?;
        self.err.flush().context("failed to write the diagnostics")?;

        Ok(self.failure)
    }
}

/// What a completed call is called, falling back to the tool's own name.
///
/// A tool's title is written for a person to read and is what upstream renders
/// (`run.ts:99`); an empty one would leave a line saying nothing at all.
fn described<'a>(title: &'a str, tool: &'a str) -> &'a str {
    if title.trim().is_empty() { tool } else { title }
}

/// Combines what was typed with what was piped, upstream's `resolveRunInput`
/// (`run.ts:40-50`).
///
/// The piped text goes last, and an empty half is no half at all — which is
/// what makes `echo hi | ganja run` and `ganja run hi` two spellings of the
/// same message rather than one of them carrying a stray newline.
fn resolve_input(typed: &str, piped: &str) -> String {
    if typed.is_empty() {
        return piped.to_owned();
    }
    if piped.is_empty() {
        return typed.to_owned();
    }

    format!("{typed}\n{piped}")
}

/// Everything on standard input, when standard input is not a terminal.
///
/// Upstream's condition exactly (`run.ts:416`): a terminal is a person, and
/// reading from one would hang the run waiting for a message that was already
/// given on the command line.
///
/// # Errors
///
/// When the pipe cannot be read, or carries something that is not text. A
/// message is text by definition, and guessing at bytes that are not would put
/// replacement characters in front of the model.
fn piped_stdin() -> Result<String> {
    let mut stdin = io::stdin();
    if stdin.is_terminal() {
        return Ok(String::new());
    }

    let mut piped = String::new();
    stdin.read_to_string(&mut piped).context("failed to read the message from standard input")?;

    Ok(piped)
}

/// What this build emits, exercised without a process.
///
/// Everything here is about the two rules a consumer depends on — the set of
/// `type` values, and whose session id is stamped on them — plus the joining
/// rules that decide what the model is actually asked.
#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
