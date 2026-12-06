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
