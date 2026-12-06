//! The agent loop: one turn, as many model requests as its tool calls demand.
//!
//! Spec: upstream `packages/opencode/src/session/processor.ts` and
//! `prompt.ts`. A turn repeats — mark a step, ask the model, execute whatever
//! tools it called — until a request ends without tool calls, and everything
//! that happens lands in one assistant message: step markers, streamed text,
//! and each tool call from `Pending` through `Completed` or `Error`.
//!
//! Tool results are information, never control flow. A refused permission, an
//! unknown tool, unparseable arguments, a tool that failed — each becomes the
//! error text the model reads on the next request, and the loop continues.
//! Upstream stops the turn on a refusal unless
//! `experimental.continue_loop_on_deny` is set; this port adopts the continue
//! behaviour outright, because a refusal answers one call, not the question
//! the user asked. The two ways a turn ends early are the two that mean it:
//! the user cancelled, or the provider died.
//!
//! There is no step cap. Upstream's processor has none either — the bound in
//! `prompt.ts` is `agent.steps ?? Infinity`, off by default — so the escape
//! hatch is [`CancelTurn`](crate::protocol::Command::CancelTurn), exactly as
//! it is upstream.
//!
//! P4 makes the loop write itself through. On a persistent engine every
//! envelope and part reaches [`crate::storage`] as it happens, an over-budget
//! session is summarized before the turn begins (spec: upstream
//! `packages/core/src/session/compaction.ts`, which wins over
//! `packages/opencode/src/session/compaction.ts` where the two diverge), and
//! a completed turn on an untitled session earns one (spec: upstream
//! `packages/opencode/src/session/prompt.ts`, `ensureTitle`). None of this
//! exists on an in-memory engine — no store, no write-through, no title, no
//! compaction — which is what keeps golden, scripted and PTY runs
//! deterministic. A persistence failure is a warning, never a dead turn:
//! losing the disk must not kill the conversation.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::StreamExt as _;
use futures::stream::BoxStream;
// D552: the two sentences live in ganja-tool; see permission_text.
use ganja_tool::permission_text::{DENIED_PREFIX, REJECTED};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::catalog;
use crate::config::CompactThreshold;
use crate::engine::{Fanout, PendingSwitch, RecordSwitch};
use crate::permission::{CallDecision, Decision, Permissions};
use crate::protocol::{
    Event, FinishReason, Message, Part, PartBody, PartId, PermissionId, PermissionReply,
    QuestionAnswer, QuestionId, QuestionInfo, QuestionOption, QuestionSource, Role, ToolState,
    Usage, now,
};
use crate::provider::{COMPOSING, ChatRequest, Provider, ProviderError, ProviderEvent};
use crate::storage::{SessionId, SessionInfo, Storage, StorageError};
use crate::tool::{
    Credentials, FileTimes, Registry, Tool, ToolCtx, ToolError, ToolOutput, question, send_message,
    shell, skill,
};

/// Temporarily fails only completed-envelope writes for one session in debug builds.
///
/// Storage saves the completed envelope before publishing `MessageFinished`. Tests
/// of recovery after a stream gap need to distinguish a missing completion stamp
/// from a turn still running, without changing the success of part writes. The
/// guard is opt-in, session-scoped and removed on drop; release builds omit it.
#[cfg(debug_assertions)]
#[derive(Debug)]
pub struct CompletedEnvelopeFailure {
    session: SessionId,
}

#[cfg(debug_assertions)]
static COMPLETED_ENVELOPE_FAILURES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<SessionId, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

#[cfg(debug_assertions)]
impl CompletedEnvelopeFailure {
    /// Fails completed-envelope writes for `session` until every matching guard drops.
    #[must_use]
    pub fn new(session: SessionId) -> Self {
        *COMPLETED_ENVELOPE_FAILURES
            .lock()
            .expect("fault registry is never poisoned")
            .entry(session.clone())
            .or_default() += 1;
        Self { session }
    }

    fn active(session: &SessionId) -> bool {
        COMPLETED_ENVELOPE_FAILURES
            .lock()
            .expect("fault registry is never poisoned")
            .contains_key(session)
    }
}

#[cfg(debug_assertions)]
impl Drop for CompletedEnvelopeFailure {
    fn drop(&mut self) {
        let mut failures =
            COMPLETED_ENVELOPE_FAILURES.lock().expect("fault registry is never poisoned");
        if let Some(count) = failures.get_mut(&self.session) {
            *count -= 1;
            if *count == 0 {
                failures.remove(&self.session);
            }
        }
    }
}

/// What the model reads when a rule refuses a call before anyone is asked.
///
/// The sentence's own bytes are [`ganja_tool::permission_text::DENIED_PREFIX`];
/// what is composed here is the rendered rules after it. They travel with the
/// message, as upstream's do: a model told only that it may not do something
/// tries the same thing spelled differently, where one told *which rule*
/// stopped it can work out what else the rule covers.
fn denied(rules: &[crate::permission::Rule]) -> String {
    let rendered = serde_json::to_string(rules).unwrap_or_else(|_| "[]".to_owned());

    format!("{DENIED_PREFIX}{rendered}")
}

/// What a buffered call reads when the provider died before it could run.
///
/// No upstream analogue: the AI SDK executes tools mid-stream, so a provider
/// that dies never leaves a parsed-but-unstarted call behind. Here calls run
/// after the stream ends, and a part that opened `Pending` has to close.
const STRANDED: &str = "the provider failed before this call could run";

/// What a placeholder row (**D559**) is closed with when nothing is left to
/// name it: the wire announced the call as the model began it, and no start
/// ever named it — either the server never sent the call, or the wire refused
/// it before the engine could see it (a tool off the roster, another server's
/// call, arguments it could not read). One sentence true of both, since the
/// engine cannot tell them apart and nothing ran in either.
///
/// Written for the person reading the transcript, and for nobody else — the
/// one wire that sends [`COMPOSING`] leaves a row still carrying it out of
/// every state it composes (`cursor/history`), so no model ever reads this.
const UNSENT: &str = "the model began this call, but it never reached a tool, so nothing ran";

/// Upstream `tool/invalid.ts`: a call that cannot run is answered through the
/// `invalid` tool, and this is the shape of its output.
fn invalid_call(detail: &str) -> String {
    format!("The arguments provided to the tool are invalid: {detail}")
}

/// What the model reads when a `PreToolUse` hook refused a call.
///
/// `reason` is the hook's own words — its stderr on an exit 2, or its
/// `permissionDecisionReason` — and it is quoted whole, because the point of
/// blocking with a message is that the model is told what to do differently.
/// The sentence around it names the hook so the model does not read a refusal
/// somebody's script wrote as a refusal the person just gave.
///
/// Rendered from [`ganja_tool::permission_text::HOOK_REFUSED_PREFIX`] rather
/// than spelled here, because a wire has to be able to *recognise* this
/// sentence: `claude-code` answers the CLI's `can_use_tool` and must tell a
/// refusal from a failed tool without being able to see the engine
/// (`permission_text::is_refusal`). Two copies of one sentence would drift on
/// the first reword, and the drift would be a permission refusal silently
/// reported as a tool error.
fn blocked_by_hook(reason: &str) -> String {
    format!("{}{reason}", ganja_tool::permission_text::HOOK_REFUSED_PREFIX)
}

/// Environment variable that opts the fake provider into a real title
/// request. Unset — the default — a fake session takes the fallback title
/// without any provider call, because scripted demos and PTY tests count
/// every request and a hidden one would desynchronize their scripts.
pub const FAKE_TITLE_ENV: &str = "GANJA_FAKE_TITLE";

/// How long a streamed text fragment may sit unwritten. Each delta rewrites
/// the part's whole file, so writing every fragment would turn a fast stream
/// into a disk benchmark; a quarter second of loss is what a `kill -9` is
/// allowed to cost.
const TEXT_FLUSH: Duration = Duration::from_millis(250);

/// How long a cancelled tool is still polled before its future is abandoned.
///
/// A tool cleans up *inside* the future it returned: the shell tool kills its
/// command's process group there (`tool/shell.rs`, `kill_tree`). Dropping
/// that future the instant a cancel lands — which is what losing a plain race
/// does — never reaches that code, so the handle's own `kill_on_drop` takes
/// the direct child and everything the command forked keeps running; a
/// cancelled `sleep 300` outlives the turn. So the cancel signals the token
/// the tool watches and then keeps polling the same future for this long.
///
/// It is a ceiling, not a wait: the tool returning ends it, so the slowest
/// builtin cleanup (the shell tool's 200ms `SIGTERM` grace plus its 100ms
/// output drain) fits inside it with room to spare, a tool that ignores the
/// cancel costs the turn no more than this, and a turn with no tool running
/// never reaches it at all.
const TOOL_CANCEL_GRACE: Duration = Duration::from_millis(500);

/// Characters a fallback title keeps of the first prompt.
const FALLBACK_TITLE_CHARS: usize = 50;

/// What a passed-over `small_model` is called in the one line that reports it,
/// so the log names the key somebody wrote rather than this module's field.
const SMALL_MODEL_KEY: &str = "the config's `small_model` key";

/// The whole of the synthetic user message a `!` passthrough writes, ported
/// verbatim from upstream `packages/opencode/src/session/prompt.ts`
/// (`shellImpl`). The model reads it as the reason a `bash` call it never made
/// is sitting in the transcript.
const SHELL_NOTICE: &str = "The following tool was executed by the user";

// What an `@`-mentioned file is labelled as moved to `crate::attachment`:
// the mime is the extension's now, `text/plain` for everything outside the
// allowlist. Upstream also mints `application/x-directory` for a directory,
// which ganja does not attach at all (deviation: mentions-resolve-files-only).

/// Characters of a tool's output the summarize request is shown, upstream
/// core's `TOOL_OUTPUT_MAX_CHARS`. Counted in characters where upstream
/// counts UTF-16 units, because a byte slice at 2000 could split a code
/// point.
const TOOL_OUTPUT_MAX_CHARS: usize = 2_000;

/// Tokens reserved for the summary reply, upstream core's
/// `SUMMARY_OUTPUT_TOKENS`: a summarize prompt estimated past
/// `context_window` minus this is not sent at all.
const SUMMARY_OUTPUT_TOKENS: u64 = 4_096;

/// The system prompt of a title request, ported verbatim from upstream
/// `packages/opencode/src/agent/prompt/title.txt` (MIT; see
/// `THIRD_PARTY_NOTICES.md`).
const TITLE_PROMPT: &str = r#"You are a title generator. You output ONLY a thread title. Nothing else.

<task>
Generate a brief title that would help the user find this conversation later.

Follow all rules in <rules>
Use the <examples> so you know what a good title looks like.
Your output must be:
- A single line
- ≤50 characters
- No explanations
</task>

<rules>
- you MUST use the same language as the user message you are summarizing
- Title must be grammatically correct and read naturally - no word salad
- Never include tool names in the title (e.g. "read tool", "bash tool", "edit tool")
- Focus on the main topic or question the user needs to retrieve
- Vary your phrasing - avoid repetitive patterns like always starting with "Analyzing"
- When a file is mentioned, focus on WHAT the user wants to do WITH the file, not just that they shared it
- Keep exact: technical terms, numbers, filenames, HTTP codes
- Remove: the, this, my, a, an
- Never assume tech stack
- Never use tools
- NEVER respond to questions, just generate a title for the conversation
- The title should NEVER include "summarizing" or "generating" when generating a title
- DO NOT SAY YOU CANNOT GENERATE A TITLE OR COMPLAIN ABOUT THE INPUT
- Always output something meaningful, even if the input is minimal.
- If the user message is short or conversational (e.g. "hello", "lol", "what's up", "hey"):
  → create a title that reflects the user's tone or intent (such as Greeting, Quick check-in, Light chat, Intro message, etc.)
</rules>

<examples>
"debug 500 errors in production" → Debugging production 500 errors
"refactor user service" → Refactoring user service
"why is app.js failing" → app.js failure investigation
"implement rate limiting" → Rate limiting implementation
"how do I connect postgres to my API" → Postgres API connection
"best practices for React hooks" → React hooks best practices
"@src/auth.ts can you add refresh token support" → Auth refresh token support
"@utils/parser.ts this is broken" → Parser bug fix
"look at @config.json" → Config review
"@App.tsx add dark mode toggle" → Dark mode toggle in App
</examples>"#;

/// What the title request asks, ported verbatim from upstream
/// `packages/opencode/src/session/prompt.ts` (`ensureTitle`).
const TITLE_INSTRUCTION: &str = "Generate a title for this conversation:\n";

/// The summary shape a compaction request demands, ported verbatim from
/// upstream `packages/core/src/session/compaction.ts` (`SUMMARY_TEMPLATE`,
/// MIT; see `THIRD_PARTY_NOTICES.md`).
const SUMMARY_TEMPLATE: &str = r#"Output exactly the Markdown structure shown inside <template> and keep the section order unchanged. Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Important Details
- [constraints/preferences, decisions and why, important facts/assumptions, exact context needed to continue, or "(none)"]

## Work State
### Completed
- [finished work, verified facts, or changes made; otherwise "(none)"]

### Active
- [current work, partial changes, or investigation state; otherwise "(none)"]

### Blocked
- [blockers, failing commands, or unknowns; otherwise "(none)"]

## Next Move
1. [immediate concrete action, or "(none)"]
2. [next action if known, or "(none)"]

## Relevant Files
- [file or directory path: why it matters, or "(none)"]
</template>

Rules:
- Keep every section, even when empty.
- Use terse bullets, not prose paragraphs.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers when known.
- Do not mention the summary process or that context was compacted."#;

/// What a summarize request says when a prior summary exists, ported verbatim
/// from upstream `packages/core/src/session/compaction.ts`
/// (`SUMMARY_UPDATE_INSTRUCTIONS`, v1.18.22; MIT, see
/// `THIRD_PARTY_NOTICES.md`).
const SUMMARY_UPDATE_INSTRUCTIONS: &str = r#"The <prior-summary> summarizes everything that happened before the <conversation>. Construct a new summary that combines both. The <prior-summary> is discarded after this: anything you do not carry into the new summary is lost.

When combining:
- Carry forward objectives, constraints, user directives, decisions, and parallel workstreams from the <prior-summary> even when the <conversation> does not mention them. Drop only what is finished and no longer needed.
- The <conversation> is more recent than the <prior-summary>. Where they conflict, the conversation wins: state the corrected fact and drop the old claim.
- Add new progress, decisions, constraints, and context from the conversation.
- Move completed work from "Active" to "Completed".
- If a blocker has been resolved, update the summary to reflect that while keeping any details still needed to continue the work.
- Update "Objective" and "Next Move" to reflect the current work state."#;

/// What the engine keeps about the turn in flight; holding one is what makes
/// the engine busy.
pub(crate) struct TurnHandle {
    /// Stops the turn: the provider stream, a running tool, a permission wait.
    pub(crate) cancel: CancellationToken,
    /// The waits a reply command answers, by request id. Shared with the turn
    /// task, which opens and closes them; several can be open at once, because
    /// a step's batched `task` calls each run a child that may ask.
    pub(crate) permission: Arc<std::sync::Mutex<PendingReplies>>,
    /// Messages a [`Command::Steer`] left for this turn to take on, and the
    /// ones it already took. Shared with the turn task, which is the only
    /// thing that drains it — the same per-turn-cell shape as the permission
    /// wait above, and for the same reason: the engine's command paths never
    /// reach into a running turn except through a cell the turn owns.
    ///
    /// [`Command::Steer`]: crate::protocol::Command::Steer
    pub(crate) steer: Arc<std::sync::Mutex<Steering>>,
}

/// One mid-turn message, as a [`Command::Steer`] handed it over.
///
/// [`Command::Steer`]: crate::protocol::Command::Steer
pub(crate) struct SteerInput {
    /// The frontend's correlation id, echoed back as
    /// [`Event::SteerConsumed`] the moment this becomes a message.
    pub(crate) id: String,
    pub(crate) text: String,
    /// Read when the request carrying this message is built, never here: a
    /// steer's mentions obey the same read-at-send rule a prompt's do.
    pub(crate) mentions: Vec<crate::protocol::Mention>,
    /// Skills the message's `$name` tokens invoked, resolved when the drain
    /// builds the message — the same read-at-send rule, so a skill edited
    /// between the steer and the step boundary is read as it stands then.
    pub(crate) skills: Vec<String>,
    /// Messages teammates wrote, becoming parts when the drain builds the
    /// message. Unlike a mention these carry their content already: a
    /// teammate's sentence is not a reference to something that could be
    /// re-read later, it is what was said.
    pub(crate) peers: Vec<crate::protocol::team::PeerPayload>,
    /// `@`-mention tokens naming a teammate or a live session, resolved the
    /// same read-at-send way a prompt's are — see
    /// [`TurnKind::Prompt::session_mentions`].
    pub(crate) session_mentions: Vec<String>,
}

/// The running turn's mailbox: what has been handed to it, and what it has
/// already taken.
///
/// Both halves live in one cell because they are two views of the same queue
/// and are only ever moved together — a drain pops from [`waiting`] and pushes
/// to [`consumed`] under one lock, so no reader can see a message that has
/// left the first and not yet reached the second.
///
/// [`waiting`]: Steering::waiting
/// [`consumed`]: Steering::consumed
#[derive(Default)]
pub(crate) struct Steering {
    /// Messages that arrived and have not been drained. A cancelled turn
    /// leaves them here untouched: nobody consumed them, no
    /// [`Event::SteerConsumed`] claimed they were, and the frontend's own
    /// fallback lane owns them from the [`Event::MessageFinished`] onward.
    ///
    /// The same is true of a turn that has no step loop to drain them with —
    /// a `!` passthrough or a compaction, neither of which asks the model
    /// anything. A steer sent into one of those is accepted (the slot *is*
    /// occupied) and simply never consumed, which is the honest answer: there
    /// was no model request for it to join.
    waiting: Vec<SteerInput>,
    /// The user messages already drained, in drain order.
    ///
    /// They are *appended after* the assistant message in both the requests
    /// this turn builds and the history it leaves behind, which is the order
    /// their stored ids already sort in — the assistant's id was minted when
    /// the turn opened, before any of these existed. A resumed session
    /// therefore replays exactly what the live turn asked.
    consumed: Vec<Message>,
}

impl Steering {
    /// Hands `input` to the turn. Called from the engine's command path, never
    /// from the turn task.
    pub(crate) fn push(&mut self, input: SteerInput) {
        self.waiting.push(input);
    }

    /// Everything waiting, taken in arrival order and left for the caller to
    /// turn into messages.
    fn take_waiting(&mut self) -> Vec<SteerInput> {
        std::mem::take(&mut self.waiting)
    }
}

/// Every open request the person owes an answer to, by the id a reply names.
///
/// **A registry, where there used to be one cell.** The single slot was correct
/// for exactly as long as a turn could only ever be blocked inside one call:
/// the tool that raised the request had not returned, so nothing else could
/// have raised another. A step that fans several `task` calls out at once
/// retires that premise — two children can be sitting in two dialogs, and a
/// second request must not evict the first's channel (**D462**).
///
/// Two maps rather than one keyed by a discriminated id, which keeps the
/// property the single cell got from its enum: a `ReplyQuestion` naming a
/// permission id finds nothing, rather than finding a permission wait that
/// expected a decision. Nothing here is ever iterated to answer a reply —
/// every route is a lookup by the exact id the wire carried.
///
/// Entries are removed by **their own id**, never by taking whatever is there.
/// That distinction is the whole migration: with one cell "clear the slot" and
/// "clear my request" were the same sentence, and with several they are not.
#[derive(Default)]
pub(crate) struct PendingReplies {
    /// Open permission dialogs, answered by [`Command::ReplyPermission`].
    ///
    /// [`Command::ReplyPermission`]: crate::protocol::Command::ReplyPermission
    permissions: HashMap<PermissionId, oneshot::Sender<PermissionReply>>,
    /// Open questions, answered by [`Command::ReplyQuestion`] or dismissed by
    /// [`Command::RejectQuestion`].
    ///
    /// [`Command::ReplyQuestion`]: crate::protocol::Command::ReplyQuestion
    /// [`Command::RejectQuestion`]: crate::protocol::Command::RejectQuestion
    questions: HashMap<QuestionId, oneshot::Sender<Answered>>,
}

impl PendingReplies {
    /// Whether this session is waiting on nobody: no permission dialog and no
    /// question is open.
    ///
    /// Read by the continuation blocker, which must never put a synthetic
    /// instruction in front of a question the user has not answered yet — see
    /// `continue_for_the_team`, which also says why that arm is defensive
    /// rather than reachable today.
    pub(crate) fn is_empty(&self) -> bool {
        self.permissions.is_empty() && self.questions.is_empty()
    }

    /// Registers a permission dialog nobody has answered yet.
    ///
    /// Crate-visible rather than module-private since P25: `subagent.rs`'s
    /// teammate door raises a dialog of its own — the spawn gate's — on the
    /// calling turn's fanout, and a request published without an entry here
    /// would be one no reply could ever reach.
    pub(crate) fn open_permission(
        &mut self,
        id: PermissionId,
        sender: oneshot::Sender<PermissionReply>,
    ) {
        self.permissions.insert(id, sender);
    }

    /// Registers a question nobody has answered yet.
    fn open_question(&mut self, id: QuestionId, sender: oneshot::Sender<Answered>) {
        self.questions.insert(id, sender);
    }

    /// Forgets one request, by its own id. Called by the wait that opened it,
    /// on every path that leaves without an answer.
    ///
    /// Crate-visible for [`PendingReplies::open_permission`]'s reason: whoever
    /// may open one owes the close on every path that gives up.
    pub(crate) fn close_permission(&mut self, id: &PermissionId) {
        self.permissions.remove(id);
    }

    /// The same for a question.
    fn close_question(&mut self, id: &QuestionId) {
        self.questions.remove(id);
    }

    /// Hands `reply` to the permission wait that named `id`, and reports
    /// whether one was there to take it.
    pub(crate) fn answer_permission(&mut self, id: &PermissionId, reply: PermissionReply) -> bool {
        // A closed receiver means the turn is already tearing down, which is
        // the same race as replying after the turn ended.
        self.permissions.remove(id).is_some_and(|sender| sender.send(reply).is_ok())
    }

    /// The same for a question, which one command answers and another
    /// dismisses.
    pub(crate) fn answer_question(&mut self, id: &QuestionId, answered: Answered) -> bool {
        self.questions.remove(id).is_some_and(|sender| sender.send(answered).is_ok())
    }

    /// How many requests are open right now — what a status line counts.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.permissions.len() + self.questions.len()
    }
}

/// What answered a question.
///
/// A dismissal is its own value rather than an empty answer list, because
/// upstream draws the same line: `question.rejected` carries its own payload,
/// the waiting call fails instead of completing, and a consumer that read a
/// dismissal as "answered nothing" would have to invent answers nobody gave.
pub(crate) enum Answered {
    /// The person's picks, one list per question, in the order asked.
    Replied(Vec<QuestionAnswer>),
    /// The person dismissed the question.
    Rejected,
}

/// What a persistent engine keeps beside the transcript: the store, and which
/// of its sessions is live. Shared between the engine, the turn task and the
/// detached title task, which is why the live half sits behind its own lock —
/// the one lock every session-info write goes through.
pub(crate) struct SessionState {
    pub(crate) storage: Storage,
    pub(crate) live: std::sync::Mutex<LiveSession>,
}

/// The session under the engine right now, plus bookkeeping that belongs to
/// this run of it rather than to the disk.
#[derive(Default)]
pub(crate) struct LiveSession {
    /// The current session's record; [`None`] until a prompt creates one or a
    /// resume installs one.
    pub(crate) info: Option<SessionInfo>,
    /// Whether this session has already logged that its model is not in the
    /// catalog and therefore will never auto-compact. Once per session, not
    /// once per turn: the warning is advice, not a metronome.
    pub(crate) warned_uncataloged: bool,
}

/// Write-through state for one turn of a persistent engine.
///
/// Every write is synchronous and happens on the turn task deliberately: the
/// files are small, `save_part` replaces whole files so two writes racing out
/// of order would persist stale content, and the turn task is the lane built
/// to absorb backpressure — the render loop sits on the other side of the
/// bounded event channel either way. A failed write is a warning and the turn
/// continues; losing the disk must not kill the conversation.
pub(crate) struct Persist {
    pub(crate) state: Arc<SessionState>,
    /// Session this turn writes into, pinned at start; resume is refused
    /// while a turn is in flight, so it cannot be retargeted mid-turn.
    pub(crate) session: SessionId,
    inner: std::sync::Mutex<PersistInner>,
}

/// The mutable half of [`Persist`], behind a lock only because the turn task
/// reaches it through `&Turn`; nothing else ever holds it.
#[derive(Default)]
struct PersistInner {
    /// Text part with unwritten deltas, and when the oldest of them arrived.
    dirty: Option<(PartId, Instant)>,
    /// Whether the assistant envelope reached the disk at `MessageStarted`;
    /// the finish rewrite only makes sense for a message the disk has met.
    assistant_saved: bool,
    /// Input tokens of the most recent request that reported usage, which is
    /// what [`SessionInfo::context_tokens`] becomes at finish.
    last_input: Option<u64>,
    /// What this turn's summarize request spent, when compaction ran.
    summary_usage: Option<Usage>,
}

