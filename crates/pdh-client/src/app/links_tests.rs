use std::collections::BTreeMap;
use std::time::Duration;

use proptest::prelude::*;
use serde_json::json;

use super::*;

fn info(id: &str, state: &str) -> SessionInfo {
    serde_json::from_value(json!({
        "session_id": id, "title": null, "profile": "/p/coding.toml", "workspace": "/w",
        "state": state, "head": null, "updated": format!("2026-01-0{}", id.len()), "turns": 1,
    }))
    .unwrap()
}

/// A client with its list, its screen and a clock.
struct Ui {
    c: Controller,
    list: Vec<SessionInfo>,
    current: Option<String>,
    at: Instant,
    out: Vec<Effect>,
}

impl Ui {
    /// Connected, with live sessions `ids`; the first is on screen.
    fn new(ids: &[&str]) -> Self {
        let mut ui = Self {
            c: Controller::new("pdh-x"),
            list: ids.iter().map(|i| info(i, "idle")).collect(),
            current: ids.first().map(|i| (*i).to_owned()),
            at: Instant::now(),
            out: Vec::new(),
        };
        ui.update(Update::Connected);
        ui
    }

    fn with<T>(&mut self, f: impl FnOnce(&mut Controller, &Now<'_>) -> T) -> T {
        f(
            &mut self.c,
            &Now {
                current: self.current.as_deref(),
                sessions: &self.list,
                composer: "",
                at: self.at,
            },
        )
    }

    fn update(&mut self, u: Update) {
        let out = self.with(|c, now| c.update(u, now));
        self.out.extend(out);
    }

    fn intent(&mut self, i: Intent) {
        let out = self.with(|c, now| c.intent(i, now));
        self.out.extend(out);
    }

    fn list(&mut self) {
        let all = Scope {
            all: true,
            skip: None,
        };
        let out = self.with(|c, now| c.open_live(all, now));
        self.out.extend(out);
    }

    fn type_(&mut self, session: &str, text: &str) {
        self.intent(Intent::Submit {
            session: session.into(),
            text: text.into(),
            images: Vec::new(),
            when: When::Steer,
        });
    }

    fn calls(&mut self) -> Vec<Call> {
        let mut calls = Vec::new();
        self.out.retain(|e| match e {
            Effect::Daemon(Request::Call(c)) => {
                calls.push(c.clone());
                false
            }
            _ => true,
        });
        calls
    }

    /// `read a`, `attach a 0`, `submit a one`, …
    fn asked(&mut self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|c| match c {
                Call::Read { session, .. } => format!("read {session}"),
                Call::Attach {
                    session, from_seq, ..
                } => format!("attach {session} {from_seq}"),
                Call::Submit { session, text, .. } => format!("submit {session} {text}"),
            })
            .collect()
    }

    fn read(&mut self, session: &str) {
        self.update(Update::Read {
            conn: self.c.conn(),
            session: session.into(),
            events: None,
        });
    }

    fn attached(&mut self, session: &str, result: Result<(), &str>) {
        self.update(Update::Attached {
            conn: self.c.conn(),
            session: session.into(),
            result: result.map_err(str::to_owned),
        });
    }

    /// Opened all the way.
    fn open(&mut self, session: &str) {
        self.read(session);
        self.attached(session, Ok(()));
    }

    fn reconnect(&mut self) {
        self.update(Update::Disconnected);
        self.update(Update::Connected);
        self.list();
    }

    fn given_back(&mut self) -> Vec<String> {
        let mut back = Vec::new();
        self.out.retain(|e| match e {
            Effect::Shell(Shell::GiveBack { text, .. }) => {
                back.push(text.clone());
                false
            }
            _ => true,
        });
        back
    }

