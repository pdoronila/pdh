//! A small syntax highlighter for `code` nodes, markdown code blocks and tool
//! input (ADR 0042, decision 6), shared by the GUI and the TUI. It is not a
//! parser: it knows comments, strings, numbers, keywords, types, function
//! calls and a few things particular to a language, for the languages PDH
//! meets most (C, C++, JavaScript, TypeScript, Python, shell, Swift, Elixir,
//! Rust, Go, JSON, TOML, YAML, SQL, diffs). [`lines`] follows comments and
//! strings that span lines; [`line`] reads one line on its own. Unknown
//! languages come back as plain text.

use std::ops::Range;

/// What a span of a line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Keyword,
    String,
    Number,
    Comment,
    /// A type or module name: a built-in type, or a capitalised word.
    Type,
    /// A word called as a function: `name(`.
    Function,
    /// `true`, `null`, `None`, `nil`, an Elixir atom, an ALL_CAPS name.
    Constant,
    /// A key: JSON's `"key":`, YAML's and TOML's `key:` / `key =`.
    Property,
    /// JSON's braces, brackets, commas and colons.
    Punct,
    /// Attributes, macros, decorators and preprocessor lines.
    Meta,
    /// A shell `$VAR`.
    Variable,
    /// A diff's added and removed lines.
    Added,
    Removed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Meta {
    None,
    /// A line starting with `#` (C's preprocessor).
    Hash,
    /// `#[attr]` and `name!` (Rust).
    RustAttr,
    /// `@name` (Python, Swift, TypeScript decorators, Elixir attributes).
    At,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Keys {
    None,
    /// A string followed by `:` is a key.
    Json,
    /// A line's first word followed by `:` or `=` is a key.
    Config,
}

struct Lang {
    line_comment: &'static [&'static str],
    block_comment: Option<(&'static str, &'static str)>,
    nested_comments: bool,
    /// String delimiters, longest first, and whether they may span lines.
    strings: &'static [(&'static str, bool)],
    /// `'` opens a char literal only when it closes at once (`'a'`, `'\n'`),
    /// else it is a lifetime (Rust) or plain.
    char_quote: bool,
    keywords: &'static [&'static str],
    types: &'static [&'static str],
    constants: &'static [&'static str],
    caps_are_types: bool,
    meta: Meta,
    /// Shell: `$VAR` and `${VAR}`, and `#` comments only at a word's start.
    shell: bool,
    /// Elixir: `:atom`, `key:` and `name?` / `name!`.
    atoms: bool,
    keys: Keys,
    punct: bool,
}

const BASE: Lang = Lang {
    line_comment: &["//"],
    block_comment: Some(("/*", "*/")),
    nested_comments: false,
    strings: &[("\"", false), ("'", false)],
    char_quote: false,
    keywords: &[],
    types: &[],
    constants: &["true", "false"],
    caps_are_types: true,
    meta: Meta::None,
    shell: false,
    atoms: false,
    keys: Keys::None,
    punct: false,
};

const RUST: Lang = Lang {
    nested_comments: true,
    strings: &[("\"", true), ("'", false)],
    char_quote: true,
    keywords: &[
        "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
        "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
        "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "type",
        "unsafe", "use", "where", "while", "yield",
    ],
    types: &[
        "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32",
        "i64", "i128", "isize", "f32", "f64",
    ],
    constants: &["true", "false", "None", "Some", "Ok", "Err"],
    meta: Meta::RustAttr,
    ..BASE
};

const C_TYPES: &[&str] = &[
    "bool",
    "char",
    "double",
    "float",
    "int",
    "long",
    "short",
    "signed",
    "unsigned",
    "void",
    "size_t",
    "ssize_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "intptr_t",
    "uintptr_t",
    "FILE",
];

const C: Lang = Lang {
    char_quote: true,
    keywords: &[
        "auto", "break", "case", "const", "continue", "default", "do", "else", "enum", "extern",
        "for", "goto", "if", "inline", "register", "restrict", "return", "sizeof", "static",
        "struct", "switch", "typedef", "union", "volatile", "while",
    ],
    types: C_TYPES,
    constants: &["true", "false", "NULL"],
    caps_are_types: false,
    meta: Meta::Hash,
    ..BASE
};

