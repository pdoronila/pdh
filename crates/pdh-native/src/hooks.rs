//! Hooks: user-defined shell commands bound to tool calls and turn ends.
//!
//! ```toml
//! [[plugin]]
//! slot = "hooks"
//! native = "hooks"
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
//! `hook@1.before` / `after`; turn-end hooks follow `session.turn.finished`
//! and emit `session.note`, which the session store folds into the next
//! turn. Each run logs `hook.ran {hook, on, exit_code, mode, blocked}`.

use std::sync::Arc;

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};

use crate::svc;

const NOTE_BYTES: usize = 4096;

#[derive(Debug, Clone)]
struct Hook {
    name: String,
    on: String,
    tools: Vec<String>,
    paths: Vec<String>,
    command: String,
    block: bool,
    timeout_s: u64,
}

pub struct Hooks {
    manifest: Manifest,
    hooks: Vec<Hook>,
}

impl Hooks {
    pub fn new(config: &Value) -> Self {
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        let hooks = config["hooks"]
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
            .collect();
        Self {
            manifest: Manifest::new("pdh.hooks", env!("CARGO_PKG_VERSION"))
                .provides(svc("hook@1"))
                .requires(svc("exec@1")),
            hooks,
        }
    }
}

impl Plugin for Hooks {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Service {
            ctx: ctx.clone(),
            hooks: self.hooks.clone(),
        });
        if self.hooks.iter().any(|h| h.on == "end_of_turn") {
            let s = Arc::clone(&service);
            ctx.on("session.turn.finished", move |event| {
                let s = Arc::clone(&s);
                async move {
                    let notes = s.run("end_of_turn", None, event.seq).await.notes;
                    if !notes.is_empty() {
                        let text = notes.join("\n");
                        if let Err(error) = s.ctx.emit_caused(
                            "session.note",
                            json!({ "source": "hooks", "text": text }),
                            event.seq,
                        ) {
                            tracing::warn!(%error, "hooks: could not emit session.note");
                        }
                    }
                }
            })?;
        }
        ctx.provide(svc("hook@1"), service)?;
        Ok(())
    }
}

struct Service {
    ctx: Context,
    hooks: Vec<Hook>,
}

#[derive(Default)]
struct Outcome {
    notes: Vec<String>,
    block: Option<String>,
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

impl Service {
    fn matching<'a>(
        &'a self,
        on: &'a str,
        call: Option<&'a Value>,
    ) -> impl Iterator<Item = &'a Hook> + 'a {
        let tool = call.and_then(|c| c["name"].as_str()).unwrap_or_default();
        let paths = call.map(touched_paths).unwrap_or_default();
        self.hooks.iter().filter(move |h| {
            let on_matches = h.on == on || (on == "after_tool" && h.on == "after_edit");
            on_matches
                && (h.tools.is_empty() || h.tools.iter().any(|g| glob(g, tool)))
                && (h.paths.is_empty() || paths.iter().any(|p| h.paths.iter().any(|g| glob(g, p))))
        })
    }

    async fn run(&self, on: &str, call: Option<&Value>, cause: u64) -> Outcome {
        let mut outcome = Outcome::default();
        let hooks: Vec<Hook> = self.matching(on, call).cloned().collect();
        for hook in hooks {
            let tool = call.and_then(|c| c["name"].as_str()).unwrap_or_default();
            let files = call.map(touched_paths).unwrap_or_default().join(" ");
            let cmd = format!(
                "export PDH_HOOK={} PDH_TOOL={} PDH_FILES={}; {}",
                quote(&hook.name),
                quote(tool),
                quote(&files),
                hook.command
            );
            let args = json!({
                "cmd": cmd, "call_id": format!("hook:{}", hook.name), "cause": cause,
                "timeout_s": hook.timeout_s, "quiet": true, "max_bytes": 64 * 1024,
            });
            let result = match self.ctx.inject(&svc("exec@1")).ok().flatten() {
                Some(exec) => exec.call("run", args).await.map_err(|e| e.to_string()),
                None => Err("no exec@1 provider".to_owned()),
            };
            let (code, text) = match &result {
                Ok(v) => {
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
                Err(e) => (-1, e.clone()),
            };
            let text = text.trim();
            let clipped: String = if text.len() > NOTE_BYTES {
                let start = text.len() - NOTE_BYTES;
                let start = (start..text.len())
                    .find(|i| text.is_char_boundary(*i))
                    .unwrap_or(start);
                format!("…{}", &text[start..])
            } else {
                text.to_owned()
            };
            let blocked = hook.block && code != 0;
            let _ = self.ctx.emit_caused(
                "hook.ran",
                json!({ "hook": hook.name, "on": on, "tool": tool, "exit_code": code,
                        "mode": if hook.block { "block" } else { "annotate" }, "blocked": blocked,
                        "output": clipped }),
                cause,
            );
            if blocked {
                let msg = format!("[hook {}] exited {code}: {clipped}", hook.name);
                outcome.block = Some(match outcome.block.take() {
                    Some(prev) => format!("{prev}\n{msg}"),
                    None => msg,
                });
                if on == "end_of_turn" {
                    outcome.notes.push(outcome.block.take().unwrap_or_default());
                }
            } else if !clipped.is_empty() {
                let status = if code == 0 {
                    String::new()
                } else {
                    format!(" (exit {code})")
                };
                outcome
                    .notes
                    .push(format!("[hook {}]{status} {clipped}", hook.name));
            }
        }
        outcome
    }
}

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            let cause = args["cause"].as_u64().unwrap_or(0);
            let call = &args["call"];
            let outcome = match method {
                "before" => self.run("before_tool", Some(call), cause).await,
                // After hooks fire for successful calls only: a failed edit
                // changed nothing worth checking.
                "after" if args["status"] == "ok" => {
                    self.run("after_tool", Some(call), cause).await
                }
                "after" => Outcome::default(),
                other => return Err(ServiceError::UnknownMethod(other.to_owned())),
            };
            Ok(json!({ "notes": outcome.notes, "block": outcome.block }))
        })
    }
}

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
}
