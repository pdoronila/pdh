//! Rex (ADR 0044, phase C): finding the `rex` CLI, the default layout as a
//! Rex layout tree, and the few calls the panes make (split, focus, open).
//! PDH drives Rex through its CLI with JSON, the surface Rex documents for
//! scripts, never its socket protocol.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// Where Rex.app keeps the CLI when it isn't on `PATH`.
const BUNDLED: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

/// The server methods the launcher and the panes use.
pub const METHODS: [&str; 4] = [
    "session.create",
    "session.new_window",
    "session.new_split",
    "session.focus_block",
];

const SHELL: &str = "com.superlogical.terminal.shell";

/// The `rex` CLI: `$PDH_REX`, then the one beside the Rex server that runs
/// this terminal (`$REX_BIN_DIR`), then `rex` on `PATH`, then Rex.app's.
pub fn find() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PDH_REX").map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    if let Some(dir) = std::env::var_os("REX_BIN_DIR").map(PathBuf::from) {
        let p = dir.join("rex");
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let p = dir.join("rex");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let bundled = PathBuf::from(BUNDLED);
    bundled.is_file().then_some(bundled)
}

/// This process runs in a Rex terminal.
pub fn inside() -> bool {
    std::env::var_os("REX_BLOCK").is_some_and(|b| !b.is_empty())
}

/// The block this process runs in.
pub fn own_block() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|b| !b.is_empty())
}

#[derive(Debug, Clone)]
pub struct Rex {
    pub bin: PathBuf,
}

impl Rex {
    pub fn locate() -> Result<Self, String> {
        find().map(|bin| Self { bin }).ok_or_else(|| {
            format!("no `rex` CLI: not on PATH, not at {BUNDLED}; set PDH_REX to it")
        })
    }

    /// Runs `rex args…` and parses its output as JSON (null when empty).
    pub fn run(&self, args: &[&str]) -> Result<Value, String> {
        let out = Command::new(&self.bin)
            .args(args)
            .output()
            .map_err(|e| format!("running {}: {e}", self.bin.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("rex {}: {}", args.join(" "), err.trim()));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| format!("rex {}: {e}", args.join(" ")))
    }

    /// `rex api call [-s session] method params`.
    pub fn call(
        &self,
        method: &str,
        session: Option<&str>,
        params: &Value,
    ) -> Result<Value, String> {
        let params = params.to_string();
        let mut args = vec!["api", "call"];
        if let Some(s) = session {
            args.extend(["-s", s]);
        }
        args.extend([method, params.as_str()]);
        self.run(&args)
    }

    /// Who the CLI is talking to, and where this process is (`session_id`
    /// when it runs in a Rex terminal).
    pub fn whoami(&self) -> Result<Value, String> {
        self.run(&["whoami", "--json"])
    }

    /// The Rex session this process's block is in.
    pub fn own_session(&self) -> Result<String, String> {
        let me = self.whoami()?;
        me["session_id"]
            .as_str()
            .or_else(|| me["location"]["session_id"].as_str())
            .map(str::to_owned)
            .ok_or_else(|| "this terminal isn't in a Rex session".into())
    }

    /// [`Rex::own_session`], asked again for up to `wait`: a pane that
    /// `session.create` starts runs before its session is listed.
    pub fn own_session_within(&self, wait: std::time::Duration) -> Result<String, String> {
        let until = std::time::Instant::now() + wait;
        loop {
            match self.own_session() {
                Ok(id) => return Ok(id),
                Err(e) if std::time::Instant::now() >= until => return Err(e),
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
            }
        }
    }

