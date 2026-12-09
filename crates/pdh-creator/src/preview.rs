//! `plugin_preview` and `pdh ui preview` (ADR 0042, decision 10): mount a
//! UI plugin as `plugin_trial` does, feed it events, drive it with steps,
//! and return what it draws: the tree with lint problems (layer 1), a text
//! render (layer 2) and, when a GUI can capture it, a PNG (layer 3).

use std::path::Path;

use pdh_client::pdh_protocol::view::Node;
use pdh_client::preview::{self, Driver, Run, Step};
use serde_json::{Value, json};

use crate::CreatorError;
use crate::trial::{self, Mount};

/// What to preview.
#[derive(Debug, Clone, Default)]
pub struct Request {
    /// The view to drive and capture; empty: every view (steps go to the
    /// first).
    pub view: String,
    /// Events fed in before the first render (`{topic, payload}`).
    pub events: Vec<Value>,
    /// The view state passed to `render`.
    pub state: Value,
    /// Scripted steps (`{click: id}`, …).
    pub steps: Vec<Value>,
    /// Columns for the text render (default 80).
    pub width: u16,
    /// Ask the GUI for a PNG.
    pub image: bool,
}

impl Request {
    /// Reads `{view?, events?, state?, steps?, width?, image?}`.
    pub fn parse(v: &Value) -> Request {
        Request {
            view: v["view"].as_str().unwrap_or_default().to_owned(),
            events: v["events"].as_array().cloned().unwrap_or_default(),
            state: v.get("state").cloned().unwrap_or_else(|| json!({})),
            steps: v["steps"].as_array().cloned().unwrap_or_default(),
            width: v["width"].as_u64().map_or(80, |w| w.clamp(20, 400) as u16),
            image: v["image"].as_bool().unwrap_or(true),
        }
    }
}

/// Something that can capture a view as a PNG (the attached GUI).
pub type Capture<'a> =
    &'a (dyn Fn(Value) -> pdh_kernel::BoxFuture<'a, Result<Value, String>> + Send + Sync);

/// The preview of the plugin in `package` (a directory with its manifest
/// and artifact).
pub async fn run(
    package: &Path,
    workspace: &Path,
    req: &Request,
    capture: Option<Capture<'_>>,
) -> Result<Value, CreatorError> {
    let plugin = plugin_id(package)?;
    let m = trial::mount(package, workspace).await?;
    let mut out = json!({
        "plugin": plugin,
        "world": m.world,
        "checks": m.checks,
    });
    if m.ctx.is_none() {
        out["ok"] = json!(false);
        let _ = m.shutdown().await;
        return Ok(out);
    }
    if m.world != "ui-plugin" {
        out["ok"] = json!(false);
        out["error"] = json!(format!("{} is not a ui-plugin", m.world));
        let _ = m.shutdown().await;
        return Ok(out);
    }
    let mut event_errors = Vec::new();
    for e in &req.events {
        let topic = e["topic"].as_str().unwrap_or_default();
        if let Err(err) = m
            .emit(topic, e.get("payload").cloned().unwrap_or(Value::Null))
            .await
        {
            event_errors.push(json!({ "topic": topic, "error": err }));
        }
    }
    let views: Vec<String> = match m.call("ui@1", "views", json!({})).await {
        Ok(v) => serde_json::from_value(v).unwrap_or_default(),
        Err(e) => {
            out["ok"] = json!(false);
            out["error"] = json!(format!("views: {e}"));
            let _ = m.shutdown().await;
            return Ok(out);
        }
    };
    let chosen: Vec<String> = if req.view.is_empty() {
        views.clone()
    } else if views.contains(&req.view) {
        vec![req.view.clone()]
    } else {
        out["ok"] = json!(false);
        out["error"] = json!(format!("no view {:?}; the plugin has {views:?}", req.view));
        let _ = m.shutdown().await;
        return Ok(out);
    };
    let mut ok = event_errors.is_empty();
    let mut results = Vec::new();
    let mut image_note: Option<String> = None;
    for (i, view) in chosen.iter().enumerate() {
        let steps: &[Value] = if i == 0 { &req.steps } else { &[] };
        let r = preview_view(&m, &plugin, view, req, steps, capture, &mut image_note).await;
        ok &= r["ok"].as_bool().unwrap_or(false);
        results.push(r);
    }
    out["ok"] = json!(ok);
    out["views"] = json!(results);
    if !event_errors.is_empty() {
        out["event_errors"] = json!(event_errors);
    }
    if let Some(note) = image_note {
        out["image"] = json!(note);
    }
    let _ = m.shutdown().await;
    Ok(out)
}

