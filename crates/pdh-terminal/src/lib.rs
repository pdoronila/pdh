//! `terminal@1`: shells on PTYs owned by the daemon, one set per session
//! (native plugin `terminal`, docs/adr/0020-terminal.md).
//!
//! Each tab runs `$SHELL -l` (config `shell`; fallback `/bin/zsh`, then
//! `/bin/sh`) in the session's workspace. Everything it prints goes on the
//! bus as `terminal.output {tab, seq, data}`: at once (up to 8 sends per
//! `output_batch_ms` window, so a keystroke's echo never waits); a flood
//! past that goes out once per window, split so one event's `data` is at most
//! `max_event_bytes` (never inside a UTF-8 character), and into a
//! [`pdh_vt::ScreenHandle`] so `read` can answer with the screen. Input is
//! logged as `terminal.input {tab, source, bytes, text?}`; `text` only for
//! sources `agent` and `run`, never `user` (keystrokes may be passwords).
//!
//! The plugin also provides `tool@1` (`terminal.open`, `.list`, `.read`,
//! `.send`, `.run`, `.close`) so the agent can use the same tabs, through
//! policy like any tool. Unloading the plugin kills every shell.
//!
//! There is no sandbox: shells run as the daemon's user.

mod tab;
mod text;
mod tools;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use pdh_native::Factory;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use tab::Tab;

/// Most text `read` and `terminal.run` return (the end is kept).
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

const DEFAULT_ROWS: u16 = 32;
const DEFAULT_COLS: u16 = 120;

/// This crate's native plugin: `terminal`.
pub fn factories() -> [Factory; 1] {
    [Factory {
        name: "terminal",
        build: |host, _, config| {
            Ok(Arc::new(TerminalPlugin::new(
                host.workspace.clone(),
                Config::from_json(config),
            )))
        },
    }]
}

/// Slot config.
#[derive(Clone, Debug)]
pub struct Config {
    /// The shell; default `$SHELL`, else `/bin/zsh`, else `/bin/sh`.
    pub shell: Option<String>,
    /// Start it as a login shell (`-l`). Default true.
    pub login: bool,
    pub max_tabs: usize,
    pub output_batch_ms: u64,
    pub max_event_bytes: usize,
    pub scrollback: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            shell: None,
            login: true,
            max_tabs: 8,
            output_batch_ms: 50,
            max_event_bytes: 16 * 1024,
            scrollback: pdh_vt::DEFAULT_SCROLLBACK,
        }
    }
}

impl Config {
    pub fn from_json(config: &Value) -> Self {
        let d = Self::default();
        let num = |key: &str, default: u64| config[key].as_u64().unwrap_or(default);
        Self {
            shell: config["shell"].as_str().map(str::to_owned),
            login: config["login"].as_bool().unwrap_or(d.login),
            max_tabs: num("max_tabs", d.max_tabs as u64) as usize,
            output_batch_ms: num("output_batch_ms", d.output_batch_ms),
            max_event_bytes: num("max_event_bytes", d.max_event_bytes as u64).max(64) as usize,
            scrollback: num("scrollback", d.scrollback as u64) as usize,
        }
    }

    fn shell(&self) -> String {
        if let Some(shell) = &self.shell {
            return shell.clone();
        }
        if let Some(shell) = std::env::var("SHELL").ok().filter(|s| !s.is_empty()) {
            return shell;
        }
        if Path::new("/bin/zsh").exists() {
            "/bin/zsh".into()
        } else {
            "/bin/sh".into()
        }
    }
}

fn svc(name: &'static str) -> ServiceName {
    // Only called with literals; a typo is caught by the tests.
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

/// The `terminal` native plugin.
pub struct TerminalPlugin {
    manifest: Manifest,
    workspace: PathBuf,
    config: Config,
}

impl TerminalPlugin {
    pub fn new(workspace: PathBuf, config: Config) -> Self {
        Self {
            manifest: Manifest::new("pdh.terminal", env!("CARGO_PKG_VERSION"))
                .provides(svc("terminal@1"))
                .provides(svc("tool@1")),
            workspace,
            config,
        }
    }
}

impl Plugin for TerminalPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared {
            ctx: ctx.clone(),
            workspace: self.workspace.clone(),
            config: self.config.clone(),
            tabs: Mutex::default(),
            next: AtomicU64::new(1),
        });
        let dying = Arc::clone(&shared);
        ctx.on_dispose(move || dying.kill_all())?;
        ctx.provide(svc("terminal@1"), Arc::new(Service(Arc::clone(&shared))))?;
        ctx.provide(svc("tool@1"), Arc::new(tools::Tools(shared)))?;
        Ok(())
    }
}

/// State shared by the services and the tabs' tasks.
pub(crate) struct Shared {
    ctx: Context,
    workspace: PathBuf,
    config: Config,
    tabs: Mutex<Vec<Arc<Tab>>>,
    next: AtomicU64,
}

/// Who typed: a person at a client, the agent's tools, or a ▶ run.
fn logs_text(source: &str) -> bool {
    matches!(source, "agent" | "run")
}

