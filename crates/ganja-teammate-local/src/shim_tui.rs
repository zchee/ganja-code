//! A shim teammate rendered in its CLI's own native TUI, in a tmux pane
//! (P28, **D512**).
//!
//! Upstream opencode has no counterpart and neither does Claude Code: neither
//! harness runs another vendor's agent as a teammate, let alone that vendor's
//! interactive TUI in a split beside the lead, so every sentence here is
//! ganja's own. It is the **second surface** the three shim CLIs can be run
//! on, and the one every spawn door reaches since P28: [`crate::shim`]
//! bridges the mailbox to a CLI's *headless* door through a pipe, while this
//! module bridges it to the CLI's *interactive* door through a pane — the
//! composer a person would type into, with the lead's messages pasted into it
//! instead. The headless machinery stays in the tree, unit-tested and
//! reachable by no spawn door in this build; `Engine::with_teammates`'s three
//! shim slots say so where they are wired.
//!
//! # What a pane changes, and what it does not
//!
//! What does **not** change is the whole of **D508**: the CLI runs at the same
//! pinned floors — [`TuiDriver::tui_argv`] is each driver's own spelling of
//! them, floors only, never a prompt and never an identity flag — and the
//! spawn raises the same always-ask `teammate_foreign` gate. A pane does not
//! widen what a person consented to; it changes who answers the CLI's *own*
//! prompts. A headless child answers nobody (the deadline was how a wedged one
//! was noticed), while a TUI's own screens are in its own pane, where a person
//! can answer whatever that CLI shows — which is exactly why
//! this shape has **no per-turn deadline**: **D509**'s own rationale for the
//! deadline was that a shim's progress was unobservable, and a TUI in a pane
//! is a thing a person can look at. `teammates.shim_turn_timeout` keeps
//! governing the headless machinery only, and nothing here reads it.
//!
//! What changed on 2026-08-24 is the half **D512** deliberately left out: a
//! pane is no longer send-only. The lead's words reach the composer, and what
//! the CLI answers is carried back out of its own transcript
//! ([`crate::readback`], **D515**) as ordinary mail from this
//! member — the pane still renders them for the person watching it, and the
//! mailbox now carries them too. The spawn dialog and the `/teammate` ring say
//! so, in the sentence that used to say the opposite:
//! [`pane_line`] is that
//! sentence, per CLI, read by both through [`TeammateBackend::surface_line`]
//! and [`spawn_lines`] — beside
//! [`posture_line`](ganja_core::teammate::posture_line)'s bound, which a pane does not move and which stays
//! pinned to the probe that measured it.
//!
//! # The wire is bracketed paste, never `send-keys -l`
//!
//! Measured 2026-08-20, against codex's and agy's composers and then against
//! a stub that enables bracketed paste and records its input: `load-buffer -`
//! (the text on the client's **stdin**, so no byte of it is on an argv `ps`
//! shows to every user — the rule grok's prompt file already encodes) then
//! `paste-buffer -p` lands a multi-line body in the composer as **one**
//! message with its newlines intact, and `Enter` submits it. The stub
//! received exactly `\x1b[200~<body>\x1b[201~\n` — one bracketed body and one
//! Enter after the close bracket — which is what `tests/shim_tui.rs` asserts
//! byte for byte. [`crate::tmux::Server::paste_submit`] is that
//! sequence; it is not safe against concurrent calls to one pane, so the
//! runner here delivers **one message at a time per member**.
//!
//! Two rules make that wire safe to carry a peer's own words. First, the body
//! is control-neutralized before it is framed (`paste_body`): the paste's
//! own `ESC[201~` close is a control sequence, and a peer message that
//! contained one would otherwise end the paste early and land the rest as raw
//! keystrokes — so every control character but `\n` and `\t` is stripped, the
//! way `ganja-tui`'s notifier already strips them from text carried inside an
//! escape. Second, a delivery that fails is a ring note **and a word back to
//! the sender**, never a blind redelivery: the text may be sitting
//! pasted-but-unsubmitted in the composer, so pasting it again unseen is the
//! one thing forbidden (the lead's rulings 8(a) and 8(b)), and under
//! [`Delivery::FireAndForget`] the sender is told rather than left to assume it
//! landed.
//!
//! # Readiness is a poll with a ceiling, never a gate
//!
//! After the launch line the pane is captured every [`READY_POLL`] for up to
//! [`READY_WAIT`], looking for the driver's own composer marker. Seeing it is
//! the ordinary case — held for [`READY_SETTLE`] before the first paste, because
//! a composer that has just drawn drops an Enter (codex, measured in the W5
//! walkthrough). The marker counted is the **composer's** and never the pane
//! shell's: since **D520** the shell in the pane is the person's own, and a
//! person's prompt may draw the very glyph — grok's `❯` is every popular zsh
//! theme's, and on 2026-08-25 a marker the shell drew passed for the
//! composer, so the paste that followed landed in a grok still drawing,
//! which dropped the Enter and left the preamble sitting in its composer. So
//! a marker counts only on a row **below** the launch line's own, or, on a
//! screen that row is gone from, only once `#{pane_current_command}` no
//! longer answers what it did before the line was typed
//! ([`composer_shown`], which owns both
//! doors and what the line's own head, [`tmux::LAUNCH_HEAD`] since **D554**,
//! does to them). The
//! one way a launch line hands the pane back to a shell that would prompt
//! again, a failed `exec`, is closed by the line's own `|| exit`
//! ([`LAUNCH_TAIL`]), which turns it
//! into the death below. **Not** seeing it is a ring note and a proceed, never a
//! spawn failure: a first spawn in an untrusted directory shows a trust
//! dialog before the composer, a logged-out CLI shows a login screen, and a
//! person answers both in the pane. What the timeout changes is not whether a
//! message is delivered but whether it is **submitted**: a spawn that saw its
//! marker presses Enter, one that timed out pastes the text and presses none,
//! because an Enter into a pane that may be holding that trust or login dialog
//! answers it unseen (HIGH-3, ruling F3). The text waits in the composer for
//! the person, who is looking at the pane. The one outcome that *is* a
//! failure is the pane's process **dying** inside the window — grok's every
//! spawn on this machine, refusing its sandbox profile and exiting 1 — and
//! that is refused **by the vendor's own sentence**: the pane is kept on exit
//! (`remain-on-exit`, set before the launch line so the words survive the
//! exit), its last words are captured *first*, and only then is the dead pane
//! closed, because a dead pane left on screen would halve the teammates'
//! column on every refusal (ruling 8(c)). The words travel in the refusal the
//! lead reads.
//!
//! Those last words are the pane's trailing **block** rather than its last
//! line ([`last_words`], bead `ocz2`), because a
//! vendor's refusal is routinely two lines and the last of them points at the
//! first: grok's own says *"see the warning above for the cause"*, so a quote
//! that stopped at the last line carried the pointer and dropped the cause,
//! and the person had to reproduce the spawn by hand to read the line the
//! refusal had told them to read. The block is bounded in lines and in bytes
//! (`LAST_WORDS_LINES`, `LAST_WORDS_BYTES`), and it keeps its newlines only
//! where something reads prose: the spawn refusal, the member's ring row and
//! [`Exited::notice`](ganja_core::teammate::Exited::notice) each flatten it
//! through [`ganja_core::teammate::last_words_inline`], because all three are
//! drawn on surfaces that render exactly one line and would otherwise cut the
//! block at its first newline. What keeps the real `\n` is what a **model**
//! reads: [`Exited::last_words`](ganja_core::teammate::Exited) itself and the
//! inbox message built from it.
//!
//! # What ends a pane, and in what order
//!
//! A pane's process is its own process-group leader (tmux `setsid`s it;
//! measured), so ending the member is ending that group — and agy survives
//! the `SIGHUP` a bare `kill-pane` sends (measured, the plan's fact 7). So
//! the order is the lead's ruling F3: **TERM the group first, while the pane
//! still pins the pid** and the recorded `(pane_id, birth)` pair can vouch
//! that the pid is ours; wait for the pane to stop listing live; KILL if it
//! did not; and only then close what is left — a dead pane under
//! `remain-on-exit` — through the one door that closes dead panes and nothing
//! else. Signalling after the pane was killed would signal a pid the kernel
//! may already have handed to somebody else.
//!
//! A lead that dies leaves its panes: a foreign CLI's argv carries no
//! `--agent-id`/`--parent-session-id` pair, so [`crate::reaper`]'s
//! witness cannot match it and leaves the pane alone under "no owner proof,
//! no signal" — it is a visible TUI a person closes by hand. Nothing here
//! writes a shim orphan record either: the `.shims` sweep signals what it
//! proves is ours, and a pane whose process ganja did not fork is not that.
//!
//! A pane whose process ends **after** readiness — the CLI quit on its own,
//! crashed, or a person closed the pane — is noticed by the member's own loop
//! ([`LIVENESS_POLL`]), not only by the next paste that would have failed
//! into it: the pane's last words are read while the corpse is still on screen,
//! the messages still in that member's inbox are answered to their senders
//! rather than left unread, the corpse is closed through the same dead-only
//! door, the lead's model is told in prose, and the registry is handed an
//! [`Exited`] the lead's next pass retires the member on — the record out of
//! the team file, the row off the roster. The spawn-window death stays what
//! it was, a refusal carrying the CLI's last words; this is the other half,
//! for a member that was live and then was not.
//!
//! # Where the vendor's spelling lives
//!
//! [`TuiDriver`] is a companion trait over the three driver types of the
//! sibling modules, defined and implemented **here** and delegating to the
//! inherent `tui_argv()` / `READY_MARKER` those modules shipped (the lead's
//! ruling 3): a local trait over sibling types reopens no driver file and
//! avoids a second `match MemberBackend` dispatch table. What each driver
//! answers is pinned against that CLI's own recording under
//! `tests/fixtures/*-tui-probe.txt`, beside the driver.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use ganja_core::teammate::{
    Delivery, Exited, PaneFate, RECENT_CALLS, SETTLE, SpawnSpec, Spawned, TeammateBackend,
    Unsupported, backend_name, last_words_inline, push_recent, runner,
};
use ganja_protocol::team::{Frame, MemberBackend, ShutdownApproved, ShutdownRequest, Tagged};
use ganja_team::{MailboxMessage, MemberName, ShimCli, Surface, mailbox, record};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::agy::Agy;
use crate::codex::Codex;
use crate::grok::Grok;
use crate::liveness::{self, Gone, LIVENESS_POLL};
use crate::reaper::Pane;
use crate::shim::{self, Driver};
use crate::tmux::{self, Closed, Killed, Server, TmuxError};
use crate::{pane, readback};

/// How long a spawn waits for the CLI's composer to show before it proceeds
/// without having seen it.
///
/// A ceiling on the ordinary case, not a timeout a spawn fails on: the
/// module doc says why a miss is a note and a proceed. Fifteen seconds is
/// longer than any of the three TUIs took to reach its composer when probed
/// cold on this machine, and shorter than a person's patience with a spawn
/// that appears to hang.
pub const READY_WAIT: Duration = Duration::from_secs(15);

/// How often the readiness poll captures the pane.
pub const READY_POLL: Duration = Duration::from_millis(250);

