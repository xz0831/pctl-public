//! The documents agents show the person: `pctl show` records one in `docs.json` in the state
//! folder; the app lists them and `pctl view` reads them. A document is never opened for anyone.
//! Each shown file keeps its latest content and the one before it (when it changed), up to 20 MiB.
use crate::{Core, atomic_json, bridge::hostname, id, now};
use anyhow::{Context, Result, bail, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// A file bigger than this is shown by path only: no copy, so no earlier version.
pub const MAX_COPY: u64 = 20 * 1024 * 1024;
/// What a plan page posts to the reader to answer the session that showed it.
const PLAN_ANSWER: &[u8] = b"htmlplan-response";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Doc {
    pub id: String,
    /// The project name.
    pub project: String,
    /// The session that showed it, with its run; None when a person ran `pctl show`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// Immutable IDs of registered sessions that deliberately showed this document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Canonical, on the computer named in `host`.
    pub path: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub shown: u64,
    /// How the showing agent asked the person's app to open it: "beside" or "tab". The app acts
    /// once per `open_seq`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// Counts the shows that carried `open`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub open_seq: u64,
    pub host: String,
    /// Not opened by the person yet (or changed since).
    pub new: bool,
    /// Taken off the lists (`pctl show --done`, or the sidebar menu). The record and the file stay;
    /// showing it again brings it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    pub size: u64,
    pub mtime: u64,
    /// The file's mtime in nanoseconds and a short hash of its content (when copied): tells apart
    /// two files of the same size shown within one second.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rev: String,
    /// A folder (the reader lists its files).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
    /// What the file really is: `document`, `page`, `image`, `pdf` or `other` (see `kind_of`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// The version before the latest, when the file changed between two shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    /// Said by `pctl show` of a page that posts an answer (`htmlplan-response`); never stored.
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub answers: Option<String>,
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}
/// The ways `pctl show --open` can ask an app to open a document.
pub const OPEN_WAYS: [&str; 2] = ["beside", "tab"];
/// The files the app draws in a cell itself: the text types the reader opens as text. Others (PDF,
/// Office, anything it says "Not shown here" for) need the reader program and its converter, so
/// they open the stage-1 way, in a pane running `pctl view`, until mdv converts for the app.
/// shortcut: this list is mdv's `open`; keep the two together.
/// What a cell shows for a document every app draws itself, as the shared layout names it: a page
/// or a picture as a card, a text file in the reader. None for a folder, a PDF (an app draws it
/// as a card only where it has a renderer) or a file that needs a reader program.
pub fn owner_shows(d: &Doc) -> Option<Value> {
    let it = json!({"machine": "", "id": d.id});
    if d.dir {
        None
    } else if matches!(d.kind.as_str(), "page" | "image") {
        Some(json!({"card": it}))
    } else if shows_natively(&d.path) {
        Some(json!({"doc": it}))
    } else {
        None
    }
}

/// What an app that draws pictures (`graphics`, None: an older app that did not say) makes of a
/// document of this kind.
fn form_for(d: &Doc, graphics: Option<bool>) -> String {
    let drawn = graphics != Some(false);
    match d.kind.as_str() {
        "page" | "image" if drawn => {
            format!("{} card", if d.kind == "page" { "page" } else { "picture" })
        }
        "page" | "image" => format!(
            "card, not drawn: this terminal has no graphics ({} opens in the browser)",
            d.kind
        ),
        "pdf" if graphics == Some(true) => "pdf card".into(),
        "pdf" => "reader program (the text of the PDF)".into(),
        _ if shows_natively(&d.path) => "reader".into(),
        _ => "not shown: a kind of file the apps do not draw".into(),
    }
}

pub fn shows_natively(path: &str) -> bool {
    let ext = Path::new(path)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "md" | "markdown"
            | "txt"
            | "log"
            | "rs"
            | "py"
            | "sh"
            | "bash"
            | "zsh"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "json"
            | "jsonl"
            | "toml"
            | "yaml"
            | "yml"
            | "csv"
            | "tsv"
            | "c"
            | "h"
            | "cpp"
            | "css"
            | "html"
            | "svg"
            | "xml"
            | "sql"
            | "java"
            | "go"
            | "swift"
            | ""
    )
}

/// What a file really is, from its name and its first KiB: `document` (Markdown, text, code),
/// `page` (HTML), `image`, `pdf` or `other`. mdweb decides, the same way its routes do; the content
/// must agree with the name, and any mismatch is `other`, never a stronger kind.
pub fn kind_from(path: &Path, head: &[u8]) -> &'static str {
    mdweb::kind_from(path, head).as_str()
}
/// `kind_from` for a file on disk. A folder is a `document` (the reader lists it).
pub fn kind_of(path: &Path) -> &'static str {
    if path.is_dir() {
        return "document";
    }
    mdweb::kind_of(path).map_or("other", mdweb::Kind::as_str)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Previous {
    pub shown: u64,
    /// Where its content is kept; None when it was too big to copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy: Option<String>,
}
#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    docs: Vec<Doc>,
}

/// Private places: the same rule the phone page uses. A hidden entry directly under the home
/// folder is private except `.config` and `.local`, whose secret corners are named.
const HOME_DOT_ALLOW: &[&str] = &[".config", ".local"];
const DENY_UNDER_HOME: &[&str] = &[
    ".config/secrets",
    ".config/gh",
    ".config/op",
    ".config/gcloud",
    ".config/github-copilot",
    "Library",
];
const DENY_ABS: &[&str] = &[
    "/Library/Keychains",
    "/private/var/db",
    "/private/etc/master.passwd",
    "/private/var/root",
];
fn deny_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".env"
        || n.starts_with(".env.")
        || n.ends_with(".env")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.starts_with("id_ecdsa")
        || [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".keychain",
            ".keychain-db",
            ".kdbx",
        ]
        .iter()
        .any(|s| n.ends_with(s))
        || n.contains("credential")
        || n.contains("secret")
        || n == "auth.json"
        || (n.contains("token") && !n.starts_with("tokenizer"))
        || n.ends_with("_history")
        || n.ends_with(".history")
}
/// For a file inside a folder the person chose as a project's root (`p` and `root` canonical): the
/// absolute list and the names below `root` count; the folders above the root do not, so a project
/// kept under `my-secret-project/` or a hidden folder still reads its own notes.
pub(crate) fn denied_below(p: &Path, root: &Path) -> bool {
    let low = |x: &Path| PathBuf::from(x.to_string_lossy().to_lowercase());
    let lower = low(p);
    if DENY_ABS.iter().any(|d| lower.starts_with(d.to_lowercase())) {
        return true;
    }
    p.strip_prefix(root).map_or(true, |rel| {
        rel.components()
            .any(|c| deny_name(&c.as_os_str().to_string_lossy()))
    })
}
/// `p` is canonical. Disks here do not tell `A` from `a`, so the comparison is lower case.
pub(crate) fn denied(p: &Path, home: &Path) -> bool {
    let job_summary = crate::jobs::is_summary(p);
    let low = |x: &Path| PathBuf::from(x.to_string_lossy().to_lowercase());
    let (p, home) = (low(p), low(home));
    if DENY_ABS.iter().any(|d| p.starts_with(d.to_lowercase())) {
        return true;
    }
    if let Ok(rel) = p.strip_prefix(&home) {
        if let Some(first) = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            && first.starts_with('.')
            && !HOME_DOT_ALLOW.contains(&first.as_str())
            && !job_summary
        {
            return true;
        }
        if DENY_UNDER_HOME
            .iter()
            .any(|d| rel.starts_with(d.to_lowercase()))
        {
            return true;
        }
    }
    p.components()
        .any(|c| deny_name(&c.as_os_str().to_string_lossy()))
}

/// One line of printable text, at most `max` characters.
fn clean(s: &str, max: usize) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

