//! Apple Containers (`container` CLI, macOS 26+): each sandbox is a
//! lightweight Linux VM with a read-only root, `/tmp` on tmpfs, the
//! workspace mounted read-write at `/workspace` and plugin directories
//! read-only under `/plugins`. Network is off unless the spec allows it:
//! the container joins `pdh-none`, a host-only (`--internal`) network.

use std::collections::BTreeMap;
use std::process::Stdio;

use pdh_kernel::BoxFuture;
use tokio::process::Command;

use crate::{Backend, Labelled, SandboxError, Spec};

/// Host-only network for sandboxes without network access.
pub const NO_NETWORK: &str = "pdh-none";

/// Attempts at `container run` when the runtime fails transiently.
const CREATE_TRIES: u32 = 2;

/// Runtime hiccups worth one retry, as opposed to a bad spec or image.
fn transient(e: &SandboxError) -> bool {
    let text = e.to_string();
    ["XPC timeout", "failed to bootstrap container"]
        .iter()
        .any(|m| text.contains(m))
}

pub struct AppleContainers {
    cli: String,
}

impl Default for AppleContainers {
    fn default() -> Self {
        Self {
            cli: "container".into(),
        }
    }
}

impl AppleContainers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drives another `container`-compatible CLI (tests use a fake).
    pub fn with_cli(cli: impl Into<String>) -> Self {
        Self { cli: cli.into() }
    }

    /// Is the `container` service up?
    pub async fn available() -> bool {
        Command::new("container")
            .args(["system", "status"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok_and(|s| s.success())
    }

    /// Deletes every container labelled `pdh.session=<session>` (or any
    /// `pdh.session` when `None`): cleanup after a crash. Returns the ids.
    pub async fn remove_labelled(
        &self,
        session: Option<&str>,
    ) -> Result<Vec<String>, SandboxError> {
        let ids: Vec<String> = self
            .list_labelled()
            .await?
            .into_iter()
            .filter(|c| session.is_none_or(|s| s == c.session))
            .map(|c| c.id)
            .collect();
        for id in &ids {
            self.run(&["delete".into(), "--force".into(), id.clone()])
                .await?;
        }
        Ok(ids)
    }

    /// `container list --all --format json`, keeping the containers with a
    /// `pdh.session` label (an unparsable listing counts as none).
    async fn list_labelled(&self) -> Result<Vec<Labelled>, SandboxError> {
        let out = self
            .run(&[
                "list".into(),
                "--all".into(),
                "--format".into(),
                "json".into(),
            ])
            .await?;
        let list: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        Ok(list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| {
                let cfg = &c["configuration"];
                let labels = &cfg["labels"];
                Some(Labelled {
                    id: cfg["id"].as_str()?.to_owned(),
                    session: labels["pdh.session"].as_str()?.to_owned(),
                    home: labels["pdh.home"].as_str().map(str::to_owned),
                })
            })
            .collect())
    }

    async fn run(&self, args: &[String]) -> Result<String, SandboxError> {
        let out = Command::new(&self.cli)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|source| SandboxError::Io {
                what: format!("{} {}", self.cli, args.first().map_or("", String::as_str)),
                source,
            })?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        } else {
            Err(SandboxError::Backend(format!(
                "container {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }

    async fn ensure_no_network(&self) -> Result<(), SandboxError> {
        let list = self
            .run(&["network".into(), "list".into(), "--quiet".into()])
            .await
            .unwrap_or_default();
        if list.lines().any(|l| l.trim() == NO_NETWORK) {
            return Ok(());
        }
        match self
            .run(&[
                "network".into(),
                "create".into(),
                "--internal".into(),
                NO_NETWORK.into(),
            ])
            .await
        {
            Ok(_) => Ok(()),
            Err(SandboxError::Backend(e)) if e.contains("exists") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The `container run` arguments for `spec` (public for tests).
    pub fn run_args(spec: &Spec, name: &str) -> Vec<String> {
        let mut a: Vec<String> = vec![
            "run".into(),
            "--detach".into(),
            "--name".into(),
            name.into(),
            "--label".into(),
            format!("pdh.session={}", spec.session),
        ];
        if let Some(owner) = &spec.owner {
            a.push("--label".into());
            a.push(format!("pdh.home={owner}"));
        }
        a.extend([
            "--read-only".into(),
            "--tmpfs".into(),
            "/tmp".into(),
            "--workdir".into(),
            crate::WORKSPACE.into(),
            "--env".into(),
            "PYTHONDONTWRITEBYTECODE=1".into(),
            "--env".into(),
            "HOME=/tmp".into(),
        ]);
        for m in &spec.mounts {
            let mut mount = format!("type=bind,source={},target={}", m.host.display(), m.guest);
            if m.readonly {
                mount.push_str(",readonly");
            }
            a.push("--mount".into());
            a.push(mount);
        }
        if !spec.network {
            a.push("--network".into());
            a.push(NO_NETWORK.into());
        }
        if let Some(mb) = spec.limits.memory_mb {
            a.push("--memory".into());
            a.push(format!("{mb}M"));
        }
        if let Some(cpus) = spec.limits.cpus {
            a.push("--cpus".into());
            a.push(cpus.to_string());
        }
        if let Some(pids) = spec.limits.pids {
            a.push("--ulimit".into());
            a.push(format!("nproc={pids}"));
        }
        for (k, v) in &spec.env {
            a.push("--env".into());
            a.push(format!("{k}={v}"));
        }
        a.push(spec.image.clone());
        a.extend(["sleep".into(), "infinity".into()]);
        a
    }
}

impl Backend for AppleContainers {
    fn name(&self) -> &'static str {
        "apple-containers"
    }

    fn create<'a>(&'a self, spec: &'a Spec) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move {
            if !spec.network {
                self.ensure_no_network().await?;
            }
            let short: String = spec
                .session
                .chars()
                .rev()
                .take(8)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let name = format!(
                "pdh-{short}-{:x}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            );
            // A failed run can leave a half-made container behind, and the
            // runtime's XPC calls time out under load: remove what is left
            // and try once more before giving up.
            let mut tries = 0;
            loop {
                tries += 1;
                match self.run(&Self::run_args(spec, &name)).await {
                    Ok(_) => return Ok(name),
                    Err(e) => {
                        let _ = self
                            .run(&["delete".into(), "--force".into(), name.clone()])
                            .await;
                        if tries >= CREATE_TRIES || !transient(&e) {
                            return Err(e);
                        }
                        tracing::warn!(error = %e, "container create failed; retrying");
                    }
                }
            }
        })
    }

    fn command(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        stdin: bool,
    ) -> Command {
        let mut c = Command::new(&self.cli);
        c.arg("exec");
        if stdin {
            c.arg("--interactive");
        }
        c.arg("--workdir").arg(cwd);
        for (k, v) in env {
            c.arg("--env").arg(format!("{k}={v}"));
        }
        c.arg(id).args(argv);
        c
    }

    fn labelled(&self) -> BoxFuture<'_, Result<Vec<Labelled>, SandboxError>> {
        Box::pin(self.list_labelled())
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            let delete = ["delete".to_owned(), "--force".to_owned(), id.to_owned()];
            match self.run(&delete).await {
                Err(e) if transient(&e) => self.run(&delete).await.map(|_| ()),
                other => other.map(|_| ()),
            }
        })
    }
}
