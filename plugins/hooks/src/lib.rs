//! Hooks (world `service-plugin`): user-defined shell commands bound to
//! tool calls and turn ends.
//!
//! ```toml
//! [[plugin]]
//! slot = "hooks"
//! wasm = "../plugins-dist/hooks"
//! config = { hooks = [
//!   { name = "cargo-check", on = "after_edit", paths = ["**/*.rs"],
//!     command = "cargo check --quiet --message-format short", mode = "annotate" },
//! ] }
//! ```
//!
//! - `on`: `before_tool`, `after_tool`, `after_edit` (`after_tool` for
//!   `edit.*`/`fs.write` that succeeded) or `end_of_turn`.
//! - `tools` / `paths`: globs a call must match (tool name; the paths it
//!   touches). Empty means any.
//! - `mode`: `annotate` adds the output (when non-empty) to what the model
//!   sees; `block` stops the action when the command exits non-zero: a
//!   `before_tool` hook finishes the call as `blocked`, an after hook turns
//!   the result into an error, an end-of-turn hook's output becomes a note.
//!
//! Commands run through `exec@1` (sandboxed when the profile has a sandbox)
//! with `PDH_HOOK`, `PDH_TOOL` and `PDH_FILES` exported. The registry asks
//! `hook@1.before` / `after {call, status, cause}`; turn-end hooks follow
//! the `session.turn.finished` event and emit `session.note`, which the
//! session store folds into the next turn. Each run logs `hook.ran {hook,
//! on, tool, exit_code, mode, blocked, output}`; the host links it to the
//! tool call or turn end that caused it.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "service-plugin",
});

use exports::pdh::core::service::Guest;
use pdh::core::host;
use serde_json::{Value, json};

const NOTE_BYTES: usize = 4096;

struct Hooks;

#[derive(Debug, Clone, PartialEq)]
pub struct Hook {
    pub name: String,
    pub on: String,
    pub tools: Vec<String>,
    pub paths: Vec<String>,
    pub command: String,
    pub block: bool,
    pub timeout_s: u64,
}

pub fn hooks(config: &Value) -> Vec<Hook> {
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    config["hooks"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, h)| {
            let on = h["on"].as_str()?.to_owned();
            let command = h["command"].as_str()?.to_owned();
            let mut tools = strings(&h["tools"]);
            if on == "after_edit" && tools.is_empty() {
                tools = vec!["edit.*".into(), "fs.write".into()];
            }
            Some(Hook {
                name: h["name"]
                    .as_str()
                    .map_or_else(|| format!("hook-{i}"), str::to_owned),
                on,
                tools,
                paths: strings(&h["paths"]),
                command,
                block: h["mode"] == "block",
                timeout_s: h["timeout_s"].as_u64().unwrap_or(120),
            })
        })
        .collect()
}

/// The workspace paths a tool call touches, from its input.
pub fn touched_paths(call: &Value) -> Vec<String> {
    let input = &call["input"];
    let mut paths: Vec<String> = ["path", "file"]
        .iter()
        .filter_map(|k| input[k].as_str().map(str::to_owned))
        .collect();
    if let Some(diff) = input["diff"].as_str() {
        for line in diff.lines() {
            if let Some(p) = line.strip_prefix("+++ ") {
                let p = p.split('\t').next().unwrap_or(p).trim();
                if p != "/dev/null" {
                    paths.push(p.strip_prefix("b/").unwrap_or(p).to_owned());
                }
            }
        }
    }
    paths
}

/// Glob match: `**` spans directories, `*` doesn't cross `/`, `?` is one
/// character. A pattern without `/` matches the file name anywhere.
pub fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[u8], t: &[u8]) -> bool {
        match (p.first(), t.first()) {
            (None, None) => true,
            (Some(b'*'), _) if p.get(1) == Some(&b'*') => {
                let rest = p[2..].strip_prefix(b"/").unwrap_or(&p[2..]);
                (0..=t.len()).any(|i| go(rest, &t[i..]))
            }
            (Some(b'*'), _) => (0..=t.len())
                .take_while(|&i| i == 0 || t[i - 1] != b'/')
                .any(|i| go(&p[1..], &t[i..])),
            (Some(b'?'), Some(c)) if *c != b'/' => go(&p[1..], &t[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &t[1..]),
            _ => false,
        }
    }
    let text = text.strip_prefix("./").unwrap_or(text);
    if !pattern.contains('/') {
        let name = text.rsplit('/').next().unwrap_or(text);
        return go(pattern.as_bytes(), name.as_bytes());
    }
    go(pattern.as_bytes(), text.as_bytes())
}

fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The hooks for event `on` that match `call`.
pub fn matching<'a>(hooks: &'a [Hook], on: &str, call: Option<&Value>) -> Vec<&'a Hook> {
    let tool = call.and_then(|c| c["name"].as_str()).unwrap_or_default();
    let paths = call.map(touched_paths).unwrap_or_default();
    hooks
        .iter()
        .filter(|h| {
            let on_matches = h.on == on || (on == "after_tool" && h.on == "after_edit");
            on_matches
                && (h.tools.is_empty() || h.tools.iter().any(|g| glob(g, tool)))
                && (h.paths.is_empty() || paths.iter().any(|p| h.paths.iter().any(|g| glob(g, p))))
        })
        .collect()
}

/// The last `NOTE_BYTES` of `text`, trimmed.
pub fn clip(text: &str) -> String {
    let text = text.trim();
    if text.len() <= NOTE_BYTES {
        return text.to_owned();
    }
    let start = text.len() - NOTE_BYTES;
    let start = (start..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(start);
    format!("…{}", &text[start..])
}

#[derive(Default, Debug, PartialEq)]
pub struct Outcome {
    pub notes: Vec<String>,
    pub block: Option<String>,
}

impl Outcome {
    /// Records one hook's run: its exit code and clipped output.
    pub fn add(&mut self, hook: &Hook, on: &str, code: i64, output: &str) {
        if hook.block && code != 0 {
            let msg = format!("[hook {}] exited {code}: {output}", hook.name);
            self.block = Some(match self.block.take() {
                Some(prev) => format!("{prev}\n{msg}"),
                None => msg,
            });
            if on == "end_of_turn" {
                self.notes.push(self.block.take().unwrap_or_default());
            }
        } else if !output.is_empty() {
            let status = if code == 0 {
                String::new()
            } else {
                format!(" (exit {code})")
            };
            self.notes
                .push(format!("[hook {}]{status} {output}", hook.name));
        }
    }
}

fn emit(topic: &str, payload: Value) {
    host::emit(topic, &payload.to_string());
}

async fn run(hooks: &[Hook], on: &str, call: Option<&Value>, cause: Option<u64>) -> Outcome {
    let mut outcome = Outcome::default();
    let tool = call.and_then(|c| c["name"].as_str()).unwrap_or_default();
    let files = call.map(touched_paths).unwrap_or_default().join(" ");
    for hook in matching(hooks, on, call) {
        let cmd = format!(
            "export PDH_HOOK={} PDH_TOOL={} PDH_FILES={}; {}",
            quote(&hook.name),
            quote(tool),
            quote(&files),
            hook.command
        );
        let mut args = json!({
            "cmd": cmd, "call_id": format!("hook:{}", hook.name),
            "timeout_s": hook.timeout_s, "quiet": true, "max_bytes": 64 * 1024,
        });
        if let Some(cause) = cause {
            args["cause"] = cause.into();
        }
        let result = host::call_service("exec@1".into(), "run".into(), args.to_string()).await;
        let (code, text) = match result.map(|t| serde_json::from_str::<Value>(&t)) {
            Ok(Ok(v)) => {
                let out = format!(
                    "{}{}",
                    v["stdout"].as_str().unwrap_or_default(),
                    v["stderr"].as_str().unwrap_or_default()
                );
                let code = if v["timed_out"] == true {
                    -1
                } else {
                    v["exit_code"].as_i64().unwrap_or(-1)
                };
                (code, out)
            }
            Ok(Err(e)) => (-1, format!("exec@1 returned non-JSON: {e}")),
            Err(e) => (-1, e),
        };
        let output = clip(&text);
        emit(
            "hook.ran",
            json!({ "hook": hook.name, "on": on, "tool": tool, "exit_code": code,
                    "mode": if hook.block { "block" } else { "annotate" },
                    "blocked": hook.block && code != 0, "output": output }),
        );
        outcome.add(hook, on, code, &output);
    }
    outcome
}

impl Guest for Hooks {
    async fn call(method: String, args: String) -> Result<String, String> {
        let args: Value = serde_json::from_str(&args).unwrap_or_default();
        let config: Value = serde_json::from_str(&host::config()).unwrap_or_default();
        let hooks = hooks(&config);
        let cause = args["cause"].as_u64();
        let call = &args["call"];
        let outcome = match method.as_str() {
            "before" => run(&hooks, "before_tool", Some(call), cause).await,
            // After hooks fire for successful calls only: a failed edit
            // changed nothing worth checking.
            "after" if args["status"] == "ok" => run(&hooks, "after_tool", Some(call), cause).await,
            "after" => Outcome::default(),
            // `[events] subscribe = ["session.turn.finished"]`.
            "event" => {
                if args["topic"] == "session.turn.finished" {
                    let notes = run(&hooks, "end_of_turn", None, cause).await.notes;
                    if !notes.is_empty() {
                        emit(
                            "session.note",
                            json!({ "source": "hooks", "text": notes.join("\n") }),
                        );
                    }
                }
                return Ok("null".into());
            }
            other => return Err(format!("unknown method {other}")),
        };
        Ok(json!({ "notes": outcome.notes, "block": outcome.block }).to_string())
    }
}

export!(Hooks);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob("**/*.rs", "crates/a/src/lib.rs"));
        assert!(glob("**/*.rs", "lib.rs"));
        assert!(glob("*.rs", "crates/a/src/lib.rs"), "basename match");
        assert!(!glob("src/*.rs", "src/a/b.rs"));
        assert!(glob("edit.*", "edit.replace"));
        assert!(!glob("edit.*", "fs.write"));
        assert!(glob("fs.write", "fs.write"));
    }

    #[test]
    fn paths_from_calls() {
        let call = json!({ "name": "edit.patch", "input": { "diff": "--- a/x.rs\n+++ b/x.rs\n@@\n--- /dev/null\n+++ b/new.rs\n" } });
        assert_eq!(touched_paths(&call), ["x.rs", "new.rs"]);
        assert_eq!(
            touched_paths(&json!({ "input": { "path": "a.rs" } })),
            ["a.rs"]
        );
    }

    #[test]
    fn after_edit_hooks_match_successful_edits_of_their_paths() {
        let hs = hooks(&json!({ "hooks": [
            { "on": "after_edit", "paths": ["**/*.rs"], "command": "cargo check" },
            { "name": "gate", "on": "before_tool", "tools": ["git.*"], "command": "false", "mode": "block" },
        ] }));
        assert_eq!(hs[0].name, "hook-0");
        assert_eq!(hs[0].tools, ["edit.*", "fs.write"]);
        let edit = json!({ "name": "edit.replace", "input": { "path": "src/lib.rs" } });
        assert_eq!(matching(&hs, "after_tool", Some(&edit)).len(), 1);
        let md = json!({ "name": "edit.replace", "input": { "path": "README.md" } });
        assert!(matching(&hs, "after_tool", Some(&md)).is_empty());
        let git = json!({ "name": "git.status", "input": {} });
        assert_eq!(matching(&hs, "before_tool", Some(&git))[0].name, "gate");
    }

    #[test]
    fn blocking_hooks_block_and_annotating_ones_note() {
        let hs = hooks(&json!({ "hooks": [
            { "name": "b", "on": "before_tool", "command": "x", "mode": "block" },
            { "name": "a", "on": "before_tool", "command": "x" },
        ] }));
        let mut o = Outcome::default();
        o.add(&hs[0], "before_tool", 3, "nope");
        o.add(&hs[1], "before_tool", 1, "warn");
        o.add(&hs[1], "before_tool", 0, "");
        assert_eq!(o.block.as_deref(), Some("[hook b] exited 3: nope"));
        assert_eq!(o.notes, ["[hook a] (exit 1) warn"]);
        // At a turn end a block becomes a note.
        let mut end = Outcome::default();
        end.add(&hs[0], "end_of_turn", 2, "dirty");
        assert_eq!(
            (end.block, end.notes),
            (None, vec!["[hook b] exited 2: dirty".to_owned()])
        );
        assert!(clip(&"x".repeat(NOTE_BYTES + 10)).starts_with('…'));
    }
}
