//! `pctl find <words…>`: a read-only search an agent runs to find past decisions by itself.
//!
//! A line is a hit when it holds every word, case-insensitively. The places searched, in the order
//! that breaks ties: the project's `AGENTS.docs/` folder (or its root `STATE.md` without one), the
//! records of its closed sessions, shown documents, shared memory and mapped transcripts.
//! Ordinary text files keep their file-size/private-path exclusions; transcript readers have
//! separate streaming, age, hit and deadline bounds. Nothing is sent over the network.
pub(crate) mod transcripts;
use crate::{
    Registry,
    app::keys::{config_path, section},
    docs::{Doc, denied},
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

pub const DEFAULT_LIMIT: usize = 20;
/// The default for an agent: its context is the scarce thing (`--limit` asks for more).
pub const AGENT_LIMIT: usize = 8;
pub const MAX_LIMIT: usize = 50;
/// A bigger file is skipped.
pub const MAX_FILE: u64 = 1024 * 1024;
/// The characters of a matching line printed.
const SNIPPET: usize = 160;
/// Files read in one folder at most, so a huge tree cannot keep the caller waiting.
const MAX_FILES: usize = 5000;

/// Where a hit came from; the order is the tie-break order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Docs,
    Closed,
    Shown,
    Memory,
    Transcript,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Hit {
    pub source: Source,
    pub path: String,
    /// 1-based; None for a shown document's title or note.
    pub line: Option<usize>,
    /// Unix seconds: the file's mtime, the session's `closed_at`, or the document's `shown`.
    pub when: Option<u64>,
    /// The closed session, or the session that showed the document.
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub snippet: String,
}

pub struct Query {
    pub words: Vec<String>,
    pub project: Option<String>,
    pub all_projects: bool,
    pub limit: usize,
    pub tools: bool,
    pub since_days: u64,
}

/// The lower-case words, empty ones dropped.
pub fn words(raw: &[String]) -> Vec<String> {
    raw.iter()
        .flat_map(|w| w.split_whitespace())
        .map(str::to_lowercase)
        .collect()
}

/// Where in `line` (a char index) the earliest word starts, when every word occurs in it.
pub fn matches(line: &str, words: &[String]) -> Option<usize> {
    if words.is_empty() {
        return None;
    }
    // The lowered text, with the char index in `line` each lowered char came from.
    let mut low = String::with_capacity(line.len());
    let mut from = Vec::with_capacity(line.len());
    for (i, c) in line.chars().enumerate() {
        for l in c.to_lowercase() {
            from.extend(std::iter::repeat_n(i, l.len_utf8()));
            low.push(l);
        }
    }
    let mut first = usize::MAX;
    for w in words {
        first = first.min(low.find(w.as_str())?);
    }
    Some(from[first])
}

/// At most 160 characters of `line` around char `at`, on one printable line.
pub fn snippet(line: &str, at: usize) -> String {
    let chars: Vec<char> = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.len() <= SNIPPET {
        return chars.iter().collect::<String>().trim().to_string();
    }
    // Some context before the match; the rest after it.
    let start = at.saturating_sub(SNIPPET / 3).min(chars.len() - SNIPPET);
    let end = start + SNIPPET;
    let (head, tail) = (start > 0, end < chars.len());
    let inner = &chars[start + usize::from(head)..end - usize::from(tail)];
    format!(
        "{}{}{}",
        if head { "…" } else { "" },
        inner.iter().collect::<String>(),
        if tail { "…" } else { "" }
    )
}

/// Newest first where a date is known, then by source, path and line. At most `limit`.
pub fn rank(mut hits: Vec<Hit>, limit: usize) -> Vec<Hit> {
    hits.sort_by(|a, b| {
        b.when
            .cmp(&a.when)
            .then(a.source.cmp(&b.source))
            .then_with(|| a.path.cmp(&b.path))
            .then(a.line.cmp(&b.line))
    });
    hits.truncate(limit);
    hits
}

/// The text of a file worth searching: a regular file (or a symlink to one inside `root`) of at
/// most 1 MiB, not binary, not in a private place.
pub(crate) fn readable(path: &Path, root: &Path, home: &Path) -> Option<(String, u64)> {
    readable_unless(path, root, |canon| denied(canon, home))
}

/// `readable` with the caller's own rule for private places.
pub(crate) fn readable_unless(
    path: &Path,
    root: &Path,
    private: impl Fn(&Path) -> bool,
) -> Option<(String, u64)> {
    let canon = fs::canonicalize(path).ok()?;
    if !canon.starts_with(root) || private(&canon) {
        return None;
    }
    let meta = fs::metadata(&canon).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let bytes = fs::read(&canon).ok()?;
    if bytes.len() as u64 > MAX_FILE || bytes.contains(&0) {
        return None;
    }
    let when = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((String::from_utf8_lossy(&bytes).into_owned(), when))
}

/// The files under `dir` (canonical), depth first in name order, `.md` only when `md_only`.
/// Symlinks are followed only while they stay under `dir`; private places are not entered.
fn files(dir: &Path, md_only: bool, home: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut seen = HashSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(canon) = fs::canonicalize(&d) else {
            continue;
        };
        if !canon.starts_with(dir) || denied(&canon, home) || !seen.insert(canon.clone()) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&canon) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for p in entries.into_iter().rev() {
            if p.file_name()
                .is_some_and(|n| crate::atomic::hidden_in(&canon, &n.to_string_lossy()))
            {
                continue;
            }
            if p.is_dir() {
                stack.push(p);
            } else if !md_only || p.extension().is_some_and(|e| e.eq_ignore_ascii_case("md")) {
                out.push(p);
            }
        }
        if out.len() >= MAX_FILES {
            out.truncate(MAX_FILES);
            break;
        }
    }
    out
}

