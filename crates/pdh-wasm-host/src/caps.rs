use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;

use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxBuilder};

use crate::{Capabilities, LoadError};

/// Capabilities resolved against the host: what a plugin's WASI context
/// will actually be allowed to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grants {
    /// Host workspace preopened as `/workspace`, if granted.
    pub workspace: Option<(PathBuf, FsPerms)>,
    pub net: Vec<NetRule>,
    /// Recorded, not enforced by WASI (see ADR 0002).
    pub exec: bool,
}

/// One allowed socket address pattern. `None` matches anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetRule {
    pub ip: Option<IpAddr>,
    pub port: Option<u16>,
}

impl NetRule {
    fn matches(&self, addr: SocketAddr) -> bool {
        self.ip.is_none_or(|ip| ip == addr.ip()) && self.port.is_none_or(|p| p == addr.port())
    }
}

impl Grants {
    /// Validates `[capabilities]`. Host names in `net` are resolved now, once.
    pub fn resolve(caps: &Capabilities, workspace: &std::path::Path) -> Result<Self, LoadError> {
        let mut grant_ws = None;
        for entry in &caps.fs {
            let perms = match entry.as_str() {
                "workspace:ro" => FsPerms::ReadOnly,
                "workspace:rw" => FsPerms::ReadWrite,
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
        Ok(Self {
            workspace: grant_ws.map(|perms| (workspace.to_owned(), perms)),
            net,
            exec: caps.exec,
        })
    }

    pub(crate) fn wasi_ctx(&self) -> Result<WasiCtx, LoadError> {
        let mut builder = WasiCtxBuilder::new();
        if let Some((dir, perms)) = &self.workspace {
            builder
                .preopened_dir(dir, "/workspace", *perms)
                .map_err(|e| LoadError::Engine(format!("preopening {}: {e:#}", dir.display())))?;
        }
        if !self.net.is_empty() {
            let rules = Arc::new(self.net.clone());
            builder
                .allow_tcp(true)
                .allow_udp(true)
                .allow_ip_name_lookup(true)
                .socket_addr_check(move |addr, _use| {
                    let allowed = rules.iter().any(|r| r.matches(addr));
                    Box::pin(async move { allowed })
                });
        }
        Ok(builder.build())
    }
}

fn parse_net(entry: &str) -> Result<Vec<NetRule>, LoadError> {
    let bad = || LoadError::Capability(entry.to_owned());
    let (host, port) = entry.rsplit_once(':').ok_or_else(bad)?;
    let port = match port {
        "*" => None,
        p => Some(p.parse::<u16>().map_err(|_| bad())?),
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host == "*" {
        return Ok(vec![NetRule { ip: None, port }]);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![NetRule { ip: Some(ip), port }]);
    }
    let addrs = (host, port.unwrap_or(0))
        .to_socket_addrs()
        .map_err(|_| bad())?;
    Ok(addrs
        .map(|a| NetRule {
            ip: Some(a.ip()),
            port,
        })
        .collect())
}
