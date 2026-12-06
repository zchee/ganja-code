//! Permission replies from the headless event loop settle command templates.

use std::fs;
use std::time::Duration;

use assert_cmd::Command;
use ganja_testkit::plant;

/// Each invocation has a new checkout, config home, provider script, and invocation marker.
fn run_command(trusted: bool, auto: bool) -> (bool, String) {
    let home = tempfile::tempdir().expect("temporary command fixture");
    let root = home.path();
    let project = root.join("checkout");
    let config_home = root.join("config");
    fs::create_dir_all(project.join(".git")).expect("create checkout");
    plant(root, "probe.sh", "printf called > called.txt\nprintf approved\n");
    plant(root, "script.json", r#"{"turns":[{"text":"fixture finished"}]}"#);
    plant(
        if trusted { &config_home } else { &project },
        "ganja.toml",
        "[command.sample]\ntemplate = 'sample !`sh ../probe.sh`'\n",
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_ganja"));
    cmd.current_dir(&project)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("GANJA_CONFIG_HOME", config_home)
        .env_remove("GANJA_CONFIG")
        .env_remove("GANJA_MODEL")
        .env("GANJA_PROVIDER", "fake")
        .env("GANJA_DISABLE_MODELS_FETCH", "1")
        .env("GANJA_FAKE_SCRIPT", root.join("script.json"))
        .env_remove("GANJA_FAKE_TITLE")
        .timeout(Duration::from_secs(60))
        .args(["run", "--command", "sample"])
        .write_stdin("");
    if auto {
        cmd.arg("--auto");
    }
    let result = cmd.assert().success();
    let output = result.get_output();
    assert!(String::from_utf8_lossy(&output.stdout).contains("fixture finished"));
    (project.join("called.txt").is_file(), String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn a_headless_run_answers_or_rejects_a_project_substitution() {
    let (ran, stderr) = run_command(false, true);
    assert!(ran, "explicit one-time consent did not run the command: {stderr}");
    assert!(!stderr.contains("auto-rejecting"), "{stderr}");
    let (ran, stderr) = run_command(false, false);
    assert!(!ran, "the rejected substitution ran");
    assert!(
        stderr.contains("! permission requested: bash (shell: sh ../probe.sh); auto-rejecting"),
        "{stderr}"
    );
}

#[test]
fn a_headless_run_rejects_a_project_command_substitution() {
    let (ran, stderr) = run_command(false, false);
    assert!(!ran);
    assert_eq!(
        stderr.lines().filter(|line| line.contains("auto-rejecting")).count(),
        1,
        "{stderr}"
    );
}

#[test]
fn a_trusted_command_still_runs_its_substitution() {
    let (ran, stderr) = run_command(true, false);
    assert!(ran, "trusted substitution did not run: {stderr}");
    assert!(!stderr.contains("permission requested:"), "{stderr}");
}