impl Persist {
    pub(crate) fn new(state: Arc<SessionState>, session: SessionId) -> Self {
        Self { state, session, inner: std::sync::Mutex::new(PersistInner::default()) }
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, PersistInner> {
        self.inner.lock().expect("the write-through state is never poisoned")
    }

    /// One warning per failed write, naming the session so a log reader can
    /// tell which conversation is running on memory alone.
    fn complain(&self, what: &str, error: &StorageError) {
        tracing::warn!(
            session = self.session.as_str(),
            what,
            %error,
            "a write-through failed; the conversation continues in memory"
        );
    }

    /// The user's message, envelope and parts, before the provider hears the
    /// prompt: a `kill -9` mid-stream must still preserve what was asked.
    fn user(&self, message: &Message) {
        if let Err(error) = self.state.storage.save_message(&self.session, message) {
            self.complain("the user envelope", &error);
        }
        for part in &message.parts {
            self.write(message, part);
        }
    }

    /// The assistant envelope as the turn opens it. `time.completed` is
    /// absent on disk until the finish rewrite, and that absence is the
    /// crash marker resume reads.
    fn assistant_open(&self, message: &Message) {
        if let Err(error) = self.state.storage.save_message(&self.session, message) {
            self.complain("the assistant envelope", &error);
        }
        self.locked().assistant_saved = true;
    }

    /// One part, immediately. A dirty text part is flushed first so the disk
    /// never sees parts in an order the stream did not produce.
    fn part_now(&self, owner: &Message, part: &Part) {
        let stale = match self.locked().dirty.take() {
            Some((id, _)) if id != part.id => Some(id),
            // Writing the dirty part itself is the flush.
            Some(_) | None => None,
        };
        if let Some(id) = stale {
            self.write_by_id(owner, &id);
        }

        self.write(owner, part);
    }

    /// Notes that a text part grew, writing it through only when the oldest
    /// unwritten delta is [`TEXT_FLUSH`] old.
    fn text_delta(&self, owner: &Message, part_id: &PartId) {
        let flush = {
            let mut inner = self.locked();
            match &inner.dirty {
                None => {
                    inner.dirty = Some((part_id.clone(), Instant::now()));
                    None
                }
                Some((id, since)) if id == part_id => {
                    if since.elapsed() >= TEXT_FLUSH {
                        inner.dirty = None;
                        Some(part_id.clone())
                    } else {
                        None
                    }
                }
                // A different part is dirty — a step boundary already flushes
                // between text parts, but the invariant is cheap to keep
                // locally: flush the old one, start the clock on the new one.
                Some((id, _)) => {
                    let stale = id.clone();
                    inner.dirty = Some((part_id.clone(), Instant::now()));
                    Some(stale)
                }
            }
        };
        if let Some(id) = flush {
            self.write_by_id(owner, &id);
        }
    }

    /// Writes the dirty text part, if any: part close, step end and turn
    /// finish all owe the disk whatever text is still pending.
    fn flush_text(&self, owner: &Message) {
        if let Some((id, _)) = self.locked().dirty.take() {
            self.write_by_id(owner, &id);
        }
    }

    /// When the dirty text part must reach the disk, for the stream loop to
    /// sleep against; [`None`] when nothing is pending.
    fn flush_deadline(&self) -> Option<Instant> {
        self.locked().dirty.as_ref().map(|(_, since)| *since + TEXT_FLUSH)
    }

    fn note_input_tokens(&self, tokens: u64) {
        self.locked().last_input = Some(tokens);
        // Written through to the live record in memory as well, because the
        // context meter polls `Engine::context_estimate` off it *while* the
        // turn runs — a measure only moved at finish left the gauge frozen
        // for the whole of a long turn (2026-08-15). The disk write stays at
        // [`Persist::finish`]; a gauge does not need durability.
        let mut live = self.state.live.lock().expect("the live session is never poisoned");
        if let Some(info) = live.info.as_mut()
            && info.id == self.session
        {
            info.context_tokens = tokens;
        }
    }

    fn note_summary_usage(&self, usage: Option<Usage>) {
        self.locked().summary_usage = usage;
    }

    fn save_completed_envelope(&self, assistant: &Message) -> Result<(), StorageError> {
        #[cfg(debug_assertions)]
        if CompletedEnvelopeFailure::active(&self.session) {
            return Err(StorageError::Io {
                path: PathBuf::from("completed-envelope"),
                source: std::io::Error::other("injected completed-envelope write failure"),
            });
        }
        self.state.storage.save_message(&self.session, assistant)
    }

    /// The turn's closing writes: the assistant envelope again — now carrying
    /// its usage and completion stamp — then the session record with the
    /// turn's spend summed in, `context_tokens` moved to what the last
    /// request reported, and the fallback title installed when one applies.
    fn finish(&self, assistant: &Message, fallback_title: Option<String>) {
        self.flush_text(assistant);

        let (assistant_saved, last_input, summary_usage) = {
            let inner = self.locked();
            (inner.assistant_saved, inner.last_input, inner.summary_usage)
        };

        if assistant_saved && let Err(error) = self.save_completed_envelope(assistant) {
            self.complain("the finished assistant envelope", &error);
        }

        let mut live = self.state.live.lock().expect("the live session is never poisoned");
        let Some(info) = live.info.as_mut() else {
            return;
        };
        if info.id != self.session {
            return;
        }

        if let Some(spent) = summary_usage {
            info.usage = add_usage(info.usage, spent);
        }
        if let Some(spent) = assistant.usage {
            info.usage = add_usage(info.usage, spent);
        }
        if let Some(tokens) = last_input {
            info.context_tokens = tokens;
        }
        if info.title.is_none()
            && let Some(title) = fallback_title.filter(|title| !title.is_empty())
        {
            info.title = Some(title);
        }
        info.updated = now();

        if let Err(error) = self.state.storage.save_info(info) {
            self.complain("the session record", &error);
        }
    }

    /// The boundary's durable half of a plan approval: the same row write
    /// `remember_selection` produces, made from what the turn already holds —
    /// `run_turn` has no engine to ask. The model rides along because the
    /// row's two selection fields are written together everywhere else, and
    /// a mid-turn model switch is refused Busy, so the turn's model *is* the
    /// active one.
    fn remember_agent(&self, agent: &str, model: &str) {
        let mut live = self.state.live.lock().expect("the live session is never poisoned");
        let Some(info) = live.info.as_mut() else {
            return;
        };
        if info.id != self.session {
            return;
        }

        info.agent = Some(agent.to_owned());
        info.model = Some(model.to_owned());
        info.updated = now();
        if let Err(error) = self.state.storage.save_info(info) {
            self.complain("the approved agent switch", &error);
        }
    }

    /// The durable half of an activation (**D492**): the same single-field,
    /// in-place `live.info` write [`Persist::remember_agent`] makes, run at
    /// every call's `finish` and gated on growth against the row's
    /// last-written value.
    ///
    /// Root-scoped by the guard below — a child's persist targets the
    /// child's own row, so `live.info` (the root's) never matches it and the
    /// write no-ops; the shared in-memory set carries the child's inserts to
    /// the parent's next `finish` instead. Never a full [`Persist::finish`],
    /// whose usage summing belongs to the turn tail alone: a mid-turn-flushed
    /// row carries pre-tail `usage`/`context_tokens` on purpose, the same
    /// staleness a crash before any tail write has always had.
    fn flush_activated(&self, activated: &std::collections::BTreeSet<String>) {
        let mut live = self.state.live.lock().expect("the live session is never poisoned");
        let Some(info) = live.info.as_mut() else {
            return;
        };
        if info.id != self.session {
            return;
        }
        if activated.is_subset(&info.activated_tools) {
            return;
        }

        info.activated_tools.extend(activated.iter().cloned());
        info.updated = now();
        if let Err(error) = self.state.storage.save_info(info) {
            self.complain("the activated tools", &error);
        }
    }

    /// The one call that touches `save_part`, so every write shares the
    /// warning path.
    fn write(&self, owner: &Message, part: &Part) {
        if let Err(error) = self.state.storage.save_part(&self.session, &owner.id, part) {
            self.complain("a part", &error);
        }
    }

    fn write_by_id(&self, owner: &Message, part_id: &PartId) {
        match owner.parts.iter().find(|part| part.id == *part_id) {
            Some(part) => self.write(owner, part),
            None => tracing::debug!(
                part = part_id.as_str(),
                "a dirty text part left its message before it was flushed"
            ),
        }
    }
}

/// What a turn is for.
///
/// All three end the same way — one [`Event::MessageFinished`], the busy slot
/// released — because a frontend's idle/busy state is the slot, and a turn that
/// ended without saying so would leave it stuck.
pub(crate) enum TurnKind {
    /// The ordinary one: answer what the user said.
    Prompt {
        /// Files the user attached, which become [`PartBody::File`] parts on
        /// their message and are read when a request is built.
        mentions: Vec<crate::protocol::Mention>,
        /// Skills the user's `$name` tokens invoked, resolved against
        /// [`Turn::skill_roots`] when the message is built — see
        /// [`skill_parts`].
        skills: Vec<String>,
        /// Messages teammates wrote, which become [`PartBody::Peer`] parts on
        /// the user's message — see [`peer_parts`] (**D495**).
        peers: Vec<crate::protocol::team::PeerPayload>,
        /// `@`-mention tokens naming a teammate or a live session, resolved
        /// against [`Turn::identity`] when the message is built — see
        /// [`session_mention_parts`] (**D528**, **D529**). Read-at-send, the
        /// same rule a file mention follows: what the token points at now,
        /// not at the moment it was typed.
        session_mentions: Vec<String>,
        /// The slash line this prompt was expanded from, as the person typed
        /// it, which the user message carries as [`Message::command`]
        /// (**D561**). Filled by the engine's command expansion alone; a
        /// prompt a person typed, a teammate's delivery and a subagent's
        /// brief all leave it [`None`].
        command: Option<String>,
    },
    /// Run a command the *user* typed and put it and its output in the
    /// transcript, without asking the model anything. Upstream's `!`
    /// passthrough.
    Shell {
        /// What to run, verbatim.
        command: String,
    },
    /// Summarize the conversation and continue from the summary, without
    /// asking the model anything else.
    Compact,
}

/// Everything one turn needs, gathered so the spawned task takes one argument.
///
/// A root turn — what a person's prompt, `!` command or compaction starts —
/// is built as a plain literal by the engine: it is the session's turn, holds
/// the busy slot a frontend reads as idle, carries the read log and the
/// snapshots the whole session shares, and is the only kind that may spawn a
/// subagent at all. All of that is the engine's to vary; the fixed points of
/// a child's turn are [`Turn::child`]'s.
pub(crate) struct Turn {
    pub(crate) provider: Arc<dyn Provider>,
    /// The session every event this turn emits names: the engine's current
    /// one for a root turn, and the child's own stored session for a
    /// subagent's — whose private stream is addressed honestly even though
    /// only the watcher ever reads it.
    pub(crate) session_id: SessionId,
    pub(crate) model: String,
    /// The config's `small_model`, verbatim, for the one request that may ask
    /// something other than [`Turn::model`]: the title.
    ///
    /// Unresolved on purpose — the spec carries a provider, and whether it
    /// binds is a question about the provider *this* turn runs as, answered
    /// where the title is asked. [`None`] is a config that named none, and
    /// every scripted and golden run.
    pub(crate) small_model: Option<String>,
    /// The option map of the catalog effort this turn runs under, resolved
    /// by the engine against [`Turn::model`] before the turn started. Rides
    /// the step and summarize requests — the two that ask this turn's model —
    /// and never the title request, which asks a stablemate the name was
    /// never validated against. Empty means no effort.
    pub(crate) effort_options: serde_json::Map<String, serde_json::Value>,
    /// What the model is told before it is told anything else. Carried by
    /// every request this turn makes except the title one, which asks a
    /// different question and brings its own prompt.
    pub(crate) system: Option<String>,
    /// Synthetic user text this turn's requests carry, appended to the last
    /// user message; see [`stream_step`].
    pub(crate) reminders: Vec<String>,
    /// Checkout command substitutions wait until the turn can receive consent or cancellation.
    pub(crate) pending_template: Option<crate::command::PendingTemplate>,
    /// What this turn is for; see [`TurnKind`].
    pub(crate) kind: TurnKind,
    /// Tools the model is offered, and this loop executes.
    pub(crate) tools: Arc<Registry>,
    /// Where this session's skills are looked for, for the `$name`
    /// invocations a prompt or steer carries — the same value the frontend's
    /// `skill` tool holds, so a user invocation and a model's `skill` call
    /// load from one list. Empty on every scripted and golden run, and on
    /// every engine whose frontend installed no roots: expansion then answers
    /// each name with the tool's own not-found sentence.
    pub(crate) skill_roots: skill::Roots,
    /// Where this turn's `@`-mention tokens resolve a teammate or a live
    /// session (**D528**), carried the way [`Turn::skill_roots`] is: cloned
    /// from the engine at the turn's start, so a resolution never disagrees
    /// mid-turn about which registry it is reading.
    pub(crate) identity: Arc<crate::teammate::identity::Identity>,
    /// Settlements this session has learned about and not yet shown its
    /// model (**D534**), carried the way [`Turn::identity`] is — the
    /// engine's own cell rather than a snapshot, so a receipt that arrives
    /// mid-turn reaches the next steer rather than waiting for the next
    /// prompt.
    pub(crate) receipts: Arc<std::sync::Mutex<Vec<crate::teammate::receipts::Settled>>>,
    /// When this sitting's time budget runs out (**D557**): the engine's own
    /// cell, carried the way [`Turn::receipts`] is and read at every step —
    /// see the doc on `Engine`'s `deadline` field for why it is shared rather than copied.
    pub(crate) deadline: Arc<std::sync::Mutex<Option<SystemTime>>>,
    /// The Responses options this turn's step requests carry (**D563**),
    /// resolved by the engine against [`Turn::model`] before the turn started —
    /// or, on a subagent's turn, resolved for the child's own model and cut to
    /// what a child carries. The default value on every provider but the two
    /// Responses ids, which every wire but that one ignores.
    ///
    /// Scoped per request site, each of which names its scope: a step carries
    /// all of it, the compaction request its
    /// [`summary_view`](crate::provider::responses::options::RequestOptions::summary_view),
    /// and the title request none.
    pub(crate) responses: crate::provider::responses::options::RequestOptions,
    /// Which rung of the ladder decided [`Turn::responses`]' tier, for the one
    /// debug line each request logs about it. [`None`] where no tier was
    /// resolved.
    pub(crate) tier_source: Option<crate::responses_ladder::Source>,
    /// Where what the backend said it served is written (**D563**): the
    /// engine's per-session slot on a root turn, and on a child turn the same
    /// slot only when the child asked the parent's model — an echo about
    /// another model's request would put a tier in `/usage` the session never
    /// asked for. [`None`] where nothing should be written.
    pub(crate) served: Option<Arc<std::sync::Mutex<Option<crate::provider::ServedOptions>>>>,
    /// Whether this turn's session leads a team that holds **nobody**
    /// (**D530**, **D543**), read once at the turn's start beside
    /// [`Turn::teamless_send`] for the call-time posture computation
    /// (**D531**) — the two together are the `(has-team, resolved key)` pair
    /// `prepare`'s default hand-in reads. Read off the registry rather than
    /// a flag, so a turn that begins after a spawn or a retire sees what the
    /// team is now.
    pub(crate) teamless: bool,
    /// The resolved `teamless_send` posture this turn runs under (**D531**).
    pub(crate) teamless_send: crate::config::TeamlessSend,
    /// Which registry names are deferred and which this session has
    /// activated (**D492**), cloned from the engine at the turn's start the
    /// way [`Turn::tools`] is snapshotted — the candidates travel by value,
    /// the activated set is the engine's own shared handle. Empty on every
    /// scripted and golden run, under which every request is byte-identical
    /// to one built before deferral existed.
    pub(crate) deferral: crate::tool::deferral::Deferral,
    /// Rules deciding which calls wait for the user.
    pub(crate) permissions: Arc<std::sync::Mutex<Permissions>>,
    /// Directory tool calls resolve relative paths against.
    pub(crate) cwd: PathBuf,
    /// Where the project starts. A mentioned file is named relative to it, and
    /// a `!` command runs in it.
    pub(crate) root: PathBuf,
    /// Which files this session has read, shared by every call in it.
    pub(crate) files: Arc<FileTimes>,
    /// Where this build keeps its credentials, handed to every call this turn
    /// makes so that `read` and `grep` can refuse the file. [`None`] is a turn
    /// nobody named one to, which every scripted and golden run is.
    pub(crate) credentials: Credentials,
    /// Language servers this session may run. [`None`] is a session whose
    /// config asked for none, and every tool call then completes exactly as it
    /// did before this existed.
    pub(crate) lsp: Option<Arc<crate::lsp::Lsp>>,
    /// What screens this turn's untrusted tool results (**D567**). [`None`] is
    /// a session nobody built one for, and every tool call then completes
    /// exactly as it did before this existed.
    pub(crate) judge: Option<Arc<crate::judge::Judge>>,
    /// What this turn's file changes are recorded against, so `/undo` can put
    /// them back. [`None`] on a turn nobody gave snapshots — every scripted and
    /// golden run — and on every turn a subagent runs: the parent's own patch
    /// covers whatever a child changed, because a patch is a diff of the
    /// working tree rather than a record of who wrote to it (deviation:
    /// subagents-take-no-snapshots-of-their-own).
    pub(crate) snapshots: Option<Arc<crate::snapshot::Snapshots>>,
    pub(crate) prompt: String,
    pub(crate) cancel: CancellationToken,
    /// Where open permission requests and questions wait for their replies; the
    /// same registry the engine's [`TurnHandle`] routes replies into.
    pub(crate) pending: Arc<std::sync::Mutex<PendingReplies>>,
    /// Where a [`Command::Steer`] leaves a message for this turn; the same
    /// cell the engine's [`TurnHandle`] pushes into. A child turn gets one of
    /// its own that nothing can reach — no handle of a child's is ever put in
    /// the slot — so the drain below is a uniform no-op there.
    ///
    /// [`Command::Steer`]: crate::protocol::Command::Steer
    pub(crate) steer: Arc<std::sync::Mutex<Steering>>,
    /// Every subscriber's queue, which this turn publishes into. A root turn
    /// shares the engine's; a child turn gets one seeded with its private
    /// channel, so the send sites below never know the difference.
    pub(crate) events: Arc<Fanout>,
    pub(crate) slot: Arc<Mutex<Option<TurnHandle>>>,
    pub(crate) history: Arc<Mutex<Vec<Message>>>,
    /// What a `task` call needs to run a whole second agent loop. [`None`] on a
    /// turn with no agents to spawn, and on every turn a subagent runs — which
    /// is the depth limit, stated where the loop can see it.
    pub(crate) spawn: Option<Arc<crate::subagent::Host>>,
    /// How many of one step's `task` calls may run at the same time.
    ///
    /// Carried by every turn, including a subagent's, where it is simply never
    /// read: a child's registry has no `task` tool, so it never assembles a
    /// batch to cap.
    pub(crate) concurrency: usize,
    /// What percentage of this turn's prompt budget auto-compaction waits for,
    /// the config's `auto_compact_threshold` resolved by the engine before the
    /// turn started (**D566**). Ninety on an engine nobody configured, which is
    /// what the trigger compared against as a constant before the key existed.
    ///
    /// Carried by a subagent's turn too, and read there: a child writes through
    /// a `Persist` of its own, so its own window is the one it compacts.
    pub(crate) compact_threshold: CompactThreshold,
    /// The engine's plan-switch cell, when this turn could write or announce
    /// it: a `plan_exit` or `plan_enter` Yes records `Requested` here through
    /// [`ToolCtx::switch`], and this turn's boundary moves it to `Announced`
    /// in the direction it named. [`None`] on an engine whose registry holds
    /// neither agent a plan door leads to — nothing to switch to — and on
    /// every turn a subagent runs, with the same discipline as `spawn: None`:
    /// a child's tail must never run phase one against its private fanout and
    /// its own persist.
    pub(crate) pending_switch: Option<Arc<std::sync::Mutex<PendingSwitch>>>,
    /// What a call tracks a background job through — engine-owned and shared
    /// by every turn this session runs, root or subagent alike, because a
    /// job outlives whichever turn started it. [`None`] on every scripted
    /// and golden run that built a [`Turn`] without one.
    pub(crate) jobs: Option<Arc<dyn crate::tool::job::Jobs>>,
    /// What a config asked to be run around this turn's tool calls and at its
    /// end — engine-owned and shared with every subagent it spawns, because a
    /// `PreToolUse` hook that stopped applying inside a delegated turn would be
    /// a gate with a hole in it. [`None`] is a session whose config asked for
    /// none, where every seam below does nothing at all.
    pub(crate) hooks: Option<Arc<crate::hook::Hooks>>,
    /// Where this turn's `send_message` calls are posted — engine-owned, and
    /// carrying the name *that engine* sends as, which is the whole of the
    /// anti-forgery rule: no method on it takes a `from`, so a model's
    /// arguments cannot stamp somebody else's name on a message.
    ///
    /// Cloned at the turn's start like everything else here, so a team
    /// installed mid-turn reaches the next one. [`None`] on a session that
    /// leads no team and belongs to none — and on every turn a subagent runs,
    /// which is offered no `send_message` to call.
    pub(crate) postbox: Option<Arc<dyn crate::tool::team::Postbox>>,
    /// The shared task list this turn's task tools drive — engine-owned, and
    /// carrying the identity *that engine* claims and comments under, which
    /// is the same anti-forgery rule the postbox above states: no method on it
    /// takes a `from`.
    ///
    /// Cloned at the turn's start like everything else here, so a team
    /// installed mid-turn reaches the next one. [`None`] on a session with no
    /// team machinery — and on every turn a subagent runs, which is offered
    /// none of the four tools to call.
    pub(crate) tasks: Option<Arc<dyn crate::tool::tasklist::TaskList>>,
    /// The team this session leads, for the two guards that read it — engine
    /// owned, and shared rather than snapshotted so both read it **live**: the
    /// `/team` pipeline's own first step is to spawn the members, so a turn
    /// that began leading nobody is exactly the turn either guard is about.
    ///
    /// Carried here rather than reached through [`Turn::spawn`], which can
    /// reach the same registry: that field is [`None`] on an engine with no
    /// agents to spawn, and whether a session was given an agent roster says
    /// nothing about whether it leads a team. [`None`] is a session with no
    /// team machinery — and every turn a subagent runs, which leads nothing.
    pub(crate) team: Option<Arc<crate::teammate::TeammateRegistry>>,
    /// The roster a `/team` line's spec resolved to, when this turn is a
    /// `/team` run **whose model was shown that roster** (**D549**, F5).
    ///
    /// Read by the spec arm of the name-nag batch scan
    /// ([`note_anonymous_delegations`]), which is the whole reason it is here:
    /// a `task` call spawning somebody off the roster the prompt named earns a
    /// block saying which row it should have used.
    ///
    /// [`None`] whenever no roster reached the model, which is three cases and
    /// not one: a turn that is not a `/team` run at all, a `/team` line whose
    /// head token was the first word of the task, and — execution deviation
    /// **Dv-2** — a `/team` line that *did* parse members but carried no task,
    /// where [`crate::command::render_members`]'s empty-task override draws
    /// "nobody was named" instead. Nagging against a roster the model was
    /// never shown would be telling it off for not following instructions it
    /// did not receive.
    pub(crate) spec: Option<Vec<crate::command::Member>>,
    /// The three team guards this turn runs under (the continuation blocker,
    /// the name nag and its spec arm), and the counters they keep.
    ///
    /// A turn's own, never the engine's — [`discipline`] argues why — so a
    /// child turn simply gets a fresh one it never consults: a subagent is
    /// offered neither `task` nor the task tools, so neither guard has
    /// anything to notice there.
    ///
    /// [`discipline`]: crate::teammate::discipline
    pub(crate) discipline: std::sync::Mutex<crate::teammate::discipline::Discipline>,
    /// Whether this turn is a subagent's.
    ///
    /// One question, one field, and it decides exactly one thing: which of the
    /// two stop hooks this turn's end fires. `Stop` is the *session's* — a root
    /// turn finished — and `SubagentStop` belongs to the caller in
    /// [`crate::subagent`], which is the only place that knows which agent ran
    /// and how it ended. Nothing else here varies on it.
    pub(crate) delegated: bool,
    /// Write-through and session bookkeeping, when the engine persists.
    /// [`None`] is an in-memory engine, and every hook below is a no-op.
    pub(crate) persist: Option<Persist>,
}

/// What a subagent's turn varies, which is everything [`Turn::child`] does not
/// fix.
pub(crate) struct ChildParts {
    /// The child's own stored session, which its private events name.
    pub(crate) session_id: SessionId,
    /// The subagent's own model when it named one, and the parent's otherwise.
    pub(crate) model: String,
    pub(crate) system: Option<String>,
    pub(crate) kind: TurnKind,
    pub(crate) prompt: String,
    /// The ruleset the caller derived, which becomes the child's own: a
    /// subagent inherits the refusals and never the allows.
    pub(crate) permissions: Permissions,
    /// The child's **private** channel, not the sender the parent's turn
    /// reports on. Every event on the frontend's stream is understood to
    /// belong to the engine's one current session, so a child that published
    /// there would be a second conversation on the same wire.
    pub(crate) events: mpsc::Sender<Event>,
    /// The transcript a resumed child continues from; empty for a fresh one.
    pub(crate) history: Vec<Message>,
    pub(crate) cancel: CancellationToken,
    pub(crate) persist: Option<Persist>,
}

impl Turn {
    /// The turn a subagent runs, spawned by a `task` call rather than by
    /// anything a person did.
    ///
    /// What a child turn is *not* free to vary is the point of this
    /// constructor: the caller cannot supply the fields below, so the reasons
    /// they hold are stated once, here, instead of at each place a child is
    /// started. Two of them are shared with the parent on purpose — the
    /// pending-reply cell, because the parent is blocked inside this call and
    /// its slot is the only route a dialog's answer can travel (see
    /// [`Spawn::pending`]), and the language servers, because a client is
    /// identified by `(root, server)` and a child in the same project should
    /// reuse what the parent already has warm (see [`Host::lsp`]).
    ///
    /// [`Spawn::pending`]: crate::subagent::Spawn::pending
    /// [`Host::lsp`]: crate::subagent::Host::lsp
    pub(crate) fn child(spawn: &crate::subagent::Spawn, parts: ChildParts) -> Self {
        let host = &spawn.host;
        // Resolved for the child's own model (**D563**), from the inputs the
        // parent snapshotted at its turn's start: the session's `/fast` choice
        // and table, the child model's per-model entry and fast tier. Cut to
        // the tier and the body — see `child_view` for what a child does not
        // carry, and the effort comment below for why a value validated
        // against one model is not handed to another.
        let (responses, tier_source) =
            crate::responses_ladder::resolve(&host.responses, &parts.model);
        let served = host.served.as_ref().filter(|_| parts.model == host.model).map(Arc::clone);

        Self {
            provider: Arc::clone(&host.provider),
            session_id: parts.session_id,
            model: parts.model,
            // The session's, shared: a child's stored session is titled by the
            // same path the parent's is, against the same provider instance,
            // so a config key that decided one and not the other would be a
            // key that works until you delegate.
            small_model: host.small_model.clone(),
            // No effort: the selection is the session's and was validated
            // against the session's model, while a child may run a model of
            // the subagent's own choosing that the name was never checked
            // against.
            effort_options: serde_json::Map::new(),
            system: parts.system,
            // Upstream's plan/build reminders are about the agent a *person*
            // switched to; a subagent runs the prompt it was built with.
            reminders: Vec::new(),
            kind: parts.kind,
            pending_template: None,
            tools: Arc::clone(&host.tools),
            // No roots: a child's prompt is built by a `task` call, and `$`
            // invocation belongs to what a *person* typed. Its `skill` tool
            // still loads through the registry above.
            skill_roots: skill::Roots::none(),
            // A batch of its own, permanently empty: a child is offered no
            // `send_message` (`postbox: None`, below), so it has nothing
            // outstanding to be settled and no receipt to read. Sharing the
            // parent's would hand a delegated turn the parent's own news.
            receipts: Arc::default(),
            // Permanently empty, for the receipts' reason above turned around
            // (**D557**): a delegated turn is not the sitting, it is one step
            // inside it, and the parent has already read the deadline and
            // written the prompt that spends it. Handing a child the same
            // block would tell a worker with no view of the whole to "start
            // nothing" and report what remains — which is the parent's answer
            // to give, and which the parent would then have to take apart
            // again. The hurrying happens where the plan is.
            deadline: Arc::default(),
            responses: responses.child_view(),
            tier_source,
            served,
            // The parent's own resolver — a child's prompt carries no
            // `@`-mentions of its own (`kind` above is always seeded with an
            // empty `session_mentions`), so this is never consulted, but
            // cloning it keeps a test's `--socket-dir` override reaching a
            // child the same way it reaches the parent.
            identity: Arc::clone(&host.identity),
            // A child is offered no `send_message` (`postbox: None`, below),
            // so neither of these is ever read.
            teamless: false,
            teamless_send: crate::config::TeamlessSend::default(),
            // The parent's own value: a child reads the same advertised
            // subset, and its activations land in the same session set — the
            // parent's next step sees them in memory, and the parent's
            // `task`-call finish is what makes them durable (**D492**).
            deferral: host.deferral.clone(),
            permissions: Arc::new(std::sync::Mutex::new(parts.permissions)),
            cwd: host.cwd.clone(),
            root: host.root.clone(),
            // A fresh read log: what the parent read is not what the child may
            // write over, and the read-before-write rule is per conversation.
            files: Arc::new(FileTimes::default()),
            // The same store the parent refuses, for the same reason and one
            // more: nobody is watching a subagent's turn.
            credentials: host.credentials.clone(),
            lsp: host.lsp.clone(),
            // The parent's, for the language servers' reason: one breaker and
            // one in-flight cap per process, so a child's screened call waits
            // in the same queue its parent's does.
            judge: host.judge.clone(),
            // No snapshots of its own: a patch is a diff of the working tree
            // rather than a record of who wrote to it, so the step of the
            // *parent* that made this call already covers everything the child
            // changed — and covers it in the session an `/undo` can reach.
            snapshots: None,
            prompt: parts.prompt,
            cancel: parts.cancel,
            pending: Arc::clone(&spawn.pending),
            // A mailbox of its own, and one nothing can post to: a child's
            // turn handle never reaches the engine's slot, so no `Steer` can
            // name it. Sharing the parent's would be worse than useless — it
            // would let a person's correction land in a subagent's private
            // conversation instead of in the one they are watching.
            steer: Arc::default(),
            // A fanout of one, so the loop publishes the same way whoever is
            // listening; the watcher on the other end stays the only reader.
            events: Arc::new(Fanout::new(parts.events)),
            // The child's turn handle is nobody else's: the busy slot a
            // frontend reads belongs to the parent, which is busy running this.
            slot: Arc::new(Mutex::new(None)),
            history: Arc::new(Mutex::new(parts.history)),
            // The child's task tool is absent from its registry, so nothing
            // below it can spawn anything.
            spawn: None,
            // Carried forward and never read, for the reason `spawn: None`
            // states: a child assembles no batch, because it is offered no
            // tool that would make one.
            concurrency: host.concurrency,
            // Read, unlike `concurrency` above: a child compacts its own
            // window, and it does so on the same terms the parent's session was
            // configured with.
            compact_threshold: host.compact_threshold,
            // The switch cell is the parent engine's, and a child never
            // holds it — same discipline as `spawn: None`. A child that did
            // would run phase one at its own tail, announcing on a private
            // fanout nobody subscribes to and persisting through a child
            // session's row; and its rules already deny both plan doors, so
            // the belt has braces.
            pending_switch: None,
            // The parent's own registry, shared rather than withheld: a
            // background job outlives whichever turn started it, and the
            // depth guard `spawn: None` states is about delegating *more*
            // work, not about a subagent's own `bash` calls losing a
            // capability its parent has.
            jobs: host.jobs.clone(),
            // The session's, shared for the reason the rules are: a hook that
            // watches every `edit` must watch a subagent's too, or a delegated
            // turn is the way around it. What the child does *not* do is fire
            // the session's `Stop` — see `delegated` just below.
            hooks: host.hooks.clone(),
            // None, and the registry says the same thing twice: a child is
            // offered no `send_message`, and a delegated turn writing to the
            // team under the lead's name would be a message nobody sent.
            postbox: None,
            // None, for the reason the postbox is: a child is offered none of
            // the four task tools, and a delegated turn claiming the team's
            // work under the lead's name would be a claim nobody made.
            tasks: None,
            team: None,
            // None, for the reason `team` is: a child is offered no `task`
            // tool, so there is no spawn here for a spec to be about — and a
            // spec is a fact about the *lead's* prompt, which a subagent
            // never read.
            spec: None,
            discipline: std::sync::Mutex::default(),
            delegated: true,
            persist: parts.persist,
        }
    }

