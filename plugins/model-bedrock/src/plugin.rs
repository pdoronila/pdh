//! The WASM side: credentials, the signed ConverseStream request, and the
//! decoded stream as model chunks.

wit_bindgen::generate!({
    path: "../../crates/pdh-wit/wit",
    world: "model-plugin",
});

use std::cell::RefCell;

use exports::pdh::core::model_provider::{Chunk, Guest, Request};
use pdh::core::host;
use pdh::core::types::{ContentPart, Usage};
use pdh_guest::http;
use serde_json::{Value, json};

use crate::converse::{self, Out, Part};
use crate::{eventstream, sigv4};

const DEFAULT_MAX_TOKENS: u64 = 16_000;

struct Bedrock;

#[derive(Clone)]
struct Creds {
    key: String,
    secret: String,
    token: Option<String>,
    expires: Option<u64>,
    region: Option<String>,
}

thread_local! {
    static CACHED: RefCell<Option<Creds>> = const { RefCell::new(None) };
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn credentials(config: &Value) -> Result<Creds, String> {
    if let (Ok(key), Ok(secret)) = (
        std::env::var("AWS_ACCESS_KEY_ID"),
        std::env::var("AWS_SECRET_ACCESS_KEY"),
    ) {
        return Ok(Creds {
            key,
            secret,
            token: std::env::var("AWS_SESSION_TOKEN").ok(),
            expires: None,
            region: None,
        });
    }
    if let Some(c) = CACHED
        .with(|c| c.borrow().clone())
        .filter(|c| c.expires.is_none_or(|e| e > now() + 300))
    {
        return Ok(c);
    }
    let args = json!({ "profile": config["profile"], "region": config["region"] });
    let out = host::call_service("credentials@1".into(), "aws".into(), args.to_string())
        .await
        .map_err(|e| format!("no AWS credentials (grant AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY, or set up a profile): {e}"))?;
    let v: Value = serde_json::from_str(&out).map_err(|e| e.to_string())?;
    let c = Creds {
        key: v["access_key_id"]
            .as_str()
            .ok_or("credentials@1 returned no key")?
            .to_owned(),
        secret: v["secret_access_key"]
            .as_str()
            .ok_or("credentials@1 returned no secret")?
            .to_owned(),
        token: v["session_token"].as_str().map(str::to_owned),
        expires: v["expires"].as_u64(),
        region: v["region"].as_str().map(str::to_owned),
    };
    CACHED.with(|cell| *cell.borrow_mut() = Some(c.clone()));
    Ok(c)
}

fn parts(req: &Request) -> Vec<(String, Vec<Part>)> {
    req.messages
        .iter()
        .map(|m| {
            let ps = m
                .content
                .iter()
                .map(|p| match p {
                    ContentPart::Text(t) => Part::Text(t.clone()),
                    ContentPart::Image(i) => Part::Image {
                        media_type: i.media_type.clone(),
                        data: i.data.clone(),
                    },
                    ContentPart::ToolCall(c) => Part::ToolCall {
                        call_id: c.call_id.clone(),
                        name: c.name.clone(),
                        input: c.input.clone(),
                    },
                    ContentPart::ToolResult(r) => Part::ToolResult {
                        call_id: r.call_id.clone(),
                        output: r.output.clone(),
                        is_error: r.is_error,
                    },
                })
                .collect();
            (m.role.clone(), ps)
        })
        .collect()
}

impl Guest for Bedrock {
    async fn complete(
        req: Request,
    ) -> Result<
        (
            wit_bindgen::StreamReader<Chunk>,
            wit_bindgen::FutureReader<Result<Usage, String>>,
        ),
        String,
    > {
        let config: Value = serde_json::from_str(&host::config()).map_err(|e| e.to_string())?;
        let model = if req.model.is_empty() {
            config["model"]
                .as_str()
                .ok_or("config needs model")?
                .to_owned()
        } else {
            req.model.clone()
        };
        let creds = credentials(&config).await?;
        let region = config["region"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| std::env::var("AWS_REGION").ok())
            .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
            .or(creds.region.clone())
            .unwrap_or_else(|| "us-east-1".into());
        let endpoint = config["endpoint"]
            .as_str()
            .map(|e| e.trim_end_matches('/').to_owned())
            .unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
        let host_name = endpoint
            .split("://")
            .nth(1)
            .unwrap_or(&endpoint)
            .split('/')
            .next()
            .unwrap_or_default()
            .to_owned();

        let (system, messages) = converse::messages(&parts(&req));
        let mut body = json!({
            "messages": messages,
            "inferenceConfig": { "maxTokens": config["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS) },
        });
        if !system.is_empty() {
            body["system"] = Value::Array(system);
        }
        if !req.tools.is_empty() {
            let specs: Vec<(String, String, String)> = req
                .tools
                .iter()
                .map(|t| {
                    (
                        t.name.clone(),
                        t.description.clone(),
                        t.input_schema.clone(),
                    )
                })
                .collect();
            body["toolConfig"] = converse::tools(&specs);
        }
        if let Some(extra) = config["additional_fields"].as_object() {
            body["additionalModelRequestFields"] = Value::Object(extra.clone());
        }
        let body = body.to_string().into_bytes();
        let path = format!(
            "/model/{}/converse-stream",
            sigv4::uri_encode(&model, false)
        );
        let signed = sigv4::sign(
            &sigv4::Request {
                method: "POST",
                host: &host_name,
                path: &path,
                query: "",
                headers: &[("content-type", "application/json")],
                body: &body,
            },
            &sigv4::Credentials {
                access_key_id: &creds.key,
                secret_access_key: &creds.secret,
                session_token: creds.token.as_deref(),
            },
            &region,
            "bedrock",
            &sigv4::amz_date(now()),
        );
        let mut headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            (
                "accept".to_owned(),
                "application/vnd.amazon.eventstream".to_owned(),
            ),
        ];
        headers.extend(signed);
        let url = format!("{endpoint}{path}");
        let mut response = http::post(&url, &headers, body).await?;
        if response.status != 200 {
            let status = response.status;
            return Err(format!(
                "HTTP {status} from bedrock {url}: {}",
                response.text().await
            ));
        }

        let (mut chunks, chunks_rx) = wit_stream::new::<Chunk>();
        let (usage_tx, usage_rx) =
            wit_future::new::<Result<Usage, String>>(|| Err("cancelled".into()));
        wit_bindgen::spawn_local(async move {
            let mut decoder = eventstream::Decoder::default();
            let mut stream = converse::Stream::default();
            let mut usage = Usage {
                input_tokens: 0,
                output_tokens: 0,
                cached_tokens: 0,
            };
            let mut error = None;
            'read: while let Some(bytes) = response.chunk().await {
                let frames = match decoder.push(&bytes) {
                    Ok(f) => f,
                    Err(e) => {
                        error = Some(e);
                        break;
                    }
                };
                for frame in frames {
                    let payload: Value = serde_json::from_slice(&frame.payload).unwrap_or_default();
                    let out = stream.event(
                        frame.header(":event-type").unwrap_or_default(),
                        frame.header(":message-type").unwrap_or("event"),
                        frame
                            .header(":exception-type")
                            .or(frame.header(":error-code")),
                        &payload,
                    );
                    let chunk = match out {
                        Out::Text(t) => Chunk::Text(t),
                        Out::Thinking(t) => Chunk::Thinking(t),
                        Out::ToolCall(c) => Chunk::ToolCallDelta(c.to_string()),
                        Out::Usage {
                            input,
                            output,
                            cached,
                        } => {
                            usage = Usage {
                                input_tokens: input as u32,
                                output_tokens: output as u32,
                                cached_tokens: cached as u32,
                            };
                            continue;
                        }
                        Out::Error(e) => {
                            error = Some(e);
                            break 'read;
                        }
                        Out::Stop | Out::Nothing => continue,
                    };
                    chunks.write_all(vec![chunk]).await;
                }
            }
            drop(chunks);
            let _ = usage_tx.write(error.map_or(Ok(usage), Err)).await;
        });
        Ok((chunks_rx, usage_rx))
    }
}

export!(Bedrock);
