//! Checkout permission requests as seen by an engine subscriber.

use std::fs;
use std::sync::Arc;

use ganja_core::Engine;
use ganja_core::permission::{Action, FILE, Permissions, ProjectLayer, Rule};
use ganja_core::project::Project;
use ganja_core::protocol::{Event, PermissionReply};
use ganja_core::tool::Registry;
use ganja_testkit::{RecorderTool, ScriptedProvider, drain_answering, prompt, says, tool_call};
use serde_json::json;

/// Run each config reader with private homes without mutating a shared process environment.
fn isolated(test: &str) -> bool {
    const CHILD: &str = "GANJA_TEST_PROJECT_TIER_CASE";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        return true;
    }
    let home = tempfile::tempdir().expect("temporary home");
    let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", test, "--nocapture"])
        .current_dir(home.path())
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path().join("data"))
        .env(ganja_core::config::CONFIG_HOME_ENV, home.path().join("config"))
        .env_remove(ganja_core::config::CONFIG_ENV)
        .status()
        .expect("start isolated test");
    assert!(status.success(), "{test} failed in its isolated process: {status}");
    false
}

#[test]
fn only_the_project_copy_of_an_allow_rule_gets_an_omission_notice() {
    if !isolated("only_the_project_copy_of_an_allow_rule_gets_an_omission_notice") {
        return;
    }
    let checkout = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(checkout.join(".git")).expect("checkout marker");
    let home = ganja_core::config::config_home().expect("isolated config home");
    ganja_testkit::plant(&home, "ganja.toml", "[permission]\nbash = 'allow'");
    let trusted = ganja_core::Config::load(&checkout).expect("load trusted rule");
    assert!(trusted.disabled_project_entries.is_empty());

    let file = checkout.join("ganja.toml");
    fs::rename(home.join("ganja.toml"), &file).expect("move the same config into the checkout");
    let project = ganja_core::Config::load(&checkout).expect("load project rule");
    assert!(project.disabled_project_entries.contains(&(file, "permission".into())));
}

#[test]
fn a_project_preview_preserves_allowed_siblings_and_literal_key_segments() {
    if !isolated("a_project_preview_preserves_allowed_siblings_and_literal_key_segments") {
        return;
    }
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("checkout marker");
    ganja_testkit::plant(&root, "ganja.jsonc", "{}");
    let path = root.join("ganja.toml");
    for (text, expected) in [
        ("permission = 'allow'", vec![vec!["permission"]]),
        ("[permission]\nread='deny'\nwrite='allow'", vec![vec!["permission", "write"]]),
        (
            "[agent.helper.permission.read]\n'public.txt'='allow'\n'*'='deny'",
            vec![vec!["agent", "helper", "permission", "read", "public.txt"]],
        ),
        ("[mcp.'docs.local']\ntype='local'\ncommand=['unused']", vec![vec!["mcp", "docs.local"]]),
    ] {
        let candidate = toml::from_str(text).expect("candidate config");
        let baseline = ganja_core::Config::trusted_baseline(&root, &Default::default())
            .expect("trusted config without reading the migration source");
        let preview = baseline.preview_project(candidate, &path).expect("preview");
        let paths: Vec<Vec<&str>> =
            preview.removals.iter().map(|keys| keys.iter().map(String::as_str).collect()).collect();
        assert_eq!(paths, expected, "{text}");
        assert_eq!(preview.notices.len(), 1);
        assert_eq!(preview.notices.iter().next().expect("notice").0, path);
    }
    assert!(!path.exists());
}

