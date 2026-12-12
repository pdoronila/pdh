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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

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