fn revision(m: &fs::Metadata, bytes: Option<&[u8]>) -> String {
    let nanos = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let hash = bytes.map_or_else(String::new, |b| {
        use sha2::{Digest, Sha256};
        Sha256::digest(b)[..6]
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect()
    });
    format!("{nanos}-{hash}")
}
fn mtime(m: &fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

/// The session that reads document `id` in the app's document cell.
pub fn viewer_name(id: &str) -> String {
    format!("doc-{}", id.chars().take(8).collect::<String>())
}
/// Whether a session's command line is `pctl view <path>`.
pub fn is_viewer(argv: &[String]) -> bool {
    match argv {
        [exe, view, _, rest @ ..] => {
            view == "view"
                && match rest {
                    [] => true,
                    [remote] => remote == "--remote",
                    [flag, name] => flag == "--project" && !name.is_empty(),
                    [flag, name, remote] => {
                        flag == "--project" && !name.is_empty() && remote == "--remote"
                    }
                    _ => false,
                }
                && Path::new(exe).file_stem().is_some_and(|n| n == "pctl")
        }
        _ => false,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LocalPreview {
    pub path: PathBuf,
    pub kind: &'static str,
    pub size: u64,
}

impl Core {
    fn docs_store(&self) -> Store {
        fs::read(self.state.join("docs.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub(crate) fn project_listed_documents(&self, project: &str) -> Result<Vec<Doc>> {
        let store: Store = match fs::read(self.state.join("docs.json")) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).context("cannot check project documents")?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Store::default(),
            Err(e) => return Err(e.into()),
        };
        let mut docs: Vec<Doc> = store
            .docs
            .into_iter()
            .filter(|d| d.project == project && !d.done)
            .collect();
        // The layout asks what each document is now (a held lock: stored by the next plain list).
        self.upgrade_html_kinds(&mut docs);
        Ok(docs)
    }
    fn docs_dir(&self, id: &str) -> PathBuf {
        self.state.join("docs").join(id)
    }
    /// Write a copy readable by this user only.
    fn docs_copy(&self, id: &str, name: &str, bytes: &[u8]) -> Result<String> {
        let dir = self.docs_dir(id);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let file = dir.join(name);
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&file)?
            .write_all(bytes)?;
        Ok(file.to_string_lossy().into_owned())
    }

    /// Resolve only this registration's latest copy; never a client-supplied state path.
    pub(crate) fn doc_latest(&self, doc: &Doc) -> Result<PathBuf> {
        ensure!(
            !doc.dir
                && !doc.id.is_empty()
                && doc
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "unavailable retained document"
        );
        for dir in [self.state.join("docs"), self.docs_dir(&doc.id)] {
            crate::private_path(&dir, true)?;
        }
        let path = self.docs_dir(&doc.id).join("latest");
        crate::private_path(&path, false)?;
        ensure!(
            fs::metadata(&path)?.len() <= MAX_COPY,
            "retained document too large"
        );
        Ok(path)
    }

    /// Record that `path` is shown. `by` is the calling session's name and run, when there is one.
    pub fn doc_show(
        &self,
        path: &Path,
        title: Option<&str>,
        note: Option<&str>,
        project: Option<&str>,
        open: Option<&str>,
    ) -> Result<Doc> {
        self.doc_show_within(path, title, note, project, open, MAX_COPY)
    }
    fn doc_show_within(
        &self,
        path: &Path,
        title: Option<&str>,
        note: Option<&str>,
        project: Option<&str>,
        open: Option<&str>,
        cap: u64,
    ) -> Result<Doc> {
        let actor = crate::action::Actor::from_env(self);
        actor.require_bound(self)?;
        ensure!(
            open.is_none_or(|o| OPEN_WAYS.contains(&o)),
            "--open is beside or tab"
        );
        let canon = fs::canonicalize(path)
            .with_context(|| format!("cannot show {}: no such file or folder", path.display()))?;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        ensure!(
            !denied(&canon, &home) && !canon.starts_with(&self.state),
            "cannot show {}: a private place",
            path.display()
        );
        let meta = fs::metadata(&canon)?;
        let open = open.map(String::from);
        let me = self.session_whoami().ok();
        let by = me
            .as_ref()
            .and_then(|v| v["name"].as_str())
            .map(String::from);
        let run = me
            .as_ref()
            .filter(|v| v["current_run"] == true)
            .and_then(|_| actor.run_id(self).ok());
        let project = match (project, &by) {
            (Some(p), _) => {
                let r = self.registry()?;
                r.projects
                    .iter()
                    .find(|x| x.id == p || x.name == p)
                    .map(|x| x.name.clone())
                    .with_context(|| format!("project not found: {p}"))?
            }
            (None, Some(name)) => self.session_get(name)?["project"]
                .as_str()
                .context("the session has no project")?
                .to_string(),
            (None, None) => bail!("not inside a session; name the project with --project"),
        };
        let bytes = if meta.is_file() && meta.len() <= cap {
            Some(fs::read(&canon)?)
        } else {
            None
        };
        let given = title.map(|t| clean(t, 120)).filter(|t| !t.is_empty());
        let title = given.clone().unwrap_or_else(|| {
            canon
                .file_name()
                .map_or_else(|| "/".into(), |n| clean(&n.to_string_lossy(), 120))
        });
        let note = note.map(|n| clean(n, 500)).filter(|n| !n.is_empty());
        let (size, modified) = (meta.len(), mtime(&meta));
        let rev = revision(&meta, bytes.as_deref());
        let path = canon.to_string_lossy().into_owned();

        let _lock = self.lock()?;
        ensure!(
            self.registry()?.projects.iter().any(|p| p.name == project),
            "project not found: {project}"
        );
        let association = me
            .as_ref()
            .filter(|v| v["current_run"] == true)
            .and_then(|v| v["agent_id"].as_str())
            .filter(|id| {
                self.registry().is_ok_and(|r| {
                    r.runs
                        .iter()
                        .any(|r| r.agent_id == *id && Some(&r.id) == run.as_ref())
                })
            })
            .map(String::from);
        let mut store = self.docs_store();
        let mut doc = match store
            .docs
            .iter_mut()
            .find(|d| d.path == path && d.project == project)
        {
            Some(d) => {
                let latest = self.docs_dir(&d.id).join("latest");
                let changed = meta.is_file()
                    && match (&bytes, fs::read(&latest)) {
                        (Some(now), Ok(then)) => *now != then,
                        _ => (d.size, d.mtime) != (size, modified),
                    };
                if changed {
                    let prev = self.docs_dir(&d.id).join("previous");
                    // No latest copy (it was too big) leaves nothing to keep.
                    let kept = fs::rename(&latest, &prev).is_ok();
                    if !kept {
                        let _ = fs::remove_file(&prev);
                    }
                    d.previous = Some(Previous {
                        shown: d.shown,
                        copy: kept.then(|| prev.to_string_lossy().into_owned()),
                    });
                    if let Some(b) = &bytes {
                        self.docs_copy(&d.id, "latest", b)?;
                    }
                    d.new = true;
                }
                // The agent shows it again: it wants it read, so it is back on the lists.
                if std::mem::take(&mut d.done) {
                    d.new = true;
                }
                if let Some(n) = &note {
                    d.note = Some(n.clone());
                }
                if let Some(t) = &given {
                    d.title = t.clone();
                }
                if let Some(id) = &association
                    && !d.agents.contains(id)
                {
                    d.agents.push(id.clone());
                }
                d.by = by;
                d.run = run;
                d.shown = now();
                d.open_seq += u64::from(open.is_some());
                d.open = open;
                (d.size, d.mtime, d.rev) = (size, modified, rev);
                d.dir = meta.is_dir();
                d.kind = kind_of(&canon).into();
                d.clone()
            }
            None => {
                let d = Doc {
                    id: id(),
                    project,
                    by,
                    run,
                    agents: association.into_iter().collect(),
                    path,
                    title,
                    note,
                    shown: now(),
                    open_seq: u64::from(open.is_some()),
                    open,
                    host: hostname(),
                    new: true,
                    done: false,
                    size,
                    mtime: modified,
                    rev,
                    dir: meta.is_dir(),
                    kind: kind_of(&canon).into(),
                    previous: None,
                    answers: None,
                };
                if let Some(b) = &bytes {
                    self.docs_copy(&d.id, "latest", b)?;
                }
                store.docs.push(d.clone());
                d
            }
        };
        store.docs.sort_by_key(|d| std::cmp::Reverse(d.shown));
        atomic_json(&self.state.join("docs.json"), &store)?;
        if doc.kind == "page"
            && bytes
                .as_deref()
                .is_some_and(|b| b.windows(PLAN_ANSWER.len()).any(|w| w == PLAN_ANSWER))
        {
            doc.answers = Some("only the person's Send in the reader delivers this page's answer to you; the page's own script cannot".into());
        }
        Ok(doc)
    }

    /// How each app that looks at this computer shows `d`, from its kind and what that app draws:
    /// `[{app, as}]`. What `pctl show` tells the agent, so it says only what the person's apps do.
    pub fn viewers_of(&self, d: &Doc) -> Vec<Value> {
        self.app_viewers()
            .into_iter()
            .map(|(app, graphics)| json!({"app": app, "as": form_for(d, graphics)}))
            .collect()
    }
    /// The documents on the lists, newest first; of one project when it is named.
    pub fn doc_list(&self, project: Option<&str>) -> Vec<Doc> {
        self.doc_list_with(project, false)
    }
    /// The same, with the retired ones too when `all`.
    pub fn doc_list_with(&self, project: Option<&str>, all: bool) -> Vec<Doc> {
        let mut docs = self.docs_store().docs;
        docs.retain(|d| (all || !d.done) && project.is_none_or(|p| d.project == p));
        docs.sort_by_key(|d| std::cmp::Reverse(d.shown));
        // Records from before kinds get theirs from the file.
        for d in docs.iter_mut().filter(|d| d.kind.is_empty()) {
            d.kind = kind_of(Path::new(&d.path)).into();
        }
        self.upgrade_html_kinds(&mut docs);
        docs
    }
    /// A record of an HTML file that an older classifier called `other` (or `document`) is looked at
    /// with today's: a page written as a fragment, shown before fragments were pages, becomes a page
    /// without being shown again. Each file is looked at once per process (and again when it changes);
    /// a record that changes is stored, so the next reader finds it right.
    fn upgrade_html_kinds(&self, docs: &mut [Doc]) {
        use std::sync::Mutex;
        static SEEN: Mutex<Vec<(String, u128, u64, &'static str)>> = Mutex::new(Vec::new());
        let html = |p: &str| {
            Path::new(p)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
        };
        let mut upgraded: Vec<(String, &'static str)> = vec![];
        for d in docs
            .iter_mut()
            .filter(|d| matches!(d.kind.as_str(), "other" | "document") && html(&d.path))
        {
            let Ok(meta) = fs::metadata(&d.path) else {
                continue;
            };
            let when = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |t| t.as_nanos());
            let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
            let now = match seen
                .iter()
                .find(|(p, w, l, _)| *p == d.path && *w == when && *l == meta.len())
            {
                Some((.., kind)) => *kind,
                None => {
                    let kind = kind_of(Path::new(&d.path));
                    seen.retain(|(p, ..)| *p != d.path);
                    seen.push((d.path.clone(), when, meta.len(), kind));
                    kind
                }
            };
            if now != d.kind {
                d.kind = now.into();
                upgraded.push((d.id.clone(), now));
            }
        }
        if upgraded.is_empty() {
            return;
        }
        // Not the waiting lock: a caller may hold it already, and the next list tries again.
        let Ok(lock) = self.lock_file() else { return };
        if lock.try_lock_exclusive().is_err() {
            return;
        }
        let mut store = self.docs_store();
        for (id, kind) in &upgraded {
            if let Some(d) = store.docs.iter_mut().find(|d| d.id == *id) {
                d.kind = (*kind).into();
            }
        }
        let _ = atomic_json(&self.state.join("docs.json"), &store);
    }
    /// The gallery of a project (every project when None): what agents showed, newest first, as
    /// the app, `pctl show --list` and the web all read it. `view` is the path of the original on
    /// the document listener (relative to its origin). Retired items only when `all`.
    pub fn gallery(&self, project: Option<&str>, kind: Option<&str>, all: bool) -> Value {
        let items: Vec<Value> = self
            .doc_list_with(project, all)
            .into_iter()
            .filter(|d| kind.is_none_or(|k| d.kind == k))
            .map(|d| {
                let view = match d.kind.as_str() {
                    "page" => format!("/d/{}/api/page?p={}", d.id, urlencode(&d.path)),
                    "image" | "pdf" => format!("/d/{}/api/raw?p={}", d.id, urlencode(&d.path)),
                    _ => format!("/d/{}/", d.id),
                };
                json!({"id": d.id, "machine": "", "project": d.project, "kind": d.kind,
                    "title": d.title, "by": d.by, "agents": d.agents, "shown": d.shown,
                    "versions": 1 + u64::from(d.previous.is_some()),
                    "new": d.new, "done": d.done, "size": d.size, "view": view})
            })
            .collect();
        json!({"items": items})
    }

    /// Start the reader for a document in the project's tmux session and mark it read. The path is
    /// the recorded one, checked again: the file may have been replaced by a link since.
    pub fn doc_open(&self, id: &str) -> Result<String> {
        self.doc_open_as(id, true)
    }
    /// `doc_open`; `read: false` leaves the document `new` (an agent asked for it to open, and the
    /// person has not looked yet).
    pub fn doc_open_as(&self, id: &str, read: bool) -> Result<String> {
        let doc = self
            .doc_list(None)
            .into_iter()
            .find(|d| d.id == id)
            .with_context(|| format!("unknown document {id}"))?;
        let canon = fs::canonicalize(&doc.path).context("the document is gone")?;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        ensure!(
            !denied(&canon, &home) && !canon.starts_with(&self.state),
            "cannot open {}: a private place",
            doc.path
        );
        let name = viewer_name(id);
        match self.session_get(&name) {
            Ok(s) if s["process"] == "running" => {}
            old => {
                if old.is_ok() {
                    crate::action::close_reader(self, &name)?;
                }
                let dir = if canon.is_dir() {
                    &canon
                } else {
                    canon.parent().unwrap_or(&canon)
                };
                let exe = std::env::current_exe()?.to_string_lossy().into_owned();
                let mut argv = vec![exe, "view".into(), canon.to_string_lossy().into_owned()];
                if !doc.project.is_empty() {
                    argv.extend(["--project".into(), doc.project.clone()]);
                }
                // Asked over ssh: the person is at another computer, so no clipboard command here.
                if std::env::var_os("SSH_CONNECTION").is_some() {
                    argv.push("--remote".into());
                }
                self.session_add(
                    &name,
                    dir,
                    Some(&doc.project),
                    argv,
                    None,
                    None,
                    None,
                    None,
                    None,
                )?;
            }
        }
        if read {
            self.doc_read(id)?;
        }
        Ok(name)
    }

    fn readable_file(&self, path: &Path) -> Result<(PathBuf, fs::Metadata)> {
        let canon = fs::canonicalize(path).context("the file is gone")?;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        ensure!(
            !denied(&canon, &home) && !canon.starts_with(&self.state),
            "cannot open {}: a private place",
            path.display()
        );
        let meta = fs::metadata(&canon)?;
        ensure!(meta.is_file(), "{} is not a file", path.display());
        Ok((canon, meta))
    }
    pub(crate) fn local_preview(&self, path: &Path) -> Result<LocalPreview> {
        let (path, meta) = self.readable_file(path)?;
        let kind = kind_of(&path);
        Ok(LocalPreview {
            path,
            kind,
            size: meta.len(),
        })
    }
    pub(crate) fn preview_page(&self, file: &LocalPreview, cap: u64) -> Result<PathBuf> {
        let (canon, meta) = self.readable_file(&file.path)?;
        ensure!(meta.len() <= cap, "too big to draw here");
        ensure!(
            matches!(file.kind, "page" | "pdf") && kind_of(&canon) == file.kind,
            "the media kind changed"
        );
        Ok(canon)
    }
    pub(crate) fn preview_image(&self, file: &LocalPreview, cap: u64) -> Result<Vec<u8>> {
        let (canon, meta) = self.readable_file(&file.path)?;
        ensure!(meta.len() <= cap, "too big to draw here");
        let mut bytes = vec![];
        std::io::Read::read_to_end(
            &mut std::io::Read::take(fs::File::open(&canon)?, cap + 1),
            &mut bytes,
        )?;
        ensure!(
            bytes.len() as u64 <= cap && kind_from(&canon, &bytes) == "image",
            "not a supported image"
        );
        Ok(bytes)
    }

    /// The listed document, its canonical file and the file's metadata, when the file may be read:
    /// the checks every reader here shares (the owning computer decides what may be read).
    fn doc_file(&self, id: &str) -> Result<(Doc, PathBuf, fs::Metadata)> {
        let doc = self
            .doc_list(None)
            .into_iter()
            .find(|d| d.id == id)
            .with_context(|| format!("unknown document {id}"))?;
        let (canon, meta) = self.readable_file(Path::new(&doc.path))?;
        Ok((doc, canon, meta))
    }

    /// The bytes of a picture a cell draws, at most `cap`, and only a PNG (the terminal decodes it).
    pub fn doc_image(&self, id: &str, cap: u64) -> Result<Vec<u8>> {
        let (_, canon, meta) = self.doc_file(id)?;
        ensure!(
            meta.len() <= cap,
            "too big to draw here ({} MiB)",
            meta.len() >> 20
        );
        let mut bytes = vec![];
        // The file may have grown since the metadata: read no more than the cap allows.
        std::io::Read::read_to_end(
            &mut std::io::Read::take(fs::File::open(&canon)?, cap + 1),
            &mut bytes,
        )?;
        ensure!(bytes.len() as u64 <= cap, "too big to draw here");
        ensure!(
            crate::clipboard::is_png(&bytes),
            "only a PNG is drawn in a cell"
        );
        Ok(bytes)
    }

    /// The file of a page or a PDF a cell draws, when it may be read, is one and is at most `cap` bytes.
    pub fn doc_page(&self, id: &str, cap: u64) -> Result<PathBuf> {
        let (_, canon, meta) = self.doc_file(id)?;
        ensure!(
            matches!(kind_of(&canon), "page" | "pdf"),
            "only a page or a PDF is drawn this way"
        );
        ensure!(
            meta.len() <= cap,
            "too big to draw here ({} MiB)",
            meta.len() >> 20
        );
        Ok(canon)
    }

    /// What a document cell draws: the file's text and the questions asked about it, or just
    /// `unchanged` when `have` is the stamp of what the caller holds. `cap` bounds the text (the
    /// bridge answers in one line); a bigger file is `too_big` with its size. The checks are those
    /// of `doc_open_as`: the owning computer decides what may be read.
    pub fn doc_get(&self, id: &str, have: Option<&str>, cap: u64) -> Result<Value> {
        let (doc, canon, meta) = self.doc_file(id)?;
        let path = canon.to_string_lossy().into_owned();
        let mut events: Vec<_> = mdv::threads::read(&mdv::threads::store_path())?
            .into_iter()
            .filter(|e| e.path == path)
            .collect();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let stamp = format!("{}-{mtime}-{}", meta.len(), events.len());
        if have == Some(stamp.as_str()) {
            return Ok(json!({"unchanged": true, "stamp": stamp}));
        }
        if meta.len() > cap {
            return Ok(
                json!({"too_big": meta.len(), "stamp": stamp, "path": path, "title": doc.title}),
            );
        }
        let text = fs::read_to_string(&canon).context("the document is not UTF-8 text")?;
        // The newest questions, as many as fit in a quarter of the cap.
        let (mut used, mut keep) = (0u64, events.len());
        for (i, e) in events.iter().enumerate().rev() {
            used += serde_json::to_string(e).map_or(0, |s| s.len() as u64);
            if used > cap / 4 {
                break;
            }
            keep = i;
        }
        let events = events.split_off(keep);
        Ok(json!({
            "text": text, "stamp": stamp, "path": path, "title": doc.title,
            "project": doc.project, "threads": events,
        }))
    }

    /// A text file chosen in the folder list of a reader cell, answered as `doc_get` answers a listed
    /// document (stamp, size cap, the questions about the file) but for a path, not a document ID. The
    /// same checks decide what may be read: not a private place, a file, a kind the reader draws.
    pub fn doc_browse(
        &self,
        path: &str,
        project: &str,
        have: Option<&str>,
        cap: u64,
    ) -> Result<Value> {
        let (canon, meta) = self.readable_file(Path::new(path))?;
        let name = canon
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        ensure!(shows_natively(path), "{name} is not shown here");
        let p = canon.to_string_lossy().into_owned();
        let events: Vec<_> = mdv::threads::read(&mdv::threads::store_path())
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.path == p)
            .collect();
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let stamp = format!("{}-{mtime}-{}", meta.len(), events.len());
        if have == Some(stamp.as_str()) {
            return Ok(json!({"unchanged": true, "stamp": stamp}));
        }
        if meta.len() > cap {
            return Ok(json!({"too_big": meta.len(), "stamp": stamp, "path": p, "title": name}));
        }
        let text = fs::read_to_string(&canon).context("the file is not UTF-8 text")?;
        Ok(json!({
            "text": text, "stamp": stamp, "path": p, "title": name,
            "project": project, "threads": events,
        }))
    }

    /// A folder of this computer, listed for the reader on another one: names and kinds only (never a
    /// file's contents), dotfiles and private places left out, folders first, at most `TREE_MAX`
    /// entries and the count of the rest. A link counts as what it points to and carries the folder
    /// it resolves to; one that points into a private place is not listed.
    pub fn folder_list(&self, path: &str) -> Result<Value> {
        use mdv::reader::{RemoteEntry, TREE_MAX};
        let canon = fs::canonicalize(path).context("the folder is gone")?;
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let private = |p: &Path| denied(p, &home) || p.starts_with(&self.state);
        ensure!(!private(&canon), "cannot list {path}: a private place");
        ensure!(canon.is_dir(), "{path} is not a folder");
        let mut found: Vec<RemoteEntry> = vec![];
        for e in fs::read_dir(&canon)?
            .filter_map(Result::ok)
            .take(TREE_MAX * 10)
        {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.')
                || crate::atomic::hidden_in(&canon, &name)
                || private(&canon.join(&name))
            {
                continue;
            }
            let Ok(kind) = e.file_type() else { continue };
            let (mut dir, mut link) = (kind.is_dir(), None);
            if kind.is_symlink()
                && let Ok(target) = fs::canonicalize(e.path())
            {
                if private(&target) {
                    continue;
                }
                dir = target.is_dir();
                link = dir.then(|| target.to_string_lossy().into_owned());
            }
            found.push(RemoteEntry { name, dir, link });
        }
        found.sort_by(|a, b| b.dir.cmp(&a.dir).then(a.name.cmp(&b.name)));
        let more = found.len().saturating_sub(TREE_MAX);
        found.truncate(TREE_MAX);
        Ok(json!({"path": canon, "entries": found, "more": more}))
    }

    /// A question or comment about a document, from a cell here or on the person's computer:
    /// stored, then told to the project's main by `hook` on this computer. Returns the state word
    /// the reader shows.
    pub fn doc_ask(
        &self,
        id: &str,
        mut event: mdv::threads::Event,
        hook: &mut dyn FnMut(&mdv::threads::AskRequest) -> mdv::threads::AskOutcome,
    ) -> Result<String> {
        let doc = self
            .doc_list(None)
            .into_iter()
            .find(|d| d.id == id)
            .with_context(|| format!("unknown document {id}"))?;
        let canon = fs::canonicalize(&doc.path).context("the document is gone")?;
        ensure!(
            event.path == canon.to_string_lossy(),
            "the question is about another file"
        );
        event.recipient = None;
        let state = mdv::threads::submit_with_hook(event, &std::env::current_exe()?, hook)
            .map_err(anyhow::Error::msg)?;
        Ok(state.into())
    }

    /// Send a saved question again, the way the reader's retry does: only an ask of this
    /// document that has no answer and was not delivered.
    pub fn doc_retry(
        &self,
        id: &str,
        req_id: &str,
        hook: &mut dyn FnMut(&mdv::threads::AskRequest) -> mdv::threads::AskOutcome,
    ) -> Result<String> {
        let doc = self
            .doc_list(None)
            .into_iter()
            .find(|d| d.id == id)
            .with_context(|| format!("unknown document {id}"))?;
        let path = fs::canonicalize(&doc.path).context("the document is gone")?;
        let events = mdv::threads::read(&mdv::threads::store_path())?;
        let event = events
            .iter()
            .rev()
            .find(|e| {
                ["ask", "respond"].contains(&e.kind.as_str())
                    && e.req_id == req_id
                    && e.path == path.to_string_lossy()
                    && mdv::threads::retryable(&events, req_id)
            })
            .cloned()
            .context("no saved question to retry")?;
        let state = mdv::threads::submit_with_hook(event, &std::env::current_exe()?, hook)
            .map_err(anyhow::Error::msg)?;
        Ok(state.into())
    }

    /// Take documents off the lists: `key` is an ID or a path, `project` narrows a path. `own` is
    /// the project of the session asking (`action::do_action` decides it): a session may retire
    /// only documents of its own project; the person (None) any. Returns the IDs and titles now
    /// retired; retiring one that is already retired is not an error.
    pub fn doc_done(
        &self,
        key: &str,
        project: Option<&str>,
        own: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        self.doc_done_checked(key, project, own, || true)
    }

    /// `doc_done` for a scope read before the rule ran: `still` is asked once the lock is held, and
    /// a scope that has changed since (the session was closed or moved) refuses instead of
    /// retiring on the old reading.
    pub fn doc_done_checked(
        &self,
        key: &str,
        project: Option<&str>,
        own: Option<&str>,
        still: impl FnOnce() -> bool,
    ) -> Result<Vec<(String, String)>> {
        let own = own.map(String::from);
        let project = match project {
            Some(p) => {
                let r = self.registry()?;
                Some(
                    r.projects
                        .iter()
                        .find(|x| x.id == p || x.name == p)
                        .map(|x| x.name.clone())
                        .with_context(|| format!("project not found: {p}"))?,
                )
            }
            None => None,
        };
        if let (Some(own), Some(asked)) = (&own, &project) {
            ensure!(own == asked, "refused: {asked} is not your project ({own})");
        }
        let scope = own.or(project);
        let path = fs::canonicalize(key)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| key.to_string());
        let _lock = self.lock()?;
        ensure!(
            still(),
            "changed: the session or its project changed while this ran; ask again"
        );
        let mut store = self.docs_store();
        let hit = |d: &Doc| d.id == key || d.path == path;
        let found: Vec<&Doc> = store.docs.iter().filter(|d| hit(d)).collect();
        ensure!(!found.is_empty(), "unknown document {key}");
        if let Some(scope) = &scope {
            ensure!(
                found.iter().any(|d| &d.project == scope),
                "refused: {key} is not a document of your project ({scope})"
            );
        }
        let mut done = vec![];
        for d in store
            .docs
            .iter_mut()
            .filter(|d| hit(d) && scope.as_ref().is_none_or(|s| &d.project == s))
        {
            d.done = true;
            d.new = false;
            done.push((d.id.clone(), d.title.clone()));
        }
        atomic_json(&self.state.join("docs.json"), &store)?;
        Ok(done)
    }

    /// A closed session's documents are retired, except those the person has open in a cell of
    /// the app on this computer (as it last saved its view). The caller holds the lock. How many.
    pub(crate) fn docs_retire_by_locked(&self, session: &str) -> Result<usize> {
        let mut store = self.docs_store();
        let open = self.open_doc_ids();
        let mut n = 0;
        for d in store
            .docs
            .iter_mut()
            .filter(|d| !d.done && d.by.as_deref() == Some(session) && !open.contains(&d.id))
        {
            (d.done, d.new) = (true, false);
            n += 1;
        }
        if n > 0 {
            atomic_json(&self.state.join("docs.json"), &store)?;
        }
        Ok(n)
    }
    /// The IDs of the documents in cells in the app's saved view.
    fn open_doc_ids(&self) -> std::collections::HashSet<String> {
        fn leaves(n: &Value, out: &mut Vec<String>) {
            if n.get("split").is_some() {
                leaves(&n["a"], out);
                leaves(&n["b"], out);
            } else {
                out.extend(
                    ["doc", "card"]
                        .iter()
                        .filter_map(|k| n[k]["id"].as_str().map(String::from)),
                );
            }
        }
        let mut out = vec![];
        let view: Value = fs::read(self.state.join("app-view.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for tab in view["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|p| p["tabs"].as_array().into_iter().flatten())
        {
            leaves(&tab["tree"], &mut out);
        }
        out.into_iter().collect()
    }

    /// The person opened it.
    pub fn doc_read(&self, id: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut store = self.docs_store();
        let d = store
            .docs
            .iter_mut()
            .find(|d| d.id == id)
            .with_context(|| format!("unknown document {id}"))?;
        d.new = false;
        atomic_json(&self.state.join("docs.json"), &store)?;
        Ok(json!({"doc": id, "new": false}))
    }
}

/// Percent-encoding of a path for a query value (everything but unreserved characters and `/`).
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core() -> (tempfile::TempDir, Core) {
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().join("s"), "tmux".into()).unwrap();
        c.register_project("demo", d.path()).unwrap();
        (d, c)
    }
    fn show(c: &Core, f: &Path, cap: u64) -> Doc {
        c.doc_show_within(f, None, None, Some("demo"), None, cap)
            .unwrap()
    }

    #[test]
    fn retained_library_keeps_the_first_copy_after_201_shows_and_done() {
        let (d, c) = core();
        let first = d.path().join("first.md");
        fs::write(&first, "# First retained source").unwrap();
        let first = show(&c, &first, MAX_COPY);
        for n in 1..201 {
            let path = d.path().join(format!("{n}.md"));
            fs::write(&path, "# Later").unwrap();
            show(&c, &path, MAX_COPY);
        }
        assert_eq!(c.doc_list_with(None, true).len(), 201);
        assert_eq!(
            fs::read_to_string(c.doc_latest(&first).unwrap()).unwrap(),
            "# First retained source"
        );
        c.doc_done(&first.id, None, None).unwrap();
        assert!(
            c.doc_list_with(None, true)
                .iter()
                .any(|d| d.id == first.id && d.done)
        );
        let mut old = serde_json::to_value(&first).unwrap();
        old.as_object_mut().unwrap().remove("agents");
        assert!(
            serde_json::from_value::<Doc>(old)
                .unwrap()
                .agents
                .is_empty()
        );
    }

    #[test]
    fn a_file_replaced_by_one_of_the_same_size_in_the_same_second_has_another_revision() {
        let (d, c) = core();
        let f = d.path().join("p.png");
        fs::write(&f, b"aaaa").unwrap();
        let first = show(&c, &f, MAX_COPY);
        fs::write(&f, b"bbbb").unwrap();
        let again = show(&c, &f, MAX_COPY);
        assert_eq!(first.size, again.size);
        assert_ne!(first.rev, again.rev);
        // Showing it again as it is changes nothing.
        assert_eq!(show(&c, &f, MAX_COPY).rev, again.rev);
        // Past the copy limit there is no content to hash, only the time.
        assert!(show(&c, &f, 1).rev.ends_with('-'));
    }
    #[test]
    fn the_folder_list_leaves_out_temps_of_a_write_in_progress() {
        let (d, c) = core();
        let docs = d.path().join("AGENTS.docs");
        fs::create_dir(&docs).unwrap();
        fs::write(docs.join("notes.md"), "# Notes\n").unwrap();
        fs::write(docs.join("notes.tmp123"), "# half").unwrap();
        fs::write(crate::atomic::temp_of(&docs.join("notes.md")), "# half").unwrap();
        // A person's own `.tmp` file and folder stay listed.
        fs::write(d.path().join("build.tmp"), "x").unwrap();
        fs::create_dir(d.path().join("cache.tmp1")).unwrap();
        let names = |p: &Path| -> Vec<String> {
            let list = c.folder_list(p.to_str().unwrap()).unwrap();
            list["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["name"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(names(&docs), ["notes.md"]);
        assert_eq!(names(d.path()), ["AGENTS.docs", "cache.tmp1", "build.tmp"]);
    }
    #[test]
    fn a_file_picked_in_the_folder_list_is_read_by_path_within_the_limits() {
        let (d, c) = core();
        let f = d.path().join("next.md");
        fs::write(&f, "# Next\n").unwrap();
        let a = c
            .doc_browse(f.to_str().unwrap(), "demo", None, 1000)
            .unwrap();
        assert_eq!(a["text"], "# Next\n");
        assert_eq!(a["title"], "next.md");
        assert_eq!(a["project"], "demo");
        // The same stamp answers "unchanged"; a change does not.
        let stamp = a["stamp"].as_str().unwrap().to_string();
        let same = c
            .doc_browse(f.to_str().unwrap(), "demo", Some(&stamp), 1000)
            .unwrap();
        assert_eq!(same["unchanged"], true);
        fs::write(&f, "# Next, edited\n").unwrap();
        let b = c
            .doc_browse(f.to_str().unwrap(), "demo", Some(&stamp), 1000)
            .unwrap();
        assert_eq!(b["text"], "# Next, edited\n");
        // Past the cap the text is not sent.
        let big = c.doc_browse(f.to_str().unwrap(), "demo", None, 3).unwrap();
        assert!(big["too_big"].is_number() && big.get("text").is_none());
        // A folder, a picture and a private place are refused.
        assert!(
            c.doc_browse(d.path().to_str().unwrap(), "demo", None, 1000)
                .is_err()
        );
        let img = d.path().join("p.png");
        fs::write(&img, b"x").unwrap();
        assert!(
            c.doc_browse(img.to_str().unwrap(), "demo", None, 1000)
                .is_err()
        );
        let secret = c.state.join("events.md");
        fs::write(&secret, "x").unwrap();
        assert!(
            c.doc_browse(secret.to_str().unwrap(), "demo", None, 1000)
                .is_err()
        );
    }
    #[test]
    fn a_reader_is_told_by_its_command_line() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_viewer(&argv(&["/bin/pctl", "view", "/d/a.md"])));
        assert!(is_viewer(&argv(&["pctl", "view", "/d/a.md", "--remote"])));
        assert!(is_viewer(&argv(&[
            "pctl",
            "view",
            "/d/a.md",
            "--project",
            "demo"
        ])));
        assert!(is_viewer(&argv(&[
            "pctl",
            "view",
            "/d/a.md",
            "--project",
            "demo",
            "--remote"
        ])));
        assert!(!is_viewer(&argv(&["pctl", "view", "/d/a.md", "--project"])));
        assert!(!is_viewer(&argv(&[
            "pctl",
            "view",
            "/d/a.md",
            "--project",
            ""
        ])));
        assert!(!is_viewer(&argv(&[
            "pctl",
            "view",
            "/d/a.md",
            "--remote",
            "--project",
            "demo"
        ])));
        assert!(!is_viewer(&argv(&[
            "pctl", "view", "/d/a.md", "--look", "portal"
        ])));
        assert!(!is_viewer(&argv(&["pctl", "view", "/d/a.md", "--dark"])));
        assert!(!is_viewer(&argv(&["claude", "view", "x"])));
        assert!(!is_viewer(&argv(&["pctl", "show", "x"])));
        assert_eq!(viewer_name("0123456789abcdef"), "doc-01234567");
    }

    #[test]
    fn private_places_are_refused() {
        let h = Path::new("/home/u");
        for p in [
            "/home/u/.ssh/id_ed25519",
            "/home/u/.config/secrets/api.env",
            "/home/u/p/.env.local",
            "/home/u/p/server.pem",
            "/home/u/.zsh_history",
            "/home/u/p/client_secret.json",
            "/home/U/.SSH/config",
            "/Library/Keychains/x",
        ] {
            assert!(denied(Path::new(p), h), "must be refused: {p}");
        }
        for p in [
            "/home/u/Projects/a/README.md",
            "/home/u/.config/pctl/config.toml",
            "/home/u/tokenizer.md",
        ] {
            assert!(!denied(Path::new(p), h), "must be allowed: {p}");
        }
    }

    #[test]
    fn showing_twice_keeps_one_record_and_changes_make_it_new_again() {
        let (d, c) = core();
        let f = d.path().join("a.md");
        fs::write(&f, "one").unwrap();
        let first = show(&c, &f, MAX_COPY);
        assert!(first.new && first.previous.is_none() && first.title == "a.md");
        c.doc_read(&first.id).unwrap();
        assert!(!c.doc_list(None)[0].new);
        // Same content: still one record, still read.
        let again = show(&c, &f, MAX_COPY);
        assert_eq!(again.id, first.id);
        assert!(!again.new && again.previous.is_none());
        // Changed: new again, and the old content is the previous version.
        fs::write(&f, "two").unwrap();
        let second = show(&c, &f, MAX_COPY);
        assert!(second.new);
        let copy = second.previous.unwrap().copy.unwrap();
        assert_eq!(fs::read_to_string(copy).unwrap(), "one");
        assert_eq!(
            fs::read_to_string(c.docs_dir(&first.id).join("latest")).unwrap(),
            "two"
        );
        // Changed again: only the latest and the one before it remain.
        fs::write(&f, "three").unwrap();
        let third = show(&c, &f, MAX_COPY);
        assert_eq!(
            fs::read_to_string(third.previous.unwrap().copy.unwrap()).unwrap(),
            "two"
        );
        assert_eq!(c.doc_list(None).len(), 1);
        assert_eq!(fs::read_dir(c.docs_dir(&first.id)).unwrap().count(), 2);
    }

    #[test]
    fn a_big_file_is_shown_by_path_only() {
        let (d, c) = core();
        let f = d.path().join("big.md");
        fs::write(&f, "0123456789").unwrap();
        let first = c
            .doc_show_within(&f, None, None, Some("demo"), None, 5)
            .unwrap();
        assert!(!c.docs_dir(&first.id).exists(), "no copy over the cap");
        fs::write(&f, "0123456789abc").unwrap();
        let second = c
            .doc_show_within(&f, None, None, Some("demo"), None, 5)
            .unwrap();
        assert!(second.new, "a changed size is a change");
        assert_eq!(second.previous.unwrap().copy, None);
    }

    #[test]
    fn an_ask_to_open_counts_per_show_and_a_picture_is_asked_for_like_any_file() {
        let (d, c) = core();
        let f = d.path().join("o.md");
        fs::write(&f, "x").unwrap();
        let show = |f: &Path, open| c.doc_show(f, None, None, Some("demo"), open).unwrap();
        let first = show(&f, None);
        assert_eq!((first.open.as_deref(), first.open_seq), (None, 0));
        let second = show(&f, Some("beside"));
        assert_eq!(
            (second.open.as_deref(), second.open_seq),
            (Some("beside"), 1)
        );
        assert_eq!(show(&f, Some("tab")).open_seq, 2);
        // A show without the ask does not count again.
        let plain = show(&f, None);
        assert_eq!((plain.open.as_deref(), plain.open_seq), (None, 2));
        assert!(
            c.doc_show(&f, None, None, Some("demo"), Some("left"))
                .is_err(),
            "only beside and tab"
        );
        let pic = d.path().join("p.PNG");
        fs::write(&pic, b"\x89PNG\r\n\x1a\n....").unwrap();
        let shown = show(&pic, Some("beside"));
        assert_eq!(
            (shown.open.as_deref(), shown.open_seq, shown.kind.as_str()),
            (Some("beside"), 1, "image"),
            "a picture is asked for like any file: the app shows it as a card"
        );
    }
    #[test]
    fn project_filter_title_note_and_refusals() {
        let (d, c) = core();
        let f = d.path().join("b.md");
        fs::write(&f, "x").unwrap();
        let doc = c
            .doc_show(
                &f,
                Some("A\ntitle"),
                Some("read the\nsecond part"),
                Some("demo"),
                None,
            )
            .unwrap();
        assert_eq!(
            (doc.title.as_str(), doc.note.as_deref()),
            ("A title", Some("read the second part"))
        );
        assert_eq!(c.doc_list(Some("demo")).len(), 1);
        assert!(c.doc_list(Some("other")).is_empty());
        assert!(
            c.doc_show(&f, None, None, None, None).is_err(),
            "no session and no --project"
        );
        assert!(c.doc_show(&f, None, None, Some("nope"), None).is_err());
        assert!(
            c.doc_show(&d.path().join("missing.md"), None, None, Some("demo"), None)
                .is_err()
        );
        assert!(
            c.doc_show(
                &c.state.join("registry.json"),
                None,
                None,
                Some("demo"),
                None
            )
            .is_err()
        );
        assert!(c.doc_read("nope").is_err());
        // A re-show without a title keeps the given one.
        assert_eq!(
            c.doc_show(&f, None, None, Some("demo"), None)
                .unwrap()
                .title,
            "A title"
        );
    }

    #[test]
    fn a_retired_document_leaves_the_lists_but_the_record_and_file_stay() {
        let (d, c) = core();
        let (f, g) = (d.path().join("a.md"), d.path().join("b.md"));
        fs::write(&f, "a").unwrap();
        fs::write(&g, "b").unwrap();
        let (a, b) = (show(&c, &f, MAX_COPY), show(&c, &g, MAX_COPY));
        // By ID.
        let gone = c.doc_done(&a.id, None, None).unwrap();
        assert_eq!(gone, [(a.id.clone(), "a.md".to_string())]);
        let ids = |all| {
            c.doc_list_with(None, all)
                .into_iter()
                .map(|d| d.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(false), std::slice::from_ref(&b.id));
        assert_eq!(ids(true).len(), 2, "--all lists the retired ones too");
        let kept = c
            .doc_list_with(None, true)
            .into_iter()
            .find(|x| x.id == a.id);
        assert!(kept.as_ref().is_some_and(|k| k.done && !k.new));
        assert!(f.exists(), "the file stays");
        let json = fs::read_to_string(c.state.join("docs.json")).unwrap();
        assert!(json.contains("\"done\": true") || json.contains("\"done\":true"));
        // Again is not an error. By the path it was shown with (also a relative one).
        assert_eq!(c.doc_done(&a.id, None, None).unwrap().len(), 1);
        assert_eq!(
            c.doc_done(g.to_str().unwrap(), Some("demo"), None)
                .unwrap()
                .len(),
            1
        );
        assert!(ids(false).is_empty());
        // A scope read before the lock that no longer holds (the session was closed or moved while
        // this waited) refuses; nothing is retired on the old reading.
        let again = show(&c, &f, MAX_COPY);
        let e = c
            .doc_done_checked(&again.id, None, Some("demo"), || false)
            .unwrap_err();
        assert!(e.to_string().starts_with("changed:"), "{e}");
        assert!(
            c.doc_list_with(None, false)
                .iter()
                .any(|d| d.id == again.id)
        );
        assert_eq!(
            c.doc_done_checked(&again.id, None, Some("demo"), || true)
                .unwrap()
                .len(),
            1
        );
        // The project named must exist; unknown documents are refused.
        assert!(c.doc_done("nope", None, None).is_err());
        assert!(c.doc_done(&b.id, Some("nope"), None).is_err());
        // Showing it again puts it back, new.
        let again = show(&c, &f, MAX_COPY);
        assert_eq!(
            (again.id.as_str(), again.new, again.done),
            (a.id.as_str(), true, false)
        );
        assert_eq!(ids(false), [a.id]);
    }

    #[test]
    fn a_closed_sessions_documents_are_retired_unless_a_cell_of_the_app_shows_them() {
        let (d, c) = core();
        let files: Vec<_> = ["a.md", "b.md", "c.md"]
            .iter()
            .map(|n| {
                let f = d.path().join(n);
                fs::write(&f, n).unwrap();
                f
            })
            .collect();
        let docs: Vec<Doc> = files.iter().map(|f| show(&c, f, MAX_COPY)).collect();
        // The first two were shown by session `w`, the third by `x`.
        let mut store = c.docs_store();
        for doc in &mut store.docs {
            doc.by = Some(if doc.id == docs[2].id { "x" } else { "w" }.into());
        }
        atomic_json(&c.state.join("docs.json"), &store).unwrap();
        // The person has the second one open in a cell.
        let view = json!({"projects": [{"project": "demo", "tabs": [
            {"tree": {"split": "right", "a": {"cell": "1", "doc": {"machine": "", "id": docs[1].id}}, "b": {"cell": "2"}}}]}]});
        fs::write(c.state.join("app-view.json"), view.to_string()).unwrap();
        let _lock = c.lock().unwrap();
        assert_eq!(c.docs_retire_by_locked("w").unwrap(), 1);
        drop(_lock);
        let listed: Vec<String> = c.doc_list(None).into_iter().map(|x| x.id).collect();
        assert!(!listed.contains(&docs[0].id), "retired");
        assert!(listed.contains(&docs[1].id), "open in a cell: kept");
        assert!(listed.contains(&docs[2].id), "another session's: kept");
        assert!(files[0].exists(), "the file stays");
    }

    #[test]
    fn a_record_of_an_html_file_an_older_classifier_called_other_is_looked_at_again_and_stored() {
        let (d, c) = core();
        let fragment = d.path().join("plan.artifact.html");
        fs::write(&fragment, "<title>Plan</title><h1>Plan</h1>").unwrap();
        let words = d.path().join("words.html");
        fs::write(&words, "Just words that someone named .html").unwrap();
        let note = d.path().join("note.md");
        fs::write(&note, "# Note\n").unwrap();
        let ids: Vec<String> = [&fragment, &words, &note]
            .iter()
            .map(|f| show(&c, f, MAX_COPY).id)
            .collect();
        let setup = c.lock().unwrap();
        // A concurrent fork can retain this open file description after setup drops its handle.
        let inherited = setup.try_clone().unwrap();
        // What an older pctl stored: the fragment as `other`, and a note as `document` it still is.
        let mut store = c.docs_store();
        for doc in &mut store.docs {
            doc.kind = if doc.id == ids[2] {
                "document"
            } else {
                "other"
            }
            .into();
        }
        atomic_json(&c.state.join("docs.json"), &store).unwrap();
        // Release the fixture lock even if another test's child inherited its description.
        FileExt::unlock(&setup).unwrap();
        drop(setup);
        let kinds = |c: &Core| -> Vec<(String, String)> {
            let mut v: Vec<_> = c
                .doc_list(None)
                .into_iter()
                .map(|x| (x.id, x.kind))
                .collect();
            v.sort();
            v
        };
        let listed = kinds(&c);
        let kind_of_id = |id: &String| listed.iter().find(|(i, _)| i == id).unwrap().1.clone();
        assert_eq!(kind_of_id(&ids[0]), "page", "the fragment is a page now");
        assert_eq!(kind_of_id(&ids[1]), "other", "words named .html stay other");
        assert_eq!(
            kind_of_id(&ids[2]),
            "document",
            "only HTML files are looked at again"
        );
        // Stored, so the next reader (another process) finds it right without looking.
        let stored = c.docs_store();
        assert_eq!(
            stored.docs.iter().find(|x| x.id == ids[0]).unwrap().kind,
            "page"
        );
        assert_eq!(
            stored.docs.iter().find(|x| x.id == ids[1]).unwrap().kind,
            "other"
        );
        drop(inherited);
        // A file that changes is looked at again: the words become a page.
        fs::write(&words, "<div>now markup, and longer</div>").unwrap();
        assert_eq!(
            kind_of_id(&ids[1]),
            "other",
            "(the list above was read before the edit)"
        );
        assert_eq!(
            kinds(&c).into_iter().find(|(i, _)| *i == ids[1]).unwrap().1,
            "page"
        );
        // A caller that holds the registry lock is not stalled by it.
        let mut store = c.docs_store();
        store.docs.iter_mut().for_each(|x| x.kind = "other".into());
        atomic_json(&c.state.join("docs.json"), &store).unwrap();
        let _held = c.lock().unwrap();
        let t = std::time::Instant::now();
        assert!(!c.doc_list(None).is_empty());
        assert!(
            t.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            t.elapsed()
        );
    }

    #[test]
    fn html_kind_migration_returns_pages_but_defers_storage_while_the_registry_is_locked() {
        let (d, c) = core();
        let page = d.path().join("fragment.html");
        fs::write(&page, "<h1>Page</h1>").unwrap();
        let shown = show(&c, &page, MAX_COPY);
        let setup = c.lock().unwrap();
        let inherited = setup.try_clone().unwrap();
        let mut store = c.docs_store();
        store.docs[0].kind = "other".into();
        atomic_json(&c.state.join("docs.json"), &store).unwrap();
        drop(setup);

        assert_eq!(c.doc_list(None)[0].kind, "page");
        assert_eq!(c.docs_store().docs[0].kind, "other");

        FileExt::unlock(&inherited).unwrap();
        assert_eq!(c.doc_list(None)[0].kind, "page");
        let stored = c.docs_store();
        assert_eq!(stored.docs[0].id, shown.id);
        assert_eq!(stored.docs[0].kind, "page");
    }

    #[test]
    fn show_says_how_each_running_app_will_show_the_document() {
        let (d, c) = core();
        let kinds = [
            ("plan.artifact.html", "<title>Plan</title><h1>x</h1>"),
            ("pic.png", "\u{89}PNG\r\n\u{1a}\n"),
            ("note.md", "# Note\n"),
            ("weird.bin", "x"),
        ];
        let docs: Vec<Doc> = kinds
            .iter()
            .map(|(n, body)| {
                let f = d.path().join(n);
                fs::write(&f, body).unwrap();
                show(&c, &f, MAX_COPY)
            })
            .collect();
        assert!(c.viewers_of(&docs[0]).is_empty(), "no app, nothing to say");
        c.set_app_active("aaaa-1", Some(true), "", false).unwrap();
        let said = |doc: &Doc| c.viewers_of(doc)[0]["as"].as_str().unwrap().to_string();
        assert_eq!(c.viewers_of(&docs[0])[0]["app"], "aaaa-1");
        assert_eq!(said(&docs[0]), "page card");
        assert_eq!(said(&docs[2]), "reader");
        assert!(
            said(&docs[3]).starts_with("not shown"),
            "{}",
            said(&docs[3])
        );
        // The same app now says its terminal draws nothing: the page is a card that says why.
        c.set_app_active("aaaa-1", Some(false), "", false).unwrap();
        assert!(
            said(&docs[0]).starts_with("card, not drawn: this terminal has no graphics"),
            "{}",
            said(&docs[0])
        );
        assert_eq!(
            said(&docs[2]),
            "reader",
            "a text file does not depend on pictures"
        );
        // A PDF: a card where pictures are drawn, else the reader program's text.
        let pdf = Doc {
            kind: "pdf".into(),
            ..docs[2].clone()
        };
        assert_eq!(said(&pdf), "reader program (the text of the PDF)");
        c.set_app_active("aaaa-1", Some(true), "", false).unwrap();
        assert_eq!(said(&pdf), "pdf card");
    }

    #[test]
    fn showing_a_page_that_answers_says_only_the_persons_send_delivers_it() {
        let (d, c) = core();
        let asks = d.path().join("asks.html");
        fs::write(&asks, "<!doctype html><script>parent.postMessage({type:'htmlplan-response',md:'x'},'*')</script>").unwrap();
        let said = serde_json::to_value(show(&c, &asks, MAX_COPY)).unwrap();
        assert!(said["answers"].as_str().unwrap().contains("Send"), "{said}");
        let plain = d.path().join("plain.html");
        fs::write(&plain, "<!doctype html><h1>No answer</h1>").unwrap();
        assert!(
            serde_json::to_value(show(&c, &plain, MAX_COPY))
                .unwrap()
                .get("answers")
                .is_none()
        );
        let listed = serde_json::to_value(c.doc_list(None)).unwrap();
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d.get("answers").is_none()),
            "never stored"
        );
    }

    #[test]
    fn a_cell_gets_the_text_and_its_questions_and_only_what_changed() {
        let (d, c) = core();
        let f = d.path().join("plan.md");
        fs::write(&f, "# Plan\n\nOne.\n").unwrap();
        let shown = show(&c, &f, MAX_COPY);
        // The one test that points the reader's store somewhere else (it is read per call).
        let store = d.path().join("threads.jsonl");
        unsafe { std::env::set_var("MDV_THREADS_FILE", &store) };
        let first = c.doc_get(&shown.id, None, 1000).unwrap();
        assert_eq!(first["text"], "# Plan\n\nOne.\n");
        assert_eq!(first["threads"], json!([]));
        let stamp = first["stamp"].as_str().unwrap();
        let same = c.doc_get(&shown.id, Some(stamp), 1000).unwrap();
        assert_eq!(same["unchanged"], true);
        fs::write(&f, "# Plan\n\nOne, changed.\n").unwrap();
        assert!(c.doc_get(&shown.id, Some(stamp), 1000).unwrap()["text"].is_string());
        let big = c.doc_get(&shown.id, None, 4).unwrap();
        assert!(big["too_big"].as_u64().unwrap() > 4 && big.get("text").is_none());
        // A question about another file is refused.
        let mut hook = |_: &mdv::threads::AskRequest| mdv::threads::AskOutcome::Blocked;
        let event = mdv::threads::Event {
            recipient: None,
            kind: "ask".into(),
            req_id: "r1".into(),
            path: "/elsewhere/x.md".into(),
            feed_id: None,
            project: Some("demo".into()),
            block_id: 0,
            range: [0, 1],
            fingerprint: "0".into(),
            text: "why?".into(),
            source: "terminal".into(),
            time: 0,
            agent: None,
            quote: None,
            before: None,
            after: None,
            doc_hash: None,
            selected: None,
        };
        assert!(c.doc_ask(&shown.id, event, &mut hook).is_err());
        assert!(c.doc_get("nope", None, 1000).is_err());
    }
    #[test]
    fn a_kind_follows_the_content_and_a_mismatch_is_other() {
        let d = tempfile::tempdir().unwrap();
        let w = |name: &str, bytes: &[u8]| {
            let p = d.path().join(name);
            fs::write(&p, bytes).unwrap();
            kind_of(&p)
        };
        let pdf = b"%PDF-1.4\n1 0 obj";
        let png = b"\x89PNG\r\n\x1a\n....";
        let html = b"<!DOCTYPE html><html><body>x</body></html>";
        assert_eq!(w("a.md", b"# hi"), "document");
        assert_eq!(w("a.rs", b"fn main() {}"), "document");
        assert_eq!(w("a.pdf", pdf), "pdf");
        assert_eq!(w("a.png", png), "image");
        assert_eq!(w("A.PNG", png), "image");
        assert_eq!(w("a.html", html), "page");
        assert_eq!(w("a.svg", b"<svg xmlns='x'></svg>"), "image");
        assert_eq!(w("a.docx", b"PK\x03\x04..."), "other");
        // A name that lies never gets a stronger kind.
        assert_eq!(w("b.html", pdf), "other", "an .html that is a PDF");
        assert_eq!(w("b.pdf", html), "other", "a .pdf that is HTML");
        assert_eq!(w("b.png", html), "other", "a .png that is HTML");
        assert_eq!(w("b.html", png), "other");
        assert_eq!(w("b.html", b"just text, no markup"), "other");
        assert_eq!(w("b.html", b"\xff\xfe\x00 not utf-8 <html>"), "other");
        assert_eq!(w("empty.pdf", b""), "other");
        assert_eq!(
            kind_of(d.path()),
            "document",
            "a folder is listed by the reader"
        );
    }

    #[test]
    fn the_gallery_lists_newest_first_with_kinds_versions_and_done_on_demand() {
        let (d, c) = core();
        let w = |name: &str, bytes: &[u8]| {
            let p = d.path().join(name);
            fs::write(&p, bytes).unwrap();
            p
        };
        let (a, b, pdf) = (
            w("a.md", b"# a"),
            w("b.html", b"<html><body>hi</body></html>"),
            w("c.pdf", b"%PDF-1.4"),
        );
        let first = show(&c, &a, MAX_COPY);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        show(&c, &b, MAX_COPY);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        show(&c, &pdf, MAX_COPY);
        fs::write(&a, b"# a changed").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        show(&c, &a, MAX_COPY);
        let g = c.gallery(Some("demo"), None, false);
        let kinds: Vec<&str> = g["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["document", "pdf", "page"], "newest shown first");
        assert_eq!(
            g["items"][0]["versions"], 2,
            "the changed file has an earlier version"
        );
        assert_eq!(g["items"][2]["versions"], 1);
        assert_eq!(g["items"][0]["project"], "demo");
        assert!(g["items"][2]["view"].as_str().unwrap().starts_with("/d/"));
        assert!(
            g["items"][2]["view"]
                .as_str()
                .unwrap()
                .contains("/api/page?p=")
        );
        let only = c.gallery(Some("demo"), Some("pdf"), false);
        assert_eq!(only["items"].as_array().unwrap().len(), 1);
        c.doc_done(&first.id, None, None).unwrap();
        assert_eq!(
            c.gallery(None, None, false)["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let all = c.gallery(None, None, true);
        assert_eq!(all["items"].as_array().unwrap().len(), 3);
        assert!(
            all["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["done"] == true)
        );
    }
    #[test]
    fn the_list_answer_sends_the_retired_documents_only_when_they_changed() {
        let (d, c) = core();
        let f = d.path().join("a.md");
        fs::write(&f, b"# a").unwrap();
        let doc = show(&c, &f, MAX_COPY);
        let first = crate::bridge::list_with(&c, None).unwrap();
        assert_eq!(
            first["docs_done"],
            json!([]),
            "asked without a signature: always sent"
        );
        let sig = first["docs_done_sig"].as_str().unwrap().to_string();
        let same = crate::bridge::list_with(&c, Some(&sig)).unwrap();
        assert!(same.get("docs_done").is_none(), "unchanged: not sent");
        assert_eq!(same["docs_done_sig"], sig.as_str());
        c.doc_done(&doc.id, None, None).unwrap();
        let changed = crate::bridge::list_with(&c, Some(&sig)).unwrap();
        assert_eq!(
            changed["docs_done"].as_array().unwrap().len(),
            1,
            "changed: sent again"
        );
        let sig2 = changed["docs_done_sig"].as_str().unwrap();
        assert_ne!(sig2, sig);
        assert!(
            crate::bridge::list_with(&c, Some(sig2))
                .unwrap()
                .get("docs_done")
                .is_none()
        );
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    #[test]
    fn private_preview_revalidates_symlinks_kind_and_cap_at_the_read() {
        let root = tempfile::tempdir().unwrap();
        let core = Core::new(root.path().join("state"), "tmux".into()).unwrap();
        let page = root.path().join("page.html");
        fs::write(&page, "<!doctype html><html><body>Sample</body></html>").unwrap();
        let selected = core.local_preview(&page).unwrap();
        assert_eq!(selected.kind, "page");
        assert!(core.preview_page(&selected, 4096).is_ok());
        fs::write(
            &page,
            include_bytes!("../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        assert!(
            core.preview_page(&selected, 4 * 1024 * 1024)
                .unwrap_err()
                .to_string()
                .contains("kind changed")
        );
        let image = root.path().join("image.png");
        fs::write(
            &image,
            include_bytes!("../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        let selected = core.local_preview(&image).unwrap();
        assert!(core.preview_image(&selected, 16).is_err());
        let private = core.state.join("hidden.png");
        fs::write(
            &private,
            include_bytes!("../tests/fixtures/browse-preview.png"),
        )
        .unwrap();
        fs::rename(&image, root.path().join("original-image.png")).unwrap();
        std::os::unix::fs::symlink(&private, &image).unwrap();
        assert!(
            core.preview_image(&selected, 4 * 1024 * 1024)
                .unwrap_err()
                .to_string()
                .contains("private place")
        );
        assert!(core.local_preview(root.path()).is_err());
    }
}
