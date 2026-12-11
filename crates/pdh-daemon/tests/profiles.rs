//! Layered profiles: built-in → profile → $PDH_HOME patch → --patch files.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use pdh_daemon::profile::compose;
use serde_json::json;
use tempfile::TempDir;

fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

const PROFILE: &str = r#"
[[plugin]]
slot = "model"
wasm = "dist/model-mock"
config = { fixture = "a.json", params = { temperature = 0.2, top_p = 1.0 } }

[[plugin]]
slot = "shell"
wasm = "dist/tool-shell"
"#;

#[test]
fn built_in_slots_come_first_and_the_profile_overrides_them() {
    let dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let profile = write(
        dir.path(),
        "p.toml",
        &format!("{PROFILE}\n[[plugin]]\nslot = \"exec\"\nnative = \"sandbox-exec\"\n"),
    );
    let c = compose(&profile, home.path(), &[]).unwrap();
    let slots: Vec<&str> = c.profile.plugins.iter().map(|e| e.slot.as_str()).collect();
    // No `prompt`, `session`, `catalog` or `budgets`: they are WASM plugins
    // added from the profile's `plugins-dist`, and this profile's plugins
    // come from `dist`.
    assert_eq!(slots, ["registry", "exec", "credentials", "model", "shell"]);
    assert_eq!(
        c.profile.entry("exec").unwrap().native.as_deref(),
        Some("sandbox-exec")
    );
    // Paths resolve against the profile's directory.
    let model = c.profile.entry("model").unwrap();
    assert_eq!(
        model.wasm.as_deref(),
        Some(dir.path().join("dist/model-mock").as_path())
    );
    assert_eq!(c.layers.len(), 2);
    assert_eq!(c.layers[0].source, "built-in");
}

#[test]
fn home_and_cli_patches_merge_in_order() {
    let dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let profile = write(dir.path(), "p.toml", PROFILE);
    write(
        home.path(),
        "profile.patch.toml",
        "[[plugin]]\nslot = \"model\"\nconfig = { params = { temperature = 0.7 } }\n",
    );
    let patches = TempDir::new().unwrap();
    let p1 = write(
        patches.path(),
        "one.toml",
        "[[plugin]]\nslot = \"shell\"\nremove = true\n\n[[plugin]]\nslot = \"panel\"\nwasm = \"plugins/cost-panel\"\n",
    );
    let p2 = write(
        patches.path(),
        "two.toml",
        "[[plugin]]\nslot = \"model\"\nconfig = { fixture = \"b.json\" }\nenv = [\"PDH_X\"]\n\n[[redaction.patterns]]\nkind = \"internal\"\nregex = \"itok_[a-z]+\"\n",
    );
    let c = compose(&profile, home.path(), &[p1.clone(), p2]).unwrap();
    let model = c.profile.entry("model").unwrap();
    // Deep merge: home set temperature, the profile's top_p survives, the
    // last patch replaced the fixture; the source is untouched.
    assert_eq!(
        model.config,
        json!({ "fixture": "b.json", "params": { "temperature": 0.7, "top_p": 1.0 } })
    );
    assert_eq!(model.env, ["PDH_X"]);
    assert!(model.wasm.as_ref().unwrap().ends_with("dist/model-mock"));
    assert!(c.profile.entry("shell").is_none(), "removed");
    // A patch's relative paths resolve against the patch's directory.
    assert_eq!(
        c.profile.entry("panel").unwrap().wasm.as_deref(),
        Some(patches.path().join("plugins/cost-panel").as_path())
    );
    assert_eq!(c.profile.redaction.patterns.len(), 1);
    let sources: Vec<&str> = c.layers.iter().map(|l| l.source.as_str()).collect();
    assert_eq!(sources.len(), 5);
    assert!(sources[2].ends_with("profile.patch.toml"));
    assert_eq!(sources[3], p1.display().to_string());
    assert_eq!(c.layers.len(), 5, "built-in, profile, home, two patches");
}

#[test]
fn a_new_slot_needs_a_source_and_bad_patches_are_named() {
    let dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let profile = write(dir.path(), "p.toml", PROFILE);
    let bad = write(
        dir.path(),
        "bad.toml",
        "[[plugin]]\nslot = \"ghost\"\nconfig = { a = 1 }\n",
    );
    let err = compose(&profile, home.path(), &[bad])
        .unwrap_err()
        .to_string();
    assert!(err.contains("ghost"), "{err}");
    let typo = write(
        dir.path(),
        "typo.toml",
        "[[plugin]]\nslot = \"model\"\nconfg = {}\n",
    );
    let err = compose(&profile, home.path(), std::slice::from_ref(&typo))
        .unwrap_err()
        .to_string();
    assert!(err.contains("typo.toml"), "{err}");
}

