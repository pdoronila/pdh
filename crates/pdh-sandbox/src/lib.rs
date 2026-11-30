//! `sandbox@1`: per-session containers for tools and process plugins.
//!
//! The contract (JSON at the kernel boundary, no provider types) is in
//! docs/adr/0006-sandbox.md. A [`Backend`] knows how to create a container
//! and how to build a command that runs inside it; everything else (exec
//! with streaming output, copy in/out via tar, one reused container per
//! session and image) is built on those two operations, so a Docker backend
//! drops in by implementing [`Backend`].
//!
//! - [`apple::AppleContainers`]: the `container` CLI on macOS.
//! - [`local::LocalBackend`]: runs on the host with paths mapped; **no
//!   isolation**, for tests and machines without a container runtime.

pub mod apple;
pub mod local;
mod plugin;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use pdh_kernel::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc};

pub use plugin::{SandboxExec, SandboxPlugin};

/// The session's sandboxes for a profile slot named `native = name`, if it
/// is a backend (`sandbox-apple`, `sandbox-local`). Config: `image`,
/// `memory_mb`, `cpus`, `pids`, and `plugin_network` (returned: whether
/// sandboxed process plugins that ask for network get it). `events` records
/// what the sandboxes do; `owner` (see [`home_tag`]) labels the containers
/// with the `$PDH_HOME` they belong to.
pub fn for_slot(
    name: &str,
    config: &serde_json::Value,
    session: &str,
    workspace: &Path,
    events: EventSink,
    owner: Option<String>,
) -> Option<(Sandboxes, bool)> {
    let backend: Arc<dyn Backend> = match name {
        "sandbox-apple" => Arc::new(apple::AppleContainers::new()),
        "sandbox-local" => Arc::new(local::LocalBackend::new()),
        _ => return None,
    };
    let image = config["image"]
        .as_str()
        .unwrap_or("docker.io/library/python:3.13-slim");
    let mut sandboxes = Sandboxes::new(backend, session, workspace, image)
        .with_events(events)
        .with_owner(owner);
    sandboxes.limits = Limits {
        memory_mb: config["memory_mb"].as_u64(),
        cpus: config["cpus"].as_u64().map(|n| n as u32),
        pids: config["pids"].as_u64().map(|n| n as u32),
    };
    Some((
        sandboxes,
        config["plugin_network"].as_bool().unwrap_or(false),
    ))
}

/// This crate's native plugins: `sandbox-exec`, and `sandbox-<backend>`
/// (`sandbox@1` over the session's [`Sandboxes`], which the session adds to
/// the host when its profile has a sandbox slot).
pub fn factories() -> [pdh_native::Factory; 2] {
    [
        pdh_native::Factory {
            name: "sandbox-exec",
            build: |_, _, _| Ok(Arc::new(SandboxExec::new())),
        },
        pdh_native::Factory {
            name: "sandbox-*",
            build: |host, name, config| {
                let sandboxes = host
                    .get::<Sandboxes>()
                    .ok_or_else(|| format!("unknown sandbox backend {name:?}"))?;
                let network = config["network"].as_bool().unwrap_or(false);
                Ok(Arc::new(SandboxPlugin::new(sandboxes, network)))
            },
        },
    ]
}

/// A short, stable tag for a `$PDH_HOME`: the first 16 hex digits of the
/// SHA-256 of its canonical path (the path as given if it cannot be
/// resolved). Containers carry it as `pdh.home`, so a daemon only removes
/// leftovers of its own home.
pub fn home_tag(home: &Path) -> String {
    use sha2::{Digest, Sha256};
    let path = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
    let digest = Sha256::digest(path.as_os_str().as_encoded_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// A container a backend reports with PDH's labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labelled {
    pub id: String,
    /// `pdh.session`.
    pub session: String,
    /// `pdh.home` ([`home_tag`]), absent on containers made before it.
    pub home: Option<String>,
}

/// Where the workspace appears inside every sandbox.
pub const WORKSPACE: &str = "/workspace";
/// Plugin directories are mounted read-only under this path.
pub const PLUGINS: &str = "/plugins";

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("{0}")]
    Backend(String),
    #[error("running {what}: {source}")]
    Io {
        what: String,
        #[source]
        source: std::io::Error,
    },
    #[error("no sandbox {0}")]
    NoSuch(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Mount {
    pub host: PathBuf,
    pub guest: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub memory_mb: Option<u64>,
    pub cpus: Option<u32>,
    pub pids: Option<u32>,
}

/// What to create: `create {session, image, mounts, network, limits, env}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Spec {
    pub session: String,
    pub image: String,
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub network: bool,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The owning home's [`home_tag`], labelled `pdh.home`.
    #[serde(default)]
    pub owner: Option<String>,
}