    /// Runs whatever this session configured for `payload`'s event, and puts
    /// whatever failed in the log.
    ///
    /// The default outcome on a session with no hooks, which is what lets every
    /// fire site below read as one statement rather than as a branch. Nothing
    /// here can fail: a hook that could end a turn would be a hook that could
    /// take a session down by exiting badly.
    async fn fire_hook(&self, payload: crate::hook::Payload) -> crate::hook::Outcome {
        let Some(hooks) = &self.hooks else {
            return crate::hook::Outcome::default();
        };
        let event = payload.event();
        let outcome = hooks.fire(self.session_id.as_str(), &payload).await;
        outcome.report(event);

        outcome
    }

    /// Writes `part` through immediately, when the engine persists.
    fn persist_part(&self, owner: &Message, part: &Part) {
        if let Some(persist) = &self.persist {
            persist.part_now(owner, part);
        }
    }

    /// Flushes the activated set to the session row on growth, when the
    /// engine persists (**D492**). A child turn's persist targets the
    /// child's own row and no-ops against the root's — see
    /// [`Persist::flush_activated`] for whose row the guard keeps this.
    fn flush_activated(&self) {
        if let Some(persist) = &self.persist {
            persist.flush_activated(&self.deferral.activated());
        }
    }

    /// Notes a grown text part for the debounced write, when the engine
    /// persists.
    fn persist_text_delta(&self, owner: &Message, part_id: &PartId) {
        if let Some(persist) = &self.persist {
            persist.text_delta(owner, part_id);
        }
    }

    /// Flushes the debounced text write, when the engine persists.
    fn persist_flush(&self, owner: &Message) {
        if let Some(persist) = &self.persist {
            persist.flush_text(owner);
        }
    }

    /// When the debounced text write is due, if one is pending at all.
    fn flush_deadline(&self) -> Option<Instant> {
        self.persist.as_ref().and_then(Persist::flush_deadline)
    }

    /// The mid-turn messages this turn has already taken on, in drain order.
    ///
    /// Cloned rather than borrowed because every caller composes them into a
    /// request or a history it then owns, and holding the lock across either
    /// would hold it across an await.
    fn steered(&self) -> Vec<Message> {
        self.steer.lock().expect("the steer mailbox is never poisoned").consumed.clone()
    }
}

/// The parts a mention becomes on the message that carried it.
///
/// A reference and nothing more: what the file says is read when a request is
/// built, which is what makes the model see the file as it is *then* rather
/// than as it was when somebody typed the `@`. Shared by the prompt that opens
/// a turn and by every steer the turn takes on afterwards, so the two cannot
/// drift into attaching differently.
fn mention_parts(mentions: &[crate::protocol::Mention]) -> impl Iterator<Item = Part> + '_ {
    mentions.iter().map(|mention| {
        Part::file_range(
            mention.path.clone(),
            crate::attachment::mime(&mention.path),
            mention.start,
            mention.end,
        )
    })
}

/// Turns the `$name` invocations a message carried into the parts the model
/// reads.
///
/// Each name resolves against `roots` **now** — the read-at-send rule
/// mentions follow — and becomes the same `<skill_content>` block a `skill`
/// tool call returns, byte for byte, because both sides call
/// [`skill::rendered`]; copying that function instead of sharing it is the
/// one refactor this seam forbids. A name nothing answers to becomes the
/// tool's own not-found sentence ([`skill::not_found`]) and the turn
/// proceeds: a miss is information the model reads, never control flow.
/// Nothing here crosses a permission gate or fires a `PreToolUse` hook — the
/// person typing the token is the consent, exactly as it is for the tool's
/// own default-allow standing.
///
/// **D491** (`dollar-skill-invocation`): upstream opencode v1.18.22 has no
/// user-facing skill invocation at all — skills reach only the model, through
/// the `skill` tool. The grammar here is the OpenAI Codex CLI's `$skill-name`
/// mention (its `/skills` listing rides along in the frontends), and the
/// expansion is engine-side rather than a model-mediated tool round trip
/// because an *explicit* invocation must be deterministic: the model may not
/// decline to load what the person named, and no request is spent asking it
/// to.
fn skill_parts<'a>(roots: &skill::Roots, names: &'a [String]) -> impl Iterator<Item = Part> + 'a {
    // One walk per message, not one per name: the roster the misses are
    // reported against is then the roster the hits were found in.
    let skills = if names.is_empty() { Vec::new() } else { skill::discover(roots) };

    names.iter().map(move |name| {
        let text = match skills.iter().find(|skill| skill.name == *name) {
            Some(skill) => {
                let rendered = skill::rendered(skill, &skill::base_dir(skill));
                // The name and the size, never the body: what a skill says is
                // the conversation's, not the log's.
                tracing::debug!(
                    name = name.as_str(),
                    bytes = rendered.len(),
                    "a $ invocation loaded a skill"
                );

                rendered
            }
            None => {
                tracing::warn!(name = name.as_str(), "a $ invocation named no skill");

                skill::not_found(name, &skills)
            }
        };

        Part::text(text)
    })
}

/// Turns the teammate messages a command carried into the parts that say
/// whose words they are (**D495**).
///
/// The conversion runs through [`team::PeerPayload::into_part`] and nowhere
/// else, which is what keeps the cap in one place and keeps a peer's body off
/// every path that would make it read as the person's own text.
///
/// Unlike a mention this is not a reference resolved at send time: the
/// sentence a teammate wrote is complete when it arrives and cannot be re-read
/// later — the teammate has moved on, and there is no file to open again.
///
/// [`team::PeerPayload::into_part`]: crate::protocol::team::PeerPayload::into_part
fn peer_parts(peers: &[crate::protocol::team::PeerPayload]) -> impl Iterator<Item = Part> + '_ {
    peers.iter().cloned().map(|peer| peer.into_part())
}

/// One `@`-mention token, resolved roster-first and then through **D528**'s
/// identity index — the logic [`session_mention_parts`] runs inside a
/// blocking task, factored out so that closure stays a one-line map.
///
/// Roster-first is the trust order the mention seam shares with the deliver
/// arm (`crate::teammate::identity`'s own module doc): a roster name is
/// **lead-assigned**, given at a spawn door a person consented at, while a
/// registry name is **self-asserted** by whatever process wrote the file — so
/// when both exist, the assigned one wins. A `uds:` token skips the roster
/// entirely and resolves by socket path (**ADJ-3**): a person who pointed at
/// an address meant that address, not a name to look up.
fn mention_of(
    identity: &crate::teammate::identity::Identity,
    roster: Option<&[crate::tool::team::Peer]>,
    own_session: &str,
    name: String,
) -> crate::teammate::identity::Mentioned {
    use crate::teammate::identity::{Mentioned, address_path};

    if let Some(path) = address_path(&name) {
        return Mentioned::of_address(&name, identity.resolve_address(path, own_session));
    }
    if let Some(peer) = roster.and_then(|roster| {
        roster.iter().find(|peer| ganja_tool::registry::same_name(&peer.name, &name))
    }) {
        return Mentioned::Teammate { name, lead: peer.lead };
    }

    let resolution = identity.resolve(&name, own_session);
    Mentioned::of_name(&name, resolution)
}

/// Turns the `@`-mention tokens that named a teammate or a live session into
/// the reminder blocks the model reads (**D528**, **D529**), each rendered
/// through [`identity::reminder`](crate::teammate::identity::reminder) — the
/// one function, so a test compares against it rather than a second copy of
/// its words.
///
/// **Consult-only, like a `$` invocation's own seam.** Resolving a name reads
/// [`Turn::identity`]'s registry and this turn's own roster; nothing here
/// pins, sends, raises a permission dialog, or fires a hook — the person
/// typing the token is the consent, the same rule stated at `skill_parts`'s
/// seam. A miss becomes the not-found rendering and the turn proceeds: a miss
/// is information the model reads, never control flow.
///
/// Resolution is a filesystem read (`Identity`'s own module doc says why it
/// is a fresh one every call), so the whole batch runs inside one
/// [`tokio::task::spawn_blocking`] rather than parking this turn's own thread
/// on it — the same hop `ganja-team`'s synchronous mailbox writes take
/// (`crate::teammate::blocking_io`).
async fn session_mention_parts(turn: &Turn, names: &[String]) -> Vec<Part> {
    if names.is_empty() {
        return Vec::new();
    }

    let roster = turn.postbox.as_ref().map(|postbox| postbox.roster());
    let own_session = turn.session_id.as_str().to_owned();
    let identity = Arc::clone(&turn.identity);
    let names = names.to_vec();

    let mentioned = tokio::task::spawn_blocking(move || {
        names
            .into_iter()
            .map(|name| mention_of(&identity, roster.as_deref(), &own_session, name))
            .collect::<Vec<_>>()
    })
    .await
    .expect("resolving a session mention never panics");

    mentioned
        .iter()
        .map(|mentioned| Part::text(crate::teammate::identity::reminder(mentioned)))
        .collect()
}

/// Every settlement this session has learned about and not yet shown its
/// model, drained into one `<peer_receipt>`-tagged part (**D534**).
///
/// D529's own vehicle, reused rather than reinvented: a receipt is a fact
/// the model must be able to act on — retry, or route elsewhere — so it
/// rides ordinary conversation text exactly as a mention reminder does,
/// rather than a display-only part. The rendering is
/// [`crate::teammate::receipts::rendered`]'s and nothing here re-spells it,
/// which is what lets a test compare against that one function.
///
/// Draining rather than reading: a settlement is news once. A batch that
/// stayed would be re-read at every steer in the turn, which would read to
/// the model as the same message settling over and over.
fn receipt_part(turn: &Turn) -> Option<Part> {
    let batch = std::mem::take(
        &mut *turn.receipts.lock().expect("the settled receipts batch is never poisoned"),
    );
    if batch.is_empty() {
        return None;
    }

    Some(Part::text(crate::teammate::receipts::rendered(&batch)))
}

/// What a request says about this sitting's time budget (**D557**): the two
/// wordings, spelled once and nowhere else.
///
/// `remaining` is [`Ok`] with what is left while the instant is ahead, and
/// [`Err`] with how long ago it went by once it is behind — a
/// [`Result`] rather than a signed number because the two cases are two
/// different sentences rather than one sentence with a sign in it, and
/// because [`Duration`] cannot carry the sign anyway.
///
/// **Warning only, and the prose is what enforces that.** Nothing downstream
/// reads this string; it is handed to the model exactly as a tool result is,
/// and every instruction in it is addressed to the model's own judgement. The
/// second wording says "start nothing" and not "stop", because the engine has
/// not stopped anything and a sentence that claimed otherwise would be the
/// model's only evidence about a cancellation that never happened.
///
/// The shape was measured rather than invented: two long-running sessions
/// working under a wall-clock deadline were asked what changed, and what
/// changed in both was the *selection* of work — each step judged against the
/// critical path to a fixed stop condition, everything else recorded as a
/// note, decisions already made taken with a doubt written down instead of a
/// question asked, and the safety checks kept. That is why the first wording
/// names the critical path and explicitly protects the checks: a deadline that
/// read as "go faster" would buy time out of the one budget nobody wants it
/// spent from.
pub(crate) fn deadline_block(remaining: Result<Duration, Duration>, until: SystemTime) -> String {
    let clock = clock_at(until);

    match remaining {
        Ok(left) => format!(
            "Deadline {clock} ({left} left). The next action must be the one that shortens the \
             path to done; anything else is a note, not work. Take the decision already made and \
             note a doubt instead of stopping to ask; ask only when the answer changes what done \
             means. Keep the checks that protect the result. If done is not reachable in time, say \
             so now, with an honest estimate and what will be left out.",
            left = spell_duration(left)
        ),
        Err(over) => format!(
            "Deadline {clock} passed {over} ago. Start nothing. In as few words as possible: what \
             is done, what is not, and the one next step for whoever continues.",
            over = spell_duration(over)
        ),
    }
}

/// `until` as the person who set it would read it off a clock: **local**
/// `HH:MM`.
///
/// Local rather than the UTC [`crate::instruction`] stamps the `<env>` block
/// with, and the difference is deliberate: that one dates a conversation,
/// where this one is the number somebody typed. `/deadline 10:00` means ten
/// o'clock where they are sitting, and a block that quoted it back in another
/// zone would read as the engine having misunderstood the one argument it was
/// given.
///
/// A clock this build cannot resolve — a zone database it cannot read — falls
/// back to UTC rather than to nothing: the sentence is about *when*, so an
/// hour in the wrong zone is still usable and an absent one is not.
fn clock_at(until: SystemTime) -> String {
    let Ok(timestamp) = jiff::Timestamp::try_from(until) else {
        // An instant past jiff's range (year 9999). The wire carries any u64
        // of millis and `/deadline`'s span grammar has no cap below that, so a
        // typed `/deadline 100000000h` lands here; an hour placeholder beats
        // no sentence.
        return "--:--".to_owned();
    };

    timestamp.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%H:%M").to_string()
}

/// A span as both surfaces spell one: `2h13m`, `4m30s`, `45s` — the largest
/// unit that is not zero, and the next one down.
///
/// **Public because the status bar's `deadline` segment calls it**, rather
/// than because anything outside asked for a duration formatter. The block the
/// model reads and the segment the person reads are two views of one number,
/// and a second spelling in the frontend would be a second thing to keep true:
/// the bar saying `0m40s` while the model was told `40s` is exactly the kind
/// of near-miss that makes somebody doubt which one the engine is acting on.
///
/// Two units and never three, because the third is noise at every scale this
/// is read at: somebody with two hours left does not act on the seconds, and
/// somebody with forty-five seconds has no minutes to report. A unit that is
/// zero above the largest non-zero one is dropped rather than printed, which
/// is what keeps `45s` from being `0h0m45s`.
///
/// Rounded down throughout: a budget that says `1m` when fifty-nine seconds
/// are left is claiming time that is not there.
pub fn spell_duration(span: Duration) -> String {
    let seconds = span.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, (seconds % 3600) / 60, seconds % 60);

    if hours > 0 {
        format!("{hours}h{minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// Builds the user message a prompt or a steer becomes: the text where it
/// belongs, then the teammate, mention, skill and session-mention parts in
/// that order.
///
/// A delivery turn — the lead's inbox poll handing on what a teammate said —
/// has no text of its own, and an empty text part is worth avoiding twice
/// over: a wire is entitled to refuse an empty content block, and the pane
/// would draw a `>` over nothing, which claims the person typed something they
/// did not. A message with no peers keeps its empty text part exactly as it
/// always did, so nothing outside a team changes.
///
/// `command` is the slash line a command expansion was typed as (**D561**):
/// the one place a user message is minted through [`Message::from_command`],
/// and [`None`] from every caller but the opening prompt of a turn the
/// engine's command expansion started.
async fn user_message(
    turn: &Turn,
    text: String,
    command: Option<&str>,
    peers: &[crate::protocol::team::PeerPayload],
    mentions: &[crate::protocol::Mention],
    skills: &[String],
    session_mentions: &[String],
) -> Message {
    let carries = peers.is_empty() || !text.trim().is_empty();
    let mut user = match command {
        Some(typed) => Message::from_command(typed, text),
        None => Message::user(text),
    };
    if !carries {
        user.parts.clear();
    }
    user.parts.extend(peer_parts(peers));
    user.parts.extend(mention_parts(mentions));
    user.parts.extend(skill_parts(&turn.skill_roots, skills));
    user.parts.extend(session_mention_parts(turn, session_mentions).await);
    // Last, after the mention parts (**D534**): a receipt is news about a
    // send this session already made, so it belongs behind everything this
    // message is *about*.
    user.parts.extend(receipt_part(turn));

    user
}

/// What one [`drain_steers`] pass took on.
///
/// Three answers rather than a `bool` because the turn's tail asks two
/// different questions of one drain — whether to keep going at all, and
/// whether a *person* is what kept it going — and only the second one may put
/// the continuation budget back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Drained {
    /// Nothing was waiting, so the turn ends here unless a guard keeps it
    /// alive.
    Nothing,
    /// Something was taken on and every message of it was a teammate's.
    ///
    /// It keeps the turn going like any other drained message and buys it
    /// nothing else: a team that reports in while its lead is finishing is
    /// precisely the traffic the continuation breaker is counting, so letting
    /// it reset the count would let a chatty team hold a lead's turn open for
    /// as long as it kept talking.
    Peers,
    /// At least one drained message carried words somebody typed, which is
    /// what "a continuation loses to a person" is made of.
    Typed,
}

/// Takes whatever a [`Command::Steer`] left for this turn and turns each one
/// into a real user message: announced, persisted, and appended to what the
/// next request carries.
///
/// Answers with [what was drained](Drained) — anything but [`Drained::Nothing`]
/// the finish path reads as "do not end the turn yet" — or breaks when the turn
/// is over.
///
/// **A cancelled turn drains nothing.** The check is first and deliberate: a
/// turn that is stopping must not consume a message it will never answer, and
/// leaving it in the mailbox is what lets the frontend's fallback lane own it.
/// Nothing else here interacts with the permission cell, so a steer that
/// arrived while a dialog was open simply drains at the boundary after the
/// dialog resolved, like any other.
///
/// [`Command::Steer`]: crate::protocol::Command::Steer
async fn drain_steers(turn: &Turn) -> ControlFlow<Option<Outcome>, Drained> {
    if turn.cancel.is_cancelled() {
        return ControlFlow::Continue(Drained::Nothing);
    }

    let waiting = turn.steer.lock().expect("the steer mailbox is never poisoned").take_waiting();
    if waiting.is_empty() {
        return ControlFlow::Continue(Drained::Nothing);
    }

    // A teammate's message reaches this mailbox as a `Steer` too, carrying its
    // envelope and no text at all, so the text is what tells the two apart —
    // read here, before it is moved into the message it becomes. Text that is
    // only whitespace counts as nobody's: no frontend sends one (a composer
    // refuses an empty line), so a blank here is a peer envelope and nothing
    // else.
    let mut typed = false;
    for input in waiting {
        typed |= !input.text.trim().is_empty();
        // The id goes out first: a frontend retires its queue entry in the
        // same breath the message appears, and never before the engine has
        // committed to taking it.
        if let ControlFlow::Break(stop) = deliver(
            turn,
            Event::SteerConsumed { session_id: turn.session_id.clone(), id: input.id },
        )
        .await
        {
            return ControlFlow::Break(stop);
        }

        let user = user_message(
            turn,
            input.text,
            // A steer is a person's own words, typed mid-turn: never an
            // expansion, so never a typed line to draw in its place.
            None,
            &input.peers,
            &input.mentions,
            &input.skills,
            &input.session_mentions,
        )
        .await;

        // Disk before the provider hears it, exactly as the opening prompt
        // reaches it: a `kill -9` mid-stream must still preserve what was
        // asked, whenever in the turn it was asked.
        if let Some(persist) = &turn.persist {
            persist.user(&user);
        }
        // Recorded before the announcement for the same reason: the request
        // this turn builds next is composed from here, and a frontend that
        // applies the event holds what that request will carry.
        turn.steer.lock().expect("the steer mailbox is never poisoned").consumed.push(user.clone());

        if let ControlFlow::Break(stop) = deliver(
            turn,
            Event::MessageStarted { session_id: turn.session_id.clone(), message: user },
        )
        .await
        {
            return ControlFlow::Break(stop);
        }
    }

    ControlFlow::Continue(if typed { Drained::Typed } else { Drained::Peers })
}

/// Why a turn ended, and what to say about it.
struct Outcome {
    reason: FinishReason,
    error: Option<String>,
}

impl Outcome {
    fn finished(reason: FinishReason) -> Self {
        Self { reason, error: None }
    }

    fn cancelled() -> Self {
        Self { reason: FinishReason::Cancelled, error: None }
    }

    fn failed(error: String) -> Self {
        Self { reason: FinishReason::Failed, error: Some(error) }
    }
}

/// Whether `call` delegates — the one call kind a step batches.
fn delegates(call: &BufferedCall) -> bool {
    call.name == crate::tool::task::ID
}

/// A tool call as the provider streamed it, waiting for the step to end.
#[derive(Clone)]
struct BufferedCall {
    /// The provider's id for the call, echoed back beside its result.
    id: String,
    /// Tool the model asked for, by name.
    name: String,
    /// The call's arguments, accumulated fragment by fragment; only valid
    /// JSON once assembled.
    json: String,
    /// The `Pending` part opened for the call when it started.
    part_id: PartId,
}

/// Records, at most once for the whole step, that `calls` delegated without
/// naming anybody on a step that is about a team (**the name nag**) — and,
/// since **D549**, that one of them spawned off the roster the `/team` line
/// resolved (**the spec arm**, F5).
///
/// One scan for both because both are questions about a whole step's `task`
/// calls asked before any of them runs, and scanning twice would be two
/// answers about one batch. They are not one *trigger*: the nag fires on a
/// team being live or named, the spec arm on this turn carrying a roster the
/// model was shown, and a step can honestly earn either alone or both.
///
/// Two things make a step that: this session leads somebody live *now*, or the
/// batch itself names somebody in another `task` call (bead s8rw). Either is
/// enough, and the second is what the first cannot answer — the `/team`
/// pipeline's own opening step spawns its named members in the very batch
/// being scanned, so the registry is still empty however late it is read, and
/// a registry-only trigger described the instant before the delegation rather
/// than the delegation. Reading the naming off the calls themselves takes the
/// answer off the clock entirely.
///
/// Silent for a step whose `task` calls all carried a name, and silent for a
/// turn that leads nobody and names nobody: an anonymous subagent is a
/// first-class thing to want (**D462**), and outside a team there is no
/// teammate to prefer over one.
fn note_anonymous_delegations(turn: &Turn, calls: &[BufferedCall]) {
    use crate::teammate::discipline::{delegates_anonymously, delegates_named};

    let (mut anonymous, mut named) = (false, false);
    for call in calls.iter().filter(|call| delegates(call)) {
        anonymous |= delegates_anonymously(&call.json);
        named |= delegates_named(&call.json);
    }
    // The spec arm rides the same scan and asks the other half of the naming
    // question (**D549**, F5): a turn whose model was shown a `/team` roster is
    // told which row a spawn should have used. Its own trigger, not the nag's —
    // a roster the person decided is a roster whether or not this step also
    // delegated anonymously, and a turn carrying none is silent without asking
    // a registry anything. It judges and claims in one pass, so the calls go in
    // as an ordered iterator rather than as a set.
    if let Some(spec) = &turn.spec {
        turn.discipline.lock().expect("the turn guards are never poisoned").note_roster_departures(
            spec,
            calls.iter().filter(|call| delegates(call)).map(|call| call.json.as_str()),
        );
    }

    if !anonymous || !(named || leads_a_live_team(turn)) {
        return;
    }

    turn.discipline.lock().expect("the turn guards are never poisoned").note_anonymous_delegation();
}

/// Whether this turn's session is leading a team that still has somebody
/// running in it.
///
/// The registry is read *now* rather than snapshotted, so a member spawned
/// earlier in this very turn counts and one that has exited does not. False on
/// every turn with no teammate machinery — a subagent's, every scripted and
/// golden run — where both guards are inert by construction.
fn leads_a_live_team(turn: &Turn) -> bool {
    turn.team.as_ref().is_some_and(|registry| registry.running() > 0)
}

/// Whether somebody is being asked something that a continuation would be
/// pushed in front of.
///
/// Two halves, because a person sitting at a lead answers **both** on the one
/// screen and cannot tell them apart (bead xysf). This turn's own pending
/// replies is the half that is unreachable as the loop stands — a call that
/// opened a dialog has been awaited by the time a step reports no calls at all
/// — and is read anyway, because "never while the user is being asked
/// something" is a promise about this behavior rather than about the shape of
/// the loop that happens to keep it. A **teammate's** forwarded dialog
/// ([`TeammateRegistry::dialogs_waiting`]) is the half that really happens: a
/// teammate's turn runs beside the lead's, so its question can be raised at any
/// moment of this one, including after the model has stopped talking — and
/// including inside the list read [`continue_for_the_team`] waits on, which is
/// why that function asks this twice and decides on the second answer.
///
/// [`TeammateRegistry::dialogs_waiting`]: crate::teammate::TeammateRegistry::dialogs_waiting
fn dialog_open(turn: &Turn) -> bool {
    if !turn.pending.lock().expect("the pending replies are never poisoned").is_empty() {
        return true;
    }

    turn.team.as_ref().is_some_and(|registry| registry.dialogs_waiting() > 0)
}

/// Whether this turn should keep going because the team it leads still holds
/// unfinished work (**the continuation blocker**).
///
/// Every clause is a typed fact, and none of them is the state JSON the model
/// writes for itself: a live member in the registry, no dialog waiting for an
/// answer ([`dialog_open`], either this turn's own or a teammate's), a pending
/// or in-progress document on the shared list, and a breaker that has not
/// tripped. What to do with those four is
/// [`Discipline::should_continue`]'s, so the truth table is one expression a
/// test can walk exhaustively; what is here is the gathering.
///
/// Called at the one point the loop would otherwise return, and after the
/// steer drain — see [`crate::teammate::discipline`] for why each of those is
/// where it is.
///
/// [`Discipline::should_continue`]: crate::teammate::discipline::Discipline::should_continue
async fn continue_for_the_team(turn: &Turn) -> bool {
    use crate::teammate::discipline::Facts;

    let live_team = !turn.cancel.is_cancelled() && leads_a_live_team(turn);
    // The gate on the read below, and deliberately **not** the fact the
    // decision is made on — that one is gathered again once the read is back.
    let asked_before_the_read = dialog_open(turn);
    let budget = turn.discipline.lock().expect("the turn guards are never poisoned").may_continue();

    // The list is the one fact that costs a read off the disk, so it is gated
    // on the two that do not: a turn already refused by those has no use for
    // the answer. The budget is deliberately **not** a third gate, though it
    // would save this read on the turn the breaker trips — the log line below
    // claims the session was handed back with work outstanding, and that claim
    // is only true if the list really holds some (bead lymf). One extra read,
    // once, on the last tail of a turn that is ending anyway.
    let listed = if live_team && !asked_before_the_read {
        match turn.tasks.as_ref() {
            None => Vec::new(),
            Some(tasks) => match tasks.list().await {
                Ok(listed) => listed,
                Err(failure) => {
                    // A list that could not be read is not evidence of work:
                    // saying so and stopping hands the session back to the
                    // person, which is the safe direction for a guard whose
                    // failure mode is talking to itself.
                    tracing::warn!(
                        reason = %failure.reason,
                        "the team's task list could not be read",
                    );
                    Vec::new()
                }
            },
        }
    } else {
        Vec::new()
    };

    // Read **again**, immediately before the decision. Between the gate above
    // and here lies the list read — a directory walk taking a lock per
    // document, off the runtime's own threads — and a teammate's turn runs
    // beside this one, so its forwarded dialog can be raised and land on the
    // person's screen inside that window. The promise this guard makes is
    // absolute: never a synthetic instruction in front of a question nobody
    // has answered yet. A fact gathered before the wait cannot keep it.
    let facts = Facts {
        live_team,
        dialog_open: dialog_open(turn),
        unfinished_work: crate::teammate::discipline::holds_unfinished_work(&listed),
    };
    if !budget && facts.would_continue() {
        // The breaker, said at the moment it trips and not again, because the
        // turn ends here — and said only when it is the fact that decided it.
        // A drained list, a dialog or a team that has gone ends the turn for
        // its own reason, and reporting those as the breaker would be this
        // guard misdescribing itself in the one place a person looks to find
        // out why a session stopped.
        tracing::info!(
            limit = crate::teammate::discipline::MAX_CONTINUATIONS,
            "the turn stopped auto-continuing and handed the session back",
        );
    }

    let mut discipline = turn.discipline.lock().expect("the turn guards are never poisoned");
    if !discipline.should_continue(facts) {
        return false;
    }

    let spent = discipline.continue_turn();
    drop(discipline);
    // What the note counts is what the decision was made on: the whole list
    // includes everything already completed, and reporting that as open would
    // make the log disagree with the guard that wrote it.
    let open =
        listed.iter().filter(|task| crate::teammate::discipline::is_unfinished(task)).count();
    tracing::info!(
        note = %crate::teammate::discipline::continuation_note(spent, open),
        "the team still holds work, so the turn continues",
    );

    true
}

/// Runs one turn to its finish event.
pub(crate) async fn run_turn(mut turn: Turn) {
    let preparation = match turn.pending_template.take() {
        Some(template) => settle_project_template(&turn, &template).await.map(|expanded| {
            turn.prompt = expanded.prompt;
            if let TurnKind::Prompt { mentions, .. } = &mut turn.kind {
                *mentions = expanded.mentions;
            }
        }),
        None => Ok(()),
    };
    let (mut assistant, outcome) = match (preparation, &turn.kind) {
        (Err(stop), _) => (Message::assistant(turn.model.clone()), stop),
        (Ok(()), TurnKind::Prompt { .. }) => drive(&turn).await,
        (Ok(()), TurnKind::Shell { command }) => drive_shell(&turn, command.clone()).await,
        (Ok(()), TurnKind::Compact) => drive_compact(&turn).await,
    };
    // Before the message is complete, stored or pushed onto history: a
    // placeholder row is this turn's to close, whichever way it ended.
    close_composing(&turn, &mut assistant, outcome.as_ref()).await;
    let completed = assistant.complete();

    // A turn that died before its first fragment leaves nothing worth sending
    // back as context — and some providers reject an empty assistant message.
    // Step markers alone do not count; text or a tool call does.
    //
    // A compacting turn is the exception: what it produced is the summary, and
    // the summary is already the whole history by the time it returns.
    if !matches!(turn.kind, TurnKind::Compact) && assistant.has_content() {
        turn.history.lock().await.push(assistant.clone());
    }

    // Then the messages a `Steer` added mid-turn, in the order they were
    // taken. After the reply, never before it: their ids sort there, a
    // resumed session reads them back there, and every request this turn built
    // already carried them there. Unconditional on the assistant above — a
    // steer that was consumed is a message the person really sent and the disk
    // really holds, whether or not the reply it interrupted came to anything.
    {
        let steered = turn.steered();
        if !steered.is_empty() {
            turn.history.lock().await.extend(steered);
        }
    }

    let finished_clean = matches!(
        &outcome,
        Some(outcome) if outcome.reason == FinishReason::Completed
    );

    if let Some(persist) = &turn.persist {
        // The fake provider's fallback title is decided inline rather than in
        // the detached title task, because a fake session must not spend a
        // provider request on a title — scripted demos and PTY tests count
        // every request — and an inline write means the title is already on
        // disk when the finish event reaches the frontend.
        let fallback = if finished_clean && fake_title_skips_the_request(&turn) {
            Some(fallback_title(&turn).await)
        } else {
            None
        };
        persist.finish(&assistant, fallback);
    }

    // The finish event is queued BEFORE the slot is released: MessageFinished
    // is defined to be the last event of a turn — save for the one
    // `AgentChanged` a plan approval announces immediately after it — and an
    // engine that goes idle first opens a window where the next turn's
    // opening events overtake the finish on a multi-thread runtime. The
    // pinned order of this tail is **MessageFinished (when the turn produced
    // one) → AgentChanged (when a switch is pending) → slot release**;
    // draining the approval after the release instead would let a raced
    // prompt observe the events out of order. The Busy a frontend can still
    // see at the boundary is bounded by these channel sends, and a refused
    // prompt keeps its text. Everything persisted above happens earlier for
    // the same reason: nothing that could admit a new turn may precede this
    // send.
    if let Some(outcome) = outcome {
        let _ = turn
            .events
            .send(Event::MessageFinished {
                session_id: turn.session_id.clone(),
                message_id: assistant.id,
                reason: outcome.reason,
                usage: assistant.usage,
                error: outcome.error,
                completed,
            })
            .await;
    }

    // Phase one of a plan approval. Positional, not conditional on the finish
    // above — `outcome` is `None` on the fanout-dead bails, and the durable
    // half must land even with nobody left to tell. Cancel converges through
    // this same tail: there is no second site to drift.
    announce_pending_switch(&turn).await;

    // Inside the pinned tail, and deliberately: a `Stop` hook is defined to run
    // at the end of a turn, and releasing the slot first would let the next
    // prompt's turn start while it was still running — so a hook that formats
    // the tree would be racing the edits of the turn after the one it was
    // written for. The cost is that the busy window now includes the hook's own
    // budget, which is the point of the budget. A subagent's turn fires nothing
    // here: `SubagentStop` is its end, and only its caller knows which agent
    // ran (**D461**).
    if !turn.delegated {
        turn.fire_hook(crate::hook::Payload::Stop {
            // Forced continuation is a recorded follow-up, so no turn in this
            // build is ever running because a Stop hook asked for one.
            stop_hook_active: false,
        })
        .await;
    }

    *turn.slot.lock().await = None;

    if finished_clean {
        spawn_title_if_untitled(&turn).await;
    }
}

/// Phase one of a plan switch, at the one boundary every turn ends
/// through: if this turn's Yes is still `Requested`, persist the switch
/// durably, announce it, and hand the in-memory half to the next engine
/// entry by moving the cell to `Announced` in the same direction.
///
/// The durable write goes first — disk, then the announcement, like every
/// other write-through point — and produces the same row `remember_selection`
/// would: a restart between here and the next prompt resumes as the agent the
/// Yes named (deviation: approval-persists-at-the-boundary — upstream's
/// window is zero, ganja's is the turn that just ended). On an engine with no
/// persistence the write degrades to announce-only, correct by construction:
/// there is no row for a restart to read. The event's model is exact in
/// either direction because neither build nor plan prefers a model of its
/// own, so the turn's model is the model the session keeps.
async fn announce_pending_switch(turn: &Turn) {
    let Some(cell) = &turn.pending_switch else {
        return;
    };
    let target = {
        let mut pending = cell.lock().expect("the pending switch is never poisoned");
        let PendingSwitch::Requested(target) = *pending else {
            return;
        };
        *pending = PendingSwitch::Announced(target);
        target
    };

    if let Some(persist) = &turn.persist {
        persist.remember_agent(target.agent(), &turn.model);
    }
    let _ = turn
        .events
        .send(Event::AgentChanged {
            session_id: turn.session_id.clone(),
            agent: target.agent().to_owned(),
            model: turn.model.clone(),
        })
        .await;
}

/// Whether this turn's provider is the fake one running without
/// [`FAKE_TITLE_ENV`], in which case a title is never requested — the
/// fallback is written instead.
fn fake_title_skips_the_request(turn: &Turn) -> bool {
    turn.provider.id() == crate::provider::fake::ID
        && std::env::var(FAKE_TITLE_ENV).as_deref() != Ok("1")
}

/// The title a session falls back to: the first [`FALLBACK_TITLE_CHARS`]
/// characters of its first prompt, or of the line typed when a command
/// opened it ([`title_source`]), cut on a character boundary by
/// construction.
async fn fallback_title(turn: &Turn) -> String {
    let history = turn.history.lock().await;
    let prompt = history
        .iter()
        .find(|message| message.role == Role::User)
        .and_then(title_source)
        .unwrap_or(turn.prompt.as_str());

    clip_title(prompt)
}

/// What a fallback title is clipped from: the slash line a command expansion
/// was typed as (**D561**) when the message has one, else its first text.
///
/// A session a command started would otherwise be listed under its template's
/// opening sentence — `/team`'s names no task at all — while the pane draws
/// the line the person typed; the listing names what they asked for, which is
/// the line.
fn title_source(message: &Message) -> Option<&str> {
    message.command.as_deref().or_else(|| message.parts.iter().find_map(Part::as_text))
}

fn clip_title(prompt: &str) -> String {
    prompt.trim().chars().take(FALLBACK_TITLE_CHARS).collect()
}

/// Starts the detached task that titles an untitled session, unless nothing
/// needs doing. Spec: upstream `packages/opencode/src/session/prompt.ts`
/// (`ensureTitle`) — a toolless request to the provider's cheapest
/// chat-capable catalog model, falling back to the session model, and any
/// failure falls back to the clipped first prompt, or to the clipped line
/// typed when a command opened the session ([`title_source`]).
///
/// Detached on purpose: the task never holds the turn slot, so the next
/// prompt is never waiting on bookkeeping. The title is storage-only in P4 —
/// no event announces it; the session picker reads it from disk.
async fn spawn_title_if_untitled(turn: &Turn) {
    let Some(persist) = &turn.persist else {
        return;
    };
    if fake_title_skips_the_request(turn) {
        // The fallback already handled it inline.
        return;
    }

    let untitled = {
        let live = persist.state.live.lock().expect("the live session is never poisoned");
        live.info.as_ref().is_some_and(|info| info.id == persist.session && info.title.is_none())
    };
    if !untitled {
        return;
    }

    // Upstream titles from the history up to and including the first real
    // user message, which for the turn that earns a title is that message
    // alone.
    let first_user = {
        let history = turn.history.lock().await;
        history.iter().find(|message| message.role == Role::User).cloned()
    };
    let Some(mut first_user) = first_user else {
        return;
    };
    // A title request is not a working request: it wants what the user *asked*,
    // and a mentioned file is part of that as the `@path` they typed — which is
    // exactly the shape upstream's title prompt is written against — rather
    // than as the file's whole contents.
    for part in &mut first_user.parts {
        if let PartBody::File { path, .. } = &part.body {
            part.body = PartBody::Text { text: format!("@{path}") };
        }
    }
    let fallback = clip_title(title_source(&first_user).unwrap_or_default());

    let provider = Arc::clone(&turn.provider);
    let model = turn.model.clone();
    let small_model = turn.small_model.clone();
    let state = Arc::clone(&persist.state);
    let session = persist.session.clone();

    tokio::spawn(async move {
        let title = match request_title(
            provider.as_ref(),
            &model,
            small_model.as_deref(),
            first_user,
        )
        .await
        {
            Some(title) => title,
            None => fallback,
        };
        if title.is_empty() {
            return;
        }
        store_title(&state, &session, title);
    });
}

/// Asks the config's `small_model` — or, absent one, the provider's cheapest
/// chat-capable stablemate — for a title, returning [`None`] for any failure:
/// the caller owns the fallback.
async fn request_title(
    provider: &dyn Provider,
    session_model: &str,
    small_model: Option<&str>,
    first_user: Message,
) -> Option<String> {
    let chosen = title_model(catalog::models(), provider.id(), session_model, small_model);

    let mut events = match title_stream(provider, &chosen, first_user.clone()).await {
        Ok(events) => events,
        // A refusal from `stream` is a turn that never started, so asking again
        // costs one round trip and can spend nothing else. It is the whole of
        // what checks a configured `small_model`, and it catches a catalog
        // pick the wire refuses: a platform key's cheapest row is not always
        // one its account can run. A configured `small_model` is taken at its
        // word and asked for, and a wire that will not serve it lands here.
        // A ChatGPT seat's rows are not `openai`'s under `title_model`'s
        // filter, so the seat titles with its own model.
        // The session's own model is the one candidate already validated by
        // construction — the turn that just earned this title ran on it — and
        // the guard keeps a provider that refused *that* from being asked
        // twice.
        Err(error) if chosen != session_model => {
            tracing::debug!(
                %error,
                model = %chosen,
                "the title model was refused; asking the session's own model"
            );

            match title_stream(provider, session_model, first_user).await {
                Ok(events) => events,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "the title request was refused; falling back to the prompt"
                    );
                    return None;
                }
            }
        }
        Err(error) => {
            tracing::warn!(%error, "the title request was refused; falling back to the prompt");
            return None;
        }
    };

    let mut text = String::new();
    while let Some(event) = events.next().await {
        match event {
            ProviderEvent::TextDelta(delta) => text.push_str(&delta),
            ProviderEvent::Failed(error) => {
                tracing::warn!(%error, "the title request died; falling back to the prompt");
                return None;
            }
            ProviderEvent::Finish(_) => break,
            // A toolless request has no business calling tools, and thinking
            // is stripped below either way. Sealed thinking has nowhere to go
            // at all: this request is not part of the conversation, so there
            // is no next request of its own to hand it back on.
            ProviderEvent::ReasoningDelta(_)
            | ProviderEvent::ReasoningBreak
            | ProviderEvent::ReasoningState { .. }
            | ProviderEvent::ToolCallStart { .. }
            | ProviderEvent::ToolCallDelta { .. }
            | ProviderEvent::ToolCallEnd { .. }
            // A title request offers no tools of its own and asks for no
            // gateway ones, so a row here would belong to no transcript.
            | ProviderEvent::ServerTool { .. }
            // A toolless request makes no custom call, and what the backend
            // served a title is not the session's to report (**D563**).
            | ProviderEvent::ToolCallCustom { .. }
            | ProviderEvent::Served(_)
            | ProviderEvent::Usage(_) => {}
        }
    }

    clean_title(&text)
}

