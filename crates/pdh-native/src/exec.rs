use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use pdh_kernel::{BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceObj};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::svc;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
const TAIL_BYTES: usize = 8 * 1024;
/// How often the notices file is read while a command runs.
const NOTICE_POLL: Duration = Duration::from_millis(500);

/// The `cargo` shim put first on PATH for every command (see the script).
const CARGO_SHIM: &str = include_str!("cargo-shim.sh");

/// Kills a command's whole process group (`kill -KILL -- -<pgid>`) when
/// dropped, unless [`disarm`](Self::disarm)ed first: a timed-out, cancelled
/// or abandoned command takes its children (a `cargo` under `sh -c`, and
/// the cargo lock it holds) with it. Spawn the command with
/// [`own_process_group`] so its pid is its group id.
pub struct GroupKill(Option<u32>);

impl GroupKill {
    /// Guards the group led by `pid` (the spawned child's [`id`]).
    ///
    /// [`id`]: tokio::process::Child::id
    pub fn new(pid: Option<u32>) -> Self {
        Self(pid)
    }

    /// The command finished on its own: leave whatever it left running.
    pub fn disarm(&mut self) {
        self.0 = None;
    }

    /// Kills the group now (at most once).
    pub fn kill(&mut self) {
        let Some(pgid) = self.0.take() else {
            return;
        };
        let killed = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{pgid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Err(error) = killed {
            tracing::warn!(%error, pgid, "killing a command's process group");
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Makes `cmd` lead a process group of its own, for [`GroupKill`].
pub fn own_process_group(cmd: &mut Command) -> &mut Command {
    cmd.process_group(0)
}

/// `exec@1`: runs `sh -c <cmd>` in the workspace. **No sandbox** (Phase 6
/// replaces this with `sandbox@1`); only plugins with the `exec` capability
/// can reach it, and the profile's policy should ask before shell tools run.
pub struct HostExec {
    manifest: Manifest,
    workspace: PathBuf,
}

impl HostExec {
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            manifest: Manifest::new("pdh.host-exec", env!("CARGO_PKG_VERSION"))
                .provides(svc("exec@1")),
            workspace,
        }
    }
}

impl Plugin for HostExec {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let service = Arc::new(Exec {
            ctx: ctx.clone(),
            workspace: self.workspace.clone(),
        });
        ctx.provide(svc("exec@1"), service)?;
        Ok(())
    }
}

struct Exec {
    ctx: Context,
    workspace: PathBuf,
}

impl ServiceObj for Exec {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "run" => self.run(args).await,
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// Emits a call's `tool.call.output` events, numbered in order.
struct Emitter<'a> {
    ctx: &'a Context,
    call_id: &'a str,
    cause: Option<u64>,
    seq: u64,
}

impl Emitter<'_> {
    fn emit(&mut self, stream: &str, text: &str) {
        let payload =
            json!({ "call_id": self.call_id, "seq": self.seq, "stream": stream, "text": text });
        self.seq += 1;
        let emitted = match self.cause {
            Some(cause) => self.ctx.emit_caused("tool.call.output", payload, cause),
            None => self.ctx.emit("tool.call.output", payload),
        };
        if let Err(error) = emitted {
            tracing::warn!(%error, "dropping exec output");
        }
    }

    /// A notice: stream `notice` (clients show any stream's text as is).
    fn notice(&mut self, notice: &str) {
        self.emit("notice", &format!("[pdh] {notice}\n"));
    }
}