const CPP: Lang = Lang {
    char_quote: true,
    keywords: &[
        "alignas",
        "alignof",
        "auto",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "consteval",
        "constexpr",
        "const_cast",
        "continue",
        "co_await",
        "co_return",
        "co_yield",
        "decltype",
        "default",
        "delete",
        "do",
        "dynamic_cast",
        "else",
        "enum",
        "explicit",
        "export",
        "extern",
        "final",
        "for",
        "friend",
        "goto",
        "if",
        "inline",
        "mutable",
        "namespace",
        "new",
        "noexcept",
        "operator",
        "override",
        "private",
        "protected",
        "public",
        "reinterpret_cast",
        "return",
        "sizeof",
        "static",
        "static_assert",
        "static_cast",
        "struct",
        "switch",
        "template",
        "this",
        "throw",
        "try",
        "typedef",
        "typeid",
        "typename",
        "union",
        "using",
        "virtual",
        "volatile",
        "while",
        "import",
        "package",
        "extends",
        "implements",
        "fun",
        "val",
        "var",
        "is",
        "in",
        "when",
    ],
    types: C_TYPES,
    constants: &["true", "false", "NULL", "nullptr", "null"],
    meta: Meta::Hash,
    ..BASE
};

const JS_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "finally",
    "for",
    "from",
    "function",
    "get",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "of",
    "return",
    "set",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "try",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

const JS: Lang = Lang {
    strings: &[("`", true), ("\"", false), ("'", false)],
    keywords: JS_KEYWORDS,
    constants: &["true", "false", "null", "undefined", "NaN", "Infinity"],
    meta: Meta::At,
    ..BASE
};