/// How long `run` waits for output.
pub(crate) struct Wait {
    pub idle: Duration,
    pub timeout: Duration,
}

impl Shared {
    fn emit(&self, topic: &str, payload: Value, cause: Option<u64>) {
        let emitted = match cause {
            Some(cause) => self.ctx.emit_caused(topic, payload, cause),
            None => self.ctx.emit(topic, payload),
        };
        if let Err(error) = emitted {
            tracing::warn!(%error, topic, "terminal event dropped");
        }
    }

    fn tabs(&self) -> Vec<Arc<Tab>> {
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn find(&self, id: &str) -> Result<Arc<Tab>, ServiceError> {
        self.tabs()
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| failed(format!("no terminal tab {id:?}")))
    }

    fn find_alive(&self, id: &str) -> Result<Arc<Tab>, ServiceError> {
        let tab = self.find(id)?;
        if !tab.alive() {
            return Err(failed(format!("terminal tab {id} has exited")));
        }
        Ok(tab)
    }

    fn kill_all(&self) {
        let tabs = std::mem::take(&mut *self.tabs.lock().unwrap_or_else(PoisonError::into_inner));
        for tab in tabs {
            tab.kill();
        }
    }

    fn open(
        self: &Arc<Self>,
        title: Option<String>,
        size: (Option<u16>, Option<u16>),
        cause: Option<u64>,
    ) -> Result<Arc<Tab>, ServiceError> {
        let alive = self.tabs().iter().filter(|t| t.alive()).count();
        if alive >= self.config.max_tabs {
            return Err(failed(format!(
                "too many terminal tabs (max {}); close one first",
                self.config.max_tabs
            )));
        }
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        let id = format!("t{n}");
        let shell = self.config.shell();
        let title = title.filter(|t| !t.is_empty()).unwrap_or_else(|| {
            Path::new(&shell)
                .file_name()
                .map_or_else(|| shell.clone(), |s| s.to_string_lossy().into_owned())
        });
        let rows = size.0.unwrap_or(DEFAULT_ROWS).max(1);
        let cols = size.1.unwrap_or(DEFAULT_COLS).max(1);
        let (tab, pipes) = Tab::spawn(
            id,
            title,
            &shell,
            self.config.login,
            self.workspace.clone(),
            (rows, cols),
            self.config.scrollback,
        )
        .map_err(failed)?;
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&tab));
        self.emit(
            "terminal.opened",
            json!({
                "tab": tab.id, "title": tab.title, "cols": cols, "rows": rows,
                "cwd": tab.cwd.display().to_string(),
            }),
            cause,
        );
        let spawned = self
            .ctx
            .spawn(tab::pump(Arc::clone(self), Arc::clone(&tab), pipes));
        if let Err(error) = spawned {
            tab.kill();
            return Err(failed(format!("terminal plugin is unloading: {error}")));
        }
        Ok(tab)
    }

    async fn input(
        &self,
        tab: &Arc<Tab>,
        bytes: Vec<u8>,
        source: &str,
        cause: Option<u64>,
    ) -> Result<(), ServiceError> {
        if !tab.alive() {
            return Err(failed(format!("terminal tab {} has exited", tab.id)));
        }
        let mut payload = json!({ "tab": tab.id, "source": source, "bytes": bytes.len() });
        if logs_text(source) {
            payload["text"] = json!(String::from_utf8_lossy(&bytes));
        }
        self.emit("terminal.input", payload, cause);
        let writer = Arc::clone(tab);
        tokio::task::spawn_blocking(move || writer.write(&bytes))
            .await
            .map_err(|e| failed(format!("writing to {}: {e}", tab.id)))?
            .map_err(failed)
    }

    /// Types `cmd` + Enter into `tab` (or the newest live tab, or a new
    /// one); with `wait`, collects the output until it goes quiet.
    async fn run(
        self: &Arc<Self>,
        tab: Option<&str>,
        cmd: &str,
        source: &str,
        wait: Option<Wait>,
        cause: Option<u64>,
    ) -> Result<Value, ServiceError> {
        let tab = match tab {
            Some(id) => self.find_alive(id)?,
            None => match self.tabs().into_iter().rev().find(|t| t.alive()) {
                Some(tab) => tab,
                None => self.open(None, (None, None), cause)?,
            },
        };
        let mut rx = tab.output.subscribe();
        self.input(&tab, format!("{cmd}\r").into_bytes(), source, cause)
            .await?;
        let Some(wait) = wait else {
            return Ok(json!({ "tab": tab.id }));
        };
        let cancel = self.ctx.cancel_token();
        let deadline = Instant::now() + wait.timeout;
        let mut out: Vec<u8> = Vec::new();
        let mut timed_out = false;
        loop {
            let quiet = if out.is_empty() {
                wait.idle * 3
            } else {
                wait.idle
            };
            let until = (Instant::now() + quiet).min(deadline);
            tokio::select! {
                () = cancel.cancelled() => return Err(failed("aborted_by_reload".into())),
                got = tokio::time::timeout_at(until, rx.recv()) => match got {
                    Ok(Ok(chunk)) => out.extend_from_slice(&chunk),
                    Ok(Err(RecvError::Lagged(_))) => {}
                    Ok(Err(RecvError::Closed)) => break,
                    Err(_) => {
                        timed_out = Instant::now() >= deadline;
                        break;
                    }
                },
            }
        }
        let plain = text::strip_ansi(&String::from_utf8_lossy(&out));
        Ok(json!({
            "tab": tab.id,
            "output": text::keep_end(&plain, MAX_TEXT_BYTES),
            "timed_out": timed_out,
        }))
    }

    fn resize(&self, id: &str, rows: u16, cols: u16) -> Result<Value, ServiceError> {
        let tab = self.find_alive(id)?;
        tab.resize(rows, cols).map_err(failed)?;
        let (rows, cols) = tab.size();
        self.emit(
            "terminal.resized",
            json!({ "tab": tab.id, "cols": cols, "rows": rows }),
            None,
        );
        Ok(json!({ "tab": tab.id, "cols": cols, "rows": rows }))
    }

    /// Kills the tab's shell; its task then emits `terminal.closed`.
    fn close(&self, id: &str) -> Result<Value, ServiceError> {
        let tab = self.find(id)?;
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|t| t.id != id);
        tab.kill();
        Ok(json!({ "tab": tab.id, "closed": true }))
    }

    fn list(&self) -> Value {
        Value::Array(self.tabs().iter().map(|t| tab::describe(t)).collect())
    }

    async fn read(&self, id: &str, lines: usize) -> Result<Value, ServiceError> {
        let tab = self.find(id)?;
        let text = tab
            .screen
            .plain_text(lines)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let cursor = tab
            .screen
            .snapshot()
            .await
            .map(|s| s.cursor)
            .map_err(|e| failed(e.to_string()))?;
        Ok(json!({
            "tab": tab.id,
            "alive": tab.alive(),
            "text": text::keep_end(&text, MAX_TEXT_BYTES),
            "cursor": { "row": cursor.row, "col": cursor.col, "visible": cursor.visible },
        }))
    }
}

