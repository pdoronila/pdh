//! Plugin templates for every `pdh:core` world, and the WIT they build
//! against. `cargo pdh new-plugin`, Creator's `plugin_scaffold` and the
//! generated `pdh-plugin-authoring` skill all use these, so they can't
//! drift apart (CI builds every template).
//!
//! Placeholders: `{{name}}` (kebab-case), `{{snake}}`, `{{wit}}` (path from
//! the plugin directory to the WIT directory).

/// The `pdh:core` WIT package (`core.wit`).
pub const WIT: &str = include_str!("../../pdh-wit/wit/core.wit");

/// Every world, in the order the docs list them.
pub const WORLDS: &[&str] = &[
    "tool-plugin",
    "model-plugin",
    "policy-plugin",
    "loop-plugin",
    "ui-plugin",
    "prompt-plugin",
    "command-plugin",
    "service-plugin",
];

/// A template's files: (path inside the plugin directory, contents).
pub type Files = &'static [(&'static str, &'static str)];

const TOOL_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/tool-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/tool-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/tool-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/tool-plugin/src/lib.rs"),
    ),
];

const MODEL_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/model-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/model-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/model-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/model-plugin/src/lib.rs"),
    ),
];

const POLICY_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/policy-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/policy-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/policy-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/policy-plugin/src/lib.rs"),
    ),
];

const LOOP_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/loop-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/loop-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/loop-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/loop-plugin/src/lib.rs"),
    ),
];

const UI_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/ui-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/ui-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/ui-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/ui-plugin/src/lib.rs"),
    ),
];

const PROMPT_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/prompt-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/prompt-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/prompt-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/prompt-plugin/src/lib.rs"),
    ),
];

const COMMAND_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/command-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/command-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/command-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/command-plugin/src/lib.rs"),
    ),
];

const SERVICE_PLUGIN: Files = &[
    (
        "Cargo.toml",
        include_str!("../templates/service-plugin/Cargo.toml"),
    ),
    (
        "pdh-plugin.toml",
        include_str!("../templates/service-plugin/pdh-plugin.toml"),
    ),
    (
        "config.schema.json",
        include_str!("../templates/service-plugin/config.schema.json"),
    ),
    (
        "src/lib.rs",
        include_str!("../templates/service-plugin/src/lib.rs"),
    ),
];

/// The template for `world`, if there is one.
pub fn template(world: &str) -> Option<Files> {
    Some(match world {
        "tool-plugin" => TOOL_PLUGIN,
        "model-plugin" => MODEL_PLUGIN,
        "policy-plugin" => POLICY_PLUGIN,
        "loop-plugin" => LOOP_PLUGIN,
        "ui-plugin" => UI_PLUGIN,
        "prompt-plugin" => PROMPT_PLUGIN,
        "command-plugin" => COMMAND_PLUGIN,
        "service-plugin" => SERVICE_PLUGIN,
        _ => return None,
    })
}

/// Is `name` a valid plugin name (`[a-z][a-z0-9-]*`)?
pub fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The files of `world`'s template with placeholders filled in.
pub fn render(world: &str, name: &str, wit: &str) -> Option<Vec<(&'static str, String)>> {
    let snake = name.replace('-', "_");
    Some(
        template(world)?
            .iter()
            .map(|(path, text)| {
                (
                    *path,
                    text.replace("{{name}}", name)
                        .replace("{{snake}}", &snake)
                        .replace("{{wit}}", wit),
                )
            })
            .collect(),
    )
}

/// The WIT text of `interface <name> { ... }` or `world <name> ...`, for docs.
pub fn wit_item(kind: &str, name: &str) -> Option<String> {
    let start_pat = format!("{kind} {name} ");
    let lines: Vec<&str> = WIT.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim_start().starts_with(&start_pat))?;
    // Include the doc comment block just above.
    let mut first = start;
    while first > 0 && lines[first - 1].trim_start().starts_with("///") {
        first -= 1;
    }
    if lines[start].trim_end().ends_with('}') {
        return Some(lines[first..=start].join("\n"));
    }
    let mut depth = 0i32;
    for (i, l) in lines.iter().enumerate().skip(start) {
        depth += l.matches('{').count() as i32 - l.matches('}').count() as i32;
        if depth == 0 {
            return Some(lines[first..=i].join("\n"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_world_has_a_rendered_template() {
        for world in WORLDS {
            let files = render(world, "demo-thing", "../../wit").unwrap();
            assert_eq!(files.len(), 4, "{world}");
            for (path, text) in &files {
                assert!(
                    !text.contains("{{"),
                    "{world}/{path} has an unfilled placeholder"
                );
            }
            let manifest = &files
                .iter()
                .find(|(p, _)| *p == "pdh-plugin.toml")
                .unwrap()
                .1;
            assert!(
                manifest.contains(&format!("world = \"{world}\"")),
                "{world}"
            );
            assert!(manifest.contains("artifact = \"demo_thing.wasm\""));
            assert!(
                WIT.contains(&format!("world {world} ")),
                "{world} is in the WIT"
            );
        }
        assert!(template("nope").is_none());
    }

    #[test]
    fn wit_items_come_out_whole() {
        let tool = wit_item("interface", "tool").unwrap();
        assert!(tool.starts_with("interface tool {"));
        assert!(tool.trim_end().ends_with('}'));
        assert!(tool.contains("invoke:"));
        let prompt = wit_item("interface", "prompt-section").unwrap();
        assert!(prompt.starts_with("///"), "doc comment included");
        assert_eq!(
            wit_item("world", "ui-plugin").unwrap(),
            "world ui-plugin { import host; export ui-contribution; }"
        );
    }
}
