//! The protocol server: JSON-RPC 2.0 over a Unix socket (one message per
//! line) and a WebSocket on 127.0.0.1 (one message per text frame).
//!
//! `$PDH_HOME/run/` (mode 0700) holds `daemon.sock` and `daemon.json`
//! (mode 0600) with the socket path, the WebSocket URL and the token every
//! connection must present. See docs/adr/0005-daemon-protocol.md.

mod archive;
mod backfill;
mod conn;
mod global;
pub(crate) mod later;
pub mod leftovers;
mod main_rotate;
pub(crate) mod queue;
mod search;
pub(crate) mod sessions;
pub(crate) mod settings_page;
mod update;
pub mod upgrade;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

pub use conn::Connection;
pub use sessions::{DaemonConfig, Running, Sessions, read_events};
pub(crate) use settings_page::default_profile_path;

use crate::DaemonError;

/// Largest message accepted on the socket (images ride in `turn.submit`).
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

pub use pdh_protocol::runtime::{
    RuntimeInfo, info_path as runtime_info_path, read as read_runtime_info, run_dir,
};

/// 32 random bytes as hex.
pub fn new_token() -> Result<String, DaemonError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| DaemonError::Process(format!("random token: {e}")))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

pub struct ServeOptions {
    pub config: DaemonConfig,
    /// Defaults to `$PDH_HOME/run/daemon.sock`.
    pub socket: Option<PathBuf>,
    /// Serve the WebSocket too.
    pub websocket: bool,
    /// Write `daemon.json` (off in tests that run several daemons).
    pub write_runtime_info: bool,
}

/// A running daemon.
pub struct Daemon {
    pub sessions: Arc<Sessions>,
    pub socket: PathBuf,
    pub ws_addr: Option<SocketAddr>,
    stop: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    info_path: Option<PathBuf>,
}

impl Daemon {
    pub async fn serve(options: ServeOptions) -> Result<Self, DaemonError> {
        let home = options.config.home.clone();
        let run = run_dir(&home);
        create_private_dir(&run)?;
        let socket = options
            .socket
            .unwrap_or_else(|| pdh_protocol::runtime::socket_path(&home));
        if let Some(dir) = socket.parent()
            && dir != run
        {
            create_private_dir(dir)?;
        }
        if socket.exists() {
            if tokio::net::UnixStream::connect(&socket).await.is_ok() {
                return Err(DaemonError::Process(format!(
                    "a daemon is already listening on {}",
                    socket.display()
                )));
            }
            let _ = std::fs::remove_file(&socket);
        }
        let listener = UnixListener::bind(&socket)
            .map_err(|e| DaemonError::Process(format!("binding {}: {e}", socket.display())))?;
        set_mode(&socket, 0o600)?;

        let sessions = Sessions::shared(options.config.clone());
        let stop = CancellationToken::new();
        sessions.upgrade.set_stop(stop.clone());
        let mut tasks = vec![tokio::spawn(accept_unix(
            listener,
            Arc::clone(&sessions),
            stop.clone(),
        ))];
        // The global host (ADR 0038) resumes, if this home has one, so its
        // pipeline runs go on and its views are ready for the first client.
        if sessions.find_global().is_some() {
            let s = Arc::clone(&sessions);
            tasks.push(tokio::spawn(async move {
                if let Err(error) = s.global().await {
                    tracing::warn!(%error, "the global host did not resume");
                }
            }));
        }
        // Expired sessions archive themselves (ADR 0036), now and hourly.
        tasks.push(tokio::spawn(Arc::clone(&sessions).sweep(stop.clone())));
        // New PDH releases (ADR 0046); release builds only.
        tasks.push(tokio::spawn(
            Arc::clone(&sessions).update_loop(stop.clone()),
        ));
        // Containers a crashed daemon of this home left behind.
        tasks.push(tokio::spawn(sweep_leftovers(
            Arc::clone(&sessions),
            stop.clone(),
        )));
        let mut ws_addr = None;
        if options.websocket {
            let tcp = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| DaemonError::Process(format!("binding the WebSocket: {e}")))?;
            ws_addr = tcp.local_addr().ok();
            tasks.push(tokio::spawn(accept_ws(
                tcp,
                Arc::clone(&sessions),
                stop.clone(),
            )));
        }
        let info_path = if options.write_runtime_info {
            let info = RuntimeInfo {
                pid: std::process::id(),
                socket: socket.clone(),
                ws_url: ws_addr.map(|a| format!("ws://{a}")),
                token: options.config.token.clone(),
                protocol: pdh_protocol::PROTOCOL_VERSION,
            };
            let path = runtime_info_path(&home);
            let text = serde_json::to_string_pretty(&info).unwrap_or_default();
            write_private(&path, &text)?;
            Some(path)
        } else {
            None
        };
        tracing::info!(socket = %socket.display(), ws = ?ws_addr, "daemon listening");
        Ok(Self {
            sessions,
            socket,
            ws_addr,
            stop,
            tasks,
            info_path,
        })
    }

    /// A future that resolves when [`Daemon::stop_token`] is cancelled.
    pub fn stop_token(&self) -> CancellationToken {
        self.stop.clone()
    }

    /// Stops accepting, closes every connection and session, removes the
    /// runtime files — unless a successor has taken them over (an upgrade:
    /// `daemon.json` names another pid).
    pub async fn shutdown(self) {
        self.stop.cancel();
        for task in &self.tasks {
            task.abort();
        }
        self.sessions.close_all().await;
        let ours = match &self.info_path {
            Some(info) => read_runtime_info(&self.sessions.config.home)
                .map_or(!info.exists(), |i| i.pid == std::process::id()),
            None => true,
        };
        if ours {
            let _ = std::fs::remove_file(&self.socket);
            if let Some(info) = &self.info_path {
                let _ = std::fs::remove_file(info);
            }
        }
    }
}

