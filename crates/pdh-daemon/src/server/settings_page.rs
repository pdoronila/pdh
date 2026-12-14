//! The Settings page's methods (ADR 0024): `settings.get` builds the page;
//! the others change `$PDH_HOME/settings.toml` (or the keychain) and answer
//! the page again. Secret values are written, never read back: the page
//! says whether each key is stored.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use pdh_client::pdh_protocol as proto;

use pdh_kernel::BoxFuture;

use super::sessions::Sessions;
use crate::DaemonError;
use crate::settings_views::sections::{Change, SettingsHost};
use crate::user_settings::UserSettings;

/// Slots every session needs: Settings will not switch them off.
pub const REQUIRED: [&str; 9] = [
    "model",
    "policy",
    "loop",
    "registry",
    "session",
    "exec",
    "prompt",
    "prompt-base",
    "credentials",
];

/// The credential presets that belong to web search and fetch.
pub const WEB_PRESETS: [&str; 4] = ["tavily", "exa", "jina", "firecrawl"];

impl Sessions {
    /// Where each Settings provider listens, from the saved settings.
    fn endpoints(s: &UserSettings) -> crate::keys::Endpoints {
        crate::keys::Endpoints {
            local: s.local.base_url.clone(),
            local_anthropic: s.local_anthropic.base_url.clone(),
            custom: s
                .custom_providers
                .iter()
                .map(|c| (c.slug(), c.base_url.clone()))
                .collect(),
            ..Default::default()
        }
    }

    fn user_settings(&self) -> Result<UserSettings, DaemonError> {
        // Strict: the page writes the file back, so defaulting here would
        // overwrite a settings.toml that only failed to parse.
        UserSettings::load(&self.config.home)
    }

    /// A key's value from the keychain, else the daemon's env (for tests
    /// and the Test button; never sent to a client).
    pub(crate) fn key(&self, name: &str) -> Option<String> {
        self.config
            .credentials
            .as_ref()
            .and_then(|c| c.get(name).ok().flatten())
            .or_else(|| std::env::var(name).ok().filter(|v| !v.is_empty()))
    }

    /// Whether a key exists, without reading it.
    fn has_key(&self, name: &str) -> bool {
        let saved = self.config.credentials.as_ref().map(|c| c.has(name));
        matches!(saved, Some(Ok(true))) || std::env::var(name).is_ok_and(|v| !v.is_empty())
    }

    /// `settings.get`: what settings.toml and the keychain say. Quick to
    /// read: what isn't (the agent CLIs, codemax's handbacks) only the
    /// Settings sections ask for.
    pub fn settings_get(&self) -> Result<Value, DaemonError> {
        self.settings_page(|env| self.has_key(env))
    }

