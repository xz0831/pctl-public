//! Shortcuts. Defaults use a prefix (`ctrl+b`, then a key). Override them in
//! `$XDG_CONFIG_HOME/pctl/config.toml` or `~/.config/pctl/config.toml`:
//!
//! ```toml
//! [keys]
//! prefix = "ctrl+b"
//! next_tab = "prefix+n"    # after the prefix
//! prev_tab = "alt+left"    # or a direct key, no prefix
//! image_paste = ""         # an empty value turns a shortcut off
//! ```
//!
//! shortcut: only `[keys]` with `name = "key"` lines is read (no full TOML parser); a real
//! parser when the config grows.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    DockPane,
    DockTab,
    WebQr,
    OpenDocumentBrowser,
    NewTab,
    NewShell,
    NewProject,
    NextTab,
    PrevTab,
    StopAgent,
    RestartAgent,
    AgentMenu,
    ToggleSidebar,
    FocusSidebar,
    Theme,
    Help,
    Detach,
    ImagePaste,
    SplitRight,
    SplitDown,
    CloseCell,
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    ResizeLeft,
    ResizeRight,
    ResizeUp,
    ResizeDown,
    SwapPrev,
    SwapNext,
    Zoom,
    RenameTab,
    MoveTabLeft,
    MoveTabRight,
}

