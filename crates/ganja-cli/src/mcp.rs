//! `ganja mcp add/get/remove` — the config file's `mcp` table, edited from the
//! command line instead of by hand (**D483**).
//!
//! Spec: none. Upstream opencode has no MCP management CLI at all — its `mcp`
//! surface is a listing — so what is ported here is the *shape* of Claude
//! Code's and the Codex CLI's `mcp add`/`get`/`remove`, over ganja's own
//! `mcp` vocabulary (`ganja_core::config::McpLocal`/`McpRemote`), adding no
//! config key. `list` and `login` are untouched beside these three.
//!
//! Three rules decide everything below, and none of them is a matter of
//! taste:
//!
//! * **The file's own bytes survive the edit.** This shipped refusing a
//!   commented config at the target tier by name, on the reasoning that
//!   editing one meant parsing it and printing it back and so deleting every
//!   comment somebody wrote it for. The premise was wrong, and the field found
//!   it immediately: a commented config is what a person who configures
//!   anything *has*, so refusing it refused the feature exactly where it was
//!   wanted. The target file is parsed into a document that carries its own
//!   formatting, one entry is inserted, replaced or removed, and the document
//!   is printed back: comments, key order, indentation and blank lines
//!   everywhere else are the same bytes they were. A replacement is written
//!   into the slot the old entry held rather than removed and appended, so it
//!   keeps its position in the file and the comment written above it too.
//! * **Only the one entry is touched.** The document is never decoded into a
//!   typed `Config`: this build's key set is not the one whoever wrote the
//!   file was working from, and a typed round trip would silently drop every
//!   key that arrived from a newer one. The document goes further than a
//!   value type would — an untouched key keeps not just its meaning but its
//!   spelling. A file that does not parse refuses with the parse error and is
//!   never overwritten.
//! * **What is written is what the loader would accept.** The entry is
//!   constructed as JSON and then *deserialized into the real
//!   [`McpServer`]* before anything is written, so a shape this build could
//!   not read back is refused at the moment it was asked for rather than at
//!   the next launch. The three refusals the loader makes after decoding — an
//!   empty command, a URL nothing may send headers to, an `output_limit` of
//!   zero — are made here too, by *calling* the one authority for them
//!   ([`McpServer::check`]) rather than by spelling them again: a file this
//!   wrote that the next launch will not read is the failure a writer exists
//!   to prevent, and two spellings of the rule are two things to keep in
//!   step. `import.rs` calls the same method for the same reason. What then
//!   reaches the file is that same validated entry, serialized by the library
//!   that prints the document — never table syntax assembled as text.
//!
//! Nothing here connects to anything. An entry lands in a file, and the note
//! printed on success says exactly when it takes effect — `/mcp` Reconnect,
//! or the next start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::{fs, io};

use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use ganja_core::config::{Config, McpServer};
use ganja_permission::Project;
use serde_json::{Map, Value};
use toml_edit::{DocumentMut, Item, Table};

use crate::position::located;
use crate::staging::stage;

/// The config file this edits, in every tier — the one name ganja reads.
const CONFIG_FILE: &str = "ganja.toml";

/// The table an entry lives under, in every tier.
const TABLE: &str = "mcp";

