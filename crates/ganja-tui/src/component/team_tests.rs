use std::sync::Arc;

use ganja_protocol::{MemberBackend, MemberView, TeamView};
use ganja_testkit::{RecordingSpawner, task};
use ganja_tool::Tool as _;
use ganja_tool::task::{Offered, Subagents, TaskTool, TeammateSpawn, Teammated};
use ganja_tool::tasklist::{Status, Summary};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr as _;

use super::{BUSY, CloudAction, Effect, Row, Spawned, Team, rows, spawn_request};
use crate::command;
use crate::theme::Theme;

const AREA: Rect = Rect { x: 0, y: 0, width: 76, height: 20 };

fn row(name: &str, backend: MemberBackend, recent: &[&str]) -> Row {
    Row {
        name: name.to_owned(),
        backend,
        is_lead: false,
        color: None,
        recent: recent.iter().map(|call| (*call).to_owned()).collect(),
    }
}

fn lead() -> Row {
    Row {
        name: "team-lead".to_owned(),
        backend: MemberBackend::InProcess,
        is_lead: true,
        color: None,
        recent: Vec::new(),
    }
}

/// The roster every dialog here opens over: this session, one in-process
/// teammate and one running a real `claude`.
fn members() -> Vec<Row> {
    vec![
        lead(),
        row("w1", MemberBackend::InProcess, &["read(src/lib.rs)", "grep(fn spawn)"]),
        row("w2", MemberBackend::Claude, &[]),
    ]
}

fn dialog() -> Team {
    Team::new(members(), Vec::new())
}

#[test]
fn a_cloud_row_offers_message_shutdown_and_the_three_owner_actions() {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    assert_eq!(dialog.submit(), None);
    let screen = rendered(&dialog, AREA);
    for label in
        ["Message", "Shutdown", "Resume for inspection", "Retire", "Report external revert"]
    {
        assert!(screen.contains(label), "missing {label:?}:\n{screen}");
    }
    // The shared actions come first, in the order every local row taught.
    assert!(
        column_of(&screen, "Message") == column_of(&screen, "Shutdown")
            && screen.find("Message") < screen.find("Shutdown")
            && screen.find("Shutdown") < screen.find("Resume for inspection")
            && screen.find("Resume for inspection") < screen.find("Retire")
            && screen.find("Retire") < screen.find("Report external revert"),
        "{screen}"
    );
}

#[test]
fn hosted_actions_explain_shutdown_and_retirement_without_clipping() {
    let hint = "Shutdown finishes the turn, then deletes the worker. Retire deletes it now.";
    for width in [40, 76] {
        let area = Rect { width, height: 24, ..AREA };
        let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        let screen = rendered(&dialog, area);
        let text = screen
            .lines()
            .map(|line| line.trim_matches(|c: char| c.is_whitespace() || c == '│'))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains(hint), "hint was clipped at width {width}:\n{screen}");
        assert!(screen.contains("[Enter] run"), "keyboard hints were clipped:\n{screen}");
        let hint_row =
            screen.lines().position(|line| line.contains("Shutdown finishes")).expect("hint");
        assert_eq!(dialog.click(area, 4, hint_row as u16), None);
        assert!(dialog.is_choosing_action(), "clicking the hint must not submit an action");
    }
}

#[test]
fn message_and_shutdown_on_a_hosted_row_match_a_local_rows_effects() {
    for backend in [MemberBackend::InProcess, MemberBackend::Cloud] {
        let mut dialog = Team::new(vec![row("member", backend, &[])], Vec::new());
        dialog.submit();
        assert_eq!(dialog.submit(), None, "Message opens the free-text step");
        type_in(&mut dialog, "status?");
        assert_eq!(
            dialog.submit(),
            Some(Effect::Message { to: "member".into(), text: "status?".into() })
        );
        dialog.submit();
        dialog.move_selection(1);
        if backend == MemberBackend::Cloud {
            assert_eq!(dialog.submit(), None, "hosted Shutdown needs confirmation");
            dialog.move_selection(1);
        }
        let expected = if backend == MemberBackend::Cloud {
            Effect::ConfirmedShutdown("member".into())
        } else {
            Effect::Shutdown("member".into())
        };
        assert_eq!(dialog.submit(), Some(expected));
    }
}

#[test]
fn a_hosted_shutdown_requires_a_visible_confirmation() {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    dialog.submit();
    dialog.move_selection(1);
    assert_eq!(dialog.submit(), None, "opening Shutdown must not dispatch");
    let screen = rendered(&dialog, AREA);
    for text in [
        "Shut down this hosted worker?",
        "Finish the current turn, then delete the worker.",
        "Unpushed changes will be lost.",
        "> Cancel",
        "Shut down hosted",
    ] {
        assert!(screen.contains(text), "missing {text:?}:\n{screen}");
    }
    assert_eq!(dialog.submit(), None, "Cancel never dispatches");
    dialog.submit();
    dialog.move_selection(1);
    dialog.submit();
    let screen = rendered(&dialog, AREA);
    let line =
        screen.lines().position(|line| line.contains("Shut down hosted")).expect("affirmative");
    for _ in 0..3 {
        assert_eq!(dialog.click(AREA, 8, line as u16), None, "click only highlights");
    }
    assert!(dialog.selection_visible(AREA));
    assert_eq!(dialog.submit(), Some(Effect::ConfirmedShutdown("hosted".into())));
    assert_eq!(dialog.submit(), None, "repeated Enter cannot send twice");
}

#[test]
fn a_busy_hosted_shutdown_is_not_dispatched() {
    for becomes_busy_in_confirmation in [false, true] {
        let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(1);
        if becomes_busy_in_confirmation {
            assert_eq!(dialog.submit(), None);
            dialog.move_selection(1);
        }
        dialog.set_control_busy("hosted", true);
        assert_eq!(dialog.submit(), None, "busy Shutdown must not dispatch");
        assert!(rendered(&dialog, AREA).contains("an owner action is already running"));
    }
}