/// Opens one toolless title request against `model`.
///
/// Split out of [`request_title`] because the request is built twice: once for
/// the model the catalog chose, and once for the session's own model when the
/// wire refused the first before it left the process.
async fn title_stream(
    provider: &dyn Provider,
    model: &str,
    first_user: Message,
) -> Result<BoxStream<'static, ProviderEvent>, ProviderError> {
    let request = ChatRequest {
        model: model.to_owned(),
        system: Some(TITLE_PROMPT.to_owned()),
        messages: vec![Message::user(TITLE_INSTRUCTION), first_user],
        // The whole list is this request's own: a title asks about a
        // conversation rather than continuing one.
        turn_start: 0,
        tools: Vec::new(),
        // No effort: this request may ask a cheaper stablemate the selected
        // name was never validated against.
        effort_options: serde_json::Map::new(),
        // None of the session's Responses options either (**D563**): a title
        // is not the conversation, so its tier, format and tools are not this
        // request's.
        responses: Default::default(),
    };

    provider.stream(request, CancellationToken::new()).await
}

/// The model a title request asks for: what the config's `small_model` named
/// when it named one of `provider_id`'s, else `provider_id`'s cheapest
/// **chat-capable** row, else `session_model` when the catalog offers none.
///
/// The config key wins outright rather than joining the ranking, which is
/// upstream's own shape: `getSmallModel` returns a configured spec before it
/// walks its family priorities at all. Nothing is validated against the
/// catalog on the way past — a table that does not carry the row is not the
/// same thing as a wire that will not serve it, and this build has whole
/// providers (cursor, every config-declared endpoint) the catalog knows
/// nothing about. The wire is the authority, and its refusal is caught one
/// round trip later by [`request_title`]'s retry.
///
/// # A configured spec binds to this session's provider (**D490**, `small-model-provider-bound`)
///
/// Upstream resolves a configured `small_model` in **whichever provider its
/// prefix names**: `getSmallModel` ignores the provider it was handed the
/// moment `cfg.small_model` is set and looks the spec up wholesale
/// (`packages/opencode/src/provider/provider.ts:1878`), so an anthropic
/// session there can be titled by an openai model. It can afford that because
/// a provider is a registry entry it can fetch a second one of; here a title
/// request rides the session's **own wire instance** — the one thing the
/// engine was built with — and there is no second one to construct at this
/// seam. So a foreign-prefixed spec is skipped rather than honored, with the
/// line [`crate::config::model_bound_to`] logs, and the session titles the way
/// it would have with no key at all. A cross-provider title would mean
/// selecting and authenticating a second provider inside a piece of session
/// bookkeeping, which is a much larger thing than the key asks for.
///
/// Cheapest by fresh-input price is upstream's "small model" in spirit, and it
/// was the whole of the rule until a ChatGPT-seat session was found asking
/// `text-embedding-3-small` for a title on every conversation — the cheapest
/// openai row the published catalog carries, and not a model that can hold a
/// conversation at all.
///
/// **The capability signal is [`catalog::ModelInfo::tool_call`], and not the
/// row's output modalities** — the field that sounds right and is not.
/// models.dev publishes `text-embedding-3-small` as `modalities: {"input":
/// ["text"], "output": ["text"]}`, so a modality filter would select exactly
/// the row this exists to exclude, and carrying a new catalog field to do it
/// would buy nothing. `tool_call` is the one capability [`catalog::ModelInfo`]
/// holds that every embedding row answers `false` to and every chat model
/// answers `true` to. It is a proxy — a title request offers no tools — and a
/// slightly strict one costs nothing: the worst it can do is pass over a chat
/// model whose row claims no tool support, and the next-cheapest chat model
/// titles the session just as well.
///
/// Takes the rows rather than reading [`catalog::models`] itself, the way
/// `catalog`'s own `scoped` does, so the pick can be tested against a table
/// without installing one over the process-global one every other test reads.
fn title_model(
    rows: impl Iterator<Item = Arc<catalog::ModelInfo>>,
    provider_id: &str,
    session_model: &str,
    small_model: Option<&str>,
) -> String {
    // A config that named one has answered the question, and the catalog is
    // not asked a second opinion — upstream's own order, where a `small_model`
    // returns before the family-priority walk runs at all
    // (`provider.ts`'s `getSmallModel`). Bound to this provider first: the
    // spec spells a provider, and one naming another's model is not this
    // session's to ask for (`config::model_bound_to`).
    if let Some(named) = small_model
        .and_then(|spec| crate::config::model_bound_to(spec, provider_id, SMALL_MODEL_KEY))
    {
        return named.to_owned();
    }

    rows.filter(|info| info.provider_id == provider_id && info.tool_call)
        .min_by(|a, b| a.pricing.input.total_cmp(&b.pricing.input))
        // A provider the catalog does not know — and one whose every row was
        // filtered away — keeps the session's own model, which is the one name
        // already known to work on this wire.
        .map_or_else(|| session_model.to_owned(), |info| info.id.clone())
}

/// Upstream's title cleaning: `<think>` blocks stripped, the first non-empty
/// line kept, anything past 100 characters clipped to 97 plus an ellipsis.
fn clean_title(text: &str) -> Option<String> {
    let stripped = strip_think(text);
    let line = stripped.lines().map(str::trim).find(|line| !line.is_empty())?;

    Some(if line.chars().count() > 100 {
        let clipped: String = line.chars().take(97).collect();
        format!("{clipped}...")
    } else {
        line.to_owned()
    })
}

