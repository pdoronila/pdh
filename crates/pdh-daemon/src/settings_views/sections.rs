//! `pdh.settings`: the Settings sections both clients draw as views (ADR
//! 0045, decision 4), on the global host. Each view is a function of the
//! Settings page (`settings.get`) to a tree; each command goes through the
//! same code as the protocol's `settings.*` calls ([`SettingsHost`]), so
//! what a switch does is in one place.
//!
//! Keys are not here: a form's values pass through the plugin that owns
//! the view, and a key goes straight to the keychain.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use notify::{RecursiveMode, Watcher};
use pdh_client::settings::{PLUGIN, REFRESH};
use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Map, Value, json};

use super::{general, models, plugins};

/// A change of settings, as `settings.*` takes it.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    General(Value),
    Budgets(Value),
    Plugin {
        slot: String,
        enabled: bool,
    },
    Patch {
        name: String,
        on: bool,
    },
    /// Models the pickers show, or no longer.
    Pick {
        ids: Vec<String>,
        on: bool,
    },
}

/// The daemon, for the Settings sections.
pub trait SettingsHost: Send + Sync {
    /// The page `settings.get` answers, without reading a key: those this
    /// home saved (or the env has) count as stored.
    fn page(&self) -> BoxFuture<'_, Result<Value, String>>;
    /// Saves a change, with what follows from it (open sessions switch
    /// mode, the archive sweeps, …).
    fn change(&self, change: Change) -> BoxFuture<'_, Result<(), String>>;
    /// Looks at the agent CLIs (all, or one): installed, logged in.
    fn clis<'a>(&'a self, only: Option<&'a str>) -> BoxFuture<'a, Vec<Value>>;
    /// The models `provider` reaches, as `settings.models` answers.
    fn models<'a>(&'a self, provider: &'a str) -> BoxFuture<'a, Value>;
    /// Codemax's handbacks per implement model.
    fn handbacks(&self) -> BoxFuture<'_, Value>;
}

/// The provider whose models Settings → Models lists, what its list is
/// filtered by, and the list once it came.
#[derive(Debug, Clone, Default)]
pub(super) struct Listing {
    pub provider: String,
    pub filter: String,
    pub answer: Option<Value>,
}

/// What the views show besides the page: read when Settings opens or a
/// button asks, not each time settings.toml changes.
#[derive(Debug, Clone, Default)]
struct Read {
    clis: Option<Vec<Value>>,
    handbacks: Value,
    listing: Listing,
}

/// The views, with their titles.
const VIEWS: [(&str, &str); 6] = [
    ("general", "General"),
    ("clis", "Agent CLIs"),
    ("models", "Models"),
    ("codemax", "Codemax"),
    ("plugins", "Plugins"),
    ("budgets", "Budgets"),
];

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct SettingsPlugin {
    manifest: Manifest,
    home: PathBuf,
    host: Arc<dyn SettingsHost>,
}

impl SettingsPlugin {
    pub fn new(home: PathBuf, host: Arc<dyn SettingsHost>) -> Self {
        Self {
            manifest: Manifest::new(PLUGIN, env!("CARGO_PKG_VERSION")).provides(svc("ui@1")),
            home,
            host,
        }
    }
}