#[test]
fn the_shipped_patches_compose_onto_the_shipped_profiles() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let home = TempDir::new().unwrap();
    let mut patches: Vec<PathBuf> = std::fs::read_dir(root.join("profiles/patches"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    patches.sort();
    assert!(patches.len() >= 4);
    for profile in ["minimal", "test/mock", "test/mock-coding", "coding"] {
        let c = compose(
            &root.join(format!("profiles/{profile}.toml")),
            home.path(),
            &patches,
        )
        .unwrap();
        assert_eq!(
            c.profile.entry("exec").unwrap().native.as_deref(),
            Some("sandbox-exec")
        );
        assert_eq!(
            c.profile.entry("sandbox").unwrap().native.as_deref(),
            Some("sandbox-apple")
        );
        let trajectory = c.profile.entry("trajectory").unwrap().wasm.clone().unwrap();
        assert!(
            trajectory.ends_with("plugins-dist/trajectory"),
            "{}",
            trajectory.display()
        );
        let hooks = c.profile.entry("hooks").unwrap().wasm.clone().unwrap();
        assert!(hooks.ends_with("plugins-dist/hooks"), "{}", hooks.display());
        let mcp = c.profile.entry("mcp").unwrap().process.clone().unwrap();
        assert!(
            mcp.ends_with("plugins-dist/mcp-bridge"),
            "{}",
            mcp.display()
        );
        assert_eq!(
            c.profile.entry("tasks").unwrap().config["factory"],
            true,
            "the factory patch turns the gate on"
        );
        for native in ["creator", "selfhost", "sessions"] {
            // A no-selfhost build drops the selfhost native (ADR 0043).
            if native == "selfhost" && !pdh_daemon::SELFHOST_ENABLED {
                assert!(c.profile.entry(native).is_none());
                continue;
            }
            assert_eq!(
                c.profile.entry(native).unwrap().native.as_deref(),
                Some(native)
            );
        }
    }
    // The coding profile keeps its native subagents beside the Claude one.
    let coding = compose(&root.join("profiles/coding.toml"), home.path(), &patches).unwrap();
    assert_eq!(
        coding.profile.entry("agents").unwrap().native.as_deref(),
        Some("subagent")
    );
}

/// The main profile (ADR 0023) trims old tool results earlier than coding:
/// it lives for months, and its tool answers are what fills its context.
#[test]
fn the_main_profile_trims_old_tool_results_earlier() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let home = TempDir::new().unwrap();
    let main = compose(&root.join("profiles/main.toml"), home.path(), &[]).unwrap();
    let compactor = main.profile.entry("compactor").unwrap();
    assert_eq!(compactor.config["trim_at"], 40000);
    assert_eq!(compactor.config["trim_after_turns"], 2);
    // coding's settings of the same slot stay (a child's config merges key
    // by key into the parent's).
    assert_eq!(compactor.config["strategy"], "summarize");
    assert_eq!(compactor.config["keep_turns"], 2);
    assert!(
        compactor
            .wasm
            .as_ref()
            .is_some_and(|w| w.ends_with("plugins-dist/compactor"))
    );
    // Other sessions keep the later default.
    let coding = compose(&root.join("profiles/coding.toml"), home.path(), &[]).unwrap();
    assert!(
        coding
            .profile
            .entry("compactor")
            .unwrap()
            .config
            .get("trim_at")
            .is_none()
    );
}

