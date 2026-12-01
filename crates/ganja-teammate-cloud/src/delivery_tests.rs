use super::*;

#[test]
fn serialized_mail_size_matches_the_encoded_bytes() {
    for text in ["quotes \" and slash \\", "control \n\r\t\u{0001}", "日本語 🌿", ""] {
        let envelope = message(text);
        let path = PathBuf::from("inbox");
        let expected =
            path.as_os_str().len() + serde_json::to_vec(&envelope).expect("encode").len();
        assert_eq!(Payload::Write { path, envelope: Box::new(envelope) }.bytes(), expected);
    }
}

#[test]
fn mail_at_the_byte_limit_is_admitted_but_one_byte_over_is_refused() {
    let lane = Lane::on(Service::start());
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("inbox");
    let base = message("");
    let overhead = path.as_os_str().len() + serde_json::to_vec(&base).expect("encode").len();
    let mut envelope = base;
    envelope.text = "x".repeat(PAYLOAD_CAPACITY - overhead);
    let exact = Payload::Write { path: path.clone(), envelope: Box::new(envelope.clone()) };
    assert_eq!(exact.bytes(), PAYLOAD_CAPACITY);
    let receipt = lane.submit(exact).expect("at limit");
    envelope.text.push('x');
    let over = Payload::Write { path, envelope: Box::new(envelope) };
    assert_eq!(over.bytes(), PAYLOAD_CAPACITY + 1);
    assert_eq!(lane.submit(over).unwrap_err(), DropReason::Oversize);
    drop(receipt);
}

#[test]
fn missing_test_observations_do_not_poison_the_delivery_service() {
    let service = Service::start();
    for observation in ["kind", "sequence", "last sequence", "last read sequence"] {
        let lane = Lane::on(Arc::clone(&service));
        lane.seal();
        let failure = std::panic::catch_unwind(|| match observation {
            "kind" => {
                let _ = lane.watch("write");
            }
            "sequence" => {
                let _ = lane.watch_sequence(42);
            }
            "last sequence" => {
                let _ = lane.last_sequence();
            }
            "last read sequence" => {
                let _ = lane.last_read_sequence();
            }
            _ => unreachable!("the observation list is exhaustive"),
        });
        assert!(failure.is_err(), "missing {observation} must fail its lookup");
        assert!(!service.state.is_poisoned(), "missing {observation} poisoned the service mutex");
        assert_eq!(lane.global_counts(), (0, 0, 0));
        assert_eq!(lane.outstanding(), 0);
        assert!(!lane.running("write"));
    }
}

#[test]
fn partial_native_thread_startup_refuses_further_admission() {
    for failure in 0..=WORKERS {
        let lane = Lane::on(Service::start_with_failure(Some(failure)));
        assert_eq!(
            lane.submit(Payload::Read { path: PathBuf::from("unused") }).unwrap_err(),
            DropReason::Unavailable
        );
        assert_eq!(lane.outstanding(), 0);
    }
}

#[test]
fn failed_startup_does_not_retain_departed_lanes() {
    for failure in 0..=WORKERS {
        let service = Service::start_with_failure(Some(failure));
        for _ in 0..128 {
            let inbound = Lane::on(Arc::clone(&service));
            let outbound = Lane::on(Arc::clone(&service));
            drop((inbound, outbound));
        }
        assert!(
            service.state.lock().expect("service state").lanes.is_empty(),
            "failed startup at thread {failure} retained closed empty lanes"
        );
    }
}

