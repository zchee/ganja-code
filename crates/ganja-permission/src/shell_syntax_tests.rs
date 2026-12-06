use tree_sitter::Parser;

#[test]
fn a_command_has_its_own_text_and_optional_name() {
    let cases: &[(&str, &[(&str, Option<&str>)])] = &[
        ("first | (second)", &[("first", Some("first")), ("second", Some("second"))]),
        (
            "export A=b; unset A; [ -n x ]",
            &[("export A=b", Some("export")), ("unset A", Some("unset")), ("[ -n x ]", Some("["))],
        ),
        ("A=b; first", &[("A=b", None), ("first", Some("first"))]),
        ("> out | second", &[("> out", None), ("second", Some("second"))]),
    ];
    for &(source, expected) in cases {
        let view = super::ShellView::parse(source);
        let actual: Vec<_> = view.commands.iter().map(|c| (c.text, c.name)).collect();
        assert_eq!(actual, expected, "{source:?}");
    }
}

#[test]
fn an_incomplete_parse_is_not_inspectable() {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).expect("load bash grammar");
    for (source, recovery) in [(")", "ERROR"), ("(printf ok", "MISSING")] {
        let tree = parser.parse(source, None).expect("parse fixture");
        let shape = tree.root_node().to_sexp();
        assert!(shape.contains(recovery), "{source:?}: {shape}");
        assert!(!super::ShellView::parse(source).inspectable, "{source:?}");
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