/// Removes `<think>…</think>` blocks and the whitespace trailing them, the
/// way upstream's non-greedy regex does; an unclosed block is kept verbatim,
/// because the regex would not have matched it either.
fn strip_think(text: &str) -> String {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";

    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        kept.push_str(&rest[..start]);
        match rest[start..].find(CLOSE) {
            Some(end) => rest = rest[start + end + CLOSE.len()..].trim_start(),
            None => {
                kept.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    kept.push_str(rest);

    kept
}

/// Writes a freshly generated title onto its session, wherever that session
/// now is: still live under the engine, or already back on disk because the
/// user resumed another one mid-request. Every path holds the live lock, so
/// a concurrent finish write cannot be torn.
fn store_title(state: &SessionState, session: &SessionId, title: String) {
    let mut live = state.live.lock().expect("the live session is never poisoned");

    if let Some(info) = live.info.as_mut()
        && info.id == *session
    {
        if info.title.is_none() {
            info.title = Some(title);
            info.updated = now();
            if let Err(error) = state.storage.save_info(info) {
                tracing::warn!(session = session.as_str(), %error, "could not persist the title");
            }
        }
        return;
    }

    match state.storage.load_info(session) {
        Ok(Some(mut info)) if info.title.is_none() => {
            info.title = Some(title);
            info.updated = now();
            if let Err(error) = state.storage.save_info(&info) {
                tracing::warn!(session = session.as_str(), %error, "could not persist the title");
            }
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!(session = session.as_str(), %error, "could not reload the session to title it");
        }
    }
}

/// Settle a checkout command before compaction, persistence, or provider calls.
async fn settle_project_template(
    turn: &Turn,
    template: &crate::command::PendingTemplate,
) -> Result<crate::command::Expanded, Option<Outcome>> {
    let shell = shell::ShellTool::new();
    let fills = crate::command::Fills { session: turn.session_id.as_str(), members: None };
    let ctx = ToolCtx {
        cwd: turn.root.clone(),
        cancel: turn.cancel.child_token(),
        files: Arc::clone(&turn.files),
        credentials: turn.credentials.clone(),
        call_id: String::new(),
        spawn: None,
        postbox: None,
        tasks: None,
        ask: None,
        switch: None,
        jobs: None,
    };
    let mut outputs = Vec::with_capacity(template.spans.len());
    for span in &template.spans {
        let command = &span.command;
        let output = async {
            if turn.cancel.is_cancelled() {
                return Err(Some(Outcome::cancelled()));
            }
            let args = serde_json::json!({ "command": command });
            let mut decision = turn
                .permissions
                .lock()
                .expect("the permission rules are never poisoned")
                .gate_with_default(shell::ShellTool::ID, &args, None);
            match decision.action {
                Decision::Deny => return Ok(denied(&decision.rules)),
                Decision::Ask => {
                    decision.asked_by(template.asker.clone());
                    let id = PartId::ascending();
                    match wait_permission(
                        turn,
                        (shell::ShellTool::ID, id.as_str()),
                        shell.describe(&args),
                        &args,
                        &decision,
                    )
                    .await
                    {
                        ControlFlow::Break(stop) => return Err(stop),
                        ControlFlow::Continue(PermissionReply::Reject) => {
                            return Ok(REJECTED.to_owned());
                        }
                        ControlFlow::Continue(PermissionReply::Once | PermissionReply::Always) => {}
                    }
                }
                Decision::Allow => {}
            }
            Ok(crate::command::run_substitution(&shell, command, &ctx).await)
        }
        .await?;
        outputs.push(output);
    }
    if turn.cancel.is_cancelled() {
        return Err(Some(Outcome::cancelled()));
    }
    Ok(crate::command::settle(&template.text, &template.spans, outputs, fills, &ctx.cwd))
}

/// Runs the step loop and hands back the assistant message it accumulated,
/// together with why the turn ended — or [`None`] once every subscriber is
/// gone and there is nobody left to tell.
///
/// The assistant message is minted here, *after* the user's message, because
/// stored ids double as transcript order: the reply has to sort after the
/// prompt it answers. The early returns before that point mint one anyway —
/// never announced and never persisted, it exists so the finish event has an
/// id to name.
async fn drive(turn: &Turn) -> (Message, Option<Outcome>) {
    // Compaction runs before the user's message so the summary's id sorts
    // before it: a resumed window is "messages from the summary onward", and
    // the prompt that follows a compaction must land inside it.
    if let ControlFlow::Break(stop) = compact_if_needed(turn, false).await {
        return (Message::assistant(turn.model.clone()), stop);
    }

    // A mention is a reference and nothing more; what the file says is read
    // when a request is built. See [`PartBody::File`]. A `$` invocation is
    // the opposite — its body is loaded here, whole — see [`skill_parts`].
    // A teammate's message is the second kind and then some: it arrived
    // whole, and it leads the extras because it is content rather than an
    // attachment to some.
    let user = if let TurnKind::Prompt { mentions, skills, peers, session_mentions, command } =
        &turn.kind
    {
        user_message(
            turn,
            turn.prompt.clone(),
            command.as_deref(),
            peers,
            mentions,
            skills,
            session_mentions,
        )
        .await
    } else {
        Message::user(turn.prompt.clone())
    };
    // The prompt reaches the disk before the provider hears it: a `kill -9`
    // mid-stream must still preserve what was asked.
    if let Some(persist) = &turn.persist {
        persist.user(&user);
    }
    turn.history.lock().await.push(user.clone());

    if turn
        .events
        .send(Event::MessageStarted { session_id: turn.session_id.clone(), message: user })
        .await
        .is_err()
    {
        return (Message::assistant(turn.model.clone()), None);
    }

    let mut assistant = Message::assistant(turn.model.clone());
    // The envelope is on disk with `completed` absent before the frontend
    // sees the message; that absence is the crash marker resume reads.
    if let Some(persist) = &turn.persist {
        persist.assistant_open(&assistant);
    }
    if turn
        .events
        .send(Event::MessageStarted {
            session_id: turn.session_id.clone(),
            message: assistant.clone(),
        })
        .await
        .is_err()
    {
        return (assistant, None);
    }

    // The provider-reported spend of the steps so far. [`None`] until a step
    // reports one, so a provider that says nothing yields a message that says
    // nothing, rather than a fabricated zero.
    let mut total: Option<Usage> = None;
    // The working tree as this turn found it, taken before the first provider
    // byte and replaced after every step that ran tools. What `/undo` puts the
    // files back to.
    let mut before = track(turn).await;

    loop {
        let step = stream_step(turn, &mut assistant).await;

        if let Some(usage) = step.usage {
            total = Some(add_usage(total.unwrap_or_default(), usage));
            assistant.usage = total;
            // Each request replaces the measure: `context_tokens` is what the
            // most recent request carried, not a running sum.
            if let Some(persist) = &turn.persist {
                persist.note_input_tokens(context_carried(&usage));
            }
        }

        match step.end {
            StepEnd::Interrupted(stop) => {
                // A turn that was cancelled or died having already written
                // files is still a turn worth being able to undo, which is
                // what upstream's own cleanup does with a snapshot the step
                // loop never closed. The cost is the git call, paid once,
                // after the cancel has already stopped everything else.
                record_patch(turn, &mut assistant, before.take()).await;
                return (assistant, stop);
            }
            StepEnd::Finished { reason, calls } => {
                if calls.is_empty() {
                    // A request that ended without calling anything is the
                    // model done talking — unless somebody typed while it was.
                    // The mailbox is checked **before** the turn ends, which
                    // is the whole of "a queued message keeps the turn going":
                    // a steer waiting here continues the loop and the finish
                    // tail is simply not reached. Without this check a steer
                    // that landed during the model's last request would be
                    // announced by nothing and answered by nobody.
                    match drain_steers(turn).await {
                        ControlFlow::Break(stop) => {
                            record_patch(turn, &mut assistant, before.take()).await;
                            return (assistant, stop);
                        }
                        ControlFlow::Continue(Drained::Nothing) => {
                            record_patch(turn, &mut assistant, before.take()).await;

                            // Nobody typed, so this is where the turn ends —
                            // unless the team this session leads is still
                            // running with work on its list, which is the one
                            // thing a prompt cannot be trusted to notice about
                            // itself (`teammate::discipline`). Checked after
                            // the steer drain, deliberately: a continuation
                            // loses to a person every time. Continuing takes
                            // the same boundary bookkeeping a steer's arm
                            // below does, for the same reason.
                            if continue_for_the_team(turn).await {
                                before = track(turn).await;
                                continue;
                            }

                            return (assistant, Some(Outcome::finished(reason)));
                        }
                        // The same bookkeeping a tool step's boundary does, so
                        // the continued turn measures its next step against
                        // the tree as it stands rather than against the one
                        // this step opened on. Both drained shapes take it;
                        // only one of them touches the budget.
                        ControlFlow::Continue(drained) => {
                            if drained == Drained::Typed {
                                // A person carried the turn, so the
                                // auto-continuation budget is not the thing
                                // keeping it alive and is put back — "five
                                // *consecutive*" counted from here. A
                                // teammate's message is not that: it keeps the
                                // turn going without buying it another five,
                                // or a team with something to say every step
                                // would never let the breaker trip.
                                turn.discipline
                                    .lock()
                                    .expect("the turn guards are never poisoned")
                                    .user_took_over();
                            }
                            record_patch(turn, &mut assistant, before.take()).await;
                            before = track(turn).await;
                            continue;
                        }
                    }
                }

                // Calls resolve sequentially in arrival order: a later call
                // is allowed to depend on an earlier one's effect, and
                // interleaved permission dialogs would be unreadable anyway.
                //
                // **With one exception, and it is the whole of D462**: a run of
                // consecutive `task` calls is one batch, run at the same time.
                // Delegation is the one call whose effect nothing in the same
                // step can depend on — a child works in a conversation of its
                // own and hands back a summary — and it is also the one whose
                // sequential cost is measured in whole agent loops rather than
                // in a file read. Everything else, including a `task` call with
                // an ordinary call between it and the next one, keeps the
                // promise above word for word.

                // Over the whole step's batch and before any of it runs, which
                // is what makes the nag one block rather than one per call in
                // a fan-out (`teammate::discipline`). Nothing is refused here:
                // an anonymous subagent is still a first-class thing to want
                // (**D462**), and the model reads this on its next request.
                note_anonymous_delegations(turn, &calls);

                let mut queued: std::collections::VecDeque<BufferedCall> = calls.into();
                while let Some(first) = queued.pop_front() {
                    let mut batch = vec![first];
                    if delegates(&batch[0]) {
                        while queued.front().is_some_and(delegates) {
                            batch.push(queued.pop_front().expect("the front was just seen"));
                        }
                    }

                    let flow = if batch.len() == 1 {
                        resolve(turn, &mut assistant, &batch[0]).await
                    } else {
                        resolve_batch(turn, &mut assistant, &batch).await
                    };

                    if let ControlFlow::Break(stop) = flow {
                        let error = ToolError::Cancelled.to_string();
                        // The interrupted calls themselves first — a no-op for
                        // each one already closed — then everything queued
                        // behind them.
                        for call in &batch {
                            close_unresolved(turn, &mut assistant, call, &error).await;
                        }
                        let mut rest: Vec<BufferedCall> = queued.into();
                        fail_buffered(turn, &mut assistant, &mut rest, &error).await;
                        record_patch(turn, &mut assistant, before.take()).await;
                        return (assistant, stop);
                    }
                }

                // The step is over once its calls have run — which is where
                // this loop differs from upstream's, whose tools run inside
                // the stream and whose patch is therefore computed at the
                // `step-finish` event. Both put the part in the same place:
                // after the step's tool parts, naming the tree the step
                // started from.
                record_patch(turn, &mut assistant, before.take()).await;
                before = track(turn).await;

                // The step boundary: the tool results are in and the request
                // that carries them has not been built yet, which is the one
                // moment a new user message can join this turn without
                // reordering anything the model has already been told.
                if let ControlFlow::Break(stop) = drain_steers(turn).await {
                    return (assistant, stop);
                }
            }
        }
    }
}

/// The working tree as it stands, when this turn takes snapshots.
async fn track(turn: &Turn) -> Option<String> {
    match &turn.snapshots {
        Some(snapshots) => snapshots.track().await,
        None => None,
    }
}

/// Records what changed since `before` as a [`PartBody::Patch`] on the
/// assistant message, when anything did.
///
/// Nothing here can end a turn: a snapshot that failed reports no files, and a
/// step with no files reports no part. The part is delivered as a
/// [`Event::PartStarted`] like every other, so a frontend that has been
/// applying events holds what `/undo` will act on.
async fn record_patch(turn: &Turn, assistant: &mut Message, before: Option<String>) {
    let (Some(snapshots), Some(before)) = (&turn.snapshots, before) else {
        return;
    };

    let patch = snapshots.patch(&before).await;
    if patch.files.is_empty() {
        return;
    }

    let part = Part {
        id: PartId::ascending(),
        body: PartBody::Patch { hash: patch.hash, files: patch.files },
    };
    assistant.parts.push(part.clone());
    turn.persist_part(assistant, &part);
    // Delivered without minding a refusal: this runs on the paths that are
    // already returning, and a subscriber that has gone away has nothing left
    // to be told.
    let _ = turn
        .events
        .send(Event::PartStarted {
            session_id: turn.session_id.clone(),
            message_id: assistant.id.clone(),
            part,
        })
        .await;
}

/// Runs the `!` passthrough: the user's own command, its output, and both of
/// them in the transcript where the next model request will read them.
///
/// Spec: upstream `packages/opencode/src/session/prompt.ts` (`shellImpl`). Two
/// messages go in — a synthetic user message saying what happened, and an
/// assistant message carrying a `bash` tool part that never came from a model —
/// and the output streams into that part as it arrives. **The exit code is
/// awaited and discarded**, exactly as upstream discards it: what the model
/// needs is what the command printed.
///
/// **No permission is checked, deliberately** (**D13**). Every other route to
/// the shell is the model asking to run something; this one is the person at
/// the terminal running it themselves, and putting a dialog in front of their
/// own keystrokes would be asking them to approve their own intent. The command
/// runs in the project root under ganja's own `sh -c` shape rather than
/// upstream's login shell (**D14**).
async fn drive_shell(turn: &Turn, command: String) -> (Message, Option<Outcome>) {
    let user = Message::user(SHELL_NOTICE);
    if let Some(persist) = &turn.persist {
        persist.user(&user);
    }
    turn.history.lock().await.push(user.clone());
    if turn
        .events
        .send(Event::MessageStarted { session_id: turn.session_id.clone(), message: user })
        .await
        .is_err()
    {
        return (Message::assistant(turn.model.clone()), None);
    }

    let mut assistant = Message::assistant(turn.model.clone());
    if let Some(persist) = &turn.persist {
        persist.assistant_open(&assistant);
    }
    if turn
        .events
        .send(Event::MessageStarted {
            session_id: turn.session_id.clone(),
            message: assistant.clone(),
        })
        .await
        .is_err()
    {
        return (assistant, None);
    }

    let input = serde_json::json!({ "command": command });
    let started = now();
    let part = Part {
        id: PartId::ascending(),
        body: PartBody::Tool {
            // No model streamed this call, so there is no provider id to echo.
            // The part's own id is the only identifier there is, and it is
            // unique for the same reason a call id would be.
            call_id: String::new(),
            tool: shell::ShellTool::ID.to_owned(),
            state: ToolState::Running {
                input: input.clone(),
                metadata: serde_json::Value::Null,
                started,
            },
            custom: false,
        },
    };
    let part_id = part.id.clone();
    assistant.parts.push(part.clone());
    turn.persist_part(&assistant, &part);
    if let ControlFlow::Break(stop) = deliver(
        turn,
        Event::PartStarted {
            session_id: turn.session_id.clone(),
            message_id: assistant.id.clone(),
            part,
        },
    )
    .await
    {
        return (assistant, stop);
    }

    let (progress, mut chunks) = mpsc::unbounded_channel();
    let ctx = ToolCtx {
        // Upstream runs the user's command where the instance is; ganja runs it
        // where the project is, which is what a person typing `!git status`
        // means by "here".
        cwd: turn.root.clone(),
        cancel: turn.cancel.child_token(),
        call_id: part_id.as_str().to_owned(),
        files: Arc::clone(&turn.files),
        credentials: turn.credentials.clone(),
        spawn: None,
        postbox: None,
        // Nor a task list: the four tools are the model's doors, and this is
        // not the model.
        tasks: None,
        // A `!` passthrough is the person at the terminal running a command,
        // not the model calling a tool. There is no call to ask about and
        // nothing that could ask — and nothing that could approve a plan, so
        // the switch seam stays empty too.
        ask: None,
        switch: None,
        jobs: None,
    };
    let tool = shell::ShellTool::new();
    let running = tool.run_reporting(input.clone(), &ctx, Some(progress));
    tokio::pin!(running);

    let mut seen: Vec<u8> = Vec::new();
    let mut streaming = true;
    let result = loop {
        let chunk = tokio::select! {
            biased;
            result = &mut running => break result,
            // Disabled once the pumps have dropped their senders, so a command
            // that has stopped writing but not yet exited does not spin here.
            chunk = chunks.recv(), if streaming => chunk,
        };
        let Some(chunk) = chunk else {
            streaming = false;
            continue;
        };

        seen.extend_from_slice(&chunk);
        // Whatever else already arrived goes into the same redraw: one event
        // per burst rather than one per pipe read.
        while let Ok(more) = chunks.try_recv() {
            seen.extend_from_slice(&more);
        }

        // Progress only — deliberately not written through. What reaches the
        // disk is the completed call, and rewriting the part's file for every
        // burst would turn a chatty command into a disk benchmark.
        if let Some(part) = set_tool_state(
            &mut assistant,
            &part_id,
            ToolState::Running {
                input: input.clone(),
                metadata: serde_json::json!({ "output": String::from_utf8_lossy(&seen) }),
                started,
            },
        ) && let ControlFlow::Break(stop) = deliver(
            turn,
            Event::PartUpdated {
                session_id: turn.session_id.clone(),
                message_id: assistant.id.clone(),
                part,
            },
        )
        .await
        {
            return (assistant, stop);
        }
    };

    let completed = now();
    let (state, outcome) = match result {
        Ok(output) => (
            ToolState::Completed {
                input,
                // Upstream's completion metadata is the output and nothing
                // else. The exit code was awaited and dropped on the way here.
                metadata: serde_json::json!({ "output": output.output }),
                output: output.output,
                // Upstream leaves this empty; the command is what a transcript
                // row has to show, and it is what ganja's own `bash` tool
                // titles a call with
                // (deviation: passthrough-titles-the-command).
                title: command,
                started,
                completed,
            },
            Some(Outcome::finished(FinishReason::Completed)),
        ),
        Err(error @ ToolError::Cancelled) => (
            ToolState::Error { input, error: error.to_string(), started, completed },
            Some(Outcome::cancelled()),
        ),
        // A command that could not be started is information like any other:
        // the transcript says so and the next turn reads it.
        Err(error) => (
            ToolState::Error { input, error: error.to_string(), started, completed },
            Some(Outcome::finished(FinishReason::Completed)),
        ),
    };

    if let Some(part) = set_tool_state(&mut assistant, &part_id, state) {
        turn.persist_part(&assistant, &part);
        let _ = turn
            .events
            .send(Event::PartUpdated {
                session_id: turn.session_id.clone(),
                message_id: assistant.id.clone(),
                part,
            })
            .await;
    }

    (assistant, outcome)
}

/// Runs a compaction the user asked for.
///
/// The same path the automatic one takes, with the fill-level question skipped:
/// the user asked, and how full the window was is what they were judging. The
/// summary the compaction announced is what the finish event names, so the one
/// message this turn put on the stream is the one it closes.
async fn drive_compact(turn: &Turn) -> (Message, Option<Outcome>) {
    match compact_if_needed(turn, true).await {
        ControlFlow::Break(stop) => (Message::assistant(turn.model.clone()), stop),
        ControlFlow::Continue(Some(summary)) => {
            (summary, Some(Outcome::finished(FinishReason::Completed)))
        }
        // Nothing to summarize — an in-memory engine, a session with no
        // history, or a model the catalog cannot size. The turn still ends
        // with a finish event, because the busy slot is released by that event
        // reaching the frontend and by nothing else.
        ControlFlow::Continue(None) => (
            Message::assistant(turn.model.clone()),
            Some(Outcome::finished(FinishReason::Completed)),
        ),
    }
}

/// Tokens `chars` characters of prompt are estimated at: four characters per
/// token, the compaction fit guard's own convention.
///
/// The one estimator this port has (P14 **D470**): `Engine::context_breakdown`
/// prices every category through this so `/context`'s grid and the summarize
/// guard above can never disagree about what a character costs. A saturated
/// count only ever fails toward estimating larger, the safe direction for
/// both callers.
pub(crate) fn estimate_tokens(chars: usize) -> u64 {
    u64::try_from(chars).unwrap_or(u64::MAX) / 4
}

/// Tokens of a turn's budget the auto-compaction trigger holds back: the
/// trigger in [`compact_if_needed`] fires once the stored measure reaches
/// `percent` of the budget (`tokens × 100 ≥ budget × percent`), so what is left
/// above that is space a session never gets to fill before a compaction claims
/// it.
///
/// `threshold` is the config's `auto_compact_threshold`, ninety when no tier
/// wrote it (**D566**); it was the constant nine tenths this function divided
/// by until then. It is taken as an argument rather than read here because this
/// module has no config: the caller is the engine, which holds the resolved
/// value.
///
/// Exposed through `ContextBreakdown::reserve` so `/context`'s
/// autocompact-reserve row and its tests read this one derivation rather than
/// re-deriving the complement of the trigger themselves (P14 **D470**).
pub(crate) fn compaction_reserve(budget: u64, threshold: CompactThreshold) -> u64 {
    budget.saturating_sub(budget.saturating_mul(threshold.percent()) / 100)
}

/// The context window a turn on `model` is sized against, or [`None`] when
/// nothing can say.
///
/// **The denominator is the prompt budget, not the whole window** (**D566**):
/// `ModelInfo::prompt_budget`, the smaller of the row's `context_window` and
/// its `input_limit` where the catalog publishes one. Those two are different
/// numbers on purpose — several OpenAI rows publish
/// `{context: 1050000, input: 922000, output: 128000}`, where the window is a
/// prompt cap plus a maximum reply — and it is the prompt alone that a request
/// has to fit inside. Sizing by the window let a session accumulate past the
/// cap the vendor publishes before it first tried to compact, which is the
/// defect this closes; a row that publishes no `input_limit` is sized by its
/// window exactly as it always was.
///
/// The catalog's own row first — sizing keeps the id-only lookup, as it
/// always has. Past it, a provider the catalog cannot price may still
/// **borrow** a window (`catalog::borrowed_row`): its vendor names what it
/// served, and that spelling can be another provider's row. Never the row's
/// price — the borrowed type has none — because the one provider that
/// borrows today bills a subscription seat rather than tokens (**D556**).
/// The borrowed row carries the lender's prompt cap too, so both paths end in
/// the same `min` and read identically here. Inert today — anthropic, the only
/// lender, publishes none — and wired anyway, because the day one appears a
/// borrowed session would otherwise revert to pre-D566 sizing silently.
///
/// The served name is read only when it answers **this** model's request.
/// `Provider::served_model` is provider-wide and newest-wins, so a delegated
/// child on a model of its own moves it; its `requested` half is ganja's own
/// spelling, the same one `model` is, which is what makes that check an
/// equality rather than a guess about two vendors' names.
///
/// One function for the three readers — the auto-trigger and the fit guard
/// in [`compact_if_needed`], and the engine's `context_estimate` and
/// `context_breakdown` — so the meter a person reads and the trigger that
/// acts on it cannot disagree about the denominator. The name is kept although
/// the derivation moved: what it answers is still the figure a turn on `model`
/// is sized against, which is what every one of those readers asks it for.
pub(crate) fn context_window(provider: &dyn Provider, model: &str) -> Option<u64> {
    if let Some(row) = catalog::model(model) {
        return Some(row.prompt_budget());
    }

    let served = provider.served_model().filter(|served| served.requested == model)?;

    catalog::borrowed_row(provider.id(), &served.served).map(|row| row.prompt_budget())
}

/// Summarizes the live window into a fresh assistant message when the last
/// request already filled 90% of the model's context window, then resets the
/// window to that summary so the user's turn proceeds inside budget.
///
/// Spec: upstream `packages/core/src/session/compaction.ts` — the
/// conversation is serialized into a single toolless user message built by
/// `buildPrompt`, and an empty or failed summary leaves the session
/// uncompacted rather than dead. The trigger diverges deliberately: upstream
/// core estimates the assembled request, this port compares the stored
/// `context_tokens` against the catalog window at turn start, which is the
/// contract P4 froze (the measure survives resume). A model nothing sizes —
/// no catalog row and no borrowed one, [`context_window`] — never compacts
/// **on its own**; a manual `/compact` on it still does, without the fit
/// guard, because the person asked and nothing else will bound that
/// transcript.
///
/// The summary is announced as one complete [`Event::MessageStarted`] rather
/// than streamed: the frozen protocol closes a message only through the
/// turn's single `MessageFinished`, and a summary left open would render as
/// aborted forever. Breaks only when the turn itself is over — the user
/// cancelled, the provider died, or the subscriber is gone — and in every
/// break path `SessionInfo::summary` is untouched: there is no half-installed
/// window.
async fn compact_if_needed(
    turn: &Turn,
    forced: bool,
) -> ControlFlow<Option<Outcome>, Option<Message>> {
    let Some(persist) = &turn.persist else {
        return ControlFlow::Continue(None);
    };

    let (summary_id, context_window) = {
        let mut live = persist.state.live.lock().expect("the live session is never poisoned");
        let Some(info) = live.info.as_ref() else {
            return ControlFlow::Continue(None);
        };
        // A subagent's turn writes through a `Persist` of its own while the
        // engine stays live on the parent. Without this the child would read
        // the parent's fill level, compact its own window against it, and
        // stamp the parent's record with a summary belonging to a
        // conversation nobody was having.
        if info.id != persist.session {
            return ControlFlow::Continue(None);
        }
        // Read out before the latch below takes `live` mutably.
        let (summary_id, filled) = (info.summary.clone(), info.context_tokens);
        let window = context_window(turn.provider.as_ref(), &turn.model);
        match window {
            None => {
                // Once per session, and worded for a window that may still
                // arrive: a borrowing wire names what it served only after
                // its first turn, so turn one of such a session lands here
                // and a later turn does not.
                if !live.warned_uncataloged {
                    live.warned_uncataloged = true;
                    tracing::warn!(
                        model = turn.model.as_str(),
                        "not in the catalog and no borrowed row sizes it, so its context \
                         window is unknown; auto-compaction is off until one does"
                    );
                }
                // The automatic trigger has no fill level to read and walks
                // away. A manual one goes ahead: the person asked, and a
                // wire nothing sizes is exactly the one whose transcript
                // nothing else will ever bound — `/compact` is its only door.
                // What it loses is the fit guard below, which has no window
                // to measure against.
                if !forced {
                    return ControlFlow::Continue(None);
                }
            }
            // tokens × 100 ≥ budget × percent is "at least percent% full"
            // without leaving the integers. A saturated multiply on the
            // **left** only ever fails toward compacting sooner, which is the
            // safe direction; the right cannot saturate at all, because
            // `percent` is at most 100 and no catalog states a budget within a
            // hundredth of `u64::MAX`. Saying which side it holds for matters:
            // a saturating `budget × percent` would compact *later*, and the
            // sentence would then be reassuring about the wrong operand.
            //
            // The percentage is the config's `auto_compact_threshold`, ninety
            // when no tier wrote it (**D566**) — the constant this compared
            // against before the key existed. A manual compaction skips the
            // question: the user asked, and how full the budget is was their
            // business to judge.
            Some(window) => {
                if !forced
                    && filled.saturating_mul(100)
                        < window.saturating_mul(turn.compact_threshold.percent())
                {
                    return ControlFlow::Continue(None);
                }
            }
        }

        (summary_id, window)
    };

    // Past every return above, so this fires when a compaction is really about
    // to happen and never for a turn that merely looked at the fill level and
    // walked away. `forced` is the whole vocabulary: the two trigger sites are
    // the automatic one at the top of a turn and the `/compact` a person typed,
    // which is exactly Claude's `auto`/`manual`.
    turn.fire_hook(crate::hook::Payload::PreCompact {
        trigger: if forced { crate::hook::Trigger::Manual } else { crate::hook::Trigger::Auto },
    })
    .await;

    let window = turn.history.lock().await.clone();
    let (previous, context) = match (&summary_id, window.first()) {
        // The window already opens with an earlier summary: upstream folds it
        // into the prompt as <prior-summary> and summarizes what follows.
        (Some(id), Some(first)) if first.id == *id && first.role == Role::Assistant => {
            (summary_text(first), &window[1..])
        }
        _ => (None, &window[..]),
    };
    let serialized = serialize_conversation(context);
    if previous.is_none() && serialized.is_empty() {
        // Nothing to summarize — a fresh window under an inherited
        // `context_tokens`. Upstream returns false here too.
        return ControlFlow::Continue(None);
    }

    let prompt = build_summary_prompt(previous.as_deref(), &serialized);
    // Upstream core's fit guard: a summarize prompt the model cannot hold —
    // estimated at four characters per token — is not sent at all. Skipping
    // keeps the turn alive; the alternative is a summarize request that
    // fails or loops on the very overflow it exists to relieve. Only where
    // there is a window to fit: a manual compaction on a model nothing sizes
    // sends the prompt and lets the provider be the one to refuse it.
    let estimated = estimate_tokens(prompt.chars().count());
    if let Some(context_window) = context_window
        && estimated > context_window.saturating_sub(SUMMARY_OUTPUT_TOKENS)
    {
        tracing::warn!(
            estimated,
            context_window,
            "the history is too large to summarize; continuing uncompacted"
        );
        return ControlFlow::Continue(None);
    }

    // The frontend's compacting gauge opens on this event and on nothing
    // else (user directive, 2026-08-25), so it fires exactly when a
    // summarize request is really about to stream — past every walk-away
    // above, for both triggers.
    deliver(
        turn,
        Event::CompactionProgress {
            session_id: turn.session_id.clone(),
            tokens: 0,
            budget: SUMMARY_OUTPUT_TOKENS,
        },
    )
    .await?;

    // The same system prompt the conversation was held under. Summarizing
    // without it would judge what mattered by different instructions than the
    // ones that produced the transcript, and the summary is what the rest of
    // the session is built on.
    let request = ChatRequest {
        model: turn.model.clone(),
        system: turn.system.clone(),
        messages: vec![Message::user(prompt)],
        // One message, and it is the request's own: the conversation being
        // summarized rides inside that prompt as text.
        turn_start: 0,
        tools: Vec::new(),
        // The same model as the steps, so the same effort: a session that
        // thinks harder should not summarize with a different mind.
        effort_options: turn.effort_options.clone(),
        // The same tier and body the steps carry, and none of the directives
        // (**D563**): a summary offers no tools and is not the answer a
        // `--json-schema` document describes. The roster keys left in the body
        // are the wire's to drop, since it sees this request offers nothing.
        responses: turn.responses.summary_view(),
    };
    log_tier(turn, &request.responses);

    let (text, usage) = summarize(turn, request).await?;
    if text.trim().is_empty() {
        tracing::warn!("the summarize request said nothing; continuing uncompacted");
        return ControlFlow::Continue(None);
    }

    // What the next request will carry is the summary alone, so the stored
    // measure — what the status bar's meter and the auto-trigger both read —
    // moves with the window now rather than staying at the fill that forced
    // this compaction until the next turn happens to report usage
    // (2026-08-25). The provider's own output count where it reported one,
    // the four-characters estimate where it did not.
    let window_tokens = usage
        .map(|usage| usage.output_tokens)
        .filter(|tokens| *tokens > 0)
        .unwrap_or_else(|| estimate_tokens(text.chars().count()));

    let mut summary = Message::assistant(turn.model.clone());
    // Marked here, where the engine knows what it is minting, so a wire that
    // carries a summary forward reads the mark rather than inferring it from
    // where the message sits (`ruto`). Set before the save, so the stored row
    // carries it too.
    summary.compaction_summary = true;
    summary.parts.push(Part::text(text));
    summary.usage = usage;
    summary.complete();

    // Disk first, then the announcement, like every other write-through
    // point. A cancel between the two leaves a complete assistant message in
    // the transcript that no window pointer names — clutter, not corruption.
    if let Err(error) = persist.state.storage.save_message(&persist.session, &summary) {
        persist.complain("the summary envelope", &error);
    }
    for part in &summary.parts {
        persist.part_now(&summary, part);
    }
    persist.note_summary_usage(usage);

    deliver(
        turn,
        Event::MessageStarted { session_id: turn.session_id.clone(), message: summary.clone() },
    )
    .await?;

    *turn.history.lock().await = vec![summary.clone()];

    {
        let mut live = persist.state.live.lock().expect("the live session is never poisoned");
        if let Some(info) = live.info.as_mut()
            && info.id == persist.session
        {
            info.summary = Some(summary.id.clone());
            info.updated = now();
            info.context_tokens = window_tokens;
            if let Err(error) = persist.state.storage.save_info(info) {
                persist.complain("the compacted session record", &error);
            }
        }
    }

    ControlFlow::Continue(Some(summary))
}

/// Runs the summarize request to completion, returning its text and reported
/// usage, or the interruption that ends the turn instead. Cancel during
/// compaction behaves exactly like cancel during a turn.
async fn summarize(
    turn: &Turn,
    request: ChatRequest,
) -> ControlFlow<Option<Outcome>, (String, Option<Usage>)> {
    let mut events = match turn.provider.stream(request, turn.cancel.clone()).await {
        Ok(events) => events,
        Err(error) => return ControlFlow::Break(Some(Outcome::failed(error.to_string()))),
    };

    let mut text = String::new();
    let mut usage: Option<Usage> = None;
    // The gauge's own ledger: characters counted as they arrive, so each
    // estimate is O(delta) rather than a rescan, and announced only when the
    // estimated figure actually moved.
    let mut chars = 0usize;
    let mut announced = 0u64;
    loop {
        // Biased for the same reason the step loop is: a cancel already in
        // hand beats a fragment that happens to be ready.
        let event = tokio::select! {
            biased;
            () = turn.cancel.cancelled() => {
                return ControlFlow::Break(Some(Outcome::cancelled()));
            }
            event = events.next() => event,
        };

        let Some(event) = event else {
            if turn.cancel.is_cancelled() {
                return ControlFlow::Break(Some(Outcome::cancelled()));
            }
            break;
        };

        match event {
            ProviderEvent::TextDelta(delta) => {
                chars += delta.chars().count();
                text.push_str(&delta);
                let tokens = estimate_tokens(chars);
                if tokens > announced {
                    announced = tokens;
                    deliver(
                        turn,
                        Event::CompactionProgress {
                            session_id: turn.session_id.clone(),
                            tokens,
                            budget: SUMMARY_OUTPUT_TOKENS,
                        },
                    )
                    .await?;
                }
            }
            ProviderEvent::Usage(reported) => usage = Some(reported),
            ProviderEvent::Failed(error) => {
                return ControlFlow::Break(Some(Outcome::failed(error.to_string())));
            }
            ProviderEvent::Finish(_) => break,
            // The request offered no tools and thinking has no part; both are
            // dropped the way the step loop drops orphan reasoning. A summary
            // request is a question about the conversation rather than a step
            // of it, so state sealed while answering it belongs to nothing.
            ProviderEvent::ReasoningDelta(_)
            | ProviderEvent::ReasoningBreak
            | ProviderEvent::ReasoningState { .. } => {}
            // What the backend served a summary is not what it serves the
            // session's steps, so it is not the session's to report (**D563**).
            ProviderEvent::Served(_) => {}
            ProviderEvent::ToolCallStart { .. }
            | ProviderEvent::ToolCallDelta { .. }
            | ProviderEvent::ToolCallCustom { .. }
            | ProviderEvent::ToolCallEnd { .. }
            | ProviderEvent::ServerTool { .. } => {
                tracing::debug!("the summarize request offered no tools; dropping a call");
            }
        }
    }

    ControlFlow::Continue((text, usage))
}

/// A summary message's own text, upstream `summaryText`: text parts trimmed,
/// blanks dropped, joined by blank lines.
fn summary_text(message: &Message) -> Option<String> {
    let text = message
        .parts
        .iter()
        .filter_map(Part::as_text)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    (!text.is_empty()).then_some(text)
}

/// Serializes the window the way upstream core's `serialize` does, one block
/// per message, blank-line separated, empty renderings dropped.
fn serialize_conversation(messages: &[Message]) -> String {
    messages
        .iter()
        .map(serialize_message)
        .filter(|block| !block.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// One message as the summarize prompt shows it: `[User]:` lines for the
/// person, `[Assistant]:` / `[Assistant tool call]:` / `[Tool result]:` /
/// `[Tool error]:` lines for the model, step markers silent.
fn serialize_message(message: &Message) -> String {
    let lines: Vec<String> = match message.role {
        Role::User => message
            .parts
            .iter()
            .filter_map(|part| match &part.body {
                PartBody::Text { text } => Some(format!("[User]: {text}")),
                // What the user attached, named rather than pasted: the
                // summary is about what the conversation was for, and a file
                // the model can read again is not what it needs to remember.
                PartBody::File { path, .. } => Some(format!("[User]: @{path}")),
                // A teammate's words are not the user's, and `[User]:` is the
                // only prefix this vocabulary has for a part on this message
                // — rendering a peer under it would put a sentence this
                // person never typed into the summary as theirs, which is the
                // misattribution D495 keeps out of `Part::as_text` for the
                // same reason.
                PartBody::Peer { .. }
                | PartBody::Tool { .. }
                | PartBody::StepStart
                | PartBody::StepFinish { .. }
                | PartBody::Patch { .. }
                | PartBody::ReasoningText { .. }
                | PartBody::ServerTool { .. }
                | PartBody::Reasoning { .. } => None,
            })
            .collect(),
        Role::Assistant => message
            .parts
            .iter()
            .flat_map(|part| match &part.body {
                PartBody::Text { text } => vec![format!("[Assistant]: {text}")],
                PartBody::Tool { tool, state, .. } => {
                    let (input, outcome) = match state {
                        ToolState::Pending { input } => (
                            input.clone().unwrap_or_else(|| serde_json::json!({})).to_string(),
                            None,
                        ),
                        ToolState::Running { input, .. } => (input.to_string(), None),
                        ToolState::Completed { input, output, .. } => (
                            input.to_string(),
                            Some(format!("[Tool result]: {}", truncate_output(output))),
                        ),
                        ToolState::Error { input, error, .. } => {
                            (input.to_string(), Some(format!("[Tool error]: {error}")))
                        }
                    };
                    let call = format!("[Assistant tool call]: {tool}({input})");
                    match outcome {
                        Some(outcome) => vec![call, outcome],
                        None => vec![call],
                    }
                }
                // Sealed thinking says nothing a summary could carry: it is
                // bytes for the provider, and the conversation it summarizes
                // is what the model said and did. Readable thinking is left
                // out for the harder reason — a summary *is* what the next
                // request carries, and thinking that was never sent must not
                // reach the model by being summarized into the history.
                // A gateway's own tool run is left out for a third reason,
                // and the plainest: nothing this build sends has ever carried
                // it. The summary is what the *next request* will say the
                // conversation was, and it is composed of what the requests
                // before it actually said — the model was told this tool's
                // result by the gateway, inside a turn, and what it made of
                // that is in the reply text above.
                // A peer's words are left out on the User arm's reason, which
                // reaches further than it looks: this serializer's prefixes
                // name the two authors a conversation has, and a teammate is
                // neither of them (D495).
                PartBody::Peer { .. }
                | PartBody::File { .. }
                | PartBody::StepStart
                | PartBody::StepFinish { .. }
                | PartBody::Patch { .. }
                | PartBody::ReasoningText { .. }
                | PartBody::ServerTool { .. }
                | PartBody::Reasoning { .. } => Vec::new(),
            })
            .collect(),
    };

    lines.join("\n")
}

/// Upstream core's `truncate`: a tool output past the cap keeps its head and
/// says so.
fn truncate_output(output: &str) -> String {
    if output.chars().count() <= TOOL_OUTPUT_MAX_CHARS {
        return output.to_owned();
    }
    let kept: String = output.chars().take(TOOL_OUTPUT_MAX_CHARS).collect();

    format!("{kept}\n[truncated]")
}

/// Upstream core's `buildPrompt` (v1.18.22): the conversation inside its own
/// tags first; then — when a previous summary exists — the prior summary in
/// its tags and the combining instructions; the template always last.
fn build_summary_prompt(previous: Option<&str>, context: &str) -> String {
    let conversation =
        format!("Here is the conversation so far:\n\n<conversation>\n{context}\n</conversation>");

    match previous {
        None => [
            conversation.as_str(),
            "Create a new anchored summary from the conversation history in the <conversation> \
             tags above so another coding agent can continue the work.",
            SUMMARY_TEMPLATE,
        ]
        .join("\n\n"),
        Some(previous) => [
            conversation.as_str(),
            &format!(
                "Here is the summary of the conversation before the <conversation> above:\n\n\
                 <prior-summary>\n{previous}\n</prior-summary>"
            ),
            SUMMARY_UPDATE_INSTRUCTIONS,
            SUMMARY_TEMPLATE,
        ]
        .join("\n\n"),
    }
}

/// How one model request ended.
enum StepEnd {
    /// The stream ran out, and these calls now want to run.
    Finished { reason: FinishReason, calls: Vec<BufferedCall> },
    /// The turn is over — cancelled, failed, or abandoned — and any buffered
    /// call has already been closed.
    Interrupted(Option<Outcome>),
}

/// What one model request produced.
struct Step {
    end: StepEnd,
    /// What the request spent, when the provider said.
    usage: Option<Usage>,
}

/// The tools whose completed calls count as **touching** a file, for the
/// nested instruction walk (**D480**).
///
/// The three that open or write an actual path. `glob` and `grep` are
/// deliberately absent: a listing names files nobody asked to work in, and one
/// unanchored glob over a vendored tree would otherwise walk that whole tree's
/// instruction files into the prompt.
const FILE_TOUCHING: [&str; 3] = ["read", "edit", "write"];

/// Every file the conversation in `messages` has opened or written, resolved
/// against `cwd`.
///
/// # Where the signal comes from
///
/// The **transcript's own tool parts**, not the turn's bookkeeping: a
/// `PartBody::Tool` in [`ToolState::Completed`] whose tool is one of
/// [`FILE_TOUCHING`], read off the raw `input` the same way the language
/// server's seam does (`lsp::file_argument`) — `filePath`, which is what all
/// three spell it on the wire because their argument structs are
/// `rename_all = "camelCase"`.
///
/// Reading it here rather than recording touches as they happen is the point.
/// A side map would have to be rebuilt on resume, truncated on revert and
/// merged across subagents; a derivation cannot drift from the transcript
/// because it *is* the transcript. `Completed` only: a refused or failed call
/// never opened anything.
pub(crate) fn touched_files(messages: &[Message], cwd: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for message in messages {
        for part in &message.parts {
            let PartBody::Tool { tool, state: ToolState::Completed { input, .. }, .. } = &part.body
            else {
                continue;
            };
            if !FILE_TOUCHING.contains(&tool.as_str()) {
                continue;
            }
            let Some(named) = input.get("filePath").and_then(serde_json::Value::as_str) else {
                continue;
            };

            let path = Path::new(named);
            found.push(if path.is_absolute() { path.to_owned() } else { cwd.join(path) });
        }
    }

    found
}

/// This turn's system prompt with whatever nested instruction files the
/// conversation in `messages` has walked past appended (**D480**).
///
/// Appended after the whole composed suffix, skills block included, rather
/// than spliced in beside the up-walk tier: splicing would mean re-parsing a
/// string the engine composed, and these files arrive *later* than everything
/// else in the prompt, which is what the position says.
fn nested_system(turn: &Turn, messages: &[Message]) -> Option<String> {
    let touched = touched_files(messages, &turn.cwd);
    let block = crate::instruction::nested_suffix(&turn.root, &turn.cwd, &touched);
    if block.is_empty() {
        return turn.system.clone();
    }

    Some(match &turn.system {
        Some(system) => format!("{system}{block}"),
        // Every real session has a prompt; a scripted one that does not gets
        // the block without the separator it would have followed.
        None => block.trim_start().to_owned(),
    })
}

/// Runs one model request: step marker, stream, step-finish marker.
async fn stream_step(turn: &Turn, assistant: &mut Message) -> Step {
    // Every request opens with a step marker, upstream's `step-start` part,
    // so a transcript shows where one request ended and the next began.
    let marker = Part { id: PartId::ascending(), body: PartBody::StepStart };
    assistant.parts.push(marker.clone());
    turn.persist_part(assistant, &marker);
    if let ControlFlow::Break(stop) = deliver(
        turn,
        Event::PartStarted {
            session_id: turn.session_id.clone(),
            message_id: assistant.id.clone(),
            part: marker,
        },
    )
    .await
    {
        return Step { end: StepEnd::Interrupted(stop), usage: None };
    }

    let request = {
        let history = turn.history.lock().await;
        // Where this turn's own messages begin, taken under the same lock as
        // the clone and before anything is appended: `drive` and `drive_shell`
        // both push the message that opens a turn onto history and nothing
        // else is pushed until the turn ends, so the last element is it. A
        // steer this turn consumed reaches history only at the turn's tail,
        // which is why the wire that splits the newest user turn from the
        // history it composes (cursor) cannot find this boundary in the
        // messages themselves.
        // `saturating_sub` guards exactly one shape, an empty history, and no
        // shipped path produces one: both drivers push this turn's opening
        // message before the first step, and the compaction that *does*
        // replace a history with its summary runs ahead of that push, so the
        // shortest list a step ever sees is `[summary, prompt]` and
        // `turn_start` is 1. Nothing compacts mid-turn.
        let turn_start = history.len().saturating_sub(1);
        let mut messages = history.clone();
        // Later steps carry the reply so far — its text, its tool calls and
        // their results — which is how the model reads what its calls
        // returned. The first step has nothing to add.
        if assistant.has_content() {
            messages.push(assistant.clone());
        }
        // And after it, whatever a `Steer` added while it was being written.
        // They sort **after** the reply they interrupted because that is the
        // order their stored ids give them — the assistant's id was minted
        // when the turn opened — so what this request carries is exactly what
        // a resumed session would replay.
        messages.extend(turn.steered());

        // Upstream's `session/reminders.ts` appends these to the last user
        // message, and — on the path this port takes — never writes them
        // through, so they belong to the REQUEST and not to the transcript.
        // That is deliberate on both sides: the notice is about the state the
        // session is in right now, and a stored copy would still be telling a
        // later turn about a mode it left. This clone is the request's alone,
        // so nothing here can reach the history it was copied from.
        if !turn.reminders.is_empty()
            && let Some(user) = messages.iter_mut().rev().find(|message| message.role == Role::User)
        {
            user.parts.extend(turn.reminders.iter().cloned().map(Part::text));
        }

        // What is deferred right now, named beside the reminders as its own
        // per-step computed block — never `turn.reminders`, whose vec is
        // static for the turn, because this one shrinks as activations land
        // and has to be recomputed each step. Like the reminders it belongs
        // to the REQUEST and not to the transcript, and an empty listing
        // appends nothing, which is every scripted and golden run.
        let mut tools = turn.tools.definitions();
        let listing = turn.deferral.listing(&tools);
        if !listing.is_empty()
            && let Some(user) = messages.iter_mut().rev().find(|message| message.role == Role::User)
        {
            user.parts.push(Part::text(listing));
        }

        // The team guards' blocks, on the same seam and for the same reason:
        // they belong to the REQUEST and never to the transcript. That is
        // load-bearing here in a way it is not above — a continuation block
        // persisted as a user part would be this session showing the person
        // words they never typed, and a resumed transcript would read as
        // though they had asked the model to carry on. Taken rather than read,
        // so each block appears in exactly one request however many steps
        // follow it; empty on every turn of every session that leads no team,
        // which is every scripted and golden run.
        //
        // A **message** of their own, rather than parts pushed onto the last
        // user message the two blocks above ride on, and that is the whole of
        // where they belong: those two answer a message somebody sent, while
        // these two answer what the assistant just did. On the continue arm
        // nothing was steered, so the last user message is the prompt that
        // opened the turn — folding a block into it would put the instruction
        // *before* the reply it is about and leave the request ending on the
        // assistant's own text, which the Anthropic wire sends as a prefill
        // and refuses outright when it ends in whitespace. Appended after the
        // reply and after anything steered, this is exactly the shape a steer
        // already has: a user message the model reads last.
        let mut blocks = turn
            .discipline
            .lock()
            .expect("the turn guards are never poisoned")
            .take_blocks()
            .into_iter();
        if let Some(first) = blocks.next() {
            // **Request-only** (**D556**, Dv-22): this message is built for
            // this request and never written to the transcript, so it is
            // minted with a fresh id every time the guards speak. A wire that
            // remembers which user messages it has handed a held process would
            // otherwise read the new id in the old position as an id it was
            // given and lost — a rewind — and close the process on every
            // guarded request. The flag is what tells such a wire not to
            // remember it; see [`Message::request_only`].
            let mut guards = Message::request_only_user(first);
            guards.parts.extend(blocks.map(Part::text));
            messages.push(guards);
        }

        // The sitting's time budget (**D557**), on the same seam and carrying
        // the same marker, **after** the guards for the reason the guards come
        // after the reminders: this is the last thing said before the model
        // acts, and what it asks — that the next action be the one that
        // shortens the path — is about whatever the guards just described.
        //
        // A message of its own rather than a part folded into the guards',
        // because the two are unrelated and either may be absent: a session
        // leading no team has no guards block at all, which is every session
        // that has spawned nobody, and folding would make the deadline's
        // presence depend on the team's.
        //
        // Rebuilt at **every** step rather than taken once like the guards
        // above — see [`Turn::deadline`].
        if let Some(until) = *turn.deadline.lock().expect("the deadline is never poisoned") {
            let now = SystemTime::now();
            let remaining = until.duration_since(now).map_err(|behind| behind.duration());
            messages.push(Message::request_only_user(deadline_block(remaining, until)));
        }
        // **D492** (`deferred-mcp-tools-advertise-filtered`): what is
        // *advertised* is a subset of what is *registered* — whole MCP
        // servers past the config's `tool_defer_threshold`, largest first —
        // through this one order-preserving filter; the registry,
        // permission, hook and transcript keys stay whole. The deliberate
        // departure from Claude Code's ToolSearch: a direct call to a
        // deferred tool is *not* uncallable — it resolves in the complete
        // registry, executes under its unchanged gate, and activates by
        // executing (`finish`), because a tool result is information and a
        // correct guess is not an error. The owned risk is a schema-blind,
        // permission-allowed call reaching a real server with guessed
        // arguments: the `mcp__` prefix asks by default, and the failure
        // that follows a bad guess now advertises the schema.
        turn.deferral.retain_advertised(&mut tools);

        // The one place a peer's message becomes something a wire can carry
        // (**D495**). Like the two blocks above it belongs to the REQUEST: the
        // transcript keeps the part, so what a resume replays and what a
        // frontend draws is still a named sender's words rather than a tag
        // somebody could mistake for this conversation's own text.
        render_peer_envelopes(&mut messages);

        // The one place a mention becomes content. Doing it here rather than
        // when the user attached the file is what makes the model read the
        // file as it is *now*: a mention is a reference, and a reference
        // resolved at attach time would go stale the moment the user saved.
        resolve_mentions(&mut messages, &turn.root, &|mime| turn.provider.accepts_attachment(mime));

        // Last, over the messages this request actually carries: the
        // instruction files below the root that the work so far has walked
        // past (**D480**, declared at `instruction::nested_files`). Derived
        // here rather than tracked, so a resume rebuilds it and a revert
        // forgets it — see `instruction::nested_suffix` on the carrier.
        let system = nested_system(turn, &messages);

        ChatRequest {
            model: turn.model.clone(),
            system,
            messages,
            turn_start,
            tools,
            effort_options: turn.effort_options.clone(),
            // Everything the turn resolved (**D563**): the tier, the body, the
            // custom and hosted advertisements, `include`, and on a headless
            // `--json-schema` run the format the answer is held to.
            responses: turn.responses.clone(),
        }
    };
    log_tier(turn, &request.responses);

    let mut events = match turn.provider.stream(request, turn.cancel.clone()).await {
        Ok(events) => events,
        Err(error) => {
            return Step {
                end: StepEnd::Interrupted(Some(Outcome::failed(error.to_string()))),
                usage: None,
            };
        }
    };

    // The text part this step's fragments accumulate into, once one is open.
    // Steps do not share one: text after a tool round is a new thought, and
    // upstream gives it a new part.
    let mut open: Option<PartId> = None;
    // The same, for thinking a person can read. Its own slot rather than a
    // shared one: a model that thinks, answers, then thinks again is writing
    // into two different parts, and one slot would splice them together.
    let mut open_reasoning: Option<PartId> = None;
    // What this one request cost. The last report wins, which is also how the
    // engine treated usage before the loop existed: providers accumulate
    // internally and report complete counts.
    let mut usage: Option<Usage> = None;
    // Not empty on every step (**D559**): a placeholder an earlier step of
    // this message withheld is still waiting for the start that names it, and
    // that start arrives on this step's stream. Seeding it here is what lets
    // the rename below find it — and what lets every interruption below close
    // it with the rest, since a withheld row is a call of this step until
    // something names it or nothing can.
    let mut calls: Vec<BufferedCall> = composing(assistant);

    /// Closes the buffered calls and hands back the interruption, so every
    /// early exit below stays one expression.
    macro_rules! interrupt {
        ($stop:expr, $error:expr) => {{
            fail_buffered(turn, assistant, &mut calls, $error).await;
            return Step { end: StepEnd::Interrupted($stop), usage };
        }};
    }

    let reason = loop {
        // Recomputed each pass: a flush clears it, a first delta sets it.
        let flush_due = turn.flush_deadline();

        // Biased so that a cancel already in hand always wins the race
        // against a fragment that happens to be ready, which is what bounds
        // how long a cancelled turn can keep streaming. The flush arm sits
        // last: with fragments arriving it never fires, and the delta path
        // enforces the same deadline inline — this arm exists for a stream
        // that goes quiet with text still unwritten.
        let event = tokio::select! {
            biased;
            () = turn.cancel.cancelled() => {
                interrupt!(Some(Outcome::cancelled()), &ToolError::Cancelled.to_string());
            }
            event = events.next() => event,
            () = flush_after(flush_due), if flush_due.is_some() => {
                turn.persist_flush(assistant);
                continue;
            }
        };

        let Some(event) = event else {
            // A stream that ends after a cancel ended because of it; one that
            // ends without a finish has said all it is going to.
            if turn.cancel.is_cancelled() {
                interrupt!(Some(Outcome::cancelled()), &ToolError::Cancelled.to_string());
            }
            break FinishReason::Completed;
        };

        match event {
            ProviderEvent::TextDelta(delta) => {
                let part_id = match &open {
                    Some(part_id) => part_id.clone(),
                    None => {
                        let part = Part::text(String::new());
                        let part_id = part.id.clone();
                        assistant.parts.push(part.clone());
                        open = Some(part_id.clone());
                        turn.persist_part(assistant, &part);

                        if let ControlFlow::Break(stop) = deliver(
                            turn,
                            Event::PartStarted {
                                session_id: turn.session_id.clone(),
                                message_id: assistant.id.clone(),
                                part,
                            },
                        )
                        .await
                        {
                            interrupt!(stop, &ToolError::Cancelled.to_string());
                        }

                        part_id
                    }
                };

                // Addressed by id, not by position: a tool part opened
                // mid-step means the text part is no longer the newest one.
                if let Some(text) = assistant
                    .parts
                    .iter_mut()
                    .find(|part| part.id == part_id)
                    .and_then(Part::as_text_mut)
                {
                    text.push_str(&delta);
                }
                turn.persist_text_delta(assistant, &part_id);

                if let ControlFlow::Break(stop) = deliver(
                    turn,
                    Event::PartDelta {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part_id,
                        delta,
                    },
                )
                .await
                {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            ProviderEvent::ToolCallStart { id, name } => {
                // A second start for a call this step holds (**D559**). For a
                // call held under `COMPOSING` it is a wire that learned the
                // call's tool late — cursor announces a call as the model
                // begins it and names it only when the exec lands — so the
                // **last name wins** and the call and its row are renamed in
                // place. Nothing else about the call moves: its id, its part,
                // its position in the message and its argument buffer all
                // stay, and everything that reads the name — the permission
                // gate, the hooks, what the transcript runs — reads it at
                // `prepare` or later, which is after this.
                //
                // A call already named is never renamed, whatever the second
                // start says: that is a degenerate wire reusing one id for two
                // calls (chat-completions' `""` on parallel calls, an
                // anthropic block with no id), and renaming one real call to
                // another's name — or back to `COMPOSING`, which would
                // withhold it — would be worse than ignoring the start, which
                // is what every wire got before D559.
                if let Some(held) = calls.iter_mut().find(|call| call.id == id) {
                    if held.name != COMPOSING || name == COMPOSING {
                        tracing::debug!(id, "the provider started the same call twice");
                        continue;
                    }
                    let Some(renamed) = rename_tool(assistant, &held.part_id, name.clone()) else {
                        continue;
                    };
                    held.name = name;
                    if let ControlFlow::Break(stop) = update_part(turn, assistant, renamed).await {
                        interrupt!(stop, &ToolError::Cancelled.to_string());
                    }
                    continue;
                }

                let part = Part::tool(id.clone(), name.clone());
                calls.push(BufferedCall {
                    id,
                    name,
                    json: String::new(),
                    part_id: part.id.clone(),
                });
                assistant.parts.push(part.clone());
                turn.persist_part(assistant, &part);

                if let ControlFlow::Break(stop) = deliver(
                    turn,
                    Event::PartStarted {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part,
                    },
                )
                .await
                {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            // Argument fragments accumulate silently: the part stays
            // `Pending` until the call resolves, and frontends read the
            // parsed input off the `Running` state rather than assembling raw
            // JSON themselves. An orphan fragment is dropped the way upstream
            // drops orphan reasoning deltas.
            ProviderEvent::ToolCallDelta { id, json } => {
                match calls.iter_mut().find(|call| call.id == id) {
                    Some(call) => call.json.push_str(&json),
                    None => tracing::debug!(id, "argument fragment for an unknown call"),
                }
            }
            // Arrival order already decides execution order, so the marker
            // changes nothing about *what runs* — but it is the moment the
            // call's arguments are complete, and a part that can name them
            // should (2026-08-15): the rows a person watches while the step's
            // earlier calls run then say what will run, not a bare tool name.
            // The state stays `Pending` — a part marked `Running` before it
            // ran would be lying — and arguments that do not parse leave the
            // part bare here for `prepare` to fail with the message the model
            // reads.
            ProviderEvent::ToolCallEnd { id } => {
                let Some(call) = calls.iter().find(|call| call.id == id) else {
                    tracing::debug!(id, "completion marker for an unknown call");
                    continue;
                };
                let Ok(args) = parse_args(&call.json) else {
                    continue;
                };
                let updated = match assistant.parts.iter_mut().find(|part| part.id == call.part_id)
                {
                    Some(part) => {
                        if let PartBody::Tool { state, .. } = &mut part.body {
                            *state = ToolState::Pending { input: Some(args) };
                        }
                        part.clone()
                    }
                    None => continue,
                };
                if let ControlFlow::Break(stop) = update_part(turn, assistant, updated).await {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            ProviderEvent::Usage(reported) => usage = Some(reported),
            // A provider that died mid-stream keeps whatever it already
            // streamed — the transcript is honest about how far it got — but
            // the turn is reported as failed, and any call the model asked
            // for before dying is closed unrun: the next request needs every
            // opened call to carry a result.
            ProviderEvent::Failed(error) => {
                interrupt!(Some(Outcome::failed(error.to_string())), STRANDED);
            }
            ProviderEvent::Finish(reason) => break reason,
            // A tool the provider ran on its own side (**D489**). It is
            // written through as a finished part and delivered like any
            // other, and it is deliberately **not** routed anywhere near
            // `calls`: there is nothing to execute, nothing to ask permission
            // for, and nothing for the next request to carry. What it changes
            // is what a person sees.
            //
            // A binary answer never reaches the row (**D563**): the bytes go
            // to a file under the data home named for this part, and the row
            // records the path. Whatever text is left is clamped the way every
            // tool result is, so the worst a vendor can put in `output` is a
            // spill path rather than megabytes in the transcript.
            ProviderEvent::ServerTool { tool, input, output, blob } => {
                let mut part = Part::server_tool(tool, input, String::new());
                let output = match blob {
                    Some(blob) => server_tool_blob(&part.id, blob).await,
                    None => output,
                };
                if let PartBody::ServerTool { output: recorded, .. } = &mut part.body {
                    *recorded = crate::tool::truncate::clamp(&output).text;
                }
                assistant.parts.push(part.clone());
                turn.persist_part(assistant, &part);

                if let ControlFlow::Break(stop) = deliver(
                    turn,
                    Event::PartStarted {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part,
                    },
                )
                .await
                {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            // The boundary between two thoughts (2026-08-25): the wire says
            // a new summary block opened, so the next readable delta starts
            // a part of its own — one thinking marker per thought — instead
            // of splicing onto the last. A break with nothing open says
            // nothing.
            ProviderEvent::ReasoningBreak => {
                open_reasoning = None;
            }
            // How the call was advertised (**D563**). Nothing about what runs
            // changes — the deltas that follow are an ordinary argument object
            // — but the next request replays a custom call as a custom item,
            // and a stream cut before the call closes must still leave a row
            // that says so. The part was first written at the start above, so
            // this arm writes it again itself rather than waiting for the end.
            ProviderEvent::ToolCallCustom { id } => {
                let Some(call) = calls.iter().find(|call| call.id == id) else {
                    tracing::debug!(id, "custom marker for an unknown call");
                    continue;
                };
                let updated = match assistant.parts.iter_mut().find(|part| part.id == call.part_id)
                {
                    Some(part) => {
                        if let PartBody::Tool { custom, .. } = &mut part.body {
                            *custom = true;
                        }
                        part.clone()
                    }
                    None => continue,
                };
                if let ControlFlow::Break(stop) = update_part(turn, assistant, updated).await {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            // What the backend said it served (**D563**), into the session's
            // slot when this turn writes one; the last frame wins.
            ProviderEvent::Served(served) => {
                if let Some(slot) = &turn.served {
                    *slot.lock().expect("the served slot is never poisoned") = Some(served);
                }
            }
            // Reasoning a person could read, which is a part of its own — not
            // pasted into the reply, and not sent anywhere. It is written
            // through and delivered for the same reason a text delta is: a
            // frontend that applies every event has to end up holding what the
            // transcript holds, and this is now part of that.
            ProviderEvent::ReasoningDelta(delta) => {
                let part_id = match &open_reasoning {
                    Some(part_id) => part_id.clone(),
                    None => {
                        let part = Part::reasoning_text(String::new());
                        let part_id = part.id.clone();
                        assistant.parts.push(part.clone());
                        open_reasoning = Some(part_id.clone());
                        turn.persist_part(assistant, &part);

                        if let ControlFlow::Break(stop) = deliver(
                            turn,
                            Event::PartStarted {
                                session_id: turn.session_id.clone(),
                                message_id: assistant.id.clone(),
                                part,
                            },
                        )
                        .await
                        {
                            interrupt!(stop, &ToolError::Cancelled.to_string());
                        }

                        part_id
                    }
                };

                if let Some(text) = assistant
                    .parts
                    .iter_mut()
                    .find(|part| part.id == part_id)
                    .and_then(Part::streamed_mut)
                {
                    text.push_str(&delta);
                }
                // The debounce is keyed on the part, and flushes the old one
                // when a different part goes dirty — so interleaved thinking
                // and reply need nothing of their own here.
                turn.persist_text_delta(assistant, &part_id);

                if let ControlFlow::Break(stop) = deliver(
                    turn,
                    Event::PartDelta {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part_id,
                        delta,
                    },
                )
                .await
                {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
            // Reasoning the *provider* will read does have one, and it is
            // written through like any other part for one reason: the next
            // request is built from the transcript, so state that only lived
            // in this loop would be state the turn's second step no longer
            // has. It reaches the event stream for the same reason — a
            // frontend that applies every event holds exactly what the next
            // request will carry, and this is now part of that.
            ProviderEvent::ReasoningState { item, encrypted } => {
                let part = Part::reasoning(turn.provider.id(), item, Some(encrypted));
                assistant.parts.push(part.clone());
                turn.persist_part(assistant, &part);

                if let ControlFlow::Break(stop) = deliver(
                    turn,
                    Event::PartStarted {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part,
                    },
                )
                .await
                {
                    interrupt!(stop, &ToolError::Cancelled.to_string());
                }
            }
        }
    };

    // A call still named `COMPOSING` was begun and never named (**D559**),
    // so it is withheld from `prepare`: `…` is no tool, and running it would
    // write an unknown-tool error into the transcript and then open a second
    // part for the same id when the name did arrive. What happens to it
    // turns on whether this step hands the engine anything to run. If it
    // does, the wire paused for another call — the recording's write, whose
    // partial came 0.6 s before cursor's own read and whose exec came 51 s
    // after — and the row stays open, `Pending` in this message, for the
    // next step to seed. If it does not, the stream is over and nothing will
    // name it, so it is closed unrun here.
    let unnamed: Vec<BufferedCall> = calls.extract_if(.., |call| call.name == COMPOSING).collect();
    if calls.is_empty() {
        for call in &unnamed {
            close_unresolved(turn, assistant, call, UNSENT).await;
        }
    }

    // The request is over: mark what it spent, upstream's `step-finish` part.
    // The marker is born complete, so this is the one append whose
    // `PartStarted` already carries content. Writing it also flushes the
    // step's text part, which is the step-end flush the debounce promises.
    let marker = Part {
        id: PartId::ascending(),
        body: PartBody::StepFinish { usage: usage.unwrap_or_default() },
    };
    assistant.parts.push(marker.clone());
    turn.persist_part(assistant, &marker);
    if let ControlFlow::Break(stop) = deliver(
        turn,
        Event::PartStarted {
            session_id: turn.session_id.clone(),
            message_id: assistant.id.clone(),
            part: marker,
        },
    )
    .await
    {
        interrupt!(stop, &ToolError::Cancelled.to_string());
    }

    Step { end: StepEnd::Finished { reason, calls }, usage }
}

/// Turns every [`PartBody::File`] in `messages` into what the selected wire
/// can carry, by reading the file it names **now**.
///
/// Three outcomes, decided by the part's mime and by `carries` — the selected
/// provider's [`accepts_attachment`](crate::provider::Provider::accepts_attachment)
/// answer:
///
/// - a text mime (and SVG, upstream's one image that reads as text) becomes
///   the tagged text block it always did, sliced to the mention's line range
///   when one was named;
/// - a binary mime the wire carries stays a file part, its `content` filled
///   with the base64 the wire's encoder will spend — the read happens here so
///   `ganja-protocol` never needs a base64 dependency — unless the file holds
///   more than [`MAX_ATTACHMENT_BYTES`], when it degrades to a text block
///   naming the file, its kind and that limit (`yr3e`);
/// - a binary mime the wire does **not** carry degrades to a text block naming
///   the file and its kind. Never a dropped part and never a failed turn: the
///   model learns what was attached even when the wire cannot show it
///   (graceful degradation, the LSP precedent). The frontend warned at submit
///   time via `Engine::accepts_attachment`, so the status line already said
///   why.
///
/// Called on the request's own copy of the history, never on the history
/// itself: the transcript keeps the reference, so the next request reads the
/// file again rather than replaying whatever it said the first time. That is
/// upstream's shape — its file part carries a URL the server resolves per
/// request — and it is what the `@`-mention promise actually is.
///
/// **A mention is not a read.** Nothing here touches
/// [`FileTimes`](crate::tool::FileTimes), so a file the user attached is still
/// a file the model has not opened, and `edit` still refuses it (R9).
///
/// The read is synchronous on the turn task, like every
/// [`Persist`] write: these are small files, and the lane that absorbs
/// backpressure is this one. A binary one that is not small costs a read of
/// the limit and one byte more, never the whole of it.
fn resolve_mentions(
    messages: &mut [Message],
    root: &std::path::Path,
    carries: &dyn Fn(&str) -> bool,
) {
    resolve_mentions_within(messages, root, carries, MAX_ATTACHMENT_BYTES);
}

/// The most bytes one binary attachment may hold and still be carried.
///
/// The Messages API's 32 MB request ceiling, rounded up to 32 MiB (`yr3e`). A file past it cannot
/// fit however it is sent, since base64 only grows it, so reading it whole —
/// then encoding it, then copying it into a request body or, on the
/// `claude-code` wire, one stdin line — would spend memory on a request the
/// vendor refuses anyway. Every wire reads the same `content`, so the bound
/// is the engine's rather than any one wire's.
const MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;

/// [`resolve_mentions`] under a binary-attachment `limit` of the caller's
/// choosing, which is what lets a test reach the bound without writing
/// [`MAX_ATTACHMENT_BYTES`] of fixture.
fn resolve_mentions_within(
    messages: &mut [Message],
    root: &std::path::Path,
    carries: &dyn Fn(&str) -> bool,
    limit: u64,
) {
    for message in messages {
        for part in &mut message.parts {
            let PartBody::File { path, mime, start, end, .. } = &part.body else {
                continue;
            };
            let (path, mime, start, end) = (path.clone(), mime.clone(), *start, *end);

            part.body = if !crate::attachment::is_binary(&mime) {
                PartBody::Text { text: attached(root, &path, start, end) }
            } else if carries(&mime) {
                match crate::attachment::read_bounded(&root.join(&path), limit) {
                    Ok(crate::attachment::Bounded::Whole(bytes)) => {
                        use base64::Engine as _;
                        use base64::engine::general_purpose::STANDARD;
                        PartBody::File {
                            path,
                            mime,
                            start,
                            end,
                            content: Some(STANDARD.encode(bytes)),
                        }
                    }
                    // Named, never carried: the model still learns what was
                    // attached, and the vendor is never sent a request it
                    // would refuse whole.
                    Ok(crate::attachment::Bounded::Over) => PartBody::Text {
                        text: by_name_only(
                            &path,
                            &mime,
                            &format!("larger than the {limit}-byte attachment limit"),
                        ),
                    },
                    // The same failure block a text mention earns: the user
                    // attached it deliberately, and a silently missing
                    // attachment reads as a user who never mentioned anything.
                    Err(error) => PartBody::Text {
                        text: format!(
                            "<attached-file path=\"{path}\">\n(could not be read: {error})\n</attached-file>"
                        ),
                    },
                }
            } else {
                PartBody::Text {
                    text: by_name_only(
                        &path,
                        &mime,
                        &format!("this provider's wire does not carry {mime} content"),
                    ),
                }
            };
        }
    }
}

/// The block a binary attachment degrades to when its bytes are not sent:
/// the name and the kind, and `why` the bytes are not there. One renderer for
/// both reasons, so the two blocks cannot drift apart.
fn by_name_only(path: &str, mime: &str, why: &str) -> String {
    format!(
        "<attached-file path=\"{path}\" mime=\"{mime}\">\n(attached by name only: {why})\n</attached-file>"
    )
}

/// The literal sequence a peer's body may not carry, because carrying it would
/// end the envelope early.
///
/// The `>` is deliberately not part of it: `</teammate-message  >` closes the
/// tag as surely as `</teammate-message>` does, so what has to be neutralized
/// is the name, not the whole tag.
const PEER_CLOSING: &str = "</teammate-message";

/// What [`PEER_CLOSING`] becomes: the same characters, as text that closes
/// nothing.
const PEER_CLOSING_ESCAPED: &str = "&lt;/teammate-message";

/// Renders every [`PartBody::Peer`] in `messages` into the text of the turn it
/// arrived on, as the `<teammate-message>` envelope of the Claude teammates
/// reference §5.3 (**D495**).
///
/// Called on the request's own copy of the history, beside [`resolve_mentions`]
/// and for a related reason: the stored part is the record, and this is the one
/// shape a model can be handed it in. No wire encodes a `Peer` part of its own
/// — each of them spells that arm out — because no vendor has a role for
/// "somebody else's agent", so a peer's message rides the user turn's text,
/// which is what it actually is: something this conversation was told.
///
/// The part becomes a text part rather than a message of its own, so a turn
/// carrying one still reads as one turn. That is also what makes the context
/// meter's counting of a peer part (`engine::message_chars`) true rather than
/// optimistic: the characters it counts are characters the next request spends.
///
/// # Escaping, and why only these two rules
///
/// The envelope is a tag around text nobody on this side wrote, so both ways
/// out of it are closed:
///
/// - every attribute value has `&`, `<`, `>` and `"` replaced by their
///   entities ([`escape_attribute`]), so a value cannot end its own quotes and
///   write an attribute — or a whole tag — of its own;
/// - the body is left **verbatim** except for [`PEER_CLOSING`], which becomes
///   [`PEER_CLOSING_ESCAPED`]. A peer able to close the envelope early could
///   write anything after it, and what is outside the envelope reads as this
///   conversation's own.
///
/// Everything else in the body is left alone on purpose. A teammate reporting
/// on HTML is reporting on HTML, and a body escaped wholesale would be a code
/// review nobody can read, spent against nothing: no other sequence in there
/// carries authority.
fn render_peer_envelopes(messages: &mut [Message]) {
    for message in messages {
        for part in &mut message.parts {
            let PartBody::Peer { from, summary, color, body } = &part.body else {
                continue;
            };

            part.body = PartBody::Text {
                text: peer_envelope(from, summary.as_deref(), color.as_deref(), body),
            };
        }
    }
}

/// One peer's message, spelled as §5.3 spells it.
///
/// `color` is written whenever the part carries one: §5.3 writes that
/// attribute "only if it validates", and a part's `color` is absent unless it
/// did — the check ran where the member was recorded, and re-deciding it here
/// would be a second opinion about somebody else's roster.
///
/// `summary` goes through
/// [`display_summary`](crate::protocol::team::display_summary) — blank
/// dropped, the rest capped — the one projection this envelope shares with
/// both frontends' renderers. The cap runs **before** the escaping, so what
/// it counts is the peer's own characters rather than the entities they
/// expand into.
fn peer_envelope(from: &str, summary: Option<&str>, color: Option<&str>, body: &str) -> String {
    let mut open = format!("<teammate-message teammate_id=\"{}\"", escape_attribute(from));
    if let Some(color) = color {
        open.push_str(&format!(" color=\"{}\"", escape_attribute(color)));
    }
    if let Some(capped) = crate::protocol::team::display_summary(summary) {
        open.push_str(&format!(" summary=\"{}\"", escape_attribute(capped)));
    }

    format!("{open}>\n{}\n</teammate-message>", body.replace(PEER_CLOSING, PEER_CLOSING_ESCAPED))
}

/// One attribute value, with the four characters that could end it — or start
/// something of their own — replaced by their entities.
///
/// The ampersand goes first, and has to: replacing it after the others would
/// walk back over the entities they just wrote and turn `&lt;` into
/// `&amp;lt;`.
///
/// Not `instruction::escaped`, deliberately: that escaper also turns `'` into
/// `&#39;`, and sharing it would change the §5.3 envelope's bytes for a
/// summary or member name holding an apostrophe.
fn escape_attribute(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// One mentioned file as the model reads it: a tag naming where it came from
/// — and, for an `@path#12-40` mention, which lines — then whatever it says.
///
/// A path that cannot be read becomes a block saying so rather than nothing:
/// the user attached it deliberately, and a silently missing attachment reads
/// to the model as a user who never mentioned anything.
fn attached(root: &std::path::Path, path: &str, start: Option<u32>, end: Option<u32>) -> String {
    let resolved = root.join(path);
    let body = if resolved.is_dir() {
        // Upstream attaches a directory as a part of its own; this build
        // resolves files only (deviation: mentions-resolve-files-only), and
        // says so where the model can act on it.
        "(this is a directory; name a file inside it, or use glob and grep)".to_owned()
    } else {
        match std::fs::read_to_string(&resolved) {
            Ok(text) => {
                let text = match start {
                    Some(start) => sliced(&text, start, end),
                    None => text,
                };
                crate::tool::truncate::clamp(&text).text
            }
            Err(error) => format!("(could not be read: {error})"),
        }
    };

    // Upstream hands the provider a file part and lets it decide; ganja has no
    // such part, so the file arrives as text that says where it came from
    // (deviation: mention-renders-as-a-tagged-block). The range rides the tag
    // so two slices of one file stay distinguishable to the model.
    match (start, end) {
        (Some(start), Some(end)) => {
            format!(
                "<attached-file path=\"{path}\" lines=\"{start}-{end}\">\n{body}\n</attached-file>"
            )
        }
        (Some(start), None) => {
            format!("<attached-file path=\"{path}\" lines=\"{start}-\">\n{body}\n</attached-file>")
        }
        (None, _) => format!("<attached-file path=\"{path}\">\n{body}\n</attached-file>"),
    }
}

/// Lines `start` through `end` of `text`, 1-indexed and inclusive; to the end
/// of the file when `end` is absent.
///
/// An `end` at or before `start` is treated as absent, which is upstream's
/// keep-the-end-only-when-`start < end` rule applied at the read as well as at
/// the scan — the scan already normalizes what a person types, so this arm
/// only matters for a range a wire client sent by hand.
fn sliced(text: &str, start: u32, end: Option<u32>) -> String {
    let lines = text.lines().skip(start.saturating_sub(1) as usize);

    match end.filter(|end| *end > start) {
        Some(end) => lines.take((end - start) as usize + 1).collect::<Vec<_>>().join("\n"),
        None => lines.collect::<Vec<_>>().join("\n"),
    }
}

/// A call that has been parsed, admitted by its hooks and let through the
/// permission gate, and has not run yet.
///
/// Owns its call rather than borrowing it, because a batched one is handed to
/// a task of its own and a borrow of the step's buffer could not travel.
struct Prepared {
    call: BufferedCall,
    tool: Arc<dyn Tool>,
    args: serde_json::Value,
    /// What this call's `PreToolUse` hook asked to add to the result the model
    /// reads, kept until [`finish`] appends it. **Per call, not per turn**:
    /// several calls can be in flight, and each one's hook conversation is
    /// its own.
    hook: crate::hook::Outcome,
}

/// A prepared call whose part already says `Running`, with everything its body
/// needs and nothing of the turn.
///
/// The split point of the whole executor: everything above this is the turn's
/// own thread holding `&mut Message`, and everything in [`body`] is work a
/// batch may put on a task of its own.
struct Started {
    prepared: Prepared,
    /// When the part started running, which its terminal state repeats.
    at: u64,
    ctx: ToolCtx,
    /// The turn's token, cloned: what ends the wait for a result, and what the
    /// grace below is measured against.
    cancel: CancellationToken,
}

/// A call that has run, and whatever it produced.
struct Finished {
    prepared: Prepared,
    at: u64,
    result: Result<ToolOutput, ToolError>,
}

/// Resolves one buffered call: parse, gate, run, and put the result — or the
/// reason there is none — where the model reads it next.
///
/// Breaks only when the turn itself is over: the user cancelled, or the
/// subscriber is gone. Everything else, including a refusal and a tool that
/// failed, continues the loop.
///
/// Four phases, and only one of them is separable: [`prepare`], [`start`] and
/// [`finish`] hold the assistant message and run on the turn's own thread,
/// while [`body`] holds nothing of the turn at all. A single call runs all four
/// end to end here; [`resolve_batch`] runs the same four for several calls,
/// which is what makes "a batched call behaves like an unbatched one" a
/// property of the code rather than of anyone's discipline.
async fn resolve(
    turn: &Turn,
    assistant: &mut Message,
    call: &BufferedCall,
) -> ControlFlow<Option<Outcome>> {
    let Some(prepared) = prepare(turn, assistant, call).await? else {
        // The call was refused, unknown or unparseable, and `prepare` already
        // put the reason where the model reads it.
        return ControlFlow::Continue(());
    };
    let started = start(turn, assistant, prepared).await?;

    finish(turn, assistant, body(started).await).await
}

/// Runs a step's consecutive `task` calls at the same time, applying each
/// child's result the moment it comes home (**D462**).
///
/// Three orders live here and only two of them are the same:
///
/// - **Call order** decides who is prepared, who is asked about, and who
///   starts — so a dialog the batch's own calls raise is still one dialog at a
///   time, in the order the model made them, and the parts were opened in that
///   order while the step streamed.
/// - **Completion order** decides who is applied. A child that finishes first
///   is written into the transcript first, whichever call it was.
/// - **Part order** is call order and stays that way: each result rewrites the
///   part its own call opened, in place. That is what makes a resumed session
///   read back the turn the model itself would have built.
///
/// The cap is [`Turn::concurrency`]: at most that many bodies are ever polled,
/// and the rest wait their turn to *start* rather than being started and
/// throttled — a call that has not begun has an honest `Pending` part, where
/// one marked `Running` for a minute before it ran would not.
async fn resolve_batch(
    turn: &Turn,
    assistant: &mut Message,
    calls: &[BufferedCall],
) -> ControlFlow<Option<Outcome>> {
    let mut waiting: std::collections::VecDeque<Prepared> =
        std::collections::VecDeque::with_capacity(calls.len());
    // The first reason the turn ended, kept rather than returned on the spot:
    // whatever is already running has to be drained before this function may
    // hand the assistant message back.
    let mut stop: Option<Option<Outcome>> = None;

    for call in calls {
        match prepare(turn, assistant, call).await {
            ControlFlow::Continue(Some(prepared)) => waiting.push_back(prepared),
            // Refused, unknown or unparseable: already closed, and the batch
            // carries on without it exactly as a sequential step would.
            ControlFlow::Continue(None) => {}
            ControlFlow::Break(reason) => {
                stop = Some(reason);
                break;
            }
        }
    }

    let mut running = tokio::task::JoinSet::new();
    loop {
        while stop.is_none()
            && running.len() < turn.concurrency.max(1)
            && let Some(prepared) = waiting.pop_front()
        {
            match start(turn, assistant, prepared).await {
                ControlFlow::Continue(started) => {
                    running.spawn(body(started));
                }
                ControlFlow::Break(reason) => stop = Some(reason),
            }
        }

        let Some(joined) = running.join_next().await else {
            break;
        };
        match joined {
            // Applied even when the turn is already over: the tool really did
            // run, and what it produced belongs in the transcript whether or
            // not anybody is still listening. `finish` refuses to publish on a
            // cancelled turn by itself.
            Ok(finished) => {
                if let ControlFlow::Break(reason) = finish(turn, assistant, finished).await {
                    stop = stop.or(Some(reason));
                }
            }
            // A tool that panicked kills the turn task, which is exactly what
            // it did before any of this ran on a task of its own. Reporting it
            // as a failed call instead would be a nicer build and a different
            // one, and this wave is not where that gets decided.
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Only `abort` produces this and nothing here aborts; if it ever
            // happens the batch is over, and the loop's caller closes every
            // call it left unresolved.
            Err(error) => {
                tracing::error!(%error, "a batched tool call ended without a result");
                stop = stop.or(Some(Some(Outcome::cancelled())));
            }
        }
    }

    match stop {
        Some(reason) => ControlFlow::Break(reason),
        None => ControlFlow::Continue(()),
    }
}

/// The call-time effective default [`prepare`] hands `gate_with_default`
/// (**D531**): [`Decision::Ask`] for exactly `send_message`, in exactly a
/// session that leads nobody and whose resolved posture asks — otherwise
/// [`None`], the static ladder untouched. Reachable since **D543** made
/// [`Turn::teamless`] a read of the session's own registry; before it, the
/// flag that fed this was set by an installer no shipped binary called.
///
/// A function of `turn`'s own two fields rather than a value baked in at the
/// turn's start, so the wording stays literal to the ruling's own "the
/// engine computes the tool's effective default from live state ... at each
/// `send_message` call" — though both inputs are in fact fixed for this
/// turn's whole life, the same read-once-at-start discipline every other
/// per-turn value here keeps. Everything above this rung is untouched by
/// construction: an explicit rule, a stored "always allow", and a deny all
/// still outrank whatever this returns — [`Permissions::gate_with_default`]'s
/// own contract.
fn effective_default(turn: &Turn, tool: &str) -> Option<Decision> {
    (tool == send_message::ID
        && turn.teamless
        && turn.teamless_send == crate::config::TeamlessSend::Ask)
        .then_some(Decision::Ask)
}

/// Parses, hooks and gates one call, and reports what is left to run.
///
/// [`None`] is a call that is already over — unparseable, naming a tool that
/// is not there, refused by a rule, blocked by a hook, or turned down at the
/// dialog — with the reason already where the model reads it.
async fn prepare(
    turn: &Turn,
    assistant: &mut Message,
    call: &BufferedCall,
) -> ControlFlow<Option<Outcome>, Option<Prepared>> {
    let args = match parse_args(&call.json) {
        Ok(args) => args,
        Err(error) => {
            let message = invalid_call(&error);
            return closed(fail_call(turn, assistant, call, serde_json::json!({}), &message).await);
        }
    };

    let Some(tool) = turn.tools.get(&call.name) else {
        // Upstream reroutes an unavailable tool through `invalid.ts` carrying
        // the AI SDK's `NoSuchToolError` message, and this is that message.
        // The roster it quotes is the *advertised* subset, through the same
        // filter the request build uses — a deferred tool never reaches this
        // arm (it resolves above and executes), so naming it here would be
        // telling the model a name the request never offered.
        let mut definitions = turn.tools.definitions();
        turn.deferral.retain_advertised(&mut definitions);
        let names: Vec<String> =
            definitions.into_iter().map(|definition| definition.name).collect();
        let available = if names.is_empty() {
            "No tools are available.".to_owned()
        } else {
            format!("Available tools: {}.", names.join(", "))
        };
        let message = invalid_call(&format!(
            "Model tried to call unavailable tool '{}'. {available}",
            call.name
        ));

        return closed(fail_call(turn, assistant, call, args, &message).await);
    };

    // Before the gate, because a `PreToolUse` hook is defined to run before the
    // call and its answer can change what the gate does: a refusal ends the
    // call here, and an "allow" skips the dialog an ask-gated call would
    // otherwise raise (**D458** — it skips the *ask*, and never overturns a
    // `deny` rule the same person wrote in the same file). Whatever context it
    // asked to add rides with the call to its result below, which is where the
    // model reads it.
    let hook = turn
        .fire_hook(crate::hook::Payload::PreToolUse {
            tool_name: call.name.clone(),
            tool_input: args.clone(),
        })
        .await;
    if let Some(reason) = &hook.blocked {
        return closed(fail_call(turn, assistant, call, args, &blocked_by_hook(reason)).await);
    }

    // The one consultation this call gets. What a refusal quotes, what the
    // dialog discloses and what an "always" writes down are all read off the
    // same call in the same moment — three separate derivations, the last of
    // them after a person has answered, are three chances to disagree about
    // which call was being decided.
    let decision = turn
        .permissions
        .lock()
        .expect("the permission rules are never poisoned")
        .gate_with_default(&call.name, &args, effective_default(turn, &call.name));

    match decision.action {
        Decision::Allow => {}
        // A rule already answered this one, so there is nothing to put in
        // front of anybody. Like a refusal, it is information: the model reads
        // why, and the turn carries on.
        Decision::Deny => {
            let message = denied(&decision.rules);

            return closed(fail_call(turn, assistant, call, args, &message).await);
        }
        // A hook already approved it, so nobody is asked. The rules are not
        // rewritten and nothing is remembered: this is one call's answer, given
        // by the user's own code, for this call alone.
        Decision::Ask if hook.allowed => {}
        Decision::Ask => {
            match wait_permission(
                turn,
                (&call.name, &call.id),
                tool.describe(&args),
                &args,
                &decision,
            )
            .await?
            {
                PermissionReply::Once => {}
                PermissionReply::Always => turn
                    .permissions
                    .lock()
                    .expect("the permission rules are never poisoned")
                    .remember(&decision),
                // A refusal is information, not a turn abort: the model reads
                // it as the call's result and decides what to do next.
                PermissionReply::Reject => {
                    return closed(fail_call(turn, assistant, call, args, REJECTED).await);
                }
            }
        }
    }

    ControlFlow::Continue(Some(Prepared { call: call.clone(), tool: Arc::clone(tool), args, hook }))
}

/// A call that ended inside [`prepare`], as that phase's own answer.
fn closed(flow: ControlFlow<Option<Outcome>>) -> ControlFlow<Option<Outcome>, Option<Prepared>> {
    match flow {
        ControlFlow::Continue(()) => ControlFlow::Continue(None),
        ControlFlow::Break(stop) => ControlFlow::Break(stop),
    }
}

/// Moves a prepared call's part to `Running`, announces it, and builds the
/// context its body runs under.
///
/// The last phase that touches the assistant message before the tool runs, and
/// the reason the batch starts its calls one at a time on this thread rather
/// than all at once: `Running` is announced when the work actually begins, so a
/// call waiting for a slot under the cap still reads as `Pending`.
async fn start(
    turn: &Turn,
    assistant: &mut Message,
    prepared: Prepared,
) -> ControlFlow<Option<Outcome>, Started> {
    let at = now();
    emit_tool_state(
        turn,
        assistant,
        &prepared.call.part_id,
        ToolState::Running {
            input: prepared.args.clone(),
            // Nothing to report yet. A tool that reports progress — the task
            // tool is the one that does — rewrites this as it goes.
            metadata: serde_json::Value::Null,
            started: at,
        },
    )
    .await?;

    // One token for this call, so everything the call raises is retired with
    // it: the tool's own body below, and — for a `task` call that spawns a
    // teammate rather than delegating — the spawn's permission dialog, which
    // has nothing else that would ever end its wait.
    let cancel = turn.cancel.child_token();

    let ctx = ToolCtx {
        cwd: turn.cwd.clone(),
        cancel: cancel.clone(),
        call_id: prepared.call.id.clone(),
        files: Arc::clone(&turn.files),
        credentials: turn.credentials.clone(),
        // Built per call because a subagent reports its progress on *this*
        // part, and the part is what a frontend renders the child's one
        // inline row from. With several calls batched, that is also what keeps
        // one child's progress off another child's row.
        spawn: turn.spawn.as_ref().map(|host| {
            Arc::new(crate::subagent::Spawn {
                host: Arc::clone(host),
                events: Arc::clone(&turn.events),
                session_id: turn.session_id.clone(),
                cancel: cancel.child_token(),
                // Shared with this turn: the parent is inside the call for as
                // long as the child runs, so the registry is the child's to ask
                // through and a reply addressed to the parent reaches it. Keyed
                // by request id, so a sibling child asking at the same moment
                // is a second entry rather than an eviction (**D462**).
                pending: Arc::clone(&turn.pending),
                message_id: assistant.id.clone(),
                part_id: prepared.call.part_id.clone(),
            }) as Arc<dyn crate::tool::task::Subagents>
        }),
        // The turn's own, so a `send_message` call is stamped with the name
        // the engine running it sends as. A subagent's turn carries none, and
        // is offered no `send_message` to want one.
        postbox: turn.postbox.clone(),
        // The turn's own, so a claim and a comment are recorded under the name
        // the engine running them acts as. A subagent's turn carries none.
        tasks: turn.tasks.clone(),
        // Built per call for the same reason, and out of the same three
        // pieces the permission wait uses: a dialog names the call it came
        // from, and a reply has to reach the turn that is blocked in it.
        // Present on every turn — including a subagent's, whose questions
        // cross to the parent exactly as its permission dialogs do. What
        // keeps a headless run from being asked is a standing rule
        // refusing `question`, not the absence of this.
        ask: Some(Arc::new(Ask {
            events: Arc::clone(&turn.events),
            session_id: turn.session_id.clone(),
            pending: Arc::clone(&turn.pending),
            cancel: turn.cancel.clone(),
            source: QuestionSource {
                message_id: assistant.id.clone(),
                call_id: prepared.call.id.clone(),
            },
            hooks: turn.hooks.clone(),
        }) as Arc<dyn question::Asker>),
        // Present exactly where the switch cell was threaded: a parent turn
        // of an engine whose registry holds an agent a plan door leads to. A
        // child turn carries no cell, so a subagent's call reads the
        // no-such-agent refusal even before its rules refuse it.
        switch: turn.pending_switch.as_ref().map(|cell| {
            Arc::new(RecordSwitch { pending: Arc::clone(cell) })
                as Arc<dyn crate::tool::plan::Switcher>
        }),
        // Shared with every call in this session, root or subagent alike
        // (`Turn::child` carries it forward too): a background job
        // outlives the turn that started it, so which turn started it is
        // not a reason to track it differently.
        jobs: turn.jobs.clone(),
    };

    ControlFlow::Continue(Started { prepared, at, ctx, cancel: turn.cancel.clone() })
}

/// Runs one started call's tool and reports what it produced.
///
/// **Holds nothing of the turn**, which is the whole point: everything it
/// needs was cloned into [`Started`], so a batch can put several of these on
/// tasks of their own while the turn's thread keeps sole ownership of the
/// assistant message.
async fn body(started: Started) -> Finished {
    let Started { prepared, at, ctx, cancel } = started;

    // The tool gets a child of the turn's token so a cancel reaches it, and
    // the race below is what stops waiting for the tool's *result*. What it
    // must not do is drop the tool's future along with the wait: the shell
    // tool `killpg`s its command's process group from inside that future, so
    // a dropped one leaves the group alive — see [`TOOL_CANCEL_GRACE`]. The
    // cancelled future is therefore polled on until it winds itself up, or
    // until the grace says it never will.
    // A cancel that arrived before the tool was ever polled must not start it.
    // The grace below is for a tool that is already *running*, and a future's
    // first poll is precisely where its body begins — so entering the grace
    // holding an unpolled future would start the work the cancel refused, and
    // then discard its result. `write` and `read` never look at their token,
    // so one first polled there would run to completion: the file changed, the
    // transcript saying the call was cancelled. Checking here rather than
    // trusting the race below is what keeps those two facts the same fact.
    let result = if cancel.is_cancelled() {
        Err(ToolError::Cancelled)
    } else {
        let running = prepared.tool.run(prepared.args.clone(), &ctx);
        tokio::pin!(running);
        let finished = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = &mut running => Some(result),
        };
        match finished {
            Some(result) => result,
            None => {
                // The token the tool watches is already cancelled, so this
                // waits on cleanup rather than on the work. Reached only with
                // a future that has been polled at least once, which is what
                // makes "cleanup" the right word for what is being waited on.
                if tokio::time::timeout(TOOL_CANCEL_GRACE, running).await.is_err() {
                    tracing::warn!(
                        tool = prepared.call.name.as_str(),
                        grace = ?TOOL_CANCEL_GRACE,
                        "the tool did not finish cancelling in time; abandoning it, \
                         which may leave what it started running"
                    );
                }

                // Whatever the tool managed to return inside the grace, the
                // turn ended because it was cancelled and says exactly what it
                // said before: the cancel is the outcome, and the grace bought
                // the tool its cleanup, not a second chance at a result.
                Err(ToolError::Cancelled)
            }
        }
    };

    Finished { prepared, at, result }
}

/// Applies one finished call to the assistant message: the language server's
/// opinion, the `PostToolUse` hook's, and the terminal state the model reads.
///
/// Back on the turn's own thread, which is what makes the `&mut Message` here
/// safe however many bodies were in flight. A batch calls this in **completion**
/// order; the part it rewrites is the one its own call opened, so the message
/// itself stays in call order.
async fn finish(
    turn: &Turn,
    assistant: &mut Message,
    finished: Finished,
) -> ControlFlow<Option<Outcome>> {
    let Finished { prepared, at: started, result } = finished;
    let Prepared { call, args, hook, .. } = prepared;

    // A deferred tool that *executed* — resolved, permission-passed, body ran
    // — activates whatever came back (**D492**). Before the outcome match so
    // all three arms activate alike: a failed call (MCP `isError` maps to
    // `Err(ToolError::Failed)`) is exactly the moment the model most needs
    // the schema advertised, success-only activation would leave it retrying
    // blind, and a cancelled call activating is harmless — the set is
    // grow-only, and advertisement is not authority.
    if call.name.starts_with(ganja_permission::permission::MCP_PREFIX)
        && turn.deferral.activate(&call.name)
    {
        tracing::debug!(tool = call.name.as_str(), by = "call", "activated a deferred tool");
    }
    // Durability at the activation event, not the turn tail: the growth
    // check runs at *every* call's finish — the parent's `task` call
    // included, which is the fan-in flush for a child's activations, however
    // deep the child ran — and compares the shared set against the root
    // row's last-written value, so a child's no-op persist can never consume
    // the growth signal.
    turn.flush_activated();

    match result {
        Ok(mut output) => {
            // The single seam where a language server's opinion reaches the
            // model. It is here rather than inside `edit`, `write` and `read`
            // because the observable output is identical either way, and one
            // place that knows which tools care beats three tools each
            // remembering to ask. Everything inside swallows its own failures,
            // so a language server can cost this call some advice and can
            // never cost it its result.
            if let Some(lsp) = &turn.lsp {
                output.output.push_str(&lsp.annotate(&call.name, &args, &turn.cwd).await);
            }

            // The judge's seam (**D567**): after the language server — which
            // appends nothing to the three kinds of result it screens, so
            // `hint_len` still counts from the end of the tool's own text —
            // and before the `PostToolUse` hook, which then sees the sentence
            // and `metadata.screen` and whose own context lands after both.
            // Everything inside swallows its own failures, as `annotate` above
            // does; a cancelled turn annotates nothing.
            if let Some(judge) = &turn.judge {
                judge.annotate(&call.name, &mut output, &turn.cancel).await;
            }

            // After the annotation, so a `PostToolUse` hook is shown what the
            // model will actually read rather than a draft of it, and so its
            // own context lands last. Observational: nothing it says can turn a
            // call that succeeded into one that failed — an exit 2 here is
            // reported like any other failure (`HookEvent::blocking`).
            let after = turn
                .fire_hook(crate::hook::Payload::PostToolUse {
                    tool_name: call.name.clone(),
                    tool_input: args.clone(),
                    tool_response: serde_json::json!({
                        "output": output.output,
                        "title": output.title,
                        "metadata": output.metadata,
                    }),
                })
                .await;
            // Both halves of one call's hook conversation reach the model at
            // the one place it reads a call's result: what the `PreToolUse`
            // hook asked to add, then what the `PostToolUse` one did.
            for context in hook.context.iter().chain(&after.context) {
                output.output.push_str("\n\n");
                output.output.push_str(context);
            }

            emit_tool_state(
                turn,
                assistant,
                &call.part_id,
                ToolState::Completed {
                    input: args,
                    output: output.output,
                    title: output.title,
                    metadata: output.metadata,
                    started,
                    completed: now(),
                },
            )
            .await?;

            ControlFlow::Continue(())
        }
        // A cancelled call ends the turn. The part update travels the
        // terminal path — a plain send, like the finish event — because
        // racing it against the cancel that caused it would drop it.
        Err(error @ ToolError::Cancelled) => {
            if let Some(part) = set_tool_state(
                assistant,
                &call.part_id,
                ToolState::Error {
                    input: args,
                    error: error.to_string(),
                    started,
                    completed: now(),
                },
            ) {
                turn.persist_part(assistant, &part);
                let _ = turn
                    .events
                    .send(Event::PartUpdated {
                        session_id: turn.session_id.clone(),
                        message_id: assistant.id.clone(),
                        part,
                    })
                    .await;
            }

            ControlFlow::Break(Some(Outcome::cancelled()))
        }
        // The message is what the model sees next, so it is the error's own
        // words — `ToolError` promises they say what went wrong in terms the
        // model can act on.
        Err(error) => {
            emit_tool_state(
                turn,
                assistant,
                &call.part_id,
                ToolState::Error {
                    input: args,
                    error: error.to_string(),
                    started,
                    completed: now(),
                },
            )
            .await?;

            ControlFlow::Continue(())
        }
    }
}

/// Asks the user about one call and waits for the answer.
///
/// Every `PermissionRequested` that reaches the subscriber is answered by
/// exactly one `PermissionReplied` — the user's, or the refusal a cancel is —
/// so a frontend can retire its dialog unconditionally.
async fn wait_permission(
    turn: &Turn,
    (tool, call_id): (&str, &str),
    title: String,
    args: &serde_json::Value,
    decision: &CallDecision,
) -> ControlFlow<Option<Outcome>, PermissionReply> {
    // Fire-and-forget, unlike every other seam in this file: a `Notification`
    // hook exists to tell somebody their attention is wanted — a desktop
    // notification, a terminal bell — and awaiting one would make the dialog
    // itself wait for a program whose whole job is to run beside it. Each hook
    // still has its own budget, and the detached task holds nothing the turn
    // needs.
    notify_hook(turn, format!("ganja needs your permission to use {tool}"));

    let (sender, receiver) = oneshot::channel();
    let id = PermissionId::ascending();
    turn.pending
        .lock()
        .expect("the pending replies are never poisoned")
        .open_permission(id.clone(), sender);

    // The directories outside the project this call would work in, disclosed
    // with the request so the dialog can say what it is really asking about.
    // They arrive from the decision that judged the call rather than being
    // read off the rules again here: what the person is shown has to be what
    // the judgement was made on, and what an "always" would then remember.
    let directories = decision
        .directories
        .iter()
        .map(|directory| directory.to_string_lossy().into_owned())
        .collect();

    if let ControlFlow::Break(stop) = deliver(
        turn,
        Event::PermissionRequested {
            session_id: turn.session_id.clone(),
            id: id.clone(),
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            title,
            args: args.clone(),
            directories,
            // What "always" would store, from the same decision, so the
            // dialog shows exactly what the answer leaves behind; empty when
            // it would store nothing.
            learned: decision
                .learned()
                .iter()
                .map(|rule| crate::protocol::LearnedPermission {
                    permission: rule.permission.clone(),
                    pattern: rule.pattern.clone(),
                })
                .collect(),
            asker: decision.asker.as_ref().map(|path| path.to_string_lossy().into_owned()),
        },
    )
    .await
    {
        // The request never reached the subscriber, so no reply is owed.
        retract_permission(turn, &id);
        return ControlFlow::Break(stop);
    }

    let received = tokio::select! {
        biased;
        () = turn.cancel.cancelled() => None,
        reply = receiver => reply.ok(),
    };

    let Some(reply) = received else {
        // Cancelled while waiting. The reply below travels the terminal path
        // unconditionally: it is the answer this request was promised.
        retract_permission(turn, &id);
        let _ = turn
            .events
            .send(Event::PermissionReplied {
                session_id: turn.session_id.clone(),
                id,
                reply: PermissionReply::Reject,
            })
            .await;
        return ControlFlow::Break(Some(Outcome::cancelled()));
    };

    match deliver(
        turn,
        Event::PermissionReplied { session_id: turn.session_id.clone(), id: id.clone(), reply },
    )
    .await
    {
        ControlFlow::Continue(()) => ControlFlow::Continue(reply),
        ControlFlow::Break(stop) => {
            // The user's answer lost its race against a cancel and was never
            // queued; what the request gets instead is the refusal the cancel
            // means, and the call does not run either way.
            if stop.is_some() {
                let _ = turn
                    .events
                    .send(Event::PermissionReplied {
                        session_id: turn.session_id.clone(),
                        id,
                        reply: PermissionReply::Reject,
                    })
                    .await;
            }

            ControlFlow::Break(stop)
        }
    }
}

/// One question as the wire carries it, from one as the model asked it.
///
/// One half of the round-trip pin that holds `ganja-tool`'s copy of this shape
/// against `ganja-protocol`'s — `ganja-core` is the only crate that sees both,
/// because a tool may not name a wire type. See [`question_prompt`] for the
/// other half, and `tests/question_shape.rs` for the test that compares their
/// serde representations.
///
/// Both destructure **exhaustively, and never with `..`**: a field added to
/// either copy fails to compile here until somebody decides what it means on
/// the other side.
#[must_use]
pub fn question_info(prompt: &question::Prompt) -> QuestionInfo {
    let question::Prompt { question, header, options, multiple } = prompt;

    QuestionInfo {
        question: question.clone(),
        header: header.clone(),
        options: options.iter().map(question_option).collect(),
        multiple: *multiple,
        // Upstream's `Prompt` carries no `custom`: it is the asking service's
        // field rather than the model's, and its absence reads as the
        // documented default — a custom answer is allowed.
        custom: None,
    }
}

/// One question as the model asks it, from one as the wire carries it.
///
/// The other half of the pin described on [`question_info`].
#[must_use]
pub fn question_prompt(info: &QuestionInfo) -> question::Prompt {
    let QuestionInfo {
        question,
        header,
        options,
        multiple,
        // Dropped on the way back, which is upstream's own asymmetry: the
        // model's shape has no such field. Bound rather than skipped with
        // `..` so a *new* protocol field cannot be quietly lost here — it
        // would fail to compile until somebody decides what it means to the
        // model.
        custom: _,
    } = info;

    question::Prompt {
        question: question.clone(),
        header: header.clone(),
        options: options.iter().map(question_choice).collect(),
        multiple: *multiple,
    }
}

/// One choice as the wire carries it. See [`question_info`].
#[must_use]
pub fn question_option(choice: &question::Choice) -> QuestionOption {
    let question::Choice { label, description } = choice;

    QuestionOption { label: label.clone(), description: description.clone() }
}

/// One choice as the model offers it. See [`question_info`].
#[must_use]
pub fn question_choice(option: &QuestionOption) -> question::Choice {
    let QuestionOption { label, description } = option;

    question::Choice { label: label.clone(), description: description.clone() }
}

/// What one `question` call asks the person through.
///
/// Built per call for the same reason [`crate::subagent::Spawn`] is: what a
/// dialog has to name is *this* call's part, and a value that outlived the
/// call would name the wrong one. Everything it holds belongs to the turn —
/// the fanout the request is published on, the session it is addressed as, the
/// slot a reply lands in, and the cancel that ends the wait.
pub(crate) struct Ask {
    /// The turn's fanout. A child turn's is its private channel, and the
    /// crossing watcher re-addresses what it finds there, exactly as it does
    /// for a permission dialog.
    pub(crate) events: Arc<Fanout>,
    /// The session the request is addressed as.
    pub(crate) session_id: SessionId,
    /// Where the reply lands, shared with the turn handle the engine routes
    /// commands into. A subagent shares the **parent's**, because the parent
    /// is blocked inside the call the child is running — and several of those
    /// calls can be in flight at once, which is why the registry is keyed.
    pub(crate) pending: Arc<std::sync::Mutex<PendingReplies>>,
    /// Ends the wait, and the turn with it.
    pub(crate) cancel: CancellationToken,
    /// Where in the transcript the question was asked from.
    pub(crate) source: QuestionSource,
    /// The session's hooks, for the `Notification` one this seam fires. Carried
    /// rather than reached through the turn for the reason everything else here
    /// is: this holds the turn's pieces without holding the turn.
    pub(crate) hooks: Option<Arc<crate::hook::Hooks>>,
}

impl std::fmt::Debug for Ask {
    /// Hand-written because the reply slot is a channel end with no [`Debug`]
    /// of its own, and because what is worth reading here is where the call
    /// sits rather than the machinery behind it.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Ask")
            .field("session_id", &self.session_id)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl question::Asker for Ask {
    /// Publishes the request and waits, under the same discipline the
    /// permission wait keeps and for the same reason: **every
    /// `QuestionAsked` that reaches a subscriber is followed by exactly one
    /// terminal event**, so a frontend can retire its dialog unconditionally.
    ///
    /// The three races and their one terminal each:
    ///
    /// | the winner | what the subscriber sees | what the call reads |
    /// |---|---|---|
    /// | a reply | `QuestionReplied` | the answers |
    /// | a dismissal | `QuestionRejected` | upstream's dismissal sentence |
    /// | a cancel | `QuestionRejected` | a cancelled call, which ends the turn |
    ///
    /// A cancel wins even against an answer already in the channel: the
    /// permission wait resolves that race the same way, and for the same
    /// reason — the person stopped the turn, so the work the answer would
    /// have unblocked must not happen.
    async fn ask(
        &self,
        questions: Vec<question::Prompt>,
    ) -> Result<Vec<question::Answer>, question::Unanswered> {
        // The session's other "somebody is wanted" moment, notified the same
        // detached way the permission dialog is and for the same reason.
        if let Some(hooks) = self.hooks.clone() {
            let session = self.session_id.as_str().to_owned();
            tokio::spawn(async move {
                let outcome = hooks
                    .fire(
                        &session,
                        &crate::hook::Payload::Notification {
                            message: "ganja is waiting for an answer to a question".to_owned(),
                        },
                    )
                    .await;
                outcome.report(crate::hook::HookEvent::Notification);
            });
        }

        let (sender, receiver) = oneshot::channel();
        let id = QuestionId::ascending();
        self.pending
            .lock()
            .expect("the pending replies are never poisoned")
            .open_question(id.clone(), sender);

        let asked = Event::QuestionAsked {
            session_id: self.session_id.clone(),
            id: id.clone(),
            questions: questions.iter().map(question_info).collect(),
            source: Some(self.source.clone()),
        };
        if self.publish(asked).await.is_break() {
            // The request never reached the subscriber, so no reply is owed
            // and no terminal event is either.
            self.retract(&id);
            return Err(question::Unanswered::Cancelled);
        }

        let received = tokio::select! {
            biased;
            () = self.cancel.cancelled() => None,
            answered = receiver => answered.ok(),
        };

        let Some(answered) = received else {
            // Cancelled while waiting. The rejection below travels the
            // terminal path unconditionally: it is the answer this request was
            // promised.
            self.retract(&id);
            self.terminate(&id).await;
            return Err(question::Unanswered::Cancelled);
        };

        let (event, answer) = match answered {
            Answered::Replied(answers) => (
                Event::QuestionReplied {
                    session_id: self.session_id.clone(),
                    id: id.clone(),
                    answers: answers.clone(),
                },
                Ok(answers),
            ),
            Answered::Rejected => (
                Event::QuestionRejected { session_id: self.session_id.clone(), id: id.clone() },
                Err(question::Unanswered::Dismissed),
            ),
        };

        if self.publish(event).await.is_break() {
            // The answer lost its race against a cancel and was never queued;
            // what the request gets instead is the dismissal the cancel means,
            // and the call does not complete either way.
            self.terminate(&id).await;
            return Err(question::Unanswered::Cancelled);
        }

        answer
    }
}

impl Ask {
    /// Queues `event`, or reports that the turn is over — the question seam's
    /// [`deliver`], which cannot use that one because it holds the turn's
    /// pieces rather than the turn.
    async fn publish(&self, event: Event) -> ControlFlow<()> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => ControlFlow::Break(()),
            queued = self.events.send(event) => match queued {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            },
        }
    }

    /// Forgets this question, by its own id — [`retract_permission`]'s twin for
    /// the seam that carries the registry without carrying the turn.
    fn retract(&self, id: &QuestionId) {
        self.pending.lock().expect("the pending replies are never poisoned").close_question(id);
    }

    /// Sends the terminal event a published request is owed, on the plain path
    /// that is never raced against the cancel that caused it.
    async fn terminate(&self, id: &QuestionId) {
        let _ = self
            .events
            .send(Event::QuestionRejected { session_id: self.session_id.clone(), id: id.clone() })
            .await;
    }
}

/// Starts this session's `Notification` hooks and does not wait for them.
///
/// Detached on purpose; see the call sites. Nothing is reported back — a
/// notifier that failed is in the log by the time anybody looks, and there is
/// no dialog it could have changed.
fn notify_hook(turn: &Turn, message: String) {
    let Some(hooks) = turn.hooks.clone() else {
        return;
    };
    let session = turn.session_id.as_str().to_owned();
    tokio::spawn(async move {
        let outcome = hooks.fire(&session, &crate::hook::Payload::Notification { message }).await;
        outcome.report(crate::hook::HookEvent::Notification);
    });
}

/// Forgets one permission request that will never be answered.
///
/// **By its id, never "whatever is open".** When the registry was a single cell
/// the two were the same sentence, because the turn was blocked inside the one
/// request being retracted. A step whose batched `task` calls each run a child
/// that can ask makes them different sentences, and clearing the registry here
/// would abandon a sibling's dialog — the deadlock the pre-mortem named.
fn retract_permission(turn: &Turn, id: &PermissionId) {
    turn.pending.lock().expect("the pending replies are never poisoned").close_permission(id);
}

/// Moves the call's part to [`ToolState::Error`] carrying `error`, which is
/// what the model reads as the call's result on the next request.
async fn fail_call(
    turn: &Turn,
    assistant: &mut Message,
    call: &BufferedCall,
    input: serde_json::Value,
    error: &str,
) -> ControlFlow<Option<Outcome>> {
    let stamp = now();
    emit_tool_state(
        turn,
        assistant,
        &call.part_id,
        ToolState::Error { input, error: error.to_owned(), started: stamp, completed: stamp },
    )
    .await
}

/// Closes every remaining buffered call with an [`ToolState::Error`] saying
/// why it never ran.
///
/// A turn on its way out must not leave a part `Pending` or `Running`: the
/// next request has to answer every call the model opened, and a frontend has
/// to be able to stop its spinners. The updates travel the terminal path —
/// plain sends — because this only runs when the turn is already over, and
/// racing them against the cancel that caused them would drop them.
async fn fail_buffered(
    turn: &Turn,
    assistant: &mut Message,
    calls: &mut Vec<BufferedCall>,
    error: &str,
) {
    for call in std::mem::take(calls) {
        close_unresolved(turn, assistant, &call, error).await;
    }
}

/// Closes one call that will never run, unless it already has a terminal
/// state, in which case there is nothing to close and nothing is sent.
async fn close_unresolved(turn: &Turn, assistant: &mut Message, call: &BufferedCall, error: &str) {
    let input = parse_args(&call.json).unwrap_or_else(|_| serde_json::json!({}));
    let stamp = now();
    if let Some(part) = set_tool_state(
        assistant,
        &call.part_id,
        ToolState::Error { input, error: error.to_owned(), started: stamp, completed: stamp },
    ) {
        turn.persist_part(assistant, &part);
        let _ = turn
            .events
            .send(Event::PartUpdated {
                session_id: turn.session_id.clone(),
                message_id: assistant.id.clone(),
                part,
            })
            .await;
    }
}

/// The calls of `assistant` a wire began and has not named (**D559**): tool
/// parts still `Pending` with no input and named [`COMPOSING`], as the calls
/// a step buffers.
///
/// Read off the message rather than kept beside it, because the message is
/// what every step of a turn shares: a row one step withheld is found by the
/// next without a second copy of the fact that could disagree with the part.
fn composing(assistant: &Message) -> Vec<BufferedCall> {
    assistant
        .parts
        .iter()
        .filter_map(|part| match &part.body {
            PartBody::Tool { call_id, tool, state: ToolState::Pending { input: None }, .. }
                if tool == COMPOSING =>
            {
                Some(BufferedCall {
                    id: call_id.clone(),
                    name: tool.clone(),
                    json: String::new(),
                    part_id: part.id.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

/// Closes every placeholder row a turn is ending with (**D559**), unrun.
///
/// The steps close theirs where they can — an interruption through
/// [`fail_buffered`], a stream that ended with nothing to run through
/// [`UNSENT`] — but a row withheld across a pause is not one of any step's
/// calls while the engine runs the call that paused it, so a cancel there, or
/// a steer boundary that stops the turn, would otherwise leave it `Pending`
/// for the next turn to inherit. This runs once, where every turn ends, and
/// is what makes "a new turn never holds one" a rule rather than a hope. The
/// sentence follows how the turn ended.
async fn close_composing(turn: &Turn, assistant: &mut Message, outcome: Option<&Outcome>) {
    let left = composing(assistant);
    if left.is_empty() {
        return;
    }

    let error = match outcome.map(|outcome| &outcome.reason) {
        Some(FinishReason::Failed) => STRANDED.to_owned(),
        // Defence, not a path any turn takes today: `drive` completes only
        // from a step that ran nothing, and `stream_step` has already closed
        // every placeholder with `UNSENT` on that path. Kept so a completed
        // turn that ever did reach here would close its row with the one
        // sentence true of it, rather than as a cancel nobody made.
        Some(FinishReason::Completed) => UNSENT.to_owned(),
        Some(FinishReason::Cancelled) | None => ToolError::Cancelled.to_string(),
    };
    for call in &left {
        close_unresolved(turn, assistant, call, &error).await;
    }
}

/// Renames the tool part `part_id` to `tool`, returning the part as it now
/// stands for the event that reports it, or [`None`] when there is no such
/// part.
///
/// Only the name moves. A part renamed after it closed would claim a closed
/// call ran as something it did not, so a terminal part is left as it is —
/// [`set_tool_state`]'s rule, for the same reason.
fn rename_tool(assistant: &mut Message, part_id: &PartId, tool: String) -> Option<Part> {
    let part = assistant.parts.iter_mut().find(|part| part.id == *part_id)?;
    let PartBody::Tool { tool: current, state, .. } = &mut part.body else {
        return None;
    };
    if matches!(state, ToolState::Completed { .. } | ToolState::Error { .. }) {
        return None;
    }
    *current = tool;

    Some(part.clone())
}

/// Replaces the state of the tool part `part_id`, returning the part as it
/// now stands for the event that reports it, or [`None`] when there is
/// nothing to report.
fn set_tool_state(assistant: &mut Message, part_id: &PartId, state: ToolState) -> Option<Part> {
    let part = assistant.parts.iter_mut().find(|part| part.id == *part_id)?;
    if let PartBody::Tool { state: current, .. } = &mut part.body {
        // Terminal states stick: a call the turn already closed is not
        // reopened by a late race.
        if matches!(current, ToolState::Completed { .. } | ToolState::Error { .. }) {
            return None;
        }
        *current = state;
    }

    Some(part.clone())
}

/// Parses a call's accumulated argument JSON.
///
/// An empty buffer parses as `{}`: a call to a tool with no parameters
/// streams no fragments at all, and upstream opens every call with `input:
/// {}` for the same reason. A non-object parses into `{"value": …}`, which is
/// upstream's wrapping. Anything unparseable is an error the model is told
/// about.
fn parse_args(json: &str) -> Result<serde_json::Value, String> {
    if json.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }

    match serde_json::from_str::<serde_json::Value>(json) {
        Ok(value @ serde_json::Value::Object(_)) => Ok(value),
        Ok(other) => Ok(serde_json::json!({ "value": other })),
        Err(error) => Err(error.to_string()),
    }
}

/// The whole prompt a request carried into the window: the fresh tokens plus
/// what the cache read back and wrote.
///
/// Every wire here reports `input_tokens` net of caching, and a cached token
/// still occupies the window it was read back into. Counting only the fresh
/// tail left the context measure near zero on any provider whose cache works
/// — the meter pinned at 0%, and auto-compaction's trigger unable to ever
/// fire (2026-08-15).
fn context_carried(usage: &Usage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens)
}

/// Sums what two requests spent.
fn add_usage(a: Usage, b: Usage) -> Usage {
    Usage {
        input_tokens: a.input_tokens.saturating_add(b.input_tokens),
        output_tokens: a.output_tokens.saturating_add(b.output_tokens),
        reasoning_tokens: a.reasoning_tokens.saturating_add(b.reasoning_tokens),
        cache_read_tokens: a.cache_read_tokens.saturating_add(b.cache_read_tokens),
        cache_write_tokens: a.cache_write_tokens.saturating_add(b.cache_write_tokens),
    }
}

/// Sleeps until the debounced text write is due. Only ever polled when the
/// step loop's guard saw a deadline; the pending fallback is for the guard's
/// disabled branch, whose future is built but never awaited.
async fn flush_after(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Records a call's state and delivers the part update — the shape every arm
/// that announces one shares: the `Running` a started call opens with, and
/// the `Completed` and `Error` it ends on. The cancelled arm stays written out
/// at its match site: its update travels the terminal path as a plain send,
/// because racing it against the cancel that caused it would drop it.
async fn emit_tool_state(
    turn: &Turn,
    assistant: &mut Message,
    part_id: &PartId,
    state: ToolState,
) -> ControlFlow<Option<Outcome>> {
    if let Some(part) = set_tool_state(assistant, part_id, state) {
        turn.persist_part(assistant, &part);
        deliver(
            turn,
            Event::PartUpdated {
                session_id: turn.session_id.clone(),
                message_id: assistant.id.clone(),
                part,
            },
        )
        .await?;
    }

    ControlFlow::Continue(())
}

/// Queues `event` for every subscriber, or breaks with the turn's report.
///
/// Waiting on a full lossless queue must not outlive a cancel, hence the
/// race. A cancel that lands mid-delivery abandons it wherever it stood, so
/// subscribers of a *cancelled* turn may differ by the one event that was in
/// flight — and by nothing else, because the terminal events that follow
/// travel plain sends that are never raced. A completed turn is delivered
/// whole to everyone.
async fn deliver(turn: &Turn, event: Event) -> ControlFlow<Option<Outcome>> {
    tokio::select! {
        biased;
        () = turn.cancel.cancelled() => ControlFlow::Break(Some(Outcome::cancelled())),
        queued = turn.events.send(event) => match queued {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(None),
        },
    }
}

/// Writes `part` through and tells subscribers it changed, breaking as
/// [`deliver`] does.
async fn update_part(turn: &Turn, assistant: &Message, part: Part) -> ControlFlow<Option<Outcome>> {
    turn.persist_part(assistant, &part);
    deliver(
        turn,
        Event::PartUpdated {
            session_id: turn.session_id.clone(),
            message_id: assistant.id.clone(),
            part,
        },
    )
    .await
}

/// Says, at debug, which `service_tier` a Responses request carries and which
/// rung of the ladder decided it (**D563**) — the requested half of what
/// `/usage` shows, beside the wire's own line about what was served.
fn log_tier(turn: &Turn, responses: &crate::provider::responses::options::RequestOptions) {
    if let (Some(tier), Some(source)) = (responses.service_tier.as_deref(), turn.tier_source) {
        tracing::debug!(
            model = turn.model.as_str(),
            requested = tier,
            source = source.label(),
            "service_tier on the request"
        );
    }
}

/// Writes a provider-run tool's binary answer to a file named for `part` and
/// answers with what the row records in its place: the path, or why there is
/// no file (**D563**).
///
/// A failure is recorded rather than raised: the tool already ran on the
/// vendor's side, and a row that says the image could not be kept is honest
/// about that, where a failed turn would throw away the reply that followed.
/// The bytes go either way — they never reach the transcript.
///
/// The decode and the write run on the blocking pool: an image is megabytes
/// of base64 and a synchronous file write, and doing either on the task that
/// drains the provider's stream would stall that stream — and every other task
/// sharing its worker thread — for as long as they take.
async fn server_tool_blob(part: &crate::protocol::PartId, blob: crate::provider::Blob) -> String {
    let name = part.as_str().to_owned();
    let joined = tokio::task::spawn_blocking(move || write_server_tool_blob(&name, &blob)).await;
    let written = match joined {
        Ok(written) => written,
        Err(error) => Err(std::io::Error::other(error)),
    };

    match written {
        Ok(path) => path.display().to_string(),
        Err(error) => format!("server-tool-output: {error}"),
    }
}

/// [`server_tool_blob`]'s blocking half.
fn write_server_tool_blob(part: &str, blob: &crate::provider::Blob) -> std::io::Result<PathBuf> {
    use base64::Engine as _;

    // The extension is the media type's subtype when it is a plain word, which
    // every image type the vendor names is; anything else is kept as bytes
    // under a name that promises nothing about them.
    let extension = blob
        .mime
        .split_once('/')
        .map(|(_, subtype)| subtype)
        .filter(|subtype| !subtype.is_empty() && subtype.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or("bin");

    base64::engine::general_purpose::STANDARD
        .decode(&blob.base64)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        .and_then(|bytes| {
            crate::tool::truncate::write_server_tool_output(&format!("{part}.{extension}"), &bytes)
        })
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
