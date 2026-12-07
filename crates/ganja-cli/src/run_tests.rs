use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use clap::Parser as _;
use ganja_client::{ClientError, Prompt, Resumed};
use ganja_protocol::{
    Event, FinishReason, Message, MessageId, Part, PartBody, PartId, Role, SessionId, ToolState,
    Usage,
};
use serde_json::Value;

use super::{
    Attached, AttachedSource, Format, Kind, OutageSignal, Reporter, TYPES, drive_remote_turn,
    resolve_input,
};

struct AttachInput {
    address: &'static str,
    registered: Result<bool, ClientError>,
    events: VecDeque<Resumed>,
    prompts: Rc<Cell<usize>>,
    lose_prompt_ack: bool,
    outage: Option<OutageSignal>,
    pauses: Vec<Duration>,
    disconnected_for: Option<Duration>,
    /// Remaining replay events when the established connection is lost.
    recover_at: Option<usize>,
    reply_attempts: Option<Rc<Cell<usize>>>,
    reply_disconnected: bool,
    read_control: Option<(
        tokio::sync::oneshot::Sender<OutageSignal>,
        tokio::sync::oneshot::Receiver<Option<ganja_client::ConnectionPermit>>,
    )>,
}

impl Default for AttachInput {
    fn default() -> Self {
        Self {
            address: "http://127.0.0.1:4096",
            registered: Ok(true),
            events: VecDeque::new(),
            prompts: Rc::default(),
            lose_prompt_ack: false,
            outage: None,
            pauses: Vec::new(),
            disconnected_for: None,
            recover_at: None,
            reply_attempts: None,
            reply_disconnected: false,
            read_control: None,
        }
    }
}

impl AttachedSource for AttachInput {
    async fn connect(&mut self, signal: OutageSignal, _: Duration) -> Result<bool, ClientError> {
        self.outage = Some(signal);
        std::mem::replace(&mut self.registered, Ok(false))
    }

    async fn prompt(&self, _: &Prompt) -> Result<(), ClientError> {
        self.prompts.set(self.prompts.get() + 1);
        if self.lose_prompt_ack {
            return Err(ClientError::Disconnected { address: "http://127.0.0.1:4096".into() });
        }
        Ok(())
    }

    async fn next(&mut self) -> Option<Result<Resumed, ClientError>> {
        if let Some((control, release)) = self.read_control.take() {
            control
                .send(self.outage.as_ref().expect("registered").clone())
                .expect("test controller");
            if let Some(_permit) = release.await.expect("test released the read") {
                std::future::pending::<()>().await;
            }
        }
        if let Some(age) = self.disconnected_for.take() {
            self.outage
                .as_ref()
                .expect("registered")
                .send_replace(Some(tokio::time::Instant::now() - age));
        }
        if self.recover_at == Some(self.events.len()) {
            self.recover_at = None;
            let outage = self.outage.as_ref().expect("registered");
            outage.send_replace(Some(tokio::time::Instant::now()));
            tokio::time::sleep(Duration::from_millis(1)).await;
            outage.send_replace(None);
        }
        for pause in self.pauses.drain(..) {
            tokio::time::sleep(pause).await;
        }
        self.events.pop_front().map(Ok)
    }

    async fn reply(
        &self,
        _: &ganja_protocol::PermissionId,
        _: ganja_protocol::PermissionReply,
    ) -> Result<(), ClientError> {
        let replies = self.reply_attempts.as_ref().expect("unexpected permission request");
        replies.set(replies.get() + 1);
        if self.reply_disconnected {
            return Err(ClientError::Disconnected { address: "http://127.0.0.1:4096".into() });
        }
        std::future::pending().await
    }
}