    /// Which of `METHODS` the server lacks (an older Rex).
    pub fn missing_methods(&self) -> Result<Vec<&'static str>, String> {
        let out = Command::new(&self.bin)
            .args(["api", "list", "-q"])
            .output()
            .map_err(|e| format!("running {}: {e}", self.bin.display()))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
        }
        let have = String::from_utf8_lossy(&out.stdout);
        let have: Vec<&str> = have.lines().map(str::trim).collect();
        Ok(METHODS.into_iter().filter(|m| !have.contains(m)).collect())
    }

    /// `leaf` (a [`block`] or [`shell_block`]) in a new split beside
    /// `anchor` (`side`: `before` left/above, `after` right/below),
    /// focused. Returns the new block's id.
    pub fn split(
        &self,
        anchor: &str,
        direction: &str,
        side: &str,
        leaf: Value,
    ) -> Result<String, String> {
        let params = json!({
            "anchor_id": anchor,
            "direction": direction,
            "side": side,
            "focus": true,
            "layout": leaf,
        });
        let out = self.call("session.new_split", Some(anchor), &params)?;
        out["block_ids"][0]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| "rex made no block".into())
    }

    /// The block labelled `label` in the session that holds `anchor`.
    pub fn find_block(&self, anchor: &str, label: &str) -> Option<String> {
        let blocks = self
            .call("session.list_blocks", Some(anchor), &json!({}))
            .ok()?;
        blocks_with_label(&blocks, label)
    }

    pub fn focus(&self, block: &str) -> Result<(), String> {
        self.call(
            "session.focus_block",
            Some(block),
            &json!({"block_id": block}),
        )
        .map(|_| ())
    }

    /// `rex open` on the computer running the Rex app.
    pub fn open(&self, target: &str) -> Result<(), String> {
        self.run(&["open", target]).map(|_| ())
    }
}

/// A pane `/pane` and PDH: Open Pane… bring back (ADR 0044).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneSpec {
    Sidebar,
    Chat,
    Log,
    Shell,
    /// The daemon's health and details (the GUI's connection light).
    Daemon,
    /// The Settings page.
    Settings,
    View {
        id: String,
        global: bool,
    },
}

/// Short names for the global host's views (ADR 0038): `/pane tasks`.
pub const GLOBAL_VIEWS: &[(&str, &str)] = &[
    ("tasks", "pdh.tasks"),
    ("spend", "pdh.spend"),
    ("automations", "pdh.automations"),
];

/// The global view a short name stands for.
pub fn global_view(name: &str) -> Option<&'static str> {
    GLOBAL_VIEWS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, id)| *id)
}

impl PaneSpec {
    /// `sidebar`, `chat`, `log`, `shell`, or a view id (`pdh views`),
    /// optionally followed by `--global` or `global`.
    pub fn parse(arg: &str) -> Result<Self, String> {
        let words: Vec<&str> = arg.split_whitespace().collect();
        match words.as_slice() {
            ["sidebar"] | ["sessions"] => Ok(Self::Sidebar),
            ["chat"] => Ok(Self::Chat),
            ["log"] => Ok(Self::Log),
            ["shell"] => Ok(Self::Shell),
            ["daemon"] => Ok(Self::Daemon),
            ["settings"] => Ok(Self::Settings),
            [name] if global_view(name).is_some() => Ok(Self::View {
                id: global_view(name).unwrap_or(name).to_owned(),
                global: true,
            }),
            [id] => Ok(Self::View {
                id: (*id).to_owned(),
                global: false,
            }),
            [id, "--global" | "global"] => Ok(Self::View {
                id: (*id).to_owned(),
                global: true,
            }),
            _ => Err(
                "/pane sidebar | chat | log | shell | daemon | settings | tasks | spend | automations | todos | context | cost | <view id> [global] (`pdh views` lists ids)"
                    .into(),
            ),
        }
    }

    /// The block label the layout gives it.
    pub fn label(&self) -> String {
        match self {
            Self::Sidebar => "pdh:sidebar".into(),
            Self::Chat => "pdh:chat".into(),
            Self::Log => "pdh:log".into(),
            Self::Shell => "shell".into(),
            Self::Daemon => "pdh:daemon".into(),
            Self::Settings => "pdh:settings".into(),
            Self::View { id, .. } => view_label(id),
        }
    }

    /// Where it goes beside the focused pane: (direction, side). The
    /// sidebar to the left, the chat to the right, the rest below.
    pub fn placement(&self) -> (&'static str, &'static str) {
        match self {
            Self::Sidebar => ("horizontal", "before"),
            Self::Chat => ("horizontal", "after"),
            Self::Log | Self::Shell | Self::Daemon | Self::Settings | Self::View { .. } => {
                ("vertical", "after")
            }
        }
    }

