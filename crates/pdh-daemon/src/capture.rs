//! Previews' layer 3 (ADR 0042): clients that can draw a view and capture
//! it as a PNG (the GUI) say so with `ui.capture.serve`; a preview asks the
//! most recent one with a `ui.capture` notice and waits for its
//! `ui.capture.done`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use pdh_protocol::{Notice, Notification};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

/// How long a capture may take before the preview goes on without it.
pub const TIMEOUT: Duration = Duration::from_secs(30);

type Answer = oneshot::Sender<Result<Value, String>>;

/// The daemon's capturing clients and the captures in flight.
#[derive(Default)]
pub struct Hub {
    /// By connection id, oldest first.
    servers: Mutex<Vec<(u64, mpsc::Sender<String>)>>,
    pending: Mutex<HashMap<String, Answer>>,
    next: AtomicU64,
}

/// The process's hub.
pub fn hub() -> &'static Hub {
    static HUB: OnceLock<Hub> = OnceLock::new();
    HUB.get_or_init(Hub::default)
}

impl Hub {
    /// A connection starts (`on`) or stops serving captures.
    pub fn serve(&self, conn: u64, out: mpsc::Sender<String>, on: bool) {
        let mut servers = self.servers.lock().unwrap_or_else(PoisonError::into_inner);
        servers.retain(|(c, _)| *c != conn);
        if on {
            servers.push((conn, out));
        }
    }

    /// Whether any client serves captures.
    pub fn available(&self) -> bool {
        !self
            .servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// A client's answer; `false` when nothing waits for `request_id`.
    pub fn done(&self, request_id: &str, result: Result<Value, String>) -> bool {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(request_id);
        tx.is_some_and(|tx| tx.send(result).is_ok())
    }

    /// Asks the newest capturing client to draw and capture `request`.
    pub async fn capture(&self, request: Value, timeout: Duration) -> Result<Value, String> {
        let server = self
            .servers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .last()
            .cloned();
        let Some((conn, out)) = server else {
            return Err("no GUI is attached".into());
        };
        let id = format!("cap-{}", self.next.fetch_add(1, Ordering::SeqCst) + 1);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), tx);
        let notice = Notification::new(Notice::UiCapture {
            request_id: id.clone(),
            request,
        });
        let sent = match serde_json::to_string(&notice) {
            Ok(text) => out.send(text).await.is_ok(),
            Err(_) => false,
        };
        let result = if sent {
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err("the GUI went away".into()),
                Err(_) => Err(format!("the GUI did not answer in {}s", timeout.as_secs())),
            }
        } else {
            self.serve(conn, out, false);
            Err("the GUI went away".into())
        };
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        result
    }
}