/// How long a spawn waits **after** the composer marker first shows before
/// it pastes — the P28 W5 walkthrough's finding, measured against codex.
///
/// A marker on screen is a composer that *draws*; it is not yet one that
/// *submits*. The live walkthrough spawned a real codex, saw its composer
/// line at 0.2–0.3 s, pasted and pressed Enter at once — and the text sat in
/// the composer unsubmitted while the `/teammate` ring said "delivered": codex
/// takes the paste but drops an Enter that arrives inside its first moments
/// (4 of 5 runs at 0.2 s; the one that submitted was the slowest marker, at
/// 0.29 s), where the same paste-and-Enter half a second after the marker
/// submitted in 6 of 6 runs and a full second in 3 of 3 — all recorded in
/// `tests/fixtures/codex-tui-probe.txt`. A second is twice the measured
/// floor, on a ceiling of fifteen, and it is spent only on the spawn's own
/// first paste: later deliveries find a composer long past its startup.
/// Spent by all three CLIs although only codex was measured, because the
/// failure is a TUI's own startup window rather than anything codex-shaped,
/// and a second on a fifteen-second ceiling is not worth a per-driver answer
/// until a driver is measured to need a different one.
/// The liveness listing that turns a sighting into [`Readiness::Seen`] runs
/// **after** this wait, so a pane that dies during it is still refused by
/// its last words rather than handed back as a member.
pub const READY_SETTLE: Duration = Duration::from_secs(1);

/// How often the runner looks for a pane that has stopped listing live after
/// its group was signalled.
const GONE_POLL: Duration = Duration::from_millis(50);

/// What the ring says once the composer marker was seen.
pub const RING_READY: &str = "composer ready in the pane";

/// What the ring says when the marker never showed inside [`READY_WAIT`].
///
/// Names the two things a person can act on — that the paste went ahead, and
/// that the pane may be showing a dialog only they can answer.
pub const RING_NOT_READY: &str = "composer marker not seen in the pane; pasting anyway — a \
     trust or login dialog may be waiting there for you";

/// What the ring says after one message was pasted and submitted.
pub const RING_DELIVERED: &str = "delivered to pane";

/// What the ring says after a delivery failed.
///
/// The text may be sitting in the composer unsubmitted; it is not pasted
/// again unseen (ruling 8(a)).
pub const RING_DELIVERY_FAILED: &str = "delivery to pane failed";

/// What the ring says after a message was pasted into a composer whose marker
/// never showed — and therefore **not** submitted.
///
/// The spawn saw no composer, which may mean a trust or login dialog is up, so
/// pressing Enter would answer that dialog unseen (HIGH-3, ruling F3's
/// reasoning): the text is left in the composer and the person, who is looking
/// at the pane, submits it. A spawn that did see its marker reports the
/// ordinary [`RING_DELIVERED`] instead.
pub const RING_PASTED_UNSUBMITTED: &str = "pasted into the pane, unsubmitted — no composer \
     marker was seen, so a person submits it";

/// What the ring says when the pane's process ended **after** readiness —
/// the CLI quit on its own, crashed, or a person closed the pane — followed
/// by the pane's own last words where it showed any.
pub const RING_EXITED: &str = "exited in the pane";

/// What a member's ring says once its CLI's own transcript has been found
/// and its answers are being carried to the lead (**D515**).
pub const RING_READING: &str = "reading the pane's own transcript";

/// What a member's ring says for each **poll** that carried something back to
/// the lead, with the byte count and — where a poll found more than one
/// message and joined them — how many it joined.
pub const RING_RELAYED: &str = "answer carried to the lead";

/// What a member's ring says when its CLI wrote no session this side could
/// find within [`READBACK_WAIT`]: the pane still works, and nothing said in
/// it will reach the lead.
pub const RING_NO_TRANSCRIPT: &str =
    "no transcript found for this pane; the lead will not hear its answers";

/// How often a member looks at its CLI's own transcript for new answers
/// (**D515**).
///
/// [`liveness::LIVENESS_POLL`]'s cadence, and for a related reason: a person watching
/// the pane sees an answer as it is drawn, so what this decides is how long
/// the **lead** waits — a couple of seconds behind the screen, well inside
/// the time its own model takes to read anything.
pub const READBACK_POLL: Duration = Duration::from_secs(2);

/// How long a member looks for a session its CLI has not written yet before
/// saying, once, that it found none.
///
/// A ceiling on the *complaint*, never on the looking: a CLI that writes its
/// first record late — a trust dialog answered after a minute, a login — is
/// still read from the moment it does. What this bounds is how long a ring
/// stays silent about a pane whose answers nobody will hear.
pub const READBACK_WAIT: Duration = Duration::from_secs(90);

/// The opening of a spawn refusal for a TUI that exited inside the readiness
/// window; the CLI's own last words follow it.
pub const REFUSED_DIED: &str = "exited before its composer was ready";

/// tmux's own last line on a pane kept after its process exited
/// (`remain-on-exit-format`, measured on next-3.8: `Pane is dead (status 1,
/// <time>)`). Not the CLI's words, so [`last_words`] leaves it out.
const PANE_IS_DEAD: &str = "Pane is dead";

/// The clause every pane sentence **opens** on: what v1 does not do.
///
/// One spelling rather than three, because it is the one fact a person
/// consenting to any shim pane must not miss: whether the teammate they are
/// starting will be heard from. Until 2026-08-24 this clause said the
/// opposite — `send-only: the lead hears nothing back` — because it was true
/// (**D512**); **D515** made the pane answer, and the sentence moved with the
/// behaviour rather than growing a footnote.
///
/// First, and short, because of where the sentence is read: the spawn dialog
/// is the generic permission modal, whose clamp leaves a seventh argument
/// about two rows at its widest, and a `/teammate` ring row is one line cut at
/// the dialog's width — so whatever must survive has to be inside the first
/// forty characters, and the per-CLI clause after it is the part that may be
/// cut. `ganja-tui`'s permission test renders the real sentences at 80x24
/// and asserts this clause is on screen for all three.
pub const HEARD_BACK: &str = "its answers are mailed back to you";

/// What a shim teammate in its CLI's native TUI is told before its task
/// (**D514**): the pane channel of [`ganja_core::teammate::preamble::frame`].
///
/// The paragraph says the two things a foreign agent in a pane cannot work
/// out for itself: that what it says on this screen **is** carried to its lead
/// as mail — read out of this CLI's own transcript (**D515**) — and how much
/// of it is, which is [`readback::answers_clause`]'s one spelling and
/// therefore the same sentence the headless door tells the same CLI. Until
/// 2026-08-24 it said the opposite, because the pane was send-only (**D512**).
/// It says it in the CLI's own name, because the preamble
/// is pasted into that CLI's composer as the first of the lead's messages,
/// opening on `runner::envelope`'s "A message from" line
/// like every message after it. `who` and `prompt` are bare so a test can
/// compute the exact first paste from three names and a task.
#[must_use]
pub fn preamble(
    who: ganja_core::teammate::preamble::Names<'_>,
    backend: MemberBackend,
    prompt: &str,
) -> String {
    ganja_core::teammate::preamble::frame(
        who,
        &format!(
            "You are running in your own {cli} session, in a tmux pane beside your lead's. \
             Messages from the lead arrive pasted into this composer, each opening with who sent \
             it — this one did. Your answers are read here, on this screen, by the person \
             watching your pane, and {answers} — so put the whole of your answer on screen \
             rather than promising to report back; there is no tool to send with and none is \
             needed.",
            cli = backend_name(backend),
            answers = readback::answers_clause(backend, readback::Road::Pane)
                .unwrap_or("nothing you say is carried any further"),
        ),
        prompt,
    )
}

/// What a codex pane adds after [`HEARD_BACK`], **measured**
/// (`tests/fixtures/codex-tui-probe.txt`).
///
/// The floors are the same two `-c` keys the headless door pins, and the
/// second of them is the whole of the approval clause: under
/// `approval_policy="never"` the TUI asks no approval of anybody — a tool the
/// sandbox denies is denied, not asked about. Nothing is claimed about which
/// other screens codex may show first (its directory-trust dialog, a login):
/// the recording holds no capture of either, and a TUI's own screens being in
/// its own pane is not a fact worth a consent clause.
const PANE_CODEX: &str = "codex's own TUI in a tmux pane beside you; approval_policy=never asks no \
     approval, a denied tool is denied";

/// What an agy pane adds after [`HEARD_BACK`], **measured**
/// (`tests/fixtures/agy-tui-probe.txt`).
///
/// The one flag that carries over, `--sandbox`, bounds the terminal only
/// (**Dv-7**'s finding, which the bound sentence already states), and the TUI
/// opens in **accept-edits** mode. That clause is the probe's own `outcome:`
/// words — "accept-edits mode" and "file edits auto-approved" — because it is
/// the one pane-mode fact that widens what a person might assume: a TUI
/// looks like a thing that asks before it writes, and this one does not.
/// Nothing further is measured, so nothing further is claimed.
const PANE_AGY: &str = "agy's own TUI in a tmux pane beside you, opening in accept-edits mode: \
     file edits auto-approved";

/// What a grok pane adds after [`HEARD_BACK`], **measured**
/// (`tests/fixtures/grok-tui-probe.txt`, the **D560** recording on 1.0.31) —
/// and the one row that has to *contradict* its own bound sentence on
/// purpose.
///
/// [`posture_line`](ganja_core::teammate::posture_line)'s grok row ends "a
/// shell write asks, which ends the turn", which is the headless door's
/// measurement and still true there. In the TUI the same flags do something
/// else with the same ask: grok's own file tools still write in the working
/// tree unasked, but when it wants a shell command that writes, the TUI raises
/// its **own** approval prompt to the person, and only a rejection ends the
/// turn (*"Turn cancelled because a permission was denied"*). Approving does
/// not widen the floor: an approved shell write into the working tree landed,
/// and an approved one outside it was refused with `operation not permitted`
/// and wrote nothing. So this row says who answers an ask here, that the bound
/// holds against their yes, and that only their no ends the turn — the three
/// facts a person reading the bound row beside it would otherwise get wrong —
/// and closes on what the composed mode buys a pane.
///
/// It is also the one row whose shape is inverted — the ask first, the
/// "its own TUI in a tmux pane beside you" preamble the other two open on
/// pushed behind the facts, the flag's name last — because of where it is
/// read: the spawn dialog is 76 columns at its widest, its argument preview
/// is clamped, and grok's four-row bound sentence leaves this row exactly
/// one line there, about twenty characters past [`HEARD_BACK`]; the `/teammate`
/// ring cuts at the same width. Codex's and agy's per-CLI clauses are the
/// kind that may fall off that edge (ruling 15's HIGH-2); grok's ask is the
/// fact a person has to act on — a pane that is waiting for them — so it is
/// the twenty characters that survive, and `ganja-tui`'s render test asserts
/// they do at 80x24. D508's floor wrote the same row for `read-only` against
/// the 1.0.7 recording (the write tool blocked, an approved write still
/// denied); D560 re-measured every clause rather than carrying one over.
const PANE_GROK: &str = "grok asks you in the pane before a shell command that writes; workspace \
     holds against your yes and only your no ends the turn; its own TUI in a tmux pane beside \
     you — acceptEdits: its file edits run unasked";

/// The sentence a shim pane adds to its posture, per CLI (**D512**).
///
/// [`None`] for the three surfaces that disclose no posture, for
/// [`posture_line`](ganja_core::teammate::posture_line)'s reason and as an
/// exhaustive match for its reason too: a seventh backend that forgets to
/// answer is a build failure rather than a pane spawning with half its
/// sentence. Each row is [`HEARD_BACK`] followed by its CLI's own clause,
/// joined here so the shared clause has one spelling, one position, and
/// cannot be dropped by a per-CLI row.
///
/// Two readers, one table: [`ShimTui`]'s
/// [`surface_line`](ganja_core::teammate::TeammateBackend::surface_line) hands it
/// to the spawn dialog under `surface`, and [`spawn_lines`] closes the ring
/// with it.
#[must_use]
pub fn pane_line(backend: MemberBackend) -> Option<String> {
    let own = match backend {
        MemberBackend::InProcess
        | MemberBackend::Ganja
        | MemberBackend::Claude
        | MemberBackend::Cloud => return None,
        MemberBackend::Codex => PANE_CODEX,
        MemberBackend::Agy => PANE_AGY,
        MemberBackend::Grok => PANE_GROK,
    };

    Some(format!("{HEARD_BACK}; {own}"))
}

