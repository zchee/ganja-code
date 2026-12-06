//! What the importer writes is what the next launch reads.
//!
//! The importer validates its own output before writing it, which proves the
//! bytes decode. This proves the other half — that the file lands where
//! `ganja_core::config` looks, under the name it now reads, and that every
//! value survives the trip with its meaning intact, permission order included.
//! Order is asserted twice on purpose: once off the written bytes, which is
//! what a person opens, and once off the rules the loader hands back, which is
//! what decides a call.
//!
//! One test, one binary, on purpose: it mutates process-wide environment
//! variables so that the in-process load and the subprocess that wrote the file
//! agree about where the config homes are, and a plain `cargo test` runs the
//! tests inside a binary on parallel threads. `XDG_CONFIG_HOME`,
//! `XDG_DATA_HOME` and `HOME` are redirected into a temporary tree — and
//! `GANJA_CONFIG_HOME` cleared — so the machine running the suite cannot
//! contribute a config of its own.

use std::num::NonZeroU64;
use std::path::Path;
use std::{env, fs};

use assert_cmd::Command;
use ganja_core::Config;
use ganja_core::config::{AgentMode, CONFIG_ENV, CONFIG_HOME_ENV, LspConfig, McpServer};
use ganja_core::provider::Dialect;
use ganja_permission::{Action, Decision, Permissions};
use predicates::prelude::*;

/// An imported `deny` is a rule this build carries out: it refuses the call
/// without asking anybody.
fn deny() -> Action {
    Action::Deny
}

