//! Profile patches the New session dialog offers: `*.toml` files in
//! `$PDH_HOME/patches` and in the `patches` folder next to each profile the
//! daemon lists (the repo's `profiles/patches`, a workspace's, ...).

use std::path::{Path, PathBuf};

use pdh_client::pdh_protocol as proto;

#[derive(Debug, Clone, PartialEq)]
pub struct PatchInfo {
    /// The file stem.
    pub name: String,
    /// Absolute path, as sent in `session.create`.
    pub path: PathBuf,
    /// The first comment line.
    pub summary: String,
}

/// Where to look, first wins: `<home>/patches`, then `<profile dir>/patches`
/// for each listed profile in list order, without duplicates.
pub fn dirs(home: &Path, profiles: &[proto::ProfileInfo]) -> Vec<PathBuf> {
    let mut out = vec![home.join("patches")];
    for p in profiles {
        if let Some(parent) = p.path.parent() {
            let dir = parent.join("patches");
            if !out.contains(&dir) {
                out.push(dir);
            }
        }
    }
    out
}

/// Every `*.toml` in `dirs` (not recursive), the first of each name winning,
/// sorted by name. Missing or unreadable folders are skipped.
pub fn discover(dirs: &[PathBuf]) -> Vec<PatchInfo> {
    let mut out: Vec<PatchInfo> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "toml"))
            .collect();
        found.sort();
        for path in found {
            let Some(name) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
                continue;
            };
            if out.iter().any(|p| p.name == name) {
                continue;
            }
            let summary = std::fs::read_to_string(&path)
                .map(|t| summary(&t))
                .unwrap_or_default();
            let path = std::path::absolute(&path).unwrap_or(path);
            out.push(PatchInfo {
                name,
                path,
                summary,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The first comment line without its `#`s and surrounding whitespace.
pub fn summary(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| l.starts_with('#'))
        .map(|l| l.trim_start_matches('#').trim().to_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "pdh-gui-patches-{}-{tag}-{}",
                std::process::id(),
                format!("{:?}", std::thread::current().id()).replace(['(', ')'], "")
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn profile(path: &str) -> proto::ProfileInfo {
        proto::ProfileInfo {
            name: "p".into(),
            path: path.into(),
            description: String::new(),
        }
    }

    #[test]
    fn summary_is_the_first_comment_line() {
        assert_eq!(summary("\n\n  # Hello there  \n# second\n"), "Hello there");
        assert_eq!(summary("## x\n"), "x");
        assert_eq!(summary("###\n# y"), "");
        assert_eq!(summary("[[plugin]]\nid = \"a\"\n"), "");
        assert_eq!(summary("key = 1\n  # after a key\n# later"), "after a key");
        assert_eq!(summary(""), "");
    }

    #[test]
    fn real_patch_headers_have_summaries() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../profiles/patches");
        let text = std::fs::read_to_string(dir.join("rust-hooks.toml")).unwrap();
        assert!(summary(&text).starts_with("After any edit to a Rust file"));
    }

    #[test]
    fn dirs_put_home_first_and_dedup() {
        let d = dirs(
            Path::new("/h"),
            &[
                profile("/repo/profiles/coding.toml"),
                profile("/ws/profiles/x.toml"),
                profile("/repo/profiles/minimal.toml"),
                profile("/h/profiles/mine.toml"),
            ],
        );
        assert_eq!(
            d,
            [
                PathBuf::from("/h/patches"),
                "/repo/profiles/patches".into(),
                "/ws/profiles/patches".into(),
                "/h/profiles/patches".into(),
            ]
        );
        assert_eq!(dirs(Path::new("/h"), &[]), [PathBuf::from("/h/patches")]);
    }

    #[test]
    fn discover_picks_toml_files_home_first_sorted() {
        let t = Tmp::new("discover");
        let home_b = t.write("home/patches/b.toml", "# home b\n");
        t.write("repo/patches/b.toml", "# repo b\n");
        let repo_a = t.write("repo/patches/a.toml", "x = 1\n");
        let repo_c = t.write("repo/patches/c.toml", "# C\n");
        t.write("repo/patches/readme.md", "# not a patch\n");
        t.write("repo/patches/sub/d.toml", "# nested\n");
        let found = discover(&[
            t.0.join("home/patches"),
            t.0.join("missing/patches"),
            t.0.join("repo/patches"),
        ]);
        assert_eq!(
            found,
            [
                PatchInfo {
                    name: "a".into(),
                    path: repo_a,
                    summary: String::new()
                },
                PatchInfo {
                    name: "b".into(),
                    path: home_b,
                    summary: "home b".into()
                },
                PatchInfo {
                    name: "c".into(),
                    path: repo_c,
                    summary: "C".into()
                },
            ]
        );
        assert!(found.iter().all(|p| p.path.is_absolute()));
        assert!(discover(&[t.0.join("nope")]).is_empty());
    }
}
