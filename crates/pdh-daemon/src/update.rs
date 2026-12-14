//! Updates from GitHub releases: finding the latest release, picking the
//! package for this install, downloading and verifying it (checksum and, on
//! macOS, the code signature) and staging it under `$PDH_HOME/updates`.
//!
//! Only the pure logic and the file operations live here; a source build
//! updates through self-hosting instead (ADR 0043), so [`enabled`] is false
//! for it unless `PDH_UPDATE_FORCE` is set.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The GitHub API root of PDH's repository.
pub const DEFAULT_API: &str = "https://api.github.com/repos/pdoronila/pdh";

/// The first check after the daemon starts.
pub const FIRST_CHECK: Duration = Duration::from_secs(120);
/// How often to check after that.
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// The API root: `PDH_UPDATE_API`, else [`DEFAULT_API`].
pub fn api_base() -> String {
    std::env::var("PDH_UPDATE_API").unwrap_or_else(|_| DEFAULT_API.to_string())
}

/// Whether this build updates itself: release builds (no self-hosting) do,
/// or any build with `PDH_UPDATE_FORCE` set.
pub fn enabled() -> bool {
    !crate::SELFHOST_ENABLED || std::env::var_os("PDH_UPDATE_FORCE").is_some()
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("{0}")]
    Msg(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
}

fn msg(s: impl Into<String>) -> UpdateError {
    UpdateError::Msg(s.into())
}

/// `1.2.3` or `v1.2.3`; `None` for a pre-release (`-`) or anything else.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim();
    let v = v.strip_prefix('v').unwrap_or(v);
    if v.contains('-') {
        return None;
    }
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Whether `latest` is a newer release than `current` (both must parse).
pub fn newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub assets: Vec<Asset>,
    #[serde(default)]
    pub body: String,
}

impl Release {
    /// The tag without its leading `v`.
    pub fn version(&self) -> &str {
        self.tag_name.strip_prefix('v').unwrap_or(&self.tag_name)
    }
}

/// How long one request (the API call or a whole download) may take before
/// the check gives up, so a stalled connection never holds the update lock.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// An HTTP client that names itself `pdh/<version>` (GitHub requires a
/// user agent).
pub fn client() -> Result<reqwest::Client, UpdateError> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("pdh/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .build()?)
}

/// The latest published release under the API root `api` (see [`api_base`]).
pub async fn latest(client: &reqwest::Client, api: &str) -> Result<Release, UpdateError> {
    let url = format!("{api}/releases/latest");
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(msg(format!("{url}: {status}")));
    }
    let bytes = resp.bytes().await?;
    let release: Release =
        serde_json::from_slice(&bytes).map_err(|e| msg(format!("{url}: not a release: {e}")))?;
    if release.draft || release.prerelease {
        return Err(msg(format!(
            "the latest release {} is a draft or pre-release",
            release.tag_name
        )));
    }
    Ok(release)
}

/// How this pdh was installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `PDH.app/Contents/MacOS/pdh`.
    App,
    /// A release tarball: `<root>/bin/pdh` beside `<root>/profiles`.
    Tree,
    /// A binary on its own.
    Loose,
}

#[derive(Debug, Clone)]
pub struct Install {
    pub kind: Kind,
    pub exe: PathBuf,
    /// The `.app` (App), the release folder (Tree) or the folder holding
    /// `exe` (Loose).
    pub root: PathBuf,
    /// `$PDH_HOME`.
    pub home: PathBuf,
}

