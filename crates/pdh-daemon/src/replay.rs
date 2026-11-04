//! `pdh replay`: re-run a session's user inputs, by default against recorded
//! tool results, and diff the model's behaviour against the original.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use pdh_kernel::Event;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};

use crate::profile::{Entry, Profile};
use crate::{Approvals, DaemonError, Session, SessionOptions};

pub struct ReplayOptions {
    /// The original session's log.
    pub original: PathBuf,
    /// Profile to replay with; defaults to the one in `session.started`.
    pub profile: Option<PathBuf>,
    /// `(slot, profile file)`: take that slot from another profile.
    /// A service name (`model@1`) is accepted and means slot `model`.
    pub swaps: Vec<(String, PathBuf)>,
    /// Run tools for real (only in an explicit `workspace`).
    pub live_tools: bool,
    pub workspace: Option<PathBuf>,
    /// Where the replay session is written.
    pub session_dir: PathBuf,
    pub approvals: Approvals,
    pub redaction_key: Option<[u8; 32]>,
}

pub struct ReplayReport {
    pub log: PathBuf,
    pub diff: String,
    /// Every turn's tool calls and final answer matched the original.
    pub identical: bool,
}

pub async fn replay(options: ReplayOptions) -> Result<ReplayReport, DaemonError> {
    let original = hydrated(&options.original)?;
    let started = original.iter().find(|e| e.topic == "session.started");

    let profile_path = match (&options.profile, started) {
        (Some(path), _) => path.clone(),
        (None, Some(e)) => PathBuf::from(e.payload["profile"].as_str().unwrap_or_default()),
        (None, None) => {
            return Err(DaemonError::Profile(
                "this session predates session.started; pass --profile".into(),
            ));
        }
    };
    let mut profile = Profile::read(&profile_path)?.absolute(&parent(&profile_path));
    for (key, file) in &options.swaps {
        let slot = key.split('@').next().unwrap_or(key);
        let other = Profile::read(file)?.absolute(&parent(file));
        let entry: Entry = other
            .entry(slot)
            .cloned()
            .or_else(|| (other.plugins.len() == 1).then(|| other.plugins[0].clone()))
            .ok_or_else(|| {
                DaemonError::Profile(format!("{} has no slot {slot:?}", file.display()))
            })?;
        match profile.plugins.iter_mut().find(|e| e.slot == slot) {
            Some(existing) => {
                *existing = Entry {
                    slot: slot.to_owned(),
                    ..entry
                }
            }
            None => {
                return Err(DaemonError::Profile(format!(
                    "profile has no slot {slot:?} to swap"
                )));
            }
        }
    }

    let workspace = match (&options.workspace, options.live_tools) {
        (Some(ws), _) => ws.clone(),
        (None, true) => {
            return Err(DaemonError::Profile(
                "--live-tools runs tools for real; pass --workspace (never the original by default)".into(),
            ));
        }
        (None, false) => started
            .and_then(|e| e.payload["workspace"].as_str())
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or(std::env::current_dir().map_err(|e| DaemonError::Profile(e.to_string()))?),
    };

    std::fs::create_dir_all(&options.session_dir)
        .map_err(|e| DaemonError::Profile(format!("{}: {e}", options.session_dir.display())))?;
    let effective = options.session_dir.join("profile.toml");
    let text = toml::to_string(&profile).map_err(|e| DaemonError::Profile(e.to_string()))?;
    std::fs::write(&effective, text).map_err(|e| DaemonError::Profile(e.to_string()))?;

    let log = options.session_dir.join("session.jsonl");
    let session = Session::start(SessionOptions {
        profile: effective,
        workspace,
        log_path: log.clone(),
        resume: false,
        approvals: options.approvals,
        transcript: None,
        redaction_key: options.redaction_key,
        replay: (!options.live_tools).then(|| pdh_native::recorded_calls(&original)),
        session_id: None,
        env: Default::default(),
        layers: None,
    })
    .await?;
    let swaps: Vec<String> = options
        .swaps
        .iter()
        .map(|(k, f)| format!("{k}={}", f.display()))
        .collect();
    session.kernel().emit(
        "session.replay",
        json!({
            "of": original.first().map(|e| e.session.to_string()),
            "original_log": options.original,
            "swaps": swaps,
            "live_tools": options.live_tools,
        }),
    )?;
    let inputs: Vec<String> = original
        .iter()
        .filter(|e| e.topic == "session.user")
        .filter_map(|e| e.payload["text"].as_str().map(str::to_owned))
        .collect();
    let mut failure = None;
    for input in &inputs {
        if let Err(error) = session.run_turn(input).await {
            failure = Some(error);
            break;
        }
    }
    session.shutdown().await?;

    let replayed = hydrated(&log)?;
    let header = format!(
        "replay of {} → {}\ntools: {}{}\n",
        options.original.display(),
        log.display(),
        if options.live_tools {
            "live"
        } else {
            "replayed from the recording"
        },
        if swaps.is_empty() {
            String::new()
        } else {
            format!("; swapped {}", swaps.join(", "))
        }
    );
    let (body, identical) = diff(&turns(&original), &turns(&replayed));
    let mut diff = header + &body;
    if let Some(error) = failure {
        let _ = writeln!(diff, "replay stopped early: {error}");
    }
    Ok(ReplayReport {
        log,
        diff,
        identical,
    })
}

