use std::time::Duration;

use super::*;

#[tokio::test]
async fn a_held_state_read_returns_its_sample_after_the_worker_changes() {
    let endpoint = Endpoint {
        base_url: "http://127.0.0.1:1".to_owned(),
        headers: Default::default(),
        username: "ganja".to_owned(),
        password: "test-password".into(),
    };
    let provisioner = FakeProvisioner::from_endpoint(endpoint.clone());
    let worker = Worker { handle: WorkerHandle::new("worker"), endpoint };
    provisioner
        .control
        .lock()
        .expect("fake control lock")
        .workers
        .insert(worker.handle.as_str().to_owned(), WorkerState::Running);

    let (sampled, release) = provisioner.hold_next_state_sample();
    let read = {
        let provisioner = provisioner.clone();
        let worker = worker.clone();
        tokio::spawn(async move { provisioner.state(&worker).await })
    };
    tokio::time::timeout(Duration::from_secs(5), sampled.notified()).await.expect("state sampled");
    provisioner.crash(&worker);
    assert!(!read.is_finished(), "sampled read must wait for release");
    release.notify_one();
    assert_eq!(read.await.expect("read task").expect("state read"), WorkerState::Running);
    assert_eq!(provisioner.current(&worker), WorkerState::Crashed);
}

#[tokio::test]
async fn cancelling_a_sampled_read_does_not_hold_the_next_read() {
    let endpoint = Endpoint {
        base_url: "http://127.0.0.1:1".to_owned(),
        headers: Default::default(),
        username: "ganja".to_owned(),
        password: "test-password".into(),
    };
    let provisioner = FakeProvisioner::from_endpoint(endpoint.clone());
    let worker = Worker { handle: WorkerHandle::new("worker"), endpoint };
    let (sampled, _release) = provisioner.hold_next_state_sample();
    let read = {
        let provisioner = provisioner.clone();
        let worker = worker.clone();
        tokio::spawn(async move { provisioner.state(&worker).await })
    };
    tokio::time::timeout(Duration::from_secs(5), sampled.notified()).await.expect("state sampled");
    read.abort();
    assert!(read.await.expect_err("read cancelled").is_cancelled());
    let next = tokio::time::timeout(Duration::from_secs(5), provisioner.state(&worker))
        .await
        .expect("next read must not wait")
        .expect("state read");
    assert_eq!(next, WorkerState::Gone);
}
