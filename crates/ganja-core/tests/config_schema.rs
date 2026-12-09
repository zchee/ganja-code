//! `schema/ganja-config.schema.json`, checked against the loader it
//! describes.
//!
//! Spec: none upstream — opencode publishes its own config schema, and this
//! is parity rather than a divergence. What is ported is the *idea* that a
//! schema and its loader can drift apart silently; this file is what keeps
//! them from doing that, in both directions:
//!
//! - **Code → schema.** [`Config`] and the two MCP shapes are all
//!   `#[serde(deny_unknown_fields)]`. Feeding the real loader one bogus key
//!   makes serde's derived `Deserialize` impl report `"unknown field `x`,
//!   expected one of `a`, `b`, ...`` — `toml::de::Error` only overrides
//!   `serde::de::Error::custom`, so that enumeration is serde's own
//!   unmodified wording. [`expected_fields`] parses it back out, and the tests
//!   below assert that set equals the schema's own `properties` keys — so a
//!   field added to a struct and forgotten in the schema fails here, not in
//!   an editor that silently stopped complaining about it.
//! - **Schema, on its own.** The schema must compile under Draft 2020-12, a
//!   document naming everything this build understands must validate against
//!   it, and the refusals the schema itself can express (`output_limit: 0`,
//!   an unknown key) must be refused by it.
//!
//! One binary, one environment-mutating test — the house rule every other
//! config suite here follows, because `Config::load_with` always consults the
//! global config tier and a plain `cargo test` runs a binary's tests on
//! parallel threads. The schema-only checks need no config discovery at all
//! and are safe to run as their own tests alongside it.

use std::collections::BTreeSet;
use std::path::Path;
use std::{env, fs};

use ganja_core::config::{CONFIG_ENV, CONFIG_HOME_ENV};
use ganja_core::{Config, ConfigError, Overrides};
use regex::Regex;
use serde_json::{Value, json};

/// The schema, parsed once per test. `include_str!` ties this file to the
/// schema under `schema/` at compile time — moving one without the other is
/// a build error, not a silent drift.
fn schema() -> Value {
    serde_json::from_str(include_str!("../../../schema/ganja-config.schema.json"))
        .expect("the schema is valid JSON")
}

