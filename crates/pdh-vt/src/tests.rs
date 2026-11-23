#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

type Make = fn(u16, u16, usize) -> Box<dyn VtScreen>;

/// Every backend this build has, by name.
fn backends() -> Vec<(&'static str, Make)> {
    vec![
        ("vt100", |r, c, s| Box::new(Vt100Screen::new(r, c, s))),
        #[cfg(all(feature = "ghostty", target_os = "macos"))]
        ("ghostty", |r, c, s| {
            Box::new(GhosttyScreen::new(r, c, s).expect("ghostty starts"))
        }),
    ]
}

fn texts(screen: &dyn VtScreen) -> Vec<String> {
    screen.rows().iter().map(Row::text).collect()
}

#[test]
fn sgr_colours_become_palette_indices() {
    for (name, make) in backends() {
        let mut s = make(5, 40, 0);
        s.feed(b"\x1b[32mok\x1b[0m plain \x1b[1;4;7;38;2;1;2;3;48;5;200mX\x1b[0m");
        let rows = s.rows();
        let ok = &rows[0].cells[0];
        assert_eq!(ok.text, "o", "{name}");
        assert_eq!(ok.fg, Color::Idx(2), "{name}");
        assert_eq!(rows[0].cells[2].fg, Color::Default, "{name}");
        let x = rows[0].cells.iter().find(|c| c.text == "X").unwrap();
        assert_eq!(x.fg, Color::Rgb(1, 2, 3), "{name}");
        assert_eq!(x.bg, Color::Idx(200), "{name}");
        assert!(x.bold && x.underline && x.inverse && !x.italic, "{name}");
    }
}

#[test]
fn carriage_return_overwrites() {
    for (name, make) in backends() {
        let mut s = make(5, 40, 0);
        s.feed(b"progress 10%\rprogress 99%\r\ndone");
        assert_eq!(texts(&*s)[..2], ["progress 99%", "done"], "{name}");
    }
}

#[test]
fn resize_changes_the_size() {
    for (name, make) in backends() {
        let mut s = make(5, 40, 0);
        assert_eq!(s.size(), (5, 40), "{name}");
        s.feed(b"hello");
        s.resize(10, 20);
        assert_eq!(s.size(), (10, 20), "{name}");
        assert_eq!(s.rows().len(), 10, "{name}");
        assert_eq!(texts(&*s)[0], "hello", "{name}");
        s.resize(0, 0);
        assert_eq!(s.size(), (1, 1), "{name}");
    }
}

#[test]
fn plain_text_includes_requested_scrollback() {
    for (name, make) in backends() {
        let mut s = make(5, 40, 100);
        for i in 0..30 {
            s.feed(format!("line {i}\r\n").as_bytes());
        }
        // The cursor sits on an empty last row: screen = lines 26..29.
        let screen_only = s.plain_text(0);
        assert_eq!(screen_only, "line 26\nline 27\nline 28\nline 29", "{name}");
        let some = s.plain_text(3);
        assert!(some.starts_with("line 23\n"), "{name}: {some}");
        assert!(some.ends_with("line 29"), "{name}");
        // More than a page of history, and more than there is.
        let all = s.plain_text(1000);
        let lines: Vec<&str> = all.lines().collect();
        assert_eq!(lines.len(), 30, "{name}: {all}");
        assert_eq!(lines[0], "line 0", "{name}");
        assert_eq!(lines[12], "line 12", "{name}");
    }
}

#[test]
fn cursor_tracks_position() {
    for (name, make) in backends() {
        let mut s = make(10, 40, 0);
        s.feed(b"ab\r\ncde");
        assert_eq!(
            s.cursor(),
            Cursor {
                row: 1,
                col: 3,
                visible: true
            },
            "{name}"
        );
        s.feed(b"\x1b[5;10H\x1b[?25l");
        let c = s.cursor();
        assert_eq!((c.row, c.col, c.visible), (4, 9, false), "{name}");
    }
}

#[test]
fn wide_characters_take_one_cell() {
    for (name, make) in backends() {
        let mut s = make(3, 10, 0);
        s.feed("日本x".as_bytes());
        let row = &s.rows()[0];
        assert_eq!(row.cells[0].text, "日", "{name}");
        assert!(row.cells[0].wide, "{name}");
        assert_eq!(row.cells[1].text, "本", "{name}");
        assert_eq!(row.cells[2].text, "x", "{name}");
        assert_eq!(row.text(), "日本x", "{name}");
    }
}

