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

const IMAGE: &str = "docker.io/library/python:3.13-slim";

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
