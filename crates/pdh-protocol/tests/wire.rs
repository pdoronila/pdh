//! Wire-format goldens: what each message looks like as JSON, and that it
//! parses back to the same value.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use pdh_protocol::*;
use serde_json::{Value, json};

fn round_trip<T>(value: &T, golden: Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), golden);
    let back: T = serde_json::from_value(golden).unwrap();
    assert_eq!(&back, value);
}

#[test]
fn initialize_request() {
    let req = Request::new(
        1,
        Initialize {
            protocol: PROTOCOL_VERSION,
            token: "abc".into(),
            client: ClientInfo {
                name: "pdh-tui".into(),
                version: "0.1.0".into(),
            },
        }
        .into(),
    );
    round_trip(
        &req,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocol": 1, "token": "abc", "client": { "name": "pdh-tui", "version": "0.1.0" } }
        }),
    );
}

#[test]
fn every_method_round_trips() {
    let s = || "0190-abc".to_string();
    let calls: Vec<(Call, Value)> = vec![
        (
            SessionCreate {
                profile: "profiles/test/mock.toml".into(),
                workspace: "/ws".into(),
                env: [("K".to_string(), "v".to_string())].into(),
                title: None,
                patches: Vec::new(),
                safe: false,
                agent: None,
                codemax: None,
                code_mode: None,
            }
            .into(),
            json!({"method":"session.create","params":{"profile":"profiles/test/mock.toml","workspace":"/ws","env":{"K":"v"}}}),
        ),
        (
            SessionList {}.into(),
            json!({"method":"session.list","params":{}}),
        ),
        (
            SessionAttach {
                session_id: s(),
                topics: vec!["tool.call.*".into()],
                from_seq: Some(4),
                compact: false,
                env: Default::default(),
            }
            .into(),
            json!({"method":"session.attach","params":{"session_id":"0190-abc","topics":["tool.call.*"],"from_seq":4,"env":{}}}),
        ),
        (
            SessionDetach { session_id: s() }.into(),
            json!({"method":"session.detach","params":{"session_id":"0190-abc"}}),
        ),
        (
            SessionClose { session_id: s() }.into(),
            json!({"method":"session.close","params":{"session_id":"0190-abc"}}),
        ),
        (
            SessionDelete { session_id: s() }.into(),
            json!({"method":"session.delete","params":{"session_id":"0190-abc"}}),
        ),
        (
            SessionRename {
                session_id: s(),
                title: "Refactor calc".into(),
            }
            .into(),
            json!({"method":"session.rename","params":{"session_id":"0190-abc","title":"Refactor calc"}}),
        ),
        (
            ProfileList { workspace: None }.into(),
            json!({"method":"profile.list","params":{}}),
        ),
        (
            UiState {
                session_id: s(),
                plugin: "pdh.ui.changes".into(),
                view: "changes".into(),
                state: json!({"selected": "src/lib.rs"}),
            }
            .into(),
            json!({"method":"ui.state","params":{"session_id":"0190-abc","plugin":"pdh.ui.changes","view":"changes","state":{"selected":"src/lib.rs"}}}),
        ),
        (
            SessionModeSubmit {
                session_id: s(),
                mode: "auto".into(),
                text: "The plan is approved".into(),
            }
            .into(),
            json!({"method":"session.mode_submit","params":{"session_id":"0190-abc","mode":"auto","text":"The plan is approved"}}),
        ),
        (
            CommandList { session_id: s() }.into(),
            json!({"method":"command.list","params":{"session_id":"0190-abc"}}),
        ),
        (
            CommandRun {
                session_id: s(),
                name: "retry".into(),
                args: String::new(),
                context: json!({"turns": []}),
            }
            .into(),
            json!({"method":"command.run","params":{"session_id":"0190-abc","name":"retry","args":"","context":{"turns":[]}}}),
        ),
        (
            CommandComplete {
                session_id: s(),
                prefix: "@".into(),
                query: "ca".into(),
            }
            .into(),
            json!({"method":"command.complete","params":{"session_id":"0190-abc","prefix":"@","query":"ca"}}),
        ),
        (
            SessionFork {
                session_id: s(),
                turn: 2,
                env: Default::default(),
            }
            .into(),
            json!({"method":"session.fork","params":{"session_id":"0190-abc","turn":2,"env":{}}}),
        ),
        (
            SessionSearch {
                query: "calc".into(),
                limit: 5,
            }
            .into(),
            json!({"method":"session.search","params":{"query":"calc","limit":5}}),
        ),
        (
            TurnSubmit {
                session_id: s(),
                text: "hi".into(),
                images: vec![Image {
                    media_type: "image/png".into(),
                    data: "iVBO".into(),
                }],
                when: None,
            }
            .into(),
            json!({"method":"turn.submit","params":{"session_id":"0190-abc","text":"hi","images":[{"media_type":"image/png","data":"iVBO"}]}}),
        ),
        (
            TurnSubmit {
                session_id: s(),
                text: "also".into(),
                images: Vec::new(),
                when: Some(When::Steer),
            }
            .into(),
            json!({"method":"turn.submit","params":{"session_id":"0190-abc","text":"also","when":"steer"}}),
        ),
        (
            SessionMain { profile: None }.into(),
            json!({"method":"session.main","params":{}}),
        ),
        (
            SessionMainNew { profile: None }.into(),
            json!({"method":"session.main.new","params":{}}),
        ),
        (
            SessionMainNew {
                profile: Some("/p/main.toml".into()),
            }
            .into(),
            json!({"method":"session.main.new","params":{"profile":"/p/main.toml"}}),
        ),
        (
            SessionGlobal {}.into(),
            json!({"method":"session.global","params":{}}),
        ),
        (
            TurnCancel { session_id: s() }.into(),
            json!({"method":"turn.cancel","params":{"session_id":"0190-abc"}}),
        ),
        (
            TurnUnqueue {
                session_id: s(),
                id: "q1".into(),
                send: true,
            }
            .into(),
            json!({"method":"turn.unqueue","params":{"session_id":"0190-abc","id":"q1","send":true}}),
        ),
        (
            ApprovalRespond {
                session_id: s(),
                call_id: "c1".into(),
                approved: true,
                stop: false,
            }
            .into(),
            json!({"method":"approval.respond","params":{"session_id":"0190-abc","call_id":"c1","approved":true}}),
        ),
        (
            PluginList { session_id: s() }.into(),
            json!({"method":"plugin.list","params":{"session_id":"0190-abc"}}),
        ),
        (
            PluginLoad {
                session_id: s(),
                slot: "fs".into(),
                source: Some(PluginSource::Wasm("/dist/tool-fs".into())),
                config: None,
                env: None,
            }
            .into(),
            json!({"method":"plugin.load","params":{"session_id":"0190-abc","slot":"fs","source":{"wasm":"/dist/tool-fs"}}}),
        ),
        (
            PluginUnload {
                session_id: s(),
                slot: "fs".into(),
            }
            .into(),
            json!({"method":"plugin.unload","params":{"session_id":"0190-abc","slot":"fs"}}),
        ),
        (
            PluginConfigSet {
                session_id: s(),
                slot: "policy".into(),
                config: json!({"default":"ask"}),
            }
            .into(),
            json!({"method":"plugin.config.set","params":{"session_id":"0190-abc","slot":"policy","config":{"default":"ask"}}}),
        ),
        (
            LogRead {
                session_id: s(),
                from_seq: 10,
                limit: Some(100),
                topics: vec![],
                compact: false,
            }
            .into(),
            json!({"method":"log.read","params":{"session_id":"0190-abc","from_seq":10,"limit":100,"topics":[]}}),
        ),
    ];
    for (call, golden) in calls {
        let method = call.method();
        assert_eq!(golden["method"], method);
        let mut wire = golden.clone();
        wire["jsonrpc"] = json!("2.0");
        wire["id"] = json!(7);
        round_trip(&Request::new(7, call), wire);
    }
}

