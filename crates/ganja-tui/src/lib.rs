//! ratatui frontend for ganja.
//!
//! The crate owns every pixel and no engine logic: it turns terminal events
//! into [`Command`](ganja_protocol::Command)s and
//! [`Event`](ganja_protocol::Event)s into frames.

pub mod app;
pub mod binder;
pub mod clipboard;
mod cloud_assembly;
pub mod command;
pub mod component;
pub mod escrepair;
pub mod event;
pub mod external;
pub mod graphics;
pub mod history;
pub mod keybind;
pub mod lister;
pub(crate) mod markdown;
pub mod member;
pub mod mention;
pub mod notify;
pub mod theme;
pub mod transcript;

use std::io::stdout;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use ganja_core::config::{Config, Overrides, ThemeMode};
use ganja_core::teammate::TeammateRegistry;
use ganja_core::{AgentRegistry, Engine, SessionId, Storage, catalog, instruction, provider};
use ganja_permission::Project;
use ganja_protocol::Message;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::history::History;
use crate::keybind::Keybinds;
use crate::theme::{Mode, Themes};

/// Directory the session store lives in, under the project's data directory.
const STORAGE: &str = "storage";

/// Separates the things the status bar shows on its left.
pub(crate) const NOTICE_SEPARATOR: &str = " \u{b7} ";

/// Names a disabled project setting and the trusted file for this worktree.
/// Only the source path and key are needed; setting values never enter the notice.
#[must_use]
pub fn disabled_project_entry_notice(
    file: &Path,
    key: &str,
    root: &Path,
    config_home: Option<&Path>,
) -> String {
    use std::fmt::Write as _;

    // Quote the checkout key as TOML, and keep control characters out of the
    // terminal and log even when they occur in a directory or setting name.
    fn escaped(text: &str, quoted: bool) -> String {
        let mut out = String::with_capacity(text.len());
        for ch in text.chars() {
            match ch {
                '"' | '\\' if quoted => {
                    out.push('\\');
                    out.push(ch);
                }
                '\'' | '"' | '\\' => out.push(ch),
                ch if ch.escape_debug().count() > 1 => {
                    let code = u32::from(ch);
                    if code <= 0xffff {
                        write!(out, "\\u{code:04X}").expect("writing to a string");
                    } else {
                        write!(out, "\\U{code:08X}").expect("writing to a string");
                    }
                }
                ch => out.push(ch),
            }
        }
        out
    }
    let file = escaped(&file.to_string_lossy(), false);
    let key = escaped(key, false);
    let root = escaped(&root.to_string_lossy(), true);
    let dest = config_home.map_or_else(
        || "<config home>/ganja.toml".to_owned(),
        |home| escaped(&home.join("ganja.toml").to_string_lossy(), false),
    );
    let rule_note =
        if key == "permission" || (key.starts_with("agent.") && key.ends_with(".permission")) {
            " A trusted table cannot lower an ask or deny rule declared in the project file."
        } else {
            ""
        };
    format!(
        "{file}: {key} is not read from a project file; to use it in this checkout (this worktree only), put it under [checkout.\"{root}\"] in {dest}.{rule_note}"
    )
}

/// Logs every disabled entry while keeping the screen notice to one row.
fn project_config_notice(config: &Config, root: &Path) -> Option<String> {
    let entries = &config.disabled_project_entries;
    let (first_file, first_key) = entries.first()?;
    let home = ganja_core::config::config_home();
    let mut summary = None;
    for (file, key) in entries {
        let line = disabled_project_entry_notice(file, key, root, home.as_deref());
        tracing::warn!("{line}");
        if entries.len() == 1 {
            summary = Some(line);
        }
    }
    summary.or_else(|| {
        Some(format!(
            "{} project entries not read; see the log. First: {}: {}",
            entries.len(),
            first_file.to_string_lossy().escape_debug(),
            first_key.escape_debug(),
        ))
    })
}

/// Which stored session a run opens, when it opens one.
///
/// Naming a session is the caller's way of saying it wants *that*
/// conversation; nothing here quietly substitutes another one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resume {
    /// The most recently updated session in this project's store.
    Latest,
    /// The session with this stored id.
    Session(String),
}