    /// Its layout leaf: `pdh-tui` in the group (`--group rex`), or a shell
    /// in `cwd`.
    pub fn leaf(&self, tui: &Path, home: Option<&Path>, cwd: Option<&str>) -> Value {
        let label = self.label();
        let args: Vec<&str> = match self {
            Self::Shell => return block(Vec::new(), cwd, &label),
            Self::Sidebar => vec!["--pane", "sidebar"],
            Self::Chat => vec!["--pane", "chat"],
            Self::Log => vec!["--pane", "log"],
            Self::Daemon => vec!["--pane", "daemon"],
            Self::Settings => vec!["--pane", "settings"],
            Self::View { id, global } => {
                let mut a = vec!["--pane", "view", id.as_str()];
                if *global {
                    a.push("--global");
                }
                a
            }
        };
        block(pane_command(tui, &args, home), cwd, &label)
    }
}

impl Rex {
    /// Focuses the pane `spec` names in `anchor`'s session, or opens it
    /// beside `anchor`. Returns what happened, for the status line.
    pub fn open_pane(
        &self,
        anchor: &str,
        spec: &PaneSpec,
        tui: &Path,
        home: Option<&Path>,
        cwd: Option<&str>,
    ) -> Result<String, String> {
        let label = spec.label();
        if let Some(block) = self.find_block(anchor, &label) {
            self.focus(&block)?;
            return Ok(format!("{label} is open"));
        }
        let (direction, side) = spec.placement();
        self.split(anchor, direction, side, spec.leaf(tui, home, cwd))?;
        Ok(format!("opened {label}"))
    }
}

/// A block id with `label` in a `session.list_blocks` answer.
pub fn blocks_with_label(answer: &Value, label: &str) -> Option<String> {
    let list = answer["blocks"].as_array().or_else(|| answer.as_array())?;
    list.iter()
        .find(|b| b["label"].as_str() == Some(label))
        .and_then(|b| b["block_id"].as_str().or_else(|| b["id"].as_str()))
        .map(str::to_owned)
}

/// A layout leaf: a terminal running `command` (a shell when empty) in
/// `cwd`, labelled.
pub fn block(command: Vec<String>, cwd: Option<&str>, label: &str) -> Value {
    let mut options = serde_json::Map::new();
    if !command.is_empty() {
        options.insert("command".into(), json!(command));
        // No shell and no `login` around it (both default on): the pane is
        // the terminal's own program, which Rex's resume check needs (a
        // program under another isn't trusted), and the path is absolute.
        options.insert("shell".into(), json!("none"));
        options.insert("login".into(), json!(false));
    }
    if let Some(cwd) = cwd {
        options.insert("cwd".into(), json!(cwd));
    }
    json!({"block": {"flavor": SHELL, "options": options, "label": label}})
}

/// A layout leaf running `command` through the user's shell (its PATH and
/// startup files), e.g. `$EDITOR`.
pub fn shell_block(command: Vec<String>, cwd: Option<&str>, label: &str) -> Value {
    let mut leaf = block(command, cwd, label);
    if let Some(options) = leaf["block"]["options"].as_object_mut() {
        options.remove("shell");
        options.remove("login");
    }
    leaf
}

/// The `rex` CLI found once, for the panes' calls.
pub fn cli() -> Option<&'static Rex> {
    static CLI: std::sync::OnceLock<Option<Rex>> = std::sync::OnceLock::new();
    CLI.get_or_init(|| Rex::locate().ok()).as_ref()
}

/// `--home` as the panes pass it on (set once at start).
pub static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// A layout split: `before` left (horizontal) or above (vertical),
/// taking `ratio` of the space.
pub fn split(direction: &str, ratio: f64, before: Value, after: Value) -> Value {
    json!({"split": {"direction": direction, "ratio": ratio, "before": before, "after": after}})
}