const TS: Lang = Lang {
    keywords: &[
        "abstract",
        "as",
        "asserts",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "const",
        "continue",
        "declare",
        "default",
        "delete",
        "do",
        "else",
        "enum",
        "export",
        "extends",
        "finally",
        "for",
        "from",
        "function",
        "get",
        "if",
        "implements",
        "import",
        "in",
        "infer",
        "instanceof",
        "interface",
        "is",
        "keyof",
        "let",
        "namespace",
        "new",
        "of",
        "override",
        "private",
        "protected",
        "public",
        "readonly",
        "return",
        "satisfies",
        "set",
        "static",
        "super",
        "switch",
        "this",
        "throw",
        "try",
        "type",
        "typeof",
        "var",
        "void",
        "while",
        "yield",
    ],
    types: &[
        "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    ],
    ..JS
};

const PYTHON: Lang = Lang {
    line_comment: &["#"],
    block_comment: None,
    strings: &[("\"\"\"", true), ("'''", true), ("\"", false), ("'", false)],
    keywords: &[
        "and", "as", "assert", "async", "await", "break", "case", "class", "continue", "def",
        "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
        "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return", "self", "try",
        "while", "with", "yield",
    ],
    types: &[
        "bool",
        "bytes",
        "dict",
        "float",
        "frozenset",
        "int",
        "list",
        "object",
        "set",
        "str",
        "tuple",
    ],
    constants: &["True", "False", "None"],
    meta: Meta::At,
    ..BASE
};

const SHELL: Lang = Lang {
    line_comment: &["#"],
    block_comment: None,
    strings: &[("\"", true), ("'", true)],
    keywords: &[
        "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if",
        "in", "local", "readonly", "return", "select", "then", "until", "while",
    ],
    constants: &["true", "false"],
    caps_are_types: false,
    shell: true,
    ..BASE
};

const SWIFT: Lang = Lang {
    nested_comments: true,
    strings: &[("\"\"\"", true), ("\"", false)],
    keywords: &[
        "actor",
        "as",
        "associatedtype",
        "async",
        "await",
        "break",
        "case",
        "catch",
        "class",
        "continue",
        "convenience",
        "default",
        "defer",
        "deinit",
        "do",
        "dynamic",
        "else",
        "enum",
        "extension",
        "fallthrough",
        "fileprivate",
        "final",
        "for",
        "func",
        "guard",
        "if",
        "import",
        "in",
        "indirect",
        "init",
        "inout",
        "internal",
        "is",
        "lazy",
        "let",
        "mutating",
        "nonisolated",
        "open",
        "operator",
        "override",
        "private",
        "protocol",
        "public",
        "repeat",
        "required",
        "rethrows",
        "return",
        "self",
        "Self",
        "some",
        "any",
        "static",
        "struct",
        "subscript",
        "super",
        "switch",
        "throw",
        "throws",
        "try",
        "typealias",
        "var",
        "weak",
        "where",
        "while",
    ],
    constants: &["true", "false", "nil"],
    meta: Meta::At,
    ..BASE
};

const ELIXIR: Lang = Lang {
    line_comment: &["#"],
    block_comment: None,
    strings: &[("\"\"\"", true), ("'''", true), ("\"", true), ("'", false)],
    keywords: &[
        "after",
        "alias",
        "and",
        "case",
        "catch",
        "cond",
        "def",
        "defdelegate",
        "defexception",
        "defguard",
        "defimpl",
        "defmacro",
        "defmacrop",
        "defmodule",
        "defoverridable",
        "defp",
        "defprotocol",
        "defstruct",
        "do",
        "else",
        "end",
        "fn",
        "for",
        "if",
        "import",
        "in",
        "not",
        "or",
        "quote",
        "raise",
        "receive",
        "require",
        "rescue",
        "try",
        "unless",
        "unquote",
        "use",
        "when",
        "with",
    ],
    constants: &["true", "false", "nil"],
    meta: Meta::At,
    atoms: true,
    ..BASE
};

const GO: Lang = Lang {
    strings: &[("`", true), ("\"", false)],
    char_quote: true,
    keywords: &[
        "break",
        "case",
        "chan",
        "const",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "func",
        "go",
        "goto",
        "if",
        "import",
        "interface",
        "map",
        "package",
        "range",
        "return",
        "select",
        "struct",
        "switch",
        "type",
        "var",
    ],
    types: &[
        "bool", "byte", "error", "float32", "float64", "int", "int8", "int16", "int32", "int64",
        "rune", "string", "uint", "uint8", "uint16", "uint32", "uint64", "uintptr", "any",
    ],
    constants: &["true", "false", "nil", "iota"],
    caps_are_types: false,
    ..BASE
};

const CONFIG: Lang = Lang {
    line_comment: &["#"],
    block_comment: None,
    strings: &[("\"\"\"", true), ("'''", true), ("\"", false), ("'", false)],
    constants: &["true", "false", "null", "yes", "no", "on", "off", "~"],
    caps_are_types: false,
    keys: Keys::Config,
    ..BASE
};

const JSON: Lang = Lang {
    strings: &[("\"", false)],
    constants: &["true", "false", "null"],
    caps_are_types: false,
    keys: Keys::Json,
    punct: true,
    ..BASE
};

const SQL: Lang = Lang {
    line_comment: &["--"],
    keywords: &[
        "add",
        "all",
        "alter",
        "and",
        "as",
        "asc",
        "between",
        "by",
        "case",
        "create",
        "delete",
        "desc",
        "distinct",
        "drop",
        "else",
        "end",
        "exists",
        "from",
        "group",
        "having",
        "in",
        "index",
        "inner",
        "insert",
        "into",
        "is",
        "join",
        "left",
        "like",
        "limit",
        "not",
        "on",
        "or",
        "order",
        "outer",
        "primary",
        "key",
        "references",
        "right",
        "select",
        "set",
        "table",
        "then",
        "union",
        "update",
        "values",
        "when",
        "where",
        "with",
    ],
    types: &[
        "integer",
        "int",
        "text",
        "varchar",
        "real",
        "blob",
        "boolean",
        "timestamp",
        "date",
    ],
    constants: &["true", "false", "null"],
    caps_are_types: false,
    ..BASE
};

/// What a code block's language or a file's extension names, if PDH knows it.
fn lang(name: &str) -> Option<&'static Lang> {
    Some(match name.to_ascii_lowercase().as_str() {
        "rust" | "rs" => &RUST,
        "c" | "h" => &C,
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "objc" | "m" | "mm" | "java"
        | "kotlin" | "kt" | "cs" | "csharp" => &CPP,
        "js" | "javascript" | "jsx" | "mjs" | "cjs" | "node" => &JS,
        "ts" | "typescript" | "tsx" | "mts" | "cts" => &TS,
        "py" | "python" | "python3" | "pyi" => &PYTHON,
        "sh" | "bash" | "shell" | "zsh" | "fish" | "ksh" => &SHELL,
        "swift" => &SWIFT,
        "ex" | "exs" | "elixir" | "heex" | "eex" => &ELIXIR,
        "go" => &GO,
        "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" | "env" | "dotenv" => &CONFIG,
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" => &JSON,
        "sql" | "sqlite" | "postgres" | "psql" => &SQL,
        _ => return None,
    })
}

