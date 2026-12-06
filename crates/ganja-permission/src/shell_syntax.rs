//! Shell syntax used to describe the commands in a permission request.

use std::collections::HashMap;

use tree_sitter::{Node, Parser, Tree};

#[derive(Debug)]
pub(crate) struct ShellView<'a> {
    pub(crate) commands: Vec<ShellCommand<'a>>,
    pub(crate) inspectable: bool,
    /// File redirection targets after quote removal, each with the byte
    /// offset of its redirection, wherever the redirection is attached.
    pub(crate) redirect_targets: Vec<(usize, String)>,
}

#[derive(Debug)]
pub(crate) struct ShellCommand<'a> {
    pub(crate) text: &'a str,
    /// Byte offset of the command in the parsed source.
    pub(crate) start: usize,
    /// Whether the command runs in the calling shell itself, reached only
    /// through lists and redirections: not in a pipeline, a subshell, a
    /// group, a loop, a conditional, a function or a substitution.
    pub(crate) top_level: bool,
    pub(crate) name: Option<&'a str>,
    pub(crate) words: Vec<String>,
    alternate_words: Option<Vec<String>>,
}

impl ShellCommand<'_> {
    /// Additional deny/ask candidates, never a basis for allowing the wrapper.
    pub(crate) fn wrapper_suffixes(&self) -> impl Iterator<Item = &[String]> {
        self.deny_word_candidates().flat_map(|words| {
            let wrapped =
                words.first().and_then(|word| word.rsplit('/').next()).and_then(shell_name)
                    == Some(ShellName::Wrapper);
            (1..words.len()).take_while(move |_| wrapped).filter_map(move |i| {
                let word = &words[i];
                (!word.starts_with('-') && assignment_value(word).is_none()).then(|| &words[i..])
            })
        })
    }

    /// Whole-command readings for restrictive rules; each keeps the shell's word boundaries.
    pub(crate) fn deny_word_candidates(&self) -> impl Iterator<Item = &[String]> {
        std::iter::once(self.words.as_slice()).chain(self.alternate_words.as_deref())
    }
}

fn assignment_value(word: &str) -> Option<&str> {
    let (key, value) = word.split_once('=')?;
    let mut key = key.bytes();
    let first = key.next()?;
    ((first == b'_' || first.is_ascii_alphabetic())
        && key.all(|c| c == b'_' || c.is_ascii_alphanumeric()))
    .then_some(value)
}

