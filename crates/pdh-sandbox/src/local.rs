//! A "sandbox" that runs on the host: guest paths are mapped back to their
//! host mounts. **No isolation at all** — network, read-only root and limits
//! are not enforced. It exists so the `sandbox@1` contract can be exercised
//! in CI and on machines without a container runtime.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use pdh_kernel::BoxFuture;
use tokio::process::Command;

use crate::{Backend, Mount, SandboxError, Spec};

#[derive(Default)]
pub struct LocalBackend {
    mounts: Mutex<HashMap<String, Vec<Mount>>>,
    next: std::sync::atomic::AtomicU64,
}

impl LocalBackend {
    pub fn new() -> Self {
        Self::default()
    }

    fn map(&self, id: &str, value: &str) -> String {
        let mounts = self
            .mounts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mounts) = mounts.get(id) else {
            return value.to_owned();
        };
        // Longest guest prefix first, inside arguments too (`tar -C /workspace`).
        let mut sorted: Vec<&Mount> = mounts.iter().collect();
        sorted.sort_by_key(|m| std::cmp::Reverse(m.guest.len()));
        let mut out = value.to_owned();
        for m in sorted {
            out = out.replace(&m.guest, &m.host.display().to_string());
        }
        out
    }
}

impl Backend for LocalBackend {
    fn name(&self) -> &'static str {
        "local"
    }

    fn isolated(&self) -> bool {
        false
    }

    fn create<'a>(&'a self, spec: &'a Spec) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move {
            let n = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let id = format!("local-{}-{n}", spec.session);
            self.mounts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id.clone(), spec.mounts.clone());
            Ok(id)
        })
    }

    fn command(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        _stdin: bool,
    ) -> Command {
        let argv: Vec<String> = argv.iter().map(|a| self.map(id, a)).collect();
        let (program, args) = argv
            .split_first()
            .map_or(("true", &[][..]), |(p, a)| (p.as_str(), a));
        let mut c = Command::new(program);
        c.args(args).current_dir(self.map(id, cwd)).envs(env);
        c
    }

    fn destroy<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SandboxError>> {
        Box::pin(async move {
            self.mounts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id);
            Ok(())
        })
    }
}
