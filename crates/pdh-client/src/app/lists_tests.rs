use serde_json::json;

use super::*;
use crate::sessions::{Folds, Row, RowKey, rows};

fn info(id: &str, folder: &str) -> SessionInfo {
    serde_json::from_value(json!({
        "session_id": id, "title": format!("Title {id}"), "profile": "/p/coding.toml",
        "workspace": folder, "state": "idle", "head": null, "updated": null, "turns": 1,
    }))
    .unwrap()
}

fn child(id: &str, parent: &str) -> SessionInfo {
    SessionInfo {
        parent: Some(parent.into()),
        ..info(id, "/elsewhere")
    }
}

fn main_session(id: &str) -> SessionInfo {
    SessionInfo {
        role: Some("main".into()),
        ..info(id, "/home/main")
    }
}

fn archived(id: &str, title: &str) -> ArchivedSession {
    ArchivedSession {
        info: SessionInfo {
            title: Some(title.into()),
            ..info(id, "/old")
        },
        archived_at: "2026-01-01T00:00:00Z".into(),
        by: "user".into(),
        hits: Vec::new(),
    }
}

fn workspace(name: &str, path: &str) -> WorkspaceInfo {
    serde_json::from_value(json!({ "name": name, "path": path, "added": "" })).unwrap()
}

fn hit(session: &str, snippet: &str) -> SearchHit {
    serde_json::from_value(json!({
        "session_id": session, "seq": 1, "topic": "t", "ts": "", "snippet": snippet, "rank": -1.0,
    }))
    .unwrap()
}

fn now(current: Option<&str>) -> Now<'_> {
    Now {
        current,
        composer: "",
        at: Instant::now(),
    }
}

/// Connected, with `list` and workspace `/w`.
fn with(list: Vec<SessionInfo>) -> Controller {
    let mut c = Controller::new("pdh-x");
    c.update(Update::Connected, &now(None));
    c.update(
        Update::Workspaces(Some(vec![workspace("app", "/w")])),
        &now(None),
    );
    c.update(Update::Sessions(list), &now(None));
    c.update(
        Update::Workspaces(Some(vec![workspace("app", "/w")])),
        &now(None),
    );
    c
}

fn ids(c: &Controller) -> Vec<&str> {
    c.sessions.iter().map(|s| s.session_id.as_str()).collect()
}

fn asked(effects: &[Effect]) -> Vec<&Request> {
    effects
        .iter()
        .filter_map(|e| match e {
            Effect::Daemon(r) => Some(r),
            Effect::Shell(_) => None,
        })
        .collect()
}

fn note(effects: &[Effect]) -> Option<&str> {
    effects.iter().find_map(|e| match e {
        Effect::Shell(Shell::Note(n)) => Some(n.as_str()),
        _ => None,
    })
}

fn family() -> Vec<SessionInfo> {
    vec![
        info("a", "/w"),
        child("a1", "a"),
        child("a2", "a1"),
        info("b", "/w"),
    ]
}

#[test]
fn a_deleted_session_is_gone_at_once_with_its_subagents() {
    let mut c = with(family());
    c.transcripts.insert("a1".into(), Transcript::new());
    c.unread.insert("a".into(), true);
    let out = c.intent(Intent::Delete("a".into()), &now(Some("a1")));
    assert_eq!(asked(&out), [&Request::Delete("a".into())]);
    assert!(out.contains(&Effect::Shell(Shell::Gone {
        sessions: vec!["a".into(), "a1".into(), "a2".into()],
        next: Some("b".into()),
        deleted: true,
    })));
    assert_eq!(ids(&c), ["b"]);
    assert!(c.transcripts.is_empty() && c.unread.is_empty());
    // A list asked for before the daemon did it doesn't bring them back.
    c.update(Update::Sessions(family()), &now(None));
    assert_eq!(ids(&c), ["b"]);
    // Answered: from here the daemon's lists are right, also after a no.
    c.update(Update::Left("a".into()), &now(None));
    c.update(Update::Sessions(family()), &now(None));
    assert_eq!(ids(&c), ["a", "a1", "a2", "b"]);
}

