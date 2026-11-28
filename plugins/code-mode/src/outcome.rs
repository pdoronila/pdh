//! What `code.run` returns, always in one shape (ADR 0030, decision 5):
//! `{ok, value | error: {kind, message, line}, logs, truncated, calls}`.
//! Value and logs together are cut to `max_output_bytes`, each cut marked.

use serde_json::{Value, json};

/// Why a script failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The script doesn't compile.
    Syntax,
    /// It threw (or rejected) and nothing caught it.
    Runtime,
    /// It ran past its deadline.
    Timeout,
    /// It tried more tool calls than `max_calls`.
    MaxCalls,
    /// A human answered a nested call's approval with "deny and stop".
    Stopped,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Syntax => "syntax",
            Kind::Runtime => "runtime",
            Kind::Timeout => "timeout",
            Kind::MaxCalls => "max_calls",
            Kind::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScriptError {
    pub kind: Kind,
    pub message: String,
    pub line: Option<u64>,
}

impl ScriptError {
    pub fn new(kind: Kind, message: impl Into<String>) -> ScriptError {
        ScriptError {
            kind,
            message: message.into(),
            line: None,
        }
    }
}

/// One nested call, in the order it was dispatched.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub call_id: String,
    pub name: String,
    /// The registry's status (`ok`, `error`, `denied`, ...); `cancelled`
    /// when the script ended before it finished.
    pub status: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub result: Result<Value, ScriptError>,
    pub logs: Vec<String>,
    pub calls: Vec<Call>,
}

/// The longest error message kept, whatever `max_output_bytes` is.
const MAX_MESSAGE: usize = 4096;

/// `text` cut to at most `max` bytes (on a char boundary), marked when cut.
pub fn cut(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let marker = format!(" …[cut: {} bytes in all]", text.len());
    let mut keep = max.saturating_sub(marker.len());
    while !text.is_char_boundary(keep) {
        keep -= 1;
    }
    (format!("{}{marker}", &text[..keep]), true)
}

impl Outcome {
    pub fn ok(&self) -> bool {
        self.result.is_ok()
    }