struct Shared {
    ctx: Option<Context>,
    host: Arc<dyn SettingsHost>,
    /// The last tree of each view, to emit only what changed.
    last: Mutex<BTreeMap<&'static str, String>>,
    read: Mutex<Read>,
    /// One draws at a time, so an older page is never emitted last.
    drawing: tokio::sync::Mutex<()>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Plugin for SettingsPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared {
            ctx: Some(ctx.clone()),
            host: Arc::clone(&self.host),
            last: Mutex::default(),
            read: Mutex::default(),
            drawing: Default::default(),
        });
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&shared))))?;
        // Drawn again when settings.toml changes: by these views, the
        // protocol, `pdh` in a shell, or by hand.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let mut watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            let ours = e.is_ok_and(|e| {
                e.paths
                    .iter()
                    .any(|p| p.file_name().is_some_and(|n| n == "settings.toml"))
            });
            if ours {
                let _ = tx.send(());
            }
        })?;
        if let Err(error) = watcher.watch(&self.home, RecursiveMode::NonRecursive) {
            tracing::debug!(%error, "settings sections: not watching the home");
        }
        let keep = Mutex::new(Some(watcher));
        ctx.on_dispose(move || drop(lock(&keep).take()))?;
        let cancel = ctx.cancel_token();
        ctx.spawn(async move {
            loop {
                shared.publish().await;
                tokio::select! {
                    () = cancel.cancelled() => break,
                    got = rx.recv() => if got.is_none() { break },
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                while rx.try_recv().is_ok() {}
            }
        })?;
        Ok(())
    }
}

impl Shared {
    fn tree(&self, view: &str, page: &Result<Value, String>) -> Value {
        let page = match page {
            Ok(p) => p,
            Err(e) => return unreadable(e),
        };
        let read = lock(&self.read).clone();
        match view {
            "clis" => plugins::clis(read.clis.as_deref()),
            "models" => models::models(page, &read.listing),
            "codemax" => models::codemax(page, &read.handbacks),
            "plugins" => plugins::plugins(page),
            "budgets" => general::budgets(page),
            _ => general::general(page),
        }
    }

    /// Emits the views that changed.
    async fn publish(&self) {
        let _one = self.drawing.lock().await;
        let page = self.host.page().await;
        for (view, title) in VIEWS {
            let tree = self.tree(view, &page);
            let key = tree.to_string();
            if lock(&self.last).insert(view, key.clone()) == Some(key) {
                continue;
            }
            if let Some(ctx) = &self.ctx
                && let Err(error) = ctx.emit(
                    "ui.view.updated",
                    json!({ "plugin": PLUGIN, "view": view, "tree": tree,
                            "region": "settings", "title": title }),
                )
            {
                tracing::warn!(%error, view, "settings sections: could not log");
            }
        }
    }

    async fn command(self: &Arc<Self>, name: &str, args: &Value) -> Result<(), String> {
        match name {
            REFRESH => self.later(|me| async move {
                let handbacks = me.host.handbacks().await;
                lock(&me.read).handbacks = handbacks;
                me.publish().await;
                me.check(None).await;
            }),
            "check" => {
                let only = args["cli"].as_str().map(str::to_owned);
                self.later(|me| async move { me.check(only.as_deref()).await });
            }
            "provider" => {
                let provider = args["provider"].as_str().unwrap_or_default().to_owned();
                lock(&self.read).listing = Listing {
                    provider: provider.clone(),
                    ..Listing::default()
                };
                if !provider.is_empty() {
                    self.later(|me| async move {
                        let answer = me.host.models(&provider).await;
                        {
                            let mut read = lock(&me.read);
                            // Another was picked meanwhile.
                            if read.listing.provider != provider {
                                return;
                            }
                            read.listing.answer = Some(answer);
                        }
                        me.publish().await;
                    });
                }
            }
            "filter" => {
                lock(&self.read).listing.filter =
                    args["filter"].as_str().unwrap_or_default().to_owned();
            }
            _ => {
                let page = self.host.page().await?;
                let listing = lock(&self.read).listing.clone();
                for change in changes(name, args, &page, &listing)? {
                    self.host.change(change).await?;
                }
            }
        }
        self.publish().await;
        Ok(())
    }

    /// Runs `work` beside the command that asked for it, until the plugin
    /// goes.
    fn later<F>(self: &Arc<Self>, work: impl FnOnce(Arc<Self>) -> F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(ctx) = &self.ctx
            && let Err(error) = ctx.spawn(work(Arc::clone(self)))
        {
            tracing::warn!(%error, "settings sections");
        }
    }

