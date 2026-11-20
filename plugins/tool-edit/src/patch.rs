//! The edit logic, independent of WASM so it can be unit-tested natively.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// File access, rooted at the workspace.
pub trait Files {
    fn read(&self, path: &str) -> Result<String, String>;
    fn write(&self, path: &str, text: &str) -> Result<(), String>;
    fn exists(&self, path: &str) -> bool;
}

pub struct RealFs {
    pub root: String,
}

/// A workspace-relative path, refusing escapes.
pub fn safe(path: &str) -> Result<String, String> {
    let p = path.trim_start_matches("./");
    if p.starts_with('/') || p.split('/').any(|c| c == "..") || p.is_empty() {
        return Err(format!(
            "{path}: use a path relative to the workspace, without `..`"
        ));
    }
    Ok(p.to_owned())
}

impl Files for RealFs {
    fn read(&self, path: &str) -> Result<String, String> {
        std::fs::read_to_string(format!("{}/{}", self.root, safe(path)?))
            .map_err(|e| format!("{path}: {e}"))
    }
    fn write(&self, path: &str, text: &str) -> Result<(), String> {
        let full = format!("{}/{}", self.root, safe(path)?);
        if let Some(dir) = std::path::Path::new(&full).parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("{path}: {e}"))?;
        }
        std::fs::write(&full, text).map_err(|e| format!("{path}: {e}"))
    }
    fn exists(&self, path: &str) -> bool {
        safe(path).is_ok_and(|p| std::path::Path::new(&format!("{}/{p}", self.root)).exists())
    }
}