#[test]
fn an_archived_session_keeps_its_transcript_and_the_next_live_one_opens() {
    let stopped = SessionInfo {
        state: pdh_protocol::SessionState::Stopped,
        ..info("old", "/w")
    };
    let mut c = with(vec![info("a", "/w"), stopped, info("b", "/w")]);
    c.transcripts.insert("a".into(), Transcript::new());
    let out = c.intent(Intent::Archive("a".into()), &now(Some("a")));
    assert_eq!(asked(&out), [&Request::Archive("a".into())]);
    assert!(
        out.iter().any(|e| matches!(
            e,
            Effect::Shell(Shell::Gone { next: Some(n), deleted: false, .. }) if n == "b"
        )),
        "{out:?}"
    );
    assert!(c.transcripts.contains_key("a"));
}

#[test]
fn what_must_stay_stays() {
    // Main: the daemon would delete it without a word.
    let mut c = with(vec![main_session("m"), info("a", "/w")]);
    for intent in [Intent::Delete("m".into()), Intent::Archive("m".into())] {
        let out = c.intent(intent, &now(Some("m")));
        assert!(asked(&out).is_empty());
        assert!(note(&out).unwrap().contains("/main new"));
    }
    // Without a daemon nothing happens, so nothing leaves the list.
    c.update(Update::Disconnected, &now(None));
    for intent in [
        Intent::Delete("a".into()),
        Intent::Archive("a".into()),
        Intent::RemoveWorkspace("/w".into()),
    ] {
        let out = c.intent(intent, &now(None));
        assert!(asked(&out).is_empty() && note(&out).is_some());
    }
    assert_eq!((c.sessions.len(), c.workspaces.len()), (2, 1));
}

#[test]
fn an_archived_session_is_read_not_attached_until_restored() {
    let mut c = with(vec![info("b", "/w")]);
    // Not listed, so it is archived: read it.
    let out = c.intent(Intent::Show("x".into()), &now(Some("b")));
    assert_eq!(asked(&out), [&Request::ReadArchived("x".into())]);
    let read = Update::ArchivedRead {
        session: "x".into(),
        events: Vec::new(),
    };
    let out = c.update(read.clone(), &now(Some("b")));
    assert!(out.contains(&Effect::Shell(Shell::SwitchTo("x".into()))));
    // Looked at, polled, written to: never opened.
    let x = now(Some("x"));
    assert!(c.intent(Intent::Open("x".into()), &x).is_empty());
    assert!(asked(&c.open_live(false, &x)).is_empty());
    let out = c.intent(
        Intent::Submit {
            session: "x".into(),
            text: "hello".into(),
            images: Vec::new(),
            when: When::Steer,
        },
        &x,
    );
    assert!(asked(&out).is_empty());
    assert!(
        matches!(&out[0], Effect::Shell(Shell::GiveBack { text, .. }) if text == "hello"),
        "{out:?}"
    );
    // Left: forgotten, and the other session opens.
    let out = c.intent(Intent::Open("b".into()), &now(Some("b")));
    assert_eq!(asked(&out).len(), 1);
    assert!(c.archive.reading.is_none() && !c.transcripts.contains_key("x"));
    // Read again and restored: attached, going on from what was read.
    c.update(read, &now(Some("b")));
    let out = c.intent(Intent::Restore("x".into()), &x);
    assert_eq!(asked(&out), [&Request::Unarchive("x".into())]);
    let out = c.update(Update::Unarchived("x".into()), &x);
    assert_eq!(out[0], Effect::Shell(Shell::SwitchTo("x".into())));
    let out = c.intent(Intent::Open("x".into()), &x);
    assert!(
        matches!(asked(&out)[..], [Request::Call(Call::Attach { session, .. })] if session == "x"),
        "{out:?}"
    );
}

