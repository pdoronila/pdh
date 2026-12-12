use serde_json::json;

use super::*;

const PLAN: &str = "The plan is approved.";

fn info(id: &str) -> SessionInfo {
    serde_json::from_value(json!({
        "session_id": id, "title": null, "profile": "/p/coding.toml",
        "workspace": "/w", "state": "idle", "head": null, "updated": null, "turns": 1,
    }))
    .unwrap()
}

fn now(composer: &str) -> Now<'_> {
    Now {
        current: Some("s"),
        composer,
        ..nowhere()
    }
}

/// No session on screen.
fn nowhere() -> Now<'static> {
    Now {
        current: None,
        sessions: &[],
        composer: "",
        at: Instant::now(),
    }
}

fn approve() -> Update {
    Update::CommandResult(json!([
        { "action": { "kind": "mode", "mode": "auto" } },
        { "submit": PLAN },
    ]))
}

fn settings(session: &str, v: Value) -> Update {
    Update::Configured {
        session: session.into(),
        settings: v,
    }
}

fn run(c: &mut Controller, action: Value) -> Vec<Effect> {
    c.update(Update::CommandResult(json!({ "action": action })), &now(""))
}

fn composer(effects: &[Effect]) -> Option<&str> {
    effects.iter().rev().find_map(|e| match e {
        Effect::Shell(Shell::SetComposer(t)) => Some(t.as_str()),
        _ => None,
    })
}

fn daemon(effects: &[Effect]) -> Vec<&Request> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Daemon(r) => Some(r),
            Effect::Shell(_) => None,
        })
        .collect()
}

#[test]
fn a_mode_then_a_submit_is_one_request() {
    let mut c = Controller::new("pdh-x");
    let out = c.update(approve(), &now(""));
    assert_eq!(
        daemon(&out),
        [&Request::Change(Change::ModeSubmit {
            session: "s".into(),
            mode: "auto".into(),
            text: PLAN.into(),
        })]
    );
    assert!(
        !out.iter()
            .any(|e| matches!(e, Effect::Shell(Shell::Submit { .. }))),
        "never sent on its own: {out:?}"
    );
    assert_eq!(composer(&out), Some(PLAN), "kept until the daemon took it");
    // A mode with no submit after it only sets the mode.
    let out = run(&mut c, json!({ "kind": "mode", "mode": "auto" }));
    assert_eq!(
        out,
        [change(Change::configure("s", Set::Mode("auto".into())))]
    );
}

#[test]
fn a_mode_then_send_gives_the_draft_back() {
    let done = || Update::Submitted {
        session: "s".into(),
        text: PLAN.into(),
    };
    let failed = || Update::NotSubmitted {
        session: "s".into(),
        text: PLAN.into(),
        why: "busy".into(),
    };
    let mut c = Controller::new("pdh-x");
    // Taken: the draft is back, or the composer empty.
    c.update(approve(), &now("half a thought"));
    assert_eq!(
        composer(&c.update(done(), &now(PLAN))),
        Some("half a thought")
    );
    c.update(approve(), &now(""));
    assert_eq!(composer(&c.update(done(), &now(PLAN))), Some(""));
    // What was typed meanwhile stays.
    c.update(approve(), &now(""));
    assert_eq!(composer(&c.update(done(), &now("new words"))), None);
    // Refused: the text stays, with the draft under it and the reason shown.
    c.update(approve(), &now("half a thought"));
    let out = c.update(failed(), &now(PLAN));
    let both = format!("{PLAN}\n\nhalf a thought");
    assert_eq!(composer(&out), Some(both.as_str()));
    assert!(out.contains(&Effect::Shell(Shell::Note("busy".into()))));
    // Approved again: the same draft, not the text twice.
    assert_eq!(composer(&c.update(approve(), &now(&both))), Some(PLAN));
    assert_eq!(
        composer(&c.update(done(), &now(PLAN))),
        Some("half a thought")
    );
    // Clicked twice before the answer: still the first draft.
    c.update(approve(), &now("half a thought"));
    c.update(approve(), &now(PLAN));
    assert_eq!(
        composer(&c.update(done(), &now(PLAN))),
        Some("half a thought")
    );
}