/// Runs the interactive terminal UI until the user quits.
///
/// `resume` opens a stored session instead of starting a fresh one, and
/// `overrides` carries what the command line decided — the tier above every
/// config file and above the environment between them. `yolo` is the bypass
/// trio's one bool (**D479**): the session answers its own permission dialogs
/// with "allow once" instead of raising them, and remembers none of it.
/// `member` is §4.1's launch line, when a lead started this process as a pane
/// teammate of its team: the session then reads its own inbox instead of
/// leading a team, and tells the lead when its turns end (§10.3). `binder` is
/// how a **lead** session's socket gets bound (**D505**, [`binder`]): the
/// binary that links the server hands one in, and this crate — which may not
/// name that server — decides when it is asked, which is only for a session
/// that leads a team; a pane member hands it back unused, and a caller with no
/// server passes [`None`]. `lister` is the
/// `@` menu's and the send resolver's live-session listing (**D529** Axis 5,
/// **D530**'s re-derived gate, [`lister`]): every **interactive non-member**
/// session is handed one — since **D542** the same gate `binder`'s reads, the
/// no-config-home arm that used to make the lister's the wider of the two
/// having been deleted — and a pane member or a caller with no server passes
/// [`None`].
/// `name` is `--name`'s value, already validated by the CLI boundary
/// (**D527**'s grammar) — this function only asserts that in a debug build,
/// never re-refuses it; [`None`] falls back to the project root's derived
/// basename (REVISION-3 P5). `socket_dir` is the hidden `--socket-dir`
/// override, seeded onto the identity resolver so the binder, the lister and
/// a name's resolution all read the one directory; [`None`] leaves the
/// well-known default standing.
///
/// Everything that can refuse does so *before* the terminal is taken over: a
/// config file that will not parse, a key binding this build cannot read, a
/// provider it does not ship, an agent roster that leaves nothing to start on,
/// a resume naming a session that is not there. All of them reach the shell as
/// a readable error rather than flashing past inside the alternate screen.
///
/// The terminal is restored on every exit path, including a panic: the hook
/// installed here undoes bracketed paste and mouse capture and then defers to
/// the one [`ratatui::try_init`] installed, which leaves raw mode and the
/// alternate screen. MCP servers are **not** part of that hook — its work has
/// to be synchronous and closing them is not — so a panic leaves a local
/// server's process group standing until it notices its stdin has closed.
///
/// # Errors
///
/// Returns an error for any of the refusals above, and if the terminal cannot
/// be initialized, drawn to, read from, or restored.
///
/// Eight independent startup knobs, each documented above and each optional
/// on its own: a struct would not shorten a call site that already names
/// every one of them, and would only hide which knob a diff actually
/// touched.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    resume: Option<Resume>,
    overrides: Overrides,
    yolo: bool,
    member: Option<member::Flags>,
    binder: Option<Box<dyn binder::Binder>>,
    lister: Option<Box<dyn lister::Lister>>,
    name: Option<String>,
    socket_dir: Option<PathBuf>,
) -> Result<()> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    // Resolved first, and refused readably before anything else is built: a
    // pane teammate is launched by a program rather than a person, and a bad
    // launch line has to reach the lead's log as a sentence rather than as a
    // pane that flashed and died. The teams root is the lead's own — asked of
    // the same registry a lead builds, so both sides read one directory — and
    // a launch line with no config home has nowhere to read from at all.
    //
    // The posture is the lead's dialog, full stop: the record carries no such
    // field — Claude's shape holds `planModeRequired` and nothing else about
    // it — and since **D513** a lead composes no posture onto the line either,
    // so `yolo` here is a person's own `--auto` about this session (D479) and
    // is not read as a posture. The record itself — the model this teammate
    // was spawned to run, and whether it must start in plan mode — is read
    // off the team file with a bounded wait
    // (`member::Membership::await_record`): the lead writes it before it types
    // this launch line, so the wait covers a lead that died in between, not
    // the ordinary path. Before the config loads, because plan mode is an
    // agent here, and the agent a session starts on is the config's to
    // resolve.
    let membership = match member {
        Some(flags) => {
            let home = ganja_core::config::config_home()
                .context("a pane teammate needs a config home to find its team in")?;
            let pane = std::env::var(member::TMUX_PANE).ok();
            let membership = member::Membership::resolve(flags, &home, &cwd, pane)?;
            let record = membership
                .await_record(member::RECORD_WAIT)
                .await
                .context("this pane teammate's lead never registered it")?;

            Some((membership, record))
        }
        None => None,
    };
    // `planModeRequired` is the `plan` agent: read-only rules and the
    // `plan_exit` door, which is what plan mode is in this build. Below the
    // flag tier, so a hand-typed `--agent` still wins over the record.
    let overrides = match &membership {
        Some((_, record))
            if record.plan_mode_required.unwrap_or(false) && overrides.agent.is_none() =>
        {
            Overrides { agent: Some(ganja_core::agent::PLAN.to_owned()), ..overrides }
        }
        _ => overrides,
    };
    let config = Config::load_with(&cwd, &overrides).context("failed to read the configuration")?;
    let keys =
        Keybinds::from_config(&config.keybinds).context("failed to read the key bindings")?;
    let selection = provider::select(&config).await.context("failed to select a provider")?;
    // Captured before the provider is handed to the engine: the model list is
    // narrowed to this provider, and `Selection` gives it up on the move.
    let provider_id = selection.provider.id().to_owned();
    // A pane teammate runs the model its spawn decided — the record's, a bare
    // id the lead's own engine was serving — over the provider this build's
    // config selects; `--model` is not on §4.1's line, and a record naming no
    // model leaves the selection's default standing.
    let model =
        membership.as_ref().and_then(|(_, record)| record.model.clone()).unwrap_or(selection.model);
    // Sessions live per project, so opening `src/` and opening the repository
    // root reach the same history.
    let project = Project::resolve(&cwd);
    let checkout_notice = project_config_notice(&config, project.root());
    // The **project root** again: an agent definition file under `.ganja/`
    // belongs to the checkout, not to whichever subdirectory was opened.
    let agents = Arc::new(
        AgentRegistry::build(&config, project.root()).context("failed to resolve the agents")?,
    );
    let data = project.data_dir().context("failed to locate the project's data directory")?;
    let storage = Storage::open(data.join(STORAGE));
    // `/init`'s template names the worktree it is being run in, so the roster
    // is resolved against the project root rather than against whichever
    // subdirectory the terminal happened to be opened in.
    let commands = Arc::new(ganja_core::command::Registry::build(&config, project.root()));
    // Configured MCP servers, none of them dialled yet. The **project root**
    // is what a relative `cwd` in an entry resolves against, not the directory
    // this process happens to have been started in: a server configured once
    // for the project has to start in the same place whichever subdirectory
    // its owner opened the terminal in.
    let servers = ganja_core::McpServers::new(config.mcp.clone(), project.root());
    // The **project root** again, and for the same reason: a language server's
    // idea of a workspace has to be the project's, not whichever subdirectory
    // the terminal was opened in. `None` when the config asked for no LSP,
    // which leaves the engine doing no LSP work rather than inert LSP work.
    let lsp = ganja_core::Lsp::new(config.lsp.as_ref(), project.root());
    // Probed here, before the first frame: whether this project can be
    // snapshotted at all decides what the status bar has to say about `/undo`,
    // and the answer costs one synchronous `git` probe.
    let snapshots = Arc::new(ganja_core::Snapshots::new(&project, config.snapshots_enabled()));
    let snapshot_notice = snapshots.notice().map(str::to_owned);
    // The registry carries every builtin tool the agent loop can execute;
    // permission rules load for the project the terminal was opened in.
    let mut tools = ganja_tool::Registry::with_builtins();
    // `webfetch` refuses a private address unless this session said otherwise,
    // and the config is the only place that can say so — which address on a
    // private network is a legitimate one to fetch is a question only the
    // person running the session can answer.
    if config.webfetch_allows_private() {
        tools = tools.with(Arc::new(ganja_tool::webfetch::WebfetchTool::allowing_private()));
    }
    // **D564**, and the only overlay here keyed off the *process environment*
    // rather than the config: `evaluate` is present exactly when
    // `TYPESAFE_API_KEY` is set, because a tool whose dialog must name the
    // host the content goes to has to be built from its settings — and
    // because nobody who did not configure it should pay its description on
    // every request. A frontend that drops this line fails silently.
    if let Some(evaluate) = ganja_tool::evaluate::EvaluateTool::configured() {
        tools = tools.with(evaluate);
    }
    // **D567**, beside the overlay above and keyed off the same environment:
    // the judge that screens untrusted tool results, present only when a
    // trusted config tier named a source *and* `TYPESAFE_API_KEY` is set, so
    // a session nobody configured sends nothing anywhere. Built through
    // `Judge::for_process`, because its cap of eight requests in flight and
    // its breaker are process-wide only while this process holds exactly one
    // judge — `run` is entered once, and this is its one construction site.
    // Read once, here: a changed screen, like a changed key, is a restart.
    // A `/plugin` Reload that flips `allow_private` needs none, since the
    // judge reads each `webfetch` result's own `private_allowed` stamp.
    let judge =
        ganja_core::judge::Judge::for_process(&config, ganja_core::judge::Judge::configured);
    // What it screens, where the text goes, and who it covers, said in the
    // opening line: a session that sends tool results to a third party says
    // so before the first one leaves.
    let judge_notice =
        judge.as_ref().map(|judge| judge.disclosure(config.webfetch_allows_private()));
    // Over the top of the roster's rootless one, out of the **same** value the
    // prompt's `<available_skills>` block is built from below: a session that
    // is offered a skill has to be able to load it, and only a caller holding
    // the config and the directory can resolve where either half looks.
    let skill_roots = instruction::skill_roots(&config, &cwd);
    tools = tools.with(Arc::new(ganja_tool::skill::SkillTool::over(skill_roots.clone())));
    // Cloned before the selection gives it up: the teardown at the tail of
    // this function closes whatever the wire holds (**D556**), and by then the
    // engine has moved into the app.
    let provider = Arc::clone(&selection.provider);
    let mut permissions = ganja_permission::Permissions::load(&cwd);
    // Nothing has taken the terminal yet, so the one-time report of stored
    // shell answers that no longer apply is printed here as well as logged.
    // A stderr that cannot be written to loses only this copy of the report.
    let _ = permissions.write_unmatchable(&mut std::io::stderr());
    permissions.set_project_layer(Arc::clone(&config.project_layer), agents.default_agent());
    let mut engine = Engine::persistent(
        selection.provider,
        model,
        Arc::new(tools),
        permissions,
        // Cloned, not moved: the socket a lead serves answers its session
        // routes from the same store, handed over in the lead arm below.
        storage.clone(),
    )
    .with_agents(agents)
    .with_commands(commands)
    .with_mcp(Arc::clone(&servers))
    .with_snapshots(snapshots)
    // The screen's copy of the headless assembly's line: this frontend builds
    // its own engine, so a knob wired into `ganja-cli`'s `assemble` alone
    // would be a knob every interactive session still ignored.
    .with_concurrency(config.agents.concurrency())
    .with_defer_threshold(config.defer_threshold())
    .with_compact_threshold(config.compact_threshold())
    // The admission gate's two config knobs (**D523**, **D524**): the
    // explicit `cross_session_inbound` with the tier that won it, and the
    // review window a parity hold's timer runs on. Wired here for the
    // concurrency knob's reason — this frontend builds its own engine, so a
    // gate wired only into `ganja-cli`'s assembly would leave every
    // interactive session running the unset default.
    .with_inbound_policy(config.inbound_policy(), config.dialog_expiry())
    // And the D479 trio's classification seed: a `--yolo` session is
    // bypass-classed at the receiver, which is exactly the session whose
    // unset-policy inbound holds rather than delivering into a run nobody
    // is gating. Classification only — dialog auto-answering stays the
    // App's own, and the approval dialog it must not answer is B1's.
    .with_inbound_bypass(yolo)
    .with_small_model(config.small_model.clone())
    // The Responses options tables (**D563**), for the concurrency knob's
    // reason: this frontend builds its own engine, so a table wired only into
    // `ganja-cli`'s assembly would leave every interactive session resolving
    // its tier from `/fast` and the chatgpt default alone.
    .with_provider_options(config.responses_options())
    // The same value the skill tool above was installed over, so a `$name`
    // invocation and a `skill` call load from one list.
    .with_skill_roots(skill_roots);
    if let Some(lsp) = lsp {
        engine = engine.with_lsp(lsp);
    }
    // Shared with every `task` child through the engine, the way the language
    // servers are. An in-process teammate builds an engine of its own and is
    // handed none; a pane teammate is a process of its own and builds its own.
    if let Some(judge) = judge {
        engine = engine.with_judge(judge);
    }
    // The **project root** for the same reason the language server takes one: a
    // hook that runs `git status` means the checkout, not whichever
    // subdirectory the terminal was opened in. `None` when the config asked for
    // no hooks, which leaves the engine doing no hook work at all.
    if let Some(hooks) = ganja_core::hook::Hooks::new(&config.hooks, project.root()) {
        engine = engine.with_hooks(hooks);
    }
    // Composed from the engine and not from the selection, and only once the
    // agents are on it: the default agent may have named a model of another
    // family, and the prompt has to be that model's.
    let (base, suffix) = system_parts(&engine, &config, &cwd);
    let engine = engine
        .with_system_parts(base, suffix)
        .with_environment({
            // Owned copies, because this outlives the startup that composed the
            // first one: the environment block names the model, and the model
            // moves when somebody picks another one mid-session.
            let config = config.clone();
            let cwd = cwd.clone();
            move |model| instruction::suffix(&config, &cwd, model)
        })
        // And the other half moves with it: the base prompt is chosen by the
        // model's family, so a switch from a `claude` model to a `gpt` one has
        // to change this too or the new model reads the old family's
        // instructions. Nothing is handed over — the engine composes this half
        // from the model's name alone.
        .with_base_for_model();

    // **D527/D530, REVISION-3 P5**: the self-name every registration, every
    // `@` menu label and every cross-session send's `from` reads
    // (`Engine::self_name`,
    // `App::self_name_source`), resolved once here. `--name` is the
    // person's own choice, already vetted at the CLI boundary before it
    // reaches this signature — asserted, never re-refused, since a second
    // refusal here would be a second grammar to keep in step with
    // `registry::vet_name`'s own. Absent one, the project root's basename
    // stands in, run through the same grammar sanitizer a typed name would
    // be, falling back to [`ganja_core::tool::registry::FALLBACK_NAME`] on
    // nothing usable — the [`ganja_core::tool::registry::NameSource`] that
    // came out is what tells a registration record `user` from `derived`
    // (AC-4).
    let (resolved_name, name_source) = match name {
        Some(name) => {
            debug_assert!(
                ganja_core::tool::registry::vet_name(&name).is_ok(),
                "the CLI already validated --name; this asserts it stayed valid"
            );

            (name, ganja_core::tool::registry::NameSource::User)
        }
        None => (
            ganja_core::tool::registry::sanitize(
                project.root().file_name().and_then(std::ffi::OsStr::to_str).unwrap_or_default(),
            ),
            ganja_core::tool::registry::NameSource::Derived,
        ),
    };
    // Every seam below is scoped to an interactive **non-member** assembly
    // (**D530**'s gate, restated at each): a pane member speaks through its
    // own `MemberPostbox`, never registers, and is handed no lister — its
    // self-name cell, socket directory and `teamless_send` posture go
    // unread, so seeding them would be work with no reader. Since **D542**
    // this is also the assembly match's own predicate below, there being
    // nothing else left for that match to ask.
    let interactive = membership.is_none();
    // The identity resolver's own directory (**D528**), seeded **before**
    // anything below captures `&Engine::identity` — `with_teammates`' lead
    // postbox does, in the match that follows, so this has to run first or it
    // would capture the engine's un-seeded default instead of the hidden
    // `--socket-dir` override.
    let engine = if interactive {
        engine
            .with_socket_directory(socket_dir.clone().unwrap_or_else(ganja_tool::socket::directory))
            .with_teamless_send(config.teamless_send())
    } else {
        engine
    };
    if interactive {
        engine.set_self_name(resolved_name);
    }

    // Dialled from here on, in the background: the first turn is offered
    // whichever servers have answered by the time it starts, and a server
    // that never answers costs its tools and a line of the status bar rather
    // than the startup this call returns straight out of (**R3**).
    engine.connect_mcp();
    // The session is open, so whatever a `SessionStart` hook has to say is
    // collected now and delivered to the first turn that asks the model. Before
    // the resume below, so a `--continue` fires `startup` and then `resume`, in
    // the order they happened.
    engine.session_start().await;
    // Filesystem events for the files this session reads, so a file edited in
    // another window is refused before the model acts on what it read and is
    // named to it at the top of the next turn. A watcher that will not start
    // is one warning and nothing else.
    engine.watch_files();
    // Held apart the same way `servers` is: `engine` moves into `App::new`
    // below, and a background job's own process group has to be ended
    // whichever way this run ends, exactly as every local MCP server's does.
    let jobs = Arc::clone(engine.jobs());

    let seed = match resume {
        Some(resume) => stored_transcript(&engine, resume).await?,
        None => Vec::new(),
    };

    // **After the resume**, and that is the whole of why it is here rather
    // than up in the builder chain: §2.1 names a team after the session that
    // leads it, and a resume replaces the id the engine was minted with. A
    // team decided before that point would name a conversation nobody opened,
    // and `--continue` would join a different team every launch instead of
    // rejoining the one it left. The team name is a pure function of the id
    // (`teammate::session_team`), so the same session always finds the same
    // directory.
    //
    // Once, and never again: `Engine::with_teammates`' own doc says the team a
    // session leads is decided before anything can be streaming. A `/new`
    // therefore keeps this team rather than minting one — the lead is the
    // process, and its teammates outlive the conversation that started them.
    // Re-minting on `NewSession` would need a seam the engine does not have
    // and would strand every running teammate in a team nothing was reading.
    //
    // **A pane teammate leads no team** (§10.3): it is a member of the one
    // that launched it, and a teammate is not a place to nest a second team —
    // the same line the engine draws for an in-process one. So the registry is
    // skipped outright, which is also what keeps the lead's `send_message`
    // from being offered under the lead's name to a process that is not the
    // lead.
    //
    // And that is the **whole** predicate since **D542** (2026-08-29): a
    // session this frontend runs either is a pane member or leads and
    // registers, binding when its caller handed a binder in (`lib.rs`'s own
    // registry-directory seam below says the same thing from the other
    // side), and there is no third answer here — `ganja run` and
    // `ganja serve` install no teammates and bind nothing, but neither of
    // them enters this function. There used to be one — an arm for a build whose config
    // home could not be located — and it was unreachable rather than rare:
    // `config_home` answers `None` only where `GANJA_CONFIG_HOME` is unset or
    // blank *and* `Xdg::new()` errs, and `Project::data_dir` above resolves
    // through that same `Xdg::new()` behind a hard `?`, so a run that reaches
    // this line has already exited on that condition. The home is still
    // *asked* for below rather than assumed, so the impossible case would be
    // refused readably rather than panicked through if it ever stopped being
    // impossible.
    //
    // What went with that arm is the solo postbox, and with it every
    // production witness for the teamless sender surface **D530** and
    // **D531** describe. Bead `ganja-code-3tng` ruled on that surface on
    // 2026-08-30 (**D543**): the `<name>@solo` identity and its
    // not-addressable-back note are **deleted**, since a session leading
    // nobody binds the socket this very function asks for and is addressable
    // by the name it registers, while the `teamless_send` dialog is now
    // **reached** — teamless became a live read of the session's own
    // registry rather than a flag an installer set. This crate's own
    // `docs/decisions/ganja-tui.md` states D542 in full and what D543 did next, carrying the
    // literal spellings this comment deliberately leaves to it.
    let mut startup_interrupt: Option<cloud_assembly::Interrupt> = (config.cloud.is_some()
        && membership.is_none())
    .then(|| Box::pin(tokio::signal::ctrl_c()) as cloud_assembly::Interrupt);
    // Poll once to register SIGINT before any hosted setup can begin.
    cloud_assembly::during_startup(&mut startup_interrupt, std::future::ready(())).await?;
    let backends = cloud_assembly::during_startup(
        &mut startup_interrupt,
        cloud_assembly::backends(
            &config,
            membership.is_some(),
            ganja_core::config::config_home,
            cloud_assembly::CLOUD_CONNECT_BUDGET,
            |cloud, home| async move {
                use std::io::Write as _;

                let _ = writeln!(std::io::stderr(), "Connecting to the cloud provisioner...");
                let provisioner =
                    ganja_teammate_cloud::provisioner::substrate::SubstrateProvisioner::connect(
                        &home,
                        &cloud.username,
                    )
                    .await
                    .inspect_err(|error| {
                        tracing::error!(%error, "cloud provisioner connection failed");
                    })?;
                Ok(Arc::new(ganja_teammate_cloud::CloudBackend::new(cloud, Arc::new(provisioner)))
                    as Arc<dyn ganja_core::teammate::TeammateBackend>)
            },
        ),
    )
    .await??;
    let home = ganja_core::config::config_home()
        .context("failed to locate the config home this session's team is kept in")?;
    let (engine, teammates, socket) = match &membership {
        // A member speaks as itself: its `send_message` posts through the
        // postbox stamped with the name its launch line carried, over the
        // same teams root its lead writes into — the roster read off the team
        // file per call, the lead always addressable, and this session still
        // leading no team of its own. And it binds no socket: a member is
        // addressed through its lead's team, by the same line that keeps it
        // from leading one (**D505**).
        //
        // Its half of the team's **shared task list** is installed in the same
        // breath and for the same reason: the list lives in the team directory
        // under the root that launch line carried, which is a value this
        // frontend holds and the engine cannot go and find — the way a teams
        // root arrives everywhere else. The name it claims and comments under
        // is the one it was launched as, bound here so no call can choose
        // another.
        Some((membership, _)) => (
            engine
                .with_postbox(Arc::new(ganja_core::teammate::member::MemberPostbox::new(
                    membership.name().clone(),
                    membership.team().clone(),
                    membership.root().clone(),
                )))
                .with_tasks(Arc::new(ganja_core::teammate::tasklist::TeamTasks::of(
                    membership.root(),
                    membership.team(),
                    membership.name().as_str(),
                ))),
            None,
            None,
        ),
        None => {
            let id = engine.session_id();
            let registry = Arc::new(TeammateRegistry::for_session(&home, id.as_str(), &cwd));
            // **D506**: panes a previous lead of this team left running,
            // before this one spawns anything of its own. Best-effort by
            // construction — it returns a `Swept` and never an error, and a
            // session outside tmux sweeps nothing — so it is awaited here
            // rather than guarded: the one thing it must be is *before* the
            // first spawn, since that is what makes a pane member found in
            // the file certainly not this lead's.
            //
            // The behavioural witness is `ganja-cli/tests/teammate_reaper.rs`
            // (AC-12), which drives `reaper::sweep_on` against a private tmux
            // server: `run` opens a real terminal, so there is no headless
            // seam in this file to assert the call from.
            let swept = cloud_assembly::during_startup(
                &mut startup_interrupt,
                ganja_teammate_local::reaper::sweep(&registry),
            )
            .await?;
            if !swept.is_empty() {
                tracing::info!(?swept, "a previous lead's panes were swept at startup");
            }
            // **D508**: and the shim children a previous lead left,
            // which is a *separate* call rather than a branch inside the
            // one above. `sweep` is gated on there being a tmux server to
            // look at — correct for panes, fatal for shims, whose common
            // case has no tmux at all — and hoisting that gate would
            // change the pane arm's own contract. Unconditional here, and
            // asserted so at the function level by
            // `ganja-teammate-local/tests/teammate_shim_sweep.rs`; the call itself
            // has the same no-headless-seam gap the pane sweep's does.
            let orphans = cloud_assembly::during_startup(
                &mut startup_interrupt,
                ganja_teammate_local::reaper::sweep_shims(
                    &registry,
                    ganja_teammate_local::shim::default_directory(),
                ),
            )
            .await?;
            if !orphans.is_empty() {
                tracing::info!(
                    ?orphans,
                    "a previous lead's foreign-CLI children were swept at startup"
                );
            }

            (
                engine.with_teammates(Arc::clone(&registry), backends),
                Some(registry),
                // The lead's socket rides the same gate as its team
                // (**D505**): a session that leads is one a peer session
                // has a reason to reach, and the socket's team routes have
                // something to answer. Not bound here — the app binds on
                // its first pass, so the id it binds under is the one the
                // resume above installed.
                binder.map(|binder| {
                    (
                        binder,
                        binder::Served {
                            directory: cwd.clone(),
                            root: project.root().to_path_buf(),
                            data: Some(data),
                            storage: Some(storage),
                            config: Some(config.clone()),
                        },
                    )
                }),
            )
        }
    };
    // What the status bar says about who this process is, beside the provider
    // and theme notices: a person looking at a pane should be able to tell it
    // from the lead's window at a glance.
    let member_notice = membership.as_ref().map(|(membership, _)| {
        tracing::info!(
            team = membership.team().as_str(),
            name = membership.name().as_str(),
            parent = membership.parent_session_id(),
            "running as a pane teammate"
        );

        match membership.color() {
            Some(color) => format!(
                "teammate {} ({color}) of {}",
                membership.name().as_str(),
                membership.team().as_str()
            ),
            None => {
                format!("teammate {} of {}", membership.name().as_str(), membership.team().as_str())
            }
        }
    });
    // The builtins, the user's own themes, and the theme they last picked —
    // then whatever the config asks for on top, because a `theme` written in a
    // file outranks a runtime pick permanently rather than until the next one.
    let mut themes = Themes::load();
    let theme_notice = configure_themes(&mut themes, &config);

    // Prices come off the disk before the first frame — adoption happens on
    // this thread — and are kept current behind the loop for as long as the app
    // runs. Deliberately not a refusal: a catalog that could not be fetched
    // leaves the compiled-in snapshot standing, which is a session that prices
    // slightly stale rather than a session that does not start.
    let background = CancellationToken::new();
    catalog::spawn_refresh_loop(background.clone());

    // After the resume, because the config is the default and the stored row
    // is the choice: a continued session runs under the effort it was left
    // under, and only a session carrying none takes the configured one. And
    // after the catalog call above, whose first act is the synchronous disk
    // read — the seed validates its name against the active model's catalog
    // row, and seeded any earlier it read a model the compiled snapshot
    // predates as carrying no efforts at all, clearing a configured effort at
    // every launch (2026-08-15; the CLI paths were never wrong, because
    // `assemble` loads the cache before either seeds). The frame this
    // announces into is still the first one the app draws.
    cloud_assembly::during_startup(
        &mut startup_interrupt,
        engine.seed_effort(config.effort.clone()),
    )
    .await?;

    // Spilled tool output older than a week is nobody's context any more, and
    // nothing else on this machine ever deletes it.
    ganja_tool::truncate::spawn_sweep_loop(background.clone());

    let mut terminal = ratatui::try_init().context("failed to initialize the terminal")?;
    let outcome = match capture_input() {
        Ok(()) => 'running: {
            // After `capture_input` and before the first `EventStream` poll,
            // per the probe's own ordering constraint.
            let kitty = capture_keys();
            let focused =
                match cloud_assembly::during_startup(&mut startup_interrupt, initial_focus()).await
                {
                    Ok(focused) => focused,
                    Err(error) => break 'running Err(error),
                };
            // The model is the engine's to answer for, not the selection's:
            // the default agent may have named one of its own, and a resumed
            // session restores the one it was left on.
            let mut app = App::new(
                engine,
                // Put the checkout count before paths and other long notices.
                notice(&[
                    checkout_notice.clone(),
                    selection.notice,
                    judge_notice.clone(),
                    theme_notice,
                    snapshot_notice,
                    member_notice,
                ]),
                themes,
            )
            // And kept apart from the rest of that line, because the first
            // socket pass runs before the first frame and a name collision
            // there is routine: what it says goes beside the disclosure,
            // never in its place.
            .with_disclosure(notice(&[judge_notice, checkout_notice]))
            .with_startup_interrupt(startup_interrupt)
            .with_provider(provider_id)
            .with_keybinds(keys)
            // Inline image previews, only where the environment says a kitty
            // ancestor will actually draw them (2026-08-15).
            .with_graphics(graphics::Emitter::detect())
            // The `tui` table's moments, written to the same stdout the frame
            // rides — the notifier the app's focus gate emits through
            // (**D468**).
            .with_notifier(notify::Notifier::to_stdout(config.tui.clone()))
            // The `tui.statusline` roster, when the config wrote one; absent,
            // the bar keeps its fixed default layout (**D469**).
            .with_statusline(config.tui.statusline.as_ref())
            // The bypass, from the command line and from nowhere else: no
            // config key turns this on, because a flag is written once by
            // somebody who meant it and a file is written once and forgotten
            // (**D479**).
            .with_yolo(yolo)
            // The kitty verdict: with the protocol active the split-Esc
            // ambiguity cannot occur, so the repair runs in passthrough
            // (**D516**, **D517**).
            .with_kitty_keys(kitty)
            .with_focused(focused)
            // The one place the prompt history reaches the disk: the default
            // store is inert, so a test that does not opt in never touches the
            // machine's own history.
            .with_history(History::load())
            .with_root(project.root())
            // The `@` file menu walks from here, so a mention resolves against
            // the directory the user opened rather than the project root: what
            // they typed is relative to where they are standing.
            .with_cwd(cwd)
            // The registration record's own source column (**D527**, AC-4):
            // `user` for `--name`, `derived` for the project-basename
            // fallback — the same resolution [`Engine::set_self_name`] was
            // seeded from, above.
            .with_self_name_source(name_source)
            .watching_mcp(config.mcp.len());
            // The lister's gate and the socket's are one test since **D542**
            // — a session that is not a pane member — where the lister's used
            // to be the wider of the two (**D530**), back when a build with no
            // config home led no team and bound nothing. Read off `membership`
            // before that value moves into `with_member` below.
            let is_member = membership.is_some();
            // The member's inbox, on the tick that already polls everything
            // else here; a session nobody launched as a teammate installs
            // nothing and reads nothing (§10.3).
            if let Some((membership, _)) = membership {
                app = app.with_member(member::Inbox::new(membership));
            }
            if let Some((binder, served)) = socket {
                app = app.with_socket(binder, served);
            }
            if !is_member && let Some(lister) = lister {
                app = app.with_lister(lister);
            }
            // A session whose caller handed in no binder binds no socket, so
            // its own collision scan has no bound path to read a directory
            // off — an explicit `--socket-dir` reaches it only through this
            // seam (a lead that did bind already gets the override for free,
            // off its bound path).
            if !is_member && let Some(socket_dir) = socket_dir {
                app = app.with_registry_directory(socket_dir);
            }
            app.seed(seed);
            // `SessionEnd` fires at the tail of this call rather than beside
            // `jobs.shutdown()` below: `run` consumes the app, and the engine
            // it consumed is the only thing that knows which session to name.
            app.run(&mut terminal).await
        }
        Err(error) => Err(error),
    };
    // Nothing is waiting on the loops, but a background task that outlives the
    // screen it was feeding is a leak whichever way the run ended.
    background.cancel();
    // Teammates first, and the order is a requirement rather than a
    // preference: a shutdown **settles** each teammate's turn rather than
    // killing it, because its transcript is a session somebody may open
    // tomorrow — and a turn still settling may still be calling an MCP tool.
    // Held apart for the reason `jobs` is: the engine moved into the app.
    if let Some(teammates) = teammates {
        teammates.shutdown().await;
    }
    // Every local server's process group ends here. Through this handle rather
    // than through `Engine::shutdown_mcp`, which is the same call one layer
    // down: the engine moved into the app, and `App::run` consumes it.
    servers.shutdown().await;
    jobs.shutdown().await;
    provider.shutdown().await; // D556
    let restored = restore();

    outcome.and(restored)
}

