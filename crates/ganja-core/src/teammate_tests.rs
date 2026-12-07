use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ganja_team::{MemberName, TeamName, TeamsRoot, mailbox};

use super::{
    Delivery, Exited, InProcess, Lent, MemberBackend, PaneFate, SpawnRequest, SpawnSpec, Spawned,
    Surface, TEAMS_DIR, TeammateBackend, TeammateRegistry, Unsupported, claude_root_under,
    last_words_inline, session_team,
};
use crate::Storage;
use crate::permission::Permissions;
use crate::provider::FakeProvider;
use crate::tool::Registry as Tools;

#[test]
fn cloud_is_a_named_backend_with_no_foreign_cli_posture() {
    assert_eq!(super::parse_backend("cloud").expect("cloud backend"), MemberBackend::Cloud);
    assert_eq!(super::backend_name(MemberBackend::Cloud), "cloud");
    assert!(super::BACKENDS.contains(&"cloud"));
    assert_eq!(super::posture_line(MemberBackend::Cloud), None);
}

/// Why [`Never`] refuses.
pub(crate) const NEVER: &str = "this door spawns nothing";

/// A backend that spawns nothing at all, refusing in its own sentence and
/// answering for whichever surface it was built as.
///
/// A fixture rather than a real pane backend, because a real one spawns:
/// a test that leaned on `GanjaPane` refusing would split a pane into
/// whichever tmux session the developer happens to be sitting in the day
/// its body lands.
#[derive(Debug)]
pub(crate) struct Never(pub(crate) MemberBackend);

#[async_trait::async_trait]
impl TeammateBackend for Never {
    fn backend(&self) -> MemberBackend {
        self.0
    }

    async fn spawn(&self, _spec: &SpawnSpec, _lent: Lent) -> Result<Arc<dyn Spawned>, Unsupported> {
        Err(Unsupported { backend: self.0, reason: NEVER.to_owned() })
    }

    // Never seeded, since nothing is ever spawned; the native words, so a
    // test that reads them reads a real preamble and not a placeholder.
    fn preamble(&self, spec: &SpawnSpec) -> String {
        crate::teammate::preamble::native(crate::teammate::preamble::Names::of(spec), &spec.prompt)
    }

    fn delivery(&self) -> Delivery {
        Delivery::FireAndForget
    }
}

/// An empty registry over a tree that goes away with `home`.
pub(crate) fn registry(home: &Path) -> Arc<TeammateRegistry> {
    Arc::new(TeammateRegistry::new(
        TeamsRoot::new(home.join("teams")),
        TeamName::parse("session-abcd1234").expect("a team name"),
        "01998ad0-0000-7000-8000-000000000000",
        home,
    ))
}

/// A backend that really starts a teammate, over a store under `home`.
pub(crate) fn in_process(home: &Path) -> Arc<dyn TeammateBackend> {
    Arc::new(InProcess::new(
        Arc::new(FakeProvider::new("on it", Duration::ZERO)),
        Arc::new(Tools::new(Vec::new())),
        Storage::open(home.join("storage")),
        |_| Permissions::default(),
    ))
}

/// A spawn asking for `name` on `backend`, at its dullest.
pub(crate) fn request(name: &str, backend: MemberBackend, home: &Path) -> SpawnRequest {
    SpawnRequest {
        name: name.to_owned(),
        backend,
        agent_type: "general".to_owned(),
        model: "recorder-model".to_owned(),
        color: None,
        prompt: "hold the fort".to_owned(),
        cwd: home.to_path_buf(),
        plan_mode_required: false,
    }
}

/// What the registry is still holding names for.
fn reserved(registry: &TeammateRegistry) -> BTreeSet<String> {
    registry.reserved.lock().expect("the reserved names are never poisoned").clone()
}

/// **D543**: "leads nobody" is the live state a session's teamless
/// posture and its `send_message` description are read off, so it has to
/// follow a spawn and a retire — and it follows the **member map**, not
/// the alive-filtered view a roster is rendered from, so the window
/// between a teammate's exit and its retirement is not a team that
/// briefly ends.
#[tokio::test]
async fn leading_nobody_follows_a_spawn_and_a_retire() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    assert!(registry.leads_nobody(), "a registry nobody has joined holds no members");

    registry
        .spawn(in_process(home.path()), request("worker", MemberBackend::InProcess, home.path()))
        .await
        .expect("a teammate joins");
    assert!(!registry.leads_nobody(), "a member in the map is a team of somebody");

    assert!(registry.retire("worker").await.expect("the retire lands"), "the member was there");
    assert!(registry.leads_nobody(), "the last retire leaves this session leading nobody again");
}

/// **A name a completed spawn took is claimed for good.**
///
/// The defect this answers is a stale snapshot rather than a lost lock:
/// [`TeammateRegistry::claim`] compares against a `taken()` view read
/// before its own await, so a spawn that *began and finished* inside that
/// window is in neither that view nor — if a spent name were released — the
/// reservation set. The next claimer would then resolve to the same name
/// and its `start` would evict a teammate that is already running, which is
/// exactly the orphan the reservation exists to prevent.
///
/// Read off the set directly, and deliberately: staging that interleave
/// through the public door would need one claimer's task to be woken and
/// then starved for the whole of another spawn, which no scheduler here
/// promises. The property that closes the window is that the set never
/// shrinks on success, and that is a fact this can assert without a race.
/// `two_spawns_of_one_name_at_once_get_two_teammates` covers the
/// overlapping-spawn half through the door itself.
#[tokio::test]
async fn a_name_a_completed_spawn_took_stays_claimed() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());

    let started = registry
        .spawn(in_process(home.path()), request("worker", MemberBackend::InProcess, home.path()))
        .await
        .expect("a teammate joins");
    assert_eq!(started.name.as_str(), "worker");

    assert!(
        reserved(&registry).contains("worker"),
        "a spent name given back is a name a stale claimer would take"
    );

    registry.shutdown().await;
    assert!(
        reserved(&registry).contains("worker"),
        "and a teammate that has been shut down still holds the name it \
             ran under: its transcript and its member record both still say so"
    );
}

#[tokio::test]
async fn a_name_whose_spawn_succeeded_is_not_given_to_another_spawn() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    let backend = in_process(home.path());
    let start = || {
        registry.spawn(backend.clone(), request("worker", MemberBackend::InProcess, home.path()))
    };
    let first = start().await.expect("first member joins");
    assert!(registry.retire(first.name.as_str()).await.expect("first member retires"));
    let next = start().await.expect("another member joins");
    assert_ne!(first.name, next.name);
    registry.shutdown().await;
}

/// A refused spawn's name is free again, because nothing was registered
/// under it: there is no member for a later teammate of that name to evict,
/// and holding it would refuse a name for no reason anybody could see.
#[tokio::test]
async fn a_name_a_refused_spawn_never_spent_is_free_again() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());

    let refused = registry
        .spawn(
            Arc::new(Never(MemberBackend::Ganja)),
            request("worker", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect_err("this backend spawns nothing");
    assert!(
        refused.to_string().contains(NEVER),
        "refused by the backend, not before it: {refused}"
    );

    assert!(
        reserved(&registry).is_empty(),
        "a spawn that started nothing kept a name nobody can use"
    );
}

/// The invariant [`TeammateRegistry::view`] promises and `ganja-tool`'s
/// roster reads: the lead is the first row and the only one with
/// `is_lead`, before a spawn and after one, and a fresh registry's ring
/// is empty.
#[tokio::test]
async fn the_view_starts_at_the_lead_and_no_other_row_ever_leads() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());

    let fresh = registry.view();
    assert_eq!(fresh.team, "session-abcd1234");
    assert_eq!(fresh.lead, "team-lead");
    assert_eq!(fresh.members.len(), 1, "the lead and nobody else");
    assert!(fresh.members[0].is_lead);
    assert_eq!(fresh.members[0].name, "team-lead");
    assert!(fresh.members[0].recent_calls.is_empty());

    registry
        .spawn(in_process(home.path()), request("w1", MemberBackend::InProcess, home.path()))
        .await
        .expect("a teammate joins");
    let led = registry.view();
    assert!(led.members[0].is_lead, "the lead is still the first row");
    assert_eq!(
        led.members.iter().filter(|member| member.is_lead).count(),
        1,
        "and the only one that leads: {led:?}"
    );

    registry.shutdown().await;
}

