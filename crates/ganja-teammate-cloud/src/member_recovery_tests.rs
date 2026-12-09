use futures::StreamExt as _;
use ganja_core::provider::ProviderEvent;
use ganja_core::{Engine, Storage};
use ganja_protocol::Command;
use ganja_serve::{EventJournal, Handle, ServeConfig};

use super::*;

#[derive(Debug)]
struct GapSource {
    inner: ClientSource,
    gap: AtomicBool,
    gap_after_finish: AtomicBool,
    prefix: Mutex<VecDeque<Resumed>>,
}

#[async_trait]
impl EventSource for GapSource {
    async fn connect(&self) -> Result<Option<Connected>, ClientError> {
        self.inner.connect().await
    }

    async fn next(&self) -> Option<Result<Resumed, ClientError>> {
        let prefix = self.prefix.lock().expect("prefix events").pop_front();
        if let Some(prefix) = prefix {
            return Some(Ok(prefix));
        }
        if self.gap_after_finish.swap(false, Ordering::SeqCst) {
            loop {
                let item = self.inner.next().await?;
                if matches!(&item, Ok(Resumed::Event(event)) if matches!(**event, Event::MessageFinished { .. }))
                {
                    self.gap.store(true, Ordering::SeqCst);
                    break;
                }
                if item.is_err() {
                    return Some(item);
                }
            }
        }
        if self.gap.swap(false, Ordering::SeqCst) {
            self.inner.invalidate().await;
            self.inner.release();
            return match self.inner.connect().await {
                Ok(Some(connected)) => Some(Ok(Resumed::Gap { head: connected.head })),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            };
        }
        self.inner.next().await
    }

    async fn hold(&self) {
        self.inner.hold().await;
    }

    fn release(&self) {
        self.inner.release();
    }

    async fn invalidate(&self) {
        self.inner.invalidate().await;
    }

    async fn cursor(&self) -> Option<EventId> {
        self.inner.cursor().await
    }
}

struct Running {
    fixture: Fixture,
    engine: Arc<Engine>,
    storage: Storage,
    journal: EventJournal,
    server: Handle,
    source: Arc<GapSource>,
}

impl Running {
    async fn new(script: Vec<Vec<ProviderEvent>>) -> Self {
        Self::with_blocker(script, false).await.0
    }

    async fn with_blocker(
        script: Vec<Vec<ProviderEvent>>,
        block: bool,
    ) -> (Self, Option<futures::stream::BoxStream<'static, Event>>) {
        let mut fixture = Fixture::new().await;
        let storage = Storage::open(fixture._home.path().join("storage"));
        let session = ganja_testkit::seed_session(&storage, 0);
        let (provider, _) = ganja_testkit::ScriptedProvider::named("fake", script);
        let engine = Arc::new(Engine::persistent(
            provider,
            "fake",
            Arc::new(ganja_core::tool::Registry::new(Vec::new())),
            ganja_core::permission::Permissions::default(),
            storage.clone(),
        ));
        engine.resume(&session).await.expect("resume seeded session");
        let blocker =
            if block { Some(engine.subscribe().await.expect("blocking subscriber")) } else { None };
        let mut config = ServeConfig::in_directory(
            fixture._home.path().to_owned(),
            ganja_testkit::provisioner::worker_listen("ganja", "test-password"),
        );
        config.storage = Some(storage.clone());
        let journal = config.journal.clone();
        let server = ganja_serve::serve(engine.clone(), config).await.expect("real serve");
        let client = Client::new(
            &format!("http://{}", server.address()),
            Some(ganja_client::Credentials::new("ganja", "test-password")),
        )
        .expect("client");
        let source = Arc::new(GapSource {
            inner: ClientSource::new(client.clone(), fixture.member.gate.clone()),
            gap: AtomicBool::new(false),
            gap_after_finish: AtomicBool::new(false),
            prefix: Mutex::new(VecDeque::new()),
        });
        let member = Arc::get_mut(&mut fixture.member).expect("unique fixture member");
        member.client = Some(client);
        member.events = Some(source.clone());
        Arc::get_mut(&mut member.runtime).expect("unique runtime").deadlines.terminal =
            Duration::from_secs(1);
        *member.session.lock().expect("session") = Some(session);
        let connected = source.connect().await.expect("connect").expect("open source");
        member.connected(&connected);
        (Self { fixture, engine, storage, journal, server, source }, blocker)
    }

    async fn restart(mut self) -> Self {
        self.source.hold().await;
        self.server.shutdown().await.expect("stop old incarnation");
        let mut config = ServeConfig::in_directory(
            self.fixture._home.path().to_owned(),
            ganja_testkit::provisioner::worker_listen("ganja", "test-password"),
        );
        config.storage = Some(self.storage.clone());
        self.journal = config.journal.clone();
        self.server =
            ganja_serve::serve(self.engine.clone(), config).await.expect("new incarnation");
        let client = Client::new(
            &format!("http://{}", self.server.address()),
            Some(ganja_client::Credentials::new("ganja", "test-password")),
        )
        .expect("client");
        self.source = Arc::new(GapSource {
            inner: ClientSource::new(client.clone(), self.fixture.member.gate.clone()),
            gap: AtomicBool::new(true),
            gap_after_finish: AtomicBool::new(false),
            prefix: Mutex::new(VecDeque::new()),
        });
        let member = Arc::get_mut(&mut self.fixture.member).expect("unique member");
        member.client = Some(client);
        member.events = Some(self.source.clone());
        self
    }