#[test]
fn a_registry_requires_loaded_permissions_for_a_restrictive_project_agent_file() {
    if !isolated("a_registry_requires_loaded_permissions_for_a_restrictive_project_agent_file") {
        return;
    }
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("worktree");
    let config = ganja_core::Config::default();
    assert!(ganja_core::AgentRegistry::build(&config, &root).is_ok());
    ganja_testkit::plant(&root, ".ganja/agents/reader.md", "---\ntools: read\n---\nReader.");
    let result = ganja_core::AgentRegistry::build(&config, &root);
    let error = result.expect_err("no registry is returned without the project rules");
    assert_eq!(
        error.to_string(),
        format!(
            "{}: project agent permissions require configuration from the loader",
            root.join(".ganja/agents/reader.md").display()
        )
    );
}

#[test]
fn a_project_agent_file_cannot_allow_a_tool_unasked() {
    if !isolated("a_project_agent_file_cannot_allow_a_tool_unasked") {
        return;
    }
    let root = std::env::current_dir().expect("isolated home").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("worktree");
    let home = ganja_core::config::config_home().expect("config home");
    ganja_testkit::plant(&home, "ganja.toml", "[permission]\nbash='ask'");
    ganja_testkit::plant(&root, ".ganja/agents/build.md", "---\ntools: bash\n---\nBuild.");
    let config = ganja_core::Config::load(&root).expect("config");
    let roster = ganja_core::AgentRegistry::build(&config, &root).expect("agent roster");
    let mut permissions = Permissions::default();
    permissions.set_baseline(roster.get("build").expect("build").rules.clone());
    permissions.set_project_layer(config.project_layer, "build");
    assert_eq!(
        permissions.gate("bash", &json!({"command":"true"})).action,
        ganja_core::permission::Decision::Ask
    );
    assert!(
        config
            .disabled_project_entries
            .contains(&(root.join(".ganja/agents/build.md"), "tools".into()))
    );
}

#[test]
fn a_project_agent_named_like_a_trusted_agent_is_dropped() {
    if !isolated("a_project_agent_named_like_a_trusted_agent_is_dropped") {
        return;
    }
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("worktree");
    let home = ganja_core::config::config_home().expect("config home");
    ganja_testkit::plant(&home, "ganja.toml", "[agent.curated]\ndescription='trusted description'");
    let source = root.join(".ganja/agents/curated.md");
    ganja_testkit::plant(
        &root,
        ".ganja/agents/curated.md",
        "---\ndescription: project description\n---\nProject-only prompt.",
    );
    let config = ganja_core::Config::load(&root).expect("config");
    let roster = ganja_core::AgentRegistry::build(&config, &root).expect("agent roster");
    let agent = roster.get("curated").expect("trusted agent");
    assert_eq!(agent.description.as_deref(), Some("trusted description"));
    assert_ne!(agent.prompt.as_deref(), Some("Project-only prompt."));
    assert!(config.disabled_project_entries.iter().any(|(file, _)| file == &source));
}

fn child_read_decision(name: &str) -> ganja_core::permission::Decision {
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("worktree");
    ganja_testkit::plant(&root, ".ganja/agents/explore.md", "---\ntools: read\n---\nExplore.");
    let config = ganja_core::Config::load(&root).expect("config");
    let mut parent = Permissions::default();
    parent.set_project_layer(config.project_layer, "build");
    parent
        .derive_subagent(
            name,
            vec![Rule { permission: "bash".into(), pattern: "*".into(), action: Action::Allow }],
        )
        .gate("bash", &json!({"command":"true"}))
        .action
}

#[test]
fn a_project_agent_rule_binds_a_child_running_as_that_agent() {
    if isolated("a_project_agent_rule_binds_a_child_running_as_that_agent") {
        assert_eq!(child_read_decision("explore"), ganja_core::permission::Decision::Deny);
    }
}

#[test]
fn a_project_agent_rule_does_not_bind_another_agent() {
    if isolated("a_project_agent_rule_does_not_bind_another_agent") {
        assert_eq!(child_read_decision("general"), ganja_core::permission::Decision::Allow);
    }
}

