//! Credentials for PDH: secrets live in the OS keychain (macOS Keychain,
//! Linux kernel keyutils), keyed by the env var name a profile grants
//! (`ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY`, ...). Profiles keep naming env
//! vars; a session looks a granted name up in the client's env, then here,
//! then in its own process env. Values never go to the log (the session
//! registers every resolved value with the redactor).
//!
//! Also: provider presets for `pdh auth add <provider>`, a names-only index
//! (`$PDH_HOME/credentials.json`, since keychains don't list by service
//! portably), and temporary AWS credentials from the standard chain (env,
//! profile files, SSO cache, `credential_process`, IMDS) for Bedrock.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// The keychain service every PDH secret is stored under.
pub const SERVICE: &str = "pdh";

#[derive(Debug, thiserror::Error)]
pub enum CredentialsError {
    #[error("keychain: {0}")]
    Store(String),
    #[error("{0} is not a valid env var name (use A-Z, 0-9 and _)")]
    BadName(String),
    #[error("aws: {0}")]
    Aws(String),
    #[error("{0}")]
    Io(String),
}

type Result<T> = std::result::Result<T, CredentialsError>;

/// Where secrets are kept.
pub trait SecretStore: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<String>>;
    fn set(&self, name: &str, value: &str) -> Result<()>;
    /// Returns whether there was a secret to delete.
    fn delete(&self, name: &str) -> Result<bool>;
}

/// The OS keychain.
pub struct Keychain {
    store: Arc<keyring_core::CredentialStore>,
}

impl Keychain {
    pub fn new() -> Result<Self> {
        #[cfg(target_os = "macos")]
        let store: Arc<keyring_core::CredentialStore> =
            apple_native_keyring_store::keychain::Store::new()
                .map_err(|e| CredentialsError::Store(e.to_string()))?;
        #[cfg(target_os = "linux")]
        let store: Arc<keyring_core::CredentialStore> = linux_keyutils_keyring_store::Store::new()
            .map_err(|e| CredentialsError::Store(e.to_string()))?;
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        return Err(CredentialsError::Store(
            "no keychain support on this platform".into(),
        ));
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Ok(Self { store })
    }

    fn entry(&self, name: &str) -> Result<keyring_core::Entry> {
        self.store
            .build(SERVICE, name, None)
            .map_err(|e| CredentialsError::Store(e.to_string()))
    }
}

impl SecretStore for Keychain {
    fn get(&self, name: &str) -> Result<Option<String>> {
        match self.entry(name)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(CredentialsError::Store(e.to_string())),
        }
    }
    fn set(&self, name: &str, value: &str) -> Result<()> {
        let entry = self.entry(name)?;
        let Err(first) = entry.set_password(value) else {
            return Ok(());
        };
        // An item this build can't update (one an older build or another
        // tool made shows up as "already exists"): replace it.
        if !first.to_string().contains("already exists") {
            return Err(CredentialsError::Store(first.to_string()));
        }
        let _ = entry.delete_credential();
        entry.set_password(value).map_err(|_| {
            CredentialsError::Store(format!(
                "{name} is already in your login keychain and this build can't replace it. \
                 Delete it (Keychain Access: the item `{SERVICE}` / `{name}`, or \
                 `security delete-generic-password -s {SERVICE} -a {name}`), then save again"
            ))
        })
    }
    fn delete(&self, name: &str) -> Result<bool> {
        match self.entry(name)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring_core::Error::NoEntry) => Ok(false),
            Err(e) => Err(CredentialsError::Store(e.to_string())),
        }
    }
}

/// An in-memory store (tests).
#[derive(Default)]
pub struct Memory(Mutex<BTreeMap<String, String>>);

impl SecretStore for Memory {
    fn get(&self, name: &str) -> Result<Option<String>> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned())
    }
    fn set(&self, name: &str, value: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name.to_owned(), value.to_owned());
        Ok(())
    }
    fn delete(&self, name: &str) -> Result<bool> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name)
            .is_some())
    }
}