    async fn mail(&self) -> Vec<MailboxMessage> {
        self.fixture.flush_notifications().await;
        mailbox::read(&self.fixture.member.lent.lead_inbox).expect("mailbox").valid
    }

    async fn close(self) {
        self.source.hold().await;
        self.server.shutdown().await.expect("stop real serve");
    }
}

#[tokio::test]
async fn shutdown_confirmed_after_pruning_the_next_message_sends_no_second_prompt() {
    let running =
        Running::new(vec![ganja_testkit::says("first reply"), ganja_testkit::says("second reply")])
            .await;
    let member = &running.fixture.member;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    *member.pruned_barrier.lock().expect("prune barrier") =
        Some(("second task".into(), barrier.clone()));
    for text in ["first task", "second task"] {
        mailbox::write(
            &member.spec.inbox(),
            MailboxMessage::new("team-lead", text, record::now_iso8601()),
        )
        .expect("queue turn");
    }
    let task = tokio::spawn(member.clone().run());
    timeout(Duration::from_secs(5), barrier.wait()).await.expect("second prune acknowledged");
    assert!(mailbox::read(&member.spec.inbox()).expect("member inbox").valid.is_empty());
    let request = CloudControl(member.clone()).request_shutdown().expect("owner shutdown");
    barrier.wait().await;
    timeout(Duration::from_secs(5), task).await.expect("inbox returned").expect("inbox task");
    let transcript =
        running.storage.load_transcript(&running.engine.session_id()).expect("transcript");
    assert_eq!(transcript.iter().filter(|message| message.role == Role::User).count(), 1);
    assert_eq!(member.phase(), Phase::Gone);
    let mail = running.mail().await;
    let approvals: Vec<_> = mail
        .iter()
        .filter_map(|row| match row.frame() {
            Some(Frame::ShutdownApproved(approved)) => Some(approved.request_id),
            _ => None,
        })
        .collect();
    assert_eq!(approvals, [request]);
    running.close().await;
}

#[tokio::test]
async fn the_idle_inbox_starts_cleanup_after_another_waiter_consumes_the_shutdown_wake() {
    let running = Running::new(vec![ganja_testkit::says("reply")]).await;
    let member = Arc::clone(&running.fixture.member);
    let provisioner = &running.fixture.provisioner;
    let release = Arc::new(Notify::new());
    provisioner.holds.lock().expect("holds").insert("suspend", release.clone());
    mailbox::write(
        &member.spec.inbox(),
        MailboxMessage::new("team-lead", "task", record::now_iso8601()),
    )
    .expect("queue turn");
    let mut inbox = std::pin::pin!(member.run_inbox());
    let suspending = async {
        while !provisioner.calls.lock().expect("calls").contains(&"suspend") {
            provisioner.called.notified().await;
        }
    };
    tokio::select! {
        () = &mut inbox => panic!("inbox returned before suspend"),
        result = timeout(Duration::from_secs(5), suspending) => result.expect("suspend reached"),
    }
    tokio::time::pause();
    let before = Instant::now();
    let mut earlier = std::pin::pin!(member.confirmed_shutdown());
    assert!(futures::poll!(earlier.as_mut()).is_pending());
    let request = CloudControl(member.clone()).request_shutdown().expect("owner shutdown");
    assert!(futures::poll!(earlier.as_mut()).is_ready());
    assert_eq!(member.shutdown_id.get(), Some(&request));
    assert!(
        futures::poll!(std::pin::pin!(member.shutdown_wake.notified())).is_pending(),
        "no unconsumed wake"
    );
    release.notify_one();
    // Finishing the suspend leads directly into the final idle wait.
    let result = futures::poll!(inbox.as_mut());
    assert!(member.lent.cancel.is_cancelled(), "cleanup must start without waiting for a poll");
    assert_eq!(Instant::now(), before);
    tokio::time::resume();
    if result.is_pending() {
        timeout(Duration::from_secs(5), inbox).await.expect("cleanup finished");
    }
    running.close().await;
}