impl Install {
    pub fn detect(exe: &Path, home: &Path) -> Result<Install, UpdateError> {
        if exe
            .ancestors()
            .skip(1)
            .any(|a| a.join("Cargo.toml").is_file() && a.join("crates").is_dir())
        {
            return Err(msg(
                "this pdh was built from source; it updates through self-hosting",
            ));
        }
        let parent = exe
            .parent()
            .ok_or_else(|| msg(format!("{} has no folder", exe.display())))?;
        let (kind, root) = if crate::profile::bundle_resources(exe).is_some() {
            let app = exe
                .ancestors()
                .nth(3)
                .ok_or_else(|| msg(format!("{} is not in an app", exe.display())))?;
            (Kind::App, app.to_path_buf())
        } else if parent.file_name().is_some_and(|n| n == "bin")
            && parent.parent().is_some_and(|r| r.join("profiles").is_dir())
        {
            let root = parent.parent().unwrap_or(parent);
            (Kind::Tree, root.to_path_buf())
        } else {
            (Kind::Loose, parent.to_path_buf())
        };
        Ok(Install {
            kind,
            exe: exe.to_path_buf(),
            root,
            home: home.to_path_buf(),
        })
    }
}

/// The package for `kind` and its `.sha256`.
pub fn pick(release: &Release, kind: Kind, web: bool) -> Result<(Asset, Asset), UpdateError> {
    let v = release.version();
    let ext = if kind == Kind::App { "dmg" } else { "tar.gz" };
    let suffix = if web { "" } else { "-no-web" };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let find = |name: &str| release.assets.iter().find(|a| a.name == name).cloned();
    for flavour in ["universal", arch] {
        let name = format!("pdh-{v}-macos-{flavour}{suffix}.{ext}");
        if let (Some(pkg), Some(sha)) = (find(&name), find(&format!("{name}.sha256"))) {
            return Ok((pkg, sha));
        }
    }
    let have: Vec<&str> = release.assets.iter().map(|a| a.name.as_str()).collect();
    Err(msg(format!(
        "release {} has no {ext} package (with .sha256) for this install; it has: {}",
        release.tag_name,
        if have.is_empty() {
            "nothing".to_string()
        } else {
            have.join(", ")
        }
    )))
}

/// The SHA-256 of a file, as lowercase hex.
pub fn sha256_hex(path: &Path) -> Result<String, UpdateError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `sha_text` (a `.sha256` file: the hash, then maybe a name) matches `path`.
pub fn check_sha(path: &Path, sha_text: &str) -> Result<(), UpdateError> {
    let want = sha_text
        .split_whitespace()
        .next()
        .ok_or_else(|| msg("the .sha256 file is empty"))?
        .to_lowercase();
    let got = sha256_hex(path)?;
    if got != want {
        return Err(msg(format!(
            "{}: checksum {got} does not match the release's {want}",
            path.display()
        )));
    }
    Ok(())
}

/// The `TeamIdentifier=` of `codesign -dv` output; `None` when missing or
/// `not set` (ad hoc signed).
pub fn team_id(codesign_dv_stderr: &str) -> Option<String> {
    codesign_dv_stderr
        .lines()
        .find_map(|l| l.trim().strip_prefix("TeamIdentifier="))
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "not set")
        .map(str::to_string)
}

fn codesign_team(path: &Path) -> Option<String> {
    let out = Command::new("codesign")
        .args(["-dv", "--verbose=2"])
        .arg(path)
        .output()
        .ok()?;
    team_id(&String::from_utf8_lossy(&out.stderr))
}

/// On macOS, when this pdh is signed by a team: `new_target` must verify
/// strictly and be signed by the same team. Elsewhere, or unsigned, nothing.
pub fn verify_signature(
    current_exe: &Path,
    new_target: &Path,
    deep: bool,
) -> Result<(), UpdateError> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let Some(team) = codesign_team(current_exe) else {
        return Ok(());
    };
    let mut cmd = Command::new("codesign");
    cmd.args(["--verify", "--strict"]);
    if deep {
        cmd.arg("--deep");
    }
    let out = cmd.arg(new_target).output()?;
    if !out.status.success() {
        return Err(msg(format!(
            "{} does not verify: {}",
            new_target.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    match codesign_team(new_target) {
        Some(t) if t == team => Ok(()),
        other => Err(msg(format!(
            "{} is signed by {} instead of {team}",
            new_target.display(),
            other.as_deref().unwrap_or("no team")
        ))),
    }
}

async fn download(client: &reqwest::Client, url: &str, dest: &Path) -> Result<(), UpdateError> {
    let mut resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(msg(format!("{url}: {status}")));
    }
    let mut file = std::fs::File::create(dest)?;
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk)?;
    }
    file.flush()?;
    Ok(())
}