/// **D503**'s ring, off the same events a teammate engine publishes: a
/// running call joins once however often its part republishes, a second
/// call reading identically stays one row, and the ring keeps the newest
/// [`RECENT_CALLS`] in order.
#[tokio::test]
async fn the_ring_keeps_distinct_running_calls_in_order_deduped_and_capped() {
    use futures::StreamExt as _;

    use crate::protocol::{MessageId, PartId, SessionId};

    let part = |id: &str, tool: &str| crate::protocol::Event::PartUpdated {
        session_id: SessionId::from("ses_w1".to_owned()),
        message_id: MessageId::from("msg_1".to_owned()),
        part: crate::protocol::Part {
            id: PartId::from(id.to_owned()),
            body: crate::protocol::PartBody::Tool {
                call_id: id.to_owned(),
                tool: tool.to_owned(),
                state: crate::protocol::ToolState::Running {
                    input: serde_json::Value::Null,
                    metadata: serde_json::Value::Null,
                    started: 0,
                },
                custom: false,
            },
        },
    };
    let fold = |events: Vec<crate::protocol::Event>, ring: &Arc<super::Mutex<_>>| {
        super::fold_calls(
            futures::stream::iter(events.into_iter().map(Ok)).boxed(),
            Arc::new(Tools::new(Vec::new())),
            Arc::clone(ring),
            "w1".to_owned(),
            tokio_util::sync::CancellationToken::new(),
        )
    };
    let ring = Arc::new(super::Mutex::new(std::collections::VecDeque::new()));

    // One call republishing as it streams, then a second call whose line
    // reads the same: one row carries both.
    fold(vec![part("prt_a", "read"), part("prt_a", "read"), part("prt_b", "read")], &ring).await;
    assert_eq!(
        ring.lock().expect("the ring").iter().cloned().collect::<Vec<_>>(),
        ["read"],
        "a republished part and an identical line are one row"
    );

    // More distinct calls than the ring holds: the newest win, in order.
    let over = super::RECENT_CALLS + 2;
    fold(
        (0..over).map(|index| part(&format!("prt_{index}"), &format!("tool-{index}"))).collect(),
        &ring,
    )
    .await;
    let held: Vec<String> = ring.lock().expect("the ring").iter().cloned().collect();
    assert_eq!(held.len(), super::RECENT_CALLS, "capped: {held:?}");
    assert_eq!(held.first().map(String::as_str), Some("tool-2"), "{held:?}");
    assert_eq!(
        held.last().map(String::as_str),
        Some(format!("tool-{}", over - 1).as_str()),
        "the newest call ends the ring: {held:?}"
    );
}

/// §2.1's own example, and the property that makes it useful: one session
/// id always names one team, so a resume rejoins rather than orphans.
#[test]
fn a_session_names_its_own_team_and_a_pre_uuid_id_falls_back_to_the_default() {
    assert_eq!(session_team("224cbeab-4e62-497c-aa8f-d05cc33ce7ba").as_str(), "session-224cbeab");
    assert_eq!(
        session_team("224CBEAB-4e62-497c-aa8f-d05cc33ce7ba").as_str(),
        "session-224cbeab",
        "the directory name is one spelling, whichever case the id is in"
    );
    // The per-process counter P1 minted and W1 retired: eight hex digits
    // cannot be taken from it, so there is no team name to derive.
    assert_eq!(session_team("ses_0001").as_str(), "default");
    assert_eq!(session_team("").as_str(), "default");
}

/// The lead reading a `shutdown_approved` is what takes a member out of
/// both the roster it renders and the document a resume would read.
#[tokio::test]
async fn retiring_a_teammate_forgets_it_and_rewrites_the_team_file_without_it() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    registry
        .spawn(in_process(home.path()), request("w1", MemberBackend::InProcess, home.path()))
        .await
        .expect("the teammate starts");

    assert_eq!(registry.view().members.len(), 2, "the lead and w1");
    assert!(registry.retire("w1").await.expect("the team file rewrites"));

    assert_eq!(registry.view().members.len(), 1, "only the lead is left in the roster");
    let document = std::fs::read_to_string(registry.root().config_path(registry.team()))
        .expect("the team file is on disk");
    assert!(
        !document.contains("\"w1\""),
        "a retired member is out of the document too:\n{document}"
    );
    assert!(
        !registry.retire("w1").await.expect("a second retire is fine"),
        "a shutdown read twice is ordinary rather than an error"
    );
}

/// A sweep answers what it really did, which is what the lead's own pass reads
/// to decide who to say goodbye to.
///
/// The names go in as one list and come back as the subset this registry was
/// holding — the widening of [`TeammateRegistry::retire`]'s [`bool`] rather
/// than a second question — so a name nobody ever started is not reported as
/// retired and does not spoil the answer for the ones beside it.
#[tokio::test]
async fn a_sweep_of_retires_answers_only_the_names_it_was_holding() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    for name in ["w1", "w2"] {
        registry
            .spawn(in_process(home.path()), request(name, MemberBackend::InProcess, home.path()))
            .await
            .expect("the teammate starts");
    }

    let swept = ["w1".to_owned(), "never-started".to_owned(), "w2".to_owned()];
    let retired = registry.retire_all(&swept).await.expect("the team file rewrites");

    assert_eq!(
        retired,
        vec!["w1".to_owned(), "w2".to_owned()],
        "the two this registry held, and not the name it never had"
    );
    assert_eq!(registry.view().members.len(), 1, "only the lead is left in the roster");
    let file = registry.read_team().await.expect("the team file reads back");
    assert_eq!(
        file.members.iter().map(|member| member.name.clone()).collect::<Vec<_>>(),
        vec![registry.lead().as_str().to_owned()],
        "and one rewrite took both rows out of the document"
    );
    assert!(
        registry.retire_all(&swept).await.expect("a second sweep is fine").is_empty(),
        "a sweep read twice is ordinary rather than an error"
    );
}

/// The document's own door answers the rows the document really named.
///
/// [`TeammateRegistry::unrecord_all`] is what the reaper reaches for when a
/// sweep proved several panes gone, and its answer is read back to the person
/// who asked. So it names what it dropped rather than what it was handed: the
/// registry's roster has nothing to do with it — these rows were written by a
/// lead that is no longer running — and a name the file does not carry is not
/// a failure, it is a row somebody already took out.
#[tokio::test]
async fn dropping_records_in_one_sweep_answers_the_rows_the_document_named() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    for name in ["w1", "w2", "w3"] {
        registry
            .record(&spec(&registry, name, home.path()), Surface::InProcess)
            .await
            .expect("the row is in the document");
    }

    let dropped = registry
        .unrecord_all(&["w3".to_owned(), "w1".to_owned(), "never-recorded".to_owned()])
        .await
        .expect("the team file rewrites");

    assert_eq!(
        dropped,
        vec!["w1".to_owned(), "w3".to_owned()],
        "the rows that were there, in the order the document held them"
    );
    let file = registry.read_team().await.expect("the team file reads back");
    assert_eq!(
        file.members.iter().map(|member| member.name.clone()).collect::<Vec<_>>(),
        vec![registry.lead().as_str().to_owned(), "w2".to_owned()],
        "and the row nobody asked about is untouched"
    );
}