#[test]
fn an_answer_to_an_older_query_is_dropped() {
    let mut c = with(Vec::new());
    c.intent(Intent::ListArchive(String::new()), &now(None));
    c.intent(Intent::ListArchive("new".into()), &now(None));
    let answer = |query: &str, id: &str| Update::Archived {
        query: query.into(),
        list: vec![archived(id, "t")],
    };
    c.update(answer("new", "n"), &now(None));
    c.update(answer("", "old"), &now(None));
    assert_eq!(c.archive.list[0].info.session_id, "n");
    // The same for a search.
    c.intent(Intent::Search("one".into()), &now(None));
    c.intent(Intent::Search("two".into()), &now(None));
    c.update(
        Update::Found {
            query: "one".into(),
            hits: Vec::new(),
            archived: vec![archived("x", "one")],
            pending: 0,
        },
        &now(None),
    );
    assert!(c.search.running && c.search.found.is_empty());
}

#[test]
fn a_search_finds_names_first_then_words_once_per_session() {
    let mut c = with(vec![info("a", "/w"), info("b", "/w/"), info("c", "/other")]);
    c.sessions[2].title = Some("The PARSER rewrite".into());
    let out = c.intent(Intent::Search(" parser ".into()), &now(None));
    assert_eq!(asked(&out), [&Request::Search("parser".into())]);
    c.update(
        Update::Found {
            query: "parser".into(),
            hits: vec![
                hit("x", "1"),
                hit("b", "2"),
                hit("x", "3"),
                hit("gone", "4"),
            ],
            archived: vec![archived("x", "Old work"), archived("y", "Unrelated")],
            pending: 0,
        },
        &now(None),
    );
    let found: Vec<(&str, bool, usize)> = c
        .search
        .found
        .iter()
        .map(|f| (f.session.as_str(), f.archived, f.hits.len()))
        .collect();
    assert_eq!(found, [("c", false, 0), ("x", true, 2), ("b", false, 1)]);
    assert_eq!(c.search.found[2].folder.as_deref(), Some("app"));
    assert!(!c.search.running);
    // A failure ends it and says why; an empty query clears.
    c.intent(Intent::Search("z".into()), &now(None));
    let out = c.update(Update::SearchFailed("no".into()), &now(None));
    assert!(!c.search.running && note(&out).is_some());
    assert!(c.intent(Intent::Search(" ".into()), &now(None)).is_empty());
    assert_eq!(c.search, Search::default());
}

/// The daemon indexes old sessions after it answered: the search repeats
/// by itself and adds what turns up below, until none is left.
#[test]
fn a_search_goes_on_while_sessions_are_indexed() {
    let mut c = with(vec![info("a", "/w"), info("b", "/w")]);
    let listed = |c: &mut Controller| {
        let out = c.update(
            Update::Sessions(vec![info("a", "/w"), info("b", "/w")]),
            &now(None),
        );
        out.contains(&Effect::Daemon(Request::Search("word".into())))
    };
    let answer = |c: &mut Controller, hits: &[(&str, &str)], pending| {
        let hits = hits.iter().map(|(s, t)| hit(s, t)).collect();
        c.update(
            Update::Found {
                query: "word".into(),
                hits,
                archived: Vec::new(),
                pending,
            },
            &now(None),
        );
        let found = c.search.found.iter().map(|f| f.session.clone());
        found.collect::<Vec<_>>()
    };
    assert_eq!(c.intent(Intent::Search("word".into()), &now(None)).len(), 1);
    assert!(
        c.intent(Intent::Search("word".into()), &now(None))
            .is_empty(),
        "Enter again starts no second search"
    );
    assert_eq!(answer(&mut c, &[("b", "1")], 7), ["b"]);
    assert!(c.search.hint("keys").contains("7 older sessions"));
    let asked = (0..10).filter(|_| listed(&mut c)).count();
    assert_eq!(asked, 1, "one repeat at a time");
    assert!(!c.search.running, "what was found stays");
    assert!(
        c.update(Update::SearchFailed("x".into()), &now(None))
            .is_empty()
    );
    assert_eq!((0..3).filter(|_| listed(&mut c)).count(), 1);
    assert_eq!(answer(&mut c, &[("a", "1"), ("b", "2")], 0), ["b", "a"]);
    assert!((0..10).all(|_| !listed(&mut c)), "done");
}