/// The ring lines a pane-mode shim spawn writes: [`shim::posture_lines`]'
/// two, then [`pane_line`].
///
/// The headless door's [`shim::spawn_lines`] ends on grok's
/// `--permission-mode` rider instead; that rider describes what the flag
/// does to the headless client and is deliberately not borrowed here (the
/// lead's ruling 5 for P28). Empty for a backend with no posture to disclose.
#[must_use]
pub fn spawn_lines(backend: MemberBackend) -> Vec<String> {
    let mut lines = shim::posture_lines(backend);
    if !lines.is_empty() {
        lines.extend(pane_line(backend));
    }

    lines
}

/// What a per-CLI module answers for its native TUI, and the whole of it.
///
/// Two questions beside [`Driver`]'s: the words after the binary on the
/// pane's launch line, and the string a readiness poll looks for. Each
/// driver ships both as inherent items pinned against its probe recording;
/// the implementations below only delegate, so nothing here is a second
/// spelling of a vendor's flag.
pub trait TuiDriver: Driver {
    /// The launch arguments after the binary: the pinned floors, and nothing
    /// else — no prompt, no session, no identity flag.
    fn tui_argv(&self) -> Vec<OsString>;

    /// The string the composer shows once a paste has somewhere to land.
    fn ready_marker(&self) -> &'static str;
}

impl TuiDriver for Codex {
    fn tui_argv(&self) -> Vec<OsString> {
        Codex::tui_argv(self)
    }

    fn ready_marker(&self) -> &'static str {
        crate::codex::READY_MARKER
    }
}

impl TuiDriver for Grok {
    fn tui_argv(&self) -> Vec<OsString> {
        Grok::tui_argv(self)
    }

    fn ready_marker(&self) -> &'static str {
        crate::grok::READY_MARKER
    }
}

impl TuiDriver for Agy {
    fn tui_argv(&self) -> Vec<OsString> {
        Agy::tui_argv(self)
    }

    fn ready_marker(&self) -> &'static str {
        crate::agy::READY_MARKER
    }
}

/// The names a shim TUI pane's environment is composed from: the `ganja`
/// pane's own closed list (**D502**), then the driver's additions.
///
/// A tmux pane inherits the **server's** environment and `-e` only adds to
/// it, so what travels here is what the headless child would have been
/// *handed*: the config-home and XDG names every pane needs, and the CLI's
/// own home pointer — `CODEX_HOME` and `GROK_HOME` — which the headless runner
/// carries through `additions()` and a pane would otherwise read off whatever
/// shell started tmux. That second one is the reason this filter matters most
/// on this surface: a person who exports a `GROK_HOME` to escape the symlink
/// refusal is usually exporting it into the very shell tmux was started from.
/// Run through [`shim::admits`] as the headless enumeration is, so a posture
/// door in an additions list travels on neither surface.
///
/// Pure over the additions, so the composition is a thing a test can hold.
#[must_use]
pub fn environment_names<'a>(additions: &'a [&'a str]) -> Vec<&'a str> {
    pane::CARRIED_ENV
        .into_iter()
        .chain(additions.iter().copied().filter(|name| shim::admits(name)))
        .collect()
}

/// What an interactive bash prints on its way out — its `exit` builtin's
/// own farewell, and nothing any program said.
///
/// macOS's `/bin/sh` is bash, so a pane whose launch line's [`LAUNCH_TAIL`]
/// ran shows this line **under** the shell's report of the failed exec —
/// the line a refusal wants. zsh, dash and fish leave without a word.
const BASH_FAREWELL: &str = "exit";

/// How many of a pane's trailing lines a refusal quotes (bead `ocz2`).
///
/// Four rather than one, and a measurement is the reason: grok 1.0.18 on this
/// machine refuses its sandbox profile in two lines, and the second — the one
/// a last-line rule quoted — is *"error: could not apply the 'read-only'
/// sandbox profile; **see the warning above for the cause**"*. Quoting the
/// pointer and dropping the thing pointed at left the person to reproduce the
/// spawn by hand to learn why it refused, which is the whole cost this
/// constant exists to stop paying.
///
/// Four rather than the whole screen because a refusal is a sentence somebody
/// reads and a `/teammate` ring row that gets clipped to a width, not a log:
/// four leaves room for a cause that itself runs to two or three lines beside
/// the error, and stops well before a CLI's startup banner.
///
/// A **line** bound, because a byte bound alone cuts inside a sentence and half
/// a vendor's sentence is the failure being fixed wearing a smaller hat. It is
/// not by itself a bound on size: [`crate::tmux::Server::capture`] passes `-J`,
/// which joins wrapped rows, so a line here is a *logical* line of any length —
/// the grok `warning:` line this was measured against is already wider than any
/// pane. [`LAST_WORDS_BYTES`] is the bound that fact requires.
const LAST_WORDS_LINES: usize = 4;

/// How many bytes of the block survive, applied after [`LAST_WORDS_LINES`].
///
/// Four `-J`-joined lines are four logical lines, so a CLI that printed a stack
/// trace or a JSON blob on its way out can hand this function kilobytes — and
/// from here the block flows into the lead's model prose, into an inbox
/// message, and into the status bar's notice, the one segment documented as
/// having no length limit. A kilobyte is several screens of a vendor's
/// refusal and a fraction of any of those accidents.
///
/// Cut **from the end**, keeping the newest bytes, for the same reason the line
/// bound keeps the last lines: what a program says last is what it refused
/// with. Not `ganja_tool::truncate::clamp_bytes`, which is the right posture
/// for one-shot tool output and the wrong one here twice over — it keeps the
/// *head* and it spills the remainder to a file, and a dying pane's screen is
/// not something a refusal path should be writing to disk.
const LAST_WORDS_BYTES: usize = 1024;

/// How many rows of scrollback the last-words read asks for above the
/// screen ([`Server::capture_with_history`]'s `-S -<rows>`).
///
/// Only the rows a dead pane can have scrolled off are wanted: tmux's own
/// dead notice scrolls exactly one row per death (measured 2026-09-07 on
/// next-3.8), and [`LAST_WORDS_LINES`] is the most the block will keep of
/// whatever is read. Sixty-four is generous by an order of magnitude, and
/// bounded because the alternative — the whole history — is bounded only by
/// `history-limit`, the person's setting: a read of tens of thousands of
/// rows into one string on the retirement path of an inline TUI that ran
/// for hours, for a four-line answer.
pub(crate) const LAST_WORDS_HISTORY: usize = 64;

/// What a block that lost its head opens with, so the cut is admitted rather
/// than silent — the posture `ganja-tool`'s own listing neutralizer takes at
/// the other end of its text.
const CUT: &str = "…";

/// The last thing a pane showed that was the program's own — the block a
/// refusal quotes.
///
/// The last `LAST_WORDS_LINES` non-empty lines of a capture, joined with
/// `\n` in the order the pane showed them and clamped to `LAST_WORDS_BYTES`,
/// leaving out what is not the program talking: tmux's own `remain-on-exit`
/// notice under it, and a bare `exit` (`BASH_FAREWELL`). [`None`] when the
/// pane showed nothing at all. Since **D554** the launch line's own echo is
/// not among them either — the line's head wiped it before the `exec` that
/// failed — so a refusal quotes the shell's report of the failure and
/// nothing of the line that caused it; the line itself is on the launch log
/// line at `debug`, which is where a person diagnosing the refusal reads it.
///
/// A block rather than a line because a vendor's refusal routinely spans two
/// — the cause and the sentence that points back at it — and the one this was
/// measured against says so in words (`LAST_WORDS_LINES`). The name and the
/// [`Option`] shape are unchanged: every caller, and
/// [`Exited::last_words`](ganja_core::teammate::Exited), still take what a
/// pane last said and say it.
///
/// The block leaves here through `without_controls`, the rule [`paste_body`]
/// applies to text going the *other* way, because this is the same boundary
/// read backwards: a pane's tty **echoes** what was pasted into it, so a
/// peer's own bracketed-paste terminator comes back off the screen as a real
/// `ESC` — and from here the block is quoted into a spawn refusal, into the
/// lead's inbox mail and into
/// [`Exited::notice`](ganja_core::teammate::Exited::notice), none of which
/// filter what they are handed. The `/teammate` ring is already safe on its
/// own side and is left alone. Stripping runs **before** the empty and
/// bounding rules, so a row that was nothing but control bytes is dropped as
/// the non-words it is rather than spending one of the block's lines.
#[must_use]
pub fn last_words(captured: &str) -> Option<String> {
    let mut trailing: Vec<String> = captured
        .lines()
        .map(without_controls)
        .map(|line| line.trim_end().to_owned())
        .filter(|line| !line.trim().is_empty())
        .rev()
        .filter(|line| !line.starts_with(PANE_IS_DEAD) && line.trim() != BASH_FAREWELL)
        .take(LAST_WORDS_LINES)
        .collect();
    if trailing.is_empty() {
        return None;
    }
    trailing.reverse();

    Some(last_bytes(trailing.join("\n"), LAST_WORDS_BYTES))
}

/// `block` reduced to its last `most` bytes, opened with [`CUT`] when anything
/// was dropped; a block already within the bound is handed back untouched.
///
/// The cut is walked **forward** to a character boundary, which is what keeps
/// the result inside the bound rather than one code point over it — and keeps
/// the slice from panicking mid-code-point, which is the whole hazard of
/// bounding text in bytes. `str::len()` is a boundary, so the walk always ends.
fn last_bytes(block: String, most: usize) -> String {
    debug_assert!(most > CUT.len(), "the bound has to leave room for the mark that it was cut");
    if block.len() <= most {
        return block;
    }
    let mut start = block.len() - (most - CUT.len());
    while !block.is_char_boundary(start) {
        start += 1;
    }

    format!("{CUT}{}", &block[start..])
}

/// `text` with every control character but `\n` and `\t` removed.
///
/// One function for the module's two boundaries with a foreign pane —
/// [`paste_body`] on the way in, [`last_words`] on the way out — because they
/// are one rule and a second spelling of it is a place for the two to drift.
/// The rule and its bargain are stated in full on [`paste_body`]: the `ESC`
/// that arms a `[201~` is a control character and goes, leaving `[201~` as
/// inert text; `\n` and `\t` stay because they are content a program or a
/// person put there.
///
/// This crate cannot reach the tree's other two spellings and should not:
/// `ganja-tui`'s `printable` belongs to a frontend a backend crate may not
/// depend on, and `ganja-tool`'s `neutralize` is shaped for a **one-line**
/// listing row — it drops `\n` with the rest of `Cc` and caps the length,
/// which is right there and would flatten a block here.
fn without_controls(text: &str) -> String {
    text.chars().filter(|point| !point.is_control() || matches!(point, '\n' | '\t')).collect()
}

/// The bytes actually pasted for one peer message: the `runner::envelope`,
/// with every control character but `\n` and `\t` stripped.
///
/// The body rides **inside** a bracketed-paste sequence (`ESC[200~ … ESC[201~`,
/// [`crate::tmux::Server::paste`]), and tmux does not filter the
/// buffer it pastes — so a literal `ESC[201~` in a peer's message closes the
/// paste early and lands everything after it (a `\r`, a slash command, control
/// bytes) as raw keystrokes in the foreign composer (measured live, tmux
/// next-3.8). Stripping the control characters disarms every such escape at the
/// one boundary where peer text is the untrusted thing: the `ESC` that arms
/// `[201~` is a control character and goes, leaving `[201~` as inert text a
/// composer shows rather than obeys. `\n` stays because a multi-line prompt is
/// the whole point of bracketed paste, and `\t` because it is indentation a
/// person typed, not a control sequence.
///
/// This is the invariant `ganja-tui`'s notifier already states for text
/// carried inside an OSC/BEL escape (`notify::body`), narrowed here to keep the
/// two whitespace characters a composer reads as content.
///
/// The filtering itself is `without_controls`, shared with [`last_words`] so
/// that the two directions of this one boundary cannot drift apart.
#[must_use]
pub fn paste_body(from: &str, text: &str) -> String {
    without_controls(&runner::envelope(from, text))
}

/// Whether the readiness window ended with a composer, without one, or with
/// a dead pane.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ready {
    /// The marker showed.
    Seen,
    /// [`READY_WAIT`] passed without it; the pane is still running.
    TimedOut,
    /// The pane's process ended inside the window, with these last words.
    Died(Option<String>),
    /// The pane id now wears a different birth: not ours any more, and not
    /// ours to touch.
    Lost,
}