    /// The last note, or status without one.
    fn said(&self) -> &str {
        self.out
            .iter()
            .rev()
            .find_map(|e| match e {
                Effect::Shell(Shell::Note(s) | Shell::Status(s)) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or_default()
    }
}

#[test]
fn opening_reads_then_attaches_the_one_on_screen_first() {
    let mut ui = Ui::new(&["b", "a"]);
    ui.list.push(info("off", "stopped"));
    ui.current = Some("a".into());
    assert!(ui.asked().is_empty(), "nothing before the list");
    ui.list();
    assert_eq!(ui.asked(), ["read a", "read b"]);
    ui.list();
    assert!(ui.asked().is_empty(), "asked once");
    ui.read("a");
    assert_eq!(ui.asked(), ["attach a 0"]);
    ui.attached("a", Ok(()));
    assert!(ui.c.attached("a") && !ui.c.attached("b"));
    assert!(
        ui.out
            .contains(&Effect::Daemon(Request::Settings("a".into())))
    );
    // A stopped one opens when you look at it.
    ui.intent(Intent::Open("off".into()));
    assert_eq!(ui.asked(), ["read off"]);
    // A transcript it has already: nothing to read.
    ui.list.push(info("new", "idle"));
    ui.c.transcripts.entry("new".into()).or_default();
    ui.intent(Intent::Open("new".into()));
    assert_eq!(ui.asked(), ["attach new 0"]);
    // Only the current one, for a pane.
    let mut pane = Ui::new(&["a", "b"]);
    let out = pane.with(|c, now| c.open_live(Scope::default(), now));
    pane.out.extend(out);
    assert_eq!(pane.asked(), ["read a"]);
}

#[test]
fn the_background_opens_a_few_at_a_time_and_a_click_jumps_ahead() {
    let mut ui = Ui::new(&["a", "b", "c", "d", "e", "f", "g"]);
    ui.list();
    assert_eq!(
        ui.asked(),
        ["read a", "read b", "read c", "read d", "read e"]
    );
    ui.intent(Intent::Open("g".into()));
    assert_eq!(ui.asked(), ["read g"], "now, not after f");
    ui.open("b");
    assert_eq!(ui.asked(), ["attach b 0"], "g took its place");
    // A failed one makes room too.
    ui.read("c");
    ui.attached("c", Err("archived"));
    assert_eq!(ui.asked(), ["attach c 0", "read f"]);
}

#[test]
fn answers_from_an_older_connection_are_dropped() {
    let mut ui = Ui::new(&["a"]);
    ui.list();
    ui.reconnect();
    assert_eq!(ui.asked(), ["read a", "read a"]);
    let old = ui.c.conn() - 1;
    ui.update(Update::Read {
        conn: old,
        session: "a".into(),
        events: None,
    });
    assert!(ui.asked().is_empty());
    ui.read("a");
    ui.asked();
    ui.update(Update::Attached {
        conn: old,
        session: "a".into(),
        result: Ok(()),
    });
    assert!(!ui.c.attached("a"));
}

#[test]
fn messages_wait_for_the_session_and_go_one_at_a_time() {
    let mut ui = Ui::new(&["a"]);
    ui.list();
    ui.type_("a", "one");
    ui.type_("a", "two");
    assert_eq!(ui.said(), "sending when the session is ready…");
    ui.asked();
    ui.open("a");
    let calls = ui.calls();
    let [.., Call::Submit { id, text, when, .. }] = &calls[..] else {
        panic!("{calls:?}")
    };
    assert_eq!((text.as_str(), *when), ("one", When::Steer));
    // Typed while it is in flight: behind the ones before.
    ui.type_("a", "three");
    assert!(ui.asked().is_empty());
    ui.update(Update::Delivered(*id));
    assert_eq!(ui.asked(), ["submit a two"]);
    assert_eq!(ui.said(), "sent");
}

#[test]
fn a_message_to_a_session_that_is_not_open_opens_it() {
    let mut ui = Ui::new(&["a"]);
    ui.list.push(info("off", "stopped"));
    ui.type_("off", "wake up");
    assert_eq!(ui.asked(), ["read off"]);
    // Not connected: kept, and the stopped session opens for it later.
    let mut ui = Ui::new(&["a"]);
    ui.list.push(info("off", "stopped"));
    ui.update(Update::Disconnected);
    ui.type_("off", "wake up");
    assert!(ui.asked().is_empty());
    assert!(ui.said().starts_with("not connected"), "{}", ui.said());
    ui.update(Update::Connected);
    ui.list();
    assert_eq!(ui.asked(), ["read a", "read off"]);
}

#[test]
fn a_failed_open_gives_the_messages_back_and_waits_longer_each_time() {
    let mut ui = Ui::new(&["a", "b"]);
    ui.list();
    ui.type_("a", "one");
    ui.type_("a", "two");
    ui.type_("b", "bee");
    ui.asked();
    ui.read("a");
    ui.attached("a", Err("boom"));
    assert_eq!(ui.given_back(), ["one\n\ntwo"]);
    assert!(
        ui.said().contains("boom") && ui.said().contains("5 s"),
        "{}",
        ui.said()
    );
    // Not on screen: its message waits.
    ui.read("b");
    ui.attached("b", Err("boom"));
    assert!(ui.given_back().is_empty());
    assert!(ui.said().contains("not sent yet"), "{}", ui.said());
    ui.asked();
    ui.list();
    assert!(ui.asked().is_empty(), "backing off");
    ui.at += Duration::from_secs(6);
    ui.list();
    assert_eq!(ui.asked(), ["read a", "read b"]);
    ui.read("a");
    ui.out.clear();
    ui.attached("a", Err("boom"));
    assert!(ui.said().contains("10 s"), "{}", ui.said());
    assert!(
        !ui.out
            .iter()
            .any(|e| matches!(e, Effect::Shell(Shell::Note(_)))),
        "the banner once"
    );
    ui.open("b");
    assert_eq!(ui.asked(), ["attach b 0", "submit b bee"]);
    // Looking at it, or a new connection, tries at once.
    ui.intent(Intent::Open("a".into()));
    assert_eq!(ui.asked(), ["read a"]);
    let secs: Vec<u64> = (1..=6).map(|n| links::backoff(n).as_secs()).collect();
    assert_eq!(secs, [5, 10, 20, 40, 60, 60]);
}

/// `a` (on screen) and `b`, open, with `one` in flight to `to` and `two`
/// behind it; the id of `one`.
fn in_flight(to: &str) -> (Ui, u64) {
    let mut ui = Ui::new(&["a", "b"]);
    ui.list();
    ui.open("a");
    ui.open("b");
    ui.calls();
    ui.type_(to, "one");
    ui.type_(to, "two");
    let calls = ui.calls();
    let [Call::Submit { id, .. }] = calls[..] else {
        panic!("{calls:?}")
    };
    (ui, id)
}

#[test]
fn a_refused_message_is_given_back_or_kept_in_its_place() {
    let no = |id| Update::Refused {
        id,
        why: "no".into(),
    };
    let (mut ui, id) = in_flight("a");
    ui.update(no(id));
    assert_eq!(ui.given_back(), ["one\n\ntwo"]);
    assert!(ui.said().contains("not sent: no"), "{}", ui.said());
    assert!(ui.c.unsent("a").is_empty());

    let (mut ui, id) = in_flight("b");
    ui.update(no(id));
    assert!(ui.asked().is_empty() && ui.given_back().is_empty());
    assert_eq!(ui.c.unsent("b"), ["one", "two"]);
    // They go before the next message, or when you look.
    ui.intent(Intent::Open("b".into()));
    assert_eq!(ui.asked(), ["submit b one"]);
}

#[test]
fn a_message_lost_with_the_connection_is_never_sent_again_by_itself() {
    // On screen: all of them back, and said so.
    let (mut ui, id) = in_flight("a");
    ui.reconnect();
    ui.asked();
    ui.open("a");
    assert!(
        !ui.asked().iter().any(|c| c.starts_with("submit")),
        "two waits for what became of one"
    );
    ui.update(Update::Unanswered(id));
    assert_eq!(ui.given_back(), ["one\n\ntwo"]);
    assert!(ui.said().contains("may have arrived"), "{}", ui.said());

    // Elsewhere: that one is shown, the one behind it goes out.
    let (mut ui, id) = in_flight("b");
    ui.reconnect();
    ui.open("a");
    ui.open("b");
    ui.asked();
    ui.update(Update::Unanswered(id));
    assert!(ui.said().contains("> one"), "{}", ui.said());
    assert_eq!(ui.asked(), ["submit b two"]);

    // The answer came after all: nothing is lost or said.
    let (mut ui, id) = in_flight("b");
    ui.reconnect();
    ui.update(Update::Delivered(id));
    ui.asked();
    ui.open("b");
    assert!(ui.asked().contains(&"submit b two".to_owned()));

    // It never left: sent again.
    let (mut ui, id) = in_flight("b");
    ui.reconnect();
    ui.open("b");
    ui.asked();
    ui.update(Update::NeverLeft(id));
    assert_eq!(ui.asked(), ["submit b one"]);
}

#[test]
fn messages_for_a_session_that_is_gone_come_back() {
    let mut ui = Ui::new(&["a", "b"]);
    ui.update(Update::Disconnected);
    ui.type_("a", "mine");
    ui.type_("b", "other");
    ui.list.clear();
    ui.update(Update::Connected);
    ui.list();
    assert_eq!(ui.given_back(), ["mine"]);
    assert!(
        ui.out.iter().any(
            |e| matches!(e, Effect::Shell(Shell::Note(n)) if n.contains("b is gone") && n.contains("> other"))
        ),
        "{:?}",
        ui.out
    );
}

#[test]
fn recent_sessions_are_read_ahead_once_the_current_one_is_open() {
    let mut ui = Ui::new(&["a"]);
    ui.c.set_read_ahead(2);
    for id in ["b1", "b22", "b333"] {
        ui.list.push(info(id, "stopped"));
    }
    ui.list();
    assert_eq!(ui.asked(), ["read a"]);
    ui.open("a");
    assert_eq!(ui.asked(), ["attach a 0", "read b333"], "the newest first");
    // Looked at while it is read: attached when the read answers.
    ui.intent(Intent::Open("b333".into()));
    assert!(ui.asked().is_empty());
    ui.read("b333");
    assert_eq!(ui.asked(), ["attach b333 0", "read b22"]);
    ui.read("b22");
    assert!(ui.asked().is_empty(), "two, and never attached");
    // A new connection has its own.
    ui.reconnect();
    ui.asked();
    ui.open("a");
    assert!(ui.asked().contains(&"read b333".to_owned()));
}

#[derive(Debug, Clone)]
enum Op {
    Type(usize),
    Look(usize),
    /// The n-th request in flight is answered, well or badly.
    Answer(usize, bool),
    /// The connection goes; bit n: the n-th message in flight arrived.
    Drop(u8),
    Connect,
    Tick,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        4 => (0..3usize).prop_map(Op::Type),
        1 => (0..3usize).prop_map(Op::Look),
        8 => (0..6usize, prop::bool::weighted(0.85)).prop_map(|(n, ok)| Op::Answer(n, ok)),
        1 => any::<u8>().prop_map(Op::Drop),
        2 => Just(Op::Connect),
        1 => Just(Op::Tick),
    ]
}

/// What the daemon got, what came back, and what is under way.
struct World {
    ui: Ui,
    up: bool,
    asked: Vec<Call>,
    /// Answers of a lost connection, still on their way.
    late: Vec<Update>,
    typed: BTreeMap<usize, String>,
    arrived: BTreeMap<String, Vec<usize>>,
    /// Given back or named; `true`: "it may have arrived".
    back: BTreeMap<usize, bool>,
}

const IDS: [&str; 3] = ["a", "b", "c"];

fn number(text: &str) -> usize {
    text.trim_start_matches('m').parse().unwrap()
}

impl World {
    fn new() -> Self {
        let mut ui = Ui::new(&IDS);
        ui.list();
        Self {
            ui,
            up: true,
            asked: Vec::new(),
            late: Vec::new(),
            typed: BTreeMap::new(),
            arrived: BTreeMap::new(),
            back: BTreeMap::new(),
        }
    }

