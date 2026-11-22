//! Git, as `self.*` (selfhost) and the task list (tasks) use it: plain
//! `git` commands, errors as the message a model or a person reads.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// `git -C dir args…`: trimmed stdout, or `git <args>: <stderr>`.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Whether `git -C dir args…` exits 0 (for questions like `merge-base
/// --is-ancestor`, whose answer is the exit code).
pub fn git_ok(dir: &Path, args: &[&str]) -> Result<bool, String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .map_err(|e| format!("git: {e}"))
}

/// Files with uncommitted changes in `repo` (tracked, staged or not, and
/// untracked) that are also in `changed`. People keep working in the main
/// checkout while PDH works in a worktree: only an overlap stops a merge.
pub fn local_overlap(repo: &Path, changed: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let mut local = git(repo, &["diff", "--name-only", "HEAD"])?;
    local.push('\n');
    local.push_str(&git(repo, &["ls-files", "--others", "--exclude-standard"])?);
    Ok(local
        .lines()
        .filter(|p| changed.contains(*p))
        .map(str::to_owned)
        .collect())
}

/// `wt` must be a worktree of `repo` (not the main checkout) with a clean
/// tree; returns its top directory and HEAD commit.
pub fn worktree_head(repo: &Path, wt: &Path) -> Result<(PathBuf, String), String> {
    let top = PathBuf::from(git(wt, &["rev-parse", "--show-toplevel"])?);
    let common = PathBuf::from(git(
        wt,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    let repo_common = PathBuf::from(git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?);
    if common.canonicalize().ok() != repo_common.canonicalize().ok() {
        return Err(format!(
            "{} is not a worktree of {}",
            wt.display(),
            repo.display()
        ));
    }
    if top.canonicalize().ok() == repo.canonicalize().ok() {
        return Err(String::from(
            "work in a worktree (agent.run with worktree=true), not the main checkout",
        ));
    }
    if !git(&top, &["status", "--porcelain"])?.is_empty() {
        return Err(String::from(
            "the worktree has uncommitted changes; commit them first",
        ));
    }
    let commit = git(&top, &["rev-parse", "HEAD"])?;
    Ok((top, commit))
}
