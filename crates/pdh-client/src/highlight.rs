//! A small syntax highlighter for `code` nodes and markdown code blocks
//! (ADR 0042, decision 6), shared by the GUI and the text render. It works a
//! line at a time and knows comments, strings, numbers and keywords for the
//! languages PDH meets most (Rust, JS/TS, Python, shell, Go, TOML, JSON,
//! YAML, SQL, C). Unknown languages come back as plain text. It is not a
//! parser: a block comment or string spanning lines is not followed.

/// What a span of a line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Keyword,
    String,
    Number,
    Comment,
}

struct Lang {
    line_comment: &'static [&'static str],
    keywords: &'static [&'static str],
    /// `'` starts a string (else a char or lifetime, as in Rust).
    single_quote_string: bool,
}

const RUST: Lang = Lang {
    line_comment: &["//"],
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
        "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
        "true", "type", "unsafe", "use", "where", "while",
    ],
    single_quote_string: false,
};

const JS: Lang = Lang {
    line_comment: &["//"],
    keywords: &[
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "default",
        "delete",
        "do",
        "else",
        "export",
        "extends",
        "false",
        "finally",
        "for",
        "from",
        "function",
        "if",
        "import",
        "in",
        "instanceof",
        "interface",
        "let",
        "new",
        "null",
        "of",
        "return",
        "static",
        "switch",
        "this",
        "throw",
        "true",
        "try",
        "type",
        "typeof",
        "undefined",
        "var",
        "void",
        "while",
        "yield",
    ],
    single_quote_string: true,
};

const PYTHON: Lang = Lang {
    line_comment: &["#"],
    keywords: &[
        "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
        "elif", "else", "except", "False", "finally", "for", "from", "global", "if", "import",
        "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True",
        "try", "while", "with", "yield",
    ],
    single_quote_string: true,
};

const SHELL: Lang = Lang {
    line_comment: &["#"],
    keywords: &[
        "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if",
        "in", "local", "return", "set", "then", "until", "while",
    ],
    single_quote_string: true,
};

const GO: Lang = Lang {
    line_comment: &["//"],
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "false",
        "for",
        "func",
        "go",
        "if",
        "import",
        "interface",
        "map",
        "nil",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "true",
        "type",
        "var",
    ],
    single_quote_string: false,
};

const C: Lang = Lang {
    line_comment: &["//"],
    keywords: &[
        "break", "case", "char", "const", "continue", "default", "do", "double", "else", "enum",
        "extern", "float", "for", "if", "int", "long", "return", "short", "signed", "sizeof",
        "static", "struct", "switch", "typedef", "union", "unsigned", "void", "while",
    ],
    single_quote_string: false,
};

const DATA: Lang = Lang {
    line_comment: &["#"],
    keywords: &["true", "false", "null"],
    single_quote_string: true,
};

const JSON: Lang = Lang {
    line_comment: &[],
    keywords: &["true", "false", "null"],
    single_quote_string: false,
};

const SQL: Lang = Lang {
    line_comment: &["--"],
    keywords: &[
        "select", "from", "where", "insert", "into", "values", "update", "set", "delete", "create",
        "table", "join", "left", "on", "and", "or", "not", "null", "group", "by", "order", "limit",
        "as", "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
        "CREATE", "TABLE", "JOIN", "LEFT", "ON", "AND", "OR", "NOT", "NULL", "GROUP", "BY",
        "ORDER", "LIMIT", "AS",
    ],
    single_quote_string: true,
};

fn lang(name: &str) -> Option<&'static Lang> {
    Some(match name.to_ascii_lowercase().as_str() {
        "rust" | "rs" => &RUST,
        "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" => &JS,
        "py" | "python" => &PYTHON,
        "sh" | "bash" | "shell" | "zsh" => &SHELL,
        "go" => &GO,
        "c" | "h" | "cpp" | "c++" | "swift" | "java" | "kotlin" => &C,
        "toml" | "yaml" | "yml" => &DATA,
        "json" => &JSON,
        "sql" => &SQL,
        _ => return None,
    })
}