impl Exec {
    /// `{cmd, call_id?, cause?, timeout_s?, quiet?, max_bytes?}` →
    /// `{exit_code, timed_out, output, stdout, stderr, truncated, notices?}`.
    ///
    /// Each output line is emitted as `tool.call.output` as it arrives,
    /// unless `quiet` (tools that parse machine output, like `rg --json`).
    /// `output` is the last 8 KB of both streams; with `max_bytes` (≤ 4 MB),
    /// `stdout`/`stderr` keep their *first* `max_bytes` each instead.
    ///
    /// The command leads its own process group; on timeout, cancel or drop
    /// the whole group is killed. A `cargo` shim first on PATH records
    /// cargo's lock waits even when the command filters stderr: each one is
    /// emitted as a `notice` output line, listed in `notices` and (unless
    /// `quiet`) put on top of `output` as `[pdh] cargo: …`. A command that
    /// points `CARGO_TARGET_DIR` (or `--target-dir`) into this checkout or
    /// the main one gets a warning the same way; it still runs.
    async fn run(&self, args: Value) -> Result<Value, ServiceError> {
        let cmd = args["cmd"]
            .as_str()
            .ok_or_else(|| ServiceError::Failed("run needs a string `cmd`".into()))?;
        let call_id = args["call_id"].as_str().unwrap_or_default().to_owned();
        let cause = args["cause"].as_u64();
        let timeout = args["timeout_s"]
            .as_u64()
            .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
        let quiet = args["quiet"].as_bool().unwrap_or(false);
        let max_bytes = args["max_bytes"]
            .as_u64()
            .map_or(TAIL_BYTES, |n| (n as usize).min(4 << 20));

        let mut notices = NoticeFile::new();
        let mut warnings = Vec::new();
        for dir in target_dirs(cmd) {
            if let Some(checkout) = into_checkout(&dir, &self.workspace).await {
                warnings.push(target_dir_warning(&checkout));
            }
        }
        warnings.dedup();
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(cmd)
            .current_dir(&self.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        own_process_group(&mut command);
        if let Some(shim) = cargo_shim_dir() {
            let mut dirs = vec![shim.to_path_buf()];
            if let Some(path) = std::env::var_os("PATH") {
                dirs.extend(std::env::split_paths(&path));
            }
            if let Ok(path) = std::env::join_paths(dirs) {
                command.env("PATH", path);
                command.env("PDH_CARGO_NOTICES", &notices.path);
            }
        }
        let mut child = command
            .spawn()
            .map_err(|e| ServiceError::Failed(format!("spawning sh: {e}")))?;
        let mut group = GroupKill::new(child.id());

        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward_lines(out, "stdout", tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward_lines(err, "stderr", tx.clone()));
        }
        drop(tx);

        let cancel = self.ctx.cancel_token();
        let mut emitter = Emitter {
            ctx: &self.ctx,
            call_id: &call_id,
            cause,
            seq: 0,
        };
        let mut tail = String::new();
        let (mut stdout, mut stderr, mut truncated) = (String::new(), String::new(), false);
        for warning in &warnings {
            emitter.notice(warning);
        }
        let mut ticker = tokio::time::interval(NOTICE_POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let collect = async {
            loop {
                let (stream, line) = tokio::select! {
                    got = rx.recv() => match got {
                        Some(got) => got,
                        None => break,
                    },
                    _ = ticker.tick() => {
                        for notice in notices.poll() {
                            emitter.notice(&notice);
                        }
                        continue;
                    }
                };
                if !quiet {
                    emitter.emit(stream, &line);
                }
                let head = if stream == "stdout" {
                    &mut stdout
                } else {
                    &mut stderr
                };
                if head.len() + line.len() <= max_bytes {
                    head.push_str(&line);
                } else {
                    truncated = true;
                }
                tail.push_str(&line);
                if tail.len() > TAIL_BYTES {
                    let cut = tail.len() - TAIL_BYTES;
                    let cut = (cut..tail.len())
                        .find(|&i| tail.is_char_boundary(i))
                        .unwrap_or(cut);
                    tail.drain(..cut);
                }
            }
            child.wait().await
        };
        let outcome = tokio::select! {
            () = cancel.cancelled() => return Err(ServiceError::Failed("aborted_by_reload".into())),
            outcome = tokio::time::timeout(timeout, collect) => outcome,
        };
        let (exit_code, timed_out) = match outcome {
            Ok(Ok(status)) => {
                group.disarm();
                (status.code().unwrap_or(-1), false)
            }
            Ok(Err(e)) => return Err(ServiceError::Failed(format!("waiting for sh: {e}"))),
            Err(_) => {
                group.kill();
                (-1, true)
            }
        };
        for notice in notices.poll() {
            emitter.notice(&notice);
        }
        let mut notices = [warnings, std::mem::take(&mut notices.seen)].concat();
        notices.dedup();
        let output = if quiet {
            tail
        } else {
            with_notices(&notices, tail)
        };
        let mut result = json!({
            "exit_code": exit_code,
            "timed_out": timed_out,
            "output": output,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": truncated,
        });
        if !notices.is_empty() {
            result["notices"] = json!(notices);
        }
        Ok(result)
    }
}

/// `output` with a `[pdh] <notice>` line on top for each notice whose text
/// isn't in it already (a lock wait that reached the output unfiltered).
fn with_notices(notices: &[String], output: String) -> String {
    let mut head = String::new();
    for notice in notices {
        let line = notice.strip_prefix("cargo: ").unwrap_or(notice);
        if !output.contains(line) {
            head.push_str("[pdh] ");
            head.push_str(notice);
            head.push('\n');
        }
    }
    head + &output
}

fn target_dir_warning(checkout: &Path) -> String {
    format!(
        "warning: CARGO_TARGET_DIR points into {}: builds there wait on that checkout's \
         cargo lock and fight its builds; leave it unset (this checkout has its own target/)",
        checkout.display()
    )
}

/// The target dirs `cmd` sets, as written: `CARGO_TARGET_DIR=<p>` (also
/// after `export`), `--target-dir <p>` and `--target-dir=<p>`.
fn target_dirs(cmd: &str) -> Vec<String> {
    let words = shell_words(cmd);
    let mut out = Vec::new();
    for (i, word) in words.iter().enumerate() {
        if let Some(dir) = word
            .strip_prefix("CARGO_TARGET_DIR=")
            .or_else(|| word.strip_prefix("--target-dir="))
        {
            out.push(dir.to_owned());
        } else if word == "--target-dir"
            && let Some(dir) = words.get(i + 1)
        {
            out.push(dir.clone());
        }
    }
    out.retain(|d| !d.is_empty());
    out
}

/// `cmd` split into words roughly as `sh` would: on blanks and `;&|()`,
/// with quotes removed (no expansion).
fn shell_words(cmd: &str) -> Vec<String> {
    let (mut words, mut word, mut quote) = (Vec::new(), String::new(), None);
    let mut in_word = false;
    let mut chars = cmd.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                    in_word = true;
                }
            }
            (None, c) if c.is_whitespace() || ";&|()".contains(c) => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

