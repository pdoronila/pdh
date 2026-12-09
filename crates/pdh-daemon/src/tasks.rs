//! `pdh.tasks` (native, ADR 0022): every piece of work handed to an agent,
//! from pending to done to merged, so no branch is left behind in a
//! worktree.
//!
//! - **Subagents:** `subagent.started` makes a pending task. Its branch
//!   (`pdh/sub-<id>`) and worktree come with it. `subagent.finished` makes it
//!   done (or failed) with its commit, files and summary.
//! - **The agent's own work:** `task.add {title}` and `task.done {id}`.
//! - **Merging:**
//!   - **Merge** (a button, or `task.merge`, which is guarded) fast-forwards
//!     the main checkout's branch. If that branch has moved on, it makes a
//!     merge commit when git finds no conflicts. On conflicts the task offers
//!     **Ask agent to rebase**.
//!   - **A repo with an eval gate** (`evals/baseline.json`, PDH itself) first
//!     builds and gates the branch (`selfhost::judge`, ADR 0012). A
//!     regression blocks the merge.
//!   - **The software factory** (`config = { factory = true }`, the
//!     `factory` patch, ADR 0026): a repo with `.pdh/project.toml` runs its
//!     checks (build, test, lint, eval) in the task's worktree, then the eval gate
//!     if it has one, then a reviewer session (`sessions@1`) that answers
//!     approve, changes or block. Any failure stops the merge with the
//!     reason. **Check** runs the same without merging.
//!   - **After a merge,** the worktree and the branch are removed, and the
//!     repo's `[[deploy]]` steps whose paths the merge touched run in the
//!     main checkout in the background (`project.deploy.started` /
//!     `.finished`); the task's note says how the deploy went.
//!   - **Discard** asks once, then force-removes both.
//! - **Store:** tasks are global, one file each in `$PDH_HOME/tasks/`.
//!   - **Writes:** every write also logs `task.changed {id, status, title}`
//!     in the session that made it (a button on the Tasks page: the global
//!     host's log).
//!   - **The view:** every instance draws the list as a `ui@1` view in
//!     region `global` and redraws when the folder changes. The GUI's Tasks
//!     page reads the **global host**'s (ADR 0038: the daemon's hidden
//!     session, `config = { global = true }`), so it works with no session
//!     open; per-session instances keep their tools (`task.*`) and events.
//!   - **The global host's buttons** act on the task's own records, not on
//!     a session's workspace: a todo starts in its repo, and Ask agent to
//!     rebase goes to the session that made the task (or a new one in its
//!     repo), not into the page.
//!   - **On mount:** `pdh/sub-*` worktrees under `$PDH_HOME/worktrees` that
//!     no task knows about are imported, so old work shows up too: the
//!     session's repo's, or (the global host) every repo's.
//!
//! ```toml
//! [[plugin]]
//! slot = "tasks"
//! native = "tasks"
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use notify::{RecursiveMode, Watcher};
use pdh_kernel::{
    BoxError, BoxFuture, Context, Manifest, Plugin, ServiceError, ServiceName, ServiceObj,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::git::{git, git_ok, local_overlap};

/// The plugin id buttons are routed by.
pub const ID: &str = "pdh.tasks";
const VIEW: &str = "tasks";

fn svc(name: &str) -> ServiceName {
    ServiceName::new(name).unwrap_or_else(|e| unreachable!("{e}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    #[default]
    Pending,
    Done,
    Failed,
    /// A merge (or its eval gate) is running.
    Merging,
    Merged,
    Discarded,
    /// A todo an agent proposed, waiting for a person (ADR 0032).
    Proposed,
    /// A todo whose session was started.
    Accepted,
    /// A todo whose plan-mode session was started.
    Researching,
    /// A todo a person turned down; kept so re-proposals are answered.
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Subagent,
    Agent,
    /// Work an agent proposes for later (ADR 0032).
    Todo,
}

/// What a todo is about (ADR 0032).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Something that used to work fails (a test, a feature).
    Regression,
    /// Something noticed that needs a look.
    #[default]
    Finding,
    /// Work left after the task in hand.
    FollowUp,
    Idea,
}

impl Category {
    pub fn parse(text: &str) -> Option<Self> {
        Some(
            match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
                "regression" => Self::Regression,
                "finding" => Self::Finding,
                "follow_up" | "followup" => Self::FollowUp,
                "idea" => Self::Idea,
                _ => return None,
            },
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::Finding => "finding",
            Self::FollowUp => "follow-up",
            Self::Idea => "idea",
        }
    }
}

/// Who triaged a todo, when and why (ADR 0032).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Resolution {
    /// `start`, `plan`, `deny`, `done`.
    pub action: String,
    /// The session the button was pressed in.
    pub by: String,
    pub at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub status: Status,
    /// The session that started it.
    pub session: String,
    pub child_session: Option<String>,
    /// The main checkout the branch merges into, and its branch.
    pub repo: Option<PathBuf>,
    pub base: Option<String>,
    pub branch: Option<String>,
    pub worktree: Option<PathBuf>,
    pub commit: Option<String>,
    pub summary: String,
    pub files: Vec<String>,
    /// Why the last merge did not happen (shown on the task).
    pub note: Option<String>,
    /// Conflicting files from the last merge attempt.
    pub conflicts: Vec<String>,
    /// Discard was clicked once; the next click deletes.
    pub confirm_discard: bool,
    pub created: Option<DateTime<Utc>>,
    pub updated: Option<DateTime<Utc>>,
    /// The factory's last checks and review of this task (ADR 0026).
    pub checks: Option<crate::project::Checked>,
    pub review: Option<Value>,
    /// What last passed the checks and review: `{commit, project}` (the
    /// branch's commit and `.pdh/project.toml`'s hash). A merge of the same
    /// commit under the same file reuses it.
    pub passed: Option<Value>,
    /// A todo's Markdown: what was seen, where, why it matters (ADR 0032).
    /// `repo` is the repo it is for; `session` proposed it.
    pub context: String,
    /// A ready-to-run prompt for the session that will do it.
    pub prompt: Option<String>,
    pub category: Option<Category>,
    /// The proposing turn (1-based).
    pub source_turn: Option<u64>,
    /// How many times it was proposed (duplicates merge).
    pub occurrences: u32,
    pub resolution: Option<Resolution>,
}

impl Task {
    /// Done with a branch that still has work on it: what Merge is for.
    pub fn mergeable(&self) -> bool {
        self.status == Status::Done && self.branch.is_some() && !self.files.is_empty()
    }

    fn worktree_exists(&self) -> bool {
        self.worktree.as_deref().is_some_and(Path::is_dir)
    }
}

