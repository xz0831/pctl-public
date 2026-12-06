//! How full a session's context is, as the harness itself shows it, and which files it loads at
//! start. PCTL never counts tokens: it reads the figure off the screen rows it already captures.
//!
//! `[context]` in config.toml: `start_budget_percent` marks a session that started fuller than
//! that; `[context.patterns]` replaces what is looked for per harness (`claude`, `codex`,
//! `opencode`). A pattern is the footer text with `{used}` or `{left}` where the percent is:
//! `claude = "context {used}%"`.
use crate::app::keys::{config_path, section};
use crate::session::{harness, plain};
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// A figure is read from the bottom rows only; the transcript above may quote any text.
const BOTTOM_ROWS: usize = 8;
/// Seen live on Claude Code (custom status line) and Codex 0.163; OpenCode's is not from a live
/// screen, so check it with `pctl session read` before relying on it.
const DEFAULTS: [(&str, &[&str]); 3] = [
    ("claude", &["context {used}%", "{left}% context left"]),
    ("codex", &["Context {used}% used", "{left}% context left"]),
    ("opencode", &["{used}% used"]),
];

/// `[context]` from config.toml.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub start_budget_percent: Option<u8>,
    patterns: Vec<(String, String)>,
}

impl Config {
    pub fn from_text(text: &str) -> Config {
        let unquote = |v: &str| v.trim_matches(['"', '\'']).to_string();
        let budget = section(text, "context")
            .iter()
            .rev()
            .find(|(k, _)| k == "start_budget_percent")
            .and_then(|(_, v)| unquote(v).parse().ok())
            .filter(|p| *p <= 100);
        Config {
            start_budget_percent: budget,
            patterns: section(text, "context.patterns")
                .into_iter()
                .map(|(k, v)| (k, unquote(&v)))
                .filter(|(_, v)| !v.is_empty())
                .collect(),
        }
    }
    pub fn load() -> Config {
        config_path()
            .and_then(|p| fs::read_to_string(p).ok())
            .map(|t| Config::from_text(&t))
            .unwrap_or_default()
    }
    fn patterns(&self, harness: &str) -> Vec<String> {
        if let Some((_, p)) = self.patterns.iter().rev().find(|(k, _)| k == harness) {
            return vec![p.clone()];
        }
        DEFAULTS
            .iter()
            .find(|(h, _)| *h == harness)
            .map_or(vec![], |(_, p)| p.iter().map(|s| s.to_string()).collect())
    }
    /// Whether a session that started at `start` percent is over the budget, when one is set.
    pub fn over_budget(&self, start: Option<u8>) -> bool {
        matches!((self.start_budget_percent, start), (Some(b), Some(s)) if s > b)
    }
}

/// The used percent in `line` for one pattern, or None. The pattern's text around the placeholder
/// must sit next to the digits; case is ignored.
fn used_in(line: &str, pattern: &str) -> Option<u8> {
    let (left, (before, after)) = [("{used}", false), ("{left}", true)]
        .iter()
        .find_map(|(tag, left)| Some((*left, pattern.split_once(tag)?)))?;
    let line = line.to_ascii_lowercase();
    let (before, after) = (before.to_ascii_lowercase(), after.to_ascii_lowercase());
    let mut from = 0;
    while let Some(at) = line[from..].find(&before) {
        let start = from + at + before.len();
        let digits = line[start..].bytes().take_while(u8::is_ascii_digit).count();
        let end = start + digits;
        if (1..=3).contains(&digits) && line[end..].starts_with(&after) {
            let n: u8 = line[start..end].parse().ok().filter(|n| *n <= 100)?;
            return Some(if left { 100 - n } else { n });
        }
        let Some(c) = line[from + at..].chars().next() else {
            break;
        };
        from += at + c.len_utf8();
    }
    None
}

/// The used percent shown at the bottom of a captured screen, or None when the harness shows none.
pub fn reading(harness: &str, screen: &str, config: &Config) -> Option<u8> {
    let patterns = config.patterns(harness);
    let rows: Vec<String> = screen
        .lines()
        .map(|l| plain(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    rows[rows.len().saturating_sub(BOTTOM_ROWS)..]
        .iter()
        .rev()
        .find_map(|row| patterns.iter().find_map(|p| used_in(row, p)))
}

/// The frontmatter `description` of a SKILL.md: the key's line and its indented continuation.
fn skill_description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    let mut out = None::<String>;
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if let Some(v) = l.strip_prefix("description:") {
            out = Some(v.trim().to_string());
        } else if let Some(o) = out.as_mut() {
            if !l.starts_with([' ', '\t']) {
                break;
            }
            o.push(' ');
            o.push_str(l.trim());
        }
    }
    out
}

