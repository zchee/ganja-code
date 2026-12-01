//! The REST surface against a live loopback socket: the informational
//! routes, the session round-trips against a seeded store, and the
//! error-mapping table — 404, 409, 400 — each observed through a real route.
//!
//! This is the **TCP** surface. A session's Unix socket serves four routes
//! of it and no others (D505's ruling); which four, and that the rest
//! answer `404` there, is enumerated route by route in `tests/team.rs`.

mod support;

use std::sync::Arc;

use ganja_core::permission::Permissions;
use ganja_core::tool::Registry;
use ganja_core::{Engine, Storage};
use ganja_protocol::Message;
use ganja_testkit::{BlockingTool, ScriptedProvider, says, seed_message, tool_call};
use support::{DEADLINE, base_url, loopback_config};

#[tokio::test]
async fn readiness_is_empty_get_only_and_the_only_unguarded_tcp_route() {
    let mut config = loopback_config();
    config.credentials = Some(support::credentials());
    let handle = ganja_serve::serve(support::engine(), config).await.expect("serve");
    let base = base_url(&handle);
    let client = reqwest::Client::new();
    let response = client.get(format!("{base}/readyz")).send().await.expect("readiness");
    assert_eq!(response.status(), 200);
    assert!(response.bytes().await.expect("body").is_empty());
    for method in [reqwest::Method::HEAD, reqwest::Method::POST, reqwest::Method::PUT] {
        let response = client
            .request(method.clone(), format!("{base}/readyz"))
            .send()
            .await
            .expect("method refusal");
        assert_eq!(response.status(), 401, "{method} does not bypass authentication");
        let response = client
            .request(method.clone(), format!("{base}/readyz"))
            .header("authorization", support::basic())
            .send()
            .await
            .expect("method refusal");
        assert_eq!(response.status(), 405, "{method} is not readiness");
    }
    for path in ["/readyz/", "/global/health", "/readyz/anything"] {
        assert_eq!(client.get(format!("{base}{path}")).send().await.expect("guard").status(), 401);
    }
    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .body("unexpected")
            .send()
            .await
            .expect("body refusal")
            .status(),
        400
    );
    assert_eq!(
        client
            .get(format!("{base}/readyz"))
            .header(ganja_serve::DIRECTORY_HEADER, "/not-this-project")
            .send()
            .await
            .expect("directory refusal")
            .status(),
        400
    );
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn readiness_directory_refusals_do_not_disclose_the_served_directory() {
    let mut config = loopback_config();
    config.credentials = Some(support::credentials());
    let handle = ganja_serve::serve(support::engine(), config).await.expect("serve");
    let base = base_url(&handle);
    let client = reqwest::Client::new();
    for request in [
        client.get(format!("{base}/readyz")).header(ganja_serve::DIRECTORY_HEADER, "/wrong"),
        client.get(format!("{base}/readyz?directory=/wrong")),
    ] {
        let response = request.send().await.expect("directory refusal");
        assert_eq!(response.status(), 400);
        assert!(
            response.bytes().await.expect("body").is_empty(),
            "unauthenticated readiness must not disclose paths"
        );
    }
    handle.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn every_tcp_response_identifies_the_same_journal_epoch() {
    let mut config = loopback_config();
    config.credentials = Some(support::credentials());
    let epoch = config.journal.epoch().to_owned();
    assert!(ganja_protocol::is_uuidv7(&epoch));
    let handle = ganja_serve::serve(support::engine(), config).await.expect("serve");
    let base = base_url(&handle);
    let client = reqwest::Client::new();
    for (path, authorized, body, expected) in [
        ("/readyz", false, "", 200),
        ("/global/health", false, "", 401),
        ("/readyz", false, "invalid body", 400),
        ("/absent", true, "", 404),
    ] {
        let mut request = client.get(format!("{base}{path}")).body(body);
        if authorized {
            request = request.header("authorization", support::basic());
        }
        let response = request.send().await.expect("response");
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()[ganja_serve::EPOCH_HEADER], epoch);
    }
    let mut response = client
        .get(format!("{base}/event"))
        .header("authorization", support::basic())
        .send()
        .await
        .expect("stream");
    assert_eq!(response.headers()[ganja_serve::EPOCH_HEADER], epoch);
    let mut bytes = Vec::new();
    let connected = tokio::time::timeout(DEADLINE, async {
        loop {
            bytes.extend_from_slice(&response.chunk().await.expect("chunk").expect("open stream"));
            if let Some(frame) = support::drain_frames(&mut bytes).into_iter().next() {
                break frame;
            }
        }
    })
    .await
    .expect("connected frame");
    let head = serde_json::from_str::<serde_json::Value>(&connected.data).expect("JSON")["head"]
        .as_str()
        .expect("head")
        .to_owned();
    assert_eq!(head.rsplit_once('-').expect("cursor").0, epoch);
    drop(response);
    handle.shutdown().await.expect("shutdown");
}