#[test]
fn an_imported_config_is_one_the_next_launch_reads_back_whole() {
    let home = tempfile::tempdir().expect("a temporary directory");
    let project = home.path().join("project");
    // A checkout, so the project walk stops here rather than climbing out of
    // the fixture and into whatever the temporary directory sits under.
    fs::create_dir_all(project.join(".git")).expect("the fixture repository is creatable");
    fs::write(project.join("opencode.jsonc"), include_str!("fixtures/opencode.jsonc"))
        .expect("the fixture file is writable");

    // SAFETY: this binary holds one test, so nothing else in the process is
    // reading the environment while it is being written.
    unsafe {
        env::set_var("XDG_CONFIG_HOME", home.path().join("config"));
        env::set_var("XDG_DATA_HOME", home.path().join("data"));
        // The global tier and the `--global` destination both resolve through
        // ganja's config-home seam, which reaches past the XDG redirect:
        // `~/.ganja` through `HOME`, and `GANJA_CONFIG_HOME` past everything.
        env::set_var("HOME", home.path());
        env::remove_var(CONFIG_HOME_ENV);
        // Otherwise a developer's exported file would be read as a tier of its
        // own, on top of the one under test.
        env::remove_var(CONFIG_ENV);
    }

    let trusted =
        a_global_import_keeps_the_provider_fields(home.path(), &project.join("opencode.jsonc"));

    let preview = Command::new(env!("CARGO_BIN_EXE_ganja"))
        .current_dir(&project)
        .args(["config", "import-opencode", "--dry-run"])
        .assert()
        .success();
    let preview_stdout = String::from_utf8_lossy(&preview.get_output().stdout);
    let preview_row = preview_stdout
        .lines()
        .find(|line| line.contains("trusted tier"))
        .expect("the preview reports the omitted endpoint")
        .to_owned();
    assert!(preview_row.contains("provider.local-llama"), "{preview_row}");
    assert!(
        preview_row.contains("custom endpoints are trusted tier only; review the entry first; --global trusts it for every project; use ganja config import-opencode --file <source> --global"),
        "{preview_row}"
    );
    assert!(!preview_row.contains("127.0.0.1") && !preview_row.contains("gpu-0"), "{preview_row}");
    assert!(!project.join("ganja.toml").exists(), "the preview writes nothing");

    let imported = Command::new(env!("CARGO_BIN_EXE_ganja"))
        .current_dir(&project)
        .args(["config", "import-opencode"])
        .assert()
        .success();
    let output = String::from_utf8_lossy(&imported.get_output().stdout);
    assert!(
        output.lines().any(|line| line == preview_row),
        "the real import keeps the preview row: {output}"
    );

    for result in [&preview, &imported] {
        let stderr = String::from_utf8_lossy(&result.get_output().stderr);
        let stdout = String::from_utf8_lossy(&result.get_output().stdout);
        let (mapped, _) = stdout.split_once("\nskipped\n").expect("mapping report");
        for value in ["/bin/zsh", "mcp-fs", "./servers"] {
            assert!(!stderr.contains(value) && !stdout.contains(value), "reported {value}");
        }
        for key in
            ["shell", "mcp.fs.command", "permission.read", "agent.review.permission.webfetch"]
        {
            assert!(
                !mapped.lines().any(|line| line.split_whitespace().last() == Some(key)),
                "{mapped}"
            );
        }
        let target = fs::canonicalize(&project).unwrap().join("ganja.toml");
        for key in ["shell", "mcp.fs", "lsp", "permission", "agent.review.permission"] {
            let notice = format!("{}: {key} is not read from a project file", target.display());
            assert_eq!(stderr.matches(&notice).count(), 1, "{stderr}");
        }
    }

    // The file it wrote, under the name the loader now reads — and under
    // neither name it used to.
    let written = fs::read_to_string(project.join("ganja.toml")).expect("the import wrote a file");
    let doc = written.parse::<toml_edit::DocumentMut>().expect("valid imported TOML");
    for omitted in ["provider", "shell", "lsp"] {
        assert!(!doc.contains_key(omitted), "{omitted} in project output");
    }
    assert!(doc["mcp"].get("fs").is_none());
    assert!(doc["agent"]["review"]["permission"].get("webfetch").is_none());
    assert_eq!(doc["agent"]["review"]["permission"]["edit"].as_str(), Some("deny"));
    let bash = &doc["permission"]["bash"];
    assert!(bash.get("git status").is_none());
    assert_eq!(bash["git *"].as_str(), Some("ask"));
    assert_eq!(bash["*"].as_str(), Some("deny"));
    for retired in ["ganja.jsonc", "ganja.json"] {
        assert!(!project.join(retired).exists(), "{retired} was written beside it");
    }

    // Inspect the file too: the loader keeps checkout restrictions separately
    // from the trusted rules, and neither stage may reorder them.
    let permission: Vec<&str> = written
        .lines()
        .skip_while(|line| *line != "[permission]")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split(" = ").next())
        .collect();
    assert_eq!(
        permission,
        ["webfetch", "bash", "edit"],
        "the written file reordered the rules: {written}"
    );

    let config = Config::load(&project).expect("the imported config is one ganja loads");

    assert_eq!(config.model.as_deref(), Some("anthropic/claude-sonnet-5"));
    assert_eq!(config.small_model, None, "the model that was only an {{env:}} token stays out");
    assert_eq!(config.default_agent.as_deref(), Some("plan"));
    assert_eq!(config.theme.as_deref(), Some("tokyonight"));
    assert_eq!(config.shell, None, "a project import omits the shell setting");
    assert!(
        config.disabled_project_entries.is_empty(),
        "the importer wrote entries the loader does not read: {:?}",
        config.disabled_project_entries
    );
    assert_eq!(
        config.instructions,
        vec!["AGENTS.md", "docs/{env:TEAM}/style.md"],
        "the entry that was only a token is gone, the one that embeds one is not"
    );

    // Order is the whole semantics of a rule set: evaluation is
    // last-match-wins, so a rule that moved is a rule that stopped applying.
    let mut permissions = Permissions::default();
    permissions.set_project_layer(config.project_layer.clone(), "build");
    assert_eq!(permissions.project_decision("edit", "file"), Decision::Ask);
    assert_eq!(permissions.project_decision("bash", "git status"), Decision::Deny);
    assert_eq!(permissions.project_decision("webfetch", "url"), Decision::Deny);
    permissions.select_project_agent("review");
    assert_eq!(permissions.project_decision("edit", "file"), Decision::Deny);
    let rules: Vec<(String, String, Action)> = trusted
        .permission
        .rules()
        .into_iter()
        .map(|rule| (rule.permission, rule.pattern, rule.action))
        .collect();
    assert_eq!(
        rules,
        vec![
            // Derived from the legacy `tools` map, which keeps its position…
            ("webfetch".to_owned(), "*".to_owned(), deny()),
            // …and loses every tool the explicit rules also name.
            ("bash".to_owned(), "git status".to_owned(), Action::Allow),
            ("bash".to_owned(), "git *".to_owned(), Action::Ask),
            ("bash".to_owned(), "*".to_owned(), deny()),
            ("edit".to_owned(), "*".to_owned(), Action::Ask),
            ("read".to_owned(), "*".to_owned(), Action::Allow),
        ]
    );

    let review = &config.agent["review"];
    assert_eq!(review.model.as_deref(), Some("anthropic/claude-haiku-4-5"));
    assert_eq!(review.description.as_deref(), Some("reads a diff and complains"));
    assert_eq!(review.mode, Some(AgentMode::Subagent));
    assert_eq!(
        trusted.agent["review"]
            .permission
            .rules()
            .into_iter()
            .map(|rule| (rule.permission, rule.action))
            .collect::<Vec<_>>(),
        vec![("edit".to_owned(), deny()), ("webfetch".to_owned(), Action::Allow),]
    );

    // A `mode` entry is an agent only the user can pick.
    let ship = &config.agent["ship"];
    assert_eq!(ship.prompt.as_deref(), Some("You ship what is already green."));
    assert_eq!(ship.mode, Some(AgentMode::Primary));
    assert_eq!(ship.hidden, Some(false));

    let release = &config.command["release"];
    assert_eq!(release.template, "cut a release for $ARGUMENTS");
    assert_eq!(release.description.as_deref(), Some("tag and push"));
    assert_eq!(release.agent.as_deref(), Some("build"));
    assert_eq!(release.model, None);

    // The MCP and LSP entries are the half `validate` cannot prove on its own:
    // decoding is not the whole of what `Config::load` does to them, and the
    // rules it applies beyond decoding — a server with no program, a custom
    // language server with no extensions, an endpoint whose headers would go
    // out in the clear — are refusals this file has already got past by being
    // read at all.
    assert!(!config.mcp.contains_key("fs"));
    assert_eq!(trusted.shell.as_deref(), Some("/bin/zsh"));
    let McpServer::Local(fs) = &trusted.mcp["fs"] else {
        panic!("the global import did not retain the local server");
    };
    assert_eq!(fs.command, ["mcp-fs", "--root", "."]);
    assert_eq!(fs.cwd.as_deref(), Some("./servers"));
    assert_eq!(fs.environment["MCP_FS_MODE"], "ro");
    assert!(fs.enabled);
    assert_eq!(fs.timeout.map(NonZeroU64::get), Some(45_000));

    let McpServer::Remote(docs) = &config.mcp["docs"] else {
        panic!("the remote server stayed remote: {:?}", config.mcp["docs"]);
    };
    assert_eq!(docs.url, "https://mcp.example.invalid/mcp");
    assert_eq!(
        docs.headers["Authorization"], "Bearer {env:DOCS_TOKEN}",
        "a header holding a token is carried verbatim, never expanded"
    );
    assert!(!config.mcp.contains_key("legacy"), "an entry naming no type described no server");

    assert!(config.lsp.is_none());
    let Some(LspConfig::Servers(servers)) = &trusted.lsp else {
        panic!("the global import did not retain the language servers");
    };
    assert!(servers["rust"].disabled);
    assert_eq!(servers["rust"].command, None);
    assert_eq!(servers["nickel"].command.as_deref(), Some(&["nls".to_owned()][..]));
    assert_eq!(servers["nickel"].extensions.as_deref(), Some(&[".ncl".to_owned()][..]));
    assert_eq!(servers["nickel"].env["NICKEL_LOG"], "info");
    assert_eq!(
        servers["nickel"].initialization,
        Some(serde_json::json!({"eval": {"limit": 500}})),
        "an initialization block travels as the document it is"
    );
    // What separates these two is not the name — both name one of opencode's
    // builtins — but whether the entry needed that builtin to mean anything.
    assert_eq!(
        servers["deno"].command.as_deref(),
        Some(&["deno".to_owned(), "lsp".to_owned()][..]),
        "an entry that describes itself whole is a custom server here"
    );
    assert_eq!(
        servers["deno"].extensions.as_deref(),
        Some(&[".ts".to_owned(), ".tsx".to_owned()][..])
    );
    assert!(
        !servers.contains_key("typescript"),
        "an entry leaning on a definition this build does not have was written anyway"
    );

    assert!(config.provider.is_empty(), "a project import declares no custom endpoint");
    assert!(
        !config.provider.contains_key("anthropic"),
        "an entry naming a provider this build ships is one `Config::load` \
         refuses, so writing it would have produced a file that does not read \
         back — this load is what proves it was not written"
    );

    assert!(
        !config.snapshots_enabled(),
        "an author who told opencode not to track files has not been overruled"
    );
}