/// The two halves of the system prompt `engine` runs under.
///
/// The model is asked of the engine rather than taken from the provider
/// selection, and that is the whole reason this takes an [`Engine`] instead of
/// a name. Both halves are written against a model id — the base half picks a
/// prompt by family (`claude` / `gpt` / neither), and the suffix's environment
/// block names the model twice — so composing them against the launch model
/// while the engine had already adopted the default agent's own would tell a
/// `gpt` session it was Claude, in a block that also states its model as fact.
/// This must therefore run **after** `with_agents`.
///
/// The base half is handed over **explicitly** rather than left to [`None`].
/// `Engine::system_for` resolves an agent's own prompt *or* the base one, and
/// both agents a session can start on — `build` and `plan` — deliberately have
/// no prompt of their own: what makes `plan` plan is a reminder injected per
/// turn, not a system prompt. Passing [`None`] here would leave every one of
/// their turns carrying the environment block and nothing else.
///
/// The suffix is the half no agent replaces, so an agent switch swaps the
/// first and keeps this one. This composes the pair the session starts on;
/// keeping each half current across a later model switch is the engine's
/// business — `Engine::with_environment` for the suffix and
/// `Engine::with_base_for_model` for the base — and the caller installs both
/// beside this.
fn system_parts(engine: &Engine, config: &Config, cwd: &Path) -> (Option<String>, Option<String>) {
    let model = engine.model();

    (Some(instruction::base_prompt(&model).to_owned()), instruction::suffix(config, cwd, &model))
}