/// What the readiness poll holds a capture against, fixed before the launch
/// line is typed — the two facts [`composer_shown`] asks its caller for.
struct Watch {
    /// `exec <binary>` as the shell echoes it: the launch line's own row, the
    /// first of [`composer_shown`]'s two doors.
    needle: String,
    /// What the pane's foreground was called while the shell was the only
    /// thing in it — the name that has to change before a marker on a screen
    /// the launch row is gone from may count.
    shell: String,
}

/// What a spawn's readiness poll concluded, carried on the handle so the
/// runner can put it on the ring the registry makes after the spawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readiness {
    /// The composer marker showed inside [`READY_WAIT`].
    Seen,
    /// It did not; deliveries go ahead regardless.
    TimedOut,
}

/// What a pane-mode shim member holds: the pane's identity, the server it is
/// on, and the token that ends its runner.
///
/// The [`Server`] is held rather than re-read off `$TMUX` at kill time, for
/// two reasons that come to the same thing: a test spawns against a private
/// server it names, and a production kill must go to the server the pane was
/// split on rather than to whatever the environment says now.
pub struct TuiPane {
    cli: ShimCli,
    backend: MemberBackend,
    pane: Pane,
    server: Server,
    readiness: Readiness,
    cancel: CancellationToken,
    /// Prevent concurrent cleanup and retain confirmed outcomes. Unconfirmed
    /// attempts clear the flag so a later kill can retry the same identity.
    ended: AtomicBool,
    /// The confirmed terminal outcome, if any.
    fate: std::sync::OnceLock<PaneFate>,
}

impl std::fmt::Debug for TuiPane {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TuiPane")
            .field("cli", &self.cli)
            .field("pane_id", &self.pane.id)
            .field("birth", &self.pane.birth)
            .field("readiness", &self.readiness)
            .finish_non_exhaustive()
    }
}

impl TuiPane {
    /// A handle over a pane that is already running `cli`'s TUI on `server`.
    ///
    /// The one constructor, for the backend's `spawn` and for a test that
    /// wants to ask `end` about a pane it made itself.
    #[must_use]
    pub fn new(
        cli: ShimCli,
        backend: MemberBackend,
        pane: Pane,
        server: Server,
        readiness: Readiness,
    ) -> Self {
        Self {
            cli,
            backend,
            pane,
            server,
            readiness,
            cancel: CancellationToken::new(),
            ended: AtomicBool::new(false),
            fate: std::sync::OnceLock::new(),
        }
    }

    /// Which CLI sits in the pane.
    #[must_use]
    pub fn cli(&self) -> ShimCli {
        self.cli
    }

    /// The recorded `(pane_id, birth)` pair.
    #[must_use]
    pub fn pane(&self) -> &Pane {
        &self.pane
    }

    /// The server the pane is on.
    #[must_use]
    pub fn server(&self) -> &Server {
        &self.server
    }

    /// What the spawn's readiness poll concluded.
    #[must_use]
    pub fn readiness(&self) -> Readiness {
        self.readiness
    }

    /// The token that ends this member's runner.
    #[must_use]
    pub fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Ends the pane and the process in it, identity-checked, in the order
    /// the module doc gives: TERM the group while the pane pins the pid, wait,
    /// KILL, then close the dead pane — and says what it left.
    ///
    /// At most five bounded operations: the initial listing, two signal-grace
    /// phases, closing a dead pane, and the fallback identity-checked kill.
    /// Each uses the five-second teammate grace interval, for a ceiling of
    /// twenty-five seconds. A timeout is [`PaneFate::Left`], never confirmation.
    /// Confirmed outcomes are retained; an unconfirmed outcome may be retried.
    pub async fn end(&self) -> PaneFate {
        self.end_for(&self.pane.id).await
    }

    async fn end_for(&self, teammate: &str) -> PaneFate {
        self.cancel.cancel();
        if self.ended.swap(true, Ordering::AcqRel) {
            return self.fate.get().copied().unwrap_or(PaneFate::Left);
        }
        let fate = self.end_once(teammate).await;
        if fate == PaneFate::Left {
            self.ended.store(false, Ordering::Release);
        } else {
            let _ = self.fate.set(fate);
        }
        fate
    }

    /// The body of [`TuiPane::end`], run by one caller at a time.
    async fn end_once(&self, teammate: &str) -> PaneFate {
        let cli = backend_name(self.backend);
        let pane = &self.pane;

        let Some(listed) =
            crate::teardown::wait(teammate, "list TUI pane", self.server.panes()).await
        else {
            return PaneFate::Left;
        };
        let live = match listed {
            Ok(live) => live,
            Err(error) => {
                // Nothing can be identity-checked against a listing that will
                // not come; the pane outlives this process and is a person's
                // to close. Named rather than guessed at.
                tracing::warn!(cli, pane = pane.id, %error, "a TUI pane could not be listed, so it was left");
                return PaneFate::Left;
            }
        };
        match live.iter().find(|listed| listed.id == pane.id) {
            // Not running: dead and kept, or already closed. The corpse, if
            // there is one, is closed through the dead-only door.
            None => return self.close_corpse(teammate).await,
            Some(listed) if !pane.is(listed) => {
                tracing::warn!(
                    cli,
                    pane = pane.id,
                    birth = pane.birth,
                    "a TUI pane's id now names somebody else's pane; left alone"
                );
                return PaneFate::Recycled;
            }
            Some(_) => {}
        }

        // The pair matched, so the birth pid is the pane's process right now,
        // and — tmux having `setsid` it — its own group's leader.
        let Ok(group) = pane.birth.parse::<i32>() else {
            // A birth the listing accepted is digits; this arm is the type
            // system's. The identity-checked kill is the honest fallback.
            return self.kill_pane(teammate).await;
        };
        shim::signal_group(group, libc::SIGTERM);
        let gone = self.gone_within(teammate, "wait after SIGTERM", SETTLE).await.unwrap_or(false);
        if !gone {
            tracing::warn!(
                cli,
                pane = pane.id,
                group,
                "a TUI teammate did not end on SIGTERM, so its process group was killed"
            );
            shim::signal_group(group, libc::SIGKILL);
            let gone =
                self.gone_within(teammate, "wait after SIGKILL", SETTLE).await.unwrap_or(false);
            if !gone {
                // A group KILL cannot take is not a thing a user process sees
                // outside a wedged kernel; what is left is to end the pane
                // itself, identity-checked.
                return self.kill_pane(teammate).await;
            }
        }
        tracing::info!(cli, pane = pane.id, "a TUI teammate's process group was ended");

        self.close_corpse(teammate).await
    }

    /// Whether the pane stops listing live inside `limit`.
    async fn gone_within(&self, teammate: &str, step: &str, limit: Duration) -> Option<bool> {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            let listed =
                crate::teardown::until(teammate, step, deadline, self.server.panes()).await?;
            match listed {
                Ok(live) if !live.iter().any(|listed| listed.id == self.pane.id) => {
                    return Some(true);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(pane = self.pane.id, %error, "a liveness listing failed while waiting");
                }
            }
            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + GONE_POLL)).await;
        }
        Some(false)
    }

    /// Closes the pane if its process has ended, through the dead-only door,
    /// and says what it left.
    async fn close_corpse(&self, teammate: &str) -> PaneFate {
        let cli = backend_name(self.backend);
        let Some(result) = crate::teardown::wait(
            teammate,
            "close dead TUI pane",
            self.server.close_dead(&self.pane.id),
        )
        .await
        else {
            return PaneFate::Left;
        };
        match result {
            Ok(Closed::Yes) => {
                tracing::info!(cli, pane = self.pane.id, "a TUI teammate's pane was closed");
                PaneFate::Closed
            }
            Ok(Closed::AlreadyGone) => {
                tracing::debug!(cli, pane = self.pane.id, "a TUI teammate's pane was already gone");
                PaneFate::Closed
            }
            Ok(Closed::Alive) => {
                // Live again — respawned by a person into the same id, or the
                // process outlived a KILL. The identity check decides.
                self.kill_pane(teammate).await
            }
            Ok(Closed::Refused) => {
                // Dead, the kill sent, and still there: a corpse tmux would
                // not take away, and not a member — left for a person to
                // close, and said out loud.
                tracing::warn!(
                    cli,
                    pane = self.pane.id,
                    "a TUI teammate's dead pane would not close; it is dead, and a person closes it"
                );
                PaneFate::Left
            }
            Err(error) => {
                tracing::warn!(cli, pane = self.pane.id, %error, "a TUI teammate's dead pane could not be closed");
                PaneFate::Left
            }
        }
    }

    /// The identity-checked `kill-pane`, for the paths where the group could
    /// not be signalled or the pane came back live; says what it left.
    async fn kill_pane(&self, teammate: &str) -> PaneFate {
        let cli = backend_name(self.backend);
        let Some(result) =
            crate::teardown::wait(teammate, "kill TUI pane", self.server.kill(&self.pane)).await
        else {
            return PaneFate::Left;
        };
        match result {
            Ok(Killed::Yes) => {
                tracing::info!(cli, pane = self.pane.id, "a TUI teammate's pane was ended");
                PaneFate::Closed
            }
            Ok(Killed::AlreadyGone) => {
                tracing::debug!(cli, pane = self.pane.id, "a TUI teammate's pane was already gone");
                PaneFate::Closed
            }
            Ok(Killed::Recycled) => {
                tracing::warn!(
                    cli,
                    pane = self.pane.id,
                    birth = self.pane.birth,
                    "a TUI teammate's pane id now names somebody else's pane; left alone"
                );
                PaneFate::Recycled
            }
            Err(error) => {
                tracing::warn!(cli, pane = self.pane.id, %error, "a TUI teammate's pane could not be ended");
                PaneFate::Left
            }
        }
    }
}

/// One [`TuiDriver`] as a [`TeammateBackend`] that opens its CLI's native
/// TUI in a pane.
///
/// One value for all three CLIs, as [`shim::ShimBackend`] is for the headless
/// shape: what differs between codex, agy and grok is inside the driver, and
/// three copies of "split, keep, launch, wait, hand over" would be three
/// chances for one of them to set `remain-on-exit` after the launch line.
pub struct ShimTui {
    driver: Arc<dyn TuiDriver>,
    /// The server to split on. [`None`] is `$TMUX` at the moment of spawn —
    /// the production answer, and **D501**'s rule that the variable is a
    /// capability read when asked; a value is how a test points the backend
    /// at a private server without touching the process environment.
    server: Option<Server>,
    /// Where the binary is looked for. [`None`] is this process's `PATH`; a
    /// value is how a test points a spawn at a stub TUI.
    path: Option<OsString>,
    /// The idle shell a fresh pane holds until its launch line arrives
    /// (**D520**) and the column's share of the width, both resolved once by
    /// the frontend that assembled this backend (**D538**) — as
    /// [`crate::pane`]'s own value types, so no backend names a
    /// config type.
    shell: pane::PaneShell,
    share: pane::PaneShare,
}

