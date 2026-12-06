//! The plugin store walked end to end: a fixture marketplace on a local
//! path, added and installed through the real [`Store`], then read back
//! through the real config loader — the restart-shaped half of P14's
//! acceptance criterion 6 (the `/plugin` dialog half is the TUI's).
//!
//! Every collision the D473 merge table decides is *reported*, and the report
//! is a `tracing::warn!` nothing used to read back. It is captured here, so
//! "the config wins and says so" is two assertions rather than one assertion
//! and a promise.
//!
//! One binary, one environment-mutating test — the house rule every config
//! suite here follows, because `Config::load_with` consults the global tier
//! and the plugin store through `GANJA_CONFIG_HOME`, and a plain `cargo
//! test` runs a binary's tests on parallel threads. Everything below runs
//! sequentially inside the single `#[test]`, against one pinned temporary
//! home, so nothing here can read a real user's config or plugins.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use ganja_core::command::Registry;
use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV};
use ganja_core::plugin::Store;
use ganja_core::{Config, LspConfig, McpServer};
use ganja_testkit::{LogCapture as Capture, plant};

/// A marketplace holding one plugin that carries all six surfaces — the
/// fixture acceptance criterion 6 names — plus deliberate collisions with
/// the project config below, so precedence is pinned rather than assumed.
fn plant_marketplace(market: &Path) {
    plant(
        market,
        ".claude-plugin/marketplace.json",
        r#"{
          "name": "fixture-market",
          "owner": { "name": "The Suite" },
          "plugins": [
            {
              "name": "full",
              "source": "./plugins/full",
              "description": "one of everything"
            }
          ]
        }"#,
    );

    let plugin = "plugins/full";
    plant(
        market,
        &format!("{plugin}/.claude-plugin/plugin.json"),
        r#"{ "name": "full", "version": "1.0.0", "description": "one of everything" }"#,
    );
    plant(
        market,
        &format!("{plugin}/hooks/hooks.json"),
        r#"{"hooks": {
          "PreToolUse": [
            {"matcher": "Edit", "hooks": [
              {"type": "command", "command": "${CLAUDE_PLUGIN_ROOT}/check.sh"}
            ]}
          ]
        }}"#,
    );
    plant(
        market,
        &format!("{plugin}/.mcp.json"),
        r#"{"mcpServers": {
          "db": {"command": "${CLAUDE_PLUGIN_ROOT}/server", "args": ["--plugin-mode"]}
        }}"#,
    );
    plant(
        market,
        &format!("{plugin}/skills/greeter/SKILL.md"),
        "---\nname: greeter\ndescription: greets\n---\nSay hello.\n",
    );
    // Both commands belong to the plugin, even when a project uses the same key.
    plant(
        market,
        &format!("{plugin}/commands/brief.md"),
        "---\ndescription: brief me\nargument-hint: <topic>\n---\nbrief me on $ARGUMENTS\n",
    );
    plant(market, &format!("{plugin}/commands/taken.md"), "the plugin's version\n");
    // Two agents: `reviewer` collides with the project config's own and must
    // lose to it; `helper` is the one that actually arrives.
    plant(
        market,
        &format!("{plugin}/agents/reviewer.md"),
        "---\nname: reviewer\ndescription: the plugin's reviewer\n---\nReview things.\n",
    );
    plant(
        market,
        &format!("{plugin}/agents/helper.md"),
        "---\nname: helper\ndescription: helps\n---\nHelp out.\n",
    );
    // Two servers: `go` collides with the config's own and must lose to it;
    // `fixturelsp` arrives.
    plant(
        market,
        &format!("{plugin}/.lsp.json"),
        r#"{
          "go": {"command": "plugin-gopls", "extensionToLanguage": {".go": "go"}},
          "fixturelsp": {"command": "fixture-lsp", "args": ["serve"], "extensionToLanguage": {".fx": "fixture"}}
        }"#,
    );
}

/// Trusted hooks, agents and language servers collide with plugin entries;
/// the checkout supplies a skills path and a command in the plugin namespace.
fn plant_project(project: &Path, config_home: &Path) {
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::create_dir_all(project.join("own-skills")).expect("the fixture tree is creatable");
    plant(
        config_home,
        "ganja.toml",
        r#"
          [[hooks.PreToolUse]]
          hooks = [{ type = "command", command = "config-pre.sh" }]

          [agent.reviewer]
          description = "the config's reviewer"

          [lsp.go]
          command = ["config-gopls"]
          extensions = [".go"]
        "#,
    );
    plant(
        project,
        "ganja.toml",
        r#"
          [mcp.plugin_full_db]
          type = "remote"
          url = "https://example.invalid"

          [command."full:taken"]
          template = "the config's version"

          [skills]
          paths = ["./own-skills"]
        "#,
    );
}