#[test]
fn a_new_session_keeps_the_agent_and_modes() {
    let mut c = Controller::new("pdh-x");
    let sessions = [info("s")];
    let here = Now {
        sessions: &sessions,
        ..now("")
    };
    let new = |c: &mut Controller, here: &Now<'_>| {
        c.update(
            Update::CommandResult(json!({ "action": { "kind": "new", "title": "Next" } })),
            here,
        )
    };
    c.update(
        settings(
            "s",
            json!({ "mode": "plan", "agent": "planner", "codemax": true, "code_mode": false }),
        ),
        &here,
    );
    assert_eq!(
        daemon(&new(&mut c, &here)),
        [&Request::Create(NewSession {
            profile: "/p/coding.toml".into(),
            workspace: "/w".into(),
            agent: Some("planner".into()),
            title: Some("Next".into()),
            patches: Vec::new(),
            codemax: Some(true),
            code_mode: Some(false),
        })]
    );
    // A session whose settings are unknown leaves them to Settings.
    let sessions = [info("t")];
    let there = Now {
        current: Some("t"),
        sessions: &sessions,
        ..now("")
    };
    let out = new(&mut c, &there);
    assert!(
        matches!(daemon(&out)[..], [Request::Create(n)] if n.agent.is_none() && n.codemax.is_none()),
        "{out:?}"
    );
    // No profile known: the client asks.
    let out = new(&mut c, &now(""));
    assert!(out.contains(&Effect::Shell(Shell::NewSession)), "{out:?}");
    assert!(daemon(&out).is_empty());
}

#[test]
fn a_fork_gets_its_message_and_a_failed_one_leaves_none_behind() {
    let mut c = Controller::new("pdh-x");
    let fork = json!({ "kind": "fork", "turn": 2, "submit": "again" });
    let out = run(&mut c, fork.clone());
    assert_eq!(
        daemon(&out),
        [&Request::Fork {
            session: "s".into(),
            turn: 2
        }]
    );
    assert_eq!(
        c.update(Update::Forked("f".into()), &now("")),
        [
            Effect::Shell(Shell::SwitchTo("f".into())),
            status("forked"),
            Effect::Shell(Shell::Submit {
                session: "f".into(),
                text: "again".into(),
                when: When::Queue,
            })
        ]
    );
    run(&mut c, json!({ "kind": "fork", "turn": 0, "insert": "go" }));
    assert_eq!(
        composer(&c.update(Update::Forked("f".into()), &now(""))),
        Some("go")
    );
    // Failed: the message is back in the composer, not in the next fork.
    run(&mut c, fork.clone());
    let out = c.update(Update::ForkFailed("no".into()), &now(""));
    assert_eq!(composer(&out), Some("again"));
    let out = c.update(Update::Forked("g".into()), &now(""));
    assert_eq!(out.len(), 2, "{out:?}");
    // A draft is not overwritten for it.
    run(&mut c, fork);
    let out = c.update(Update::ForkFailed("no".into()), &now("draft"));
    assert_eq!(composer(&out), None);
}

#[test]
fn lists_run_in_order_on_the_session_they_open() {
    let mut c = Controller::new("pdh-x");
    let out = c.update(
        Update::CommandResult(json!([
            { "note": "**hi**" },
            { "action": { "kind": "open-session", "session": "t" } },
            { "submit": "go" },
        ])),
        &now(""),
    );
    assert_eq!(
        out,
        [
            Effect::Shell(Shell::Note("**hi**".into())),
            Effect::Shell(Shell::SwitchTo("t".into())),
            Effect::Shell(Shell::Submit {
                session: "t".into(),
                text: "go".into(),
                when: When::Queue,
            }),
        ]
    );
}

#[test]
fn without_a_session_a_message_is_kept_and_a_session_still_opens() {
    let mut c = Controller::new("pdh-x");
    let none = nowhere();
    for update in [Update::CommandResult(json!({ "submit": PLAN })), approve()] {
        let out = c.update(update, &none);
        assert_eq!(composer(&out), Some(PLAN));
        assert!(daemon(&out).is_empty());
    }
    let open = json!({ "action": { "kind": "open-session", "session": "t" } });
    assert_eq!(
        c.update(Update::CommandResult(open), &none),
        [Effect::Shell(Shell::SwitchTo("t".into()))]
    );
    let new = json!({ "action": { "kind": "new" } });
    assert!(daemon(&c.update(Update::CommandResult(new), &none)).is_empty());
}

#[test]
fn modes_cycle_and_ask_and_auto_are_for_every_session() {
    let mut c = Controller::new("pdh-x");
    let set = |m: &str| change(Change::configure("s", Set::Mode(m.into())));
    let all = |m: &str| change(Change::DefaultMode(m.into()));
    let cycle = |c: &mut Controller| c.intent(Intent::CycleMode, &now(""));
    assert_eq!(cycle(&mut c)[1..], [all("auto"), set("auto")]);
    c.update(settings("s", json!({ "mode": "auto" })), &now(""));
    assert_eq!(cycle(&mut c)[1..], [set("plan")], "plan is this session's");
    // `/mode` is the same as the key.
    assert_eq!(run(&mut c, json!({ "kind": "mode" })), cycle(&mut c));
}