/// A provider's credential: the env name profiles grant, and how to get one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    pub provider: &'static str,
    pub env: &'static str,
    pub help: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset {
        provider: "anthropic",
        env: "ANTHROPIC_API_KEY",
        help: "Console API key (console.anthropic.com > API keys)",
    },
    Preset {
        provider: "anthropic-oauth",
        env: "CLAUDE_CODE_OAUTH_TOKEN",
        help: "token from `claude setup-token`; in third-party harnesses it bills Extra Usage (since Apr 2026), not plan limits",
    },
    Preset {
        provider: "openrouter",
        env: "OPENROUTER_API_KEY",
        help: "openrouter.ai/settings/keys",
    },
    Preset {
        provider: "commandcode",
        env: "COMMAND_CODE_API_KEY",
        help: "Command Code Provider API key (plan with API access)",
    },
    Preset {
        provider: "bedrock-key-id",
        env: "AWS_ACCESS_KEY_ID",
        help: "AWS Bedrock: access key ID (or leave empty to use an AWS profile / SSO from ~/.aws)",
    },
    Preset {
        provider: "bedrock-secret",
        env: "AWS_SECRET_ACCESS_KEY",
        help: "AWS Bedrock: secret access key",
    },
    Preset {
        provider: "bedrock-session-token",
        env: "AWS_SESSION_TOKEN",
        help: "AWS Bedrock: session token (temporary credentials only)",
    },
    Preset {
        provider: "local",
        env: "LOCAL_API_KEY",
        help: "your local model server's key (when it runs with api-key on)",
    },
    Preset {
        provider: "openai",
        env: "OPENAI_API_KEY",
        help: "platform.openai.com/api-keys",
    },
    Preset {
        provider: "tavily",
        env: "TAVILY_API_KEY",
        help: "web.search primary provider",
    },
    Preset {
        provider: "exa",
        env: "EXA_API_KEY",
        help: "web.search secondary provider",
    },
    Preset {
        provider: "jina",
        env: "JINA_API_KEY",
        help: "web.fetch reader (optional)",
    },
    Preset {
        provider: "firecrawl",
        env: "FIRECRAWL_API_KEY",
        help: "web.fetch for JavaScript-heavy pages",
    },
    Preset {
        provider: "github",
        env: "GITHUB_PERSONAL_ACCESS_TOKEN",
        help: "GitHub MCP server",
    },
];

pub fn preset(provider: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.provider == provider)
}

/// The env name for `provider` (a preset name, or an env name itself).
pub fn env_name(provider_or_env: &str) -> Result<String> {
    if let Some(p) = preset(provider_or_env) {
        return Ok(p.env.to_owned());
    }
    valid_name(provider_or_env)?;
    Ok(provider_or_env.to_owned())
}

fn valid_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    if ok {
        Ok(())
    } else {
        Err(CredentialsError::BadName(name.to_owned()))
    }
}

/// A store plus the names-only index in `$PDH_HOME`.
#[derive(Clone)]
pub struct Credentials {
    store: Arc<dyn SecretStore>,
    index: PathBuf,
}

impl Credentials {
    pub fn new(store: Arc<dyn SecretStore>, home: &Path) -> Self {
        Self {
            store,
            index: home.join("credentials.json"),
        }
    }

    /// The OS keychain with the index under `home`.
    pub fn keychain(home: &Path) -> Result<Self> {
        Ok(Self::new(Arc::new(Keychain::new()?), home))
    }

    pub fn get(&self, name: &str) -> Result<Option<String>> {
        if valid_name(name).is_err() {
            return Ok(None);
        }
        self.store.get(name)
    }

    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        valid_name(name)?;
        if value.trim().is_empty() {
            return Err(CredentialsError::Io("empty secret".into()));
        }
        self.store.set(name, value.trim())?;
        let mut names = self.names();
        names.insert(name.to_owned());
        self.write_index(&names)
    }

    pub fn delete(&self, name: &str) -> Result<bool> {
        valid_name(name)?;
        let had = self.store.delete(name)?;
        let mut names = self.names();
        names.remove(name);
        self.write_index(&names)?;
        Ok(had)
    }

    /// Names stored through PDH (never values).
    pub fn names(&self) -> BTreeSet<String> {
        std::fs::read_to_string(&self.index)
            .ok()
            .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
            .unwrap_or_default()
            .into_iter()
            .collect()
    }

    fn write_index(&self, names: &BTreeSet<String>) -> Result<()> {
        if let Some(dir) = self.index.parent() {
            std::fs::create_dir_all(dir).map_err(|e| CredentialsError::Io(e.to_string()))?;
        }
        let list: Vec<&String> = names.iter().collect();
        let text =
            serde_json::to_string_pretty(&list).map_err(|e| CredentialsError::Io(e.to_string()))?;
        std::fs::write(&self.index, text)
            .map_err(|e| CredentialsError::Io(format!("{}: {e}", self.index.display())))
    }
}