#[test]
fn responses_and_errors() {
    round_trip(
        &Response::ok(Id::Num(3), json!({"turn": 1})),
        json!({"jsonrpc":"2.0","id":3,"result":{"turn":1}}),
    );
    round_trip(
        &Response::err(
            Some(Id::Str("x".into())),
            RpcError::new(code::BUSY, "a turn is running"),
        ),
        json!({"jsonrpc":"2.0","id":"x","error":{"code":-32004,"message":"a turn is running"}}),
    );
    round_trip(
        &Response::err(None, RpcError::new(code::PARSE_ERROR, "bad json")),
        json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"bad json"}}),
    );
}

#[test]
fn notifications_and_server_messages() {
    let lagged = Notification::new(Notice::Lagged {
        session_id: "s".into(),
        last_seq: Some(9),
    });
    round_trip(
        &lagged,
        json!({"jsonrpc":"2.0","method":"lagged","params":{"session_id":"s","last_seq":9}}),
    );
    // A server message is told apart by shape.
    let msg: ServerMessage = serde_json::from_value(
        json!({"jsonrpc":"2.0","method":"lagged","params":{"session_id":"s","last_seq":null}}),
    )
    .unwrap();
    assert!(matches!(msg, ServerMessage::Notification(_)));
    let msg: ServerMessage =
        serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"result":null})).unwrap();
    assert!(matches!(msg, ServerMessage::Response(_)));
}

