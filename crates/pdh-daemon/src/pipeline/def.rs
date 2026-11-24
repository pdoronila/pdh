//! A pipeline's definition (ADR 0027): `pipelines/<name>.toml` (or an
//! inline one), checked before it runs, and the templates and conditions
//! its stages use. Pure: no I/O but [`find`] and [`list`].

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The hard ceilings, whatever a definition asks for.
pub const MAX_STAGES: usize = 100;
pub const MAX_FAN_OUT: usize = 16;
pub const MAX_MINUTES: u64 = 24 * 60;
pub const MAX_DEPTH: usize = 3;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Def {
    #[serde(default)]
    pub pipeline: Header,
    #[serde(rename = "stage", default)]
    pub stages: Vec<Stage>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Header {
    pub name: Option<String>,
    pub description: String,
    /// What `{{input}}` is (shown in forms and tools).
    pub input: Option<String>,
    pub limits: Limits,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub stages: usize,
    pub fan_out: usize,
    pub minutes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            stages: 30,
            fan_out: 4,
            minutes: 240,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A session on the repo answers a prompt.
    Agent,
    /// A session in a new worktree makes a change; it becomes a task.
    Implement,
    /// The task's `.pdh/project.toml` checks.
    Check,
    /// The factory's reviewer on the task.
    Review,
    /// A human approves (a guarded approval).
    Gate,
    /// The task merges (with the eval gate where the repo has one).
    Merge,
    /// Another pipeline.
    Pipeline,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    #[default]
    Text,
    /// The answer's last fenced JSON block, as `stages.<id>.json`.
    Json,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub id: String,
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub output: Output,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_s: Option<u64>,
    /// Fan-out: a path to a list (`stages.plan.json.tasks`); this stage and
    /// the ones after it, up to the next gate or merge, run once per item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_fail: Option<OnFail>,
    /// `always`, or `<path> == '<value>'` / `!=`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    /// `kind = "pipeline"`: which, and its input (a template).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnFail {
    /// An earlier agent or implement stage: `say` goes to its session,
    /// then the run goes on from there.
    pub goto: String,
    #[serde(default = "one")]
    pub max: u32,
    #[serde(default)]
    pub say: String,
}

fn one() -> u32 {
    1
}

impl Def {
    /// A definition from TOML text.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// A definition from JSON (an inline one), or TOML in a JSON string.
    pub fn from_value(v: &Value) -> Result<Self, String> {
        match v {
            Value::String(text) => Self::from_toml(text),
            other => serde_json::from_value(other.clone()).map_err(|e| e.to_string()),
        }
    }

    pub fn index(&self, id: &str) -> Option<usize> {
        self.stages.iter().position(|s| s.id == id)
    }

    /// Checks it can run: every rule a run relies on. `allowed` says which
    /// agents it may name.
    pub fn validate(&self, allowed: &dyn Fn(&str) -> bool) -> Result<(), String> {
        let l = &self.pipeline.limits;
        if l.stages > MAX_STAGES || l.fan_out > MAX_FAN_OUT || l.minutes > MAX_MINUTES {
            return Err(format!(
                "limits too high (at most {MAX_STAGES} stages, fan_out {MAX_FAN_OUT}, {MAX_MINUTES} minutes)"
            ));
        }
        if l.fan_out == 0 || l.minutes == 0 {
            return Err("limits.fan_out and limits.minutes must be above 0".into());
        }
        if self.stages.is_empty() {
            return Err("a pipeline needs at least one [[stage]]".into());
        }
        if self.stages.len() > l.stages {
            return Err(format!(
                "{} stages, more than limits.stages = {}",
                self.stages.len(),
                l.stages
            ));
        }
        let mut fanned = false;
        for (i, s) in self.stages.iter().enumerate() {
            let at = |m: String| format!("stage {:?}: {m}", s.id);
            if s.id.is_empty()
                || !s
                    .id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(at("ids are letters, digits, - and _".into()));
            }
            if self.stages[..i].iter().any(|o| o.id == s.id) {
                return Err(at("a second stage with this id".into()));
            }
            let earlier = |id: &str| self.stages[..i].iter().any(|o| o.id == id);
            match s.kind {
                Kind::Agent | Kind::Implement => {
                    if s.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
                        return Err(at("needs a prompt".into()));
                    }
                }
                Kind::Check | Kind::Review | Kind::Merge => {
                    if !self.stages[..i].iter().any(|o| o.kind == Kind::Implement) {
                        return Err(at("needs an implement stage before it".into()));
                    }
                }
                Kind::Pipeline => {
                    if s.pipeline.is_none() {
                        return Err(at("needs `pipeline` (which one to run)".into()));
                    }
                }
                Kind::Gate => {}
            }
            if let Some(agent) = &s.agent
                && !allowed(agent)
            {
                return Err(at(format!("agent {agent:?} is not allowed in pipelines")));
            }
            if let Some(f) = &s.on_fail {
                let Some(target) = self.index(&f.goto).filter(|t| *t < i) else {
                    return Err(at(format!(
                        "on_fail.goto {:?} must name an earlier stage",
                        f.goto
                    )));
                };
                if !matches!(self.stages[target].kind, Kind::Agent | Kind::Implement) {
                    return Err(at(
                        "on_fail.goto must name an agent or implement stage".into()
                    ));
                }
                if f.max == 0 || f.max > 10 {
                    return Err(at("on_fail.max is 1 to 10".into()));
                }
            }
            if let Some(path) = &s.for_each {
                if fanned {
                    return Err(at("only one for_each per pipeline".into()));
                }
                fanned = true;
                let id = stage_of(path)
                    .ok_or_else(|| at(format!("for_each {path:?} is not stages.<id>…")))?;
                if !earlier(id) {
                    return Err(at(format!(
                        "for_each reads {id:?}, which is not an earlier stage"
                    )));
                }
            }
            for text in [
                &s.prompt,
                &s.input,
                &s.when,
                &s.on_fail.as_ref().map(|f| f.say.clone()),
            ]
            .into_iter()
            .flatten()
            {
                for path in refs(text) {
                    if let Some(id) = stage_of(&path)
                        && !earlier(id)
                        && id != s.id
                    {
                        return Err(at(format!(
                            "{{{{{path}}}}} reads {id:?}, which is not an earlier stage"
                        )));
                    }
                }
            }
            if let Some(w) = &s.when {
                parse_when(w).map_err(at)?;
            }
        }
        Ok(())
    }

    /// The stages a fan-out repeats per item: from the `for_each` stage up
    /// to (not including) the next gate or merge. `None` without one.
    pub fn lane(&self) -> Option<std::ops::Range<usize>> {
        let start = self.stages.iter().position(|s| s.for_each.is_some())?;
        let end = self.stages[start..]
            .iter()
            .position(|s| matches!(s.kind, Kind::Gate | Kind::Merge))
            .map_or(self.stages.len(), |n| start + n);
        Some(start..end)
    }
}

