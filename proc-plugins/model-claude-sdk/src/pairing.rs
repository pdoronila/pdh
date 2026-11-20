//! Pairs the tool calls Claude proposes (`tool_use` blocks on stdout) with
//! the MCP requests it makes to run them, and PDH's results with both.
//!
//! The three arrive in any order: an MCP request can come before its
//! `tool_use` block has been read, and PDH can deliver a result before
//! Claude has asked for it. Nothing is dropped until its MCP request has
//! been answered, otherwise Claude waits on that request forever.

use serde_json::Value;
use tokio::sync::oneshot;

/// `(text, is_error, images)`; images as MCP image content.
pub type Answer = (String, bool, Vec<Value>);

struct Proposed {
    call_id: String,
    name: String,
    input: Value,
    mcp: Option<oneshot::Sender<Answer>>,
    result: Option<Answer>,
}

struct Request {
    name: String,
    arguments: Value,
    reply: oneshot::Sender<Answer>,
}

#[derive(Default)]
pub struct Pairing {
    proposed: Vec<Proposed>,
    unmatched: Vec<Request>,
}

impl Pairing {
    /// Claude proposed a call (a `tool_use` block).
    pub fn propose(&mut self, call_id: &str, name: &str, input: Value) {
        self.proposed.push(Proposed {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            input,
            mcp: None,
            result: None,
        });
        for r in std::mem::take(&mut self.unmatched) {
            self.attach(r.name, r.arguments, r.reply);
        }
    }

    /// Claude asked the MCP server to run a call.
    pub fn attach(&mut self, name: String, arguments: Value, reply: oneshot::Sender<Answer>) {
        let found = self
            .proposed
            .iter()
            .position(|p| p.mcp.is_none() && p.name == name && p.input == arguments);
        match found {
            Some(i) => match self.proposed[i].result.take() {
                Some(result) => {
                    let _ = reply.send(result);
                    self.proposed.remove(i);
                }
                None => self.proposed[i].mcp = Some(reply),
            },
            None => self.unmatched.push(Request {
                name,
                arguments,
                reply,
            }),
        }
    }

    /// PDH ran a proposed call: answer its MCP request, or keep the result
    /// until the request arrives.
    pub fn deliver(&mut self, call_id: &str, result: Answer) {
        let Some(i) = self.proposed.iter().position(|p| p.call_id == call_id) else {
            return;
        };
        match self.proposed[i].mcp.take() {
            Some(reply) => {
                let _ = reply.send(result);
                self.proposed.remove(i);
            }
            None => self.proposed[i].result = Some(result),
        }
    }

    /// Some MCP request is still waiting for its `tool_use` block.
    pub fn has_unmatched(&self) -> bool {
        !self.unmatched.is_empty()
    }

    #[cfg(test)]
    fn pending(&self) -> usize {
        self.proposed.len() + self.unmatched.len()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    fn request() -> (oneshot::Sender<Answer>, oneshot::Receiver<Answer>) {
        oneshot::channel()
    }

    fn answered(rx: &mut oneshot::Receiver<Answer>) -> Option<String> {
        rx.try_recv().ok().map(|(text, _, _)| text)
    }

    /// The hang seen in a real session: two calls proposed together, the
    /// first one's result delivered before Claude asked for the second.
    #[test]
    fn a_sibling_without_a_request_yet_is_not_dropped() {
        let mut p = Pairing::default();
        p.propose("a", "git.status", json!({}));
        p.propose("b", "git.diff", json!({"stat": true}));
        let (tx, mut a) = request();
        p.attach("git.status".into(), json!({}), tx);
        p.deliver("a", ("clean".into(), false, Vec::new()));
        p.deliver("b", ("1 file".into(), false, Vec::new()));
        assert_eq!(answered(&mut a).as_deref(), Some("clean"));
        let (tx, mut b) = request();
        p.attach("git.diff".into(), json!({"stat": true}), tx);
        assert_eq!(answered(&mut b).as_deref(), Some("1 file"));
        assert_eq!(p.pending(), 0);
    }

    #[test]
    fn a_request_before_its_proposal_is_paired_when_the_proposal_comes() {
        let mut p = Pairing::default();
        let (tx, mut a) = request();
        p.attach("fs.read".into(), json!({"path": "x"}), tx);
        assert!(p.has_unmatched());
        p.propose("a", "fs.read", json!({"path": "x"}));
        assert!(!p.has_unmatched());
        assert_eq!(answered(&mut a), None);
        p.deliver("a", ("text".into(), false, Vec::new()));
        assert_eq!(answered(&mut a).as_deref(), Some("text"));
        assert_eq!(p.pending(), 0);
    }

    #[test]
    fn identical_calls_pair_in_order() {
        let mut p = Pairing::default();
        p.propose("a", "shell.exec", json!({"cmd": "date"}));
        p.propose("b", "shell.exec", json!({"cmd": "date"}));
        let (tx1, mut r1) = request();
        let (tx2, mut r2) = request();
        p.attach("shell.exec".into(), json!({"cmd": "date"}), tx1);
        p.attach("shell.exec".into(), json!({"cmd": "date"}), tx2);
        p.deliver("b", ("second".into(), false, Vec::new()));
        p.deliver("a", ("first".into(), false, Vec::new()));
        assert_eq!(answered(&mut r1).as_deref(), Some("first"));
        assert_eq!(answered(&mut r2).as_deref(), Some("second"));
        assert_eq!(p.pending(), 0);
    }
}