pub(crate) fn plugin_id(package: &Path) -> Result<String, CreatorError> {
    let text = std::fs::read_to_string(package.join("pdh-plugin.toml"))
        .map_err(|e| CreatorError::Io(format!("{}: {e}", package.display())))?;
    let t: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| CreatorError::Invalid(e.to_string()))?;
    Ok(t.get("plugin")
        .and_then(|p| p.get("id"))
        .and_then(|i| i.as_str())
        .unwrap_or_default()
        .to_owned())
}

async fn render(m: &Mount, view: &str, state: &Value) -> Result<Node, String> {
    let v = m
        .call("ui@1", "render", json!({ "view": view, "state": state }))
        .await?;
    Ok(Node::parse(&v))
}

/// One snapshot: the tree, its problems, its text render, and an image
/// when one was asked for and a GUI answered.
#[allow(clippy::too_many_arguments)]
async fn snapshot(
    label: &str,
    plugin: &str,
    view: &str,
    tree: &Node,
    d: &Driver,
    req: &Request,
    steps: &[Value],
    capture: Option<Capture<'_>>,
    image_note: &mut Option<String>,
) -> Value {
    let key = format!("{plugin}/{view}");
    let problems = preview::lint(tree);
    let mut v = json!({
        "label": label,
        "tree": tree,
        "problems": problems,
        "text": preview::text(tree, &key, req.width, &d.values, &d.local),
    });
    if req.image {
        match capture {
            Some(c) => {
                let width = u64::from(req.width) * 8;
                match c(json!({ "plugin": plugin, "view": view, "tree": tree,
                                "width": width, "height": 4000, "steps": steps }))
                .await
                {
                    Ok(img) => v["image"] = img,
                    Err(e) => *image_note = Some(format!("no image: {e}")),
                }
            }
            None => *image_note = Some("no image: no GUI is attached".into()),
        }
    }
    v
}

pub(crate) async fn preview_view(
    m: &Mount,
    plugin: &str,
    view: &str,
    req: &Request,
    steps: &[Value],
    capture: Option<Capture<'_>>,
    image_note: &mut Option<String>,
) -> Value {
    let mut tree = match render(m, view, &req.state).await {
        Ok(t) => t,
        Err(e) => return json!({ "view": view, "ok": false, "error": format!("render: {e}") }),
    };
    let key = format!("{plugin}/{view}");
    let mut d = Driver::default();
    let mut reports = Vec::new();
    let mut captures = Vec::new();
    let mut ok = true;
    for (i, raw) in steps.iter().enumerate() {
        let step = match Step::parse(raw) {
            Ok(s) => s,
            Err(e) => {
                ok = false;
                reports.push(json!({ "step": raw, "ok": false, "error": e }));
                continue;
            }
        };
        let done = d.step(&key, &tree, &step);
        let mut report = done.to_json(raw);
        ok &= done.error.is_none();
        let rerender = match &done.run {
            Run::Nothing => false,
            Run::Capture(label) => {
                let label = if label.is_empty() {
                    format!("step {}", i + 1)
                } else {
                    label.clone()
                };
                captures.push(
                    snapshot(
                        &label,
                        plugin,
                        view,
                        &tree,
                        &d,
                        req,
                        &steps[..=i],
                        capture,
                        image_note,
                    )
                    .await,
                );
                false
            }
            Run::Command { name, args } => {
                match m
                    .call(
                        "ui@1",
                        "command",
                        json!({ "plugin": plugin, "name": name, "args": args }),
                    )
                    .await
                {
                    Ok(r) => report["result"] = r["result"].clone(),
                    Err(e) => {
                        ok = false;
                        report["ok"] = json!(false);
                        report["error"] = json!(e);
                    }
                }
                true
            }
            Run::Event { topic, payload } => {
                if let Err(e) = m.emit(topic, payload.clone()).await {
                    ok = false;
                    report["ok"] = json!(false);
                    report["error"] = json!(e);
                }
                true
            }
        };
        if rerender {
            match render(m, view, &req.state).await {
                Ok(t) => tree = t,
                Err(e) => {
                    ok = false;
                    report["render_error"] = json!(e);
                }
            }
        }
        reports.push(report);
    }
    let last = snapshot(
        "end", plugin, view, &tree, &d, req, steps, capture, image_note,
    )
    .await;
    let mut v = json!({ "view": view, "ok": ok });
    for k in ["tree", "problems", "text", "image"] {
        if let Some(x) = last.get(k) {
            v[k] = x.clone();
        }
    }
    if !reports.is_empty() {
        v["steps"] = json!(reports);
    }
    if !captures.is_empty() {
        v["captures"] = json!(captures);
    }
    v
}

