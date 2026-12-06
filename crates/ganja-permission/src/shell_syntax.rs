//! Shell syntax used to describe the commands in a permission request.

use std::collections::HashMap;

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
        // A redirect may be a sibling of an entire list rather than a child of
        // its last command. Byte offsets distinguish adjacency from punctuation.
        let mut endings = HashMap::<usize, (usize, usize)>::new();
        let mut cursor = root.walk();
        loop {
            let node = cursor.node();
            view.inspectable &= supported_shape(node);
            if matches!(node.kind(), "file_redirect" | "heredoc_redirect" | "herestring_redirect")
                && node.parent().is_some_and(|p| {
                    p.kind() == "redirected_statement" && p.child_by_field_name("body").is_some()
                })
            {
                let before = source[..node.start_byte()].trim_end_matches([' ', '\t']).len();
                if let Some((index, start)) = endings.remove(&before) {
                    let end = redirect_end(node);
                    view.commands[index].text = &source[start..end];
                    endings.insert(end, (index, start));
                } else {
                    view.inspectable = false;
                }
            }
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
                endings.insert(node.end_byte(), (view.commands.len(), node.start_byte()));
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellName {
    Literal,
    Output,
    Wrapper,
    Reserved,
    ChangesState,
}

fn shell_name(name: &str) -> Option<ShellName> {
    Some(match name {
        "env" | "sudo" | "doas" | "nohup" | "nice" | "ionice" | "time" | "timeout" | "stdbuf"
        | "xargs" | "command" | "builtin" | "exec" | "noglob" | "nocorrect" | "-" => {
            ShellName::Wrapper
        }
        "!" | "[[" | "]]" | "{" | "}" | "case" | "coproc" | "do" | "done" | "elif" | "else"
        | "end" | "esac" | "fi" | "for" | "foreach" | "function" | "if" | "in" | "repeat"
        | "select" | "then" | "until" | "while" | "always" => ShellName::Reserved,
        "print" | "printf" => ShellName::Output,
        ":" | "[" | "caller" | "cd" | "dirs" | "echo" | "false" | "help" | "jobs" | "pushd"
        | "pwd" | "test" | "times" | "true" | "type" | "whence" | "where" | "which" => {
            ShellName::Literal
        }
        "." | "alias" | "autoload" | "bg" | "bind" | "bindkey" | "break" | "bye" | "chdir"
        | "compadd" | "comparguments" | "compcall" | "compctl" | "compdescribe" | "compfiles"
        | "compgen" | "compgroups" | "complete" | "compopt" | "compquote" | "compset"
        | "comptags" | "comptry" | "compvalues" | "continue" | "declare" | "disable" | "disown"
        | "echotc" | "echoti" | "emulate" | "enable" | "eval" | "exit" | "export" | "fc" | "fg"
        | "float" | "functions" | "getln" | "getopts" | "hash" | "history" | "integer" | "kill"
        | "let" | "limit" | "local" | "log" | "logout" | "mapfile" | "popd" | "private"
        | "pushln" | "r" | "read" | "readarray" | "readonly" | "rehash" | "return" | "sched"
        | "set" | "setopt" | "shift" | "shopt" | "source" | "suspend" | "trap" | "ttyctl"
        | "typeset" | "ulimit" | "umask" | "unalias" | "unfunction" | "unhash" | "unlimit"
        | "unset" | "unsetenv" | "unsetopt" | "vared" | "wait" | "zcompile" | "zformat" | "zle"
        | "zmodload" | "zparseopts" | "zregexparse" | "zstyle" => ShellName::ChangesState,
        _ => return None,
    })
}

fn supported_shape(node: Node<'_>) -> bool {
    match node.kind() {
        "file_redirect" => {
            let mut cursor = node.walk();
            let mut destinations = node.children_by_field_name("destination", &mut cursor);
            let Some(target) = destinations.next() else { return false };
            if destinations.next().is_some() {
                return false;
            }
            let mut cursor = node.walk();
            node.children(&mut cursor).any(|child| match child.kind() {
                "<" | ">" | ">>" => true,
                "<&" | ">&" => target.kind() == "number",
                _ => false,
            })
        }
        "redirected_statement" => node.child_by_field_name("body").is_some(),
        "command" => !node.named_children(&mut node.walk()).any(|c| c.kind() == "subshell"),
        "test_command" => node.child(0).is_some_and(|c| c.kind() == "["),
        "negated_command"
        | "heredoc_redirect"
        | "herestring_redirect"
        | "compound_statement"
        | "case_statement"
        | "if_statement"
        | "while_statement"
        | "for_statement"
        | "c_style_for_statement"
        | "function_definition" => false,
        _ => true,
    }
}

fn redirect_end(node: Node<'_>) -> usize {
    if node.kind() != "heredoc_redirect" {
        return node.end_byte();
    }
    // The delimiter and trailing arguments are on the command line. The body
    // and any following pipeline stage belong to neither the name nor its text.
    let mut cursor = node.walk();
    let mut end = node.start_byte();
    if cursor.goto_first_child() {
        loop {
            if cursor.node().kind() == "heredoc_start" || cursor.field_name() == Some("argument") {
                end = cursor.node().end_byte();
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    end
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