/// Name in the config file, default key, and what the help screen says.
pub const ACTIONS: [(&str, &str, Action, &str); 35] = [
    (
        "dock_pane",
        "prefix+d",
        Action::DockPane,
        "Dock this pane (keys below)",
    ),
    (
        "dock_tab",
        "prefix+shift+d",
        Action::DockTab,
        "Dock whole tab (keys below)",
    ),
    (
        "web_qr",
        "prefix+shift+q",
        Action::WebQr,
        "Phone login QR (60 seconds)",
    ),
    (
        "document_browser",
        "prefix+o",
        Action::OpenDocumentBrowser,
        "Open this document in the browser",
    ),
    (
        "new_tab",
        "prefix+c",
        Action::NewTab,
        "New tab with a shell in this project",
    ),
    (
        "new_shell",
        "prefix+a",
        Action::NewShell,
        "New shell in this project's folder; start any agent in it",
    ),
    (
        "new_project",
        "prefix+shift+c",
        Action::NewProject,
        "New project",
    ),
    ("next_tab", "prefix+n", Action::NextTab, "Next tab"),
    (
        "rename_tab",
        "prefix+,",
        Action::RenameTab,
        "Rename this tab",
    ),
    (
        "move_tab_left",
        "prefix+<",
        Action::MoveTabLeft,
        "Move this tab left in the bar",
    ),
    (
        "move_tab_right",
        "prefix+>",
        Action::MoveTabRight,
        "Move this tab right in the bar",
    ),
    ("prev_tab", "prefix+p", Action::PrevTab, "Previous tab"),
    (
        "stop_agent",
        "prefix+x",
        Action::StopAgent,
        "Stop this agent (asks first)",
    ),
    (
        "restart_agent",
        "prefix+r",
        Action::RestartAgent,
        "Restart this agent, same conversation",
    ),
    (
        "agent_menu",
        "prefix+m",
        Action::AgentMenu,
        "This agent's menu: restart, stop, start, remove",
    ),
    (
        "toggle_sidebar",
        "prefix+b",
        Action::ToggleSidebar,
        "Show or hide the sidebar",
    ),
    (
        "focus_sidebar",
        "prefix+w",
        Action::FocusSidebar,
        "Move between projects and agents with the keyboard",
    ),
    ("theme", "prefix+t", Action::Theme, "Pick a colour theme"),
    ("help", "prefix+?", Action::Help, "Show shortcuts"),
    (
        "detach",
        "prefix+q",
        Action::Detach,
        "Leave; agents keep running",
    ),
    (
        "image_paste",
        "ctrl+v",
        Action::ImagePaste,
        "Paste an image copied here into an agent on another computer",
    ),
    (
        "split_right",
        "prefix+%",
        Action::SplitRight,
        "Split the cell: a new one on the right",
    ),
    (
        "split_down",
        "prefix+\"",
        Action::SplitDown,
        "Split the cell: a new one below",
    ),
    (
        "close_cell",
        "prefix+&",
        Action::CloseCell,
        "Close this cell (the agent keeps running)",
    ),
    (
        "focus_left",
        "prefix+left",
        Action::FocusLeft,
        "Focus the cell on the left",
    ),
    (
        "focus_right",
        "prefix+right",
        Action::FocusRight,
        "Focus the cell on the right",
    ),
    (
        "focus_up",
        "prefix+up",
        Action::FocusUp,
        "Focus the cell above",
    ),
    (
        "focus_down",
        "prefix+down",
        Action::FocusDown,
        "Focus the cell below",
    ),
    (
        "resize_left",
        "prefix+alt+left",
        Action::ResizeLeft,
        "Move the divider left by 5%",
    ),
    (
        "resize_right",
        "prefix+alt+right",
        Action::ResizeRight,
        "Move the divider right by 5%",
    ),
    (
        "resize_up",
        "prefix+alt+up",
        Action::ResizeUp,
        "Move the divider up by 5%",
    ),
    (
        "resize_down",
        "prefix+alt+down",
        Action::ResizeDown,
        "Move the divider down by 5%",
    ),
    (
        "swap_prev",
        "prefix+{",
        Action::SwapPrev,
        "Swap this cell with the previous one",
    ),
    (
        "swap_next",
        "prefix+}",
        Action::SwapNext,
        "Swap this cell with the next one",
    ),
    (
        "zoom",
        "prefix+z",
        Action::Zoom,
        "Show this cell full-size, and back",
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}
impl Key {
    /// Shift is part of the character ("shift+c" is stored as 'C'), so it only counts there.
    pub fn matches(&self, e: &KeyEvent) -> bool {
        match (self.code, e.code) {
            (KeyCode::Char(a), KeyCode::Char(b)) => {
                let b = if e.modifiers.contains(KeyModifiers::SHIFT) {
                    b.to_ascii_uppercase()
                } else {
                    b
                };
                a == b && self.mods - KeyModifiers::SHIFT == e.modifiers - KeyModifiers::SHIFT
            }
            (a, b) => a == b && self.mods == e.modifiers,
        }
    }
    /// The key as the web page matches it: `label`, with Shift kept on a named key. Shift is part of
    /// a character ("shift+c" is 'C'), but on a named key it is its own: `shift+left` is not `left`.
    pub fn web_label(&self) -> String {
        let label = self.label();
        if matches!(self.code, KeyCode::Char(_)) || !self.mods.contains(KeyModifiers::SHIFT) {
            return label;
        }
        match label.rsplit_once('+') {
            Some((mods, name)) => format!("{mods}+shift+{name}"),
            None => format!("shift+{label}"),
        }
    }
    pub fn label(&self) -> String {
        let mut s = String::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            s.push_str("ctrl+");
        }
        if self.mods.contains(KeyModifiers::ALT) {
            s.push_str("alt+");
        }
        s.push_str(&match self.code {
            KeyCode::Char(c) if c.is_ascii_uppercase() => {
                format!("shift+{}", c.to_ascii_lowercase())
            }
            KeyCode::Char(c) => c.to_string(),
            KeyCode::F(n) => format!("f{n}"),
            other => format!("{other:?}").to_lowercase(),
        });
        s
    }
}

/// A key read as a command: a Korean (2-set) letter is the US letter on the same key.
pub fn by_position(k: KeyEvent) -> KeyEvent {
    match k.code {
        KeyCode::Char(c) if !c.is_ascii() => KeyEvent {
            code: KeyCode::Char(mdv::reader::command_key(
                c,
                k.modifiers.contains(KeyModifiers::SHIFT),
            )),
            ..k
        },
        _ => k,
    }
}
/// Hangul as an input method commits it: a letter (jamo) or a syllable.
pub fn hangul(c: char) -> bool {
    matches!(c, '\u{3131}'..='\u{318E}' | '\u{AC00}'..='\u{D7A3}')
}

