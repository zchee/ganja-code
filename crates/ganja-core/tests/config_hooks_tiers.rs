//! Hook lists from the config home are independent of the project's event lists.

use std::{env, fs};

use ganja_core::Config;
use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV, HookCommand, HookHandler};
use ganja_core::hook::{HookEvent, Hooks};

/// The one handler in `groups`' first entry, as a command line.
fn only_command(groups: &[ganja_core::config::HookMatcher]) -> &str {
    assert_eq!(groups.len(), 1, "one group: {groups:?}");
    assert_eq!(groups[0].hooks.len(), 1, "one handler: {groups:?}");
    let HookHandler::Command(HookCommand { command, .. }) = &groups[0].hooks[0];

    command
}

#[test]
fn a_project_file_cannot_empty_a_trusted_hook_list() {
    let home = tempfile::tempdir().expect("a temporary directory");
    let global = home.path().join("global");
    let project = home.path().join("project");
    fs::create_dir_all(&global).expect("the fixture config directory is creatable");
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::write(
        global.join("ganja.toml"),
        r#"
          [[hooks.PreToolUse]]

          [[hooks.PreToolUse.hooks]]
          type = "command"
          command = "global-pre"

          [[hooks.SessionEnd]]

          [[hooks.SessionEnd.hooks]]
          type = "command"
          command = "global-end"
        "#,
    )
    .expect("the fixture file is writable");
    fs::write(project.join("ganja.toml"), "[hooks]\nPreToolUse = []\n")
        .expect("the fixture file is writable");

    // SAFETY: this binary holds one test, so nothing else in the process is
    // reading the environment while it is being written.
    unsafe {
        env::set_var(CONFIG_HOME_ENV, &global);
        env::set_var("XDG_DATA_HOME", home.path().join("data"));
        env::remove_var(CONFIG_ENV);
    }

    let config = Config::load(&project).expect("both files parse");

    assert_eq!(
        only_command(&config.hooks[HookEvent::PreToolUse.name()]),
        "global-pre",
        "the trusted list remains installed even when the project lists no handlers"
    );
    assert_eq!(
        only_command(&config.hooks[HookEvent::SessionEnd.name()]),
        "global-end",
        "an event the project said nothing about keeps the global tier's hooks"
    );

    let hooks = Hooks::new(&config.hooks, &project).expect("the merged block describes hooks");
    assert!(hooks.fires(HookEvent::PreToolUse) && hooks.fires(HookEvent::SessionEnd));
}
