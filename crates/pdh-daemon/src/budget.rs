//! `budget-ledger@1` (built-in): spend across sessions by day, so the router
//! can enforce per-day limits (Phase 10: self-improvement runs).
//!
//! `$PDH_HOME/budgets/<ledger>/<YYYY-MM-DD>.jsonl`, one line per model call
//! (local date). Methods:
//! - `add {ledger, tokens, dollars, agent?}` appends a line and logs
//!   `budget.ledger {ledger, date, tokens, dollars, agent}`;
//! - `today {ledger}` → `{ledger, date, tokens, dollars}`.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde_json::{Value, json};

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

pub struct LedgerPlugin {
    manifest: Manifest,
    dir: PathBuf,
    session: String,
}

impl LedgerPlugin {
    /// `home`: `$PDH_HOME` (ledgers live in `<home>/budgets`).
    pub fn new(home: PathBuf, session: String) -> Self {
        Self {
            manifest: Manifest::new("pdh.budget-ledger", env!("CARGO_PKG_VERSION"))
                .provides(svc("budget-ledger@1")),
            dir: home.join("budgets"),
            session,
        }
    }
}

impl Plugin for LedgerPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        ctx.provide(
            svc("budget-ledger@1"),
            Arc::new(Ledger {
                ctx: ctx.clone(),
                dir: self.dir.clone(),
                session: self.session.clone(),
            }),
        )?;
        Ok(())
    }
}

struct Ledger {
    ctx: Context,
    dir: PathBuf,
    session: String,
}

fn failed(msg: impl Into<String>) -> ServiceError {
    ServiceError::Failed(msg.into())
}

fn ledger_name(args: &Value) -> Result<String, ServiceError> {
    let name = args["ledger"].as_str().unwrap_or("self-improvement");
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(failed(format!("bad ledger name {name:?}")));
    }
    Ok(name.to_owned())
}

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

impl Ledger {
    fn file(&self, ledger: &str, date: &str) -> PathBuf {
        self.dir.join(ledger).join(format!("{date}.jsonl"))
    }

    fn add(&self, args: &Value) -> Result<Value, ServiceError> {
        let ledger = ledger_name(args)?;
        let date = today();
        let line = json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "tokens": args["tokens"].as_u64().unwrap_or(0),
            "dollars": args["dollars"].as_f64().unwrap_or(0.0),
            "agent": args["agent"],
            "session": self.session,
        });
        let path = self.file(&ledger, &date);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| failed(e.to_string()))?;
        }
        // One short line per append: concurrent sessions don't interleave.
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| failed(format!("{}: {e}", path.display())))?;
        f.write_all(format!("{line}\n").as_bytes())
            .map_err(|e| failed(e.to_string()))?;
        self.ctx
            .emit(
                "budget.ledger",
                json!({ "ledger": ledger, "date": date, "tokens": line["tokens"], "dollars": line["dollars"], "agent": line["agent"] }),
            )
            .map_err(|e| failed(e.to_string()))?;
        self.today(args)
    }

    fn today(&self, args: &Value) -> Result<Value, ServiceError> {
        let ledger = ledger_name(args)?;
        let date = today();
        let (mut tokens, mut dollars) = (0u64, 0.0f64);
        if let Ok(text) = std::fs::read_to_string(self.file(&ledger, &date)) {
            for v in text
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            {
                tokens += v["tokens"].as_u64().unwrap_or(0);
                dollars += v["dollars"].as_f64().unwrap_or(0.0);
            }
        }
        Ok(json!({ "ledger": ledger, "date": date, "tokens": tokens, "dollars": dollars }))
    }
}

impl ServiceObj for Ledger {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "add" => self.add(&args),
                "today" => self.today(&args),
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}