/// `"ctrl+b"`, `"alt+left"`, `"shift+c"`, `"f2"`, `"?"`, optionally after `"prefix+"`.
pub fn parse_key(text: &str) -> Option<(bool, Key)> {
    let t = text.trim().to_lowercase();
    let (prefix, rest) = match t.strip_prefix("prefix+") {
        Some(r) => (true, r.to_string()),
        None => (false, t),
    };
    let mut mods = KeyModifiers::NONE;
    let mut shift = false;
    let parts: Vec<&str> = rest.split('+').collect();
    let (last, heads) = if rest.ends_with("++") || rest == "+" {
        ("+", &parts[..parts.len().saturating_sub(2)])
    } else {
        (*parts.last()?, &parts[..parts.len() - 1])
    };
    for h in heads {
        match *h {
            "ctrl" | "control" => mods |= KeyModifiers::CONTROL,
            "alt" | "meta" | "option" => mods |= KeyModifiers::ALT,
            "shift" => shift = true,
            _ => return None,
        }
    }
    let code = match last {
        "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "esc" | "escape" => KeyCode::Esc,
        "space" => KeyCode::Char(' '),
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => {
            KeyCode::F(f[1..].parse().ok()?)
        }
        c if c.chars().count() == 1 => {
            let ch = c.chars().next()?;
            KeyCode::Char(if shift && ch.is_ascii_alphabetic() {
                ch.to_ascii_uppercase()
            } else {
                ch
            })
        }
        _ => return None,
    };
    if shift && !matches!(code, KeyCode::Char(_)) {
        mods |= KeyModifiers::SHIFT;
    }
    Some((prefix, Key { code, mods }))
}

#[derive(Clone, Debug)]
pub struct Keymap {
    pub prefix: Key,
    pub binds: Vec<(bool, Key, Action)>,
    pub source: String,
    /// `[ui] wit = false` turns the jokes into plain text.
    pub wit: bool,
}
impl Keymap {
    pub fn defaults() -> Self {
        Self::from_pairs(&[]).0
    }
    fn from_pairs(pairs: &[(String, String)]) -> (Self, Vec<String>) {
        // A config written before the rename keeps its key: `new_agent` is read as `new_shell`.
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| {
                let k = if k == "new_agent" { "new_shell" } else { k };
                (k.to_string(), v.clone())
            })
            .collect();
        let pairs = &pairs[..];
        let mut warn = Vec::new();
        let lookup = |name: &str| {
            pairs
                .iter()
                .rev()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        let prefix = match lookup("prefix").map(|v| (parse_key(&v), v)) {
            Some((Some((false, k)), _)) => k,
            Some((_, v)) => {
                warn.push(format!("prefix = {v:?} is not a key; using ctrl+b"));
                parse_key("ctrl+b").expect("valid default").1
            }
            None => parse_key("ctrl+b").expect("valid default").1,
        };
        for (k, _) in pairs {
            if k != "prefix" && !ACTIONS.iter().any(|(n, ..)| n == k) {
                warn.push(format!("unknown shortcut name {k:?}"));
            }
        }
        let binds = ACTIONS
            .iter()
            .filter(|(name, ..)| lookup(name).is_none_or(|v| !v.is_empty()))
            .map(|(name, default, action, _)| {
                let chosen = lookup(name).and_then(|v| match parse_key(&v) {
                    Some(k) => Some(k),
                    None => {
                        warn.push(format!("{name} = {v:?} is not a key; using {default}"));
                        None
                    }
                });
                let (p, k) = chosen.unwrap_or_else(|| parse_key(default).expect("valid default"));
                (p, k, *action)
            })
            .collect();
        (
            Self {
                prefix,
                binds,
                source: String::new(),
                wit: true,
            },
            warn,
        )
    }
    /// Read the config file if there is one. Problems become warnings, never a failed start.
    pub fn load() -> (Self, Vec<String>) {
        let Some(path) = config_path() else {
            return (Self::defaults(), vec![]);
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return (Self::defaults(), vec![]);
        };
        let (mut map, warn) = Self::from_pairs(&section(&text, "keys"));
        map.source = path.to_string_lossy().into();
        map.wit = !section(&text, "ui")
            .iter()
            .any(|(k, v)| k == "wit" && v == "false");
        let mut warn = warn;
        warn.extend(crate::theme::paper_setting(&text).1);
        (map, warn)
    }
    /// The shortcuts as the web page reads them: the prefix, and each name with its key (after the
    /// prefix or not) and help, as this person set them.
    pub fn table(&self) -> serde_json::Value {
        let rows: Vec<_> = ACTIONS
            .iter()
            .filter_map(|(name, _, action, help)| {
                let (p, k, _) = self.binds.iter().find(|(_, _, a)| a == action)?;
                Some(serde_json::json!({"name": name, "prefixed": p, "key": k.web_label(), "help": help}))
            })
            .collect();
        serde_json::json!({"prefix": self.prefix.web_label(), "shortcuts": rows})
    }
    pub fn action(&self, prefixed: bool, e: &KeyEvent) -> Option<Action> {
        self.binds
            .iter()
            .find(|(p, k, _)| *p == prefixed && k.matches(e))
            .map(|(_, _, a)| *a)
    }
    pub fn label(&self, action: Action) -> String {
        self.binds
            .iter()
            .find(|(_, _, a)| *a == action)
            .map(|(p, k, _)| {
                if *p {
                    format!("{} {}", self.prefix.label(), k.label())
                } else {
                    k.label()
                }
            })
            .unwrap_or_default()
    }
}

