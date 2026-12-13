//! A client for the PDH daemon protocol, shared by `pdh run` and the TUI.
//!
//! - [`Client::connect`] opens the Unix socket and handshakes;
//!   [`connect_or_start`] starts a daemon first if none is running.
//! - [`Client::call`] sends a typed request and waits for its result.
//! - Notifications arrive on the [`Notices`] receiver returned alongside.
//! - [`Transcript`] folds session events into what a UI shows; the same fold
//!   serves backlog and live events, so a reattached client rebuilds exactly
//!   the screen it had.
//! - [`app`] is what both clients do when the user acts or the daemon
//!   answers (ADR 0045).

pub mod agents;
pub mod app;
pub mod attach;
pub mod health;
pub mod highlight;
pub mod markdown;
#[cfg(feature = "text")]
pub mod preview;
pub mod sessions;
pub mod settings;
pub mod terminal;
mod transcript;
pub mod view_model;
#[cfg(feature = "text")]
pub mod view_text;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pdh_protocol::{
    self as proto, ClientInfo, Initialize, Method, Notice, Outcome, Request, Response, RpcError,
    ServerMessage,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

pub use pdh_protocol;
pub use transcript::{
    Approval, Driver, Item, Region, TodoItem, TodoStatus, ToolCall, Transcript, Turn, TurnStatus,
    ViewMeta,
};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("daemon: {0}")]
    Rpc(#[from] RpcError),
    #[error("connecting to {path}: {source}")]
    Connect {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the daemon closed the connection")]
    Closed,
    #[error("unexpected result: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("no daemon is running and starting one failed: {0}")]
    Start(String),
}

/// Notifications from the daemon, in the order it sent them.
pub type Notices = mpsc::UnboundedReceiver<Notice>;

/// Calls waiting for their answer; `None` once the connection is gone, so
/// none can start to wait for an answer that never comes.
type Waiting = Arc<Mutex<Option<HashMap<u64, oneshot::Sender<Response>>>>>;

/// A connection to the daemon. Cheap to share behind an `Arc`.
pub struct Client {
    out: mpsc::UnboundedSender<String>,
    waiting: Waiting,
    next_id: AtomicU64,
    pub info: proto::Initialized,
}

impl Client {
    /// Connects to `socket` and handshakes with `token`.
    pub async fn connect(
        socket: &Path,
        token: &str,
        client_name: &str,
    ) -> Result<(Self, Notices), ClientError> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|source| ClientError::Connect {
                path: socket.to_owned(),
                source,
            })?;
        let (read, mut write) = stream.into_split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::new())));

        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                if write.write_all(line.as_bytes()).await.is_err()
                    || write.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
        });
        let pending = Arc::clone(&waiting);
        tokio::spawn(async move {
            let mut lines = BufReader::new(read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match serde_json::from_str::<ServerMessage>(&line) {
                    Ok(ServerMessage::Response(response)) => {
                        let id = match &response.id {
                            Some(proto::Id::Num(n)) => *n,
                            _ => continue,
                        };
                        let tx = pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .as_mut()
                            .and_then(|w| w.remove(&id));
                        if let Some(tx) = tx {
                            let _ = tx.send(response);
                        }
                    }
                    Ok(ServerMessage::Notification(n)) => {
                        let _ = notice_tx.send(n.notice);
                    }
                    Err(error) => tracing::warn!(%error, "unreadable daemon message"),
                }
            }
            // Fail everything still waiting.
            pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        });

        let mut client = Self {
            out: out_tx,
            waiting,
            next_id: AtomicU64::new(1),
            info: proto::Initialized {
                protocol: 0,
                daemon_version: String::new(),
                home: PathBuf::new(),
            },
        };
        client.info = client
            .call(Initialize {
                protocol: proto::PROTOCOL_VERSION,
                token: token.to_owned(),
                client: ClientInfo {
                    name: client_name.to_owned(),
                    version: env!("CARGO_PKG_VERSION").to_owned(),
                },
            })
            .await?;
        Ok((client, notice_rx))
    }

    /// Sends one request and waits for its result.
    pub async fn call<M: Method>(&self, params: M) -> Result<M::Result, ClientError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .ok_or(ClientError::Closed)?
            .insert(id, tx);
        let request = Request::new(id, params.into());
        let text = serde_json::to_string(&request)?;
        self.out.send(text).map_err(|_| ClientError::Closed)?;
        let response = rx.await.map_err(|_| ClientError::Closed)?;
        match response.outcome {
            Outcome::Ok(value) => Ok(serde_json::from_value(value)?),
            Outcome::Err(error) => Err(ClientError::Rpc(error)),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.out.is_closed()
    }
}