/// A persistent engine over a scripted provider, its store seeded with one
/// session, served on a loopback socket.
struct Fixture {
    engine: Arc<Engine>,
    handle: ganja_serve::Handle,
    seeded: ganja_core::SessionId,
    _data: tempfile::TempDir,
}

async fn fixture(
    scripts: Vec<Vec<ganja_core::provider::ProviderEvent>>,
    tools: Registry,
) -> Fixture {
    fixture_with_history(scripts, tools, &[Message::user("hello from the seed")]).await
}

async fn fixture_with_history(
    scripts: Vec<Vec<ganja_core::provider::ProviderEvent>>,
    tools: Registry,
    messages: &[Message],
) -> Fixture {
    let data = ganja_testkit::temp_dir();
    let storage = Storage::open(data.path().join("storage"));
    let seeded = ganja_testkit::seed_session(&storage, 0);
    for message in messages {
        seed_message(&storage, &seeded, message);
    }

    let (provider, _requests) = ScriptedProvider::new(scripts);
    let engine = Arc::new(Engine::persistent(
        provider,
        "scripted-model",
        Arc::new(tools),
        Permissions::default(),
        storage.clone(),
    ));

    let mut config = loopback_config();
    config.storage = Some(storage);
    let handle = ganja_serve::serve(Arc::clone(&engine), config)
        .await
        .expect("a loopback server with no password comes up");

    Fixture { engine, handle, seeded, _data: data }
}

async fn history_fixture() -> Fixture {
    let messages = ["msg-e", "msg-a", "msg-c"].map(|id| {
        let mut message = Message::user(id);
        message.id = id.to_owned().into();
        message.parts[0].id = "part-text".to_owned().into();
        message.time.created = 10;
        message.time.completed = Some(10);
        message
    });
    fixture_with_history(Vec::new(), Registry::new(Vec::new()), &messages).await
}