/// One hit per matching line of `text`.
fn lines(text: &str, words: &[String], hit: impl Fn(usize, String) -> Hit) -> Vec<Hit> {
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let l = l.trim();
            matches(l, words).map(|at| hit(i + 1, snippet(l, at)))
        })
        .collect()
}

fn search_file(
    path: &Path,
    root: &Path,
    home: &Path,
    words: &[String],
    source: Source,
) -> Vec<Hit> {
    let Some((text, when)) = readable(path, root, home) else {
        return vec![];
    };
    let shown = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    lines(&text, words, |line, snippet| Hit {
        source,
        path: shown.to_string_lossy().into_owned(),
        line: Some(line),
        when: Some(when),
        session: None,
        conversation: None,
        role: None,
        snippet,
    })
}

/// Every file of a folder, or the one file.
fn search_tree(path: &Path, home: &Path, words: &[String], source: Source) -> Vec<Hit> {
    let Ok(root) = fs::canonicalize(path) else {
        return vec![];
    };
    if root.is_dir() {
        files(&root, source == Source::Memory, home)
            .iter()
            .flat_map(|f| search_file(f, &root, home, words, source))
            .collect()
    } else {
        search_file(&root, &root, home, words, source)
    }
}

/// The project's docs folder, or its root `STATE.md` without one.
fn search_docs(root: &Path, home: &Path, words: &[String]) -> Vec<Hit> {
    // A project folder may be a cloned repository and hold links: a link at `AGENTS.docs` or
    // `STATE.md` is not followed (as for notes), so it cannot point the search at another folder.
    let docs = root.join("AGENTS.docs");
    let link = |p: &Path| crate::notes::is_link(p);
    if link(&docs) {
        return vec![];
    }
    if docs.is_dir() {
        search_tree(&docs, home, words, Source::Docs)
    } else {
        let state = root.join("STATE.md");
        let Ok(root) = fs::canonicalize(root) else {
            return vec![];
        };
        if link(&state) {
            return vec![];
        }
        search_file(&state, &root, home, words, Source::Docs)
    }
}

