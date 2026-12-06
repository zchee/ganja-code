//! Shell syntax used to describe the commands in a permission request.

use tree_sitter::{Parser, Tree};

fn parse(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).ok()?;
    // Error recovery supplies a tree even when tokens were skipped or inserted.
    parser.parse(source, None).filter(|tree| {
        let root = tree.root_node();
        !root.has_error() && only_shell_blanks_between_tokens(source.as_bytes(), root)
    })
}

fn only_shell_blanks_between_tokens(source: &[u8], root: tree_sitter::Node<'_>) -> bool {
    let blanks = |bytes: &[u8]| bytes.iter().all(|b| matches!(b, b' ' | b'\t' | b'\n'));
    let mut cursor = root.walk();
    let mut end = 0;
    loop {
        if cursor.goto_first_child() {
            continue;
        }
        let leaf = cursor.node();
        if !blanks(&source[end..leaf.start_byte()]) {
            return false;
        }
        end = leaf.end_byte();
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return blanks(&source[end..]);
            }
        }
    }
}

#[cfg(test)]
#[path = "shell_syntax_tests.rs"]
mod tests;
