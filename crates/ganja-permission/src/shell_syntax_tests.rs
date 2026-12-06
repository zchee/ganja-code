use super::ShellView;

#[path = "../tests/shell_differential/cases.rs"]
mod cases;

#[test]
fn the_view_keeps_the_argument_bytes_checked_by_the_real_shells() {
    for &(word, bash, zsh) in cases::WORDS {
        let source = format!("printf '%s\\0' {word}");
        let view = ShellView::parse(&source);
        assert_eq!(view.commands.len(), 1, "{word:?}");
        let actual: Vec<_> = view.commands[0].deny_word_candidates().collect();
        let mut expected = vec![vec!["printf", "%s\\0", bash]];
        if bash != zsh {
            assert!(!view.inspectable, "{word:?}");
            expected.push(vec!["printf", "%s\\0", zsh]);
        }
        assert_eq!(actual, expected, "{word:?}");
    }
}

#[test]
fn incomplete_input_keeps_the_commands_available_for_denials() {
    let view = ShellView::parse("first | second &&");
    assert!(!view.inspectable);
    let actual: Vec<_> = view.commands.iter().map(|c| (c.text, c.name)).collect();
    assert_eq!(actual, [("first", Some("first")), ("second", Some("second"))]);
}

#[test]
fn an_incomplete_parse_is_not_inspectable() {
    for source in [")", "(printf ok"] {
        assert!(!ShellView::parse(source).inspectable, "{source:?}");
    }
    assert!(super::ShellView::parse("printf 'ok'").inspectable);
}

#[test]
fn only_shell_blanks_may_separate_leaf_tokens() {
    for source in ["first\u{b}second", "first \\ x", "first \\\nx", "first\r", "\u{c}first"] {
        assert!(!super::ShellView::parse(source).inspectable, "{source:?}");
    }
    assert!(super::ShellView::parse("  first\tsecond\n").inspectable);
}

#[test]
fn only_supported_statement_and_redirect_shapes_are_inspectable() {
    for source in [
        "> output",
        "first > out extra",
        "(first) > out",
        "{ first; } > out",
        "first <<EOF | second\nliteral\nEOF\n",
        "first | second &&",
        "! first",
        "[[ -n x ]]",
        "if true; then first; fi",
        "while false; do first; done",
        "for x in x; do first; done",
        "first >& path",
        "first <& path",
        "first <<< literal",
        "first (second)",
    ] {
        assert!(!super::ShellView::parse(source).inspectable, "{source:?}");
    }
    for source in ["first < input", "first > output", "first >> output", "first 2>&1", "first <&0"]
    {
        assert!(super::ShellView::parse(source).inspectable, "{source:?}");
    }
}

#[test]
fn each_simple_command_retains_its_complete_source_span() {
    let view = super::ShellView::parse("first 'α' | second 2>&1; > output");
    let actual: Vec<_> = view.commands.iter().map(|c| (c.text, c.name)).collect();
    assert_eq!(
        actual,
        [("first 'α'", Some("first")), ("second 2>&1", Some("second")), ("> output", None)]
    );
}

#[test]
fn a_deny_rule_reaches_through_a_wrapper() {
    let view = ShellView::parse("nohup first --flag KEY=value 'two words'");
    assert!(!view.inspectable);
    let suffixes: Vec<_> =
        view.commands[0].wrapper_suffixes().map(|words| words.join(" ")).collect();
    assert_eq!(suffixes, ["first --flag KEY=value two words", "two words"]);
    assert_eq!(ShellView::parse("first second").commands[0].wrapper_suffixes().count(), 0);
}

#[test]
fn a_state_change_prevents_a_literal_sequence_from_being_inert() {
    assert!(ShellView::parse("true; printf ok").inspectable);
    let view = ShellView::parse("set -f; printf ok");
    assert!(!view.inspectable);
    assert!(view.commands.iter().any(|command| command.words == ["printf", "ok"]));
}

#[test]
fn assigning_formatted_output_is_not_inert() {
    for name in ["printf", "print"] {
        assert!(ShellView::parse(&format!("{name} ok")).inspectable, "{name}");
        assert!(!ShellView::parse(&format!("{name} -v result ok")).inspectable, "{name}");
    }
}

#[test]
fn a_trap_is_not_inert() {
    assert!(!ShellView::parse("trap '' INT").inspectable);
}

#[test]
fn a_zsh_modifier_is_not_inert() {
    let view = ShellView::parse("noglob true");
    assert!(!view.inspectable);
    assert!(view.commands[0].wrapper_suffixes().any(|words| words == ["true"]));
}