/// `$PDH_HOME/tasks/<id>.json`.
#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self {
            dir: home.join("tasks"),
        }
    }

    /// Every task, oldest first.
    pub fn all(&self) -> Vec<Task> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<Task> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .filter_map(|t| serde_json::from_str(&t).ok())
            .collect();
        out.sort_by(|a: &Task, b: &Task| a.created.cmp(&b.created).then(a.id.cmp(&b.id)));
        out
    }

    pub fn get(&self, id: &str) -> Option<Task> {
        let text = std::fs::read_to_string(self.path(id)?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Writes `task` (atomically: a reader never sees half a file).
    pub fn put(&self, task: &mut Task) -> Result<(), String> {
        let path = self.path(&task.id).ok_or("bad task id")?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let now = Utc::now();
        task.created.get_or_insert(now);
        task.updated = Some(now);
        // Its own temp file: two writers of one task (a handler and a
        // gate) must not rename each other's away.
        let tmp = self.dir.join(format!(
            ".{}.{}.tmp",
            task.id,
            uuid::Uuid::now_v7().simple()
        ));
        let text = serde_json::to_string_pretty(task).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    /// Deletes a task's file (a todo's Delete).
    pub fn remove(&self, id: &str) -> Result<(), String> {
        let path = self.path(id).ok_or("bad task id")?;
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn path(&self, id: &str) -> Option<PathBuf> {
        let ok = !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        ok.then(|| self.dir.join(format!("{id}.json")))
    }
}

/// The task id for a subagent branch (`pdh/sub-ab12cd34` → `sub-ab12cd34`),
/// so a task and an imported worktree agree.
fn branch_id(branch: &str) -> Option<String> {
    branch
        .strip_prefix("pdh/")
        .filter(|b| b.starts_with("sub-"))
        .map(str::to_owned)
}

/// The main checkout `dir` belongs to, and the branch it is on.
fn checkout_of(dir: &Path) -> Option<(PathBuf, String)> {
    let common = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .ok()?;
    let repo = Path::new(&common).parent()?.to_path_buf();
    let branch = git(&repo, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    Some((repo, branch))
}

/// Files `branch` changes against `base` (since they forked).
fn changed_files(repo: &Path, base: &str, branch: &str) -> Vec<String> {
    git(
        repo,
        &["diff", "--name-only", &format!("{base}...{branch}")],
    )
    .map(|out| out.lines().map(str::to_owned).collect())
    .unwrap_or_default()
}

/// Whether `branch` is already in `base` (merged by any means).
fn merged(repo: &Path, base: &str, branch: &str) -> bool {
    git_ok(repo, &["merge-base", "--is-ancestor", branch, base]).unwrap_or(false)
}

/// A repo whose merges must pass the eval gate first (PDH itself).
pub fn gated(repo: &Path) -> bool {
    repo.join("evals/baseline.json").is_file()
}

#[derive(Debug, PartialEq)]
pub enum Merged {
    /// `into` now has the branch's work.
    Merged {
        commit: String,
        into: String,
        fast_forward: bool,
    },
    /// It was already there (merged by hand, or by `self.merge`).
    Already,
}

#[derive(Debug, PartialEq)]
pub enum MergeError {
    Refused(String),
    Conflicts(Vec<String>),
}

/// Merges a done task's branch into the main checkout's branch: a
/// fast-forward when it can, else a merge commit when git finds no
/// conflicts. Uncommitted work in the checkout stays unless the merge
/// changes the same files.
pub fn merge(task: &Task) -> Result<Merged, MergeError> {
    let refused = MergeError::Refused;
    let (Some(repo), Some(base), Some(branch)) = (&task.repo, &task.base, &task.branch) else {
        return Err(refused("this task has no branch to merge".into()));
    };
    if task.worktree_exists()
        && let Some(wt) = &task.worktree
        && !git(wt, &["status", "--porcelain"])
            .map_err(refused)?
            .is_empty()
    {
        return Err(refused(
            "the worktree has uncommitted changes: ask the agent to commit them (or Discard)"
                .into(),
        ));
    }
    let commit = git(
        repo,
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
    )
    .map_err(refused)?;
    let into = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).map_err(refused)?;
    if &into != base {
        return Err(refused(format!(
            "the main checkout is on {into}, not {base}: switch it back to {base} to merge"
        )));
    }
    if git_ok(repo, &["merge-base", "--is-ancestor", &commit, "HEAD"]).map_err(refused)? {
        return Ok(Merged::Already);
    }
    let fast_forward =
        git_ok(repo, &["merge-base", "--is-ancestor", "HEAD", &commit]).map_err(refused)?;
    let result = if fast_forward {
        commit.clone()
    } else {
        // The merge as git would make it, without touching the checkout.
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["merge-tree", "--write-tree", "--name-only", "HEAD", &commit])
            .output()
            .map_err(|e| refused(format!("git: {e}")))?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines = text.lines();
        let tree = lines.next().unwrap_or_default().to_owned();
        match out.status.code() {
            Some(0) => tree,
            Some(1) => {
                let files = lines
                    .take_while(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect();
                return Err(MergeError::Conflicts(files));
            }
            _ => {
                return Err(refused(format!(
                    "git merge-tree: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }
    };
    let changed: BTreeSet<String> = git(repo, &["diff", "--name-only", "HEAD", &result])
        .map_err(refused)?
        .lines()
        .map(str::to_owned)
        .collect();
    let overlap = local_overlap(repo, &changed).map_err(refused)?;
    if !overlap.is_empty() {
        return Err(refused(format!(
            "the main checkout has uncommitted changes to files this merge changes: {}. \
             Commit or stash them, then merge again",
            overlap.join(", ")
        )));
    }
    if fast_forward {
        git(repo, &["merge", "--ff-only", "-q", &commit]).map_err(refused)?;
    } else {
        let message = format!("Merge task: {} ({branch})", task.title);
        git(repo, &["merge", "--no-ff", "-q", "-m", &message, &commit]).map_err(refused)?;
    }
    Ok(Merged::Merged {
        commit,
        into,
        fast_forward,
    })
}

/// The note for a task after a Discard: says so when its branch is still
/// in the repo ([`remove`] could not delete it), else none.
fn kept_branch_note(task: &Task) -> Option<String> {
    let (Some(repo), Some(branch)) = (&task.repo, &task.branch) else {
        return None;
    };
    git_ok(repo, &["rev-parse", "--verify", "--quiet", branch])
        .unwrap_or(false)
        .then(|| format!("discarded; the branch {branch} could not be deleted and was kept"))
}

/// Removes a task's worktree (its folder under `$PDH_HOME/worktrees/<id>/`
/// too) and its branch. `force` also drops uncommitted and unmerged work.
pub fn remove(task: &Task, home: &Path, force: bool) -> Result<(), String> {
    let Some(repo) = &task.repo else {
        return Ok(());
    };
    if let Some(wt) = task.worktree.as_ref().filter(|w| w.is_dir()) {
        if !force && !git(wt, &["status", "--porcelain"])?.is_empty() {
            return Err("the worktree has uncommitted changes; Discard drops them".into());
        }
        // The `<id>` folder around it, when it is one of `agent.run`'s.
        let root = home.join("worktrees");
        let root = root.canonicalize().unwrap_or(root);
        let parent = wt
            .canonicalize()
            .ok()
            .and_then(|w| w.parent().map(Path::to_path_buf))
            .filter(|p| p.parent() == Some(root.as_path()));
        // Clean by `git status`; ignored build output may remain. The
        // `<id>` folder goes only once git has let go of the worktree, and
        // a failure here keeps the branch too.
        git(
            repo,
            &["worktree", "remove", "--force", &wt.display().to_string()],
        )?;
        if let Some(parent) = parent {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
    let _ = git(repo, &["worktree", "prune"]);
    if let Some(branch) = &task.branch
        && git_ok(repo, &["rev-parse", "--verify", "--quiet", branch])?
        && let Err(error) = git(repo, &["branch", if force { "-D" } else { "-d" }, branch])
    {
        // The worktree is gone; the branch stays to be looked at.
        tracing::warn!(%error, %branch, "task worktree removed, branch kept");
    }
    Ok(())
}

/// Tasks for `pdh/sub-*` worktrees under `$PDH_HOME/worktrees` of the repo
/// `dir` is in that `store` has none for (work from before the task list).
pub fn import(dir: &Path, home: &Path, store: &Store, session: &str) -> Vec<Task> {
    let Some((repo, base)) = checkout_of(dir) else {
        return Vec::new();
    };
    let Ok(list) = git(&repo, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    // Git prints real paths (macOS: `/private/var/…` for `/var/…`).
    let root = home.join("worktrees");
    let root = root.canonicalize().unwrap_or(root);
    let mut out = Vec::new();
    for block in list.split("\n\n") {
        let field = |k: &str| {
            block
                .lines()
                .find_map(|l| l.strip_prefix(k).map(str::to_owned))
        };
        let (Some(path), Some(branch)) = (
            field("worktree "),
            field("branch ").and_then(|b| b.strip_prefix("refs/heads/").map(str::to_owned)),
        ) else {
            continue;
        };
        let path = PathBuf::from(path);
        let path = path.canonicalize().unwrap_or(path);
        let Some(id) = branch_id(&branch) else {
            continue;
        };
        if !path.starts_with(&root) || store.get(&id).is_some() {
            continue;
        }
        let subject = git(&repo, &["log", "-1", "--format=%s", &branch]).unwrap_or_default();
        let files = changed_files(&repo, &base, &branch);
        let status = if merged(&repo, &base, &branch) && !files.is_empty() {
            Status::Merged
        } else {
            Status::Done
        };
        let mut task = Task {
            title: subject
                .strip_prefix("pdh subagent: ")
                .unwrap_or(&subject)
                .to_owned(),
            id,
            kind: Kind::Subagent,
            status,
            session: session.to_owned(),
            repo: Some(repo.clone()),
            base: Some(base.clone()),
            branch: Some(branch.clone()),
            worktree: Some(path),
            commit: git(&repo, &["rev-parse", &branch]).ok(),
            summary: "imported: work from before the task list".into(),
            files,
            ..Task::default()
        };
        if store.put(&mut task).is_ok() {
            out.push(task);
        }
    }
    out
}

/// [`import`] for every repo with `pdh/sub-*` worktrees under
/// `$PDH_HOME/worktrees` (`<id>/<repo>` or `<id>`): the global host's, which
/// has no repo of its own (ADR 0038).
pub fn import_all(home: &Path, store: &Store, session: &str) -> Vec<Task> {
    let Ok(ids) = std::fs::read_dir(home.join("worktrees")) else {
        return Vec::new();
    };
    let mut repos = BTreeSet::new();
    let mut out = Vec::new();
    for id in ids.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let mut candidates = vec![id.clone()];
        if let Ok(kids) = std::fs::read_dir(&id) {
            candidates.extend(kids.flatten().map(|e| e.path()));
        }
        for dir in candidates.into_iter().filter(|d| d.join(".git").is_file()) {
            if let Some((repo, _)) = checkout_of(&dir)
                && repos.insert(repo)
            {
                out.extend(import(&dir, home, store, session));
            }
        }
    }
    out
}

/// The view: what runs, what waits for a merge, what failed, what merged.
pub fn tree(tasks: &[Task]) -> Value {
    tree_with(tasks, false)
}

/// [`tree`], with the factory's buttons when it is on.
pub fn tree_with(tasks: &[Task], factory: bool) -> Value {
    tree_full(tasks, factory, None, &Forms::new(), Utc::now())
}

/// A todo card's open form, by todo id: `edit` or `deny` (ADR 0032).
pub type Forms = std::collections::BTreeMap<String, String>;

/// Open todos (proposed, researching): `repo`'s first, then the others,
/// newest first in each.
fn open_todos<'a>(tasks: &'a [Task], repo: Option<&Path>) -> Vec<&'a Task> {
    let mut open: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.kind == Kind::Todo)
        .filter(|t| matches!(t.status, Status::Proposed | Status::Researching))
        .collect();
    open.sort_by_key(|t| {
        (
            repo.is_some() && t.repo.as_deref() != repo,
            std::cmp::Reverse(t.created),
        )
    });
    open
}

/// `created` as "5m ago", "3h ago", "2d ago".
fn age(created: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(at) = created else {
        return String::new();
    };
    let m = (now - at).num_minutes().max(0);
    match m {
        0 => "just now".into(),
        m if m < 60 => format!("{m}m ago"),
        m if m < 60 * 24 => format!("{}h ago", m / 60),
        m => format!("{}d ago", m / 60 / 24),
    }
}

/// A todo's card (ADR 0032 decision 4): what it is, where from, its context
/// (collapsed) and prompt, and Start, Plan, Codemax, Edit, Deny, Delete, Done.
fn todo_card(t: &Task, forms: &Forms, now: DateTime<Utc>) -> Value {
    let id = json!({ "id": t.id });
    let button = |label: &str, command: &str, tone: &str| json!({ "type": "button", "label": label, "command": command, "args": id, "tone": tone });
    let short = |s: &str| s.chars().take(8).collect::<String>();
    let mut lines = Vec::new();
    let mut badges = Vec::new();
    if let Some(c) = t.category {
        let tone = match c {
            Category::Regression => "error",
            Category::Finding => "warn",
            Category::FollowUp => "ok",
            Category::Idea => "",
        };
        badges.push(json!({ "label": c.label(), "tone": tone }));
    }
    if t.status == Status::Researching {
        badges.push(json!({ "label": "researching", "tone": "warn" }));
    }
    if t.occurrences > 1 {
        badges.push(json!({ "label": format!("seen {} times", t.occurrences), "tone": "" }));
    }
    let mut about = Vec::new();
    if let Some(repo) = &t.repo {
        about.push(repo.file_name().map_or_else(
            || repo.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ));
    }
    if !t.session.is_empty() {
        about.push(format!("from session {}", short(&t.session)));
    }
    let when = age(t.created, now);
    if !when.is_empty() {
        about.push(when);
    }
    // The badges and where it is from, on one line.
    if !about.is_empty() {
        badges.push(json!({ "label": about.join(" · "), "tone": "" }));
    }
    lines.push(json!({ "type": "badges", "items": badges }));
    // Its context and prompt, collapsed under the first line (ADR 0042).
    let first = t.context.lines().next().unwrap_or_default();
    let mut more = vec![json!({ "type": "markdown", "text": t.context })];
    if let Some(p) = t.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
        more.push(json!({ "type": "markdown", "text": format!("**Prompt:** {p}") }));
    }
    lines.push(json!({ "type": "details", "id": t.id, "tone": "context",
        "summary": first, "children": more }));
    match forms.get(&t.id).map(String::as_str) {
        Some("edit") => {
            lines.push(json!({ "type": "form", "submit": format!("edit:{}", t.id), "submit_label": "Save",
                "fields": [
                    { "name": "title", "label": "Title", "value": t.title },
                    { "name": "prompt", "label": "Prompt", "value": t.prompt.clone().unwrap_or_default() },
                ] }));
            lines.push(button("Cancel", "cancel", ""));
        }
        Some("deny") => {
            lines.push(
                json!({ "type": "form", "submit": format!("deny:{}", t.id), "submit_label": "Deny",
                "fields": [{ "name": "reason", "label": "Why not (optional)", "value": "" }] }),
            );
            lines.push(button("Cancel", "cancel", ""));
        }
        _ if t.confirm_discard => {
            lines.push(json!({ "type": "markdown", "text": "**Delete this todo?** It goes from the list for good." }));
            lines.push(button("Yes, delete", "delete", "danger"));
            lines.push(button("Keep", "keep", ""));
        }
        // Main action first, then the others, the destructive ones, and
        // navigation (quiet, on the right).
        _ => {
            if t.status == Status::Proposed {
                lines.push(button("Start", "start", "primary"));
                lines.push(button("Plan", "plan", ""));
                lines.push(button("Codemax", "codemax", ""));
            }
            lines.push(button("Edit", "edit", ""));
            lines.push(button("Done", "done", ""));
            lines.push(button("Deny", "deny", "danger"));
            lines.push(button("Delete", "delete", "danger"));
        }
    }
    if let Some(child) = &t.child_session {
        lines.push(json!({ "type": "button", "label": "Open session", "open": { "kind": "session", "id": child }, "tone": "quiet" }));
    }
    if !t.session.is_empty() {
        lines.push(json!({ "type": "button", "label": "Open source session", "open": { "kind": "session", "id": t.session }, "tone": "quiet" }));
    }
    json!({ "type": "panel", "title": t.title, "children": lines })
}

/// [`tree_with`] for one session: its repo's todos first, and the forms
/// open in its panel.
pub fn tree_full(
    tasks: &[Task],
    factory: bool,
    repo: Option<&Path>,
    forms: &Forms,
    now: DateTime<Utc>,
) -> Value {
    let short = |s: &str| s.chars().take(8).collect::<String>();
    let by = |s: Status| tasks.iter().filter(move |t| t.status == s);
    let mut children = Vec::new();
    if tasks.is_empty() {
        children.push(json!({ "type": "markdown", "text":
            "No tasks yet. Work you hand to subagents (`agent.run`) shows up here, and so do suggestions agents file with `task.propose`. When a branch is done, **Merge** puts it on your branch." }));
    }
    // Suggested work (todos, ADR 0032) comes first.
    let todos = open_todos(tasks, repo);
    if !todos.is_empty() {
        let items: Vec<Value> = todos.iter().map(|t| todo_card(t, forms, now)).collect();
        children.push(json!({ "type": "panel", "title": format!("Suggested · {}", todos.len()), "children": items }));
    }
    let running: Vec<&Task> = by(Status::Pending).chain(by(Status::Merging)).collect();
    if !running.is_empty() {
        let items: Vec<Value> = running
            .iter()
            .map(|t| {
                let what = if t.status == Status::Merging {
                    t.note.clone().unwrap_or_else(|| "merging…".into())
                } else {
                    format!("running · session {}", short(&t.session))
                };
                json!({ "type": "text", "text": format!("⏳ {} — {what}", t.title) })
            })
            .collect();
        children.push(json!({ "type": "panel", "title": format!("Running · {}", running.len()), "children": items }));
    }
    let ready: Vec<&Task> = tasks.iter().filter(|t| t.mergeable()).collect();
    if !ready.is_empty() {
        let items: Vec<Value> = ready.iter().map(|t| task_card(t, factory)).collect();
        children.push(json!({ "type": "panel", "title": format!("Ready to merge · {}", ready.len()), "children": items }));
    }
    let failed: Vec<&Task> = by(Status::Failed).collect();
    if !failed.is_empty() {
        let items: Vec<Value> = failed.iter().map(|t| task_card(t, factory)).collect();
        children.push(json!({ "type": "panel", "title": format!("Failed · {}", failed.len()), "children": items }));
    }
    let done: Vec<&Task> = by(Status::Done).filter(|t| !t.mergeable()).collect();
    if !done.is_empty() {
        let items: Vec<Value> = done.iter().map(|t| task_card(t, factory)).collect();
        children.push(json!({ "type": "panel", "title": format!("Done · {}", done.len()), "children": items }));
    }
    let merged: Vec<&Task> = by(Status::Merged).collect();
    if !merged.is_empty() {
        let recent: Vec<Value> = merged
            .iter()
            .rev()
            .take(5)
            .map(|t| json!({ "type": "text", "text": format!("✓ {}", t.title) }))
            .collect();
        children.push(json!({ "type": "panel", "title": format!("Merged · {}", merged.len()), "children": [{ "type": "list", "items": recent }] }));
    }
    json!({ "type": "panel", "title": "Tasks", "children": children })
}

/// `{commit, project}` for a task now: its branch's commit and the main
/// checkout's `.pdh/project.toml` hash.
fn fingerprint(t: &Task) -> Option<Value> {
    let (repo, branch) = (t.repo.as_ref()?, t.branch.as_ref()?);
    let commit = git(repo, &["rev-parse", branch]).ok()?;
    let project = crate::eval::file_hash(&repo.join(crate::project::FILE))?;
    Some(json!({ "commit": commit, "project": project }))
}

/// Which of the factory's gates to run.
#[derive(Debug, Clone, Copy)]
pub struct Which {
    pub checks: bool,
    pub eval: bool,
    pub review: bool,
}

impl Which {
    /// Check: the checks and the review (not the eval gate, which builds).
    pub const CHECK: Self = Self {
        checks: true,
        eval: false,
        review: true,
    };
}

/// The parts (`checks`, `review`) a recorded pass covers, if it is for
/// `now` (the same commit and project file).
fn covered<'a>(passed: Option<&'a Value>, now: Option<&Value>) -> Vec<&'a str> {
    match (passed, now) {
        (Some(p), Some(n)) if p["commit"] == n["commit"] && p["project"] == n["project"] => {
            p["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Whether the last passes still cover everything the project asks for
/// (same commit, same project file), from what the task recorded (no git
/// call: the card draws often).
fn still_passes(t: &Task) -> bool {
    let (Some(passed), Some(repo), Some(commit)) = (&t.passed, &t.repo, &t.commit) else {
        return false;
    };
    let Ok(Some(project)) = crate::project::Project::load(repo) else {
        return false;
    };
    let now = json!({ "commit": commit, "project": crate::eval::file_hash(&repo.join(crate::project::FILE)) });
    let parts = covered(Some(passed), Some(&now));
    (project.checks.is_none() || parts.contains(&"checks"))
        && (project.review.is_none() || parts.contains(&"review"))
}

/// Whether the factory gates this task's repo.
fn factory_gated(t: &Task, factory: bool) -> bool {
    factory
        && t.repo
            .as_deref()
            .is_some_and(|r| r.join(crate::project::FILE).is_file())
}

/// One task with its buttons.
fn task_card(t: &Task, factory: bool) -> Value {
    let id = json!({ "id": t.id });
    let button = |label: &str, command: &str, tone: &str| json!({ "type": "button", "label": label, "command": command, "args": id, "tone": tone });
    let mut lines = Vec::new();
    let mut meta = Vec::new();
    if let Some(b) = &t.branch {
        meta.push(format!("`{b}`"));
    }
    if !t.files.is_empty() {
        meta.push(format!("{} file(s)", t.files.len()));
    }
    if let Some(s) = t.summary.lines().find(|l| !l.trim().is_empty()) {
        meta.push(s.chars().take(160).collect());
    }
    if !meta.is_empty() {
        lines.push(json!({ "type": "markdown", "text": meta.join(" · ") }));
    }
    // Checks and the review's verdict as badges; findings fold under.
    let mut badges = Vec::new();
    if let Some(checks) = &t.checks {
        for r in &checks.results {
            badges.push(
                json!({ "label": format!("{} {}", if r.passed { "✓" } else { "✗" }, r.name),
                                "tone": if r.passed { "ok" } else { "error" } }),
            );
        }
    }
    if let Some(review) = &t.review {
        let verdict = review["verdict"].as_str().unwrap_or("?");
        let tone = match verdict {
            "approve" => "ok",
            "changes" => "warn",
            "pending" => "",
            _ => "error",
        };
        let label = match verdict {
            "approve" => "✓ review: approve".to_owned(),
            "pending" => "review: running…".to_owned(),
            other => format!("review: {other}"),
        };
        badges.push(json!({ "label": label, "tone": tone }));
    }
    if !badges.is_empty() {
        lines.push(json!({ "type": "badges", "items": badges }));
    }
    if let Some(findings) = t.review.as_ref().and_then(|r| r["findings"].as_array()) {
        for f in findings {
            let severity = f["severity"].as_str().unwrap_or("note");
            let at = match (f["file"].as_str(), f["line"].as_u64()) {
                (Some(file), Some(line)) => format!("{file}:{line}"),
                (Some(file), None) => file.to_owned(),
                _ => String::new(),
            };
            let text = f["text"].as_str().unwrap_or_default();
            lines.push(json!({ "type": "entry", "tag": severity,
                "tone": match severity { "high" => "error", "medium" => "warn", _ => "" },
                "text": if at.is_empty() { text.to_owned() } else { format!("{at} — {text}") },
                "detail": text }));
        }
    }
    if let Some(note) = &t.note {
        lines.push(json!({ "type": "markdown", "text": format!("**Not merged:** {note}") }));
    }
    if t.confirm_discard {
        lines.push(json!({ "type": "markdown", "text": "**Discard?** This deletes the worktree and the branch, with any work not merged." }));
        lines.push(button("Yes, discard", "discard", "danger"));
        lines.push(button("Keep", "keep", ""));
    } else if !t.conflicts.is_empty() {
        lines.push(json!({ "type": "markdown", "text": format!("**Conflicts** with your branch in: {}", t.conflicts.join(", ")) }));
        lines.push(button("Ask agent to rebase", "rebase", "primary"));
        lines.push(button("Discard", "discard", "danger"));
    } else if t.mergeable() {
        let checked = factory_gated(t, factory);
        let gated = t.repo.as_deref().is_some_and(gated);
        let passed = checked && still_passes(t);
        lines.push(button(
            if passed {
                if gated { "Run eval & merge" } else { "Merge" }
            } else if checked {
                "Check & merge"
            } else if gated {
                "Run eval & merge"
            } else {
                "Merge"
            },
            "merge",
            "primary",
        ));
        if checked {
            lines.push(button(
                if passed { "Check again" } else { "Check" },
                "check",
                "",
            ));
        }
        lines.push(button("Discard", "discard", "danger"));
    } else if t.worktree_exists() {
        lines.push(button(
            if t.status == Status::Failed {
                "Discard"
            } else {
                "Clean up"
            },
            "discard",
            "danger",
        ));
    } else {
        lines.push(button("Dismiss", "dismiss", ""));
    }
    if t.kind == Kind::Subagent {
        lines.push(json!({ "type": "button", "label": "Open session", "open": { "kind": "session", "id": t.child_session.clone().unwrap_or_else(|| t.session.clone()) }, "tone": "quiet" }));
    }
    if let Some(session) = t.review.as_ref().and_then(|r| r["session"].as_str()) {
        lines.push(json!({ "type": "button", "label": "Open review", "open": { "kind": "session", "id": session }, "tone": "quiet" }));
    }
    json!({ "type": "panel", "title": t.title, "children": lines })
}

/// `task.list` for `session`. Every session shares the task folder, but
/// only its own tasks (added there, or a subagent it started or is) are its
/// work. Other sessions' tasks are listed only with `all`, marked with their
/// session, so a model doesn't take up a task that belongs to another one:
/// those are the open ones only ([`open`]), newest first, at most
/// [`MAX_OTHER_ROWS`], as compact rows (no branch, worktree, files or note).
fn list(tasks: Vec<Task>, session: &str, all: bool) -> Value {
    let (mine, others): (Vec<Task>, Vec<Task>) = tasks
        .into_iter()
        .partition(|t| t.session == session || t.child_session.as_deref() == Some(session));
    let row = |t: &Task| {
        json!({ "id": t.id, "title": cut_title(&t.title, MINE_TITLE_MAX), "status": t.status, "kind": t.kind,
                "branch": t.branch, "worktree": t.worktree, "files": t.files.len(),
                "ready_to_merge": t.mergeable(), "note": t.note })
    };
    let mut out = json!({ "tasks": mine.iter().map(row).collect::<Vec<_>>() });
    if all {
        let open: Vec<&Task> = others.iter().filter(|t| open(t)).collect();
        let mut newest = open.clone();
        newest.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
        let rows: Vec<Value> = newest
            .iter()
            .take(MAX_OTHER_ROWS)
            .map(|t| {
                json!({ "id": t.id, "title": cut_title(&t.title, OTHER_TITLE_MAX), "status": t.status,
                        "session": t.session, "ready_to_merge": t.mergeable() })
            })
            .collect();
        let more = open.len().saturating_sub(rows.len());
        let closed = others.len() - open.len();
        let mut note = String::from(
            "other_sessions are other sessions' work: not yours to continue unless the user asks.",
        );
        if more > 0 || closed > 0 {
            note.push_str(&format!("\n{more} more open, {closed} closed not shown."));
        }
        out["other_sessions"] = json!(rows);
        out["note"] = json!(note);
    } else if !others.is_empty() {
        out["note"] = json!(format!(
            "{} task(s) of other sessions are not shown (all: true lists them).",
            others.len()
        ));
    }
    out
}

/// Other sessions' open tasks `task.list {all: true}` shows at most; the
/// caller's own keep every one.
const MAX_OTHER_ROWS: usize = 30;
/// A title's cap: the caller's own rows, and other sessions' compact ones.
const MINE_TITLE_MAX: usize = 120;
const OTHER_TITLE_MAX: usize = 80;

/// A task is still open while it can be worked on or merged: pending, done
/// (its branch waits for a merge) or merging. Merged, discarded and failed
/// tasks are closed, and so are todos (they have their own listing:
/// `task.list {todos: true}`).
fn open(t: &Task) -> bool {
    matches!(t.status, Status::Pending | Status::Done | Status::Merging)
}

/// `title` cut to `max` chars with an ellipsis.
fn cut_title(title: &str, max: usize) -> String {
    if title.chars().count() <= max {
        return title.to_owned();
    }
    let mut out: String = title.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// At most this many proposals per turn (ADR 0032 decision 2).
pub const MAX_PROPOSALS: usize = 3;
/// A todo's context is cut at this many bytes, with a marker.
pub const MAX_CONTEXT: usize = 4 * 1024;

/// A title for comparing: lowercase words, punctuation dropped.
pub fn normal_title(title: &str) -> String {
    title
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `text` cut at [`MAX_CONTEXT`] bytes (on a char boundary) with a marker.
fn capped(text: &str) -> String {
    if text.len() <= MAX_CONTEXT {
        return text.to_owned();
    }
    let mut at = MAX_CONTEXT;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    format!(
        "{}\n\n[... context cut at {MAX_CONTEXT} bytes; {} more dropped]",
        &text[..at],
        text.len() - at
    )
}

/// What a proposal did (ADR 0032 decisions 2 and 3).
#[derive(Debug, PartialEq)]
pub enum Proposed {
    /// A new todo.
    New(Task),
    /// An open todo with the same title in the same repo: one more
    /// occurrence, the context appended.
    Merged(Task),
    /// A todo with that title was denied: not proposed again.
    Denied(Task),
}

/// Files a proposal against the todos in `existing`: a new todo, or the
/// open (proposed or researching) one with the same normalised title in
/// the same repo, or the denied one.
pub fn propose(existing: &[Task], mut todo: Task, now: DateTime<Utc>) -> Proposed {
    let key = normal_title(&todo.title);
    let same =
        |t: &&Task| t.kind == Kind::Todo && t.repo == todo.repo && normal_title(&t.title) == key;
    if let Some(open) = existing
        .iter()
        .filter(same)
        .find(|t| matches!(t.status, Status::Proposed | Status::Researching))
    {
        let mut t = open.clone();
        t.occurrences = t.occurrences.max(1) + 1;
        if !todo.context.trim().is_empty() {
            let more = format!(
                "{}\n\n### Seen again {} (session {})\n{}",
                t.context,
                now.format("%Y-%m-%d %H:%M"),
                todo.session.chars().take(8).collect::<String>(),
                todo.context
            );
            t.context = capped(&more);
        }
        if t.prompt.is_none() {
            t.prompt = todo.prompt.take();
        }
        return Proposed::Merged(t);
    }
    if let Some(denied) = existing
        .iter()
        .filter(same)
        .filter(|t| t.status == Status::Denied)
        .max_by_key(|t| t.updated)
    {
        return Proposed::Denied(denied.clone());
    }
    todo.context = capped(&todo.context);
    todo.occurrences = 1;
    Proposed::New(todo)
}

/// What a todo's session starts on: its prompt, or its title and context;
/// for Plan, a request to research first.
pub fn todo_task(todo: &Task, plan: bool) -> String {
    let body = match &todo.prompt {
        Some(p) if !p.trim().is_empty() => p.clone(),
        _ => format!("{}\n\n{}", todo.title, todo.context),
    };
    let body = format!(
        "{body}\n\n(From the todo `{}`{}.) When you finish this todo, mark it done with `task.done {{id: {}}}`.",
        todo.id,
        todo.category
            .map(|c| format!(", a {}", c.label()))
            .unwrap_or_default(),
        todo.id
    );
    if plan {
        format!("Research this before anything is built.\n\n{body}")
    } else {
        body
    }
}

/// A repo named by a tool's `repo`: relative to `workspace`, then its git
/// root when it is in one (else the plain path).
fn repo_path(workspace: &Path, repo: &str) -> PathBuf {
    let p = PathBuf::from(repo);
    let p = if p.is_absolute() {
        p
    } else {
        workspace.join(p)
    };
    git(&p, &["rev-parse", "--show-toplevel"]).map_or(p, PathBuf::from)
}

/// Whose todos `task.list {todos: true}` lists: the input's `repo`, else
/// the git root of `workspace`; `None` (every repo's) when the workspace
/// is not in a repo, like the main session's.
fn todos_repo(workspace: &Path, input: &Value) -> Option<PathBuf> {
    match input["repo"]
        .as_str()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(r) => Some(repo_path(workspace, r)),
        None => git(workspace, &["rev-parse", "--show-toplevel"])
            .ok()
            .map(PathBuf::from),
    }
}

/// `task.list {todos: true}`: the open todos (proposed, researching,
/// accepted) for `repo` (every repo's with `None`), newest first; with
/// `all`, done and denied too.
fn todo_list(tasks: Vec<Task>, repo: Option<&Path>, all: bool) -> Value {
    let mut open: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.kind == Kind::Todo)
        .filter(|t| {
            all || matches!(
                t.status,
                Status::Proposed | Status::Researching | Status::Accepted
            )
        })
        .filter(|t| repo.is_none() || t.repo.as_deref() == repo)
        .collect();
    open.sort_by_key(|t| std::cmp::Reverse(t.created));
    let rows: Vec<Value> = open
        .iter()
        .map(|t| {
            json!({ "id": t.id, "title": t.title, "status": t.status, "category": t.category,
                    "occurrences": t.occurrences, "session": t.session, "prompt": t.prompt,
                    "context": t.context, "child_session": t.child_session })
        })
        .collect();
    json!({ "todos": rows })
}

/// Why a task can't be checked or merged (`what`) now.
fn not_ready(t: &Task, what: &str) -> String {
    let short = |s: &str| s.chars().take(8).collect::<String>();
    match t.status {
        Status::Pending => format!(
            "`{}` is still running (session {}): {what} it when it finishes.",
            t.id,
            short(t.child_session.as_deref().unwrap_or(&t.session))
        ),
        Status::Merging => format!("`{}` is already being checked or merged.", t.id),
        Status::Merged => format!("`{}` is already merged.", t.id),
        Status::Done if t.files.is_empty() => {
            format!("`{}` changed no files: there is nothing to {what}.", t.id)
        }
        other => format!("`{}` has nothing to {what} ({other:?}).", t.id),
    }
}

/// How many tasks want attention: running, or done and waiting to merge.
pub fn attention(tasks: &[Task]) -> usize {
    tasks
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                Status::Pending | Status::Merging | Status::Proposed
            ) || t.mergeable()
        })
        .count()
}

pub struct TasksPlugin {
    manifest: Manifest,
    session: String,
    workspace: PathBuf,
    home: PathBuf,
    factory: bool,
    /// The global host's instance (ADR 0038): no repo of its own.
    global: bool,
    /// The daemon, to start a todo's session (ADR 0032 decision 5).
    orchestrator: Option<Arc<dyn crate::orchestrator::Orchestrator>>,
}

impl TasksPlugin {
    pub fn new(session: String, workspace: PathBuf, home: PathBuf) -> Self {
        Self {
            manifest: Manifest::new(ID, env!("CARGO_PKG_VERSION"))
                .provides(svc("tool@1"))
                .provides(svc("ui@1"))
                .provides(svc("tasks@1"))
                .optionally(svc("sessions@1")),
            session,
            workspace,
            home,
            factory: false,
            global: false,
            orchestrator: None,
        }
    }

    /// The global host's instance (ADR 0038): imports every repo's
    /// worktrees, and its buttons act on each task's own repo and session.
    pub fn global(mut self, on: bool) -> Self {
        self.global = on;
        self
    }

    /// With the software factory's gate (ADR 0026).
    pub fn factory(mut self, on: bool) -> Self {
        self.factory = on;
        self
    }

    /// The daemon's orchestrator, for starting todos' sessions.
    pub fn orchestrator(
        mut self,
        orchestrator: Option<Arc<dyn crate::orchestrator::Orchestrator>>,
    ) -> Self {
        self.orchestrator = orchestrator;
        self
    }
}

struct Shared {
    ctx: Context,
    store: Store,
    session: String,
    workspace: PathBuf,
    home: PathBuf,
    /// The factory's gate is on (ADR 0026).
    factory: bool,
    /// The global host's instance (ADR 0038).
    global: bool,
    /// The last tree emitted, so an unchanged view is not logged again.
    last: Mutex<String>,
    orchestrator: Option<Arc<dyn crate::orchestrator::Orchestrator>>,
    /// Todo forms open in this session's panel (Edit, Deny).
    forms: Mutex<Forms>,
    /// `(turn, proposals in it)`: the per-turn limit (ADR 0032).
    proposals: Mutex<(u64, usize)>,
    /// User turns seen (`session.user`), for that limit and `source_turn`.
    turns: std::sync::atomic::AtomicU64,
}

impl Plugin for TasksPlugin {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
        let shared = Arc::new(Shared {
            ctx: ctx.clone(),
            store: Store::new(&self.home),
            session: self.session.clone(),
            workspace: self.workspace.clone(),
            home: self.home.clone(),
            factory: self.factory,
            global: self.global,
            last: Mutex::new(String::new()),
            orchestrator: self.orchestrator.clone(),
            forms: Mutex::new(Forms::new()),
            proposals: Mutex::new((0, 0)),
            turns: std::sync::atomic::AtomicU64::new(0),
        });
        let s = Arc::clone(&shared);
        ctx.on("session.user", move |_| {
            s.turns.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async {}
        })?;
        let s = Arc::clone(&shared);
        ctx.on("subagent.started", move |e| {
            let s = Arc::clone(&s);
            async move { s.started(&e.payload) }
        })?;
        let s = Arc::clone(&shared);
        ctx.on("subagent.finished", move |e| {
            let s = Arc::clone(&s);
            async move { s.finished(&e.payload) }
        })?;
        // A merge by other means (`self.merge`, `git.*`): look again, so the
        // merged task is marked and its worktree and branch go.
        let s = Arc::clone(&shared);
        ctx.on("tool.call.finished", move |e| {
            let s = Arc::clone(&s);
            async move {
                let name = e.payload["name"].as_str().unwrap_or_default();
                if e.payload["status"] == "ok" && (name == "self.merge" || name.starts_with("git."))
                {
                    let _ = tokio::task::spawn_blocking(move || s.publish()).await;
                }
            }
        })?;
        ctx.provide(svc("tool@1"), Arc::new(Tools(Arc::clone(&shared))))?;
        ctx.provide(svc("ui@1"), Arc::new(Ui(Arc::clone(&shared))))?;
        ctx.provide(svc("tasks@1"), Arc::new(TasksService(Arc::clone(&shared))))?;
        // Redraw when any session changes a task (a short debounce: one
        // write is a temp file and a rename).
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let _ = std::fs::create_dir_all(&shared.store.dir);
        let mut watcher = notify::recommended_watcher(move |_: notify::Result<notify::Event>| {
            let _ = tx.send(());
        })?;
        watcher.watch(&shared.store.dir, RecursiveMode::NonRecursive)?;
        let keep = Mutex::new(Some(watcher));
        ctx.on_dispose(move || drop(keep.lock().unwrap_or_else(PoisonError::into_inner).take()))?;
        let s = Arc::clone(&shared);
        let cancel = ctx.cancel_token();
        ctx.spawn(async move {
            let first = Arc::clone(&s);
            let _ = tokio::task::spawn_blocking(move || {
                let imported = if first.global {
                    import_all(&first.home, &first.store, &first.session)
                } else {
                    import(&first.workspace, &first.home, &first.store, &first.session)
                };
                for task in imported {
                    first.changed(&task);
                }
                first.publish();
            })
            .await;
            // Ends when the plugin unloads (not after the 2 s grace period).
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    got = rx.recv() => if got.is_none() { break },
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                while rx.try_recv().is_ok() {}
                let s = Arc::clone(&s);
                let _ = tokio::task::spawn_blocking(move || s.publish()).await;
            }
        })?;
        Ok(())
    }
}

impl Shared {
    fn emit(&self, topic: &str, payload: Value) {
        if let Err(error) = self.ctx.emit(topic, payload) {
            tracing::warn!(%error, topic, "tasks: could not log");
        }
    }

    fn changed(&self, task: &Task) {
        self.emit(
            "task.changed",
            json!({ "id": task.id, "status": task.status, "title": task.title }),
        );
    }

    /// Writes a task, logs it, redraws.
    fn put(&self, task: &mut Task) -> Result<(), String> {
        self.store.put(task)?;
        self.changed(task);
        self.publish();
        Ok(())
    }

    /// Emits the view if it changed. Tasks merged by other means (by hand,
    /// `self.merge`) are marked merged on the way.
    fn publish(&self) {
        let mut tasks = self.store.all();
        for t in tasks.iter_mut().filter(|t| t.mergeable()) {
            if let (Some(repo), Some(base), Some(branch)) = (&t.repo, &t.base, &t.branch)
                && merged(repo, base, branch)
            {
                t.status = Status::Merged;
                // Its work is on the base now: the worktree and branch go,
                // unless something uncommitted is left in it.
                if let Err(error) = remove(t, &self.home, false) {
                    t.note = Some(format!("merged; not cleaned up: {error}"));
                }
                let mut copy = t.clone();
                if self.store.put(&mut copy).is_ok() {
                    self.changed(&copy);
                    self.emit(
                        "task.merged",
                        json!({ "id": t.id, "into": base, "by": "other" }),
                    );
                }
            }
        }
        let tree = self.tree(&tasks);
        let n = attention(&tasks);
        let title = if n > 0 {
            format!("Tasks {n}")
        } else {
            "Tasks".into()
        };
        let key = format!("{title}{tree}");
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if *last == key {
            return;
        }
        *last = key;
        drop(last);
        self.emit(
            "ui.view.updated",
            json!({ "plugin": ID, "view": VIEW, "tree": tree, "region": "global", "title": title }),
        );
    }

    fn started(&self, p: &Value) {
        let branch = p["branch"].as_str().map(str::to_owned);
        let child = p["child"].as_str().map(str::to_owned);
        let Some(id) = branch.as_deref().and_then(branch_id).or_else(|| {
            child
                .as_deref()
                .map(|c| format!("child-{}", c.chars().take(12).collect::<String>()))
        }) else {
            return;
        };
        // The repo the work merges into: the event's (a pipeline on another
        // repo), else this session's.
        let checkout = match (p["repo"].as_str(), p["base"].as_str()) {
            (Some(repo), Some(base)) => Some((PathBuf::from(repo), base.to_owned())),
            _ => checkout_of(&self.workspace),
        };
        let mut task = Task {
            id,
            title: p["task"]
                .as_str()
                .and_then(|t| t.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or("subagent task")
                .chars()
                .take(120)
                .collect(),
            kind: Kind::Subagent,
            status: Status::Pending,
            session: self.session.clone(),
            child_session: child,
            repo: checkout.as_ref().map(|c| c.0.clone()),
            base: checkout.map(|c| c.1),
            worktree: branch
                .as_ref()
                .and(p["workspace"].as_str().map(PathBuf::from)),
            branch,
            ..Task::default()
        };
        if let Err(error) = self.put(&mut task) {
            tracing::warn!(%error, "tasks: could not record a subagent");
        }
    }

    fn finished(&self, p: &Value) {
        let id = p["branch"].as_str().and_then(branch_id).or_else(|| {
            p["child"]
                .as_str()
                .map(|c| format!("child-{}", c.chars().take(12).collect::<String>()))
        });
        let Some(mut task) = id.and_then(|id| self.store.get(&id)) else {
            return;
        };
        task.status = if p["status"] == "ok" {
            Status::Done
        } else {
            Status::Failed
        };
        task.summary = p["summary"].as_str().unwrap_or_default().to_owned();
        task.commit = p["commit"].as_str().map(str::to_owned).or(task.commit);
        task.files = match (&task.repo, &task.base, &task.branch) {
            (Some(repo), Some(base), Some(branch)) => changed_files(repo, base, branch),
            _ => Vec::new(),
        };
        if let Err(error) = self.put(&mut task) {
            tracing::warn!(%error, "tasks: could not record a finished subagent");
        }
    }

    /// A button's check or merge that stopped on an error before it said
    /// why on the card: the card says it, and offers the buttons again.
    fn stopped(&self, id: &str, why: String) {
        if let Some(mut t) = self.store.get(id).filter(|t| t.status == Status::Merging) {
            t.status = Status::Done;
            t.note = Some(why);
            if let Err(error) = self.put(&mut t) {
                tracing::warn!(%error, id, "tasks: could not record why it stopped");
            }
        }
    }

    /// The view for this session (its repo's todos first, its open forms).
    fn tree(&self, tasks: &[Task]) -> Value {
        let forms = self
            .forms
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // The global host has no repo to put first.
        let repo = if self.global { None } else { self.repo() };
        tree_full(tasks, self.factory, repo.as_deref(), &forms, Utc::now())
    }

    /// Opens (`Some`) or closes a todo's form, and redraws.
    fn form(&self, id: &str, which: Option<&str>) {
        {
            let mut forms = self.forms.lock().unwrap_or_else(PoisonError::into_inner);
            match which {
                Some(w) => forms.insert(id.to_owned(), w.to_owned()),
                None => forms.remove(id),
            };
        }
        self.publish();
    }

    /// A todo triaged (a button or an agent): `task.triaged` on this session's log.
    fn triaged(&self, todo: &Task, action: &str, reason: Option<&str>) {
        let _ = self.ctx.emit(
            "task.triaged",
            json!({ "id": todo.id, "action": action, "reason": reason }),
        );
    }

    /// Triages a todo (a button or an agent): `done`, `deny` or `reopen`
    /// (back to proposed, its session forgotten). Records who and why, and
    /// logs `task.triaged`.
    fn resolve_todo(
        &self,
        todo: &mut Task,
        action: &str,
        reason: Option<&str>,
    ) -> Result<(), String> {
        if todo.kind != Kind::Todo {
            return Err(format!("`{}` is not a todo", todo.id));
        }
        match action {
            "done" => todo.status = Status::Done,
            "deny" => todo.status = Status::Denied,
            "reopen" => {
                todo.status = Status::Proposed;
                todo.child_session = None;
            }
            other => return Err(format!("unknown todo action {other}")),
        }
        let reason = reason.map(str::trim).filter(|r| !r.is_empty());
        todo.resolution = Some(Resolution {
            action: action.to_owned(),
            by: self.session.clone(),
            at: Some(Utc::now()),
            reason: reason.map(str::to_owned),
        });
        self.put(todo)?;
        self.triaged(todo, action, reason);
        Ok(())
    }

    /// The live session a started todo (accepted or researching) is locked
    /// by: its `child_session`, while the daemon lists it and it is not
    /// stopped. `None` when nothing holds it (no orchestrator here, or the
    /// session is gone: a stale lock).
    async fn locked_by(&self, todo: &Task) -> Option<String> {
        if !matches!(todo.status, Status::Accepted | Status::Researching) {
            return None;
        }
        let child = todo.child_session.as_deref()?;
        let orchestrator = self.orchestrator.as_ref()?;
        orchestrator
            .list()
            .await
            .into_iter()
            .find(|info| {
                info.session_id == child && info.state != pdh_protocol::SessionState::Stopped
            })
            .map(|info| info.session_id)
    }

    /// Refuses an agent's change to a todo a live session is working on,
    /// unless the input says `force: true`.
    async fn check_lock(&self, todo: &Task, input: &Value) -> Result<(), String> {
        if input["force"] == true {
            return Ok(());
        }
        match self.locked_by(todo).await {
            Some(session) => Err(format!(
                "`{}` is locked by session {session} (still working on it). Pass `force: true` to override.",
                todo.id
            )),
            None => Ok(()),
        }
    }

    /// Edits a todo's `title`, `prompt`, `context` and `category`, those
    /// present in `fields`.
    fn edit_todo(&self, todo: &mut Task, fields: &Value) -> Result<(), String> {
        if todo.kind != Kind::Todo {
            return Err(format!("`{}` is not a todo", todo.id));
        }
        if let Some(t) = fields["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            todo.title = t.chars().take(120).collect();
        }
        if let Some(p) = fields["prompt"].as_str() {
            todo.prompt = Some(p.trim().to_owned()).filter(|p| !p.is_empty());
        }
        if let Some(c) = fields["context"]
            .as_str()
            .map(str::trim)
            .filter(|c| !c.is_empty())
        {
            todo.context = capped(c);
        }
        if let Some(c) = fields["category"].as_str() {
            todo.category = Some(Category::parse(c).ok_or_else(|| {
                format!("category is regression, finding, follow_up or idea, not `{c}`")
            })?);
        }
        self.put(todo)?;
        self.triaged(todo, "edit", None);
        Ok(())
    }

    /// Deletes a todo's file.
    fn delete_todo(&self, todo: &Task) -> Result<(), String> {
        if todo.kind != Kind::Todo {
            return Err(format!("`{}` is not a todo", todo.id));
        }
        self.store.remove(&todo.id)?;
        self.triaged(todo, "delete", None);
        self.publish();
        Ok(())
    }

    /// The git root of this session's workspace, or the workspace.
    fn repo(&self) -> Option<PathBuf> {
        let root = git(&self.workspace, &["rev-parse", "--show-toplevel"]).ok();
        Some(root.map_or_else(|| self.workspace.clone(), PathBuf::from))
    }

    /// The turn running now (1-based; 0 before the first).
    fn turn(&self) -> u64 {
        self.turns.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Start, Plan or Codemax a todo (ADR 0032 decision 5): a new session in
    /// its repo on its prompt, in the user's default mode, in plan mode, or
    /// with codemax on; the todo is accepted (researching for Plan), with
    /// the session.
    async fn start_todo(
        &self,
        todo: &mut Task,
        plan: bool,
        codemax: bool,
    ) -> Result<String, String> {
        if todo.kind != Kind::Todo {
            return Err(format!("`{}` is not a todo", todo.id));
        }
        let daemon = self
            .orchestrator
            .as_ref()
            .ok_or("starting a session needs the daemon (this session runs without one)")?;
        let repo = todo.repo.clone().filter(|r| r.is_dir());
        let workspace = match repo {
            Some(r) => r,
            // The global host's own folder is no place to work in.
            None if self.global => {
                return Err(format!(
                    "`{}`'s repo ({}) is not there: edit or delete the todo",
                    todo.id,
                    todo.repo
                        .as_deref()
                        .map_or_else(|| "none".to_owned(), |r| r.display().to_string())
                ));
            }
            None => self.workspace.clone(),
        };
        let task = todo_task(todo, plan);
        let id = daemon
            .start(
                &self.session,
                crate::orchestrator::Start {
                    workspace,
                    task,
                    title: Some(todo.title.clone()),
                    profile: None,
                    agent: None,
                    notify: false,
                    child: false,
                    mode: plan.then(|| "plan".to_owned()),
                    patches: Vec::new(),
                    codemax: codemax.then_some(true),
                    code_mode: None,
                    auto_merge: None,
                },
            )
            .await?;
        let action = if plan {
            "plan"
        } else if codemax {
            "codemax"
        } else {
            "start"
        };
        todo.status = if plan {
            Status::Researching
        } else {
            Status::Accepted
        };
        todo.child_session = Some(id.clone());
        todo.resolution = Some(Resolution {
            action: action.into(),
            by: self.session.clone(),
            at: Some(Utc::now()),
            reason: None,
        });
        self.put(todo)?;
        let _ = self.ctx.emit(
            "task.triaged",
            json!({ "id": todo.id, "action": action, "session": id }),
        );
        Ok(id)
    }

    /// `task.propose` (ADR 0032 decisions 2 and 3).
    fn propose(&self, input: &Value) -> Result<Value, String> {
        let text = |k: &str| {
            input[k]
                .as_str()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let title = text("title").ok_or("needs `title`")?;
        let context =
            text("context").ok_or("needs `context`: what you saw, where, and why it matters")?;
        let category = match input["category"].as_str() {
            Some(c) => Category::parse(c).ok_or_else(|| {
                format!("category is regression, finding, follow_up or idea, not {c:?}")
            })?,
            None => return Err("needs `category`: regression, finding, follow_up or idea".into()),
        };
        let turn = self.turn();
        {
            let mut counted = self
                .proposals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if counted.0 != turn {
                *counted = (turn, 0);
            }
            if counted.1 >= MAX_PROPOSALS {
                return Err(format!(
                    "{MAX_PROPOSALS} todos proposed this turn already: that is the limit. Mention anything else in your answer."
                ));
            }
            counted.1 += 1;
        }
        let repo = match text("repo") {
            Some(r) => Some(repo_path(&self.workspace, &r)),
            None => self.repo(),
        };
        let todo = Task {
            id: format!("todo-{}", &uuid::Uuid::now_v7().simple().to_string()[20..]),
            title: title.chars().take(120).collect(),
            kind: Kind::Todo,
            status: Status::Proposed,
            session: self.session.clone(),
            repo,
            context,
            prompt: text("prompt"),
            category: Some(category),
            source_turn: (turn > 0).then_some(turn),
            ..Task::default()
        };
        match propose(&self.store.all(), todo, Utc::now()) {
            Proposed::New(mut t) => {
                self.put(&mut t)?;
                let _ = self.ctx.emit(
                    "task.proposed",
                    json!({ "id": t.id, "title": t.title, "category": t.category, "repo": t.repo }),
                );
                Ok(json!({ "id": t.id, "status": "proposed" }))
            }
            Proposed::Merged(mut t) => {
                self.put(&mut t)?;
                let _ = self.ctx.emit(
                    "task.proposed",
                    json!({ "id": t.id, "title": t.title, "merged": true, "occurrences": t.occurrences }),
                );
                Ok(
                    json!({ "id": t.id, "status": t.status, "merged": true, "occurrences": t.occurrences,
                           "note": "an open todo with this title exists; your context was added to it" }),
                )
            }
            Proposed::Denied(t) => {
                let reason = t
                    .resolution
                    .as_ref()
                    .and_then(|r| r.reason.clone())
                    .unwrap_or_else(|| "no reason given".into());
                Err(format!(
                    "denied before: {reason} (todo {}). Don't propose it again.",
                    t.id
                ))
            }
        }
    }

    fn task(&self, input: &Value) -> Result<Task, String> {
        let id = input["id"]
            .as_str()
            .ok_or("needs `id` (task.list shows them)")?;
        self.store.get(id).ok_or_else(|| format!("no task {id}"))
    }

    /// Runs the factory's checks and review on a task without merging
    /// (the **Check** button, `task.check`).
    async fn check(self: &Arc<Self>, id: &str, which: Which) -> Result<String, String> {
        let task = self.store.get(id).ok_or_else(|| format!("no task {id}"))?;
        if !task.mergeable() {
            return Err(not_ready(&task, "check"));
        }
        let mut guard = Unstick::arm(self, id, "check");
        let out = self.check_task(task, which).await;
        guard.disarm();
        if let Err(why) = &out {
            self.stopped(id, why.clone());
        }
        out
    }

    /// [`Self::check`] on a task already found mergeable (the button marks
    /// it started first).
    async fn check_task(self: &Arc<Self>, mut task: Task, which: Which) -> Result<String, String> {
        // Say why nothing would run, rather than "passed".
        let why = if !self.factory && self.global {
            Some("the factory is off: switch on the factory patch in Settings → Plugins".to_owned())
        } else if !self.factory {
            Some("the factory is off in this session: turn it on with /patch factory".to_owned())
        } else if !task
            .repo
            .as_deref()
            .is_some_and(|r| r.join(crate::project::FILE).is_file())
        {
            Some(format!("this repo has no {}", crate::project::FILE))
        } else {
            None
        };
        if let Some(why) = why {
            task.status = Status::Done;
            task.note = Some(why.clone());
            self.put(&mut task)?;
            return Err(why);
        }
        let before = fingerprint(&task);
        let ran = self.gates(&mut task, which).await?;
        task.status = Status::Done;
        task.note = None;
        self.record_pass(&mut task, before, &ran);
        self.put(&mut task)?;
        Ok(format!("{} passed: Merge reuses them", ran.join(" and ")))
    }

    /// Records the parts that passed for `before` (the fingerprint when
    /// they started), if nothing moved meanwhile; adds to an earlier pass
    /// of the same commit and project file.
    fn record_pass(&self, task: &mut Task, before: Option<Value>, ran: &[&str]) {
        let Some(before) = before.filter(|b| Some(b) == fingerprint(task).as_ref()) else {
            return;
        };
        let mut parts: Vec<String> = covered(task.passed.as_ref(), Some(&before))
            .into_iter()
            .map(str::to_owned)
            .collect();
        for p in ran {
            if !parts.iter().any(|x| x == p) {
                parts.push((*p).to_owned());
            }
        }
        if let Some(c) = before["commit"].as_str() {
            task.commit = Some(c.to_owned());
        }
        task.passed = Some(
            json!({ "commit": before["commit"], "project": before["project"], "parts": parts }),
        );
    }

    /// The factory's gates (ADR 0026), those `which` asks for: the
    /// project's checks, the eval gate, then the review. Answers the parts
    /// that ran (`checks`, `review`). Leaves the task Done with the reason
    /// when one fails.
    async fn gates(
        self: &Arc<Self>,
        task: &mut Task,
        which: Which,
    ) -> Result<Vec<&'static str>, String> {
        let mut ran = Vec::new();
        let (Some(repo), Some(wt)) = (task.repo.clone(), task.worktree.clone()) else {
            return Ok(ran);
        };
        let project = if self.factory {
            match crate::project::Project::load(&repo) {
                Ok(p) => p,
                Err(e) => return self.blocked(task, e),
            }
        } else {
            None
        };
        if which.checks
            && let Some(checks) = project.as_ref().and_then(|p| p.checks.clone())
        {
            self.run_checks(task, &wt, &checks).await?;
            ran.push("checks");
        }
        if which.eval {
            self.eval_gate(task).await?;
        }
        if which.review
            && let Some(review) = project.as_ref().and_then(|p| p.review.clone())
        {
            self.review(task, &repo, &wt, &review).await?;
            ran.push("review");
        }
        Ok(ran)
    }

    /// Sets the task back to Done with `why`, and fails with it.
    fn blocked<T>(&self, task: &mut Task, why: String) -> Result<T, String> {
        task.status = Status::Done;
        task.note = Some(why.clone());
        self.put(task)?;
        Err(why)
    }

    async fn run_checks(
        self: &Arc<Self>,
        task: &mut Task,
        wt: &Path,
        checks: &crate::project::Checks,
    ) -> Result<(), String> {
        task.status = Status::Merging;
        task.note = Some("checks: starting…".into());
        task.checks = None;
        task.passed = None;
        self.put(task)?;
        let log = self.store.dir.join(format!("{}.checks.log", task.id));
        let file = Mutex::new(std::fs::File::create(&log).ok());
        let sink = |_: &'static str, line: &str| {
            use std::io::Write;
            if let Some(f) = file.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
                let _ = f.write_all(line.as_bytes());
            }
        };
        let me = Arc::clone(self);
        let id = task.id.clone();
        let started = move |name: &str| {
            if let Some(mut t) = me.store.get(&id) {
                t.note = Some(format!("checks: {name}…"));
                let _ = me.put(&mut t);
            }
        };
        let checked = crate::project::check(checks, wt, &started, &sink).await;
        if let Some(t) = self.store.get(&task.id) {
            *task = t;
        }
        let commit = task.commit.clone();
        self.emit(
            "task.checks",
            json!({ "id": task.id, "commit": commit, "passed": checked.passed,
                    "results": checked.results, "log": log }),
        );
        let failed = checked.failed().map(str::to_owned);
        task.checks = Some(checked);
        match failed {
            Some(name) => self.blocked(task, format!("{name} failed (see {})", log.display())),
            None => Ok(()),
        }
    }

    /// The task's change reviewed by a reviewer session (`sessions@1`).
    async fn review(
        self: &Arc<Self>,
        task: &mut Task,
        repo: &Path,
        wt: &Path,
        review: &crate::project::Review,
    ) -> Result<(), String> {
        let Some(sessions) = self.ctx.inject(&svc("sessions@1")).ok().flatten() else {
            return self.blocked(
                task,
                "the review needs the factory patch (sessions@1)".into(),
            );
        };
        let (Some(base), Some(branch)) = (task.base.clone(), task.branch.clone()) else {
            return Ok(());
        };
        // A review of this commit that paused (waiting for you to continue
        // its reviewer) is taken up again, not started over.
        let commit = fingerprint(task).map(|f| f["commit"].clone());
        let earlier = task.review.clone();
        task.status = Status::Merging;
        task.note = Some("review: starting the reviewer…".into());
        task.review = None;
        task.passed = None;
        self.put(task)?;
        let me = Arc::clone(self);
        let id = task.id.clone();
        let started = move |session: &str| {
            if let Some(mut t) = me.store.get(&id) {
                t.note = Some("review: the reviewer is reading the change…".into());
                t.review = Some(json!({ "verdict": "pending", "session": session }));
                let _ = me.put(&mut t);
            }
        };
        let of = crate::project::ReviewOf {
            repo,
            worktree: wt,
            base: &base,
            head: &branch,
            title: &task.title.clone(),
            summary: &task.summary.clone(),
        };
        let reviewed = crate::project::review_or_resume(
            sessions.as_ref(),
            &of,
            review,
            earlier.as_ref(),
            commit.as_ref(),
            &started,
        )
        .await;
        if let Some(t) = self.store.get(&task.id) {
            *task = t;
        }
        let verdict = match reviewed {
            Ok(v) => v,
            Err(why) => {
                if let Some(r) = task.review.as_mut() {
                    r["verdict"] = json!("failed");
                }
                return self.blocked(task, why);
            }
        };
        // Paused at max_steps: no verdict yet, and not a failed review. The
        // merge waits for you to continue the reviewer's session (a Check
        // or Merge then takes it up again, for the same commit).
        if verdict["paused"] == true {
            let why = crate::project::blocked_by(review, &verdict).unwrap_or_default();
            let mut verdict = verdict;
            verdict["commit"] = commit.unwrap_or(Value::Null);
            task.review = Some(verdict);
            return self.blocked(task, why);
        }
        self.emit(
            "task.review",
            json!({ "id": task.id, "commit": task.commit, "verdict": verdict["verdict"],
                    "findings": verdict["findings"], "session": verdict["session"] }),
        );
        task.review = Some(verdict.clone());
        match crate::project::blocked_by(review, &verdict) {
            Some(why) => self.blocked(task, why),
            None => Ok(()),
        }
    }

    /// Merges a task, after the factory's gates and the eval gate when its
    /// repo has them. Returns what to tell the person or model.
    async fn merge(self: &Arc<Self>, id: &str) -> Result<String, String> {
        let task = self.store.get(id).ok_or_else(|| format!("no task {id}"))?;
        if !task.mergeable() {
            return Err(not_ready(&task, "merge"));
        }
        let mut guard = Unstick::arm(self, id, "merge");
        let out = self.merge_task(task).await;
        guard.disarm();
        if let Err(why) = &out {
            self.stopped(id, why.clone());
        }
        out
    }

    /// [`Self::merge`] on a task already found mergeable.
    async fn merge_task(self: &Arc<Self>, mut task: Task) -> Result<String, String> {
        let id = task.id.clone();
        let id = id.as_str();
        // Parts that passed for this commit under this project file (a
        // Check, a pipeline's check and review stages) are not run again;
        // the eval gate, which Check doesn't run, always is.
        let now = fingerprint(&task);
        let done = covered(task.passed.as_ref(), now.as_ref());
        let which = Which {
            checks: !done.contains(&"checks"),
            eval: true,
            review: !done.contains(&"review"),
        };
        let ran = self.gates(&mut task, which).await?;
        // Kept if the merge itself fails (conflicts): the next try reuses them.
        if self.factory {
            self.record_pass(&mut task, now, &ran);
        }
        self.merge_now(id, task).await
    }

    /// PDH's eval gate, for a repo that has one (`evals/baseline.json`).
    async fn eval_gate(self: &Arc<Self>, task: &mut Task) -> Result<(), String> {
        let id = task.id.clone();
        let id = id.as_str();
        if let (Some(repo), Some(wt), Some(branch)) = (
            task.repo.clone(),
            task.worktree.clone(),
            task.branch.clone(),
        ) && gated(&repo)
        {
            task.status = Status::Merging;
            task.note = Some("running the eval gate (build and evals)…".into());
            self.put(task)?;
            let commit = git(&repo, &["rev-parse", &branch])?;
            let config =
                crate::selfhost::Config::from_json(&json!({ "repo": repo }), self.home.clone());
            let judged =
                crate::selfhost::judge(&config, &wt, &commit, &crate::selfhost::quiet).await;
            let passed = judged.as_ref().map(|j| j.pass.is_some()).unwrap_or(false);
            self.emit(
                "task.gate",
                json!({ "id": id, "commit": commit, "passed": passed }),
            );
            if !passed {
                let why = match judged {
                    Ok(j) => j.gate.map_or_else(
                        || "the build failed".to_owned(),
                        |g| {
                            let why: Vec<String> = g
                                .regressions
                                .iter()
                                .map(|r| format!("{} {}", r.subject, r.rule))
                                .collect();
                            format!("the eval gate blocked it: {}", why.join("; "))
                        },
                    ),
                    Err(e) => e,
                };
                task.status = Status::Done;
                task.note = Some(why.clone());
                self.put(task)?;
                return Err(why);
            }
        }
        Ok(())
    }

    /// The merge itself, once the gates passed.
    async fn merge_now(self: &Arc<Self>, id: &str, mut task: Task) -> Result<String, String> {
        // The merge owns the task from here: a redraw meanwhile (which marks
        // tasks merged by other means) leaves a merging task alone.
        let before = task
            .repo
            .as_deref()
            .and_then(|repo| git(repo, &["rev-parse", "HEAD"]).ok());
        task.status = Status::Merging;
        task.note = Some("merging…".into());
        self.put(&mut task)?;
        let outcome = {
            let t = task.clone();
            tokio::task::spawn_blocking(move || merge(&t))
                .await
                .map_err(|e| e.to_string())?
        };
        match outcome {
            Ok(result) => {
                let fresh = matches!(result, Merged::Merged { .. });
                let said = match &result {
                    Merged::Merged {
                        commit,
                        into,
                        fast_forward,
                    } => {
                        self.emit("task.merged", json!({ "id": id, "commit": commit, "into": into, "fast_forward": fast_forward }));
                        format!(
                            "merged {} into {into}",
                            task.branch.clone().unwrap_or_default()
                        )
                    }
                    Merged::Already => "already merged".to_owned(),
                };
                task.status = Status::Merged;
                task.note = None;
                task.conflicts.clear();
                if let Err(error) = remove(&task, &self.home, false) {
                    task.note = Some(format!("merged; cleaning up failed: {error}"));
                }
                // The deploy's outcome rewrites the note when it ends, so
                // the merged task is saved before the deploy starts.
                let plan = if fresh {
                    self.deploy_plan(&task, before)
                } else {
                    None
                };
                if let Some(plan) = &plan
                    && task.note.is_none()
                {
                    task.note = Some(format!("merged; {}", plan.describe()));
                }
                self.put(&mut task)?;
                let planned = plan.as_ref().map(|p| format!("merged; {}", p.describe()));
                let deploying = plan.and_then(|plan| self.deploy_after(id, plan));
                if deploying.is_none() && planned.is_some() && task.note == planned {
                    task.note = Some("merged; the deploy could not start".into());
                    self.put(&mut task)?;
                }
                Ok(match deploying {
                    Some(deploying) => format!("{said}; {deploying}"),
                    None => said,
                })
            }
            Err(MergeError::Conflicts(files)) => {
                task.status = Status::Done;
                task.conflicts = files.clone();
                task.note = None;
                self.put(&mut task)?;
                Err(format!(
                    "conflicts with your branch in {}",
                    files.join(", ")
                ))
            }
            Err(MergeError::Refused(why)) => {
                task.status = Status::Done;
                task.note = Some(why.clone());
                self.put(&mut task)?;
                Err(why)
            }
        }
    }

    /// The repo's deploy steps for the merge just made (from `before` to
    /// the checkout's HEAD). `None` when nothing deploys.
    fn deploy_plan(
        &self,
        task: &Task,
        before: Option<String>,
    ) -> Option<crate::project::DeployPlan> {
        let repo = task.repo.clone()?;
        let before = before?;
        let after = git(&repo, &["rev-parse", "HEAD"]).ok()?;
        crate::project::plan_deploy(repo, before, after)
    }

    /// Starts `plan` for the merged task `id` (already saved); when it
    /// ends, the task's note says how it went. `None` when it could not
    /// start.
    fn deploy_after(
        self: &Arc<Self>,
        id: &str,
        plan: crate::project::DeployPlan,
    ) -> Option<String> {
        let me = Arc::clone(self);
        let id = id.to_owned();
        let source = json!({ "task": id });
        crate::project::start_deploy(&self.ctx, plan, source, move |d| {
            let Some(mut task) = me.store.get(&id) else {
                return;
            };
            task.note = Some(crate::project::deploy_note(d));
            if let Err(error) = me.put(&mut task) {
                tracing::warn!(%error, "tasks: could not record the deploy");
            }
        })
    }

    fn discard(&self, task: &mut Task) -> Result<(), String> {
        let force = task.status != Status::Merged;
        remove(task, &self.home, force)?;
        task.note = kept_branch_note(task);
        task.status = if task.status == Status::Merged {
            Status::Merged
        } else {
            Status::Discarded
        };
        task.confirm_discard = false;
        self.emit("task.discarded", json!({ "id": task.id }));
        self.put(task)
    }

    /// Ask agent to rebase from the global host (ADR 0038), which has no
    /// composer to put the request in: it goes to the session that made the
    /// task (queued if it is busy), else to a new session in the task's
    /// repo; the client opens that session.
    async fn rebase_elsewhere(&self, task: &Task) -> Result<Value, String> {
        let daemon = self
            .orchestrator
            .as_ref()
            .ok_or("asking an agent to rebase needs the daemon")?;
        let text = Self::rebase_message(task);
        let owner = Some(task.session.clone()).filter(|s| !s.is_empty() && *s != self.session);
        if let Some(owner) = owner {
            match daemon
                .send(&self.session, &owner, text.clone(), false, false)
                .await
            {
                Ok((how, _)) => {
                    return Ok(json!([
                        { "note": format!("Asked the session that made `{}` to rebase it ({how}).", task.id) },
                        { "action": { "kind": "open-session", "session": owner } },
                    ]));
                }
                Err(error) => {
                    tracing::info!(%error, id = task.id, "tasks: its session can't rebase; starting one");
                }
            }
        }
        let workspace = task
            .repo
            .clone()
            .filter(|r| r.is_dir())
            .ok_or_else(|| format!("`{}` has no repo to rebase in", task.id))?;
        let id = daemon
            .start(
                &self.session,
                crate::orchestrator::Start {
                    workspace,
                    task: text,
                    title: Some(format!("Rebase: {}", task.title)),
                    notify: false,
                    child: false,
                    ..Default::default()
                },
            )
            .await?;
        Ok(json!({ "action": { "kind": "open-session", "session": id } }))
    }

    /// What Ask agent to rebase sends.
    fn rebase_message(task: &Task) -> String {
        format!(
            "The task \"{}\" conflicts with {}: rebase it. Use agent.run with worktree=\"{}\" and the task: \
             run `git rebase {}` on branch {}, resolve the conflicts in {}, run the tests, and commit. \
             When it is done I will merge it from the Tasks panel.",
            task.title,
            task.base.clone().unwrap_or_default(),
            task.worktree.clone().unwrap_or_default().display(),
            task.base.clone().unwrap_or_default(),
            task.branch.clone().unwrap_or_default(),
            task.conflicts.join(", ")
        )
    }
}

/// Puts a task back to Done (with a note) if a `task.merge` or `task.check`
/// is dropped mid-await (the turn was cancelled) while the task is still
/// Merging, so later merges are not refused as "already being merged".
/// Armed by [`Unstick::arm`]; [`Unstick::disarm`] once the work returned.
struct Unstick {
    shared: Arc<Shared>,
    id: String,
    /// `merge` or `check`, for the note.
    what: &'static str,
    armed: bool,
}

impl Unstick {
    fn arm(shared: &Arc<Shared>, id: &str, what: &'static str) -> Self {
        Self {
            shared: Arc::clone(shared),
            id: id.to_owned(),
            what,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Unstick {
    fn drop(&mut self) {
        if self.armed {
            self.shared.stopped(
                &self.id,
                format!(
                    "the {} was cancelled before it finished: Merge or Check to start again",
                    self.what
                ),
            );
        }
    }
}

struct Tools(Arc<Shared>);

/// Whether an agent's `task.update`/`task.done` may move a todo this way
/// (the panel's buttons are not limited). A started todo's reopen or deny
/// is left to the lock (`Shared::check_lock`).
fn transition(todo: &Task, action: &str) -> Result<(), String> {
    let id = &todo.id;
    match (action, todo.status) {
        ("done", Status::Denied) => Err(format!(
            "`{id}` is denied already (use task.update with status `proposed` to reopen it)"
        )),
        ("deny", Status::Done) => Err(format!(
            "`{id}` is already done (use task.update with status `proposed` to reopen)"
        )),
        ("deny", Status::Denied) => Err(format!("`{id}` is already denied")),
        ("reopen", Status::Proposed) => Err(format!("`{id}` is already open")),
        (
            "done" | "deny" | "reopen",
            Status::Proposed
            | Status::Accepted
            | Status::Researching
            | Status::Done
            | Status::Denied,
        ) => Ok(()),
        (_, status) => Err(format!(
            "`{id}` is {status:?}: not a todo state for `{action}`"
        )),
    }
}

fn specs() -> Value {
    let id = json!({ "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] });
    json!([
        { "name": "task.add", "description": "Track a piece of your own work in the user's task list (pending until task.done). Subagent runs are tracked on their own.",
          "input_schema": { "type": "object", "properties": { "title": { "type": "string" } }, "required": ["title"] } },
        { "name": "task.propose", "description": "Propose work for later as a todo in the user's task list, for a person to start, research or deny: a failure unrelated to your task (a test that fails for other reasons, a regression), work the user set aside, or a follow-up you would otherwise only mention at the end. Not for the task in hand. Give what you saw and where (files, test names, short log excerpts) in `context`, and a ready-to-run `prompt` for the session that will do it. At most 3 per turn; a todo already open with the same title is merged, and one the user denied is not proposed again.",
          "input_schema": { "type": "object", "properties": {
              "title": { "type": "string", "description": "Short and specific, e.g. \"apple_sandbox_end_to_end times out under load\"." },
              "context": { "type": "string", "description": "Markdown, up to 4 KB: what was seen, where, why it matters." },
              "prompt": { "type": "string", "description": "The prompt a new session would start from." },
              "category": { "enum": ["regression", "finding", "follow_up", "idea"] },
              "repo": { "type": "string", "description": "The repo it is for (default: this session's workspace's)." } },
            "required": ["title", "context", "category"] } },
        { "name": "task.done", "description": "Mark a task you added, or a todo you finished, as done (or failed): records who closed it. For a todo, `failed: true` is refused — use `task.update` instead.",
          "input_schema": { "type": "object", "properties": { "id": { "type": "string" }, "summary": { "type": "string" }, "failed": { "type": "boolean" } }, "required": ["id"] } },
        { "name": "task.update", "description": "Change a todo (todos only, not tasks; no approval needed): edit its title, context, prompt or category, or triage it with `status`: `done` (finished; `reason` is the summary), `denied` (not worth doing; `reason` is required and says why, and the same title is not proposed again) or `proposed` (reopen it, e.g. when a done todo turns out unfinished). Use it to keep a todo accurate as you learn more, or to close one you or the user decided on. Done can't close a denied todo, a done or denied one can't be denied, and only a done or denied one can be reopened. A started todo (accepted or researching) whose session is still alive is locked: denying or reopening it is refused unless you pass `force: true` (only when the user asks); edits and done are allowed.",
          "input_schema": { "type": "object", "properties": {
              "id": { "type": "string" },
              "title": { "type": "string" },
              "context": { "type": "string", "description": "Markdown, up to 4 KB (replaces the old context)." },
              "prompt": { "type": "string", "description": "The prompt a new session would start from (empty clears it)." },
              "category": { "enum": ["regression", "finding", "follow_up", "idea"] },
              "status": { "enum": ["done", "denied", "proposed"] },
              "reason": { "type": "string", "description": "Why (for done: the summary)." },
              "force": { "type": "boolean", "description": "Override the lock on a todo a live session is working on (only when the user asks)." } },
            "required": ["id"] } },
        { "name": "task.delete", "description": "Delete a todo outright (todos only, not tasks; no approval needed): for a duplicate or one filed by mistake. To turn a todo down so it is not proposed again, use task.update with status `denied` instead. A started todo whose session is still alive is locked: refused unless you pass `force: true` (only when the user asks).",
          "input_schema": { "type": "object", "properties": { "id": { "type": "string" }, "force": { "type": "boolean" } }, "required": ["id"] } },
        { "name": "task.list", "description": "Your task list: the tasks this session added and its subagents' work, with status, branch and files. Done subagent branches wait for a merge. `all: true` adds other sessions' open tasks (pending, waiting to merge or merging; 30 at most, newest first, compact rows with a note counting the rest), marked with their session: those are not yours to continue unless the user asks. `todos: true` lists the open todos instead, for `repo` if given, else this workspace's repo, or every repo's when the workspace is not in a git repo (e.g. the main session): proposed, being researched, and started (accepted, with the `child_session` working on it); add `status: \"all\"` to include done and denied todos too.",
          "input_schema": { "type": "object", "properties": {
              "all": { "type": "boolean", "description": "Also list other sessions' tasks (default false)." },
              "todos": { "type": "boolean", "description": "List open todos for this repo (default false)." },
              "repo": { "type": "string", "description": "With `todos`: the repo whose todos to list (default: this workspace's repo, or every repo when it is not in one)." },
              "status": { "enum": ["open", "all"], "description": "With `todos`: `all` also lists done and denied todos (default open)." } } } },
        { "name": "task.merge", "description": "Merge a done task's branch into the main checkout's branch (fast-forward, or a merge commit when there are no conflicts), then remove its worktree and branch. In a repo with an eval gate the gate runs first. A human must approve.",
          "input_schema": id, "requires_approval": true },
        { "name": "task.discard", "description": "Delete a task's worktree and branch, dropping work that was not merged. A human must approve.",
          "input_schema": id, "requires_approval": true },
        { "name": "task.check", "description": "Run a done task's checks (the repo's .pdh/project.toml: build, test, lint) and its review, without merging. Says what failed, or that it is ready to merge.",
          "input_schema": id },
    ])
}

impl Tools {
    async fn invoke(&self, name: &str, input: &Value) -> Result<Value, String> {
        let s = &self.0;
        match name {
            "task.add" => {
                let title = input["title"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .ok_or("needs `title`")?;
                let mut task = Task {
                    id: format!("t-{}", &uuid::Uuid::now_v7().simple().to_string()[20..]),
                    title: title.trim().chars().take(120).collect(),
                    kind: Kind::Agent,
                    session: s.session.clone(),
                    ..Task::default()
                };
                s.put(&mut task)?;
                Ok(json!({ "id": task.id }))
            }
            "task.done" => {
                let mut task = s.task(input)?;
                if task.kind == Kind::Todo {
                    if input["failed"] == true {
                        return Err(format!(
                            "`{}` is a todo: `failed` does not apply; use task.update (status `denied` or `proposed`)",
                            task.id
                        ));
                    }
                    transition(&task, "done")?;
                    s.resolve_todo(&mut task, "done", input["summary"].as_str())?;
                    return Ok(json!({ "id": task.id, "status": task.status }));
                }
                task.status = if input["failed"] == true {
                    Status::Failed
                } else {
                    Status::Done
                };
                if let Some(summary) = input["summary"].as_str() {
                    task.summary = summary.to_owned();
                }
                s.put(&mut task)?;
                Ok(json!({ "id": task.id, "status": task.status }))
            }
            "task.list" if input["todos"] == true => Ok(todo_list(
                s.store.all(),
                todos_repo(&s.workspace, input).as_deref(),
                input["status"] == "all",
            )),
            "task.list" => Ok(list(s.store.all(), &s.session, input["all"] == true)),
            "task.propose" => s.propose(input),
            "task.update" => {
                let mut task = s.task(input)?;
                if task.kind != Kind::Todo {
                    return Err(format!(
                        "`{}` is not a todo (task.update is for todos)",
                        task.id
                    ));
                }
                let text = |k: &str| input[k].as_str().is_some_and(|v| !v.trim().is_empty());
                let edits = text("title")
                    || text("context")
                    || input.get("prompt").and_then(|v| v.as_str()).is_some()
                    || input["category"]
                        .as_str()
                        .is_some_and(|c| Category::parse(c).is_some());
                let action = match input["status"].as_str().map(str::trim) {
                    None | Some("") => None,
                    Some("done") => Some("done"),
                    Some("denied") => Some("deny"),
                    Some("proposed") => Some("reopen"),
                    Some(other) => {
                        return Err(format!("status is done, denied or proposed, not `{other}`"));
                    }
                };
                if !edits && action.is_none() {
                    return Err("nothing to change: give a field or `status`".into());
                }
                if action == Some("deny")
                    && input["reason"].as_str().is_none_or(|r| r.trim().is_empty())
                {
                    return Err(
                        "status `denied` needs a reason: what was seen and why it is not worth doing"
                            .into(),
                    );
                }
                if let Some(action) = action {
                    transition(&task, action)?;
                    if action != "done" {
                        s.check_lock(&task, input).await?;
                    }
                }
                if edits {
                    s.edit_todo(&mut task, input)?;
                }
                if let Some(action) = action {
                    s.resolve_todo(&mut task, action, input["reason"].as_str())?;
                }
                Ok(json!({ "id": task.id, "title": task.title, "status": task.status }))
            }
            "task.delete" => {
                let task = s.task(input)?;
                if task.kind != Kind::Todo {
                    return Err(format!(
                        "`{}` is not a todo (task.delete is for todos)",
                        task.id
                    ));
                }
                s.check_lock(&task, input).await?;
                s.delete_todo(&task)?;
                Ok(json!({ "id": task.id, "deleted": true }))
            }
            "task.merge" => {
                let id = input["id"].as_str().ok_or("needs `id`")?;
                s.merge(id)
                    .await
                    .map(|said| json!({ "id": id, "result": said }))
            }
            "task.discard" => {
                let mut task = s.task(input)?;
                s.discard(&mut task)?;
                Ok(json!({ "id": task.id, "status": task.status }))
            }
            "task.check" => {
                let id = input["id"].as_str().ok_or("needs `id`")?;
                s.check(id, Which::CHECK)
                    .await
                    .map(|said| json!({ "id": id, "result": said }))
            }
            other => Err(format!("unknown tool {other}")),
        }
    }
}

impl ServiceObj for Tools {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "specs" => Ok(specs()),
                "invoke" => {
                    let name = args["name"].as_str().unwrap_or_default();
                    Ok(
                        json!({ "result": match self.invoke(name, &args["input"]).await {
                        Ok(output) => json!({ "status": "ok", "output": output }),
                        Err(message) => json!({ "status": "error", "message": message }),
                    } }),
                    )
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

struct Ui(Arc<Shared>);

impl Ui {
    /// A button: what the client should do (`{note}`, `{submit}`,
    /// `{action}`), or null to just redraw.
    async fn command(&self, name: &str, args: &Value) -> Result<Value, String> {
        let s = &self.0;
        if name == "open" {
            let session = args["session"].as_str().ok_or("needs `session`")?;
            return Ok(json!({ "action": { "kind": "open-session", "session": session } }));
        }
        // A form's submit names its todo: `edit:<id>`, `deny:<id>`.
        let (name, args) = match name.split_once(':') {
            Some((name, id)) => {
                let mut a = if args.is_object() {
                    args.clone()
                } else {
                    json!({})
                };
                a["id"] = json!(id);
                (name, a)
            }
            None => (name, args.clone()),
        };
        let args = &args;
        let mut task = s.task(args)?;
        match name {
            "edit" if args.get("title").is_some() || args.get("prompt").is_some() => {
                let fields = json!({ "title": args["title"], "prompt": args["prompt"] });
                s.edit_todo(&mut task, &fields)?;
                s.form(&task.id, None);
                Ok(json!({ "note": format!("Saved `{}`.", task.id) }))
            }
            "edit" => {
                s.form(&task.id, Some("edit"));
                Ok(Value::Null)
            }
            "deny" if args.get("reason").is_some() => {
                s.resolve_todo(&mut task, "deny", args["reason"].as_str())?;
                s.form(&task.id, None);
                Ok(Value::Null)
            }
            "deny" => {
                s.form(&task.id, Some("deny"));
                Ok(Value::Null)
            }
            "cancel" => {
                s.form(&task.id, None);
                Ok(Value::Null)
            }
            "delete" if task.kind == Kind::Todo && task.confirm_discard => {
                s.delete_todo(&task)?;
                Ok(Value::Null)
            }
            "delete" if task.kind == Kind::Todo => {
                task.confirm_discard = true;
                s.put(&mut task)?;
                Ok(Value::Null)
            }
            "done" if task.kind == Kind::Todo => {
                s.resolve_todo(&mut task, "done", None)?;
                Ok(Value::Null)
            }
            // A todo's session (ADR 0032 decision 5): the daemon starts it,
            // and the client opens it.
            "start" | "plan" | "codemax" => {
                let id = s
                    .start_todo(&mut task, name == "plan", name == "codemax")
                    .await?;
                Ok(json!({ "action": { "kind": "open-session", "session": id } }))
            }
            // The gates can take minutes, so they run in the background. The
            // click answers at once: why it can't start (and the card is
            // redrawn, in case it was out of date), or that it started, with
            // the card showing each step, then merged or why not.
            "merge" | "check" => {
                if !task.mergeable() {
                    s.publish();
                    return Err(not_ready(&task, name));
                }
                task.status = Status::Merging;
                task.note = Some(format!("{name}: starting…"));
                s.put(&mut task)?;
                let said = if name == "merge" {
                    "Checking and merging"
                } else {
                    "Checking"
                };
                let note = format!("{said} `{}`: the Tasks panel shows each step.", task.id);
                let (shared, name) = (Arc::clone(s), name.to_owned());
                tokio::spawn(async move {
                    let id = task.id.clone();
                    let out = if name == "merge" {
                        shared.merge_task(task).await
                    } else {
                        shared.check_task(task, Which::CHECK).await
                    };
                    if let Err(why) = out {
                        tracing::info!(%why, id, "tasks: {name} stopped");
                        shared.stopped(&id, why);
                    }
                });
                Ok(json!({ "note": note }))
            }
            // Unmerged work asks once; a clean-up of nothing to lose does not.
            "discard"
                if task.confirm_discard || (!task.mergeable() && task.status != Status::Failed) =>
            {
                s.discard(&mut task)?;
                Ok(Value::Null)
            }
            "discard" => {
                task.confirm_discard = true;
                s.put(&mut task)?;
                Ok(Value::Null)
            }
            "keep" => {
                task.confirm_discard = false;
                s.put(&mut task)?;
                Ok(Value::Null)
            }
            "dismiss" => {
                task.status = Status::Discarded;
                s.put(&mut task)?;
                Ok(Value::Null)
            }
            "rebase" if s.global => s.rebase_elsewhere(&task).await,
            "rebase" => Ok(json!({ "submit": Shared::rebase_message(&task) })),
            other => Err(format!("unknown command {other}")),
        }
    }
}

impl ServiceObj for Ui {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            match method {
                "views" => Ok(json!([VIEW])),
                "render" => Ok(self.0.tree(&self.0.store.all())),
                "state" => Ok(Value::Null),
                "command" => {
                    if args["plugin"] != ID {
                        return Ok(Value::Null);
                    }
                    let name = args["name"].as_str().unwrap_or_default();
                    let result = match self.command(name, &args["args"]).await {
                        Ok(v) => v,
                        Err(note) => json!({ "note": note }),
                    };
                    Ok(json!({ "result": result }))
                }
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

/// `tasks@1` (ADR 0027): the factory's gates for a pipeline, the same as
/// the buttons. `check {id, only?: checks|review|all}` answers `{passed,
/// said | why, checks, review}`; `merge {id}` `{merged, said | why}`;
/// `get {id}` the task.
struct TasksService(Arc<Shared>);

impl ServiceObj for TasksService {
    fn call<'a>(
        &'a self,
        method: &'a str,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, ServiceError>> {
        Box::pin(async move {
            let s = &self.0;
            let id = args["id"].as_str().unwrap_or_default().to_owned();
            let task = |s: &Shared| s.store.get(&id);
            match method {
                "get" => Ok(json!(task(s))),
                "check" => {
                    let which = match args["only"].as_str() {
                        Some("checks") => Which {
                            checks: true,
                            eval: false,
                            review: false,
                        },
                        Some("review") => Which {
                            checks: false,
                            eval: false,
                            review: true,
                        },
                        _ => Which::CHECK,
                    };
                    // Nothing configured is nothing to fail (said, not hidden).
                    let configured = task(s)
                        .and_then(|t| t.repo)
                        .and_then(|r| crate::project::Project::load(&r).ok().flatten());
                    if !s.factory || configured.is_none() {
                        return Ok(json!({ "passed": true, "skipped":
                            format!("nothing to run: the factory is off or the repo has no {}", crate::project::FILE) }));
                    }
                    let out = s.check(&id, which).await;
                    let t = task(s);
                    let (checks, review) = t.map_or((None, None), |t| (t.checks, t.review));
                    Ok(match out {
                        Ok(said) => {
                            json!({ "passed": true, "said": said, "checks": checks, "review": review })
                        }
                        Err(why) => {
                            json!({ "passed": false, "why": why, "checks": checks, "review": review })
                        }
                    })
                }
                "merge" => Ok(match s.merge(&id).await {
                    Ok(said) => json!({ "merged": true, "said": said }),
                    Err(why) => json!({ "merged": false, "why": why }),
                }),
                other => Err(ServiceError::UnknownMethod(other.to_owned())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use pdh_protocol::view::Node;

    fn todo(title: &str, repo: &str, status: Status) -> Task {
        Task {
            id: format!("todo-{}", normal_title(title).replace(' ', "-")),
            title: title.into(),
            kind: Kind::Todo,
            status,
            session: "s1".into(),
            repo: Some(PathBuf::from(repo)),
            context: "seen in test.sh".into(),
            category: Some(Category::Regression),
            occurrences: 1,
            ..Task::default()
        }
    }

    #[test]
    fn a_proposal_is_new_merged_into_an_open_one_or_denied_before() {
        let now = Utc::now();
        let new = propose(
            &[],
            todo("Sandbox test times out", "/r", Status::Proposed),
            now,
        );
        let Proposed::New(t) = new else {
            panic!("{new:?}")
        };
        assert_eq!(t.occurrences, 1);
        // Same title (case and punctuation aside), same repo, open: merged.
        let open = todo("Sandbox test times out", "/r", Status::Proposed);
        let mut again = todo("sandbox test: times out!", "/r", Status::Proposed);
        again.context = "again, under load".into();
        again.prompt = Some("fix it".into());
        let Proposed::Merged(m) = propose(std::slice::from_ref(&open), again.clone(), now) else {
            panic!("not merged")
        };
        assert_eq!((m.id.as_str(), m.occurrences), (open.id.as_str(), 2));
        assert!(m.context.starts_with("seen in test.sh") && m.context.contains("### Seen again"));
        assert!(m.context.ends_with("again, under load"));
        assert_eq!(
            m.prompt.as_deref(),
            Some("fix it"),
            "a prompt fills an empty one"
        );
        // Another repo, or a closed one: a new todo.
        assert!(matches!(
            propose(
                std::slice::from_ref(&open),
                todo("Sandbox test times out", "/other", Status::Proposed),
                now
            ),
            Proposed::New(_)
        ));
        let done = todo("Sandbox test times out", "/r", Status::Accepted);
        assert!(matches!(
            propose(&[done], again.clone(), now),
            Proposed::New(_)
        ));
        // Denied: answered, not filed.
        let mut denied = todo("Sandbox test times out", "/r", Status::Denied);
        denied.resolution = Some(Resolution {
            action: "deny".into(),
            reason: Some("flaky host".into()),
            ..Resolution::default()
        });
        let Proposed::Denied(d) = propose(&[denied], again, now) else {
            panic!("not denied")
        };
        assert_eq!(d.resolution.unwrap().reason.as_deref(), Some("flaky host"));
    }

    #[test]
    fn long_context_is_cut_with_a_marker() {
        let mut t = todo("Big", "/r", Status::Proposed);
        t.context = "é".repeat(5_000);
        let Proposed::New(t) = propose(&[], t, Utc::now()) else {
            panic!()
        };
        assert!(t.context.len() < MAX_CONTEXT + 100);
        assert!(
            t.context.contains("[... context cut at 4096 bytes"),
            "{}",
            &t.context[t.context.len() - 80..]
        );
    }

    #[test]
    fn categories_and_titles_normalise() {
        assert_eq!(Category::parse("follow-up"), Some(Category::FollowUp));
        assert_eq!(Category::parse("Regression"), Some(Category::Regression));
        assert_eq!(Category::parse("chore"), None);
        assert_eq!(
            normal_title("  Fix: the `tasks` panel!! "),
            "fix the tasks panel"
        );
    }

    #[test]
    fn todo_list_shows_open_todos_for_the_repo_newest_first() {
        let mut a = todo("A", "/r", Status::Proposed);
        a.created = Some(Utc::now() - chrono::Duration::minutes(5));
        let mut b = todo("B", "/r", Status::Researching);
        b.created = Some(Utc::now());
        let c = todo("C", "/other", Status::Proposed);
        let d = todo("D", "/r", Status::Denied);
        let mut e = todo("E", "/r", Status::Proposed);
        e.kind = Kind::Agent;
        let mut f = todo("F", "/r", Status::Accepted);
        f.created = Some(Utc::now() - chrono::Duration::minutes(10));
        f.child_session = Some("s-child".into());
        let all = vec![a, b, c, d, e, f];
        let titles = |v: &Value| -> Vec<String> {
            v["todos"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["title"].as_str().map(str::to_owned))
                .collect()
        };
        let v = todo_list(all.clone(), Some(Path::new("/r")), false);
        assert_eq!(titles(&v), ["B", "A", "F"]);
        assert_eq!(v["todos"][0]["status"], "researching");
        assert_eq!(v["todos"][2]["child_session"], "s-child");
        // `status: "all"` adds the denied one.
        let v = todo_list(all, Some(Path::new("/r")), true);
        assert!(titles(&v).contains(&"D".to_owned()));
    }

    /// A workspace outside any git repo (the main session's) lists every
    /// repo's todos; a `repo` given lists that one's.
    #[test]
    fn todos_outside_a_repo_list_every_repo() {
        let ws = tempfile::TempDir::new().unwrap();
        assert_eq!(todos_repo(ws.path(), &json!({ "todos": true })), None);
        let other = ws.path().join("other");
        assert_eq!(
            todos_repo(ws.path(), &json!({ "todos": true, "repo": "other" })),
            Some(other.clone())
        );
        let all = vec![
            todo("Elsewhere", "/some/other/repo", Status::Proposed),
            todo("There", &other.display().to_string(), Status::Proposed),
        ];
        let titles = |v: &Value| -> Vec<String> {
            v["todos"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["title"].as_str().map(str::to_owned))
                .collect()
        };
        let v = todo_list(
            all.clone(),
            todos_repo(ws.path(), &json!({})).as_deref(),
            false,
        );
        assert_eq!(titles(&v).len(), 2, "{v}");
        let mine = todos_repo(ws.path(), &json!({ "repo": "other" }));
        assert_eq!(titles(&todo_list(all, mine.as_deref(), false)), ["There"]);
    }

    #[test]
    fn a_todos_session_is_told_to_mark_it_done() {
        let mut t = todo("Fix it", "/r", Status::Proposed);
        t.id = "todo-42".into();
        for plan in [false, true] {
            let text = todo_task(&t, plan);
            assert!(
                text.contains("mark it done with `task.done {id: todo-42}`"),
                "{text}"
            );
        }
    }

    /// The Suggested section (todos, ADR 0032 phase 3), against
    /// `fixtures/views/todos.json` (also read by the GUI and TUI tests;
    /// `PDH_UPDATE_FIXTURES=1` rewrites it).
    #[test]
    fn todos_render_as_suggested_cards_on_top() {
        let now = DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .to_utc();
        let mut here = todo(
            "Sandbox test fails under load",
            "/work/pdh",
            Status::Proposed,
        );
        here.id = "todo-here".into();
        here.created = Some(now - chrono::Duration::hours(3));
        here.context = "apple_containers_meet_the_contract_and_isolate fails: network when granted.\nAlone too.".into();
        here.prompt = Some("Find why the container gets no network.".into());
        here.occurrences = 2;
        here.session = "01aaaaaa-session".into();
        let mut there = todo("Idea elsewhere", "/work/other", Status::Researching);
        there.id = "todo-there".into();
        there.category = Some(Category::Idea);
        there.created = Some(now - chrono::Duration::minutes(5));
        there.child_session = Some("01bbbbbb-child".into());
        let tree = tree_full(
            &[there.clone(), here.clone()],
            false,
            Some(Path::new("/work/pdh")),
            &Forms::new(),
            now,
        );
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/views/todos.json");
        let view = json!({ "plugin": ID, "view": VIEW, "region": "global", "title": "Tasks 1", "tree": tree });
        if std::env::var_os("PDH_UPDATE_FIXTURES").is_some() {
            std::fs::write(&path, serde_json::to_string_pretty(&view).unwrap() + "\n").unwrap();
        }
        let golden: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            view, golden,
            "update fixtures/views/todos.json (PDH_UPDATE_FIXTURES=1)"
        );
        let section = &tree["children"][0];
        assert_eq!(section["title"], "Suggested · 2");
        // This repo's todo first, though older.
        assert_eq!(
            section["children"][0]["title"],
            "Sandbox test fails under load"
        );
        let card = section["children"][0].to_string();
        for want in [
            "regression",
            "seen 2 times",
            "pdh · from session 01aaaaaa · 3h ago",
            "**Prompt:** Find why",
            "\"type\":\"details\"",
            "\"tone\":\"primary\"",
        ] {
            assert!(card.contains(want), "{want}: {card}");
        }
        let labels_of = |v: &Value| -> Vec<String> {
            Node::parse(v)
                .buttons()
                .into_iter()
                .map(|(l, _, _)| l.to_owned())
                .collect()
        };
        let labels = labels_of(&section["children"][0]);
        assert_eq!(
            labels,
            [
                "Start",
                "Plan",
                "Codemax",
                "Edit",
                "Done",
                "Deny",
                "Delete",
                "Open source session"
            ]
        );
        // Researching: no Start or Plan again, and its session.
        let other = labels_of(&section["children"][1]);
        assert_eq!(
            other,
            [
                "Edit",
                "Done",
                "Deny",
                "Delete",
                "Open session",
                "Open source session"
            ]
        );
        // A form replaces the buttons.
        let forms = Forms::from([("todo-here".to_owned(), "deny".to_owned())]);
        let denying = tree_full(&[here.clone()], false, None, &forms, now).to_string();
        assert!(
            denying.contains("\"submit\":\"deny:todo-here\"") && !denying.contains("\"Start\"")
        );
        // Suggested comes before running and done work.
        let running = Task {
            id: "t-run".into(),
            title: "Running work".into(),
            status: Status::Pending,
            ..Task::default()
        };
        let finished = Task {
            id: "t-done".into(),
            title: "Finished work".into(),
            status: Status::Done,
            ..Task::default()
        };
        let mixed = tree_full(
            &[running, finished, here.clone()],
            false,
            Some(Path::new("/work/pdh")),
            &Forms::new(),
            now,
        );
        let order: Vec<&str> = mixed["children"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["title"].as_str()?.split(" · ").next())
            .collect();
        assert_eq!(order, ["Suggested", "Running", "Done"], "{mixed}");
        let mut confirm = here;
        confirm.confirm_discard = true;
        let asking = tree_full(&[confirm], false, None, &Forms::new(), now).to_string();
        assert!(asking.contains("Yes, delete") && asking.contains("Keep"));
        assert_eq!(
            attention(&[there, todo("x", "/r", Status::Proposed)]),
            1,
            "proposed todos count"
        );
    }

    #[test]
    fn old_task_files_still_load() {
        let old = r#"{"id": "sub-1", "title": "t", "kind": "subagent", "status": "done", "session": "s"}"#;
        let t: Task = serde_json::from_str(old).unwrap();
        assert_eq!(
            (t.kind, t.status, t.occurrences),
            (Kind::Subagent, Status::Done, 0)
        );
        assert!(t.context.is_empty() && t.category.is_none() && t.resolution.is_none());
        let todo: Task = serde_json::from_str(
            r#"{"id": "todo-1", "title": "t", "kind": "todo", "status": "proposed", "category": "follow_up", "context": "c"}"#,
        )
        .unwrap();
        assert_eq!(
            (todo.kind, todo.category),
            (Kind::Todo, Some(Category::FollowUp))
        );
    }

    fn sh(dir: &Path, script: &str) {
        let ok = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "{script}");
    }

    /// A repo on `main` with files a, b and a home whose
    /// `worktrees/<id>/repo` is a subagent worktree on `pdh/sub-<id>`.
    struct Rig {
        _dir: tempfile::TempDir,
        repo: PathBuf,
        home: PathBuf,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            let home = dir.path().join("home");
            std::fs::create_dir_all(&repo).unwrap();
            std::fs::create_dir_all(home.join("worktrees")).unwrap();
            sh(
                &repo,
                "git init -q -b main && echo a>a && echo b>b && git add . && git commit -qm init",
            );
            Self {
                _dir: dir,
                repo,
                home,
            }
        }

        /// A subagent worktree whose branch runs `script` and commits.
        fn sub(&self, id: &str, script: &str) -> Task {
            let wt = self.home.join("worktrees").join(id).join("repo");
            let branch = format!("pdh/sub-{id}");
            sh(
                &self.repo,
                &format!("git worktree add -q -b {branch} {}", wt.display()),
            );
            std::fs::create_dir_all(wt.parent().unwrap().join(".cargo")).unwrap();
            sh(
                &wt,
                &format!("{script} && git commit -qam 'pdh subagent: {id}'"),
            );
            Task {
                id: format!("sub-{id}"),
                title: id.into(),
                status: Status::Done,
                repo: Some(self.repo.clone()),
                base: Some("main".into()),
                files: changed_files(&self.repo, "main", &branch),
                branch: Some(branch),
                worktree: Some(wt),
                ..Task::default()
            }
        }

        fn file(&self, name: &str) -> String {
            std::fs::read_to_string(self.repo.join(name)).unwrap()
        }
    }

    #[test]
    fn a_branch_fast_forwards_and_its_worktree_and_branch_go() {
        let r = Rig::new();
        let t = r.sub("aa11", "echo a2>a");
        assert!(t.mergeable());
        let out = merge(&t).unwrap();
        assert!(
            matches!(
                out,
                Merged::Merged {
                    fast_forward: true,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(r.file("a"), "a2\n");
        remove(&t, &r.home, false).unwrap();
        assert!(
            !r.home.join("worktrees/aa11").exists(),
            "the <id> folder goes too"
        );
        assert!(
            !git_ok(
                &r.repo,
                &["rev-parse", "--verify", "--quiet", "pdh/sub-aa11"]
            )
            .unwrap()
        );
        assert_eq!(
            merge(&t),
            Err(MergeError::Refused(
                "git rev-parse --verify pdh/sub-aa11^{commit}: fatal: Needed a single revision"
                    .into()
            ))
        );
    }

    #[test]
    fn kept_branch_note_names_a_branch_discard_could_not_delete() {
        let r = Rig::new();
        let t = r.sub("ee55", "echo a2>a");
        // A stale ref lock makes `git branch -D` fail.
        let lock = r.repo.join(".git/refs/heads/pdh/sub-ee55.lock");
        std::fs::write(&lock, "").unwrap();
        remove(&t, &r.home, true).unwrap();
        assert!(!r.home.join("worktrees/ee55").exists());
        let note = kept_branch_note(&t).unwrap();
        assert!(note.contains("pdh/sub-ee55"), "{note}");
        // Deleted: no note.
        std::fs::remove_file(&lock).unwrap();
        remove(&t, &r.home, true).unwrap();
        assert_eq!(kept_branch_note(&t), None);
    }

    #[test]
    fn remove_leaves_worktree_and_branch_when_it_cannot_clean_up() {
        let r = Rig::new();
        let t = r.sub("dd44", "echo a2>a");
        let wt = t.worktree.clone().unwrap();
        std::fs::write(wt.join("a"), "dirty\n").unwrap();
        let err = remove(&t, &r.home, false).unwrap_err();
        assert!(err.contains("uncommitted changes"), "{err}");
        assert!(wt.join("a").is_file(), "the worktree stays");
        assert!(
            git_ok(
                &r.repo,
                &["rev-parse", "--verify", "--quiet", "pdh/sub-dd44"]
            )
            .unwrap()
        );
        // Clean but unmerged: the worktree goes, the branch stays (`-d`
        // refuses it), and that is not an error.
        sh(&wt, "git checkout -q a");
        remove(&t, &r.home, false).unwrap();
        assert!(!r.home.join("worktrees/dd44").exists());
        assert!(
            git_ok(
                &r.repo,
                &["rev-parse", "--verify", "--quiet", "pdh/sub-dd44"]
            )
            .unwrap()
        );
    }

    #[test]
    fn a_moved_main_gets_a_merge_commit_and_conflicts_are_named() {
        let r = Rig::new();
        let t = r.sub("bb22", "echo b2>b");
        sh(&r.repo, "echo a3>a && git commit -qam 'main moves'");
        let out = merge(&t).unwrap();
        assert!(
            matches!(
                out,
                Merged::Merged {
                    fast_forward: false,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!((r.file("a"), r.file("b")), ("a3\n".into(), "b2\n".into()));
        let subject = git(&r.repo, &["log", "-1", "--format=%s"]).unwrap();
        assert_eq!(subject, "Merge task: bb22 (pdh/sub-bb22)");
        // Merging again: already there.
        assert_eq!(merge(&t), Ok(Merged::Already));
        // Both change a: conflicts, and main is untouched.
        let c = r.sub("cc33", "echo mine>a");
        sh(&r.repo, "echo theirs>a && git commit -qam 'main changes a'");
        assert_eq!(merge(&c), Err(MergeError::Conflicts(vec!["a".into()])));
        assert_eq!(r.file("a"), "theirs\n");
        assert!(git(&r.repo, &["status", "--porcelain"]).unwrap().is_empty());
    }

    #[test]
    fn uncommitted_work_stops_a_merge_only_where_it_overlaps() {
        let r = Rig::new();
        let t = r.sub("dd44", "echo a2>a");
        // Dirty worktree: refused.
        std::fs::write(t.worktree.as_ref().unwrap().join("a"), "half done").unwrap();
        assert!(matches!(merge(&t), Err(MergeError::Refused(m)) if m.contains("uncommitted")));
        sh(t.worktree.as_ref().unwrap(), "git checkout -q -- a");
        // Main checkout edits b (unrelated): fine. Edits a: refused.
        std::fs::write(r.repo.join("a"), "local").unwrap();
        assert!(matches!(merge(&t), Err(MergeError::Refused(m)) if m.contains("a")));
        sh(&r.repo, "git checkout -q -- a && echo local>b");
        assert!(matches!(merge(&t), Ok(Merged::Merged { .. })));
        assert_eq!(r.file("b"), "local\n", "unrelated local work is kept");
        // On another branch: refused.
        let u = r.sub("ee55", "echo b3>b");
        sh(&r.repo, "git checkout -q -- b && git switch -q -c other");
        assert!(matches!(merge(&u), Err(MergeError::Refused(m)) if m.contains("on other")));
    }

    #[test]
    fn task_list_shows_this_sessions_work_and_others_only_when_asked() {
        let task = |id: &str, session: &str, child: Option<&str>| Task {
            id: id.into(),
            title: id.into(),
            session: session.into(),
            child_session: child.map(str::to_owned),
            ..Task::default()
        };
        let tasks = || {
            vec![
                task("t-mine", "s1", None),
                task("sub-started-here", "s1", Some("c1")),
                task("sub-i-am", "s0", Some("s1")),
                task("sub-theirs", "s2", Some("c2")),
            ]
        };
        let ids = |v: &Value| -> Vec<String> {
            v.as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let out = list(tasks(), "s1", false);
        assert_eq!(
            ids(&out["tasks"]),
            ["t-mine", "sub-started-here", "sub-i-am"]
        );
        assert!(out.get("other_sessions").is_none());
        assert_eq!(
            out["note"],
            "1 task(s) of other sessions are not shown (all: true lists them)."
        );
        let out = list(tasks(), "s1", true);
        assert_eq!(ids(&out["other_sessions"]), ["sub-theirs"]);
        assert_eq!(out["other_sessions"][0]["session"], "s2");
        assert!(out["note"].as_str().unwrap().contains("not yours"));
        assert!(
            list(vec![task("a", "s1", None)], "s1", false)
                .get("note")
                .is_none()
        );
    }

    /// `task.list {all: true}` stays small: other sessions' rows are the open
    /// ones only, newest first, at most 30, compact, with a note counting
    /// what was left out; the caller's own rows keep everything, its title
    /// cut at 120.
    #[test]
    fn other_sessions_rows_are_open_ones_only_capped_and_compact() {
        let task = |id: &str, session: &str, status: Status, day: i64| {
            let mut t = Task {
                id: id.into(),
                title: id.into(),
                session: session.into(),
                status,
                ..Task::default()
            };
            t.updated = Some(chrono::DateTime::from_timestamp(day * 86_400, 0).unwrap());
            t
        };
        let mut tasks = vec![
            task("t-mine", "s1", Status::Done, 1),
            task("t-open-new", "s2", Status::Pending, 50),
            task("t-open-old", "s2", Status::Done, 2),
            task("t-merged", "s2", Status::Merged, 60),
            task("t-discarded", "s3", Status::Discarded, 61),
            task("t-failed", "s3", Status::Failed, 62),
            task("t-todo-denied", "s3", Status::Denied, 63),
            task("t-todo-open", "s3", Status::Proposed, 40),
        ];
        // 34 more open ones of another session, newer than most.
        tasks.extend(
            (0..34).map(|i| task(&format!("t-bulk-{i:02}"), "s4", Status::Merging, 100 + i)),
        );
        let mine = tasks.iter().find(|t| t.id == "t-mine").unwrap();
        assert_eq!(mine.session, "s1");
        let out = list(tasks, "s1", true);
        let rows = out["other_sessions"].as_array().unwrap();
        assert_eq!(rows.len(), MAX_OTHER_ROWS);
        // Newest first.
        assert_eq!(rows[0]["id"], "t-bulk-33");
        assert_eq!(rows[MAX_OTHER_ROWS - 1]["id"], "t-bulk-04");
        // Compact: no worktree, branch, files or note.
        for key in ["worktree", "branch", "files", "note", "kind"] {
            assert!(rows[0].get(key).is_none(), "{key}: {}", rows[0]);
        }
        assert_eq!(rows[0]["session"], "s4");
        assert_eq!(rows[0]["ready_to_merge"], false);
        // The closed ones are left out; the 34 bulk rows fill the cap, and
        // the 6 open ones left over are counted in the note, as are the 5
        // closed ones (merged, discarded, failed and the two todos, which
        // have their own listing).
        let note = out["note"].as_str().unwrap();
        assert!(note.contains("6 more open, 5 closed not shown"), "{note}");
        assert!(
            !out["other_sessions"].to_string().contains("t-todo-open"),
            "todos are not tasks for `all`"
        );
        // A done task with a branch is open: its merge waits.
        let mut mergeable = task("t-branch", "s5", Status::Done, 200);
        mergeable.branch = Some("b".into());
        mergeable.files = vec!["a".into()];
        let out = list(vec![mergeable], "s1", true);
        assert_eq!(out["other_sessions"][0]["id"], "t-branch");
        assert_eq!(out["other_sessions"][0]["ready_to_merge"], true);
        // Titles: other sessions' at 80 chars with …; the caller's at 120.
        let long = "x".repeat(200);
        let out = list(
            vec![
                Task {
                    id: "t-long".into(),
                    title: long.clone(),
                    session: "s2".into(),
                    ..Task::default()
                },
                Task {
                    id: "t-long-mine".into(),
                    title: long,
                    session: "s1".into(),
                    ..Task::default()
                },
            ],
            "s1",
            true,
        );
        assert_eq!(
            out["other_sessions"][0]["title"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            OTHER_TITLE_MAX
        );
        assert!(
            out["other_sessions"][0]["title"]
                .as_str()
                .unwrap()
                .ends_with('…')
        );
        assert_eq!(
            out["tasks"][0]["title"].as_str().unwrap().chars().count(),
            MINE_TITLE_MAX
        );
    }

    #[test]
    fn old_worktrees_are_imported_once_and_the_view_offers_merge() {
        let r = Rig::new();
        r.sub("ff66", "echo a2>a");
        let store = Store::new(&r.home);
        let got = import(&r.repo, &r.home, &store, "s1");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "sub-ff66");
        assert_eq!(
            got[0].title, "ff66",
            "the commit subject, without the prefix"
        );
        assert!(got[0].mergeable());
        assert!(import(&r.repo, &r.home, &store, "s1").is_empty(), "once");
        let tasks = store.all();
        assert_eq!(attention(&tasks), 1);
        let view = tree(&tasks).to_string();
        assert!(view.contains("Ready to merge · 1"), "{view}");
        assert!(view.contains(r#""command":"merge""#), "{view}");
        // A gated repo says so on the button.
        std::fs::create_dir_all(r.repo.join("evals")).unwrap();
        std::fs::write(r.repo.join("evals/baseline.json"), "{}").unwrap();
        assert!(tree(&tasks).to_string().contains("Run eval & merge"));
        // Conflicts swap the buttons; confirming a discard asks first.
        let mut t = tasks[0].clone();
        t.conflicts = vec!["a".into()];
        assert!(
            tree(&[t.clone()])
                .to_string()
                .contains("Ask agent to rebase")
        );
        t.confirm_discard = true;
        assert!(tree(&[t]).to_string().contains("Yes, discard"));
    }

    #[test]
    fn the_store_round_trips_and_refuses_odd_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut t = Task {
            id: "t-1".into(),
            title: "x".into(),
            ..Task::default()
        };
        store.put(&mut t).unwrap();
        assert_eq!(store.get("t-1").unwrap().title, "x");
        assert!(store.get("../etc").is_none());
        let mut bad = Task {
            id: "../x".into(),
            ..Task::default()
        };
        assert!(store.put(&mut bad).is_err());
        assert_eq!(branch_id("pdh/sub-ab12"), Some("sub-ab12".into()));
        assert_eq!(branch_id("feature/x"), None);
    }

    /// A plugin that only keeps its context, to build a [`Shared`].
    struct Grab {
        manifest: Manifest,
        ctx: std::sync::OnceLock<Context>,
    }

    impl Plugin for Grab {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }
        fn apply(&self, ctx: &Context) -> Result<(), BoxError> {
            let _ = self.ctx.set(ctx.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_dropped_merge_or_check_does_not_leave_the_task_merging() {
        let dir = tempfile::tempdir().unwrap();
        let kernel = pdh_kernel::KernelBuilder::new(dir.path().join("s.jsonl"))
            .start()
            .unwrap();
        let grab = Arc::new(Grab {
            manifest: Manifest::new("test.grab", "0"),
            ctx: std::sync::OnceLock::new(),
        });
        kernel
            .mount(Arc::clone(&grab) as Arc<dyn Plugin>)
            .await
            .unwrap();
        let home = dir.path().join("home");
        let shared = Arc::new(Shared {
            ctx: grab.ctx.get().unwrap().clone(),
            store: Store::new(&home),
            session: "s1".into(),
            workspace: dir.path().to_path_buf(),
            home,
            factory: false,
            global: false,
            last: Mutex::new(String::new()),
            orchestrator: None,
            forms: Mutex::new(Forms::new()),
            proposals: Mutex::new((0, 0)),
            turns: std::sync::atomic::AtomicU64::new(0),
        });
        let merging = || {
            let mut t = Task {
                id: "t-stuck".into(),
                title: "x".into(),
                status: Status::Merging,
                branch: Some("pdh/sub-stuck".into()),
                files: vec!["a.rs".into()],
                ..Task::default()
            };
            shared.store.put(&mut t).unwrap();
        };
        // Dropped while armed (the turn was cancelled): back to Done.
        merging();
        drop(Unstick::arm(&shared, "t-stuck", "merge"));
        let t = shared.store.get("t-stuck").unwrap();
        assert_eq!(t.status, Status::Done);
        assert!(t.note.as_deref().unwrap().contains("merge was cancelled"));
        assert!(t.mergeable(), "Merge is offered again");
        // Disarmed (the work returned): left alone.
        merging();
        let mut guard = Unstick::arm(&shared, "t-stuck", "check");
        guard.disarm();
        drop(guard);
        assert_eq!(shared.store.get("t-stuck").unwrap().status, Status::Merging);
    }

    /// A notice-only deploy step finishes at once; the task's last note is
    /// still its outcome, not "deploying in the background".
    #[tokio::test]
    async fn a_merged_tasks_last_note_is_its_deploys_outcome() {
        let r = Rig::new();
        std::fs::create_dir_all(r.repo.join(".pdh")).unwrap();
        std::fs::write(
            r.repo.join(crate::project::FILE),
            "[[deploy]]\nname = \"notice\"\nnotice = \"restart it\"\n",
        )
        .unwrap();
        sh(&r.repo, "git add .pdh && git commit -qm project");
        let t = r.sub("ee55", "echo a2>a");
        let kernel = pdh_kernel::KernelBuilder::new(r.home.join("s.jsonl"))
            .start()
            .unwrap();
        let grab = Arc::new(Grab {
            manifest: Manifest::new("test.grab", "0"),
            ctx: std::sync::OnceLock::new(),
        });
        kernel
            .mount(Arc::clone(&grab) as Arc<dyn Plugin>)
            .await
            .unwrap();
        let shared = Arc::new(Shared {
            ctx: grab.ctx.get().unwrap().clone(),
            store: Store::new(&r.home),
            session: "s1".into(),
            workspace: r.repo.clone(),
            home: r.home.clone(),
            factory: true,
            global: false,
            last: Mutex::new(String::new()),
            orchestrator: None,
            forms: Mutex::new(Forms::new()),
            proposals: Mutex::new((0, 0)),
            turns: std::sync::atomic::AtomicU64::new(0),
        });
        let mut stored = t.clone();
        shared.store.put(&mut stored).unwrap();
        let said = shared.merge_now(&t.id, stored).await.unwrap();
        assert!(
            said.contains("deploying in the background: notice"),
            "{said}"
        );
        let mut note = String::new();
        for _ in 0..100 {
            let got = shared.store.get(&t.id).unwrap();
            assert_eq!(got.status, Status::Merged);
            note = got.note.unwrap_or_default();
            if note.starts_with("merged; deployed:") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(note, "merged; deployed: notice restart it");
    }
}