#[test]
fn a_local_shutdown_remains_immediate() {
    for backend in [
        MemberBackend::InProcess,
        MemberBackend::Ganja,
        MemberBackend::Claude,
        MemberBackend::Codex,
        MemberBackend::Agy,
        MemberBackend::Grok,
    ] {
        let mut dialog = Team::new(vec![row("local", backend, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(1);
        assert_eq!(dialog.submit(), Some(Effect::Shutdown("local".into())));
    }
}

#[test]
fn a_hosted_shutdown_cannot_confirm_a_clipped_target() {
    let name = "w".repeat(64);
    for width in [16, 40, 76, 80] {
        for height in [5, 6, 7, 8, 20] {
            let area = Rect::new(0, 0, width, height);
            let mut dialog = Team::new(vec![row(&name, MemberBackend::Cloud, &[])], Vec::new());
            dialog.submit();
            dialog.move_selection(1);
            assert_eq!(dialog.submit(), None);
            dialog.move_selection(1);
            let screen = rendered(&dialog, area);
            let full_label = format!("Shut down {name}");
            assert_eq!(
                dialog.selection_visible(area),
                screen.contains(&full_label),
                "{width}x{height}:\n{screen}"
            );
            dialog.clamp_selection(area);
            if !screen.contains(&full_label) {
                assert_eq!(dialog.submit(), None, "a clipped target cannot dispatch");
            }
        }
    }
}

#[test]
fn local_rows_never_offer_cloud_controls() {
    for backend in [
        MemberBackend::InProcess,
        MemberBackend::Ganja,
        MemberBackend::Claude,
        MemberBackend::Codex,
        MemberBackend::Agy,
        MemberBackend::Grok,
    ] {
        let mut dialog = Team::new(vec![row("local", backend, &[])], Vec::new());
        dialog.submit();
        let screen = rendered(&dialog, AREA);
        assert!(screen.contains("Message") && screen.contains("Shutdown"), "{screen}");
        assert!(
            !screen.contains("inspection")
                && !screen.contains("Retire")
                && !screen.contains("revert")
                && !screen.contains("Shutdown finishes"),
            "{screen}"
        );
    }
}

#[test]
fn hosted_retirement_and_revert_have_distinct_cancel_first_confirmations() {
    for (index, action, text) in [
        (3, CloudAction::Retire, "Delete this hosted worker?"),
        (4, CloudAction::ReportRevert, "ALREADY reverted"),
    ] {
        let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(index);
        assert_eq!(dialog.submit(), None, "opening a confirmation does not dispatch");
        let screen = rendered(&dialog, AREA);
        assert!(screen.contains(text), "{screen}");
        assert_eq!(dialog.submit(), None, "Enter defaults to cancel");
        dialog.submit();
        dialog.move_selection(index);
        dialog.submit();
        dialog.move_selection(1);
        assert_eq!(dialog.submit(), Some(Effect::Cloud { member: "hosted".into(), action }));
    }
}

#[test]
fn cancelling_a_hosted_confirmation_never_dispatches() {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    dialog.submit();
    dialog.move_selection(4);
    dialog.submit();
    assert!(dialog.cancel());
    assert_eq!(dialog.selected_member().map(|row| row.name.as_str()), Some("hosted"));
    assert!(!dialog.cancel(), "Esc on the roster dismisses the dialog");
}

#[test]
fn a_busy_hosted_row_refuses_another_action_without_blocking_other_rows() {
    let mut dialog = Team::new(
        vec![row("first", MemberBackend::Cloud, &[]), row("second", MemberBackend::Cloud, &[])],
        Vec::new(),
    );
    dialog.set_control_busy("first", true);
    dialog.submit();
    dialog.move_selection(2);
    assert_eq!(dialog.submit(), None);
    assert!(rendered(&dialog, AREA).contains("already running"));
    dialog.step = super::Step::Members;
    dialog.move_selection(1);
    dialog.submit();
    dialog.move_selection(2);
    assert_eq!(
        dialog.submit(),
        Some(Effect::Cloud { member: "second".into(), action: CloudAction::Inspect })
    );
}

#[test]
fn a_mouse_click_uses_the_visible_roster_offset_not_the_unscrolled_row() {
    let mut dialog = Team::new(
        (0..12)
            .map(|index| row(&format!("hosted-{index}"), MemberBackend::Cloud, &["read", "write"]))
            .collect(),
        Vec::new(),
    );
    dialog.move_selection(10);
    let screen = rendered(&dialog, AREA);
    let line =
        screen.lines().position(|line| line.contains("hosted-9 ")).expect("preceding visible row");
    let column = column_of(&screen, "hosted-9 ");
    assert_eq!(dialog.click(AREA, column as u16, line as u16), None);
    dialog.move_selection(2);
    assert_eq!(
        dialog.submit(),
        Some(Effect::Cloud { member: "hosted-9".into(), action: CloudAction::Inspect })
    );
}

#[test]
fn a_confirmation_click_selects_the_affirmative_and_enter_executes_it() {
    for (index, action) in [(3, CloudAction::Retire), (4, CloudAction::ReportRevert)] {
        let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(index);
        dialog.submit();
        let screen = rendered(&dialog, AREA);
        let line =
            screen.lines().position(|line| line.contains(action.label())).expect("affirmative row");
        assert_eq!(dialog.click(AREA, 8, line as u16), None);
        assert!(matches!(dialog.step, super::Step::Confirm { option: 1, .. }));
        assert_eq!(dialog.submit(), Some(Effect::Cloud { member: "hosted".into(), action }));
    }
}

#[test]
fn repeated_clicks_at_one_position_never_confirm_a_hosted_action() {
    for (index, action, height) in
        [(3, CloudAction::Retire, 11), (4, CloudAction::ReportRevert, 12)]
    {
        for clicks in [2, 3] {
            let area = Rect::new(0, 0, 80, height);
            let mut members: Vec<_> = (0..index + 1)
                .map(|number| row(&format!("local-{number}"), MemberBackend::InProcess, &[]))
                .collect();
            members.push(row("hosted", MemberBackend::Cloud, &[]));
            let mut dialog = Team::new(members, Vec::new());
            let needle = if clicks == 2 {
                dialog.move_selection(index + 1);
                dialog.submit();
                dialog.move_selection(index);
                action.label()
            } else {
                "hosted"
            };
            let screen = rendered(&dialog, area);
            let line = screen.lines().position(|line| line.contains(needle)).expect("clicked row");
            for click in 0..clicks {
                assert_eq!(
                    dialog.click(area, 4, line as u16),
                    None,
                    "{action:?}, click {click} of {clicks}"
                );
            }
            assert!(
                matches!(dialog.step, super::Step::Confirm { action: selected, option: 1, .. } if selected == super::RowAction::Cloud(action))
            );
        }
    }
}

#[test]
fn clicking_cancel_on_a_confirmation_returns_to_the_roster() {
    for index in [3, 4] {
        let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(index);
        dialog.submit();
        let screen = rendered(&dialog, AREA);
        let line = screen.lines().position(|line| line.contains("Cancel")).expect("cancel row");
        assert_eq!(dialog.click(AREA, 8, line as u16), None);
        assert!(matches!(dialog.step, super::Step::Members));
    }
}

#[test]
fn empty_viewports_never_have_a_visible_selection() {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    assert!(!dialog.selection_visible(Rect::default()));
    dialog.submit();
    assert!(!dialog.selection_visible(Rect::default()));
    dialog.move_selection(3);
    dialog.submit();
    assert!(!dialog.selection_visible(Rect::default()));
    dialog.move_selection(1);
    assert!(!dialog.selection_visible(Rect::new(0, 0, 80, 5)));
    assert!(dialog.selection_visible(AREA));
}

#[test]
fn input_can_submit_only_when_its_text_row_is_visible() {
    let mut dialog = Team::new(Vec::new(), Vec::new());
    dialog.submit();
    assert!(!dialog.selection_visible(Rect::default()));
    assert!(!dialog.selection_visible(Rect::new(0, 0, 80, 5)));
    assert!(dialog.selection_visible(AREA));
}

fn retirement_dialog() -> Team {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    dialog.submit();
    dialog.move_selection(3);
    dialog.submit();
    dialog
}

#[test]
fn a_bottom_border_click_cannot_confirm_a_clipped_retirement() {
    let mut dialog = retirement_dialog();
    let area = Rect::new(0, 0, 80, 8);
    assert_eq!(dialog.click(area, 3, 6), None);
    assert!(matches!(dialog.step, super::Step::Confirm { option: 0, .. }));
}

#[test]
fn every_border_ignores_clicks_without_changing_confirmation() {
    let dialog = retirement_dialog();
    let popup = dialog.popup(AREA);
    for (column, row) in [
        (popup.x + 1, popup.y),
        (popup.x + 1, popup.bottom() - 1),
        (popup.x, popup.y + 1),
        (popup.right() - 1, popup.y + 1),
    ] {
        let mut dialog = dialog.clone();
        assert_eq!(dialog.click(AREA, column, row), None, "at {column},{row}");
        assert!(matches!(dialog.step, super::Step::Confirm { option: 0, .. }));
    }
}

#[test]
fn hint_blank_and_footer_rows_never_select_an_action() {
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    dialog.submit();
    let screen = rendered(&dialog, AREA);
    let hint = screen.lines().position(|line| line.contains("Shutdown finishes")).expect("hint");
    let footer = screen.lines().position(|line| line.contains("[Enter] run")).expect("footer");
    for row in [hint, footer - 1, footer] {
        assert_eq!(dialog.click(AREA, 4, row as u16), None);
        assert!(matches!(dialog.step, super::Step::Actions { option: 0, .. }));
    }
}

#[test]
fn a_short_action_window_follows_selection_and_maps_the_drawn_row() {
    let area = Rect::new(0, 0, 80, 9);
    let mut dialog = Team::new(vec![row("hosted", MemberBackend::Cloud, &[])], Vec::new());
    dialog.submit();
    for label in
        ["Message", "Shutdown", "Resume for inspection", "Retire", "Report external revert"]
    {
        let screen = rendered(&dialog, area);
        assert!(
            screen.lines().any(|line| line.contains(label) && line.contains(super::MARKER)),
            "selected {label}:\n{screen}"
        );
        dialog.move_selection(1);
    }
    let screen = rendered(&dialog, area);
    let row = screen
        .lines()
        .position(|line| line.contains("Report external revert"))
        .expect("selected row");
    assert_eq!(dialog.click(area, 4, row as u16), None);
    assert!(matches!(
        dialog.step,
        super::Step::Confirm { action: super::RowAction::Cloud(CloudAction::ReportRevert), .. }
    ));
}

#[test]
fn a_clipped_target_prevents_retirement_and_reporting_an_external_revert() {
    let name = "w".repeat(64);
    for (index, action) in [(3, CloudAction::Retire), (4, CloudAction::ReportRevert)] {
        let area = Rect::new(0, 0, 68, 20);
        let mut dialog = Team::new(vec![row(&name, MemberBackend::Cloud, &[])], Vec::new());
        dialog.submit();
        dialog.move_selection(index);
        assert_eq!(dialog.submit(), None);
        dialog.move_selection(1);
        let layout = dialog.visible_layout(area, &Theme::default());
        let width = usize::from(layout.popup.width - 2);
        assert!(name.width() > width);
        assert!(super::MARKER.width() + action.label().width() <= width);
        let screen = rendered(&dialog, area);
        for line in action.confirmation() {
            assert!(screen.contains(line), "{screen}");
        }
        assert!(!layout.rows.iter().any(|row| row.option == Some(1)), "{screen}");
        dialog.clamp_selection(area);
        assert_eq!(dialog.submit(), None, "Enter cannot dispatch {action:?}");
    }
}

#[test]
fn short_confirmations_keep_the_target_visible_before_offering_consent() {
    for action in [CloudAction::Retire, CloudAction::ReportRevert] {
        for notice in [false, true] {
            for body in 1..=4 {
                let mut dialog = retirement_dialog();
                dialog.step = super::Step::Confirm {
                    member: "hosted".to_owned(),
                    action: super::RowAction::Cloud(action),
                    option: 0,
                };
                if notice {
                    dialog.set_notice("A prior operation finished.");
                }
                let area = Rect::new(0, 0, 80, body + 4 + u16::from(notice && body == 4));
                let layout = dialog.visible_layout(area, &Theme::default());
                let screen = rendered(&dialog, area);
                assert!(
                    screen.contains("Cancel"),
                    "{action:?}, body {body}, notice {notice}:\n{screen}"
                );
                assert_eq!(screen.contains("hosted"), body >= 2, "{screen}");
                assert!(!screen.contains(action.label()), "{screen}");
                assert!(!layout.rows.iter().any(|row| row.option == Some(1)), "{screen}");
                if body >= 2 {
                    assert!(layout.rows[0].line.to_string().contains("hosted"), "{screen}");
                }
                if (2..=3).contains(&body) {
                    assert!(layout.rows[0].line.to_string().ends_with('\u{2026}'), "{screen}");
                }
                if body == 4 {
                    assert!(layout.rows[1].line.to_string().contains("not shown"), "{screen}");
                }
                if body < 3 {
                    let inner = layout.popup.inner(ratatui::layout::Margin::new(1, 1));
                    for (index, row) in layout.rows.iter().enumerate() {
                        if row.option != Some(0) {
                            assert_eq!(dialog.click(area, inner.x, inner.y + index as u16), None);
                            assert!(matches!(dialog.step, super::Step::Confirm { option: 0, .. }));
                        }
                    }
                    dialog.step = super::Step::Confirm {
                        member: "hosted".to_owned(),
                        action: super::RowAction::Cloud(action),
                        option: 1,
                    };
                    assert!(!dialog.selection_visible(area), "{screen}");
                }
            }
        }
    }
}

#[test]
fn a_long_confirmation_target_yields_to_the_omission_cue() {
    let mut dialog = retirement_dialog();
    dialog.step = super::Step::Confirm {
        member: "a-very-long-hosted-member-name".repeat(8),
        action: super::RowAction::Cloud(CloudAction::Retire),
        option: 0,
    };
    for width in [16, 40] {
        let layout = dialog.visible_layout(Rect::new(0, 0, width, 7), &Theme::default());
        let name = layout.rows[0].line.to_string();
        assert!(name.starts_with("a-very"), "{name}");
        assert!(name.ends_with('\u{2026}'), "{name}");
        assert_eq!(name.width(), usize::from(layout.popup.width - 2));
        assert!(!layout.rows.iter().any(|row| row.option == Some(1)));
    }
}

/// Whether a rendered line *is* the Tasks heading, once the dialog's border
/// and padding are off it.
fn heading(line: &str) -> bool {
    line.trim_matches(|character: char| character.is_whitespace() || character == '\u{2502}')
        == super::TASKS
}

/// The one drawn line holding `needle`, with the dialog's border and the
/// screen either side of it trimmed off — what the row really says.
///
/// The same trim [`heading`] uses, for the same reason: what a row *is* is
/// decided by its content, and the box it is drawn in is not part of it.
fn task_line(screen: &str, needle: &str) -> String {
    screen
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no drawn line holds {needle:?}:\n{screen}"))
        .trim_matches(|character: char| character.is_whitespace() || character == '\u{2502}')
        .to_owned()
}

/// Which screen **column** `needle` begins at on the one line that holds it.
///
/// A cell count rather than a display width, because [`rendered`] emits one
/// entry per cell: a two-column glyph is its own symbol in one cell and the
/// space ratatui reset the next one to, so counting characters counts columns
/// where measuring the joined string would count the wide glyph twice.
fn column_of(screen: &str, needle: &str) -> usize {
    let line = screen
        .lines()
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no drawn line holds {needle:?}:\n{screen}"));
    let at = line.find(needle).expect("the line was found by that needle");

    line[..at].chars().count()
}

/// The three-task list the section tests draw.
fn tasks() -> Vec<Summary> {
    vec![
        task("1", Status::Completed, "w1", "Read the plan", &[]),
        task("2", Status::InProgress, "w1", "Wire the parser", &[]),
        task("3", Status::Pending, "", "Draw the section", &["2"]),
    ]
}

fn rendered(dialog: &Team, area: Rect) -> String {
    let mut buffer = Buffer::empty(area);
    dialog.render(area, &mut buffer, &Theme::default());

    (0..area.height)
        .map(|line| {
            (0..area.width).map(|column| buffer[(column, line)].symbol()).collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Types `text` into whichever free-text step is open.
fn type_in(dialog: &mut Team, text: &str) {
    for character in text.chars() {
        dialog.push(character);
    }
}

/// Drives the dialog's spawn flow for `line` and answers with the request
/// it built.
fn spawn_through_the_dialog(line: &str) -> TeammateSpawn {
    let mut dialog = dialog();
    // Past the three members, onto the Spawn row.
    dialog.move_selection(9);
    assert!(dialog.selected_member().is_none(), "the Spawn row is last");
    assert_eq!(dialog.submit(), None, "Spawn opens its free-text step");
    assert!(dialog.is_typing());
    type_in(&mut dialog, line);

    match dialog.submit() {
        Some(Effect::Spawn { request, typed }) => {
            assert_eq!(typed, line, "the words travel with the spawn, as typed");
            request
        }
        other => panic!("expected a spawn, got {other:?}"),
    }
}

/// The request the **real** `task` door builds for the same arguments —
/// run through `TaskTool` itself rather than reconstructed here, because a
/// hand-written expectation would assert this test's reading of the door
/// instead of the door.
async fn spawn_through_the_task_door(args: serde_json::Value) -> TeammateSpawn {
    let recorder = RecordingSpawner::new(Teammated {
        name: "w3".to_owned(),
        agent_id: "w3@session-abcd1234".to_owned(),
        backend: "in-process".to_owned(),
        note: "it reads this through its mailbox".to_owned(),
    });
    let ctx = ganja_testkit::tool_ctx(Arc::clone(&recorder) as Arc<dyn Subagents>);
    TaskTool::new(&[Offered { name: "general".to_owned(), description: None }])
        .run(args, &ctx)
        .await
        .expect("a teammate starts");

    recorder.started().into_iter().next().expect("one spawn was recorded")
}

/// **AC-14**, the `/teammate spawn` half: the two doors are one sequence
/// because they build one request. The `task` door's value is taken from
/// the door itself, so this cannot pass by both sides sharing a mistake.
///
/// What is compared is the whole value — the `ganja-tool` type both doors
/// really hand the engine. Until **D513** the typed door wrapped it beside
/// a `bypass` the `task` door had no argument for, and only the inner
/// value could be compared; now there is nothing the two could differ on.
#[tokio::test]
async fn the_dialog_builds_the_same_spawn_request_the_task_door_does() {
    let cases = [
        (
            "w3 --backend in-process hold the fort",
            serde_json::json!({
                "description": "spin up a worker",
                "prompt": "hold the fort",
                "subagent_type": "general",
                "name": "w3",
                "backend": "in-process",
            }),
        ),
        // No `--backend`: absence is the far side's default on both doors,
        // never a value either of them writes in.
        (
            "w3 hold the fort",
            serde_json::json!({
                "description": "spin up a worker",
                "prompt": "hold the fort",
                "subagent_type": "general",
                "name": "w3",
            }),
        ),
        // AC-11's own spelling, which carries no prompt at all.
        (
            "w3 --backend ganja",
            serde_json::json!({
                "description": "spin up a worker",
                "prompt": "",
                "subagent_type": "general",
                "name": "w3",
                "backend": "ganja",
            }),
        ),
        // A named agent kind reaches the same field `subagent_type` does.
        (
            "w3 --agent explore --backend claude look around",
            serde_json::json!({
                "description": "spin up a worker",
                "prompt": "look around",
                "subagent_type": "explore",
                "name": "w3",
                "backend": "claude",
            }),
        ),
    ];

    for (line, args) in cases {
        assert_eq!(
            spawn_through_the_dialog(line),
            spawn_through_the_task_door(args).await,
            "the dialog and the task door disagree about {line:?}"
        );
    }
}

/// Resolution 4: nothing stands in front of a spawn, so the one thing a
/// person is told is told afterwards — and it is where their prompt now
/// sits in cleartext.
#[test]
fn a_spawn_says_where_the_prompt_came_to_rest() {
    let mut dialog = dialog();
    dialog.spawned(&Spawned { name: "w3".to_owned(), prompt_path: "/t/teams/t1.json".to_owned() });

    let screen = rendered(&dialog, AREA);
    assert!(screen.contains("prompt persisted in cleartext at"), "got:\n{screen}");
    assert!(screen.contains("/t/teams/t1.json"), "got:\n{screen}");
    assert!(screen.contains("w3 started"), "and which spawn it is about:\n{screen}");
}

/// A spawn already starting refuses a second one at the keypress rather
/// than after a whole line has been typed — the `/plugin` dialog's posture
/// for the actions that would race each other.
#[test]
fn a_second_spawn_during_the_first_is_refused_before_anything_is_typed() {
    let mut dialog = dialog();
    dialog.set_busy(true);
    assert!(dialog.is_busy());
    dialog.move_selection(9);

    assert_eq!(dialog.submit(), None);
    assert!(!dialog.is_typing(), "the input step must not even open");
    let screen = rendered(&dialog, AREA);
    assert!(
        BUSY.split(" \u{b7} ").next().is_some_and(|head| screen.contains(head)),
        "the refusal is the dialog's own sentence:\n{screen}"
    );

    dialog.set_busy(false);
    assert_eq!(dialog.submit(), None, "and once it is done, it opens");
    assert!(dialog.is_typing());
}

/// **D503**: the backend with no window of its own is not the least
/// observable one — its recent calls hang under its row.
#[test]
fn every_member_lists_with_its_backend_and_its_recent_calls() {
    let screen = rendered(&dialog(), AREA);

    assert!(screen.contains("team-lead"), "got:\n{screen}");
    assert!(screen.contains("lead"), "got:\n{screen}");
    assert!(screen.contains("in-process"), "got:\n{screen}");
    assert!(screen.contains("claude"), "got:\n{screen}");
    assert!(screen.contains("read(src/lib.rs)"), "got:\n{screen}");
    assert!(screen.contains("grep(fn spawn)"), "got:\n{screen}");
}

/// A ring longer than the row shows admits what it cut rather than
/// quietly showing the oldest four.
#[test]
fn a_ring_longer_than_the_row_shows_admits_the_cut() {
    let calls: Vec<&str> = vec!["a", "b", "c", "d", "e", "f"];
    let screen =
        rendered(&Team::new(vec![row("w1", MemberBackend::InProcess, &calls)], Vec::new()), AREA);

    assert!(screen.contains("+2 earlier calls"), "got:\n{screen}");
    assert!(screen.contains("\u{23bf} f"), "the newest is shown:\n{screen}");
    assert!(!screen.contains("\u{23bf} a"), "the oldest is cut:\n{screen}");
}

/// A call in the ring is model-written text too, and gets the same guard a
/// task's fields get.
///
/// The `describe` a tool answers with is composed from the arguments the
/// model chose — a path, a pattern, a subject — so a control character in one
/// reaches this row exactly as it reaches a task's. Left alone it is drawn
/// zero-width, which is a call log quietly saying something other than what
/// was called.
#[test]
fn a_control_character_in_a_recent_call_is_shown_rather_than_silently_swallowed() {
    let screen = rendered(
        &Team::new(vec![row("w1", MemberBackend::InProcess, &["grep(a\u{7}\u{8}b)"])], Vec::new()),
        AREA,
    );

    assert_eq!(
        screen.matches(char::REPLACEMENT_CHARACTER).count(),
        2,
        "both are shown rather than swallowed:\n{screen}"
    );
}

/// Enter on a teammate opens Message and Shutdown; the lead's row offers
/// neither, because this session is the lead and `/exit` is its door.
#[test]
fn a_teammate_row_offers_message_and_shutdown_and_the_leads_offers_nothing() {
    let mut dialog = dialog();
    assert_eq!(dialog.selected_member().map(|row| row.name.as_str()), Some("team-lead"));
    assert_eq!(dialog.submit(), None, "the lead's row has nothing to open");
    assert!(!dialog.is_choosing_action());

    dialog.move_selection(1);
    assert_eq!(dialog.submit(), None, "Enter opens the action step");
    assert!(dialog.is_choosing_action());

    let screen = rendered(&dialog, AREA);
    assert!(screen.contains("Message"), "got:\n{screen}");
    assert!(screen.contains("Shutdown"), "got:\n{screen}");

    dialog.move_selection(1);
    assert_eq!(dialog.submit(), Some(Effect::Shutdown("w1".to_owned())));
    assert!(!dialog.is_choosing_action(), "and back to the roster");
}

/// Message takes its text in the dialog's own free-text step, the way the
/// `/plugin` dialog takes a marketplace: nothing about what one teammate
/// says to another rides an engine `question` round trip.
#[test]
fn messaging_a_member_takes_the_text_in_the_dialog_itself() {
    let mut dialog = dialog();
    dialog.move_selection(1);
    dialog.submit();
    assert_eq!(dialog.submit(), None, "Message opens the free-text step");
    assert!(dialog.is_typing());

    type_in(&mut dialog, "status?");
    assert_eq!(dialog.input(), Some("status?"));

    assert_eq!(
        dialog.submit(),
        Some(Effect::Message { to: "w1".to_owned(), text: "status?".to_owned() })
    );
    assert!(!dialog.is_typing());
}

/// A refused spawn line keeps the step and the text: the answer to a
/// mistyped flag is to fix that word.
#[test]
fn a_refused_spawn_line_says_why_and_keeps_what_was_typed() {
    let mut dialog = dialog();
    dialog.move_selection(9);
    dialog.submit();
    type_in(&mut dialog, "w3 --nonesuch");

    assert_eq!(dialog.submit(), None, "nothing is sent");
    assert!(dialog.is_typing(), "and the line is still there to fix");
    assert_eq!(dialog.input(), Some("w3 --nonesuch"));

    let screen = rendered(&dialog, AREA);
    assert!(screen.contains("--nonesuch"), "got:\n{screen}");
}

/// Esc on the free-text step abandons the text without sending it, and
/// leaves the dialog open — `false` from `cancel` is what closes it.
#[test]
fn escaping_the_free_text_step_abandons_it_without_closing_the_dialog() {
    let mut dialog = dialog();
    dialog.move_selection(9);
    dialog.submit();
    type_in(&mut dialog, "w3");

    assert!(dialog.cancel(), "the free-text step consumes Esc");
    assert!(!dialog.is_typing());
    assert_eq!(dialog.input(), None);
    assert!(!dialog.cancel(), "and the next Esc closes the dialog");
}

/// Backspace edits the free-text step and nothing else.
#[test]
fn backspace_takes_a_character_off_the_typed_line() {
    let mut dialog = dialog();
    dialog.backspace();
    dialog.push('x');
    assert_eq!(dialog.input(), None, "the list step has no line to edit");

    dialog.move_selection(9);
    dialog.submit();
    type_in(&mut dialog, "w3x");
    dialog.backspace();

    assert_eq!(dialog.input(), Some("w3"));
}

/// A poll refresh keeps the cursor on the same position rather than
/// resetting it, and reclamps when a shutdown shrank the roster.
#[test]
fn refreshing_keeps_the_cursor_where_it_was_and_reclamps_a_shrink() {
    let mut dialog = dialog();
    dialog.move_selection(1);
    dialog.refresh(
        vec![
            lead(),
            row("w1", MemberBackend::InProcess, &["write(src/main.rs)"]),
            row("w2", MemberBackend::Claude, &[]),
        ],
        Vec::new(),
    );
    assert_eq!(dialog.selected_member().map(|row| row.name.as_str()), Some("w1"));
    assert_eq!(
        dialog.selected_member().map(|row| row.recent.len()),
        Some(1),
        "and the ring is the fresh one"
    );

    dialog.move_selection(2);
    dialog.refresh(vec![lead()], Vec::new());
    assert!(dialog.selected_member().is_none(), "the cursor reclamps onto the Spawn row");
}

/// A poll that found the same roster changed nothing, and says so — which
/// is what keeps an open dialog from repainting the screen on every one of
/// the ticks it polls on.
#[test]
fn a_refresh_that_found_the_same_roster_reports_nothing_moved() {
    let mut dialog = dialog();

    assert!(
        !dialog.refresh(
            vec![
                lead(),
                row("w1", MemberBackend::InProcess, &["read(src/lib.rs)", "grep(fn spawn)"],),
                row("w2", MemberBackend::Claude, &[]),
            ],
            Vec::new(),
        ),
        "an identical poll is not a reason to redraw"
    );
    assert!(
        dialog.refresh(
            vec![
                lead(),
                row("w1", MemberBackend::InProcess, &["write(src/main.rs)"]),
                row("w2", MemberBackend::Claude, &[]),
            ],
            Vec::new(),
        ),
        "a ring that moved is"
    );
}

/// **The action step is about a member, not about a row index.** The
/// roster is re-polled on every tick, so a teammate retiring or spawning
/// mid-decision moves the rows under the cursor — and an Enter that
/// resolved by index would shut down whoever slid into that slot.
#[test]
fn an_action_chosen_for_one_member_still_names_it_after_the_roster_moved() {
    let mut dialog = dialog();
    dialog.move_selection(1);
    assert_eq!(dialog.submit(), None, "Enter opens w1's actions");
    assert!(dialog.is_choosing_action());

    // w0 joined the team while the action menu was up, so w1 is no longer
    // the row the cursor's old index named.
    dialog.refresh(
        vec![
            lead(),
            row("w0", MemberBackend::InProcess, &[]),
            row("w1", MemberBackend::InProcess, &[]),
            row("w2", MemberBackend::Claude, &[]),
        ],
        Vec::new(),
    );
    assert!(dialog.is_choosing_action(), "the step is still w1's");
    let screen = rendered(&dialog, AREA);
    assert!(screen.contains("w1"), "and says so:\n{screen}");

    dialog.move_selection(1);

    assert_eq!(
        dialog.submit(),
        Some(Effect::Shutdown("w1".to_owned())),
        "the member Enter was pressed for, not the one at that index now"
    );
}

/// And when that member is the one that left, the step drops rather than
/// going on offering Shutdown for a teammate that has shut down.
#[test]
fn an_action_step_whose_member_left_the_roster_drops_back_to_it() {
    let mut dialog = dialog();
    dialog.move_selection(1);
    dialog.submit();
    assert!(dialog.is_choosing_action());

    assert!(
        dialog.refresh(vec![lead(), row("w2", MemberBackend::Claude, &[])], Vec::new()),
        "a dropped step is something moved"
    );

    assert!(!dialog.is_choosing_action(), "and back to the roster");
    // The cursor stayed where it was, so the next Enter opens the actions
    // of whoever is under it now — chosen by a person looking at that row,
    // which is the whole difference.
    assert_eq!(dialog.submit(), None);
    dialog.move_selection(1);
    assert_eq!(dialog.submit(), Some(Effect::Shutdown("w2".to_owned())));
}

/// The word on a row is serde's own wire spelling of the backend — which
/// is also the word a person would type after `--backend` to ask for
/// another one like it.
///
/// Driven off the engine's own [`ganja_core::teammate::BACKENDS`] rather
/// than a list written out here, so a seventh surface joins this assertion
/// by existing. A hand-written list is exactly how this test came to cover
/// three arms of six.
#[test]
fn the_backend_label_is_the_wires_own_spelling() {
    for name in ganja_core::teammate::BACKENDS {
        let backend =
            ganja_core::teammate::parse_backend(name).expect("a value the grammar lists parses");

        assert_eq!(
            serde_json::to_value(backend).expect("a backend serializes"),
            serde_json::Value::String(super::backend_label(backend).to_owned()),
            "the row and the wire must spell {name} the same"
        );
        // And the row spells it the way the argument does, which is the
        // half a person acts on: the word they read is the word they type.
        assert_eq!(super::backend_label(backend), name);
    }
}

/// The input step's prompt and the grammar a refusal names are one
/// constant, so the dialog cannot teach a spelling `team_spawn` refuses.
#[test]
fn the_spawn_prompt_shows_the_grammar_the_refusal_names() {
    let mut dialog = dialog();
    dialog.move_selection(9);
    dialog.submit();

    let screen = rendered(&dialog, AREA);
    // The dialog is narrower than the whole grammar, so what the screen
    // shows is its head; the tie to the refusal is the shared constant.
    assert!(screen.contains(&command::SPAWN_GRAMMAR[..40]), "got:\n{screen}");
    assert!(
        command::team_spawn("")
            .expect_err("a nameless spawn is refused")
            .contains(command::SPAWN_GRAMMAR),
        "and the refusal names the same grammar"
    );
}

/// The command grammar is the dialog's grammar, so a `/teammate` line and the
/// dialog's own step cannot mean two different things.
#[test]
fn a_typed_team_line_and_the_dialogs_step_build_the_same_request() {
    let Some(command::Team::Spawn(line)) =
        command::team("/teammate spawn w3 --agent explore --backend claude go")
    else {
        panic!("`/teammate spawn` should parse");
    };

    assert_eq!(
        spawn_request(&line),
        spawn_through_the_dialog("w3 --agent explore --backend claude go")
    );
}

/// The projection a caller polling the registry hands in, and the one
/// ordering the dialog promises: the lead first, because it is the row a
/// person looks for to know which session they are in.
#[test]
fn the_lead_is_the_first_row_however_the_registry_ordered_it() {
    let view = TeamView {
        team: "session-abcd1234".to_owned(),
        lead: "team-lead".to_owned(),
        members: vec![
            MemberView {
                name: "w1".to_owned(),
                agent_id: "w1@session-abcd1234".to_owned(),
                backend: MemberBackend::Claude,
                color: Some("blue".to_owned()),
                is_lead: false,
                recent_calls: vec!["read(src/lib.rs)".to_owned()],
            },
            MemberView {
                name: "team-lead".to_owned(),
                agent_id: "team-lead@session-abcd1234".to_owned(),
                backend: MemberBackend::InProcess,
                color: None,
                is_lead: true,
                recent_calls: Vec::new(),
            },
        ],
    };

    let projected = rows(&view);

    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].name, "team-lead");
    assert!(projected[0].is_lead);
    assert_eq!(projected[1].name, "w1");
    assert_eq!(projected[1].color.as_deref(), Some("blue"));
    assert_eq!(projected[1].recent, vec!["read(src/lib.rs)".to_owned()]);
}

/// The Tasks section draws the team's shared list under the roster: which
/// task, where it is, who holds it, what it waits on and what it is.
#[test]
fn the_tasks_section_lists_every_task_with_its_status_owner_and_blockers() {
    let mut dialog = dialog();
    assert!(dialog.refresh(members(), tasks()), "a fresh list repaints");

    let screen = rendered(&dialog, Rect::new(0, 0, 76, 40));

    assert!(screen.contains("tasks"), "the section is headed:\n{screen}");
    assert!(screen.contains("Wire the parser"), "got:\n{screen}");
    assert!(screen.contains("in_progress"), "got:\n{screen}");
    assert!(screen.contains("completed"), "got:\n{screen}");
    assert!(screen.contains("unowned"), "the unclaimed task says so:\n{screen}");
    assert!(screen.contains("(blocked by 2)"), "got:\n{screen}");
}

/// The list is drawn in the order it arrived — the store's own lowest-id
/// first, which is the order `task_list` answers a model with. Two
/// renderings of one listing must not disagree about which task is next.
#[test]
fn the_tasks_section_keeps_the_order_the_list_arrived_in() {
    let mut dialog = dialog();
    dialog.refresh(members(), tasks());

    let screen = rendered(&dialog, Rect::new(0, 0, 76, 40));
    let position =
        |needle: &str| screen.find(needle).unwrap_or_else(|| panic!("{needle} is drawn"));

    assert!(position("Read the plan") < position("Wire the parser"));
    assert!(position("Wire the parser") < position("Draw the section"));
}

/// The plan's third risk, drawn: a `claude` member runs its own task store
/// and the foreign CLIs hold no ganja tools at all, so a section under a
/// roster holding one names it rather than letting the list read as
/// everybody's.
#[test]
fn the_tasks_section_names_the_members_that_cannot_see_the_list() {
    let mut dialog = dialog();
    dialog.refresh(members(), tasks());

    let screen = rendered(&dialog, Rect::new(0, 0, 76, 40));

    assert!(screen.contains("not visible to w2"), "the claude member is named:\n{screen}");
    assert!(
        !screen.contains("not visible to w1"),
        "the in-process member reads the same list:\n{screen}"
    );
}

/// And says nothing at all where every member shares the list: a standing
/// disclaimer under a roster it is not true of would be read past.
#[test]
fn a_roster_that_all_shares_the_list_draws_no_such_line() {
    let dialog = Team::new(
        vec![
            lead(),
            row("w1", MemberBackend::InProcess, &[]),
            row("w2", MemberBackend::Ganja, &[]),
        ],
        tasks(),
    );

    let screen = rendered(&dialog, Rect::new(0, 0, 76, 40));

    assert!(screen.contains("Wire the parser"), "the list is drawn:\n{screen}");
    assert!(!screen.contains("not visible to"), "and nothing is disclaimed:\n{screen}");
}

/// An empty list draws no section at all — no heading over nothing.
#[test]
fn a_team_that_has_filed_no_task_draws_no_tasks_section() {
    let screen = rendered(&dialog(), AREA);

    // The heading as a whole line rather than as a word anywhere on screen:
    // a member named `tasks` — or a ring entry mentioning one — is not this
    // section, and a test that could not tell them apart would redden for
    // the wrong reason.
    assert!(!screen.lines().any(heading), "no heading over nothing:\n{screen}");
    assert!(!screen.contains(super::UNOWNED), "and nothing under it:\n{screen}");
}

/// The window onto the list is the head of it: nothing under the Spawn row
/// is selectable, so the scroll never travels down to these lines and a list
/// longer than the rows left under the roster is cut at the bottom with no
/// marker. The roster it hangs under stays on screen however long the list
/// grows, which is what the placement is for.
#[test]
fn a_task_list_longer_than_the_window_is_cut_and_leaves_the_roster_standing() {
    let many: Vec<Summary> = (1..=30)
        .map(|index| task(&index.to_string(), Status::Pending, "", &format!("task {index}"), &[]))
        .collect();
    let screen = rendered(&Team::new(members(), many), AREA);

    assert!(screen.contains("team-lead"), "the roster stays on screen:\n{screen}");
    assert!(screen.contains(super::TASKS), "the section is drawn:\n{screen}");
    assert!(screen.contains("task 1"), "from the head of the list:\n{screen}");
    assert!(!screen.contains("task 30"), "and the tail is simply cut:\n{screen}");
}

/// A task's text is somebody else's, and the frame is not what a control
/// character in it costs: ratatui skips a zero-width cell, so an unguarded
/// newline is swallowed and the words either side of it are drawn joined.
/// Both halves are pinned — the row still occupies one line, and both the
/// characters that would have vanished, in the subject and in the blocker id
/// beside it, are on screen.
#[test]
fn a_newline_in_a_subject_is_shown_rather_than_silently_swallowed() {
    let clean =
        rendered(&Team::new(members(), vec![task("1", Status::Pending, "", "ab", &["cd"])]), AREA);
    let dirty = rendered(
        &Team::new(members(), vec![task("1", Status::Pending, "", "a\nb", &["c\nd"])]),
        AREA,
    );

    assert_eq!(dirty.lines().count(), clean.lines().count(), "the frame holds:\n{dirty}");
    assert_eq!(
        dirty.matches(char::REPLACEMENT_CHARACTER).count(),
        2,
        "and both are shown rather than swallowed:\n{dirty}"
    );
}

/// A line with room for everything says everything, in the order it is
/// composed: the columns, the subject, then what the task waits on.
///
/// The baseline the two cases below are cuts of — a rule about what gives way
/// first is only a rule if the untouched line is pinned too.
#[test]
fn a_task_line_with_room_for_all_of_it_keeps_its_subject_and_its_blockers() {
    let screen = rendered(
        &Team::new(members(), vec![task("1", Status::Pending, "", "Draw it", &["2"])]),
        Rect::new(0, 0, 80, 30),
    );

    assert_eq!(
        task_line(&screen, "Draw it"),
        "1  pending  unowned  Draw it  (blocked by 2)",
        "got:\n{screen}"
    );
}

/// What a task waits on is never cut part-way: the subject gives way first,
/// and the whole suffix survives beside whatever is left of it.
///
/// `(blocked by 1` is not a shorter way of saying `(blocked by 12, 13)` — it
/// is a sentence about a different task, and a reader has no way to tell the
/// two apart on the row. So the cut is taken where a cut is legible.
#[test]
fn a_blocked_line_too_long_for_the_row_gives_up_the_subject_before_the_suffix() {
    let subject = "wire the parser and everything under it".repeat(3);
    let screen = rendered(
        &Team::new(members(), vec![task("1", Status::Pending, "", &subject, &["2"])]),
        Rect::new(0, 0, 80, 30),
    );
    let line = task_line(&screen, "blocked by");

    assert!(line.ends_with("(blocked by 2)"), "the suffix is whole:\n{screen}");
    assert!(line.starts_with("1  pending  unowned  wire the parser"), "got:\n{screen}");
    assert!(!screen.contains(&subject), "and the subject is what was cut:\n{screen}");
}

/// And where the suffix cannot fit beside even one column of subject it is
/// dropped **whole** rather than shown as a fragment: a row saying what the
/// task is beats a row saying half of what it waits on, and `task_get`
/// answers the rest either way.
#[test]
fn a_blocked_suffix_with_no_room_beside_a_subject_is_dropped_rather_than_cut() {
    let screen = rendered(
        &Team::new(members(), vec![task("1", Status::Pending, "", "fix it", &["2"])]),
        // 34 columns inside the border: the id, status and owner columns take
        // 23 of them and the suffix wants 16, so there is no subject left to
        // stand beside it.
        Rect::new(0, 0, 40, 30),
    );

    // The whole line rather than a missing word, because what a cut leaves
    // behind is `  (b` as readily as `  (blocked by` — an assertion naming one
    // fragment would pass on every other one.
    assert_eq!(task_line(&screen, "fix it"), "1  pending  unowned  fix it", "got:\n{screen}");
}

/// And "one column of room" is not "one column kept": a cut always yields a
/// whole grapheme cluster, so one column of room buys a two-column glyph and
/// the suffix composed beside it overruns the row — where the `Paragraph`
/// cuts off exactly the fragment the rule forbids.
///
/// 40 columns inside the border, of which the id, status and owner columns
/// take 23 and the suffix wants 16, leaves `room == 1` — and a subject opening
/// on an East Asian glyph cannot be cut to it.
#[test]
fn a_blocked_suffix_beside_a_wide_glyph_too_big_for_its_room_is_dropped_too() {
    let screen = rendered(
        &Team::new(
            members(),
            vec![task("1", Status::Pending, "", "\u{4f5c}\u{696d}\u{3059}\u{308b}", &["2"])],
        ),
        Rect::new(0, 0, 46, 30),
    );
    // By a column the cut cannot reach: the subject itself is what is in
    // question, so it cannot also be how the row is found.
    let line = task_line(&screen, super::UNOWNED);

    assert!(!line.contains("(blocked by"), "no fragment of the suffix survives:\n{screen}");
    // Cells rather than [`unicode_width`], for [`column_of`]'s reason: a
    // two-column glyph is one symbol plus the space beside it here, so
    // counting characters counts columns.
    assert!(line.chars().count() <= 40, "and the row still fits the box:\n{screen}");
}

/// A task line with no blockers at all is still cut inside the box it is
/// drawn in.
#[test]
fn a_single_over_wide_task_line_is_cut_within_the_dialog() {
    let subject = "wire the parser ".repeat(20);
    let screen = rendered(
        &Team::new(members(), vec![task("1", Status::Pending, "", &subject, &[])]),
        Rect::new(0, 0, 40, 30),
    );
    // Found by a column the cut cannot reach, since what the cut does to the
    // subject is exactly what a subject-shaped needle would be looking for.
    let line = task_line(&screen, super::UNOWNED);

    // The columns inside a 40-column area's border, which is what the row was
    // laid out against; the two spaces the row opens with are trimmed off the
    // measured content, so this is a ceiling rather than the exact width.
    assert!(line.width() <= 34, "{} columns is too wide:\n{screen}", line.width());
    // And the row itself, whole: the ceiling above would let an off-by-one
    // through, and what the cut kept is the thing this test is about.
    assert_eq!(line, "1  pending  unowned  wire the pa", "got:\n{screen}");
    assert!(!screen.contains(&subject), "and the tail of it is gone:\n{screen}");
    assert!(
        screen
            .lines()
            .filter(|line| line.contains('\u{2502}'))
            .all(|line| line.trim_end().ends_with('\u{2502}')),
        "and the box it overran is still closed:\n{screen}"
    );
}

/// The columns are measured in display width, so they must be padded in it
/// too: a name one East Asian glyph wide is two columns, and padding it by
/// `char` count pushes everything after it out of line.
#[test]
fn a_wide_glyph_in_a_task_column_leaves_the_next_one_where_it_was() {
    let screen = rendered(
        &Team::new(
            members(),
            vec![
                task("1", Status::Pending, "w1", "alpha", &[]),
                // Three glyphs, six columns — the widest owner, so it is what
                // the column is sized to.
                task("2", Status::Pending, "\u{4f5c}\u{696d}\u{8005}", "beta", &[]),
            ],
        ),
        Rect::new(0, 0, 80, 30),
    );

    assert_eq!(
        column_of(&screen, "alpha"),
        column_of(&screen, "beta"),
        "both subjects start in the same column:\n{screen}"
    );
}

/// The same rule on the roster above it, which had the same bug: a member
/// name holding a wide glyph must not move the surface column beside it.
#[test]
fn a_wide_glyph_in_a_member_name_leaves_the_surface_column_where_it_was() {
    let screen = rendered(
        &Team::new(
            vec![
                row("w1", MemberBackend::Ganja, &[]),
                row("\u{4f5c}\u{696d}\u{8005}", MemberBackend::Claude, &[]),
            ],
            Vec::new(),
        ),
        Rect::new(0, 0, 80, 30),
    );

    assert_eq!(
        column_of(&screen, "ganja"),
        column_of(&screen, "claude"),
        "both surfaces start in the same column:\n{screen}"
    );
}

/// The section is data, not a row: the cursor still walks the members and
/// the Spawn row and nothing else, however long the list is.
#[test]
fn the_tasks_section_takes_no_cursor_position() {
    let mut dialog = dialog();
    dialog.refresh(members(), tasks());

    // Three members, then the Spawn row: four positions, and the fourth is
    // still the last however many tasks hang under it.
    dialog.move_selection(3);
    assert!(dialog.selected_member().is_none(), "the Spawn row is last");
    dialog.move_selection(1);
    assert!(dialog.selected_member().is_none(), "and nothing is past it");
    assert_eq!(dialog.submit(), None, "Enter there still opens the spawn step");
    assert!(dialog.is_typing());
}

/// A list that did not move repaints nothing, the roster's own rule: a
/// dialog left open would otherwise redraw at frame rate for a list nobody
/// touched.
#[test]
fn a_task_list_that_did_not_move_is_not_a_repaint() {
    let mut dialog = dialog();
    assert!(dialog.refresh(members(), tasks()), "the first list is news");
    assert!(!dialog.refresh(members(), tasks()), "the same list is not");

    let mut moved = tasks();
    moved[2].owner = "w1".to_owned();
    assert!(dialog.refresh(members(), moved), "a claim is news again");
}

#[test]
fn a_team_with_nobody_in_it_says_so_and_still_offers_a_spawn() {
    let dialog = Team::new(Vec::new(), Vec::new());
    let screen = rendered(&dialog, AREA);

    assert!(dialog.selected_member().is_none());
    assert!(screen.contains("no team members"), "got:\n{screen}");
    assert!(screen.contains("Spawn teammate"), "got:\n{screen}");
}

#[test]
fn a_row_too_wide_for_the_column_is_cut_rather_than_wrapped() {
    let long = "very long call ".repeat(20);
    let dialog =
        Team::new(vec![row(&"w".repeat(90), MemberBackend::InProcess, &[long.as_str()])], tasks());

    for line in rendered(&dialog, Rect::new(0, 0, 60, 20)).lines() {
        assert!(line.chars().count() <= 60, "a row must not overflow the dialog: {line:?}");
    }
}

#[test]
fn a_tiny_area_draws_without_panicking() {
    for (width, height) in [(1, 1), (3, 2), (8, 4)] {
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);

        dialog().render(area, &mut buffer, &Theme::default());
    }
}

#[test]
fn a_zero_area_draws_nothing_and_does_not_panic() {
    let screen = rendered(&dialog(), Rect::new(0, 0, 0, 0));

    assert!(screen.is_empty(), "a zero area has no cell to hold: {screen}");
}
