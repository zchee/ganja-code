//! Compare the bytes passed as one argument to the shell's `printf` builtin
//! with the same fixed expectations used to check the private command view.

#![cfg(unix)]

use std::process::Command;

#[path = "shell_differential/cases.rs"]
mod cases;

#[test]
fn both_shells_preserve_the_expected_argument_bytes() {
    let home = tempfile::tempdir().expect("create empty shell home");
    let mut differences = Vec::new();
    for (shell, options) in
        [("/bin/bash", &["--noprofile", "--norc"][..]), ("/bin/zsh", &["-f"][..])]
    {
        for &(word, bash, zsh) in cases::WORDS {
            let expected = if shell == "/bin/zsh" { zsh } else { bash };
            let output = Command::new(shell)
                .args(options)
                .arg("-c")
                .arg(format!("printf '%s\\0' {word}"))
                .env_clear()
                .env("HOME", home.path())
                .env("ZDOTDIR", home.path())
                .env("PATH", home.path())
                .env("LC_ALL", "C")
                .current_dir(home.path())
                .output()
                .expect("run fixed shell fixture");
            assert!(
                output.status.success(),
                "{shell}: {word:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let want = [expected.as_bytes(), b"\0"].concat();
            if output.stdout != want {
                differences.push((shell, word, output.stdout, want));
            }
        }
    }
    assert!(differences.is_empty(), "argument differences: {differences:?}");
}

/// The shells a command may run under: the bash `default_shell` resolves and
/// `/bin/zsh`, each with its startup files kept out.
fn shells() -> Vec<(&'static str, &'static [&'static str])> {
    let bash = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|path| std::path::Path::new(path).exists())
        .map(|path| (path, &["--noprofile", "--norc"][..]));
    let zsh = std::path::Path::new("/bin/zsh").exists().then_some(("/bin/zsh", &["-f"][..]));

    bash.into_iter().chain(zsh).collect()
}

/// Programs that only log their own name, and wrappers that log theirs and
/// then run what they were handed, skipping options and assignments.
const STUBS: &[&str] = &["first", "second", "third"];
const WRAPPER_STUBS: &[&str] = &["nohup", "env", "nice", "stdbuf", "noglob"];

/// A directory of stubs and the log they write to.
fn stub_directory() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("create stub directory");
    let log = "printf '%s\\n' \"${0##*/}\" >> \"$STUB_LOG\"\n";
    let run = "while [ $# -gt 0 ]; do case $1 in -*|*=*) shift ;; *) break ;; esac; done\n\
               exec \"$@\"\n";
    for (names, body) in [(STUBS, log.to_owned()), (WRAPPER_STUBS, format!("{log}{run}"))] {
        for name in names {
            let path = directory.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write stub");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("make stub executable");
        }
    }

    directory
}

/// The programs `command` starts in `shell`, by the names their stubs log.
fn started(shell: &str, options: &[&str], command: &str, stubs: &std::path::Path) -> Vec<String> {
    let home = tempfile::tempdir().expect("create empty shell home");
    let log = home.path().join("started");
    std::fs::write(home.path().join("input"), "").expect("write input fixture");
    let output = Command::new(shell)
        .args(options)
        .arg("-c")
        .arg(command)
        .env_clear()
        .env("HOME", home.path())
        .env("ZDOTDIR", home.path())
        .env("PATH", stubs)
        .env("LC_ALL", "C")
        .env("STUB_LOG", &log)
        .current_dir(home.path())
        .output()
        .expect("run shell fixture");
    assert!(
        output.status.success(),
        "{shell}: {command:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // No log means no stub ran; any other failure to read it is a lost log,
    // which must not read as "nothing started".
    match std::fs::read_to_string(&log) {
        Ok(logged) => logged.lines().map(str::to_owned).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{shell}: {command:?}: the stub log could not be read: {error}"),
    }
}

/// Whether a deny on `program`'s name refuses `command`.
fn refused_by_name(command: &str, program: &str) -> bool {
    let mut permissions = ganja_permission::Permissions::default();
    permissions.set_baseline(vec![ganja_permission::permission::Rule {
        permission: "bash".to_owned(),
        pattern: format!("{program} *"),
        action: ganja_permission::Action::Deny,
    }]);

    permissions.gate("bash", &serde_json::json!({ "command": command })).action
        == ganja_permission::Decision::Deny
}

/// What a blanket allow makes of `command`: Allow for an inert call, Ask for
/// one the view cannot prove inert.
fn under_a_blanket_allow(command: &str) -> ganja_permission::Decision {
    let mut permissions = ganja_permission::Permissions::default();
    permissions.set_baseline(vec![ganja_permission::permission::Rule {
        permission: "bash".to_owned(),
        pattern: "*".to_owned(),
        action: ganja_permission::Action::Allow,
    }]);

    permissions.gate("bash", &serde_json::json!({ "command": command })).action
}

/// Runs every case in every shell and collects each started program that a
/// deny on its own name would not have refused.
fn unjudged(cases: &[&str]) -> Vec<(String, String, String)> {
    let stubs = stub_directory();
    let mut missed = Vec::new();
    for (shell, options) in shells() {
        for command in cases {
            // Every case in both corpora starts at least one stub, so an empty
            // log is a broken fixture, not a pass.
            let programs = started(shell, options, command, stubs.path());
            assert!(!programs.is_empty(), "{shell}: {command:?} started nothing");
            for program in programs {
                if !refused_by_name(command, &program) {
                    missed.push((shell.to_owned(), (*command).to_owned(), program));
                }
            }
        }
    }

    missed
}

#[test]
fn the_inert_corpus_starts_only_judged_programs_in_both_shells() {
    for command in INERT {
        assert_eq!(under_a_blanket_allow(command), ganja_permission::Decision::Allow, "{command}");
    }

    let missed = unjudged(INERT);
    assert!(missed.is_empty(), "programs started but not judged: {missed:?}");
}

#[test]
fn non_inert_cases_outside_the_blind_classes_start_only_judged_programs() {
    for command in NOT_INERT {
        assert_eq!(under_a_blanket_allow(command), ganja_permission::Decision::Ask, "{command}");
    }

    let missed = unjudged(NOT_INERT);
    assert!(missed.is_empty(), "programs started but not judged: {missed:?}");
}

/// Calls the command view treats as inert, run by both shells with stub
/// programs on the path.
const INERT: &[&str] = &[
    "first",
    "first a b",
    "'first' a",
    r#"first "a b" 'c|d'"#,
    "first && second",
    "first; second",
    "first || second",
    "first | second 2>&1",
    "first > output",
    "first < input",
    "first 'α' | second; third",
    "true && first",
    "false || second",
    "(first)",
    "first | (second)",
];

/// Calls the command view does not treat as inert, outside the classes whose
/// programs no parse can see (names from expansions, strings handed to
/// another interpreter, programs another program starts).
const NOT_INERT: &[&str] = &[
    "nohup first a",
    "env A=b first",
    "nice first",
    "stdbuf -oL first",
    "noglob first",
    "command first",
    "exec first",
    r#"true "$(first)""#,
    "true `second`",
    "{ first; }",
    "if true; then first; fi",
    "for x in a; do second; done",
    "export A=b; first",
    "A=b first",
    "first $HOME",
    "first *",
    "time first",
    "! first || second",
];
