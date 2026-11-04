use std::io::Write;

use pdh_kernel::{Event, Subscription};
use serde_json::Value;
use tokio::sync::oneshot;

/// Renders the live session from bus events: user input, streamed model
/// text, tool calls with their output and status, and plugin swaps. On
/// `stop`, drains what is queued and returns.
pub(crate) async fn print(
    mut events: Subscription,
    out: Box<dyn Write + Send>,
    mut stop: oneshot::Receiver<()>,
) {
    let mut printer = Printer::new(out);
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(event) => printer.event(&event),
                None => break,
            },
            _ = &mut stop => {
                while let Some(event) = events.try_recv() {
                    printer.event(&event);
                }
                break;
            }
        }
    }
    printer.finish();
}

/// The transcript renderer, one event at a time (`pdh run` feeds it events
/// from the daemon).
pub struct Printer {
    out: Box<dyn Write + Send>,
    mid_line: bool,
}

impl Printer {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            out,
            mid_line: false,
        }
    }

    pub fn event(&mut self, event: &Event) {
        let lines = render(event, &mut self.mid_line);
        if !lines.is_empty() {
            let _ = self.out.write_all(lines.as_bytes());
            let _ = self.out.flush();
        }
    }

    /// Ends a half-written line.
    pub fn finish(&mut self) {
        if self.mid_line {
            write_newline(&mut self.out);
            self.mid_line = false;
        }
    }
}

fn write_newline(out: &mut Box<dyn Write + Send>) {
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn compact(value: &Value, max: usize) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if text.chars().count() > max {
        format!("{}…", text.chars().take(max).collect::<String>())
    } else {
        text
    }
}

fn render(event: &Event, mid_line: &mut bool) -> String {
    let p = &event.payload;
    let mut s = String::new();
    let line = |text: String, s: &mut String, mid_line: &mut bool| {
        if *mid_line {
            s.push('\n');
            *mid_line = false;
        }
        s.push_str(&text);
        s.push('\n');
    };
    match event.topic.as_str() {
        "session.user" => line(format!("› {}", compact(&p["text"], 2000)), &mut s, mid_line),
        "model.chunk" => {
            if let Some(text) = p["text"].as_str() {
                s.push_str(text);
                *mid_line = !text.ends_with('\n');
            }
        }
        "model.response" if *mid_line => {
            s.push('\n');
            *mid_line = false;
        }
        "tool.call.requested" => line(
            format!(
                "⚙ {} {}",
                compact(&p["name"], 60),
                compact(&p["input"], 160)
            ),
            &mut s,
            mid_line,
        ),
        "tool.call.approval.requested" => line(
            format!("  ? needs approval: {}", compact(&p["reason"], 120)),
            &mut s,
            mid_line,
        ),
        "tool.call.output" => {
            for text in compact(&p["text"], 4000).lines() {
                line(format!("  │ {text}"), &mut s, mid_line);
            }
        }
        "tool.call.finished" => {
            let status = p["status"].as_str().unwrap_or("?");
            let mark = if status == "ok" { "✓" } else { "✗" };
            let detail = match p.get("message") {
                Some(m) if !m.is_null() => format!(" {}", compact(m, 200)),
                _ => String::new(),
            };
            line(format!("  {mark} {status}{detail}"), &mut s, mid_line);
        }
        // Only swaps (old and new both set); boot and shutdown would be noise.
        "service.provider.changed" if !p["old"].is_null() && !p["new"].is_null() => {
            let who = |v: &Value| match v {
                Value::Null => "none".to_owned(),
                v => format!(
                    "{}@{}",
                    compact(&v["plugin"], 60),
                    compact(&v["version"], 20)
                ),
            };
            line(
                format!(
                    "[{}: {} → {}]",
                    compact(&p["service"], 40),
                    who(&p["old"]),
                    who(&p["new"])
                ),
                &mut s,
                mid_line,
            );
        }
        "plugin.failed" | "plugin.reload.failed" => {
            line(
                format!(
                    "[{} {}: {}]",
                    event.topic,
                    compact(&p["plugin"], 60),
                    compact(&p["error"], 300)
                ),
                &mut s,
                mid_line,
            );
        }
        _ => {}
    }
    s
}
