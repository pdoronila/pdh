//! Loader validation and capability grants.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use pdh_kernel::{BoxError, Context, KernelBuilder, Manifest, Plugin, ServiceName};
use pdh_wasm_host::{
    Capabilities, Grants, HostConfig, LoadError, NetRule, PluginManifest, WasmHost,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use wasmtime_wasi::FsPerms;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Release builds of the fixture plugins, built once per test binary.
fn artifact(name: &str) -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let target = BUILT.get_or_init(|| {
        let target = repo_root().join("target/plugin-tests-load");
        // The C toolchain rquickjs-sys builds with (plugins/.cargo/config.toml).
        let sdk = Command::new("sh")
            .arg(repo_root().join("scripts/wasi-sdk.sh"))
            .status()
            .unwrap();
        assert!(sdk.success(), "scripts/wasi-sdk.sh failed");
        let status = Command::new(env!("CARGO"))
            .current_dir(repo_root().join("plugins"))
            .args([
                "build",
                "--release",
                "-q",
                "-p",
                "echo-tool",
                "-p",
                "cap-probe",
                "--target-dir",
            ])
            .arg(&target)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("ECHO_PREFIX")
            .status()
            .unwrap();
        assert!(status.success());
        target
    });
    std::fs::read(target.join(format!("wasm32-wasip2/release/{name}.wasm"))).unwrap()
}

const MANIFEST: &str = r#"
[plugin]
id = "t.plugin"
version = "1.0.0"
kind = "wasm"
artifact = "plugin.wasm"
world = "tool-plugin"

[services]
provide = ["tool@1"]
"#;

fn write_plugin(manifest: &str, artifact: &[u8], schema: Option<Value>) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("pdh-plugin.toml"), manifest).unwrap();
    std::fs::write(dir.path().join("plugin.wasm"), artifact).unwrap();
    if let Some(schema) = schema {
        std::fs::write(dir.path().join("schema.json"), schema.to_string()).unwrap();
    }
    dir
}

fn host(workspace: &Path) -> WasmHost {
    WasmHost::new(HostConfig::new(workspace)).unwrap()
}

#[test]
fn manifest_parses_and_rejects_unknown_fields() {
    let path = Path::new("pdh-plugin.toml");
    let m = PluginManifest::parse(MANIFEST, path).unwrap();
    assert_eq!(m.plugin.id, "t.plugin");
    assert_eq!(m.services.provide[0].as_str(), "tool@1");
    assert_eq!(m.capabilities, Capabilities::default());

    for bad in [
        MANIFEST.replace("world = \"tool-plugin\"", "world = \"nope\""),
        MANIFEST.replace("tool@1", "tool"),
        format!("{MANIFEST}\n[extra]\nx = 1\n"),
    ] {
        assert!(
            matches!(
                PluginManifest::parse(&bad, path),
                Err(LoadError::Manifest { .. })
            ),
            "{bad}"
        );
    }
}

#[test]
fn non_wasm_plugins_are_rejected_and_ui_plugins_are_a_known_world() {
    let ws = TempDir::new().unwrap();
    let host = host(ws.path());
    let process = write_plugin(
        &MANIFEST.replace("kind = \"wasm\"", "kind = \"process\""),
        b"",
        None,
    );
    assert!(
        matches!(host.load(process.path(), json!({})), Err(LoadError::NotWasm(k)) if k == "process")
    );
    // Since Phase 6 the ui-plugin world loads; an empty artifact then fails
    // to compile rather than being refused by world.
    let ui = write_plugin(&MANIFEST.replace("tool-plugin", "ui-plugin"), b"", None);
    assert!(
        matches!(host.load(ui.path(), json!({})), Err(LoadError::Compile(_))),
        "ui-plugin is a supported world"
    );
}

#[test]
fn config_is_validated_against_its_schema() {
    let ws = TempDir::new().unwrap();
    let schema = json!({
        "type": "object",
        "properties": { "greeting": { "type": "string" } },
        "additionalProperties": false
    });
    let manifest = format!("{MANIFEST}\n[config]\nschema = \"schema.json\"\n");
    let dir = write_plugin(
        &manifest,
        b"irrelevant: schema is checked first",
        Some(schema),
    );
    let err = host(ws.path())
        .load(dir.path(), json!({ "greeting": 3, "other": true }))
        .unwrap_err();
    match err {
        LoadError::Config(errors) => {
            assert_eq!(errors.len(), 2, "{errors:?}");
            assert!(
                errors.iter().any(|e| e.starts_with("/greeting:")),
                "{errors:?}"
            );
        }
        other => panic!("expected a config error, got {other}"),
    }
}