/// A downloaded, verified and unpacked release.
#[derive(Debug, Clone)]
pub struct Staged {
    pub version: String,
    pub kind: Kind,
    /// The unpacked release folder, or the staged `.app` for App.
    pub root: PathBuf,
}

impl Staged {
    pub fn pdh(&self) -> PathBuf {
        match self.kind {
            Kind::App => self.root.join("Contents/MacOS/pdh"),
            Kind::Tree | Kind::Loose => self.root.join("bin/pdh"),
        }
    }

    pub fn data(&self, dir: &str) -> PathBuf {
        match self.kind {
            Kind::App => self.root.join("Contents/Resources").join(dir),
            Kind::Tree | Kind::Loose => self.root.join(dir),
        }
    }
}

/// The marker a fully staged update leaves; it holds the staged root.
const VERIFIED: &str = "verified";

fn run(cmd: &mut Command) -> Result<(), UpdateError> {
    let out = cmd.output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(msg(format!(
            "{:?} failed: {}",
            cmd.get_program(),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// The unpacked release folder under `unpacked`: itself when it holds
/// `bin/pdh`, else its one subfolder that does.
fn tree_root(unpacked: &Path) -> Result<PathBuf, UpdateError> {
    if unpacked.join("bin/pdh").is_file() {
        return Ok(unpacked.to_path_buf());
    }
    for entry in std::fs::read_dir(unpacked)? {
        let path = entry?.path();
        if path.join("bin/pdh").is_file() {
            return Ok(path);
        }
    }
    Err(msg("the package has no bin/pdh"))
}

/// Copy the `.app` out of a `.dmg` into `dir`.
fn unpack_dmg(dmg: &Path, dir: &Path) -> Result<PathBuf, UpdateError> {
    let mount = dir.join("mnt");
    std::fs::create_dir_all(&mount)?;
    run(Command::new("hdiutil")
        .args([
            "attach",
            "-nobrowse",
            "-readonly",
            "-noautoopen",
            "-mountpoint",
        ])
        .arg(&mount)
        .arg(dmg))?;
    let copied = (|| -> Result<PathBuf, UpdateError> {
        let app = std::fs::read_dir(&mount)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .ok_or_else(|| msg("the .dmg holds no .app"))?;
        let name = app.file_name().ok_or_else(|| msg("the .app has no name"))?;
        let dest = dir.join(name);
        run(Command::new("ditto").arg(&app).arg(&dest))?;
        Ok(dest)
    })();
    let detached = run(Command::new("hdiutil")
        .args(["detach", "-quiet"])
        .arg(&mount));
    let dest = copied?;
    detached?;
    let _ = std::fs::remove_dir(&mount);
    Ok(dest)
}

/// Download, verify and unpack `release` for `install` into
/// `$PDH_HOME/updates/<version>`, reusing it when already verified.
pub async fn stage(
    client: &reqwest::Client,
    release: &Release,
    install: &Install,
    web: bool,
) -> Result<Staged, UpdateError> {
    let version = release.version().to_string();
    let updates = install.home.join("updates");
    let dir = updates.join(&version);
    let staged = |root: PathBuf| Staged {
        version: version.clone(),
        kind: install.kind,
        root,
    };
    if let Ok(text) = std::fs::read_to_string(dir.join(VERIFIED)) {
        let root = PathBuf::from(text.trim());
        if !text.trim().is_empty() && root.exists() {
            return Ok(staged(root));
        }
    }
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    std::fs::create_dir_all(&dir)?;
    for entry in std::fs::read_dir(&updates)? {
        let path = entry?.path();
        if path.is_dir() && path != dir {
            std::fs::remove_dir_all(&path)?;
        }
    }

    let (pkg, sha) = pick(release, install.kind, web)?;
    let pkg_path = dir.join(&pkg.name);
    let sha_path = dir.join(&sha.name);
    download(client, &sha.browser_download_url, &sha_path).await?;
    download(client, &pkg.browser_download_url, &pkg_path).await?;

    let kind = install.kind;
    let exe = install.exe.clone();
    let work = dir.clone();
    let root = tokio::task::spawn_blocking(move || -> Result<PathBuf, UpdateError> {
        check_sha(&pkg_path, &std::fs::read_to_string(&sha_path)?)?;
        let root = if kind == Kind::App {
            unpack_dmg(&pkg_path, &work)?
        } else {
            let unpacked = work.join("unpacked");
            std::fs::create_dir_all(&unpacked)?;
            run(Command::new("tar")
                .arg("-xzf")
                .arg(&pkg_path)
                .arg("-C")
                .arg(&unpacked))?;
            tree_root(&unpacked)?
        };
        let (target, deep) = if kind == Kind::App {
            (root.clone(), true)
        } else {
            (root.join("bin/pdh"), false)
        };
        if !target.exists() {
            return Err(msg(format!("{} is missing", target.display())));
        }
        verify_signature(&exe, &target, deep)?;
        // `apply` swaps every file in `bin/`, so each must be ours.
        if kind != Kind::App {
            for bin in bin_files(&root.join("bin"))? {
                if bin != target {
                    verify_signature(&exe, &bin, false)?;
                }
            }
        }
        std::fs::remove_file(&pkg_path)?;
        Ok(root)
    })
    .await
    .map_err(|e| msg(format!("staging stopped: {e}")))??;

    let result = staged(root);
    if !result.pdh().is_file() {
        return Err(msg(format!("{} is missing", result.pdh().display())));
    }
    std::fs::write(dir.join(VERIFIED), result.root.to_string_lossy().as_bytes())?;
    Ok(result)
}

/// The files in a staged `bin/` (symlinks and folders aside), sorted.
fn bin_files(bin: &Path) -> Result<Vec<PathBuf>, UpdateError> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(bin)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

/// Copies `src` into `dst`, merging into what is there: folders are
/// created, symlinks recreated, files copied (with their permissions).
pub fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link = std::fs::read_link(src)?;
        if std::fs::symlink_metadata(dst).is_ok() {
            remove_any(dst)?;
        }
        std::os::unix::fs::symlink(link, dst)?;
    } else if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if dst.is_dir() {
            std::fs::remove_dir_all(dst)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

/// Removes a file, symlink or folder.
fn remove_any(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        remove_any(path)?;
    }
    Ok(())
}

#[derive(Debug)]
struct Swap {
    target: PathBuf,
    old: Option<PathBuf>,
    keep_old: bool,
}

/// The swaps an [`apply`] made: [`Applied::rollback`] undoes them,
/// [`Applied::finish`] drops the file backups.
#[derive(Debug, Default)]
pub struct Applied {
    swaps: Vec<Swap>,
}

/// Puts `src` in place of `target` (merged over a copy of it with `merge`),
/// keeping the old one beside it as `.<name>.pdh-old`.
fn swap_in(target: &Path, src: &Path, merge: bool) -> Result<Swap, UpdateError> {
    let parent = target
        .parent()
        .ok_or_else(|| msg(format!("{} has no folder", target.display())))?;
    let name = target
        .file_name()
        .ok_or_else(|| msg(format!("{} has no name", target.display())))?
        .to_string_lossy()
        .into_owned();
    let tmp = parent.join(format!(".{name}.pdh-new"));
    let old = parent.join(format!(".{name}.pdh-old"));
    remove_if_present(&tmp)?;
    remove_if_present(&old)?;
    if merge && target.is_dir() {
        copy_tree(target, &tmp)?;
    }
    copy_tree(src, &tmp)?;
    let had = std::fs::symlink_metadata(target).is_ok();
    if had {
        std::fs::rename(target, &old)?;
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        if had {
            let _ = std::fs::rename(&old, target);
        }
        let _ = remove_if_present(&tmp);
        return Err(e.into());
    }
    Ok(Swap {
        target: target.to_path_buf(),
        old: had.then_some(old),
        keep_old: merge,
    })
}

impl Applied {
    /// Puts every swapped path back, newest first.
    pub fn rollback(self) {
        for swap in self.swaps.into_iter().rev() {
            if let Err(error) = remove_if_present(&swap.target) {
                tracing::warn!(%error, target = %swap.target.display(), "rollback: removing");
            }
            if let Some(old) = &swap.old
                && let Err(error) = std::fs::rename(old, &swap.target)
            {
                tracing::warn!(%error, target = %swap.target.display(), "rollback: restoring");
            }
        }
    }

    /// Drops the replaced files; folder backups stay until the next update.
    pub fn finish(self) {
        for swap in self.swaps {
            if swap.keep_old {
                continue;
            }
            if let Some(old) = &swap.old
                && std::fs::symlink_metadata(old).is_ok_and(|m| !m.is_dir())
                && let Err(error) = std::fs::remove_file(old)
            {
                tracing::warn!(%error, old = %old.display(), "removing the old file");
            }
        }
    }
}

/// The data folders a release ships beside its binaries.
pub const DATA_DIRS: [&str; 6] = [
    "profiles",
    "agents",
    "pipelines",
    "catalog",
    "skills",
    "plugins-dist",
];
/// The ones a `$PDH_HOME` may hold its own copy of.
pub const HOME_DATA_DIRS: [&str; 4] = ["profiles", "agents", "pipelines", "plugins-dist"];

/// Installs `staged` over `install`. On a failure, what was swapped already
/// is rolled back.
pub fn apply(install: &Install, staged: &Staged) -> Result<Applied, UpdateError> {
    let mut applied = Applied::default();
    match apply_into(install, staged, &mut applied) {
        Ok(()) => Ok(applied),
        Err(e) => {
            applied.rollback();
            Err(e)
        }
    }
}

fn apply_into(
    install: &Install,
    staged: &Staged,
    applied: &mut Applied,
) -> Result<(), UpdateError> {
    let bins = |dest: &Path, applied: &mut Applied| -> Result<(), UpdateError> {
        for entry in std::fs::read_dir(staged.root.join("bin"))? {
            let entry = entry?;
            // `stage` only verifies regular files; a symlink or folder here
            // would be installed unverified.
            if !entry.file_type()?.is_file() {
                return Err(msg(format!("{} is not a file", entry.path().display())));
            }
            applied.swaps.push(swap_in(
                &dest.join(entry.file_name()),
                &entry.path(),
                false,
            )?);
        }
        Ok(())
    };
    match install.kind {
        Kind::App => applied
            .swaps
            .push(swap_in(&install.root, &staged.root, false)?),
        Kind::Tree => {
            bins(&install.root.join("bin"), applied)?;
            for d in DATA_DIRS {
                let src = staged.data(d);
                if src.exists() {
                    applied
                        .swaps
                        .push(swap_in(&install.root.join(d), &src, d != "plugins-dist")?);
                }
            }
        }
        Kind::Loose => bins(&install.root, applied)?,
    }
    if install.home.join("profiles").is_dir() && install.home != install.root {
        for d in HOME_DATA_DIRS {
            let (dest, src) = (install.home.join(d), staged.data(d));
            if dest.exists() && src.exists() {
                applied
                    .swaps
                    .push(swap_in(&dest, &src, d != "plugins-dist")?);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(name: &str) -> Asset {
        Asset {
            name: name.to_string(),
            browser_download_url: format!("https://example.invalid/{name}"),
        }
    }

    fn release(tag: &str, names: &[&str]) -> Release {
        Release {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: false,
            assets: names.iter().map(|n| asset(n)).collect(),
            body: String::new(),
        }
    }

    #[test]
    fn update_bin_files_lists_every_file_to_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(bin.join("sub")).unwrap();
        for name in ["pdh", "pdh-tui", "pdh-gui"] {
            std::fs::write(bin.join(name), "").unwrap();
        }
        std::os::unix::fs::symlink("pdh", bin.join("link")).unwrap();
        let names: Vec<_> = bin_files(&bin)
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["pdh", "pdh-gui", "pdh-tui"]);
    }

    #[test]
    fn update_versions_parse_and_compare() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.10.0"), Some((0, 10, 0)));
        assert_eq!(parse_version("1.2.3-rc.1"), None);
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert_eq!(parse_version("x.2.3"), None);
        assert!(newer("0.9.9", "v0.10.0"));
        assert!(!newer("0.10.0", "0.10.0"));
        assert!(!newer("0.10.1", "0.10.0"));
        assert!(!newer("0.10.0", "0.11.0-beta"));
        assert_eq!(release("v2.0.0", &[]).version(), "2.0.0");
    }

    #[test]
    fn update_release_deserializes_with_defaults() {
        let r: Release = serde_json::from_str(r#"{"tag_name": "v1.0.0"}"#).unwrap();
        assert!(!r.draft && !r.prerelease && r.assets.is_empty());
    }

    #[test]
    fn update_pick_prefers_universal_then_arch() {
        let r = release(
            "v1.0.0",
            &[
                "pdh-1.0.0-macos-universal.tar.gz",
                "pdh-1.0.0-macos-universal.tar.gz.sha256",
                "pdh-1.0.0-macos-arm64.tar.gz",
                "pdh-1.0.0-macos-arm64.tar.gz.sha256",
                "pdh-1.0.0-macos-universal.dmg",
                "pdh-1.0.0-macos-universal.dmg.sha256",
            ],
        );
        let (pkg, sha) = pick(&r, Kind::Tree, true).unwrap();
        assert_eq!(pkg.name, "pdh-1.0.0-macos-universal.tar.gz");
        assert_eq!(sha.name, "pdh-1.0.0-macos-universal.tar.gz.sha256");
        assert_eq!(
            pick(&r, Kind::App, true).unwrap().0.name,
            "pdh-1.0.0-macos-universal.dmg"
        );

        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x86_64"
        };
        let name = format!("pdh-1.0.0-macos-{arch}-no-web.tar.gz");
        let sha_name = format!("{name}.sha256");
        let r = release("v1.0.0", &[name.as_str(), sha_name.as_str()]);
        assert_eq!(pick(&r, Kind::Loose, false).unwrap().0.name, name);
        // The web build is not there, nor a .dmg.
        assert!(pick(&r, Kind::Loose, true).is_err());
        let err = pick(&r, Kind::App, false).unwrap_err().to_string();
        assert!(err.contains(&name), "{err}");
    }

    #[test]
    fn update_pick_needs_the_checksum() {
        let r = release("v1.0.0", &["pdh-1.0.0-macos-universal.tar.gz"]);
        assert!(pick(&r, Kind::Tree, true).is_err());
    }

    #[test]
    fn update_sha_checks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, b"abc").unwrap();
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_hex(&file).unwrap(), hash);
        check_sha(&file, &format!("{}  pdh.tar.gz\n", hash.to_uppercase())).unwrap();
        assert!(check_sha(&file, "00ff  pdh.tar.gz").is_err());
        assert!(check_sha(&file, "  ").is_err());
    }

    #[test]
    fn update_team_id_parses_codesign_output() {
        let out = "Executable=/x/pdh\nIdentifier=pdh\nTeamIdentifier=ABCDE12345\n";
        assert_eq!(team_id(out).as_deref(), Some("ABCDE12345"));
        assert_eq!(team_id("TeamIdentifier=not set\n"), None);
        assert_eq!(team_id("Identifier=pdh\n"), None);
    }

    #[test]
    fn update_detects_the_install_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");

        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("crates")).unwrap();
        std::fs::write(src.join("Cargo.toml"), "").unwrap();
        std::fs::create_dir_all(src.join("target/release")).unwrap();
        assert!(Install::detect(&src.join("target/release/pdh"), &home).is_err());

        let app = tmp.path().join("Apps/PDH.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources/profiles")).unwrap();
        let i = Install::detect(&app.join("Contents/MacOS/pdh"), &home).unwrap();
        assert_eq!((i.kind, i.root.as_path()), (Kind::App, app.as_path()));
        assert_eq!(i.home, home);

        let tree = tmp.path().join("pdh-1.0.0");
        std::fs::create_dir_all(tree.join("bin")).unwrap();
        std::fs::create_dir_all(tree.join("profiles")).unwrap();
        let i = Install::detect(&tree.join("bin/pdh"), &home).unwrap();
        assert_eq!((i.kind, i.root.as_path()), (Kind::Tree, tree.as_path()));

        let loose = tmp.path().join("usr/bin");
        std::fs::create_dir_all(&loose).unwrap();
        let i = Install::detect(&loose.join("pdh"), &home).unwrap();
        assert_eq!((i.kind, i.root.as_path()), (Kind::Loose, loose.as_path()));
    }

    #[test]
    fn update_staged_paths() {
        let app = Staged {
            version: "1.0.0".into(),
            kind: Kind::App,
            root: PathBuf::from("/u/PDH.app"),
        };
        assert_eq!(app.pdh(), PathBuf::from("/u/PDH.app/Contents/MacOS/pdh"));
        assert_eq!(
            app.data("profiles"),
            PathBuf::from("/u/PDH.app/Contents/Resources/profiles")
        );
        let tree = Staged {
            kind: Kind::Tree,
            root: PathBuf::from("/u/pdh-1.0.0"),
            ..app
        };
        assert_eq!(tree.pdh(), PathBuf::from("/u/pdh-1.0.0/bin/pdh"));
        assert_eq!(
            tree.data("profiles"),
            PathBuf::from("/u/pdh-1.0.0/profiles")
        );
    }

    #[tokio::test]
    async fn update_stage_reuses_a_verified_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let dir = home.join("updates/1.0.0");
        let root = dir.join("unpacked/pdh-1.0.0");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::write(root.join("bin/pdh"), "").unwrap();
        std::fs::write(dir.join(VERIFIED), root.to_string_lossy().as_bytes()).unwrap();
        let install = Install {
            kind: Kind::Tree,
            exe: tmp.path().join("bin/pdh"),
            root: tmp.path().to_path_buf(),
            home,
        };
        // No assets and no network: it must not try to download.
        let r = release("v1.0.0", &[]);
        let staged = stage(&client().unwrap(), &r, &install, true).await.unwrap();
        assert_eq!(staged.root, root);
        assert_eq!(staged.version, "1.0.0");
    }

    #[test]
    fn update_tree_root_finds_bin_pdh() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("pdh-1.0.0");
        std::fs::create_dir_all(inner.join("bin")).unwrap();
        std::fs::write(inner.join("bin/pdh"), "").unwrap();
        assert_eq!(tree_root(tmp.path()).unwrap(), inner);
        assert!(tree_root(&inner.join("bin")).is_err());
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// An installed tree and a staged release beside it.
    fn tree_fixture(dir: &Path) -> (Install, Staged) {
        let root = dir.join("install");
        put(&root.join("bin/pdh"), "old");
        put(&root.join("profiles/coding.toml"), "old");
        put(&root.join("profiles/mine.toml"), "mine");
        put(&root.join("plugins-dist/x"), "x");
        let new = dir.join("staged");
        put(&new.join("bin/pdh"), "new");
        put(&new.join("profiles/coding.toml"), "new");
        put(&new.join("plugins-dist/y"), "y");
        let install = Install {
            kind: Kind::Tree,
            exe: root.join("bin/pdh"),
            root: root.clone(),
            home: dir.join("home"),
        };
        let staged = Staged {
            version: "9.9.9".into(),
            kind: Kind::Tree,
            root: new,
        };
        (install, staged)
    }

    #[test]
    fn update_apply_tree_merges_and_replaces() {
        let tmp = tempfile::tempdir().unwrap();
        let (install, staged) = tree_fixture(tmp.path());
        let applied = apply(&install, &staged).unwrap();
        let root = &install.root;
        assert_eq!(read(&root.join("bin/pdh")), "new");
        assert_eq!(read(&root.join("profiles/coding.toml")), "new");
        assert_eq!(read(&root.join("profiles/mine.toml")), "mine");
        assert!(root.join("plugins-dist/y").is_file());
        assert!(!root.join("plugins-dist/x").exists());
        assert!(root.join(".profiles.pdh-old").is_dir());
        applied.finish();
        assert!(!root.join("bin/.pdh.pdh-old").exists());
        assert!(root.join(".profiles.pdh-old").is_dir());
    }

    #[test]
    fn update_apply_rejects_a_symlink_in_bin() {
        let tmp = tempfile::tempdir().unwrap();
        let install_root = tmp.path().join("install");
        put(&install_root.join("bin/pdh"), "old");
        let staged_root = tmp.path().join("staged");
        put(&staged_root.join("bin/pdh"), "new");
        std::os::unix::fs::symlink("pdh", staged_root.join("bin/link")).unwrap();
        let install = Install {
            kind: Kind::Tree,
            exe: install_root.join("bin/pdh"),
            root: install_root.clone(),
            home: tmp.path().join("home"),
        };
        let staged = Staged {
            version: "9.9.9".into(),
            kind: Kind::Tree,
            root: staged_root,
        };
        let e = apply(&install, &staged).unwrap_err();
        assert!(e.to_string().contains("is not a file"), "{e}");
        // Nothing moved: the old file is still there, no swaps are left.
        assert_eq!(read(&install_root.join("bin/pdh")), "old");
        assert!(!install_root.join("bin/.pdh.pdh-new").exists());
        assert!(!install_root.join("bin/.pdh.pdh-old").exists());
    }

    #[test]
    fn update_rollback_restores() {
        let tmp = tempfile::tempdir().unwrap();
        let (install, staged) = tree_fixture(tmp.path());
        apply(&install, &staged).unwrap().rollback();
        let root = &install.root;
        assert_eq!(read(&root.join("bin/pdh")), "old");
        assert_eq!(read(&root.join("profiles/coding.toml")), "old");
        assert_eq!(read(&root.join("profiles/mine.toml")), "mine");
        assert!(root.join("plugins-dist/x").is_file());
        assert!(!root.join("plugins-dist/y").exists());
    }

    #[test]
    fn update_apply_refreshes_home_data() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        put(&dir.join("loose/pdh"), "old");
        put(&dir.join("home/profiles/coding.toml"), "old");
        put(&dir.join("home/profiles/mine.toml"), "mine");
        put(&dir.join("staged/bin/pdh"), "new");
        put(&dir.join("staged/profiles/coding.toml"), "new");
        put(&dir.join("staged/agents/a.toml"), "a");
        let install = Install {
            kind: Kind::Loose,
            exe: dir.join("loose/pdh"),
            root: dir.join("loose"),
            home: dir.join("home"),
        };
        let staged = Staged {
            version: "9.9.9".into(),
            kind: Kind::Loose,
            root: dir.join("staged"),
        };
        apply(&install, &staged).unwrap().finish();
        assert_eq!(read(&dir.join("loose/pdh")), "new");
        assert_eq!(read(&dir.join("home/profiles/coding.toml")), "new");
        assert_eq!(read(&dir.join("home/profiles/mine.toml")), "mine");
        // A folder the home does not hold is left out.
        assert!(!dir.join("home/agents").exists());
    }
}
