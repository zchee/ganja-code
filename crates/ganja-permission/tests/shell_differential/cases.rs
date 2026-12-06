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