/// A spec `record` will write a row for, at its dullest — the registry's own
/// team, lead and root, so the document it lands in is the one this test reads
/// back.
fn spec(registry: &TeammateRegistry, name: &str, home: &Path) -> SpawnSpec {
    SpawnSpec {
        name: MemberName::parse(name).expect("a member name"),
        team: registry.team().clone(),
        lead: registry.lead().clone(),
        root: registry.root().clone(),
        backend: MemberBackend::InProcess,
        agent_type: "general".to_owned(),
        model: "recorder-model".to_owned(),
        color: "blue".to_owned(),
        prompt: "hold the fort".to_owned(),
        cwd: home.to_path_buf(),
        plan_mode_required: false,
        parent_session_id: registry.lead_session_id().to_owned(),
    }
}

/// **U-7: the whole rewrite is one critical section, so a spawn that lands
/// inside it is not lost.**
///
/// [`TeammateRegistry::mark_records_inactive`] is a read-modify-write of an
/// entire document, and so is [`TeammateRegistry::record`]. Read the file
/// *outside* the `team_file` lock and take the lock only for the write — which
/// is what the reaper's retire path did until **Dv-13**, spelled out of the
/// registry through five public items — and a `record` that lands between the
/// two is written back over: a teammate that is running, holds a mailbox, and
/// no team file remembers.
///
/// Pinned twice, and the first half is the one that cannot race. A predicate
/// held open inside the mutation proves the lock is *already* held there, which
/// a `try_lock` from outside answers with no timing at all; the second half
/// then lets a real `record` contend for it and reads the document back with
/// both rows in it. The predicate blocks the blocking-pool thread its whole
/// read-modify-write runs on, on purpose, and the test asks for more than one
/// worker so the half of it that waits is never the runtime itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retiring_records_holds_the_team_file_lock_across_read_and_write() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    registry
        .record(&spec(&registry, "stale", home.path()), Surface::InProcess)
        .await
        .expect("a previous lead's row is in the document");

    // Async on the way out so the test never blocks a worker waiting for it,
    // blocking on the way in because the predicate is not a future.
    let (reached, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let held = std::sync::Mutex::new(held);

    let retiring = tokio::spawn({
        let registry = Arc::clone(&registry);
        async move {
            registry
                .mark_records_inactive(move |member| {
                    if member.name != "stale" {
                        return false;
                    }
                    reached.send(()).expect("the test is still listening");
                    held.lock()
                        .expect("the release is never poisoned")
                        .recv()
                        .expect("the test releases the retire");

                    true
                })
                .await
                .expect("the team file rewrites")
        }
    });

    entered.recv().await.expect("the retire reached the stale row");
    assert!(
        registry.team_file.try_lock().is_err(),
        "the lock is held while the document is being read and mutated, not only while it is \
         written"
    );

    let recording = tokio::spawn({
        let registry = Arc::clone(&registry);
        let spec = spec(&registry, "w1", home.path());
        async move { registry.record(&spec, Surface::InProcess).await }
    });
    // Long enough for the spawn above to reach the lock and wait on it, which
    // is the interleave the assertion below is about. Nothing depends on it:
    // the document is correct whether or not the two ever overlapped.
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.send(()).expect("the retire is still waiting to be let go");

    let retired = retiring.await.expect("the retire finishes");
    recording.await.expect("the record finishes").expect("the team file rewrites");

    assert_eq!(retired, vec!["stale".to_owned()], "the previous lead's row is the one retired");
    let file = registry.read_team().await.expect("the team file reads back");
    assert!(
        file.members.iter().any(|member| member.name == "w1"),
        "a record that landed during the retire is still in the document: {:?}",
        file.members.iter().map(|member| member.name.clone()).collect::<Vec<_>>()
    );
    assert!(
        file.members.iter().any(|member| member.name == "stale" && member.is_active == Some(false)),
        "and the retired row is marked inactive rather than dropped"
    );
}

/// The team file is somebody else's document too, so the write that
/// replaces it may not leave its own scaffolding in the directory a real
/// `claude` walks.
///
/// The failure is forced rather than injected: a **directory** at the
/// target path is a rename `persist` cannot complete, and it reaches that
/// step with everything before it having succeeded. The writer is called
/// straight rather than through `record`, because the read inside
/// [`edit_team`] would refuse the same directory first and the write would
/// never run.
///
/// This is the half the old code got wrong. It staged at
/// `config.json.new-<pid>` with [`std::fs::write`] and renamed, and a
/// rename that failed returned the error and left the staged file where it
/// fell — permanently, since the name is per-process and the next run of
/// this build would write the same one.
///
/// [`edit_team`]: TeammateRegistry::edit_team
#[test]
fn a_team_file_write_that_cannot_rename_leaves_nothing_behind() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let path = registry.root().config_path(registry.team());
    std::fs::create_dir_all(&path).expect("the target is a directory nothing can rename onto");

    let file = ganja_team::TeamFile::new(registry.team(), "01998ad0", "/tmp", 1);
    let refused =
        super::write_team_file(&path, &file).expect_err("a rename onto a directory cannot succeed");

    assert!(
        matches!(refused, super::SpawnError::TeamFile { doing: "written", .. }),
        "the failure is the write it was: {refused}"
    );
    let left: Vec<_> = std::fs::read_dir(path.parent().expect("the team has a directory"))
        .expect("the team directory is readable")
        .map(|entry| entry.expect("the entry is readable").file_name())
        .collect();
    assert_eq!(
        left,
        vec![std::ffi::OsString::from("config.json")],
        "nothing of the write survives it"
    );
}

/// The document is shared, so its mode is the owner's to set and not this
/// writer's to narrow.
///
/// A temporary is created `0600` and a rename carries that mode onto the
/// target, so a rewrite that copied nothing across would silently take a
/// group-readable team file private under a peer already reading it.
/// `ganja-team`'s mailbox defends the same property for the same reason
/// — `a_rewrite_keeps_the_inboxes_existing_mode` is this test's twin.
#[cfg(unix)]
#[test]
fn a_team_file_rewrite_keeps_the_documents_existing_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let path = registry.root().config_path(registry.team());

    let write = || {
        let file = ganja_team::TeamFile::new(registry.team(), "01998ad0", "/tmp", 1);

        super::write_team_file(&path, &file).expect("the team file writes");
    };

    write();
    assert_eq!(
        std::fs::metadata(&path).expect("the team file is there").permissions().mode() & 0o777,
        0o600,
        "a document this created is private, whatever the umask would have said"
    );

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))
        .expect("the mode is settable");
    write();

    assert_eq!(
        std::fs::metadata(&path).expect("the team file is there").permissions().mode() & 0o777,
        0o640,
        "a rewrite neither tightens nor loosens what the owner set"
    );
}

/// The bytes reach the disk before the rename does.
///
/// Asserted against the source because there is nowhere else to assert it:
/// an `fsync` leaves no trace a reader in this process — or any other —
/// can observe, and the outcome it buys is only ever visible after a power
/// loss. What it prevents is specific and worth the unusual test: without
/// it a crash can leave the *renamed* file present and **empty**, which is
/// the one damaged state a foreign reader cannot tell from a team that has
/// no members. So this pins the call rather than its effect, and the
/// ordering that makes it mean anything — a `sync_all` after the rename
/// would be a `sync_all` of nothing.
#[test]
fn the_team_file_is_synced_before_it_is_renamed_into_place() {
    // Bounded to the one function, and it has to be: this test's own
    // source carries both needles, so a search over the rest of the file
    // would find them here and pass against a writer that syncs nothing.
    // A free function's closing brace is the only `}` this file writes at
    // column zero, which is what makes the end of a body findable at all.
    let body = include_str!("teammate.rs")
        .split_once("fn write_team_file(")
        .expect("the writer is still called that")
        .1;
    let body = body.split_once("\n}\n").expect("the writer still ends").0;

    let synced = body.find(".sync_all()").expect("the bytes are still synced");
    let renamed = body.find(".persist(").expect("the file is still renamed");

    assert!(synced < renamed, "the sync is what the rename publishes, so it comes first");
}