pub fn replace(fs: &dyn Files, input: &Value) -> Result<Value, String> {
    let path = input["path"].as_str().ok_or("edit.replace needs `path`")?;
    let old = input["old"].as_str().ok_or("edit.replace needs `old`")?;
    let new = input["new"].as_str().ok_or("edit.replace needs `new`")?;
    let all = input["replace_all"].as_bool().unwrap_or(false);
    if old.is_empty() {
        return Err("`old` is empty; use edit.create for new files".into());
    }
    let text = fs.read(path)?;
    let starts: Vec<usize> = text.match_indices(old).map(|(i, _)| i).collect();
    let line_of = |i: usize| text[..i].matches('\n').count() + 1;
    match starts.len() {
        0 => Err(no_match(path, &text, old)),
        1 => {
            let updated = text.replacen(old, new, 1);
            fs.write(path, &updated)?;
            Ok(json!({ "path": path, "replacements": 1, "line": line_of(starts[0]) }))
        }
        n if all => {
            let updated = text.replace(old, new);
            fs.write(path, &updated)?;
            Ok(json!({ "path": path, "replacements": n }))
        }
        n => Err(format!(
            "{path}: `old` matches {n} times (lines {}); include more surrounding text to make it unique, or set replace_all",
            starts
                .iter()
                .map(|i| line_of(*i).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// "No match" with the closest line, so the model can see what differs
/// (usually whitespace or a stale copy).
fn no_match(path: &str, text: &str, old: &str) -> String {
    let first = old
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or(old)
        .trim();
    let best = text
        .lines()
        .enumerate()
        .map(|(i, l)| (similarity(first, l.trim()), i + 1, l))
        .max_by(|a, b| a.0.total_cmp(&b.0));
    match best {
        Some((score, line, l)) if score > 0.5 => format!(
            "{path}: `old` not found. Closest line {line}: {:?}. Read the file and copy the text exactly (whitespace included).",
            l.trim_end()
        ),
        _ => format!("{path}: `old` not found. Read the file and copy the text exactly."),
    }
}

/// Shared-character-bigram similarity (Dice), 0..=1.
fn similarity(a: &str, b: &str) -> f64 {
    let grams = |s: &str| -> Vec<(char, char)> { s.chars().zip(s.chars().skip(1)).collect() };
    let (ga, gb) = (grams(a), grams(b));
    if ga.is_empty() || gb.is_empty() {
        return if a == b { 1.0 } else { 0.0 };
    }
    let mut pool = gb.clone();
    let mut shared = 0;
    for g in &ga {
        if let Some(i) = pool.iter().position(|x| x == g) {
            pool.swap_remove(i);
            shared += 1;
        }
    }
    2.0 * shared as f64 / (ga.len() + gb.len()) as f64
}

pub fn create(fs: &dyn Files, input: &Value) -> Result<Value, String> {
    let path = input["path"].as_str().ok_or("edit.create needs `path`")?;
    let content = input["content"]
        .as_str()
        .ok_or("edit.create needs `content`")?;
    safe(path)?;
    if fs.exists(path) {
        return Err(format!(
            "{path} exists; change it with edit.replace or edit.patch"
        ));
    }
    fs.write(path, content)?;
    Ok(json!({ "path": path, "bytes": content.len(), "created": true }))
}

struct Hunk {
    /// The `-start` of `@@ -start,len +start,len @@`; `None` for a bare
    /// `@@` (or `@@ <context> @@`), which is found by its lines alone.
    old_start: Option<usize>,
    old: Vec<String>,
    new: Vec<String>,
}

struct FilePatch {
    old_path: Option<String>,
    new_path: Option<String>,
    hunks: Vec<Hunk>,
}

fn strip_prefix(p: &str) -> Option<String> {
    let p = p.split('\t').next().unwrap_or(p).trim();
    if p == "/dev/null" {
        return None;
    }
    Some(
        p.strip_prefix("a/")
            .or_else(|| p.strip_prefix("b/"))
            .unwrap_or(p)
            .to_owned(),
    )
}

fn parse(diff: &str) -> Result<Vec<FilePatch>, String> {
    let mut files: Vec<FilePatch> = Vec::new();
    let lines: Vec<&str> = diff.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        if let Some(old) = l.strip_prefix("--- ") {
            let new = lines
                .get(i + 1)
                .and_then(|n| n.strip_prefix("+++ "))
                .ok_or_else(|| format!("line {}: `---` without a following `+++`", i + 1))?;
            files.push(FilePatch {
                old_path: strip_prefix(old),
                new_path: strip_prefix(new),
                hunks: Vec::new(),
            });
            i += 2;
            continue;
        }
        if let Some(header) = l.strip_prefix("@@") {
            let file = files
                .last_mut()
                .ok_or("a hunk before any `---`/`+++` header")?;
            let old_start = header
                .split_whitespace()
                .next()
                .and_then(|r| r.strip_prefix('-'))
                .and_then(|r| r.split(',').next())
                .and_then(|n| n.parse::<usize>().ok());
            let mut hunk = Hunk {
                old_start,
                old: Vec::new(),
                new: Vec::new(),
            };
            // Empty lines at the end of a hunk are usually the diff's own
            // trailing newline, not blank context; they are dropped below.
            let mut trailing_empty = 0;
            i += 1;
            while i < lines.len() && !lines[i].starts_with("@@") && !lines[i].starts_with("--- ") {
                let line = lines[i];
                match line.chars().next() {
                    Some(' ') => {
                        hunk.old.push(line[1..].to_owned());
                        hunk.new.push(line[1..].to_owned());
                    }
                    Some('-') => hunk.old.push(line[1..].to_owned()),
                    Some('+') => hunk.new.push(line[1..].to_owned()),
                    Some('\\') => {} // "\ No newline at end of file"
                    None => {
                        hunk.old.push(String::new());
                        hunk.new.push(String::new());
                        trailing_empty += 1;
                        i += 1;
                        continue;
                    }
                    Some(_) => {
                        return Err(format!("line {}: unexpected {line:?} in a hunk", i + 1));
                    }
                }
                trailing_empty = 0;
                i += 1;
            }
            hunk.old.truncate(hunk.old.len() - trailing_empty);
            hunk.new.truncate(hunk.new.len() - trailing_empty);
            if hunk.old_start.is_none() && hunk.old.is_empty() {
                return Err(format!(
                    "line {}: a hunk without line numbers needs context lines (` ` or `-`) to place it",
                    i
                ));
            }
            file.hunks.push(hunk);
            continue;
        }
        i += 1;
    }
    if files.is_empty() {
        return Err("no `---`/`+++` file headers found; is this a unified diff?".into());
    }
    if let Some(f) = files.iter().find(|f| f.hunks.is_empty()) {
        let path = f.new_path.as_ref().or(f.old_path.as_ref());
        return Err(format!(
            "{}: no hunks (`@@` lines followed by ` `, `-` and `+` lines); nothing was changed",
            path.map_or("the diff", String::as_str)
        ));
    }
    Ok(files)
}

/// Applies every hunk of every file, or nothing.
pub fn apply(fs: &dyn Files, diff: &str) -> Result<Value, String> {
    let files = parse(diff)?;
    let mut results: BTreeMap<String, String> = BTreeMap::new();
    let mut summary = Vec::new();
    for f in &files {
        let target = f
            .new_path
            .clone()
            .or_else(|| f.old_path.clone())
            .ok_or("diff with no path")?;
        safe(&target)?;
        let original = match &f.old_path {
            None => {
                if fs.exists(&target) {
                    return Err(format!("{target}: the diff creates it, but it exists"));
                }
                String::new()
            }
            Some(p) => results.get(p).cloned().map_or_else(|| fs.read(p), Ok)?,
        };
        let trailing_newline = original.ends_with('\n') || original.is_empty();
        let mut lines: Vec<String> = original.lines().map(str::to_owned).collect();
        let mismatch = |n: usize, h: &Hunk| {
            let at = h
                .old_start
                .map(|s| format!(" (@@ -{s})"))
                .unwrap_or_default();
            format!(
                "{target}: hunk {n}{at} does not match the file, or matches it in more than one place; nothing was changed. Re-read the file and rebuild the diff."
            )
        };
        if f.hunks.iter().all(|h| h.old_start.is_some()) {
            // Apply hunks bottom-up so earlier offsets stay valid.
            let mut order: Vec<(usize, &Hunk)> = f.hunks.iter().enumerate().collect();
            order.sort_by_key(|(_, h)| std::cmp::Reverse(h.old_start));
            for (n, h) in order {
                let at = locate(&lines, h, 0).ok_or_else(|| mismatch(n + 1, h))?;
                lines.splice(at..at + h.old.len(), h.new.iter().cloned());
            }
        } else {
            // Without line numbers, hunks apply in order, each found after
            // the one before it.
            let mut from = 0;
            for (n, h) in f.hunks.iter().enumerate() {
                let at = locate(&lines, h, from).ok_or_else(|| mismatch(n + 1, h))?;
                lines.splice(at..at + h.old.len(), h.new.iter().cloned());
                from = at + h.new.len();
            }
        }
        let mut text = lines.join("\n");
        if trailing_newline && !text.is_empty() {
            text.push('\n');
        }
        summary.push(json!({ "path": target, "hunks": f.hunks.len() }));
        results.insert(target, text);
    }
    for (path, text) in &results {
        fs.write(path, text)?;
    }
    Ok(json!({ "applied": summary }))
}

/// Where the hunk's old lines are, at or after `from`: at the stated line
/// if they match there, else the unique place they match.
fn locate(lines: &[String], h: &Hunk, from: usize) -> Option<usize> {
    if h.old.is_empty() {
        return h.old_start.map(|s| s.min(lines.len()));
    }
    let fits =
        |at: usize| at + h.old.len() <= lines.len() && lines[at..at + h.old.len()] == h.old[..];
    if let Some(stated) = h.old_start.map(|s| s.saturating_sub(1))
        && stated >= from
        && fits(stated)
    {
        return Some(stated);
    }
    let found: Vec<usize> = (from..lines.len()).filter(|&i| fits(i)).collect();
    (found.len() == 1).then(|| found[0])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    struct Mem(RefCell<BTreeMap<String, String>>);
    impl Files for Mem {
        fn read(&self, p: &str) -> Result<String, String> {
            self.0
                .borrow()
                .get(p)
                .cloned()
                .ok_or(format!("{p}: not found"))
        }
        fn write(&self, p: &str, t: &str) -> Result<(), String> {
            self.0.borrow_mut().insert(p.into(), t.into());
            Ok(())
        }
        fn exists(&self, p: &str) -> bool {
            self.0.borrow().contains_key(p)
        }
    }

    fn mem(files: &[(&str, &str)]) -> Mem {
        let m = Mem::default();
        for (p, t) in files {
            m.write(p, t).unwrap();
        }
        m
    }

    #[test]
    fn replace_is_exact_and_explains_failures() {
        let fs = mem(&[(
            "a.rs",
            "fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\nfn sub() { a - b }\n",
        )]);
        let err = replace(&fs, &json!({"path":"a.rs","old":"a - b","new":"a + b"})).unwrap_err();
        assert!(err.contains("matches 2 times (lines 2, 4)"), "{err}");
        let err = replace(&fs, &json!({"path":"a.rs","old":"    a -  b","new":"x"})).unwrap_err();
        assert!(err.contains("Closest line 2"), "{err}");
        replace(
            &fs,
            &json!({"path":"a.rs","old":"    a - b\n}","new":"    a + b\n}"}),
        )
        .unwrap();
        assert!(fs.read("a.rs").unwrap().contains("    a + b\n}"));
        let n = replace(
            &fs,
            &json!({"path":"a.rs","old":"a","new":"A","replace_all":true}),
        )
        .unwrap();
        assert!(n["replacements"].as_u64().unwrap() > 2);
        assert!(replace(&fs, &json!({"path":"../etc/x","old":"a","new":"b"})).is_err());
    }

    #[test]
    fn create_refuses_existing_files() {
        let fs = mem(&[("a.rs", "x")]);
        assert!(
            create(&fs, &json!({"path":"a.rs","content":"y"}))
                .unwrap_err()
                .contains("exists")
        );
        create(&fs, &json!({"path":"src/new.rs","content":"y"})).unwrap();
        assert_eq!(fs.read("src/new.rs").unwrap(), "y");
    }

    #[test]
    fn hunks_without_line_numbers_are_placed_by_their_context() {
        // The shape a model sent in a live eval: bare `@@`, then a blank
        // line from the diff's trailing newline.
        let fs = mem(&[(
            "k.rs",
            "struct S {\n    a: u8,\n}\n\nfn f() {\n    one();\n}\n\nfn g() {\n    one();\n}\n",
        )]);
        let diff = "--- a/k.rs\n+++ b/k.rs\n@@\n struct S {\n     a: u8,\n+    b: u8,\n }\n@@ fn g() @@\n fn g() {\n-    one();\n+    two();\n }\n\n";
        apply(&fs, diff).unwrap();
        assert_eq!(
            fs.read("k.rs").unwrap(),
            "struct S {\n    a: u8,\n    b: u8,\n}\n\nfn f() {\n    one();\n}\n\nfn g() {\n    two();\n}\n"
        );
        // Context that fits twice is refused, not guessed.
        let err = apply(
            &fs,
            "--- a/k.rs\n+++ b/k.rs\n@@\n {\n-    one();\n+    x();\n",
        )
        .unwrap_err();
        assert!(err.contains("more than one place"), "{err}");
        // Each hunk is searched after the previous one.
        let fs = mem(&[("d.txt", "x\ny\nx\ny\n")]);
        apply(
            &fs,
            "--- a/d.txt\n+++ b/d.txt\n@@\n-x\n+X\n y\n x\n@@\n-y\n+Y\n",
        )
        .unwrap();
        assert_eq!(fs.read("d.txt").unwrap(), "X\ny\nx\nY\n");
    }

    #[test]
    fn a_diff_with_no_hunks_is_an_error_not_a_success() {
        let fs = mem(&[("a.txt", "one\n")]);
        let err = apply(&fs, "--- a/a.txt\n+++ b/a.txt\n one\n+two\n").unwrap_err();
        assert!(err.contains("a.txt: no hunks"), "{err}");
        let err = apply(&fs, "--- a/a.txt\n+++ b/a.txt\n@@\n+two\n").unwrap_err();
        assert!(err.contains("needs context lines"), "{err}");
        assert_eq!(fs.read("a.txt").unwrap(), "one\n");
    }

    #[test]
    fn patches_apply_all_or_nothing() {
        let fs = mem(&[
            ("a.txt", "one\ntwo\nthree\nfour\n"),
            ("b.txt", "alpha\nbeta\n"),
        ]);
        let diff = "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n--- a/b.txt\n+++ b/b.txt\n@@ -1,2 +1,2 @@\n alpha\n-beta\n+BETA\n";
        apply(&fs, diff).unwrap();
        assert_eq!(fs.read("a.txt").unwrap(), "one\nTWO\nthree\nfour\n");
        assert_eq!(fs.read("b.txt").unwrap(), "alpha\nBETA\n");
        // Second file's hunk fails: the first must not be written.
        let bad = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n one\n-TWO\n+2\n--- a/b.txt\n+++ b/b.txt\n@@ -1,1 +1,1 @@\n-nope\n+x\n";
        let err = apply(&fs, bad).unwrap_err();
        assert!(err.contains("b.txt: hunk 1"), "{err}");
        assert_eq!(
            fs.read("a.txt").unwrap(),
            "one\nTWO\nthree\nfour\n",
            "untouched"
        );
        // A hunk whose line number is off still applies where it uniquely fits.
        apply(
            &fs,
            "--- a/a.txt\n+++ b/a.txt\n@@ -9,2 +9,2 @@\n three\n-four\n+FOUR\n",
        )
        .unwrap();
        assert!(fs.read("a.txt").unwrap().ends_with("FOUR\n"));
        // New file from /dev/null.
        apply(
            &fs,
            "--- /dev/null\n+++ b/c.txt\n@@ -0,0 +1,2 @@\n+hi\n+there\n",
        )
        .unwrap();
        assert_eq!(fs.read("c.txt").unwrap(), "hi\nthere\n");
        assert!(
            apply(&fs, "not a diff")
                .unwrap_err()
                .contains("unified diff")
        );
    }
}
