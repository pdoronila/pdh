use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::{Cursor, Row, VtScreen};

/// What a [`ScreenHandle`] query returns.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub rows: Vec<Row>,
    pub cursor: Cursor,
    /// `(rows, cols)`.
    pub size: (u16, u16),
    /// Lines of history above the visible screen.
    #[serde(default)]
    pub history: usize,
    /// How far above the bottom `rows` are (0: the live screen).
    #[serde(default)]
    pub back: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum VtError {
    #[error("starting the screen thread: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("the screen thread has stopped")]
    Closed,
}

enum Reply<T> {
    Blocking(mpsc::SyncSender<T>),
    Async(oneshot::Sender<T>),
}

impl<T> Reply<T> {
    fn send(self, value: T) {
        // The asker may have given up; nothing to do then.
        match self {
            Reply::Blocking(tx) => {
                let _ = tx.send(value);
            }
            Reply::Async(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

enum Command {
    Feed(Vec<u8>),
    Resize(u16, u16),
    /// The screen `back` lines above the bottom (0: the live screen).
    Snapshot(usize, Reply<Snapshot>),
    PlainText(usize, Reply<String>),
}

/// A screen on its own thread (Ghostty's types are `!Send`). Cheap to
/// clone; the thread ends when the last clone is dropped.
#[derive(Clone)]
pub struct ScreenHandle {
    tx: mpsc::Sender<Command>,
}

impl ScreenHandle {
    /// A [`crate::screen_with`] screen on a new thread.
    pub fn new(rows: u16, cols: u16, scrollback: usize) -> Result<Self, VtError> {
        Self::with(move || crate::screen_with(rows, cols, scrollback))
    }

    /// Runs the screen `make` builds (on the new thread).
    pub fn with(
        make: impl FnOnce() -> Box<dyn VtScreen> + Send + 'static,
    ) -> Result<Self, VtError> {
        let (tx, rx) = mpsc::channel::<Command>();
        std::thread::Builder::new()
            .name("pdh-vt-screen".into())
            .spawn(move || {
                let mut screen = make();
                while let Ok(command) = rx.recv() {
                    match command {
                        Command::Feed(bytes) => screen.feed(&bytes),
                        Command::Resize(rows, cols) => screen.resize(rows, cols),
                        Command::Snapshot(back, reply) => {
                            let history = screen.history();
                            let back = back.min(history);
                            let mut cursor = screen.cursor();
                            // The cursor is on the live screen, not in history.
                            cursor.visible &= back == 0;
                            reply.send(Snapshot {
                                rows: screen.rows_back(back),
                                cursor,
                                size: screen.size(),
                                history,
                                back,
                            })
                        }
                        Command::PlainText(n, reply) => reply.send(screen.plain_text(n)),
                    }
                }
            })?;
        Ok(Self { tx })
    }

    fn send(&self, command: Command) -> Result<(), VtError> {
        self.tx.send(command).map_err(|_| VtError::Closed)
    }

    /// Queues output for the screen.
    pub fn feed(&self, bytes: Vec<u8>) -> Result<(), VtError> {
        self.send(Command::Feed(bytes))
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), VtError> {
        self.send(Command::Resize(rows, cols))
    }

    /// The screen after everything fed so far (blocks this thread; don't
    /// call from async code, use [`ScreenHandle::snapshot`]).
    pub fn snapshot_blocking(&self) -> Result<Snapshot, VtError> {
        self.snapshot_back_blocking(0)
    }

    /// The screen `back` lines above the bottom (scrolled into history),
    /// blocking; `back` is clamped to the history there is.
    pub fn snapshot_back_blocking(&self, back: usize) -> Result<Snapshot, VtError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Command::Snapshot(back, Reply::Blocking(tx)))?;
        rx.recv().map_err(|_| VtError::Closed)
    }

    pub async fn snapshot(&self) -> Result<Snapshot, VtError> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::Snapshot(0, Reply::Async(tx)))?;
        rx.await.map_err(|_| VtError::Closed)
    }

    /// [`VtScreen::plain_text`], blocking.
    pub fn plain_text_blocking(&self, scrollback_lines: usize) -> Result<String, VtError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send(Command::PlainText(scrollback_lines, Reply::Blocking(tx)))?;
        rx.recv().map_err(|_| VtError::Closed)
    }

    pub async fn plain_text(&self, scrollback_lines: usize) -> Result<String, VtError> {
        let (tx, rx) = oneshot::channel();
        self.send(Command::PlainText(scrollback_lines, Reply::Async(tx)))?;
        rx.await.map_err(|_| VtError::Closed)
    }
}
