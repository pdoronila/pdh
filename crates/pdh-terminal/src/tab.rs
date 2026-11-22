//! One terminal tab: a shell on a PTY, its reader and waiter threads, and the
//! task that batches its output onto the bus.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pdh_vt::ScreenHandle;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::Instant;

use crate::Shared;
use crate::text::{complete_prefix, split_at_most};

pub(crate) struct Tab {
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    /// `(rows, cols)`.
    size: Mutex<(u16, u16)>,
    pub screen: ScreenHandle,
    writer: Mutex<Box<dyn Write + Send>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pub pid: Option<u32>,
    alive: AtomicBool,
    /// Every output chunk as it arrives (for `run`, which waits on output).
    pub output: broadcast::Sender<Arc<[u8]>>,
}

/// What [`Tab::spawn`] hands the output task.
pub(crate) struct Pipes {
    output: mpsc::UnboundedReceiver<Vec<u8>>,
    exit: oneshot::Receiver<Option<u32>>,
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

impl Tab {
    /// Starts `shell` on a new PTY in `cwd`.
    pub fn spawn(
        id: String,
        title: String,
        shell: &str,
        login: bool,
        cwd: PathBuf,
        (rows, cols): (u16, u16),
        scrollback: usize,
    ) -> Result<(Arc<Tab>, Pipes), String> {
        let pair = native_pty_system()
            .openpty(pty_size(rows, cols))
            .map_err(|e| format!("opening a pty: {e}"))?;
        let mut cmd = CommandBuilder::new(shell);
        if login {
            cmd.arg("-l");
        }
        cmd.cwd(&cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("BASH_SILENCE_DEPRECATION_WARNING", "1");
        if !utf8_locale(|k| std::env::var(k).ok()) {
            // A daemon started from a GUI app has no locale; without one the
            // shell's line editor mangles non-ASCII input (as Terminal.app
            // does, default to UTF-8).
            cmd.env("LANG", "en_US.UTF-8");
        }
        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("starting {shell}: {e}"))?;
        // Only the child keeps the slave open, so the reader sees EOF when
        // the shell (and everything it started) is gone.
        drop(pair.slave);
        let killer = child.clone_killer();
        let pid = child.process_id();
        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("reading the pty: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("writing the pty: {e}"))?;
        let screen = ScreenHandle::new(rows, cols, scrollback).map_err(|e| e.to_string())?;

        let (out_tx, out_rx) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name(format!("pdh-terminal-{id}-read"))
            .spawn(move || read_loop(reader, out_tx))
            .map_err(|e| format!("starting the reader: {e}"))?;
        let (exit_tx, exit_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name(format!("pdh-terminal-{id}-wait"))
            .spawn(move || {
                let code = child.wait().ok().map(|s| s.exit_code());
                let _ = exit_tx.send(code);
            })
            .map_err(|e| format!("starting the waiter: {e}"))?;

        let (output, _) = broadcast::channel(1024);
        let tab = Arc::new(Tab {
            id,
            title,
            cwd,
            size: Mutex::new((rows, cols)),
            screen,
            writer: Mutex::new(writer),
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            pid,
            alive: AtomicBool::new(true),
            output,
        });
        Ok((
            tab,
            Pipes {
                output: out_rx,
                exit: exit_rx,
            },
        ))
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn size(&self) -> (u16, u16) {
        *self.size.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Blocking write (call off the async threads).
    pub fn write(&self, bytes: &[u8]) -> Result<(), String> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        writer
            .write_all(bytes)
            .and_then(|()| writer.flush())
            .map_err(|e| format!("writing to {}: {e}", self.id))
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        let (rows, cols) = (rows.max(1), cols.max(1));
        self.master
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resize(pty_size(rows, cols))
            .map_err(|e| format!("resizing {}: {e}", self.id))?;
        let _ = self.screen.resize(rows, cols);
        *self.size.lock().unwrap_or_else(PoisonError::into_inner) = (rows, cols);
        Ok(())
    }

    /// Hangs up the shell, then kills everything left in its session (the
    /// shell is a session leader, so its pid is the session id).
    pub fn kill(&self) {
        if let Err(error) = self
            .killer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .kill()
        {
            tracing::debug!(%error, tab = %self.id, "SIGHUP failed (already gone?)");
        }
        let Some(pid) = self.pid else { return };
        let sid = pid.to_string();
        let killed = std::process::Command::new("pkill")
            .args(["-KILL", "-s", &sid])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if killed.is_err() {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", "--", &format!("-{sid}")])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
}

fn read_loop(mut reader: Box<dyn Read + Send>, tx: mpsc::UnboundedSender<Vec<u8>>) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            // EIO once the slave side is closed.
            Err(_) => break,
        }
    }
}

/// Sends per `output_batch_ms` window that go out at once, before the rest
/// of the window's output is held and batched.
const BURST: u32 = 8;

/// Feeds the screen and `run` waiters as output arrives, puts it on the bus
/// every `output_batch_ms` as `terminal.output`, and emits
/// `terminal.closed` when the shell is gone (or the plugin unloads).
pub(crate) async fn pump(shared: Arc<Shared>, tab: Arc<Tab>, pipes: Pipes) {
    let Pipes {
        output: mut rx,
        exit,
    } = pipes;
    let cancel = shared.ctx.cancel_token();
    let batch = Duration::from_millis(shared.config.output_batch_ms.max(1));
    let mut batcher = Batcher::new(shared.config.max_event_bytes);
    let mut deadline: Option<Instant> = None;
    // Output goes out at once (a keystroke's echo must not wait) up to
    // `BURST` sends per `batch` window; a flood past that waits for the
    // window to end and goes out as one batch.
    let mut window = Instant::now();
    let mut sent: u32 = 0;
    let unloaded = loop {
        let flush_at = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            () = cancel.cancelled() => break true,
            chunk = rx.recv() => match chunk {
                Some(bytes) => {
                    let _ = tab.screen.feed(bytes.clone());
                    let _ = tab.output.send(Arc::from(bytes.as_slice()));
                    batcher.push(&bytes);
                    if deadline.is_none() {
                        let now = Instant::now();
                        if now >= window + batch {
                            window = now;
                            sent = 0;
                        }
                        if sent < BURST {
                            sent += 1;
                            emit_output(&shared, &tab, batcher.take(false));
                        } else {
                            deadline = Some(window + batch);
                        }
                    }
                }
                None => break false,
            },
            () = tokio::time::sleep_until(flush_at), if deadline.is_some() => {
                deadline = None;
                window = Instant::now();
                sent = 1;
                emit_output(&shared, &tab, batcher.take(false));
            }
        }
    };
    emit_output(&shared, &tab, batcher.take(true));
    tab.alive.store(false, Ordering::SeqCst);
    let exit_code = if unloaded {
        None
    } else {
        tokio::select! {
            () = cancel.cancelled() => None,
            code = tokio::time::timeout(Duration::from_secs(5), exit) => code.ok().and_then(Result::ok).flatten(),
        }
    };
    let mut payload = json!({ "tab": tab.id, "exit_code": exit_code });
    if unloaded {
        payload["reason"] = json!("unloaded");
    }
    shared.emit("terminal.closed", payload, None);
}

fn emit_output(shared: &Shared, tab: &Tab, events: Vec<(u64, String)>) {
    for (seq, data) in events {
        shared.emit(
            "terminal.output",
            json!({ "tab": tab.id, "seq": seq, "data": data }),
            None,
        );
    }
}

/// Pending output bytes → `(seq, data)` events of at most `max` bytes,
/// never splitting a UTF-8 character across events.
pub(crate) struct Batcher {
    pending: Vec<u8>,
    seq: u64,
    max: usize,
}

impl Batcher {
    pub fn new(max: usize) -> Self {
        Self {
            pending: Vec::new(),
            seq: 0,
            max,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
    }

    /// Everything decodable (all of it when `last`).
    pub fn take(&mut self, last: bool) -> Vec<(u64, String)> {
        let cut = if last {
            self.pending.len()
        } else {
            complete_prefix(&self.pending)
        };
        if cut == 0 {
            return Vec::new();
        }
        let bytes: Vec<u8> = self.pending.drain(..cut).collect();
        let text = String::from_utf8_lossy(&bytes);
        split_at_most(&text, self.max)
            .into_iter()
            .map(|part| {
                let seq = self.seq;
                self.seq += 1;
                (seq, part.to_owned())
            })
            .collect()
    }
}

/// `list` entry.
pub(crate) fn describe(tab: &Tab) -> Value {
    let (rows, cols) = tab.size();
    json!({
        "tab": tab.id,
        "title": tab.title,
        "cols": cols,
        "rows": rows,
        "alive": tab.alive(),
        "pid": tab.pid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_never_split_a_character() {
        let mut b = Batcher::new(5);
        let e = "é".as_bytes();
        b.push(b"ab");
        b.push(&e[..1]);
        assert_eq!(b.take(false), [(0, "ab".to_owned())]);
        b.push(&e[1..]);
        b.push("éé".as_bytes());
        let out = b.take(false);
        assert_eq!(out, [(1, "éé".to_owned()), (2, "é".to_owned())]);
        b.push(&e[..1]);
        assert_eq!(b.take(true), [(3, "\u{FFFD}".to_owned())]);
    }
}

/// Whether the locale the shell would inherit is UTF-8: the first of
/// `LC_ALL`, `LC_CTYPE`, `LANG` that is set decides, as in POSIX.
fn utf8_locale(var: impl Fn(&str) -> Option<String>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|k| var(k).filter(|v| !v.is_empty()))
        .is_some_and(|v| {
            let v = v.to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
}

#[cfg(test)]
mod locale_tests {
    use super::utf8_locale;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn the_first_set_locale_variable_decides() {
        assert!(!utf8_locale(env(&[])));
        assert!(utf8_locale(env(&[("LANG", "en_AU.UTF-8")])));
        assert!(utf8_locale(env(&[("LC_CTYPE", "C.utf8"), ("LANG", "C")])));
        assert!(!utf8_locale(env(&[
            ("LC_ALL", "C"),
            ("LANG", "en_US.UTF-8")
        ])));
        assert!(utf8_locale(env(&[("LC_ALL", ""), ("LANG", "en_US.UTF-8")])));
    }
}