#[test]
fn default_screen_works() {
    let mut s = screen(4, 20);
    s.feed(b"hi");
    assert_eq!(s.plain_text(0), "hi");
    assert!(["ghostty", "vt100"].contains(&backend()));
    #[cfg(all(feature = "ghostty", target_os = "macos"))]
    assert_eq!(backend(), "ghostty");
}

#[test]
fn handle_answers_blocking_queries() {
    let h = ScreenHandle::new(4, 20, 10).unwrap();
    let other = h.clone();
    std::thread::spawn(move || other.feed(b"\x1b[31mred\x1b[0m".to_vec()).unwrap())
        .join()
        .unwrap();
    let snap = h.snapshot_blocking().unwrap();
    assert_eq!(snap.size, (4, 20));
    assert_eq!(snap.rows[0].text(), "red");
    assert_eq!(snap.rows[0].cells[0].fg, Color::Idx(1));
    assert_eq!(snap.cursor.col, 3);
    h.resize(6, 30).unwrap();
    assert_eq!(h.snapshot_blocking().unwrap().size, (6, 30));
    assert_eq!(h.plain_text_blocking(0).unwrap(), "red");
}

#[tokio::test]
async fn handle_answers_async_queries() {
    let h = ScreenHandle::new(4, 20, 10).unwrap();
    for i in 0..8 {
        h.feed(format!("n{i}\r\n").into_bytes()).unwrap();
    }
    let text = h.plain_text(100).await.unwrap();
    assert!(text.starts_with("n0\n"), "{text}");
    assert!(text.ends_with("n7"), "{text}");
    let snap = h.snapshot().await.unwrap();
    assert_eq!(snap.rows.len(), 4);
}

#[test]
fn handle_is_send_and_sync() {
    fn check<T: Send + Sync + Clone>() {}
    check::<ScreenHandle>();
}

#[test]
fn scrolled_rows_show_history_and_the_screen_stays_at_the_bottom() {
    for (name, make) in backends() {
        let mut s = make(10, 20, 1000);
        for i in 0..100 {
            s.feed(format!("line {i}\r\n").as_bytes());
        }
        let history = s.history();
        assert!(history >= 85, "{name}: {history} lines of history");
        let live: Vec<String> = s.rows().iter().map(Row::text).collect();
        assert!(
            live.iter().any(|l| l.trim_end() == "line 99"),
            "{name}: {live:?}"
        );
        // Five lines up: the bottom row shows what was five lines higher.
        let back: Vec<String> = s
            .rows_back(5)
            .iter()
            .map(|r| r.text().trim_end().to_owned())
            .collect();
        let at = |rows: &[String], text: &str| rows.iter().position(|l| l == text);
        assert_eq!(
            at(&back, "line 94"),
            at(
                &live
                    .iter()
                    .map(|l| l.trim_end().to_owned())
                    .collect::<Vec<_>>(),
                "line 99"
            ),
            "{name}: {back:?}"
        );
        // As far up as it goes: the oldest kept line on top.
        let top: Vec<String> = s
            .rows_back(usize::MAX)
            .iter()
            .map(|r| r.text().trim_end().to_owned())
            .collect();
        assert!(!top.iter().any(|l| l == "line 99"), "{name}: {top:?}");
        // Reading history leaves the live screen where it was.
        let again: Vec<String> = s.rows().iter().map(Row::text).collect();
        assert_eq!(again, live, "{name}");
        s.feed(b"after\r\n");
        assert!(
            s.rows().iter().any(|r| r.text().trim_end() == "after"),
            "{name}"
        );
    }
}

#[test]
fn a_handle_snapshot_can_look_back_and_hides_the_cursor_there() {
    let h = ScreenHandle::new(5, 20, 100).unwrap();
    for i in 0..30 {
        h.feed(format!("l{i}\r\n").into_bytes()).unwrap();
    }
    let live = h.snapshot_blocking().unwrap();
    assert_eq!(live.back, 0);
    assert!(live.history >= 20);
    let back = h.snapshot_back_blocking(3).unwrap();
    assert_eq!(back.back, 3);
    assert!(!back.cursor.visible);
    let clamped = h.snapshot_back_blocking(10_000).unwrap();
    assert_eq!(clamped.back, clamped.history);
}
