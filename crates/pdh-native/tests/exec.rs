//! `exec@1`: process-group kills and the cargo lock-wait shim.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pdh_kernel::{BoxError, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, ServiceName};
use pdh_native::HostExec;
use serde_json::{Value, json};
use tempfile::TempDir;

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap()
}

struct Probe(Manifest, Arc<Mutex<Option<Context>>>);
impl Plugin for Probe {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        *self.1.lock().unwrap() = Some(ctx.clone());
        Ok(())
    }
}

struct Rig {
    dir: TempDir,
    log: PathBuf,
    kernel: Kernel,
    ctx: Context,
}

async fn rig() -> Rig {
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    rig_at(dir, workspace).await
}

async fn rig_at(dir: TempDir, workspace: PathBuf) -> Rig {
    let log = dir.path().join("log.jsonl");
    let kernel = KernelBuilder::new(&log).start().unwrap();
    kernel
        .mount(Arc::new(HostExec::new(workspace)))
        .await
        .unwrap();
    let slot = Arc::default();
    let probe = Probe(
        Manifest::new("probe", "1").requires(svc("exec@1")),
        Arc::clone(&slot),
    );
    kernel.mount(Arc::new(probe)).await.unwrap();
    kernel.settle().await.unwrap();
    let ctx = slot.lock().unwrap().clone().unwrap();
    Rig {
        dir,
        log,
        kernel,
        ctx,
    }
}

impl Rig {
    async fn run(&self, args: Value) -> Value {
        let exec = self.ctx.inject(&svc("exec@1")).unwrap().unwrap();
        exec.call("run", args).await.unwrap()
    }

    /// A fake `cargo` that waits on "the lock", then fails with 3.
    fn fake_cargo(&self) -> PathBuf {
        let bin = self.dir.path().join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let cargo = bin.join("cargo");
        std::fs::write(
            &cargo,
            "#!/bin/sh\n\
             echo '    Blocking waiting for file lock on build directory' >&2\n\
             sleep 1\n\
             echo '   Compiling x' >&2\n\
             exit 3\n",
        )
        .unwrap();
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(&cargo)
            .status()
            .unwrap();
        bin
    }

    fn outputs(&self, call_id: &str) -> Vec<Value> {
        self.kernel.flush_log().unwrap();
        pdh_log::Reader::open(&self.log)
            .unwrap()
            .map(Result::unwrap)
            .filter(|e: &Event| e.topic == "tool.call.output" && e.payload["call_id"] == call_id)
            .map(|e| e.payload)
            .collect()
    }
}

/// The shim stays first on PATH; the fake cargo comes right after it.
fn with_fake_cargo(bin: &Path, cmd: &str) -> String {
    format!("PATH=\"${{PATH%%:*}}:{}:$PATH\"; {cmd}", bin.display())
}

