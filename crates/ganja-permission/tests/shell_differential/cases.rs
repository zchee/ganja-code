/// Source argument, Bash bytes, and Zsh bytes, using the C locale.
pub const WORDS: &[(&str, &str, &str)] = &[
    ("'blue sky'", "blue sky", "blue sky"),
    (r#""blue sky""#, "blue sky", "blue sky"),
    (r"blue\ sky", "blue sky", "blue sky"),
    (r"$'blue\tsky'", "blue\tsky", "blue\tsky"),
    (r#"$"blue sky""#, "blue sky", "$blue sky"),
    ("blue\\\nsky", "bluesky", "bluesky"),
    (r#"'bl'"ue"sky"#, "bluesky", "bluesky"),
];

/// Calls the command view treats as inert, run by both shells with stub
/// programs on the path.
pub const INERT: &[&str] = &[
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
pub const NOT_INERT: &[&str] = &[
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
