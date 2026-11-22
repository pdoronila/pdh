#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pdh_kernel::{
    BoxError, Context, Event, Kernel, KernelBuilder, Manifest, Plugin, PluginId, Subscription,
};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;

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
    _dir: TempDir,
    kernel: Kernel,
    ctx: Context,
    events: Subscription,
}

async fn rig(extra: Value) -> Rig {
    let dir = TempDir::new().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let kernel = KernelBuilder::new(dir.path().join("log.jsonl"))
        .collection(svc("tool@1"))
        .start()
        .unwrap();
    let events = kernel.subscribe("terminal.*", 65_536).unwrap();
    let mut config = json!({ "shell": "/bin/sh", "login": false });
    if let (Some(c), Some(e)) = (config.as_object_mut(), extra.as_object()) {
        c.extend(e.clone());
    }
    kernel
        .mount(Arc::new(TerminalPlugin::new(
            workspace,
            Config::from_json(&config),
        )))
        .await
        .unwrap();
    let slot = Arc::default();
    let probe = Probe(
        Manifest::new("probe", "1")
            .optionally(svc("terminal@1"))
            .optionally(svc("tool@1")),
        Arc::clone(&slot),
    );
    kernel.mount(Arc::new(probe)).await.unwrap();
    kernel.settle().await.unwrap();
    let ctx = slot.lock().unwrap().clone().unwrap();
    Rig {
        _dir: dir,
        kernel,
        ctx,
        events,
    }
}

impl Rig {
    async fn term(&self, method: &str, args: Value) -> Value {
        let service = self.ctx.inject(&svc("terminal@1")).unwrap().unwrap();
        service.call(method, args).await.unwrap()
    }

    /// A tool call's `output` (panics on an error result).
    async fn tool(&self, name: &str, input: Value) -> Value {
        let tools = self.ctx.inject_all(&svc("tool@1")).unwrap();
        let out = tools[0]
            .call(
                "invoke",
                json!({ "call_id": "c", "name": name, "input": input }),
            )
            .await
            .unwrap();
        assert_eq!(out["result"]["status"], "ok", "{name}: {out}");
        out["result"]["output"].clone()
    }

    async fn event(&mut self, what: impl Fn(&Event) -> bool) -> Arc<Event> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, self.events.recv())
                .await
                .expect("event in time")
                .expect("bus open");
            if what(&event) {
                return event;
            }
        }
    }

    async fn open(&self) -> String {
        let out = self.tool("terminal.open", json!({})).await;
        out["tab"].as_str().unwrap().to_owned()
    }
}

#[test]
fn every_service_name_parses() {
    for name in ["terminal@1", "tool@1"] {
        assert_eq!(svc(name).to_string(), name);
    }
    let names: Vec<String> = tools_specs_names();
    assert_eq!(
        names,
        [
            "terminal.open",
            "terminal.list",
            "terminal.read",
            "terminal.send",
            "terminal.run",
            "terminal.close"
        ]
    );
}