#[tokio::test]
async fn a_detached_queued_notification_records_its_late_terminal_outcome() {
    for failed in [false, true] {
        let service = Service::start();
        let home = tempfile::tempdir().expect("home");
        let lanes: Vec<_> = (0..=WORKERS).map(|_| Lane::on(Arc::clone(&service))).collect();
        let mut holders = Vec::new();
        let mut heads = Vec::new();
        for (index, lane) in lanes.iter().take(WORKERS).enumerate() {
            let path = home.path().join(format!("held-{index}"));
            mailbox::seed(&path).expect("seed held inbox");
            holders.push(hold(path.clone()));
            let head = lane
                .submit(Payload::Write { path, envelope: Box::new(message("head")) })
                .expect("head admitted");
            started(&head).await;
            heads.push(head);
        }
        let path = home.path().join("queued");
        if failed {
            std::fs::create_dir(&path).expect("real write failure");
        }
        let mut notice = lanes[WORKERS]
            .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("notice")) })
            .expect("queued notice");
        let watch = JobWatch(Arc::clone(&notice.cell));
        assert!(matches!(notice.observe(FINAL_OBSERVATION).await, Observation::PendingQueued));
        notice.detach();
        let (release, holder) = holders.pop().expect("one occupied worker");
        release.send(()).expect("release one worker before expiry");
        holder.join().expect("holder");
        tokio::time::timeout(EXPIRY + FINAL_OBSERVATION + Duration::from_secs(2), watch.settled())
            .await
            .expect("queued notice has a terminal result");
        let trace = watch.snapshot();
        for (release, holder) in holders {
            release.send(()).expect("release remaining worker");
            holder.join().expect("holder");
        }
        assert_eq!(trace.observation, Some("PendingQueued"));
        assert_eq!(trace.outcome, Some(if failed { "LateFailed" } else { "LateSucceeded" }));
        assert!(trace.admitted < trace.started.expect("notice started"));
        assert!(trace.started < trace.completed);
        if !failed {
            assert_eq!(mailbox::read(&path).expect("written notice").valid[0].text, "notice");
        }
        drop(heads);
    }
}

#[tokio::test]
async fn unconsumed_results_hold_the_per_member_limit() {
    let lane = Lane::on(Service::start());
    let home = tempfile::tempdir().expect("home");
    let mut receipts = Vec::new();
    for _ in 0..LANE_CAPACITY {
        receipts.push(
            lane.submit(Payload::Read { path: home.path().join("missing") }).expect("admitted"),
        );
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !receipts
            .iter()
            .all(|receipt| matches!(*receipt.cell.status.lock().expect("status"), Status::Final(_)))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all reads finish");
    assert_eq!(lane.outstanding(), LANE_CAPACITY);
    assert_eq!(
        lane.submit(Payload::Read { path: home.path().join("missing") }).unwrap_err(),
        DropReason::Full
    );
    receipts.pop();
    lane.submit(Payload::Read { path: home.path().join("missing") })
        .expect("dropped receipt releases credit");
}

fn message(text: &str) -> MailboxMessage {
    MailboxMessage::new("sender", text, ganja_team::record::now_iso8601())
}

#[tokio::test]
async fn a_blocked_final_wait_has_one_total_budget() {
    use futures::FutureExt as _;

    let lane = Lane::on(Service::start());
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("inbox");
    mailbox::seed(&path).expect("inbox");
    let (release, holder) = hold(path.clone());
    let mut receipt = lane
        .submit(Payload::Write { path, envelope: Box::new(message("blocked")) })
        .expect("write admitted");
    started(&receipt).await;
    let budget = EXPIRY + FINAL_OBSERVATION + TEST_SCHEDULER_ALLOWANCE;
    let result = tokio::time::timeout(
        budget + TEST_SCHEDULER_ALLOWANCE,
        std::panic::AssertUnwindSafe(final_value(&mut receipt)).catch_unwind(),
    )
    .await;
    release.send(()).expect("release blocked write");
    holder.join().expect("holder");
    assert!(
        matches!(result, Ok(Err(_))),
        "the helper must fail at its total deadline, not rely on an outer test timeout"
    );
}

async fn final_value(receipt: &mut Receipt) -> Value {
    tokio::time::timeout(EXPIRY + FINAL_OBSERVATION + TEST_SCHEDULER_ALLOWANCE, async {
        loop {
            if let Observation::Final(value) = receipt.observe(OBSERVATION).await {
                return value;
            }
        }
    })
    .await
    .expect("delivery final result exceeded its total budget")
}

async fn started(receipt: &Receipt) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if matches!(*receipt.cell.status.lock().expect("status"), Status::Running) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("native operation starts");
}