/// A preview's result as text for a terminal: per view, its problems,
/// steps and text render.
pub fn summary(out: &Value) -> String {
    let mut s = String::new();
    if let Some(e) = out["error"].as_str() {
        s.push_str(&format!("error: {e}\n"));
    }
    for c in out["checks"].as_array().into_iter().flatten() {
        if c["ok"] != true {
            s.push_str(&format!("{} failed: {}\n", c["check"], c["error"]));
        }
    }
    for v in out["views"].as_array().into_iter().flatten() {
        s.push_str(&format!(
            "── {} {}\n",
            v["view"].as_str().unwrap_or_default(),
            if v["ok"] == true { "ok" } else { "FAILED" }
        ));
        for st in v["steps"].as_array().into_iter().flatten() {
            let mut line = format!("  step {}", st["step"]);
            if let Some(c) = st.get("command") {
                line.push_str(&format!(" → {}", c["name"].as_str().unwrap_or_default()));
            }
            if let Some(o) = st["open"].as_str() {
                line.push_str(&format!(" ({o})"));
            }
            if let Some(e) = st["error"].as_str() {
                line.push_str(&format!(" ✗ {e}"));
            }
            s.push_str(&line);
            s.push('\n');
        }
        for p in v["problems"].as_array().into_iter().flatten() {
            s.push_str(&format!(
                "  problem at {}: {}\n",
                p["path"].as_str().unwrap_or_default(),
                p["message"].as_str().unwrap_or_default()
            ));
        }
        for c in v["captures"].as_array().into_iter().flatten() {
            s.push_str(&format!(
                "── capture {}\n{}",
                c["label"].as_str().unwrap_or_default(),
                c["text"].as_str().unwrap_or_default()
            ));
        }
        s.push_str(v["text"].as_str().unwrap_or_default());
    }
    if let Some(note) = out["image"].as_str() {
        s.push_str(&format!("({note})\n"));
    }
    s
}

/// Moves every captured PNG into `images` (`[{media_type, data}]`), which
/// the session turns into image parts after the tool result; each capture
/// keeps `{image: n}`, its index there.
pub fn images_to_parts(out: &mut Value) {
    let mut images = Vec::new();
    let mut take = |v: &mut Value| {
        if let Some(png) = v["image"]["png"].as_str() {
            images.push(json!({ "media_type": "image/png", "data": png }));
            v["image"] = json!(images.len() - 1);
        }
    };
    for view in out["views"].as_array_mut().into_iter().flatten() {
        for c in view["captures"].as_array_mut().into_iter().flatten() {
            take(c);
        }
        take(view);
    }
    if !images.is_empty() {
        out["images"] = json!(images);
    }
}
