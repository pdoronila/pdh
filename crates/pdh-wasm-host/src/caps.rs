use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;

use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder};

use crate::{Capabilities, LoadError};

/// Capabilities resolved against the host and the profile: what a plugin's
/// WASI context will actually be allowed to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grants {
    /// Host workspace preopened as `/workspace`, if granted.
    pub workspace: Option<(PathBuf, FsPerms)>,
    pub net: Vec<NetRule>,
    /// Outgoing HTTP is refused to non-public addresses: the manifest's
    /// `net_public_only`, unless the profile granted `private_net`.
    pub net_public_only: bool,
    /// Environment variables passed to the guest (names only in `Debug`).
    pub env: Vec<EnvVar>,
    /// Allows calls to `exec@*` / `sandbox@*` services (see ADR 0003).
    pub exec: bool,
    /// Host directories preopened read-only as `/dirs/0`, `/dirs/1`, ...
    /// (the profile's `dirs`, allowed by `fs = ["dirs:ro"]`). Missing ones
    /// are skipped, leaving a gap; each is its own preopen, so guests probe
    /// the indices (`/dirs` itself cannot be listed).
    pub dirs: Vec<PathBuf>,
    /// The plugin's own writable folder, preopened as `/data` (allowed by
    /// `fs = ["data:rw"]`; the daemon picks the folder).
    pub data: Option<PathBuf>,
    /// Allows `read-log` (the session's events; ADR 0015).
    pub log: bool,
}

/// An environment variable granted to a guest. `Debug` hides the value.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvVar {
    pub name: String,
    value: String,
}

impl std::fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EnvVar({})", self.name)
    }
}

/// One allowed destination. `None` fields match anything. `host` matches
/// HTTP authorities by name; `ip` matches socket addresses. A `host` with
/// `*` (`192.168.*`, `*.local`) is a pattern: it matches names, and IP
/// addresses written out (`192.168.1.227`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetRule {
    pub host: Option<String>,
    pub ip: Option<IpAddr>,
    pub port: Option<u16>,
}

impl NetRule {
    fn matches_addr(&self, addr: SocketAddr) -> bool {
        let ip_ok = match (&self.host, self.ip) {
            (None, None) => true,
            (_, Some(ip)) => ip == addr.ip(),
            (Some(p), None) => p.contains('*') && glob_match(p, &addr.ip().to_string()),
        };
        ip_ok && self.port.is_none_or(|p| p == addr.port())
    }

    pub(crate) fn matches_authority(&self, host: &str, port: u16) -> bool {
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let host_ok = match (&self.host, self.ip) {
            (None, None) => true,
            (Some(name), _) if *name == host => true,
            (Some(p), None) if p.contains('*') => glob_match(p, &host),
            (_, Some(ip)) => host.parse::<IpAddr>().is_ok_and(|h| h == ip),
            _ => false,
        };
        host_ok && self.port.is_none_or(|p| p == port)
    }
}