/// What `ganja mcp add` was asked to write.
///
/// `--url` and a trailing `-- <cmd>` are the two kinds of server, and clap
/// decides between them: naming both conflicts, naming neither is a missing
/// required argument. Which one was named also decides which of the other
/// flags may appear — `--header` belongs to a remote, `--env` and `--cwd` to
/// a local — so a flag that could never have applied is a typed refusal and
/// not a silently ignored word.
#[derive(Debug, Args)]
pub(crate) struct AddArgs {
    /// What to call it. This is the name `/mcp`, `ganja mcp list` and every
    /// tool it lends (`mcp__<name>__<tool>`) will use.
    pub(crate) name: String,
    /// Make the server available globally rather than only in this checkout.
    #[arg(long)]
    pub(crate) global: bool,
    /// Replace an entry of this name that the target file already holds.
    #[arg(long)]
    pub(crate) force: bool,
    /// A remote server's endpoint. Must be `https`, or `http` to loopback.
    #[arg(
        long,
        value_name = "URL",
        required_unless_present = "command",
        conflicts_with = "command"
    )]
    pub(crate) url: Option<String>,
    /// A header sent with every request to a remote server, `Key=Value`.
    #[arg(long, value_name = "KEY=VALUE", conflicts_with = "command")]
    pub(crate) header: Vec<String>,
    /// Mark a remote server for OAuth: `ganja mcp login <name>` discovers its
    /// authorization server and runs the browser login (the config's
    /// `oauth: {}`). Without this, login refuses the server by name.
    #[arg(long, conflicts_with = "command")]
    pub(crate) oauth: bool,
    /// A variable layered over the ones a local server inherits, `KEY=VALUE`.
    #[arg(long, value_name = "KEY=VALUE", conflicts_with = "url")]
    pub(crate) env: Vec<String>,
    /// Directory a local server runs in; relative to the project root.
    #[arg(long, value_name = "DIR", conflicts_with = "url")]
    pub(crate) cwd: Option<String>,
    /// Milliseconds one request may take. Governs requests, never the connect.
    #[arg(long, value_name = "MS")]
    pub(crate) timeout: Option<u64>,
    /// Bytes one tool result may carry before it is clamped.
    #[arg(long, value_name = "BYTES")]
    pub(crate) output_limit: Option<u64>,
    /// Write it configured but not connected.
    #[arg(long)]
    pub(crate) disabled: bool,
    /// A local server's program and its arguments, after `--`.
    #[arg(last = true, value_name = "CMD")]
    pub(crate) command: Vec<String>,
}

/// What `ganja mcp remove` was asked to delete, and from where.
#[derive(Debug, Args)]
pub(crate) struct RemoveArgs {
    /// The entry's name, as `ganja mcp list` shows it.
    pub(crate) name: String,
    /// Remove from the global table instead of this checkout or its project file.
    #[arg(long)]
    pub(crate) global: bool,
}

/// Which file a write lands in — the two tiers this command can edit.
///
/// Not every tier a load reads: `$GANJA_CONFIG` names a file that is a
/// request rather than a place, and the project walk reads ancestors. Those
/// are tiers this *reports* about (see [`origin`]) and never writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    /// `<project root>/ganja.toml`.
    Project,
    /// The worktree's table in `<config home>/ganja.toml`.
    Checkout,
    /// `<config home>/ganja.toml`.
    Global,
}

impl Tier {
    const ALL: [Self; 3] = [Self::Project, Self::Global, Self::Checkout];

    /// What a message calls it.
    fn label(self) -> &'static str {
        match self {
            Self::Project => "project file",
            Self::Global => "global table",
            Self::Checkout => "checkout table",
        }
    }

    /// The directory this tier's file sits in.
    ///
    /// The global directory is [`ganja_core::config::config_home`] — the same
    /// resolution the next launch reads the global tier through, so a write
    /// follows `GANJA_CONFIG_HOME` and a `~/.ganja` wherever they moved it.
    fn directory(self, cwd: &Path) -> Result<PathBuf> {
        match self {
            Self::Project => Ok(Project::resolve(cwd).root().to_path_buf()),
            Self::Global | Self::Checkout => ganja_core::config::config_home()
                .context("no config home could be resolved, so there is nowhere global to write"),
        }
    }
}

