//! Scripted model provider for tests: replays canned responses and tool
//! calls from a fixture. No network.
//!
//! Response `n` is chosen by the number of assistant messages already in the
//! request, so the plugin holds no state and survives remounts and resumes.
//!
//! A compaction request (the conversation ending with a "[Compaction
//! request] … the first N messages …" user message, or the fallback's
//! system prompt "Summarize the conversation…") gets
//! config `summary` (or a default) tagged with the step count, and the
//! count is added back after compactions, so a script runs past them.
//!
//! A response `{"error": "HTTP 429 from …"}` fails the call (router tests).
//! A failed call adds no assistant message, so the same step is asked again
//! (of the next provider, which has its own script).
//!
//! Fixture: `{"responses": [{"text": "...", "thinking": "...",
//! "tool_calls": [{"name": "fs.read", "input": {...}, "call_id": "..."}]}]}`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "model-plugin",
});

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::host;
use pdh::core::types::ContentPart;
use pdh::core::types::Usage;
use serde_json::{Value, json};

struct Mock;

fn script() -> Result<Vec<Value>, String> {
    let config: Value = serde_json::from_str(&host::config()).map_err(|e| e.to_string())?;
    let fixture = match config["fixture"].as_str() {
        Some(path) => {
            let path = format!("/workspace/{}", path.trim_start_matches('/'));
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("reading {path}: {e}"))?;
            serde_json::from_str::<Value>(&text).map_err(|e| format!("parsing {path}: {e}"))?
        }
        None => json!({ "responses": config["script"] }),
    };
    fixture["responses"]
        .as_array()
        .cloned()
        .ok_or_else(|| "fixture needs a `responses` list".to_owned())
}

/// Assistant messages a compaction removed from the view, from its marker:
/// our own summaries carry `[mock-steps:N]`, truncation says `N assistant`.
fn compacted_steps(text: &str) -> usize {
    if text.starts_with("[Summary of the earlier conversation") {
        markers(text)
    } else {
        0
    }
}

/// The step count in a compaction marker anywhere in `text` (a summary
/// being re-summarized carries the previous one's).
fn markers(text: &str) -> usize {
    if let Some(i) = text.rfind("[mock-steps:") {
        return text[i + 12..]
            .split(']')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
    }
    // Truncation notes accumulate, one per compaction.
    text.match_indices(" assistant, ")
        .map(|(i, _)| {
            text[..i]
                .trim_end()
                .rsplit(' ')
                .next()
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(0)
        })
        .sum()
}

/// `N` from a compactor instruction ("[Compaction request] … the first N
/// messages …").
fn summarize_first(text: &str) -> Option<usize> {
    let rest = text.strip_prefix("[Compaction request]")?;
    let (_, after) = rest.split_once("the first ")?;
    after.split(' ').next()?.parse().ok()
}

fn script_summary() -> Result<String, String> {
    let config: Value = serde_json::from_str(&host::config()).map_err(|e| e.to_string())?;
    Ok(config["summary"]
        .as_str()
        .unwrap_or("Summary: earlier work on the task.")
        .to_owned())
}

impl Guest for Mock {
    async fn complete(
        req: Request,
    ) -> Result<
        (
            wit_bindgen::StreamReader<Chunk>,
            wit_bindgen::FutureReader<Result<Usage, String>>,
        ),
        String,
    > {
        let texts: Vec<&str> = req
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|part| match part {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let responses = script()?;
        let summarizing = req.messages.first().is_some_and(|m| {
            m.role == "system"
                && m.content.iter().any(|p| matches!(p, ContentPart::Text(t) if t.starts_with("Summarize the conversation")))
        });
        // The cache-friendly request: the conversation, then an instruction
        // to summarize its first N messages.
        let summarize_first = req
            .messages
            .last()
            .filter(|m| m.role == "user")
            .and_then(|m| {
                m.content.iter().find_map(|p| match p {
                    ContentPart::Text(t) => summarize_first(t),
                    _ => None,
                })
            });
        let (step, response) = if let Some(n) = summarize_first {
            // Assistant messages (and earlier summaries' counts) in the
            // first `n` messages after the system prompt.
            let old: Vec<_> = req
                .messages
                .iter()
                .filter(|m| m.role != "system")
                .take(n)
                .collect();
            let steps: usize = old.iter().filter(|m| m.role == "assistant").count()
                + old
                    .iter()
                    .flat_map(|m| &m.content)
                    .filter_map(|part| match part {
                        ContentPart::Text(t) => Some(markers(t)),
                        _ => None,
                    })
                    .sum::<usize>();
            let summary = format!("{} [mock-steps:{steps}]", script_summary()?);
            (0, json!({ "text": summary }))
        } else if summarizing {
            // A compaction: summarize with the step count folded in, so the
            // script stays in step once the old messages leave the view.
            let steps: usize = texts
                .iter()
                .map(|t| t.matches("--- assistant\n").count() + markers(t))
                .sum();
            let summary = format!("{} [mock-steps:{steps}]", script_summary()?);
            (0, json!({ "text": summary }))
        } else {
            let step = req
                .messages
                .iter()
                .filter(|m| m.role == "assistant")
                .count()
                + texts.iter().map(|t| compacted_steps(t)).sum::<usize>();
            let response = responses
                .get(step)
                .cloned()
                .ok_or_else(|| format!("fixture has no response #{step}"))?;
            (step, response)
        };
        // A scripted failure, as a provider would report it.
        if let Some(error) = response["error"].as_str() {
            return Err(error.to_owned());
        }
        let input_chars: usize = req
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .map(|part| format!("{part:?}").len())
            .sum();

        let (mut chunks, chunks_rx) = wit_stream::new::<Chunk>();
        let (usage, usage_rx) =
            wit_future::new::<Result<Usage, String>>(|| Err("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let mut out = Vec::new();
            if let Some(thinking) = response["thinking"].as_str() {
                out.push(Chunk::Thinking(thinking.to_owned()));
            }
            let text = response["text"].as_str().unwrap_or_default();
            for word in text.split_inclusive(' ') {
                out.push(Chunk::Text(word.to_owned()));
            }
            for (i, call) in response["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                let call_id = call["call_id"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("mock-{step}-{i}"));
                let call =
                    json!({ "call_id": call_id, "name": call["name"], "input": call["input"] });
                out.push(Chunk::ToolCallDelta(call.to_string()));
            }
            for chunk in out {
                chunks.write_all(vec![chunk]).await;
            }
            drop(chunks);
            let output_tokens = (text.len() / 4) as u32;
            let _ = usage
                .write(Ok(Usage {
                    input_tokens: (input_chars / 4) as u32,
                    output_tokens,
                    cached_tokens: 0,
                }))
                .await;
        });
        Ok((chunks_rx, usage_rx))
    }
}

export!(Mock);
