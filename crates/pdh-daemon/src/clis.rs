//! The agent CLIs PDH drives (ADR 0024): is each installed, which version,
//! is it logged in, and the command that logs it in. Probed from the daemon,
//! so with the `PATH` its plugins get.
//!
//! - Claude Code (`claude`): `model-claude-sdk` (Claude on your plan) and
//!   the `claude_code` agent. `claude auth status` answers JSON.
//! - Codex (`codex`): the `codex` agent. `codex login status`.
//! - Devin (`devin`): an ACP agent (`devin acp`). No known status command,
//!   so logged-in is unknown.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

/// One CLI: how to call it and what PDH uses it for.
#[derive(Debug, Clone, Copy)]
pub struct Cli {
    pub name: &'static str,
    pub title: &'static str,
    pub bin: &'static str,
    pub status: &'static [&'static str],
    pub login: &'static str,
    pub used_by: &'static str,
    pub install: &'static str,
}

pub const CLIS: [Cli; 3] = [
    Cli {
        name: "claude",
        title: "Claude Code",
        bin: "claude",
        status: &["auth", "status", "--json"],
        login: "claude auth login",
        used_by: "Claude on your plan (claude-plan) and the claude_code agent",
        install: "curl -fsSL https://claude.ai/install.sh | bash",
    },
    Cli {
        name: "codex",
        title: "Codex",
        bin: "codex",
        status: &["login", "status"],
        login: "codex login",
        used_by: "the codex agent (patch agents-external/codex)",
        install: "brew install codex",
    },
    Cli {
        name: "devin",
        title: "Devin",
        bin: "devin",
        status: &[],
        login: "devin",
        used_by: "the devin agent over ACP (patch agents-external/devin)",
        install: "see docs.devin.ai/cli",
    },
];

// Tests get longer: a busy machine (a build alongside) must not fail them.
const TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 10 });

/// Runs `cmd args` with a timeout: `(exit ok, stdout, stderr)`, or `None`
/// if it could not start (not installed).
async fn run(cmd: &str, args: &[&str]) -> Option<(bool, String, String)> {
    let child = tokio::process::Command::new(cmd)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(TIMEOUT, child).await {
        Ok(Ok(out)) => Some((
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )),
        Ok(Err(_)) => None,
        // Started but hung: installed, status unknown.
        Err(_) => Some((false, String::new(), "timed out".into())),
    }
}

/// What `status` printed says about the login: `Some(true/false)`, or
/// `None` when it can't tell.
pub fn logged_in(
    cli: &str,
    ok: bool,
    stdout: &str,
    stderr: &str,
) -> (Option<bool>, Option<String>) {
    match cli {
        "claude" => match serde_json::from_str::<Value>(stdout) {
            Ok(v) => (
                v["loggedIn"].as_bool(),
                v["authMethod"]
                    .as_str()
                    .map(|m| match v["loginExpiresAt"].as_str() {
                        Some(until) => format!("{m}, until {}", &until[..until.len().min(10)]),
                        None => m.to_owned(),
                    }),
            ),
            Err(_) => (None, None),
        },
        "codex" => {
            let text = format!("{stdout}{stderr}");
            let line = text.lines().next().map(str::trim).map(str::to_owned);
            if ok && text.to_lowercase().contains("logged in") {
                (Some(true), line)
            } else if text.to_lowercase().contains("not logged in") || !ok {
                (Some(false), line)
            } else {
                (None, line)
            }
        }
        _ => (None, None),
    }
}

/// Probes one CLI (`command` overrides its binary, from Settings).
pub async fn probe(cli: &Cli, command: Option<&[String]>) -> Value {
    let bin = command
        .and_then(|c| c.first())
        .map_or(cli.bin, String::as_str);
    let version = run(bin, &["--version"]).await;
    let installed = version.as_ref().is_some_and(|(ok, _, _)| *ok);
    let version = version
        .filter(|(ok, _, _)| *ok)
        .and_then(|(_, out, _)| out.lines().next().map(|l| l.trim().to_owned()));
    let (logged_in, how) = if installed && !cli.status.is_empty() {
        match run(bin, cli.status).await {
            Some((ok, out, err)) => logged_in(cli.name, ok, &out, &err),
            None => (None, None),
        }
    } else {
        (None, None)
    };
    json!({
        "name": cli.name, "title": cli.title, "installed": installed, "version": version,
        "logged_in": logged_in, "login_detail": how, "login_cmd": cli.login,
        "used_by": cli.used_by, "install": cli.install,
        "path": which(bin),
    })
}