/// The JSON line of each closed session of the project: `closed.jsonl`, then the month files
/// of `closed/` that reach into `since_days`, newest first (`unknown.jsonl` always).
fn search_closed(
    state: &Path,
    project: &crate::Project,
    words: &[String],
    since_days: u64,
) -> Vec<Hit> {
    let oldest =
        crate::session::year_month(crate::now().saturating_sub(since_days.saturating_mul(86400)));
    let mut months: Vec<_> = fs::read_dir(state.join("closed"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            n.strip_suffix(".jsonl")
                .is_some_and(|m| m == "unknown" || m >= oldest.as_str())
        })
        .collect();
    months.sort_unstable_by(|a, b| b.cmp(a));
    let mut out = vec![];
    for path in std::iter::once(state.join("closed.jsonl"))
        .chain(months.into_iter().map(|n| state.join("closed").join(n)))
    {
        let Some((text, _)) = readable(&path, state, Path::new("/nonexistent")) else {
            continue;
        };
        let shown = path.to_string_lossy().into_owned();
        for (i, l) in text.lines().enumerate() {
            let Ok(rec) = serde_json::from_str::<serde_json::Value>(l) else {
                continue;
            };
            if rec["project"] != project.name.as_str() && rec["project_id"] != project.id.as_str() {
                continue;
            }
            if let Some(at) = matches(l, words) {
                out.push(Hit {
                    source: Source::Closed,
                    path: shown.clone(),
                    line: Some(i + 1),
                    when: rec["closed_at"].as_u64(),
                    session: rec["name"].as_str().map(String::from),
                    conversation: None,
                    role: None,
                    snippet: snippet(l, at),
                });
            }
        }
    }
    out
}

#[derive(Default, Deserialize)]
struct Shown {
    #[serde(default)]
    docs: Vec<Doc>,
}

/// The project's shown documents: their title and note, then the file (a folder's files).
fn search_shown(
    state: &Path,
    project: &str,
    host: &str,
    home: &Path,
    words: &[String],
) -> Vec<Hit> {
    let store: Shown = readable(&state.join("docs.json"), state, Path::new("/nonexistent"))
        .and_then(|(t, _)| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut out = vec![];
    for d in store.docs.iter().filter(|d| d.project == project) {
        for text in [Some(&d.title), d.note.as_ref()].into_iter().flatten() {
            if let Some(at) = matches(text, words) {
                out.push(Hit {
                    source: Source::Shown,
                    path: d.path.clone(),
                    line: None,
                    when: Some(d.shown),
                    session: d.by.clone(),
                    conversation: None,
                    role: None,
                    snippet: snippet(text, at),
                });
            }
        }
        // A document of another computer is not read from here.
        if d.host != host {
            continue;
        }
        out.extend(
            search_tree(Path::new(&d.path), home, words, Source::Shown)
                .into_iter()
                .map(|h| Hit {
                    when: Some(d.shown),
                    session: d.by.clone(),
                    ..h
                }),
        );
    }
    out
}

/// `[memory] dir` from config.toml, with `[find] memory_dir` as a legacy alias.
pub fn memory_dir(config: &str, home: &Path) -> PathBuf {
    let dir = section(config, "find")
        .into_iter()
        .filter(|(k, _)| k == "memory_dir")
        .chain(
            section(config, "memory")
                .into_iter()
                .filter(|(k, _)| k == "dir")
                .map(|(_, v)| ("memory_dir".into(), v)),
        )
        .filter(|(_, v)| !v.is_empty())
        .rev()
        .find(|(k, _)| k == "memory_dir")
        .map(|(_, v)| v)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "~/agent-memory".into());
    match dir.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if dir == "~" => home.to_path_buf(),
        None => PathBuf::from(dir),
    }
}

/// Memory-folder-only search for start packets; never opens the registry or transcripts.
pub(crate) fn memory_only(config: &str, home: &Path, raw: &str) -> Result<Vec<Hit>> {
    let query = words(&[raw.into()]);
    anyhow::ensure!(!query.is_empty(), "--memory needs search words");
    let folder = memory_dir(config, home);
    let root = fs::canonicalize(&folder)?;
    fs::read_dir(&root)?;
    Ok(rank(
        dedup(search_tree(&root, home, &query, Source::Memory)),
        MAX_LIMIT,
    ))
}