fn failed(message: String) -> ServiceError {
    ServiceError::Failed(message)
}

fn str_arg<'a>(args: &'a Value, key: &str, method: &str) -> Result<&'a str, ServiceError> {
    args[key]
        .as_str()
        .ok_or_else(|| failed(format!("{method} needs a string `{key}`")))
}

fn u16_arg(args: &Value, key: &str) -> Option<u16> {
    args[key]
        .as_u64()
        .map(|n| n.min(u64::from(u16::MAX)) as u16)
}

/// `terminal@1`, for the daemon's clients (and anything else in the
/// session).
struct Service(Arc<Shared>);

impl ServiceObj for Service {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            let s = &self.0;
            let cause = args["cause"].as_u64();
            match method {
                // `{title?, cols?, rows?}` → `{tab, title, cols, rows}`
                "open" => {
                    let title = args["title"].as_str().map(str::to_owned);
                    let tab = s.open(
                        title,
                        (u16_arg(&args, "rows"), u16_arg(&args, "cols")),
                        cause,
                    )?;
                    let (rows, cols) = tab.size();
                    Ok(json!({ "tab": tab.id, "title": tab.title, "cols": cols, "rows": rows }))
                }
                // `{tab, data, source?}` (source default `user`)
                "input" => {
                    let tab = s.find_alive(str_arg(&args, "tab", method)?)?;
                    let data = str_arg(&args, "data", method)?;
                    let source = args["source"].as_str().unwrap_or("user");
                    s.input(&tab, data.as_bytes().to_vec(), source, cause)
                        .await?;
                    Ok(json!({ "tab": tab.id, "bytes": data.len() }))
                }
                // `{tab?, cmd, source?, wait?, idle_ms?, timeout_s?}`: waits
                // for the output when `wait` (or idle_ms/timeout_s) is given.
                "run" => {
                    let cmd = str_arg(&args, "cmd", method)?;
                    let source = args["source"].as_str().unwrap_or("run");
                    let wants_wait = args["wait"].as_bool().unwrap_or(
                        args.get("idle_ms").is_some() || args.get("timeout_s").is_some(),
                    );
                    let wait = wants_wait.then(|| tools::wait(&args));
                    s.run(args["tab"].as_str(), cmd, source, wait, cause).await
                }
                "resize" => {
                    let id = str_arg(&args, "tab", method)?;
                    let (Some(rows), Some(cols)) = (u16_arg(&args, "rows"), u16_arg(&args, "cols"))
                    else {
                        return Err(failed("resize needs `rows` and `cols`".into()));
                    };
                    s.resize(id, rows, cols)
                }
                "close" => s.close(str_arg(&args, "tab", method)?),
                "list" => Ok(s.list()),
                // `{tab, lines?}` → `{text, cursor}`
                "read" => {
                    let lines = args["lines"].as_u64().unwrap_or(0) as usize;
                    s.read(str_arg(&args, "tab", method)?, lines).await
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests;
