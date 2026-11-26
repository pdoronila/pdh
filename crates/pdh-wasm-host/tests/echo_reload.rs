//! Acceptance: load echo-tool, call it, rebuild it with a changed response,
//! see the new behaviour without restarting, and keep serving the old
//! version when a rebuild is broken.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pdh_kernel::{BoxError, Context, KernelBuilder, Manifest, Plugin, ServiceName, Subscription};
use pdh_wasm_host::{HostConfig, WasmHost};
use serde_json::{Value, json};
use tempfile::TempDir;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Builds echo-tool with `ECHO_PREFIX=prefix` and returns the component bytes.
fn build_echo(prefix: &str) -> Vec<u8> {
    let root = repo_root();
    let target = root.join("target/plugin-tests");
    // The C toolchain rquickjs-sys builds with (plugins/.cargo/config.toml).
    let sdk = Command::new("sh")
        .arg(root.join("scripts/wasi-sdk.sh"))
        .status()
        .unwrap();
    assert!(sdk.success(), "scripts/wasi-sdk.sh failed");
    let status = Command::new(env!("CARGO"))
        .current_dir(root.join("plugins"))
        .args([
            "build",
            "--release",
            "-q",
            "-p",
            "echo-tool",
            "--target-dir",
        ])
        .arg(&target)
        .env("ECHO_PREFIX", prefix)
        .env_remove("CARGO_TARGET_DIR")
        .status()
        .unwrap();
    assert!(status.success(), "building echo-tool failed");
    std::fs::read(target.join("wasm32-wasip2/release/echo_tool.wasm")).unwrap()
}

/// Replaces a file the way a build tool should: write elsewhere, then rename.
fn replace_file(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn plugin_dir(artifact: &[u8]) -> TempDir {
    let dir = TempDir::new().unwrap();
    let src = repo_root().join("plugins/echo-tool");
    for file in ["pdh-plugin.toml", "config.schema.json"] {
        std::fs::copy(src.join(file), dir.path().join(file)).unwrap();
    }
    std::fs::write(dir.path().join("echo_tool.wasm"), artifact).unwrap();
    dir
}

/// A native plugin that needs `tool@1` and exposes its current Context.
fn probe(slot: Arc<Mutex<Option<Context>>>) -> Arc<dyn Plugin> {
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
    let manifest = Manifest::new("probe", "1").requires(ServiceName::new("tool@1").unwrap());
    Arc::new(Probe(manifest, slot))
}

async fn invoke(slot: &Arc<Mutex<Option<Context>>>, text: &str) -> Result<Value, String> {
    let ctx = slot.lock().unwrap().clone().expect("probe mounted");
    let tool = ctx
        .inject(&ServiceName::new("tool@1").unwrap())
        .unwrap()
        .ok_or("no tool@1 provider")?;
    let args = json!({ "call_id": "c1", "name": "echo", "input": { "text": text } });
    tool.call("invoke", args).await.map_err(|e| e.to_string())
}

async fn wait_for(sub: &mut Subscription, topic: &str) -> Value {
    let found = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let event = sub.recv().await.expect("bus closed");
            if event.topic == topic {
                return event.payload.clone();
            }
        }
    });
    found
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {topic}"))
}