/// Applies `config`'s theme and mode, answering with anything worth saying
/// about it.
///
/// A `theme` naming something this build does not have leaves the default in
/// place and says so, rather than failing the run: a custom theme file the
/// user deleted should cost them that theme, exactly as a malformed one does,
/// and not their session (deviation: config-theme-unknown-is-a-notice).
fn configure_themes(themes: &mut Themes, config: &Config) -> Option<String> {
    // The mode goes first so that the selection below resolves in the arm the
    // config asked for rather than in the default one.
    if let Some(mode) = config.theme_mode {
        themes.set_mode(match mode {
            ThemeMode::Dark => Mode::Dark,
            ThemeMode::Light => Mode::Light,
        });
    }

    let name = config.theme.as_deref()?;
    if themes.select(name).is_none() {
        return Some(format!("no theme named {name:?}; using {}", themes.active()));
    }

    None
}

/// The status bar's opening line: whatever startup had to say, in one string.
///
/// Everything that has something to say gets a say, in the order it is passed:
/// a session can start on the fake provider, in a theme it could not find, in
/// a directory it cannot snapshot, and none of those three is a reason to
/// swallow the others.
fn notice(parts: &[Option<String>]) -> Option<String> {
    let said: Vec<&str> = parts.iter().filter_map(Option::as_deref).collect();

    (!said.is_empty()).then(|| said.join(NOTICE_SEPARATOR))
}