/// The projects searched: `--all-projects`, or the one `one_project` names.
fn projects(r: &Registry, q: &Query) -> Result<Vec<crate::Project>> {
    if q.all_projects {
        return Ok(r.projects.clone());
    }
    Ok(vec![one_project(r, q.project.as_deref())?])
}

/// The project a call is about: the named one, the caller's own (`PCTL_AGENT_ID`), or the one whose
/// root holds the current folder (the deepest).
pub(crate) fn one_project(r: &Registry, named: Option<&str>) -> Result<crate::Project> {
    if let Some(p) = named {
        return match r.projects.iter().find(|x| x.id == p || x.name == p) {
            Some(x) => Ok(x.clone()),
            None => bail!("project not found: {p}"),
        };
    }
    let agent = std::env::var("PCTL_AGENT_ID").ok();
    let mine = agent
        .and_then(|a| r.agents.iter().find(|x| x.id == a))
        .and_then(|a| r.projects.iter().find(|p| p.id == a.project_id));
    let here = || {
        let cwd = std::env::current_dir().and_then(fs::canonicalize).ok()?;
        r.projects
            .iter()
            .filter(|p| cwd.starts_with(&p.root))
            .max_by_key(|p| p.root.len())
    };
    match mine.or_else(here) {
        Some(p) => Ok(p.clone()),
        None => bail!(
            "no project: run this in a session or under a project root, or use --project or --all-projects"
        ),
    }
}

/// The lines of the shared memory folder that hold every word (newest first is the caller's job).
pub(crate) fn memory_hits(config: &str, home: &Path, words: &[String]) -> Vec<Hit> {
    search_tree(&memory_dir(config, home), home, words, Source::Memory)
}