/// The `properties` keys of `schema()`, or of one of its `$defs`.
fn schema_keys(schema: &Value, def: Option<&str>) -> BTreeSet<String> {
    let object = match def {
        Some(name) => &schema["$defs"][name],
        None => schema,
    };
    object["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("{def:?} has a properties object"))
        .keys()
        .cloned()
        .collect()
}

/// Parses the backtick-quoted field names out of serde's own
/// `"unknown field \`x\`, expected one of \`a\`, \`b\`, ..."` wording —
/// `OneOf`'s `Display` impl, reached through
/// `serde::de::Error::unknown_field`'s default implementation, which
/// `toml::de::Error` does not override. Panics on a message that does not
/// contain "expected" at all, since that means the probe below did not trip
/// the refusal it was written to trip.
fn expected_fields(message: &str) -> BTreeSet<String> {
    let after_expected =
        message.split_once("expected").unwrap_or_else(|| panic!("no \"expected\" in: {message}")).1;
    let backtick_quoted = Regex::new(r"`([^`]+)`").expect("a fixed pattern compiles");
    backtick_quoted.captures_iter(after_expected).map(|capture| capture[1].to_owned()).collect()
}

/// Loads `text` as the sole project-tier config file under `project`, the way
/// discovery would, and returns the parse error's message.
fn bogus_key_error(project: &Path, text: &str) -> String {
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::write(project.join("ganja.toml"), text).expect("the fixture file is writable");

    let error = Config::load_with(project, &Overrides::default())
        .expect_err("a bogus key is refused by name");
    let ConfigError::Parse { message, .. } = error else {
        panic!("expected a parse failure, got {error:?}");
    };
    message
}

/// A document naming every top-level key this build understands, and both
/// MCP shapes with every field they carry — the same coverage
/// `an_mcp_entry_carries_everything_the_two_shapes_hold` gives the loader's
/// own suite, reused here so the schema is checked against a document that
/// actually exercises it rather than an empty one.
const KITCHEN_SINK: &str = r#"
"$schema" = "./schema/ganja-config.schema.json"
model = "anthropic/claude-sonnet-5"
small_model = "anthropic/claude-haiku-4.5"
default_provider = "anthropic"
default_agent = "build"
effort = "high"
instructions = ["AGENTS.md"]
theme = "dracula"
theme_mode = "dark"
shell = "/bin/zsh"
memory = true
snapshot = false
auto_compact_threshold = 75

[agent.plan]
description = "plans"
mode = "primary"

[agents]
concurrency = 2

[teammates]
shim_turn_timeout = 900
shell = "/bin/zsh -f"
pane_share = 60

[claude_code]
idle_bound = 900

[permission]
bash = "ask"

[keybinds]
redraw = "f6"

[command.commit]
template = "commit $ARGUMENTS"
description = "commit"

[mcp.fs]
type = "local"
command = ["bun", "x", "server"]
cwd = "tools"
environment = { TOKEN = "x" }
timeout = 1234
output_limit = 4096

[mcp.hub]
type = "remote"
url = "https://mcp.example/mcp"
headers = { Authorization = "Bearer x" }
enabled = false
timeout = 5000
output_limit = 8192

[mcp.auth]
type = "remote"
url = "https://oauth.example/mcp"
oauth = {}

[[hooks.PreToolUse]]
matcher = "Edit"
hooks = [{ type = "command", command = "./check.sh", timeout = 5 }]

[lsp.rust]
command = ["rust-analyzer"]

[provider.local-llama]
dialect = "openai-chat-completions"
base_url = "http://127.0.0.1:8080"
key_env = "LOCAL_LLAMA_KEY"
headers = { X-Custom = "1" }

[provider.proxy]
dialect = "openai-responses"
base_url = "https://responses.example/v1"

[provider.chatgpt.options]
service_tier = "priority"
parallel_tool_calls = true
custom_tools = ["bash"]
include = ["web_search_call.action.sources"]
reasoning = { context = "all_turns" }
text = { verbosity = "low" }
stream_options = { include_obfuscation = false }
tool_choice = "auto"
server_tools = [{ type = "web_search", search_context_size = "low" }]
client_metadata = { lane = "w1" }
access_programs = { beta = true }

[provider.chatgpt.options.model."gpt-5.6-sol"]
service_tier = "ultrafast"

[provider.openai.options]
service_tier = "flex"
temperature = 0.2
top_p = 0.9
top_logprobs = 3
max_output_tokens = 4096
max_tool_calls = 8
prompt_cache_key = "ganja"
prompt_cache_retention = "24h"
prompt_cache_options = { mode = "auto", ttl = "1h", comparison_response_id = "resp_1" }
truncation = "auto"
safety_identifier = "anon"
user = "anon"
metadata = { lane = "w1" }
moderation = { model = "omni-moderation-latest", policy = "default" }
reasoning = { summary = "concise", mode = "standard" }
include = ["message.output_text.logprobs"]
tool_choice = { type = "web_search" }
context_management = [{ type = "compaction", compact_threshold = 400000 }]

[webfetch]
allow_private = true

[evaluate]
screen = ["webfetch", "websearch", "mcp:github", "mcp:plugin:foo:bar"]

[skills]
paths = ["~/.claude/skills"]
urls = ["https://example/skills"]

[tui]
notifications = ["turn-complete", "approval-requested"]
notification_method = "bel"

[tui.statusline]
elements = ["git", "model", "context", "rate", "held", "task-list", "deadline", "tokens", "session", "cwd", "todos"]
max_width = 160
detail = true

[openrouter]
server_tools = ["web_search", "datetime"]
"#;

/// [`KITCHEN_SINK`] as the JSON value a JSON Schema validator takes.
///
/// The document is written once, in the format the loader reads, and the
/// schema-only half of this file converts it rather than keeping a second
/// copy: two hand-maintained spellings of "every key this build understands"
/// would drift, which is the exact failure this binary exists to catch.
fn kitchen_sink() -> Value {
    toml::from_str(KITCHEN_SINK).expect("the fixture is a valid config document")
}

/// The single environment-mutating test in this binary: everything that
/// needs the real loader (and therefore `Config::load_with`'s global-tier
/// discovery) lives here, sequentially, sharing one pinned `HOME`/
/// `XDG_CONFIG_HOME` so nothing here can read a real user's config and
/// nothing races another test over the same process-wide variables.
#[test]
fn the_schema_matches_what_the_real_loader_accepts() {
    let home = tempfile::tempdir().expect("a temporary directory");

    // SAFETY: this binary holds one environment-mutating test, so nothing
    // else in the process is reading the environment while it is written.
    unsafe {
        env::set_var("HOME", home.path());
        env::set_var("XDG_CONFIG_HOME", home.path().join("config"));
        env::set_var("XDG_DATA_HOME", home.path().join("data"));
        env::remove_var(CONFIG_HOME_ENV);
        env::remove_var(CONFIG_ENV);
    }

    let schema = schema();

    the_loader_names_exactly_the_top_level_keys_the_schema_lists(&home.path().join("top"), &schema);
    the_loader_names_exactly_the_fields_a_local_mcp_entry_accepts(
        &home.path().join("mcp-local"),
        &schema,
    );
    the_loader_names_exactly_the_fields_a_remote_mcp_entry_accepts(
        &home.path().join("mcp-remote"),
        &schema,
    );
    the_loader_names_exactly_the_keys_a_responses_options_table_accepts(
        &home.path().join("responses-options"),
        &schema,
    );
    the_loader_names_exactly_the_keys_an_evaluate_table_accepts(
        &home.path().join("evaluate"),
        &schema,
    );
    let checkout = home.path().join("checkout-fields");
    let message = bogus_key_error(&checkout, "[checkout.'/example']\nzzz_schema_probe = 1\n");
    assert_eq!(expected_fields(&message), schema_keys(&schema, Some("CheckoutConfig")));
    let message =
        bogus_key_error(&checkout, "[checkout.'/example'.teammates]\nzzz_schema_probe = 1\n");
    let fields = schema["$defs"]["CheckoutConfig"]["properties"]["teammates"]["properties"]
        .as_object()
        .expect("checkout teammate fields")
        .keys()
        .cloned()
        .collect();
    assert_eq!(expected_fields(&message), fields);
    the_cloud_table_is_strict_and_trusted(&home.path().join("cloud"), &schema);
    the_kitchen_sink_document_loads_through_the_real_loader(&home.path().join("kitchen-sink"));
    the_loader_refuses_a_non_loopback_mcp_url_that_the_schema_alone_would_accept(
        &home.path().join("non-loopback"),
    );
    the_loader_refuses_a_project_declared_endpoint_that_the_schema_alone_would_accept(
        &home.path().join("project-endpoint"),
    );
    the_loader_refuses_the_per_id_narrowing_the_schema_alone_cannot_express(
        &home.path().join("per-id"),
    );
    the_loader_and_the_schema_both_refuse_a_key_neither_id_reads(&home.path().join("excluded"));
    the_loader_and_schema_agree_on_provider_variable_names(&home.path().join("provider-variables"));
}

fn the_loader_and_schema_agree_on_provider_variable_names(project: &Path) {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    let mut cases = Vec::new();
    for name in ["GANJA_SERVER_PASSWORD", "GANJA_SERVER_USERNAME", "GANJA_CLOUD_PASSWORD"] {
        for configured in [
            name.to_owned(),
            name.to_ascii_lowercase(),
            name.replace("GANJA", "Ganja"),
            format!("{name}="),
            format!("{name}=x"),
        ] {
            cases.push((configured, false));
        }
    }
    for name in ["FOO KEY", "1FOO", " FOO_KEY", "FOO_KEY ", "FOO\0KEY", ""] {
        cases.push((name.to_owned(), false));
    }
    cases.extend([("FOO_KEY".to_owned(), true), ("_x1".to_owned(), true)]);
    fs::create_dir_all(project.join(".git")).expect("fixture repository");
    // Loaded as the file `--config` names — a trusted, non-discovered tier —
    // because a declared endpoint no longer loads from a discovered project
    // file at all, and what these probes measure is the variable-name rule,
    // not the tier.
    let trusted = tempfile::tempdir().expect("a config directory outside the checkout");
    let explicit = trusted.path().join("explicit.toml");
    for (name, expected) in cases {
        let instance = json!({"provider": {"fixture": {
            "dialect": "openai-chat-completions", "base_url": "https://provider.invalid",
            "key_env": name,
        }}});
        let document = toml::to_string(&instance).expect("config serializes");
        fs::write(&explicit, document).expect("config file");
        assert_eq!(
            Config::load_with(
                project,
                &Overrides { config_file: Some(explicit.clone()), ..Overrides::default() },
            )
            .is_ok(),
            expected,
            "loader acceptance of {name:?}"
        );
        assert_eq!(validator.is_valid(&instance), expected, "schema acceptance of {name:?}");
    }
}

fn the_cloud_table_is_strict_and_trusted(project: &Path, schema: &Value) {
    let document = r#"
[cloud]
provisioner = "example"
username = "worker-owner"
no_reply_email = "worker@example.invalid"
git_host = "example.invalid"
[cloud.bootstrap]
repository = "https://example.invalid/repository.git"
reference = "main"
branch_prefix = "workers"
"#;
    let config: Config = toml::from_str(document).expect("the complete cloud table decodes");
    assert!(!config.cloud.as_ref().expect("cloud settings").liveness_watch);
    assert_eq!(
        schema
            .pointer("/$defs/CloudConfig/properties/liveness_watch/default")
            .and_then(|v| v.as_bool()),
        Some(false),
        "the schema must advertise polling as opt-in"
    );
    assert_eq!(
        config.cloud.as_ref().expect("cloud settings").no_reply_email,
        "worker@example.invalid"
    );
    let validator = jsonschema::validator_for(schema).expect("the schema compiles");
    let value: toml::Value = toml::from_str(document).expect("valid TOML");
    let value = serde_json::to_value(value).expect("JSON-compatible config");
    assert!(validator.is_valid(&value), "the cloud schema accepts its complete table");
    for (setting, accepted) in [("true", true), ("false", true), ("\"true\"", false)] {
        let document = document.replace("[cloud]", &format!("[cloud]\nliveness_watch = {setting}"));
        let value: toml::Value = toml::from_str(&document).expect("valid TOML");
        assert_eq!(toml::from_str::<Config>(&document).is_ok(), accepted, "loader: {setting}");
        assert_eq!(
            validator.is_valid(&serde_json::to_value(value).unwrap()),
            accepted,
            "schema: {setting}"
        );
    }

    for (table, definition) in [("cloud", "CloudConfig"), ("cloud.bootstrap", "CloudBootstrap")] {
        let message = bogus_key_error(project, &format!("[{table}]\nzzz_schema_probe = 1\n"));
        assert_eq!(expected_fields(&message), schema_keys(schema, Some(definition)));
    }
    let message = bogus_key_error(project, document);
    assert!(message.contains("cloud") && message.contains("trusted tiers"), "{message}");

    let trusted = tempfile::tempdir().expect("a config directory outside the checkout");
    let explicit = trusted.path().join("trusted.toml");
    fs::write(&explicit, document).expect("write trusted config");
    fs::remove_file(project.join("ganja.toml")).expect("remove project config");
    let loaded = Config::load_with(
        project,
        &Overrides { config_file: Some(explicit), ..Overrides::default() },
    );
    assert!(loaded.is_ok(), "an explicit config is trusted: {loaded:?}");
}

/// Code → schema, for [`Config`] itself: a bogus top-level key makes serde
/// enumerate every field it does accept, and that enumeration must be
/// exactly the schema's top-level `properties` — no more (a stale schema key
/// nothing loads any more), no fewer (a struct field the schema forgot).
fn the_loader_names_exactly_the_top_level_keys_the_schema_lists(project: &Path, schema: &Value) {
    let message = bogus_key_error(project, "zzz_schema_probe = 1\n");
    let loader_fields = expected_fields(&message);
    let schema_fields = schema_keys(schema, None);

    assert_eq!(
        loader_fields, schema_fields,
        "Config's own fields (from serde's refusal: {message:?}) must be exactly \
         the schema's top-level properties"
    );
}

/// Code → schema, for `McpLocal`: the same probe, aimed at an MCP entry
/// nested inside a real config document, so the error is the one a person
/// configuring a local server would actually see.
fn the_loader_names_exactly_the_fields_a_local_mcp_entry_accepts(project: &Path, schema: &Value) {
    let message = bogus_key_error(
        project,
        "[mcp.fs]\ntype = \"local\"\ncommand = [\"x\"]\nzzz_schema_probe = 1\n",
    );
    let loader_fields = expected_fields(&message);
    // `type` is the enum's internal tag: serde strips it from the map before
    // `McpLocal`'s own `deny_unknown_fields` ever sees it, so it never
    // appears in this refusal — but the schema still needs it as a property
    // to discriminate `oneOf` between the two shapes. Accounted for
    // explicitly rather than silently, the same way the top-level probe
    // above does not need to (`Config::schema` really is named `$schema`).
    let schema_fields: BTreeSet<String> =
        schema_keys(schema, Some("McpLocal")).into_iter().filter(|key| key != "type").collect();

    assert_eq!(
        loader_fields, schema_fields,
        "McpLocal's own fields (from serde's refusal: {message:?}) must be exactly \
         the schema's McpLocal properties, minus the `type` tag"
    );
}

/// Code → schema, for `McpRemote` — the highest-churn shape of the two,
/// having grown `output_limit` (W5a) and `oauth` (W5b) since the draft this
/// schema started from.
fn the_loader_names_exactly_the_fields_a_remote_mcp_entry_accepts(project: &Path, schema: &Value) {
    let message = bogus_key_error(
        project,
        "[mcp.hub]\ntype = \"remote\"\nurl = \"https://x/mcp\"\nzzz_schema_probe = 1\n",
    );
    let loader_fields = expected_fields(&message);
    let schema_fields: BTreeSet<String> =
        schema_keys(schema, Some("McpRemote")).into_iter().filter(|key| key != "type").collect();

    assert_eq!(
        loader_fields, schema_fields,
        "McpRemote's own fields (from serde's refusal: {message:?}) must be exactly \
         the schema's McpRemote properties, minus the `type` tag"
    );
}

/// Code → schema, for `ResponsesOptions` — the shape **D563** added, and the
/// one with the most keys in this file. The probe goes under
/// `[provider.chatgpt.options]` because that is where a person writes one, so
/// the refusal is the one they would actually read.
fn the_loader_names_exactly_the_keys_a_responses_options_table_accepts(
    project: &Path,
    schema: &Value,
) {
    let message = bogus_key_error(project, "[provider.chatgpt.options]\nzzz_schema_probe = 1\n");
    let loader_fields = expected_fields(&message);
    let schema_fields = schema_keys(schema, Some("ResponsesOptions"));

    assert_eq!(
        loader_fields, schema_fields,
        "ResponsesOptions' own fields (from serde's refusal: {message:?}) must be exactly \
         the schema's ResponsesOptions properties"
    );
}

/// Code → schema, for `EvaluateConfig` — **D567**'s table, whose one key
/// decides what leaves the machine, so a key the loader grew and the schema
/// never described would be one an editor could not warn about.
fn the_loader_names_exactly_the_keys_an_evaluate_table_accepts(project: &Path, schema: &Value) {
    let message = bogus_key_error(project, "[evaluate]\nzzz_schema_probe = 1\n");
    let loader_fields = expected_fields(&message);
    let schema_fields = schema_keys(schema, Some("EvaluateConfig"));

    assert_eq!(
        loader_fields, schema_fields,
        "EvaluateConfig's own fields (from serde's refusal: {message:?}) must be exactly \
         the schema's EvaluateConfig properties"
    );
}

/// **The per-id narrowing is the loader's alone**, and this is the evidence.
///
/// Both ids `$ref` one `ResponsesOptions` in the schema, so the schema
/// describes the *union* of what the two accept — an editor cannot know which
/// id a key is legal under, and `properties.chatgpt` pointing at a narrowed
/// copy would break the drift enumeration above, which compares serde's one
/// struct against one definition. The narrowing is therefore
/// `check_responses_options`', measured against the wire's own lists, and a
/// document the seat would 400 is refused at load with the key, the id and the
/// probe date in the sentence. Asserted rather than commented, so that a later
/// schema that *can* express it is a visible test change.
fn the_loader_refuses_the_per_id_narrowing_the_schema_alone_cannot_express(project: &Path) {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");

    for (document, expected) in [
        (
            "[provider.chatgpt.options]\ntemperature = 0.2\n",
            "provider \"chatgpt\" cannot carry `options.temperature`: the ChatGPT seat rejects it \
             (`Unsupported parameter: temperature`, probe 2026-09-16); it is an `openai` key",
        ),
        (
            "[provider.chatgpt.options]\nservice_tier = \"flex\"\n",
            "provider \"chatgpt\" cannot carry `options.service_tier = \"flex\"`: the ChatGPT \
             seat rejects it (`Unsupported service_tier: flex`, probe 2026-09-16); the seat takes \
             default, priority, ultrafast",
        ),
        // Since the 2026-09-17 probe the narrowing runs both ways: the
        // platform refuses a tier and a key the seat takes, and the seat
        // refuses a key the platform takes.
        (
            "[provider.openai.options]\nservice_tier = \"ultrafast\"\n",
            "provider \"openai\" cannot carry `options.service_tier = \"ultrafast\"`: the OpenAI \
             platform rejects it (a 500, `Invalid service_tier argument`, probe 2026-09-17); the \
             platform takes auto, default, flex, priority",
        ),
        (
            "[provider.openai.options]\naccess_programs = { cyber = \"standard\" }\n",
            "provider \"openai\" cannot carry `options.access_programs`: the OpenAI platform \
             rejects it (`The access_programs parameter is not enabled for this organization.`, \
             probe 2026-09-17); it is a `chatgpt` key",
        ),
        (
            "[provider.chatgpt.options]\ncontext_management = [{ type = \"compaction\" }]\n",
            "provider \"chatgpt\" cannot carry `options.context_management`: the ChatGPT seat \
             accepts it and does nothing with it (no compaction item and no fewer input tokens on \
             a 56k-token transcript past a 20k threshold, probe 2026-09-17); it is an `openai` key",
        ),
    ] {
        let message = bogus_key_error(project, document);
        assert_eq!(message, expected);

        let instance: Value =
            toml::from_str(document).expect("the refused document is still valid TOML");
        assert!(
            validator.is_valid(&instance),
            "the schema describes the union of both ids' keys, on purpose: {document}"
        );
    }
}

/// A key **neither** id reads is refused by both halves — the one narrowing
/// the schema can express, because it is a property nothing declares rather
/// than a property one id declares.
///
/// `background` is the example on purpose: it holds state across requests,
/// which this build's `store: false` posture has nowhere to put, so it is
/// excluded from both ids by decision rather than by measurement.
fn the_loader_and_the_schema_both_refuse_a_key_neither_id_reads(project: &Path) {
    let message = bogus_key_error(project, "[provider.chatgpt.options]\nbackground = true\n");
    assert!(
        message.contains("unknown field `background`"),
        "an excluded key is refused by name: {message}"
    );

    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    let instance = json!({ "provider": { "chatgpt": { "options": { "background": true } } } });
    assert!(
        !validator.is_valid(&instance),
        "additionalProperties: false on ResponsesOptions should refuse it too"
    );

    // A *value* neither id takes is the same case one level down: `scale` was
    // refused by the seat (2026-09-16) and by the platform (2026-09-17), so the
    // schema's enum drops it while the decode type keeps it, which is what lets
    // the loader say which backend refused it.
    for (id, expected) in [
        (
            "chatgpt",
            "provider \"chatgpt\" cannot carry `options.service_tier = \"scale\"`: the ChatGPT \
             seat rejects it (`Unsupported service_tier: scale`, probe 2026-09-16); the seat takes \
             default, priority, ultrafast",
        ),
        (
            "openai",
            "provider \"openai\" cannot carry `options.service_tier = \"scale\"`: the OpenAI \
             platform rejects it (`Invalid value: 'scale'. Supported values are: 'auto', \
             'default', 'fast', 'flex', and 'priority'.`, probe 2026-09-17); the platform takes \
             auto, default, flex, priority",
        ),
    ] {
        let document = format!("[provider.{id}.options]\nservice_tier = \"scale\"\n");
        assert_eq!(bogus_key_error(project, &document), expected);

        let instance = json!({ "provider": { id: { "options": { "service_tier": "scale" } } } });
        assert!(!validator.is_valid(&instance), "the schema's ServiceTier enum refuses scale");
    }
}

/// A document naming every top-level key, and both MCP shapes with every
/// field, must load through the real loader without complaint — the other
/// half of [`a_kitchen_sink_document_also_validates_against_the_schema`],
/// which checks the same text against the schema alone.
///
/// Read as the file `--config` names rather than as a discovered project
/// file: the sink declares endpoints, which only the trusted tiers may do,
/// and what this probe measures is that every key loads, not which tier may
/// write one. The tier refusal has its own probe below.
fn the_kitchen_sink_document_loads_through_the_real_loader(project: &Path) {
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    let trusted = tempfile::tempdir().expect("a config directory outside the checkout");
    let explicit = trusted.path().join("explicit.toml");
    fs::write(&explicit, KITCHEN_SINK).expect("the fixture file is writable");

    Config::load_with(project, &Overrides { config_file: Some(explicit), ..Overrides::default() })
        .expect("a document naming every key this build understands loads");
}

/// The other rule no keyword can spell: a declared endpoint is a valid
/// *shape* wherever it is written — the schema accepts it, as it must, since
/// JSON Schema cannot know which file a document came from — and the loader
/// refuses it from a discovered project file, naming the file and the key.
/// See [`the_schema_accepts_what_only_the_loader_can_refuse`] for the
/// schema-side statement of the same split over the MCP loopback rule.
fn the_loader_refuses_a_project_declared_endpoint_that_the_schema_alone_would_accept(
    project: &Path,
) {
    let document = "[provider.local-llama]\ndialect = \"openai-chat-completions\"\n\
                    base_url = \"http://127.0.0.1:11434/v1\"\n";
    let instance: Value = toml::from_str(document).expect("the document is valid TOML");
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    assert!(
        validator.is_valid(&instance),
        "the schema describes the shape; the tier is the loader's to know"
    );

    let message = bogus_key_error(project, document);
    assert!(message.contains("provider.local-llama"), "{message}");
    assert!(message.contains("trusted tiers"), "{message}");
    assert!(!message.contains("127.0.0.1"), "the refusal echoes no URL: {message}");
}

/// What the schema cannot express, documented as evidence rather than a
/// comment: a `webfetch`-style loopback rule lives in [`check_mcp`], not in
/// any keyword `format: "uri"` can spell, so the schema alone would accept a
/// plaintext, non-loopback MCP URL that the real loader refuses. See
/// [`the_schema_accepts_what_only_the_loader_can_refuse`] for the schema-side
/// half of the same document.
fn the_loader_refuses_a_non_loopback_mcp_url_that_the_schema_alone_would_accept(project: &Path) {
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::write(
        project.join("ganja.toml"),
        "[mcp.hub]\ntype = \"remote\"\nurl = \"http://example.com/mcp\"\n",
    )
    .expect("the fixture file is writable");

    let error = Config::load_with(project, &Overrides::default())
        .expect_err("a plaintext non-loopback MCP URL puts headers on the wire in the clear");
    let ConfigError::Parse { message, .. } = error else {
        panic!("expected a parse failure");
    };
    assert!(message.contains("loopback"), "the refusal should name why: {message}");
}

/// The schema on its own: compiles under Draft 2020-12, with no external
/// resolution needed since every `$ref` here is local (`#/$defs/...`).
#[test]
fn the_schema_is_a_valid_draft_2020_12_document() {
    jsonschema::validator_for(&schema()).expect("the schema compiles under Draft 2020-12");
}

/// **AC-0.10.** The `provider` table's `propertyNames.not.enum` is
/// [`PROVIDERS`](ganja_core::provider::PROVIDERS), as a set, in both
/// directions.
///
/// It is the same code→schema drift this whole suite is about, over the one
/// value that is not a struct field: `check_providers` refuses a `provider`
/// entry naming a shipped id, and the schema is where an editor says so before
/// the loader is ever run. Until **D555** nothing compared the two and the
/// enum was three ids stale — an editor accepted `[provider.openrouter]`,
/// which the loader then refused — so this is the pin that stops it drifting
/// again, and it is asserted **both** ways: an id that ships and is missing
/// here is an editor that accepts what will not load, and an id here that no
/// longer ships is an editor refusing an entry that would work.
///
/// Since **D563** the list is `PROVIDERS` **minus the two Responses ids**: an
/// entry for `chatgpt` or `openai` now means something — a curated `options`
/// table — so refusing the name outright would refuse a document that loads.
/// The two are `properties` instead, and this test asserts that split rather
/// than working around it.
#[test]
fn the_schemas_builtin_refusal_list_is_exactly_what_this_build_ships() {
    let schema = schema();
    let provider = &schema["properties"]["provider"];
    let listed: BTreeSet<String> = provider["propertyNames"]["not"]["enum"]
        .as_array()
        .expect("the provider table refuses builtin ids by enumerating them")
        .iter()
        .map(|id| id.as_str().expect("every entry is a provider id").to_owned())
        .collect();
    let configurable: BTreeSet<String> = provider["properties"]
        .as_object()
        .expect("the two Responses ids are named properties")
        .keys()
        .cloned()
        .collect();
    let shipped: BTreeSet<String> =
        ganja_core::provider::PROVIDERS.iter().map(|id| (*id).to_owned()).collect();

    assert_eq!(
        configurable,
        BTreeSet::from(["chatgpt".to_owned(), "openai".to_owned()]),
        "only the two Responses ids take an `options` entry (D563)"
    );
    assert!(
        listed.is_disjoint(&configurable),
        "an id cannot be both refused by name and configurable: {:?}",
        listed.intersection(&configurable).collect::<Vec<_>>()
    );
    assert_eq!(
        &listed | &configurable,
        shipped,
        "the schema's builtin list and `PROVIDERS` have drifted; the `$comment` \
         beside the enum names both sites"
    );
}

/// A **config-declared** entry still needs both halves of its endpoint
/// (**D563**).
///
/// The struct's two fields became [`Option`] so that a builtin's `options`
/// entry could exist at all, which means serde no longer refuses an entry that
/// declares half an endpoint — `check_providers` does. The schema keeps
/// `required` for the declared shape regardless, because an editor is the one
/// place somebody finds out before running anything.
#[test]
fn a_config_declared_endpoint_is_still_required_to_declare_one() {
    let schema = schema();

    assert_eq!(
        schema["$defs"]["ProviderConfig"]["required"],
        json!(["dialect", "base_url"]),
        "the declared-endpoint shape keeps both required fields"
    );
    assert!(
        schema["$defs"]["ProviderConfig"]["properties"].get("options").is_none(),
        "a config-declared endpoint takes no `options`"
    );

    let validator = jsonschema::validator_for(&schema).expect("the schema compiles");
    for instance in [
        json!({ "provider": { "proxy": { "dialect": "openai-responses" } } }),
        json!({ "provider": { "proxy": {
            "dialect": "openai-responses", "base_url": "https://p", "options": {}
        } } }),
    ] {
        assert!(!validator.is_valid(&instance), "the schema should refuse {instance}");
    }
}

/// The schema, on its own, validates the same kitchen-sink document the
/// loader half of this suite feeds the real loader — the schema-only twin of
/// [`the_kitchen_sink_document_loads_through_the_real_loader`].
#[test]
fn a_kitchen_sink_document_also_validates_against_the_schema() {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    let instance: Value = kitchen_sink();

    let errors: Vec<String> =
        validator.iter_errors(&instance).map(|error| error.to_string()).collect();
    assert!(
        errors.is_empty(),
        "a document naming every key this build understands should validate cleanly: {errors:?}"
    );
}

/// Refusals the schema itself can express must actually refuse — each case
/// starts from the kitchen sink (so it is otherwise valid) and breaks exactly
/// one thing the schema has a keyword for.
#[test]
fn the_schema_refuses_what_it_has_a_keyword_for() {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    let mut sink: Value = kitchen_sink();

    sink["mcp"]["fs"]["output_limit"] = json!(0);
    assert!(
        !validator.is_valid(&sink),
        "output_limit: 0 is refused by check_mcp naming the server; the schema's \
         minimum should refuse it too"
    );

    let mut sink: Value = kitchen_sink();
    sink["zzz_schema_probe"] = json!(1);
    assert!(
        !validator.is_valid(&sink),
        "an unknown top-level key is a hard load error; additionalProperties: false \
         should refuse it too"
    );

    let mut sink: Value = kitchen_sink();
    sink["mcp"]["auth"]["oauth"]["scope"] = json!("read");
    assert!(
        !validator.is_valid(&sink),
        "McpOauth is an empty struct with deny_unknown_fields; the schema's \
         additionalProperties: false on McpOauth should refuse an extra key too"
    );

    let mut sink: Value = kitchen_sink();
    sink["provider"]["proxy"]["dialect"] = json!("gemini");
    assert!(
        !validator.is_valid(&sink),
        "a dialect nobody implements is refused by the loader naming the three \
         that exist; the schema's closed Dialect enum should refuse it too"
    );

    let mut sink: Value = kitchen_sink();
    sink["tui"]["zzz_schema_probe"] = json!(1);
    assert!(
        !validator.is_valid(&sink),
        "the tui table is curated with deny_unknown_fields; the schema's \
         additionalProperties: false on TuiConfig should refuse an unknown key too"
    );

    let mut sink: Value = kitchen_sink();
    sink["tui"]["notifications"] = json!(["turn-done"]);
    assert!(
        !validator.is_valid(&sink),
        "an event name nothing announces is refused by the loader naming it; the \
         schema's closed NotificationEvent enum should refuse it too"
    );

    let mut sink: Value = kitchen_sink();
    sink["tui"]["notification_method"] = json!("toast");
    assert!(
        !validator.is_valid(&sink),
        "a method nothing sends is refused by the loader naming it; the schema's \
         closed NotificationMethod enum should refuse it too"
    );

    let mut sink: Value = kitchen_sink();
    sink["tui"]["statusline"]["zzz_schema_probe"] = json!(1);
    assert!(
        !validator.is_valid(&sink),
        "the statusline table is curated with deny_unknown_fields; the schema's \
         additionalProperties: false on StatuslineConfig should refuse an unknown key too"
    );

    let mut sink: Value = kitchen_sink();
    sink["tui"]["statusline"]["elements"] = json!(["contextbar"]);
    assert!(
        !validator.is_valid(&sink),
        "an element name nothing renders is refused by the loader naming it; the \
         schema's closed StatuslineElement enum should refuse it too"
    );

    // The near-misses of every element the enum grew by after it closed. Each
    // element itself rides the kitchen sink above; these pin that every
    // widening was by exactly one name.
    let widenings = [
        // The one element P16 added (**D484**).
        ("rate", ["ratelimit", "rate-limit", "rates"]),
        // The element D524's segment grew into.
        ("held", ["hold", "helds", "held-count"]),
        // **D548**'s shared-task-list element, whose near-misses matter more
        // than the others': `tasks` is a real name for a different count, so a
        // spelling that is neither is a config that meant one of the two and
        // must be told it named nothing.
        ("task-list", ["tasklist", "task_list", "tasks-list"]),
        // **D557**'s own element. `timeout` is in the list on purpose, because
        // it is the word somebody reaches for when they expect the engine to
        // *cancel* something, which this element reports on and nothing in
        // this build does.
        ("deadline", ["deadlines", "dead-line", "timeout"]),
    ];
    for (element, near_misses) in widenings {
        for near_miss in near_misses {
            let mut sink: Value = kitchen_sink();
            sink["tui"]["statusline"]["elements"] = json!([near_miss]);
            assert!(
                !validator.is_valid(&sink),
                "{near_miss:?} is not the name the loader accepts ({element:?} is), and the \
                 schema must not accept it either"
            );
        }
    }
}

/// `evaluate.screen` in the schema refuses what `check_evaluate` refuses and
/// accepts what it accepts, a colon inside a server's name included and a
/// `*` or a control character in one excluded — and its
/// description says what the key costs before anybody writes one: that the
/// feature is experimental and off by default, that the text of every result
/// it names goes to the TypeSafe host, and that only the person's own tiers
/// can add a source (**D567**).
#[test]
fn the_screen_list_is_described_and_refused_the_way_the_loader_reads_it() {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");

    for accepted in
        [json!(["mcp:plugin:foo:bar"]), json!(["webfetch", "websearch", "mcp:github"]), json!([])]
    {
        let mut sink: Value = kitchen_sink();
        sink["evaluate"]["screen"] = accepted.clone();
        assert!(validator.is_valid(&sink), "the loader accepts {accepted}, and so must the schema");
    }
    for refused in [
        json!(["web"]),
        json!(["mcp:"]),
        json!(["mcp"]),
        json!(["webfetch", "webfetch"]),
        // No wildcard, bare, whole or partial.
        json!(["*"]),
        json!(["mcp:*"]),
        json!(["mcp:github-*"]),
        // A control character: a newline, which would forge a line in the
        // person's log, and C1, the other half of `char::is_control`.
        json!(["mcp:x\n2026-09-23T04:00:00.000000Z  WARN ganja_core::config: forged line"]),
        json!(["mcp:a\u{85}b"]),
    ] {
        let mut sink: Value = kitchen_sink();
        sink["evaluate"]["screen"] = refused.clone();
        assert!(!validator.is_valid(&sink), "the loader refuses {refused}, and so must the schema");
    }
    let mut sink: Value = kitchen_sink();
    sink["evaluate"]["zzz_schema_probe"] = json!(1);
    assert!(
        !validator.is_valid(&sink),
        "the evaluate table is curated with deny_unknown_fields; additionalProperties: false \
         on EvaluateConfig should refuse an unknown key too"
    );

    let schema = schema();
    let description = schema["$defs"]["EvaluateConfig"]["properties"]["screen"]["description"]
        .as_str()
        .expect("evaluate.screen carries a description");
    for sentence in [
        "Experimental, and off by default",
        "The text of every page `webfetch` reads, every `websearch` result and every result of \
         the named servers is sent to the TypeSafe host.",
        "Only the trusted tiers — the global config, and the file GANJA_CONFIG or --config \
         names — can add a source",
        "a project file can only narrow it",
        "There is no wildcard: name each server, because a name holding \"*\" is refused, as \
         is a name holding a control character.",
    ] {
        assert!(description.contains(sentence), "the description says {sentence:?}: {description}");
    }
}

/// The `tui.notifications` key takes either spelling, and the kitchen sink
/// can only carry one of them (the list). The boolean form is validated here
/// so the schema's `anyOf` is exercised on both arms.
#[test]
fn the_boolean_notification_spelling_also_validates() {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");

    for spelling in [json!(true), json!(false)] {
        let mut sink: Value = kitchen_sink();
        sink["tui"]["notifications"] = spelling.clone();
        assert!(validator.is_valid(&sink), "tui.notifications takes a bare boolean: {spelling}");
    }
}

/// The other half of
/// [`the_loader_refuses_a_non_loopback_mcp_url_that_the_schema_alone_would_accept`]:
/// a semantic refusal only [`check_mcp`] makes (the credential-travel rule on
/// an MCP URL) is outside what `format: "uri"` can express, so the schema
/// alone accepts the same document the loader refuses. Documented as a
/// passing assertion rather than a comment, so a future tightening of the
/// schema that closes this gap is a visible test change, not a silent one.
#[test]
fn the_schema_accepts_what_only_the_loader_can_refuse() {
    let validator = jsonschema::validator_for(&schema()).expect("the schema compiles");
    let instance = json!({
        "mcp": { "hub": { "type": "remote", "url": "http://example.com/mcp" } }
    });

    assert!(
        validator.is_valid(&instance),
        "the loopback rule is check_mcp's alone; the schema's format: \"uri\" \
         has no opinion about the host, on purpose"
    );
}