/// `@path` imports in a memory file, one level, that name an existing file.
fn imports(file: &Path, text: &str) -> Vec<PathBuf> {
    let dir = file.parent().unwrap_or(Path::new("/"));
    let home = std::env::var_os("HOME").map(PathBuf::from);
    text.split_whitespace()
        .filter_map(|w| w.strip_prefix('@'))
        .filter(|w| w.contains('/') || w.contains('.'))
        .map(|w| w.trim_end_matches(['.', ',', ')', ';']))
        .filter_map(|w| match (w.strip_prefix("~/"), &home) {
            (Some(rest), Some(h)) => Some(h.join(rest)),
            (Some(_), None) => None,
            _ => Some(dir.join(w)),
        })
        .filter(|p| p.is_file() && p != file)
        .collect()
}

/// Files `harness` loads at start for `cwd`: `(what, path, bytes)`. The checks use only the
/// file system under `cwd` and `home`, so a temp tree is enough to test them.
pub fn files(harness: &str, cwd: &Path, home: &Path) -> Vec<(String, PathBuf, u64)> {
    let size = |p: &Path| {
        fs::metadata(p)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
    };
    let mut out: Vec<(String, PathBuf, u64)> = vec![];
    let mut add = |what: &str, p: PathBuf| {
        if let Some(n) = size(&p)
            && !out.iter().any(|(_, q, _)| *q == p)
        {
            out.push((what.into(), p, n));
        }
    };
    if harness == "claude" {
        let mut chain: Vec<PathBuf> = cwd
            .ancestors()
            .map(|d| d.join("CLAUDE.md"))
            .filter(|p| p.is_file())
            .collect();
        chain.reverse();
        chain.insert(0, home.join(".claude").join("CLAUDE.md"));
        for p in chain {
            let text = fs::read_to_string(&p).unwrap_or_default();
            let found = imports(&p, &text);
            add("CLAUDE.md", p);
            for i in found {
                add("import", i);
            }
        }
        let mut skills: Vec<PathBuf> = fs::read_dir(home.join(".claude").join("skills"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("SKILL.md"))
            .collect();
        skills.sort();
        for p in skills {
            if let Some(d) = fs::read_to_string(&p)
                .ok()
                .as_deref()
                .and_then(skill_description)
            {
                out.push(("skill description".into(), p, d.len() as u64));
            }
        }
    } else {
        let root = cwd
            .ancestors()
            .find(|d| d.join(".git").exists())
            .unwrap_or(cwd);
        let global = match harness {
            "codex" => home.join(".codex").join("AGENTS.md"),
            _ => home.join(".config").join("opencode").join("AGENTS.md"),
        };
        add("global AGENTS.md", global);
        let mut chain: Vec<&Path> = cwd
            .ancestors()
            .take_while(|d| d.starts_with(root))
            .collect();
        chain.reverse();
        for d in chain {
            add("AGENTS.md", d.join("AGENTS.md"));
        }
    }
    out
}

impl crate::Core {
    /// What the session's harness loads at start for its cwd, one line per file and a total.
    pub fn session_context(&self, name: &str) -> Result<String> {
        let r = self.registry()?;
        let a = self.by_name(&r, name)?;
        let h = harness(&a.argv);
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let found = files(h, Path::new(&a.cwd), &home);
        let mut out = format!("{name} ({}) loads at start, in cwd {}:\n", h_name(h), a.cwd);
        for (what, path, n) in &found {
            out.push_str(&format!("{n:>8}  {what}  {}\n", path.display()));
        }
        let total: u64 = found.iter().map(|(_, _, n)| n).sum();
        out.push_str(&format!(
            "{total:>8}  total bytes of {} files (bytes, not tokens)",
            found.len()
        ));
        Ok(out)
    }
}
fn h_name(h: &str) -> &str {
    if h.is_empty() { "unknown harness" } else { h }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic footers shaped like the live ones.
    const CLAUDE: &str = "❯ \n────────\n  model-x | context 34% | 5h used 56% | 7d used 92%\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n";
    const CODEX: &str = "› Ask Codex to do anything\n  model-y high · Context 66% used · weekly 49% left\n  ? for shortcuts      ⚠ 1 warning · f2 to view\n";

    #[test]
    fn default_patterns_read_the_footers() {
        let c = Config::default();
        assert_eq!(reading("claude", CLAUDE, &c), Some(34));
        assert_eq!(reading("codex", CODEX, &c), Some(66));
        assert_eq!(
            reading("codex", "› \n  model-y · 12% context left\n", &c),
            Some(88)
        );
        assert_eq!(reading("opencode", "  tokens\n  7% used\n", &c), Some(7));
    }
    #[test]
    fn other_percentages_and_old_text_are_not_the_figure() {
        let c = Config::default();
        // "weekly 49% left" and "5h used 56%" are not context; a quote above the footer is ignored.
        assert_eq!(reading("codex", "› \n  weekly 49% left\n", &c), None);
        assert_eq!(reading("claude", "| 5h used 56% |\n", &c), None);
        let old = format!("context 90%\n{}", "line\n".repeat(9));
        assert_eq!(reading("claude", &old, &c), None);
        assert_eq!(reading("claude", "context 150%\n", &c), None);
        assert_eq!(reading("", CLAUDE, &c), None);
    }
    #[test]
    fn config_replaces_patterns_and_sets_the_budget() {
        let c = Config::from_text(
            "[context]\nstart_budget_percent = 25\n[context.patterns]\nclaude = 'ctx {left} left'\n",
        );
        assert_eq!(reading("claude", "x ctx 80 left\n", &c), Some(20));
        // A replaced pattern stands alone: the default no longer applies.
        assert_eq!(reading("claude", CLAUDE, &c), None);
        assert_eq!(reading("codex", CODEX, &c), Some(66));
        assert!(c.over_budget(Some(26)) && !c.over_budget(Some(25)) && !c.over_budget(None));
        assert!(!Config::default().over_budget(Some(99)));
    }
    #[test]
    fn skill_description_reads_folded_text() {
        let text = "---\nname: a\ndescription: one\n  two\nother: x\n---\nbody description: no\n";
        assert_eq!(skill_description(text).as_deref(), Some("one two"));
        assert_eq!(skill_description("no frontmatter"), None);
    }
    #[test]
    fn files_follow_each_harness_chain() {
        let t = tempfile::tempdir().unwrap();
        let (home, repo) = (t.path().join("home"), t.path().join("repo"));
        let cwd = repo.join("a/b");
        for d in [
            home.join(".claude/skills/s1"),
            cwd.clone(),
            repo.join(".git"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let w = |p: PathBuf, s: &str| fs::write(p, s).unwrap();
        w(home.join(".claude/CLAUDE.md"), "global");
        w(repo.join("CLAUDE.md"), "root @docs.md and @missing.md");
        w(repo.join("docs.md"), "12345");
        w(cwd.join("CLAUDE.md"), "leaf");
        w(
            home.join(".claude/skills/s1/SKILL.md"),
            "---\ndescription: abc\n---\nbody",
        );
        w(repo.join("AGENTS.md"), "agents");
        fs::create_dir_all(home.join(".codex")).unwrap();
        w(home.join(".codex/AGENTS.md"), "gg");
        let names = |h: &str| -> Vec<(String, u64)> {
            files(h, &cwd, &home)
                .into_iter()
                .map(|(w, p, n)| {
                    (
                        format!("{w}:{}", p.file_name().unwrap().to_string_lossy()),
                        n,
                    )
                })
                .collect()
        };
        assert_eq!(
            names("claude"),
            [
                ("CLAUDE.md:CLAUDE.md".into(), 6),
                (
                    "CLAUDE.md:CLAUDE.md".into(),
                    "root @docs.md and @missing.md".len() as u64
                ),
                ("import:docs.md".into(), 5),
                ("CLAUDE.md:CLAUDE.md".into(), 4),
                ("skill description:SKILL.md".into(), 3),
            ]
        );
        // The chain stops at the git root; the global file comes first.
        assert_eq!(
            names("codex"),
            [
                ("global AGENTS.md:AGENTS.md".into(), 2),
                ("AGENTS.md:AGENTS.md".into(), 6)
            ]
        );
    }
}