    /// The page; `has_key` says whether a key this home has no record of
    /// saving exists all the same.
    fn settings_page(&self, has_key: impl Fn(&str) -> bool) -> Result<Value, DaemonError> {
        let s = self.user_settings()?;
        let home = &self.config.home;
        let stored = self
            .config
            .credentials
            .as_ref()
            .map(pdh_credentials::Credentials::names)
            .unwrap_or_default();
        // A no-web build leaves the web providers' keys out.
        let shown = |provider: &str| crate::WEB_ENABLED || !WEB_PRESETS.contains(&provider);
        let credentials: Vec<Value> = pdh_credentials::PRESETS
            .iter()
            .filter(|p| shown(p.provider))
            .map(|p| {
                json!({ "provider": p.provider, "env": p.env, "help": p.help,
                        "stored": stored.contains(p.env),
                        "in_env": std::env::var(p.env).is_ok_and(|v| !v.is_empty()) })
            })
            .collect();
        let custom: Vec<&String> = stored
            .iter()
            .filter(|n| !pdh_credentials::PRESETS.iter().any(|p| p.env == n.as_str()))
            .filter(|n| !s.custom_providers.iter().any(|c| c.env() == n.as_str()))
            .collect();
        let custom_providers: Vec<Value> = s
            .custom_providers
            .iter()
            .map(|c| {
                let env = c.env();
                json!({ "name": c.name, "slot": c.slug(), "profile_slot": c.slot(), "base_url": c.base_url, "env": env,
                        "models": c.models, "context_window": c.context_window,
                        "stored": stored.contains(&env) || has_key(&env) })
            })
            .collect();
        let providers: Vec<Value> = crate::keys::PROVIDERS
            .iter()
            .map(|(id, title, env)| {
                json!({ "id": id, "title": title, "env": env,
                        "stored": stored.contains(*env) || has_key(env) })
            })
            .collect();
        let profile = default_profile_path(home, &s);
        let plugins = match &profile {
            Some(p) => plugins_of(p, home, &s),
            None => Vec::new(),
        };
        let patches = patches_of(home, profile.as_deref(), &s);
        let profiles: Vec<String> = crate::profile::list(home, None)
            .into_iter()
            .map(|p| p.name)
            .collect();
        let claude_clis: Vec<Value> = s
            .claude_clis
            .iter()
            .map(|c| {
                let mut row = json!(c);
                row["slug"] = json!(c.slug());
                row["slot"] = json!(c.slot());
                row
            })
            .collect();
        Ok(json!({
            "providers": providers,
            "custom_providers": custom_providers,
            "claude_clis": claude_clis,
            "web": if crate::WEB_ENABLED { json!(s.web != Some(false)) } else { json!("compiled-out") },
            "credentials": credentials,
            "custom_credentials": custom,
            "keychain": self.config.credentials.is_some(),
            "plugins": plugins,
            "patches": patches,
            "budgets": s.budgets(),
            "models": s.models,
            "context_limits": s.context_limits,
            // plugins/compactor MAX_CONTEXT_TOKENS
            "context_limit_default": 512_000,
            "codemax": s.codemax.page(),
            "general": { "default_profile": s.default_profile.clone().unwrap_or_else(|| "coding".into()),
                         "default_mode": s.default_mode.clone().unwrap_or_else(|| "ask".into()),
                         "code_mode": s.code_mode,
                         "automation_auto_merge": s.automation_auto_merge,
                         "auto_update": s.auto_update != Some(false),
                         "archive_after_days": s.archive_after_days.unwrap_or(super::archive::DEFAULT_AFTER_DAYS),
                         "agent_step_limit": s.agent_step_limit,
                         "profiles": profiles, "clis": s.clis, "local": s.local,
                         "local_anthropic": s.local_anthropic },
            "file": crate::user_settings::path(home),
            "update": self.update_status(),
            "update_enabled": crate::update::enabled(),
        }))
    }

    pub async fn settings_credential(
        &self,
        name: &str,
        value: Option<String>,
    ) -> Result<Value, DaemonError> {
        let creds = self.config.credentials.as_ref().ok_or_else(|| {
            DaemonError::Profile(
                "this daemon has no keychain (started with credentials off)".into(),
            )
        })?;
        let env =
            pdh_credentials::env_name(name).map_err(|e| DaemonError::Profile(e.to_string()))?;
        match value.filter(|v| !v.trim().is_empty()) {
            Some(v) => creds
                .set(&env, v.trim())
                .map_err(|e| DaemonError::Profile(e.to_string()))?,
            None => {
                creds
                    .delete(&env)
                    .map_err(|e| DaemonError::Profile(e.to_string()))?;
            }
        }
        self.settings_get()
    }

    pub async fn settings_plugin(&self, slot: &str, enabled: bool) -> Result<Value, DaemonError> {
        self.save_plugin(slot, enabled)?;
        self.settings_get()
    }

    fn save_plugin(&self, slot: &str, enabled: bool) -> Result<(), DaemonError> {
        if !enabled && REQUIRED.contains(&slot) {
            return Err(DaemonError::Profile(format!(
                "{slot} is needed by every session; it can't be switched off"
            )));
        }
        let mut s = self.user_settings()?;
        s.set_plugin(slot, enabled);
        s.save(&self.config.home)?;
        Ok(())
    }

    pub async fn settings_patch(&self, name: &str, on: bool) -> Result<Value, DaemonError> {
        self.save_patch(name, on).await?;
        self.settings_get()
    }

    async fn save_patch(&self, name: &str, on: bool) -> Result<(), DaemonError> {
        let mut s = self.user_settings()?;
        s.set_patch(name, on);
        s.save(&self.config.home)?;
        // The global host's task list follows the factory patch (ADR 0038).
        self.refresh_global().await;
        Ok(())
    }

    pub async fn settings_budgets(&self, budgets: &Value) -> Result<Value, DaemonError> {
        self.save_budgets(budgets)?;
        self.settings_get()
    }