/// Adds one entry to a config file, or replaces one with `--force`.
pub(crate) fn add(args: &AddArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read the working directory")?;
    check_name(&args.name)?;

    let entry = entry(args)?;
    validate(&args.name, &entry)?;
    let body = shaped(&args.name, &entry)?;

    let tier = if args.global {
        Tier::Global
    } else if args.url.is_some() {
        Tier::Project
    } else {
        Tier::Checkout
    };
    let path = writable(tier, &cwd)?;
    let mut document = document(&path)?;
    let root = Project::resolve(&cwd);
    let servers = scoped_servers(&mut document, &path, tier, root.root(), &args.name)?;

    if held(servers, &args.name) && !args.force {
        bail!(
            "mcp server \"{}\" is already in {}; pass --force to replace it",
            args.name,
            path.display()
        );
    }
    let replaced = put(servers, &args.name, body);
    write(&path, &document)?;

    let action = if replaced { "replaced" } else { "added" };
    if !args.global && args.url.is_some() {
        println!(
            "{action} mcp server \"{}\" in {}; calls to this server will ask because the checkout declares it",
            args.name,
            path.display()
        );
    } else {
        println!("{action} mcp server \"{}\" in {}", args.name, path.display());
    }
    shadow(tier, &args.name, &cwd);
    println!("a running session picks this up with `/mcp` → Reconnect, or at its next start");

    Ok(())
}

/// Prints one entry as it resolved, and which file it came from.
pub(crate) fn get(name: &str) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read the working directory")?;
    let config = Config::load(&cwd).context("failed to read the config")?;

    let Some(server) = config.mcp.get(name) else {
        bail!("{}", unknown(name, &config));
    };

    println!("mcp server \"{name}\"");
    for (field, value) in describe(server) {
        println!("  {field:<13}{value}");
    }
    println!("  {:<13}{}", "origin", origin(name, &cwd));

    Ok(())
}

/// Deletes one entry from a config file.
pub(crate) fn remove(args: &RemoveArgs) -> Result<()> {
    let cwd = std::env::current_dir().context("failed to read the working directory")?;
    let root = Project::resolve(&cwd);
    let tier = if args.global {
        Tier::Global
    } else {
        let path = writable(Tier::Checkout, &cwd)?;
        if checkout_key(&document(&path)?, root.root(), &args.name).is_some() {
            Tier::Checkout
        } else {
            Tier::Project
        }
    };
    let path = writable(tier, &cwd)?;
    let mut document = document(&path)?;
    let servers = scoped_servers(&mut document, &path, tier, root.root(), &args.name)?;

    if take(servers, &args.name).is_none() {
        bail!("mcp server \"{}\" is not in {}", args.name, path.display());
    }
    write(&path, &document)?;

    println!("removed mcp server \"{}\" from {}", args.name, path.display());
    // The other tier, because a `ganja.toml` there is a file whose entry is
    // still merged, and saying nothing about it would read as "it is gone now".
    for (remaining, file) in holders(&args.name, &cwd) {
        println!("still configured in {} ({})", file.display(), remaining.label());
    }
    println!(
        "a running session keeps it until its next start; `/mcp` → Reconnect \
         does not remove a connected server"
    );

    Ok(())
}

/// The file a write to `tier` lands in.
///
/// One name, and the only one the loader reads. A directory holding a legacy
/// config is refused rather than edited — that file has to be converted
/// whatever this command does, and an entry written now would be an entry to
/// convert later.
///
/// The refusal fires whether or not a `ganja.toml` sits beside the legacy file
/// (**R-15**, amending **R-7**). It used to fire only for a directory holding
/// no `ganja.toml` at all, on the reasoning that the loader would say the rest
/// and this command should not say it twice — which was right only while the
/// loader still *read* the legacy file. It refuses one now, so writing into
/// the `ganja.toml` beside it would print a success over a directory the very
/// next launch declines. The condition mirrors the loader's own (**AC-2**),
/// which is what keeps one answer between them, and it is spelled once in
/// [`crate::migrate::unmigrated`] so that every command writing a `ganja.toml`
/// answers the same way.
fn writable(tier: Tier, cwd: &Path) -> Result<PathBuf> {
    let directory = tier.directory(cwd)?;
    crate::migrate::unmigrated(&directory)?;

    Ok(directory.join(CONFIG_FILE))
}