/// A container runtime.
pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Does code inside see guest paths (`/workspace`)? False for the local
    /// backend, where processes run on the host and see host paths.
    fn isolated(&self) -> bool {
        true
    }

    /// Starts a long-lived container for `spec`; returns its id.
    fn create<'a>(&'a self, spec: &'a Spec) -> BoxFuture<'a, Result<String, SandboxError>>;

    /// A command that runs `argv` inside container `id` (stdin attached when
    /// `stdin` is set). Exec, copy and process plugins all go through this.
    fn command(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        stdin: bool,
    ) -> Command;

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SandboxError>>;

    /// Every container carrying a `pdh.session` label, running or not
    /// (backends without persistent containers report none).
    fn labelled(&self) -> BoxFuture<'_, Result<Vec<Labelled>, SandboxError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Result of [`Sandboxes::exec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// Combined output, tail-truncated.
    pub output: String,
    /// Each stream's first `max_bytes` (see [`Sandboxes::exec_capped`]).
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
}

const TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
struct Container {
    id: String,
    spec: Spec,
}

/// One session's sandboxes: one container per image, created on first use
/// and reused for every call; recreated if it needs a mount or network
/// setting it was not created with.
pub struct Sandboxes {
    backend: Arc<dyn Backend>,
    session: String,
    workspace: PathBuf,
    /// Image for tools (`exec@1`) and plugins that name none.
    pub default_image: String,
    pub limits: Limits,
    containers: Mutex<HashMap<String, Container>>,
    events: Option<EventSink>,
    owner: Option<String>,
}

/// Receives `(topic, payload)` for sandbox lifecycle events, so they are
/// logged whoever triggered them (a tool call or a plugin launch).
pub type EventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