async fn assert_result_order(published: bool, gap: bool) {
    let running = Running::new(vec![ganja_testkit::says("worker response")]).await;
    let member = &running.fixture.member;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    *member.finish_barrier.lock().expect("finish barrier") = Some((published, barrier.clone()));
    running.source.gap_after_finish.store(gap, Ordering::SeqCst);
    let actor = member.clone();
    let mut turn = tokio::spawn(async move { actor.turn("team-lead", "first request").await });
    tokio::select! {
        result = &mut turn => panic!("turn returned before finish barrier: {result:?}"),
        reached = timeout(Duration::from_secs(5), barrier.wait()) => { reached.expect("turn reached finish barrier"); },
    }
    if published {
        let messages =
            running.storage.load_transcript(&running.engine.session_id()).expect("transcript");
        let answer = messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .expect("assistant reply");
        assert!(
            member.terminal.lock().expect("decisions").contains_key(&answer.id),
            "published reply must have its terminal mark before revert"
        );
    }
    let control = CloudControl(member.clone());
    running.fixture.provisioner.owner_recover(&running.fixture.worker);
    control.report_external_revert().await;
    let (result, _) = tokio::join!(&mut turn, barrier.wait());
    if let Err(failure) = result.expect("turn joined") {
        member.report_turn_failure(failure).await;
    }
    let mail = running.mail().await;
    assert_eq!(
        mail.iter().filter(|row| row.text.starts_with("worker response")).count(),
        usize::from(published),
        "result mail, gap={gap}"
    );
    assert_eq!(
        mail.iter()
            .filter(|row| matches!(
                serde_json::from_str::<Frame>(&row.text),
                Ok(Frame::IdleNotification(_))
            ))
            .count(),
        usize::from(published),
        "idle frame, gap={gap}"
    );
    assert_eq!(
        mail.iter()
            .filter(|row| row
                .text
                .starts_with("message was not completed (prompt sent; outcome unknown)"))
            .count(),
        usize::from(!published),
        "failure mail, gap={gap}"
    );
    assert!(
        member.terminal.lock().expect("decisions").is_empty(),
        "a reverted message has no terminal mark"
    );
    assert_eq!(member.phase(), Phase::Suspended);
    running.close().await;
}

#[tokio::test]
async fn a_revert_clears_the_mark_of_a_result_published_during_invalidation() {
    let running = Running::new(vec![ganja_testkit::says("published answer")]).await;
    let member = &running.fixture.member;
    let finish = Arc::new(tokio::sync::Barrier::new(2));
    let invalidate = Arc::new(tokio::sync::Barrier::new(2));
    *member.finish_barrier.lock().expect("finish barrier") = Some((false, finish.clone()));
    *member.invalidate_barrier.lock().expect("history barrier") = Some(invalidate.clone());
    let actor = member.clone();
    let turn = tokio::spawn(async move { actor.turn("team-lead", "request").await });
    timeout(Duration::from_secs(5), finish.wait()).await.expect("turn ready to commit");
    let mut revert = CloudControl(member.clone())
        .admit(ControlAction::ReportExternalRevert)
        .expect("admit revert");
    timeout(Duration::from_secs(5), invalidate.wait()).await.expect("revert ready to change phase");
    finish.wait().await;
    turn.await.expect("turn joined").expect("publication precedes phase change");
    assert_eq!(member.terminal.lock().expect("decisions").len(), 1);
    invalidate.wait().await;
    assert_eq!(revert.wait().await, ControlOutcome::Completed);
    assert!(
        member.terminal.lock().expect("decisions").is_empty(),
        "a reverted message has no terminal mark"
    );
    assert_eq!(member.phase(), Phase::Suspended);
    let mail = running.mail().await;
    assert_eq!(mail.len(), 2);
    assert_eq!(mail[0].text, "published answer");
    assert!(matches!(serde_json::from_str::<Frame>(&mail[1].text), Ok(Frame::IdleNotification(_))));
    running.close().await;
}

async fn assert_summary_only_gap(revert: bool) {
    let running = Running::new(vec![ganja_testkit::says("actual reply")]).await;
    let member = &running.fixture.member;
    let session = running.engine.session_id();
    let floor = Message::user("prior request");
    ganja_testkit::seed_message(&running.storage, &session, &floor);
    let mut summary = Message::assistant("fake");
    summary.compaction_summary = true;
    summary.parts.push(ganja_protocol::Part::text("compacted history"));
    summary.complete();
    ganja_testkit::seed_message(&running.storage, &session, &summary);
    let received = member
        .client()
        .expect("client")
        .messages_after(&session, &floor.id)
        .await
        .expect("served history");
    assert_eq!(received.len(), 1);
    assert!(received[0].compaction_summary, "the stored mark survives the wire");
    running.source.gap.store(true, Ordering::SeqCst);
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    *member.gap_snapshot_barrier.lock().expect("gap snapshot barrier") = Some(barrier.clone());
    let epoch = member.set_phase(Phase::Turning);
    let actor = member.clone();
    let wait = tokio::spawn(async move {
        if let Err(reason) =
            actor.wait_for_terminal_as(TurnOwner::Prompt(epoch), Some(floor.id), None, false).await
        {
            actor.report_turn_failure(TurnFailure { reason, epoch, prompt_sent: true }).await;
        }
    });
    timeout(Duration::from_secs(5), barrier.wait()).await.expect("gap history reconciled");
    if revert {
        CloudControl(member.clone()).report_external_revert().await;
    } else {
        running.engine.send(prompt()).await.expect("start real reply");
    }
    barrier.wait().await;
    timeout(Duration::from_secs(5), wait).await.expect("wait completed").expect("wait joined");
    let mail = running.mail().await;
    assert!(
        !mail.iter().any(|row| row.text.contains("compacted history")),
        "summary published as a result: {mail:?}"
    );
    assert!(!member.terminal.lock().expect("decisions").contains_key(&summary.id));
    if revert {
        assert_eq!(mail.len(), 1);
        assert!(
            mail[0].text.starts_with("message was not completed (prompt sent; outcome unknown)")
        );
    } else {
        assert_eq!(mail.len(), 2);
        assert!(mail[0].text.starts_with("actual reply"));
        assert!(matches!(
            serde_json::from_str::<Frame>(&mail[1].text),
            Ok(Frame::IdleNotification(_))
        ));
    }
    running.close().await;
}