/// `stages.<id>.…`'s `<id>`.
fn stage_of(path: &str) -> Option<&str> {
    path.strip_prefix("stages.")?.split('.').next()
}

/// The `{{…}}` paths in a template (and in a `when`'s left side).
fn refs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        let Some(end) = rest[start..].find("}}") else {
            break;
        };
        out.push(rest[start + 2..start + end].trim().to_owned());
        rest = &rest[start + end + 2..];
    }
    if let Ok((path, _, _)) = parse_when(text)
        && !path.is_empty()
    {
        out.push(path);
    }
    out
}

/// `path` in `ctx` (`input`, `item`, `stages.<id>.<field>[.<json path>]`):
/// arrays take numeric segments.
pub fn lookup<'a>(ctx: &'a Value, path: &str) -> Option<&'a Value> {
    let mut at = ctx;
    for seg in path.split('.').filter(|s| !s.is_empty()) {
        at = match at {
            Value::Object(m) => m.get(seg)?,
            Value::Array(a) => a.get(seg.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    (!at.is_null()).then_some(at)
}

/// Fills `{{path}}`s from `ctx`; strings go in as they are, anything else
/// as JSON. A path with no value is an error naming it.
pub fn render(template: &str, ctx: &Value) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("}}") else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let path = rest[start + 2..start + end].trim();
        match lookup(ctx, path) {
            Some(Value::String(s)) => out.push_str(s),
            Some(v) => out.push_str(&serde_json::to_string_pretty(v).unwrap_or_default()),
            None => return Err(format!("{{{{{path}}}}} has no value yet")),
        }
        rest = &rest[start + end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// `always` → `("", true, "")`; `<path> == '<v>'` / `!=` →
/// `(path, equals, value)`.
fn parse_when(w: &str) -> Result<(String, bool, String), String> {
    let w = w.trim();
    if w == "always" || w.is_empty() {
        return Ok((String::new(), true, String::new()));
    }
    let (path, eq, value) = if let Some((p, v)) = w.split_once("!=") {
        (p, false, v)
    } else if let Some((p, v)) = w.split_once("==") {
        (p, true, v)
    } else {
        return Err(format!(
            "when {w:?}: `always`, or `<path> == '<value>'` / `!=`"
        ));
    };
    let value = value
        .trim()
        .trim_matches(|c| c == '\'' || c == '"')
        .to_owned();
    Ok((path.trim().to_owned(), eq, value))
}

/// Whether a stage's `when` holds in `ctx` (no `when` holds).
pub fn holds(when: Option<&str>, ctx: &Value) -> Result<bool, String> {
    let Some(w) = when else { return Ok(true) };
    let (path, eq, value) = parse_when(w)?;
    if path.is_empty() {
        return Ok(true);
    }
    let got = match lookup(ctx, &path) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    Ok((got == value) == eq)
}

/// Where pipelines are found by name, first wins: `$PDH_HOME/pipelines`,
/// the repo's `.pdh/pipelines`, then `./pipelines` (the PDH checkout).
pub fn dirs(home: &Path, repo: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join("pipelines")];
    if let Some(r) = repo {
        out.push(r.join(".pdh/pipelines"));
    }
    out.push(PathBuf::from("pipelines"));
    out
}

/// A pipeline by name (or a path).
pub fn find(name: &str, home: &Path, repo: Option<&Path>) -> Result<(PathBuf, Def), String> {
    let as_path = Path::new(name);
    let path = if as_path.extension().is_some() || as_path.components().count() > 1 {
        Some(as_path.to_path_buf())
    } else {
        dirs(home, repo)
            .into_iter()
            .map(|d| d.join(format!("{name}.toml")))
            .find(|p| p.is_file())
    };
    let path =
        path.ok_or_else(|| format!("no pipeline named {name:?} (pipeline.list shows them)"))?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut def = Def::from_toml(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if def.pipeline.name.is_none() {
        def.pipeline.name = path.file_stem().map(|s| s.to_string_lossy().into_owned());
    }
    Ok((path, def))
}

/// Every pipeline found: `{name, description, input, path}`.
pub fn list(home: &Path, repo: Option<&Path>) -> Vec<Value> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for dir in dirs(home, repo) {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "toml"))
            .collect();
        files.sort();
        for f in files {
            let Some(name) = f.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            match std::fs::read_to_string(&f).map_err(|e| e.to_string()).and_then(|t| Def::from_toml(&t)) {
                Ok(d) => out.push(json!({ "name": name, "description": d.pipeline.description,
                    "input": d.pipeline.input, "stages": d.stages.iter().map(|s| &s.id).collect::<Vec<_>>(),
                    "path": f })),
                Err(error) => out.push(json!({ "name": name, "error": error, "path": f })),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn shipped(name: &str) -> Def {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../pipelines");
        Def::from_toml(&std::fs::read_to_string(root.join(format!("{name}.toml"))).unwrap())
            .unwrap()
    }

    #[test]
    fn the_shipped_pipelines_are_valid() {
        for name in ["issue-to-pr", "fix"] {
            let d = shipped(name);
            d.validate(&|a| a != "self-improve").unwrap();
        }
        let d = shipped("issue-to-pr");
        let lane = d.lane().unwrap();
        assert_eq!(d.stages[lane.start].id, "implement");
        assert_eq!(
            d.stages[lane.end].kind,
            Kind::Gate,
            "the lane ends at the gate"
        );
    }

    #[test]
    fn bad_definitions_say_what_is_wrong() {
        let bad = |toml: &str, says: &str| {
            let err = Def::from_toml(toml)
                .and_then(|d| d.validate(&|a| a != "self-improve"))
                .unwrap_err();
            assert!(err.contains(says), "{err} (wanted {says:?})");
        };
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"dance\"\n",
            "unknown variant",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"agent\"\n",
            "needs a prompt",
        );
        bad(
            "[[stage]]\nid = \"m\"\nkind = \"merge\"\n",
            "implement stage before",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"agent\"\nprompt = \"x\"\non_fail = { goto = \"b\" }\n[[stage]]\nid = \"b\"\nkind = \"agent\"\nprompt = \"y\"\n",
            "earlier stage",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"agent\"\nprompt = \"{{stages.b.text}}\"\n[[stage]]\nid = \"b\"\nkind = \"agent\"\nprompt = \"y\"\n",
            "not an earlier stage",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"agent\"\nagent = \"self-improve\"\nprompt = \"x\"\n",
            "not allowed",
        );
        bad(
            "[pipeline]\nlimits = { fan_out = 99 }\n[[stage]]\nid = \"a\"\nkind = \"gate\"\n",
            "limits too high",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"gate\"\nwhen = \"maybe\"\n",
            "when",
        );
        bad(
            "[[stage]]\nid = \"a\"\nkind = \"gate\"\n[[stage]]\nid = \"a\"\nkind = \"gate\"\n",
            "second stage",
        );
    }

    #[test]
    fn templates_and_conditions_read_earlier_results() {
        let ctx = json!({ "input": "the issue", "item": "task one",
            "stages": { "plan": { "json": { "tasks": ["a", "b"] }, "text": "plan text" },
                        "review": { "verdict": "changes" } } });
        assert_eq!(
            render(
                "{{input}} / {{item}} / {{ stages.plan.json.tasks.1 }}",
                &ctx
            )
            .unwrap(),
            "the issue / task one / b"
        );
        assert_eq!(
            render("{{stages.plan.json.tasks}}", &ctx).unwrap(),
            "[\n  \"a\",\n  \"b\"\n]"
        );
        assert!(
            render("{{stages.spec.text}}", &ctx)
                .unwrap_err()
                .contains("stages.spec.text")
        );
        assert!(holds(None, &ctx).unwrap());
        assert!(holds(Some("always"), &ctx).unwrap());
        assert!(holds(Some("stages.review.verdict != 'approve'"), &ctx).unwrap());
        assert!(!holds(Some("stages.review.verdict == \"approve\""), &ctx).unwrap());
        // Inline definitions come as JSON, or TOML in a string.
        let inline = json!({ "stage": [{ "id": "a", "kind": "agent", "prompt": "hi" }] });
        assert_eq!(Def::from_value(&inline).unwrap().stages.len(), 1);
        let text = json!("[[stage]]\nid = \"a\"\nkind = \"gate\"\n");
        assert_eq!(Def::from_value(&text).unwrap().stages[0].kind, Kind::Gate);
    }
}