/// Installs the session `resume` names and hands back its transcript.
///
/// Split out of [`run`] because it is the one part of the startup path worth
/// testing on its own: everything around it needs a terminal, and what has to
/// be true here — that a resume either produces the session that was asked for
/// or fails loudly — is exactly what a silent fallback would break.
async fn stored_transcript(engine: &Engine, resume: Resume) -> Result<Vec<Message>> {
    let id = match resume {
        Resume::Latest => engine
            .sessions()
            .await
            .context("failed to list the stored sessions")?
            .into_iter()
            // `sessions()` answers newest first, so the latest is the first.
            .next()
            .map(|info| info.id)
            .context("there is no stored session to continue in this project")?,
        Resume::Session(id) => SessionId::from(id),
    };

    engine.resume(&id).await.context("failed to resume the session")
}

/// Turns on wheel reporting, bracketed paste and focus reporting, and extends
/// the panic hook to turn all three back off.
///
/// Bracketed paste is what makes a pasted paragraph one event instead of a
/// stream of keystrokes — without it, the newline in the middle of a paste is
/// an Enter, and Enter here sends the prompt. Left enabled on the way out it
/// would leave the user's shell wrapping their pastes in escapes nothing there
/// reads (**R13**). Focus reporting is how the notifier's gate learns whether
/// anybody is watching (**D468**), and it holds to the same discipline: left
/// on, the user's shell would be fed focus escapes nothing there reads.
fn capture_input() -> Result<()> {
    execute!(stdout(), EnableMouseCapture).context("failed to enable mouse reporting")?;
    execute!(stdout(), EnableBracketedPaste).context("failed to enable bracketed paste")?;
    execute!(stdout(), EnableFocusChange).context("failed to enable focus reporting")?;

    let installed = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Pop before the disables, mirroring push-last; popping an empty
        // stack is a no-op by the kitty spec, so a session that never pushed
        // loses nothing here.
        let _ = execute!(stdout(), PopKeyboardEnhancementFlags);
        let _ = execute!(stdout(), DisableFocusChange);
        let _ = execute!(stdout(), DisableBracketedPaste);
        let _ = execute!(stdout(), DisableMouseCapture);
        installed(info);
    }));

    Ok(())
}