/// The checkout `dir` (as written in a command run in `workspace`) points
/// into: the workspace's git toplevel or the main checkout, if either.
async fn into_checkout(dir: &str, workspace: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let dir = real(&resolve_dir(dir, workspace, home.as_deref())?);
    let toplevel = git_path(workspace, &["rev-parse", "--show-toplevel"]).await;
    let common = git_path(
        workspace,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await;
    let main = common
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    [toplevel, main]
        .into_iter()
        .flatten()
        .map(|c| real(&c))
        .filter(|c| dir.starts_with(c))
        .max_by_key(|c| c.components().count())
}

/// `dir` as an absolute path: `~` and `$HOME` expanded, relative paths
/// against `workspace`. `None` for anything else with a `$` in it.
fn resolve_dir(dir: &str, workspace: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let home_rest = ["~", "$HOME", "${HOME}"].iter().find_map(|h| {
        let rest = dir.strip_prefix(h)?;
        (rest.is_empty() || rest.starts_with('/')).then_some(rest)
    });
    let path = match home_rest {
        Some(rest) => home?.join(rest.trim_start_matches('/')),
        None if dir.contains('$') => return None,
        None => workspace.join(dir),
    };
    Some(path)
}

/// `path` with `.`/`..` dropped and symlinks resolved as far as it exists
/// (it may not yet: a target dir is made by the build).
fn real(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    let mut rest = Vec::new();
    let mut base = clean.as_path();
    loop {
        if let Ok(found) = base.canonicalize() {
            return rest.iter().rev().fold(found, |p, name| p.join(name));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                base = parent;
            }
            _ => return clean,
        }
    }
}

/// A path git prints for `args` in `dir`, if it does.
async fn git_path(dir: &Path, args: &[&str]) -> Option<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (out.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

/// The per-call file the cargo shim appends its notices to, read as it grows
/// and removed when dropped.
struct NoticeFile {
    path: PathBuf,
    read: usize,
    seen: Vec<String>,
}

impl NoticeFile {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "pdh-notices-{}-{n}-{nanos}.log",
            std::process::id()
        ));
        Self {
            path,
            read: 0,
            seen: Vec::new(),
        }
    }

    /// The notices written since the last poll (complete lines only), as
    /// `cargo: <line>`.
    fn poll(&mut self) -> Vec<String> {
        let Ok(bytes) = std::fs::read(&self.path) else {
            return Vec::new();
        };
        let Some(new) = bytes.get(self.read..) else {
            return Vec::new();
        };
        let Some(end) = new.iter().rposition(|&b| b == b'\n') else {
            return Vec::new();
        };
        self.read += end + 1;
        let fresh: Vec<String> = String::from_utf8_lossy(&new[..end])
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(|l| format!("cargo: {l}"))
            .collect();
        self.seen.extend(fresh.iter().cloned());
        fresh
    }
}