#[test]
fn capabilities_resolve_and_default_to_deny() {
    let ws = Path::new("/tmp/ws");
    let none = Grants::resolve(&Capabilities::default(), ws, &[], &Default::default()).unwrap();
    assert_eq!(none.workspace, None);
    assert!(none.net.is_empty());

    let caps = Capabilities {
        fs: vec!["workspace:ro".into()],
        net: vec!["127.0.0.1:8080".into(), "*:443".into()],
        env: vec!["*_API_KEY".into()],
        exec: true,
        log: false,
        ..Default::default()
    };
    let grants = Grants::resolve(
        &caps,
        ws,
        &["PDH_TEST_UNSET_API_KEY".into()],
        &Default::default(),
    )
    .unwrap();
    assert_eq!(grants.workspace, Some((ws.to_owned(), FsPerms::ReadOnly)));
    assert_eq!(
        grants.net,
        [
            NetRule {
                host: Some("127.0.0.1".into()),
                ip: Some("127.0.0.1".parse().unwrap()),
                port: Some(8080)
            },
            NetRule {
                host: None,
                ip: None,
                port: Some(443)
            },
        ]
    );
    assert!(grants.exec);
    assert!(
        grants.env.is_empty(),
        "unset vars are skipped, not invented"
    );
    assert!(matches!(
        Grants::resolve(&caps, ws, &["HOME".into()], &Default::default()),
        Err(LoadError::Capability(c)) if c.contains("HOME")
    ));

    for bad in ["/etc:rw", "workspace:rwx"] {
        let caps = Capabilities {
            fs: vec![bad.into()],
            ..Default::default()
        };
        assert!(matches!(
            Grants::resolve(&caps, ws, &[], &Default::default()),
            Err(LoadError::Capability(_))
        ));
    }
    let caps = Capabilities {
        net: vec!["no-port".into()],
        ..Default::default()
    };
    assert!(matches!(
        Grants::resolve(&caps, ws, &[], &Default::default()),
        Err(LoadError::Capability(_))
    ));
}

#[test]
fn limits_are_clamped_to_host_maximums() {
    let ws = TempDir::new().unwrap();
    let manifest = format!("{MANIFEST}\n[limits]\nfuel = 999999999999999\nmemory_mb = 4096\n");
    let dir = write_plugin(&manifest, &artifact("echo_tool"), None);
    let mut config = HostConfig::new(ws.path());
    config.max_fuel = 1_000;
    config.max_memory_mb = 16;
    let loaded = WasmHost::new(config)
        .unwrap()
        .load(dir.path(), json!({}))
        .unwrap();
    assert_eq!(loaded.limits(), (1_000, 16 << 20));
    assert_eq!(
        loaded.artifact_hash(),
        *blake3::hash(&artifact("echo_tool")).as_bytes()
    );
}

/// Mounts cap-probe with the given `fs` grant and runs `op` in it.
async fn probe_fs(fs: &str, op: &str) -> Value {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("hello.txt"), "hi").unwrap();
    probe_fs_in(ws.path(), fs, op).await
}