/// A **co-tenant lead** is another process, and the in-process mutex above is
/// nothing to it: what holds one off is the lock directory beside the document,
/// taken by [`ganja_team::lock::acquire_unseeded`].
///
/// The peer here is the protocol rather than a process — a bare `mkdir` on the
/// path §2.5 names, which is exactly what a second lead's acquire does, and
/// what makes this test an interop pin rather than a test of ganja talking to
/// itself: the write below has to compute the same path from the same document
/// or it would sail past a held lock. What it costs is the ladder's ≈655 ms,
/// spent once, and the alternative is a document two leads take turns
/// overwriting.
///
/// The refusal is a sentence naming the file, not a write that waited its turn:
/// a lock still held after the ladder means a peer that is alive and slow, or
/// dead for less than [`ganja_team::lock::STALE`] — and either way the honest
/// answer is that this record was not written.
#[tokio::test]
async fn a_record_refuses_rather_than_write_under_a_peers_lock() {
    let home = ganja_testkit::temp_dir();
    let registry = registry(home.path());
    let path = registry.root().config_path(registry.team());
    let team_dir = path.parent().expect("a team file has a directory");
    std::fs::create_dir_all(team_dir).expect("the team directory is makeable");

    // Canonical, because the protocol locks a real path and a temporary
    // directory on macOS is reached through a symlink.
    let peers = std::fs::canonicalize(team_dir)
        .expect("the team directory is real")
        .join(format!("config.json{}", ganja_team::lock::LOCK_SUFFIX));
    std::fs::create_dir(&peers).expect("a peer takes the lock");

    let refused = registry
        .record(&spec(&registry, "w1", home.path()), Surface::InProcess)
        .await
        .expect_err("a held document is not written");

    assert!(
        matches!(refused, super::SpawnError::TeamFile { doing: "locked", .. }),
        "the failure names the hold it could not take: {refused}"
    );
    assert!(!path.exists(), "and nothing of the record reached the document");

    std::fs::remove_dir(&peers).expect("the peer releases");
    registry
        .record(&spec(&registry, "w1", home.path()), Surface::InProcess)
        .await
        .expect("a released document is written");
    assert!(path.exists(), "the same write lands once the lock is free");
}

/// A backend that hands out a pane-shaped handle and remembers every
/// handle it is asked to end and every launch it is asked for — what a
/// real pane backend does, minus tmux. `launch` also reads the team file
/// as a pane's process would, so a test can see whether the record was
/// there yet.
#[derive(Debug, Default)]
struct Recording {
    /// Shared with every pane this backend hands back, because the logs are
    /// the *backend's* and the kill is the member's since **D538**.
    killed: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    /// `(name, whether the team file named it at launch time)`.
    launched: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    launch_span: Arc<std::sync::Mutex<Option<tracing::Id>>>,
    /// Refuse every launch, so the unwind can be watched.
    refuse_launch: bool,
    owns_inbox: bool,
    allocated: Option<Arc<tokio::sync::Notify>>,
    hold_allocation: Option<Arc<tokio::sync::Notify>>,
    hold_launch: Option<Arc<tokio::sync::Notify>>,
    hold_kill: Option<Arc<tokio::sync::Notify>>,
    publication: Option<Arc<(std::sync::Barrier, std::sync::Barrier)>>,
}

/// Why a refusing [`Recording`] refuses.
const UNLAUNCHABLE: &str = "the launch line could not be typed";

impl Recording {
    fn killed(&self) -> Vec<(String, String)> {
        self.killed.lock().expect("the kill log is never poisoned").clone()
    }

    fn launched(&self) -> Vec<(String, bool)> {
        self.launched.lock().expect("the launch log is never poisoned").clone()
    }
}

#[async_trait::async_trait]
impl TeammateBackend for Recording {
    fn owns_inbox(&self) -> bool {
        self.owns_inbox
    }

    fn backend(&self) -> MemberBackend {
        MemberBackend::Ganja
    }

    // What a `ganja` pane would seed, so the inbox a test reads back holds
    // the real native preamble around the prompt.
    fn preamble(&self, spec: &SpawnSpec) -> String {
        crate::teammate::preamble::native(crate::teammate::preamble::Names::of(spec), &spec.prompt)
    }

    async fn spawn(&self, spec: &SpawnSpec, _lent: Lent) -> Result<Arc<dyn Spawned>, Unsupported> {
        if let Some(allocated) = &self.allocated {
            allocated.notify_one();
        }
        if let Some(hold) = &self.hold_allocation {
            hold.notified().await;
        }
        Ok(Arc::new(RecordedPane {
            id: "%7".to_owned(),
            birth: "48213".to_owned(),
            spec: spec.clone(),
            refuse_launch: self.refuse_launch,
            owns_inbox: self.owns_inbox,
            owned_seed: std::sync::Mutex::new(None),
            launched: Arc::clone(&self.launched),
            launch_span: Arc::clone(&self.launch_span),
            killed: Arc::clone(&self.killed),
            hold_launch: self.hold_launch.clone(),
            hold_kill: self.hold_kill.clone(),
        }))
    }

    fn delivery(&self) -> Delivery {
        if let Some(publication) = &self.publication {
            publication.0.wait();
            publication.1.wait();
        }
        Delivery::Acknowledged
    }
}

/// What [`Recording`] hands back: a pane that never was, holding the logs the
/// backend reads.
#[derive(Debug)]
struct RecordedPane {
    id: String,
    birth: String,
    spec: SpawnSpec,
    refuse_launch: bool,
    owns_inbox: bool,
    owned_seed: std::sync::Mutex<Option<mailbox::Identity>>,
    launched: Arc<std::sync::Mutex<Vec<(String, bool)>>>,
    launch_span: Arc<std::sync::Mutex<Option<tracing::Id>>>,
    killed: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    hold_launch: Option<Arc<tokio::sync::Notify>>,
    hold_kill: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait::async_trait]
impl Spawned for RecordedPane {
    fn surface(&self) -> Surface {
        Surface::Pane { id: self.id.clone() }
    }

    async fn launch(&self) -> Result<(), Unsupported> {
        *self.launch_span.lock().expect("launch span lock") = tracing::Span::current().id();
        let spec = &self.spec;
        if self.owns_inbox {
            let seed =
                super::seed_inbox(spec.inbox(), spec.lead.as_str().to_owned(), spec.prompt.clone())
                    .await
                    .map_err(|error| Unsupported {
                        backend: spec.backend,
                        reason: error.to_string(),
                    })?;
            *self.owned_seed.lock().expect("owned seed lock") = Some(seed);
        }
        let recorded = std::fs::read_to_string(spec.root.config_path(&spec.team))
            .is_ok_and(|document| document.contains(&format!("\"{}\"", spec.name)));
        self.launched
            .lock()
            .expect("the launch log is never poisoned")
            .push((spec.name.as_str().to_owned(), recorded));
        if let Some(hold) = &self.hold_launch {
            hold.notified().await;
        }
        if self.refuse_launch {
            return Err(Unsupported {
                backend: MemberBackend::Ganja,
                reason: UNLAUNCHABLE.to_owned(),
            });
        }

        Ok(())
    }

    fn start(self: Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
        Vec::new()
    }

    fn alive(&self) -> bool {
        true
    }

    fn recent(&self) -> Vec<String> {
        Vec::new()
    }

    async fn kill(&self) {
        self.killed
            .lock()
            .expect("the kill log is never poisoned")
            .push((self.id.clone(), self.birth.clone()));
        if let Some(hold) = &self.hold_kill {
            hold.notified().await;
        }
        let seeded = self.owned_seed.lock().expect("owned seed lock").take();
        super::unseed_inbox(self.spec.inbox(), seeded, self.spec.name.as_str()).await;
    }
}