impl Drop for NoticeFile {
    fn drop(&mut self) {
        // Most commands run no cargo and never create it.
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The directory holding the cargo shim, written once per process (`None`
/// if it can't be: commands then run without it).
fn cargo_shim_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| match install_shim(&std::env::temp_dir()) {
        Ok(dir) => Some(dir),
        Err(error) => {
            tracing::warn!(%error, "writing the cargo shim; running without it");
            None
        }
    })
    .as_deref()
}

/// Writes the shim to `<base>/pdh-cargo-shim-<hash>/cargo` (atomically, by
/// rename) unless it is there already; returns the directory.
fn install_shim(base: &Path) -> std::io::Result<PathBuf> {
    let hash = blake3::hash(CARGO_SHIM.as_bytes()).to_hex();
    let dir = base.join(format!("pdh-cargo-shim-{}", &hash[..16]));
    let path = dir.join("cargo");
    let current = std::fs::read(&path).is_ok_and(|b| b == CARGO_SHIM.as_bytes())
        && std::fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o111 == 0o111);
    if current {
        return Ok(dir);
    }
    std::fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".cargo.{}.tmp", std::process::id()));
    std::fs::write(&tmp, CARGO_SHIM)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&tmp, &path)?;
    Ok(dir)
}

async fn forward_lines(
    reader: impl AsyncRead + Unpin,
    stream: &'static str,
    tx: mpsc::UnboundedSender<(&'static str, String)>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send((stream, format!("{line}\n"))).is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_shim_is_written_once_and_executable() {
        let base = tempfile::tempdir().unwrap();
        let dir = install_shim(base.path()).unwrap();
        let shim = dir.join("cargo");
        assert_eq!(std::fs::read_to_string(&shim).unwrap(), CARGO_SHIM);
        let mode = std::fs::metadata(&shim).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(install_shim(base.path()).unwrap(), dir);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no temp files left"
        );
    }

    #[test]
    fn target_dirs_are_found_however_they_are_set() {
        assert_eq!(
            target_dirs(
                "CARGO_TARGET_DIR='/a b' cargo x; export CARGO_TARGET_DIR=c && \
                 cargo build --target-dir d|cat; cargo t --target-dir=\"e\""
            ),
            ["/a b", "c", "d", "e"]
        );
        assert!(target_dirs("cargo build; echo CARGO_TARGET_DIR").is_empty());
        assert!(target_dirs("CARGO_TARGET_DIR= cargo build").is_empty());
    }

    #[test]
    fn target_dirs_resolve_home_and_relative_paths() {
        let (ws, home) = (Path::new("/w/s"), Some(Path::new("/h")));
        assert_eq!(resolve_dir("~/t", ws, home).unwrap(), Path::new("/h/t"));
        assert_eq!(resolve_dir("$HOME/t", ws, home).unwrap(), Path::new("/h/t"));
        assert_eq!(resolve_dir("~", ws, home).unwrap(), Path::new("/h"));
        assert_eq!(
            resolve_dir("../t", ws, home).unwrap(),
            Path::new("/w/s/../t")
        );
        assert_eq!(resolve_dir("/abs", ws, home).unwrap(), Path::new("/abs"));
        assert!(resolve_dir("$OTHER/t", ws, home).is_none());
        assert!(resolve_dir("~x/t", ws, home).unwrap().starts_with("/w/s"));
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().canonicalize().unwrap();
        assert_eq!(
            real(&dir.path().join("a/../not-yet/target")),
            real_dir.join("not-yet/target")
        );
    }

    #[test]
    fn notices_go_on_top_unless_already_shown() {
        let notices = [
            "cargo: Blocking waiting for file lock on build directory".to_owned(),
            "cargo: lock acquired after 2s".to_owned(),
        ];
        assert_eq!(
            with_notices(&notices, "   Compiling x\n".into()),
            "[pdh] cargo: Blocking waiting for file lock on build directory\n\
             [pdh] cargo: lock acquired after 2s\n   Compiling x\n"
        );
        assert_eq!(
            with_notices(
                &notices,
                "    Blocking waiting for file lock on build directory\n".into()
            ),
            "[pdh] cargo: lock acquired after 2s\n    Blocking waiting for file lock on build directory\n"
        );
    }
}