#[test]
fn switches_follow_the_settings() {
    let mut c = Controller::new("pdh-x");
    let code = |on| Request::Change(Change::configure("s", Set::CodeMode(on)));
    let max = |on| Request::Change(Change::configure("s", Set::Codemax(on)));
    let flip = |c: &mut Controller| run(c, json!({ "kind": "code_mode" }));
    assert_eq!(daemon(&flip(&mut c)), [&code(true)]);
    c.update(
        settings("s", json!({ "code_mode": true, "codemax": true })),
        &now(""),
    );
    assert_eq!(daemon(&flip(&mut c)), [&code(false)]);
    assert_eq!(
        daemon(&run(&mut c, json!({ "kind": "code_mode", "on": true }))),
        [&code(true)]
    );
    assert_eq!(
        daemon(&c.intent(Intent::Codemax(None), &now(""))),
        [&max(false)]
    );
    c.forget("s");
    assert!(!c.codemax("s"));
}

#[test]
fn what_a_client_does_not_know_is_said() {
    let mut c = Controller::new("pdh-x");
    let note = |out: &[Effect]| {
        out.iter()
            .find_map(|e| match e {
                Effect::Shell(Shell::Note(n)) => Some(n.clone()),
                _ => None,
            })
            .unwrap_or_default()
    };
    let n = note(&run(&mut c, json!({ "kind": "teleport" })));
    assert!(
        n.contains("`teleport`") && n.contains("cargo build -p pdh-x"),
        "{n}"
    );
    let mut answer = |v: Value| {
        c.update(
            Update::ButtonAnswer {
                command: "go".into(),
                result: v,
            },
            &now(""),
        )
    };
    for nothing in [json!(null), json!({}), json!([]), json!(true)] {
        assert_eq!(answer(nothing), []);
    }
    let n = note(&answer(json!({ "x": "y".repeat(200) })));
    assert!(
        n.contains("`go`") && n.contains('…') && n.len() < 400,
        "{n}"
    );
    assert_eq!(
        answer(json!({ "note": "ok" })),
        [Effect::Shell(Shell::Note("ok".into()))]
    );
}

/// `Change::run` against a daemon that answers each method as told.
mod daemon_calls {
    use pdh_protocol::{RpcError, code};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::*;
    use crate::Client;

    type Answer = Result<Value, RpcError>;

    impl From<Change> for Request {
        fn from(c: Change) -> Self {
            Request::Change(c)
        }
    }

