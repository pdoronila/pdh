//! The sandbox contract on the local backend (always), and the Apple
//! Containers backend when `container system status` says it is running.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use pdh_sandbox::apple::AppleContainers;
use pdh_sandbox::local::LocalBackend;
use pdh_sandbox::{Backend, Limits, Mount, Sandboxes, Spec, WORKSPACE};
use tempfile::TempDir;

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_owned()).collect()
}

fn sh(cmd: &str) -> Vec<String> {
    argv(&["sh", "-c", cmd])
}

async fn exec(s: &Sandboxes, id: &str, cmd: &str) -> pdh_sandbox::ExecResult {
    s.exec(
        id,
        &sh(cmd),
        WORKSPACE,
        &BTreeMap::new(),
        Duration::from_secs(60),
        None,
    )
    .await
    .unwrap()
}

/// What every backend must do: reuse, workspace writes, streaming, exit
/// codes, timeouts, copy in and out.
async fn contract(backend: Arc<dyn Backend>, image: &str) {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("hello.txt"), "hi\n").unwrap();
    let s = Sandboxes::new(backend, "test-session", ws.path(), image);

    let (id, created) = s.ensure(None, &[], false).await.unwrap();
    assert!(created);
    let (again, created) = s.ensure(None, &[], false).await.unwrap();
    assert_eq!((again.as_str(), created), (id.as_str(), false), "reused");

    let r = exec(&s, &id, "cat hello.txt && echo made > out.txt && exit 7").await;
    assert_eq!(r.exit_code, Some(7));
    assert!(r.output.contains("hi"), "{r:?}");
    assert_eq!(
        std::fs::read_to_string(ws.path().join("out.txt")).unwrap(),
        "made\n"
    );

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    s.exec(
        &id,
        &sh("echo one; echo two 1>&2"),
        WORKSPACE,
        &BTreeMap::new(),
        Duration::from_secs(60),
        Some(tx),
    )
    .await
    .unwrap();
    let mut lines = Vec::new();
    while let Ok(l) = rx.try_recv() {
        lines.push(l);
    }
    lines.sort();
    assert_eq!(lines, ["one", "two"]);

    let r = s
        .exec(
            &id,
            &sh("sleep 5"),
            WORKSPACE,
            &BTreeMap::new(),
            Duration::from_millis(300),
            None,
        )
        .await
        .unwrap();
    assert!(r.timed_out);

    // Copy a host directory in, change it inside, copy it out.
    let src = TempDir::new().unwrap();
    std::fs::create_dir_all(src.path().join("pkg")).unwrap();
    std::fs::write(src.path().join("pkg/a.txt"), "alpha").unwrap();
    s.copy_in(&id, &src.path().join("pkg"), &format!("{WORKSPACE}/inbox"))
        .await
        .unwrap();
    let r = exec(
        &s,
        &id,
        "cat inbox/pkg/a.txt && echo beta > inbox/pkg/b.txt",
    )
    .await;
    assert_eq!(r.output.trim(), "alpha");
    let dst = TempDir::new().unwrap();
    s.copy_out(&id, &format!("{WORKSPACE}/inbox/pkg"), dst.path())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dst.path().join("pkg/b.txt")).unwrap(),
        "beta\n"
    );

    // A new mount recreates the container with it.
    let extra = TempDir::new().unwrap();
    std::fs::write(extra.path().join("tool.txt"), "plugin").unwrap();
    let mount = Mount {
        host: extra.path().to_owned(),
        guest: "/plugins/extra".into(),
        readonly: true,
    };
    let (id2, created) = s
        .ensure(None, std::slice::from_ref(&mount), false)
        .await
        .unwrap();
    assert!(created && id2 != id);
    let r = exec(&s, &id2, "cat /plugins/extra/tool.txt && cat hello.txt").await;
    assert!(
        r.output.contains("plugin") && r.output.contains("hi"),
        "{r:?}"
    );
    s.destroy_all().await;
}

#[tokio::test]
async fn the_local_backend_meets_the_contract() {
    contract(Arc::new(LocalBackend::new()), "unused").await;
}

/// The local backend, except that removing a container always fails (the
/// Apple runtime does this when its XPC calls time out under load).
struct StuckDelete(LocalBackend);

impl Backend for StuckDelete {
    fn name(&self) -> &'static str {
        "stuck-delete"
    }
    fn isolated(&self) -> bool {
        self.0.isolated()
    }
    fn create<'a>(
        &'a self,
        spec: &'a Spec,
    ) -> pdh_kernel::BoxFuture<'a, Result<String, pdh_sandbox::SandboxError>> {
        self.0.create(spec)
    }
    fn command(
        &self,
        id: &str,
        argv: &[String],
        cwd: &str,
        env: &BTreeMap<String, String>,
        stdin: bool,
    ) -> tokio::process::Command {
        self.0.command(id, argv, cwd, env, stdin)
    }
    fn destroy<'a>(
        &'a self,
        _id: &'a str,
    ) -> pdh_kernel::BoxFuture<'a, Result<(), pdh_sandbox::SandboxError>> {
        Box::pin(async { Err(pdh_sandbox::SandboxError::Backend("XPC timeout".into())) })
    }
}

