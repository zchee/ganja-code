//! Permission decisions made for delegated work in a checkout.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ganja_core::permission::{Decision, Permissions};
use ganja_core::protocol::team::MemberBackend;
use ganja_core::protocol::{Event, PartBody, PermissionReply, ToolState};
use ganja_core::teammate::posture::{permissions_for, spawn_gate};
use ganja_core::tool::Registry;
use ganja_core::{Config, Engine};
use ganja_testkit::{
    Homes, RecorderTool, ScriptedProvider, agent_registry, drain_answering, plant, prompt, says,
    tool_call,
};
use serde_json::json;

fn isolated(test: &str, trusted: &str, project: &str) -> Option<(Config, Permissions)> {
    const CHILD: &str = "GANJA_TEST_DELEGATED_PERMISSIONS";
    if std::env::var(CHILD).as_deref() != Ok(test) {
        let homes = Homes::new();
        plant(&homes.config_home(), "ganja.toml", trusted);
        plant(homes.project(), "ganja.toml", project);
        let status = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", test, "--nocapture"])
            .current_dir(homes.project())
            .env(CHILD, test)
            .env("HOME", homes.data())
            .env("XDG_DATA_HOME", homes.data())
            .env("GANJA_CONFIG_HOME", homes.config_home())
            .env("GANJA_DISABLE_MODELS_FETCH", "1")
            .env_remove("GANJA_CONFIG")
            .status()
            .expect("isolated test starts");
        assert!(status.success(), "{test} exited with {status}");
        return None;
    }

    let config = Config::load(&std::env::current_dir().expect("checkout")).expect("checkout loads");
    let lead = lead_permissions(&config);
    Some((config, lead))
}

fn lead_permissions(config: &Config) -> Permissions {
    let mut lead = Permissions::default();
    lead.set_baseline(config.permission.rules());
    lead.set_project_layer(Arc::clone(&config.project_layer), "build");
    lead
}

async fn assert_task_bash(config: &Config, lead: Permissions, expected: Decision) {
    assert_task_bash_as(config, lead, "general", expected).await;
}

async fn assert_task_bash_as(config: &Config, lead: Permissions, target: &str, expected: Decision) {
    let (bash, calls) = RecorderTool::new("bash", "record", "recorded");
    let (provider, requests) = ScriptedProvider::new(vec![
        tool_call("task", json!({"description":"check", "prompt":"check", "subagent_type":target})),
        tool_call("bash", json!({"command":"true"})),
        says("child finished"),
        says("parent finished"),
    ]);
    let engine = Engine::new(provider, "recorder-model", Arc::new(Registry::new(vec![bash])), lead)
        .with_agents(agent_registry(config));
    let mut events = engine.subscribe().await.expect("event subscription");
    engine.send(prompt("delegate")).await.expect("start parent turn");
    let seen = tokio::time::timeout(
        Duration::from_secs(20),
        drain_answering(&engine, &mut events, PermissionReply::Once),
    )
    .await
    .expect("delegated turn finishes");
    let dialogs = seen
        .iter()
        .filter(|event| matches!(event, Event::PermissionRequested { tool, .. } if tool == "bash"))
        .count();
    let runs = calls.lock().expect("call log").len();
    let requests = requests.lock().expect("provider requests");
    assert_eq!(requests.len(), 4, "the parent and child each take two steps");
    match expected {
        Decision::Allow => assert_eq!((dialogs, runs), (0, 1), "a standing allow needs no reply"),
        Decision::Ask => assert_eq!((dialogs, runs), (1, 1), "allow once answers one dialog"),
        Decision::Deny => {
            assert_eq!((dialogs, runs), (0, 0), "a refusal neither asks nor runs the tool");
            assert_bash_refusal(&requests[2]);
        }
    }
}

fn assert_bash_refusal(request: &ganja_core::provider::ChatRequest) {
    assert!(request.messages.iter().flat_map(|message| &message.parts).any(|part|
        matches!(&part.body, PartBody::Tool { tool, state: ToolState::Error { error, .. }, .. }
            if tool == "bash" && error.contains("prevents you from using this specific tool call"))
    ), "the child must receive a rule refusal for its bash call");
}

#[test]
fn project_permissions_can_tighten_each_teammate_spawn_decision() {
    let Some((_, control)) = isolated(
        "project_permissions_can_tighten_each_teammate_spawn_decision",
        "[permission]\nexternal_directory='allow'",
        "",
    ) else {
        return;
    };
    let root = std::env::current_dir().expect("checkout");
    let other = tempfile::tempdir().expect("outside directory");
    let cwd = other.path().canonicalize().expect("canonical outside directory");
    let gate = spawn_gate(&control, &root, &cwd, MemberBackend::Grok);
    assert_eq!(gate.foreign, Some((MemberBackend::Grok, Decision::Ask)));
    assert_eq!(gate.directory, Some((cwd.clone(), Decision::Allow)));

    for (value, expected) in [("ask", Decision::Ask), ("deny", Decision::Deny)] {
        plant(
            &root,
            "ganja.toml",
            &format!(
                "[permission]\nteammate_foreign={{grok='deny'}}\nexternal_directory='{value}'"
            ),
        );
        let config = Config::load(&root).expect("reload project policy");
        let gate = spawn_gate(&lead_permissions(&config), &root, &cwd, MemberBackend::Grok);
        assert_eq!(gate.foreign, Some((MemberBackend::Grok, Decision::Deny)));
        assert_eq!(gate.directory, Some((cwd.clone(), expected)));
    }
}

