//! The Reload action rereads the checkout under isolated config and data homes.

use std::fs;
use std::sync::Arc;

use ganja_core::provider::{FakeProvider, fake};
use ganja_core::{Config, Engine};
use ganja_tui::app::App;
use ganja_tui::event::AppEvent;
use ganja_tui::theme::Themes;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

#[tokio::test]
async fn reloading_reports_a_disabled_project_hook_without_installing_it() {
    let home = tempfile::tempdir().expect("temporary home");
    let root = home.path().join("checkout");
    fs::create_dir_all(root.join(".git")).expect("temporary checkout");
    // SAFETY: this is the only test in a current-thread test binary. No workers have started.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("GANJA_CONFIG_HOME", home.path().join("config"));
        std::env::set_var("XDG_CONFIG_HOME", home.path().join("xdg-config"));
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
        std::env::remove_var("GANJA_CONFIG");
    }
    let engine = Engine::new(
        Arc::new(FakeProvider::default()),
        fake::MODEL,
        Arc::new(ganja_tool::Registry::new(Vec::new())),
        ganja_permission::Permissions::default(),
    );
    let mut app = App::new(engine, None, Themes::builtin()).with_cwd(&root).with_root(&root);
    let file = root.join("ganja.toml");
    fs::write(&file, "[hooks]\nSessionStart = []\n").expect("write new checkout settings");
    let single = reload_screen(&mut app, 320).await;
    assert!(Config::load(&root).expect("load checkout settings").hooks.is_empty());
    assert!(single.contains("ganja.toml: hooks"), "reload must name the file and key:\n{single}");

    fs::write(&file, "shell = 'unused'\n[hooks]\nSessionStart = []\n")
        .expect("add another disabled setting");
    let narrow = reload_screen(&mut app, 48).await;
    assert!(narrow.contains("2 project entries"), "count must survive clipping:\n{narrow}");

    fs::write(&file, "").expect("clear checkout settings");
    let cleared = reload_screen(&mut app, 320).await;
    assert!(
        !cleared.contains("project entries") && !cleared.contains("ganja.toml: hooks"),
        "old notice was retained:\n{cleared}"
    );
}

async fn reload_screen(app: &mut App, width: u16) -> String {
    let key = |code| AppEvent::Term(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    for ch in "/plugin".chars() {
        app.handle(key(KeyCode::Char(ch))).await.expect("type the plugin command");
    }
    for code in [KeyCode::Enter, KeyCode::Down, KeyCode::Down, KeyCode::Enter, KeyCode::Esc] {
        app.handle(key(code)).await.expect("reload and close the plugin dialog");
    }
    let mut terminal = Terminal::new(TestBackend::new(width, 40)).expect("test terminal");
    app.draw(&mut terminal).expect("draw the reload result");
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}
