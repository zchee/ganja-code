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

#[tokio::test(flavor = "current_thread")]
async fn a_project_layer_ask_stores_nothing_on_always() {
    // SAFETY: this binary has one test, running on the current thread before any engine starts.
    let _data_home = unsafe { ganja_testkit::redirect_xdg_data_home() };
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