/// How to reach (or start) the daemon.
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// `$PDH_HOME`.
    pub home: PathBuf,
    /// The `pdh` binary to start a daemon with when none is running.
    pub pdh_bin: Option<PathBuf>,
    pub client_name: String,
}

impl Endpoint {
    pub fn new(home: PathBuf, client_name: &str) -> Self {
        Self {
            home,
            pdh_bin: None,
            client_name: client_name.to_owned(),
        }
    }
}

/// Connects to the running daemon, or starts `pdh daemon` (detached, logging
/// to `$PDH_HOME/daemon.log`) and connects once it is up.
pub async fn connect_or_start(endpoint: &Endpoint) -> Result<(Client, Notices), ClientError> {
    if let Some(info) = proto::runtime::read(&endpoint.home)
        && let Ok(connected) =
            Client::connect(&info.socket, &info.token, &endpoint.client_name).await
    {
        return Ok(connected);
    }
    start_daemon(endpoint)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut last = None;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(info) = proto::runtime::read(&endpoint.home) {
            match Client::connect(&info.socket, &info.token, &endpoint.client_name).await {
                Ok(connected) => return Ok(connected),
                Err(error) => last = Some(error.to_string()),
            }
        }
    }
    Err(ClientError::Start(last.unwrap_or_else(|| {
        format!(
            "timed out; see {}",
            endpoint.home.join("daemon.log").display()
        )
    })))
}

fn start_daemon(endpoint: &Endpoint) -> Result<(), ClientError> {
    use std::os::unix::process::CommandExt;
    let bin = endpoint.pdh_bin.clone().unwrap_or_else(find_pdh);
    std::fs::create_dir_all(&endpoint.home).map_err(|e| ClientError::Start(e.to_string()))?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(endpoint.home.join("daemon.log"))
        .map_err(|e| ClientError::Start(e.to_string()))?;
    let err = log
        .try_clone()
        .map_err(|e| ClientError::Start(e.to_string()))?;
    let child = std::process::Command::new(&bin)
        .arg("daemon")
        .env("PDH_HOME", &endpoint.home)
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        // Its own process group: Ctrl-C in the client's terminal must not
        // reach the daemon, which outlives the client. (It inherits this
        // client's env: a test harness that sets PDH_DAEMON_PARENT_PID gets
        // a daemon that stops when the harness ends.)
        .process_group(0)
        .spawn()
        .map_err(|e| ClientError::Start(format!("{}: {e}", bin.display())))?;
    // Reap it when it exits, so it does not linger as a zombie of this
    // client (which `pdh daemon stop` would wait on).
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(())
}

/// `$PDH_BIN`, else `pdh` next to the current executable, else `pdh` on PATH.
pub fn find_pdh() -> PathBuf {
    if let Some(bin) = std::env::var_os("PDH_BIN") {
        return PathBuf::from(bin);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("pdh");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("pdh")
}

/// The env values a profile grants, from this process's environment, for
/// `session.create`. Reads `env = [...]` from every `[[plugin]]` entry.
pub fn granted_env(profile: &Path) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(profile) else {
        return out;
    };
    let Ok(value) = text.parse::<toml::Table>() else {
        return out;
    };
    for plugin in value
        .get("plugin")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
    {
        for name in plugin
            .get("env")
            .and_then(|e| e.as_array())
            .into_iter()
            .flatten()
            .filter_map(|n| n.as_str())
        {
            if let Ok(v) = std::env::var(name) {
                out.insert(name.to_owned(), v);
            }
        }
    }
    out
}
