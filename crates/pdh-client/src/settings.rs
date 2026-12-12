//! The Settings page both clients draw (ADR 0045 phase 4): the global
//! host's `settings`-region views, and between them the sections that stay
//! native. Each client draws the list and the chosen section.

use crate::transcript::{Region, Transcript};

/// The daemon's plugin with the Settings sections, and the command a client
/// sends it when Settings opens (what only then is worth reading).
pub const PLUGIN: &str = "pdh.settings";
pub const REFRESH: &str = "refresh";

/// What still changes settings when these pages don't work.
pub const WAY_BACK: &str = "Settings are in settings.toml in PDH's home folder, and you can edit it by hand. \
     `pdh auth` sets and removes keys, and `pdh --safe <command>` runs without your settings \
     and plugins.";

/// The sign-in of each agent CLI, run in a terminal. A view names the CLI,
/// never the command.
const LOGINS: [(&str, &str); 3] = [
    ("claude", "claude auth login"),
    ("codex", "codex login"),
    ("devin", "devin"),
];

pub fn login_command(cli: &str) -> Option<&'static str> {
    LOGINS.iter().find(|(c, _)| *c == cli).map(|(_, cmd)| *cmd)
}

/// One section of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    View {
        plugin: String,
        view: String,
        title: String,
    },
    /// Providers & keys: native, so a key goes straight to the keychain.
    Keys,
}

impl Section {
    /// What a client remembers as the chosen one.
    pub fn id(&self) -> String {
        match self {
            Section::View { plugin, view, .. } => format!("{plugin}/{view}"),
            Section::Keys => "keys".into(),
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Section::View { title, .. } => title,
            Section::Keys => "Providers & keys",
        }
    }
}

/// The order of the sections PDH ships; others follow by name.
const ORDER: [&str; 9] = [
    "pdh.settings/general",
    "pdh.settings/clis",
    "keys",
    "pdh.settings/models",
    "pdh.settings/codemax",
    "pdh.settings/plugins",
    "pdh.settings/budgets",
    "pdh.settings.skills/skills",
    "pdh.spend/spend",
];

/// The sections `global` (the global host's transcript) shows.
pub fn sections(global: Option<&Transcript>) -> Vec<Section> {
    let mut out = vec![Section::Keys];
    if let Some(t) = global {
        out.extend(t.views.keys().filter_map(|key| {
            let meta = t.view_meta.get(key)?;
            (meta.region == Region::Settings).then(|| Section::View {
                plugin: key.0.clone(),
                view: key.1.clone(),
                title: meta.title.clone(),
            })
        }));
    }
    out.sort_by_key(|s| {
        let id = s.id();
        (
            ORDER.iter().position(|o| *o == id).unwrap_or(ORDER.len()),
            s.title().to_owned(),
        )
    });
    out
}

/// The section to draw: the chosen one, else the first.
pub fn chosen(sections: &[Section], id: Option<&str>) -> usize {
    id.and_then(|id| sections.iter().position(|s| s.id() == id))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_keep_their_order_and_the_chosen_one() {
        let mut t = Transcript::default();
        for (plugin, view, title) in [
            ("a.plugin", "mine", "Mine"),
            ("pdh.settings", "budgets", "Budgets"),
            ("pdh.settings", "general", "General"),
            ("pdh.settings.skills", "skills", "Skills"),
        ] {
            let key = (plugin.to_owned(), view.to_owned());
            t.views.insert(key.clone(), Default::default());
            t.view_meta.insert(
                key,
                crate::transcript::ViewMeta {
                    region: Region::Settings,
                    title: title.into(),
                },
            );
        }
        t.views
            .insert(("pdh.tasks".into(), "tasks".into()), Default::default());
        let s = sections(Some(&t));
        let titles: Vec<&str> = s.iter().map(Section::title).collect();
        assert_eq!(
            titles,
            ["General", "Providers & keys", "Budgets", "Skills", "Mine"]
        );
        assert_eq!(chosen(&s, Some("pdh.settings/budgets")), 2);
        assert_eq!(chosen(&s, Some("gone/view")), 0);
        assert_eq!(sections(None), [Section::Keys]);
    }
}
