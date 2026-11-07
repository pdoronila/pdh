//! `model-bedrock`: a model provider on Amazon Bedrock's Converse /
//! ConverseStream API, with SigV4 request signing and the AWS event-stream
//! response framing implemented here.
//!
//! - **Credentials:** granted `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`
//!   (/ `AWS_SESSION_TOKEN`) env values if present; otherwise the host's
//!   `credentials@1.aws {profile, region}` (the full AWS chain: profile
//!   files, SSO cache, `credential_process`, IMDS), cached until near expiry.
//! - **Requests:** PDH messages become Converse messages (alternating roles,
//!   tool results in user turns, tool names with `.` encoded as `__`);
//!   `additional_fields` carries model-specific settings such as Claude's
//!   `thinking`.
//! - **Errors** keep the HTTP status (`HTTP 429 from bedrock …`) and map
//!   stream exceptions (`throttlingException` → 429, `serviceUnavailable` →
//!   503), so the router can fall back.

pub mod converse;
pub mod eventstream;
pub mod sigv4;

#[cfg(target_arch = "wasm32")]
mod plugin;
