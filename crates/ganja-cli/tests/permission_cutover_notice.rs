//! A stored shell answer that no longer applies is named on stderr once.
//!
//! `ganja run` loads the permission store before anything takes the
//! terminal, so the one-time report of answers for commands that now always
//! ask is printed there as well as logged; the next run prints nothing.

use std::fs;
use std::time::Duration;

use assert_cmd::Command;

/// Runs one headless turn in `root` and returns what it wrote to stderr.
fn run(home: &std::path::Path, root: &std::path::Path) -> String {
    let run = Command::new(env!("CARGO_BIN_EXE_ganja"))
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("executable search path"))
        .env("HOME", home)
        .env("GANJA_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("GANJA_PROVIDER", "fake")
        .env("GANJA_DISABLE_MODELS_FETCH", "1")
        .args(["run", "--auto", "hello"])
        .write_stdin("")
        .timeout(Duration::from_secs(60))
        .assert()
        .success();

    String::from_utf8(run.get_output().stderr.clone()).expect("text diagnostics")
}

#[test]
fn a_stored_answer_that_no_longer_applies_is_named_on_stderr_once() {
    let home = tempfile::tempdir().expect("temporary home");
    let home = home.path().canonicalize().expect("canonical home");
    let root = home.join("project");
    fs::create_dir_all(root.join(".git")).expect("temporary checkout");
    let slug = ganja_permission::Project::resolve(&root).slug().to_owned();
    let store = home.join("data/ganja/project").join(slug).join("permissions.json");
    fs::create_dir_all(store.parent().expect("the store has a directory"))
        .expect("the data directory is creatable");
    fs::write(
        &store,
        serde_json::to_vec_pretty(&serde_json::json!({
            "version": ganja_permission::permission::VERSION,
            "rules": [
                { "permission": "bash", "pattern": "nohup *", "action": "allow" },
                { "permission": "bash", "pattern": "git status *", "action": "allow" },
            ],
        }))
        .expect("the fixture serializes"),
    )
    .expect("the fixture writes");

    let first = run(&home, &root);
    let named: Vec<&str> = first
        .lines()
        .filter(|line| line.contains(&store.display().to_string()) && line.contains("nohup *"))
        .collect();
    assert_eq!(named.len(), 1, "one line names the store and the pattern:\n{first}");
    assert!(!first.contains("git status *"), "an answer that still applies is not named:\n{first}");

    let second = run(&home, &root);
    assert!(!second.contains("nohup *"), "the next run says nothing:\n{second}");
}