/// The absolute directory a profile's relative plugin paths resolve against.
fn parent(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    path.parent().map(Path::to_owned).unwrap_or_default()
}

fn hydrated(log: &Path) -> Result<Vec<Event>, DaemonError> {
    pdh_log::Reader::open(log)
        .and_then(|r| r.hydrated().collect::<Result<Vec<_>, _>>())
        .map_err(|e| DaemonError::Profile(format!("reading {}: {e}", log.display())))
}

#[derive(Default, Debug)]
struct Turn {
    input: String,
    tools: Vec<String>,
    answer: String,
    steps: u64,
    tokens_in: u64,
    tokens_out: u64,
    diverged: u64,
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 100 {
        format!("{}…", text.chars().take(100).collect::<String>())
    } else {
        text
    }
}

fn turns(events: &[Event]) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    for e in events {
        let p = &e.payload;
        match e.topic.as_str() {
            "session.user" => out.push(Turn {
                input: p["text"].as_str().unwrap_or_default().to_owned(),
                ..Turn::default()
            }),
            "session.assistant" => {
                if let Some(turn) = out.last_mut() {
                    turn.steps += 1;
                    if let Some(text) = p["text"].as_str().filter(|t| !t.is_empty()) {
                        turn.answer = text.to_owned();
                    }
                    for call in p["tool_calls"].as_array().into_iter().flatten() {
                        turn.tools.push(format!(
                            "{} {}",
                            call["name"].as_str().unwrap_or("?"),
                            compact(&call["input"])
                        ));
                    }
                }
            }
            "model.response" => {
                if let Some(turn) = out.last_mut() {
                    turn.tokens_in += p["usage"]["input_tokens"].as_u64().unwrap_or(0);
                    turn.tokens_out += p["usage"]["output_tokens"].as_u64().unwrap_or(0);
                }
            }
            "tool.call.finished" if p["diverged"] == true => {
                if let Some(turn) = out.last_mut() {
                    turn.diverged += 1;
                }
            }
            _ => {}
        }
    }
    out
}

/// Per turn: tool-call sequence (aligned) and final-answer line diff.
fn diff(original: &[Turn], replayed: &[Turn]) -> (String, bool) {
    let mut out = String::new();
    let (mut same_calls, mut removed, mut added, mut answers_differ) = (0, 0, 0, 0);
    for (i, a) in original.iter().enumerate() {
        let empty = Turn::default();
        let b = replayed.get(i).unwrap_or(&empty);
        let _ = writeln!(out, "\nturn {}: {:?}", i + 1, a.input);
        let _ = writeln!(out, "  tool calls (- original, + replay):");
        let old: Vec<&str> = a.tools.iter().map(String::as_str).collect();
        let new: Vec<&str> = b.tools.iter().map(String::as_str).collect();
        let calls = TextDiff::from_slices(&old, &new);
        if old.is_empty() && new.is_empty() {
            let _ = writeln!(out, "    (none)");
        }
        for change in calls.iter_all_changes() {
            let mark = match change.tag() {
                ChangeTag::Equal => {
                    same_calls += 1;
                    "="
                }
                ChangeTag::Delete => {
                    removed += 1;
                    "-"
                }
                ChangeTag::Insert => {
                    added += 1;
                    "+"
                }
            };
            let _ = writeln!(out, "    {mark} {}", change.value());
        }
        if b.diverged > 0 {
            let _ = writeln!(out, "    ({} call(s) had no recorded result)", b.diverged);
        }
        if a.answer == b.answer {
            let _ = writeln!(out, "  final answer: same");
        } else {
            answers_differ += 1;
            let _ = writeln!(out, "  final answer (- original, + replay):");
            for change in TextDiff::from_lines(&a.answer, &b.answer).iter_all_changes() {
                let mark = match change.tag() {
                    ChangeTag::Equal => " ",
                    ChangeTag::Delete => "-",
                    ChangeTag::Insert => "+",
                };
                let _ = write!(out, "    {mark} {}", change.value());
                if !change.value().ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        let _ = writeln!(
            out,
            "  steps {} → {}, tokens in {} → {}, out {} → {}",
            a.steps, b.steps, a.tokens_in, b.tokens_in, a.tokens_out, b.tokens_out
        );
    }
    let identical =
        removed == 0 && added == 0 && answers_differ == 0 && original.len() == replayed.len();
    let _ = writeln!(
        out,
        "\nsummary: {} turn(s); tool calls {same_calls} same, {removed} only in original, {added} only in replay; final answers differ in {answers_differ} turn(s){}",
        original.len(),
        if identical { " — identical" } else { "" }
    );
    (out, identical)
}
