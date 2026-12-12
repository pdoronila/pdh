//! How the daemon is, for the light both clients show: whether it answers,
//! what is off, and its details.

use pdh_protocol::{DaemonStatus, PROTOCOL_VERSION};

/// An answer slower than this is a warning.
pub const SLOW_MS: u64 = 1500;

/// The light: up and well, up with warnings, or down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Ok,
    Warn,
    Down,
}

impl Health {
    pub fn label(self) -> &'static str {
        match self {
            Health::Ok => "Daemon running",
            Health::Warn => "Daemon running, with warnings",
            Health::Down => "Daemon not reachable",
        }
    }
}

/// What a client last heard of the daemon.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Daemon {
    /// The last `daemon.info`.
    pub status: Option<DaemonStatus>,
    /// How long the daemon took to answer.
    pub latency_ms: Option<u64>,
}

impl Daemon {
    /// The light and what is off. `client` is how the client names itself
    /// ("this window"); `also` is what only it can know (a new build waits).
    pub fn health(
        &self,
        connected: bool,
        client: &str,
        also: impl IntoIterator<Item = String>,
    ) -> (Health, Vec<String>) {
        if !connected {
            return (Health::Down, vec!["not connected".into()]);
        }
        let mut off = Vec::new();
        if let Some(ms) = self.latency_ms.filter(|ms| *ms > SLOW_MS) {
            off.push(format!("the daemon is slow to answer ({ms} ms)"));
        }
        match &self.status {
            None => off.push("waiting for the daemon's details".into()),
            Some(d) => {
                if d.upgrading {
                    off.push("the daemon is upgrading".into());
                }
                if d.protocol != PROTOCOL_VERSION {
                    off.push(format!(
                        "protocol {} ({client} speaks {PROTOCOL_VERSION})",
                        d.protocol
                    ));
                }
            }
        }
        off.extend(also);
        let health = if off.is_empty() {
            Health::Ok
        } else {
            Health::Warn
        };
        (health, off)
    }

    /// The details: `(label, value)`.
    pub fn rows(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if let Some(d) = &self.status {
            out.push(("Version", d.version.clone()));
            out.push(("Protocol", d.protocol.to_string()));
            out.push(("Pid", d.pid.to_string()));
            out.push(("Started", d.started.clone()));
            out.push(("Sessions", format!("{} loaded", d.sessions)));
            if let Some(b) = &d.binary {
                out.push(("Binary", b.display().to_string()));
            }
            if let Some(h) = &d.binary_hash {
                out.push(("Build", h.chars().take(12).collect()));
            }
            if let Some(from) = &d.upgraded_from {
                let v = from["version"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| from.to_string());
                out.push(("Upgraded from", v));
            }
        }
        if let Some(ms) = self.latency_ms {
            out.push(("Answers in", format!("{ms} ms")));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_light_says_what_is_off() {
        let mut d = Daemon::default();
        let health = |d: &Daemon, up| d.health(up, "this window", None);
        assert_eq!(health(&d, false).0, Health::Down);
        assert_eq!(health(&d, true).0, Health::Warn, "no details yet");
        d.status = Some(
            serde_json::from_value(serde_json::json!({
                "version": "1.0.0", "protocol": PROTOCOL_VERSION, "pid": 7,
                "started": "now", "sessions": 2, "home": "/h",
            }))
            .unwrap(),
        );
        d.latency_ms = Some(40);
        assert_eq!(health(&d, true), (Health::Ok, vec![]));
        let (light, why) = d.health(true, "this window", Some("a new build".to_owned()));
        assert_eq!((light, why.len()), (Health::Warn, 1));
        d.latency_ms = Some(SLOW_MS + 1);
        assert!(health(&d, true).1[0].contains("slow"));
        d.status.as_mut().unwrap().protocol = 99;
        assert!(health(&d, true).1[1].contains("this window speaks"));
        assert!(d.rows().contains(&("Sessions", "2 loaded".into())));
    }
}
