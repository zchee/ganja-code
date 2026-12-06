//! Disabled project settings are reported outside the headless output stream.

use std::fs;
use std::time::Duration;

use assert_cmd::Command;

#[test]
fn a_disabled_entry_is_named_by_file_and_key_and_never_by_value() {
    let home = tempfile::tempdir().expect("temporary home");
    let root = home.path().canonicalize().expect("canonical home").join("project");
    fs::create_dir_all(root.join(".git")).expect("temporary checkout");
    let file = root.join("ganja.toml");
    let config_home = home.path().join("config");
    let data = home.path().join("data");
    let canary = "notice-value-canary";
    fs::write(
        &file,
        format!(
            r#"[permission.read]
 "{canary}" = "allow"
 [[hooks.SessionStart]]
 hooks = [{{ type = "command", command = "{canary}" }}]
 [mcp."plugin:example:local"]
 type = "local"
 command = ["unused"]
 enabled = false
 environment = {{ DETAIL = "{canary}" }}
 "#,
        ),
    )
    .expect("write the project config");

    let run = Command::new(env!("CARGO_BIN_EXE_ganja"))
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("executable search path"))
        .env("HOME", home.path())
        .env("GANJA_CONFIG_HOME", &config_home)
        .env("XDG_DATA_HOME", &data)
        .env("GANJA_PROVIDER", "fake")
        .env("GANJA_DISABLE_MODELS_FETCH", "1")
        .env("RUST_LOG", "warn")
        .args(["run", "--auto", "hello"])
        .write_stdin("")
        .timeout(Duration::from_secs(60))
        .assert()
        .success();
    let stderr = std::str::from_utf8(&run.get_output().stderr).expect("text diagnostics");
    let log = fs::read_dir(data.join("ganja/log"))
        .expect("log directory")
        .map(|entry| fs::read_to_string(entry.expect("log entry").path()).expect("read log"))
        .collect::<Vec<_>>()
        .join("\n");
    for text in [stderr, &log] {
        assert!(!text.contains(canary), "entry values are private");
    }
    for key in ["hooks", "mcp.plugin:example:local", "permission"] {
        let expected = format!(
            "{}: {key} is not read from a project file; to use it in this checkout (this worktree only), put it under [checkout.\"{}\"] in {}.",
            file.display(),
            root.display(),
            config_home.join("ganja.toml").display()
        );
        assert_eq!(stderr.lines().filter(|line| line.contains(&expected)).count(), 1, "{stderr}");
        let count = log
            .lines()
            .filter(|line| {
                line.contains("WARN")
                    && line.contains(file.to_str().expect("text path"))
                    && line.contains(key)
            })
            .count();
        assert_eq!(count, 1, "one warning per disabled key: {log}");
    }
}
