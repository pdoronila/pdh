//! Git command lines and output parsing.

use serde_json::{Value, json};

use crate::glue::quote;

/// A ref, remote or path argument: nothing git could take as an option.
fn word<'a>(what: &str, v: &'a str) -> Result<&'a str, String> {
    if v.is_empty()
        || v.starts_with('-')
        || v.contains(['\n', '\0'])
        || v.contains("..") && what != "path"
    {
        return Err(format!("bad {what} {v:?}"));
    }
    if what == "path" && (v.starts_with('/') || v.split('/').any(|c| c == "..")) {
        return Err(format!(
            "{v}: use a path relative to the workspace, without `..`"
        ));
    }
    if what != "path" && v.contains(char::is_whitespace) {
        return Err(format!("bad {what} {v:?}"));
    }
    Ok(v)
}

const FORCE: &[&str] = &["force", "force_with_lease", "hard", "reset"];

pub fn command(tool: &str, input: &Value) -> Result<String, String> {
    if let Some(flag) = FORCE.iter().find(|f| input.get(**f).is_some()) {
        return Err(format!(
            "{tool}: `{flag}` is refused; PDH never force-pushes or rewrites history. Ask the user to do it."
        ));
    }
    let path = |input: &Value| -> Result<String, String> {
        Ok(match input["path"].as_str().filter(|p| !p.is_empty()) {
            Some(p) => format!(" -- {}", quote(word("path", p)?)),
            None => String::new(),
        })
    };
    Ok(match tool {
        "git.status" => "git status --porcelain=v1 --branch".into(),
        "git.diff" => format!(
            "git --no-pager diff --no-color{}{}{}",
            if input["staged"] == true {
                " --cached"
            } else {
                ""
            },
            if input["stat"] == true { " --stat" } else { "" },
            path(input)?
        ),
        "git.log" => format!(
            "git --no-pager log -n {} --date=short --format='%h%x09%an%x09%ad%x09%s'{}",
            input["n"].as_u64().unwrap_or(10).clamp(1, 200),
            path(input)?
        ),
        "git.branch" => match input["name"].as_str().filter(|n| !n.is_empty()) {
            None => "git branch --format='%(HEAD)%09%(refname:short)'".into(),
            Some(n) => format!(
                "git switch{} {}",
                if input["create"] == true { " -c" } else { "" },
                quote(word("branch", n)?)
            ),
        },
        "git.commit" => {
            let msg = input["message"]
                .as_str()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .ok_or("git.commit needs a `message`")?;
            let add = if input["all"] == true {
                "git add -A".to_owned()
            } else {
                let paths: Vec<&str> = input["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if paths.is_empty() {
                    return Err("git.commit needs `paths` or all=true".into());
                }
                let quoted: Result<Vec<String>, String> =
                    paths.iter().map(|p| word("path", p).map(quote)).collect();
                format!("git add -- {}", quoted?.join(" "))
            };
            format!(
                "{add} && git commit -q -m {} && git log -1 --format='%H%x09%s'",
                quote(msg)
            )
        }
        "git.push" => {
            let remote = word("remote", input["remote"].as_str().unwrap_or("origin"))?;
            let branch = match input["branch"].as_str() {
                Some(b) => quote(word("branch", b)?),
                None => "\"$(git branch --show-current)\"".into(),
            };
            format!("git push {} {branch} 2>&1", quote(remote))
        }
        other => return Err(format!("unknown tool {other}")),
    })
}

pub fn parse(tool: &str, out: &Value) -> Result<Value, String> {
    let stdout = out["stdout"].as_str().unwrap_or_default();
    if out["exit_code"].as_i64() != Some(0) {
        let stderr = out["stderr"].as_str().unwrap_or_default().trim();
        let msg = if stderr.is_empty() {
            stdout.trim()
        } else {
            stderr
        };
        return Err(format!("{tool} failed: {msg}"));
    }
    let truncated = out["truncated"] == true;
    Ok(match tool {
        "git.status" => {
            let mut lines = stdout.lines();
            let head = lines
                .next()
                .and_then(|l| l.strip_prefix("## "))
                .unwrap_or_default();
            let branch = head.split("...").next().unwrap_or(head);
            let changes: Vec<Value> = lines
                .filter(|l| l.len() > 3)
                .map(|l| json!({ "status": l[..2].trim(), "path": &l[3..] }))
                .collect();
            json!({ "branch": branch, "tracking": head, "clean": changes.is_empty(), "changes": changes })
        }
        "git.log" => json!({ "commits": stdout.lines().map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            json!({ "hash": f.first(), "author": f.get(1), "date": f.get(2), "subject": f.get(3) })
        }).collect::<Vec<_>>() }),
        "git.branch" if stdout.contains('\t') => json!({ "branches": stdout.lines().map(|l| {
            let (head, name) = l.split_once('\t').unwrap_or(("", l));
            json!({ "name": name, "current": head == "*" })
        }).collect::<Vec<_>>() }),
        "git.commit" => {
            let (hash, subject) = stdout
                .trim()
                .split_once('\t')
                .unwrap_or((stdout.trim(), ""));
            json!({ "commit": hash, "subject": subject })
        }
        _ => json!({ "output": stdout, "stderr": out["stderr"], "truncated": truncated }),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn force_and_option_injection_are_refused() {
        assert!(
            command("git.push", &json!({"force": true}))
                .unwrap_err()
                .contains("refused")
        );
        assert!(command("git.push", &json!({"branch": "--force"})).is_err());
        assert!(command("git.push", &json!({"remote": "origin +main"})).is_err());
        assert!(command("git.branch", &json!({"name": "-D"})).is_err());
        assert!(command("git.diff", &json!({"path": "../x"})).is_err());
        assert!(
            command("git.commit", &json!({"message": "x"}))
                .unwrap_err()
                .contains("paths")
        );
        assert_eq!(
            command(
                "git.commit",
                &json!({"message": "fix: it's done", "paths": ["a b.rs"]})
            )
            .unwrap(),
            r"git add -- 'a b.rs' && git commit -q -m 'fix: it'\''s done' && git log -1 --format='%H%x09%s'"
        );
        assert_eq!(
            command("git.push", &json!({})).unwrap(),
            "git push 'origin' \"$(git branch --show-current)\" 2>&1"
        );
    }

    #[test]
    fn outputs_are_structured() {
        let ok = |s: &str| json!({"exit_code": 0, "stdout": s});
        let v = parse(
            "git.status",
            &ok("## main...origin/main [ahead 1]\n M src/a.rs\n?? new.rs\n"),
        )
        .unwrap();
        assert_eq!(v["branch"], "main");
        assert_eq!(v["changes"][1], json!({"status": "??", "path": "new.rs"}));
        let v = parse("git.commit", &ok("abc123\tfix: it\n")).unwrap();
        assert_eq!(v, json!({"commit": "abc123", "subject": "fix: it"}));
        let v = parse("git.branch", &ok("*\tmain\n \tdev\n")).unwrap();
        assert_eq!(v["branches"][0], json!({"name": "main", "current": true}));
        let err = parse(
            "git.commit",
            &json!({"exit_code": 1, "stdout": "nothing to commit", "stderr": ""}),
        )
        .unwrap_err();
        assert!(err.contains("nothing to commit"));
    }
}