/// Enables the kitty keyboard protocol where the terminal offers it
/// (**D517**), answering whether it did.
///
/// The probe writes a query to the tty and blocks up to two seconds for an
/// answer (`crossterm`'s own recommended detection), so `GANJA_DISABLE_TERM_PROBE`
/// skips it wholesale — the kill switch for a terminal that never answers,
/// and what every pty drill sets, because a test harness is exactly such a
/// terminal. Only `DISAMBIGUATE_ESCAPE_CODES` is pushed: key events stay
/// Press-shaped and every existing match arm holds; what changes is that Esc
/// arrives as `CSI 27 u`, which no read boundary can split into a phantom
/// key — the ambiguity [`escrepair`] exists to repair, removed at the
/// protocol level, which is why a session that pushed the flag runs the
/// repair in passthrough.
///
/// Must run before the first `EventStream` poll: the probe reads its answer
/// off the same internal queue the stream consumes.
/// Whether the terminal this ganja came up in is being looked at.
///
/// Focus is learned from changes — crossterm's `FocusGained`/`FocusLost` —
/// and a change presumes a starting state. Outside tmux the only honest one
/// is "looked at". Inside tmux the state is a question tmux answers
/// (`Server::focused`), and it has to be asked: measured on next-3.8
/// (2026-08-25), a pane that enables focus reporting is sent nothing about
/// the state it starts in, and a ganja spawned into a pane beside the lead —
/// every teammate — would take itself for looked-at until the first change
/// and announce nothing (**D468**). A tmux that will not answer leaves the
/// default.
async fn initial_focus() -> bool {
    use ganja_teammate_local::tmux::{Server, TMUX_PANE};

    let Ok(pane) = std::env::var(TMUX_PANE) else {
        return true;
    };
    let Ok(server) = Server::current() else {
        return true;
    };
    server.focused(&pane).await.unwrap_or(true)
}

