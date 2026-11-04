//! {{name}}: a PDH model provider (world `model-plugin`) that echoes the
//! last user message. Replace `complete` with a call to a real API (needs a
//! `net` capability for its host).

wit_bindgen::generate!({
    path: "{{wit}}",
    world: "model-plugin",
});

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::types::{ContentPart, Usage};

struct Plugin;

impl Guest for Plugin {
    async fn complete(
        req: Request,
    ) -> Result<(wit_bindgen::StreamReader<Chunk>, wit_bindgen::FutureReader<Result<Usage, String>>), String> {
        let last = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .and_then(|m| {
                m.content.iter().find_map(|p| match p {
                    ContentPart::Text(t) => Some(t.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default();
        let (mut chunks, chunks_rx) = wit_stream::new::<Chunk>();
        let (usage, usage_rx) = wit_future::new::<Result<Usage, String>>(|| Err("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            chunks.write_all(vec![Chunk::Text(format!("You said: {last}"))]).await;
            drop(chunks);
            let _ = usage
                .write(Ok(Usage { input_tokens: 0, output_tokens: 0, cached_tokens: 0 }))
                .await;
        });
        Ok((chunks_rx, usage_rx))
    }
}

export!(Plugin);