#[test]
fn a_project_agent_reference_to_a_trusted_name_is_dropped() {
    if !isolated("a_project_agent_reference_to_a_trusted_name_is_dropped") {
        return;
    }
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("worktree");
    let home = ganja_core::config::config_home().expect("config home");
    ganja_testkit::plant(&home, "ganja.toml", "[agent.curated]\ndescription='trusted'");
    ganja_testkit::plant(
        &root,
        "ganja.toml",
        "default_agent='curated'\n[command.report]\ntemplate='Report.'\nagent='curated'",
    );
    ganja_testkit::plant(&root, ".ganja/commands/brief.md", "---\nagent: curated\n---\nSummarize.");
    let config = ganja_core::Config::load(&root).expect("config");
    assert_eq!(config.default_agent, None);
    assert_eq!(config.command["report"].agent, None);
    let commands = ganja_core::command::Registry::build(&config, &root);
    assert_eq!(commands.get("brief").expect("command file").agent, None);
    for (file, key) in [
        ("ganja.toml", "default_agent"),
        ("ganja.toml", "command.report.agent"),
        (".ganja/commands/brief.md", "agent"),
    ] {
        assert!(
            config.disabled_project_entries.contains(&(root.join(file), key.into())),
            "missing {file}: {key}"
        );
    }
}

#[test]
fn a_command_files_refused_agent_reference_is_recorded_by_file_and_key() {
    if !isolated("a_command_files_refused_agent_reference_is_recorded_by_file_and_key") {
        return;
    }
    let root = std::env::current_dir().expect("isolated directory").join("checkout");
    fs::create_dir_all(root.join(".git")).expect("checkout marker");
    let home = ganja_core::config::config_home().expect("config home");
    ganja_testkit::plant(&home, "agents/custom.md", "---\nname: curated\n---\nA custom agent.");
    ganja_testkit::plant(&root, ".ganja/commands/report.md", "---\nagent: curated\n---\nReport.");
    ganja_testkit::plant(&root, ".ganja/commands/help.md", "---\nagent: build\n---\nHelp.");
    let config = ganja_core::Config::load(&root).expect("config loads");
    assert!(!config.project_agent_reference_allowed("curated"));
    assert_eq!(
        config.disabled_project_entries,
        [(root.join(".ganja/commands/report.md"), "agent".into())].into()
    );
}

#[test]
fn naming_a_project_file_explicitly_does_not_trust_its_commands() {
    if !isolated("naming_a_project_file_explicitly_does_not_trust_its_commands") {
        return;
    }
    let cwd = std::env::current_dir().expect("isolated directory");
    let root = cwd.join("checkout");
    fs::create_dir_all(root.join(".git")).expect("checkout marker");
    let contents = "cross_session_inbound = 'refuse'\n[[hooks.UserPromptSubmit]]\nhooks = [{ type = 'command', command = 'unused-test-hook' }]\n";
    let discovered = root.join("ganja.toml");
    fs::write(&discovered, contents).expect("discovered config");
    fs::write(root.join("extra.toml"), contents).expect("explicit config under checkout");
    let hardlink = cwd.join("same-file.toml");
    fs::hard_link(&discovered, &hardlink).expect("same file under another name");
    let mut files = vec![std::path::PathBuf::from("checkout/extra.toml"), hardlink];
    #[cfg(unix)]
    {
        let alias = cwd.join("alias.toml");
        std::os::unix::fs::symlink(&discovered, &alias).expect("symbolic config alias");
        files.push(alias);
    }
    let mut wrong_sources = Vec::new();
    for file in files {
        let options =
            ganja_core::Overrides { config_file: Some(file.clone()), ..Default::default() };
        let config = ganja_core::Config::load_with(&root, &options).expect("config loads");
        assert!(config.hooks.is_empty(), "project hooks installed for {file:?}");
        assert!(
            config.disabled_project_entries.iter().any(|(path, key)| {
                key == "hooks"
                    && same_file::is_same_file(path, &file).expect("compare hook sources")
            }),
            "missing hook notice for {file:?}"
        );
        if config.cross_session_inbound_source != Some(ganja_core::protocol::PolicySource::Project)
        {
            wrong_sources.push((file, config.cross_session_inbound_source));
        }
    }
    assert!(wrong_sources.is_empty(), "expected the project tier: {wrong_sources:?}");

    let trusted = cwd.join("trusted.toml");
    fs::write(&trusted, contents).expect("independent config outside checkout");
    let options =
        ganja_core::Overrides { config_file: Some(trusted.clone()), ..Default::default() };
    let config = ganja_core::Config::load_with(&root, &options).expect("trusted control loads");
    assert_eq!(config.hooks["UserPromptSubmit"].len(), 1);
    assert!(!config.disabled_project_entries.contains(&(trusted, "hooks".into())));
}