    fn save_budgets(&self, budgets: &Value) -> Result<(), DaemonError> {
        let mut s = self.user_settings()?;
        s.set_budgets(budgets);
        s.save(&self.config.home)
    }

    pub async fn settings_general(&self, general: &Value) -> Result<Value, DaemonError> {
        self.save_general(general).await?;
        // Only the mode (the header's Shift-Tab): a short answer, not
        // the whole page.
        if let Some(mode) = general["default_mode"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            && general.as_object().is_some_and(|o| o.len() == 1)
        {
            return Ok(json!({ "default_mode": mode.trim() }));
        }
        self.settings_get()
    }

    async fn save_general(&self, general: &Value) -> Result<(), DaemonError> {
        let mut s = self.user_settings()?;
        let text = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        if let Some(p) = general.get("default_profile") {
            s.default_profile = text(p);
        }
        if let Some(limit) = general.get("agent_step_limit") {
            s.set_agent_step_limit(limit)?;
        }
        // The header's mode for every session: the default for new ones,
        // and every loaded one switches (now, or when its turn ends).
        let mut apply_mode = None;
        if let Some(m) = general.get("default_mode") {
            match text(m).as_deref() {
                Some(mode @ ("ask" | "auto")) => {
                    s.default_mode = Some(mode.to_owned());
                    apply_mode = Some(mode.to_owned());
                }
                None => s.default_mode = None,
                Some(other) => {
                    return Err(DaemonError::Profile(format!(
                        "default_mode is ask or auto, not {other:?} (plan is per session)"
                    )));
                }
            }
        }
        if let Some(aws) = general.get("aws") {
            if let Some(r) = aws.get("region") {
                s.aws.region = text(r);
            }
            if let Some(p) = aws.get("profile") {
                s.aws.profile = text(p);
            }
        }
        if let Some(limits) = general.get("context_limits") {
            s.set_context_limits(limits)?;
        }
        let mut sweep = false;
        if let Some(days) = general.get("archive_after_days") {
            s.archive_after_days = match days {
                Value::Null => None,
                d => Some(
                    d.as_u64()
                        .and_then(|d| u32::try_from(d).ok())
                        .ok_or_else(|| {
                            DaemonError::Profile(format!(
                                "archive_after_days is a number of days (0 never), not {d}"
                            ))
                        })?,
                ),
            };
            sweep = true;
        }
        if let Some(on) = general.get("code_mode") {
            s.code_mode = on.as_bool().ok_or_else(|| {
                DaemonError::Profile(format!("code_mode is true or false, not {on}"))
            })?;
        }
        if let Some(on) = general.get("automation_auto_merge") {
            s.automation_auto_merge = on.as_bool().ok_or_else(|| {
                DaemonError::Profile(format!("automation_auto_merge is true or false, not {on}"))
            })?;
        }
        if let Some(on) = general.get("auto_update") {
            let on = on.as_bool().ok_or_else(|| {
                DaemonError::Profile(format!("auto_update is true or false, not {on}"))
            })?;
            s.auto_update = if on { None } else { Some(false) };
        }
        let codemax_changed = match general.get("codemax") {
            Some(c) => {
                let before = s.codemax.clone();
                s.codemax.set(c)?;
                s.codemax != before
            }
            None => false,
        };
        if let Some(l) = general.get("local") {
            // Fields left out keep what was saved; an empty one clears it.
            let mut local = s.local.clone();
            if let Some(v) = l.get("base_url") {
                local.base_url = text(v);
            }
            if let Some(v) = l.get("model") {
                local.model = text(v);
            }
            if let Some(v) = l.get("context_window") {
                local.context_window = v.as_u64().or_else(|| {
                    v.as_str()
                        .and_then(|c| c.trim().replace(['_', ','], "").parse().ok())
                });
            }
            let plugin = std::path::absolute("plugins-dist/model-openai-compat")
                .map_err(|e| DaemonError::Profile(e.to_string()))?;
            s.set_local(local, &plugin);
        }
        if let Some(l) = general.get("local_anthropic") {
            let mut local = s.local_anthropic.clone();
            if let Some(v) = l.get("base_url") {
                local.base_url = text(v);
            }
            if let Some(v) = l.get("model") {
                local.model = text(v);
            }
            if let Some(v) = l.get("context_window") {
                local.context_window = v.as_u64().or_else(|| {
                    v.as_str()
                        .and_then(|c| c.trim().replace(['_', ','], "").parse().ok())
                });
            }
            let plugin = std::path::absolute("plugins-dist/model-anthropic")
                .map_err(|e| DaemonError::Profile(e.to_string()))?;
            s.set_local_anthropic(local, &plugin);
        }
        if let Some(on) = general.get("web") {
            if !crate::WEB_ENABLED {
                return Err(DaemonError::Profile(
                    "this build of PDH has no web search or fetch".into(),
                ));
            }
            s.set_web(
                on.as_bool().ok_or_else(|| {
                    DaemonError::Profile(format!("web is true or false, not {on}"))
                })?,
            );
        }
        if let Some(list) = general.get("claude_clis") {
            let clis: Vec<crate::user_settings::ClaudeCli> =
                serde_json::from_value(list.clone())
                    .map_err(|e| DaemonError::Profile(format!("claude_clis: {e}")))?;
            let plugin = std::path::absolute("plugins-dist/model-claude-sdk")
                .map_err(|e| DaemonError::Profile(e.to_string()))?;
            s.set_claude_clis(clis, &plugin)?;
        }
        if let Some(clis) = general.get("clis").and_then(Value::as_object) {
            for (name, cmd) in clis {
                let cmd: Vec<String> = match cmd {
                    Value::String(c) => c.split_whitespace().map(str::to_owned).collect(),
                    Value::Array(a) => a
                        .iter()
                        .filter_map(|x| x.as_str().map(str::to_owned))
                        .collect(),
                    _ => Vec::new(),
                };
                if cmd.is_empty() {
                    s.clis.remove(name);
                } else {
                    s.clis.insert(name.clone(), cmd);
                }
            }
        }
        s.save(&self.config.home)?;
        if sweep {
            self.archive_expired(self.archive_after_days()).await;
        }
        // Codemax sessions pick the change up now, or when their turn ends
        // (ADR 0029 decision 7).
        if codemax_changed {
            for running in self.loaded().await {
                if !self.is_global(&running.id) {
                    running.refresh_codemax(&self.config.home).await;
                }
            }
        }
        if let Some(mode) = apply_mode {
            for running in self.loaded().await {
                if !self.is_global(&running.id) {
                    running.set_mode(&self.config.home, &mode).await;
                }
            }
        }
        Ok(())
    }

    pub async fn settings_check(&self, cli: &str) -> Result<Value, DaemonError> {
        let s = self.user_settings()?;
        let c = crate::clis::CLIS
            .iter()
            .find(|c| c.name == cli)
            .ok_or_else(|| DaemonError::Profile(format!("no CLI {cli}")))?;
        Ok(crate::clis::probe(c, s.clis.get(cli).map(Vec::as_slice)).await)
    }

    /// Every model `provider` reaches, each with whether the pickers show it.
    pub async fn settings_models(&self, provider: &str) -> Result<Value, DaemonError> {
        let s = self.user_settings()?;
        let listed = crate::keys::list(provider, |name| self.key(name), &Self::endpoints(&s)).await;
        Ok(models_page(provider, listed, &s))
    }

    pub async fn settings_pick(&self, ids: &[String], on: bool) -> Result<Value, DaemonError> {
        self.save_pick(ids, on)?;
        self.settings_get()
    }

    fn save_pick(&self, ids: &[String], on: bool) -> Result<(), DaemonError> {
        let mut s = self.user_settings()?;
        s.pick(ids, on);
        s.save(&self.config.home)?;
        Ok(())
    }

    pub async fn settings_test(&self, provider: &str) -> Result<Value, DaemonError> {
        let s = self.user_settings()?;
        // A custom Claude CLI: one short turn through `claude -p`.
        if let Some(slug) = provider.strip_prefix("claude-cli:") {
            let Some(cli) = s.claude_clis.iter().find(|c| c.slug() == slug) else {
                return Ok(json!({ "ok": false, "error": format!("no Claude CLI {slug}") }));
            };
            let bin = s
                .clis
                .get("claude")
                .and_then(|c| c.first())
                .map_or("claude", String::as_str);
            return Ok(crate::clis::try_claude_cli(cli, bin).await);
        }
        Ok(crate::keys::test(provider, |name| self.key(name), &Self::endpoints(&s)).await)
    }

    /// `settings.custom_provider`: adds, updates or removes a custom
    /// provider (matched by its slot, the slug of its name); its key goes
    /// to or leaves the keychain.
    pub async fn settings_custom_provider(
        &self,
        req: proto::SettingsCustomProvider,
    ) -> Result<Value, DaemonError> {
        use crate::user_settings::{CustomModel, CustomProvider, slug};
        let mut s = self.user_settings()?;
        let slot = slug(&req.name);
        let env = crate::user_settings::custom_env(&slot);
        let mut list = s.custom_providers.clone();
        let existing = list.iter().position(|c| c.slug() == slot);
        if req.remove {
            let Some(i) = existing else {
                return Err(DaemonError::Profile(format!(
                    "no custom provider {:?}",
                    req.name
                )));
            };
            list.remove(i);
        } else {
            let models = req
                .models
                .iter()
                .filter_map(|m| {
                    let id = m["id"].as_str()?.trim().to_owned();
                    let name = m["name"]
                        .as_str()
                        .map(|n| n.trim().to_owned())
                        .unwrap_or_default();
                    (!id.is_empty()).then_some(CustomModel {
                        name: if name.is_empty() { id.clone() } else { name },
                        id,
                    })
                })
                .collect();
            let provider = CustomProvider {
                name: req.name.trim().to_owned(),
                base_url: req.base_url.trim().to_owned(),
                models,
                context_window: req.context_window,
            };
            match existing {
                Some(i) => list[i] = provider,
                None => list.push(provider),
            }
        }
        let plugin = std::path::absolute("plugins-dist/model-anthropic")
            .map_err(|e| DaemonError::Profile(e.to_string()))?;
        s.set_custom_providers(list, &plugin)?;
        // Settings first, then the key; a keychain failure puts the file back.
        let previous = self.user_settings()?;
        s.save(&self.config.home)?;
        let keyed = (|| -> Result<(), DaemonError> {
            if !slot.is_empty() {
                let creds = self.config.credentials.as_ref();
                if req.remove {
                    if let Some(c) = creds {
                        c.delete(&env)
                            .map_err(|e| DaemonError::Profile(e.to_string()))?;
                    }
                } else if let Some(key) = req
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                {
                    let c = creds.ok_or_else(|| {
                        DaemonError::Profile(
                            "this daemon has no keychain (started with credentials off)".into(),
                        )
                    })?;
                    c.set(&env, key)
                        .map_err(|e| DaemonError::Profile(e.to_string()))?;
                }
            }
            Ok(())
        })();
        if let Err(e) = keyed {
            previous.save(&self.config.home)?;
            return Err(e);
        }
        self.settings_get()
    }
}

/// The daemon's Settings for the global host's sections: the same code as
/// the protocol's calls.
pub(super) struct DaemonSettings(pub std::sync::Weak<Sessions>);

impl DaemonSettings {
    fn sessions(&self) -> Result<std::sync::Arc<Sessions>, String> {
        self.0
            .upgrade()
            .ok_or_else(|| "the daemon is shutting down".to_owned())
    }
}

impl SettingsHost for DaemonSettings {
    fn page(&self) -> BoxFuture<'_, Result<Value, String>> {
        // Drawn often, and when the daemon starts: the keychain is looked
        // at only when Settings opens (`saved`).
        let in_env = |env: &str| std::env::var(env).is_ok_and(|v| !v.is_empty());
        Box::pin(async move { self.sessions()?.settings_page(in_env).map_err(said) })
    }