#[tokio::test]
async fn repeated_failed_spawns_keep_only_unfinished_task_handles() {
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let release = Arc::new(tokio::sync::Notify::new());
    let waiter = release.clone();
    registry.tasks.lock().expect("task list").push(tokio::spawn(async move {
        waiter.notified().await;
    }));
    let backend = Arc::new(Recording { refuse_launch: true, ..Recording::default() });
    for _ in 0..32 {
        assert!(
            registry
                .spawn(backend.clone(), request("retry", MemberBackend::Ganja, home.path()))
                .await
                .is_err()
        );
    }
    assert!(
        registry.tasks.lock().expect("task list").len() <= 2,
        "completed attempts must be reaped"
    );
    let shutdown = {
        let registry = registry.clone();
        tokio::spawn(async move { registry.shutdown().await })
    };
    while !registry.cancel.is_cancelled() {
        tokio::task::yield_now().await;
    }
    assert!(!shutdown.is_finished(), "the unfinished task must remain tracked");
    release.notify_one();
    shutdown.await.expect("shutdown joined retained task");
}

#[tokio::test]
async fn pending_launch_keeps_the_callers_tracing_span() {
    use tracing::Instrument as _;

    let subscriber = tracing_subscriber::Registry::default();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let span = tracing::info_span!("spawn caller");
    let expected = span.id().expect("enabled span");
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let backend = Arc::new(Recording::default());
    registry
        .spawn(backend.clone(), request("traced", MemberBackend::Ganja, home.path()))
        .instrument(span)
        .await
        .expect("member spawned");
    assert_eq!(*backend.launch_span.lock().expect("launch span"), Some(expected));
    registry.shutdown().await;
}

#[tokio::test]
async fn cancellation_calls_the_backend_to_remove_its_owned_inbox_seed() {
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let backend = Arc::new(Recording {
        owns_inbox: true,
        hold_launch: Some(Arc::new(tokio::sync::Notify::new())),
        ..Recording::default()
    });
    let spawn = {
        let registry = registry.clone();
        let backend = backend.clone();
        let request = request("owned-inbox", MemberBackend::Ganja, home.path());
        tokio::spawn(async move { registry.spawn(backend, request).await })
    };
    while backend.launched().is_empty() {
        tokio::task::yield_now().await;
    }
    let inbox = registry
        .root()
        .inbox_path(registry.team(), &MemberName::parse("owned-inbox").expect("name"));
    assert_eq!(mailbox::read(&inbox).expect("seeded inbox").valid.len(), 1);
    spawn.abort();
    assert!(spawn.await.expect_err("cancelled caller").is_cancelled());
    registry.shutdown().await;
    assert_eq!(backend.killed().len(), 1);
    assert!(mailbox::read(&inbox).expect("clean inbox").valid.is_empty());
    assert!(!reserved(&registry).contains("owned-inbox"));
}

#[tokio::test(start_paused = true)]
async fn stalled_allocation_does_not_delay_published_member_cleanup() {
    for release_before_bound in [false, true] {
        let home = tempfile::tempdir().expect("temporary home");
        let registry = registry(home.path());
        let published = [Arc::new(Recording::default()), Arc::new(Recording::default())];
        for (index, backend) in published.iter().enumerate() {
            registry
                .spawn(
                    backend.clone(),
                    request(&format!("published-{index}"), MemberBackend::Ganja, home.path()),
                )
                .await
                .expect("published member");
        }
        let allocated = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let pending = Arc::new(Recording {
            allocated: Some(allocated.clone()),
            hold_allocation: Some(release.clone()),
            ..Recording::default()
        });
        let spawn = {
            let registry = registry.clone();
            let backend = pending.clone();
            let request = request("pending-allocation", MemberBackend::Ganja, home.path());
            tokio::spawn(async move { registry.spawn(backend, request).await })
        };
        allocated.notified().await;
        let started = tokio::time::Instant::now();
        let mut shutdown = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.shutdown().await })
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            while published.iter().any(|backend| backend.killed().is_empty()) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("published cleanup must not wait for allocation admission");
        for backend in &published {
            assert_eq!(backend.killed().len(), 1);
        }
        if release_before_bound {
            release.notify_one();
        }
        tokio::time::timeout(super::SETTLE + Duration::from_secs(1), &mut shutdown)
            .await
            .expect("registry bounds the admission wait")
            .expect("shutdown task");
        if !release_before_bound {
            assert!(started.elapsed() >= super::SETTLE);
            release.notify_one();
        }
        assert!(spawn.await.expect("pending spawn task").is_err());
        assert_eq!(pending.killed().len(), 1);
        assert!(!reserved(&registry).contains("pending-allocation"));
        assert!(!registry.members().contains_key("pending-allocation"));
        if release_before_bound {
            assert!(
                registry.tasks.lock().expect("task list").is_empty(),
                "shutdown joined the registered unwind task"
            );
        }
        for backend in &published {
            assert_eq!(backend.killed().len(), 1);
        }
    }
}