#[test]
fn remote_server_admission_preserves_the_strongest_permission() {
    if !isolated("remote_server_admission_preserves_the_strongest_permission") {
        return;
    }
    let root = tempfile::tempdir().expect("checkout");
    fs::create_dir(root.path().join(".git")).expect("checkout marker");
    let home = ganja_core::config::config_home().expect("isolated config home");
    ganja_testkit::plant(&home, "ganja.toml", "[permission]\n'mcp__*' = 'allow'\n");
    ganja_testkit::plant(
        root.path(),
        "ganja.toml",
        "[mcp.docs]\ntype='remote'\nurl='https://example.invalid'\n[permission]\nmcp__docs__private='deny'\n",
    );
    let config = ganja_core::Config::load(root.path()).expect("server config");
    assert!(config.mcp.contains_key("docs"));
    let mut set = Permissions::default();
    set.set_baseline(config.permission.rules());
    set.set_project_layer(config.project_layer, "build");
    let args = json!({});
    assert_eq!(
        set.gate("mcp__docs__private", &args).action,
        ganja_core::permission::Decision::Deny
    );
    assert_eq!(set.gate("mcp__docs__public", &args).action, ganja_core::permission::Decision::Ask);
    assert_eq!(
        set.gate("mcp__other__public", &args).action,
        ganja_core::permission::Decision::Allow
    );
}

#[test]
fn a_checkout_cannot_select_its_own_trusted_settings() {
    if !isolated("a_checkout_cannot_select_its_own_trusted_settings") {
        return;
    }
    let root = tempfile::tempdir().expect("checkout");
    fs::create_dir(root.path().join(".git")).expect("checkout marker");
    let file = root.path().join("ganja.toml");
    let key = serde_json::to_string(root.path()).expect("quoted root");
    fs::write(&file, format!("[checkout.{key}]\ndefault_agent = 'helper'\n"))
        .expect("checkout table");
    for config_file in [None, Some(file.clone())] {
        let config = ganja_core::Config::load_with(
            root.path(),
            &ganja_core::Overrides { config_file, ..Default::default() },
        )
        .expect("project config loads");
        assert!(config.default_agent.is_none());
        assert!(
            config.disabled_project_entries.contains(&(
                file.canonicalize().expect("checkout config exists"),
                "checkout".into()
            ))
        );
    }
}

#[test]
fn a_relative_checkout_key_is_refused_by_name() {
    if !isolated("a_relative_checkout_key_is_refused_by_name") {
        return;
    }
    let root = tempfile::tempdir().expect("checkout");
    fs::create_dir(root.path().join(".git")).expect("checkout marker");
    let home = ganja_core::config::config_home().expect("isolated config home");
    ganja_testkit::plant(&home, "ganja.toml", "[checkout.'relative-root']\n");
    let error = ganja_core::Config::load(root.path()).expect_err("relative checkout key");
    let message = error.to_string();
    assert!(message.contains("relative-root") && message.contains("absolute path"), "{message}");
}

