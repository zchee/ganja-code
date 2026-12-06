use tree_sitter::Parser;

#[test]
fn an_incomplete_parse_is_not_inspectable() {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).expect("load bash grammar");
    for (source, recovery) in [(")", "ERROR"), ("(printf ok", "MISSING")] {
        let tree = parser.parse(source, None).expect("parse fixture");
        let shape = tree.root_node().to_sexp();
        assert!(shape.contains(recovery), "{source:?}: {shape}");
        assert!(super::parse(source).is_none(), "{source:?}");
    }
    assert!(super::parse("printf 'ok'").is_some());
}

#[test]
fn only_shell_blanks_may_separate_leaf_tokens() {
    for source in ["first\u{b}second", "first \\ x", "first \\\nx", "first\r", "\u{c}first"] {
        assert!(super::parse(source).is_none(), "{source:?}");
    }
    assert!(super::parse("  first\tsecond\n").is_some());
}