impl std::fmt::Debug for ShimTui {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ShimTui").field("driver", &self.driver).finish_non_exhaustive()
    }
}

impl ShimTui {
    /// The pane-mode backend for `driver`, splitting the server `$TMUX` names
    /// and resolving the binary on this process's own `PATH`, into the shell
    /// and at the width this session resolved.
    #[must_use]
    pub fn new(driver: Arc<dyn TuiDriver>, shell: pane::PaneShell, share: pane::PaneShare) -> Self {
        Self { driver, server: None, path: None, shell, share }
    }

    /// The same backend against an explicit server.
    #[must_use]
    pub fn on(mut self, server: Server) -> Self {
        self.server = Some(server);

        self
    }

    /// The same backend against an explicit search path.
    #[must_use]
    pub fn searching(mut self, path: OsString) -> Self {
        self.path = Some(path);

        self
    }

    /// A tmux failure as the trait's refusal: this session cannot have the
    /// surface, and here is why. For [`TmuxError::NotHosted`] the reason is
    /// exactly [`tmux::REFUSED_NO_TMUX`], the **D501** sentence.
    fn refused(&self, error: &TmuxError) -> Unsupported {
        Unsupported { backend: self.driver.backend(), reason: error.to_string() }
    }

    /// The server a spawn splits on.
    fn server(&self) -> Result<Server, Unsupported> {
        match &self.server {
            Some(server) => Ok(server.clone()),
            None => Server::current().map_err(|error| self.refused(&error)),
        }
    }

    /// Polls the pane for the composer marker, or for its death, until one
    /// shows or [`READY_WAIT`] passes.
    ///
    /// A marker counts on [`composer_shown`]'s terms, never on the bare
    /// capture: under the launch line's row, or — once the shell's name has
    /// changed — anywhere on a screen that row is gone from. The pane's
    /// shell is somebody's own, and its prompt may draw the very marker.
    ///
    /// Liveness is asked twice against the marker, because a dead pane's
    /// capture still succeeds under `remain-on-exit` and a marker on a corpse
    /// is not a composer. It is asked *before* the marker on every pass — a
    /// pane already dead is [`Ready::Died`] before the capture is even read —
    /// and *again* the instant the marker is found, to catch a pane that
    /// printed its marker and then died between the two calls: only a pane the
    /// second listing still shows live answers [`Ready::Seen`].
    async fn wait_ready(&self, server: &Server, pane: &Pane, watch: &Watch) -> Ready {
        let marker = self.driver.ready_marker();
        let deadline = tokio::time::Instant::now() + READY_WAIT;
        loop {
            match server.panes().await {
                Ok(live) => match live.iter().find(|listed| listed.id == pane.id) {
                    None => {
                        // Dead and kept, or gone: the words first, while they
                        // are still there to read.
                        // With the history: tmux's own dead-pane notice
                        // scrolls the top row off the screen, and since D554
                        // that row is the CLI's first line rather than the
                        // launch line's echo (`capture_with_history`).
                        let words =
                            match server.capture_with_history(&pane.id, LAST_WORDS_HISTORY).await {
                                Ok(shown) => last_words(&shown),
                                Err(_) => None,
                            };
                        return Ready::Died(words);
                    }
                    Some(listed) if !pane.is(listed) => return Ready::Lost,
                    Some(_) => {}
                },
                Err(error) => {
                    // A listing that failed says nothing about the pane; the
                    // next pass asks again.
                    tracing::debug!(pane = pane.id, %error, "a liveness listing failed during readiness");
                }
            }
            // Whether the shell has handed the pane over yet: the name it
            // gave before the launch line, against the name now. Read before
            // the capture, so a screen the launch row is gone from is judged
            // with the fact that says why (`composer_shown`). A read that
            // fails says nothing, and nothing is the answer that never passes
            // for ready.
            let launched = match server.current_command(&pane.id).await {
                Ok(name) => name != watch.shell,
                Err(error) => {
                    tracing::debug!(pane = pane.id, %error, "a foreground read failed during readiness");
                    false
                }
            };
            match server.capture(&pane.id).await {
                Ok(shown) if composer_shown(&shown, &watch.needle, marker, launched) => {
                    // A composer that has just drawn is not yet one that
                    // submits: codex drops an Enter that lands inside its
                    // first moments (`READY_SETTLE` owns the measurement), so
                    // the sighting is held for that long before anything is
                    // pasted into it.
                    tokio::time::sleep(READY_SETTLE).await;
                    // A marker on a corpse is not a ready composer (D512): a
                    // pane that printed its marker and then died still captures
                    // under `remain-on-exit`, so a `Seen` returned on the
                    // capture alone would hand back a live member over a dead
                    // process (a banner drawn before the composer, or a
                    // composer that dies right after drawing, is exactly this
                    // risk).
                    // One more liveness listing settles it — still live is
                    // `Seen`, gone is `Died` with the last words read now,
                    // while they are on the kept pane — and, run after the
                    // settle, it also catches a pane that died during it.
                    match server.panes().await {
                        Ok(live) if live.iter().any(|listed| listed.id == pane.id) => {
                            return Ready::Seen;
                        }
                        Ok(_) => {
                            let words = match server
                                .capture_with_history(&pane.id, LAST_WORDS_HISTORY)
                                .await
                            {
                                Ok(fresh) => last_words(&fresh),
                                Err(_) => last_words(&shown),
                            };
                            return Ready::Died(words);
                        }
                        Err(error) => {
                            // The marker showed but liveness could not be
                            // confirmed; the next pass asks again rather than
                            // trust a marker it cannot vouch is live.
                            tracing::debug!(pane = pane.id, %error, "a liveness listing failed after a readiness marker");
                        }
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::debug!(pane = pane.id, %error, "a capture failed during readiness");
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ready::TimedOut;
            }
            tokio::time::sleep(READY_POLL).await;
        }
    }

    /// Ends a pane this spawn made and cannot use: identity-checked, and the
    /// dead-only door afterwards in case the process already went.
    async fn unmake(&self, server: &Server, pane: &Pane) {
        match server.kill(pane).await {
            Ok(Killed::Yes | Killed::Recycled) => {}
            Ok(Killed::AlreadyGone) | Err(_) => {
                if let Err(error) = server.close_dead(&pane.id).await {
                    tracing::warn!(pane = pane.id, %error, "a refused spawn's pane could not be closed");
                }
            }
        }
    }
}

#[async_trait]
impl TeammateBackend for ShimTui {
    fn backend(&self) -> MemberBackend {
        self.driver.backend()
    }

    /// The pane channel, in this CLI's name: read on screen, and mailed back.
    fn preamble(&self, spec: &SpawnSpec) -> String {
        preamble(
            ganja_core::teammate::preamble::Names::of(spec),
            self.driver.backend(),
            &spec.prompt,
        )
    }

    async fn spawn(
        &self,
        spec: &SpawnSpec,
        lent: ganja_core::teammate::Lent,
    ) -> Result<Arc<dyn Spawned>, Unsupported> {
        let backend = self.driver.backend();
        let cli = backend_name(backend);
        // D501's capability check, at the moment of asking rather than at
        // install: whether there is a server to put a pane in. First, because
        // it is the refusal a session outside tmux earns whatever else is
        // true of it.
        let server = self.server()?;
        // The refusal every shim shares — a binary that is not there — and
        // the binary resolved *now*, before any pane exists that would then
        // have to be unmade. The `Launch`'s environment is the headless
        // child's and goes unused: a pane's is composed below.
        let launch = shim::prepare(&*self.driver, spec, self.path.as_deref())?;
        // The launch line under the same rule: its one refusal — a word no
        // shell quoting can carry — makes no pane either.
        let line = launch_line(launch.binary.as_os_str(), &*self.driver)
            .map_err(|error| self.refused(&error))?;
        // The row the readiness poll draws its line under: the launch line's
        // opening, as the shell will echo it.
        let needle =
            launch_needle(launch.binary.as_os_str()).map_err(|error| self.refused(&error))?;

        let environment = tmux::environment(environment_names(self.driver.additions()));
        let pane = pane::split_idle_shell(
            &server,
            spec,
            &environment,
            &self.shell,
            self.share,
            backend,
            "shim teammate",
        )
        .await?;

        // Kept on exit **before** the launch line: a CLI that refuses to
        // start says why and exits, and a pane that closed with it would take
        // the sentence with it.
        if let Err(error) = server.remain_on_exit(&pane.id, true).await {
            self.unmake(&server, &pane).await;
            return Err(self.refused(&error));
        }
        // The shell's own name, read while the shell is still the only thing
        // in the pane: the readiness poll's second witness is that this name
        // has changed (`composer_shown`), and it can only be read before the
        // line is typed.
        let shell = match server.current_command(&pane.id).await {
            Ok(shell) => shell,
            Err(error) => {
                self.unmake(&server, &pane).await;
                return Err(self.refused(&error));
            }
        };
        let watch = Watch { needle, shell };
        if let Err(error) = server.type_line(&pane.id, &line).await {
            self.unmake(&server, &pane).await;
            return Err(self.refused(&error));
        }
        tracing::info!(
            teammate = spec.name.as_str(),
            pane = pane.id,
            shell = watch.shell.as_str(),
            cli,
            "a TUI pane was launched"
        );
        tmux::trace_launch_line(spec.name.as_str(), &pane.id, &line);

        let readiness = match self.wait_ready(&server, &pane, &watch).await {
            Ready::Seen => Readiness::Seen,
            Ready::TimedOut => {
                tracing::warn!(
                    teammate = spec.name.as_str(),
                    pane = pane.id,
                    cli,
                    "the composer marker was not seen within {READY_WAIT:?}; proceeding"
                );
                Readiness::TimedOut
            }
            Ready::Died(words) => {
                // The words were read first; now the corpse goes, so a
                // refusal does not halve the teammates' column (ruling 8(c)).
                if let Err(error) = server.close_dead(&pane.id).await {
                    tracing::warn!(pane = pane.id, %error, "a dead TUI pane could not be closed");
                }
                // Flattened for the reason `Exited::notice` is, and this is
                // the road that matters most: grok dies *before* readiness, so
                // its refusal is this string rather than that one — and it
                // reaches the same one-line surfaces, the `/teammate` dialog's
                // notice line and the status bar, through `tell_team`. Left
                // whole it would be cut at the first newline, taking with it
                // the `error:` sentence the block exists to carry.
                let said = match words {
                    Some(words) => format!("its pane said: {}", last_words_inline(&words)),
                    None => "its pane showed nothing".to_owned(),
                };
                return Err(Unsupported {
                    backend,
                    reason: format!("{cli} {REFUSED_DIED}; {said}"),
                });
            }
            Ready::Lost => {
                return Err(Unsupported {
                    backend,
                    reason: format!(
                        "{cli}'s pane {} was reissued to somebody else before its composer was ready",
                        pane.id
                    ),
                });
            }
        };

        Ok(Arc::new(TuiMember::new(
            Arc::new(TuiPane::new(self.driver.cli(), backend, pane, server, readiness)),
            spec.clone(),
            lent,
        )))
    }

    fn delivery(&self) -> Delivery {
        // A paste into a foreign composer is handed over and that is all
        // there is to see: the CLI reads it at its own pace, and nothing here
        // can watch it do so — so the lead retires its queue entry at write
        // time (**D503**).
        Delivery::FireAndForget
    }

    fn surface_line(&self) -> Option<String> {
        pane_line(self.driver.backend())
    }
}

/// One shim member in its CLI's own native TUI, in a pane (**D512**).
///
/// The same one-task shape [`crate::shim::ShimMember`] has, for the
/// same reasons — a ring the loop writes itself, `alive` the loop clears — and
/// **no deadline**: the loop is handed nothing to bound a turn with, because a
/// native TUI in a pane is a thing a person can look at (the module doc owns
/// why). The posture lines go on before the loop starts, this door's own set,
/// which ends on the pane sentence the spawn dialog carried under `surface`
/// rather than on the headless grok rider; the loop adds the spawn's own
/// readiness finding before its first delivery.
pub struct TuiMember {
    pane: Arc<TuiPane>,
    spec: SpawnSpec,
    lent: ganja_core::teammate::Lent,
    recent: Arc<Mutex<VecDeque<String>>>,
    alive: Arc<AtomicBool>,
}

impl std::fmt::Debug for TuiMember {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.pane.fmt(formatter)
    }
}

impl TuiMember {
    /// The member over a pane that is already running its CLI's TUI.
    #[must_use]
    pub fn new(pane: Arc<TuiPane>, spec: SpawnSpec, lent: ganja_core::teammate::Lent) -> Self {
        Self {
            pane,
            spec,
            lent,
            recent: Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_CALLS))),
            alive: Arc::new(AtomicBool::new(true)),
        }
    }
}