#[tokio::test]
async fn shutdown_waits_for_admitted_allocations_to_register_cleanup() {
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let allocated = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(Recording {
        allocated: Some(allocated.clone()),
        hold_allocation: Some(release.clone()),
        ..Recording::default()
    });
    let spawn = {
        let registry = registry.clone();
        let backend = backend.clone();
        let request = request("late-allocation", MemberBackend::Ganja, home.path());
        tokio::spawn(async move { registry.spawn(backend, request).await })
    };
    allocated.notified().await;
    let shutdown = {
        let registry = registry.clone();
        tokio::spawn(async move { registry.shutdown().await })
    };
    while !registry.cancel.is_cancelled() {
        tokio::task::yield_now().await;
    }
    assert!(!shutdown.is_finished());
    release.notify_one();
    shutdown.await.expect("shutdown completes");
    assert!(spawn.await.expect("spawn task").is_err());
    assert_eq!(backend.killed().len(), 1);
    assert!(registry.members().is_empty());
    assert!(!reserved(&registry).contains("late-allocation"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_rejects_a_member_held_just_before_publication() {
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let publication = Arc::new((std::sync::Barrier::new(2), std::sync::Barrier::new(2)));
    let backend =
        Arc::new(Recording { publication: Some(publication.clone()), ..Recording::default() });
    let spawn = {
        let registry = registry.clone();
        let backend = backend.clone();
        let request = request("late-member", MemberBackend::Ganja, home.path());
        tokio::spawn(async move { registry.spawn(backend, request).await })
    };
    let barrier = publication.clone();
    tokio::task::spawn_blocking(move || barrier.0.wait()).await.expect("publication reached");
    let shutdown = {
        let registry = registry.clone();
        tokio::spawn(async move { registry.shutdown().await })
    };
    while !registry.cancel.is_cancelled() {
        tokio::task::yield_now().await;
    }
    tokio::task::spawn_blocking(move || publication.1.wait()).await.expect("publication released");
    shutdown.await.expect("shutdown completes");
    assert!(spawn.await.expect("spawn task").is_err(), "closed registry rejects publication");
    assert_eq!(backend.killed().len(), 1, "the unpublished allocation is killed once");
    assert!(registry.members().is_empty());
    assert!(!reserved(&registry).contains("late-member"));
    assert!(ganja_testkit::teammates_recorded(registry.root(), registry.team()).is_empty());
}

#[tokio::test(start_paused = true)]
async fn slow_backend_cleanup_finishes_before_local_state_is_released() {
    let home = tempfile::tempdir().expect("temporary home");
    let registry = registry(home.path());
    let release_kill = Arc::new(tokio::sync::Notify::new());
    let backend = Arc::new(Recording {
        refuse_launch: true,
        hold_kill: Some(release_kill.clone()),
        ..Recording::default()
    });
    let task = {
        let registry = registry.clone();
        let backend = backend.clone();
        let request = request("slow-cleanup", MemberBackend::Ganja, home.path());
        tokio::spawn(async move { registry.spawn(backend, request).await })
    };
    while backend.killed().is_empty() {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_secs(45)).await;
    tokio::task::yield_now().await;
    assert!(!task.is_finished(), "core must wait for backend cleanup");
    release_kill.notify_one();
    assert!(task.await.expect("spawn task").is_err());
    assert_eq!(backend.killed().len(), 1);
    assert!(!reserved(&registry).contains("slow-cleanup"));
    assert!(ganja_testkit::teammates_recorded(registry.root(), registry.team()).is_empty());
    let inbox = registry
        .root()
        .inbox_path(registry.team(), &MemberName::parse("slow-cleanup").expect("name"));
    assert!(mailbox::read(&inbox).expect("inbox").valid.is_empty());
    registry.shutdown().await;
}

#[tokio::test]
async fn abandoning_record_or_launch_unwinds_once_and_shutdown_joins_it() {
    for phase in ["record", "launch", "unwind"] {
        let while_recording = phase == "record";
        let home = tempfile::tempdir().expect("temporary home");
        let registry = registry(home.path());
        let allocated = Arc::new(tokio::sync::Notify::new());
        let release_kill = Arc::new(tokio::sync::Notify::new());
        let backend = Arc::new(Recording {
            allocated: Some(allocated.clone()),
            refuse_launch: phase == "unwind",
            hold_launch: (phase != "unwind").then(|| Arc::new(tokio::sync::Notify::new())),
            hold_kill: Some(release_kill.clone()),
            ..Recording::default()
        });
        let record_hold =
            if while_recording { Some(registry.team_file.lock().await) } else { None };
        let registry_task = registry.clone();
        let backend_task = backend.clone();
        let request = request("abandoned", MemberBackend::Ganja, home.path());
        let task = tokio::spawn(async move { registry_task.spawn(backend_task, request).await });
        tokio::time::timeout(Duration::from_secs(2), allocated.notified())
            .await
            .expect("allocated");
        if !while_recording {
            tokio::time::timeout(Duration::from_secs(2), async {
                while backend.launched().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("launch held");
        }
        if phase == "unwind" {
            tokio::time::timeout(Duration::from_secs(2), async {
                while backend.killed().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("inline unwind has started");
        }
        task.abort();
        assert!(task.await.expect_err("caller was cancelled").is_cancelled());
        drop(record_hold);
        let shutting_down = {
            let registry = registry.clone();
            tokio::spawn(async move { registry.shutdown().await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while backend.killed().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("abandoned allocation is killed");
        assert!(!shutting_down.is_finished(), "shutdown must join the pending unwind");
        release_kill.notify_one();
        tokio::time::timeout(Duration::from_secs(2), shutting_down)
            .await
            .expect("shutdown joins cleanup")
            .expect("shutdown task");
        assert_eq!(backend.killed().len(), 1);
        assert!(!reserved(&registry).contains("abandoned"));
        assert!(ganja_testkit::teammates_recorded(registry.root(), registry.team()).is_empty());
        let inbox = registry
            .root()
            .inbox_path(registry.team(), &MemberName::parse("abandoned").expect("name"));
        assert!(mailbox::read(&inbox).expect("inbox").valid.is_empty());
    }
}

/// **D514.** The first message in a teammate's inbox is its backend's
/// preamble around the task — the registry seeds what the backend says,
/// never the bare prompt — and the member record keeps the prompt as
/// typed. Pinned over a backend that runs nothing, so the seed is still
/// there to read.
#[tokio::test]
async fn the_registry_seeds_the_backends_preamble_as_the_first_message() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let backend = Arc::new(Recording::default());
    let spawned = registry
        .spawn(
            Arc::clone(&backend) as Arc<dyn TeammateBackend>,
            request("w1", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect("the recording backend spawns");

    let inbox = registry.root().inbox_path(registry.team(), &spawned.name);
    let held = mailbox::read(&inbox).expect("the inbox reads").valid;
    assert_eq!(held.len(), 1, "one seed, one message: {held:?}");
    assert_eq!(held[0].from, MemberName::lead().as_str());
    assert_eq!(
        held[0].text,
        crate::teammate::preamble::native(
            crate::teammate::preamble::Names {
                name: "w1",
                team: registry.team().as_str(),
                lead: MemberName::lead().as_str(),
            },
            "hold the fort",
        ),
        "the first message is the backend's preamble around the task"
    );
    assert!(
        held[0].text.ends_with("hold the fort"),
        "and the task is what it ends with: {}",
        held[0].text
    );
    let recorded = ganja_testkit::team_file(registry.root(), registry.team())
        .and_then(|file| file.member("w1").cloned())
        .expect("w1 is recorded");
    assert_eq!(
        recorded.prompt.as_deref(),
        Some("hold the fort"),
        "the record keeps the prompt as typed, not the preamble"
    );

    registry.shutdown().await;
}

/// §6.2's other half: reading a `shutdown_approved` ends the surface the
/// member ran on — through the backend that spawned it and against the
/// handle recorded at spawn, exactly once, and never again for a name the
/// registry no longer holds.
#[tokio::test]
async fn retiring_a_teammate_ends_its_surface_through_the_recorded_handle_once() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let backend = Arc::new(Recording::default());
    registry
        .spawn(
            Arc::clone(&backend) as Arc<dyn TeammateBackend>,
            request("w1", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect("the recording backend spawns");
    assert!(backend.killed().is_empty(), "spawning ends nothing");

    assert!(registry.retire("w1").await.expect("the retire lands"));
    assert_eq!(
        backend.killed(),
        [("%7".to_owned(), "48213".to_owned())],
        "the recorded pair, through the backend that minted it"
    );

    assert!(!registry.retire("w1").await.expect("a second retire is fine"));
    registry.shutdown().await;
    assert_eq!(
        backend.killed().len(),
        1,
        "a member already retired is not ended a second time by anybody"
    );
}

/// §4.1's step order as the registry keeps it: the surface is launched
/// **after** its record is in the team file — a pane's process reads that
/// record first — and a launch that is refused unwinds the whole spawn:
/// the handle is killed, the record and the seeded prompt are taken back
/// out, and the name is free again.
#[tokio::test]
async fn a_surface_is_launched_after_its_record_exists_and_a_refused_launch_unwinds() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());

    let backend = Arc::new(Recording::default());
    registry
        .spawn(
            Arc::clone(&backend) as Arc<dyn TeammateBackend>,
            request("w1", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect("the recording backend spawns and launches");
    assert_eq!(
        backend.launched(),
        [("w1".to_owned(), true)],
        "launched once, and the team file already named it"
    );
    assert!(backend.killed().is_empty());
    assert!(reserved(&registry).contains("w1"), "a launched spawn spends its name");

    let refusing = Arc::new(Recording { refuse_launch: true, ..Recording::default() });
    let refused = registry
        .spawn(
            Arc::clone(&refusing) as Arc<dyn TeammateBackend>,
            request("w2", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect_err("a refused launch is a refused spawn");
    assert!(
        refused.to_string().contains(UNLAUNCHABLE),
        "refused in the backend's own words: {refused}"
    );
    assert_eq!(
        refusing.launched(),
        [("w2".to_owned(), true)],
        "the record was there when the launch was asked for"
    );
    assert_eq!(
        refusing.killed(),
        [("%7".to_owned(), "48213".to_owned())],
        "the handle a refused launch leaves is ended"
    );
    assert!(
        !reserved(&registry).contains("w2"),
        "and the name is free again: {:?}",
        reserved(&registry)
    );
    let document = std::fs::read_to_string(registry.root().config_path(registry.team()))
        .expect("the team file is on disk");
    assert!(
        !document.contains("\"w2\""),
        "the record a refused launch had written is taken back out:\n{document}"
    );
    assert!(
        document.contains("\"w1\""),
        "without touching the member that did launch:\n{document}"
    );
    let inbox = registry
        .root()
        .inbox_path(registry.team(), &MemberName::parse("w2").expect("a member name"));
    assert!(
        mailbox::read(&inbox).map(|held| held.valid.is_empty()).unwrap_or(true),
        "and the seeded prompt is gone from an inbox nothing will read"
    );
    assert_eq!(registry.view().members.len(), 2, "the roster holds the lead and w1, never w2");
}

/// The root is the variable when there is one, the home when there is not,
/// and nothing at all when there is neither — with an empty variable read
/// as unset.
#[test]
fn the_teams_root_follows_the_config_dir_and_falls_back_to_the_home() {
    let named = claude_root_under(
        Some(OsString::from("/tmp/claude-home")),
        Some(PathBuf::from("/home/somebody")),
    )
    .expect("a named config dir is a root");
    assert_eq!(
        named.inbox_path(
            &TeamName::parse("session-abcd1234").expect("a team name"),
            &MemberName::lead(),
        ),
        PathBuf::from("/tmp/claude-home")
            .join(TEAMS_DIR)
            .join("session-abcd1234")
            .join("inboxes")
            .join("team-lead.json")
    );

    let fallen = claude_root_under(None, Some(PathBuf::from("/home/somebody")))
        .expect("a home is a root when the variable is unset");
    assert_eq!(
        fallen.config_path(&TeamName::parse("session-abcd1234").expect("a team name")),
        PathBuf::from("/home/somebody/.claude/teams/session-abcd1234/config.json")
    );

    assert_eq!(
        claude_root_under(Some(OsString::new()), Some(PathBuf::from("/home/somebody"))),
        Some(fallen),
        "an empty variable is unset, not the root directory"
    );
    assert!(claude_root_under(None, None).is_none());
}

/// **U-3, D538.** An in-process member's ring subscription is registered
/// before its runner can take a turn.
///
/// The order the four steps of `Spawned::start` run in is this backend's
/// responsibility since the ruling moved them out of the registry, and this is
/// the half of it with a cost: a droppable subscription registered inside its
/// own task, or after the runner's, would miss the very first call the
/// teammate's first turn makes — a ring that is empty for one turn and then
/// silently correct, which is exactly the kind of regression nothing else
/// here would catch.
///
/// Driven through a scripted fake whose first turn calls a tool, so what is
/// asserted is the ring holding that call rather than the shape of the code
/// that fills it.
#[tokio::test]
async fn an_in_process_start_subscribes_before_its_runner_takes_a_turn() {
    let home = tempfile::tempdir().expect("a temporary home");
    let script = home.path().join("script.json");
    std::fs::write(
        &script,
        r#"{"cadence_ms":0,"turns":[
             {"tool_calls":[{"name":"read","args":{"filePath":"src/main.rs"}}]},
             {"text":"done"}
           ]}"#,
    )
    .expect("the script is written");

    let registry = registry(home.path());
    let backend: Arc<dyn TeammateBackend> = Arc::new(InProcess::new(
        Arc::new(FakeProvider::new("on it", Duration::ZERO).with_script(&script)),
        Arc::new(Tools::with_builtins()),
        Storage::open(home.path().join("storage")),
        |_| Permissions::default(),
    ));
    registry
        .spawn(backend, request("w1", MemberBackend::InProcess, home.path()))
        .await
        .expect("the teammate starts");

    // The teammate's first turn is what fills the ring, and it begins as soon
    // as its runner reads the seeded prompt — so this waits on the ring rather
    // than on a clock.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let ring = loop {
        let ring: Vec<String> =
            registry.view().members.iter().flat_map(|member| member.recent_calls.clone()).collect();
        if !ring.is_empty() || tokio::time::Instant::now() >= deadline {
            break ring;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert!(
        ring.iter().any(|line| line.contains("read")),
        "the first turn's own call is in the ring, so the subscription preceded the runner: {ring:?}"
    );

    registry.shutdown().await;
}

/// **U-4, D538.** `spawn`, `launch` and `start` each run once, in that order,
/// and a refused launch is killed rather than started.
///
/// The sequence the registry keeps is the whole of what a backend may rely on,
/// and it is the thing this ruling made a backend's business: what used to be
/// three arms of one `match` on a handle's shape is now three methods on one
/// object, and nothing but a test says they are called the way their docs
/// promise.
#[tokio::test]
async fn spawn_launch_start_run_once_each_in_that_order() {
    /// Every call the registry made, in order.
    #[derive(Debug, Default)]
    struct Log(std::sync::Mutex<Vec<&'static str>>);

    impl Log {
        fn record(&self, what: &'static str) {
            self.0.lock().expect("the call log is never poisoned").push(what);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.0.lock().expect("the call log is never poisoned").clone()
        }
    }

    #[derive(Debug)]
    struct Watching {
        log: Arc<Log>,
        refuse_launch: bool,
    }

    #[async_trait::async_trait]
    impl TeammateBackend for Watching {
        fn backend(&self) -> MemberBackend {
            MemberBackend::Ganja
        }

        fn preamble(&self, spec: &SpawnSpec) -> String {
            crate::teammate::preamble::native(
                crate::teammate::preamble::Names::of(spec),
                &spec.prompt,
            )
        }

        async fn spawn(
            &self,
            _spec: &SpawnSpec,
            _lent: Lent,
        ) -> Result<Arc<dyn Spawned>, Unsupported> {
            self.log.record("spawn");

            Ok(Arc::new(Watched { log: Arc::clone(&self.log), refuse_launch: self.refuse_launch }))
        }

        fn delivery(&self) -> Delivery {
            Delivery::Acknowledged
        }
    }

    #[derive(Debug)]
    struct Watched {
        log: Arc<Log>,
        refuse_launch: bool,
    }

    #[async_trait::async_trait]
    impl Spawned for Watched {
        fn surface(&self) -> Surface {
            Surface::Pane { id: "%3".to_owned() }
        }

        async fn launch(&self) -> Result<(), Unsupported> {
            self.log.record("launch");
            if self.refuse_launch {
                return Err(Unsupported {
                    backend: MemberBackend::Ganja,
                    reason: UNLAUNCHABLE.to_owned(),
                });
            }

            Ok(())
        }

        fn start(self: Arc<Self>) -> Vec<tokio::task::JoinHandle<()>> {
            self.log.record("start");

            Vec::new()
        }

        fn alive(&self) -> bool {
            true
        }

        fn recent(&self) -> Vec<String> {
            Vec::new()
        }

        async fn kill(&self) {
            self.log.record("kill");
        }
    }

    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let log = Arc::new(Log::default());
    registry
        .spawn(
            Arc::new(Watching { log: Arc::clone(&log), refuse_launch: false }),
            request("w1", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect("the teammate starts");

    assert_eq!(
        log.calls(),
        vec!["spawn", "launch", "start"],
        "each once, and the launch is between the surface and what watches it"
    );

    let refused = Arc::new(Log::default());
    registry
        .spawn(
            Arc::new(Watching { log: Arc::clone(&refused), refuse_launch: true }),
            request("w2", MemberBackend::Ganja, home.path()),
        )
        .await
        .expect_err("a refused launch is a refused spawn");

    assert_eq!(
        refused.calls(),
        vec!["spawn", "launch", "kill"],
        "a launch that would not run is killed and never started"
    );
}

/// **U-5, D538.** A drain takes everything posted since the last one, and a
/// second drain of the same exits finds nothing.
///
/// The contract the `Vec` this replaced kept, restated over the channel that
/// replaced it: the lead's pass acts on each entry exactly once, so an entry
/// left behind would retire a member twice and an entry dropped would leave a
/// dead pane on the roster forever.
#[tokio::test]
async fn take_exited_drains_everything_posted_since_the_last_call() {
    let home = tempfile::tempdir().expect("a temporary home");
    let registry = registry(home.path());
    let exits = registry.lend().exits;

    assert!(registry.take_exited().is_empty(), "nothing has ended yet");

    for name in ["w1", "w2"] {
        exits
            .send(Exited {
                allocation_id: None,
                name: name.to_owned(),
                cli: Some(ganja_team::ShimCli::Codex),
                backend: MemberBackend::Codex,
                pane_id: "%4".to_owned(),
                pane: PaneFate::Closed,
                last_words: None,
            })
            .expect("the registry is still holding the receiving half");
    }

    let taken: Vec<String> = registry.take_exited().into_iter().map(|exit| exit.name).collect();

    assert_eq!(taken, vec!["w1", "w2"], "both, in the order they were posted");
    assert!(registry.take_exited().is_empty(), "and each is taken exactly once");
}

/// **D541.** The one sentence a frontend shows is read off the **backend**,
/// never off the CLI, which is what let that field become optional without
/// moving a byte of what a shim member's exit says.
///
/// Both rows here rather than only the new one: the pane member's sentence is
/// the thing being added, and the shim member's is the thing that must not
/// have changed — a `notice()` that reached for the CLI would have had to grow
/// a fallback, and the fallback is what this refuses to let anybody write.
#[test]
fn an_exit_names_its_backend_whether_or_not_it_ran_a_cli() {
    let exited = |cli, backend| Exited {
        allocation_id: None,
        name: "w1".to_owned(),
        cli,
        backend,
        pane_id: "%4".to_owned(),
        pane: PaneFate::Closed,
        last_words: Some("bye from the stub".to_owned()),
    };

    assert_eq!(
        exited(Some(ganja_team::ShimCli::Codex), MemberBackend::Codex).notice(),
        "w1 (codex) exited in its pane — last words: bye from the stub; the pane was closed and \
         the teammate retired"
    );
    assert_eq!(
        exited(None, MemberBackend::Ganja).notice(),
        "w1 (ganja) exited in its pane — last words: bye from the stub; the pane was closed and \
         the teammate retired"
    );
}

/// **Fix 2, HIGH.** `notice()` is one sentence on one **line**, whatever the
/// pane said — because the two surfaces that draw it can only draw one.
///
/// The `/teammate` dialog renders `notice().lines().next()` and the status
/// bar's notice segment goes through a `ratatui` `Span`, which drops a control
/// character with nothing in its place. So a `last_words` block reaching
/// either unflattened loses the `error:` line the whole `ocz2` change exists
/// to carry **and** the fate clause after it — which for
/// [`PaneFate::Left`] is the only actionable sentence there is, the one that
/// says a corpse is still on the person's screen.
#[test]
fn a_multi_line_block_reaches_a_one_line_surface_whole() {
    let block = "warning: sandbox could not be applied: endpoint is a symlink\nerror: could not \
                 apply the 'read-only' sandbox profile; see the warning above for the cause.";
    let exited = |pane| Exited {
        allocation_id: None,
        name: "w1".to_owned(),
        cli: Some(ganja_team::ShimCli::Grok),
        backend: MemberBackend::Grok,
        pane_id: "%4".to_owned(),
        pane,
        last_words: Some(block.to_owned()),
    };

    for fate in [PaneFate::Closed, PaneFate::Left, PaneFate::Recycled] {
        let member = exited(fate);
        let notice = member.notice();
        assert!(!notice.contains('\n'), "one line, or a frontend cuts it: {notice:?}");
        assert!(
            notice.ends_with(member.pane_sentence()),
            "and the fate clause survives the block before it: {notice:?}"
        );
        for line in block.lines() {
            assert!(notice.contains(line), "every line of the block is still there: {notice:?}");
        }
    }

    assert_eq!(
        exited(PaneFate::Left).notice(),
        "w1 (grok) exited in its pane — last words: warning: sandbox could not be applied: \
         endpoint is a symlink · error: could not apply the 'read-only' sandbox profile; see the \
         warning above for the cause.; the teammate is retired, and its dead pane could not be \
         closed from here — close it by hand"
    );
    // The field itself keeps the newline: it is prose a model reads, where the
    // structure is worth more than a row budget.
    assert_eq!(exited(PaneFate::Left).last_words.as_deref(), Some(block));
    assert_eq!(last_words_inline("one"), "one", "a single line is untouched");
}

/// **Bead xysf.** The count the lead's turn loop reads is this registry's own,
/// however the dialog reached the person: both carriers send through the one
/// surface it hands out, so neither can raise a question the count misses.
#[test]
fn a_forwarded_dialog_is_counted_by_the_registry_until_it_is_answered() {
    let home = tempfile::tempdir().expect("a temporary directory");
    let registry = registry(home.path());
    assert!(registry.dialog_surface().is_none(), "no frontend has attached one yet");
    assert_eq!(registry.dialogs_waiting(), 0);

    let (lead, mut inbox) = tokio::sync::mpsc::channel(4);
    registry.forward_dialogs_to(lead);
    let surface = registry.dialog_surface().expect("a surface is attached");
    let raised = surface
        .hand_over(crate::teammate::posture::tests::forwarded("w1"))
        .expect("the queue has room");

    assert_eq!(registry.dialogs_waiting(), 1, "somebody is being asked something");
    let forwarded = inbox.try_recv().expect("the question was really carried");
    assert_eq!(forwarded.teammate, "w1", "and it says who is waiting");

    drop(raised);
    assert_eq!(registry.dialogs_waiting(), 0, "the wait is over, whatever the answer was");
}

/// A lead's `auto_compact_threshold` reaches the engine its in-process
/// teammate runs on (**D566**).
///
/// The hop this pins is the one that was missing: a teammate engine is built by
/// `Teammate::deferring`, which took the lead's defer budget and nothing else,
/// so a lead configured at eighty spawned teammates that compacted at ninety —
/// a config key true of only part of what it names.
///
/// The seam above it, `Engine::with_teammates` handing `InProcess::lending` the
/// engine's own value, is guarded by the type rather than by an assertion: the
/// argument sits directly beside `defer_threshold`, a `usize`, and
/// [`crate::config::CompactThreshold`] cannot be passed in its place or
/// received from it. That is what the newtype is for, and it is checked at
/// every build rather than by this test — which could not read it anyway, since
/// the assembled backend is stored as `Arc<dyn TeammateBackend>`.
#[test]
fn an_in_process_teammate_inherits_its_leads_compact_threshold() {
    let home = tempfile::TempDir::new().expect("a temporary directory is creatable");
    let eighty = crate::config::CompactThreshold::new(80).expect("eighty percent is a percentage");

    let backend = InProcess::lending(
        Arc::new(FakeProvider::new("on it", Duration::ZERO)),
        || Arc::new(Tools::new(Vec::new())),
        Storage::open(home.path().join("storage")),
        |_| Permissions::default(),
        crate::config::DEFAULT_TOOL_DEFER_THRESHOLD,
        eighty,
        std::collections::BTreeMap::new,
    );
    assert_eq!(backend.compact_threshold, eighty, "the backend holds what it was lent");

    // What `InProcess::spawn` builds out of that field, reached directly
    // because a spawn hands back an `Arc<dyn Spawned>` that hides it.
    let teammate = super::Teammate::deferring(
        "w1",
        Arc::new(FakeProvider::new("on it", Duration::ZERO)),
        "recorder-model",
        Arc::new(Tools::new(Vec::new())),
        Permissions::default(),
        Storage::open(home.path().join("storage")),
        backend.defer_threshold,
        backend.compact_threshold,
    );

    assert_eq!(
        teammate.engine().compact_threshold(),
        eighty,
        "the teammate's engine compacts on its lead's terms"
    );

    // A backend nobody named one to runs where it always did, so every
    // scripted and golden run is unchanged.
    let plain = InProcess::new(
        Arc::new(FakeProvider::new("on it", Duration::ZERO)),
        Arc::new(Tools::new(Vec::new())),
        Storage::open(home.path().join("storage")),
        |_| Permissions::default(),
    );
    assert_eq!(plain.compact_threshold, crate::config::CompactThreshold::DEFAULT);
}