/// Reads the target file as an editable document, or an empty one when it is
/// absent.
///
/// A document that carries its own formatting, and deliberately not a
/// `Config`, nor even a value type: this build's key set is not necessarily
/// the one the file was written against, and both of those round trips print
/// the document back from what they understood of it — the typed one dropping
/// unknown keys outright, the value one dropping every comment and every
/// choice of formatting. This holds the bytes, so everything this does not
/// touch is returned unchanged rather than re-rendered. A file that does not
/// parse is an error and never an empty document, because the alternative is a
/// write that deletes whatever was in it.
///
/// The refusal names the message and the position and never the line itself:
/// `toml_edit`'s own `Display` reproduces the offending line, and the line
/// this failed on may be an `mcp` entry's `headers` — the one place a bearer
/// token is spelled, whose values this command withholds even from `get`.
fn document(path: &Path) -> Result<DocumentMut> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("{} could not be read", path.display()));
        }
    };

    text.parse::<DocumentMut>().map_err(|error| {
        anyhow!(
            "{} could not be parsed: {}",
            path.display(),
            located(error.message(), error.span(), &text)
        )
    })
}

/// The document's `mcp` table, created empty when the file has none.
///
/// An `mcp` key holding something that is not a table is refused rather than
/// replaced: whatever it is, it is not this command's to throw away. The
/// created one is *implicit*, so a file gaining its first entry gains a
/// `[mcp.<name>]` header and not an empty `[mcp]` above it — and, symmetrically,
/// a table this created and never wrote into leaves no trace.
fn servers<'a>(document: &'a mut DocumentMut, path: &Path) -> Result<&'a mut Item> {
    child_table(document.as_item_mut(), TABLE, path)
}

fn child_table<'a>(parent: &'a mut Item, key: &str, path: &Path) -> Result<&'a mut Item> {
    let inline = parent.is_value();
    let parent = parent.as_table_like_mut().context("expected a configuration table")?;
    if !parent.contains_key(key) {
        let mut table = Table::new();
        table.set_implicit(true);
        parent.insert(key, if inline { inline_value(table) } else { Item::Table(table) });
    }
    let item = parent.get_mut(key).expect("the key was inserted if absent");
    if item.as_table_like().is_none() {
        bail!("{}'s `{key}` is not a table", path.display());
    }
    Ok(item)
}

/// The loader merges matching checkout keys in lexical order, including aliases of the root.
fn checkout_key<'a>(document: &'a DocumentMut, root: &Path, name: &str) -> Option<&'a str> {
    use etcetera::base_strategy::{BaseStrategy as _, Xdg};

    document
        .get("checkout")?
        .as_table_like()?
        .iter()
        .filter_map(|(key, table)| {
            if !table.get(TABLE).is_some_and(|servers| held(servers, name)) {
                return None;
            }
            let path = match key.strip_prefix("~/") {
                Some(rest) => Xdg::new().ok()?.home_dir().join(rest),
                None => PathBuf::from(key),
            };
            (path.is_absolute() && fs::canonicalize(path).ok().as_deref() == Some(root))
                .then_some(key)
        })
        .max()
}

fn scoped_servers<'a>(
    document: &'a mut DocumentMut,
    path: &Path,
    tier: Tier,
    root: &Path,
    name: &str,
) -> Result<&'a mut Item> {
    if tier != Tier::Checkout {
        return servers(document, path);
    }
    let root = fs::canonicalize(root).context("could not resolve the checkout root")?;
    let key = checkout_key(document, &root, name)
        .or_else(|| root.to_str())
        .context("the checkout root is not UTF-8")?
        .to_owned();
    let checkout = child_table(document.as_item_mut(), "checkout", path)?;
    let scope = child_table(checkout, &key, path)?;
    child_table(scope, TABLE, path)
}

/// Whether the `mcp` table already declares `name`.
fn held(servers: &Item, name: &str) -> bool {
    servers.as_table_like().is_some_and(|table| table.contains_key(name))
}