/// Removes leftover Apple containers of this home (when the runtime is up),
/// in the background: startup never waits for it, and it never fails.
async fn sweep_leftovers(sessions: Arc<Sessions>, stop: CancellationToken) {
    let sweep = async {
        if !pdh_sandbox::apple::AppleContainers::available().await {
            return;
        }
        let live: std::collections::HashSet<String> =
            sessions.running.lock().await.keys().cloned().collect();
        let backend = pdh_sandbox::apple::AppleContainers::new();
        leftovers::remove_leftovers(&backend, "sandbox-apple", &sessions.config.home, |s| {
            live.contains(s)
        })
        .await;
    };
    tokio::select! {
        () = stop.cancelled() => {}
        () = sweep => {}
    }
}

async fn accept_unix(listener: UnixListener, sessions: Arc<Sessions>, stop: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                tracing::warn!(%error, "accepting a connection");
                continue;
            }
        };
        let sessions = Arc::clone(&sessions);
        let stop = stop.clone();
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let (in_tx, in_rx) = mpsc::channel::<String>(64);
            let (out_tx, mut out_rx) = mpsc::channel::<String>(conn::OUTBOUND_CAPACITY);
            let conn = Connection::new(sessions, out_tx);
            let closed = conn.closed.clone();
            let reader = tokio::spawn(async move {
                let mut lines = BufReader::new(read);
                let mut line = String::new();
                loop {
                    line.clear();
                    match lines.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) if line.len() > MAX_MESSAGE => break,
                        Ok(_) => {
                            let text = line.trim_end();
                            if !text.is_empty() && in_tx.send(text.to_owned()).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
            let writer_closed = closed.clone();
            let writer = tokio::spawn(async move {
                loop {
                    let next = tokio::select! {
                        biased;
                        message = out_rx.recv() => message,
                        () = writer_closed.cancelled() => {
                            // Drain what is queued (a `lagged` notice), then stop.
                            while let Ok(message) = out_rx.try_recv() {
                                if write_line(&mut write, &message).await.is_err() { break; }
                            }
                            None
                        }
                    };
                    let Some(message) = next else { break };
                    if write_line(&mut write, &message).await.is_err() {
                        break;
                    }
                }
                let _ = write.shutdown().await;
            });
            tokio::select! {
                () = conn.run(in_rx) => {}
                () = stop.cancelled() => closed.cancel(),
            }
            closed.cancel();
            reader.abort();
            let _ = writer.await;
        });
    }
}

async fn write_line(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    message: &str,
) -> std::io::Result<()> {
    write.write_all(message.as_bytes()).await?;
    write.write_all(b"\n").await
}

async fn accept_ws(listener: TcpListener, sessions: Arc<Sessions>, stop: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            () = stop.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((stream, peer)) = accepted else {
            continue;
        };
        // Bound to 127.0.0.1, but be explicit.
        if !peer.ip().is_loopback() {
            continue;
        }
        let sessions = Arc::clone(&sessions);
        let stop = stop.clone();
        tokio::spawn(async move {
            let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
                .max_message_size(Some(MAX_MESSAGE));
            let ws = match tokio_tungstenite::accept_async_with_config(stream, Some(config)).await {
                Ok(ws) => ws,
                Err(error) => {
                    tracing::debug!(%error, "WebSocket handshake failed");
                    return;
                }
            };
            let (mut sink, mut source) = ws.split();
            let (in_tx, in_rx) = mpsc::channel::<String>(64);
            let (out_tx, mut out_rx) = mpsc::channel::<String>(conn::OUTBOUND_CAPACITY);
            let conn = Connection::new(sessions, out_tx);
            let closed = conn.closed.clone();
            let reader = tokio::spawn(async move {
                while let Some(Ok(message)) = source.next().await {
                    match message {
                        Message::Text(text) => {
                            if in_tx.send(text.as_str().to_owned()).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            });
            let writer_closed = closed.clone();
            let writer = tokio::spawn(async move {
                loop {
                    let next = tokio::select! {
                        biased;
                        message = out_rx.recv() => message,
                        () = writer_closed.cancelled() => {
                            while let Ok(message) = out_rx.try_recv() {
                                if sink.send(Message::text(message)).await.is_err() { break; }
                            }
                            None
                        }
                    };
                    let Some(message) = next else { break };
                    if sink.send(Message::text(message)).await.is_err() {
                        break;
                    }
                }
                let _ = sink.close().await;
            });
            tokio::select! {
                () = conn.run(in_rx) => {}
                () = stop.cancelled() => closed.cancel(),
            }
            closed.cancel();
            reader.abort();
            let _ = writer.await;
        });
    }
}

fn create_private_dir(dir: &Path) -> Result<(), DaemonError> {
    std::fs::create_dir_all(dir)
        .map_err(|e| DaemonError::Process(format!("{}: {e}", dir.display())))?;
    set_mode(dir, 0o700)
}

fn write_private(path: &Path, text: &str) -> Result<(), DaemonError> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)
        .map_err(|e| DaemonError::Process(format!("{}: {e}", tmp.display())))?;
    set_mode(&tmp, 0o600)?;
    std::fs::rename(&tmp, path)
        .map_err(|e| DaemonError::Process(format!("{}: {e}", path.display())))
}

fn set_mode(path: &Path, mode: u32) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| DaemonError::Process(format!("chmod {}: {e}", path.display())))
}