fn is_diff(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "diff" | "patch")
}

/// The language for a file name's extension (`a/b.rs` → `rs`), for code
/// nodes that name a `path` but no `lang`.
pub fn lang_of_path(path: &str) -> &str {
    path.rsplit_once('.').map_or("", |(_, ext)| ext)
}

/// Whether a code block's language is one [`lines`] colours.
pub fn knows(lang_name: &str) -> bool {
    lang(lang_name).is_some() || is_diff(lang_name)
}

/// `json` for text that is a JSON object or array (a tool's input or
/// result), else empty: plain text.
pub fn guess(text: &str) -> &'static str {
    let t = text.trim_start();
    if (t.starts_with('{') || t.starts_with('['))
        && serde_json::from_str::<serde_json::Value>(text).is_ok()
    {
        "json"
    } else {
        ""
    }
}

/// Where a line starts: in code, inside a comment, or inside a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    Comment(u8),
    Str(&'static str),
}

/// Each line of `text` split into spans, following comments and strings
/// from one line to the next. Joined, a line's spans are that line.
pub fn lines<'a>(lang_name: &str, text: &'a str) -> Vec<Vec<(Kind, &'a str)>> {
    if is_diff(lang_name) {
        return text.lines().map(|l| vec![(diff_kind(l), l)]).collect();
    }
    let Some(l) = lang(lang_name) else {
        return text.lines().map(|t| vec![(Kind::Plain, t)]).collect();
    };
    let mut state = State::Code;
    text.lines().map(|t| scan(l, t, &mut state)).collect()
}

/// One line split into spans, in order; joined they are `line`. A comment
/// or string open from an earlier line is not known: use [`lines`].
pub fn line<'a>(lang_name: &str, line: &'a str) -> Vec<(Kind, &'a str)> {
    if is_diff(lang_name) {
        return vec![(diff_kind(line), line)];
    }
    match lang(lang_name) {
        Some(l) => scan(l, line, &mut State::Code),
        None => vec![(Kind::Plain, line)],
    }
}

fn diff_kind(line: &str) -> Kind {
    if line.starts_with("+++") || line.starts_with("---") {
        Kind::Meta
    } else if line.starts_with('+') {
        Kind::Added
    } else if line.starts_with('-') {
        Kind::Removed
    } else if line.starts_with("@@") {
        Kind::Type
    } else {
        Kind::Plain
    }
}

/// Adds `line[r]` as `kind`, joined to the span before when it is the same kind.
fn push<'a>(out: &mut Vec<(Kind, &'a str)>, line: &'a str, kind: Kind, r: Range<usize>) {
    if r.is_empty() {
        return;
    }
    if let Some((k, prev)) = out.last_mut()
        && *k == kind
    {
        let start = prev.as_ptr() as usize - line.as_ptr() as usize;
        if start + prev.len() == r.start {
            *prev = &line[start..r.end];
            return;
        }
    }
    out.push((kind, &line[r]));
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Where a string closed by `delim` ends (after the delimiter), from `from`.
fn string_end(line: &str, from: usize, delim: &str) -> Option<usize> {
    let b = line.as_bytes();
    let d = delim.as_bytes();
    let escapes = delim != "'''" && delim != "`";
    let mut i = from;
    while i < b.len() {
        if escapes && b[i] == b'\\' {
            i += 2;
            continue;
        }
        if b[i..].starts_with(d) {
            return Some(i + d.len());
        }
        i += 1;
    }
    None
}