#[tokio::test]
async fn a_replacement_is_made_even_when_the_old_one_will_not_go() {
    let ws = TempDir::new().unwrap();
    let plugin = TempDir::new().unwrap();
    let topics = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = topics.clone();
    let s = Sandboxes::new(
        Arc::new(StuckDelete(LocalBackend::new())),
        "s",
        ws.path(),
        "img",
    )
    .with_events(Arc::new(move |topic, _| {
        seen.lock().unwrap().push(topic.to_owned())
    }));
    let (first, _) = s.ensure(None, &[], false).await.unwrap();
    let mount = Mount {
        host: plugin.path().into(),
        guest: "/plugins/p".into(),
        readonly: true,
    };
    let (second, created) = s.ensure(None, &[mount], false).await.unwrap();
    assert!(created && second != first, "{first} -> {second}");
    assert_eq!(
        *topics.lock().unwrap(),
        [
            "sandbox.created",
            "sandbox.destroy.failed",
            "sandbox.created"
        ]
    );
}

#[test]
fn apple_run_args_lock_everything_down() {
    let spec = Spec {
        session: "0199-abcd".into(),
        image: "img".into(),
        mounts: vec![
            Mount {
                host: "/ws".into(),
                guest: WORKSPACE.into(),
                readonly: false,
            },
            Mount {
                host: "/p/x".into(),
                guest: "/plugins/x".into(),
                readonly: true,
            },
        ],
        network: false,
        limits: Limits {
            memory_mb: Some(512),
            cpus: Some(2),
            pids: Some(256),
        },
        env: BTreeMap::new(),
        owner: None,
    };
    let a = AppleContainers::run_args(&spec, "pdh-x").join(" ");
    for want in [
        "--read-only",
        "--tmpfs /tmp",
        "--mount type=bind,source=/ws,target=/workspace",
        "--mount type=bind,source=/p/x,target=/plugins/x,readonly",
        "--network pdh-none",
        "--memory 512M",
        "--cpus 2",
        "--ulimit nproc=256",
        "--label pdh.session=0199-abcd",
        "img sleep infinity",
    ] {
        assert!(a.contains(want), "missing {want:?} in {a}");
    }
    assert!(!a.contains("pdh.home"), "no owner, no home label: {a}");
    let owned = AppleContainers::run_args(
        &Spec {
            owner: Some("0123456789abcdef".into()),
            ..spec.clone()
        },
        "pdh-x",
    )
    .join(" ");
    assert!(
        owned.contains("--label pdh.session=0199-abcd --label pdh.home=0123456789abcdef"),
        "{owned}"
    );
    let open = AppleContainers::run_args(
        &Spec {
            network: true,
            ..spec
        },
        "pdh-x",
    )
    .join(" ");
    assert!(!open.contains("--network"), "{open}");
}

#[test]
fn a_home_tag_is_short_stable_and_per_home() {
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let tag = pdh_sandbox::home_tag(a.path());
    assert_eq!(tag.len(), 16);
    assert!(tag.chars().all(|c| c.is_ascii_hexdigit()), "{tag}");
    assert_eq!(tag, pdh_sandbox::home_tag(&a.path().join(".")));
    assert_ne!(tag, pdh_sandbox::home_tag(b.path()));
    // A home that does not exist yet still gets a tag.
    assert_eq!(pdh_sandbox::home_tag(&a.path().join("nope")).len(), 16);
}