    /// The updates, and the methods the daemon was asked for, in order.
    /// No answer for a method closes the connection.
    async fn ask(
        request: impl Into<Request>,
        answer: fn(&str) -> Option<Answer>,
    ) -> (Vec<Update>, Vec<String>) {
        let dir = std::env::temp_dir().join(format!(
            "pdh-app-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (read, mut write) = listener.accept().await.unwrap().0.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut asked = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let method = req["method"].as_str().unwrap().to_owned();
                let reply = if method == "initialize" {
                    Some(Ok(
                        json!({ "protocol": 1, "daemon_version": "0", "home": "/" }),
                    ))
                } else {
                    let reply = answer(&method);
                    asked.push(method);
                    reply
                };
                let Some(reply) = reply else { break };
                let mut msg = json!({ "jsonrpc": "2.0", "id": req["id"] });
                match reply {
                    Ok(v) => msg["result"] = v,
                    Err(e) => msg["error"] = serde_json::to_value(e).unwrap(),
                }
                write
                    .write_all(format!("{msg}\n").as_bytes())
                    .await
                    .unwrap();
            }
            asked
        });
        let (client, _notices) = Client::connect(&path, "t", "test").await.unwrap();
        let updates = request.into().run(&client, 1).await;
        drop(client);
        let _ = std::fs::remove_dir_all(&dir);
        (updates, server.await.unwrap())
    }

    fn approve() -> Change {
        Change::ModeSubmit {
            session: "s".into(),
            mode: "auto".into(),
            text: PLAN.into(),
        }
    }

    fn why(updates: &[Update]) -> &str {
        match updates.last() {
            Some(Update::NotSubmitted { why, .. } | Update::ConfigureFailed(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn one_request_sets_the_mode_and_sends() {
        let (updates, asked) = ask(approve(), |_| {
            Some(Ok(json!({ "settings": { "mode": "auto" }, "turn": 2 })))
        })
        .await;
        assert_eq!(asked, ["session.mode_submit"]);
        assert!(
            matches!(&updates[..], [Update::Configured { .. }, Update::Submitted { text, .. }] if text == PLAN),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn a_refusal_sends_nothing_and_says_why() {
        let (updates, asked) = ask(approve(), |_| {
            Some(Err(RpcError::new(code::BUSY, "a turn is running")))
        })
        .await;
        assert_eq!(asked, ["session.mode_submit"]);
        assert_eq!(updates.len(), 1);
        assert!(why(&updates).contains("Nothing was sent"), "{updates:?}");
    }

    #[tokio::test]
    async fn an_older_daemon_gets_the_text_only_after_the_mode() {
        fn old(method: &str) -> Option<Answer> {
            Some(match method {
                "session.mode_submit" => Err(RpcError::new(code::METHOD_NOT_FOUND, "no")),
                "session.configure" => Ok(json!({ "mode": "auto" })),
                _ => Ok(json!({ "turn": 2 })),
            })
        }
        let (updates, asked) = ask(approve(), old).await;
        assert_eq!(
            asked,
            ["session.mode_submit", "session.configure", "turn.submit"]
        );
        assert!(
            matches!(updates.last(), Some(Update::Submitted { .. })),
            "{updates:?}"
        );
        // The mode fails: no turn.submit.
        let (updates, asked) = ask(approve(), |m| match m {
            "session.configure" => Some(Err(RpcError::new(code::FAILED, "no such mode"))),
            m => old(m),
        })
        .await;
        assert_eq!(asked, ["session.mode_submit", "session.configure"]);
        assert!(
            why(&updates).contains("Nothing was sent: no such mode"),
            "{updates:?}"
        );
    }

    #[tokio::test]
    async fn a_lost_connection_does_not_claim_nothing_was_sent() {
        let (updates, _) = ask(approve(), |_| None).await;
        assert!(why(&updates).contains("may have been sent"), "{updates:?}");
    }

    #[tokio::test]
    async fn a_configure_answers_the_settings_or_why_not() {
        let c = || Change::configure("s", Set::Codemax(true));
        let (updates, asked) = ask(c(), |_| Some(Ok(json!({ "codemax": true })))).await;
        assert_eq!(asked, ["session.configure"]);
        assert!(matches!(&updates[..], [Update::Configured { .. }]));
        let (updates, _) = ask(c(), |_| Some(Err(RpcError::new(code::BUSY, "running")))).await;
        assert!(why(&updates).contains("A turn is running"), "{updates:?}");
    }

    fn submit(conn: u64) -> Request {
        Request::Call(Call::Submit {
            conn,
            id: 7,
            session: "s".into(),
            text: "go".into(),
            images: Vec::new(),
            when: When::Steer,
        })
    }

    #[tokio::test]
    async fn a_message_hears_whether_it_arrived() {
        let (u, asked) = ask(submit(1), |_| Some(Ok(json!({ "turn": 1 })))).await;
        assert_eq!(asked, ["turn.submit"]);
        assert_eq!(u, [Update::Delivered(7)]);
        let no = |_: &str| Some(Err(RpcError::new(code::FAILED, "no")));
        assert_eq!(
            ask(submit(1), no).await.0,
            [Update::Refused {
                id: 7,
                why: "no".into()
            }]
        );
        assert_eq!(ask(submit(1), |_| None).await.0, [Update::Unanswered(7)]);
        // For an older connection: it doesn't leave.
        let (u, asked) = ask(submit(0), |_| None).await;
        assert!(asked.is_empty());
        assert_eq!(u, [Update::NeverLeft(7)]);
        assert_eq!(submit(1).offline(), [Update::NeverLeft(7)]);
    }

    /// A call made after the connection went answers too: the next message
    /// waits for it.
    #[tokio::test]
    async fn a_call_on_a_dead_connection_does_not_hang() {
        let dir = std::env::temp_dir().join(format!("pdh-dead-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (read, mut write) = listener.accept().await.unwrap().0.into_split();
            let mut lines = BufReader::new(read).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let msg = json!({ "jsonrpc": "2.0", "id": req["id"],
                "result": { "protocol": 1, "daemon_version": "0", "home": "/" } });
            write
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
        });
        let (client, mut notices) = Client::connect(&path, "t", "test").await.unwrap();
        server.await.unwrap();
        // The reader saw the end.
        assert!(notices.recv().await.is_none());
        let answer =
            tokio::time::timeout(std::time::Duration::from_secs(5), submit(1).run(&client, 1))
                .await
                .expect("an answer");
        assert_eq!(answer, [Update::Unanswered(7)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
