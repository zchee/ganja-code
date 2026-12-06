//! Shell calls judged through the engine, one parsed command at a time.
//!
//! The shell tool is a recorder registered under the shell's id, so the
//! permission gate judges each call exactly as it would a real one while
//! nothing is ever handed to a shell.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use futures::stream::BoxStream;
use ganja_core::Engine;
use ganja_core::permission::{Action, Permissions, Rule};
use ganja_core::protocol::{Command, Event, LearnedPermission, PermissionMode, PermissionReply};
use ganja_core::tool::Registry;
use ganja_testkit::{RecorderTool, ScriptedProvider, drain, says, tool_call};
use serde_json::json;

/// The shell tool's id, which is what the permission rules are written for.
const SHELL: &str = "bash";

const PATIENCE: Duration = Duration::from_secs(10);

/// What the scripted provider was asked, in order.
type Requests = Arc<std::sync::Mutex<Vec<ganja_core::provider::ChatRequest>>>;

fn engine(
    command: &str,
    rules: Vec<Rule>,
) -> (Engine, Arc<std::sync::Mutex<Vec<serde_json::Value>>>, Requests) {
    let (tool, calls) = RecorderTool::new(SHELL, "a shell call", "it ran");
    let (provider, requests) = ScriptedProvider::new(vec![
        tool_call(SHELL, json!({ "command": command })),
        says("the turn is done"),
    ]);
    let mut permissions = Permissions::default();
    permissions.set_baseline(rules);
    let engine =
        Engine::new(provider, "recorder-model", Arc::new(Registry::new(vec![tool])), permissions);

    (engine, calls, requests)
}

async fn prompt(engine: &Engine) {
    engine
        .send(Command::SendPrompt {
            text: "run it".to_owned(),
            mentions: Vec::new(),
            skills: Vec::new(),
            session_mentions: Vec::new(),
            peers: Vec::new(),
        })
        .await
        .expect("an idle engine accepts a prompt");
}

/// The dialog's request for the one call the script makes, answered with a
/// refusal once read so the turn can end.
async fn requested(
    engine: &Engine,
    events: &mut BoxStream<'static, Event>,
) -> Vec<LearnedPermission> {
    let (id, learned) = tokio::time::timeout(PATIENCE, async {
        while let Some(event) = events.next().await {
            if let Event::PermissionRequested { id, learned, .. } = event {
                return (id, learned);
            }
        }
        panic!("the event stream closed before the call asked");
    })
    .await
    .expect("the call asks");
    engine
        .send(Command::ReplyPermission { id, reply: PermissionReply::Reject })
        .await
        .expect("the dialog takes an answer");

    learned
}

/// A deny on a command nested in a substitution refuses the whole call even
/// under bypass, where every ask is answered "once": nothing runs and nobody
/// is asked.
#[tokio::test]
async fn a_deny_rule_refuses_a_command_nested_in_a_substitution_under_bypass() {
    let deny =
        Rule { permission: SHELL.to_owned(), pattern: "printf *".to_owned(), action: Action::Deny };
    let (engine, calls, requests) = engine(r#"true "$(printf a)""#, vec![deny]);
    let mut events = engine.subscribe().await.expect("the first subscriber wins");

    engine
        .send(Command::SetPermissionMode { mode: PermissionMode::Bypass })
        .await
        .expect("an idle engine takes a permission mode");
    prompt(&engine).await;
    let seen = drain(&mut events).await;

    assert!(
        !seen.iter().any(|event| matches!(event, Event::PermissionRequested { .. })),
        "a denied call raises no dialog: {seen:?}"
    );
    assert!(calls.lock().expect("the call log is never poisoned").is_empty(), "the call never ran");
    // What the model reads next is the refusal itself, as the call's result.
    let asked = requests.lock().expect("the request log is never poisoned");
    let after = format!("{:?}", asked.last().expect("the turn asked the model again"));
    assert!(after.contains(ganja_tool::permission_text::DENIED_PREFIX), "{after}");
}

/// The request carries the rules an "always" answer would store, so the
/// dialog can show them: one per command for an inert call.
#[tokio::test]
async fn a_request_for_an_inert_call_carries_what_always_stores() {
    let (engine, _calls, _requests) = engine("printf a | wc -l", Vec::new());
    let mut events = engine.subscribe().await.expect("the first subscriber wins");

    prompt(&engine).await;
    let learned = requested(&engine, &mut events).await;

    assert_eq!(
        learned,
        [
            LearnedPermission { permission: SHELL.to_owned(), pattern: "printf *".to_owned() },
            LearnedPermission { permission: SHELL.to_owned(), pattern: "wc *".to_owned() },
        ]
    );
}

/// A call that is not inert stores nothing, and its request says so by
/// carrying no rules.
#[tokio::test]
async fn a_request_for_a_call_that_is_not_inert_carries_nothing_to_store() {
    let (engine, _calls, _requests) = engine("printf $HOME", Vec::new());
    let mut events = engine.subscribe().await.expect("the first subscriber wins");

    prompt(&engine).await;
    let learned = requested(&engine, &mut events).await;

    assert!(learned.is_empty(), "{learned:?}");
}