/// Where `bin` is on `PATH`.
fn which(bin: &str) -> Option<String> {
    if bin.contains('/') {
        return Path::new(bin).is_file().then(|| bin.to_owned());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| p.is_file())
            .map(|p| p.display().to_string())
    })
}

/// Every CLI, probed at once.
pub async fn probe_all(commands: &std::collections::BTreeMap<String, Vec<String>>) -> Vec<Value> {
    futures_util::future::join_all(
        CLIS.iter()
            .map(|c| probe(c, commands.get(c.name).map(Vec::as_slice))),
    )
    .await
}

/// How long a Claude CLI's Test waits for one answer.
const TRY_TIMEOUT: Duration = Duration::from_secs(90);

/// The variables `claude -p` drops so it is not billed to another key
/// (as `model-claude-sdk` does).
const STRIPPED_ENV: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
];

/// `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json`.
fn user_settings_path() -> Option<std::path::PathBuf> {
    let dir = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".claude"),
    };
    Some(dir.join("settings.json"))
}

/// The key helper a Claude CLI runs with, and where it came from: its
/// own, else the `apiKeyHelper` of `user_settings`.
pub fn key_helper(
    cli: &crate::user_settings::ClaudeCli,
    user_settings: Option<&Path>,
) -> Option<(String, &'static str)> {
    let own = cli.api_key_helper.trim();
    if !own.is_empty() {
        return Some((own.to_owned(), "its own key helper"));
    }
    let text = std::fs::read_to_string(user_settings?).ok()?;
    let settings: Value = serde_json::from_str(&text).ok()?;
    settings["apiKeyHelper"]
        .as_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| (h.to_owned(), "the apiKeyHelper of ~/.claude/settings.json"))
}

/// A Claude CLI's Test: one short `claude -p` turn on its first model, the
/// way `model-claude-sdk` starts it (its env, the key helper through
/// `--settings`, no user settings). `{ok, said, helper}` or `{ok: false,
/// error}`.
pub async fn try_claude_cli(cli: &crate::user_settings::ClaudeCli, bin: &str) -> Value {
    try_claude_cli_with(cli, bin, user_settings_path().as_deref()).await
}