    fn change(&self, change: Change) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let s = self.sessions()?;
            match change {
                Change::General(v) => s.save_general(&v).await,
                Change::Budgets(v) => s.save_budgets(&v),
                Change::Plugin { slot, enabled } => s.save_plugin(&slot, enabled),
                Change::Patch { name, on } => s.save_patch(&name, on).await,
                Change::Pick { ids, on } => s.save_pick(&ids, on),
                Change::Custom(p) => s.settings_custom_provider(p).await.map(|_| ()),
                Change::RemoveKey(name) => s.settings_credential(&name, None).await.map(|_| ()),
            }
            .map_err(said)
        })
    }

    fn clis<'a>(&'a self, only: Option<&'a str>) -> BoxFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let commands = match self.sessions().map(|s| s.user_settings()) {
                Ok(Ok(s)) => s.clis,
                _ => Default::default(),
            };
            match only {
                None => crate::clis::probe_all(&commands).await,
                Some(name) => match crate::clis::CLIS.iter().find(|c| c.name == name) {
                    Some(c) => {
                        vec![crate::clis::probe(c, commands.get(name).map(Vec::as_slice)).await]
                    }
                    None => Vec::new(),
                },
            }
        })
    }

    fn models<'a>(&'a self, provider: &'a str) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            let answer = match self.sessions() {
                Ok(s) => s.settings_models(provider).await.map_err(said),
                Err(e) => Err(e),
            };
            answer.unwrap_or_else(|e| json!({ "ok": false, "error": e }))
        })
    }

    fn test<'a>(&'a self, provider: &'a str) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            let answer = match self.sessions() {
                Ok(s) => s.settings_test(provider).await.map_err(said),
                Err(e) => Err(e),
            };
            answer.unwrap_or_else(|e| json!({ "ok": false, "error": e }))
        })
    }

    fn saved(&self, names: Vec<String>) -> BoxFuture<'_, std::collections::BTreeSet<String>> {
        Box::pin(async move {
            let Ok(s) = self.sessions() else {
                return Default::default();
            };
            tokio::task::spawn_blocking(move || {
                names.into_iter().filter(|n| s.has_key(n)).collect()
            })
            .await
            .unwrap_or_default()
        })
    }

    fn update(&self, install: bool) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let answer = match self.sessions() {
                Ok(s) => s
                    .update_now(install)
                    .await
                    .map_err(said)
                    .and_then(|st| serde_json::to_value(st).map_err(|e| e.to_string())),
                Err(e) => Err(e),
            };
            answer.unwrap_or_else(|e| json!({ "ok": false, "error": e }))
        })
    }

    fn handbacks(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let Ok(s) = self.sessions() else {
                return Value::Null;
            };
            let home = s.config.home.clone();
            tokio::task::spawn_blocking(move || crate::settings::codemax_stats(&home, None))
                .await
                .unwrap_or_default()
        })
    }
}