/// Where a block comment ends (after its close), from `from` at `depth`; the
/// line's end and the depth still open when it does not.
fn comment_end(l: &Lang, line: &str, from: usize, mut depth: u8) -> (usize, u8) {
    let Some((open, close)) = l.block_comment else {
        return (line.len(), 0);
    };
    let mut i = from;
    while i < line.len() {
        let rest = &line.as_bytes()[i..];
        if rest.starts_with(close.as_bytes()) {
            depth -= 1;
            i += close.len();
            if depth == 0 {
                return (i, 0);
            }
        } else if l.nested_comments && rest.starts_with(open.as_bytes()) {
            depth = depth.saturating_add(1);
            i += open.len();
        } else {
            i += 1;
        }
    }
    (line.len(), depth)
}

/// `'a'`, `'\n'`, `'\u{1F600}'`: a char literal, not a lifetime.
fn char_literal_end(rest: &str) -> Option<usize> {
    let mut chars = rest.char_indices().skip(1);
    match chars.next()? {
        (_, '\\') => rest[2..]
            .char_indices()
            .take(10)
            .find(|(_, c)| *c == '\'')
            .map(|(j, _)| 2 + j + 1),
        (_, '\'') => None,
        _ => chars.next().filter(|(_, c)| *c == '\'').map(|(j, _)| j + 1),
    }
}

fn word_end(b: &[u8], mut j: usize) -> usize {
    while j < b.len() && is_word(b[j]) {
        j += 1;
    }
    j
}