#[test]
fn workspaces_are_read_again_when_a_new_folder_shows_up() {
    let mut c = with(vec![info("a", "/w"), info("b", "/stray")]);
    let list = |c: &mut Controller, l: Vec<SessionInfo>| {
        c.update(Update::Sessions(l), &now(None))
            .contains(&Effect::Daemon(Request::Workspaces))
    };
    let known = || vec![info("a", "/w"), info("b", "/stray")];
    assert!(!list(&mut c, known()), "/stray was there before");
    // A subagent's worktree and Main's folder are nobody's workspace.
    let mut more = known();
    more.extend([child("a1", "a"), main_session("m")]);
    assert!(!list(&mut c, more.clone()));
    more.push(info("n", "/new"));
    assert!(list(&mut c, more.clone()));
    assert!(!list(&mut c, more.clone()), "asked already");
    // An older daemon has none: asked again at the usual pace, not at once.
    c.update(Update::Workspaces(None), &now(None));
    assert_eq!(c.workspaces.len(), 1);
    let polls = (1..).find(|_| list(&mut c, more.clone())).unwrap();
    assert!(polls > 10, "{polls}");
    // Removed: off the list at once, the sessions stay.
    let out = c.intent(Intent::RemoveWorkspace("/w".into()), &now(None));
    assert_eq!(asked(&out), [&Request::RemoveWorkspace("/w".into())]);
    assert!(c.workspaces.is_empty() && c.sessions.len() == 5);
}

#[test]
fn main_opens_when_listed_and_starts_when_not() {
    let mut c = with(vec![info("a", "/w")]);
    let open = || Intent::OpenMain { profile: None };
    assert_eq!(asked(&c.intent(open(), &now(None))), [&Request::Main(None)]);
    c.sessions.push(main_session("m"));
    assert_eq!(
        c.intent(open(), &now(None)),
        [Effect::Shell(Shell::SwitchTo("m".into()))]
    );
    let out = c.update(
        Update::Main {
            session: "m2".into(),
            previous: Some("m".into()),
        },
        &now(None),
    );
    assert_eq!(out[0], Effect::Shell(Shell::SwitchTo("m2".into())));
    assert!(matches!(&out[1], Effect::Shell(Shell::Status(s)) if s.contains("archived")));
}

#[test]
fn an_empty_name_renames_nothing() {
    let mut c = with(vec![info("a", "/w")]);
    let mut rename = |title: &str| {
        let intent = Intent::Rename {
            session: "a".into(),
            title: title.into(),
        };
        asked(&c.intent(intent, &now(None)))
            .into_iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(rename("  ").is_empty());
    assert_eq!(
        rename(" New "),
        [Request::Rename {
            session: "a".into(),
            title: "New".into()
        }]
    );
}

#[test]
fn rows_fold_workspaces_and_subagents() {
    let mut list = family();
    list.push(info("s", "/stray"));
    list.insert(0, main_session("m"));
    let ws = [workspace("app", "/w"), workspace("empty", "/e")];
    let keys = |open: &[&str], collapsed: &[&str]| {
        let open = open.iter().map(|s| (*s).to_owned()).collect();
        let collapsed = collapsed.iter().map(PathBuf::from).collect();
        rows(
            &list,
            &ws,
            Folds {
                open_sessions: &open,
                collapsed: &collapsed,
            },
        )
        .iter()
        .map(|r| match r.key() {
            RowKey::Main => "main".to_owned(),
            RowKey::Workspace(p) => p.map_or("other".into(), |p| p.display().to_string()),
            RowKey::Session(id) => id,
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(keys(&[], &[]), ["main", "/w", "a", "b", "/e", "other", "s"]);
    assert_eq!(
        keys(&["a"], &["", "/e"]),
        ["main", "/w", "a", "a1", "b", "/e", "other"]
    );
    let all = rows(
        &list,
        &ws,
        Folds {
            open_sessions: &Default::default(),
            collapsed: &Default::default(),
        },
    );
    assert!(matches!(
        &all[2],
        Row::Session {
            subagents: 2,
            open: false,
            ..
        }
    ));
    assert!(matches!(
        &rows(
            &[],
            &[],
            Folds {
                open_sessions: &Default::default(),
                collapsed: &Default::default(),
            }
        )[..],
        [Row::Main(None)]
    ));
}