    fn arrive(&mut self, session: &str, text: &str) {
        self.arrived
            .entry(session.to_owned())
            .or_default()
            .push(number(text));
    }

    fn answer(&mut self, n: usize, ok: bool) {
        if self.asked.is_empty() {
            if !self.late.is_empty() {
                let u = self.late.remove(n % self.late.len());
                self.ui.update(u);
            }
            return;
        }
        let call = self.asked.remove(n % self.asked.len());
        let update = match call {
            Call::Read { conn, session } => Update::Read {
                conn,
                session,
                events: None,
            },
            Call::Attach { conn, session, .. } => Update::Attached {
                conn,
                session,
                result: if ok { Ok(()) } else { Err("no".into()) },
            },
            Call::Submit {
                id, session, text, ..
            } if ok => {
                self.arrive(&session, &text);
                Update::Delivered(id)
            }
            Call::Submit { id, .. } => Update::Refused {
                id,
                why: "no".into(),
            },
        };
        self.ui.update(update);
    }

    fn step(&mut self, op: Op) -> Result<(), TestCaseError> {
        match op {
            Op::Type(s) => {
                let n = self.typed.len();
                self.typed.insert(n, IDS[s].into());
                self.ui.type_(IDS[s], &format!("m{n}"));
            }
            Op::Look(s) => {
                self.ui.current = Some(IDS[s].into());
                self.ui.intent(Intent::Open(IDS[s].into()));
            }
            Op::Answer(n, ok) => self.answer(n, ok),
            Op::Drop(bits) if self.up => {
                self.up = false;
                for (i, call) in std::mem::take(&mut self.asked).into_iter().enumerate() {
                    if let Call::Submit {
                        id, session, text, ..
                    } = call
                    {
                        if bits >> (i % 8) & 1 == 1 {
                            self.arrive(&session, &text);
                        }
                        self.late.push(Update::Unanswered(id));
                    }
                }
                self.ui.update(Update::Disconnected);
            }
            Op::Connect if !self.up => {
                self.up = true;
                self.ui.update(Update::Connected);
                self.ui.list();
            }
            Op::Drop(_) | Op::Connect => {}
            Op::Tick => {
                self.ui.at += Duration::from_secs(61);
                self.ui.list();
            }
        }
        self.settle()
    }