fn hold(path: PathBuf) -> (mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (ready, ready_rx) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let holder = thread::spawn(move || {
        let _held = ganja_team::lock::acquire(&path).expect("real inbox lock");
        ready.send(()).expect("ready");
        release_rx.recv().expect("release");
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).expect("holder ready");
    (release, holder)
}

#[tokio::test]
async fn notification_delivery_preserves_member_order_and_has_a_bound() {
    let service = Service::start();
    let home = tempfile::tempdir().expect("home");
    let lanes: Vec<_> = (0..8).map(|_| Lane::on(Arc::clone(&service))).collect();
    let mut held = Vec::new();
    let mut heads = Vec::new();
    for (index, lane) in lanes.iter().take(WORKERS).enumerate() {
        let path = home.path().join(format!("{index}.json"));
        mailbox::seed(&path).expect("seed");
        held.push(hold(path.clone()));
        let receipt = lane
            .submit(Payload::Write { path, envelope: Box::new(message("head")) })
            .expect("head admitted");
        started(&receipt).await;
        heads.push(receipt);
    }
    let expired_prune_path = home.path().join("expired-prune.json");
    let retained = message("a queued prune must leave this intact");
    mailbox::write(&expired_prune_path, retained.clone()).expect("seed prune candidate");
    let mut queued = Vec::new();
    for (index, lane) in lanes.iter().enumerate() {
        for number in heads.get(index).map_or(0, |_| 1)..LANE_CAPACITY {
            let payload = if index == WORKERS && number == 0 {
                Payload::prune(expired_prune_path.clone(), std::slice::from_ref(&retained))
            } else {
                Payload::Write {
                    path: home.path().join(format!("{index}.json")),
                    envelope: Box::new(message(&number.to_string())),
                }
            };
            queued.push(lane.submit(payload).expect("credit"));
        }
    }
    let overflow = Lane::on(Arc::clone(&service));
    assert_eq!(service.state.lock().expect("state").credits.len(), CAPACITY);
    assert_eq!(
        overflow.submit(Payload::Read { path: home.path().join("other") }).unwrap_err(),
        DropReason::Full,
        "the global cap includes jobs in every lane"
    );
    assert_eq!(
        lanes[0].submit(Payload::Read { path: home.path().join("other") }).unwrap_err(),
        DropReason::Full
    );
    assert_eq!(
        lanes[0]
            .submit(Payload::Write {
                path: home.path().join("other"),
                envelope: Box::new(message(&"x".repeat(PAYLOAD_CAPACITY)))
            })
            .unwrap_err(),
        DropReason::Oversize
    );
    assert!(matches!(heads[0].observe(Duration::ZERO).await, Observation::Late));
    assert!(matches!(queued[0].observe(Duration::ZERO).await, Observation::PendingQueued));
    tokio::time::timeout(EXPIRY + TEST_SCHEDULER_ALLOWANCE, async {
        for receipt in &queued {
            JobWatch(Arc::clone(&receipt.cell)).settled().await;
        }
    })
    .await
    .expect("queued jobs report terminal expiry within their total budget");
    assert!(queued.iter().all(|receipt| matches!(
        *receipt.cell.status.lock().expect("status"),
        Status::Final(Some(Value::Dropped(DropReason::Expired)))
    )));
    assert_eq!(
        overflow.submit(Payload::Read { path: home.path().join("other") }).unwrap_err(),
        DropReason::Full,
        "unconsumed expired receipts retain credit"
    );
    for receipt in &mut queued {
        assert!(matches!(final_value(receipt).await, Value::Dropped(DropReason::Expired)));
    }
    let mut available = lanes[7]
        .submit(Payload::Read { path: home.path().join("missing") })
        .expect("consumed receipts release credit");
    assert!(matches!(available.observe(Duration::ZERO).await, Observation::PendingQueued));
    for (release, holder) in held {
        release.send(()).expect("release");
        holder.join().expect("holder");
    }
    for receipt in &mut heads {
        assert!(matches!(final_value(receipt).await, Value::Write(Ok(_))));
    }
    assert!(matches!(final_value(&mut available).await, Value::Read(_)));
    let remaining = mailbox::read(&expired_prune_path).expect("expired prune inbox").valid;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].text, retained.text);
    for index in 0..WORKERS {
        assert_eq!(
            mailbox::read(&home.path().join(format!("{index}.json"))).expect("read").valid.len(),
            1,
            "expired followers cannot overtake the late head"
        );
    }
    drop((lanes, overflow));
    tokio::time::timeout(Duration::from_secs(2), async {
        while !service.state.lock().expect("state").lanes.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("closed empty lanes are removed");
    for _ in 0..128 {
        let inbound = Lane::on(Arc::clone(&service));
        let outbound = Lane::on(Arc::clone(&service));
        inbound.seal();
        outbound.seal();
        assert!(service.state.lock().expect("state").lanes.is_empty());
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while !service.state.lock().expect("state").lanes.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("repeated retirements leave no lane history");
}

#[tokio::test]
async fn successful_followers_preserve_admission_order_across_a_dropped_gap() {
    let lane = Lane::on(Service::start());
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("inbox");
    mailbox::seed(&path).expect("inbox");
    let (release, holder) = hold(path.clone());
    let mut head = lane
        .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("head")) })
        .expect("head admitted");
    started(&head).await;
    let mut first = lane
        .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("first")) })
        .expect("first follower");
    let gap = lane
        .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("dropped")) })
        .expect("cancelled gap");
    let gap_watch = JobWatch(Arc::clone(&gap.cell));
    drop(gap);
    let mut second = lane
        .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("second")) })
        .expect("second follower");
    let watches = [
        JobWatch(Arc::clone(&head.cell)),
        JobWatch(Arc::clone(&first.cell)),
        JobWatch(Arc::clone(&second.cell)),
    ];
    assert!(watches[1].snapshot().started.is_none());
    assert!(watches[2].snapshot().started.is_none());
    assert!(watches[0].sequence() < watches[1].sequence());
    assert!(watches[1].sequence() < gap_watch.sequence());
    assert!(gap_watch.sequence() < watches[2].sequence());
    release.send(()).expect("release head before queued expiry");
    holder.join().expect("holder");
    for receipt in [&mut head, &mut first, &mut second] {
        assert!(matches!(final_value(receipt).await, Value::Write(Ok(_))));
    }
    let traces = watches.map(|watch| watch.snapshot());
    for trace in traces {
        assert!(trace.admitted < trace.started.expect("write started"));
        assert!(trace.started < trace.completed);
        assert!(matches!(trace.outcome, Some("Delivered" | "LateSucceeded")));
    }
    for pair in traces.windows(2) {
        assert!(pair[0].admitted < pair[1].admitted);
        assert!(
            pair[0].completed < pair[1].started,
            "a follower started before its predecessor completed"
        );
    }
    let gap_trace = gap_watch.snapshot();
    assert_eq!(gap_trace.outcome, Some("Dropped"));
    assert!(gap_trace.started.is_none(), "the cancelled gap must never execute");
    assert!(traces[1].admitted < gap_trace.admitted && gap_trace.admitted < traces[2].admitted);
    let texts: Vec<_> = mailbox::read(&path)
        .expect("delivered inbox")
        .valid
        .into_iter()
        .map(|message| message.text)
        .collect();
    assert_eq!(texts, ["head", "first", "second"]);
}