/// Puts `entry` under the `mcp` table, and says whether it replaced one that
/// was already there.
///
/// A replacement is written into the slot the old entry held rather than
/// removed and appended, which is what keeps its position in the file and the
/// comment somebody wrote above it — for a `[mcp.<name>]` header, both of those
/// live on the table itself. It keeps the old entry's *spelling* too: one the
/// file wrote inline stays inline, because promoting `docs = { … }` to a
/// `[mcp.docs]` header would move it out of the table it was written in.
///
/// The name goes in as a key rather than as text in a header, so one that
/// needs quoting — anything outside TOML's bare-key alphabet, a `.` included —
/// is quoted by the same encoder that will print it.
fn put(servers: &mut Item, name: &str, entry: Table) -> bool {
    // An `mcp` the file spelled inline can hold nothing but values, so an
    // entry appended to one has to be a value as well.
    let inline = servers.is_value();
    let table = servers.as_table_like_mut().expect("`servers` refuses anything else");

    let Some(slot) = table.get_mut(name) else {
        let fresh = if inline { inline_value(entry) } else { Item::Table(entry) };
        table.insert(name, fresh);

        return false;
    };

    let fresh = match &*slot {
        Item::Table(old) => {
            let mut fresh = entry;
            *fresh.decor_mut() = old.decor().clone();
            fresh.set_position(old.position());
            Item::Table(fresh)
        }
        _ => inline_value(entry),
    };
    *slot = fresh;

    true
}

/// Deletes `name` from the `mcp` table, or says it was not there.
fn take(servers: &mut Item, name: &str) -> Option<Item> {
    servers.as_table_like_mut().expect("`servers` refuses anything else").remove(name)
}

/// One entry as an inline value, for a table that can hold nothing else.
fn inline_value(entry: Table) -> Item {
    Item::Value(toml_edit::Value::InlineTable(entry.into_inline_table()))
}

/// The validated [`entry`] as the document takes it.
///
/// Serialized by the same library that prints the file back rather than
/// composed as table syntax: the escaping and the rendering of every scalar
/// are that library's, which is the only way the bytes written and the bytes
/// read can be one decision. Nested maps (`headers`, `environment`) stay
/// inline, because this converts the entry's own table and nothing under it.
fn shaped(name: &str, entry: &Value) -> Result<Table> {
    toml_edit::ser::to_document(entry)
        .map(DocumentMut::into_table)
        .map_err(|error| anyhow!("mcp server \"{name}\" could not be written as TOML: {error}"))
}

/// Writes `document` to `path`, staged beside it and renamed into place.
///
/// Staged rather than written in place because this rewrites a file that
/// already exists and that the next launch has to be able to read: a write
/// interrupted halfway leaves a truncated config, and a rename within one
/// directory is the one step that cannot. `import.rs` writes with
/// `create_new` for the same reason inverted — it only ever creates.
fn write(path: &Path, document: &DocumentMut) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("{} could not be created", parent.display()))?;
    }

    // The document prints back exactly what it read, so a file that ended in a
    // newline still does. One is added only where there was none to keep —
    // a document this created, or one somebody saved without a final newline.
    let mut text = document.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }

    let staged = stage(path, text.as_bytes())?;
    staged.persist(path).map_err(|error| {
        // `PersistError` hands the staged file back rather than dropping it,
        // so the temporary outlives the failed rename by exactly as long as
        // this closure holds it: letting the error go is what removes the
        // file, and leaving one behind would leave a dotted half-config in a
        // project directory forever.
        anyhow!("{} could not be written: {}", path.display(), error.error)
    })?;

    Ok(())
}

/// Refuses a name that could not be an entry key.
///
/// A separator is the one that matters: nothing here joins a name onto a
/// path, but a name carrying one reads as a path to whoever typed it, and an
/// entry called `a/b` is one they will look for in a file called `b`.
fn check_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("an mcp server needs a name");
    }
    if name.contains(['/', '\\']) {
        bail!("mcp server \"{name}\" carries a path separator; a name is not a path");
    }

    Ok(())
}