#[test]
fn a_zsh_reserved_word_is_not_inert() {
    assert!(!ShellView::parse("repeat 1 true").inspectable);
}

#[test]
fn a_deny_rule_matches_a_quoted_or_escaped_name() {
    for source in [
        r#"'fi'rst 'two words'"#,
        r#"fi\rst 'two words'"#,
        r#"$'f\x69rst' 'two words'"#,
        r#"$"first" 'two words'"#,
    ] {
        let view = ShellView::parse(source);
        assert_eq!(view.commands[0].words, ["first", "two words"], "{source}");
    }
}

#[test]
fn a_quoted_argument_with_punctuation_is_inert() {
    for source in ["first '[x] || $y'", "first \"x ? y\"", "first a\\ b", "first 2>&1"] {
        assert!(ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn a_name_produced_by_an_expansion_asks() {
    assert!(!ShellView::parse("$name value").inspectable);
}

#[test]
fn expanded_arguments_and_redirect_targets_are_not_inert() {
    for source in ["first $(second)", "first $((1 + 1))", "first <(true)", "first > $target"] {
        assert!(!ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn unquoted_glob_characters_are_not_inert() {
    for source in ["first *", "first ?", "first [ab]"] {
        assert!(!ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn a_word_starting_with_equals_is_not_inert() {
    assert!(!ShellView::parse("first =value").inspectable);
}

#[test]
fn a_named_home_is_not_inert() {
    for source in ["first ~name", "first x=~name", "first x=dir:~name"] {
        assert!(!ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn a_leading_assignment_is_not_inert() {
    for source in ["A=b first", "A=b; first"] {
        assert!(!ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn a_function_definition_keeps_later_commands_visible_but_not_inert() {
    let view = ShellView::parse("sample() { true; }; printf ok");
    assert!(!view.inspectable);
    assert!(view.commands.iter().any(|command| command.words == ["printf", "ok"]));
}

#[test]
fn a_shell_given_an_inline_program_is_not_inert() {
    assert!(!ShellView::parse("sh -c 'true'").inspectable);
}

#[test]
fn escape_decoding_quotes_are_not_inert() {
    for source in ["first $'value'", "first $\"value\""] {
        assert!(!ShellView::parse(source).inspectable, "{source}");
    }
}

#[test]
fn simple_commands_keep_their_own_source_and_name() {
    type Case<'a> = (&'a str, &'a [(&'a str, Option<&'a str>)]);
    let cases: &[Case<'_>] = &[
        ("first && second 2>&1", &[("first", Some("first")), ("second 2>&1", Some("second"))]),
        ("first; second 2>&1", &[("first", Some("first")), ("second 2>&1", Some("second"))]),
        ("first 2>&1 | second", &[("first 2>&1", Some("first")), ("second", Some("second"))]),
        (
            "first | second 2>&1 > out",
            &[("first", Some("first")), ("second 2>&1 > out", Some("second"))],
        ),
        (
            "first && second | third 2>&1",
            &[("first", Some("first")), ("second", Some("second")), ("third 2>&1", Some("third"))],
        ),
        ("2>/dev/null first a", &[("2>/dev/null first a", Some("first"))]),
        ("> out | second", &[("> out", None), ("second", Some("second"))]),
        ("(first) > out", &[("first", Some("first"))]),
        ("{ first; } > out", &[("first", Some("first"))]),
        ("first | (second)", &[("first", Some("first")), ("second", Some("second"))]),
        ("first > out extra", &[("first > out extra", Some("first"))]),
        (
            "first <<EOF | second\nliteral\nEOF\n",
            &[("first <<EOF", Some("first")), ("second", Some("second"))],
        ),
        (
            "export A=b; unset A; [ -n x ]",
            &[("export A=b", Some("export")), ("unset A", Some("unset")), ("[ -n x ]", Some("["))],
        ),
        ("A=b; first", &[("A=b", None), ("first", Some("first"))]),
    ];
    for (source, expected) in cases {
        let view = super::ShellView::parse(source);
        let actual: Vec<_> = view.commands.iter().map(|cmd| (cmd.text, cmd.name)).collect();
        assert_eq!(&actual, expected, "{source:?}");
    }
}

#[test]
fn wrappers_shell_modifiers_and_state_changes_require_inspection() {
    use super::{ShellName, shell_name};
    for name in [
        "env",
        "sudo",
        "doas",
        "nohup",
        "nice",
        "ionice",
        "time",
        "timeout",
        "stdbuf",
        "xargs",
        "command",
        "builtin",
        "exec",
        "noglob",
        "nocorrect",
        "-",
    ] {
        assert_eq!(shell_name(name), Some(ShellName::Wrapper), "{name}");
    }
    for name in [
        "alias",
        "unalias",
        "hash",
        "set",
        "setopt",
        "unsetopt",
        "shopt",
        "enable",
        "disable",
        "emulate",
        "zmodload",
        "autoload",
        "functions",
        "unfunction",
        "export",
        "typeset",
        "declare",
        "local",
        "readonly",
        "read",
        "mapfile",
        "readarray",
        "getopts",
        "vared",
        "zparseopts",
        "trap",
    ] {
        assert_eq!(shell_name(name), Some(ShellName::ChangesState), "{name}");
    }
    for name in ["foreach", "repeat", "always", "end"] {
        assert_eq!(shell_name(name), Some(ShellName::Reserved), "{name}");
    }
    for name in ["print", "printf"] {
        assert_eq!(shell_name(name), Some(ShellName::Output), "{name}");
    }
}

#[test]
#[cfg(unix)]
fn every_builtin_and_reserved_word_of_both_shells_is_classified() {
    use std::process::Command;

    let home = tempfile::tempdir().expect("create empty shell home");
    let bash = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|s| std::path::Path::new(s).exists())
        .expect("bash is required for the shell inventory");
    for (shell, args) in [
        (bash, &["--noprofile", "--norc", "-c", "compgen -A builtin; compgen -A keyword"][..]),
        (
            "/bin/zsh",
            &["-f", "-c", "print -rl -- ${(k)builtins} ${(k)dis_builtins} $reswords $dis_reswords"]
                [..],
        ),
    ] {
        let output = Command::new(shell)
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("ZDOTDIR", home.path())
            .env("LC_ALL", "C")
            .output()
            .expect("enumerate shell names");
        assert!(output.status.success(), "{shell}: {}", String::from_utf8_lossy(&output.stderr));
        let names = String::from_utf8(output.stdout).expect("shell names are text");
        assert!(names.lines().any(|name| name == "true"), "{shell} returned no builtin inventory");
        assert!(names.lines().any(|name| name == "then"), "{shell} returned no reserved words");
        let missing: Vec<_> = names
            .lines()
            .filter(|name| !name.is_empty() && super::shell_name(name).is_none())
            .collect();
        assert!(missing.is_empty(), "{shell}: {missing:?}");
    }
}

/// The builtins the view treats as inert are exactly these: a name moved
/// into the class from any other, among every builtin and reserved word
/// either shell reports, fails here.
#[test]
#[cfg(unix)]
fn exactly_these_builtins_are_inert() {
    use std::collections::BTreeSet;
    use std::process::Command;

    let expected: BTreeSet<&str> = [
        ":", "[", "caller", "cd", "dirs", "echo", "false", "help", "jobs", "popd", "pushd", "pwd",
        "test", "times", "true", "type", "whence", "where", "which",
    ]
    .into_iter()
    .collect();
    for name in &expected {
        assert_eq!(super::shell_name(name), Some(super::ShellName::Literal), "{name}");
    }

    let home = tempfile::tempdir().expect("create empty shell home");
    let bash = ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|s| std::path::Path::new(s).exists())
        .expect("bash is required for the shell inventory");
    let mut literal = BTreeSet::new();
    for (shell, args) in [
        (bash, &["--noprofile", "--norc", "-c", "compgen -A builtin; compgen -A keyword"][..]),
        (
            "/bin/zsh",
            &["-f", "-c", "print -rl -- ${(k)builtins} ${(k)dis_builtins} $reswords $dis_reswords"]
                [..],
        ),
    ] {
        let output = Command::new(shell)
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("ZDOTDIR", home.path())
            .env("LC_ALL", "C")
            .output()
            .expect("enumerate shell names");
        assert!(output.status.success(), "{shell}: {}", String::from_utf8_lossy(&output.stderr));
        let names = String::from_utf8(output.stdout).expect("shell names are text");
        literal.extend(
            names
                .lines()
                .filter(|name| super::shell_name(name) == Some(super::ShellName::Literal))
                .map(str::to_owned),
        );
    }
    let literal: BTreeSet<&str> = literal.iter().map(String::as_str).collect();
    assert!(
        literal.is_subset(&expected),
        "inert beyond the list: {:?}",
        literal.difference(&expected)
    );
}