/// An error as Settings shows it.
fn said(e: DaemonError) -> String {
    match e {
        DaemonError::Profile(text) => text,
        other => other.to_string(),
    }
}

/// `settings.models`' answer: ids as `slot/model`, with prices and context
/// from the shipped catalog where it knows them.
pub fn models_page(provider: &str, listed: Result<Vec<String>, String>, s: &UserSettings) -> Value {
    let slot = crate::keys::slot(provider);
    let slot = slot.as_ref();
    let catalog = crate::catalog::Catalog::shipped();
    match listed {
        Ok(mut ids) => {
            ids.sort();
            ids.dedup();
            let models: Vec<Value> = ids
                .iter()
                .map(|m| {
                    let id = format!("{slot}/{m}");
                    let known = catalog.get(slot, m);
                    json!({ "id": id, "picked": s.models.contains(&id),
                            "context_limit": s.context_limits.get(&id),
                            "context_window": known.as_ref().and_then(|k| k.context_window),
                            "input": known.as_ref().and_then(|k| k.input),
                            "output": known.as_ref().and_then(|k| k.output) })
                })
                .collect();
            json!({ "ok": true, "provider": provider, "models": models })
        }
        Err(error) => json!({ "ok": false, "provider": provider, "error": error }),
    }
}

/// What a model picker shows from `listed` (`model.list` entries), given
/// the session's `providers` (with their configured models): when models
/// are ticked in Settings, the ticked ones the session can reach (listed
/// or not by its catalog) plus `keep` (what it routes to; a bare provider
/// means its configured model); with none ticked, everything.
pub fn picked(
    listed: Vec<Value>,
    s: &UserSettings,
    keep: &[String],
    providers: &[(String, String)],
) -> Vec<Value> {
    if s.models.is_empty() {
        return listed;
    }
    let id_of = |m: &Value| {
        format!(
            "{}/{}",
            m["provider"].as_str().unwrap_or_default(),
            m["model"].as_str().unwrap_or_default()
        )
    };
    let keep: Vec<String> = keep
        .iter()
        .map(|k| match providers.iter().find(|(p, _)| p == k) {
            Some((p, model)) => format!("{p}/{model}"),
            None => k.clone(),
        })
        .collect();
    let wanted = |id: &str| s.models.iter().any(|m| m == id) || keep.iter().any(|k| k == id);
    let mut out: Vec<Value> = listed.into_iter().filter(|m| wanted(&id_of(m))).collect();
    // Wanted models the catalog doesn't list, on a provider the session has.
    for id in s.models.iter().chain(keep.iter()) {
        let Some((provider, model)) = id.split_once('/') else {
            continue;
        };
        if providers.iter().any(|(p, _)| p == provider) && !out.iter().any(|m| id_of(m) == *id) {
            out.push(json!({ "provider": provider, "model": model, "source": "settings" }));
        }
    }
    out
}