/// `$XDG_CONFIG_HOME/pctl/config.toml`, else `~/.config/pctl/config.toml`.
pub(crate) fn config_path() -> Option<PathBuf> {
    config_file("config.toml")
}

/// A file of pctl's config folder; in a test, never one that is (or links) inside the real home.
pub(crate) fn config_file(name: &str) -> Option<PathBuf> {
    let path = config_dir()?.join("pctl").join(name);
    (!in_real_home(&path)).then_some(path)
}

/// `$XDG_CONFIG_HOME`, else `~/.config`. A test never has one inside the account's real home: the
/// person's `[web] listen` there opened their own browser from unit tests.
pub(crate) fn config_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    (!in_real_home(&dir)).then_some(dir)
}

/// In a test: whether a path is, or resolves into, the account's real home.
pub(crate) fn in_real_home(path: &Path) -> bool {
    crate::web::docs::testing() && super::passwd_home().is_some_and(|home| inside(path, &home))
}

/// Whether `path` is inside `home`, links and `..` resolved (a path not made yet: its nearest
/// existing folder).
pub(crate) fn inside(path: &Path, home: &Path) -> bool {
    let resolved = |p: &Path| {
        let mut rest = vec![];
        let mut at = p;
        loop {
            if let Ok(real) = std::fs::canonicalize(at) {
                return rest.iter().rev().fold(real, |acc, part| acc.join(part));
            }
            match (at.parent(), at.file_name()) {
                (Some(parent), Some(part)) => {
                    rest.push(part.to_owned());
                    at = parent;
                }
                _ => return p.to_path_buf(),
            }
        }
    };
    resolved(path).starts_with(resolved(home))
}

/// `name = "value"` pairs under `[name]`; comments and other sections are skipped.
/// A line without its ` #` comment; a `#` inside double quotes is part of the value.
fn uncommented(line: &str) -> &str {
    let mut quoted = false;
    let mut after_space = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '#' if after_space && !quoted => return &line[..i],
            _ => {}
        }
        after_space = c.is_whitespace();
    }
    line
}