/// The `pdh-tui` command for a pane: its arguments, the group, `--home`.
pub fn pane_command(tui: &Path, pane: &[&str], home: Option<&Path>) -> Vec<String> {
    let mut cmd = vec![tui.display().to_string()];
    cmd.extend(pane.iter().map(|s| (*s).to_owned()));
    cmd.extend(["--group".to_owned(), "rex".to_owned()]);
    if let Some(home) = home {
        cmd.extend(["--home".to_owned(), home.display().to_string()]);
    }
    cmd
}

/// The default layout (ADR 0044, decision 4):
///
/// ```text
/// sidebar | chat | trajectory
///         |      | pipelines (global)
/// ------------------------------
/// shell (the workspace)
/// ```
pub fn default_layout(tui: &Path, home: Option<&Path>, workspace: &Path) -> Value {
    let cwd = workspace.display().to_string();
    let pane = |args: &[&str], label: &str| block(pane_command(tui, args, home), Some(&cwd), label);
    let right = split(
        "vertical",
        0.6,
        pane(&["--pane", "view", "trajectory"], "pdh:view:trajectory"),
        pane(
            &["--pane", "view", "pdh.pipeline", "--global"],
            "pdh:view:pdh.pipeline",
        ),
    );
    let middle = split(
        "horizontal",
        0.68,
        pane(&["--pane", "chat"], "pdh:chat"),
        right,
    );
    let top = split(
        "horizontal",
        0.18,
        pane(&["--pane", "sidebar"], "pdh:sidebar"),
        middle,
    );
    split(
        "vertical",
        0.75,
        top,
        block(Vec::new(), Some(&cwd), "shell"),
    )
}

/// A label for a view pane.
pub fn view_label(id: &str) -> String {
    format!("pdh:view:{id}")
}

/// `pdh.lua` (ADR 0044, decision 8) as shipped, before its paths are in.
const PDH_LUA: &str = include_str!("../rex/pdh.lua");

/// A Lua string literal for `s`.
fn lua_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c if c.is_control() => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `pdh.lua` with this machine's `pdh`, `pdh-tui` and `PDH_HOME` in it.
pub fn pdh_lua(pdh: &Path, tui: &Path, home: Option<&Path>) -> String {
    PDH_LUA
        .replace("\"@PDH@\"", &lua_string(&pdh.display().to_string()))
        .replace("\"@PDH_TUI@\"", &lua_string(&tui.display().to_string()))
        .replace(
            "@PDH_HOME@",
            &home.map_or("nil".into(), |h| lua_string(&h.display().to_string())),
        )
}