async fn attach(
    input: AttachInput,
    format: Format,
) -> (anyhow::Result<Option<String>>, String, String) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let run = Attached {
        address: input.address.into(),
        message: "hello".into(),
        resume_latest: false,
        session: Some(SESSION.into()),
        agent: None,
        model: None,
        auto: false,
        format,
    };
    let reporter = Reporter::new(format, SESSION.into(), &mut out, &mut err);
    let result = drive_remote_turn(input, &run, reporter, Duration::from_secs(2)).await;
    (result, String::from_utf8(out).expect("stdout"), String::from_utf8(err).expect("stderr"))
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_ends_without_a_finish_is_a_failure() {
    let (result, stdout, _) = attach(AttachInput::default(), Format::Json).await;
    assert!(
        result.expect("driver reported the stream").is_some(),
        "an unfinished stream succeeded"
    );
    assert_eq!(objects(&stdout).iter().filter(|row| row["type"] == "error").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_first_registration_failure_sends_no_prompt() {
    for address in ["http://127.0.0.1:4096", "http://127.0.0.1:4096/"] {
        let input = AttachInput {
            address,
            registered: Err(ClientError::Disconnected { address: "http://127.0.0.1:4096".into() }),
            ..Default::default()
        };
        let prompts = input.prompts.clone();
        let (result, _, _) = attach(input, Format::Default).await;
        assert_eq!(
            format!("{:#}", result.expect_err("registration failed")),
            "the ganja server at http://127.0.0.1:4096 closed GET /event before registration",
            "address: {address}"
        );
        assert_eq!(prompts.get(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_registration_names_the_address_and_http_cause() {
    let input = AttachInput {
        registered: Err(ClientError::Refused {
            method: "GET",
            path: "/event".into(),
            status: 503,
            from_serve: true,
            body: "busy".into(),
        }),
        ..Default::default()
    };
    let prompts = input.prompts.clone();
    let (result, _, _) = attach(input, Format::Default).await;
    let error = format!("{:#}", result.expect_err("registration refused"));
    for detail in ["http://127.0.0.1:4096", "/event", "503", "busy"] {
        assert!(error.contains(detail), "missing {detail}: {error}");
    }
    assert_eq!(prompts.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_refused_connection_fails_at_once() {
    let input = AttachInput { registered: Ok(false), ..Default::default() };
    let prompts = input.prompts.clone();
    let before = tokio::time::Instant::now();
    let (result, _, _) = attach(input, Format::Default).await;
    assert_eq!(prompts.get(), 0, "registration refusal must precede the prompt");
    assert!(result.is_err() || result.unwrap().is_some());
    assert_eq!(tokio::time::Instant::now(), before);
}

#[tokio::test(start_paused = true)]
async fn a_lost_prompt_acknowledgement_is_not_resent() {
    let input = AttachInput { lose_prompt_ack: true, ..Default::default() };
    let prompts = input.prompts.clone();
    let (result, stdout, _) = attach(input, Format::Json).await;
    let error = result.expect("driver reported the prompt").expect("prompt failed");
    assert_eq!(objects(&stdout)[0]["error"], error);
    assert_eq!(prompts.get(), 1, "a lost acknowledgement leaves the prompt outcome unknown");
}

#[tokio::test(start_paused = true)]
async fn a_cleared_outage_does_not_expire_when_polled_late() {
    let budget = Duration::from_secs(2);
    let (signal, mut rx) = tokio::sync::watch::channel(Some(tokio::time::Instant::now()));
    let waiter = super::outage_expired(&mut rx, budget);
    tokio::pin!(waiter);
    assert!(futures::poll!(waiter.as_mut()).is_pending());
    tokio::time::advance(budget / 2).await;
    signal.send_replace(None);
    tokio::time::advance(budget).await;
    assert!(futures::poll!(waiter.as_mut()).is_pending(), "a cleared outage expired");
}

#[tokio::test(start_paused = true)]
async fn a_recovered_stream_can_finish_after_its_old_deadline() {
    let (give, take) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let input = AttachInput {
        events: [finished(SESSION, None)].into(),
        read_control: Some((give, wait)),
        ..Default::default()
    };
    let turn = attach(input, Format::Json);
    tokio::pin!(turn);
    assert!(futures::poll!(turn.as_mut()).is_pending());
    let signal = take.await.expect("read started");
    signal.send_replace(Some(tokio::time::Instant::now()));
    assert!(futures::poll!(turn.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(1)).await;
    signal.send_replace(None);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(release.send(None).is_ok(), "release finish");
    let (result, stdout, _) = turn.await;
    assert_eq!(result.expect("turn outcome"), None, "stdout: {stdout}");
}

#[tokio::test(start_paused = true)]
async fn an_outage_longer_than_the_budget_fails_the_run() {
    let budget = Duration::from_secs(2);
    for (age, pauses) in [
        (Duration::ZERO, vec![budget * 3]),
        (Duration::ZERO, vec![budget - Duration::from_millis(1), budget]),
        (budget, vec![]),
    ] {
        let input = AttachInput { disconnected_for: Some(age), pauses, ..Default::default() };
        let start = tokio::time::Instant::now();
        let (result, stdout, _) = attach(input, Format::Json).await;
        assert_eq!(age + start.elapsed(), budget, "the deadline must interrupt the pending read");
        let error = result.expect("driver reported the outcome").expect("outage failed");
        assert_eq!(error, "The event stream did not reconnect before the outage deadline.");
        assert_eq!(objects(&stdout)[0]["error"], error);
    }
}

#[tokio::test(start_paused = true)]
async fn retry_permits_preserve_the_first_outage_deadline() {
    use ganja_client::sse::{Connected, Replay};
    use ganja_client::{AttemptOutcome, ConnectPolicy as _};

    let budget = Duration::from_secs(2);
    let (give, take) = tokio::sync::oneshot::channel();
    let (begin_attempt, wait) = tokio::sync::oneshot::channel();
    let turn = attach(
        AttachInput { read_control: Some((give, wait)), ..Default::default() },
        Format::Json,
    );
    tokio::pin!(turn);
    assert!(futures::poll!(turn.as_mut()).is_pending());
    let signal = take.await.expect("read started");
    let policy = super::AttachPolicy { outage: signal.clone(), budget };
    let ack = Connected {
        head: "00000000-0000-7000-8000-000000000000-0".parse().expect("event id"),
        replay: Replay::Fresh,
    };
    let connected = policy.admit().await.expect("initial admission");
    policy.observe(AttemptOutcome::Connected(ack.clone()));
    let start = tokio::time::Instant::now();
    drop(connected);
    assert_eq!(*signal.borrow(), Some(start));
    tokio::time::advance(budget / 2).await;
    let failed = policy.admit().await.expect("retry admitted");
    policy.observe(AttemptOutcome::Transport);
    drop(failed);
    assert_eq!(*signal.borrow(), Some(start), "a failed attempt restarted the clock");
    tokio::time::advance(budget / 2 - Duration::from_millis(1)).await;
    let inflight = policy.admit().await.expect("last attempt admitted before deadline");
    let (held, mut dropped) = tokio::sync::oneshot::channel::<()>();
    assert!(begin_attempt.send(Some(Box::new((inflight, held)))).is_ok());
    assert!(futures::poll!(turn.as_mut()).is_pending());
    assert!(futures::poll!(&mut dropped).is_pending(), "attempt is in flight");
    tokio::time::advance(Duration::from_millis(1)).await;
    let (result, stdout, _) = turn.await;
    assert_eq!(start.elapsed(), budget);
    let sentence = "The event stream did not reconnect before the outage deadline.";
    assert_eq!(result.expect("reported failure").as_deref(), Some(sentence));
    assert_eq!(objects(&stdout)[0]["error"], sentence);
    tokio::time::advance(Duration::from_millis(1)).await;
    policy.observe(AttemptOutcome::Connected(ack));
    assert_eq!(*signal.borrow(), Some(start), "late acknowledgement cleared the outage");
    assert!(policy.admit().await.is_none());
    assert!(
        matches!(futures::poll!(&mut dropped), std::task::Poll::Ready(Err(_))),
        "the deadline must drop the in-flight attempt"
    );
}

fn finished(session: &str, error: Option<&str>) -> Resumed {
    Resumed::Event(Box::new(Event::MessageFinished {
        session_id: SessionId::from(session.to_owned()),
        message_id: MessageId::from("msg_finish".to_owned()),
        reason: if error.is_some() { FinishReason::Failed } else { FinishReason::Completed },
        usage: None,
        error: error.map(str::to_owned),
        completed: 1,
    }))
}

#[tokio::test(start_paused = true)]
async fn a_replay_gap_discards_open_text_and_fails_the_turn() {
    let open = Resumed::Event(Box::new(Event::PartStarted {
        session_id: SESSION.to_owned().into(),
        message_id: "msg_reply".to_owned().into(),
        part: Part {
            id: "prt_text".to_owned().into(),
            body: PartBody::Text { text: "unfinished answer".into() },
        },
    }));
    let gap =
        Resumed::Gap { head: "00000000-0000-7000-8000-000000000000-1".parse().expect("event id") };
    let input = AttachInput {
        events: [open, gap, finished(SESSION, Some("unexpected finish after a gap"))].into(),
        ..Default::default()
    };
    let (result, stdout, _) = attach(input, Format::Json).await;
    let sentence = "Event history was lost; the turn's outcome is unknown.";
    assert_eq!(result.expect("reported outcome").as_deref(), Some(sentence));
    let rows = objects(&stdout);
    assert_eq!(rows.len(), 1, "stdout: {stdout}");
    assert_eq!(rows[0]["type"], "error");
    assert_eq!(rows[0]["error"], sentence);
}

#[tokio::test(start_paused = true)]
async fn another_sessions_events_do_not_reach_the_report() {
    let other = "ses_other";
    let text = Resumed::Event(Box::new(Event::PartStarted {
        session_id: SessionId::from(other.to_owned()),
        message_id: MessageId::from("msg_other".to_owned()),
        part: Part {
            id: PartId::from("prt_other".to_owned()),
            body: PartBody::Text { text: "other transcript".into() },
        },
    }));
    let input = AttachInput {
        recover_at: Some(2),
        events: [text, finished(other, None), finished(SESSION, Some("target turn failed"))].into(),
        ..Default::default()
    };
    let (result, stdout, _) = attach(input, Format::Json).await;
    assert_eq!(result.expect("driver outcome").as_deref(), Some("target turn failed"));
    assert!(!stdout.contains("other transcript"), "stdout: {stdout}");
}

fn permission(session: &str) -> Resumed {
    Resumed::Event(Box::new(Event::PermissionRequested {
        session_id: SessionId::from(session.to_owned()),
        id: ganja_protocol::PermissionId::from("per_read".to_owned()),
        call_id: "call_read".into(),
        tool: "read".into(),
        title: "read the note".into(),
        args: serde_json::json!({}),
        directories: Vec::new(),
        learned: Vec::new(),
        asker: None,
    }))
}

#[tokio::test(start_paused = true)]
async fn a_pending_permission_reply_after_replay_is_not_retried() {
    let replies = Rc::new(Cell::new(0));
    let input = AttachInput {
        events: [permission(SESSION), finished(SESSION, None)].into(),
        recover_at: Some(2),
        reply_attempts: Some(replies.clone()),
        ..Default::default()
    };
    let prompts = input.prompts.clone();
    let (result, stdout, _) =
        tokio::time::timeout(Duration::from_secs(3), attach(input, Format::Json))
            .await
            .expect("the driver must bound the pending reply");
    let message = "The permission reply was not acknowledged; the turn's outcome is unknown.";
    assert_eq!(result.expect("reported outcome").as_deref(), Some(message));
    assert_eq!(prompts.get(), 1);
    assert_eq!(replies.get(), 1);
    let errors: Vec<_> =
        objects(&stdout).into_iter().filter(|row| row["type"] == "error").collect();
    assert_eq!(errors.len(), 1, "stdout: {stdout}");
    assert_eq!(errors[0]["error"], message);
}

#[tokio::test(start_paused = true)]
async fn a_permission_reply_error_is_reported_once_without_retrying() {
    let replies = Rc::new(Cell::new(0));
    let input = AttachInput {
        events: [
            permission(SESSION),
            finished(SESSION, Some("unexpected finish after a reply error")),
        ]
        .into(),
        reply_attempts: Some(replies.clone()),
        reply_disconnected: true,
        ..Default::default()
    };
    let (result, stdout, _) = attach(input, Format::Json).await;
    let sentence = "The permission reply was not acknowledged; the turn's outcome is unknown.";
    assert_eq!(result.expect("reported outcome").as_deref(), Some(sentence));
    assert_eq!(replies.get(), 1);
    let rows = objects(&stdout);
    assert_eq!(rows.len(), 1, "stdout: {stdout}");
    assert_eq!(rows[0]["type"], "error");
    assert_eq!(rows[0]["error"], sentence);
}

#[tokio::test(start_paused = true)]
async fn a_permission_request_of_another_session_is_left_alone() {
    let input = AttachInput {
        events: [permission("ses_other"), finished(SESSION, None)].into(),
        ..Default::default()
    };
    let (result, _, stderr) = attach(input, Format::Default).await;
    assert_eq!(result.expect("target turn"), None);
    assert!(stderr.is_empty(), "foreign request reported: {stderr}");
}

#[tokio::test(start_paused = true)]
async fn a_quiet_connected_turn_outlives_the_budget() {
    let pause = Duration::from_secs(12);
    let input = AttachInput {
        pauses: vec![pause],
        events: [finished(SESSION, None)].into(),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    let (result, _, _) = attach(input, Format::Default).await;
    assert_eq!(result.expect("connected turn"), None);
    assert_eq!(start.elapsed(), pause);
}

/// The session every fixture runs in, distinct from anything a part
/// carries so that a stamp read off the wrong place would show.
const SESSION: &str = "ses_the_runs_own";

/// The session the fixture events themselves carry — deliberately not
/// [`SESSION`], for the same reason that one is distinct from anything a
/// part carries: the stamp is the run's own local, and a stamp read off
/// the event instead would show.
fn event_session() -> SessionId {
    SessionId::from("ses_carried_on_events".to_owned())
}

/// Drives `events` through a reporter and hands back both channels.
fn report(format: Format, events: &[Event]) -> (String, String) {
    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    {
        let mut reporter = Reporter::new(format, SESSION.to_owned(), &mut out, &mut err);
        for event in events {
            if reporter.apply(event, Some("build")) {
                break;
            }
        }
        reporter.finish().expect("a vector accepts every write");
    }

    (
        String::from_utf8(out).expect("the output is text"),
        String::from_utf8(err).expect("the diagnostics are text"),
    )
}

/// Every object of an nd-JSON stream, parsed.
fn objects(stream: &str) -> Vec<Value> {
    stream
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("every line is one JSON object"))
        .collect()
}

fn assistant() -> Message {
    Message {
        id: MessageId::from("msg_1".to_owned()),
        role: Role::Assistant,
        parts: Vec::new(),
        time: ganja_protocol::MessageTime { created: 1, completed: None },
        model: Some("canned".to_owned()),
        usage: None,
        request_only: false,
        compaction_summary: false,
        command: None,
    }
}

/// One turn's worth of stream: a step that says something and calls a
/// tool, then closes.
fn turn() -> Vec<Event> {
    let text = Part {
        id: PartId::from("prt_text".to_owned()),
        body: PartBody::Text { text: String::new() },
    };
    let step = Part { id: PartId::from("prt_step".to_owned()), body: PartBody::StepStart };
    let finish = Part {
        id: PartId::from("prt_finish".to_owned()),
        body: PartBody::StepFinish { usage: Usage::default() },
    };
    let call = Part {
        id: PartId::from("prt_call".to_owned()),
        body: PartBody::Tool {
            call_id: "call_1".to_owned(),
            tool: "read".to_owned(),
            state: ToolState::Completed {
                input: serde_json::json!({"filePath": "src/main.rs"}),
                output: "fn main() {}".to_owned(),
                title: "Read src/main.rs".to_owned(),
                metadata: Value::Null,
                started: 1,
                completed: 2,
            },
            custom: false,
        },
    };
    let message_id = MessageId::from("msg_1".to_owned());

    vec![
        Event::MessageStarted {
            session_id: event_session(),
            message: Message::user("what is in main"),
        },
        Event::MessageStarted { session_id: event_session(), message: assistant() },
        Event::PartStarted {
            session_id: event_session(),
            message_id: message_id.clone(),
            part: step,
        },
        Event::PartStarted {
            session_id: event_session(),
            message_id: message_id.clone(),
            part: text,
        },
        Event::PartDelta {
            session_id: event_session(),
            message_id: message_id.clone(),
            part_id: PartId::from("prt_text".to_owned()),
            delta: "Reading it.".to_owned(),
        },
        Event::PartStarted {
            session_id: event_session(),
            message_id: message_id.clone(),
            part: finish,
        },
        Event::PartUpdated {
            session_id: event_session(),
            message_id: message_id.clone(),
            part: call,
        },
        Event::MessageFinished {
            session_id: event_session(),
            message_id,
            reason: FinishReason::Completed,
            usage: None,
            error: None,
            completed: 3,
        },
    ]
}

/// The set is the contract: a consumer switches on it, and a seventh name
/// would reach a default arm nobody wrote.
#[test]
fn the_wire_carries_exactly_upstreams_six_type_names() {
    assert_eq!(TYPES, ["tool_use", "step_start", "step_finish", "text", "reasoning", "error"]);
    // Each kind names a distinct one of them, so no two objects can be
    // told apart by anything but their type. All six are listed: `as_str`
    // indexes `TYPES` by discriminant, so a kind left out of this array is
    // a kind whose index nothing checks — which is exactly how `reasoning`
    // sat here unverified while its slot was still a placeholder.
    let named = [
        Kind::ToolUse,
        Kind::StepStart,
        Kind::StepFinish,
        Kind::Text,
        Kind::Reasoning,
        Kind::Error,
    ]
    .map(Kind::as_str);
    assert!(
        named.iter().all(|name| TYPES.contains(name)),
        "a kind named something outside the set: {named:?}"
    );
    let mut sorted = named;
    sorted.sort_unstable();
    sorted.windows(2).for_each(|pair| {
        assert_ne!(pair[0], pair[1], "two kinds share a name");
    });
}

#[test]
fn every_emitted_object_carries_a_type_from_the_set() {
    let (out, _) = report(Format::Json, &turn());
    let emitted = objects(&out);

    assert!(!emitted.is_empty(), "a turn has to emit something");
    for object in &emitted {
        let kind = object["type"].as_str().expect("every object has a type");
        assert!(TYPES.contains(&kind), "an object carried a type outside the set: {kind}");
    }
}

/// The rule the whole format hangs on: the id is the run's own, captured
/// once, and nothing about a part can move it.
#[test]
fn every_emitted_object_carries_the_runs_own_session_id() {
    let (out, _) = report(Format::Json, &turn());

    for object in objects(&out) {
        assert_eq!(
            object["sessionID"].as_str(),
            Some(SESSION),
            "an object carried a session that is not this run's: {object}"
        );
    }
}

/// A turn that said something and ran a tool emits both, in the order they
/// happened, and the text is closed by the step rather than left behind.
#[test]
fn a_turn_emits_its_step_its_text_and_its_call_in_order() {
    let (out, _) = report(Format::Json, &turn());
    let kinds: Vec<String> = objects(&out)
        .iter()
        .map(|object| object["type"].as_str().unwrap_or_default().to_owned())
        .collect();

    assert_eq!(kinds, ["step_start", "text", "step_finish", "tool_use"]);
}

#[test]
fn a_streamed_text_part_carries_every_fragment_that_was_appended() {
    let (out, _) = report(Format::Json, &turn());
    let text = objects(&out)
        .into_iter()
        .find(|object| object["type"] == "text")
        .expect("the turn said something");

    assert_eq!(text["part"]["text"].as_str(), Some("Reading it."));
}

/// Default format is for a person, so the model's words reach stdout whole
/// and the header names what answered.
#[test]
fn the_default_format_writes_the_header_and_the_reply_to_stdout() {
    let (out, err) = report(Format::Default, &turn());

    assert!(out.contains("> build \u{b7} canned"), "no header in {out:?}");
    assert!(out.contains("Reading it."), "no reply in {out:?}");
    assert!(out.contains("Read src/main.rs"), "no tool line in {out:?}");
    assert!(err.is_empty(), "a turn that worked said nothing on stderr: {err:?}");
}

/// A failed turn emits an `error` object *and* is what the run answers
/// with, which is what the caller turns into the exit code. The stderr
/// line is the caller's, so that the same sentence is not printed twice.
#[test]
fn a_failed_turn_emits_an_error_object_and_is_what_the_run_returns() {
    let mut events = turn();
    events.pop();
    events.push(Event::MessageFinished {
        session_id: event_session(),
        message_id: MessageId::from("msg_1".to_owned()),
        reason: FinishReason::Failed,
        usage: None,
        error: Some("the provider hung up".to_owned()),
        completed: 3,
    });

    let mut out: Vec<u8> = Vec::new();
    let mut err: Vec<u8> = Vec::new();
    let returned = {
        let mut reporter = Reporter::new(Format::Json, SESSION.to_owned(), &mut out, &mut err);
        for event in &events {
            if reporter.apply(event, Some("build")) {
                break;
            }
        }
        reporter.finish().expect("a vector accepts every write")
    };
    let out = String::from_utf8(out).expect("the output is text");
    let err = String::from_utf8(err).expect("the diagnostics are text");

    let failure = objects(&out)
        .into_iter()
        .find(|object| object["type"] == "error")
        .expect("a failed turn emits an error object");
    assert_eq!(failure["error"].as_str(), Some("the provider hung up"));
    assert_eq!(failure["sessionID"].as_str(), Some(SESSION));
    assert_eq!(returned.as_deref(), Some("the provider hung up"));
    assert!(err.is_empty(), "the caller owns the stderr line: {err:?}");
}

/// A tool that failed is still a `tool_use` object — upstream emits the
/// part for both terminal states (`run.ts:719-720`) — and its reason is a
/// diagnostic rather than payload.
#[test]
fn a_failed_call_is_a_tool_use_object_and_its_reason_goes_to_stderr() {
    let call = Part {
        id: PartId::from("prt_call".to_owned()),
        body: PartBody::Tool {
            call_id: "call_1".to_owned(),
            tool: "edit".to_owned(),
            state: ToolState::Error {
                input: serde_json::json!({}),
                error: "the file was not read first".to_owned(),
                started: 1,
                completed: 2,
            },
            custom: false,
        },
    };
    let events = [Event::PartUpdated {
        session_id: event_session(),
        message_id: MessageId::from("msg_1".to_owned()),
        part: call.clone(),
    }];

    let (out, err) = report(Format::Json, &events);
    assert_eq!(objects(&out).len(), 1);
    assert_eq!(objects(&out)[0]["type"], "tool_use");
    assert!(err.is_empty(), "json mode renders no lines: {err:?}");

    let (out, err) = report(Format::Default, &events);
    assert!(out.contains("edit failed"), "no failure line in {out:?}");
    assert!(
        err.contains("the file was not read first"),
        "the reason has to be a diagnostic: {err:?}"
    );
}

/// A title a tool wrote reaches a terminal that would execute an escape in
/// it, exactly as a stored session's title does in `sessions`.
#[test]
fn a_tool_title_cannot_move_the_terminals_cursor() {
    let call = Part {
        id: PartId::from("prt_call".to_owned()),
        body: PartBody::Tool {
            call_id: "call_1".to_owned(),
            tool: "read".to_owned(),
            state: ToolState::Completed {
                input: Value::Null,
                output: String::new(),
                title: "\u{1b}[2Jread \u{7}src/main.rs\r\nsecond row".to_owned(),
                metadata: Value::Null,
                started: 1,
                completed: 2,
            },
            custom: false,
        },
    };

    let (out, _) = report(
        Format::Default,
        &[Event::PartUpdated {
            session_id: event_session(),
            message_id: MessageId::from("msg_1".to_owned()),
            part: call,
        }],
    );

    let leaked: Vec<char> =
        out.chars().filter(|character| character.is_control() && *character != '\n').collect();
    assert!(leaked.is_empty(), "control characters reached stdout: {leaked:?}");
    assert!(out.contains("src/main.rs"), "the printable half survives: {out:?}");
}

/// The warning is the whole difference between a run that refuses and one
/// that hangs, and it must not land in the middle of an nd-JSON stream.
#[test]
fn a_rejected_permission_is_warned_about_on_stderr_in_both_formats() {
    for format in [Format::Default, Format::Json] {
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        {
            let mut reporter = Reporter::new(format, SESSION.to_owned(), &mut out, &mut err);
            reporter.rejecting("bash", "rm -rf /");
            reporter.finish().expect("a vector accepts every write");
        }

        let err = String::from_utf8(err).expect("the diagnostics are text");
        assert!(out.is_empty(), "a warning is never payload: {out:?}");
        assert!(err.contains("bash"), "the tool has to be named: {err:?}");
        assert!(err.contains("rm -rf /"), "what would run has to be named: {err:?}");
        assert!(err.contains("auto-rejecting"), "the decision has to be said: {err:?}");
    }
}

/// The `$` scan runs headless too: a run's prompt tokens reach the
/// provider expanded through the engine's own roots, exactly as a
/// screenful session's do. The nd-JSON stream carries only the
/// assistant's side, so the proof reads the fake provider's request log
/// — which *is* this run's wire.
#[tokio::test]
async fn a_runs_dollar_tokens_reach_the_provider_expanded() {
    let root = tempfile::tempdir().expect("a scratch directory");
    let dir = root.path().join("porting");
    std::fs::create_dir_all(&dir).expect("the fixture tree is creatable");
    std::fs::write(dir.join("SKILL.md"), "---\nname: porting\n---\nRead upstream first.")
        .expect("the fixture is writable");

    let provider = std::sync::Arc::new(ganja_core::provider::fake::FakeProvider::new(
        "done",
        std::time::Duration::ZERO,
    ));
    let engine = ganja_core::Engine::new(
        std::sync::Arc::clone(&provider) as _,
        "run-model",
        std::sync::Arc::new(ganja_core::tool::Registry::new(Vec::new())),
        ganja_core::permission::Permissions::default(),
    )
    .with_skill_roots(
        ganja_core::tool::skill::Roots::none().with_paths([root.path().to_path_buf()]),
    );

    let failure = super::drive(
        &engine,
        None,
        "use $porting and leave $PATH alone",
        None,
        false,
        Format::Default,
    )
    .await
    .expect("the canned turn drives to its end");
    assert_eq!(failure, None, "and ends clean");

    let requests = provider.recorded();
    let carried: Vec<&str> = requests
        .first()
        .expect("the run reached the provider")
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .flat_map(|message| message.parts.iter())
        .filter_map(ganja_protocol::Part::as_text)
        .collect();

    assert!(
        carried.iter().any(|part| part.starts_with("<skill_content name=\"porting\">")
            && part.contains("Read upstream first.")),
        "the invoked skill rides the request whole: {carried:?}"
    );
    assert!(
        carried.iter().any(|part| part.contains("$PATH")),
        "and the un-invoked token is still just text: {carried:?}"
    );
    assert!(
        !carried.iter().any(|part| part.contains("name=\"PATH\"")),
        "nothing answered to $PATH, so nothing was loaded for it: {carried:?}"
    );
}

#[test]
fn a_typed_message_and_a_piped_one_join_with_the_pipe_last() {
    assert_eq!(resolve_input("explain this", "fn main() {}"), "explain this\nfn main() {}");
    assert_eq!(resolve_input("explain this", ""), "explain this");
    assert_eq!(resolve_input("", "fn main() {}"), "fn main() {}");
    assert_eq!(resolve_input("", ""), "");
}

/// `ganja run`'s flags, parsed the way the binary parses them — so what these
/// tests see is what clap does with an argv, the value parsers included.
#[derive(clap::Parser)]
struct Flags {
    #[command(flatten)]
    run: super::RunArgs,
}

/// `now`, in the milliseconds [`ganja_protocol::Command::SetDeadline`] spells.
fn millis(now: std::time::SystemTime) -> u64 {
    let since = now.duration_since(std::time::UNIX_EPOCH).expect("this clock is after the epoch");

    u64::try_from(since.as_millis()).expect("today's milliseconds fit a u64")
}

/// **qecz.** `--deadline 5m` is resolved where it is parsed, against the clock
/// of that moment, and held as the instant the engine will be sent — so the
/// value is somewhere in the window this parse took, five minutes on.
#[test]
fn a_deadline_span_is_resolved_at_the_flag_to_that_far_from_now() {
    let before = millis(std::time::SystemTime::now());
    let parsed = Flags::try_parse_from(["run", "--deadline", "5m", "hello"])
        .unwrap_or_else(|error| panic!("a span the grammar takes parses: {error}"));
    let after = millis(std::time::SystemTime::now());

    let until = parsed.run.deadline.expect("the flag was given, so an instant is held");
    assert!(
        (before + 300_000..=after + 300_000).contains(&until),
        "{until} is five minutes after a moment in [{before}, {after}]"
    );
}

/// **qecz.** No flag, no deadline: a run that says nothing about time sends
/// the engine nothing about it.
#[test]
fn a_run_without_the_flag_holds_no_deadline() {
    let parsed = Flags::try_parse_from(["run", "hello"]).expect("a plain run parses");
    assert_eq!(parsed.run.deadline, None);
}

/// **qecz.** Everything `/deadline`'s resolver refuses is refused here, at the
/// flag, before an engine exists — including `off`, which is the slash
/// command's word for clearing and names no instant, and `00:00`, a clock time
/// that is behind at every moment of the day. The value is attached with `=`
/// so a leading `-` reaches the value parser rather than clap's flag reading.
#[test]
fn a_deadline_the_grammar_has_not_got_is_refused_at_the_flag() {
    for typed in ["5x", "-1m", "0s", "5m5m", "25:00", "10:0", "00:00", "off", "soon", ""] {
        let Err(error) = Flags::try_parse_from(["run", &format!("--deadline={typed}"), "hello"])
        else {
            panic!("{typed:?} is not something the grammar takes, so no run may start on it");
        };
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::ValueValidation,
            "{typed:?} is refused by the value parser, not by some other rule: {error}"
        );
        let reason = ganja_tui::command::resolve_deadline(typed, std::time::SystemTime::now())
            .expect_err("the resolver refuses what the flag refuses");
        let rendered = error.to_string();
        assert!(
            rendered.contains(&reason),
            "{typed:?}: the refusal is the resolver's own sentence ({reason:?}), got {rendered:?}"
        );
    }
}

/// **qecz.** `--attach` drives a server's engine through a client that has no
/// deadline route, so a deadline there would parse and then hurry nothing —
/// the pair is refused, as `--effort` with `--attach` is.
#[test]
fn attaching_with_a_deadline_fails_to_parse() {
    let Err(error) = Flags::try_parse_from([
        "run",
        "--attach",
        "http://127.0.0.1:4096",
        "--deadline",
        "5m",
        "hello",
    ]) else {
        panic!("a deadline the attached client cannot carry is refused");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict, "{error}");
}

/// **D563, AC-31.** The three shapes `--json-schema` takes at the clap
/// boundary: a file that is there, a document typed inline, and a value that
/// is neither — refused there, so no engine is ever assembled around it.
#[test]
fn a_json_schema_is_read_from_a_file_or_from_the_value_itself() {
    let inline = r#"{"type":"object","additionalProperties":false}"#;
    let parsed = Flags::try_parse_from(["run", "--json-schema", inline, "hello"])
        .unwrap_or_else(|error| panic!("an inline document parses: {error}"));
    assert_eq!(
        parsed.run.json_schema,
        Some(serde_json::json!({"type": "object", "additionalProperties": false})),
        "the document is held decoded, not as the text that spelled it"
    );

    let directory = ganja_testkit::temp_dir();
    let path = directory.path().join("schema.json");
    std::fs::write(&path, inline).expect("the fixture is writable");
    let from_file =
        Flags::try_parse_from(["run", "--json-schema", &path.display().to_string(), "hello"])
            .unwrap_or_else(|error| panic!("a file that is there parses: {error}"));
    assert_eq!(from_file.run.json_schema, parsed.run.json_schema, "one document, two spellings");

    assert_eq!(
        Flags::try_parse_from(["run", "hello"]).expect("a plain run parses").run.json_schema,
        None,
        "no flag, no format"
    );
}

/// **D563, AC-31.** A value that is neither a file nor JSON is refused by the
/// **value parser**, in the sentence that names it and both ways it failed.
#[test]
fn a_json_schema_that_is_neither_a_file_nor_json_is_refused_at_the_flag() {
    let Err(error) = Flags::try_parse_from(["run", "--json-schema=nope", "hello"]) else {
        panic!("a value the flag cannot read starts no run");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation, "{error}");
    assert!(
        error.to_string().contains(
            "--json-schema takes a path to a JSON file or an inline JSON document; \"nope\" is neither: no such file, and not JSON"
        ),
        "got {error}"
    );
}

/// **D563, AC-31.** A document that parses and is not an **object** is refused
/// at the same boundary: a schema is an object, and a number, a bare `true` or
/// an array would otherwise reach the vendor and come back as somebody else's
/// error about a request this build assembled.
#[test]
fn a_json_schema_that_is_not_an_object_is_refused_at_the_flag() {
    for (value, kind) in [("42", "a number"), ("true", "a boolean"), ("[]", "an array")] {
        let Err(error) = Flags::try_parse_from(["run", "--json-schema", value, "hello"]) else {
            panic!("{value} is JSON, but it is not a schema");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation, "{error}");
        assert!(
            error.to_string().contains(&format!(
                "--json-schema takes a JSON Schema, which is an object; {value:?} is {kind}"
            )),
            "the sentence names the value and the type that arrived: {error}"
        );
    }
}

/// **D563, AC-31.** The same refusal about a **file** names the file rather
/// than the value, so a person who passed a path is not left guessing whether
/// this build read their file or their filename. And a **directory** is a
/// mistyped path, answered by the read rather than by "no such file", which
/// would be false about something plainly there.
#[test]
fn a_file_that_is_not_an_object_and_a_directory_each_say_what_they_are() {
    let directory = ganja_testkit::temp_dir();
    let path = directory.path().join("array.json");
    std::fs::write(&path, "[]").expect("the fixture is writable");
    let named = path.display().to_string();

    let Err(error) = Flags::try_parse_from(["run", "--json-schema", &named, "hello"]) else {
        panic!("a file holding an array is not a schema");
    };
    assert!(
        error.to_string().contains(&format!(
            "--json-schema takes a JSON Schema, which is an object; the JSON in {named:?} is an array"
        )),
        "the file is named as the source, not the value: {error}"
    );

    let folder = directory.path().display().to_string();
    let Err(error) = Flags::try_parse_from(["run", "--json-schema", &folder, "hello"]) else {
        panic!("a directory is not a document");
    };
    assert!(
        error.to_string().contains(&format!("--json-schema could not read {folder:?}")),
        "a directory is read and fails as one: {error}"
    );
    assert!(!error.to_string().contains("no such file"), "got {error}");
}

/// **D563, W6 (probe 2026-09-17).** The wrap is `strict: true`, and the seat
/// refused AC-31's own schema for leaving an object open — so the flag refuses
/// one at the boundary, naming the first open object by its JSON path and
/// ending in the vendor's own words.
///
/// Walked through the keywords that hold subschemas, in document order, so the
/// path points at the node somebody has to edit; and **only** through those,
/// so an `enum` or `const` whose value merely looks like a schema is data.
#[test]
fn a_json_schema_with_an_open_object_is_refused_at_the_flag_naming_its_path() {
    let sentence = |path: &str| {
        format!(
            "--json-schema is sent strict, so every object in it must close itself; the object at {path} does not: 'additionalProperties' is required to be supplied and to be false"
        )
    };
    let cases = [
        (r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"]}"#, "$"),
        (r#"{"type":"object","additionalProperties":true}"#, "$"),
        (r#"{"type":["object","null"]}"#, "$"),
        (r#"{"properties":{"ok":{"type":"boolean"}}}"#, "$"),
        (
            r#"{"type":"object","additionalProperties":false,"properties":{"address":{"type":"object","properties":{}}}}"#,
            "$.properties.address",
        ),
        (
            r#"{"type":"object","additionalProperties":false,"properties":{"tags":{"type":"array","items":{"type":"object"}}}}"#,
            "$.properties.tags.items",
        ),
        (
            r#"{"type":"object","additionalProperties":false,"properties":{"x":{"anyOf":[{"type":"string"},{"type":"object"}]}}}"#,
            "$.properties.x.anyOf[1]",
        ),
        (r##"{"$ref":"#/$defs/item","$defs":{"item":{"type":"object"}}}"##, "$.$defs.item"),
        (
            r#"{"type":"object","additionalProperties":false,"properties":{"first name":{"type":"object"}}}"#,
            "$.properties[\"first name\"]",
        ),
    ];

    for (schema, path) in cases {
        let Err(error) = Flags::try_parse_from(["run", "--json-schema", schema, "hello"]) else {
            panic!("{schema} leaves the object at {path} open, which the seat refuses strict");
        };
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation, "{error}");
        assert!(error.to_string().contains(&sentence(path)), "{schema}: got {error}");
    }

    for closed in [
        r#"{"type":"object","additionalProperties":false,"properties":{"tags":{"type":"array","items":{"type":"string"}}}}"#,
        r#"{"type":"string"}"#,
        r#"{"type":"object","additionalProperties":false,"properties":{"kind":{"const":{"type":"object"}},"shape":{"enum":[{"properties":{}}]}}}"#,
    ] {
        assert!(
            Flags::try_parse_from(["run", "--json-schema", closed, "hello"]).is_ok(),
            "{closed} closes every object it declares"
        );
    }
}

/// The same refusal about a **file**: the check runs on what the file held,
/// so a schema too long to type is held to the same rule.
#[test]
fn a_json_schema_file_with_an_open_object_is_refused_the_same_way() {
    let directory = ganja_testkit::temp_dir();
    let path = directory.path().join("open.json");
    std::fs::write(&path, r#"{"type":"object","properties":{"ok":{"type":"boolean"}}}"#)
        .expect("the fixture is writable");

    let Err(error) =
        Flags::try_parse_from(["run", "--json-schema", &path.display().to_string(), "hello"])
    else {
        panic!("a file holding an open object is refused");
    };
    assert!(
        error.to_string().contains(
            "the object at $ does not: 'additionalProperties' is required to be supplied and to be false"
        ),
        "got {error}"
    );
}

/// **D563, AC-31.** `--attach` carries no text-format route, so the pair is
/// refused exactly as `--deadline` and `--effort` are there.
#[test]
fn attaching_with_a_json_schema_fails_to_parse() {
    let Err(error) = Flags::try_parse_from([
        "run",
        "--attach",
        "http://127.0.0.1:4096",
        "--json-schema",
        r#"{"type":"object","additionalProperties":false}"#,
        "hello",
    ]) else {
        panic!("a schema the attached client cannot carry is refused");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict, "{error}");
}

/// **D563, AC-32.** There is no `--fast`: a headless run takes its tier from
/// the configuration, which is what makes `/fast` a screen's command rather
/// than a flag pair to keep in step.
#[test]
fn run_takes_no_fast_flag() {
    let Err(error) = Flags::try_parse_from(["run", "--fast", "hello"]) else {
        panic!("`run` has no --fast flag");
    };
    assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument, "{error}");
}