impl Sandboxes {
    pub fn new(
        backend: Arc<dyn Backend>,
        session: impl Into<String>,
        workspace: impl Into<PathBuf>,
        default_image: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            session: session.into(),
            workspace: workspace.into(),
            default_image: default_image.into(),
            limits: Limits::default(),
            containers: Mutex::new(HashMap::new()),
            events: None,
            owner: None,
        }
    }

    /// Labels every container with `owner` (a [`home_tag`]).
    pub fn with_owner(mut self, owner: Option<String>) -> Self {
        self.owner = owner;
        self
    }

    /// Reports `sandbox.created` / `sandbox.destroyed` to `sink`.
    pub fn with_events(mut self, sink: EventSink) -> Self {
        self.events = Some(sink);
        self
    }

    fn event(&self, topic: &str, payload: serde_json::Value) {
        if let Some(sink) = &self.events {
            sink(topic, payload);
        }
    }

    pub fn backend(&self) -> &Arc<dyn Backend> {
        &self.backend
    }

    /// The container for `image` with at least `mounts` and the given
    /// network setting. The workspace is always mounted read-write.
    pub async fn ensure(
        &self,
        image: Option<&str>,
        mounts: &[Mount],
        network: bool,
    ) -> Result<(String, bool), SandboxError> {
        let image = image.unwrap_or(&self.default_image).to_owned();
        let mut containers = self.containers.lock().await;
        if let Some(c) = containers.get(&image) {
            let has_mounts = mounts.iter().all(|m| c.spec.mounts.contains(m));
            if has_mounts && c.spec.network == network {
                return Ok((c.id.clone(), false));
            }
        }
        let mut all = vec![Mount {
            host: self.workspace.clone(),
            guest: WORKSPACE.into(),
            readonly: false,
        }];
        if let Some(old) = containers.remove(&image) {
            for m in old.spec.mounts {
                if !all.contains(&m) {
                    all.push(m);
                }
            }
            // The replacement matters more than the old one going away: a
            // container the runtime cannot stop is left (labelled with the
            // session) for `remove_labelled` and the call carries on.
            match self.backend.destroy(&old.id).await {
                Ok(()) => self.event(
                    "sandbox.destroyed",
                    serde_json::json!({ "sandbox_id": old.id, "reason": "recreated" }),
                ),
                Err(error) => {
                    tracing::warn!(id = %old.id, %error, "could not remove a replaced sandbox");
                    self.event(
                        "sandbox.destroy.failed",
                        serde_json::json!({ "sandbox_id": old.id, "error": error.to_string() }),
                    );
                }
            }
        }
        for m in mounts {
            if !all.contains(m) {
                all.push(m.clone());
            }
        }
        let spec = Spec {
            session: self.session.clone(),
            image: image.clone(),
            mounts: all,
            network,
            limits: self.limits.clone(),
            env: BTreeMap::new(),
            owner: self.owner.clone(),
        };
        let id = self.backend.create(&spec).await?;
        self.event(
            "sandbox.created",
            serde_json::json!({
                "sandbox_id": id,
                "backend": self.backend.name(),
                "image": spec.image,
                "network": spec.network,
                "mounts": spec.mounts,
            }),
        );
        containers.insert(
            image,
            Container {
                id: id.clone(),
                spec,
            },
        );
        Ok((id, true))
    }

    /// The spec a container was created with.
    pub async fn spec(&self, id: &str) -> Option<Spec> {
        self.containers
            .lock()
            .await
            .values()
            .find(|c| c.id == id)
            .map(|c| c.spec.clone())
    }

    /// Runs `argv` to completion, sending each output line to `lines`.
    pub async fn exec(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        timeout: Duration,
        lines: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<ExecResult, SandboxError> {
        self.exec_capped(id, argv, cwd, env, timeout, lines, TAIL_BYTES)
            .await
    }

    /// [`Sandboxes::exec`], also keeping the first `max_bytes` of stdout and
    /// of stderr separately (for tools that parse machine output).
    #[allow(clippy::too_many_arguments)]
    pub async fn exec_capped(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        timeout: Duration,
        lines: Option<mpsc::UnboundedSender<String>>,
        max_bytes: usize,
    ) -> Result<ExecResult, SandboxError> {
        let mut child = self
            .backend
            .command(id, argv, cwd, env, false)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| SandboxError::Io {
                what: format!("{} exec", self.backend.name()),
                source,
            })?;
        let (tx, mut rx) = mpsc::unbounded_channel::<(bool, String)>();
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward(out, true, tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward(err, false, tx.clone()));
        }
        drop(tx);
        let mut output = String::new();
        let (mut stdout, mut stderr, mut truncated) = (String::new(), String::new(), false);
        let collect = async {
            while let Some((is_out, line)) = rx.recv().await {
                if let Some(lines) = &lines {
                    let _ = lines.send(line.clone());
                }
                let head = if is_out { &mut stdout } else { &mut stderr };
                if head.len() + line.len() < max_bytes {
                    head.push_str(&line);
                    head.push('\n');
                } else {
                    truncated = true;
                }
                output.push_str(&line);
                output.push('\n');
                if output.len() > 2 * TAIL_BYTES {
                    let cut = output.len() - TAIL_BYTES;
                    let cut = (cut..output.len())
                        .find(|i| output.is_char_boundary(*i))
                        .unwrap_or(cut);
                    output.drain(..cut);
                }
            }
            child.wait().await
        };
        match tokio::time::timeout(timeout, collect).await {
            Ok(status) => {
                let status = status.map_err(|source| SandboxError::Io {
                    what: "waiting for exec".into(),
                    source,
                })?;
                Ok(ExecResult {
                    exit_code: status.code(),
                    timed_out: false,
                    output,
                    stdout,
                    stderr,
                    truncated,
                })
            }
            Err(_) => Ok(ExecResult {
                exit_code: None,
                timed_out: true,
                output: String::new(),
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
            }),
        }
    }

    /// Copies a host file or directory into the sandbox (`guest` is the
    /// destination directory), via tar on both sides.
    pub async fn copy_in(
        &self,
        id: &str,
        host: &Path,
        guest_dir: &str,
    ) -> Result<(), SandboxError> {
        let (parent, name) = split(host)?;
        let mut tar = Command::new("tar")
            .arg("-C")
            .arg(parent)
            .arg("-cf")
            .arg("-")
            .arg(name)
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|source| SandboxError::Io {
                what: "tar".into(),
                source,
            })?;
        let argv = strings(&[
            "sh",
            "-c",
            &format!("mkdir -p '{guest_dir}' && tar -C '{guest_dir}' -xf -"),
        ]);
        let mut untar = self
            .backend
            .command(id, &argv, "/", &BTreeMap::new(), true)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| SandboxError::Io {
                what: "sandbox tar".into(),
                source,
            })?;
        pipe(&mut tar, &mut untar).await?;
        check(untar.wait_with_output().await, "copy_in")?;
        Ok(())
    }

    /// Copies a guest file or directory out to `host_dir` on the host.
    pub async fn copy_out(
        &self,
        id: &str,
        guest: &str,
        host_dir: &Path,
    ) -> Result<(), SandboxError> {
        let (parent, name) = guest
            .rsplit_once('/')
            .map(|(p, n)| (if p.is_empty() { "/" } else { p }, n))
            .ok_or_else(|| SandboxError::Backend(format!("bad guest path {guest}")))?;
        let argv = strings(&["tar", "-C", parent, "-cf", "-", name]);
        let mut tar = self
            .backend
            .command(id, &argv, "/", &BTreeMap::new(), false)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| SandboxError::Io {
                what: "sandbox tar".into(),
                source,
            })?;
        std::fs::create_dir_all(host_dir).map_err(|source| SandboxError::Io {
            what: format!("creating {}", host_dir.display()),
            source,
        })?;
        let mut untar = Command::new("tar")
            .arg("-C")
            .arg(host_dir)
            .arg("-xf")
            .arg("-")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| SandboxError::Io {
                what: "tar".into(),
                source,
            })?;
        pipe(&mut tar, &mut untar).await?;
        check(untar.wait_with_output().await, "copy_out")?;
        Ok(())
    }

    pub async fn destroy(&self, id: &str) -> Result<(), SandboxError> {
        let mut containers = self.containers.lock().await;
        containers.retain(|_, c| c.id != id);
        self.backend.destroy(id).await?;
        self.event("sandbox.destroyed", serde_json::json!({ "sandbox_id": id }));
        Ok(())
    }

    /// Destroys every container of this session.
    pub async fn destroy_all(&self) {
        let all: Vec<Container> = self
            .containers
            .lock()
            .await
            .drain()
            .map(|(_, c)| c)
            .collect();
        for c in all {
            match self.backend.destroy(&c.id).await {
                Ok(()) => self.event(
                    "sandbox.destroyed",
                    serde_json::json!({ "sandbox_id": c.id }),
                ),
                Err(error) => tracing::warn!(id = %c.id, %error, "destroying a sandbox"),
            }
        }
    }

    /// The guest path a host path appears at, given a container's mounts.
    pub fn guest_path(spec: &Spec, host: &Path) -> Option<String> {
        spec.mounts.iter().find_map(|m| {
            let rest = host.strip_prefix(&m.host).ok()?;
            let rest = rest.to_string_lossy();
            Some(if rest.is_empty() {
                m.guest.clone()
            } else {
                format!("{}/{rest}", m.guest.trim_end_matches('/'))
            })
        })
    }
}

