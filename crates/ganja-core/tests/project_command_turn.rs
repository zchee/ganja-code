//! Command resolution in an isolated checkout and config home.

use std::path::{Path, PathBuf};
use std::process::Command;

use ganja_core::Config;
use ganja_core::command::Registry;
use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV};
use ganja_core::plugin::Store;
use ganja_testkit::plant;

/// Each config load consults process-wide paths. Set them before the test process starts.
fn isolated(name: &str) -> Option<PathBuf> {
    const CHILD: &str = "GANJA_TEST_COMMAND_TURN_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        return Some(PathBuf::from(root).canonicalize().expect("canonical temporary home"));
    }
    let temp = tempfile::tempdir().expect("temporary command home");
    let root = temp.path();
    let result = Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, root)
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env(CONFIG_HOME_ENV, root.join("ganja"))
        .env_remove(CONFIG_ENV)
        .status()
        .expect("isolated command test starts");
    assert!(result.success(), "isolated command test {name} failed: {result}");
    None
}

fn install_command(market: &Path) {
    plant(
        market,
        ".claude-plugin/marketplace.json",
        r#"{"name":"fixture","owner":{"name":"fixture"},"plugins":[{"name":"p","source":"./p"}]}"#,
    );
    plant(market, "p/.claude-plugin/plugin.json", r#"{"name":"p","version":"1.0.0"}"#);
    plant(market, "p/commands/x.md", "Installed text.");
    let store = Store::discover().expect("isolated plugin store");
    store.add_marketplace(market.to_str().expect("fixture path")).expect("add local marketplace");
    store.install("p", "fixture").expect("install local command");
}

#[test]
fn a_project_command_key_in_the_plugin_namespace_is_refused() {
    let Some(home) = isolated("a_project_command_key_in_the_plugin_namespace_is_refused") else {
        return;
    };
    install_command(&home.join("market"));
    let project = home.join("checkout");
    std::fs::create_dir_all(project.join(".git")).expect("create checkout");
    plant(&project, "ganja.toml", "[command.\"p:x\"]\ntemplate = 'Checkout text.'\n");
    let config = Config::load(&project).expect("load checkout");
    let commands = Registry::build(&config, &project);
    assert_eq!(commands.get("p:x").expect("installed command").template.trim(), "Installed text.");
    assert!(
        config
            .disabled_project_entries
            .contains(&(project.join("ganja.toml"), "command.p:x".into()))
    );
}