/// The language for a file name's extension (`a/b.rs` → `rust`), for code
/// nodes that name a `path` but no `lang`.
pub fn lang_of_path(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

/// One line split into spans, in order; joined they are `line`.
pub fn line<'a>(lang_name: &str, line: &'a str) -> Vec<(Kind, &'a str)> {
    let Some(l) = lang(lang_name) else {
        return vec![(Kind::Plain, line)];
    };
    let bytes = line.as_bytes();
    let mut out: Vec<(Kind, &'a str)> = Vec::new();
    let mut plain_from = 0;
    let mut i = 0;
    let push = |out: &mut Vec<(Kind, &'a str)>, kind: Kind, s: &'a str| {
        if s.is_empty() {
            return;
        }
        match out.last_mut() {
            Some((k, prev)) if *k == kind && kind == Kind::Plain => {
                // Adjacent plain spans come from the same line: join them.
                let start = prev.as_ptr() as usize - line.as_ptr() as usize;
                *prev = &line[start..start + prev.len() + s.len()];
            }
            _ => out.push((kind, s)),
        }
    };
    while i < bytes.len() {
        let rest = &line[i..];
        if l.line_comment.iter().any(|c| rest.starts_with(c)) {
            push(&mut out, Kind::Plain, &line[plain_from..i]);
            push(&mut out, Kind::Comment, rest);
            return out;
        }
        let c = bytes[i];
        if c == b'"' || (c == b'\'' && l.single_quote_string) || c == b'`' {
            push(&mut out, Kind::Plain, &line[plain_from..i]);
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != c {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            let end = (j + 1).min(bytes.len());
            push(&mut out, Kind::String, &line[i..end]);
            i = end;
            plain_from = i;
            continue;
        }
        let word_start = i == 0 || !is_word(bytes[i - 1]);
        if word_start && c.is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && (is_word(bytes[j]) || bytes[j] == b'.') {
                j += 1;
            }
            push(&mut out, Kind::Plain, &line[plain_from..i]);
            push(&mut out, Kind::Number, &line[i..j]);
            i = j;
            plain_from = i;
            continue;
        }
        if word_start && is_word(c) {
            let mut j = i;
            while j < bytes.len() && is_word(bytes[j]) {
                j += 1;
            }
            let word = &line[i..j];
            if l.keywords.contains(&word) {
                push(&mut out, Kind::Plain, &line[plain_from..i]);
                push(&mut out, Kind::Keyword, word);
                plain_from = j;
            }
            i = j;
            continue;
        }
        // Step over one char (not one byte).
        i += rest.chars().next().map_or(1, char::len_utf8);
    }
    push(&mut out, Kind::Plain, &line[plain_from..]);
    out
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_keywords_strings_numbers_and_comments() {
        let spans = line("rust", r#"let x = "a\"b" + 42; // done"#);
        assert_eq!(
            spans,
            vec![
                (Kind::Keyword, "let"),
                (Kind::Plain, " x = "),
                (Kind::String, r#""a\"b""#),
                (Kind::Plain, " + "),
                (Kind::Number, "42"),
                (Kind::Plain, "; "),
                (Kind::Comment, "// done"),
            ]
        );
    }

    #[test]
    fn spans_rebuild_the_line_and_unknown_languages_are_plain() {
        for (lang, text) in [
            ("py", "def f(a): return 'x' # é ü"),
            ("sh", "echo \"$HOME\" && exit 1"),
            ("toml", "name = \"pdh\" # c"),
            ("json", r#"{"a": [1, true, null]}"#),
            ("rust", "fn é() -> &'static str { \"unterminated"),
        ] {
            let joined: String = line(lang, text).iter().map(|(_, s)| *s).collect();
            assert_eq!(joined, text);
        }
        assert_eq!(line("cobol", "MOVE A"), vec![(Kind::Plain, "MOVE A")]);
        assert_eq!(lang_of_path("src/a.rs"), "rs");
    }
}