impl<'a> ShellView<'a> {
    pub(crate) fn parse(source: &'a str) -> Self {
        let mut view =
            Self { commands: Vec::new(), inspectable: false, redirect_targets: Vec::new() };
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
            if node.kind() == "file_redirect"
                && let Some(target) = node.child_by_field_name("destination")
            {
                let (path, literal) = dequote(&source[target.byte_range()], false);
                view.inspectable &= literal;
                // Duplicating a descriptor names no file.
                let duplicate = target.kind() == "number"
                    && node.children(&mut node.walk()).any(|c| matches!(c.kind(), "<&" | ">&"));
                if !duplicate {
                    view.redirect_targets.push((node.start_byte(), path));
                }
            }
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
                let (words, alternate_words, literal) = if name.is_some() {
                    command_words(node, source)
                } else {
                    (Vec::new(), None, false)
                };
                view.inspectable &= literal;
                view.commands.push(ShellCommand {
                    text: &source[node.byte_range()],
                    start: node.start_byte(),
                    top_level: at_top_level(node),
                    name: name.map(|n| &source[n.byte_range()]),
                    words,
                    alternate_words,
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

fn command_words(node: Node<'_>, source: &str) -> (Vec<String>, Option<Vec<String>>, bool) {
    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    let mut literal = true;
    let mut cursor = node.walk();
    if cursor.goto_first_child() {
        loop {
            let child = cursor.node();
            if matches!(cursor.field_name(), Some("name" | "argument"))
                || matches!(node.kind(), "declaration_command" | "unset_command" | "test_command")
            {
                let range = child.byte_range();
                if let Some(prev) = spans.last_mut()
                    && source.as_bytes()[prev.end..range.start].chunks(2).all(|c| c == b"\\\n")
                {
                    prev.end = range.end;
                } else {
                    spans.push(range);
                }
            } else if child.kind() == "variable_assignment" {
                literal = false;
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }
    let mut words = Vec::with_capacity(spans.len());
    let mut alternate: Option<Vec<String>> = None;
    for span in spans {
        let raw = &source[span];
        let (word, plain) = dequote(raw, false);
        literal &= plain;
        if raw.contains("$\"") {
            let other = dequote(raw, true).0;
            if other != word || alternate.is_some() {
                alternate.get_or_insert_with(|| words.clone()).push(other);
            }
        } else if let Some(other) = &mut alternate {
            other.push(word.clone());
        }
        words.push(word);
    }
    if words.is_empty() {
        return (words, alternate, false);
    }
    let name = words[0].rsplit('/').next().unwrap_or_default();
    let args = &words[1..];
    literal &= match shell_name(name) {
        Some(ShellName::Wrapper | ShellName::ChangesState | ShellName::Reserved) => false,
        Some(ShellName::Output) => !args.iter().any(|a| a.starts_with('-') || a.contains("%n")),
        _ => {
            !matches!(
                name,
                "bash"
                    | "sh"
                    | "dash"
                    | "zsh"
                    | "ksh"
                    | "fish"
                    | "python"
                    | "python3"
                    | "perl"
                    | "ruby"
                    | "node"
                    | "lua"
                    | "php"
            ) || !args.iter().any(|a| a.starts_with('-'))
        }
    };
    (words, alternate, literal)
}

// Shell-quoting libraries generate escaped text or split POSIX command lines;
// here the grammar has already identified one word and no expansion may run.
fn dequote(raw: &str, keep_locale_dollar: bool) -> (String, bool) {
    let mut chars = raw.chars().peekable();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut quote = None;
    let mut ansi = false;
    let mut literal = true;
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
            ansi = false;
            continue;
        }
        if quote.is_none() && c == '$' && matches!(chars.peek(), Some('\'' | '"')) {
            literal = false;
            quote = chars.next();
            if keep_locale_dollar && quote == Some('"') {
                bytes.push(b'$');
            }
            ansi = quote == Some('\'');
            continue;
        }
        if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
            continue;
        }
        if ansi && c == '\\' {
            decode_escape(&mut chars, &mut bytes);
            continue;
        }
        if c == '\\' && quote != Some('\'') {
            if quote == Some('"') {
                literal = false;
            }
            if let Some(&next) = chars.peek()
                && (quote.is_none() || matches!(next, '$' | '`' | '"' | '\\' | '\n'))
            {
                chars.next();
                if next != '\n' {
                    bytes.extend_from_slice(next.encode_utf8(&mut [0; 4]).as_bytes());
                }
                continue;
            }
        }
        literal &= match quote {
            Some('\'') => true,
            Some('"') => !matches!(c, '$' | '`' | '\\'),
            _ => c.is_alphanumeric() || "_-./~:+,@=%".contains(c),
        };
        bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
    }
    let word = String::from_utf8_lossy(&bytes).into_owned();
    literal &= quote.is_none()
        && !word.starts_with('=')
        && (!word.starts_with('~') || word.starts_with("~/"));
    if let Some((key, value)) = word.split_once('=')
        && !key.is_empty()
        && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        literal &= !value.starts_with('~') && !value.contains(":~");
    }
    (word, literal)
}

fn decode_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut Vec<u8>) {
    let Some(c) = chars.next() else {
        out.push(b'\\');
        return;
    };
    let (base, digits, mut value) = match c {
        'x' => (16, 2, 0),
        'u' => (16, 4, 0),
        'U' => (16, 8, 0),
        '0'..='7' => (8, 2, u32::from(c) - u32::from('0')),
        _ => {
            match c {
                'a' => out.push(7),
                'b' => out.push(8),
                'e' | 'E' => out.push(27),
                'f' => out.push(12),
                'n' => out.push(10),
                'r' => out.push(13),
                't' => out.push(9),
                'v' => out.push(11),
                '\\' | '\'' | '"' | '?' => out.push(c as u8),
                'c' if chars.peek().is_some_and(|c| c.is_ascii()) => {
                    if let Some(n) = chars.next() {
                        out.push(if n == '?' { 127 } else { n as u8 & 31 });
                    }
                }
                '\n' => (),
                _ => {
                    out.push(b'\\');
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
            }
            return;
        }
    };
    let mut consumed = false;
    for _ in 0..digits {
        let Some(d) = chars.peek().and_then(|v| v.to_digit(base)) else { break };
        chars.next();
        consumed = true;
        value = value * base + d;
    }
    if !consumed && base == 16 {
        out.extend_from_slice(&[b'\\', c as u8]);
    } else if matches!(c, 'u' | 'U') {
        if let Some(v) = char::from_u32(value) {
            out.extend_from_slice(v.encode_utf8(&mut [0; 4]).as_bytes());
        }
    } else {
        out.push(value as u8);
    }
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

fn at_top_level(node: Node<'_>) -> bool {
    let mut parent = node.parent();
    while let Some(outer) = parent {
        if !matches!(outer.kind(), "program" | "list" | "redirected_statement") {
            return false;
        }
        parent = outer.parent();
    }
    true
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
