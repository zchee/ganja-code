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
