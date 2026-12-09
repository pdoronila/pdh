//! Previews (ADR 0042, decision 10): the gallery plugin linted, drawn as
//! text against a golden file, driven by scripted steps, and captured by a
//! (fake) GUI through the daemon.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::PathBuf;

use common::{dist, repo_root};
use pdh_client::Client;
use pdh_client::pdh_protocol::{self as proto, Notice};
use pdh_creator::preview::{self, Request};
use pdh_daemon::server::{Daemon, DaemonConfig, ServeOptions};
use serde_json::{Value, json};
use tempfile::TempDir;

fn gallery() -> PathBuf {
    dist().join("ui-gallery")
}

async fn run(req: &Request) -> Value {
    let ws = TempDir::new().unwrap();
    preview::run(&gallery(), ws.path(), req, None)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_gallery_previews_to_its_golden_text_and_one_lint_problem() {
    let out = run(&Request {
        width: 80,
        state: json!({}),
        image: true,
        ..Default::default()
    })
    .await;
    assert_eq!(out["plugin"], "pdh.ui.gallery");
    let view = &out["views"][0];
    assert_eq!(view["view"], "gallery");
    let problems = view["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert!(
        problems[0]["message"]
            .as_str()
            .unwrap()
            .contains("sparkline")
    );
    let text = view["text"].as_str().unwrap();
    let golden = repo_root().join("fixtures/views/gallery.txt");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&golden, text).unwrap();
    }
    assert_eq!(
        text,
        std::fs::read_to_string(&golden).unwrap(),
        "the gallery's text render changed (UPDATE_GOLDEN=1 to accept)"
    );
    assert_eq!(out["image"], "no image: no GUI is attached");
}

#[tokio::test(flavor = "multi_thread")]
async fn steps_drive_the_gallery_and_report_each_one() {
    let out = run(&Request {
        width: 80,
        state: json!({}),
        steps: serde_json::from_value(json!([
            { "type": { "id": "name", "text": "Ada" } },
            { "toggle": "auto" },
            { "click": "form" },
            { "capture": "saved" },
            { "click": "delete" },
            { "click": "open-file" },
            { "click": "nope" },
        ]))
        .unwrap(),
        ..Default::default()
    })
    .await;
    let view = &out["views"][0];
    let steps = view["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 7);
    // The toggle submits its submit_on: change form at once, typed.
    assert_eq!(steps[1]["command"]["args"]["auto"], true);
    // The form's submit carries typed values; the plugin re-renders.
    assert_eq!(steps[2]["command"]["args"]["name"], "Ada");
    assert_eq!(steps[2]["command"]["args"]["count"], 3);
    let capture = &view["captures"][0];
    assert_eq!(capture["label"], "saved");
    assert!(
        capture["text"]
            .as_str()
            .unwrap()
            .contains("Last action echo")
    );
    assert!(
        capture["text"]
            .as_str()
            .unwrap()
            .contains("\"name\":\"Ada\"")
    );
    // confirm answered yes, noted; open recorded, not performed.
    assert_eq!(
        steps[4]["notes"][0],
        "confirmed \"Delete it?\" (answered yes)"
    );
    assert_eq!(steps[5]["open"], "would open file README.md:3");
    assert!(steps[5].get("command").is_none());
    // A missing id is reported, and fails the view.
    assert_eq!(steps[6]["ok"], false);
    assert_eq!(steps[6]["error"], "no node with id \"nope\"");
    assert_eq!(view["ok"], false);
    assert!(
        view["text"]
            .as_str()
            .unwrap()
            .contains("Last action echo {\"which\":\"delete\"}")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gui_serving_captures_answers_through_the_daemon() {
    let home = TempDir::new().unwrap();
    let socket = home.path().join("d.sock");
    let daemon = Daemon::serve(ServeOptions {
        config: DaemonConfig {
            home: home.path().to_owned(),
            token: "t".into(),
            redaction_key: Some([7; 32]),
            safe: false,
            credentials: None,
        },
        socket: Some(socket.clone()),
        websocket: false,
        write_runtime_info: false,
    })
    .await
    .unwrap();
    // Nobody serves captures yet.
    let (cli, _n) = Client::connect(&socket, "t", "cli").await.unwrap();
    let err = cli
        .call(proto::UiCaptureRequest { request: json!({}) })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no GUI is attached"), "{err}");
    // A fake GUI: answers every capture with a PNG-ish payload.
    let (gui, mut notices) = Client::connect(&socket, "t", "gui").await.unwrap();
    assert!(gui.call(proto::UiCaptureServe { on: true }).await.unwrap());
    let gui = std::sync::Arc::new(gui);
    let answering = {
        let gui = std::sync::Arc::clone(&gui);
        tokio::spawn(async move {
            while let Some(n) = notices.recv().await {
                if let Notice::UiCapture {
                    request_id,
                    request,
                } = n
                {
                    let steps = request["steps"].as_array().map_or(0, Vec::len);
                    gui.call(proto::UiCaptureDone {
                        request_id,
                        result: json!({ "png": "iVBORw0KGgo=", "width": request["width"],
                                        "height": request["height"], "steps": steps }),
                        error: None,
                    })
                    .await
                    .unwrap();
                }
            }
        })
    };
    let got = cli
        .call(proto::UiCaptureRequest {
            request: json!({ "width": 640, "height": 480 }),
        })
        .await
        .unwrap();
    assert_eq!(got["png"], "iVBORw0KGgo=");
    assert_eq!(got["width"], 640);
    // A preview gets an image per capture, with the steps so far.
    let ws = TempDir::new().unwrap();
    let capture = |r: Value| -> pdh_kernel::BoxFuture<'_, Result<Value, String>> {
        Box::pin(pdh_daemon::capture::hub().capture(r, std::time::Duration::from_secs(10)))
    };
    let out = preview::run(
        &gallery(),
        ws.path(),
        &Request {
            width: 80,
            image: true,
            state: json!({}),
            steps: vec![json!({ "click": "primary" }), json!({ "capture": "one" })],
            ..Default::default()
        },
        Some(&capture),
    )
    .await
    .unwrap();
    let view = &out["views"][0];
    assert_eq!(view["captures"][0]["image"]["steps"], 2);
    assert_eq!(view["image"]["png"], "iVBORw0KGgo=");
    assert!(out.get("image").is_none(), "{out:#}");
    // The GUI stops serving: captures fail fast again.
    assert!(gui.call(proto::UiCaptureServe { on: false }).await.unwrap());
    let err = cli
        .call(proto::UiCaptureRequest { request: json!({}) })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no GUI is attached"));
    answering.abort();
    daemon.shutdown().await;
}