#[tokio::test]
async fn a_late_lane_head_cannot_be_overtaken_while_other_workers_are_available() {
    let service = Service::start();
    let lane = Lane::on(Arc::clone(&service));
    let independent = Lane::on(service);
    let home = tempfile::tempdir().expect("home");
    let blocked = home.path().join("blocked");
    mailbox::seed(&blocked).expect("blocked inbox");
    let (release, holder) = hold(blocked.clone());
    let mut head = lane
        .submit(Payload::Write { path: blocked, envelope: Box::new(message("first")) })
        .expect("head");
    started(&head).await;
    assert!(matches!(head.observe(Duration::ZERO).await, Observation::Late));
    let follower_path = home.path().join("follower");
    let mut follower = lane
        .submit(Payload::Write {
            path: follower_path.clone(),
            envelope: Box::new(message("second")),
        })
        .expect("follower");
    let mut other = independent
        .submit(Payload::Read { path: home.path().join("missing") })
        .expect("independent read");
    assert!(
        matches!(final_value(&mut other).await, Value::Read(Ok(_))),
        "another worker can execute"
    );
    assert!(
        matches!(follower.observe(Duration::ZERO).await, Observation::PendingQueued),
        "the late head still serializes this lane"
    );
    assert!(matches!(final_value(&mut follower).await, Value::Dropped(DropReason::Expired)));
    assert!(!follower_path.exists(), "an expired follower never started");
    release.send(()).expect("release head");
    holder.join().expect("holder");
    assert!(matches!(final_value(&mut head).await, Value::Write(Ok(_))));
    let mut third = lane
        .submit(Payload::Write {
            path: follower_path.clone(),
            envelope: Box::new(message("third")),
        })
        .expect("next eligible job");
    assert!(
        third.cell.sequence > follower.cell.sequence && follower.cell.sequence > head.cell.sequence
    );
    assert!(matches!(final_value(&mut third).await, Value::Write(Ok(_))));
    assert_eq!(mailbox::read(&follower_path).expect("follower inbox").valid[0].text, "third");
}