pub(crate) fn section(text: &str, name: &str) -> Vec<(String, String)> {
    let mut in_keys = false;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = uncommented(line).trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_keys = line == format!("[{name}]");
            continue;
        }
        if let (true, Some((k, v))) = (in_keys, line.split_once('=')) {
            out.push((k.trim().to_string(), v.trim().trim_matches('"').to_string()));
        }
    }
    out
}

/// The names after `prefix` in section headers: `section_names(text, "a.b.")` gives `x` for `[a.b.x]`.
pub(crate) fn section_names(text: &str, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.split(" #").next().unwrap_or("").trim();
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|l| l.strip_suffix(']'))
            .and_then(|l| l.strip_prefix(prefix))
            && !name.is_empty()
            && !out.iter().any(|n| n == name)
        {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// A link, or another spelling of the same folder, into the home is the home.
    #[test]
    fn a_link_into_the_home_is_inside_it() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(home.join(".config/pctl")).unwrap();
        std::fs::write(home.join(".config/pctl/config.toml"), "").unwrap();
        let private = root.path().join("private");
        std::fs::create_dir_all(private.join("cfg/pctl")).unwrap();
        std::os::unix::fs::symlink(home.join(".config"), private.join("dir-link")).unwrap();
        std::os::unix::fs::symlink(
            home.join(".config/pctl/config.toml"),
            private.join("cfg/pctl/config.toml"),
        )
        .unwrap();
        assert!(super::inside(&home.join(".config"), &home));
        assert!(
            super::inside(&private.join("dir-link"), &home),
            "a folder link"
        );
        assert!(
            super::inside(&private.join("cfg/pctl/config.toml"), &home),
            "a config file link"
        );
        assert!(
            super::inside(&root.path().join("private/../home/.config"), &home),
            "a .. spelling"
        );
        assert!(!super::inside(&private.join("cfg"), &home));
    }
    /// A test never reads the person's own config: its `[web] listen` once opened their browser.
    #[test]
    fn a_test_never_reads_the_config_in_the_real_home() {
        let home = super::super::passwd_home().unwrap();
        let path = super::config_path();
        assert!(
            path.as_ref().is_none_or(|p| !p.starts_with(&home)),
            "a unit test reads {path:?}"
        );
    }

    use super::*;
    fn ev(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }
    #[test]
    fn every_korean_letter_is_the_us_letter_on_its_key() {
        let plain = "ㅂㅈㄷㄱㅅㅛㅕㅑㅐㅔㅁㄴㅇㄹㅎㅗㅓㅏㅣㅋㅌㅊㅍㅠㅜㅡ";
        let shifted = [
            ('ㅃ', 'Q'),
            ('ㅉ', 'W'),
            ('ㄸ', 'E'),
            ('ㄲ', 'R'),
            ('ㅆ', 'T'),
            ('ㅒ', 'O'),
            ('ㅖ', 'P'),
        ];
        let us =
            |c: char, mods: KeyModifiers| match by_position(KeyEvent::new(KeyCode::Char(c), mods))
                .code
            {
                KeyCode::Char(c) => c,
                other => panic!("{other:?}"),
            };
        for (ko, en) in plain.chars().zip("qwertyuiopasdfghjklzxcvbnm".chars()) {
            assert_eq!(us(ko, KeyModifiers::NONE), en, "{ko}");
            // The protocol reports the key's own letter with shift held.
            assert_eq!(
                us(ko, KeyModifiers::SHIFT),
                en.to_ascii_uppercase(),
                "shift+{ko}"
            );
            assert!(hangul(ko));
        }
        for (ko, en) in shifted {
            assert_eq!(us(ko, KeyModifiers::NONE), en, "{ko}");
        }
        // Everything else is as it came.
        for c in ['q', 'Q', '?', '/', '한', 'é'] {
            assert_eq!(us(c, KeyModifiers::NONE), c);
        }
        assert!(hangul('한') && !hangul('q') && !hangul('é'));
    }
    #[test]
    fn an_old_new_agent_line_still_sets_new_shell() {
        let pairs = |v: &str| vec![("new_agent".to_string(), v.to_string())];
        let (m, warn) = Keymap::from_pairs(&pairs("prefix+g"));
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(
            m.action(true, &ev(KeyCode::Char('g'), KeyModifiers::NONE)),
            Some(Action::NewShell)
        );
        assert_eq!(
            m.action(true, &ev(KeyCode::Char('a'), KeyModifiers::NONE)),
            None
        );
        let (off, warn) = Keymap::from_pairs(&pairs(""));
        assert!(warn.is_empty() && !off.binds.iter().any(|(_, _, a)| *a == Action::NewShell));
    }
    #[test]
    fn the_web_reads_the_same_shortcuts_with_the_persons_keys() {
        let d = Keymap::defaults().table();
        assert_eq!(d["prefix"], "ctrl+b");
        let row = |t: &serde_json::Value, n: &str| {
            t["shortcuts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == n)
                .cloned()
        };
        let split = row(&d, "split_right").unwrap();
        assert_eq!(
            (&split["prefixed"], &split["key"]),
            (&serde_json::json!(true), &serde_json::json!("%"))
        );
        let set = Keymap::from_pairs(&[
            ("split_right".into(), "prefix+v".into()),
            ("zoom".into(), String::new()),
        ])
        .0
        .table();
        assert_eq!(row(&set, "split_right").unwrap()["key"], "v");
        assert!(
            row(&set, "zoom").is_none(),
            "a shortcut set to nothing is not offered"
        );
        let named = Keymap::from_pairs(&[
            ("prev_tab".into(), "prefix+shift+left".into()),
            ("next_tab".into(), "ctrl+alt+shift+right".into()),
            ("new_tab".into(), "prefix+shift+c".into()),
        ])
        .0
        .table();
        assert_eq!(row(&named, "prev_tab").unwrap()["key"], "shift+left");
        assert_eq!(
            row(&named, "next_tab").unwrap()["key"],
            "ctrl+alt+shift+right"
        );
        assert_eq!(row(&named, "next_tab").unwrap()["prefixed"], false);
        assert_eq!(row(&named, "new_tab").unwrap()["key"], "shift+c");
        // The prefix too: shift+f2 is not f2.
        let prefix = Keymap::from_pairs(&[("prefix".into(), "shift+f2".into())])
            .0
            .table();
        assert_eq!(prefix["prefix"], "shift+f2");
    }
    #[test]
    fn defaults_and_overrides() {
        let d = Keymap::defaults();
        assert_eq!(
            d.prefix,
            Key {
                code: KeyCode::Char('b'),
                mods: KeyModifiers::CONTROL
            }
        );
        assert_eq!(
            d.action(true, &ev(KeyCode::Char('c'), KeyModifiers::NONE)),
            Some(Action::NewTab)
        );
        assert_eq!(
            d.action(true, &ev(KeyCode::Char('C'), KeyModifiers::SHIFT)),
            Some(Action::NewProject)
        );
        assert_eq!(
            d.action(true, &ev(KeyCode::Char('?'), KeyModifiers::SHIFT)),
            Some(Action::Help)
        );
        assert_eq!(
            d.action(false, &ev(KeyCode::Char('c'), KeyModifiers::NONE)),
            None,
            "needs the prefix"
        );
        let (m, warn) = Keymap::from_pairs(&section(
            "[ui]\nnext_tab = \"x\"\n[keys]\n# comment\nprefix = \"ctrl+a\"\nnext_tab = \"alt+right\" # direct\nhelp = \"prefix+f1\"\nbogus = \"x\"\nprev_tab = \"ctrl+\"\n",
            "keys",
        ));
        assert_eq!(
            m.prefix,
            Key {
                code: KeyCode::Char('a'),
                mods: KeyModifiers::CONTROL
            }
        );
        assert_eq!(
            m.action(false, &ev(KeyCode::Right, KeyModifiers::ALT)),
            Some(Action::NextTab)
        );
        assert_eq!(
            m.action(true, &ev(KeyCode::F(1), KeyModifiers::NONE)),
            Some(Action::Help)
        );
        assert_eq!(
            m.action(true, &ev(KeyCode::Char('p'), KeyModifiers::NONE)),
            Some(Action::PrevTab),
            "bad value keeps the default"
        );
        assert!(
            warn.iter().any(|w| w.contains("bogus")) && warn.iter().any(|w| w.contains("prev_tab")),
            "{warn:?}"
        );
        assert_eq!(m.label(Action::NextTab), "alt+right");
        assert_eq!(
            d.action(false, &ev(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            Some(Action::ImagePaste)
        );
        let (off, warn) = Keymap::from_pairs(&[("image_paste".into(), "".into())]);
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(
            off.action(false, &ev(KeyCode::Char('v'), KeyModifiers::CONTROL)),
            None,
            "an empty value turns it off"
        );
        assert_eq!(off.label(Action::ImagePaste), "");
        assert_eq!(d.label(Action::NewProject), "ctrl+b shift+c");
    }
    #[test]
    fn a_hash_inside_quotes_is_part_of_the_value() {
        let text = "[browser]\nopen = \"/opt/app/hashed #browser\" # where it lives\n# all a comment\nplain = v # c\n";
        assert_eq!(
            section(text, "browser"),
            [
                ("open".to_string(), "/opt/app/hashed #browser".to_string()),
                ("plain".to_string(), "v".to_string())
            ]
        );
    }
    #[test]
    fn section_names_lists_the_headers_under_a_prefix() {
        let text = "[tell]\nx = 1\n[tell.a2a.one]\nurl = u\n[tell.a2a.two] # note\n[tell.a2a.]\n[other.a2a.three]\n[tell.a2a.one]\n";
        assert_eq!(section_names(text, "tell.a2a."), ["one", "two"]);
        assert!(section_names("", "tell.a2a.").is_empty());
    }
    #[test]
    fn the_cell_commands_have_their_own_keys() {
        let d = Keymap::defaults();
        let prefixed = |code, mods| d.action(true, &ev(code, mods));
        let none = KeyModifiers::NONE;
        assert_eq!(prefixed(KeyCode::Char('%'), none), Some(Action::SplitRight));
        assert_eq!(
            prefixed(KeyCode::Char('%'), KeyModifiers::SHIFT),
            Some(Action::SplitRight)
        );
        assert_eq!(prefixed(KeyCode::Char('"'), none), Some(Action::SplitDown));
        assert_eq!(prefixed(KeyCode::Char('&'), none), Some(Action::CloseCell));
        assert_eq!(
            prefixed(KeyCode::Char('x'), none),
            Some(Action::StopAgent),
            "x still stops"
        );
        assert_eq!(prefixed(KeyCode::Left, none), Some(Action::FocusLeft));
        assert_eq!(prefixed(KeyCode::Down, none), Some(Action::FocusDown));
        assert_eq!(
            prefixed(KeyCode::Left, KeyModifiers::ALT),
            Some(Action::ResizeLeft)
        );
        assert_eq!(
            prefixed(KeyCode::Up, KeyModifiers::ALT),
            Some(Action::ResizeUp)
        );
        assert_eq!(prefixed(KeyCode::Char('{'), none), Some(Action::SwapPrev));
        assert_eq!(prefixed(KeyCode::Char('}'), none), Some(Action::SwapNext));
        assert_eq!(prefixed(KeyCode::Char('z'), none), Some(Action::Zoom));
        assert_eq!(d.label(Action::ResizeRight), "ctrl+b alt+right");
        // No two commands share a key.
        for (i, (_, a, ..)) in ACTIONS.iter().enumerate() {
            for (_, b, ..) in &ACTIONS[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // They can be moved like the others.
        let (m, warn) = Keymap::from_pairs(&section("[keys]\nclose_cell = \"prefix+k\"\n", "keys"));
        assert!(warn.is_empty(), "{warn:?}");
        assert_eq!(
            m.action(true, &ev(KeyCode::Char('k'), none)),
            Some(Action::CloseCell)
        );
    }
}
