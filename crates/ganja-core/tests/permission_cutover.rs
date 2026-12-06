//! Stored shell answers the command view can never apply, reported once.
//!
//! A store written before shell calls were judged one parsed command at a
//! time may hold "always" answers for commands that now always ask. Loading
//! it says so once per store; the next load says nothing.
//!
//! It sets `XDG_DATA_HOME`, which is process-wide, so this binary holds one
//! test.

use std::fs;

use ganja_core::permission::{FILE, Permissions, VERSION};
use ganja_core::project::Project;
use ganja_testkit::LogCapture;
use serde_json::json;
use tempfile::TempDir;

/// The marker a store that reported gets beside it.
const MARKER: &str = "permissions.json.view-reported";

#[test]
fn stored_rules_the_new_view_cannot_match_are_reported_once() {
    // SAFETY: nothing else runs yet — this is the only test in this binary, and
    // it has not started a thread.
    let _home = unsafe { ganja_testkit::redirect_xdg_data_home() };
    let (capture, _guard) = LogCapture::install(tracing::Level::WARN);

    let workspace = TempDir::new().expect("a temporary directory is creatable");
    fs::create_dir(workspace.path().join(".git")).expect("the fixture repository is creatable");
    let directory =
        Project::resolve(workspace.path()).data_dir().expect("the data directory resolves");
    fs::create_dir_all(&directory).expect("the data directory is creatable");
    let store = directory.join(FILE);
    fs::write(
        &store,
        serde_json::to_vec_pretty(&json!({
            "version": VERSION,
            "rules": [
                { "permission": "bash", "pattern": "nohup *", "action": "allow" },
                { "permission": "bash", "pattern": "git status *", "action": "allow" },
                { "permission": "read", "pattern": "*", "action": "allow" },
            ],
        }))
        .expect("the fixture serializes"),
    )
    .expect("the fixture writes");

    drop(Permissions::load(workspace.path()));
    let first = capture.logged();
    let reported: Vec<&str> = first.lines().filter(|line| line.contains("WARN")).collect();
    assert_eq!(reported.len(), 1, "one warning per unmatchable rule:\n{first}");
    assert!(reported[0].contains("nohup *"), "the warning names the pattern:\n{first}");
    assert!(
        reported[0].contains(&store.display().to_string()),
        "the warning names the store:\n{first}"
    );

    assert!(store.with_file_name(MARKER).exists(), "a store that reported is marked");
    drop(Permissions::load(workspace.path()));
    assert_eq!(capture.logged(), first, "the second load reports nothing");

    // A store holding nothing to report gets no warning and no marker, and an
    // answer stored from here on is one the view can apply, so it is never
    // reported either.
    let other = TempDir::new().expect("a temporary directory is creatable");
    fs::create_dir(other.path().join(".git")).expect("the fixture repository is creatable");
    let mut permissions = Permissions::load(other.path());
    let decision = permissions.gate("bash", &json!({ "command": "printf a" }));
    permissions.remember(&decision);
    drop(permissions);
    drop(Permissions::load(other.path()));
    let other_store =
        Project::resolve(other.path()).data_dir().expect("the data directory resolves").join(FILE);
    assert!(other_store.exists(), "the answer was stored");
    assert!(!other_store.with_file_name(MARKER).exists(), "nothing reported, nothing marked");
    assert_eq!(capture.logged(), first, "a store with nothing to report says nothing");
}
