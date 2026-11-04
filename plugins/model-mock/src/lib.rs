//! Scripted model provider for tests: replays canned responses and tool
//! calls from a fixture. No network.
//!
//! Response `n` is chosen by the number of assistant messages already in the
//! request, so the plugin holds no state and survives remounts and resumes.
//!
//! Fixture: `{"responses": [{"text": "...", "thinking": "...",
//! "tool_calls": [{"name": "fs.read", "input": {...}, "call_id": "..."}]}]}`.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "model-plugin",
});

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::host;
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
        let step = req
            .messages
            .iter()
            .filter(|m| m.role == "assistant")
            .count();
        let responses = script()?;
        let response = responses
            .get(step)
            .cloned()
            .ok_or_else(|| format!("fixture has no response #{step}"))?;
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
