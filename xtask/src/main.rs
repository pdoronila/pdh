//! Repo tasks, run as `cargo pdh <task>`.
//!
//! - `new-plugin <name> --world <world> [--dir <plugins dir>]`
//! - `gen-skill [--check]`: regenerate `skills/pdh-plugin-authoring/SKILL.md`
//!   from its source, the WIT and the templates (`--check` fails on drift).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use pdh_templates::{WORLDS, render, valid_name};

/// From a plugin in `plugins/<name>` to the repo's WIT.
const REPO_WIT: &str = "../../crates/pdh-wit/wit";

mod skill;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("new-plugin") => {
            let opts = NewPlugin::parse(&args[1..])?;
            let dir = new_plugin(&opts)?;
            println!("created {}", dir.display());
            println!("build it with `just plugins`");
            Ok(())
        }
        Some("gen-skill") => {
            let check = args.iter().any(|a| a == "--check");
            let changed = skill::generate(&skill::repo(), check)?;
            match (check, changed) {
                (true, true) => bail!(
                    "skills/pdh-plugin-authoring/SKILL.md is out of date with the WIT or templates; run `cargo pdh gen-skill`"
                ),
                (true, false) => println!("skill is up to date"),
                (false, true) => println!("wrote skills/pdh-plugin-authoring/SKILL.md"),
                (false, false) => println!("skill already up to date"),
            }
            Ok(())
        }
        _ => bail!(
            "usage: cargo pdh new-plugin <name> --world <world> [--dir <plugins dir>] | cargo pdh gen-skill [--check]"
        ),
    }
}

#[derive(Debug)]
struct NewPlugin {
    name: String,
    world: String,
    plugins_dir: PathBuf,
}

impl NewPlugin {
    fn parse(args: &[String]) -> Result<Self> {
        let mut name = None;
        let mut world = None;
        let mut plugins_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugins");
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--world" => world = Some(it.next().context("--world needs a value")?.clone()),
                "--dir" => plugins_dir = PathBuf::from(it.next().context("--dir needs a value")?),
                flag if flag.starts_with('-') => bail!("unknown flag {flag}"),
                value if name.is_none() => name = Some(value.to_owned()),
                extra => bail!("unexpected argument {extra}"),
            }
        }
        Ok(Self {
            name: name.context("missing plugin name")?,
            world: world.context("missing --world")?,
            plugins_dir,
        })
    }
}

fn new_plugin(opts: &NewPlugin) -> Result<PathBuf> {
    let name = &opts.name;
    if !valid_name(name) {
        bail!("plugin name {name:?} must be kebab-case ([a-z][a-z0-9-]*)");
    }
    let Some(files) = render(&opts.world, name, REPO_WIT) else {
        bail!(
            "unknown world {}; expected one of {}",
            opts.world,
            WORLDS.join(", ")
        );
    };
    let dir = opts.plugins_dir.join(name);
    if dir.exists() {
        bail!("{} already exists", dir.display());
    }
    for (path, text) in files {
        let target = dir.join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&target, text).with_context(|| format!("writing {}", target.display()))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn opts(name: &str, world: &str, dir: &Path) -> NewPlugin {
        NewPlugin {
            name: name.into(),
            world: world.into(),
            plugins_dir: dir.to_owned(),
        }
    }

    #[test]
    fn generates_a_tool_plugin() {
        let tmp = std::env::temp_dir().join(format!("pdh-xtask-{}", std::process::id()));
        let dir = new_plugin(&opts("word-count", "tool-plugin", &tmp)).unwrap();
        let manifest = std::fs::read_to_string(dir.join("pdh-plugin.toml")).unwrap();
        assert!(manifest.contains("id = \"pdh.tool.word-count\""));
        assert!(manifest.contains("artifact = \"word_count.wasm\""));
        let lib = std::fs::read_to_string(dir.join("src/lib.rs")).unwrap();
        assert!(lib.contains("name: \"word-count\".into()"));
        assert!(lib.contains(REPO_WIT));
        assert!(!lib.contains("{{"));
        assert!(
            new_plugin(&opts("word-count", "tool-plugin", &tmp)).is_err(),
            "no overwrite"
        );
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn rejects_bad_names_and_worlds() {
        let tmp = std::env::temp_dir();
        assert!(new_plugin(&opts("Bad_Name", "tool-plugin", &tmp)).is_err());
        assert!(new_plugin(&opts("Bad", "model-plugin", &tmp)).is_err());
        assert!(new_plugin(&opts("x", "nope", &tmp)).is_err());
    }

    #[test]
    fn parses_args() {
        let args: Vec<String> = ["demo", "--world", "tool-plugin", "--dir", "/tmp/p"]
            .map(String::from)
            .into();
        let parsed = NewPlugin::parse(&args).unwrap();
        assert_eq!(
            (parsed.name.as_str(), parsed.world.as_str()),
            ("demo", "tool-plugin")
        );
        assert_eq!(parsed.plugins_dir, PathBuf::from("/tmp/p"));
        assert!(NewPlugin::parse(&["demo".into()]).is_err());
    }
}