impl Grants {
    /// Validates `[capabilities]` and the profile's env grant against it.
    /// Host names in `net` are resolved now, best effort.
    pub fn resolve(
        caps: &Capabilities,
        workspace: &std::path::Path,
        env: &[String],
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self, LoadError> {
        Self::resolve_with_dirs(caps, workspace, env, values, &[])
    }

    /// [`Grants::resolve`], plus the profile's read-only `dirs`, which the
    /// manifest must allow with `fs = ["dirs:ro"]`.
    pub fn resolve_with_dirs(
        caps: &Capabilities,
        workspace: &std::path::Path,
        env: &[String],
        values: &std::collections::BTreeMap<String, String>,
        dirs: &[PathBuf],
    ) -> Result<Self, LoadError> {
        let mut grant_ws = None;
        let mut dirs_allowed = false;
        for entry in &caps.fs {
            let perms = match entry.as_str() {
                "workspace:ro" => FsPerms::ReadOnly,
                "workspace:rw" => FsPerms::ReadWrite,
                "dirs:ro" => {
                    dirs_allowed = true;
                    continue;
                }
                // Granted by [`Grants::with_data`].
                "data:rw" => continue,
                _ => return Err(LoadError::Capability(entry.clone())),
            };
            // rw wins if both are listed.
            if grant_ws != Some(FsPerms::ReadWrite) {
                grant_ws = Some(perms);
            }
        }
        let mut net = Vec::new();
        for entry in &caps.net {
            net.extend(parse_net(entry)?);
        }
        let mut granted = Vec::new();
        for name in env {
            if !caps.env.iter().any(|pattern| glob_match(pattern, name)) {
                return Err(LoadError::Capability(format!(
                    "env {name} (not allowed by the manifest)"
                )));
            }
            if let Some(value) = values
                .get(name)
                .cloned()
                .or_else(|| std::env::var(name).ok())
            {
                granted.push(EnvVar {
                    name: name.clone(),
                    value,
                });
            }
        }
        if !dirs.is_empty() && !dirs_allowed {
            return Err(LoadError::Capability(
                "dirs (the manifest does not allow fs \"dirs:ro\")".into(),
            ));
        }
        Ok(Self {
            workspace: grant_ws.map(|perms| (workspace.to_owned(), perms)),
            net,
            net_public_only: caps.net_public_only,
            env: granted,
            exec: caps.exec,
            dirs: dirs.to_vec(),
            data: None,
            log: caps.log,
        })
    }

    /// Grants `data` as the plugin's writable `/data`, which the manifest
    /// must allow with `fs = ["data:rw"]`. Without a folder there is no
    /// `/data`.
    pub fn with_data(
        mut self,
        caps: &Capabilities,
        data: Option<&std::path::Path>,
    ) -> Result<Self, LoadError> {
        let allowed = caps.fs.iter().any(|f| f == "data:rw");
        match data {
            Some(_) if !allowed => Err(LoadError::Capability(
                "data (the manifest does not allow fs \"data:rw\")".into(),
            )),
            Some(dir) => {
                self.data = Some(dir.to_owned());
                Ok(self)
            }
            None => Ok(self),
        }
    }

    /// The profile's `private_net` grant: switches `net_public_only` off.
    pub fn with_private_net(mut self, caps: &Capabilities, private_net: bool) -> Self {
        self.net_public_only = caps.net_public_only && !private_net;
        self
    }

    pub(crate) fn wasi_ctx(&self) -> Result<WasiCtx, LoadError> {
        let mut builder = WasiCtxBuilder::new();
        if let Some((dir, perms)) = &self.workspace {
            builder
                .preopened_dir(dir, "/workspace", *perms)
                .map_err(|e| LoadError::Engine(format!("preopening {}: {e:#}", dir.display())))?;
        }
        for (i, dir) in self.dirs.iter().enumerate().filter(|(_, d)| d.is_dir()) {
            builder
                .preopened_dir(dir, format!("/dirs/{i}"), FsPerms::ReadOnly)
                .map_err(|e| LoadError::Engine(format!("preopening {}: {e:#}", dir.display())))?;
        }
        if let Some(dir) = &self.data {
            std::fs::create_dir_all(dir)
                .map_err(|e| LoadError::Engine(format!("creating {}: {e}", dir.display())))?;
            builder
                .preopened_dir(dir, "/data", FsPerms::ReadWrite)
                .map_err(|e| LoadError::Engine(format!("preopening {}: {e:#}", dir.display())))?;
        }
        for var in &self.env {
            builder.env(&var.name, &var.value);
        }
        if !self.net.is_empty() {
            let rules = Arc::new(self.net.clone());
            builder
                .allow_tcp(true)
                .allow_udp(true)
                .allow_ip_name_lookup(true)
                .socket_addr_check(move |addr, _use| {
                    let allowed = rules.iter().any(|r| r.matches_addr(addr));
                    Box::pin(async move { allowed })
                });
        }
        Ok(builder.build())
    }
}

/// `*` matches any run of characters; everything else is literal.
pub(crate) fn glob_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let (first, rest) = (parts[0], &parts[1..]);
    let Some(mut remaining) = text.strip_prefix(first) else {
        return false;
    };
    let Some((last, middle)) = rest.split_last() else {
        return remaining.is_empty();
    };
    for part in middle {
        match remaining.find(part) {
            Some(i) => remaining = &remaining[i + part.len()..],
            None => return false,
        }
    }
    remaining.ends_with(last)
}

fn parse_net(entry: &str) -> Result<Vec<NetRule>, LoadError> {
    let bad = || LoadError::Capability(entry.to_owned());
    let (host, port) = entry.rsplit_once(':').ok_or_else(bad)?;
    let port = match port {
        "*" => None,
        p => Some(p.parse::<u16>().map_err(|_| bad())?),
    };
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host == "*" {
        return Ok(vec![NetRule {
            host: None,
            ip: None,
            port,
        }]);
    }
    if host.is_empty() {
        return Err(bad());
    }
    if host.contains('*') {
        return Ok(vec![NetRule {
            host: Some(host),
            ip: None,
            port,
        }]);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![NetRule {
            host: Some(host),
            ip: Some(ip),
            port,
        }]);
    }
    // The name rule covers HTTP; resolved addresses cover raw sockets.
    let mut rules = vec![NetRule {
        host: Some(host.clone()),
        ip: None,
        port,
    }];
    if let Ok(addrs) = (host.as_str(), port.unwrap_or(0)).to_socket_addrs() {
        rules.extend(addrs.map(|a| NetRule {
            host: None,
            ip: Some(a.ip()),
            port,
        }));
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::glob_match;

    #[test]
    fn net_patterns_match_names_and_written_out_addresses() {
        let rules = |e: &str| super::parse_net(e).unwrap();
        let lan = &rules("192.168.*:*")[0];
        assert!(lan.matches_authority("192.168.1.227", 8080));
        assert!(lan.matches_addr("192.168.1.227:8080".parse().unwrap()));
        assert!(!lan.matches_authority("10.0.0.1", 8080));
        assert!(!lan.matches_addr("1.192.168.4:80".parse().unwrap()));
        let local = &rules("*.local:*")[0];
        assert!(local.matches_authority("basalt.local", 8080));
        assert!(!local.matches_authority("basalt.example", 8080));
        let exact = &rules("example.com:443")[0];
        assert!(!exact.matches_authority("api.example.com", 443));
    }

    #[test]
    fn globs() {
        assert!(glob_match("*_API_KEY", "DEEPSEEK_API_KEY"));
        assert!(glob_match("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY"));
        assert!(glob_match("A*B*C", "AxxBxxC"));
        assert!(!glob_match("*_API_KEY", "HOME"));
        assert!(!glob_match("ANTHROPIC_*", "XANTHROPIC_KEY"));
        assert!(glob_match("*", "anything"));
    }
}