/// `--file` chooses the input and `--global` chooses the trusted destination;
/// both flags together keep the endpoint without changing its mapped fields.
fn a_global_import_keeps_the_provider_fields(home: &Path, source: &Path) -> Config {
    let project = home.join("global-import-project");
    fs::create_dir_all(project.join(".git")).expect("the global-load project exists");
    let imported = Command::new(env!("CARGO_BIN_EXE_ganja"))
        .current_dir(&project)
        .args(["config", "import-opencode", "--global", "--file"])
        .arg(source)
        .assert()
        .success()
        .stdout(
            predicate::str::contains("provider.local-llama.models")
                .and(predicate::str::contains("catalog")),
        );
    assert!(
        !String::from_utf8_lossy(&imported.get_output().stdout).contains("trusted tier"),
        "the global destination does not omit custom endpoints"
    );
    let global = home.join("config").join("ganja").join("ganja.toml");
    assert!(global.is_file(), "--global writes the config home");
    assert!(!project.join("ganja.toml").exists(), "no project output is written");
    let config = Config::load(&project).expect("the global imported config loads");
    let local = &config.provider["local-llama"];
    assert_eq!(local.dialect, Some(Dialect::OpenaiChatCompletions));
    assert_eq!(local.base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));
    assert_eq!(local.headers["x-route"], "gpu-0");
    assert_eq!(
        local.key_env, None,
        "opencode's entry held the key itself, and nothing invents the name of \
         a variable holding it"
    );
    fs::remove_file(global).expect("the project import is checked without a global declaration");
    config
}
