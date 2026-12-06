//! The project file does not supply session hooks.

use std::{env, fs};

use ganja_core::Config;
use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV};
use ganja_core::hook::{HookEvent, Hooks};

#[test]
fn a_project_hook_does_not_run() {
    let home = tempfile::tempdir().expect("a temporary directory");
    let global = home.path().join("global");
    let project = home.path().join("project");
    fs::create_dir_all(&global).expect("the fixture config directory is creatable");
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::write(
        project.join("ganja.toml"),
        r#"
          [[hooks.SessionStart]]
          hooks = [{ type = "command", command = "true" }]
        "#,
    )
    .expect("the fixture file is writable");

    // SAFETY: this binary holds one test, so nothing else in the process is
    // reading the environment while it is being written.
    unsafe {
        env::set_var(CONFIG_HOME_ENV, &global);
        env::set_var("XDG_DATA_HOME", home.path().join("data"));
        env::remove_var(CONFIG_ENV);
    }

    let config = Config::load(&project).expect("the project file parses");
    let source = project.canonicalize().expect("the checkout exists").join("ganja.toml");
    assert!(config.disabled_project_entries.contains(&(source, "hooks".into())));
    assert!(
        Hooks::new(&config.hooks, &project)
            .is_none_or(|hooks| !hooks.fires(HookEvent::SessionStart))
    );
}