fn capture_keys() -> bool {
    let disabled = std::env::var("GANJA_DISABLE_TERM_PROBE").is_ok_and(|value| {
        let value = value.to_ascii_lowercase();
        value == "1" || value == "true"
    });
    if disabled {
        return false;
    }
    if !matches!(ratatui::crossterm::terminal::supports_keyboard_enhancement(), Ok(true)) {
        return false;
    }
    match execute!(
        stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    ) {
        Ok(()) => {
            tracing::info!("kitty keyboard protocol enabled");
            true
        }
        Err(error) => {
            tracing::warn!("failed to push keyboard enhancement flags: {error}");
            false
        }
    }
}

fn restore() -> Result<()> {
    // Placements outlive the cells they sat on; the broom runs before the
    // screen is handed back (2026-08-15). Best-effort by nature — a terminal
    // that never drew any ignores an APC it never learned.
    if let Some(emitter) = graphics::Emitter::detect() {
        use std::io::Write as _;
        let mut out = stdout();
        let _ = out.write_all(emitter.delete_all().as_bytes());
        let _ = out.flush();
    }
    // Pop first, mirroring push-last; a no-op when nothing was pushed.
    let keys =
        execute!(stdout(), PopKeyboardEnhancementFlags).context("failed to pop keyboard flags");
    let focus = execute!(stdout(), DisableFocusChange).context("failed to disable focus reporting");
    let paste =
        execute!(stdout(), DisableBracketedPaste).context("failed to disable bracketed paste");
    let mouse =
        execute!(stdout(), DisableMouseCapture).context("failed to disable mouse reporting");
    let terminal = ratatui::try_restore().context("failed to restore the terminal");

    keys.and(focus).and(paste).and(mouse).and(terminal)
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