/// The default profile's file: Settings' choice, else `coding`.
pub(crate) fn default_profile_path(home: &Path, s: &UserSettings) -> Option<PathBuf> {
    let mut name = s.default_profile.clone().unwrap_or_else(|| "coding".into());
    if let Some((to, _)) = crate::profile::alias(&name) {
        name = to.into();
    }
    crate::profile::locate(&name, home).ok().or_else(|| {
        crate::profile::list(home, None)
            .into_iter()
            .find(|p| p.name == name)
            .map(|p| p.path)
    })
}

fn plugins_of(profile: &Path, home: &Path, s: &UserSettings) -> Vec<Value> {
    let composed = match crate::profile::compose(profile, home, &[]) {
        Ok(c) => c,
        Err(error) => return vec![json!({ "error": error.to_string() })],
    };
    let mut out: Vec<Value> = composed
        .profile
        .plugins
        .iter()
        .map(|e| {
            let source = e
                .native
                .clone()
                .map(|n| format!("native {n}"))
                .or_else(|| {
                    e.wasm
                        .as_ref()
                        .and_then(|w| w.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .or_else(|| {
                    e.process
                        .as_ref()
                        .and_then(|w| w.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            json!({ "slot": e.slot, "source": source, "enabled": true,
                    "required": REQUIRED.contains(&e.slot.as_str()) })
        })
        .collect();
    for slot in s.disabled() {
        out.push(json!({ "slot": slot, "source": "", "enabled": false, "required": false }));
    }
    out
}

/// Every patch file the default profile can take, and whether new sessions
/// start with it.
fn patches_of(home: &Path, profile: Option<&Path>, s: &UserSettings) -> Vec<Value> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for dir in crate::settings::patch_dirs(home, profile) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        files.sort();
        for f in files {
            let Some(name) = f.file_stem().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            // Code mode has its own switch (`general.code_mode`).
            if name == crate::settings::CODE_MODE_PATCH || !seen.insert(name.clone()) {
                continue;
            }
            let about = std::fs::read_to_string(&f)
                .ok()
                .and_then(|t| {
                    t.lines()
                        .find_map(|l| l.strip_prefix('#').map(|c| c.trim().to_owned()))
                })
                .unwrap_or_default();
            out.push(json!({ "name": name, "about": about, "on": s.patches.contains(&name) }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn pickers_show_ticked_models_the_session_can_reach_and_what_it_routes_to() {
        let listed = vec![
            json!({ "provider": "claude-plan", "model": "claude-opus-5-5" }),
            json!({ "provider": "claude-plan", "model": "claude-haiku-5-5" }),
            json!({ "provider": "commandcode", "model": "deepseek/deepseek-v4-flash", "source": "configured" }),
        ];
        let providers = vec![
            ("claude-plan".to_owned(), "claude-opus-5-5".to_owned()),
            (
                "commandcode".to_owned(),
                "deepseek/deepseek-v4-flash".to_owned(),
            ),
        ];
        let none = UserSettings::default();
        assert_eq!(
            picked(listed.clone(), &none, &[], &providers).len(),
            3,
            "none ticked: all"
        );
        let s = UserSettings {
            models: vec![
                "commandcode/z-ai/glm-5.3-flash".into(),
                "openrouter/x".into(),
            ],
            ..UserSettings::default()
        };
        let ids: Vec<String> = picked(listed, &s, &["claude-plan".into()], &providers)
            .iter()
            .map(|m| {
                format!(
                    "{}/{}",
                    m["provider"].as_str().unwrap(),
                    m["model"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            ids,
            [
                "claude-plan/claude-opus-5-5",
                "commandcode/z-ai/glm-5.3-flash"
            ],
            "the routed model, and a ticked one the catalog doesn't list; not a provider the session lacks"
        );
    }
}