#[tokio::test]
async fn a_summary_only_gap_waits_for_the_real_reply() {
    // Seed rather than mint the summary: gap reconciliation reads the stored transcript.
    assert_summary_only_gap(false).await;
}

#[tokio::test]
async fn a_summary_only_gap_followed_by_a_revert_reports_an_unknown_outcome() {
    // Seed rather than mint the summary: the gap has only the stored transcript to decide from.
    assert_summary_only_gap(true).await;
}

async fn assert_recovery_survives_old_gap(after_snapshot: bool) {
    let running = Running::new(vec![ganja_testkit::says("saved answer")]).await;
    let member = &running.fixture.member;
    let epoch = member.turn("team-lead", "first request").await.expect("first turn");
    let reply =
        member.terminal.lock().expect("decisions").keys().next().expect("reply marked").clone();
    let stale: EventId =
        format!("{}-1", EventJournal::default().epoch()).parse().expect("old journal head");
    let observed = BTreeMap::new();
    let gap = member.recover_gap(TurnOwner::Prompt(epoch), &stale, Some(&reply), &observed);
    tokio::pin!(gap);
    let boundary = Arc::new(tokio::sync::Barrier::new(2));
    if after_snapshot {
        *member.gap_snapshot_barrier.lock().expect("snapshot barrier") = Some(boundary.clone());
        tokio::select! {
            result = &mut gap => panic!("gap already returned: {result:?}"),
            reached = timeout(Duration::from_secs(5), boundary.wait()) => { reached.expect("snapshot reconciled"); },
        }
    }
    running.fixture.provisioner.owner_recover(&running.fixture.worker);
    let control = CloudControl(member.clone());
    control.report_external_revert().await;
    control.resume_for_inspection().await.expect("owner resumes the worker");
    assert!(member.terminal.lock().expect("decisions").contains_key(&reply));
    let result =
        if after_snapshot { tokio::join!(&mut gap, boundary.wait()).0 } else { (&mut gap).await };
    assert!(
        member.terminal.lock().expect("decisions").contains_key(&reply),
        "stale cold reset discarded a recovered mark"
    );
    assert_eq!(
        member.epoch.lock().expect("epoch").as_deref(),
        Some(running.journal.epoch()),
        "stale gap replaced the recovered journal epoch"
    );
    assert!(result.is_err(), "stale gap without a settled reply must stop");
    running.source.hold().await;
    running.server.shutdown().await.expect("stop serve");
}

#[tokio::test]
async fn an_old_gap_cannot_reset_an_owner_recovered_transcript() {
    assert_recovery_survives_old_gap(false).await;
}

#[tokio::test]
async fn an_old_gap_cannot_replace_the_epoch_after_owner_recovery() {
    assert_recovery_survives_old_gap(true).await;
}

mod finish_event {
    #[tokio::test]
    async fn a_turn_that_lost_the_phase_publishes_nothing() {
        super::assert_result_order(false, false).await;
    }

    #[tokio::test]
    async fn a_result_published_first_stands() {
        super::assert_result_order(true, false).await;
    }
}

mod gap_recovery {
    #[tokio::test]
    async fn a_turn_that_lost_the_phase_publishes_nothing() {
        super::assert_result_order(false, true).await;
    }

    #[tokio::test]
    async fn a_result_published_first_stands() {
        super::assert_result_order(true, true).await;
    }
}

fn prompt() -> Command {
    Command::SendPrompt {
        text: "answer".to_owned(),
        mentions: Vec::new(),
        skills: Vec::new(),
        peers: Vec::new(),
        session_mentions: Vec::new(),
    }
}