/// Where Rex reads `init.lua` (and so `require` finds `pdh.lua`): beside
/// `$REX_CONFIG`, else `$XDG_CONFIG_HOME/rex`, else `~/.config/rex`. Only
/// right when this runs as the user the Rex server runs as, on its machine.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(file) = std::env::var_os("REX_CONFIG").map(PathBuf::from) {
        return file.parent().map(Path::to_path_buf);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        return Some(PathBuf::from(xdg).join("rex"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("rex"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn the_default_layout_has_the_four_panes_and_a_shell() {
        let tree = default_layout(
            Path::new("/b/pdh-tui"),
            Some(Path::new("/h")),
            Path::new("/w"),
        );
        let text = tree.to_string();
        for label in [
            "pdh:sidebar",
            "pdh:chat",
            "pdh:view:trajectory",
            "pdh:view:pdh.pipeline",
            "shell",
        ] {
            assert!(
                text.contains(&format!("\"label\":\"{label}\"")),
                "{label}: {text}"
            );
        }
        // Sidebar first, the shell below everything.
        assert_eq!(tree["split"]["direction"], "vertical");
        assert_eq!(tree["split"]["after"]["block"]["label"], "shell");
        assert_eq!(tree["split"]["after"]["block"]["options"]["cwd"], "/w");
        assert!(tree["split"]["after"]["block"]["options"]["command"].is_null());
        let sidebar = &tree["split"]["before"]["split"]["before"]["block"];
        assert_eq!(
            sidebar["options"]["command"],
            json!([
                "/b/pdh-tui",
                "--pane",
                "sidebar",
                "--group",
                "rex",
                "--home",
                "/h"
            ])
        );
        assert_eq!(sidebar["options"]["shell"], "none");
        assert_eq!(sidebar["options"]["login"], false);
    }

    #[test]
    fn pdh_lua_gets_the_paths_and_no_placeholder_is_left() {
        let lua = pdh_lua(
            Path::new("/b/pdh"),
            Path::new("/b/pdh-tui"),
            Some(Path::new("/h/with \"quote\"")),
        );
        assert!(lua.contains("local PDH = \"/b/pdh\""), "{lua}");
        assert!(lua.contains("local PDH_TUI = \"/b/pdh-tui\""), "{lua}");
        assert!(
            lua.contains(r#"local PDH_HOME = "/h/with \"quote\"""#),
            "{lua}"
        );
        assert!(!lua.contains('@'), "a placeholder is left");
        let lua = pdh_lua(Path::new("/b/pdh"), Path::new("/b/pdh-tui"), None);
        assert!(lua.contains("local PDH_HOME = nil"), "{lua}");
        assert!(lua.contains("rex.set(\"resume.trust.pdh\""));
        assert!(
            lua.contains("command = { PDH_TUI }"),
            "the rule names the path"
        );
        assert_eq!(lua_string("a\\b"), r#""a\\b""#);
    }

    #[test]
    fn pane_specs_parse_and_place() {
        assert_eq!(PaneSpec::parse("sidebar"), Ok(PaneSpec::Sidebar));
        assert_eq!(PaneSpec::parse(" chat "), Ok(PaneSpec::Chat));
        assert_eq!(
            PaneSpec::parse("pdh.tasks global"),
            Ok(PaneSpec::View {
                id: "pdh.tasks".into(),
                global: true
            })
        );
        assert!(PaneSpec::parse("").is_err());
        assert!(PaneSpec::parse("a b c").is_err());
        // The GUI's own panels: native panes, and short names for the
        // global host's views.
        assert_eq!(PaneSpec::parse("daemon"), Ok(PaneSpec::Daemon));
        assert_eq!(PaneSpec::parse("settings"), Ok(PaneSpec::Settings));
        for (name, id) in GLOBAL_VIEWS {
            assert_eq!(
                PaneSpec::parse(name),
                Ok(PaneSpec::View {
                    id: (*id).into(),
                    global: true
                })
            );
        }
        assert_eq!(
            PaneSpec::parse("todos"),
            Ok(PaneSpec::View {
                id: "todos".into(),
                global: false
            })
        );
        assert_eq!(PaneSpec::Settings.label(), "pdh:settings");
        let daemon = PaneSpec::Daemon.leaf(Path::new("/b/pdh-tui"), None, None);
        assert_eq!(
            daemon["block"]["options"]["command"],
            json!(["/b/pdh-tui", "--pane", "daemon", "--group", "rex"])
        );
        assert_eq!(PaneSpec::Sidebar.placement(), ("horizontal", "before"));
        assert_eq!(PaneSpec::Log.label(), "pdh:log");
        let leaf = PaneSpec::View {
            id: "trajectory".into(),
            global: false,
        }
        .leaf(Path::new("/b/pdh-tui"), None, Some("/w"));
        assert_eq!(leaf["block"]["label"], "pdh:view:trajectory");
        assert_eq!(
            leaf["block"]["options"]["command"],
            json!([
                "/b/pdh-tui",
                "--pane",
                "view",
                "trajectory",
                "--group",
                "rex"
            ])
        );
        let shell = PaneSpec::Shell.leaf(Path::new("/b/pdh-tui"), None, Some("/w"));
        assert!(shell["block"]["options"]["command"].is_null());
        assert_eq!(shell["block"]["options"]["cwd"], "/w");
    }

    #[test]
    fn blocks_are_found_by_label() {
        let answer = json!({"blocks": [
            {"block_id": "block:1", "label": "pdh:chat"},
            {"block_id": "block:2", "label": "pdh:view:trajectory"}
        ]});
        assert_eq!(
            blocks_with_label(&answer, "pdh:view:trajectory").as_deref(),
            Some("block:2")
        );
        assert_eq!(blocks_with_label(&answer, "nope"), None);
    }
}