/// [`probe_fs`] in a given workspace.
async fn probe_fs_in(ws: &Path, fs: &str, op: &str) -> Value {
    let manifest = format!("{MANIFEST}\n[capabilities]\nfs = [{fs}]\n");
    let dir = write_plugin(&manifest, &artifact("cap_probe"), None);
    let session = TempDir::new().unwrap();
    let kernel = KernelBuilder::new(session.path().join("log.jsonl"))
        .start()
        .unwrap();
    let loaded = host(ws).load(dir.path(), json!({})).unwrap();
    kernel.mount(loaded.into_plugin()).await.unwrap();

    struct Caller(Manifest, Arc<Mutex<Option<Context>>>);
    impl Plugin for Caller {
        fn manifest(&self) -> &Manifest {
            &self.0
        }
        fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
            *self.1.lock().unwrap() = Some(ctx.clone());
            Ok(())
        }
    }
    let slot = Arc::new(Mutex::new(None));
    let tool = ServiceName::new("tool@1").unwrap();
    let caller = Caller(
        Manifest::new("caller", "1").requires(tool.clone()),
        Arc::clone(&slot),
    );
    kernel.mount(Arc::new(caller)).await.unwrap();
    let ctx = slot.lock().unwrap().clone().unwrap();
    let service = ctx.inject(&tool).unwrap().unwrap();
    let out = service
        .call(
            "invoke",
            json!({ "call_id": "p", "name": "probe", "input": { "op": op } }),
        )
        .await
        .unwrap();
    kernel.shutdown().await.unwrap();
    out["result"].clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn filesystem_is_denied_without_a_grant() {
    assert_eq!(probe_fs("", "list").await["status"], "error");
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_workspace_can_be_listed_but_not_written() {
    let list = probe_fs("\"workspace:ro\"", "list").await;
    assert_eq!(list, json!({ "status": "ok", "output": ["hello.txt"] }));
    assert_eq!(
        probe_fs("\"workspace:ro\"", "write").await["status"],
        "error"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn read_write_workspace_can_be_written() {
    let out = probe_fs("\"workspace:rw\"", "write").await;
    assert_eq!(out, json!({ "status": "ok", "output": "written" }));
}

#[test]
fn profile_dirs_need_the_manifest_to_allow_them() {
    let ws = Path::new("/tmp");
    let dirs = [PathBuf::from("/a"), PathBuf::from("/b")];
    assert!(matches!(
        Grants::resolve_with_dirs(&Capabilities::default(), ws, &[], &Default::default(), &dirs),
        Err(LoadError::Capability(c)) if c.contains("dirs:ro")
    ));
    let caps = Capabilities {
        fs: vec!["dirs:ro".into()],
        ..Default::default()
    };
    let grants = Grants::resolve_with_dirs(&caps, ws, &[], &Default::default(), &dirs).unwrap();
    assert_eq!(grants.dirs, dirs);
    assert_eq!(grants.workspace, None, "dirs:ro grants no workspace");
    // Allowed but not granted: nothing to mount.
    let none = Grants::resolve(&caps, ws, &[], &Default::default()).unwrap();
    assert!(none.dirs.is_empty());
}

#[test]
fn a_data_folder_needs_the_manifest_to_allow_it() {
    let ws = Path::new("/tmp");
    let data = PathBuf::from("/h/data/x");
    let none = Grants::resolve(&Capabilities::default(), ws, &[], &Default::default()).unwrap();
    assert!(matches!(
        none.clone().with_data(&Capabilities::default(), Some(&data)),
        Err(LoadError::Capability(c)) if c.contains("data:rw")
    ));
    let caps = Capabilities {
        fs: vec!["data:rw".into()],
        log: true,
        ..Default::default()
    };
    let grants = Grants::resolve(&caps, ws, &[], &Default::default())
        .unwrap()
        .with_data(&caps, Some(&data))
        .unwrap();
    assert_eq!(grants.data, Some(data));
    assert!(grants.log);
    assert_eq!(grants.workspace, None, "data:rw grants no workspace");
    assert!(!none.log, "no log without the capability");
}

#[test]
fn the_same_artifact_is_compiled_once_across_hosts() {
    let bytes = artifact("echo_tool");
    let hash = *blake3::hash(&bytes).as_bytes();
    let a = write_plugin(MANIFEST, &bytes, None);
    let b = write_plugin(MANIFEST, &bytes, None);
    let (ws1, ws2) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let first = host(ws1.path()).load(a.path(), json!({})).unwrap();
    let second = host(ws2.path()).load(b.path(), json!({})).unwrap();
    assert_eq!(first.artifact_hash(), second.artifact_hash());
    assert_eq!(pdh_wasm_host::compile_count(&hash), 1, "compiled once");
    assert!(pdh_wasm_host::cached_components() >= 1);

    // A changed artifact (a hot reload) has a new hash and is compiled.
    let mut changed = bytes.clone();
    // A custom section appended to a component keeps it valid.
    changed.extend_from_slice(&[0x00, 0x04, 0x01, b'x', b'y', b'z']);
    let new_hash = *blake3::hash(&changed).as_bytes();
    let c = write_plugin(MANIFEST, &changed, None);
    let third = host(ws1.path()).load(c.path(), json!({})).unwrap();
    assert_eq!(third.artifact_hash(), new_hash);
    assert_eq!(pdh_wasm_host::compile_count(&new_hash), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn hosts_sharing_a_compiled_plugin_each_see_their_own_workspace() {
    let (ws1, ws2) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    std::fs::write(ws1.path().join("one.txt"), "1").unwrap();
    std::fs::write(ws2.path().join("two.txt"), "2").unwrap();
    let first = probe_fs_in(ws1.path(), "\"workspace:ro\"", "list").await;
    let second = probe_fs_in(ws2.path(), "\"workspace:ro\"", "list").await;
    assert_eq!(first, json!({ "status": "ok", "output": ["one.txt"] }));
    assert_eq!(second, json!({ "status": "ok", "output": ["two.txt"] }));
    let hash = *blake3::hash(&artifact("cap_probe")).as_bytes();
    assert_eq!(
        pdh_wasm_host::compile_count(&hash),
        1,
        "shared, not recompiled"
    );
}