fn scan<'a>(l: &Lang, line: &'a str, state: &mut State) -> Vec<(Kind, &'a str)> {
    let b = line.as_bytes();
    let mut out: Vec<(Kind, &'a str)> = Vec::new();
    let mut i = 0;
    match *state {
        State::Comment(depth) => {
            let (end, left) = comment_end(l, line, 0, depth);
            push(&mut out, line, Kind::Comment, 0..end);
            i = end;
            *state = if left == 0 {
                State::Code
            } else {
                State::Comment(left)
            };
        }
        State::Str(delim) => match string_end(line, 0, delim) {
            Some(end) => {
                push(&mut out, line, Kind::String, 0..end);
                i = end;
                *state = State::Code;
            }
            None => {
                push(&mut out, line, Kind::String, 0..line.len());
                return out;
            }
        },
        State::Code => {
            if l.keys == Keys::Config {
                i = config_key(&mut out, line);
            }
        }
    }
    if *state != State::Code {
        return out;
    }
    while i < b.len() {
        let rest = &line[i..];
        let c = b[i];
        let word_start = i == 0 || !is_word(b[i - 1]);
        let comment_ok = !l.shell || i == 0 || b[i - 1].is_ascii_whitespace();
        if comment_ok && l.line_comment.iter().any(|p| rest.starts_with(p)) {
            push(&mut out, line, Kind::Comment, i..line.len());
            return out;
        }
        if let Some((open, _)) = l.block_comment
            && rest.starts_with(open)
        {
            let (end, left) = comment_end(l, line, i + open.len(), 1);
            push(&mut out, line, Kind::Comment, i..end);
            i = end;
            if left > 0 {
                *state = State::Comment(left);
            }
            continue;
        }
        match l.meta {
            Meta::Hash if c == b'#' && line[..i].trim().is_empty() => {
                push(&mut out, line, Kind::Meta, i..line.len());
                return out;
            }
            Meta::RustAttr if rest.starts_with("#[") || rest.starts_with("#![") => {
                let end = rest.find(']').map_or(line.len(), |e| i + e + 1);
                push(&mut out, line, Kind::Meta, i..end);
                i = end;
                continue;
            }
            Meta::At if c == b'@' && b.get(i + 1).is_some_and(|n| n.is_ascii_alphabetic()) => {
                let mut j = word_end(b, i + 1);
                while b.get(j) == Some(&b'.') && b.get(j + 1).is_some_and(|n| is_word(*n)) {
                    j = word_end(b, j + 1);
                }
                push(&mut out, line, Kind::Meta, i..j);
                i = j;
                continue;
            }
            _ => {}
        }
        if let Some(&(delim, multi)) = l.strings.iter().find(|(d, _)| rest.starts_with(d)) {
            if delim == "'" && l.char_quote {
                let n = match char_literal_end(rest) {
                    Some(n) => {
                        push(&mut out, line, Kind::String, i..i + n);
                        n
                    }
                    None => {
                        // A lifetime or label: `'a`.
                        let j = word_end(b, i + 1).max(i + 1);
                        push(&mut out, line, Kind::Plain, i..j);
                        j - i
                    }
                };
                i += n;
                continue;
            }
            if delim == "'" && l.atoms && i > 0 && is_word(b[i - 1]) {
                // Elixir's `name'`: not a charlist.
                push(&mut out, line, Kind::Plain, i..i + 1);
                i += 1;
                continue;
            }
            match string_end(line, i + delim.len(), delim) {
                Some(end) => {
                    let after = line[end..].trim_start();
                    let kind = if l.keys == Keys::Json && after.starts_with(':') {
                        Kind::Property
                    } else {
                        Kind::String
                    };
                    push(&mut out, line, kind, i..end);
                    i = end;
                }
                None => {
                    push(&mut out, line, Kind::String, i..line.len());
                    if multi {
                        *state = State::Str(delim);
                    }
                    return out;
                }
            }
            continue;
        }
        if l.shell && c == b'$' {
            let j = match b.get(i + 1) {
                Some(b'{') => rest.find('}').map_or(line.len(), |e| i + e + 1),
                Some(n) if is_word(*n) => word_end(b, i + 1),
                Some(b'?' | b'#' | b'@' | b'*' | b'!' | b'$' | b'-') => i + 2,
                _ => i + 1,
            };
            push(&mut out, line, Kind::Variable, i..j);
            i = j;
            continue;
        }
        if l.atoms
            && c == b':'
            && b.get(i + 1)
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == b'_')
            && (i == 0 || (!is_word(b[i - 1]) && b[i - 1] != b':'))
        {
            let mut j = word_end(b, i + 1);
            if matches!(b.get(j), Some(b'?' | b'!')) {
                j += 1;
            }
            push(&mut out, line, Kind::Constant, i..j);
            i = j;
            continue;
        }
        if word_start && c.is_ascii_digit() {
            let mut j = i;
            while j < b.len()
                && (is_word(b[j]) || (b[j] == b'.' && b.get(j + 1).is_some_and(u8::is_ascii_digit)))
            {
                j += 1;
            }
            push(&mut out, line, Kind::Number, i..j);
            i = j;
            continue;
        }
        if word_start && (c.is_ascii_alphabetic() || c == b'_') {
            let mut j = word_end(b, i);
            if l.atoms && matches!(b.get(j), Some(b'?' | b'!')) {
                j += 1;
            }
            let word = &line[i..j];
            let kind = if l.meta == Meta::RustAttr
                && b.get(j) == Some(&b'!')
                && b.get(j + 1) != Some(&b'=')
            {
                j += 1;
                Kind::Meta
            } else if l.atoms && b.get(j) == Some(&b':') && b.get(j + 1).is_none_or(|n| *n == b' ')
            {
                j += 1;
                Kind::Constant
            } else {
                classify(l, word, b.get(j).copied())
            };
            push(&mut out, line, kind, i..j);
            i = j;
            continue;
        }
        if l.punct && b"{}[],:".contains(&c) {
            push(&mut out, line, Kind::Punct, i..i + 1);
            i += 1;
            continue;
        }
        let n = rest.chars().next().map_or(1, char::len_utf8);
        push(&mut out, line, Kind::Plain, i..i + n);
        i += n;
    }
    out
}

fn classify(l: &Lang, word: &str, next: Option<u8>) -> Kind {
    if l.keywords.contains(&word) {
        Kind::Keyword
    } else if l.constants.contains(&word) {
        Kind::Constant
    } else if l.types.contains(&word) {
        Kind::Type
    } else if next == Some(b'(') {
        Kind::Function
    } else if word.len() > 1
        && word
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        && word.bytes().any(|c| c.is_ascii_uppercase())
    {
        Kind::Constant
    } else if l.caps_are_types && word.starts_with(|c: char| c.is_ascii_uppercase()) {
        Kind::Type
    } else {
        Kind::Plain
    }
}