    /// The result JSON. The value comes first in the byte budget; logs get
    /// what is left, oldest first. A value too big is returned as its JSON
    /// text, cut.
    pub fn render(&self, max_bytes: usize) -> Value {
        let mut truncated = false;
        let mut used = 0;
        let mut out = json!({ "ok": self.ok() });
        match &self.result {
            Ok(value) => {
                let text = value.to_string();
                if text.len() > max_bytes {
                    let (cut_text, _) = cut(&text, max_bytes);
                    used = cut_text.len();
                    out["value"] = Value::String(cut_text);
                    truncated = true;
                } else {
                    used = text.len();
                    out["value"] = value.clone();
                }
            }
            Err(e) => {
                let (message, was_cut) = cut(&e.message, MAX_MESSAGE);
                truncated |= was_cut;
                out["error"] =
                    json!({ "kind": e.kind.as_str(), "message": message, "line": e.line });
            }
        }
        let mut logs = Vec::new();
        for (i, line) in self.logs.iter().enumerate() {
            let left = max_bytes.saturating_sub(used);
            if line.len() <= left {
                used += line.len();
                logs.push(Value::String(line.clone()));
                continue;
            }
            truncated = true;
            let rest = self.logs.len() - i;
            let note = format!("…[{rest} more log line(s) cut]");
            if left > note.len() + 64 {
                logs.push(Value::String(cut(line, left - note.len()).0));
                if rest > 1 {
                    logs.push(Value::String(format!(
                        "…[{} more log line(s) cut]",
                        rest - 1
                    )));
                }
            } else {
                logs.push(Value::String(note));
            }
            break;
        }
        out["logs"] = Value::Array(logs);
        out["truncated"] = Value::Bool(truncated);
        out["calls"] = self
            .calls
            .iter()
            .map(|c| json!({ "call_id": c.call_id, "name": c.name, "status": c.status }))
            .collect();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(n: u32, status: &str) -> Call {
        Call {
            call_id: format!("p:{n}"),
            name: "fs.read".into(),
            status: status.into(),
        }
    }

    #[test]
    fn a_finished_script_has_its_value_logs_and_calls() {
        let o = Outcome {
            result: Ok(json!({ "n": 3 })),
            logs: vec!["hi".into()],
            calls: vec![call(1, "ok"), call(2, "error")],
        };
        assert_eq!(
            o.render(1024),
            json!({
                "ok": true, "value": { "n": 3 }, "logs": ["hi"], "truncated": false,
                "calls": [
                    { "call_id": "p:1", "name": "fs.read", "status": "ok" },
                    { "call_id": "p:2", "name": "fs.read", "status": "error" },
                ],
            })
        );
    }

    #[test]
    fn a_failed_script_keeps_its_partial_results() {
        let o = Outcome {
            result: Err(ScriptError {
                kind: Kind::Runtime,
                message: "Error: boom".into(),
                line: Some(2),
            }),
            logs: vec!["before".into()],
            calls: vec![call(1, "ok")],
        };
        let out = o.render(1024);
        assert_eq!(out["ok"], false);
        assert!(out.get("value").is_none());
        assert_eq!(
            out["error"],
            json!({ "kind": "runtime", "message": "Error: boom", "line": 2 })
        );
        assert_eq!(out["logs"], json!(["before"]));
        assert_eq!(out["calls"][0]["call_id"], "p:1");
        let none = Outcome {
            result: Err(ScriptError::new(Kind::Timeout, "late")),
            logs: vec![],
            calls: vec![],
        };
        assert_eq!(none.render(1024)["error"]["line"], Value::Null);
        assert_eq!(none.render(1024)["error"]["kind"], "timeout");
    }

    #[test]
    fn kinds_have_stable_names() {
        let names = [
            Kind::Syntax,
            Kind::Runtime,
            Kind::Timeout,
            Kind::MaxCalls,
            Kind::Stopped,
        ]
        .map(Kind::as_str);
        assert_eq!(
            names,
            ["syntax", "runtime", "timeout", "max_calls", "stopped"]
        );
    }

    #[test]
    fn cut_marks_and_respects_char_boundaries() {
        assert_eq!(cut("short", 10), ("short".into(), false));
        let (text, was_cut) = cut(&"é".repeat(100), 60);
        assert!(was_cut && text.len() <= 60, "{text}");
        assert!(text.ends_with("…[cut: 200 bytes in all]"), "{text}");
        assert!(text.starts_with('é'));
    }

    #[test]
    fn a_big_value_is_cut_to_the_budget_and_logs_get_the_rest() {
        let big = Outcome {
            result: Ok(json!("x".repeat(5000))),
            logs: vec!["log".into()],
            calls: vec![],
        };
        let out = big.render(1024);
        assert_eq!(out["truncated"], true);
        let value = out["value"].as_str().unwrap();
        assert!(value.len() <= 1024 && value.contains("…[cut: 5002 bytes in all]"));
        assert_eq!(out["logs"], json!(["…[1 more log line(s) cut]"]));

        let chatty = Outcome {
            result: Ok(json!(1)),
            logs: (0..100)
                .map(|i| format!("{i:03}{}", "-".repeat(97)))
                .collect(),
            calls: vec![],
        };
        let out = chatty.render(1024);
        assert_eq!(out["truncated"], true);
        let logs: Vec<&str> = out["logs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l.as_str().unwrap())
            .collect();
        assert!(logs.iter().map(|l| l.len()).sum::<usize>() <= 1024 + 64);
        assert!(logs[0].starts_with("000"));
        assert!(logs.last().unwrap().ends_with("more log line(s) cut]"));
        assert_eq!(
            Outcome {
                result: Ok(json!(1)),
                logs: vec!["a".into()],
                calls: vec![]
            }
            .render(1024)["truncated"],
            false
        );
    }
}