/// Builds the entry's JSON, exactly as it will sit in the file.
///
/// Only what was asked for is written. A key left out is a key the loader
/// fills with the default it documents, and writing that default back would
/// pin today's value into somebody's config file forever.
fn entry(args: &AddArgs) -> Result<Value> {
    let mut object = Map::new();

    if let Some(url) = &args.url {
        object.insert("type".to_owned(), Value::from("remote"));
        object.insert("url".to_owned(), Value::from(url.clone()));
        if !args.header.is_empty() {
            object.insert("headers".to_owned(), pairs(&args.header, "--header")?);
        }
        if args.oauth {
            // The empty table is the whole vocabulary: `oauth = {}` is the
            // config's opt-in marker for discovery + PKCE (D466), and writing
            // any richer shape here would invent keys the loader refuses.
            object.insert("oauth".to_owned(), Value::Object(Map::new()));
        }
    } else {
        object.insert("type".to_owned(), Value::from("local"));
        object.insert(
            "command".to_owned(),
            Value::from(args.command.iter().map(String::as_str).collect::<Vec<_>>()),
        );
        if let Some(cwd) = &args.cwd {
            object.insert("cwd".to_owned(), Value::from(cwd.clone()));
        }
        if !args.env.is_empty() {
            object.insert("environment".to_owned(), pairs(&args.env, "--env")?);
        }
    }
    if args.disabled {
        object.insert("enabled".to_owned(), Value::from(false));
    }
    if let Some(timeout) = args.timeout {
        object.insert("timeout".to_owned(), Value::from(timeout));
    }
    if let Some(limit) = args.output_limit {
        object.insert("output_limit".to_owned(), Value::from(limit));
    }

    Ok(Value::Object(object))
}

/// Turns `KEY=VALUE` words into the object they describe.
///
/// The value keeps every `=` after the first: a header value and an
/// environment value are both allowed to hold one, and splitting on the last
/// would quietly truncate a base64 token.
fn pairs(words: &[String], flag: &str) -> Result<Value> {
    let mut map = Map::new();
    for word in words {
        let Some((key, value)) = word.split_once('=') else {
            bail!("{flag} takes KEY=VALUE; got \"{word}\"");
        };
        if key.trim().is_empty() {
            bail!("{flag} was given a value with no key");
        }
        map.insert(key.to_owned(), Value::from(value));
    }

    Ok(Value::Object(map))
}

/// Refuses an entry the next launch would not read, before anything is
/// written.
///
/// The decoding half is the real config type, so its `deny_unknown_fields`
/// and its `NonZeroU64`s answer for the shape. What follows the decode is
/// [`McpServer::check`] — the loader's own three refusals, *called* rather
/// than repeated: they are what stands between a written entry and a config
/// file that does not load, so a second spelling of them here would be a
/// second thing to keep in step with the loader.
fn validate(name: &str, entry: &Value) -> Result<()> {
    let server: McpServer = serde_json::from_value(entry.clone()).map_err(|error| {
        anyhow!("mcp server \"{name}\" is not one this build could read: {error}")
    })?;

    server.check(name).map_err(|message| anyhow!(message))
}

/// Says so when the other config file holds this name too, naming which one
/// wins.
///
/// A warning and not a refusal: two tiers naming one server is how somebody
/// overrides a global entry for one project, and the failure worth preventing
/// is only the silent one — an `add` that appears to do nothing because the
/// file that wins was not the file written.
///
/// The answer names a *tier*, which is what somebody thinks in when they type
/// `--global`. Within one tier there is nothing to say: one name, one file.
fn shadow(written: Tier, name: &str, cwd: &Path) {
    let entries = holders(name, cwd);
    let Some((winner, _)) = entries.last() else { return };
    for (tier, file) in &entries {
        if *tier != written {
            eprintln!(
                "warning: mcp server \"{name}\" is also in {} ({}); the {}'s entry wins at load",
                file.display(),
                tier.label(),
                winner.label()
            );
        }
    }
}