#[tokio::test]
async fn consumed_results_and_dropped_receipts_release_their_admission_credit() {
    let service = Service::start();
    let lane = Lane::on(Arc::clone(&service));
    let home = tempfile::tempdir().expect("home");
    let mut consumed = Vec::new();
    for _ in 0..32 {
        let mut receipt =
            lane.submit(Payload::Read { path: home.path().join("missing") }).expect("admitted");
        assert!(matches!(final_value(&mut receipt).await, Value::Read(_)));
        consumed.push(receipt);
    }
    assert_eq!(lane.outstanding(), 0);
    lane.seal();
    assert_eq!(
        lane.submit(Payload::Read { path: home.path().join("missing") }).unwrap_err(),
        DropReason::Closed
    );
}

#[tokio::test]
async fn a_cancelled_queued_prune_never_starts_after_its_predecessor() {
    let service = Service::start();
    let lane = Lane::on(service);
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("inbox");
    let envelope = message("keep me");
    mailbox::write(&path, envelope.clone()).expect("seed message");
    let (release, holder) = hold(path.clone());
    let mut head = lane
        .submit(Payload::Write { path: path.clone(), envelope: Box::new(message("head")) })
        .expect("head");
    started(&head).await;
    let prune = lane.submit(Payload::prune(path.clone(), &[envelope])).expect("prune");
    let cell = Arc::clone(&prune.cell);
    drop(prune);
    release.send(()).expect("release");
    holder.join().expect("holder");
    assert!(matches!(final_value(&mut head).await, Value::Write(Ok(_))));
    assert!(matches!(
        *cell.status.lock().expect("status"),
        Status::Final(Some(Value::Dropped(DropReason::Cancelled)))
    ));
    assert_eq!(mailbox::read(&path).expect("read").valid.len(), 2);
}