#[tokio::test(flavor = "multi_thread")]
async fn lock_waits_show_even_when_stderr_is_filtered() {
    let rig = rig().await;
    let bin = rig.fake_cargo();
    let cmd = with_fake_cargo(&bin, "cargo build 2>&1 | grep -v Blocking; true");
    let out = rig.run(json!({ "cmd": cmd, "call_id": "c1" })).await;
    assert_eq!(out["exit_code"], 0, "{out}");
    let notices: Vec<&str> = out["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(
        notices[0],
        "cargo: Blocking waiting for file lock on build directory"
    );
    assert!(
        notices[1].starts_with("cargo: lock acquired after "),
        "{notices:?}"
    );
    let output = out["output"].as_str().unwrap();
    assert!(
        output.starts_with(
            "[pdh] cargo: Blocking waiting for file lock on build directory\n\
             [pdh] cargo: lock acquired after "
        ),
        "{output}"
    );
    assert!(output.contains("   Compiling x\n"), "{output}");
    let streamed: Vec<Value> = rig
        .outputs("c1")
        .into_iter()
        .filter(|p| p["stream"] == "notice")
        .collect();
    assert_eq!(streamed.len(), 2, "{streamed:?}");
    assert_eq!(
        streamed[0]["text"],
        "[pdh] cargo: Blocking waiting for file lock on build directory\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_shim_keeps_cargos_exit_status_and_unfiltered_lines_once() {
    let rig = rig().await;
    let bin = rig.fake_cargo();
    let cmd = with_fake_cargo(&bin, "cargo build; echo code=$?");
    let out = rig.run(json!({ "cmd": cmd })).await;
    let output = out["output"].as_str().unwrap();
    assert!(output.contains("code=3\n"), "{output}");
    assert_eq!(
        output
            .matches("Blocking waiting for file lock on build directory")
            .count(),
        1,
        "shown unfiltered, so not repeated on top: {output}"
    );
    assert!(
        output.starts_with("[pdh] cargo: lock acquired after "),
        "{output}"
    );
    assert_eq!(out["notices"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_without_cargo_have_no_notices() {
    let rig = rig().await;
    let out = rig.run(json!({ "cmd": "echo hi" })).await;
    assert_eq!(out["output"], "hi\n");
    assert!(out.get("notices").is_none(), "{out}");
}

fn alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timeout_kills_the_whole_process_group() {
    let rig = rig().await;
    let pidfile = rig.dir.path().join("sleep.pid");
    let cmd = format!("sleep 30 & echo $! > '{}'; wait", pidfile.display());
    let started = Instant::now();
    let out = rig.run(json!({ "cmd": cmd, "timeout_s": 1 })).await;
    assert_eq!(out["timed_out"], true, "{out}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid = std::fs::read_to_string(&pidfile).unwrap();
    let pid = pid.trim();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !alive(pid),
        "the background sleep {pid} outlived the timeout"
    );
}

fn git(dir: &Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

/// A rig whose workspace is a worktree (`wt`) of a repo (`main`).
async fn worktree_rig() -> (Rig, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let main = dir.path().join("main");
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let wt = dir.path().join("wt");
    git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let (main, wt) = (main.canonicalize().unwrap(), wt.canonicalize().unwrap());
    (rig_at(dir, wt.clone()).await, main, wt)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_dir_into_a_checkout_is_warned_about_but_runs() {
    let (rig, main, wt) = worktree_rig().await;
    let into_main = format!(
        "warning: CARGO_TARGET_DIR points into {}: builds there wait on that checkout's \
         cargo lock and fight its builds; leave it unset (this checkout has its own target/)",
        main.display()
    );
    let main_target = main.join("target");
    for (i, cmd) in [
        format!("CARGO_TARGET_DIR={} echo ran", main_target.display()),
        "export CARGO_TARGET_DIR=../main/target; echo ran".to_owned(),
        ": cargo build --target-dir ../main/target; echo ran".to_owned(),
        ": cargo build --target-dir=\"../main/target\"; echo ran".to_owned(),
    ]
    .iter()
    .enumerate()
    {
        let call_id = format!("t{i}");
        let out = rig.run(json!({ "cmd": cmd, "call_id": call_id })).await;
        assert_eq!(out["notices"], json!([into_main]), "{cmd}: {out}");
        assert_eq!(out["output"], format!("[pdh] {into_main}\nran\n"), "{cmd}");
        let streamed: Vec<Value> = rig
            .outputs(&call_id)
            .into_iter()
            .filter(|p| p["stream"] == "notice")
            .collect();
        assert_eq!(streamed.len(), 1, "{cmd}: {streamed:?}");
        assert_eq!(streamed[0]["text"], format!("[pdh] {into_main}\n"));
    }
    // Into the worktree itself: named as that checkout.
    let out = rig
        .run(json!({ "cmd": "CARGO_TARGET_DIR=target echo ran" }))
        .await;
    let notice = out["notices"][0].as_str().unwrap();
    assert!(
        notice.starts_with(&format!(
            "warning: CARGO_TARGET_DIR points into {}:",
            wt.display()
        )),
        "{notice}"
    );
    // Elsewhere: no warning.
    let elsewhere = rig.dir.path().join("elsewhere");
    let out = rig
        .run(json!({ "cmd": format!("CARGO_TARGET_DIR={} echo ran", elsewhere.display()) }))
        .await;
    assert!(out.get("notices").is_none(), "{out}");
    assert_eq!(out["output"], "ran\n");
}