/// A profile may extend another: the parent composes first and the child
/// is a layer over it. Codemax (ADR 0025) on coding: Opus in plan mode,
/// Sonnet otherwise, coding's own models after as fallbacks.
#[test]
fn profiles_extend_and_codemax_plans_on_opus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let home = TempDir::new().unwrap();
    let coding = compose(&root.join("profiles/coding.toml"), home.path(), &[]).unwrap();
    let child_dir = TempDir::new().unwrap();
    let child = child_dir.path().join("planner.toml");
    std::fs::write(
        &child,
        format!(
            "extends = {:?}\ndefault_mode = \"plan\"\n\n[[plugin]]\nslot = \"model\"\nconfig = {{ models = [\"claude-plan/claude-sonnet-5-5\"] }}\n",
            root.join("profiles/coding.toml").display().to_string()
        ),
    )
    .unwrap();
    let max = compose(&child, home.path(), &[]).unwrap();
    assert_eq!(max.default_mode.as_deref(), Some("plan"));
    assert_eq!(coding.default_mode, None);
    let slots = |c: &pdh_daemon::profile::Composed| -> Vec<String> {
        c.profile.plugins.iter().map(|e| e.slot.clone()).collect()
    };
    assert_eq!(slots(&max), slots(&coding), "same plugins as coding");
    // coding mounts the daemon-owned terminal tabs (terminal@1, ADR 0020).
    assert_eq!(
        coding.profile.entry("terminal").unwrap().native.as_deref(),
        Some("terminal")
    );
    let model = &max.profile.entry("model").unwrap();
    assert!(
        model
            .wasm
            .as_ref()
            .unwrap()
            .ends_with("plugins-dist/router")
    );
    assert_eq!(model.config["models"][0], "claude-plan/claude-sonnet-5-5");
    assert_eq!(
        model.config["agent"], "default",
        "the parent's config stays"
    );
    assert!(max.layers.iter().any(|l| l.source.ends_with("coding.toml")));

    // Codemax on coding: the plan model in plan mode, the implement model
    // otherwise; `codemaxing` is an alias for it.
    assert_eq!(
        pdh_daemon::profile::alias("codemaxing"),
        Some(("coding", true))
    );
    let mut on = coding.profile.clone();
    pdh_daemon::settings::codemax(&mut on, &Default::default(), Path::new("/h"));
    let routed = |mode: &str| {
        let mut p = on.clone();
        pdh_daemon::mode::apply(&mut p, mode).unwrap();
        p.entry("model").unwrap().config["models"].clone()
    };
    // The handback guard (ADR 0029), its tools allowed, its ledger in the
    // home, the mode passed on.
    let guard = on.entry("codemax_guard").unwrap();
    assert!(
        guard
            .wasm
            .as_ref()
            .unwrap()
            .ends_with("plugins-dist/codemax-guard")
    );
    assert_eq!(guard.config["plan"], "claude-plan/claude-opus-5-5");
    assert_eq!(guard.config["implement"], "claude-plan/claude-sonnet-5-5");
    assert_eq!(
        guard.data.as_deref(),
        Some(Path::new("/h/data/pdh.codemax-guard"))
    );
    assert_eq!(
        on.entry("sessions").unwrap().native.as_deref(),
        Some("sessions"),
        "reviews queue through sessions@1"
    );
    assert_eq!(
        on.entry("policy").unwrap().config["rules"][0],
        json!({ "tool": "codemax.*", "action": "allow" })
    );
    let mut auto = on.clone();
    pdh_daemon::mode::apply(&mut auto, "auto").unwrap();
    assert_eq!(auto.entry("codemax_guard").unwrap().config["mode"], "auto");
    assert_eq!(routed("plan")[0], "claude-plan/claude-opus-5-5");
    assert_eq!(routed("ask")[0], "claude-plan/claude-sonnet-5-5");
    assert_eq!(routed("auto")[0], "claude-plan/claude-sonnet-5-5");
    assert!(
        routed("ask")
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "commandcode/deepseek/deepseek-v4-flash"),
        "coding's models stay as fallbacks"
    );

    // Cycles and missing parents name the file.
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.toml"), "extends = \"b\"\n").unwrap();
    std::fs::write(dir.path().join("b.toml"), "extends = \"a\"\n").unwrap();
    std::fs::write(dir.path().join("c.toml"), "extends = \"nope\"\n").unwrap();
    std::fs::write(dir.path().join("d.toml"), "default_mode = \"yolo\"\n").unwrap();
    for (file, says) in [("a", "cycle"), ("c", "nope"), ("d", "default_mode")] {
        let err = compose(&dir.path().join(format!("{file}.toml")), home.path(), &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains(says), "{file}: {err}");
    }
}

/// The web patch (ADR 0028) is the documented, standalone form of the web
/// entries `coding` carries (a profile cannot include a patch): same slots,
/// plugins, env grants and config, so the two cannot drift. `web-fetch` holds
/// no key anywhere.
#[test]
fn the_web_patch_matches_the_web_entries_of_coding() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let home = TempDir::new().unwrap();
    let patch = root.join("profiles/patches/web.toml");
    let coding = compose(&root.join("profiles/coding.toml"), home.path(), &[]).unwrap();
    let minimal = compose(
        &root.join("profiles/minimal.toml"),
        home.path(),
        std::slice::from_ref(&patch),
    )
    .unwrap();
    let slots = [
        "web-search",
        "web-search-tavily",
        "web-search-exa",
        "web-search-firecrawl",
        "web-fetch",
        "web-fetch-jina",
        "web-fetch-firecrawl",
    ];
    for slot in slots {
        let (a, b) = (
            coding.profile.entry(slot).unwrap(),
            minimal.profile.entry(slot).unwrap(),
        );
        assert_eq!(
            (&a.config, &a.env, &a.provide_as, a.private_net),
            (&b.config, &b.env, &b.provide_as, b.private_net),
            "{slot}"
        );
        assert_eq!(
            a.wasm.as_ref().and_then(|p| p.file_name()),
            b.wasm.as_ref().and_then(|p| p.file_name()),
            "{slot}"
        );
    }
    for fetcher in ["web-fetch-jina", "web-fetch-firecrawl"] {
        assert_eq!(
            coding.profile.entry(fetcher).unwrap().provide_as.as_deref(),
            Some("web-fetcher@1")
        );
    }
    assert!(coding.profile.entry("web-fetch").unwrap().env.is_empty());
    // And the plugin's manifest has no env ceiling at all.
    let manifest = std::fs::read_to_string(root.join("plugins/web-fetch/pdh-plugin.toml")).unwrap();
    assert!(
        !manifest.lines().any(|l| l.trim_start().starts_with("env")),
        "web-fetch must hold no key"
    );
}