/// Temporary AWS credentials.
#[derive(Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    /// Seconds since the Unix epoch.
    pub expires: Option<u64>,
    pub region: Option<String>,
}

impl std::fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("access_key_id", &self.access_key_id)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// Resolves AWS credentials with the standard provider chain.
pub async fn aws(profile: Option<&str>, region: Option<&str>) -> Result<AwsCredentials> {
    use aws_credential_types::provider::ProvideCredentials;
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
    if let Some(p) = profile.filter(|p| !p.is_empty()) {
        loader = loader.profile_name(p);
    }
    if let Some(r) = region.filter(|r| !r.is_empty()) {
        loader = loader.region(aws_config::Region::new(r.to_owned()));
    }
    let config = loader.load().await;
    let provider = config
        .credentials_provider()
        .ok_or_else(|| CredentialsError::Aws("no credential provider configured".into()))?;
    let c = provider
        .provide_credentials()
        .await
        .map_err(|e| CredentialsError::Aws(format!("{e}: {}", source_chain(&e))))?;
    Ok(AwsCredentials {
        access_key_id: c.access_key_id().to_owned(),
        secret_access_key: c.secret_access_key().to_owned(),
        session_token: c.session_token().map(str::to_owned),
        expires: c
            .expiry()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
        region: config.region().map(|r| r.to_string()),
    })
}

fn source_chain(e: &dyn std::error::Error) -> String {
    let mut out = Vec::new();
    let mut cur = e.source();
    while let Some(s) = cur {
        out.push(s.to_string());
        cur = s.source();
    }
    out.join(": ")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn store_index_and_names() {
        let home = tempfile::TempDir::new().unwrap();
        let c = Credentials::new(Arc::new(Memory::default()), home.path());
        assert_eq!(env_name("openrouter").unwrap(), "OPENROUTER_API_KEY");
        assert_eq!(env_name("MY_TOKEN").unwrap(), "MY_TOKEN");
        assert!(env_name("lower-case").is_err());
        c.set("OPENROUTER_API_KEY", " sk-or-test \n").unwrap();
        assert_eq!(
            c.get("OPENROUTER_API_KEY").unwrap().as_deref(),
            Some("sk-or-test")
        );
        assert_eq!(
            c.names().into_iter().collect::<Vec<_>>(),
            ["OPENROUTER_API_KEY"]
        );
        let index = std::fs::read_to_string(home.path().join("credentials.json")).unwrap();
        assert!(!index.contains("sk-or-test"), "the index holds names only");
        assert!(c.delete("OPENROUTER_API_KEY").unwrap());
        assert!(!c.delete("OPENROUTER_API_KEY").unwrap());
        assert!(c.names().is_empty() && c.get("OPENROUTER_API_KEY").unwrap().is_none());
        assert!(c.set("X", "  ").is_err());
    }

    #[tokio::test]
    #[allow(deprecated)]
    async fn aws_profile_files() {
        // A static profile through the real chain (no env, no network).
        let dir = tempfile::TempDir::new().unwrap();
        let creds = dir.path().join("credentials");
        std::fs::write(
            &creds,
            "[pdhtest]\naws_access_key_id = AKIDPDHTEST\naws_secret_access_key = secretpdhtest\n",
        )
        .unwrap();
        let config = dir.path().join("config");
        std::fs::write(&config, "[profile pdhtest]\nregion = eu-west-1\n").unwrap();
        let fs = aws_config::profile::profile_file::ProfileFiles::builder()
            .with_file(
                aws_config::profile::profile_file::ProfileFileKind::Credentials,
                &creds,
            )
            .with_file(
                aws_config::profile::profile_file::ProfileFileKind::Config,
                &config,
            )
            .build();
        use aws_credential_types::provider::ProvideCredentials;
        let provider = aws_config::profile::ProfileFileCredentialsProvider::builder()
            .profile_files(fs)
            .profile_name("pdhtest")
            .build();
        let c = provider.provide_credentials().await.unwrap();
        assert_eq!(c.access_key_id(), "AKIDPDHTEST");
    }
}