/// Search the state at `state` (never created or changed here).
pub fn find(state: &Path, q: &Query) -> Result<Vec<Hit>> {
    let words = words(&q.words);
    if words.is_empty() {
        bail!("usage: pctl find <words…>");
    }
    if !(1..=MAX_LIMIT).contains(&q.limit) {
        bail!("--limit is 1 to {MAX_LIMIT}");
    }
    let state = fs::canonicalize(state).unwrap_or_else(|_| state.to_path_buf());
    let registry: Registry = fs::read(state.join("registry.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let config = config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default();
    let host = crate::bridge::hostname();
    let mut hits = vec![];
    let selected = projects(&registry, q)?;
    for p in &selected {
        hits.extend(search_docs(Path::new(&p.root), &home, &words));
        hits.extend(search_closed(&state, p, &words, q.since_days));
        hits.extend(search_shown(&state, &p.name, &host, &home, &words));
    }
    hits.extend(search_tree(
        &memory_dir(&config, &home),
        &home,
        &words,
        Source::Memory,
    ));
    let budget = section(&config, "find")
        .into_iter()
        .rev()
        .find(|(k, _)| k == "transcript_budget_ms")
        .and_then(|(_, v)| v.parse::<u64>().ok())
        .unwrap_or(3000)
        .min(5000);
    let (transcripts, notes) = transcripts::search(
        &state,
        &registry,
        &selected,
        &home,
        &words,
        q,
        std::time::Duration::from_millis(budget),
    );
    hits.extend(transcripts);
    for note in notes {
        eprintln!("{note}");
    }
    Ok(rank(dedup(hits), q.limit))
}

/// One hit per file line: the first source found (the better one) keeps it.
fn dedup(hits: Vec<Hit>) -> Vec<Hit> {
    let mut seen = HashSet::new();
    hits.into_iter()
        .filter(|h| {
            h.line.is_none()
                || seen.insert((
                    h.path.clone(),
                    h.line,
                    if h.source == Source::Transcript {
                        h.role.clone()
                    } else {
                        None
                    },
                ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<String> {
        words(&[s.to_string()])
    }
    fn hit(source: Source, path: &str, when: Option<u64>) -> Hit {
        Hit {
            source,
            path: path.into(),
            line: Some(1),
            when,
            session: None,
            conversation: None,
            role: None,
            snippet: String::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_docs_folder_or_state_file_is_not_searched() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join("diary.md"), "private marker line\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        symlink(other.path(), root.path().join("AGENTS.docs")).unwrap();
        assert!(
            search_docs(root.path(), home.path(), &w("marker")).is_empty(),
            "AGENTS.docs -> another folder"
        );
        // without a docs folder the root STATE.md is searched, unless it is a link
        let root = tempfile::tempdir().unwrap();
        symlink(other.path().join("diary.md"), root.path().join("STATE.md")).unwrap();
        assert!(
            search_docs(root.path(), home.path(), &w("marker")).is_empty(),
            "STATE.md -> a file elsewhere"
        );
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("AGENTS.docs")).unwrap();
        symlink(
            other.path().join("diary.md"),
            root.path().join("AGENTS.docs").join("STATE.md"),
        )
        .unwrap();
        assert!(
            search_docs(root.path(), home.path(), &w("marker")).is_empty(),
            "AGENTS.docs/STATE.md -> a file elsewhere"
        );
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("AGENTS.docs")).unwrap();
        fs::write(
            root.path().join("AGENTS.docs").join("STATE.md"),
            "plain marker line\n",
        )
        .unwrap();
        assert_eq!(
            search_docs(root.path(), home.path(), &w("marker")).len(),
            1,
            "a plain folder still works"
        );
    }

    #[test]
    fn every_word_must_occur_in_any_case() {
        assert_eq!(
            matches("We chose SQLite over Postgres", &w("sqlite chose")),
            Some(3)
        );
        assert_eq!(matches("We chose SQLite", &w("sqlite postgres")), None);
        assert_eq!(matches("anything", &[]), None);
        assert_eq!(words(&["  Foo  BAR ".into(), "".into()]), ["foo", "bar"]);
        // Char positions survive text whose lower case changes length.
        assert_eq!(matches("İİ decision", &w("decision")), Some(3));
    }

    #[test]
    fn a_snippet_is_160_characters_around_the_first_match() {
        assert_eq!(snippet("  short line  ", 2), "short line");
        let long = format!("{}needle{}", "a".repeat(300), "b".repeat(300));
        let s = snippet(&long, 300);
        assert_eq!(s.chars().count(), 160);
        assert!(
            s.contains("needle") && s.starts_with('…') && s.ends_with('…'),
            "{s}"
        );
        let start = snippet(&long, 0);
        assert!(start.starts_with("aaa") && start.ends_with('…'));
        let end = snippet(&long, 599);
        assert!(end.starts_with('…') && end.ends_with("bbb"));
        assert_eq!(end.chars().count(), 160);
        assert_eq!(snippet("a\tb", 0), "a b");
    }

    #[test]
    fn newest_first_then_source_order_then_the_limit() {
        let hits = vec![
            hit(Source::Memory, "m", Some(5)),
            hit(Source::Docs, "d", Some(5)),
            hit(Source::Closed, "c", Some(9)),
            hit(Source::Shown, "s", None),
            hit(Source::Docs, "old", Some(1)),
        ];
        let ranked = rank(hits.clone(), 20);
        let order: Vec<&str> = ranked.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(order, ["c", "d", "m", "old", "s"]);
        assert_eq!(rank(hits, 2).len(), 2);
    }

    #[test]
    fn a_line_found_twice_keeps_the_first_source() {
        let hits = dedup(vec![
            hit(Source::Docs, "x", Some(1)),
            hit(Source::Shown, "x", Some(2)),
        ]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source, Source::Docs);
    }

    #[test]
    fn private_big_binary_and_escaping_files_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(d.path()).unwrap();
        let docs = root.join("AGENTS.docs");
        fs::create_dir_all(docs.join("history")).unwrap();
        fs::write(docs.join("topic.md"), "alpha decision\nnothing\n").unwrap();
        fs::write(docs.join("history").join("old.md"), "the alpha decision\n").unwrap();
        fs::write(docs.join(".env"), "alpha decision\n").unwrap();
        fs::write(docs.join("client_secret.md"), "alpha decision\n").unwrap();
        fs::write(docs.join("bin.dat"), b"alpha decision\0").unwrap();
        let mut big = "alpha decision\n".to_string();
        big.push_str(&"x".repeat(MAX_FILE as usize));
        fs::write(docs.join("big.md"), &big).unwrap();
        let outside = root.join("outside.md");
        fs::write(&outside, "alpha decision\n").unwrap();
        std::os::unix::fs::symlink(&outside, docs.join("link.md")).unwrap();
        std::os::unix::fs::symlink(docs.join("topic.md"), docs.join("inside.md")).unwrap();
        let hits = search_docs(&root, Path::new("/nonexistent"), &w("ALPHA decision"));
        let mut found: Vec<String> = hits
            .iter()
            .map(|h| {
                h.path
                    .strip_prefix(&*docs.to_string_lossy())
                    .unwrap()
                    .into()
            })
            .collect();
        found.sort();
        // The symlink inside the folder resolves to topic.md, which is searched twice.
        assert_eq!(found, ["/history/old.md", "/topic.md", "/topic.md"]);
        assert!(hits.iter().all(|h| h.line == Some(1) && h.when.is_some()));
        assert_eq!(dedup(hits).len(), 2);
        // Exactly 1 MiB is still read.
        let mut edge = "alpha decision\n".to_string();
        edge.push_str(&"x".repeat(MAX_FILE as usize - edge.len()));
        fs::write(docs.join("big.md"), &edge).unwrap();
        assert_eq!(
            search_docs(&root, Path::new("/nonexistent"), &w("alpha")).len(),
            4
        );
    }

    #[test]
    fn without_a_docs_folder_the_root_state_file_is_read() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("STATE.md"), "next: ship find\n").unwrap();
        fs::write(d.path().join("other.md"), "ship find\n").unwrap();
        let hits = search_docs(d.path(), Path::new("/nonexistent"), &w("ship"));
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.ends_with("STATE.md"));
    }

    #[test]
    fn the_memory_folder_comes_from_config() {
        let home = Path::new("/home/u");
        assert_eq!(memory_dir("", home), home.join("agent-memory"));
        assert_eq!(
            memory_dir(
                "[find]\nmemory_dir=\"~/old\"\n[memory]\ndir=\"~/new\"\n",
                home
            ),
            home.join("new")
        );
        assert_eq!(
            memory_dir("[find]\nmemory_dir=\"~/old\"\n[memory]\ndir=\"\"\n", home),
            home.join("old")
        );
        assert_eq!(
            memory_dir("[find]\nmemory_dir = \"~/notes\"\n", home),
            home.join("notes")
        );
        assert_eq!(
            memory_dir(
                "[other]\nmemory_dir = \"/x\"\n[find]\nmemory_dir = \"/m\"\n",
                home
            ),
            Path::new("/m")
        );
    }

    #[test]
    fn a_half_written_temp_in_a_searched_folder_is_not_searched() {
        let d = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(d.path()).unwrap();
        let docs = root.join("AGENTS.docs");
        fs::create_dir(&docs).unwrap();
        fs::write(docs.join("notes.md"), "decision: tmux\n").unwrap();
        // Left by an older build, and by a write in progress.
        fs::write(docs.join("notes.tmp123"), "decision: half").unwrap();
        fs::write(
            crate::atomic::temp_of(&docs.join("notes.md")),
            "decision: half",
        )
        .unwrap();
        // A person's own `.tmp` files and folders are files like any other.
        fs::write(root.join("build.tmp"), "kept").unwrap();
        fs::create_dir(root.join("cache.tmp1")).unwrap();
        fs::write(root.join("cache.tmp1/a.txt"), "kept").unwrap();
        let names: Vec<_> = files(&root, false, Path::new("/nowhere"))
            .iter()
            .map(|p| {
                p.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            ["build.tmp", "AGENTS.docs/notes.md", "cache.tmp1/a.txt"]
        );
    }
}