#[tokio::test]
async fn a_message_read_without_a_bound_preserves_the_raw_history_body() {
    let fixture = history_fixture().await;
    let response =
        reqwest::get(url(&fixture, &format!("/session/{}/message", fixture.seeded.as_str())))
            .await
            .expect("history response");
    assert_eq!(response.status(), 200);
    let body = response.bytes().await.expect("raw history body");
    let expected = concat!(
        r#"[{"id":"msg-a","parts":[{"id":"part-text","text":"msg-a","type":"text"}],"role":"user","time":{"completed":10,"created":10}},"#,
        r#"{"id":"msg-c","parts":[{"id":"part-text","text":"msg-c","type":"text"}],"role":"user","time":{"completed":10,"created":10}},"#,
        r#"{"id":"msg-e","parts":[{"id":"part-text","text":"msg-e","type":"text"}],"role":"user","time":{"completed":10,"created":10}}]"#,
    );
    assert_eq!(body.as_ref(), expected.as_bytes(), "raw history: {body:?}");

    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn a_message_bound_returns_only_ids_that_sort_after_it() {
    let fixture = history_fixture().await;
    let path = format!("/session/{}/message", fixture.seeded.as_str());
    let (status, full) = get_json(&fixture, &path).await;
    assert_eq!(status, 200);
    let full = full.as_array().expect("unbounded transcript");
    for (after, first) in [
        ("msg-e", 3),
        ("msg-c", 2),
        ("msg-0", 0),
        ("msg-b", 1),
        ("msg-z", 3),
        ("msg%2Dc", 2),
        ("", 0),
        ("%zz", 0),
    ] {
        let response = reqwest::get(url(&fixture, &format!("{path}?after={after}")))
            .await
            .expect("bounded history response");
        assert_eq!(response.status(), 200, "after={after}");
        let body = response.bytes().await.expect("raw history body");
        let expected = serde_json::to_vec(&full[first..]).expect("encoded suffix");
        assert_eq!(body.as_ref(), expected.as_slice(), "after={after}: {body:?}");
    }

    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn empty_and_invalid_bounds_are_distinct_from_absent_and_literal_bounds() {
    let messages = ["", "msg-a", "msg-c"].map(|id| {
        let mut message = Message::user(id);
        message.id = id.to_owned().into();
        message
    });
    let fixture = fixture_with_history(Vec::new(), Registry::new(Vec::new()), &messages).await;
    let path = format!("/session/{}/message", fixture.seeded.as_str());
    let (status, full) = get_json(&fixture, &path).await;
    assert_eq!(status, 200);
    let full = full.as_array().expect("unbounded transcript");
    let ids: Vec<_> = full.iter().map(|message| message["id"].as_str().expect("id")).collect();
    assert_eq!(ids, ["", "msg-a", "msg-c"]);

    let (status, bounded) = get_json(&fixture, &format!("{path}?after=")).await;
    assert_eq!(status, 200);
    assert_eq!(bounded, serde_json::json!(full[1..]));

    let (status, invalid) = get_json(&fixture, &format!("{path}?after=msg-z%ZZ")).await;
    assert_eq!(status, 200);
    assert_eq!(invalid, serde_json::json!(full));
    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn the_first_message_bound_wins_when_the_query_repeats_it() {
    let fixture = history_fixture().await;
    let path = format!("/session/{}/message?after=msg-c&after=msg-e", fixture.seeded.as_str());
    let (status, body) = get_json(&fixture, &path).await;
    assert_eq!(status, 200);
    let ids: Vec<_> = body
        .as_array()
        .expect("transcript")
        .iter()
        .map(|m| m["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, ["msg-e"]);
    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn an_invalid_first_message_bound_prevents_a_second_bound() {
    let fixture = history_fixture().await;
    let path = format!("/session/{}/message", fixture.seeded.as_str());
    let (status, full) = get_json(&fixture, &path).await;
    assert_eq!(status, 200);
    let (status, body) = get_json(&fixture, &format!("{path}?after=msg-z%ZZ&after=msg-c")).await;
    assert_eq!(status, 200);
    assert_eq!(body, full);
    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn an_invalid_query_key_before_the_message_bound_prevents_filtering() {
    let fixture = history_fixture().await;
    let path = format!("/session/{}/message", fixture.seeded.as_str());
    let (status, full) = get_json(&fixture, &path).await;
    assert_eq!(status, 200);
    let (status, body) = get_json(&fixture, &format!("{path}?bad%ZZ=value&after=msg-c")).await;
    assert_eq!(status, 200);
    assert_eq!(body, full);
    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn a_message_bound_does_not_change_the_missing_session_refusal() {
    let fixture = history_fixture().await;
    let path = "/session/not-a-stored-session/message";
    let unbounded = reqwest::get(url(&fixture, path)).await.expect("unbounded refusal");
    let bounded =
        reqwest::get(url(&fixture, &format!("{path}?after=msg-c"))).await.expect("bounded refusal");
    assert_eq!(unbounded.status(), 404);
    assert_eq!(bounded.status(), 404);
    assert_eq!(bounded.bytes().await.expect("body"), unbounded.bytes().await.expect("body"));

    fixture.handle.shutdown().await.expect("a clean stop");
}

fn url(fixture: &Fixture, path: &str) -> String {
    format!("{}{path}", base_url(&fixture.handle))
}

async fn get_json(fixture: &Fixture, path: &str) -> (reqwest::StatusCode, serde_json::Value) {
    let response = reqwest::get(url(fixture, path)).await.expect("the route answers");
    let status = response.status();
    let value = response.json::<serde_json::Value>().await.unwrap_or(serde_json::Value::Null);

    (status, value)
}

async fn post_json(
    fixture: &Fixture,
    path: &str,
    body: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(url(fixture, path))
        .header("content-type", "application/json")
        .body(body.to_owned())
        .send()
        .await
        .expect("the route answers");
    let status = response.status();
    let value = response.json::<serde_json::Value>().await.unwrap_or(serde_json::Value::Null);

    (status, value)
}

#[tokio::test]
async fn the_informational_routes_answer_about_this_server() {
    let fixture = fixture(vec![says("hi")], Registry::new(Vec::new())).await;

    let (status, health) = get_json(&fixture, "/global/health").await;
    assert_eq!(status, 200);
    assert_eq!(health["healthy"], true);
    assert_eq!(health["version"], env!("CARGO_PKG_VERSION"));

    let (status, path) = get_json(&fixture, "/path").await;
    assert_eq!(status, 200);
    let cwd = std::env::current_dir().expect("the working directory resolves");
    assert_eq!(path["directory"], cwd.display().to_string());
    assert_eq!(path["root"], cwd.display().to_string());

    // No config was handed over, so the projection is honest about that.
    let (status, config) = get_json(&fixture, "/config").await;
    assert_eq!(status, 200);
    assert_eq!(config, serde_json::json!({}));

    // An engine built without an agent registry has no roster to list.
    let (status, agents) = get_json(&fixture, "/agent").await;
    assert_eq!(status, 200);
    assert_eq!(agents, serde_json::json!([]));

    // The builtin commands are always there, sorted by name.
    let (status, commands) = get_json(&fixture, "/command").await;
    assert_eq!(status, 200);
    let names: Vec<&str> = commands
        .as_array()
        .expect("a listing")
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(names.contains(&"init"), "the builtins are listed: {names:?}");

    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn a_seeded_store_round_trips_through_the_session_routes() {
    let fixture = fixture(vec![says("hi")], Registry::new(Vec::new())).await;
    let seeded = fixture.seeded.as_str().to_owned();

    let (status, listed) = get_json(&fixture, "/session").await;
    assert_eq!(status, 200);
    let ids: Vec<&str> = listed
        .as_array()
        .expect("a listing")
        .iter()
        .filter_map(|session| session["id"].as_str())
        .collect();
    assert!(ids.contains(&seeded.as_str()), "the seeded session is listed: {ids:?}");

    let (status, info) = get_json(&fixture, &format!("/session/{seeded}")).await;
    assert_eq!(status, 200);
    assert_eq!(info["id"], seeded);

    let (status, messages) = get_json(&fixture, &format!("/session/{seeded}/message")).await;
    assert_eq!(status, 200);
    let texts: Vec<&str> = messages
        .as_array()
        .expect("a transcript")
        .iter()
        .flat_map(|message| message["parts"].as_array().into_iter().flatten())
        .filter_map(|part| part["text"].as_str())
        .collect();
    assert_eq!(texts, ["hello from the seed"]);

    // Creating a session points the engine somewhere fresh and says where.
    let before = fixture.engine.session_id();
    let (status, created) = post_json(&fixture, "/session", "").await;
    assert_eq!(status, 200);
    let minted = created["id"].as_str().expect("the new id travels");
    assert_ne!(minted, before.as_str());
    assert_eq!(minted, fixture.engine.session_id().as_str());

    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn the_refusal_table_is_observable_through_the_routes() {
    let fixture = fixture(vec![says("hi")], Registry::new(Vec::new())).await;

    // 404: a session nothing stored answers to.
    let (status, body) = get_json(&fixture, "/session/ses_nothing_here").await;
    assert_eq!(status, 404);
    assert_eq!(body["type"], "not_found");
    assert!(body["message"].as_str().is_some_and(|m| m.contains("ses_nothing_here")));

    let (status, body) =
        post_json(&fixture, "/session/ses_nothing_here/prompt_async", r#"{"text":"hi"}"#).await;
    assert_eq!(status, 404, "a write route names the missing session too: {body}");
    assert_eq!(body["type"], "not_found");

    // 400: a payload that is not the route's JSON.
    let current = fixture.engine.session_id().as_str().to_owned();
    let (status, body) =
        post_json(&fixture, &format!("/session/{current}/prompt_async"), "this is not json").await;
    assert_eq!(status, 400);
    assert_eq!(body["type"], "invalid_request");

    // A field the route does not take is a refusal, not a silent drop.
    let (status, body) = post_json(
        &fixture,
        &format!("/session/{current}/prompt_async"),
        r#"{"text":"hi","surprise":true}"#,
    )
    .await;
    assert_eq!(status, 400, "unknown fields are refused: {body}");

    fixture.handle.shutdown().await.expect("a clean stop");
}

#[tokio::test]
async fn a_streaming_turn_makes_the_engine_busy_and_abort_ends_it() {
    // A turn that blocks inside its tool until cancelled, so the busy window
    // is exactly as wide as the test needs it.
    let (entered_tx, mut entered) = tokio::sync::mpsc::channel(1);
    let tool = BlockingTool::with_entry_signal("blocker", "blocks until cancelled", entered_tx);
    let mut turn = vec![ganja_core::provider::ProviderEvent::TextDelta("starting".to_owned())];
    turn.extend(tool_call("blocker", serde_json::json!({})));
    let fixture = fixture(vec![turn, says("done")], Registry::new(vec![tool])).await;

    let mut direct = fixture.engine.subscribe().await.expect("a subscriber registers");
    let current = fixture.engine.session_id().as_str().to_owned();

    let (status, _) =
        post_json(&fixture, &format!("/session/{current}/prompt_async"), r#"{"text":"go"}"#).await;
    assert_eq!(status, 204);

    tokio::time::timeout(DEADLINE, entered.recv())
        .await
        .expect("the tool starts within the deadline")
        .expect("the tool reports entry");

    // 409: one turn at a time is engine law, and the wire says so.
    let (status, body) =
        post_json(&fixture, &format!("/session/{current}/prompt_async"), r#"{"text":"another"}"#)
            .await;
    assert_eq!(status, 409);
    assert_eq!(body["type"], "conflict");

    // A different stored session cannot be switched to mid-turn either.
    let seeded = fixture.seeded.as_str().to_owned();
    let (status, body) =
        post_json(&fixture, &format!("/session/{seeded}/prompt_async"), r#"{"text":"switch"}"#)
            .await;
    assert_eq!(status, 409, "a resume mid-turn is the same refusal: {body}");

    // Abort ends the turn observably.
    let (status, aborted) = post_json(&fixture, &format!("/session/{current}/abort"), "").await;
    assert_eq!(status, 200);
    assert_eq!(aborted, serde_json::json!(true));

    let events = ganja_testkit::drain(&mut direct).await;
    assert!(
        events.iter().any(|event| matches!(
            event,
            ganja_protocol::Event::MessageFinished {
                reason: ganja_protocol::FinishReason::Cancelled,
                ..
            }
        )),
        "the turn ends cancelled: {events:?}"
    );

    fixture.handle.shutdown().await.expect("a clean stop");
}