async fn try_claude_cli_with(
    cli: &crate::user_settings::ClaudeCli,
    bin: &str,
    user_settings: Option<&Path>,
) -> Value {
    let Some((alias, _)) = cli.models().first().copied() else {
        return json!({ "ok": false, "error": "It has no models." });
    };
    let helper = key_helper(cli, user_settings);
    let mut command = tokio::process::Command::new(bin);
    command
        .args(["-p", "Reply with the single word OK.", "--model", alias])
        .args(["--tools", "", "--setting-sources", "project"])
        .arg("--no-session-persistence")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some((h, _)) = &helper {
        command
            .arg("--settings")
            .arg(json!({ "apiKeyHelper": h }).to_string());
    }
    for name in STRIPPED_ENV {
        command.env_remove(name);
    }
    command.envs(cli.env_vars());
    let source = helper.as_ref().map_or(
        "no key helper (none of its own, none in ~/.claude/settings.json)",
        |(_, from)| from,
    );
    match tokio::time::timeout(TRY_TIMEOUT, command.output()).await {
        Err(_) => {
            json!({ "ok": false, "error": format!("No answer in {}s, with {source}.", TRY_TIMEOUT.as_secs()) })
        }
        Ok(Err(e)) => json!({ "ok": false, "error": format!("{bin} could not start: {e}") }),
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if out.status.success() {
                json!({ "ok": true, "said": said, "model": alias, "helper": source })
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                let why = [said, err]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let why: String = why.chars().take(400).collect();
                json!({ "ok": false, "error": format!("claude failed, with {source}: {why}") })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A `claude` that prints its arguments and the variables it got.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_claude_cli_test_runs_claude_with_its_env_and_helper() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho \"$@\"\necho \"url=$ANTHROPIC_BASE_URL opus=$ANTHROPIC_DEFAULT_OPUS_MODEL key=${ANTHROPIC_API_KEY:-none}\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let user = dir.path().join("settings.json");
        std::fs::write(&user, r#"{ "apiKeyHelper": "~/bin/work-key" }"#).unwrap();
        let cli = crate::user_settings::ClaudeCli {
            name: "promise".into(),
            base_url: "https://gw.example".into(),
            opus: "gov.opus[1m]".into(),
            ..Default::default()
        };
        let r = try_claude_cli_with(&cli, bin.to_str().unwrap(), Some(&user)).await;
        assert_eq!(r["ok"], true, "{r}");
        let said = r["said"].as_str().unwrap();
        assert!(said.contains("--model opus"), "{said}");
        assert!(
            said.contains(r#"--settings {"apiKeyHelper":"~/bin/work-key"}"#),
            "{said}"
        );
        assert!(
            said.contains("url=https://gw.example opus=gov.opus[1m] key=none"),
            "{said}"
        );
        assert_eq!(r["helper"], "the apiKeyHelper of ~/.claude/settings.json");

        let no_helper = try_claude_cli_with(&cli, bin.to_str().unwrap(), None).await;
        assert!(!no_helper["said"].as_str().unwrap().contains("--settings"));
        let failing = dir.path().join("failing");
        std::fs::write(&failing, "#!/bin/sh\necho 'Invalid API key' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&failing, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = try_claude_cli_with(&cli, failing.to_str().unwrap(), None).await;
        assert_eq!(r["ok"], false);
        assert!(
            r["error"].as_str().unwrap().contains("no key helper")
                && r["error"].as_str().unwrap().contains("Invalid API key"),
            "{r}"
        );
    }

    #[test]
    fn status_output_says_who_is_logged_in() {
        let claude = r#"{"loggedIn": true, "authMethod": "claude.ai", "loginExpiresAt": "2026-12-20T21:01:43Z"}"#;
        assert_eq!(
            logged_in("claude", true, claude, ""),
            (Some(true), Some("claude.ai, until 2026-12-20".into()))
        );
        assert_eq!(
            logged_in("claude", true, r#"{"loggedIn": false}"#, "").0,
            Some(false)
        );
        assert_eq!(logged_in("claude", false, "garbage", "").0, None);
        assert_eq!(
            logged_in("codex", true, "Logged in using ChatGPT\n", ""),
            (Some(true), Some("Logged in using ChatGPT".into()))
        );
        assert_eq!(
            logged_in("codex", false, "", "Not logged in").0,
            Some(false)
        );
        assert_eq!(logged_in("devin", true, "", "").0, None);
    }

    /// Clients run the sign-in a view names by CLI.
    #[test]
    fn clients_know_every_cli_s_login() {
        for c in CLIS {
            assert_eq!(pdh_client::settings::login_command(c.name), Some(c.login));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fake_cli_on_path_is_probed_and_a_missing_one_is_not_installed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("fakeclaude");
        std::fs::write(
            &bin,
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo '9.9 (Claude Code)'; else echo '{\"loggedIn\":false}'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cmd = vec![bin.display().to_string()];
        let got = probe(&CLIS[0], Some(&cmd)).await;
        assert_eq!(got["installed"], true);
        assert_eq!(got["version"], "9.9 (Claude Code)");
        assert_eq!(got["logged_in"], false);
        assert_eq!(got["login_cmd"], "claude auth login");
        let missing = vec!["/nonexistent/pdh-no-such-cli".to_owned()];
        let got = probe(&CLIS[1], Some(&missing)).await;
        assert_eq!(got["installed"], false);
        assert_eq!(got["logged_in"], Value::Null);
    }
}