fn long_answer() -> Vec<ProviderEvent> {
    let mut answer =
        vec![ProviderEvent::TextDelta("x".to_owned()); ganja_core::engine::EVENT_CAPACITY + 32];
    answer.push(ProviderEvent::Finish(FinishReason::Completed));
    answer
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum DebtEnd {
    Cancel,
    Retire,
    Shutdown,
}

#[cfg(unix)]
async fn assert_held_suspend_debt_is_voided(action: DebtEnd) {
    use std::task::Poll;

    let running = Running::new(vec![ganja_testkit::says("first answer")]).await;
    let member = &running.fixture.member;
    let inbox = member.spec.inbox();
    mailbox::write(&inbox, MailboxMessage::new("team-lead", "first turn", record::now_iso8601()))
        .expect("first inbox row");
    {
        let mut runner = std::pin::pin!(member.run_inbox());
        timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| {
                assert!(runner.as_mut().poll(cx).is_pending());
                if member.gate.state().rest > 0 { Poll::Ready(()) } else { Poll::Pending }
            }),
        )
        .await
        .expect("the first turn starts REST after its row was pruned");
        assert!(mailbox::read(&inbox).expect("pruned inbox").valid.is_empty());
        std::fs::remove_file(&inbox).expect("replace drained inbox");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .args(["-m", "600"])
                .arg(&inbox)
                .status()
                .expect("mkfifo")
                .success()
        );

        tokio::time::pause();
        let watchdog = std::time::Instant::now() + Duration::from_secs(3);
        let writer = tokio::select! {
            () = &mut runner => panic!("member exited before its extra read"),
            writer = async {
                loop {
                    if let Ok(sender) = tokio::net::unix::pipe::OpenOptions::new().open_sender(&inbox) {
                        break std::fs::File::from(sender.into_blocking_fd().expect("FIFO writer"));
                    }
                    assert!(std::time::Instant::now() < watchdog, "the extra read never opened the FIFO");
                    tokio::task::yield_now().await;
                }
            } => writer,
        };
        assert_eq!(member.phase(), Phase::Idle);
        assert_eq!(member.terminal.lock().expect("terminal decisions").len(), 1);
        assert_eq!(running.fixture.suspends(), 0, "settlement is held by the extra read");
        let calls_before = running.fixture.provisioner.calls.lock().expect("calls").len();

        let mut request = None;
        match action {
            DebtEnd::Cancel => member.lent.cancel.cancel(),
            DebtEnd::Retire => CloudControl(Arc::clone(member)).retire().await.expect("retired"),
            DebtEnd::Shutdown => {
                assert!(member.inbound.running("read"));
                request =
                    Some(CloudControl(Arc::clone(member)).request_shutdown().expect("confirmed"));
            }
        }
        let runner_completed = if matches!(action, DebtEnd::Shutdown) {
            // Keep the clock held until the native read is observed and the member
            // selects shutdown, so the receipt cannot expire ahead of that choice.
            let watchdog = std::time::Instant::now() + Duration::from_secs(3);
            tokio::select! {
                () = &mut runner => true,
                () = async {
                    while !member.lent.cancel.is_cancelled() {
                        assert!(std::time::Instant::now() < watchdog, "shutdown was not selected");
                        tokio::task::yield_now().await;
                    }
                } => false,
            }
        } else {
            false
        };
        tokio::time::resume();
        if !runner_completed {
            timeout(Duration::from_secs(2), &mut runner).await.expect("member inbox loop returns");
        }
        drop(writer);

        let (expected, phase, worker): (&[&str], _, _) = match action {
            DebtEnd::Cancel => (&[], Phase::Idle, WorkerState::Running),
            DebtEnd::Retire | DebtEnd::Shutdown => {
                (&["kill", "state"], Phase::Gone, WorkerState::Gone)
            }
        };
        assert_eq!(
            &running.fixture.provisioner.calls.lock().expect("calls")[calls_before..],
            expected,
            "the voided debt must not add any suspend or resume call"
        );
        assert_eq!(member.phase(), phase);
        assert_eq!(running.fixture.provisioner.current(&running.fixture.worker), worker);
        if let Some(request) = request {
            assert!(mailbox::read(&member.lent.lead_inbox).expect("lead inbox").valid.iter().any(|row| matches!(row.frame(), Some(Frame::ShutdownApproved(ref approved)) if approved.request_id == request)));
            assert_eq!(member.terminal.lock().expect("terminal decisions").len(), 1);
        }
    }
    running.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancellation_voids_suspend_debt_while_the_extra_read_is_held() {
    assert_held_suspend_debt_is_voided(DebtEnd::Cancel).await;
}