#[test]
fn an_installed_plugin_contributes_all_six_surfaces_until_disabled() {
    let home = tempfile::tempdir().expect("a temporary directory");
    let config_home = home.path().join("ganja-home");
    fs::create_dir_all(&config_home).expect("the config home is creatable");

    // SAFETY: this binary holds one environment-mutating test, so nothing
    // else in the process is reading the environment while it is written.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_CONFIG_HOME", home.path().join("config"));
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
        std::env::set_var(CONFIG_HOME_ENV, &config_home);
        std::env::remove_var(CONFIG_ENV);
    }

    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("this binary holds one test, so nothing else has installed one");

    let market = home.path().join("market");
    plant_marketplace(&market);
    let project = home.path().join("project");
    plant_project(&project, &config_home);

    // Before anything is installed, the loader serves exactly the config.
    let bare = Config::load(&project).expect("the project config loads");
    assert_eq!(bare.hooks["PreToolUse"].len(), 1);
    assert!(!bare.command.contains_key("full:taken"));
    assert!(
        bare.disabled_project_entries
            .iter()
            .any(|(file, key)| file.ends_with("ganja.toml") && key == "command.full:taken")
    );
    assert!(!bare.mcp.keys().any(|key| key.starts_with("plugin:")));

    // The store the loader will discover is the one under the config home —
    // the same resolution `GANJA_CONFIG_HOME` moves everything else with.
    let store = Store::discover().expect("the config home resolves");
    let added =
        store.add_marketplace(&market.display().to_string()).expect("a local marketplace adds");
    assert_eq!(added, "fixture-market", "the marketplace file names it");
    store.install("full", "fixture-market").expect("the fixture plugin installs");

    let other = home.path().join("plugin-agent-checkout");
    fs::create_dir_all(other.join(".git")).expect("checkout marker");
    plant(
        &other,
        "ganja.toml",
        "default_agent='helper'\n[command.report]\ntemplate='Report.'\nagent='helper'\n[agent.helper]\ndescription='project description'",
    );
    plant(&other, ".ganja/commands/brief.md", "---\nagent: helper\n---\nSummarize.");
    let scoped = Config::load(&other).expect("load checkout with plugin agent");
    assert_eq!(scoped.default_agent, None);
    assert_eq!(scoped.command["report"].agent, None);
    assert_eq!(scoped.agent["helper"].description.as_deref(), Some("helps"));
    let commands = ganja_core::command::Registry::build(&scoped, &other);
    assert_eq!(commands.get("brief").expect("command file").agent, None);
    let canonical = fs::canonicalize(&other).expect("canonical root");
    for (file, key) in [
        ("ganja.toml", "default_agent"),
        ("ganja.toml", "command.report.agent"),
        ("ganja.toml", "agent.helper"),
        (".ganja/commands/brief.md", "agent"),
    ] {
        assert!(
            scoped.disabled_project_entries.contains(&(canonical.join(file), key.into())),
            "missing {file}: {key}"
        );
    }

    let loaded = Config::load(&project).expect("the project config loads with the plugin");
    let candidate =
        toml::from_str("[mcp.'plugin.full.db']\ntype='remote'\nurl='https://example.invalid'")
            .expect("candidate");
    let path = project.join("prospective.toml");
    let preview = Config::trusted_baseline(&project, &Default::default())
        .expect("trusted baseline")
        .preview_project(candidate, &path)
        .expect("preview");
    assert_eq!(preview.notices, [(path, "mcp.plugin.full.db".to_owned())].into());
    assert_eq!(preview.removals, [vec!["mcp".to_owned(), "plugin.full.db".to_owned()]].into());

    // Hooks append: the plugin's group runs *beside* the config's for the
    // same event, never displacing it — D473's whole point.
    let pre = &loaded.hooks["PreToolUse"];
    assert_eq!(pre.len(), 2, "config group and plugin group, both");
    let ganja_core::HookHandler::Command(first) = &pre[0].hooks[0];
    assert_eq!(first.command, "config-pre.sh", "the config's group is untouched, first");
    let ganja_core::HookHandler::Command(second) = &pre[1].hooks[0];
    assert!(
        second.command.ends_with("/check.sh") && !second.command.contains("${"),
        "the plugin's group follows, its root placeholder substituted: {}",
        second.command
    );

    // MCP arrives namespaced, collision-free by construction.
    assert!(!loaded.mcp.contains_key("plugin_full_db"));
    assert!(loaded.disabled_project_entries.iter().any(|(_, key)| key == "mcp.plugin_full_db"));
    let McpServer::Local(db) = &loaded.mcp["plugin:full:db"] else {
        panic!("the plugin's command entry becomes a local server");
    };
    assert!(db.command[0].ends_with("/server"));
    assert_eq!(db.command[1], "--plugin-mode");

    // Skills roots concat after the config's own, which keeps ranking first.
    assert_eq!(loaded.skills.paths.len(), 2);
    assert_eq!(loaded.skills.paths[0], "./own-skills");
    assert!(
        loaded.skills.paths[1].ends_with("/skills"),
        "the plugin's skills directory is appended: {}",
        loaded.skills.paths[1]
    );

    // Commands arrive under the plugin namespace, including the name the project also used.
    let brief = &loaded.command["full:brief"];
    assert_eq!(brief.template, "brief me on $ARGUMENTS\n");
    assert_eq!(
        brief.description.as_deref(),
        Some("brief me — <topic>"),
        "the file loader's own palette line, not a second parser's"
    );
    assert_eq!(
        loaded.command["full:taken"].template, "the plugin's version\n",
        "the checkout does not replace a plugin command"
    );

    // …and they are commands, not just config keys: the roster a session runs
    // from holds them under the same names, through the one expansion path.
    let commands = Registry::build(&loaded, &project);
    assert_eq!(
        commands.get("full:brief").expect("the plugin's command is in the roster").template,
        "brief me on $ARGUMENTS\n"
    );
    assert_eq!(
        commands.get("full:taken").expect("the plugin command is in the roster").template,
        "the plugin's version\n"
    );

    // Agents merge per key: the config-declared `reviewer` wins its name,
    // the plugin's `helper` arrives.
    assert_eq!(
        loaded.agent["reviewer"].description.as_deref(),
        Some("the config's reviewer"),
        "explicit config wins the collision"
    );
    assert_eq!(loaded.agent["helper"].description.as_deref(), Some("helps"));

    // LSP merges per key under the same rule.
    let Some(LspConfig::Servers(lsp)) = &loaded.lsp else {
        panic!("the lsp key holds the merged server map");
    };
    assert_eq!(
        lsp["go"].command.as_deref(),
        Some(["config-gopls".to_owned()].as_slice()),
        "explicit config wins the collision"
    );
    assert_eq!(
        lsp["fixturelsp"].command.as_deref(),
        Some(["fixture-lsp".to_owned(), "serve".to_owned()].as_slice())
    );

    // `ganja plugin list`'s data and the load path agree because they are
    // one collector's answer: everything the listing names is what the
    // loader just served.
    let listings = store.list().expect("the store lists");
    assert_eq!(listings.len(), 1);
    let listing = &listings[0];
    assert_eq!(listing.name, "full");
    assert!(listing.enabled);
    assert_eq!(listing.marketplace, "fixture-market");
    for component in [
        "hook PreToolUse",
        "mcp db",
        "skills",
        "command brief",
        "command taken",
        "agent helper",
        "agent reviewer",
        "lsp fixturelsp",
        "lsp go",
    ] {
        assert!(
            listing.components.iter().any(|line| line == component),
            "the listing names {component}: {:?}",
            listing.components
        );
    }

    // Every collision the merge table decided said so, naming the plugin and
    // the component — the half that used to be emitted and never read back.
    let logged = capture.logged();
    io::stdout().write_all(logged.as_bytes()).expect("the captured log is printable");
    for (what, named) in [
        ("the config already defines this agent", r#"agent="reviewer""#),
        ("the config already configures this lsp server", r#"server="go""#),
    ] {
        assert!(
            logged.contains(what) && logged.contains(named),
            "the collision over {named} is reported ({what}): {logged}"
        );
    }
    assert!(
        logged.contains(r#"plugin="full""#),
        "and every one of them names the plugin: {logged}"
    );
    assert!(
        !logged.contains(r#"agent="helper""#)
            && !logged.contains(r#"server="fixturelsp""#)
            && !logged.contains(r#"command="full:brief""#),
        "a component nothing collided over is reported by nobody: {logged}"
    );

    // Disabling withdraws every contribution without touching the disk copy.
    store.set_enabled("full", false).expect("the plugin disables");
    let disabled = Config::load(&project).expect("the config loads with the plugin disabled");
    assert_eq!(disabled.hooks["PreToolUse"].len(), 1, "only the config's group");
    assert!(!disabled.mcp.contains_key("plugin:full:db"));
    assert_eq!(disabled.skills.paths, vec!["./own-skills".to_owned()]);
    assert!(!disabled.command.contains_key("full:brief"));
    assert!(
        !disabled.command.contains_key("full:taken"),
        "the disabled plugin supplies neither command"
    );
    assert!(!disabled.agent.contains_key("helper"));
    let Some(LspConfig::Servers(lsp)) = &disabled.lsp else {
        panic!("the config's own lsp map remains");
    };
    assert!(!lsp.contains_key("fixturelsp"));

    // Re-enabling brings them back — the disk copy never moved.
    store.set_enabled("full", true).expect("the plugin re-enables");
    let again = Config::load(&project).expect("the config loads with the plugin back");
    assert_eq!(again.hooks["PreToolUse"].len(), 2);

    // Removal deletes the copy and the state entry; the loader is back to
    // exactly the config, and the marketplace stays added.
    store.remove("full").expect("the plugin removes");
    assert!(!store.plugin_root("full").exists());
    let removed = Config::load(&project).expect("the config loads after removal");
    assert_eq!(removed.hooks["PreToolUse"].len(), 1);
    assert!(store.list().expect("the store lists").is_empty());
    assert!(
        store.state().expect("the state reads").marketplaces.contains_key("fixture-market"),
        "removing a plugin does not forget where it came from"
    );
}