fn tools_specs_names() -> Vec<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let dir = TempDir::new().unwrap();
        let kernel = KernelBuilder::new(dir.path().join("log.jsonl"))
            .collection(svc("tool@1"))
            .start()
            .unwrap();
        let slot = Arc::default();
        kernel
            .mount(Arc::new(TerminalPlugin::new(
                dir.path().to_owned(),
                Config::default(),
            )))
            .await
            .unwrap();
        kernel
            .mount(Arc::new(Probe(
                Manifest::new("probe", "1").optionally(svc("tool@1")),
                Arc::clone(&slot),
            )))
            .await
            .unwrap();
        let ctx = slot.lock().unwrap().clone().unwrap();
        let tools = ctx.inject_all(&svc("tool@1")).unwrap();
        let specs = tools[0].call("specs", json!({})).await.unwrap();
        specs
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_owned())
            .collect()
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn run_returns_the_commands_output() {
    let mut rig = rig(json!({})).await;
    let tab = rig.open().await;
    let opened = rig.event(|e| e.topic == "terminal.opened").await;
    assert_eq!(opened.payload["tab"], tab.as_str());
    assert_eq!(opened.payload["cols"], 120);
    let out = rig
        .tool(
            "terminal.run",
            json!({ "cmd": "echo hi-$((40+2))", "tab": tab, "idle_ms": 300 }),
        )
        .await;
    let text = out["output"].as_str().unwrap();
    assert!(text.contains("hi-42"), "{out}");
    assert!(!text.contains('\x1b'), "{out}");
    assert_eq!(out["timed_out"], false);
    assert_eq!(out["tab"], tab.as_str());

    // `read` sees the same screen.
    let read = rig.tool("terminal.read", json!({ "tab": tab })).await;
    assert!(read["text"].as_str().unwrap().contains("hi-42"), "{read}");
    assert!(read["cursor"]["row"].as_u64().unwrap() >= 1, "{read}");

    let list = rig.tool("terminal.list", json!({})).await;
    assert_eq!(list[0]["tab"], tab.as_str());
    assert_eq!(list[0]["alive"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_without_a_tab_opens_one() {
    let rig = rig(json!({})).await;
    let out = rig
        .tool(
            "terminal.run",
            json!({ "cmd": "echo first", "idle_ms": 300 }),
        )
        .await;
    assert_eq!(out["tab"], "t1");
    // The service form returns once typed.
    let typed = rig.term("run", json!({ "cmd": "echo second" })).await;
    assert_eq!(typed, json!({ "tab": "t1" }));
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_interrupts_a_long_command() {
    let rig = rig(json!({})).await;
    let tab = rig.open().await;
    let start = Instant::now();
    let out = rig
        .tool(
            "terminal.run",
            json!({ "cmd": "sleep 30", "tab": tab, "idle_ms": 300, "timeout_s": 20 }),
        )
        .await;
    assert_eq!(out["timed_out"], false, "{out}");
    assert!(start.elapsed() < Duration::from_secs(10));
    rig.tool("terminal.send", json!({ "tab": tab, "keys": ["ctrl-c"] }))
        .await;
    let out = rig
        .tool(
            "terminal.run",
            json!({ "cmd": "echo after-$((1+1))", "tab": tab, "idle_ms": 300 }),
        )
        .await;
    assert!(out["output"].as_str().unwrap().contains("after-2"), "{out}");
    assert!(start.elapsed() < Duration::from_secs(25));
}

#[tokio::test(flavor = "multi_thread")]
async fn close_emits_closed() {
    let mut rig = rig(json!({})).await;
    let tab = rig.open().await;
    let closed = rig.tool("terminal.close", json!({ "tab": tab })).await;
    assert_eq!(closed["closed"], true);
    let event = rig.event(|e| e.topic == "terminal.closed").await;
    assert_eq!(event.payload["tab"], tab.as_str());
    assert!(rig.tool("terminal.list", json!({})).await == json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_exits_is_closed_with_its_code() {
    let mut rig = rig(json!({})).await;
    let tab = rig.open().await;
    rig.term("run", json!({ "tab": tab, "cmd": "exit 3" }))
        .await;
    let event = rig.event(|e| e.topic == "terminal.closed").await;
    assert_eq!(event.payload["tab"], tab.as_str());
    assert_eq!(event.payload["exit_code"], 3);
    let list = rig.term("list", json!({})).await;
    assert_eq!(list[0]["alive"], false);
}

fn running(pid: u64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn unloading_kills_the_shells() {
    let rig = rig(json!({})).await;
    let tab = rig.open().await;
    // A child of the shell too: it must not outlive the plugin either.
    let out = rig
        .term(
            "run",
            json!({ "tab": tab, "cmd": "sleep 60 & echo bg=$! =bg", "idle_ms": 300 }),
        )
        .await;
    let text = out["output"].as_str().unwrap();
    let bg: u64 = text
        .rsplit("bg=")
        .next()
        .and_then(|s| s.split(" =bg").next())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pid in {text:?}"));
    let list = rig.term("list", json!({})).await;
    let pid = list[0]["pid"].as_u64().unwrap();
    assert!(running(pid) && running(bg));
    rig.kernel
        .unmount(&PluginId::new("pdh.terminal"))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while (running(pid) || running(bg)) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!running(pid), "shell {pid} survived the unload");
    assert!(!running(bg), "background job {bg} survived the unload");
}

#[tokio::test(flavor = "multi_thread")]
async fn user_input_is_logged_as_a_byte_count_only() {
    let mut rig = rig(json!({})).await;
    let tab = rig.open().await;
    rig.term("input", json!({ "tab": tab, "data": "hunter2\r" }))
        .await;
    let event = rig.event(|e| e.topic == "terminal.input").await;
    assert_eq!(event.payload["source"], "user");
    assert_eq!(event.payload["bytes"], 8);
    assert!(event.payload.get("text").is_none(), "{}", event.payload);

    rig.tool(
        "terminal.send",
        json!({ "tab": tab, "text": "ls", "keys": ["enter"] }),
    )
    .await;
    let event = rig.event(|e| e.topic == "terminal.input").await;
    assert_eq!(event.payload["source"], "agent");
    assert_eq!(event.payload["text"], "ls\r");

    rig.term("run", json!({ "tab": tab, "cmd": "true" })).await;
    let event = rig.event(|e| e.topic == "terminal.input").await;
    assert_eq!(event.payload["source"], "run");
    assert_eq!(event.payload["text"], "true\r");
}

#[tokio::test(flavor = "multi_thread")]
async fn output_events_never_split_a_character() {
    // An odd cap so a 2-byte é would straddle most cuts.
    let mut rig = rig(json!({ "max_event_bytes": 101, "output_batch_ms": 5 })).await;
    let tab = rig.open().await;
    rig.term(
        "run",
        json!({ "tab": tab, "cmd": "i=0; while [ $i -lt 3000 ]; do printf 'é'; i=$((i+1)); done; echo; echo done-$((2+2))" }),
    )
    .await;
    let mut all = String::new();
    while !all.contains("done-4") {
        let event = rig.event(|e| e.topic == "terminal.output").await;
        let data = event.payload["data"].as_str().unwrap();
        assert!(data.len() <= 101, "{} bytes", data.len());
        assert!(!data.contains('\u{FFFD}'), "split character in {data:?}");
        all.push_str(data);
    }
    assert!(all.matches('é').count() >= 3000);
    // The screen saw it all too.
    let read = rig.term("read", json!({ "tab": tab, "lines": 100 })).await;
    assert!(read["text"].as_str().unwrap().contains("ééé"), "{read}");
}

#[tokio::test(flavor = "multi_thread")]
async fn resize_and_errors() {
    let mut rig = rig(json!({ "max_tabs": 1 })).await;
    let tab = rig.open().await;
    let out = rig
        .term("resize", json!({ "tab": tab, "rows": 10, "cols": 50 }))
        .await;
    assert_eq!(out["cols"], 50);
    let event = rig.event(|e| e.topic == "terminal.resized").await;
    assert_eq!(event.payload["rows"], 10);
    let screen = rig.term("read", json!({ "tab": tab })).await;
    assert_eq!(screen["tab"], tab.as_str());

    let service = rig.ctx.inject(&svc("terminal@1")).unwrap().unwrap();
    let too_many = service.call("open", json!({})).await.unwrap_err();
    assert!(too_many.to_string().contains("max 1"), "{too_many}");
    let missing = service
        .call("input", json!({ "tab": "t9", "data": "x" }))
        .await
        .unwrap_err();
    assert!(missing.to_string().contains("t9"), "{missing}");

    let tools = rig.ctx.inject_all(&svc("tool@1")).unwrap();
    let bad_key = tools[0]
        .call(
            "invoke",
            json!({ "name": "terminal.send", "input": { "tab": tab, "keys": ["f13"] } }),
        )
        .await
        .unwrap();
    assert_eq!(bad_key["result"]["status"], "error");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_echo_is_sent_at_once_not_after_the_batch_window() {
    // A window far longer than the wait below: only the burst budget can
    // get the echo out in time.
    let mut rig = rig(json!({ "output_batch_ms": 5_000 })).await;
    let tab = rig.open().await;
    for key in ["q", "z"] {
        rig.term("input", json!({ "tab": tab, "data": key })).await;
        let seen = tokio::time::timeout(
            Duration::from_millis(1_500),
            rig.event(|e| {
                e.topic == "terminal.output"
                    && e.payload["data"].as_str().is_some_and(|d| d.contains(key))
            }),
        )
        .await;
        assert!(
            seen.is_ok(),
            "the echo of {key} waited for the batch window"
        );
    }
}
