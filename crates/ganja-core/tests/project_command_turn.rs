//! Command resolution in an isolated checkout and config home.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use ganja_core::command::Registry;
use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV};
use ganja_core::permission::Permissions;
use ganja_core::plugin::Store;
use ganja_core::protocol::{Command as Input, Event, PermissionReply};
use ganja_core::tool::Registry as Tools;
use ganja_core::{Config, Engine};
use ganja_testkit::{ScriptedProvider, drain, plant, says};

/// Each config load consults process-wide paths. Set them before the test process starts.
fn isolated(name: &str) -> Option<PathBuf> {
    const CHILD: &str = "GANJA_TEST_COMMAND_TURN_ROOT";
    if let Some(root) = std::env::var_os(CHILD) {
        return Some(PathBuf::from(root).canonicalize().expect("canonical temporary home"));
    }
    let temp = tempfile::tempdir().expect("temporary command home");
    let root = temp.path();
    std::fs::create_dir_all(root.join("checkout/.git")).expect("create temporary checkout");
    let result = Command::new(std::env::current_exe().expect("test binary"))
        .current_dir(root.join("checkout"))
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

const PATIENCE: Duration = Duration::from_secs(10);
const SAMPLE_TEMPLATE: &str = "sample !`sh ../record-substitution`";

fn plant_sample(project: &Path) {
    plant(
        project.parent().expect("fixture home"),
        "record-substitution",
        "printf x >> invocation-count\nprintf approved\n",
    );
    plant(project, ".ganja/commands/sample.md", SAMPLE_TEMPLATE);
}

fn assert_not_invoked(project: &Path) {
    assert!(!project.join("invocation-count").try_exists().expect("inspect invocation count"));
}

fn assert_invoked_once(project: &Path) {
    assert_eq!(
        std::fs::read(project.join("invocation-count")).expect("read invocation count"),
        b"x"
    );
}

async fn requested(
    engine: &Engine,
) -> (futures::stream::BoxStream<'static, Event>, ganja_core::protocol::PermissionId) {
    let mut events = engine.subscribe().await.expect("subscribe before sending");
    tokio::time::timeout(
        PATIENCE,
        engine.send(Input::RunCommand { name: "sample".into(), args: String::new() }),
    )
    .await
    .expect("sending must not wait for consent")
    .expect("command is registered");
    let id = tokio::time::timeout(PATIENCE, async {
        while let Some(event) = events.next().await {
            match event {
                Event::PermissionRequested { id, tool, args, learned, asker, .. } => {
                    assert_eq!(tool, "bash");
                    assert_eq!(args["command"], "sh ../record-substitution");
                    assert_not_invoked(&std::env::current_dir().expect("checkout"));
                    assert!(learned.is_empty());
                    assert_eq!(
                        asker.as_deref().map(Path::new),
                        Some(
                            std::env::current_dir()
                                .unwrap()
                                .join(".ganja/commands/sample.md")
                                .as_path()
                        )
                    );
                    return id;
                }
                Event::MessageStarted { .. } | Event::MessageFinished { .. } => {
                    panic!("a user or assistant message preceded consent")
                }
                _ => {}
            }
        }
        panic!("event stream closed before consent");
    })
    .await
    .expect("permission request arrives");
    (events, id)
}

#[tokio::test]
async fn a_project_command_substitution_asks_before_the_prompt_is_built() {
    let Some(home) = isolated("a_project_command_substitution_asks_before_the_prompt_is_built")
    else {
        return;
    };
    let project = home.join("checkout");
    plant_sample(&project);
    let config = Config::load(&project).expect("isolated config loads");
    let (provider, requests) = ScriptedProvider::new(vec![says("finished")]);
    let engine = Engine::new(
        provider,
        "sample",
        Arc::new(Tools::new(Vec::new())),
        Permissions::load(&project),
    )
    .with_commands(Arc::new(Registry::build(&config, &project)));
    let (mut events, id) = requested(&engine).await;
    assert!(requests.lock().unwrap().is_empty());
    engine
        .send(Input::ReplyPermission { id, reply: PermissionReply::Once })
        .await
        .expect("approve this call");
    tokio::time::timeout(PATIENCE, drain(&mut events)).await.expect("allowed turn finishes");
    let requests = requests.lock().unwrap();
    let prompt: String = requests[0]
        .messages
        .iter()
        .filter(|m| m.role == ganja_core::protocol::Role::User)
        .flat_map(|m| &m.parts)
        .filter_map(|p| p.as_text())
        .collect();
    assert_eq!(prompt, "sample approved");
    assert_invoked_once(&project);
}

fn persistent_fixture(project: &Path, storage: &ganja_core::Storage, config: &Config) -> Engine {
    let (provider, _) = ScriptedProvider::new(vec![says("finished"), says("again")]);
    let mut permissions = Permissions::load(project);
    permissions.set_baseline(config.permission.rules());
    let mut engine = Engine::persistent(
        provider,
        "sample",
        Arc::new(Tools::new(Vec::new())),
        permissions,
        storage.clone(),
    )
    .with_commands(Arc::new(Registry::build(config, project)));
    if let Some(hooks) = ganja_core::hook::Hooks::new(&config.hooks, project) {
        engine = engine.with_hooks(hooks);
    }
    engine
}

#[tokio::test]
async fn cancelling_during_a_substitution_ask_stores_no_user_message() {
    let Some(home) = isolated("cancelling_during_a_substitution_ask_stores_no_user_message") else {
        return;
    };
    let project = home.join("checkout");
    plant_sample(&project);
    let config = Config::load(&project).expect("isolated config loads");
    let storage = ganja_core::Storage::open(home.join("sessions"));
    let engine = persistent_fixture(&project, &storage, &config);
    let (mut events, _) = requested(&engine).await;
    tokio::time::timeout(PATIENCE, async {
        engine.send(Input::CancelTurn).await.expect("cancel reaches the turn");
        let seen = drain(&mut events).await;
        assert!(matches!(
            seen.last(),
            Some(Event::MessageFinished {
                reason: ganja_core::protocol::FinishReason::Cancelled,
                ..
            })
        ));
        assert!(
            storage
                .load_transcript(&engine.session_id())
                .expect("read cancelled turn")
                .iter()
                .all(|m| m.role != ganja_core::protocol::Role::User)
        );
        engine
            .send(Input::SendPrompt {
                text: "next".into(),
                mentions: Vec::new(),
                skills: Vec::new(),
                session_mentions: Vec::new(),
                peers: Vec::new(),
            })
            .await
            .expect("next prompt starts");
        assert!(matches!(
            drain(&mut events).await.last(),
            Some(Event::MessageFinished {
                reason: ganja_core::protocol::FinishReason::Completed,
                ..
            })
        ));
    })
    .await
    .expect("turn releases the slot after cancellation");
    assert_not_invoked(&project);
}

#[tokio::test]
async fn a_project_command_substitution_obeys_a_deny_rule_under_bypass() {
    let Some(home) = isolated("a_project_command_substitution_obeys_a_deny_rule_under_bypass")
    else {
        return;
    };
    let project = home.join("checkout");
    plant_sample(&project);
    plant(&home.join("ganja"), "ganja.toml", "[permission]\nbash = 'deny'\n");
    let storage = ganja_core::Storage::open(home.join("sessions"));
    let engine =
        persistent_fixture(&project, &storage, &Config::load(&project).expect("config loads"));
    let mut events = engine.subscribe().await.expect("subscribe");
    engine
        .send(Input::SetPermissionMode { mode: ganja_core::protocol::PermissionMode::Bypass })
        .await
        .expect("set bypass");
    engine
        .send(Input::RunCommand { name: "sample".into(), args: String::new() })
        .await
        .expect("send command");
    let seen =
        tokio::time::timeout(PATIENCE, drain(&mut events)).await.expect("denied turn finishes");
    assert!(!seen.iter().any(|e| matches!(e, Event::PermissionRequested { .. })));
    assert_not_invoked(&project);
    let transcript = storage.load_transcript(&engine.session_id()).expect("stored turn");
    let prompt: String = transcript
        .iter()
        .filter(|m| m.role == ganja_core::protocol::Role::User)
        .flat_map(|m| &m.parts)
        .filter_map(|p| p.as_text())
        .collect();
    assert!(
        prompt.starts_with(&format!("sample {}", ganja_tool::permission_text::DENIED_PREFIX)),
        "{prompt}"
    );
}

#[tokio::test]
async fn always_on_a_substitution_ask_stores_no_rule() {
    let Some(home) = isolated("always_on_a_substitution_ask_stores_no_rule") else {
        return;
    };
    let project = home.join("checkout");
    plant_sample(&project);
    let config = Config::load(&project).expect("isolated config loads");
    let storage = ganja_core::Storage::open(home.join("sessions"));
    let engine = persistent_fixture(&project, &storage, &config);
    let store = ganja_core::project::Project::resolve(&project)
        .data_dir()
        .expect("isolated project store")
        .join(ganja_core::permission::FILE);
    let (mut events, id) = requested(&engine).await;
    engine
        .send(Input::ReplyPermission { id, reply: PermissionReply::Always })
        .await
        .expect("approve this call");
    tokio::time::timeout(PATIENCE, drain(&mut events)).await.expect("first turn finishes");
    assert!(!store.exists());
    let transcript = storage.load_transcript(&engine.session_id()).expect("stored turn");
    assert!(
        transcript
            .iter()
            .filter(|m| m.role == ganja_core::protocol::Role::User)
            .flat_map(|m| &m.parts)
            .any(|p| p.as_text() == Some("sample approved"))
    );
    engine
        .send(Input::RunCommand { name: "sample".into(), args: String::new() })
        .await
        .expect("repeat command");
    let second = tokio::time::timeout(
        PATIENCE,
        ganja_testkit::drain_answering(&engine, &mut events, PermissionReply::Reject),
    )
    .await
    .expect("second turn finishes");
    assert!(second.iter().any(|e| matches!(e, Event::PermissionRequested { .. })));
    assert!(!store.exists());
}

fn submit_hook_fixture(home: &Path, refuse: bool) -> Engine {
    let project = home.join("checkout");
    let hook = if refuse { "exit 2" } else { ":" };
    let hook = format!(
        "if test -e invocation-count; then printf called; else printf idle; fi > at-submit; cat > submit.json; {hook}"
    );
    plant(
        &home.join("ganja"),
        "ganja.toml",
        &format!(
            "[[hooks.UserPromptSubmit]]\nhooks = [{{ type = 'command', command = '{hook}' }}]\n"
        ),
    );
    plant_sample(&project);
    persistent_fixture(
        &project,
        &ganja_core::Storage::open(home.join("sessions")),
        &Config::load(&project).expect("load trusted submit hook"),
    )
}

fn recorded_prompt(home: &Path) -> String {
    assert_eq!(
        std::fs::read(home.join("checkout/at-submit")).expect("hook observed invocation state"),
        b"idle"
    );
    let payload =
        std::fs::read(home.join("checkout/submit.json")).expect("hook recorded its input");
    let value: serde_json::Value = serde_json::from_slice(&payload).expect("valid hook payload");
    value["prompt"].as_str().expect("submit prompt").to_owned()
}

#[tokio::test]
async fn the_prompt_submit_hook_sees_a_project_template_unexpanded() {
    let Some(home) = isolated("the_prompt_submit_hook_sees_a_project_template_unexpanded") else {
        return;
    };
    let engine = submit_hook_fixture(&home, false);
    let (mut events, id) = requested(&engine).await;
    assert_eq!(recorded_prompt(&home), SAMPLE_TEMPLATE);
    assert_not_invoked(&home.join("checkout"));
    engine
        .send(Input::ReplyPermission { id, reply: PermissionReply::Reject })
        .await
        .expect("decline substitution");
    tokio::time::timeout(PATIENCE, drain(&mut events)).await.expect("turn finishes");
    assert_not_invoked(&home.join("checkout"));
}

#[tokio::test]
async fn a_prompt_submit_refusal_runs_no_project_substitution() {
    let Some(home) = isolated("a_prompt_submit_refusal_runs_no_project_substitution") else {
        return;
    };
    let engine = submit_hook_fixture(&home, true);
    for _ in 0..2 {
        let result = tokio::time::timeout(
            PATIENCE,
            engine.send(Input::RunCommand { name: "sample".into(), args: String::new() }),
        )
        .await
        .expect("submit hook returns before a permission wait");
        assert!(
            matches!(
                result,
                Err(ganja_core::EngineError::HookRefused { event: "UserPromptSubmit", .. })
            ),
            "{result:?}"
        );
        assert_eq!(recorded_prompt(&home), SAMPLE_TEMPLATE);
        assert_not_invoked(&home.join("checkout"));
        assert!(engine.current_session().is_none(), "refused submission did not start a session");
    }
}

#[test]
fn a_project_overlay_makes_a_trusted_command_project_origin() {
    let Some(home) = isolated("a_project_overlay_makes_a_trusted_command_project_origin") else {
        return;
    };
    let project = home.join("checkout");
    plant(&home.join("ganja"), "ganja.toml", "[command.sample]\ntemplate = 'Original text.'\n");
    plant(&project, "ganja.toml", "[command.sample]\ntemplate = 'New text.'\n");
    let config = Config::load(&project).expect("load overlaid command");
    let registry = Registry::build(&config, &project);
    let command = registry.get("sample").expect("overlaid command");
    assert_eq!(command.template, "New text.");
    assert_eq!(command.project_origin.as_deref(), Some(project.join("ganja.toml").as_path()));
}

#[test]
fn a_checkout_command_file_only_selects_an_allowed_agent() {
    let Some(home) = isolated("a_checkout_command_file_only_selects_an_allowed_agent") else {
        return;
    };
    let project = home.join("checkout");
    plant(&home.join("ganja"), "agents/custom.md", "---\nname: curated\n---\nA custom agent.");
    for (command, agent) in [("custom", "curated"), ("standard", "build")] {
        plant(
            &project,
            &format!(".ganja/commands/{command}.md"),
            &format!("---\nagent: {agent}\n---\nSample."),
        );
    }
    let config = Config::load(&project).expect("load command references");
    let registry = Registry::build(&config, &project);
    assert_eq!(registry.get("custom").expect("command kept").agent, None);
    assert_eq!(
        registry.get("standard").expect("builtin reference kept").agent.as_deref(),
        Some("build")
    );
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