#[async_trait]
impl Spawned for TuiMember {
    fn surface(&self) -> Surface {
        // The same `backendType` the headless shape writes, and the **real**
        // pane id where that one writes the sentinel: the pane is there, and a
        // reader acting on panes acts on something real (**D512**).
        Surface::Shim { cli: self.pane.cli(), pane: Some(self.pane.pane().id.clone()) }
    }

    fn start(self: Arc<Self>) -> Vec<JoinHandle<()>> {
        for line in spawn_lines(self.spec.backend) {
            push_recent(&self.recent, line);
        }
        let loop_ = TuiRunner::new(
            Arc::clone(&self.pane),
            self.spec.clone(),
            Lent {
                lead_inbox: self.lent.lead_inbox.clone(),
                recent: Arc::clone(&self.recent),
                alive: Arc::clone(&self.alive),
                exited: self.lent.exits.clone(),
                cancel: self.lent.cancel.child_token(),
            },
        );

        vec![tokio::spawn(loop_.run())]
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn recent(&self) -> Vec<String> {
        self.recent.lock().expect("the call ring is never poisoned").iter().cloned().collect()
    }

    /// Five bounded operations at most, with a twenty-five-second ceiling;
    /// see [`TuiPane::end`]. Local cancellation always precedes tmux cleanup.
    async fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        self.pane.end_for(self.spec.name.as_str()).await;
    }
}

/// What the registry lends one TUI member's loop.
///
/// [`shim::Lent`]'s shape, minus the orphan records a pane member never
/// writes, for that type's reason: every field is the registry's, and a loop
/// built from them one by one is a loop somebody could build with one
/// missing.
pub struct Lent {
    /// Where this member answers a shutdown.
    pub lead_inbox: PathBuf,
    /// **D503**'s ring, which this loop writes itself: there is no engine
    /// event stream to fold from.
    pub recent: Arc<Mutex<VecDeque<String>>>,
    /// Cleared when the loop ends, so a member that answered a shutdown stops
    /// being listed without the registry having to be told.
    pub alive: Arc<AtomicBool>,
    /// Where a loop that saw its pane stop running puts the fact, for the
    /// lead's next pass to retire the member on ([`Exited`]).
    pub exited: tokio::sync::mpsc::UnboundedSender<Exited>,
    /// The registry's own cancellation, beside the handle's own.
    pub cancel: CancellationToken,
}

/// What one pass of [`TuiRunner`] did.
///
/// Returned rather than only logged so a test can drive a single pass and
/// assert the frame table, which is the part of this loop that is the
/// contract.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tick {
    /// The request id of a shutdown this pass answered, if it answered one.
    pub shutdown: Option<String>,
    /// How many messages were pasted and submitted.
    pub delivered: usize,
    /// How many deliveries failed and were noted rather than retried.
    pub failed: usize,
    /// The frames this pass dropped as information, by kind — `None` where
    /// the kind was one this build has never heard of and the sender gave no
    /// name for it.
    pub dropped: Vec<Option<String>>,
}

/// One TUI member's mailbox loop: read, classify, paste.
///
/// Mirrors [`shim::ShimRunner`]'s **shape** — the shutdown-first pass, the
/// frame table that is total by construction, the prune after — and shares
/// its one guard, because what the two deliver into is the same: a message
/// shaped like a frame this build cannot read is never composed into a
/// foreign CLI's prompt. What it does not share is everything after the
/// classification, because a paste has no answer to read: a turn here is one
/// `paste_submit`, and what the CLI does with it is for the person looking
/// at the pane.
pub struct TuiRunner {
    handle: Arc<TuiPane>,
    spec: SpawnSpec,
    lead_inbox: PathBuf,
    recent: Arc<Mutex<VecDeque<String>>>,
    alive: Arc<AtomicBool>,
    exited: tokio::sync::mpsc::UnboundedSender<Exited>,
    /// The registry's own token, beside the handle's — [`shim::ShimRunner`]
    /// says why there are two.
    registry: CancellationToken,
    poll: Duration,
    liveness: Duration,
    readback: Duration,
    /// Where this member's own answers are read from, and how far (**D515**).
    ///
    /// Behind a lock rather than owned by `run`, because the pass that reads
    /// it takes `&self` like every other pass here; uncontended in practice,
    /// since the one caller is this loop's own `select!`.
    reading: Mutex<Reading>,
}

/// What a member's read-back has got to: the session it found, how far into
/// it, and when it started looking (**D515**).
#[derive(Debug)]
struct Reading {
    /// The CLI's own transcript for this member, once the fingerprint has
    /// matched one. [`None`] means the CLI has written nothing yet — or that
    /// the file this member was reading went away, which returns it here.
    transcript: Option<PathBuf>,
    /// How far the reader has carried, in whichever of its two shapes.
    cursor: readback::Cursor,
    /// The wall-clock this member was spawned at, which every search is
    /// bounded by: a conversation older than the member cannot hold a message
    /// the member sent.
    spawned: SystemTime,
    /// When the **looking** began, for [`READBACK_WAIT`]'s one complaint.
    ///
    /// Stamped at the first look rather than at construction, so a spawn that
    /// spent the whole readiness ceiling waiting for a composer still gets
    /// the full window before anybody is told there is nothing to read.
    since: Option<tokio::time::Instant>,
    /// Whether that complaint has been made, so it is made once.
    complained: bool,
}

impl std::fmt::Debug for TuiRunner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TuiRunner")
            .field("cli", &self.handle.cli())
            .field("member", &self.spec.name)
            .field("pane", &self.handle.pane().id)
            .finish_non_exhaustive()
    }
}

impl TuiRunner {
    /// Builds the loop for one TUI member.
    #[must_use]
    pub fn new(handle: Arc<TuiPane>, spec: SpawnSpec, lent: Lent) -> Self {
        Self {
            handle,
            spec,
            lead_inbox: lent.lead_inbox,
            recent: lent.recent,
            alive: lent.alive,
            exited: lent.exited,
            registry: lent.cancel,
            poll: shim::POLL,
            liveness: LIVENESS_POLL,
            readback: READBACK_POLL,
            reading: Mutex::new(Reading {
                transcript: None,
                cursor: readback::Cursor::default(),
                spawned: SystemTime::now(),
                since: None,
                complained: false,
            }),
        }
    }

