use std::path::Path;
use std::sync::{PoisonError, RwLock};

use regex::{Captures, Regex};
use serde_json::Value;

/// Replaces secrets in event payloads before they are written.
///
/// Each secret becomes `[REDACTED:<kind>:<h>]`, where `h` is a keyed blake3
/// hash of the secret: equal secrets give equal markers (so replay can tell
/// whether a value changed) but short secrets cannot be guessed from the log.
pub struct Redactor {
    key: [u8; 32],
    patterns: Vec<Pattern>,
    known: RwLock<Vec<String>>,
}

struct Pattern {
    kind: String,
    regex: Regex,
    /// Capture group holding the secret (0 = whole match).
    group: usize,
}

/// Known values shorter than this are ignored: redacting them would mangle
/// ordinary text.
const MIN_KNOWN_LEN: usize = 8;

const MARKER_PREFIX: &str = "[REDACTED:";

/// Built-in patterns: `(kind, regex, secret group)`.
const BUILTIN: &[(&str, &str, usize)] = &[
    (
        "private_key",
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        0,
    ),
    (
        "env",
        r"(?im)^[ \t]*(?:export[ \t]+)?([A-Z0-9_]*(?:SECRET|TOKEN|PASSWORD|PASSWD|API_?KEY|PRIVATE|CREDENTIAL)[A-Z0-9_]*)[ \t]*[=:][ \t]*[\x22']?([^\s\x22'#]+)",
        2,
    ),
    ("anthropic_key", r"sk-ant-[A-Za-z0-9_\-]{20,}", 0),
    ("openrouter_key", r"sk-or-v1-[A-Za-z0-9]{20,}", 0),
    ("openai_key", r"sk-(?:proj-)?[A-Za-z0-9_\-]{20,}", 0),
    (
        "github_token",
        r"gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}",
        0,
    ),
    ("gitlab_token", r"glpat-[A-Za-z0-9_\-]{20,}", 0),
    ("slack_token", r"xox[abpr]-[A-Za-z0-9\-]{10,}", 0),
    ("aws_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", 0),
    ("google_key", r"AIza[0-9A-Za-z_\-]{35}", 0),
    (
        "jwt",
        r"eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}",
        0,
    ),
    (
        "bearer",
        r"(?i)\bbearer[ \t]+([A-Za-z0-9._\-~+/]{16,}=*)",
        1,
    ),
];

impl Redactor {
    /// A redactor with the built-in patterns, hashing markers with `key`.
    pub fn new(key: [u8; 32]) -> Self {
        let patterns = BUILTIN
            .iter()
            .filter_map(|(kind, re, group)| {
                Regex::new(re).ok().map(|regex| Pattern {
                    kind: (*kind).to_owned(),
                    regex,
                    group: *group,
                })
            })
            .collect();
        Self {
            key,
            patterns,
            known: RwLock::new(Vec::new()),
        }
    }

    /// Adds a pattern; `group` is the capture group holding the secret.
    pub fn with_pattern(
        mut self,
        kind: &str,
        regex: &str,
        group: usize,
    ) -> Result<Self, regex::Error> {
        self.patterns.push(Pattern {
            kind: kind.to_owned(),
            regex: Regex::new(regex)?,
            group,
        });
        Ok(self)
    }

    /// Registers a secret value (e.g. a granted API key) to redact verbatim
    /// wherever it appears. Values under 8 characters are ignored.
    pub fn add_known(&self, value: impl Into<String>) {
        let value = value.into();
        if value.len() < MIN_KNOWN_LEN {
            return;
        }
        let mut known = self.known.write().unwrap_or_else(PoisonError::into_inner);
        if !known.contains(&value) {
            known.push(value);
            // Longest first, so a secret containing another is replaced whole.
            known.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    pub fn marker(&self, kind: &str, secret: &str) -> String {
        let hash = blake3::keyed_hash(&self.key, secret.as_bytes());
        format!("{MARKER_PREFIX}{kind}:{}]", &hash.to_hex()[..12])
    }

    /// Redacts one string; `None` if nothing changed.
    pub fn redact_str(&self, text: &str) -> Option<String> {
        let mut out = std::borrow::Cow::Borrowed(text);
        for value in self
            .known
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
        {
            if out.contains(value.as_str()) {
                out = std::borrow::Cow::Owned(
                    out.replace(value.as_str(), &self.marker("known", value)),
                );
            }
        }
        for pattern in &self.patterns {
            if !pattern.regex.is_match(&out) {
                continue;
            }
            let replaced = pattern.regex.replace_all(&out, |caps: &Captures<'_>| {
                let whole = caps.get(0).map_or("", |m| m.as_str());
                let Some(secret) = caps.get(pattern.group) else {
                    return whole.to_owned();
                };
                if secret.as_str().starts_with(MARKER_PREFIX) {
                    return whole.to_owned();
                }
                let start = secret.start() - caps.get(0).map_or(0, |m| m.start());
                let end = start + secret.len();
                format!(
                    "{}{}{}",
                    &whole[..start],
                    self.marker(&pattern.kind, secret.as_str()),
                    &whole[end..]
                )
            });
            if let std::borrow::Cow::Owned(s) = replaced {
                out = std::borrow::Cow::Owned(s);
            }
        }
        match out {
            std::borrow::Cow::Owned(s) if s != text => Some(s),
            _ => None,
        }
    }

    /// Redacts every string in `value`; returns how many were changed.
    pub fn redact_value(&self, value: &mut Value) -> usize {
        match value {
            Value::String(s) => match self.redact_str(s) {
                Some(redacted) => {
                    *s = redacted;
                    1
                }
                None => 0,
            },
            Value::Array(items) => items.iter_mut().map(|v| self.redact_value(v)).sum(),
            Value::Object(map) => map.values_mut().map(|v| self.redact_value(v)).sum(),
            _ => 0,
        }
    }
}

/// Reads the marker key at `path`, creating a random one (mode 0600) if
/// there is none.
pub fn load_or_create_key(path: &Path) -> std::io::Result<[u8; 32]> {
    if let Ok(bytes) = std::fs::read(path)
        && let Ok(key) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return Ok(key);
    }
    let mut key = [0u8; 32];
    let seed = uuid::Uuid::new_v4();
    let more = uuid::Uuid::new_v4();
    key[..16].copy_from_slice(seed.as_bytes());
    key[16..].copy_from_slice(more.as_bytes());
    let key = *blake3::hash(&key).as_bytes();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(key)
}