/// Mount for a plugin directory: `/plugins/<name>`, read-only.
pub fn plugin_mount(dir: &Path) -> Mount {
    let name = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugin".into());
    Mount {
        host: dir.to_owned(),
        guest: format!("{PLUGINS}/{name}"),
        readonly: true,
    }
}

fn strings(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_owned()).collect()
}

fn split(path: &Path) -> Result<(&Path, &std::ffi::OsStr), SandboxError> {
    match (path.parent(), path.file_name()) {
        (Some(p), Some(n)) => Ok((
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            },
            n,
        )),
        _ => Err(SandboxError::Backend(format!(
            "bad path {}",
            path.display()
        ))),
    }
}

async fn pipe(
    from: &mut tokio::process::Child,
    to: &mut tokio::process::Child,
) -> Result<(), SandboxError> {
    let (Some(mut out), Some(mut input)) = (from.stdout.take(), to.stdin.take()) else {
        return Err(SandboxError::Backend("missing pipe".into()));
    };
    // The reading tar stops at the archive's end marker and may exit before
    // the writer's trailing padding arrives: a broken pipe there is normal,
    // and the reader's own exit status (checked by the caller) is what counts.
    let mut reader_done_early = false;
    match tokio::io::copy(&mut out, &mut input).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => reader_done_early = true,
        Err(source) => {
            return Err(SandboxError::Io {
                what: "copying through tar".into(),
                source,
            });
        }
    }
    input.shutdown().await.ok();
    drop(input);
    let status = from.wait().await.map_err(|source| SandboxError::Io {
        what: "tar".into(),
        source,
    })?;
    // A writer cut off by the reader finishing early may die of SIGPIPE.
    if !status.success() && !reader_done_early {
        return Err(SandboxError::Backend(format!("tar exited with {status}")));
    }
    Ok(())
}

fn check(out: std::io::Result<std::process::Output>, what: &str) -> Result<(), SandboxError> {
    let out = out.map_err(|source| SandboxError::Io {
        what: what.into(),
        source,
    })?;
    if out.status.success() {
        Ok(())
    } else {
        Err(SandboxError::Backend(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

async fn forward(
    stream: impl AsyncRead + Unpin,
    is_out: bool,
    tx: mpsc::UnboundedSender<(bool, String)>,
) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send((is_out, line)).is_err() {
            break;
        }
    }
}