    /// Runs until the registry cancels it, a `shutdown_request` is answered,
    /// or the handle is ended.
    ///
    /// A delivery in flight is never cancelled mid-paste: cancellation is
    /// noticed between passes, so the one `paste_submit` a pass is inside
    /// completes — which is the fourth clause of ruling 8 by construction.
    pub async fn run(self) {
        // The spawn's own finding goes on the ring first, so a person opening
        // `/teammate` learns whether the composer was seen before the first
        // delivery was ever attempted.
        self.remember(match self.handle.readiness() {
            Readiness::Seen => RING_READY.to_owned(),
            Readiness::TimedOut => RING_NOT_READY.to_owned(),
        });
        let cancel = self.handle.cancel().clone();
        let registry = self.registry.clone();
        let mut poll = tokio::time::interval(self.poll);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Starting one period out: the pane was listed live by the spawn's own
        // readiness re-check moments ago, so an immediate first ask would be
        // one `list-panes` that can only answer what is already known.
        let mut liveness =
            tokio::time::interval_at(tokio::time::Instant::now() + self.liveness, self.liveness);
        liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The same one-period offset, for a plainer reason: a CLI that has
        // just been exec'd has written nothing, so an immediate first look
        // would be one directory walk that can only answer "not yet".
        let mut readback =
            tokio::time::interval_at(tokio::time::Instant::now() + self.readback, self.readback);
        readback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                () = registry.cancelled() => break,
                _ = liveness.tick() => {
                    if self.gone().await.is_some() {
                        break;
                    }
                }
                _ = poll.tick() => {
                    if self.tick().await.shutdown.is_some() {
                        break;
                    }
                }
                _ = readback.tick() => self.relay().await,
            }
        }

        // One last look before this member stops reading (**D515**): every
        // arm above breaks straight out, so whatever the CLI wrote in the two
        // seconds since the last poll — which on a `shutdown_request` is
        // exactly the answer the lead asked for and then retired the member
        // over — would otherwise be written to a file nobody reads again.
        // Safe on every path: a pane already closed leaves its transcript
        // where it is, and a cursor that has carried everything carries
        // nothing twice.
        self.relay().await;

        // The pane itself is ended by whoever cancelled — the backend's kill,
        // this loop's own shutdown teardown, or its own exit path, which
        // closed the corpse before breaking — so all that is left is to stop
        // being listed.
        self.alive.store(false, Ordering::Relaxed);
    }

    /// Whether the pane has stopped being this member's — and, when it has,
    /// everything that follows from that ([`Self::exited`]; bead g9u's case,
    /// **D512** as amended). [`None`] while the pane is still running under
    /// its recorded pair.
    ///
    /// The listing and the rule for reading it are [`liveness::gone`]'s,
    /// shared with the pane backends since **D541**; what is this loop's own
    /// is what follows a [`Gone`], which is everything a shim member has and a
    /// pane member does not.
    async fn gone(&self) -> Option<Gone> {
        let how = liveness::gone(self.handle.server(), self.handle.pane(), self.spec.name.as_str())
            .await?;
        self.exited(how).await;

        Some(how)
    }

    /// The pane stopped being this member's after readiness: read what it
    /// said if it is still ours to read, answer whoever is still waiting on
    /// it, close the corpse if there is one, and hand the fact to the lead.
    ///
    /// In that order on purpose. The last words are read **first**, while the
    /// corpse is still on screen — ruling 8(c)'s order for the spawn-window
    /// death, kept for this one — and only from a pane that is still this
    /// member's: a recycled id is somebody else's screen, and quoting it as
    /// the dead member's parting words would put a stranger's terminal into
    /// the lead's context. The messages still in this member's inbox are
    /// answered before the loop ends, because a message nobody will ever read
    /// is the one thing a [`Delivery::FireAndForget`] sender cannot find out
    /// on its own. The pane is closed *here* rather than on the lead's next
    /// pass — that pass is a frontend's tick, and this loop does not leave a
    /// corpse behind on the chance it never comes; the pass's own `end` then
    /// finds the pane already gone. What [`TuiPane::end`] actually left is
    /// read off its answer and said, never assumed. And the lead's model is
    /// told in prose, beside the registry's [`Exited`], so the person and the
    /// model learn it the way they learn everything else a teammate says.
    async fn exited(&self, how: Gone) {
        let name = self.spec.name.as_str();
        let cli = backend_name(self.handle.backend);
        let pane = self.handle.pane().id.clone();
        let words = match how {
            Gone::Dead => {
                match self.handle.server().capture_with_history(&pane, LAST_WORDS_HISTORY).await {
                    Ok(captured) => last_words(&captured),
                    Err(_) => None,
                }
            }
            Gone::Recycled => None,
        };
        tracing::info!(
            teammate = name,
            pane,
            cli,
            ?how,
            last = ?words,
            "a TUI teammate's pane stopped being its own after readiness; the member is retired"
        );
        // A ring row is one line, drawn through `team.rs`'s `printable`, which
        // turns a control character into U+FFFD — so the block goes in through
        // the same flattening `Exited::notice` uses rather than leaving a
        // replacement character where its newline was.
        self.remember(match &words {
            Some(words) => format!("{RING_EXITED} · {}", last_words_inline(words)),
            None => RING_EXITED.to_owned(),
        });
        self.answer_left_behind().await;
        let fate = self.handle.end_for(self.spec.name.as_str()).await;
        let exited = Exited {
            allocation_id: None,
            name: name.to_owned(),
            cli: Some(self.handle.cli()),
            backend: self.handle.backend,
            pane_id: pane,
            pane: fate,
            last_words: words,
        };
        let said = exited
            .last_words
            .as_deref()
            .map(|words| format!(" — its pane's last words were: {words}"))
            .unwrap_or_default();
        self.mail(
            self.lead_inbox.clone(),
            format!(
                "{name}'s {cli} TUI has exited{said}; {fate}. If the work is still owed, spawn a \
                 new teammate.",
                fate = exited.pane_sentence(),
            ),
        )
        .await;
        // A send that fails is a registry that has already gone, which is a
        // session on its way out: there is nobody left to retire the member.
        let _ = self.exited.send(exited);
    }

    /// Answers every message still in this member's inbox, now that nothing
    /// will read it: a shutdown request is approved — the member is, after
    /// all, shutting down — and each plain message's sender is told it was not
    /// delivered; frames of any other kind are taken out as the information
    /// they were.
    ///
    /// Read once. A message that lands between this read and the lead's
    /// retire — a window of one lead pass, during which the name is still in
    /// the team file — sits unread, which the headless shim's own shutdown
    /// path shares; narrower than a poll and carried as bead `ganja-code-ffs`
    /// rather than as a second drain from the lead's side.
    async fn answer_left_behind(&self) {
        let Some(contents) = runner::read_inbox(self.inbox(), self.spec.name.as_str()).await else {
            return;
        };
        if contents.valid.is_empty() {
            return;
        }
        let mut handled = Vec::with_capacity(contents.valid.len());
        for message in &contents.valid {
            handled.push(mailbox::identity(message));
            match Frame::classify(&message.text) {
                Tagged::NotAnObject | Tagged::Untagged => {
                    self.note_left_behind(&message.from).await;
                }
                Tagged::Reserved("shutdown_request") => match message.frame() {
                    Some(Frame::ShutdownRequest(request)) => self.tear_down(&request).await,
                    _ => tracing::warn!(
                        teammate = self.spec.name.as_str(),
                        from = message.from,
                        "a shutdown request this member could not read arrived as it exited; \
                         the exit is the answer"
                    ),
                },
                Tagged::Reserved(_) | Tagged::Unknown { .. } => {}
            }
        }
        self.prune(handled).await;
    }

    /// Tells `from` that its message reached a member that is no longer there.
    async fn note_left_behind(&self, from: &str) {
        let Some(inbox) = self.sender_inbox(from) else {
            return;
        };
        self.mail(
            inbox,
            format!(
                "That message was not delivered: {name}'s {cli} TUI has exited, so nothing will \
                 read it. {name} is retired; spawn a new teammate if the work is still owed.",
                name = self.spec.name.as_str(),
                cli = backend_name(self.handle.backend),
            ),
        )
        .await;
    }

    /// One pass: read, classify, paste whatever was really prompt material —
    /// one message at a time, in inbox order.
    pub async fn tick(&self) -> Tick {
        let mut tick = Tick::default();
        let Some(contents) = runner::read_inbox(self.inbox(), self.spec.name.as_str()).await else {
            return tick;
        };
        if contents.valid.is_empty() {
            return tick;
        }

        // A shutdown goes ahead of everything else, from any sender —
        // [`shim::ShimRunner`]'s rule, for its reason.
        if let Some((position, message, request)) = runner::shutdown_ahead(&contents.valid) {
            tracing::info!(
                teammate = self.spec.name.as_str(),
                request = request.request_id,
                jumped = position,
                "{}",
                runner::SHUTDOWN_AHEAD
            );
            self.tear_down(&request).await;
            self.prune(vec![mailbox::identity(message)]).await;
            tick.shutdown = Some(request.request_id);

            return tick;
        }

        let mut handled = Vec::new();
        for message in &contents.valid {
            handled.push(mailbox::identity(message));
            match Frame::classify(&message.text) {
                Tagged::NotAnObject | Tagged::Untagged => {
                    if self.deliver(&message.from, &message.text).await {
                        tick.delivered += 1;
                    } else {
                        tick.failed += 1;
                    }
                }
                Tagged::Reserved(kind) => {
                    tick.dropped.push(Some(kind.to_owned()));
                    self.drop_reserved(kind, &message.from).await;
                }
                Tagged::Unknown { name } => {
                    tick.dropped.push(name.clone());
                    self.drop_unknown(name.as_deref(), &message.from).await;
                }
            }
        }
        if !handled.is_empty() {
            self.prune(handled).await;
        }

        tick
    }

    /// One look at this CLI's own transcript, and one mail per answer found
    /// (**D515**).
    ///
    /// Two states, and the split is what keeps a two-second poll cheap: until
    /// the fingerprint matches a file there is a directory walk that reads the
    /// head of each candidate; after it there is one read of one file, from
    /// where the last look stopped. A CLI that never writes a session — a
    /// vendor that keeps its conversation only in memory, a home this side
    /// cannot see — is said once on the ring past [`READBACK_WAIT`] and then
    /// left alone, because a pane whose answers nobody will hear is worth
    /// knowing about and not worth repeating.
    ///
    /// Every answer is mailed **as this member**, so it reaches the lead as
    /// the `PartBody::Peer` a teammate's words always arrive as — the lead's
    /// side learned nothing new for this, which is the point of relaying into
    /// the mailbox rather than inventing a channel.
    async fn relay(&self) {
        let cli = backend_name(self.handle.backend);
        let reader = readback::of(self.handle.cli());
        let (transcript, cursor, spawned) = {
            let mut reading = self.reading.lock().expect("the reading state is never poisoned");
            reading.since.get_or_insert_with(tokio::time::Instant::now);
            // A transcript that is no longer there is a transcript to look
            // for again: a CLI that rotated or replaced its own file would
            // otherwise leave this member reading nothing, for ever, in
            // silence — the one failure the complaint below cannot reach.
            if reading.transcript.as_ref().is_some_and(|path| !path.exists()) {
                tracing::info!(
                    teammate = self.spec.name.as_str(),
                    cli,
                    "a TUI teammate's transcript went away; looking for it again"
                );
                reading.transcript = None;
                reading.cursor = readback::Cursor::default();
            }
            (reading.transcript.clone(), reading.cursor, reading.spawned)
        };

        let Some(path) = transcript else {
            let mark = ganja_core::teammate::preamble::opening(
                ganja_core::teammate::preamble::Names::of(&self.spec),
            );
            let cwd = self.spec.cwd.clone();
            let found = ganja_core::teammate::blocking_io(move || {
                Ok::<_, String>(reader.find(&mark, &cwd, spawned))
            })
            .await
            .unwrap_or_default();
            match found {
                Some(path) => {
                    tracing::info!(
                        teammate = self.spec.name.as_str(),
                        cli,
                        transcript = %path.display(),
                        "a TUI teammate's own transcript was found; its answers are being carried"
                    );
                    self.remember(RING_READING.to_owned());
                    self.reading.lock().expect("the reading state is never poisoned").transcript =
                        Some(path);
                }
                None => self.wait_for_transcript(cli),
            }

            return;
        };

        let Some((answers, cursor)) = carried(reader, path.clone(), cursor).await else {
            return;
        };
        // Written back whatever was found, since the cursor moved past what
        // was read even where nothing in it was an answer.
        self.reading.lock().expect("the reading state is never poisoned").cursor = cursor;
        if answers.is_empty() {
            return;
        }
        // One mail per poll, not one per record, and the difference is what
        // it lands in: a peer message rides the lead's steer lane into a
        // **running** turn (**D450**), so a codex turn's narration — seven
        // assistant messages in one measured turn — would be seven
        // interruptions where the pane showed one answer taking shape. The
        // order is kept and nothing is dropped, which is what
        // [`readback::answers_clause`] promises; only the envelope is shared.
        let carried = answers.join("\n\n");
        self.remember(format!(
            "{RING_RELAYED} · {} bytes{}",
            carried.len(),
            if answers.len() > 1 {
                format!(" · {} messages", answers.len())
            } else {
                String::new()
            }
        ));
        self.mail(self.lead_inbox.clone(), carried).await;
    }

    /// The one complaint a member makes about a CLI that has written no
    /// session this side can find, once [`READBACK_WAIT`] has passed.
    fn wait_for_transcript(&self, cli: &str) {
        let mut reading = self.reading.lock().expect("the reading state is never poisoned");
        let waited = reading.since.map(|since| since.elapsed()).unwrap_or_default();
        if reading.complained || waited < READBACK_WAIT {
            return;
        }
        reading.complained = true;
        drop(reading);
        tracing::warn!(
            teammate = self.spec.name.as_str(),
            cli,
            "no transcript was found for a TUI teammate; the lead will not hear its answers"
        );
        self.remember(RING_NO_TRANSCRIPT.to_owned());
    }

    /// This member's own inbox.
    fn inbox(&self) -> PathBuf {
        self.spec.inbox()
    }

    /// One message into the composer. Answers whether it landed; a failure is a
    /// ring note and a word to the sender, never a redelivery.
    ///
    /// The body is [`paste_body`], control-neutralized, so a peer's own text
    /// cannot forge the bracketed-paste framing carrying it. Whether the Enter
    /// follows is the spawn's readiness: a composer that showed its marker
    /// submits ([`Server::paste_submit`](crate::tmux::Server::paste_submit)),
    /// one that never did is pasted only ([`Server::paste`](crate::tmux::Server::paste)),
    /// because an Enter into a pane that may be holding a trust or login dialog
    /// answers it unseen (HIGH-3, ruling F3's reasoning).
    async fn deliver(&self, from: &str, text: &str) -> bool {
        let body = paste_body(from, text);
        let cli = backend_name(self.handle.backend);
        let pane = self.handle.pane().id.as_str();
        let server = self.handle.server();
        let submit = matches!(self.handle.readiness(), Readiness::Seen);
        let outcome = if submit {
            server.paste_submit(pane, &body).await
        } else {
            server.paste(pane, &body).await
        };
        match outcome {
            Ok(()) => {
                let ring = if submit { RING_DELIVERED } else { RING_PASTED_UNSUBMITTED };
                self.remember(format!("{ring} · {} bytes", body.len()));
                true
            }
            Err(error) => {
                tracing::warn!(
                    teammate = self.spec.name.as_str(),
                    pane,
                    cli,
                    %error,
                    "a message could not be delivered to a TUI pane; it is not being pasted again"
                );
                self.remember(format!("{RING_DELIVERY_FAILED} · {error}"));
                self.note_undelivered(from, &error).await;
                false
            }
        }
    }

    /// Tells the sender that a message did not land.
    ///
    /// [`drop_unknown`](Self::drop_unknown)'s courtesy for a different failure:
    /// under [`Delivery::FireAndForget`] the lead's model otherwise never
    /// learns its teammate went deaf, so a failed delivery is a word back — to
    /// the sender's own inbox, the same door an unknown frame is refused
    /// through. Notification, never a redelivery (ruling 8(a)): the text may be
    /// sitting pasted-but-unsubmitted in the composer, or it may not have
    /// landed at all, and pasting it again unseen is the one thing this must
    /// not do.
    async fn note_undelivered(&self, from: &str, error: &TmuxError) {
        let Some(inbox) = self.sender_inbox(from) else {
            return;
        };
        self.mail(
            inbox,
            format!(
                "That message was not delivered to {name}'s {cli} TUI pane ({error}). It is not \
                 being pasted again — it may be sitting unsubmitted in the composer, or it may \
                 not have landed at all. Send it again yourself if it still needs to reach that \
                 teammate.",
                name = self.spec.name.as_str(),
                cli = backend_name(self.handle.backend),
            ),
        )
        .await;
    }

    /// The inbox of the member named `from`, or [`None`] (logged) when the name
    /// cannot be addressed — the one door both a failed delivery and an unknown
    /// frame tell a sender through.
    fn sender_inbox(&self, from: &str) -> Option<PathBuf> {
        match MemberName::parse(from) {
            Ok(sender) => Some(self.spec.root.inbox_path(&self.spec.team, &sender)),
            Err(_) => {
                tracing::warn!(
                    teammate = self.spec.name.as_str(),
                    from,
                    "a sender's name cannot be addressed, so it could not be told"
                );

                None
            }
        }
    }

    /// A reserved frame, which a pane member has no engine to apply.
    async fn drop_reserved(&self, kind: &'static str, from: &str) {
        self.remember(format!("dropped frame {kind} · a TUI member has no engine to apply it to"));
        tracing::info!(
            teammate = self.spec.name.as_str(),
            from,
            kind,
            "a reserved frame reached a TUI member, which has no engine to apply it to"
        );
        if kind == "mode_set_request" {
            self.mail(
                self.lead_inbox.clone(),
                format!(
                    "{name} runs in the {cli} TUI, which has no ganja permission mode to set: the \
                     mode_set_request was read and dropped. Its posture is the one pinned at \
                     spawn, and that one holds for every turn.",
                    name = self.spec.name.as_str(),
                    cli = backend_name(self.handle.backend),
                ),
            )
            .await;
        }
    }

    /// A JSON object carrying a `type` this build has never heard of:
    /// dropped, and the sender told — [`shim::ShimRunner`]'s divergence from
    /// the in-process runner, for its reason.
    async fn drop_unknown(&self, name: Option<&str>, from: &str) {
        let named = name.unwrap_or("(unnamed)");
        self.remember(format!("{} {named}", shim::DROPPED_UNKNOWN));
        tracing::warn!(
            teammate = self.spec.name.as_str(),
            from,
            kind = named,
            "a message shaped like a frame this build cannot read was dropped rather than \
             pasted into a foreign CLI's composer"
        );
        let Some(inbox) = self.sender_inbox(from) else {
            return;
        };
        self.mail(
            inbox,
            format!(
                "That message was not delivered. It is a JSON object carrying a \"type\" of \
                 {named:?}, which this build does not recognize as a frame, and {name} runs in \
                 the {cli} TUI — a message shaped like a frame is never pasted into that CLI's \
                 composer. Send prose, or a JSON document with no top-level \"type\" key.",
                name = self.spec.name.as_str(),
                cli = backend_name(self.handle.backend),
            ),
        )
        .await;
    }

    /// Ends this member and tells the lead it is done, as this member's own
    /// name.
    async fn tear_down(&self, request: &ShutdownRequest) {
        self.handle.end_for(self.spec.name.as_str()).await;
        let surface =
            Surface::Shim { cli: self.handle.cli(), pane: Some(self.handle.pane().id.clone()) };
        let approved = Frame::ShutdownApproved(ShutdownApproved {
            request_id: request.request_id.clone(),
            from: self.spec.name.as_str().to_owned(),
            timestamp: record::now_iso8601(),
            pane_id: Some(surface.tmux_pane_id().to_owned()),
            backend_type: Some(surface.backend_type().to_owned()),
        });
        runner::write_frame(
            self.lead_inbox.clone(),
            self.spec.name.as_str(),
            &approved,
            "a shutdown answer",
        )
        .await;
    }

    /// One line onto this member's ring.
    fn remember(&self, line: String) {
        ganja_core::teammate::push_recent(&self.recent, line);
    }

    /// Writes one plain message into an inbox, as this member.
    async fn mail(&self, inbox: PathBuf, text: String) {
        let message = MailboxMessage::new(self.spec.name.as_str(), text, record::now_iso8601());
        if let Err(error) = ganja_core::teammate::blocking_io(move || {
            mailbox::write_bounded(
                &inbox,
                message,
                Some(ganja_core::teammate::postbox::INBOX_CEILING),
            )
        })
        .await
        {
            tracing::error!(
                who = self.spec.name.as_str(),
                %error,
                "a TUI teammate's message could not be written, so nobody is being told"
            );
        }
    }

    /// Takes everything this pass finished out of the inbox, in one write.
    async fn prune(&self, handled: Vec<mailbox::Identity>) {
        runner::prune_inbox(self.inbox(), handled, self.spec.name.as_str()).await;
    }
}

