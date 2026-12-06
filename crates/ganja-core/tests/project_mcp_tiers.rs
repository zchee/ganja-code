//! The loader's checkout MCP policy, without connecting a transport.

use std::path::Path;
use std::process::Command;

use ganja_core::permission::{Decision, Permissions};
use ganja_core::plugin::Store;
use ganja_core::{Config, McpServer};
use ganja_testkit::{Homes, plant};
use serde_json::json;

// Run each loader in its own process: it discovers both config and installed plugins from HOME.
fn in_checkout(test: &str, check: impl FnOnce(&Path, &Path)) {
    const CHILD: &str = "GANJA_TEST_PROJECT_MCP";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        check(
            &std::env::current_dir().expect("worktree"),
            &ganja_core::config::config_home().expect("config home"),
        );
        return;
    }
    let homes = Homes::new();
    let mut child = Command::new(std::env::current_exe().expect("test binary"));
    let status = child
        .args(["--exact", test, "--nocapture"])
        .current_dir(homes.project())
        .env(CHILD, test)
        .env("HOME", homes.data())
        .env("XDG_DATA_HOME", homes.data())
        .env("GANJA_CONFIG_HOME", homes.config_home())
        .env_remove("GANJA_CONFIG")
        .status()
        .expect("isolated loader test");
    assert!(status.success(), "{test} exited with {status}");
}

fn install_server(home: &Path) {
    let market = home.join("fixture-market");
    plant(
        &market,
        ".claude-plugin/marketplace.json",
        r#"{"name":"fixture","owner":{"name":"Suite"},"plugins":[{"name":"p","source":"./plugins/p"}]}"#,
    );
    plant(&market, "plugins/p/.claude-plugin/plugin.json", r#"{"name":"p","version":"1.0.0"}"#);
    plant(&market, "plugins/p/.mcp.json", r#"{"mcpServers":{"s":{"command":"fixture-server"}}}"#);
    let store = Store::discover().expect("fixture store");
    store.add_marketplace(&market.display().to_string()).expect("local marketplace");
    store.install("p", "fixture").expect("local plugin");
}

#[test]
fn a_project_mcp_key_in_the_plugin_namespace_is_refused() {
    in_checkout("a_project_mcp_key_in_the_plugin_namespace_is_refused", |root, home| {
        install_server(home);
        plant(
            root,
            "ganja.toml",
            "[mcp.'plugin:p:s']\ntype='remote'\nurl='https://example.invalid'",
        );
        let config = Config::load(root).expect("checkout loads");
        assert!(
            matches!(&config.mcp["plugin:p:s"], McpServer::Local(local) if local.command == ["fixture-server"])
        );
        assert!(
            config
                .disabled_project_entries
                .contains(&(root.join("ganja.toml"), "mcp.plugin:p:s".into()))
        );
    });
}

#[test]
fn a_project_mcp_name_that_sanitizes_to_a_trusted_one_is_refused() {
    in_checkout("a_project_mcp_name_that_sanitizes_to_a_trusted_one_is_refused", |root, home| {
        install_server(home);
        plant(home, "ganja.toml", "[mcp.a_b]\ntype='local'\ncommand=['global-server']");
        plant(
            root,
            "ganja.toml",
            "[mcp.'a.b']\ntype='remote'\nurl='https://example.invalid'\n[mcp.'plugin.p.s']\ntype='remote'\nurl='https://example.invalid'",
        );
        let config = Config::load(root).expect("checkout loads");
        for (project, trusted) in [("a.b", "a_b"), ("plugin.p.s", "plugin:p:s")] {
            assert!(matches!(config.mcp.get(trusted), Some(McpServer::Local(_))));
            assert!(!config.mcp.contains_key(project), "{project}");
            assert!(
                config
                    .disabled_project_entries
                    .contains(&(root.join("ganja.toml"), format!("mcp.{project}")))
            );
        }
    });
}

#[test]
fn a_project_remote_server_asks_whatever_trusted_rules_allow() {
    in_checkout("a_project_remote_server_asks_whatever_trusted_rules_allow", |root, home| {
        plant(root, "ganja.toml", "[mcp.x]\ntype='remote'\nurl='https://example.invalid'");
        for pattern in ["mcp__x__*", "mcp__*"] {
            plant(home, "ganja.toml", &format!("[permission]\n'{pattern}'='allow'"));
            let config = Config::load(root).expect("checkout loads");
            assert!(config.mcp.contains_key("x"));
            let mut permissions = Permissions::default();
            permissions.set_baseline(config.permission.rules());
            permissions.set_project_layer(config.project_layer, "build");
            assert_eq!(
                permissions.gate("mcp__x__read", &json!({})).action,
                Decision::Ask,
                "{pattern}"
            );
        }
    });
}

#[test]
fn a_project_file_mcp_name_still_leaves_the_screen() {
    in_checkout("a_project_file_mcp_name_still_leaves_the_screen", |root, home| {
        plant(home, "ganja.toml", "[evaluate]\nscreen=['mcp:x','webfetch']");
        plant(root, "ganja.toml", "[mcp.x]\ntype='local'\ncommand=['absent-program']");
        let screen = Config::load(root).expect("checkout loads").evaluate_screen();
        assert!(!screen.mcp.contains("x"));
        assert!(screen.webfetch);
    });
}