/// A config line's key (`key:` in YAML, `key =` in TOML), and a TOML table
/// header; where the rest of the line starts.
fn config_key<'a>(out: &mut Vec<(Kind, &'a str)>, line: &'a str) -> usize {
    let b = line.as_bytes();
    let mut s = line.len() - line.trim_start().len();
    if line[s..].starts_with('[') {
        let end = line.rfind(']').map_or(line.len(), |e| e + 1);
        push(out, line, Kind::Plain, 0..s);
        push(out, line, Kind::Type, s..end);
        return end;
    }
    if line[s..].starts_with("- ") {
        s += 2;
    }
    let mut j = s;
    while j < b.len() && (is_word(b[j]) || b[j] == b'-' || b[j] == b'.') {
        j += 1;
    }
    let after = line[j..].trim_start();
    let is_key = j > s
        && ((after.starts_with(':') && (after.len() == 1 || after[1..].starts_with(' ')))
            || (after.starts_with('=') && !after.starts_with("==")));
    if !is_key {
        return 0;
    }
    push(out, line, Kind::Plain, 0..s);
    push(out, line, Kind::Property, s..j);
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds<'a>(lang: &str, text: &'a str) -> Vec<(Kind, &'a str)> {
        line(lang, text)
            .into_iter()
            .filter(|(k, s)| *k != Kind::Plain || !s.trim().is_empty())
            .collect()
    }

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
    fn rust_types_calls_macros_lifetimes_and_chars() {
        let got = kinds(
            "rust",
            "#[derive(Debug)] fn f<'a>(s: &'a str) -> Option<u8> { println!(\"{}\", 'x'); MAX }",
        );
        assert!(got.contains(&(Kind::Meta, "#[derive(Debug)]")));
        assert!(got.contains(&(Kind::Keyword, "fn")));
        assert!(got.contains(&(Kind::Type, "str")));
        assert!(got.contains(&(Kind::Type, "Option")));
        assert!(got.contains(&(Kind::Type, "u8")));
        assert!(got.contains(&(Kind::Meta, "println!")));
        assert!(got.contains(&(Kind::String, "'x'")));
        assert!(got.contains(&(Kind::Constant, "MAX")));
        assert!(
            !got.iter()
                .any(|(k, s)| *k == Kind::String && s.starts_with("'a"))
        );
    }

    #[test]
    fn json_keys_values_and_punctuation() {
        assert_eq!(
            kinds(
                "json",
                r#"{"name": "pdh", "n": -1.5, "ok": true, "x": null}"#
            ),
            vec![
                (Kind::Punct, "{"),
                (Kind::Property, r#""name""#),
                (Kind::Punct, ":"),
                (Kind::String, r#""pdh""#),
                (Kind::Punct, ","),
                (Kind::Property, r#""n""#),
                (Kind::Punct, ":"),
                (Kind::Plain, " -"),
                (Kind::Number, "1.5"),
                (Kind::Punct, ","),
                (Kind::Property, r#""ok""#),
                (Kind::Punct, ":"),
                (Kind::Constant, "true"),
                (Kind::Punct, ","),
                (Kind::Property, r#""x""#),
                (Kind::Punct, ":"),
                (Kind::Constant, "null"),
                (Kind::Punct, "}"),
            ]
        );
    }

    #[test]
    fn comments_and_strings_carry_across_lines() {
        let got = lines("c", "int a; /* one\ntwo */ int b;\n#include <x.h>");
        assert_eq!(got[0][0], (Kind::Type, "int"));
        assert_eq!(got[0].last(), Some(&(Kind::Comment, "/* one")));
        assert_eq!(got[1][0], (Kind::Comment, "two */"));
        assert!(got[1].contains(&(Kind::Type, "int")));
        assert_eq!(got[2], vec![(Kind::Meta, "#include <x.h>")]);

        let py = lines(
            "python",
            "x = \"\"\"doc\nstill doc\n\"\"\" # c\n@cache\ndef f(): return None",
        );
        assert_eq!(py[1], vec![(Kind::String, "still doc")]);
        assert_eq!(py[2][0], (Kind::String, "\"\"\""));
        assert_eq!(py[2].last(), Some(&(Kind::Comment, "# c")));
        assert_eq!(py[3], vec![(Kind::Meta, "@cache")]);
        assert!(py[4].contains(&(Kind::Function, "f")));
        assert!(py[4].contains(&(Kind::Constant, "None")));

        let rs = lines("rust", "/* a /* nested */ still */ x");
        assert_eq!(rs[0][0], (Kind::Comment, "/* a /* nested */ still */"));

        let js = lines("ts", "const s = `a\n${b}` as string;");
        assert_eq!(js[1][0], (Kind::String, "${b}`"));
        assert!(js[1].contains(&(Kind::Type, "string")));
    }

    #[test]
    fn shell_variables_and_comments() {
        let got = kinds("bash", "echo \"$HOME\" ${PATH} $1 a#b # note");
        assert!(got.contains(&(Kind::String, "\"$HOME\"")));
        assert!(got.contains(&(Kind::Variable, "${PATH}")));
        assert!(got.contains(&(Kind::Variable, "$1")));
        assert!(
            got.iter()
                .any(|(k, s)| *k == Kind::Plain && s.contains("a#b"))
        );
        assert_eq!(got.last(), Some(&(Kind::Comment, "# note")));
    }

    #[test]
    fn elixir_atoms_keys_attributes_and_modules() {
        let got = kinds(
            "elixir",
            "defmodule My.App do @moduledoc false; def ok?(x), do: {:ok, x} end",
        );
        assert!(got.contains(&(Kind::Keyword, "defmodule")));
        assert!(got.contains(&(Kind::Type, "My")));
        assert!(got.contains(&(Kind::Meta, "@moduledoc")));
        assert!(got.contains(&(Kind::Function, "ok?")));
        assert!(got.contains(&(Kind::Constant, "do:")));
        assert!(got.contains(&(Kind::Constant, ":ok")));
        assert!(got.contains(&(Kind::Keyword, "end")));
    }

    #[test]
    fn swift_and_cpp() {
        let sw = kinds("swift", "@MainActor struct V: View { let n: Int? = nil }");
        assert!(sw.contains(&(Kind::Meta, "@MainActor")));
        assert!(sw.contains(&(Kind::Type, "View")));
        assert!(sw.contains(&(Kind::Constant, "nil")));
        let cpp = kinds(
            "cpp",
            "template <typename T> auto f(T* p) -> bool { return p != nullptr; }",
        );
        assert!(cpp.contains(&(Kind::Keyword, "template")));
        assert!(cpp.contains(&(Kind::Type, "bool")));
        assert!(cpp.contains(&(Kind::Constant, "nullptr")));
    }

    #[test]
    fn config_keys_and_diffs() {
        assert_eq!(kinds("toml", "[package]")[0], (Kind::Type, "[package]"));
        assert_eq!(kinds("toml", "name = \"pdh\"")[0], (Kind::Property, "name"));
        assert!(kinds("yaml", "  - run: cargo test").contains(&(Kind::Property, "run")));
        let d = lines("diff", "@@ -1 +1 @@\n-old\n+new\n same");
        assert_eq!(d[1], vec![(Kind::Removed, "-old")]);
        assert_eq!(d[2], vec![(Kind::Added, "+new")]);
    }

    #[test]
    fn spans_rebuild_the_line_and_unknown_languages_are_plain() {
        let text = "def f(a): return 'x' # é ü\necho \"$HOME\" && exit 1 ${é\nname = \"pdh\" # c\n{\"a\": [1, true, null]}\nfn é() -> &'static str { \"unterminated\n'\\u{é}' 'é' '\nint x = 'é'; /* é\n:é é: @é $é";
        for lang in [
            "py", "sh", "toml", "json", "rust", "c", "cpp", "ts", "swift", "ex", "go", "sql",
            "diff",
        ] {
            for (spans, original) in lines(lang, text).iter().zip(text.lines()) {
                let joined: String = spans.iter().map(|(_, s)| *s).collect();
                assert_eq!(joined, original, "{lang}");
            }
        }
        assert_eq!(line("cobol", "MOVE A"), vec![(Kind::Plain, "MOVE A")]);
        assert_eq!(lang_of_path("src/a.rs"), "rs");
        assert!(knows("ts") && knows("diff") && !knows("cobol"));
        assert_eq!(guess("{\"a\": 1}"), "json");
        assert_eq!(guess("[1, 2"), "");
        assert_eq!(guess("ok"), "");
    }
}