    /// Takes in what the controller asked for and gave back.
    fn settle(&mut self) -> Result<(), TestCaseError> {
        let calls = self.ui.calls();
        prop_assert!(self.up || calls.is_empty(), "asked while down: {calls:?}");
        self.asked.extend(calls);
        for s in IDS {
            let n = self
                .asked
                .iter()
                .filter(|c| matches!(c, Call::Submit { session, .. } if session == s))
                .count();
            prop_assert!(n <= 1, "{n} messages in flight to {s}");
        }
        // Texts given back or quoted, and what was said about them.
        let effects = std::mem::take(&mut self.ui.out);
        for (i, e) in effects.iter().enumerate() {
            let (text, maybe) = match e {
                Effect::Shell(Shell::GiveBack { text, .. }) => {
                    let maybe = effects[i..].iter().take(3).any(
                        |e| matches!(e, Effect::Shell(Shell::Note(n)) if n.contains("may have arrived")),
                    );
                    (text.clone(), maybe)
                }
                Effect::Shell(Shell::Note(n)) if n.contains("\n> m") => {
                    (n.replace("> ", "\n\n"), n.contains("may have arrived"))
                }
                _ => continue,
            };
            let mut first = true;
            for t in text.split("\n\n").map(str::trim) {
                if !t.starts_with('m') || t[1..].parse::<usize>().is_err() {
                    continue;
                }
                let again = self.back.insert(number(t), maybe && first);
                prop_assert!(again.is_none(), "{t} given back twice");
                first = false;
            }
        }
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]