/// A fake `container` CLI whose `list` prints `listing`; logs its calls.
fn listing_cli(dir: &std::path::Path, listing: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("container");
    std::fs::write(dir.join("listing.json"), listing).unwrap();
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"$@\" >> {log}\ncase \"$1\" in\n  list) cat {listing} ;;\nesac\nexit 0\n",
            log = dir.join("calls").display(),
            listing = dir.join("listing.json").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

#[tokio::test]
async fn labelled_containers_are_listed_with_their_home() {
    let listing = serde_json::json!([
        { "configuration": { "id": "pdh-a", "labels": { "pdh.session": "s1", "pdh.home": "h1" } } },
        { "configuration": { "id": "pdh-b", "labels": { "pdh.session": "s2" } } },
        { "configuration": { "id": "other", "labels": { "app": "x" } } },
        { "configuration": { "id": "plain" } },
    ]);
    let dir = TempDir::new().unwrap();
    let apple = AppleContainers::with_cli(listing_cli(dir.path(), &listing.to_string()));
    let all = apple.labelled().await.unwrap();
    assert_eq!(
        all,
        [
            pdh_sandbox::Labelled {
                id: "pdh-a".into(),
                session: "s1".into(),
                home: Some("h1".into()),
            },
            pdh_sandbox::Labelled {
                id: "pdh-b".into(),
                session: "s2".into(),
                home: None,
            },
        ]
    );
    // remove_labelled deletes the session's containers, or every labelled one.
    assert_eq!(apple.remove_labelled(Some("s2")).await.unwrap(), ["pdh-b"]);
    assert_eq!(
        apple.remove_labelled(None).await.unwrap(),
        ["pdh-a", "pdh-b"]
    );
    let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
    let deletes: Vec<_> = calls.lines().filter(|l| l.starts_with("delete")).collect();
    assert_eq!(
        deletes,
        [
            "delete --force pdh-b",
            "delete --force pdh-a",
            "delete --force pdh-b"
        ]
    );
    // An unparsable listing is no containers.
    let dir = TempDir::new().unwrap();
    let apple = AppleContainers::with_cli(listing_cli(dir.path(), "not json"));
    assert!(apple.labelled().await.unwrap().is_empty());
}

/// A fake `container` CLI that logs its calls and fails `run` the way the
/// runtime does under load, `fails` times.
fn fake_cli(dir: &std::path::Path, fails: u32, error: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("container");
    let log = dir.join("calls");
    let count = dir.join("runs");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"$1 $2 $3\" >> {log}\ncase \"$1\" in\n  network) exit 0 ;;\n  run) n=$(cat {count} 2>/dev/null || echo 0); echo $((n+1)) > {count}\n       if [ \"$n\" -lt {fails} ]; then echo '{error}' >&2; exit 1; fi ;;\nesac\nexit 0\n",
            log = log.display(),
            count = count.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn calls(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with("network"))
        .map(|l| l.split(' ').next().unwrap_or("").to_owned())
        .collect()
}

fn bare_spec() -> Spec {
    Spec {
        session: "0199-abcd".into(),
        image: "img".into(),
        mounts: vec![],
        network: false,
        limits: Limits::default(),
        env: BTreeMap::new(),
        owner: None,
    }
}

#[tokio::test]
async fn a_runtime_timeout_cleans_up_and_retries_once() {
    let timeout = r#"Error: internalError: "failed to bootstrap container" (cause: "XPC timeout for request")"#;
    let dir = TempDir::new().unwrap();
    let apple = AppleContainers::with_cli(fake_cli(dir.path(), 1, timeout));
    let id = apple.create(&bare_spec()).await.unwrap();
    assert!(id.starts_with("pdh-"), "{id}");
    // The half-made container is deleted before the second run.
    assert_eq!(calls(dir.path()), ["run", "delete", "run"]);

    // Two timeouts in a row give up, still cleaning up.
    let dir = TempDir::new().unwrap();
    let apple = AppleContainers::with_cli(fake_cli(dir.path(), 2, timeout));
    assert!(apple.create(&bare_spec()).await.is_err());
    assert_eq!(calls(dir.path()), ["run", "delete", "run", "delete"]);

    // Other errors (a bad image, say) are not retried.
    let dir = TempDir::new().unwrap();
    let apple = AppleContainers::with_cli(fake_cli(dir.path(), 1, "Error: image not found"));
    assert!(apple.create(&bare_spec()).await.is_err());
    assert_eq!(calls(dir.path()), ["run", "delete"]);
}

const IMAGE: &str = "docker.io/library/python:3.13-slim";

/// Removes the test's containers when it ends, also when it panics
/// midway (a failed assertion skips `destroy_all`).
struct ContainerGuard(&'static [&'static str]);

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        let sessions = self.0;
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                let apple = AppleContainers::new();
                for session in sessions {
                    let _ = apple.remove_labelled(Some(session)).await;
                }
            });
        })
        .join();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_containers_meet_the_contract_and_isolate() {
    if !AppleContainers::available().await {
        eprintln!("skipped: `container system start` has not been run");
        return;
    }
    // Containers left by an earlier failed run of this test.
    let apple = AppleContainers::new();
    for session in ["test-session", "isolation"] {
        apple.remove_labelled(Some(session)).await.unwrap();
    }
    let _guard = ContainerGuard(&["test-session", "isolation"]);
    let backend: Arc<dyn Backend> = Arc::new(AppleContainers::new());
    contract(Arc::clone(&backend), IMAGE).await;

    let ws = TempDir::new().unwrap();
    let s = Sandboxes::new(Arc::clone(&backend), "isolation", ws.path(), IMAGE);
    let (id, _) = s.ensure(None, &[], false).await.unwrap();
    // Everything but the workspace and /tmp is read-only.
    let r = exec(&s, &id, "touch /etc/pdh-test").await;
    assert_ne!(r.exit_code, Some(0), "root is read-only: {r:?}");
    assert_eq!(
        exec(&s, &id, "touch /tmp/ok && touch ok").await.exit_code,
        Some(0)
    );
    // No network.
    let probe =
        "python3 -c \"import socket; socket.create_connection(('1.1.1.1', 443), timeout=3)\"";
    assert_ne!(
        exec(&s, &id, probe).await.exit_code,
        Some(0),
        "network is off"
    );
    // With network.
    let (open, created) = s.ensure(None, &[], true).await.unwrap();
    assert!(created);
    assert_eq!(
        exec(&s, &open, probe).await.exit_code,
        Some(0),
        "network when granted"
    );
    s.destroy_all().await;
}