async fn wait_until_mounted(sub: &mut Subscription, plugin: &str) {
    loop {
        let payload = wait_for(sub, "plugin.mounted").await;
        if payload["plugin"] == plugin {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn echo_tool_hot_reloads_and_survives_a_broken_rebuild() {
    let v1 = build_echo("v1: ");
    let dir = plugin_dir(&v1);
    let artifact = dir.path().join("echo_tool.wasm");
    let session = TempDir::new().unwrap();
    let log_path = session.path().join("session.jsonl");
    let kernel = KernelBuilder::new(&log_path).start().unwrap();
    let mut events = kernel.subscribe("plugin.*", 1024).unwrap();
    let host = WasmHost::new(HostConfig::new(session.path())).unwrap();

    let reloader = host
        .mount_watched(&kernel, dir.path(), json!({}))
        .await
        .unwrap();
    assert_eq!(reloader.plugin_id().as_str(), "pdh.tool.echo");
    let slot = Arc::default();
    kernel.mount(probe(Arc::clone(&slot))).await.unwrap();

    let out = invoke(&slot, "hi there").await.unwrap();
    assert_eq!(
        out["result"],
        json!({ "status": "ok", "output": { "text": "v1: hi there" } })
    );
    assert_eq!(out["chunks"], json!(["v1: ", "hi", " there"]));

    // Rebuild with a different response; the host picks it up on its own.
    let v2 = build_echo("v2: ");
    replace_file(&artifact, &v2);
    let reloaded = wait_for(&mut events, "plugin.reloaded").await;
    assert_eq!(reloaded["old_hash"], blake3::hash(&v1).to_hex().as_str());
    assert_eq!(reloaded["new_hash"], blake3::hash(&v2).to_hex().as_str());
    wait_until_mounted(&mut events, "probe").await;
    let out = invoke(&slot, "hi there").await.unwrap();
    assert_eq!(out["result"]["output"]["text"], "v2: hi there");

    // Broken rebuilds: not a component, then a component of the wrong world.
    let empty_component = wat::parse_str("(component)").unwrap();
    for broken in [b"not a component".to_vec(), empty_component] {
        replace_file(&artifact, &broken);
        let failed = wait_for(&mut events, "plugin.reload.failed").await;
        assert_eq!(failed["old_hash"], blake3::hash(&v2).to_hex().as_str());
        assert_eq!(failed["new_hash"], blake3::hash(&broken).to_hex().as_str());
        let out = invoke(&slot, "still there").await.unwrap();
        assert_eq!(out["result"]["output"]["text"], "v2: still there");
    }

    kernel.shutdown().await.unwrap();
    drop(reloader);

    // The log tells the whole story, hash-chained.
    pdh_log::verify(&log_path).unwrap();
    let story: Vec<String> = pdh_log::Reader::open(&log_path)
        .unwrap()
        .map(Result::unwrap)
        .filter_map(|e| {
            let p = &e.payload;
            let plugin = p["plugin"].as_str().unwrap_or_default().to_owned();
            match e.topic.as_str() {
                "plugin.changed" | "plugin.reloaded" | "plugin.reload.failed" => {
                    Some(format!("{} {plugin}", e.topic))
                }
                "plugin.mounted" => Some(format!(
                    "mounted {plugin} {}",
                    &p["artifact_hash"].as_str().unwrap_or("-")
                        [..8.min(p["artifact_hash"].as_str().unwrap_or("-").len())]
                )),
                "plugin.unmounted" => Some(format!(
                    "unmounted {plugin} {}",
                    p["reason"].as_str().unwrap()
                )),
                "service.provider.changed" => Some("provider.changed tool@1".to_owned()),
                _ => None,
            }
        })
        .collect();
    let h = |b: &[u8]| blake3::hash(b).to_hex()[..8].to_owned();
    let echo = "pdh.tool.echo";
    let expected_reload = [
        format!("plugin.changed {echo}"),
        "unmounted probe dependency".to_owned(),
        format!("unmounted {echo} replace"),
        "provider.changed tool@1".to_owned(),
        format!("mounted {echo} {}", h(&v2)),
        format!("plugin.reloaded {echo}"),
        "mounted probe -".to_owned(),
    ];
    let start = story
        .iter()
        .position(|s| s.starts_with("plugin.changed"))
        .expect("a reload");
    assert_eq!(
        &story[..start],
        [
            "provider.changed tool@1".to_owned(),
            format!("mounted {echo} {}", h(&v1)),
            "mounted probe -".to_owned(),
        ]
    );
    assert_eq!(story[start..start + expected_reload.len()], expected_reload);
    let failures = story
        .iter()
        .filter(|s| s.starts_with("plugin.reload.failed"))
        .count();
    assert_eq!(failures, 2);
}