    /// Whatever happens: a session gets its messages in the order typed,
    /// none twice; and every one arrived or came back to the person (both
    /// only where they were told it may have).
    #[test]
    fn no_message_is_lost_repeated_or_reordered(ops in prop::collection::vec(op(), 0..60)) {
        let mut w = World::new();
        w.settle()?;
        for op in ops {
            w.step(op)?;
        }
        // Everything calms down, and each session is looked at.
        w.step(Op::Connect)?;
        for round in 0..3 {
            w.step(Op::Tick)?;
            for s in 0..IDS.len() {
                w.step(Op::Look(s))?;
                while !(w.asked.is_empty() && w.late.is_empty()) {
                    w.step(Op::Answer(0, true))?;
                }
            }
            prop_assert!(round < 2 || IDS.iter().all(|s| w.ui.c.unsent(s).is_empty()));
        }
        for (s, got) in &w.arrived {
            prop_assert!(got.windows(2).all(|p| p[0] < p[1]), "{s} got {got:?}");
        }
        for (n, s) in &w.typed {
            let arrived = w.arrived.get(s).is_some_and(|got| got.contains(n));
            match w.back.get(n) {
                None => prop_assert!(arrived, "m{n} to {s} is lost"),
                Some(maybe) => prop_assert!(*maybe || !arrived, "m{n} arrived and came back"),
            }
        }
    }
}