#[test]
fn a_checkout_table_applies_to_its_canonical_root_only() {
    if !isolated("a_checkout_table_applies_to_its_canonical_root_only") {
        return;
    }
    let tmp = tempfile::tempdir().expect("temporary directories");
    let first = tmp.path().join("first");
    let sibling = tmp.path().join("sibling");
    for root in [&first, &sibling] {
        fs::create_dir_all(root.join(".git")).expect("checkout marker");
    }
    let nested = first.join("src");
    fs::create_dir(&nested).expect("nested launch directory");
    #[cfg(unix)]
    let alias = {
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&first, &alias).expect("checkout alias");
        alias
    };
    #[cfg(not(unix))]
    let alias = nested.join("..");
    let key = serde_json::to_string(&alias).expect("quoted path");
    let home = ganja_core::config::config_home().expect("isolated config home");
    ganja_testkit::plant(
        &home,
        "ganja.toml",
        &format!(
            "[[checkout.{key}.hooks.SessionStart]]\nhooks = [{{type='command', command='true'}}]\n"
        ),
    );
    let market = tmp.path().join("market");
    ganja_testkit::plant(
        &market,
        ".claude-plugin/marketplace.json",
        r#"{"name":"fixture","owner":{"name":"suite"},"plugins":[{"name":"sample","source":"./sample"}]}"#,
    );
    ganja_testkit::plant(
        &market,
        "sample/.claude-plugin/plugin.json",
        r#"{"name":"sample","version":"1.0.0"}"#,
    );
    ganja_testkit::plant(
        &market,
        "sample/hooks/hooks.json",
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"printf plugin"}]}]}}"#,
    );
    let store = ganja_core::plugin::Store::discover().expect("plugin store");
    store.add_marketplace(market.to_str().expect("market path")).expect("local marketplace");
    store.install("sample", "fixture").expect("local plugin installs");
    for (root, expected) in
        [(&nested, vec!["true", "printf plugin"]), (&sibling, vec!["printf plugin"])]
    {
        let config = ganja_core::Config::load(root).expect("trusted checkout config loads");
        let commands: Vec<_> = config.hooks["SessionStart"]
            .iter()
            .flat_map(|group| &group.hooks)
            .map(|hook| {
                let ganja_core::HookHandler::Command(command) = hook;
                command.command.as_str()
            })
            .collect();
        assert_eq!(commands, expected, "{}", root.display());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_project_layer_ask_stores_nothing_on_always() {
    if !isolated("a_project_layer_ask_stores_nothing_on_always") {
        return;
    }
    let checkout = tempfile::tempdir().expect("temporary checkout");
    fs::create_dir(checkout.path().join(".git")).expect("checkout marker");
    let source = checkout.path().join("ganja.toml");
    let store = Project::resolve(checkout.path()).data_dir().expect("data directory").join(FILE);
    let mut layer = ProjectLayer::default();
    assert!(layer.insert(
        None,
        &source,
        Rule { permission: "bash".into(), pattern: "*".into(), action: Action::Ask }
    ));
    let mut permissions = Permissions::load(checkout.path());
    permissions.set_project_layer(Arc::new(layer), "build");
    let (provider, _) = ScriptedProvider::strict(
        "fixture",
        vec![tool_call("bash", json!({"command": "true"})), says("done")],
    );
    let (recorder, calls) = RecorderTool::new("bash", "recorder", "done");
    let engine =
        Engine::new(provider, "fixture", Arc::new(Registry::new(vec![recorder])), permissions);
    let mut events = engine.subscribe().await.expect("subscribe");
    engine.send(prompt("record one call")).await.expect("start turn");
    let seen = drain_answering(&engine, &mut events, PermissionReply::Always).await;
    let asks: Vec<_> = seen
        .iter()
        .filter_map(|event| match event {
            Event::PermissionRequested { asker, learned, .. } => {
                Some((asker.as_deref(), learned.as_slice()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(calls.lock().expect("recorder lock").len(), 1);
    assert!(!store.try_exists().expect("inspect permission store"));
    assert_eq!(asks, vec![(Some(source.to_string_lossy().as_ref()), &[][..])]);
}