#[test]
fn event_notifications_carry_log_events() {
    let line = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/sessions/phase3-mock/session.jsonl"),
    )
    .unwrap();
    let event: Event = serde_json::from_str(line.lines().next().unwrap()).unwrap();
    let n = Notification::new(Notice::Event {
        session_id: event.session.0.to_string(),
        event: Box::new(event.clone()),
    });
    let wire = serde_json::to_value(&n).unwrap();
    assert_eq!(wire["method"], "event");
    assert_eq!(wire["params"]["event"]["seq"], 0);
    let back: Notification = serde_json::from_value(wire).unwrap();
    assert_eq!(back, n);
}

#[test]
fn malformed_requests_are_rejected() {
    for bad in [
        json!({"jsonrpc":"1.0","id":1,"method":"session.list","params":{}}),
        json!({"jsonrpc":"2.0","id":1,"method":"no.such","params":{}}),
        json!({"jsonrpc":"2.0","id":1,"method":"turn.submit","params":{"text":"no session"}}),
    ] {
        assert!(
            serde_json::from_value::<Request>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn topic_globs() {
    let g = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(topic_matches(&[], "anything"));
    assert!(topic_matches(&g(&["*"]), "tool.call.started"));
    assert!(topic_matches(&g(&["tool.call.*"]), "tool.call.started"));
    assert!(!topic_matches(&g(&["tool.call.*"]), "tool.calls"));
    assert!(topic_matches(&g(&["model.*", "session.*"]), "session.user"));
    assert!(topic_matches(&g(&["*.finished"]), "tool.call.finished"));
    assert!(!topic_matches(&g(&["plugin.mounted"]), "plugin.unmounted"));
}

#[test]
fn unknown_methods_are_recognised_old_and_new() {
    let new = RpcError::new(
        code::METHOD_NOT_FOUND,
        "unknown variant `session.mode_submit`",
    );
    assert!(new.is_unknown_method("session.mode_submit"));
    // Daemons before METHOD_NOT_FOUND answered with serde's message.
    let old = RpcError::new(
        code::INVALID_PARAMS,
        "unknown variant `session.mode_submit`, expected one of `initialize`",
    );
    assert!(old.is_unknown_method("session.mode_submit"));
    let other = RpcError::new(
        code::INVALID_PARAMS,
        "unknown variant `x`, expected one of `session.mode_submit`",
    );
    assert!(!other.is_unknown_method("session.mode_submit"));
    assert!(!RpcError::new(code::BUSY, "busy").is_unknown_method("session.mode_submit"));
}
