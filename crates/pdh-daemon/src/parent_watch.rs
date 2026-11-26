//! `PDH_DAEMON_PARENT_PID`: a daemon that ends with the process that owns it.
//!
//! Clients start `pdh daemon` in its own process group so Ctrl-C in their
//! terminal does not reach it, and a real daemon outlives the client that
//! started it. Test harnesses set `PDH_DAEMON_PARENT_PID` to their own pid
//! (it is inherited through `pdh` CLI clients and `connect_or_start`): the
//! daemon then watches that process and stops, the same clean way as on
//! SIGTERM, within about a second of it ending, so a test killed on a
//! timeout does not leave its daemon behind. Nothing in the GUI, TUI or CLI
//! sets it.

use std::time::Duration;

/// The variable's name.
pub const ENV: &str = "PDH_DAEMON_PARENT_PID";

/// How often the watched process is checked.
const POLL: Duration = Duration::from_millis(500);

/// The pid to watch: the variable's value when it is a positive integer.
pub fn from_env() -> Option<u32> {
    parse(std::env::var(ENV).ok().as_deref())
}

fn parse(value: Option<&str>) -> Option<u32> {
    value?.trim().parse::<u32>().ok().filter(|pid| *pid > 0)
}

/// Whether `pid` is still running. A zombie (exited, not yet reaped) counts
/// as gone. If `ps` itself cannot run, assume it is alive: never stop a
/// daemon on a failed check.
pub fn alive(pid: u32) -> bool {
    match std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(out) => {
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
        Err(_) => true,
    }
}

/// Resolves once `pid` has ended (polls every half second).
pub async fn ended(pid: u32) {
    loop {
        let still = tokio::task::spawn_blocking(move || alive(pid))
            .await
            .unwrap_or(true);
        if !still {
            return;
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Resolves when the watched parent (if any) has ended; never otherwise.
pub async fn parent_ended(pid: Option<u32>) {
    match pid {
        Some(pid) => ended(pid).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_positive_integers() {
        assert_eq!(parse(Some("1234")), Some(1234));
        assert_eq!(parse(Some(" 42\n")), Some(42));
        for bad in ["", "0", "-5", "abc", "12x", "99999999999"] {
            assert_eq!(parse(Some(bad)), None, "{bad:?}");
        }
        assert_eq!(parse(None), None);
    }

    #[test]
    fn this_process_is_alive_and_a_reaped_child_is_not() {
        assert!(alive(std::process::id()));
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid));
    }

    #[tokio::test]
    async fn ended_resolves_after_the_process_exits() {
        let mut child = std::process::Command::new("sleep")
            .arg("0.3")
            .spawn()
            .unwrap();
        let pid = child.id();
        let waiter = std::thread::spawn(move || child.wait());
        tokio::time::timeout(Duration::from_secs(5), ended(pid))
            .await
            .unwrap();
        waiter.join().unwrap().unwrap();
    }
}