#[cfg(unix)]
#[tokio::test]
async fn retirement_voids_suspend_debt_while_the_extra_read_is_held() {
    assert_held_suspend_debt_is_voided(DebtEnd::Retire).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_selected_from_the_held_extra_read_voids_suspend_debt() {
    assert_held_suspend_debt_is_voided(DebtEnd::Shutdown).await;
}

#[tokio::test]
async fn a_late_prune_dispatches_once_only_after_confirmed_success() {
    for outcome in ["success", "failure", "cancel"] {
        let mut running = Running::new(vec![ganja_testkit::says("answer")]).await;
        let member = Arc::get_mut(&mut running.fixture.member).expect("unique member");
        Arc::get_mut(&mut member.runtime).expect("unique runtime").deadlines.cleanup =
            Duration::from_millis(100);
        let member = &running.fixture.member;
        let inbox = member.spec.inbox();
        mailbox::write(
            &inbox,
            MailboxMessage::new("team-lead", "real prompt", record::now_iso8601()),
        )
        .expect("prompt");
        let (release, holder) = hold_inbox(inbox.clone());
        let runner = tokio::spawn(Arc::clone(member).run());
        wait_local_call(member, "prune").await;
        let prune = member.inbound.watch("prune");
        timeout(delivery::OBSERVATION + delivery::TEST_SCHEDULER_ALLOWANCE, prune.observed("Late"))
            .await
            .expect("the original prune receipt was observed late before release");
        assert_eq!(
            member.inbound.last_sequence(),
            prune.sequence(),
            "a pending prune must not be re-admitted"
        );
        let user_count = || {
            running
                .storage
                .load_transcript(&running.engine.session_id())
                .expect("transcript")
                .iter()
                .filter(|message| message.role == Role::User)
                .count()
        };
        assert_eq!(user_count(), 0, "unconfirmed prune must not dispatch");
        if outcome == "failure" {
            std::fs::rename(&inbox, inbox.with_extension("saved")).expect("preserve inbox");
            std::fs::create_dir(&inbox).expect("force real prune read failure");
        }
        if outcome == "cancel" {
            if timeout(cleanup_budget(member), member.cleanup()).await.is_err() {
                release.send(()).expect("release prune after cleanup timeout");
                holder.join().expect("holder");
                runner.abort();
                panic!("cleanup did not return within its bound while the prune was blocked");
            }
            timeout(Duration::from_secs(2), async {
                while !runner.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cancelled runner returns while prune is blocked");
        }
        release.send(()).expect("release prune");
        holder.join().expect("holder");
        timeout(Duration::from_secs(2), prune.settled()).await.expect("late prune final result");
        if outcome == "failure" {
            timeout(
                runner::POLL + delivery::OBSERVATION + delivery::TEST_SCHEDULER_ALLOWANCE,
                async {
                    while member.inbound.last_read_sequence() <= prune.sequence() {
                        tokio::task::yield_now().await;
                    }
                },
            )
            .await
            .expect("the runner polls again after the failed prune");
            assert_eq!(user_count(), 0, "a failed prune must never dispatch its cached message");
        }
        if outcome == "success" {
            timeout(Duration::from_secs(3), async {
                while member.phase() != Phase::Suspended {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("confirmed late prune dispatches the cached prompt");
            assert_eq!(user_count(), 1);
            assert!(mailbox::read(&inbox).expect("pruned inbox").valid.is_empty());
            timeout(
                runner::POLL + delivery::OBSERVATION + delivery::TEST_SCHEDULER_ALLOWANCE,
                async {
                    while member.inbound.last_read_sequence() <= prune.sequence() {
                        tokio::task::yield_now().await;
                    }
                },
            )
            .await
            .expect("a subsequent read was admitted after the successful prune");
            assert_eq!(user_count(), 1);
        }
        timeout(cleanup_budget(member), member.cleanup())
            .await
            .expect("cleanup did not return within its bound after releasing the prune");
        timeout(Duration::from_secs(2), runner).await.expect("runner returned").expect("runner");
        assert_eq!(user_count(), usize::from(outcome == "success"), "{outcome}");
        running.close().await;
    }
}

#[tokio::test]
async fn a_saved_envelope_is_mailed_once_when_its_finish_arrives_after_the_gap() {
    let reference = Running::new(vec![long_answer()]).await;
    let mut observed = reference.engine.subscribe().await.expect("reference events");
    reference.engine.send(prompt()).await.expect("reference prompt");
    let expected = ganja_testkit::drain(&mut observed).await;
    assert!(matches!(expected.last(), Some(Event::MessageFinished { .. })));
    let pre_finish = expected.len() - 1;
    reference.close().await;

    let (running, blocked) = Running::with_blocker(vec![long_answer()], true).await;
    let mut blocked = blocked.expect("first subscriber blocks publication");
    let mut direct = running.engine.subscribe().await.expect("measure events");
    running.engine.send(prompt()).await.expect("prompt");
    let draining = tokio::spawn(async move { ganja_testkit::drain(&mut direct).await });
    // Free only the measured pre-finish slots; the finish stays backpressured.
    for _ in 0..pre_finish - ganja_core::engine::EVENT_CAPACITY {
        blocked.next().await.expect("pre-finish event");
    }
    let completed = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(message) = running
                .storage
                .load_transcript(&running.engine.session_id())
                .expect("transcript")
                .into_iter()
                .find(|message| message.role == Role::Assistant && message.time.completed.is_some())
            {
                break message;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("saved envelope before finish publication");
    running.source.gap.store(true, Ordering::SeqCst);
    running.fixture.member.wait_for_terminal(None, None, false).await.expect("gap convergence");
    let before = running.mail().await;
    assert_eq!(before.len(), 2, "one final text and one idle notification");
    assert!(before.iter().any(|mail| mail.text.contains("final text may be incomplete")));
    assert!(before.iter().any(|mail| matches!(serde_json::from_str::<Frame>(&mail.text), Ok(Frame::IdleNotification(ref idle)) if idle.idle_reason == Some(IdleReason::Interrupted))));
    assert_eq!(
        running.fixture.member.terminal.lock().expect("decisions").get(&completed.id),
        Some(&None)
    );
    drop(blocked);
    draining.await.expect("drain joined");
    let result = running.fixture.member.wait_for_terminal(None, None, true).await;
    assert_eq!(result, Err("terminal state unavailable"));
    assert_eq!(
        running.fixture.member.terminal.lock().expect("decisions").get(&completed.id),
        Some(&Some(FinishReason::Completed))
    );
    assert_eq!(running.mail().await.len(), before.len(), "retained finish cannot mail twice");
    running.close().await;
}

#[tokio::test]
async fn only_shorter_recovered_text_gets_a_positive_loss_marker() {
    for (prefix, lost) in [("a much longer streamed prefix", true), ("stored", false), ("s", false)]
    {
        let running = Running::new(vec![ganja_testkit::says("stored")]).await;
        let mut events = running.engine.subscribe().await.expect("events");
        running.engine.send(prompt()).await.expect("prompt");
        let events = ganja_testkit::drain(&mut events).await;
        let mut started = events.into_iter().find(|event| matches!(event, Event::MessageStarted { message, .. } if message.role == Role::Assistant)).expect("assistant start");
        let transcript = running
            .storage
            .load_transcript(&running.engine.session_id())
            .expect("stored transcript");
        if let Event::MessageStarted { message, .. } = &mut started {
            *message = transcript
                .into_iter()
                .find(|stored| stored.id == message.id)
                .expect("stored assistant");
            message.time.completed = None;
            for part in &mut message.parts {
                if let PartBody::Text { text } = &mut part.body {
                    *text = prefix.to_owned();
                }
            }
        }
        running
            .source
            .prefix
            .lock()
            .expect("prefix events")
            .push_back(Resumed::Event(Box::new(started)));
        running.source.gap.store(true, Ordering::SeqCst);
        running.fixture.member.wait_for_terminal(None, None, false).await.expect("gap convergence");
        let mail = running.mail().await;
        let text = &mail
            .iter()
            .find(|message| message.text.contains("final text may be incomplete"))
            .expect("gap mail")
            .text;
        assert!(text.starts_with("stored"), "mail uses storage, never a stitched prefix");
        assert_eq!(text.contains("text lost"), lost);
        assert!(!text.contains("much longer"), "missing text is never synthesized");
        assert_eq!(mail.len(), 2);
        running.close().await;
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn text_loss_evidence_survives_a_terminal_reconciliation_timeout() {
    let running = Running::new(vec![ganja_testkit::says("stored")]).await;
    let fault = ganja_core::session::CompletedEnvelopeFailure::new(running.engine.session_id());
    let mut events = running.engine.subscribe().await.expect("events");
    running.engine.send(prompt()).await.expect("prompt");
    let events = ganja_testkit::drain(&mut events).await;
    let mut started = events.into_iter().find(|event| matches!(event, Event::MessageStarted { message, .. } if message.role == Role::Assistant)).expect("assistant start");
    let transcript =
        running.storage.load_transcript(&running.engine.session_id()).expect("transcript");
    if let Event::MessageStarted { message, .. } = &mut started {
        *message = transcript
            .into_iter()
            .find(|stored| stored.id == message.id)
            .expect("stored assistant");
        for part in &mut message.parts {
            if let PartBody::Text { text } = &mut part.body {
                *text = "a much longer streamed prefix".to_owned();
            }
        }
    }
    running
        .source
        .prefix
        .lock()
        .expect("prefix events")
        .push_back(Resumed::Event(Box::new(started)));
    running.source.gap.store(true, Ordering::SeqCst);
    assert_eq!(
        running.fixture.member.wait_for_terminal(None, None, false).await,
        Err("terminal state unavailable")
    );
    assert!(!running.fixture.member.observed_text.lock().expect("byte counts").is_empty());
    running.fixture.member.set_phase(Phase::RecoveryRequired);
    CloudControl(running.fixture.member.clone())
        .resume_for_inspection()
        .await
        .expect("explicit continuation");
    let mail = running.mail().await;
    assert_eq!(mail.len(), 2);
    let text = &mail
        .iter()
        .find(|message| message.text.contains("final text may be incomplete"))
        .expect("gap mail")
        .text;
    assert!(text.starts_with("stored"));
    assert!(text.contains("text lost"));
    assert!(!text.contains("longer streamed"));
    drop(fault);
    running.close().await;
}

#[tokio::test]
async fn a_new_epoch_converges_to_the_same_idle_transcript() {
    let running = Running::new(vec![ganja_testkit::says("persisted answer")]).await;
    let mut events = running.engine.subscribe().await.expect("events");
    running.engine.send(prompt()).await.expect("prompt");
    ganja_testkit::drain(&mut events).await;
    let before = running.storage.load_transcript(&running.engine.session_id()).expect("before");
    let epoch = running.journal.epoch().to_owned();
    let running = running.restart().await;
    assert_ne!(running.journal.epoch(), epoch);
    running.fixture.member.wait_for_terminal(None, None, false).await.expect("cold convergence");
    let after = running.storage.load_transcript(&running.engine.session_id()).expect("after");
    assert_eq!(before, after);
    assert_eq!(running.mail().await.len(), 2);
    assert!(
        running
            .mail()
            .await
            .iter()
            .any(|message| message.text.contains("final text may be incomplete"))
    );
    running.close().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_new_epoch_interrupts_a_stored_turn_without_a_completed_envelope() {
    let running = Running::new(vec![ganja_testkit::says("interrupted answer")]).await;
    let fault = ganja_core::session::CompletedEnvelopeFailure::new(running.engine.session_id());
    let mut events = running.engine.subscribe().await.expect("events");
    running.engine.send(prompt()).await.expect("prompt");
    ganja_testkit::drain(&mut events).await;
    let running = running.restart().await;
    running
        .fixture
        .member
        .wait_for_terminal(None, None, false)
        .await
        .expect("cold interrupted turn");
    assert_eq!(running.mail().await.len(), 2);
    assert!(running.mail().await.iter().any(|message| matches!(serde_json::from_str::<Frame>(&message.text), Ok(Frame::IdleNotification(ref idle)) if idle.idle_reason == Some(IdleReason::Interrupted))));
    assert_eq!(running.fixture.member.terminal.lock().expect("decisions").len(), 1);
    drop(fault);
    running.close().await;
}

#[tokio::test]
async fn an_owner_reported_revert_invalidates_before_any_explicit_resume() {
    let running = Running::new(vec![ganja_testkit::says("old answer")]).await;
    running.fixture.member.turn("team-lead", "first request").await.expect("first turn");
    assert_eq!(running.mail().await.len(), 2);
    assert!(!running.fixture.member.terminal.lock().expect("decisions").is_empty());
    let control = CloudControl(running.fixture.member.clone());
    running.fixture.provisioner.owner_recover(&running.fixture.worker);
    control.report_external_revert().await;
    assert_eq!(control.phase(), Phase::Suspended);
    assert!(running.source.cursor().await.is_none(), "held checkpoint cursor was invalidated");
    assert!(running.fixture.member.terminal.lock().expect("decisions").is_empty());
    assert_eq!(
        running.mail().await.len(),
        2,
        "reporting a revert must not resume or mail automatically"
    );
    assert!(!running.fixture.member.gate.state().stream_open);
    assert!(!running.fixture.member.gate.state().rest_open);
    control.resume_for_inspection().await.expect("explicit resume");
    assert_eq!(running.mail().await.len(), 4, "the new history gets its own conservative decision");
    assert_eq!(control.phase(), Phase::Idle);
    running.close().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_failed_envelope_with_a_pre_gap_finish_requires_bounded_recovery() {
    let running = Running::new(vec![ganja_testkit::says("complete text")]).await;
    let fault = ganja_core::session::CompletedEnvelopeFailure::new(running.engine.session_id());
    let mut direct = running.engine.subscribe().await.expect("events");
    running.engine.send(prompt()).await.expect("prompt");
    let events = ganja_testkit::drain(&mut direct).await;
    let id = events
        .iter()
        .find_map(|event| match event {
            Event::MessageFinished { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .expect("finish");
    timeout(Duration::from_secs(1), async {
        while running
            .journal
            .head()
            .rsplit_once('-')
            .expect("head")
            .1
            .parse::<usize>()
            .expect("sequence")
            < events.len()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("journal consumed finish");
    let stored = running.storage.load_transcript(&running.engine.session_id()).expect("store");
    assert!(
        stored.iter().find(|message| message.id == id).expect("assistant").time.completed.is_none()
    );
    running.source.gap.store(true, Ordering::SeqCst);
    assert_eq!(
        running.fixture.member.wait_for_terminal(None, None, false).await,
        Err("terminal state unavailable")
    );
    assert!(
        running.mail().await.is_empty(),
        "no success or idle claim from an incomplete envelope"
    );
    assert!(running.fixture.member.terminal.lock().expect("decisions").is_empty());
    drop(fault);
    running.close().await;
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn a_missing_finish_mails_once_and_only_an_explicit_message_continues() {
    let running = Running::new(vec![
        ganja_testkit::says("first answer"),
        ganja_testkit::says("second answer"),
    ])
    .await;
    let fault = ganja_core::session::CompletedEnvelopeFailure::new(running.engine.session_id());
    running.source.gap_after_finish.store(true, Ordering::SeqCst);
    let member = running.fixture.member.clone();
    let task = tokio::spawn(member.clone().run());
    let send = |text: &str| {
        mailbox::write(
            &member.spec.inbox(),
            MailboxMessage::new("team-lead", text, record::now_iso8601()),
        )
        .expect("inbox write");
    };
    send("first request");
    timeout(Duration::from_secs(4), async {
        loop {
            if member.phase() == Phase::RecoveryRequired && running.mail().await.len() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bounded recovery notice");
    assert!(running.mail().await[0].text.contains("terminal state unavailable"));
    assert_eq!(
        running
            .storage
            .load_transcript(&running.engine.session_id())
            .expect("transcript")
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        1,
        "the uncertain prompt is never resent"
    );
    assert_eq!(running.fixture.suspends(), 0, "recovery cannot claim an idle boundary");
    drop(fault);
    send("continue explicitly");
    timeout(Duration::from_secs(4), async {
        loop {
            if member.phase() == Phase::Suspended && running.mail().await.len() == 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("owner continuation completes both decisions");
    let mail = running.mail().await;
    assert_eq!(
        mail.iter().filter(|message| message.text.contains("terminal state unavailable")).count(),
        1
    );
    assert_eq!(
        mail.iter().filter(|message| message.text.contains("final text may be incomplete")).count(),
        1
    );
    assert_eq!(
        running
            .storage
            .load_transcript(&running.engine.session_id())
            .expect("transcript")
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        2
    );
    member.lent.cancel.cancel();
    task.await.expect("member loop joined");
    running.close().await;
}