    /// Looks at the CLIs again (all, or one) and draws them.
    async fn check(&self, only: Option<&str>) {
        let found = self.host.clis(only).await;
        {
            let mut read = lock(&self.read);
            let known = read.clis.get_or_insert_default();
            for cli in found {
                match known.iter_mut().find(|k| k["name"] == cli["name"]) {
                    Some(k) => *k = cli,
                    None => known.push(cli),
                }
            }
        }
        self.publish().await;
    }
}

/// What `command` with a form's `args` changes, given what it was drawn
/// from.
fn changes(
    command: &str,
    args: &Value,
    page: &Value,
    listing: &Listing,
) -> Result<Vec<Change>, String> {
    let args = args.as_object().ok_or("needs a form's values")?;
    Ok(match command {
        "general" => general::set_general(args, page),
        "limits" => general::set_limits(args, page),
        "budgets" => general::set_budgets(args)?,
        "ask_to_extend" => vec![Change::Budgets(Value::Object(args.clone()))],
        "pick" => models::pick(args, page),
        "pick_shown" => models::pick_shown(args.get("on") == Some(&json!(true)), page, listing),
        "context_limits" => models::set_limits(args, page)?,
        "codemax" => models::set_codemax(args, page),
        "codemax_limits" => models::set_codemax_limits(args)?,
        "friction" => models::set_friction(args, page)?,
        "plugins" => plugins::set_plugins(args, page),
        "patches" => plugins::set_patches(args, page),
        other => return Err(format!("unknown command {other}")),
    })
}

/// The values of `args` that differ from `now`'s: a form sends all it
/// holds, and saving one must not set the others again.
pub(super) fn changed(args: &Map<String, Value>, now: &Value) -> Map<String, Value> {
    args.iter()
        .filter(|(k, v)| now.get(k.as_str()).unwrap_or(&Value::Null) != *v)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// A typed number field as a whole number: `None` when empty; `_` and `,`
/// may group digits.
pub(super) fn whole(label: &str, v: &Value) -> Result<Option<u64>, String> {
    let text = match v {
        Value::Null => return Ok(None),
        Value::String(s) => s.trim().replace(['_', ','], ""),
        other => other.to_string(),
    };
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| format!("{label}: {text} is not a whole number"))
}

pub(super) fn text(s: impl Into<String>) -> Value {
    json!({ "type": "text", "text": s.into() })
}

/// Why there is nothing to show, and what still works.
fn unreadable(error: &str) -> Value {
    json!({ "type": "panel", "title": "Settings can't be read", "children": [
        { "type": "text", "tone": "error", "text": error },
        { "type": "text", "text": pdh_client::settings::WAY_BACK },
        { "type": "button", "label": "Try again", "command": REFRESH } ] })
}

struct Ui(Arc<Shared>);

impl ServiceObj for Ui {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!(VIEWS.map(|(v, _)| v))),
                "render" => {
                    let page = self.0.host.page().await;
                    let view = args["view"].as_str().unwrap_or_default();
                    Ok(self.0.tree(view, &page))
                }
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != PLUGIN {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default();
                    Ok(match self.0.command(name, &args["args"]).await {
                        Ok(()) => json!({ "result": null }),
                        Err(note) => json!({ "result": { "note": format!("Settings: {note}") } }),
                    })
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// `tree` as text, once it is a view clients can draw. Two fields with one
/// key would share what is typed.
#[cfg(test)]
pub(super) fn check(tree: &Value) -> String {
    let node: pdh_protocol::view::Node = pdh_protocol::view::Node::parse(tree);
    let problems = pdh_client::preview::lint(&node);
    assert!(problems.is_empty(), "{problems:?}");
    let mut seen = std::collections::BTreeSet::new();
    for a in pdh_client::view_model::view_actions(PLUGIN, "v", &node) {
        for f in a.fields {
            assert!(seen.insert(f.key("v")), "{f:?}");
        }
    }
    pdh_client::preview::text(&node, "v", 100, &Default::default(), &Default::default())
}