/// Which of the two files this command writes holds `name`, spelled for a
/// person.
///
/// Derived by reading the files rather than asked of the loader, which merges
/// and does not report where a value came from. Honest about its own reach:
/// a name that resolved from somewhere else — an ancestor directory's config,
/// `$GANJA_CONFIG`, an installed plugin — is reported as exactly that rather
/// than attributed to a file it is not in.
fn origin(name: &str, cwd: &Path) -> String {
    let holders: Vec<String> = holders(name, cwd)
        .into_iter()
        .map(|(tier, path)| format!("{} ({})", path.display(), tier.label()))
        .collect();

    match holders.as_slice() {
        [] => "not in either file `ganja mcp add` writes — an ancestor directory's \
                config, $GANJA_CONFIG, or an installed plugin"
            .to_owned(),
        [only] => only.clone(),
        [earlier @ .., last] => format!("{} (overridden by {last})", earlier.join(", ")),
    }
}

/// The file at `tier`, when it is there.
fn tier_file(tier: Tier, cwd: &Path) -> Option<PathBuf> {
    let path = tier.directory(cwd).ok()?.join(CONFIG_FILE);

    path.is_file().then_some(path)
}

/// Whether `path` declares an `mcp` entry called `name`.
///
/// A question about content and nothing more, so a file that cannot be read or
/// parsed answers "no" rather than failing a command that was only ever going
/// to print a warning about it.
fn holders(name: &str, cwd: &Path) -> Vec<(Tier, PathBuf)> {
    let project = Project::resolve(cwd);
    Tier::ALL
        .into_iter()
        .filter_map(|tier| {
            let path = tier_file(tier, cwd)?;
            let doc = document(&path).ok()?;
            let present = if tier == Tier::Checkout {
                checkout_key(&doc, project.root(), name).is_some()
            } else {
                doc.get(TABLE).is_some_and(|servers| held(servers, name))
            };
            present.then_some((tier, path))
        })
        .collect()
}

/// One entry's fields, in the order somebody reads them.
///
/// A header's *value* never appears. A configured header is where a token
/// goes, and `get` is a command whose output lands in terminal scrollback and
/// in pasted bug reports; the names are what somebody is checking, and they
/// are enough to see that the entry is the one they wrote.
fn describe(server: &McpServer) -> Vec<(&'static str, String)> {
    let mut fields = Vec::new();
    match server {
        McpServer::Local(local) => {
            fields.push(("type", "local".to_owned()));
            fields.push(("command", local.command.join(" ")));
            if let Some(cwd) = &local.cwd {
                fields.push(("cwd", cwd.clone()));
            }
            if !local.environment.is_empty() {
                fields.push(("environment", names(&local.environment)));
            }
            fields.push(("enabled", local.enabled.to_string()));
            fields.push(("timeout", budget(local.timeout.map(|ms| ms.get()))));
            fields.push(("output_limit", budget(local.output_limit)));
        }
        McpServer::Remote(remote) => {
            fields.push(("type", "remote".to_owned()));
            fields.push(("url", remote.url.clone()));
            if !remote.headers.is_empty() {
                fields.push(("headers", names(&remote.headers)));
            }
            if remote.oauth.is_some() {
                fields.push(("oauth", "configured".to_owned()));
            }
            fields.push(("enabled", remote.enabled.to_string()));
            fields.push(("timeout", budget(remote.timeout.map(|ms| ms.get()))));
            fields.push(("output_limit", budget(remote.output_limit)));
        }
    }

    fields
}

/// The keys of a header or environment map, values withheld.
fn names(map: &BTreeMap<String, String>) -> String {
    map.keys().cloned().collect::<Vec<_>>().join(", ")
}

/// A budget the entry set, or the fact that it did not.
///
/// "(default)" rather than the number this build would use: the default is
/// this build's and printing it here would read as something the file says.
fn budget(asked: Option<u64>) -> String {
    asked.map_or_else(|| "(default)".to_owned(), |value| value.to_string())
}

/// The refusal for a name nothing configures, listing what is configured.
fn unknown(name: &str, config: &Config) -> String {
    if config.mcp.is_empty() {
        return format!("mcp server \"{name}\" is not configured, and neither is any other");
    }

    format!(
        "mcp server \"{name}\" is not configured; configured: {}",
        config.mcp.keys().cloned().collect::<Vec<_>>().join(", ")
    )
}

#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;
