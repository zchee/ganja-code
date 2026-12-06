//! Shell syntax used to describe the commands in a permission request.

use tree_sitter::{Node, Parser, Tree};

#[derive(Debug)]
pub(crate) struct ShellView<'a> {
    pub(crate) commands: Vec<ShellCommand<'a>>,
    pub(crate) inspectable: bool,
}

#[derive(Debug)]
pub(crate) struct ShellCommand<'a> {
    pub(crate) text: &'a str,
    pub(crate) name: Option<&'a str>,
}

impl<'a> ShellView<'a> {
    pub(crate) fn parse(source: &'a str) -> Self {
        let mut view = Self { commands: Vec::new(), inspectable: false };
        let Some(tree) = syntax_tree(source) else { return view };
        let root = tree.root_node();
        view.inspectable =
            !root.has_error() && only_shell_blanks_between_tokens(source.as_bytes(), root);
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            let name = match node.kind() {
                "command" => Some(node.child_by_field_name("name")),
                "declaration_command" | "unset_command" | "test_command" => Some(node.child(0)),
                "variable_assignments" => Some(None),
                "variable_assignment"
                    if node.parent().is_none_or(|p| {
                        !matches!(
                            p.kind(),
                            "command"
                                | "declaration_command"
                                | "variable_assignments"
                                | "c_style_for_statement"
                                | "arithmetic_expansion"
                        )
                    }) =>
                {
                    Some(None)
                }
                "redirected_statement" if node.child_by_field_name("body").is_none() => Some(None),
                _ => None,
            };
            if let Some(name) = name {
                view.commands.push(ShellCommand {
                    text: &source[node.byte_range()],
                    name: name.map(|n| &source[n.byte_range()]),
                });
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return view;
                }
            }
        }
    }
}

fn syntax_tree(source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_bash::LANGUAGE.into()).ok()?;
    parser.parse(source, None)
}

fn only_shell_blanks_between_tokens(source: &[u8], root: Node<'_>) -> bool {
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