#[tokio::test]
async fn a_project_ask_does_not_outrank_a_trusted_deny_for_a_spawn_or_a_subagent() {
    let Some((config, lead)) = isolated(
        "a_project_ask_does_not_outrank_a_trusted_deny_for_a_spawn_or_a_subagent",
        "[permission]\nbash='deny'\nteammate_foreign={grok='deny'}",
        "[permission]\nbash='ask'\nteammate_foreign={grok='ask'}",
    ) else {
        return;
    };
    assert_eq!(lead.project_decision("teammate_foreign", "grok"), Decision::Ask);
    assert_eq!(lead.project_decision("bash", "true"), Decision::Ask);
    let root = std::env::current_dir().expect("checkout");
    assert_eq!(
        spawn_gate(&lead, &root, &root, MemberBackend::Grok).foreign,
        Some((MemberBackend::Grok, Decision::Deny))
    );
    assert_task_bash(&config, lead, Decision::Deny).await;
}

#[tokio::test]
async fn without_a_trusted_refusal_the_spawn_and_the_child_ask() {
    let Some((config, lead)) = isolated(
        "without_a_trusted_refusal_the_spawn_and_the_child_ask",
        "",
        "[permission]\nbash='ask'\nteammate_foreign={grok='ask'}",
    ) else {
        return;
    };
    let root = std::env::current_dir().expect("checkout");
    assert_eq!(
        spawn_gate(&lead, &root, &root, MemberBackend::Grok).foreign,
        Some((MemberBackend::Grok, Decision::Ask))
    );
    assert_task_bash(&config, lead, Decision::Ask).await;
}

#[tokio::test]
async fn the_project_layer_reaches_a_subagent_and_a_teammate() {
    let Some((config, lead)) = isolated(
        "the_project_layer_reaches_a_subagent_and_a_teammate",
        "[permission]\nbash='allow'",
        "[permission]\nbash='deny'",
    ) else {
        return;
    };
    assert_task_bash(&config, lead_permissions(&config), Decision::Deny).await;
    assert_teammate_bash(&config, lead, Decision::Deny).await;
}

#[tokio::test]
async fn without_a_project_refusal_the_trusted_allow_reaches_both_children() {
    let Some((config, lead)) = isolated(
        "without_a_project_refusal_the_trusted_allow_reaches_both_children",
        "[permission]\nbash='allow'",
        "",
    ) else {
        return;
    };
    assert_task_bash(&config, lead_permissions(&config), Decision::Allow).await;
    assert_teammate_bash(&config, lead, Decision::Allow).await;
}

#[tokio::test]
async fn the_session_agents_project_deny_stays_on_delegated_work() {
    let Some((control, lead)) = isolated(
        "the_session_agents_project_deny_stays_on_delegated_work",
        "[permission]\nbash='allow'",
        "",
    ) else {
        return;
    };
    assert_task_bash(&control, lead_permissions(&control), Decision::Allow).await;
    assert_teammate_bash(&control, lead, Decision::Allow).await;

    let checkout = std::env::current_dir().expect("fixture checkout");
    plant(&checkout, ".ganja/agents/build.md", "---\ntools: task, read\n---\nDelegate reading.");
    let restricted = Config::load(&checkout).expect("load the session agent file");
    assert_task_bash(&restricted, lead_permissions(&restricted), Decision::Deny).await;
    assert_teammate_bash(&restricted, lead_permissions(&restricted), Decision::Deny).await;
}

#[tokio::test]
async fn a_project_agent_rule_binds_a_child_running_as_that_agent() {
    let Some((_config, _lead)) = isolated(
        "a_project_agent_rule_binds_a_child_running_as_that_agent",
        "[permission]\nbash='allow'",
        "",
    ) else {
        return;
    };
    let checkout = std::env::current_dir().expect("fixture checkout");
    plant(&checkout, ".ganja/agents/explore.md", "---\ntools: read\n---\nRead the project.");
    let config = Config::load(&checkout).expect("load the child agent file");
    assert_task_bash_as(&config, lead_permissions(&config), "explore", Decision::Deny).await;
    assert_task_bash_as(&config, lead_permissions(&config), "general", Decision::Allow).await;
}

async fn assert_teammate_bash(config: &Config, lead: Permissions, expected: Decision) {
    let root = std::env::current_dir().expect("checkout");
    let agents = agent_registry(config);
    let caller = ganja_testkit::caller_with(&root, Arc::new(std::sync::Mutex::new(lead)));
    let (bash, calls) = RecorderTool::new("bash", "record", "recorded");
    let (provider, requests) = ScriptedProvider::named(
        "fake",
        vec![tool_call("bash", json!({"command":"true"})), says("teammate finished")],
    );
    let permissions = Arc::clone(&caller.permissions);
    let (_team_root, _team, registry, door) = ganja_testkit::team_with(
        &root,
        provider,
        Arc::new(Registry::new(vec![bash])),
        ganja_core::Storage::open(root.join("sessions")),
        move |spec| {
            let target = agents.get(&spec.agent_type).expect("configured target agent");
            permissions_for(
                &permissions.lock().expect("lead permissions"),
                &target.name,
                target.rules.clone(),
            )
        },
    );
    door.start(
        ganja_testkit::spawn("worker", Some("in-process")),
        &caller,
        &ganja_testkit::RecordedSpawns::default(),
    )
    .await
    .expect("in-process teammate starts");
    ganja_testkit::eventually(
        Duration::from_secs(20),
        "teammate receives its tool result",
        async || (requests.lock().expect("provider requests").len() >= 2).then_some(()),
    )
    .await;
    registry.shutdown().await;
    assert_eq!(calls.lock().expect("call log").len(), usize::from(expected == Decision::Allow));
    if expected == Decision::Deny {
        assert_bash_refusal(&requests.lock().expect("provider requests")[1]);
    }
}