/// What the launch line closes on: `|| exit`, so a shell whose `exec` came
/// back leaves rather than prompting again.
///
/// A successful `exec` never returns and the tail never runs; the one way a
/// launch line hands the pane back to the shell is the exec failing — an
/// interpreter that is not there, a library that will not load — and an
/// interactive shell then reports it and **prompts again**, under a readiness
/// poll that is looking for a composer. A prompt can be anything, including
/// the composer's own marker (the reason [`composer_shown`] exists), so a
/// shell left prompting would be a shell the preamble was pasted into and
/// submitted to as a command line. With the tail the shell reports and exits,
/// the pane dies under `remain-on-exit`, and the spawn is refused by the
/// shell's own words on the road a CLI that refuses to start takes
/// (`Ready::Died`). Spelled the same in `sh`, `bash`, `zsh` and `fish`.
pub const LAUNCH_TAIL: &str = " || exit";

/// The line typed into the pane's idle shell: wipe the pane, then `exec` the
/// binary with the driver's TUI words, each shell-quoted —
/// [`tmux::launch_line`] over [`TuiDriver::tui_argv`], spelled once so the
/// spawn and the tests that pin the quoting read the same composition —
/// opening on [`tmux::LAUNCH_HEAD`] (**D554**) and closing on
/// [`LAUNCH_TAIL`].
///
/// # Errors
///
/// [`TmuxError::Unquotable`] for a word no shell quoting can carry.
pub fn launch_line(binary: &OsStr, driver: &dyn TuiDriver) -> Result<OsString, TmuxError> {
    let mut line = tmux::launch_line(std::path::Path::new(binary), &driver.tui_argv())?;
    line.push(LAUNCH_TAIL);

    Ok(line)
}

/// The launch line's opening **after its head** — `exec <binary>`, quoted as
/// the line is — which is how the readiness poll finds the row the line was
/// typed on: the shell echoes it there, and a prompt's glyph sits on that row
/// or above it while the composer's is drawn below ([`composer_shown`]).
///
/// After the head rather than from the line's first byte, because the head
/// is what a matched row would never be *followed* by: [`tmux::LAUNCH_HEAD`]
/// wipes the screen the echo is on the moment the shell runs it (**D554**;
/// what that leaves a poll is [`composer_shown`]'s to say).
/// Composed by [`tmux::exec_line`], the same function the typed line's own
/// tail is, so the two cannot spell the `exec` differently.
///
/// The opening rather than the whole line, so a pane narrower than the line
/// still shows it on one row (`capture-pane -J` joins what tmux wrapped;
/// what a line editor broke by hand it cannot).
///
/// # Errors
///
/// [`TmuxError::Unquotable`], as [`launch_line`] — never in practice, since
/// the line itself is composed first.
pub fn launch_needle(binary: &OsStr) -> Result<String, TmuxError> {
    tmux::exec_line(std::path::Path::new(binary), &[])
        .map(|opening| opening.to_string_lossy().into_owned())
}

/// Whether `shown` — a pane's screen — is showing the composer's `marker`,
/// as opposed to the pane shell's own prompt drawing the same text.
///
/// The pane's shell is the person's own (**D520**), and a person's prompt
/// may draw the very glyph a composer is known by: grok's `❯` is every
/// popular zsh theme's. On 2026-08-25 a marker the shell drew passed for the
/// composer, and the paste that followed it landed in a grok still drawing,
/// which dropped the Enter and left the preamble sitting in its composer.
/// Two facts tell the two apart, and both are the caller's to read:
///
/// - **Where the launch line is.** The shell echoes it on the row it was
///   typed on, which is the prompt's row; a prompt's glyph is on that row or
///   above it, and everything the CLI draws is below it. So when a row holds
///   `needle` (`exec <binary>`, [`launch_needle`]), only the rows **under**
///   it count.
/// - **Whether the shell is still there.** A screen with no launch row on
///   it is one the line's own head wiped ([`tmux::LAUNCH_HEAD`], **D554**)
///   or the CLI cleared or scrolled — nothing of the shell's remains, and
///   the marker may be anywhere — *or* one the shell has not echoed the line
///   onto yet, where the prompt still stands alone. `launched` — the pane's
///   foreground name no longer the one it gave before the line was typed
///   ([`Server::current_command`]) — is what separates them, and without it
///   nothing on such a screen counts.
///
/// Since **D554** the launch row is on screen only between the shell's echo
/// of the line and the shell running its head, a moment after Enter — the
/// head wipes the very screen the echo is on. So the first door stands open
/// for that moment alone, and on every screen a poll sees after it the
/// second door is the door: the situation a CLI that clears its own screen
/// (grok) already put every poll in, now the ordinary one for all three. The
/// doors themselves are unchanged — the function reads the screen it is
/// handed, and a screen that still shows the row is still judged by it.
///
/// The cost, stated: a CLI that is a shell script under a same-named pane
/// shell never reads as `launched`, and before D554 lost only the second
/// door — it drew under the launch row like any inline TUI, and the first
/// door was the one it took. With the row wiped it has neither, waits the
/// whole [`READY_WAIT`], and is pasted unsubmitted with [`RING_NOT_READY`]
/// on the ring — a proceed, never a failure, and a shape none of the three
/// shipped CLIs has as its vendor ships it: each is a binary or an `npm`
/// trampoline that reads as `node`. A wrapper script of the person's own
/// that runs the CLI as a child is the one shape that pays the ceiling, and
/// bead `hcty` (a pane-pid argv witness) is the door for it.
#[must_use]
pub fn composer_shown(shown: &str, needle: &str, marker: &str, launched: bool) -> bool {
    let rows: Vec<&str> = shown.lines().collect();
    match rows.iter().rposition(|row| row.contains(needle)) {
        Some(typed) => rows[typed + 1..].iter().any(|row| row.contains(marker)),
        None => launched && rows.iter().any(|row| row.contains(marker)),
    }
}

/// What `reader` has said in `path` past `cursor`, and where the next poll
/// starts — the advanced cursor handed back **out**, never mutated in place.
///
/// The shape is the contract (**D515**): [`readback::Cursor`] is `Copy`, so a
/// `move` closure that took `&mut cursor` would advance a copy the caller
/// never sees — which is exactly what [`Member::relay`] did until 2026-08-24,
/// mailing the whole transcript again as one identical block every poll.
/// Returning the cursor beside the answers makes that mistake unwritable: the
/// answers cannot be had without the place they ended.
async fn carried(
    reader: &'static dyn readback::Transcript,
    path: std::path::PathBuf,
    cursor: readback::Cursor,
) -> Option<(Vec<String>, readback::Cursor)> {
    ganja_core::teammate::blocking_io(move || {
        let mut cursor = cursor;
        let answers = reader.answers(&path, &mut cursor);
        Ok::<_, String>((answers, cursor))
    })
    .await
    .ok()
}

#[cfg(test)]
#[path = "shim_tui_tests.rs"]
mod tests;
